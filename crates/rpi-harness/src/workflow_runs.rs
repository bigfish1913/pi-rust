//! Session-scoped **workflow-run registry** (issue #489, part A).
//!
//! Orchestrator-style extensions run multi-actor work (plans/dispatches) whose
//! lifecycle hosts want to render next to the transcript — the surface ZCode's
//! CLI projects as `snapshot.workflowRuns`. rpi has no first-class record for
//! those runs today, so embedding hosts re-derive them from `plan`/`dispatch`
//! tool-call rows in the transcript: fragile (a tool rename or late-streamed
//! args silently drops the run) and unable to express cancellation.
//!
//! This module is the primitive the owning extension can upsert into. It
//! deliberately owns **no execution**:
//!
//! - `upsert` replaces a record by `run_id` (whole-record replacement, like the
//!   conversation rows contract);
//! - `request_cancel` records **intent** only — the run owner drains it via
//!   `take_cancel_requests` and performs the actual stop, then upserts the
//!   terminal status;
//! - records are bounded (`MAX_RUNS`); the oldest *terminal* record is evicted
//!   first, never a live one.
//!
//! The registry is transport- and runtime-agnostic (`std::sync::Mutex`, no
//! async), so it can live on a session, a harness, or an extension host
//! context next to the other per-session state.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Upper bound on retained records (live runs are never evicted; terminal
/// records are dropped oldest-first once the bound is crossed).
pub const MAX_RUNS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Stopped,
}

