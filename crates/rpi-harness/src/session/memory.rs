//! Mirrors `packages/agent/src/harness/session/memory.ts` — the in-memory
//! `SessionStorage` + `SessionRepo` back-ends used as the primary test backend
//! and as the reference for the JSONL backend.
//!
//! ## Adaptation notes
//!
//! - **Sharing**: the [`SessionStorage`] trait is `&self`, so a storage handed
//!   out by the repo must be shareable. [`InMemorySessionStorage`] wraps its
//!   mutable state in `Arc<Inner>` and is `Clone` (a cheap Arc bump), so the
//!   repo stores values directly and returns clones — the Rust analog of TS
//!   handing the same `Session` instance to multiple callers.
//! - **Stamping**: TS `appendEntry`/`appendRecord` take provisioned/new shapes
//!   and stamp `seq`+`timestamp` inline before calling `applyMutation`. The
//!   Rust [`SessionStorage`] trait takes a fully-stamped [`Entry`]/[`LaneRecord`];
//!   this backend stamps them itself via the state's `next_sequence` + a
//!   [`Clock`], then delegates to [`SessionState::apply_mutation`]. The state's
//!   consecutive-seq invariant stays authoritative across backends.
//! - **At-most-one open op**: TS `InMemorySessionStorage.appendRecord` rejects a
//!   2nd `operation_started` on a lane that already has an open op (a
//!   storage-level precondition distinct from the reducer-level corruption
//!   check). We mirror that here via [`SessionState::find_open_operations`]
//!   `limit:1`. The reducer still flags two-open as corruption for *recovery*.
//! - **Defensive copies**: reads clone (TS `structuredClone`); the state stores
//!   owned `Entry`/`LaneRecord` so `clone()` is the defensive copy.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use crate::error::{SessionError, SessionResult};
use crate::session::state::{ApplyOutcome, SessionState};
use crate::session::types::{
    provisioned_into_entry, BranchBounds, Entry, EntryQuery, ForkOptions, HistoryCheckpoint,
    HistoryIdentity, HistoryReplacement, IdGenerator, LanePointer, LaneRecord, LogItem, LogOptions,
    OperationStartedRecord, ProvisionedEntry, RecordQuery, SessionCreateOptions, SessionMetadata,
    SessionMutation, SessionRepo, SessionStats, SessionStorage,
};

/// A simple shared id-generator producing stringified u64 counters — the
/// in-memory tests' deterministic generator. Production paths use uuidv7 via
/// the JSONL repo. Exposed so integration tests across the harness can share
/// one generator implementation.
#[derive(Debug, Default)]
pub struct CounterIdGenerator {
    n: Mutex<u64>,
}

impl CounterIdGenerator {
    pub fn new() -> Self {
        Self::default()
    }
}

impl IdGenerator for CounterIdGenerator {
    fn next(&self) -> String {
        let mut x = self.n.lock().expect("counter id generator not poisoned");
        *x += 1;
        format!("id-{x}")
    }
}

/// Wall-clock timestamp source — abstracted so tests can inject a fixed clock.
/// Production uses [`SystemClock`]; tests use [`FakeClock`] for deterministic
/// `timestamp` fields.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// Real system clock — `SystemTime::now().duration_since(UNIX_EPOCH)` as ms.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// Deterministic clock for tests — returns an incrementing ms counter.
#[derive(Debug, Default)]
pub struct FakeClock {
    ms: Mutex<i64>,
}

impl FakeClock {
    pub fn new() -> Self {
        Self { ms: Mutex::new(0) }
    }
}

impl Clock for FakeClock {
    fn now_ms(&self) -> i64 {
        let mut m = self.ms.lock().expect("fake clock not poisoned");
        *m += 1;
        *m
    }
}

/// Mutable inner state shared across clones of an [`InMemorySessionStorage`].
struct Inner {
    history: Mutex<HistoryState>,
    progress: Mutex<super::progress::ProgressState>,
    clock: Arc<dyn Clock>,
    /// Reserved for future auto-id generation (callers currently supply entry/
    /// record ids). Kept so the constructor signature matches the JSONL repo's
    /// uuidv7-backed storage and stays drop-in replaceable.
    #[allow(dead_code)]
    ids: Arc<dyn IdGenerator>,
}

