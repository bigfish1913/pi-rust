//! Read-only queries over persisted work and lane recovery state.

use std::time::Instant;

use rpi_agent::message::AgentMessage;

use super::SessionRuntime;
use crate::error::{SessionError, SessionResult};
use crate::session::diagnostics::RecoveryPhase;
use crate::session::session::Session;
use crate::session::types::{
    provisioned_from_entry, BranchBounds, Entry, EntryCursor, EntryOrder, EntryQuery, JsonValue,
    LaneRecord, ProvisionedKind, QueueKind, RecordQuery,
};

impl SessionRuntime {
    /// Check persisted recovery state. The caller owns application-level idle
    /// authorization and any storage locks required for the transition.
    pub(crate) async fn require_resource_transition_idle(&self) -> SessionResult<()> {
        if self.has_pending_work(None).await? {
            return Err(SessionError::invalid_entry(
                "resource transition rejects pending native execution/queue/recovery",
            ));
        }
        Ok(())
    }

    /// Read pending operation, recovery, queue and continuation state across all lanes.
    pub(crate) async fn has_pending_work(&self, deadline: Option<Instant>) -> SessionResult<bool> {
        for lane in self.session.get_lanes().await? {
            check_deadline(deadline)?;
            let recovery = self.recover_lane(&lane.lane).await?;
            if !recovery.is_clean()
                || !recovery.tool_frames.is_empty()
                || !read_pending_queue(&self.session, &lane.lane)
                    .await?
                    .is_empty()
                || lane_is_resumable(&self.session, &lane.lane, true, deadline).await?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn check_deadline(deadline: Option<Instant>) -> SessionResult<()> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err(SessionError::invalid_entry(
            "saved read processing deadline exceeded",
        ));
    }
    Ok(())
}

/// Whether the lane's branch ends in a state a run can continue from.
/// A tool result normally needs a follow-up assistant turn, unless the tool
/// requested termination. Committed steering and follow-up messages also
/// request a reply. Startup recovery can opt in to best-effort reads.
pub(crate) async fn lane_is_resumable(
    session: &Session,
    lane: &str,
    strict: bool,
    deadline: Option<Instant>,
) -> SessionResult<bool> {
    // Pin one leaf: a concurrent append/move must not change the branch
    // between batches. Bound payload hydration even for very long histories.
    let view = session.view(lane);
    let leaf = match view.get_leaf_id().await {
        Ok(Some(leaf)) => leaf,
        Ok(None) => return Ok(false),
        Err(error) if strict => return Err(error),
        Err(_) => return Ok(false),
    };
    let bounds = BranchBounds {
        start: Some(leaf),
        ..Default::default()
    };
    let mut cursor = None;
    loop {
        check_deadline(deadline)?;
        let entries = match view
            .find_entries_on_branch(
                &EntryQuery {
                    exclude_tool_program_bodies: true,
                    order: Some(EntryOrder::NewestFirst),
                    limit: Some(16),
                    cursor,
                    ..Default::default()
                },
                &bounds,
            )
            .await
        {
            Ok(entries) => entries,
            Err(error) if strict => return Err(error),
            Err(_) => return Ok(false),
        };
        let Some(last) = entries.last() else {
            return Ok(false);
        };
        cursor = Some(EntryCursor {
            after_seq: last.base().seq,
        });
        for entry in &entries {
            let message = match entry {
                Entry::Message(message) => message,
                Entry::Custom(_) => continue, // extension data is not model input
                _ => return Ok(false),
            };
            let queue = queued_entry_kind(session, lane, &message.base.id).await;
            let queue = if strict {
                queue?
            } else {
                queue.unwrap_or(None)
            };
            match queue {
                Some(QueueKind::Steer | QueueKind::FollowUp) => return Ok(true),
                // A silent context update doesn't request a reply. Keep
                // looking, including across a batch boundary.
                Some(QueueKind::Context) => continue,
                _ => {
                    return Ok(matches!(message.message, AgentMessage::ToolResult(_))
                        && message.terminate != Some(true))
                }
            }
        }
    }
}

/// Recovery uses the accepted delivery mode to distinguish queued continuations
/// from context-only updates.
pub(crate) async fn queued_entry_kind(
    session: &Session,
    lane: &str,
    entry_id: &str,
) -> SessionResult<Option<QueueKind>> {
    // The old newest-first scan collected into a map, so duplicate target ids
    // were overwritten by the oldest enqueue. Select that record directly.
    Ok(session
        .find_records(&RecordQuery {
            lane: Some(lane.to_string()),
            record_type: Some("queue_enqueued"),
            target_entry_id: Some(entry_id.to_string()),
            order: Some(EntryOrder::OldestFirst),
            limit: Some(1),
            ..Default::default()
        })
        .await?
        .into_iter()
        .find_map(|record| match record {
            LaneRecord::QueueEnqueued(record) => Some(record.queue),
            _ => None,
        }))
}

pub(crate) struct PendingQueueMessage {
    pub kind: QueueKind,
    pub entry_id: String,
    pub message: AgentMessage,
}

/// Read uncancelled, decodable enqueues in delivery order.
pub(crate) async fn read_pending_queue(
    session: &Session,
    lane: &str,
) -> SessionResult<Vec<PendingQueueMessage>> {
    let diagnostics = RecoveryPhase::start("queue_rebuild");
    // Filter before cloning payloads. A single backend read also avoids
    // merging enqueue/cancel snapshots from different points in time.
    let records = session
        .find_records(&RecordQuery {
            lane: Some(lane.to_string()),
            record_type: Some("queue_enqueued"),
            pending_queue_only: true,
            order: Some(EntryOrder::OldestFirst),
            ..Default::default()
        })
        .await?;
    let selected = records.len();
    let mut pending = Vec::new();
    for record in records {
        let LaneRecord::QueueEnqueued(enqueued) = record else {
            continue;
        };
        if enqueued.active_prompt_attempt.is_some() {
            continue;
        }
        let Some(entry_id) = queue_target_entry_id(&enqueued.target) else {
            continue;
        };
        let Some(message) = queue_target_message(&enqueued.target) else {
            continue;
        };
        pending.push(PendingQueueMessage {
            kind: enqueued.queue,
            entry_id: entry_id.to_string(),
            message,
        });
    }
    diagnostics.finish(selected, pending.len());
    Ok(pending)
}

/// The target is the entry's flat JSON minus the storage-assigned fields.
/// Restore those fields with placeholders before deserializing the message.
pub(crate) fn queue_target_message(target: &JsonValue) -> Option<AgentMessage> {
    let mut object = target.as_object()?.clone();
    object.insert("seq".to_string(), JsonValue::from(0));
    object.insert("parentId".to_string(), JsonValue::Null);
    object.insert("timestamp".to_string(), JsonValue::from(0));
    let entry: Entry = serde_json::from_value(JsonValue::Object(object)).ok()?;
    match provisioned_from_entry(&entry).kind {
        ProvisionedKind::Message { message, .. } => Some(message),
        _ => None,
    }
}

pub(crate) fn queue_target_entry_id(target: &JsonValue) -> Option<&str> {
    target.get("id").and_then(|value| value.as_str())
}