impl WorkflowRunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            WorkflowRunStatus::Completed | WorkflowRunStatus::Failed | WorkflowRunStatus::Stopped
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowActorStatus {
    Running,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowActor {
    /// The child session this actor runs in (stable identity for drilldown).
    pub session_id: String,
    pub name: String,
    pub status: WorkflowActorStatus,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowRunRecord {
    pub run_id: String,
    pub title: String,
    pub status: WorkflowRunStatus,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
    #[serde(default)]
    pub actors: Vec<WorkflowActor>,
    /// Whether the owner promises to honour `request_cancel` for this run.
    #[serde(default)]
    pub cancellable: bool,
    /// Set by [`WorkflowRunRegistry::request_cancel`]; the owner may also clear
    /// it by upserting the terminal record.
    #[serde(default)]
    pub cancel_requested: bool,
}

#[derive(Default)]
struct RegistryInner {
    runs: BTreeMap<String, WorkflowRunRecord>,
    cancel_queue: Vec<String>,
}

/// See the module docs: a registry, not an executor.
#[derive(Default)]
pub struct WorkflowRunRegistry {
    inner: Mutex<RegistryInner>,
}

impl WorkflowRunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RegistryInner> {
        self.inner.lock().expect("workflow run registry poisoned")
    }

    /// Insert or replace the record for `record.run_id` (whole-record
    /// replacement). Evicts the oldest terminal record when over `MAX_RUNS`.
    pub fn upsert(&self, record: WorkflowRunRecord) {
        let mut inner = self.lock();
        inner.runs.insert(record.run_id.clone(), record);
        while inner.runs.len() > MAX_RUNS {
            let victim = inner
                .runs
                .iter()
                .filter(|(_, run)| run.status.is_terminal())
                .min_by_key(|(_, run)| (run.started_at, run.ended_at.unwrap_or(i64::MAX)))
                .map(|(id, _)| id.clone());
            match victim {
                Some(id) => {
                    inner.runs.remove(&id);
                }
                None => break, // all live: the bound yields to correctness
            }
        }
    }

    /// All records, ordered by `(started_at, run_id)` — stable for rendering.
    pub fn list(&self) -> Vec<WorkflowRunRecord> {
        let inner = self.lock();
        let mut runs: Vec<WorkflowRunRecord> = inner.runs.values().cloned().collect();
        runs.sort_by(|a, b| (a.started_at, &a.run_id).cmp(&(b.started_at, &b.run_id)));
        runs
    }

    pub fn get(&self, run_id: &str) -> Option<WorkflowRunRecord> {
        self.lock().runs.get(run_id).cloned()
    }

    /// Record a cancellation **intent** for `run_id`.
    ///
    /// Returns `false` (and changes nothing) when the run is unknown, not
    /// `cancellable`, already terminal, or already has a pending request.
    pub fn request_cancel(&self, run_id: &str) -> bool {
        let mut inner = self.lock();
        let Some(run) = inner.runs.get_mut(run_id) else {
            return false;
        };
        if !run.cancellable || run.status.is_terminal() || run.cancel_requested {
            return false;
        }
        run.cancel_requested = true;
        inner.cancel_queue.push(run_id.to_string());
        true
    }

    /// Drain pending cancellation intents (FIFO, deduplicated by construction).
    pub fn take_cancel_requests(&self) -> Vec<String> {
        std::mem::take(&mut self.lock().cancel_queue)
    }

    /// Drop a record (e.g. after the transcript row that backs it scrolled
    /// out of retention). Returns whether it existed.
    pub fn forget(&self, run_id: &str) -> bool {
        let mut inner = self.lock();
        let removed = inner.runs.remove(run_id).is_some();
        if removed {
            inner.cancel_queue.retain(|id| id != run_id);
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(run_id: &str, status: WorkflowRunStatus, started_at: i64) -> WorkflowRunRecord {
        WorkflowRunRecord {
            run_id: run_id.into(),
            title: format!("run {run_id}"),
            status,
            started_at,
            ended_at: status.is_terminal().then_some(started_at + 1),
            result_preview: None,
            actors: vec![WorkflowActor {
                session_id: format!("child-{run_id}"),
                name: "worker".into(),
                status: WorkflowActorStatus::Running,
            }],
            cancellable: true,
            cancel_requested: false,
        }
    }

    #[test]
    fn upsert_replaces_the_whole_record_and_list_is_stable() {
        let registry = WorkflowRunRegistry::new();
        registry.upsert(record("b", WorkflowRunStatus::Running, 20));
        registry.upsert(record("a", WorkflowRunStatus::Running, 10));
        assert_eq!(
            registry
                .list()
                .iter()
                .map(|r| r.run_id.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        registry.upsert(record("a", WorkflowRunStatus::Completed, 10));
        let a = registry.get("a").expect("record");
        assert_eq!(a.status, WorkflowRunStatus::Completed);
        assert!(a.ended_at.is_some());
    }

    #[test]
    fn cancel_is_intent_only_and_drains_once() {
        let registry = WorkflowRunRegistry::new();
        registry.upsert(record("r1", WorkflowRunStatus::Running, 1));
        assert!(registry.request_cancel("r1"));
        // 重复请求 = 幂等（false，不重复入队）
        assert!(!registry.request_cancel("r1"));
        assert_eq!(registry.take_cancel_requests(), vec!["r1".to_string()]);
        assert!(registry.take_cancel_requests().is_empty());
        assert!(registry.get("r1").expect("record").cancel_requested);
    }

    #[test]
    fn cancel_is_refused_for_unknown_non_cancellable_and_terminal_runs() {
        let registry = WorkflowRunRegistry::new();
        assert!(!registry.request_cancel("missing"));

        let mut not_cancellable = record("r2", WorkflowRunStatus::Running, 1);
        not_cancellable.cancellable = false;
        registry.upsert(not_cancellable);
        assert!(!registry.request_cancel("r2"));

        registry.upsert(record("r3", WorkflowRunStatus::Completed, 1));
        assert!(!registry.request_cancel("r3"));
        assert!(registry.take_cancel_requests().is_empty());
    }

    #[test]
    fn terminal_records_are_evicted_before_live_ones() {
        let registry = WorkflowRunRegistry::new();
        for i in 0..MAX_RUNS {
            registry.upsert(record(
                &format!("done-{i}"),
                WorkflowRunStatus::Completed,
                i as i64,
            ));
        }
        registry.upsert(record("live", WorkflowRunStatus::Running, -1));
        let runs = registry.list();
        assert_eq!(runs.len(), MAX_RUNS);
        assert!(runs.iter().any(|r| r.run_id == "live"));
        // 最早的终态记录被顶掉
        assert!(!runs.iter().any(|r| r.run_id == "done-0"));
    }

    #[test]
    fn forget_drops_the_record_and_its_pending_intent() {
        let registry = WorkflowRunRegistry::new();
        registry.upsert(record("r4", WorkflowRunStatus::Running, 1));
        assert!(registry.request_cancel("r4"));
        assert!(registry.forget("r4"));
        assert!(registry.get("r4").is_none());
        assert!(registry.take_cancel_requests().is_empty());
        assert!(!registry.forget("r4"));
    }
}