/// Reducer state and replacement generation share one lock so a future
/// whole-history replacement cannot publish one without the other.
struct HistoryState {
    state: SessionState,
    generation: u64,
    checkpoint_published: bool,
    receipt_archive: Option<crate::durable::experimental_ledger::archive::ReceiptArchive>,
}

impl Inner {
    fn with_state<R>(
        &self,
        f: impl FnOnce(&mut SessionState) -> SessionResult<R>,
    ) -> SessionResult<R> {
        let mut history = self.history.lock().expect("history not poisoned");
        f(&mut history.state)
    }

    fn read_state<R>(&self, f: impl FnOnce(&SessionState) -> R) -> R {
        let history = self.history.lock().expect("history not poisoned");
        f(&history.state)
    }
}

/// In-memory `SessionStorage`. Owns the metadata + shared [`Inner`] and is
/// `Clone` (Arc bump), so the repo hands out clones and multiple holders share
/// the same durable state. Mirrors TS `InMemorySessionStorage`.
#[derive(Clone)]
pub struct InMemorySessionStorage {
    metadata: SessionMetadata,
    inner: Arc<Inner>,
}

impl InMemorySessionStorage {
    /// Build with a given metadata + clock + id generator. Production paths
    /// use [`SystemClock`] + uuidv7; tests inject deterministic doubles.
    pub fn new(
        metadata: SessionMetadata,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            metadata,
            inner: Arc::new(Inner {
                history: Mutex::new(HistoryState {
                    state: SessionState::new(),
                    generation: 0,
                    checkpoint_published: false,
                    receipt_archive: None,
                }),
                progress: Mutex::new(Default::default()),
                clock,
                ids,
            }),
        }
    }

    /// Return a defensive snapshot of the reducer state. Used by durable
    /// backends that persist the same session semantics in another store.
    pub fn snapshot_state(&self) -> SessionState {
        self.inner.read_state(Clone::clone)
    }

    pub fn replace_state(&self, state: SessionState) {
        self.inner
            .history
            .lock()
            .expect("history not poisoned")
            .state = state;
    }

    /// Restore an in-memory storage from a previously persisted reducer state.
    pub fn from_state(
        metadata: SessionMetadata,
        state: SessionState,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        Self {
            metadata,
            inner: Arc::new(Inner {
                history: Mutex::new(HistoryState {
                    state,
                    generation: 0,
                    checkpoint_published: false,
                    receipt_archive: None,
                }),
                progress: Mutex::new(Default::default()),
                clock,
                ids,
            }),
        }
    }

    fn append_entry_checked(
        &self,
        entry: ProvisionedEntry,
        lane: &str,
        expected: Option<u64>,
    ) -> SessionResult<Entry> {
        self.inner.with_state(|state| {
            if let Some(expected) = expected {
                state.check_revision(expected)?;
            }
            let parent_id = state.require_lane(lane)?;
            state.validate_unused_id(&entry.id)?;
            let seq = state.next_sequence();
            let timestamp = self.inner.clock.now_ms();
            let full = provisioned_into_entry(entry, seq, parent_id, timestamp);
            match state.apply_mutation(SessionMutation::Entry {
                seq,
                timestamp,
                lane: Some(lane.to_string()),
                entry: full,
            })? {
                ApplyOutcome::Entry(stamped) => Ok(stamped),
                _ => Err(SessionError::storage("append_entry did not persist")),
            }
        })
    }

    fn append_record_checked(
        &self,
        record: LaneRecord,
        expected: Option<u64>,
    ) -> SessionResult<LaneRecord> {
        let lane = record.lane().to_string();
        let is_operation_started = matches!(record, LaneRecord::OperationStarted(_));
        self.inner.with_state(|state| {
            if let Some(expected) = expected {
                state.check_revision(expected)?;
            }
            state.require_lane(&lane)?;
            state.validate_unused_id(record.id())?;
            if is_operation_started {
                if let Some(current) = state.find_open_operations(&lane, Some(1))?.first() {
                    return Err(SessionError::storage(format!(
                        "Lane {} already has an open operation {}",
                        lane, current.base.id
                    )));
                }
            }
            let seq = state.next_sequence();
            let timestamp = self.inner.clock.now_ms();
            let stamped = stamp_record(record, seq, lane, timestamp);
            match state.apply_mutation(SessionMutation::Record { record: stamped })? {
                ApplyOutcome::Record(stamped) => Ok(stamped),
                _ => Err(SessionError::storage("append_record did not persist")),
            }
        })
    }

    /// Fork from a source storage — mirrors TS `fork`. Applies the source
    /// state's [`SessionState::create_fork_mutations`] into a fresh backend.
    pub fn fork_from(
        &self,
        metadata: SessionMetadata,
        options: &ForkOptions,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        let forked = InMemorySessionStorage::new(metadata, clock, ids);
        let mutations = self
            .inner
            .read_state(|state| state.create_fork_mutations(options))?;
        forked.inner.with_state(|state| {
            for mutation in mutations {
                let _ = state.apply_mutation(mutation)?;
            }
            Ok(())
        })?;
        Ok(forked)
    }
}

#[async_trait]
impl SessionStorage for InMemorySessionStorage {
    async fn prune_completed_progress(&self) -> SessionResult<usize> {
        let completed = self
            .inner
            .with_state(|state| Ok(state.completed_progress_runs()))?;
        Ok(self
            .inner
            .progress
            .lock()
            .unwrap()
            .prune_completed(&completed))
    }

    async fn append_progress(
        &self,
        records: Vec<super::types::AssistantFrameRecord>,
    ) -> SessionResult<Vec<super::types::AssistantFrameRecord>> {
        self.inner.with_state(|state| {
            for record in &records {
                state.require_lane(&record.base.lane)?;
            }
            Ok(())
        })?;
        let mut progress = self.inner.progress.lock().unwrap();
        let records = progress.prepare(records, || self.inner.clock.now_ms())?;
        progress.apply(&records);
        Ok(records)
    }
    async fn read_progress(
        &self,
        run_id: &str,
    ) -> SessionResult<Vec<super::types::AssistantFrameRecord>> {
        Ok(self.inner.progress.lock().unwrap().read(run_id))
    }
    fn metadata(&self) -> SessionMetadata {
        self.metadata.clone()
    }

    fn is_ephemeral(&self) -> bool {
        true
    }

    async fn get_lanes(&self) -> SessionResult<Vec<LanePointer>> {
        Ok(self.inner.read_state(|state| state.get_lanes()))
    }

    async fn get_lane_leaf(&self, lane: &str) -> SessionResult<Option<Option<String>>> {
        self.inner.read_state(|state| state.require_lane(lane).map(Some))
    }

    async fn lane_branch(
        &self,
        lane: &str,
    ) -> SessionResult<crate::session::types::SessionLaneBranch> {
        self.inner.read_state(|state| state.lane_branch(lane))
    }

    async fn create_lane(&self, lane: &str, at: Option<&str>) -> SessionResult<()> {
        self.inner.with_state(|state| {
            state.validate_new_lane(lane)?;
            state.validate_target(at)?;
            let seq = state.next_sequence();
            state.apply_mutation(SessionMutation::Lane {
                seq,
                lane: lane.to_string(),
                leaf_id: at.map(|s| s.to_string()),
            })?;
            Ok(())
        })
    }

    async fn move_lane(&self, lane: &str, to: Option<&str>) -> SessionResult<()> {
        self.inner.with_state(|state| {
            state.require_lane(lane)?;
            state.validate_target(to)?;
            let seq = state.next_sequence();
            state.apply_mutation(SessionMutation::Lane {
                seq,
                lane: lane.to_string(),
                leaf_id: to.map(|s| s.to_string()),
            })?;
            Ok(())
        })
    }

    async fn append_queue_cancellations(
        &self,
        records: Vec<LaneRecord>,
    ) -> SessionResult<Vec<LaneRecord>> {
        self.inner.with_state(|state| {
            state.validate_queue_cancellations(&records)?;
            let mut committed = Vec::with_capacity(records.len());
            for record in records {
                let lane = record.lane().to_owned();
                let record = stamp_record(
                    record,
                    state.next_sequence(),
                    lane,
                    self.inner.clock.now_ms(),
                );
                if let ApplyOutcome::Record(record) =
                    state.apply_mutation(SessionMutation::Record { record })?
                {
                    committed.push(record);
                }
            }
            Ok(committed)
        })
    }

    async fn history_revision(&self) -> SessionResult<u64> {
        Ok(self.inner.read_state(SessionState::sequence))
    }

    async fn history_generation(&self) -> SessionResult<u64> {
        Ok(self
            .inner
            .history
            .lock()
            .expect("history not poisoned")
            .generation)
    }

    async fn history_identity(&self) -> SessionResult<HistoryIdentity> {
        let history = self.inner.history.lock().expect("history not poisoned");
        Ok(HistoryIdentity {
            revision: history.state.sequence(),
            generation: history.generation,
        })
    }

    async fn replace_history_if_revision_and_generation(
        &self,
        expected_revision: u64,
        expected_generation: u64,
        replacement: HistoryReplacement,
    ) -> SessionResult<HistoryIdentity> {
        let mut history = self.inner.history.lock().expect("history not poisoned");
        let actual_revision = history.state.sequence();
        if actual_revision != expected_revision || history.generation != expected_generation {
            return Err(SessionError::storage(format!(
                "history replacement identity conflict: expected revision {expected_revision}, generation {expected_generation}; actual revision {actual_revision}, generation {}",
                history.generation
            )));
        }
        let generation = history
            .generation
            .checked_add(1)
            .ok_or_else(|| SessionError::storage("history replacement generation exhausted"))?;
        let revision = replacement.state.sequence();
        history.state = replacement.state;
        history.generation = generation;
        history.checkpoint_published = false;
        history.receipt_archive = None;
        Ok(HistoryIdentity {
            revision,
            generation,
        })
    }

    async fn history_checkpoint(&self) -> SessionResult<Option<HistoryCheckpoint>> {
        let history = self.inner.history.lock().expect("history not poisoned");
        if !history.checkpoint_published {
            return Ok(None);
        }
        let checkpoint = HistoryCheckpoint::new(
            HistoryIdentity {
                revision: history.state.sequence(),
                generation: history.generation,
            },
            history.state.clone(),
        )?;
        let checkpoint = match &history.receipt_archive {
            Some(archive) => checkpoint.with_receipt_archive(archive.clone())?,
            None => checkpoint,
        };
        Ok(Some(checkpoint))
    }

    async fn replace_history_with_checkpoint_if_revision_and_generation(
        &self,
        expected_revision: u64,
        expected_generation: u64,
        checkpoint: HistoryCheckpoint,
    ) -> SessionResult<HistoryIdentity> {
        checkpoint.validate()?;
        if checkpoint.history_identity
            != (HistoryIdentity {
                revision: expected_revision,
                generation: expected_generation,
            })
        {
            return Err(SessionError::storage(
                "history checkpoint identity does not match replacement CAS",
            ));
        }
        let mut history = self.inner.history.lock().expect("history not poisoned");
        if history.state.sequence() != expected_revision
            || history.generation != expected_generation
        {
            return Err(SessionError::storage(format!(
                "history checkpoint identity conflict: expected revision {expected_revision}, generation {expected_generation}; actual revision {}, generation {}",
                history.state.sequence(), history.generation
            )));
        }
        let generation = history
            .generation
            .checked_add(1)
            .ok_or_else(|| SessionError::storage("history replacement generation exhausted"))?;
        history.state = checkpoint.state;
        history.generation = generation;
        history.checkpoint_published = true;
        history.receipt_archive = checkpoint.receipt_archive;
        Ok(HistoryIdentity {
            revision: expected_revision,
            generation,
        })
    }

    async fn append_entry_if_revision(
        &self,
        entry: ProvisionedEntry,
        lane: &str,
        expected: u64,
    ) -> SessionResult<Entry> {
        self.append_entry_checked(entry, lane, Some(expected))
    }

    async fn append_record_if_revision(
        &self,
        record: LaneRecord,
        expected: u64,
    ) -> SessionResult<LaneRecord> {
        self.append_record_checked(record, Some(expected))
    }

    async fn append_entry(&self, entry: ProvisionedEntry, lane: &str) -> SessionResult<Entry> {
        self.append_entry_checked(entry, lane, None)
    }

    async fn append_record(&self, record: LaneRecord) -> SessionResult<LaneRecord> {
        self.append_record_checked(record, None)
    }

    async fn message_summaries(
        &self,
        lane: &str,
        query: &crate::session::types::MessageSummaryQuery,
    ) -> SessionResult<crate::session::types::MessageSummaryPage> {
        self.inner
            .read_state(|state| state.message_summaries(lane, query))
    }
    async fn message_window(
        &self,
        lane: &str,
        query: &crate::session::types::MessageWindowQuery,
    ) -> SessionResult<crate::session::types::MessageWindowPage> {
        self.inner
            .read_state(|state| state.message_window(lane, query))
    }
    async fn get_entry(&self, id: &str) -> SessionResult<Option<Entry>> {
        Ok(self.inner.read_state(|state| state.get_entry(id).cloned()))
    }

    async fn find_entries(&self, query: &EntryQuery) -> SessionResult<Vec<Entry>> {
        self.inner.read_state(|state| state.find_entries(query))
    }

    async fn find_entries_on_branch(
        &self,
        query: &EntryQuery,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<Vec<Entry>> {
        self.inner
            .read_state(|state| state.find_entries_on_branch(query, bounds, start))
    }

    async fn context_on_branch(
        &self,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<crate::session::context::SessionContext> {
        self.inner
            .read_state(|state| state.context_on_branch(bounds, start))
    }

    async fn find_records(&self, query: &RecordQuery) -> SessionResult<Vec<LaneRecord>> {
        self.inner.read_state(|state| state.find_records(query))
    }

    async fn operation_counts(&self, lane: &str) -> SessionResult<BTreeMap<&'static str, u64>> {
        self.inner
            .read_state(|state| Ok(state.operation_counts(lane)))
    }

    async fn record_page(
        &self,
        query: &crate::session::types::RecordPageQuery,
    ) -> SessionResult<crate::session::types::RecordPage> {
        self.inner.read_state(|state| state.record_page(query))
    }

    async fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> SessionResult<Vec<OperationStartedRecord>> {
        self.inner
            .read_state(|state| state.find_open_operations(lane, limit))
    }

    async fn get_log(&self, options: &LogOptions) -> SessionResult<Vec<LogItem>> {
        self.inner.read_state(|state| state.get_log(options))
    }

    async fn get_name(&self) -> SessionResult<Option<String>> {
        Ok(self
            .inner
            .read_state(|state| state.get_name().map(|s| s.to_string())))
    }

    async fn set_name(&self, name: Option<&str>) -> SessionResult<()> {
        self.inner.with_state(|state| {
            let seq = state.next_sequence();
            state.apply_mutation(SessionMutation::FactName {
                seq,
                name: name.map(|s| s.to_string()),
            })?;
            Ok(())
        })
    }

    async fn get_label(&self, id: &str) -> SessionResult<Option<String>> {
        Ok(self
            .inner
            .read_state(|state| state.get_label(id).map(|s| s.to_string())))
    }

    async fn set_label(&self, id: &str, label: Option<&str>) -> SessionResult<()> {
        self.inner.with_state(|state| {
            state.validate_target(Some(id))?;
            let seq = state.next_sequence();
            state.apply_mutation(SessionMutation::FactLabel {
                seq,
                target_id: id.to_string(),
                label: label.map(|s| s.to_string()),
            })?;
            Ok(())
        })
    }

    async fn get_stats(&self) -> SessionResult<SessionStats> {
        Ok(self.inner.read_state(|state| state.get_stats().clone()))
    }
}

/// Stamp a record's `seq`/`lane`/`timestamp` fields. The caller-built record may
/// carry only the intent-level fields; this rebuilds it with the storage-assigned
/// [`RecordBase`] fields set. Mirrors TS `{ ...newRecord, seq, timestamp }`.
///
/// Shared by both in-memory and JSONL storage backends (each stamps `seq` +
/// `timestamp` from its own clock + state before persisting), hence `pub(crate)`.
pub(crate) fn stamp_record(
    record: LaneRecord,
    seq: u64,
    lane: String,
    timestamp: i64,
) -> LaneRecord {
    use crate::session::types::*;
    let stamp = |mut base: RecordBase| {
        base.seq = seq;
        base.lane = lane.clone();
        base.timestamp = timestamp;
        base
    };
    match record {
        LaneRecord::OperationStarted(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::OperationStarted(r)
        }
        LaneRecord::AbortRequested(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::AbortRequested(r)
        }
        LaneRecord::OperationFinished(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::OperationFinished(r)
        }
        LaneRecord::StepAttempt(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::StepAttempt(r)
        }
        LaneRecord::ToolStarted(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::ToolStarted(r)
        }
        LaneRecord::QueueEnqueued(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::QueueEnqueued(r)
        }
        LaneRecord::QueueCancelled(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::QueueCancelled(r)
        }
        LaneRecord::WriteDeferred(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::WriteDeferred(r)
        }
        LaneRecord::Usage(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::Usage(r)
        }
        LaneRecord::AssistantFrame(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::AssistantFrame(r)
        }
        LaneRecord::RetryPending(mut r) => {
            r.base = stamp(r.base);
            LaneRecord::RetryPending(r)
        }
    }
}

/// In-memory `SessionRepo`. Owns all sessions in a `HashMap` keyed by id and
/// hands out `Clone`d [`InMemorySessionStorage`] handles (Arc bumps). Mirrors
/// TS `InMemorySessionRepo`.
pub struct InMemorySessionRepo {
    sessions: Mutex<HashMap<String, InMemorySessionStorage>>,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
}

impl InMemorySessionRepo {
    pub fn new(clock: Arc<dyn Clock>, ids: Arc<dyn IdGenerator>) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            clock,
            ids,
        }
    }

    fn require_storage(&self, id: &str) -> SessionResult<InMemorySessionStorage> {
        let sessions = self.sessions.lock().expect("sessions not poisoned");
        sessions
            .get(id)
            .cloned()
            .ok_or_else(|| SessionError::not_found(format!("Session not found: {id}")))
    }
}

#[async_trait]
impl SessionRepo for InMemorySessionRepo {
    type Storage = InMemorySessionStorage;

    async fn create(&self, options: &SessionCreateOptions) -> SessionResult<Self::Storage> {
        let id = options.id.clone().unwrap_or_else(|| self.ids.next());
        let mut sessions = self.sessions.lock().expect("sessions not poisoned");
        if sessions.contains_key(&id) {
            return Err(SessionError::already_exists(format!(
                "Session already exists: {id}"
            )));
        }
        let metadata = SessionMetadata {
            id: id.clone(),
            created_at: self.clock.now_ms(),
            parent_session_id: options.parent_session_id.clone(),
        };
        let storage = InMemorySessionStorage::new(metadata, self.clock.clone(), self.ids.clone());
        sessions.insert(id, storage.clone());
        Ok(storage)
    }

    async fn open(&self, metadata: &SessionMetadata) -> SessionResult<Self::Storage> {
        self.require_storage(&metadata.id)
    }

    async fn list(&self) -> SessionResult<Vec<SessionMetadata>> {
        let sessions = self.sessions.lock().expect("sessions not poisoned");
        Ok(sessions.values().map(|s| s.metadata()).collect())
    }

    async fn delete(&self, metadata: &SessionMetadata) -> SessionResult<()> {
        let mut sessions = self.sessions.lock().expect("sessions not poisoned");
        sessions.remove(&metadata.id);
        Ok(())
    }

    async fn fork(
        &self,
        source: &SessionMetadata,
        options: &SessionCreateOptions,
        fork: &ForkOptions,
    ) -> SessionResult<Self::Storage> {
        let source_storage = self.require_storage(&source.id)?;
        let id = options.id.clone().unwrap_or_else(|| self.ids.next());
        let mut sessions = self.sessions.lock().expect("sessions not poisoned");
        if sessions.contains_key(&id) {
            return Err(SessionError::already_exists(format!(
                "Session already exists: {id}"
            )));
        }
        let metadata = SessionMetadata {
            id: id.clone(),
            created_at: self.clock.now_ms(),
            parent_session_id: options
                .parent_session_id
                .clone()
                .or_else(|| Some(source.id.clone())),
        };
        let forked =
            source_storage.fork_from(metadata, fork, self.clock.clone(), self.ids.clone())?;
        sessions.insert(id, forked.clone());
        Ok(forked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::types::{
        AssistantFrameOp, AssistantFrameRecord, EntryOrder, OperationIntent,
        OperationStartedRecord, ProvisionedKind, RecordBase,
    };

    fn counter_ids() -> Arc<dyn IdGenerator> {
        Arc::new(CounterIdGenerator::new())
    }

    fn fresh_storage() -> InMemorySessionStorage {
        InMemorySessionStorage::new(
            SessionMetadata {
                id: "s1".to_string(),
                created_at: 0,
                parent_session_id: None,
            },
            Arc::new(FakeClock::new()),
            counter_ids(),
        )
    }

    fn rec_base(id: &str, seq: u64, lane: &str) -> RecordBase {
        RecordBase {
            id: id.to_string(),
            seq,
            lane: lane.to_string(),
            timestamp: seq as i64,
        }
    }

    fn user_msg(text: &str) -> rpi_agent::message::AgentMessage {
        rpi_agent::message::AgentMessage::User(rpi_ai::types::UserMessage::new(text, 1))
    }

    #[tokio::test]
    async fn in_memory_context_projection_matches_branch_builder_and_is_independent() {
        let storage = fresh_storage();
        for (id, message) in [("e1", "old"), ("e2", "visible"), ("e3", "latest")] {
            storage
                .append_entry(
                    ProvisionedEntry {
                        id: id.into(),
                        kind: ProvisionedKind::Message {
                            message: user_msg(message),
                            terminate: None,
                        },
                    },
                    "main",
                )
                .await
                .unwrap();
        }
        let bounds = BranchBounds {
            stop_at_id: Some("e2".into()),
            ..Default::default()
        };
        let projected = storage.context_on_branch(&bounds, "e3").await.unwrap();
        let path = storage
            .find_entries_on_branch(
                &EntryQuery {
                    order: Some(EntryOrder::OldestFirst),
                    ..Default::default()
                },
                &bounds,
                "e3",
            )
            .await
            .unwrap();
        let expected = crate::session::context::build_session_context(&path, &Default::default());
        assert_eq!(projected.messages, expected.messages);
        assert_eq!(projected.thinking_level, expected.thinking_level);
        let mut modified = projected;
        modified.messages.clear();
        assert_eq!(
            storage
                .context_on_branch(&bounds, "e3")
                .await
                .unwrap()
                .messages
                .len(),
            expected.messages.len()
        );
    }

    #[tokio::test]
    async fn in_memory_replacement_preserves_progress_streams() {
        let storage = fresh_storage();
        let written = storage
            .append_progress(vec![AssistantFrameRecord {
                base: rec_base("progress", 0, "main"),
                run_id: "run-1".into(),
                stream_index: 0,
                op: AssistantFrameOp::Append,
                frame: Some(serde_json::json!({"text":"pending"})),
            }])
            .await
            .unwrap();
        let identity = storage.history_identity().await.unwrap();
        storage
            .replace_history_if_revision_and_generation(
                identity.revision,
                identity.generation,
                HistoryReplacement {
                    state: SessionState::new(),
                    canonical_mutations: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(storage.read_progress("run-1").await.unwrap(), written);
    }

    #[tokio::test]
    async fn in_memory_checkpoint_replacement_preserves_state_and_progress() {
        let storage = fresh_storage();
        storage
            .append_entry(
                ProvisionedEntry {
                    id: "checkpoint-entry".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("checkpoint"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();
        let written = storage
            .append_progress(vec![AssistantFrameRecord {
                base: rec_base("checkpoint-progress", 0, "main"),
                run_id: "checkpoint-run".into(),
                stream_index: 0,
                op: AssistantFrameOp::Append,
                frame: Some(serde_json::json!({"text":"pending"})),
            }])
            .await
            .unwrap();
        let state = storage.inner.read_state(Clone::clone);
        let checkpoint = state
            .history_checkpoint(HistoryIdentity {
                revision: 1,
                generation: 0,
            })
            .unwrap()
            .with_receipt_archive(
                crate::durable::experimental_ledger::archive::ReceiptArchive::empty(),
            )
            .unwrap();
        let published = storage
            .replace_history_with_checkpoint_if_revision_and_generation(1, 0, checkpoint)
            .await
            .unwrap();
        assert_eq!(
            published,
            HistoryIdentity {
                revision: 1,
                generation: 1
            }
        );
        assert!(storage
            .get_entry("checkpoint-entry")
            .await
            .unwrap()
            .is_some());
        let persisted = storage.history_checkpoint().await.unwrap().unwrap();
        assert!(persisted.receipt_archive.is_some());
        assert_eq!(
            storage.read_progress("checkpoint-run").await.unwrap(),
            written
        );
        let persisted = storage.history_checkpoint().await.unwrap().unwrap();
        assert_eq!(persisted.history_identity, published);
        assert!(persisted.receipt_archive.is_some());

        let stale = state
            .history_checkpoint(HistoryIdentity {
                revision: 1,
                generation: 0,
            })
            .unwrap()
            .with_receipt_archive(
                crate::durable::experimental_ledger::archive::ReceiptArchive::empty(),
            )
            .unwrap();
        assert!(storage
            .replace_history_with_checkpoint_if_revision_and_generation(1, 0, stale)
            .await
            .is_err());
        assert_eq!(storage.history_identity().await.unwrap(), published);
    }

    #[tokio::test]
    async fn in_memory_checkpoint_with_archive_round_trips() {
        let storage = fresh_storage();
        let checkpoint = SessionState::new()
            .history_checkpoint(HistoryIdentity {
                revision: 0,
                generation: 0,
            })
            .unwrap()
            .with_receipt_archive(
                crate::durable::experimental_ledger::archive::ReceiptArchive::empty(),
            )
            .unwrap();
        let published = storage
            .replace_history_with_checkpoint_if_revision_and_generation(0, 0, checkpoint)
            .await
            .unwrap();
        assert_eq!(
            published,
            HistoryIdentity {
                revision: 0,
                generation: 1,
            }
        );
        let persisted = storage.history_checkpoint().await.unwrap().unwrap();
        assert_eq!(persisted.history_identity, published);
        assert!(persisted.receipt_archive.is_some());
    }

    #[tokio::test]
    async fn in_memory_replacement_advances_generation_without_rewriting_sequence_authority() {
        let storage = fresh_storage();
        storage
            .append_entry(
                ProvisionedEntry {
                    id: "e1".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("before replacement"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();

        let identity = storage
            .replace_history_if_revision_and_generation(
                1,
                0,
                HistoryReplacement {
                    state: SessionState::new(),
                    canonical_mutations: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(identity.revision, 0);
        assert_eq!(identity.generation, 1);
        assert_eq!(
            storage.history_identity().await.unwrap(),
            HistoryIdentity {
                revision: 0,
                generation: 1
            }
        );
        assert_eq!(storage.history_revision().await.unwrap(), 0);
        assert_eq!(storage.history_generation().await.unwrap(), 1);
        assert!(storage.get_entry("e1").await.unwrap().is_none());

        let stale = storage
            .replace_history_if_revision_and_generation(
                1,
                0,
                HistoryReplacement {
                    state: SessionState::new(),
                    canonical_mutations: None,
                },
            )
            .await
            .unwrap_err();
        assert!(stale.to_string().contains("identity conflict"));
        assert_eq!(storage.history_generation().await.unwrap(), 1);
        assert_eq!(storage.history_revision().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn in_memory_roundtrip_entry_and_record() {
        let storage = fresh_storage();
        let entry = storage
            .append_entry(
                ProvisionedEntry {
                    id: "e1".to_string(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("hello"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .expect("append entry");
        assert_eq!(entry.id(), "e1");
        assert_eq!(entry.seq(), 1);
        assert_eq!(entry.parent_id(), None);

        let got = storage
            .get_entry("e1")
            .await
            .unwrap()
            .expect("entry exists");
        assert_eq!(got.id(), "e1");
    }

    #[tokio::test]
    async fn in_memory_rejects_second_open_operation() {
        let storage = fresh_storage();
        let started = LaneRecord::OperationStarted(OperationStartedRecord {
            base: rec_base("op-1", 0, "main"),
            source_leaf_id: None,
            intent: OperationIntent::Run {
                original_prompt: vec![],
                initial_messages: vec![],
                system_prompt_override: None,
                resume_data: None,
            },
        });
        storage.append_record(started).await.expect("first op");

        let second = LaneRecord::OperationStarted(OperationStartedRecord {
            base: rec_base("op-2", 0, "main"),
            source_leaf_id: None,
            intent: OperationIntent::Run {
                original_prompt: vec![],
                initial_messages: vec![],
                system_prompt_override: None,
                resume_data: None,
            },
        });
        let err = storage.append_record(second).await.unwrap_err();
        assert!(err.to_string().contains("already has an open operation"));
    }

    #[tokio::test]
    async fn in_memory_fork_branch_copies_entries() {
        let storage = fresh_storage();
        storage
            .append_entry(
                ProvisionedEntry {
                    id: "e1".to_string(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("hi"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();

        let forked = storage
            .fork_from(
                SessionMetadata {
                    id: "s2".to_string(),
                    created_at: 0,
                    parent_session_id: Some("s1".to_string()),
                },
                &ForkOptions::default(),
                Arc::new(FakeClock::new()),
                counter_ids(),
            )
            .expect("fork");
        let entries = forked.find_entries(&Default::default()).await.unwrap();
        assert!(entries.iter().any(|e| e.id() == "e1"));
    }
}
