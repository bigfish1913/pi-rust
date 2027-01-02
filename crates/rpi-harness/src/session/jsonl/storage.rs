//! Mirrors `packages/agent/src/harness/session/jsonl/storage.ts` — the durable
//! file-backed `SessionStorage`.
//!
//! ## Write path (single `tokio::Mutex<()>` tail chain)
//!
//! Each mutating method first reserves the shared tail, then dispatches an owner
//! that keeps that reservation while stamping, appending the JSONL line, and
//! applying the reducer. Dropping the caller's future cancels only its wait for
//! the result; the owner still completes the append and reducer commit. Reads
//! clone hot state or materialize selected cold history rows (defensive-copy
//! contract), never blocking on the tail. Old transient frame records retain
//! only file locations plus ID/sequence validation state, not decoded payloads.
//!
//! ## Load path + torn-tail recovery (plan §5.14)
//!
//! On `load`, the file is split into physical lines. Only a **syntax** error on
//! the **last** physical line is a recoverable *torn tail* (an unacknowledged
//! partial append): we atomically publish the valid prefix (`<dest>.tmp` then
//! rename) and proceed with the prefix's mutations. Any other error (a `schema`
//! error, or a syntax error on a non-last line) is hard corruption →
//! `SessionError::invalid_entry`. The per-destination rename is serialized by a
//! `tokio::Mutex<()>` on each storage handle (intra-handle; the repo additionally
//! guards cross-handle create races).
//!
//! ### Duplicate-seq recovery (divergent writers)
//!
//! Two writers appending to one JSONL diverge their `sequence` counters, which
//! used to make the whole session unopenable. `load` handles the following
//! cases:
//!
//! - **An exact stale seq** (`seq <= sequence`): a mutation identical to the
//!   already applied raw mutation is a duplicate and may be dropped.
//! - **A divergent stale seq**: same sequence with different content is
//!   corruption and is rejected without rewriting the source file.
//! - **A forward gap** (`seq > sequence + 1`): the other writer's counter was
//!   ahead. The counter is resynced up to the gap, leaving raw seqs untouched so
//!   future appends stay consistent with the file.
//!
//! An entry that no longer chains to the lane leaf (its parent was the other
//! writer's leaf) is re-parented onto the current leaf. When any duplicate was
//! dropped the file is atomically republished without it. The host additionally
//! takes an OS advisory lock per session (see `pi-cli`'s `claim_session_lock`)
//! so a second process is refused rather than allowed to write concurrently.
//!
//! ## Adaptation
//!
//! TS `appendEntr`/`appendRecord` take provisioned/new shapes and stamp inline;
//! the Rust [`SessionStorage`] trait takes a fully-stamped [`Entry`] / record is
//! *not* used here — this backend follows the in-memory one's convention of
//! stamping `seq`+`timestamp` itself (it owns the `SessionState`), so its
//! `append_entry` receives a [`ProvisionedEntry`] and stamps via the state +
//! a [`Clock`], then encodes the resulting full `Entry`.

use super::cold_frames::{preview, recovery_batch, ResidentState};
#[cfg(test)]
#[path = "storage_compat_tests.rs"]
mod compatibility_tests;
#[cfg(all(test, unix))]
#[path = "exclusive_create_tests.rs"]
mod exclusive_create_tests;
#[cfg(all(test, unix))]
#[path = "history_sync_tests.rs"]
mod history_sync_tests;
#[path = "startup_checkpoint.rs"]
pub(super) mod startup_checkpoint;
#[cfg(unix)]
#[cfg(test)]
#[path = "storage/startup_tests.rs"]
mod startup_tests;
#[path = "streaming.rs"]
mod streaming;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use super::digest::Sha256;
use async_trait::async_trait;
use tokio::sync::Mutex;

use rpi_tools::env::{FileContent, FileSystem, ReadFile, WriterLease};

use crate::error::{SessionError, SessionErrorCode, SessionResult};
use crate::session::jsonl::codec::{
    encode_header, encode_mutation, encode_mutation_into, history_checkpoint, metadata_from_header,
    parse_header, parse_mutation,
};
use crate::session::jsonl::errors::{file_result, invalid_file, JsonlDecodeErrorKind};
use crate::session::jsonl::types::{
    JsonlSessionMetadata, JsonlV4Header, HISTORY_CHECKPOINT_METADATA_KEY,
    HISTORY_GENERATION_METADATA_KEY,
};
use crate::session::memory::{stamp_record, Clock};
use crate::session::state::ApplyOutcome;
use crate::session::types::{
    provisioned_into_entry, BranchBounds, Entry, EntryQuery, ForkOptions, HistoryCheckpoint,
    HistoryIdentity, HistoryReplacement, IdGenerator, LanePointer, LaneRecord, LogItem, LogOptions,
    OperationStartedRecord, ProvisionedEntry, RecordQuery, RecoveryEntryCheck, SessionMetadata,
    SessionMutation, SessionStats, SessionStorage, TranscriptPage, TranscriptPageQuery,
};

/// Read-only native facts for startup preflight. No storage/file capability is
/// retained; values use the ordinary latest-wins SessionValues reducer.
#[derive(Debug, Clone)]
pub struct JsonlSessionFacts {
    pub metadata: JsonlSessionMetadata,
    pub values: crate::session::SessionValues,
}

/// Cheap physical identity of one replayed transcript generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReplaySourceIdentity {
    pub size: u64,
    pub mtime_ms: i64,
}

impl ReplaySourceIdentity {
    pub(super) fn matches(self, info: &rpi_tools::env::FileInfo) -> bool {
        self.size == info.size && self.mtime_ms == info.mtime_ms
    }
}

/// A fully replayed restore which has not yet acquired the writer lease.
/// Resource preflight can inspect its facts and reject safely; commit later
/// verifies the source, acquires the lease, and applies deferred repair.
pub struct PreparedJsonlRestore {
    storage: JsonlSessionStorage,
    facts: JsonlSessionFacts,
}

impl PreparedJsonlRestore {
    pub async fn facts(&self) -> SessionResult<JsonlSessionFacts> {
        Ok(self.facts.clone())
    }

    pub fn metadata(&self) -> JsonlSessionMetadata {
        self.facts.metadata.clone()
    }

    /// Publish using the ordinary stat fast path. Matching size/mtime is a
    /// heuristic: same-stamp rewrites/replacements may escape detection. Use
    /// `commit_strict` when exact replay-generation validation is required.
    pub async fn commit(self) -> SessionResult<JsonlSessionStorage> {
        self.commit_verified(false).await
    }

    /// Claim the writer lease, verify the full replay fingerprint once, then
    /// apply deferred repair. A matching stat never skips content verification.
    /// This does not protect against writers that ignore an already-held lease.
    pub async fn commit_strict(self) -> SessionResult<JsonlSessionStorage> {
        self.commit_verified(true).await
    }

    /// Reserve the writer before assembling runtime resources. If the replay
    /// went stale, discard it and release the lease so the caller can repeat
    /// read-only preflight. Any deferred repair still requires commit.
    pub async fn reserve_current_writer(self) -> SessionResult<Option<Self>> {
        self.storage.ensure_writer_lease().await?;
        let current = self.storage.loaded_history_matches(false).await?;
        Ok(current.then_some(self))
    }

    async fn commit_verified(self, strict: bool) -> SessionResult<JsonlSessionStorage> {
        let mut storage = self.storage;
        // Ownership precedes verification and deferred repair. Strict mode
        // always hashes once under the lease; ordinary mode may trust its stat
        // heuristic. Never move verification ahead of lease acquisition.
        // Timing-only phases; input/output are zero (not payload counts).
        let lease = crate::session::diagnostics::RecoveryPhase::start("prepared_writer_lease");
        storage.ensure_writer_lease().await?;
        lease.finish(0, 0);
        let verify = crate::session::diagnostics::RecoveryPhase::start("prepared_source_verify");
        if !storage.loaded_history_matches(strict).await? {
            return Err(SessionError::invalid_entry(
                "session history changed during restore preparation; reopen session",
            ));
        }
        verify.finish(0, 0);
        let repair = crate::session::diagnostics::RecoveryPhase::start("prepared_repair");
        storage.commit_pending_repair().await?;
        repair.finish(0, 0);
        storage.publish_preview().await;
        storage.publish_startup_checkpoint().await;
        Ok(storage)
    }
}

#[derive(Clone)]
pub(super) enum PendingRepair {
    Streaming {
        reader: Arc<dyn ReadFile>,
        spans: Vec<(u64, u64)>,
    },
    Eager {
        bytes: Vec<u8>,
    },
    AppendNewline {
        digest: Option<[u8; 32]>,
    },
}

/// Recovery policy is independent of cold payload residency. Both replay paths
/// must enforce it before returning; detached snapshots materialize afterwards.
#[derive(Clone, Copy)]
enum ReadPolicy {
    Restore,
    ReadOnly,
    /// Private, capability-free facts replay only; it never exports storage.
    FactsOnly,
    /// Full restore replay without lease acquisition or repair.
    PreparedRestore,
    ResourceTransitionStrict,
    SavedReadCold(std::time::Instant),
}

impl ReadPolicy {
    const SAVED_MUTATION_LIMIT: usize = 65_536;

    fn repairs(self) -> bool {
        matches!(self, Self::Restore)
    }

    fn defers_repairs(self) -> bool {
        matches!(self, Self::PreparedRestore)
    }

    /// Facts-only replay validates every row but must not retain frame
    /// locations: `facts()` returns metadata and values only, so a retained
    /// cold registry is allocated and dropped without ever being consulted.
    fn keeps_frame_locations(self) -> bool {
        !matches!(self, Self::FactsOnly)
    }

    fn strict(self) -> bool {
        matches!(
            self,
            Self::ResourceTransitionStrict | Self::SavedReadCold(_)
        )
    }

    fn check(self, mutations: usize) -> SessionResult<()> {
        if let Self::SavedReadCold(deadline) = self {
            saved_read::deadline(deadline)?;
            if mutations > Self::SAVED_MUTATION_LIMIT {
                return Err(SessionError::invalid_entry(
                    "saved read history mutation limit exceeded",
                ));
            }
        }
        Ok(())
    }
}

mod saved_read;
pub use saved_read::{SavedSessionReadData, SavedSessionReadQuery};

/// Durable file-backed `SessionStorage`. Mirrors TS `JsonlSessionStorage`.
///
/// Owns: the shared [`FileSystem`], the session [`JsonlSessionMetadata`] (with
/// its on-disk `path`), the in-memory [`SessionState`] mirror, a [`Clock`] for
/// timestamps, an [`IdGenerator`] reserved for auto-id (callers currently
/// supply ids), and a `tokio::Mutex<()>` tail serializing appends.
pub struct JsonlSessionStorage {
    fs: Arc<dyn FileSystem>,
    metadata: JsonlSessionMetadata,
    state: Arc<tokio::sync::Mutex<ResidentState>>,
    clock: Arc<dyn Clock>,
    /// Reserved for future auto-id generation (callers currently supply entry/
    /// record ids). Kept for parity with `InMemorySessionStorage`.
    #[allow(dead_code)]
    ids: Arc<dyn IdGenerator>,
    /// Serializes appends to this session's file (the TS `tail` Promise chain).
    /// Not `&self` across await points, so each mutating op holds it for its
    /// full duration.
    tail: Arc<Mutex<()>>,
    append: Arc<Mutex<Option<Box<dyn rpi_tools::env::AppendFile>>>>,
    /// Backend-owned writer capability. Memory/Faux filesystems return `None`
    /// and intentionally retain their local-only semantics.
    writer_lease: Arc<StdMutex<Option<Box<dyn WriterLease>>>>,
    /// Clones of one binding share a single in-flight backend acquisition.
    writer_lease_acquisition: Arc<Mutex<()>>,
    /// Once explicitly released, this storage binding is retired and may not
    /// silently reacquire a new lease. Reopen creates a fresh binding.
    writer_lease_revoked: Arc<AtomicBool>,
    needs_reconcile: Arc<std::sync::atomic::AtomicBool>,
    /// Set when a failed append cannot be rolled back safely or a replacement
    /// may have reached disk without advancing the live reducer.
    uncertain: Arc<AtomicBool>,
    /// Shared replacement generation for clones of one storage binding.
    generation: Arc<AtomicU64>,
    progress: super::progress::JsonlProgressStore,
    /// Exact loaded legacy history, including its header, before writable opt-in.
    legacy_history_digest: Arc<StdMutex<Option<[u8; 32]>>>,
    loaded_history_digest: Arc<StdMutex<Option<[u8; 32]>>>,
    /// Stat hint for the replayed generation, not a content identity. Ordinary
    /// commits may skip the digest; strict commits always verify the digest.
    /// Any detected size/mtime difference falls back to the digest.
    loaded_history_identity: Arc<StdMutex<Option<ReplaySourceIdentity>>>,
    pending_repair: Arc<StdMutex<Option<PendingRepair>>>,
    startup_checkpoint: Option<startup_checkpoint::Update>,
    preview_source: Arc<StdMutex<Option<preview::Source>>>,
}

impl Clone for JsonlSessionStorage {
    fn clone(&self) -> Self {
        Self {
            fs: self.fs.clone(),
            metadata: self.metadata.clone(),
            state: self.state.clone(),
            clock: self.clock.clone(),
            ids: self.ids.clone(),
            tail: self.tail.clone(),
            append: self.append.clone(),
            writer_lease: self.writer_lease.clone(),
            writer_lease_acquisition: self.writer_lease_acquisition.clone(),
            writer_lease_revoked: self.writer_lease_revoked.clone(),
            needs_reconcile: self.needs_reconcile.clone(),
            uncertain: self.uncertain.clone(),
            generation: self.generation.clone(),
            progress: self.progress.clone(),
            legacy_history_digest: self.legacy_history_digest.clone(),
            loaded_history_digest: self.loaded_history_digest.clone(),
            loaded_history_identity: self.loaded_history_identity.clone(),
            pending_repair: self.pending_repair.clone(),
            startup_checkpoint: None,
            preview_source: self.preview_source.clone(),
        }
    }
}

impl JsonlSessionStorage {
    /// Replace the append handle. Test-only: lets a probe make the backend
    /// refuse or tear a write without a real disk fault.
    #[cfg(test)]
    pub fn install_append_handle(&self, handle: Box<dyn rpi_tools::env::AppendFile>) {
        // The handle can only be swapped while nothing is writing, which is
        // always true at the point a probe installs one.
        let mut slot = self
            .append
            .try_lock()
            .expect("install_append_handle requires an idle append slot");
        *slot = Some(handle);
    }

    /// Detached owner: cancellation of a caller cannot skip append + reducer commit.
    async fn run_owned<T, F, Fut>(&self, op: F) -> SessionResult<T>
    where
        T: Send + 'static,
        F: FnOnce(JsonlSessionStorage) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = SessionResult<T>> + Send + 'static,
    {
        let reservation = self.tail.clone().lock_owned().await;
        let worker = self.clone();
        tokio::spawn(async move {
            let _reservation = reservation;
            if let Err(error) = worker.ensure_writer_lease().await {
                return Err(error);
            }
            if let Err(error) = worker.reconcile_if_needed().await {
                return Err(error);
            }
            let result = op(worker.clone()).await;
            if result.is_ok() {
                worker.publish_preview().await;
            } else {
                // A failed reducer commit cannot publish newly written bytes.
                let mut source = worker.preview_source.lock().unwrap();
                if source.as_ref().is_some_and(|source| !source.attempted) {
                    *source = None;
                }
            }
            result
        })
        .await
        .map_err(|e| SessionError::storage(format!("JSONL mutation task failed: {e}")))?
    }

    /// Build a storage over an already-initialized file (header written).
    /// Mirrors TS `new JsonlSessionStorage(fs, metadata)`.
    pub fn new(
        fs: Arc<dyn FileSystem>,
        metadata: JsonlSessionMetadata,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> Self {
        let generation = metadata.history_generation();
        Self {
            progress: super::progress::JsonlProgressStore::new(
                fs.clone(),
                &metadata.path,
                &metadata.id,
                clock.clone(),
            ),
            fs,
            metadata,
            state: Arc::new(tokio::sync::Mutex::new(ResidentState::default())),
            clock,
            ids,
            tail: Arc::new(Mutex::new(())),
            append: Arc::new(Mutex::new(None)),
            writer_lease: Arc::new(StdMutex::new(None)),
            writer_lease_acquisition: Arc::new(Mutex::new(())),
            writer_lease_revoked: Arc::new(AtomicBool::new(false)),
            needs_reconcile: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            uncertain: Arc::new(AtomicBool::new(false)),
            generation: Arc::new(AtomicU64::new(generation)),
            legacy_history_digest: Arc::new(StdMutex::new(None)),
            loaded_history_digest: Arc::new(StdMutex::new(None)),
            loaded_history_identity: Arc::new(StdMutex::new(None)),
            pending_repair: Arc::new(StdMutex::new(None)),
            startup_checkpoint: None,
            preview_source: Arc::new(StdMutex::new(None)),
        }
    }

    /// Acquire the storage-level writer lease for this journal.
    ///
    /// Read-only loads deliberately do not claim ownership. The first mutating
    /// operation also calls this method, so callers that forget the explicit
    /// open-time step still fail closed on a real OS backend. Backends without
    /// a lease primitive return `None` and retain their existing local-only
    /// semantics.
    pub async fn acquire_writer_lease(&self) -> SessionResult<()> {
        if self.writer_lease_held() {
            return Ok(());
        }
        let ensure_not_revoked = || {
            if self.writer_lease_revoked.load(Ordering::Acquire) {
                return Err(SessionError::storage(
                    "JSONL storage writer lease has been released; reopen the session",
                ));
            }
            Ok(())
        };
        let _acquisition = self.writer_lease_acquisition.lock().await;
        ensure_not_revoked()?;
        if self
            .writer_lease
            .lock()
            .map_err(|_| SessionError::storage("JSONL writer lease lock poisoned"))?
            .is_some()
        {
            return Ok(());
        }
        self.check_writer_session_exists().await?;
        let lease = file_result(
            self.fs.try_acquire_writer_lease(&self.metadata.path).await,
            &format!("Failed to acquire writer lease for {}", self.metadata.path),
        )?;
        // Deletion can finish between the existence probe and acquisition.
        // A loaded storage must never recreate a deleted session by appending.
        if lease.is_some() {
            if let Err(error) = self.check_writer_session_exists().await {
                if error.code == crate::error::SessionErrorCode::NotFound {
                    let lock_path = format!("{}.lock", self.metadata.path);
                    file_result(
                        self.fs.remove(&lock_path, false, true, None).await,
                        "remove writer lease for a deleted session",
                    )?;
                }
                return Err(error);
            }
        }
        let mut held = self
            .writer_lease
            .lock()
            .map_err(|_| SessionError::storage("JSONL writer lease lock poisoned"))?;
        // Retirement may have completed while the backend was acquiring the
        // lease. Drop that capability instead of publishing it to a retired binding.
        ensure_not_revoked()?;
        *held = lease;
        Ok(())
    }

    async fn check_writer_session_exists(&self) -> SessionResult<()> {
        let path = &self.metadata.path;
        if !file_result(
            self.fs.exists(path, None).await,
            "Check session before acquiring writer lease",
        )? {
            return Err(SessionError::not_found(format!(
                "Session not found: {path}"
            )));
        }
        Ok(())
    }

    /// Retire this storage binding and release its OS lease. A retired handle
    /// cannot reacquire ownership; reopening produces the next binding.
    pub fn release_writer_lease(&self) {
        self.writer_lease_revoked.store(true, Ordering::Release);
        if let Ok(mut held) = self.writer_lease.lock() {
            held.take();
        }
    }

    async fn ensure_writer_lease(&self) -> SessionResult<()> {
        if self.uncertain.load(Ordering::Acquire) {
            return Err(SessionError::storage(format!(
                "Session {} has an unsettled append or replacement; reopen it before writing",
                self.metadata.path
            )));
        }
        self.acquire_writer_lease().await?;
        let verification = {
            let held = self
                .writer_lease
                .lock()
                .map_err(|_| SessionError::storage("JSONL writer lease lock poisoned"))?;
            held.as_ref().map(|lease| lease.verify_fence()).transpose()
        };
        if let Err(error) = verification {
            // A changed or unreadable fence invalidates this binding. Do not
            // retain a capability that might still reach a stale inode.
            self.writer_lease_revoked.store(true, Ordering::Release);
            if let Ok(mut held) = self.writer_lease.lock() {
                held.take();
            }
            return file_result(
                Err(error),
                &format!("Failed to verify writer lease for {}", self.metadata.path),
            );
        }
        Ok(())
    }

    /// Create a new session file: write the header, then build a storage over
    /// it. Mirrors TS `JsonlSessionStorage.create`.
    pub async fn create(
        fs: Arc<dyn FileSystem>,
        path: &str,
        header: JsonlV4Header,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        Self::create_inner(fs, path, header, clock, ids, false).await
    }

    /// Exclusively create a new native history and progress companion. Existing
    /// files (including symlinks/orphans) are never overwritten. Requires a real
    /// writer lease, atomic create support and strict file/parent synchronization.
    ///
    /// Initialization remains owned if the caller drops its wait. A failure may
    /// leave partial new files for explicit inspection; it never deletes files,
    /// falls back to legacy truncating creation, or silently adopts an orphan.
    pub async fn create_new(
        fs: Arc<dyn FileSystem>,
        path: &str,
        header: JsonlV4Header,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        let path = path.to_owned();
        tokio::spawn(async move { Self::create_inner(fs, &path, header, clock, ids, true).await })
            .await
            .map_err(|_| SessionError::storage("exclusive Session creation task stopped"))?
    }

    async fn create_inner(
        fs: Arc<dyn FileSystem>,
        path: &str,
        mut header: JsonlV4Header,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        exclusive: bool,
    ) -> SessionResult<Self> {
        header.progress_format = Some(super::progress::FORMAT.into());
        // Claim ownership before creating either the history or its progress
        // companion. A competing writer must not observe a partially-created
        // session after the lease check fails.
        let lease = file_result(
            fs.try_acquire_writer_lease(path).await,
            &format!("Failed to acquire writer lease for {path}"),
        )?;
        if exclusive && lease.is_none() {
            return Err(SessionError::storage(
                "exclusive Session creation requires a writer lease",
            ));
        }
        let progress =
            super::progress::JsonlProgressStore::new(fs.clone(), path, &header.id, clock.clone());
        let encoded_header = encode_header(&header);
        if exclusive {
            // Claim an EMPTY primary path before touching the companion. Do
            // not advertise a readable header until exclusive companion creation
            // succeeds: even an orphan with the same Session ID must not become
            // authoritative merely because a failed create left a new header.
            file_result(
                fs.write_new_file(path, FileContent::Bytes(Vec::new()), None)
                    .await,
                &format!("Failed to exclusively initialize session {path}"),
            )?;
            progress.initialize_new().await?;
            file_result(
                fs.append_file(path, FileContent::Text(encoded_header.clone()), None)
                    .await,
                &format!("Failed to publish new session header {path}"),
            )?;
            file_result(
                fs.sync_file_and_parent(path, None).await,
                &format!("Failed to strictly sync initialized session {path}"),
            )?;
        } else {
            progress.initialize().await?;
            file_result(
                fs.write_file(path, FileContent::Text(encoded_header.clone()), None)
                    .await,
                &format!("Failed to initialize session {path}"),
            )?;
            file_result(
                fs.sync_file(path, false, None).await,
                &format!("Failed to sync initialized session {path}"),
            )?;
            let absolute = file_result(
                fs.absolute_path(path, None).await,
                &format!("Failed to resolve initialized session {path}"),
            )?;
            if let Some(parent) = absolute.parent() {
                file_result(
                    fs.sync_directory(&parent.to_string_lossy(), None).await,
                    &format!("Failed to sync initialized session directory {path}"),
                )?;
            }
        }
        let info = file_result(
            fs.file_info(path, None).await,
            &format!("Failed to read session metadata {path}"),
        )?;
        let metadata = metadata_from_header(&header, path, info.mtime_ms);
        let mut storage = Self::new(fs, metadata, clock, ids);
        storage.progress = progress;
        if let Some(lease) = lease {
            storage
                .writer_lease
                .lock()
                .map_err(|_| SessionError::storage("JSONL writer lease lock poisoned"))?
                .replace(lease);
        }
        if storage.writer_lease_held() {
            if let Some(path) = preview::native_path(storage.fs.as_ref(), path) {
                let source = tokio::task::spawn_blocking(move || {
                    preview::Source::created(path, encoded_header.as_bytes())
                })
                .await
                .ok()
                .flatten();
                *storage.preview_source.lock().unwrap() = source;
                storage.publish_preview().await;
            }
        }
        Ok(storage)
    }

    /// Load + replay an existing session file, repairing a torn tail if the
    /// last physical line is a syntax error. Mirrors TS `JsonlSessionStorage.load`.
    pub async fn load(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        Self::load_impl(fs, path, clock, ids, ReadPolicy::Restore).await
    }

    /// Read the native recent transcript for the given project without replay,
    /// writer ownership, or disk changes. An absent or stale index is a miss.
    pub fn read_preview(
        root: &std::path::Path,
        cwd: &std::path::Path,
        id: &str,
    ) -> std::io::Result<(Vec<Entry>, bool)> {
        preview::read(root, cwd, id)
    }

    async fn publish_startup_checkpoint(&mut self) {
        let Some(update) = self.startup_checkpoint.take() else {
            return;
        };
        if !self.writer_lease_held() || !update.should_publish() {
            return;
        }
        let phase = crate::session::diagnostics::RecoveryPhase::start("startup_checkpoint_publish");
        let image = self.state.lock().await.startup_image();
        if let Some(image) = image {
            startup_checkpoint::publish(&self.fs, &self.metadata.path, update.boundary, image)
                .await;
        }
        phase.finish(update.boundary.lines, 0);
    }

    async fn publish_preview(&self) {
        let source = self.preview_source.lock().unwrap().clone();
        let Some(source) = source.filter(|source| !source.attempted) else {
            return;
        };
        if !self.writer_lease_held() {
            return;
        }
        if let Some(current) = self.preview_source.lock().unwrap().as_mut() {
            // An unchanged generation needs at most one attempt. A future
            // append or reopen gets a fresh publication opportunity.
            current.attempted = true;
        }
        let Some(index) = self
            .state
            .lock()
            .await
            .preview_index(&self.metadata.id, &source)
        else {
            return;
        };
        // Keep the writer lease through the rename, including when a binding
        // is released concurrently with a publication.
        let storage = self.clone();
        let published = tokio::task::spawn_blocking(move || {
            let held = storage.writer_lease.lock().unwrap();
            if held.is_some() && !storage.writer_lease_revoked.load(Ordering::Acquire) {
                source.publish(index).ok()
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten();
        if let Some(source) = published {
            *self.preview_source.lock().unwrap() = Some(source);
        } else {
            tracing::debug!("session preview unavailable after publication attempt");
        }
    }

    /// Fork reads never repair their source. Use the ordinary cold replay and
    /// recoverable-tail snapshot semantics, but retain no source writer action.
    pub(super) async fn load_fork_snapshot(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        Self::load_impl(fs, path, clock, ids, ReadPolicy::ReadOnly).await
    }

    /// Replay through the canonical native decoder/reducer without repairing,
    /// appending, claiming a writer, or creating any file. Recoverable tails and
    /// exact duplicate sequences are ignored in memory, as on normal restore.
    /// The returned snapshot cannot write to the original transcript.
    pub async fn read_snapshot(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<crate::session::memory::InMemorySessionStorage> {
        let storage =
            Self::load_impl(fs, path, clock.clone(), ids.clone(), ReadPolicy::ReadOnly).await?;
        let state = std::mem::take(&mut *storage.state.lock().await)
            .into_detached()
            .await?;
        Ok(crate::session::memory::InMemorySessionStorage::from_state(
            storage.metadata.to_base(),
            state,
            clock,
            ids,
        ))
    }

    /// Inspect metadata and session values without repairs, writer ownership or
    /// historical frame hydration. Cold replay is independent of repair policy;
    /// readerless filesystems retain their normal eager fallback.
    pub async fn read_facts(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<JsonlSessionFacts> {
        Self::load_impl(fs, path, clock, ids, ReadPolicy::FactsOnly)
            .await?
            .facts()
            .await
    }

    /// Replay a restore without claiming ownership or repairing the source.
    pub async fn prepare_restore(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<PreparedJsonlRestore> {
        let storage = Self::load_impl(fs, path, clock, ids, ReadPolicy::PreparedRestore).await?;
        let facts = storage.facts().await?;
        Ok(PreparedJsonlRestore { storage, facts })
    }

    /// Strict nonrepairing transition open. Caller must own the canonical writer
    /// lock before using the returned handle for writes. Preflight may inspect
    /// it without ownership, but must discard the handle afterwards.
    pub async fn load_for_resource_transition(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        let storage =
            Self::load_impl(fs, path, clock, ids, ReadPolicy::ResourceTransitionStrict).await?;
        storage.require_resource_transition_idle().await?;
        Ok(storage)
    }

    /// Prove native history/progress idle without repair or historical payload
    /// materialization. The caller still owns writer/application authorization.
    pub async fn require_resource_transition_idle(&self) -> SessionResult<()> {
        if !self.progress.required {
            return Err(SessionError::invalid_entry("resource transition requires native durable progress; reopen the original configuration first"));
        }
        let state = self.state.lock().await;
        for lane in state.get_lanes() {
            if !state.find_open_operations(&lane.lane, Some(1))?.is_empty() {
                return Err(SessionError::invalid_entry(
                    "resource transition rejects pending native execution",
                ));
            }
        }
        drop(state);
        self.progress.require_idle_without_repair().await?;
        let session = crate::session::Session::new(Arc::new(self.clone()), None);
        crate::runtime::SessionRuntime::new(session)
            .require_resource_transition_idle()
            .await
            .map_err(|error| SessionError::invalid_entry(error.message))
    }

    /// Read-only transition facts retain no storage or file capability.
    pub async fn read_resource_transition_facts(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<JsonlSessionFacts> {
        Self::load_for_resource_transition(fs, path, clock, ids)
            .await?
            .facts()
            .await
    }

    async fn facts(&self) -> SessionResult<JsonlSessionFacts> {
        let plan = self.state.lock().await.entry_plan(
            &EntryQuery {
                entry_type: Some("custom"),
                custom_type: Some(crate::session::values::VALUE_CUSTOM_TYPE.to_string()),
                order: Some(crate::session::types::EntryOrder::OldestFirst),
                ..Default::default()
            },
            None,
        )?;
        let entries = plan.read().await?;
        Ok(JsonlSessionFacts {
            metadata: self.metadata.clone(),
            values: crate::session::SessionValues::from_entries(&entries),
        })
    }

    /// Record the physical generation the replay describes. `size` must be the
    /// number of bytes the replay actually consumed (and the stat must be the
    /// one taken when that read started), otherwise a concurrent append would
    /// make the identity describe a newer generation than the replayed bytes and
    /// the stat fast path would accept a stale replay.
    ///
    /// Only the deferred prepared path records it; every other policy either
    /// repairs immediately or never commits repair. An unknown mtime (0, from a
    /// filesystem that cannot report one) is never recorded: a stat that always
    /// compares equal must not be able to disable the digest.
    fn record_replay_identity(&mut self, info: &rpi_tools::env::FileInfo, replayed_bytes: u64) {
        if info.size != replayed_bytes || info.mtime_ms == 0 {
            return;
        }
        if let Ok(mut slot) = self.loaded_history_identity.lock() {
            *slot = Some(ReplaySourceIdentity {
                size: info.size,
                mtime_ms: info.mtime_ms,
            });
        }
    }

    async fn loaded_history_matches(&self, strict: bool) -> SessionResult<bool> {
        let identity = if strict {
            None
        } else {
            *self
                .loaded_history_identity
                .lock()
                .map_err(|_| SessionError::storage("session history identity lock poisoned"))?
        };
        if let Some(identity) = identity {
            let info = file_result(
                self.fs.file_info(&self.metadata.path, None).await,
                "stat prepared session history verifier",
            )?;
            // Heuristic only: same-length rewrites or atomic replacements may
            // preserve even a nonzero mtime. Strict mode bypasses this shortcut;
            // unknown mtime (0) also always falls back to the digest.
            if identity.matches(&info) && identity.mtime_ms != 0 {
                return Ok(true);
            }
        }
        let expected = self
            .loaded_history_digest
            .lock()
            .map_err(|_| SessionError::storage("session history digest lock poisoned"))?
            .ok_or_else(|| SessionError::storage("prepared restore has no source fingerprint"))?;
        let actual = if let Some(reader) = file_result(
            self.fs.open_read_file(&self.metadata.path).await,
            "open prepared session history verifier",
        )? {
            if let Some(length) = file_result(
                reader.byte_len().await,
                "stat prepared session history verifier",
            )? {
                streaming::hash_reader(&reader, length).await?
            } else {
                Sha256::digest(file_result(
                    reader.read_all().await,
                    "read prepared session history verifier",
                )?)
            }
        } else {
            Sha256::digest(
                file_result(
                    self.fs.read_text_file(&self.metadata.path, None).await,
                    "read prepared session history verifier",
                )?
                .as_bytes(),
            )
        };
        Ok(actual == expected)
    }

    async fn commit_pending_repair(&mut self) -> SessionResult<()> {
        let pending = self
            .pending_repair
            .lock()
            .map_err(|_| SessionError::storage("session repair lock poisoned"))?
            .take();
        let Some(pending) = pending else {
            return Ok(());
        };
        self.ensure_writer_lease().await?;
        self.commit_pending_repair_impl(pending).await
    }

    async fn load_impl(
        fs: Arc<dyn FileSystem>,
        path: &str,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        policy: ReadPolicy,
    ) -> SessionResult<Self> {
        policy.check(0)?;
        let repair = policy.repairs();
        let defer_repair = policy.defers_repairs();
        let strict = policy.strict();
        let read_diagnostics = crate::session::diagnostics::RecoveryPhase::start("history_read");
        // Stat before the read: the identity must describe the generation the
        // replay consumes, so a later stat (after an append) cannot be used.
        let info_before_read = if defer_repair {
            Some(file_result(
                fs.file_info(path, None).await,
                "stat session history",
            )?)
        } else {
            None
        };
        let reader = file_result(fs.open_read_file(path).await, "open session history reader")?;
        policy.check(0)?;
        if let Some(source) = &reader {
            if let Some(length) =
                file_result(source.byte_len().await, "stat session history reader")?
            {
                let mut storage =
                    Self::load_streaming(fs, path, clock, ids, source.clone(), length, policy)
                        .await?;
                if let Some(info) = &info_before_read {
                    storage.record_replay_identity(info, length);
                }
                return Ok(storage);
            }
        }
        // Compatibility only: custom readers without byte_len (or filesystems
        // without a stable reader) retain the historical eager text path.
        policy.check(0)?;
        let content = if let Some(reader) = &reader {
            let bytes = file_result(reader.read_all().await, "read session history")?;
            String::from_utf8(bytes)
                .map_err(|_| SessionError::invalid_entry("invalid session UTF-8"))?
        } else {
            file_result(
                fs.read_text_file(path, None).await,
                &format!("Failed to read session {path}"),
            )?
        };
        policy.check(0)?;
        // Count physical mutations, not sequence values (which may have gaps).
        // Bound the preflight itself and reject before allocating the line index.
        if matches!(policy, ReadPolicy::SavedReadCold(_)) {
            policy.check(
                content
                    .split_terminator('\n')
                    .skip(1)
                    .take(ReadPolicy::SAVED_MUTATION_LIMIT + 1)
                    .count(),
            )?;
        }
        // Strict readers never normalize/recover history, including a missing LF.
        if strict && !content.ends_with('\n') {
            return Err(SessionError::invalid_entry(
                "resource transition requires complete unrecovered history",
            ));
        }
        // Only legacy assistant frames may retain locations on this eager
        // path. A read_all-only reader is not a cold-payload capability. Probe
        // ranges explicitly, treating only NotSupported as absence: real I/O
        // failures must still fail load rather than silently changing modes.
        let frame_reader = if let Some(source) = &reader {
            match source.read_range(0, 0).await {
                Ok(_) => Some(source.clone()),
                Err(error) if error.code == rpi_tools::FileErrorCode::NotSupported => None,
                Err(error) => return file_result(Err(error), "probe legacy history ranges"),
            }
        } else {
            None
        };
        read_diagnostics.finish(content.len(), content.len());
        let replay_diagnostics =
            crate::session::diagnostics::RecoveryPhase::start("history_replay");
        // TS: content.split("\n"); drop trailing "" from the final "\n".
        let mut physical_lines: Vec<&str> = content.split('\n').collect();
        if physical_lines.last() == Some(&"") {
            physical_lines.pop();
        }
        if physical_lines.is_empty() || physical_lines[0].is_empty() {
            return Err(invalid_file(path, 1, &"is missing a header".to_string()));
        }
        let header = parse_header(physical_lines[0]).map_err(|e| invalid_file(path, 1, &e))?;
        if header.progress_format.is_some()
            && !file_result(
                fs.exists(&format!("{path}.progress.jsonl"), None).await,
                "check required progress companion",
            )?
        {
            return Err(SessionError::invalid_entry("required progress companion is missing; restore the complete session, not only its history"));
        }
        let info = file_result(
            fs.file_info(path, None).await,
            &format!("Failed to read session metadata {path}"),
        )?;
        let metadata = metadata_from_header(&header, path, info.mtime_ms);
        let mut storage = Self::new(fs.clone(), metadata, clock, ids);
        // A leftover sibling is never authoritative: the destination remains
        // the committed publication. On a normal writable reopen, claim the
        // lease before removing the stale staging artifact; read-only and
        // strict inspection paths leave it untouched for an owner to recover.
        if repair {
            let staged_path = format!("{path}.tmp");
            if file_result(
                fs.exists(&staged_path, None).await,
                "check staged history recovery artifact",
            )? {
                storage.ensure_writer_lease().await?;
                file_result(
                    storage.fs.remove(&staged_path, false, true, None).await,
                    "remove stale staged history recovery artifact",
                )?;
            }
        }
        storage.progress.required = header.progress_format.is_some();
        let source_digest = Sha256::digest(content.as_bytes());
        *storage.loaded_history_digest.lock().unwrap() = Some(source_digest);
        if !storage.progress.required {
            *storage.legacy_history_digest.lock().unwrap() = Some(source_digest);
        }
        if let Some(checkpoint) =
            history_checkpoint(&header).map_err(|error| invalid_file(path, 1, &error))?
        {
            let resident = ResidentState::from_checkpoint(checkpoint.state)?;
            *storage.state.lock().await = resident;
        }

        // Lines kept through the duplicate-seq recovery, so a healed file can
        // be republished without the dropped duplicates (see after the loop).
        let mut kept_lines: Vec<&str> = Vec::new();
        let mut dropped_duplicates = false;
        let mut seen_lines: HashMap<u64, &str> = HashMap::new();
        for (idx, line) in physical_lines.iter().enumerate().skip(1) {
            policy.check(idx)?;
            let line_no = (idx + 1) as u32;
            // The eager restore path also has a range-capable reader for
            // ordinary JSONL files. Reuse the allocation-light cold-frame
            // recognizer here, not only in streaming queries: a historical
            // frame's discarded payload must still be fully validated, but it
            // need not become a Value-bearing SessionMutation just to reserve
            // its identity and source location. Duplicate/stale sequences
            // fall through to the canonical decoder so exact-duplicate and
            // divergence handling remains unchanged.
            if let (Some(reader), Some(metadata)) = (
                frame_reader.as_ref(),
                super::cold_decode::parse_cold_frame(line),
            ) {
                let mut state = storage.state.lock().await;
                if metadata.seq > state.sequence() {
                    if metadata.seq > state.next_sequence() {
                        state.resync_sequence(metadata.seq - 1);
                    }
                    let sequence = metadata.seq;
                    let offset = line.as_ptr() as usize - content.as_ptr() as usize;
                    if let Err(error) =
                        state.apply_loaded_frame(metadata, reader, offset as u64, line.as_bytes())
                    {
                        if error.code == SessionErrorCode::InvalidEntry {
                            drop(state);
                            return Err(invalid_file(path, line_no, &error));
                        }
                        drop(state);
                        return Err(error);
                    }
                    seen_lines.insert(sequence, *line);
                    kept_lines.push(*line);
                    continue;
                }
            }
            match parse_mutation(line) {
                Ok(mutation) => {
                    let mut state = storage.state.lock().await;
                    // A stale sequence is safe to drop only when the raw
                    // mutation is exactly identical to the one already applied.
                    // A different mutation with the same sequence is corruption;
                    // reject it before any repair or source rewrite.
                    if mutation.seq() <= state.sequence() {
                        // A duplicate is safe to ignore only when the complete
                        // mutation is byte/shape-equivalent to the one already
                        // reduced.  Same-seq divergent data is corruption: do
                        // not silently delete it or rewrite the source file.
                        let exact_duplicate = seen_lines
                            .get(&mutation.seq())
                            .and_then(|previous| parse_mutation(previous).ok())
                            .as_ref()
                            == Some(&mutation);
                        if exact_duplicate {
                            if strict {
                                return Err(SessionError::invalid_entry(
                                    "resource transition rejects duplicate history sequences",
                                ));
                            }
                            dropped_duplicates = true;
                            drop(state);
                            continue;
                        }
                        let detail =
                            format!("conflicting mutations share sequence {}", mutation.seq());
                        drop(state);
                        return Err(invalid_file(path, line_no, &detail));
                    }
                    // A divergent writer's counter can leave a forward gap (its
                    // seqs were consumed elsewhere). Accept the gap by moving
                    // the counter up to it. Raw seqs stay untouched, so future
                    // appends stay consistent with the file.
                    if mutation.seq() > state.next_sequence() {
                        state.resync_sequence(mutation.seq() - 1);
                    }
                    let original_seq = mutation.seq();
                    let mutation = chain_onto_lane_leaf(mutation, &state);
                    let applied = match (&frame_reader, &mutation) {
                        (
                            Some(reader),
                            SessionMutation::Record {
                                record: LaneRecord::AssistantFrame(_),
                            },
                        ) => {
                            // All replay may stay cold: read_snapshot explicitly
                            // hydrates into capability-free state before returning.
                            let offset = line.as_ptr() as usize - content.as_ptr() as usize;
                            state.apply_loaded(mutation, reader, offset as u64, line.as_bytes())
                        }
                        _ => state.apply_mutation(mutation).map(|_| ()),
                    };
                    if let Err(e) = applied {
                        if e.code == SessionErrorCode::InvalidEntry {
                            drop(state);
                            return Err(invalid_file(path, line_no, &e));
                        }
                        drop(state);
                        return Err(e);
                    }
                    seen_lines.insert(original_seq, *line);
                    kept_lines.push(*line);
                }
                Err(err) => {
                    // Assistant frames are transient streaming progress, not
                    // session history. Native Pi treats an undecodable frame
                    // as lost progress rather than making the whole session
                    // unopenable. Keep all other schema errors strict.
                    if strict {
                        return Err(invalid_file(path, line_no, &err));
                    }
                    if err.kind == JsonlDecodeErrorKind::Schema && is_assistant_frame_append(*line)
                    {
                        tracing::warn!(line = line_no, "skipping undecodable assistant frame");
                        continue;
                    }
                    let is_last = idx == physical_lines.len() - 1;
                    let is_torn_tail = is_last && err.kind == JsonlDecodeErrorKind::Syntax;
                    if is_torn_tail {
                        if !repair && !defer_repair {
                            return Ok(storage);
                        }
                        // Drop the unacknowledged partial append by atomically
                        // publishing the valid prefix. Prepared restores defer
                        // this publication until after resource preflight.
                        let valid_prefix = format!("{}\n", physical_lines[..idx].join("\n"));
                        if defer_repair {
                            *storage.pending_repair.lock().unwrap() = Some(PendingRepair::Eager {
                                bytes: valid_prefix.into_bytes(),
                            });
                            let applied = kept_lines.len();
                            replay_diagnostics.finish(physical_lines.len() - 1, applied);
                            return Ok(storage);
                        }
                        storage.ensure_writer_lease().await?;
                        if !storage.progress.required {
                            *storage.legacy_history_digest.lock().unwrap() =
                                Some(Sha256::digest(valid_prefix.as_bytes()));
                        }
                        let fs = storage.fs.clone();
                        let path_owned = path.to_string();
                        publish_file_atomically(&fs, &path_owned, |fs, temp_path| {
                            let valid_prefix = valid_prefix.clone();
                            let path_owned = path_owned.clone();
                            Box::pin(async move {
                                file_result(
                                    fs.write_file(temp_path, FileContent::Text(valid_prefix), None)
                                        .await,
                                    &format!("Failed to stage torn-tail repair {path_owned}"),
                                )?;
                                Ok(())
                            })
                        })
                        .await?;
                        let applied = kept_lines.len();
                        replay_diagnostics.finish(physical_lines.len() - 1, applied);
                        return Ok(storage);
                    }
                    return Err(invalid_file(path, line_no, &err));
                }
            }
        }
        // Persist the duplicate-seq recovery: atomically republish the file
        // without the dropped duplicates so the log no longer carries them.
        // Seq values are untouched (no renumbering), so subsequent appends
        // stay consistent with the file.
        if dropped_duplicates && (repair || defer_repair) {
            let mut repaired = String::with_capacity(content.len());
            repaired.push_str(physical_lines[0]);
            repaired.push('\n');
            for line in &kept_lines {
                repaired.push_str(line);
                repaired.push('\n');
            }
            if defer_repair {
                *storage.pending_repair.lock().unwrap() = Some(PendingRepair::Eager {
                    bytes: repaired.into_bytes(),
                });
            } else {
                storage.ensure_writer_lease().await?;
                if !storage.progress.required {
                    *storage.legacy_history_digest.lock().unwrap() =
                        Some(Sha256::digest(repaired.as_bytes()));
                }
                let fs = storage.fs.clone();
                let path_owned = path.to_string();
                publish_file_atomically(&fs, &path_owned, |fs, temp_path| {
                    let repaired = repaired.clone();
                    let path_owned = path_owned.clone();
                    Box::pin(async move {
                        file_result(
                            fs.write_file(temp_path, FileContent::Text(repaired), None)
                                .await,
                            &format!("Failed to stage session repair {path_owned}"),
                        )?;
                        Ok(())
                    })
                })
                .await?;
            }
            if let Some(info) = &info_before_read {
                storage.record_replay_identity(info, content.len() as u64);
            }
            replay_diagnostics.finish(physical_lines.len() - 1, seen_lines.len());
            return Ok(storage);
        }
        // Repair an unterminated tail (no trailing "\n") so future appends are
        // on their own line.
        if (repair || defer_repair) && !content.ends_with('\n') {
            if defer_repair {
                let mut repaired = content.as_bytes().to_vec();
                repaired.push(b'\n');
                *storage.pending_repair.lock().unwrap() =
                    Some(PendingRepair::Eager { bytes: repaired });
            } else {
                storage.ensure_writer_lease().await?;
                file_result(
                    storage
                        .fs
                        .append_file(path, FileContent::Text("\n".into()), None)
                        .await,
                    &format!("Failed to repair unterminated session tail {path}"),
                )?;
                file_result(
                    storage.fs.sync_file(path, true, None).await,
                    &format!("Failed to sync repaired session tail {path}"),
                )?;
                if !storage.progress.required {
                    *storage.legacy_history_digest.lock().unwrap() =
                        Some(Sha256::digest(format!("{content}\n").as_bytes()));
                }
            }
        }
        policy.check(physical_lines.len() - 1)?;
        replay_diagnostics.finish(physical_lines.len() - 1, seen_lines.len());
        if let Some(info) = &info_before_read {
            storage.record_replay_identity(info, content.len() as u64);
        }
        Ok(storage)
    }

    /// Opt a loaded native V4 session into durable progress, preserving its ID
    /// and history bytes. Ordinary `load` never performs this upgrade.
    ///
    /// The caller MUST hold the session's exclusive OS file lock until all use
    /// of the returned storage ends, and MUST NOT share this handle beforehand.
    /// This consumes an unshared handle; a detached owner completes publication
    /// even if the caller drops its future. On failure, reopen under the same
    /// lock and retry: only a matching, pristine empty checkpoint is reusable.
    pub async fn enable_progress_under_exclusive_lock(self) -> SessionResult<Self> {
        if Arc::strong_count(&self.state) != 1 || Arc::strong_count(&self.tail) != 1 {
            return Err(SessionError::invalid_payload(
                "progress upgrade requires an unshared storage handle",
            ));
        }
        tokio::spawn(async move {
            let mut storage = self;
            storage.ensure_writer_lease().await?;
            if storage.progress.required {
                storage.publish_preview().await;
                return Ok(storage);
            }
            if storage.metadata.source_format != super::types::JsonlSourceFormat::V4 {
                return Err(SessionError::invalid_payload(
                    "only native V4 sessions support progress upgrade",
                ));
            }
            let expected = storage
                .legacy_history_digest
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| {
                    SessionError::invalid_payload(
                        "progress upgrade requires a freshly loaded session",
                    )
                })?;
            if storage.upgrade_streaming(expected).await? {
                return Ok(storage);
            }
            let path = storage.metadata.path.clone();
            let content = file_result(
                storage.fs.read_text_file(&path, None).await,
                "read history for progress upgrade",
            )?;
            if Sha256::digest(content.as_bytes()) != expected {
                return Err(SessionError::invalid_entry(
                    "session history changed before progress upgrade; reopen session",
                ));
            }
            let (header_line, body) = content.split_once('\n').ok_or_else(|| {
                SessionError::invalid_entry("progress upgrade requires a complete header")
            })?;
            let header = parse_header(header_line).map_err(|e| invalid_file(&path, 1, &e))?;
            if header.id != storage.metadata.id
                || header.progress_format.is_some()
                || header.version != 4
            {
                return Err(SessionError::invalid_entry(
                    "session header changed before progress upgrade",
                ));
            }
            // Preserve unknown header fields as well as every byte of the body.
            let mut value: serde_json::Value = serde_json::from_str(header_line)
                .map_err(|e| SessionError::invalid_entry(e.to_string()))?;
            value["progressFormat"] = super::progress::FORMAT.into();
            let upgraded = format!(
                "{}\n{body}",
                serde_json::to_string(&value).map_err(|e| SessionError::storage(e.to_string()))?
            );
            let progress = super::progress::JsonlProgressStore::new(
                storage.fs.clone(),
                &path,
                &header.id,
                storage.clock.clone(),
            );
            progress.initialize_legacy_upgrade().await?;
            // Publication replaces the inode; never retain a cached append
            // capability that could later write to the retired history file.
            *storage.append.lock().await = None;
            let history_path = path.clone();
            publish_file_atomically(&storage.fs, &path, |fs, temp_path| {
                Box::pin(async move {
                    file_result(
                        fs.write_file(temp_path, FileContent::Text(upgraded), None)
                            .await,
                        "stage progress upgrade header",
                    )?;
                    let current = file_result(
                        fs.read_text_file(&history_path, None).await,
                        "recheck history for progress upgrade",
                    )?;
                    if Sha256::digest(current.as_bytes()) != expected {
                        return Err(SessionError::invalid_entry(
                            "session history changed during progress upgrade; reopen session",
                        ));
                    }
                    Ok(())
                })
            })
            .await?;
            storage.progress = progress;
            *storage.legacy_history_digest.lock().unwrap() = None;
            Ok(storage)
        })
        .await
        .map_err(|e| SessionError::storage(format!("progress upgrade owner failed: {e}")))?
    }

    /// Fork into `path` by writing a fresh header then replaying the fork
    /// mutations. Mirrors TS `JsonlSessionStorage.fork`. The target file is
    /// built via [`publish_file_atomically`] so a crash leaves only a `.tmp`.
    pub async fn fork(
        &self,
        path: &str,
        header: JsonlV4Header,
        options: &ForkOptions,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
    ) -> SessionResult<Self> {
        self.fork_initialized(
            path,
            header,
            options,
            clock,
            ids,
            None::<
                fn(
                    &crate::session::SessionValues,
                ) -> SessionResult<Vec<(String, serde_json::Value)>>,
            >,
        )
        .await
    }

    /// Native host initialization in the SAME staged fork publication. The
    /// initializer sees source-wide latest values from the exact fork snapshot,
    /// not the historical branch cut. This is a storage seam, not a public
    /// RPC/custom-append authorization bypass. The host supplies validated
    /// new-identity values (including independent binding revision/authority).
    pub async fn fork_with_value_initializer(
        &self,
        path: &str,
        header: JsonlV4Header,
        options: &ForkOptions,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        initialize: impl FnOnce(
                &crate::session::SessionValues,
            ) -> SessionResult<Vec<(String, serde_json::Value)>>
            + Send,
    ) -> SessionResult<Self> {
        self.fork_initialized(path, header, options, clock, ids, Some(initialize))
            .await
    }

    async fn fork_initialized(
        &self,
        path: &str,
        mut header: JsonlV4Header,
        options: &ForkOptions,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        initialize: Option<
            impl FnOnce(
                    &crate::session::SessionValues,
                ) -> SessionResult<Vec<(String, serde_json::Value)>>
                + Send,
        >,
    ) -> SessionResult<Self> {
        let plan = self
            .state
            .lock()
            .await
            .fork_plan(options, initialize.is_some())?;
        let updates = if let (Some(initialize), Some(values)) = (initialize, plan.source_values) {
            let values = crate::session::SessionValues::from_entries(&values.read().await?);
            initialize(&values)?
        } else {
            Vec::new()
        };
        for (key, _) in &updates {
            if key.trim().is_empty() {
                return Err(SessionError::invalid_payload(
                    "fork initialization value key must not be empty",
                ));
            }
        }
        let mut main_leaf = plan
            .lanes
            .iter()
            .find(|pointer| pointer.lane == "main")
            .and_then(|pointer| pointer.leaf_id.clone());
        header.progress_format = Some(super::progress::FORMAT.into());
        // The target lease must precede creation of the progress companion and
        // the staged replacement, otherwise a competing fork can leave a
        // partially initialized target behind a failed ownership check.
        let target_lease = file_result(
            self.fs.try_acquire_writer_lease(path).await,
            &format!("Failed to acquire writer lease for fork {path}"),
        )?;
        super::progress::JsonlProgressStore::new(self.fs.clone(), path, &header.id, clock.clone())
            .initialize()
            .await?;
        let fork_clock = clock.clone();
        let fork_ids = ids.clone();
        publish_file_atomically(&self.fs, path, move |fs, temp_path| {
            Box::pin(async move {
                file_result(
                    fs.write_file(temp_path, FileContent::Text(encode_header(&header)), None)
                        .await,
                    "stage fork header",
                )?;
                // Hydrate and release one row at a time. Only small reference
                // plans, lane pointers and labels survive between writes.
                let mut seq = 1;
                let mut entry_ids = HashSet::new();
                for source in plan.entries {
                    let mut entry = source.read().await?;
                    entry_ids.insert(entry.id().to_owned());
                    entry.base_mut().seq = seq;
                    let mutation = SessionMutation::Entry {
                        seq,
                        timestamp: entry.base().timestamp,
                        lane: None,
                        entry,
                    };
                    file_result(
                        fs.append_file(
                            temp_path,
                            FileContent::Text(encode_mutation(&mutation)),
                            None,
                        )
                        .await,
                        "stage fork entry",
                    )?;
                    seq += 1;
                }
                for pointer in plan.lanes {
                    let mutation = SessionMutation::Lane {
                        seq,
                        lane: pointer.lane,
                        leaf_id: pointer.leaf_id,
                    };
                    file_result(
                        fs.append_file(
                            temp_path,
                            FileContent::Text(encode_mutation(&mutation)),
                            None,
                        )
                        .await,
                        "stage fork lane",
                    )?;
                    seq += 1;
                }
                if let Some(name) = plan.name {
                    let mutation = SessionMutation::FactName {
                        seq,
                        name: Some(name),
                    };
                    file_result(
                        fs.append_file(
                            temp_path,
                            FileContent::Text(encode_mutation(&mutation)),
                            None,
                        )
                        .await,
                        "stage fork name",
                    )?;
                    seq += 1;
                }
                for (target_id, label) in plan.labels {
                    let mutation = SessionMutation::FactLabel {
                        seq,
                        target_id,
                        label: Some(label),
                    };
                    file_result(
                        fs.append_file(
                            temp_path,
                            FileContent::Text(encode_mutation(&mutation)),
                            None,
                        )
                        .await,
                        "stage fork label",
                    )?;
                    seq += 1;
                }
                // Initial values are new mutations at the selected main cut,
                // after copied lanes/facts, never a post-publication append.
                // This also handles an empty branch cut and Tree/all mode.
                for (key, value) in updates {
                    let id = fork_ids.next();
                    if !entry_ids.insert(id.clone()) {
                        return Err(SessionError::already_exists(format!(
                            "Session id already exists: {id}"
                        )));
                    }
                    let timestamp = fork_clock.now_ms();
                    let mutation = SessionMutation::Entry {
                        seq,
                        timestamp,
                        lane: Some("main".into()),
                        entry: provisioned_into_entry(
                            ProvisionedEntry {
                                id: id.clone(),
                                kind: crate::session::types::ProvisionedKind::Custom {
                                    custom_type: crate::session::values::VALUE_CUSTOM_TYPE.into(),
                                    data: Some(serde_json::json!({"key": key, "value": value})),
                                },
                            },
                            seq,
                            main_leaf,
                            timestamp,
                        ),
                    };
                    file_result(
                        fs.append_file(
                            temp_path,
                            FileContent::Text(encode_mutation(&mutation)),
                            None,
                        )
                        .await,
                        "stage fork initial value",
                    )?;
                    main_leaf = Some(id);
                    seq += 1;
                }
                Ok(())
            })
        })
        .await?;
        let storage = Self::load(self.fs.clone(), path, clock, ids).await?;
        // Publish the destination's index under the creation lease, then
        // return the handle with the same ownership semantics as a plain load.
        *storage.writer_lease.lock().unwrap() = target_lease;
        storage.publish_preview().await;
        storage.writer_lease.lock().unwrap().take();
        Ok(storage)
    }

    /// Wait for all in-flight appends to settle. Mirrors TS `drain`.
    ///
    /// Thin alias for the trait method so the concrete type keeps the inherent
    /// entry point the module docs refer to.
    pub async fn drain(&self) {
        <Self as SessionStorage>::drain(self).await;
    }

    /// The rich JSONL metadata (the trait exposes only the base subset).
    pub fn jsonl_metadata(&self) -> JsonlSessionMetadata {
        self.metadata.clone()
    }

    /// Verify the source that is about to be replaced while the writer tail
    /// is held. A checkpoint seeds the revision; subsequent lines advance it
    /// just as they do during replay. Unreadable mutations block publication.
    async fn verified_replacement_header(
        &self,
        expected: HistoryIdentity,
    ) -> SessionResult<(JsonlV4Header, Option<HistoryCheckpoint>)> {
        let content = file_result(
            self.fs.read_text_file(&self.metadata.path, None).await,
            "read JSONL history for replacement",
        )?;
        let mut lines = content.lines();
        let header = parse_header(lines.next().unwrap_or_default()).map_err(|e| {
            SessionError::invalid_entry(format!("parse JSONL replacement header: {e}"))
        })?;
        if header.id != self.metadata.id || header.history_generation() != expected.generation {
            return Err(SessionError::storage(
                "history replacement header identity conflict",
            ));
        }
        let checkpoint = history_checkpoint(&header)
            .map_err(|e| SessionError::invalid_entry(format!("parse JSONL checkpoint: {e}")))?;
        let initial_revision = checkpoint
            .as_ref()
            .map_or(0, |image| image.history_identity.revision);
        let revision = lines.filter(|line| !line.trim().is_empty()).try_fold(
            initial_revision,
            |latest, line| {
                let mutation = parse_mutation(line).map_err(|error| {
                    SessionError::invalid_entry(format!(
                        "parse JSONL replacement mutation: {error}"
                    ))
                })?;
                let seq = mutation.seq();
                if seq <= latest {
                    return Err(SessionError::invalid_entry(format!(
                        "out-of-order JSONL replacement mutation at sequence {seq}"
                    )));
                }
                Ok(seq)
            },
        )?;
        if revision != expected.revision {
            return Err(SessionError::storage(
                "history replacement revision conflict during publication",
            ));
        }
        Ok((header, checkpoint))
    }

    async fn replace_history_owned(
        &self,
        expected_revision: u64,
        expected_generation: u64,
        replacement: HistoryReplacement,
    ) -> SessionResult<HistoryIdentity> {
        let current_revision = self.state.lock().await.sequence();
        let current_generation = self.generation.load(Ordering::Acquire);
        if current_revision != expected_revision || current_generation != expected_generation {
            return Err(SessionError::storage(format!(
                "history replacement identity conflict: expected revision {expected_revision}, generation {expected_generation}; actual revision {current_revision}, generation {current_generation}"
            )));
        }
        let canonical_mutations = replacement.canonical_mutations.ok_or_else(|| {
            SessionError::storage("JSONL whole-history replacement requires canonical mutations")
        })?;
        let mut candidate = ResidentState::default();
        for mutation in canonical_mutations.clone() {
            candidate.apply_mutation(mutation)?;
        }
        let candidate_snapshot = candidate.clone().into_detached().await?;
        let expected_snapshot = serde_json::to_value(&replacement.state)
            .map_err(|e| SessionError::storage(format!("serialize JSONL replacement: {e}")))?;
        let actual_snapshot = serde_json::to_value(&candidate_snapshot)
            .map_err(|e| SessionError::storage(format!("serialize JSONL replay: {e}")))?;
        if actual_snapshot != expected_snapshot {
            return Err(SessionError::invalid_entry(
                "JSONL replacement mutations do not match replacement state",
            ));
        }
        let next_generation = expected_generation
            .checked_add(1)
            .ok_or_else(|| SessionError::storage("history replacement generation exhausted"))?;
        let (mut header, checkpoint) = self
            .verified_replacement_header(HistoryIdentity {
                revision: expected_revision,
                generation: expected_generation,
            })
            .await?;
        if checkpoint.is_some() {
            return Err(SessionError::storage(
                "checkpoint history requires checkpoint replacement",
            ));
        }
        let mut metadata = header.metadata.take().unwrap_or_default();
        metadata.insert(
            HISTORY_GENERATION_METADATA_KEY.to_string(),
            serde_json::Value::from(next_generation),
        );
        header.metadata = Some(metadata);
        let mut output = encode_header(&header);
        for mutation in &canonical_mutations {
            output.push_str(&encode_mutation(mutation));
        }
        self.publish_history_replacement(output).await?;
        *self.state.lock().await = candidate;
        self.generation.store(next_generation, Ordering::Release);
        Ok(HistoryIdentity {
            revision: replacement.state.sequence(),
            generation: next_generation,
        })
    }

    async fn replace_history_checkpoint_owned(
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
                "history checkpoint identity conflict",
            ));
        }
        let current_revision = self.state.lock().await.sequence();
        let current_generation = self.generation.load(Ordering::Acquire);
        if current_revision != expected_revision || current_generation != expected_generation {
            return Err(SessionError::storage(format!(
                "history checkpoint identity conflict: expected revision {expected_revision}, generation {expected_generation}; actual revision {current_revision}, generation {current_generation}"
            )));
        }
        let next_generation = expected_generation
            .checked_add(1)
            .ok_or_else(|| SessionError::storage("history replacement generation exhausted"))?;
        let candidate = ResidentState::from_checkpoint(checkpoint.state.clone())?;
        let (mut header, _) = self
            .verified_replacement_header(checkpoint.history_identity)
            .await?;
        let archive = checkpoint.receipt_archive;
        let mut published = HistoryCheckpoint::new(
            HistoryIdentity {
                revision: expected_revision,
                generation: next_generation,
            },
            checkpoint.state,
        )?;
        if let Some(archive) = archive {
            published = published.with_receipt_archive(archive)?;
        }
        let mut metadata = header.metadata.take().unwrap_or_default();
        metadata.insert(
            HISTORY_GENERATION_METADATA_KEY.to_string(),
            serde_json::Value::from(next_generation),
        );
        metadata.insert(
            HISTORY_CHECKPOINT_METADATA_KEY.to_string(),
            serde_json::to_value(&published)
                .map_err(|e| SessionError::storage(format!("serialize history checkpoint: {e}")))?,
        );
        header.metadata = Some(metadata);
        let output = encode_header(&header);
        let legacy_digest = (!self.progress.required).then(|| Sha256::digest(output.as_bytes()));
        self.publish_history_replacement(output).await?;
        *self.state.lock().await = candidate;
        self.generation.store(next_generation, Ordering::Release);
        if let Some(digest) = legacy_digest {
            *self.legacy_history_digest.lock().unwrap() = Some(digest);
        }
        Ok(HistoryIdentity {
            revision: expected_revision,
            generation: next_generation,
        })
    }

    async fn publish_history_replacement(&self, output: String) -> SessionResult<()> {
        // The next append must open the published inode, never the retired one.
        *self.append.lock().await = None;
        let result =
            publish_file_atomically(&self.fs, &self.metadata.path, move |fs, temp_path| {
                Box::pin(async move {
                    file_result(
                        fs.write_file(temp_path, FileContent::Text(output), None)
                            .await,
                        "stage JSONL history replacement",
                    )
                })
            })
            .await;
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                if error.stage == PublicationStage::Publishing {
                    // The file may already contain the new generation while the
                    // live reducer still reflects the old one.
                    self.uncertain.store(true, Ordering::Release);
                }
                Err(error.into())
            }
        }
    }

    async fn reconcile_if_needed(&self) -> SessionResult<()> {
        if !self.needs_reconcile.load(Ordering::Acquire) {
            return Ok(());
        }
        let recovered = Self::load(
            self.fs.clone(),
            &self.metadata.path,
            self.clock.clone(),
            self.ids.clone(),
        )
        .await?;
        let recovered_state = recovered.state.lock().await.clone();
        *self.state.lock().await = recovered_state;
        *self.preview_source.lock().unwrap() = recovered.preview_source.lock().unwrap().clone();
        self.needs_reconcile.store(false, Ordering::Release);
        Ok(())
    }

    async fn append_encoded_bytes(&self, lines: Vec<u8>) -> SessionResult<()> {
        self.ensure_writer_lease().await?;
        if lines.is_empty() {
            return Ok(());
        }
        let preview_before = self.preview_source.lock().unwrap().clone();
        let mut append = self.append.lock().await;
        if append.is_none() {
            *append = file_result(
                self.fs.open_append_file(&self.metadata.path).await,
                &format!("Failed to open session {}", self.metadata.path),
            )?;
        }
        let result = if let Some(writer) = append.as_mut() {
            let result = if preview_before.is_some() {
                writer.append_with_native_metadata(&lines).await
            } else {
                writer
                    .append_with_receipt(&lines)
                    .await
                    .map(|receipt| (receipt, None))
            };
            if result.is_err() {
                *append = None;
            }
            result
        } else {
            self.fs
                .append_file(&self.metadata.path, FileContent::Bytes(lines.clone()), None)
                .await
                .map(|_| (None, None))
        };
        // Treat a sync failure like any post-write uncertainty: the bytes may
        // already be visible, so the existing conservative tail recovery must
        // decide whether they can be safely cut back or require reopen.
        let result = match result {
            Ok(receipt) => match self.fs.sync_file(&self.metadata.path, true, None).await {
                Ok(()) => Ok(receipt),
                Err(error) => {
                    *append = None;
                    Err(error)
                }
            },
            Err(error) => Err(error),
        };
        let (receipt, metadata) = match result {
            Ok(result) => result,
            Err(error) => {
                // The reducer has not seen this batch. Remove the whole batch,
                // including any complete lines before a torn final line.
                drop(append);
                if self.cut_back_failed_append(&lines).await.is_err() {
                    self.uncertain.store(true, Ordering::SeqCst);
                    self.needs_reconcile.store(true, Ordering::Release);
                }
                return file_result(
                    Err(error),
                    &format!("Failed to append session {}", self.metadata.path),
                );
            }
        };
        drop(append);
        // A missing (or malformed custom) receipt is a compatibility fallback,
        // never an error after bytes have already been acknowledged.
        let receipt = receipt.filter(|receipt| receipt.length == lines.len());
        if let Some(before) = preview_before {
            let next = receipt
                .as_ref()
                .zip(metadata.as_ref())
                .and_then(|(receipt, metadata)| before.appended(receipt, metadata));
            *self.preview_source.lock().unwrap() = next;
        }
        if let Some(receipt) = receipt {
            self.state.lock().await.bind_append(receipt, &lines);
        }
        Ok(())
    }

    /// Cut the failed batch back only when its bytes are provably the file tail.
    async fn cut_back_failed_append(&self, batch: &[u8]) -> Result<(), ()> {
        let reader = self
            .fs
            .open_read_file(&self.metadata.path)
            .await
            .map_err(|_| ())?;
        if let Some(reader) = reader {
            if let Some(length) = reader.byte_len().await.map_err(|_| ())? {
                // A failed batch can occupy at most batch.len() tail bytes.
                // Include its preceding byte so the window's artificial start
                // is never mistaken for a physical line boundary.
                let offset = length.saturating_sub(batch.len() as u64).saturating_sub(1);
                let size = usize::try_from(length - offset).map_err(|_| ())?;
                let bytes = reader.read_range(offset, size).await.map_err(|_| ())?;
                if bytes.len() != size {
                    return Err(());
                }
                let start = failed_append_start_at(&bytes, batch, offset == 0).ok_or(())?;
                if start == bytes.len() {
                    return Ok(());
                }
                self.fs
                    .truncate_file(&self.metadata.path, offset + start as u64, None)
                    .await
                    .map_err(|_| ())?;
                self.fs
                    .sync_file(&self.metadata.path, true, None)
                    .await
                    .map_err(|_| ())?;
                return Ok(());
            }
        }
        // Compatibility for backends without stable length/range capability.
        let bytes = self
            .fs
            .read_binary_file(&self.metadata.path, None)
            .await
            .map_err(|_| ())?;
        let start = failed_append_start(&bytes, batch).ok_or(())?;
        if start == bytes.len() {
            return Ok(());
        }
        self.fs
            .truncate_file(&self.metadata.path, start as u64, None)
            .await
            .map_err(|_| ())?;
        self.fs
            .sync_file(&self.metadata.path, true, None)
            .await
            .map_err(|_| ())
    }

    /// Append one non-frame record without cloning the complete session state.
    ///
    /// Record validation is completed while the session tail is held. The
    /// state is only advanced after the durable append succeeds, so a failed
    /// write leaves the in-memory state unchanged while avoiding the O(history)
    /// candidate-state clone on the normal single-record path.
    async fn append_single_record(&self, record: LaneRecord) -> SessionResult<LaneRecord> {
        let lane = record.lane().to_string();
        let state = self.state.lock().await;
        state.require_lane(&lane)?;
        state.validate_unused_id(record.id())?;
        if matches!(record, LaneRecord::OperationStarted(_)) {
            if let Some(current) = state.find_open_operations(&lane, Some(1))?.first() {
                return Err(SessionError::storage(format!(
                    "Lane {} already has an open operation {}",
                    lane, current.base.id
                )));
            }
        }
        let seq = state.next_sequence();
        let timestamp = self.clock.now_ms();
        let stamped = stamp_record(record, seq, lane, timestamp);
        let mutation = SessionMutation::Record { record: stamped };
        let mut encoded = Vec::with_capacity(256);
        encode_mutation_into(&mutation, &mut encoded);
        drop(state);

        self.append_encoded_bytes(encoded).await?;
        let mut state = self.state.lock().await;
        match state.apply_mutation(mutation)? {
            ApplyOutcome::Record(stamped) => Ok(stamped),
            _ => Err(SessionError::storage("append_record did not persist")),
        }
    }

    /// Preflight under the writer tail. Records cannot create lanes, so the
    /// only batch-local state needed is new IDs and open operations. Apply to
    /// the live reducer once, after the complete write has succeeded.
    async fn append_record_batch_owned(
        &self,
        records: Vec<LaneRecord>,
    ) -> SessionResult<Vec<LaneRecord>> {
        if records.is_empty() {
            return Ok(Vec::new());
        }
        if records.len() == 1 && !matches!(records[0], LaneRecord::AssistantFrame(_)) {
            return Ok(vec![
                self.append_single_record(records.into_iter().next().expect("non-empty records"))
                    .await?,
            ]);
        }
        let frames_only = records
            .iter()
            .all(|r| matches!(r, LaneRecord::AssistantFrame(_)));
        let mut open_by_lane = HashMap::<String, Vec<String>>::new();
        let state = self.state.lock().await;
        let mut next_seq = state.next_sequence();
        let mut ids = HashSet::with_capacity(records.len());
        let mut mutations = Vec::with_capacity(records.len());
        let mut encoded_lines = Vec::with_capacity(records.len() * 256);

        for record in records {
            let lane = record.lane().to_string();
            state.require_lane(&lane)?;
            if !ids.insert(record.id().to_string()) {
                return Err(if frames_only {
                    SessionError::storage(format!(
                        "Record id already used in batch: {}",
                        record.id()
                    ))
                } else {
                    SessionError::already_exists(format!(
                        "Session id already exists: {}",
                        record.id()
                    ))
                });
            }
            state.validate_unused_id(record.id())?;
            if matches!(
                record,
                LaneRecord::OperationStarted(_) | LaneRecord::OperationFinished(_)
            ) {
                // A finish can precede the first start for this lane. Seed it
                // from the reducer on either event and preserve newest-first order.
                let open = match open_by_lane.entry(lane.clone()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) => entry.insert(
                        state
                            .find_open_operations(&lane, None)?
                            .into_iter()
                            .map(|op| op.base.id)
                            .collect(),
                    ),
                };
                match &record {
                    LaneRecord::OperationStarted(start) => {
                        if let Some(current) = open.first() {
                            return Err(SessionError::storage(format!(
                                "Lane {lane} already has an open operation {current}"
                            )));
                        }
                        open.push(start.base.id.clone());
                    }
                    LaneRecord::OperationFinished(finish) => open.retain(|id| id != &finish.run_id),
                    _ => unreachable!(),
                }
            }
            let timestamp = self.clock.now_ms();
            let stamped = stamp_record(record, next_seq, lane, timestamp);
            next_seq += 1;
            let mutation = SessionMutation::Record { record: stamped };
            mutations.push(mutation);
        }
        drop(state);

        for mutation in &mutations {
            encode_mutation_into(mutation, &mut encoded_lines);
        }
        self.append_encoded_bytes(encoded_lines).await?;
        let mut state = self.state.lock().await;
        let mut stamped_records = Vec::with_capacity(mutations.len());
        for mutation in mutations {
            match state.apply_mutation(mutation)? {
                ApplyOutcome::Record(stamped) => stamped_records.push(stamped),
                _ => {
                    return Err(SessionError::storage(
                        "append_record_batch did not persist a record",
                    ));
                }
            }
        }
        Ok(stamped_records)
    }

    /// Append one mutation line to the file (no in-memory apply).
    async fn append_mutation_line(&self, mutation: &SessionMutation) -> SessionResult<()> {
        let mut encoded = Vec::with_capacity(256);
        encode_mutation_into(mutation, &mut encoded);
        self.append_encoded_bytes(encoded).await
    }
}

/// Return the start of a failed batch only when its complete or partial bytes
/// are an exact suffix beginning at a physical line boundary.
fn failed_append_start(bytes: &[u8], batch: &[u8]) -> Option<usize> {
    failed_append_start_at(bytes, batch, true)
}

fn failed_append_start_at(bytes: &[u8], batch: &[u8], starts_at_boundary: bool) -> Option<usize> {
    if bytes.ends_with(batch) {
        let start = bytes.len() - batch.len();
        if (start == 0 && starts_at_boundary) || (start > 0 && bytes[start - 1] == b'\n') {
            return Some(start);
        }
    }

    // Search the longest matching suffix first. A failed multi-line write may
    // have committed one or more complete lines before tearing the next line;
    // choosing the shortest suffix would leave those committed-but-unreduced
    // lines in the journal.
    let window_start = bytes.len().saturating_sub(batch.len());
    let mut boundaries = Vec::new();
    if starts_at_boundary {
        boundaries.push(0);
    }
    boundaries.extend(
        bytes
            .iter()
            .enumerate()
            .filter_map(|(i, b)| (*b == b'\n').then_some(i + 1)),
    );
    boundaries
        .into_iter()
        .filter(|&start| start >= window_start && start < bytes.len())
        .filter(|&start| batch.starts_with(&bytes[start..]))
        .min()
        .or_else(|| {
            // No bytes from this batch are present. A complete prior line is
            // the only safe proof that there is no foreign unterminated tail.
            (bytes.is_empty() || bytes.last() == Some(&b'\n')).then_some(bytes.len())
        })
}

/// Normalize an entry's parent onto the lane's current leaf before applying.
///
/// A valid log always satisfies `entry.parent_id == lane.leaf` (the validator
/// enforces it), so this is a no-op for well-formed sessions. When two writers
/// diverge, an entry can land with a parent the local state never reached;
/// re-chaining onto the leaf recovers the session instead of refusing to open
/// it. Non-entry mutations and entries without a named lane pass through.
fn chain_onto_lane_leaf(mutation: SessionMutation, state: &ResidentState) -> SessionMutation {
    if let SessionMutation::Entry {
        seq,
        timestamp,
        lane,
        mut entry,
    } = mutation
    {
        if let Some(lane_name) = lane.clone() {
            if let Ok(leaf) = state.require_lane(&lane_name) {
                if entry.parent_id().map(str::to_string) != leaf {
                    entry.base_mut().parent_id = leaf;
                }
            }
        }
        SessionMutation::Entry {
            seq,
            timestamp,
            lane,
            entry,
        }
    } else {
        mutation
    }
}

#[async_trait]
impl SessionStorage for JsonlSessionStorage {
    async fn prune_completed_progress(&self) -> SessionResult<usize> {
        self.ensure_writer_lease().await?;
        let completed = self.state.lock().await.completed_progress_runs();
        self.progress.prune_completed(completed).await
    }

    async fn append_progress(
        &self,
        records: Vec<crate::session::types::AssistantFrameRecord>,
    ) -> SessionResult<Vec<crate::session::types::AssistantFrameRecord>> {
        self.ensure_writer_lease().await?;
        {
            let state = self.state.lock().await;
            for record in &records {
                state.require_lane(&record.base.lane)?;
            }
        }
        self.progress.append(records).await
    }
    async fn read_progress(
        &self,
        run_id: &str,
    ) -> SessionResult<Vec<crate::session::types::AssistantFrameRecord>> {
        self.progress.read(run_id).await
    }
    fn metadata(&self) -> SessionMetadata {
        self.metadata.to_base()
    }

    fn writer_lease_held(&self) -> bool {
        !self.writer_lease_revoked.load(Ordering::Acquire)
            && self
                .writer_lease
                .lock()
                .map(|held| held.is_some())
                .unwrap_or(false)
    }

    fn release_writer_lease(&self) {
        JsonlSessionStorage::release_writer_lease(self);
    }

    async fn get_metadata(&self) -> SessionMetadata {
        self.metadata.to_base()
    }

    async fn get_lanes(&self) -> SessionResult<Vec<LanePointer>> {
        let state = self.state.lock().await;
        Ok(state.get_lanes())
    }

    async fn lane_branch(
        &self,
        lane: &str,
    ) -> SessionResult<crate::session::types::SessionLaneBranch> {
        let state = self.state.lock().await;
        let (leaf_id, generation) = state.lane_branch(lane)?;
        Ok(crate::session::types::SessionLaneBranch {
            lane: lane.to_owned(),
            leaf_id,
            generation,
        })
    }

    async fn branch_ancestry(
        &self,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<Vec<crate::session::types::EntryAncestry>> {
        // Cold JSONL indexes retain the identity/parent metadata needed for
        // ancestry walks. Do not use SessionStorage's hydration fallback here:
        // branch summaries must remain readable when archival bodies are
        // unavailable or intentionally poisoned.
        self.state.lock().await.branch_ancestry(bounds, start)
    }

    async fn create_lane(&self, lane: &str, at: Option<&str>) -> SessionResult<()> {
        let lane = lane.to_string();
        let at = at.map(str::to_string);
        self.run_owned(move |s| async move { s.create_lane_owned(&lane, at.as_deref()).await })
            .await
    }
    async fn move_lane(&self, lane: &str, to: Option<&str>) -> SessionResult<()> {
        let lane = lane.to_string();
        let to = to.map(str::to_string);
        self.run_owned(move |s| async move { s.move_lane_owned(&lane, to.as_deref()).await })
            .await
    }
    async fn history_revision(&self) -> SessionResult<u64> {
        Ok(self.state.lock().await.sequence())
    }

    async fn history_generation(&self) -> SessionResult<u64> {
        Ok(self.generation.load(Ordering::Acquire))
    }

    async fn history_identity(&self) -> SessionResult<HistoryIdentity> {
        let _tail = self.tail.clone().lock_owned().await;
        let revision = self.state.lock().await.sequence();
        Ok(HistoryIdentity {
            revision,
            generation: self.generation.load(Ordering::Acquire),
        })
    }

    async fn history_physical_bytes(&self) -> SessionResult<Option<u64>> {
        let _tail = self.tail.clone().lock_owned().await;
        let reader = file_result(
            self.fs.open_read_file(&self.metadata.path).await,
            "open JSONL history size reader",
        )?;
        let Some(reader) = reader else {
            return Err(SessionError::storage(
                "JSONL filesystem does not expose a physical history reader",
            ));
        };
        file_result(reader.byte_len().await, "stat JSONL history size")
    }

    async fn history_checkpoint(&self) -> SessionResult<Option<HistoryCheckpoint>> {
        let _tail = self.tail.clone().lock_owned().await;
        let content = file_result(
            self.fs.read_text_file(&self.metadata.path, None).await,
            "read JSONL history checkpoint",
        )?;
        let header_line = content
            .split_once('\n')
            .map(|(line, _)| line)
            .unwrap_or(content.as_str())
            .trim_end_matches('\r');
        let header = parse_header(header_line)
            .map_err(|error| invalid_file(&self.metadata.path, 1, &error))?;
        crate::session::jsonl::codec::history_checkpoint(&header)
            .map_err(|error| invalid_file(&self.metadata.path, 1, &error))
    }

    async fn replace_history_if_revision_and_generation(
        &self,
        expected_revision: u64,
        expected_generation: u64,
        replacement: HistoryReplacement,
    ) -> SessionResult<HistoryIdentity> {
        self.run_owned(move |s| async move {
            s.replace_history_owned(expected_revision, expected_generation, replacement)
                .await
        })
        .await
    }

    async fn replace_history_with_checkpoint_if_revision_and_generation(
        &self,
        expected_revision: u64,
        expected_generation: u64,
        checkpoint: HistoryCheckpoint,
    ) -> SessionResult<HistoryIdentity> {
        self.run_owned(move |s| async move {
            s.replace_history_checkpoint_owned(expected_revision, expected_generation, checkpoint)
                .await
        })
        .await
    }

    async fn append_entry_if_revision(
        &self,
        entry: ProvisionedEntry,
        lane: &str,
        expected: u64,
    ) -> SessionResult<Entry> {
        let lane = lane.to_owned();
        self.run_owned(move |s| async move {
            s.state.lock().await.check_revision(expected)?;
            s.append_entry_owned(entry, &lane).await
        })
        .await
    }

    async fn append_record_if_revision(
        &self,
        record: LaneRecord,
        expected: u64,
    ) -> SessionResult<LaneRecord> {
        self.run_owned(move |s| async move {
            s.state.lock().await.check_revision(expected)?;
            s.append_record_owned(record).await
        })
        .await
    }

    async fn append_entry(&self, entry: ProvisionedEntry, lane: &str) -> SessionResult<Entry> {
        let lane = lane.to_string();
        self.run_owned(move |s| async move { s.append_entry_owned(entry, &lane).await })
            .await
    }
    async fn append_record_and_entry(
        &self,
        record: LaneRecord,
        entry: ProvisionedEntry,
        lane: &str,
    ) -> SessionResult<(LaneRecord, Entry)> {
        let lane = lane.to_string();
        self.run_owned(move |s| async move {
            s.append_record_and_entry_owned(record, entry, &lane).await
        })
        .await
    }
    async fn append_record_entry_and_record(
        &self,
        before: LaneRecord,
        entry: ProvisionedEntry,
        lane: &str,
        after: LaneRecord,
    ) -> SessionResult<(LaneRecord, Entry, LaneRecord)> {
        let lane = lane.to_string();
        self.run_owned(move |s| async move {
            s.append_record_entry_and_record_owned(before, entry, &lane, after)
                .await
        })
        .await
    }
    async fn append_record(&self, record: LaneRecord) -> SessionResult<LaneRecord> {
        self.run_owned(move |s| async move { s.append_record_owned(record).await })
            .await
    }
    async fn append_queue_cancellations(
        &self,
        records: Vec<LaneRecord>,
    ) -> SessionResult<Vec<LaneRecord>> {
        self.run_owned(move |s| async move {
            s.state
                .lock()
                .await
                .validate_queue_cancellations(&records)?;
            s.append_record_batch_owned(records).await
        })
        .await
    }
    async fn append_records(&self, records: Vec<LaneRecord>) -> SessionResult<Vec<LaneRecord>> {
        self.run_owned(move |s| async move { s.append_records_owned(records).await })
            .await
    }
    async fn transcript_page(
        &self,
        lane: &str,
        query: &TranscriptPageQuery,
    ) -> SessionResult<Option<TranscriptPage>> {
        let plan = self.state.lock().await.transcript_plan(lane, query)?;
        Ok(Some(plan.read().await?))
    }
    async fn message_summaries(
        &self,
        lane: &str,
        query: &crate::session::types::MessageSummaryQuery,
    ) -> SessionResult<crate::session::types::MessageSummaryPage> {
        let plan = self.state.lock().await.summary_plan(lane, query)?;
        plan.read().await
    }
    async fn message_window(
        &self,
        lane: &str,
        query: &crate::session::types::MessageWindowQuery,
    ) -> SessionResult<crate::session::types::MessageWindowPage> {
        let plan = self.state.lock().await.window_plan(lane, query)?;
        plan.read().await
    }
    async fn branch_overview(
        &self,
        lane: &str,
    ) -> SessionResult<crate::session::types::BranchOverview> {
        let state = self.state.lock().await;
        let leaf = state.require_lane(lane)?;
        let path = state.walk_to_root(leaf.as_deref(), &BranchBounds::default())?;
        Ok(crate::session::branch_queries::overview_from_metadata(
            path.iter()
                .rev()
                .map(|&index| state.entry_meta(index).expect("validated branch index")),
        ))
    }

    async fn tool_result_identity(&self, id: &str) -> SessionResult<Option<(String, String)>> {
        let selected = self.state.lock().await.entry_ref(id);
        match selected {
            Some(payload) => payload.tool_result_identity().await,
            None => Ok(None),
        }
    }

    async fn recovery_entries_settled(
        &self,
        checks: &[RecoveryEntryCheck<'_>],
    ) -> SessionResult<Vec<bool>> {
        let selected: Vec<_> = {
            let state = self.state.lock().await;
            checks
                .iter()
                .map(|check| check.id().and_then(|id| state.entry_ref(id)))
                .collect()
        };
        recovery_batch::read(checks, &selected).await
    }

    async fn get_entry(&self, id: &str) -> SessionResult<Option<Entry>> {
        let selected = self.state.lock().await.entry_ref(id);
        match selected {
            Some(payload) => Ok(Some(payload.read().await?)),
            None => Ok(None),
        }
    }

    async fn find_entries(&self, query: &EntryQuery) -> SessionResult<Vec<Entry>> {
        let plan = self.state.lock().await.entry_plan(query, None)?;
        plan.read().await
    }

    async fn find_entries_on_branch(
        &self,
        query: &EntryQuery,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<Vec<Entry>> {
        let plan = self
            .state
            .lock()
            .await
            .entry_plan(query, Some((bounds, start)))?;
        plan.read().await
    }

    async fn context_usage(
        &self,
        lane: &str,
    ) -> SessionResult<Option<crate::compaction::ContextUsageEstimate>> {
        let state = self.state.lock().await;
        if let Some(edited) = state.edited_usage_plan(lane)? {
            drop(state);
            let context = edited.read().await?;
            return Ok(Some(context.estimated_usage()));
        }
        let plan = state.context_usage_plan(lane)?;
        drop(state);
        Ok(Some(plan.read().await?))
    }

    async fn context_on_branch(
        &self,
        bounds: &BranchBounds,
        start: &str,
    ) -> SessionResult<crate::session::context::SessionContext> {
        let plan = self.state.lock().await.context_plan(bounds, start)?;
        plan.read().await
    }

    async fn find_records(&self, query: &RecordQuery) -> SessionResult<Vec<LaneRecord>> {
        let plan = self.state.lock().await.record_plan(query)?;
        plan.read().await
    }

    async fn operation_counts(&self, lane: &str) -> SessionResult<BTreeMap<&'static str, u64>> {
        Ok(self.state.lock().await.operation_counts(lane))
    }

    async fn record_page(
        &self,
        query: &crate::session::types::RecordPageQuery,
    ) -> SessionResult<crate::session::types::RecordPage> {
        let (plan, total) = self.state.lock().await.page_plan(query)?;
        plan.page(total).await
    }

    async fn find_open_operations(
        &self,
        lane: &str,
        limit: Option<usize>,
    ) -> SessionResult<Vec<OperationStartedRecord>> {
        let state = self.state.lock().await;
        state.find_open_operations(lane, limit)
    }

    async fn get_log(&self, options: &LogOptions) -> SessionResult<Vec<LogItem>> {
        let plan = self.state.lock().await.log_plan(options)?;
        plan.read().await
    }

    async fn get_name(&self) -> SessionResult<Option<String>> {
        let state = self.state.lock().await;
        Ok(state.get_name().map(|s| s.to_string()))
    }

    async fn set_name(&self, name: Option<&str>) -> SessionResult<()> {
        let name = name.map(str::to_string);
        self.run_owned(move |s| async move { s.set_name_owned(name.as_deref()).await })
            .await
    }
    async fn get_label(&self, id: &str) -> SessionResult<Option<String>> {
        let state = self.state.lock().await;
        Ok(state.get_label(id).map(|s| s.to_string()))
    }

    async fn set_label(&self, id: &str, label: Option<&str>) -> SessionResult<()> {
        let id = id.to_string();
        let label = label.map(str::to_string);
        self.run_owned(move |s| async move { s.set_label_owned(&id, label.as_deref()).await })
            .await
    }

    async fn get_stats(&self) -> SessionResult<SessionStats> {
        let state = self.state.lock().await;
        Ok(state.get_stats().clone())
    }

    /// An explicit, writer-ordered physical history barrier. `run_owned` keeps
    /// the tail reservation through sync and identity sampling even if the
    /// caller drops its wait; later writes/replacements cannot overtake it.
    async fn sync_history(&self) -> SessionResult<HistoryIdentity> {
        self.run_owned(|s| async move {
            if !s.writer_lease_held() {
                return Err(SessionError::storage(
                    "physical history synchronization requires a writer lease",
                ));
            }
            file_result(
                s.fs.sync_file_and_parent(&s.metadata.path, None).await,
                "Failed to synchronize session history",
            )?;
            // A concurrent explicit retirement or a replaced lease fence must
            // never return an apparently valid durability observation.
            s.ensure_writer_lease().await?;
            if !s.writer_lease_held() {
                return Err(SessionError::storage(
                    "session writer lease was lost during history synchronization",
                ));
            }
            Ok(HistoryIdentity {
                revision: s.state.lock().await.sequence(),
                generation: s.generation.load(Ordering::Acquire),
            })
        })
        .await
    }

    /// Wait for the append that is in flight, if any, to settle.
    ///
    /// Every mutating method serialises through `self.tail` and holds it for the
    /// whole stamp -> persist -> apply sequence, so acquiring it here waits for a
    /// write that has already been admitted. `self.append` would not do: it is
    /// released once the bytes are handed to the writer, which happens before the
    /// caller's `await` on the append returns.
    async fn drain(&self) {
        let _reservation = self.tail.lock().await;
        self.progress.drain().await;
    }
}

impl JsonlSessionStorage {
    async fn create_lane_owned(&self, lane: &str, at: Option<&str>) -> SessionResult<()> {
        let lane = lane.to_string();
        let at = at.map(|s| s.to_string());
        let state = self.state.lock().await;
        state.validate_new_lane(&lane)?;
        state.validate_target(at.as_deref())?;
        let seq = state.next_sequence();
        let mutation = SessionMutation::Lane {
            seq,
            lane: lane.clone(),
            leaf_id: at,
        };
        drop(state);
        self.append_mutation_line(&mutation).await?;
        let mut state = self.state.lock().await;
        state.apply_mutation(mutation)?;
        Ok(())
    }

    async fn move_lane_owned(&self, lane: &str, to: Option<&str>) -> SessionResult<()> {
        let lane = lane.to_string();
        let to = to.map(|s| s.to_string());
        let state = self.state.lock().await;
        state.require_lane(&lane)?;
        state.validate_target(to.as_deref())?;
        let seq = state.next_sequence();
        let mutation = SessionMutation::Lane {
            seq,
            lane,
            leaf_id: to,
        };
        drop(state);
        self.append_mutation_line(&mutation).await?;
        let mut state = self.state.lock().await;
        state.apply_mutation(mutation)?;
        Ok(())
    }

    async fn append_entry_owned(
        &self,
        entry: ProvisionedEntry,
        lane: &str,
    ) -> SessionResult<Entry> {
        let state = self.state.lock().await;
        let parent_id = state.require_lane(lane)?;
        state.validate_unused_id(&entry.id)?;
        let seq = state.next_sequence();
        let timestamp = self.clock.now_ms();
        let full = provisioned_into_entry(entry, seq, parent_id, timestamp);
        let mutation = SessionMutation::Entry {
            seq,
            timestamp,
            lane: Some(lane.to_string()),
            entry: full,
        };
        drop(state);
        self.append_mutation_line(&mutation).await?;
        let mut state = self.state.lock().await;
        match state.apply_mutation(mutation)? {
            ApplyOutcome::Entry(stamped) => Ok(stamped),
            _ => Err(SessionError::storage("append_entry did not persist")),
        }
    }

    async fn append_record_and_entry_owned(
        &self,
        record: LaneRecord,
        entry: ProvisionedEntry,
        lane: &str,
    ) -> SessionResult<(LaneRecord, Entry)> {
        let state = self.state.lock().await;
        let record_lane = record.lane().to_string();
        state.require_lane(&record_lane)?;
        state.validate_unused_id(record.id())?;
        if matches!(record, LaneRecord::OperationStarted(_)) {
            if let Some(current) = state.find_open_operations(&record_lane, Some(1))?.first() {
                return Err(SessionError::storage(format!(
                    "Lane {} already has an open operation {}",
                    record_lane, current.base.id
                )));
            }
        }
        let parent_id = state.require_lane(lane)?;
        state.validate_unused_id(&entry.id)?;
        if entry.id == record.id() {
            return Err(SessionError::already_exists(format!(
                "Session id already exists: {}",
                entry.id
            )));
        }
        let record_seq = state.next_sequence();
        let stamped_record = stamp_record(record, record_seq, record_lane, self.clock.now_ms());
        let record_mutation = SessionMutation::Record {
            record: stamped_record,
        };
        let entry_timestamp = self.clock.now_ms();
        let entry_mutation = SessionMutation::Entry {
            seq: record_seq + 1,
            timestamp: entry_timestamp,
            lane: Some(lane.to_string()),
            entry: provisioned_into_entry(entry, record_seq + 1, parent_id, entry_timestamp),
        };
        let mut encoded = Vec::with_capacity(512);
        encode_mutation_into(&record_mutation, &mut encoded);
        encode_mutation_into(&entry_mutation, &mut encoded);
        drop(state);
        self.append_encoded_bytes(encoded).await?;
        let mut state = self.state.lock().await;
        let committed_record = match state.apply_mutation(record_mutation)? {
            ApplyOutcome::Record(stamped) => stamped,
            _ => return Err(SessionError::storage("append_record did not persist")),
        };
        let committed_entry = match state.apply_mutation(entry_mutation)? {
            ApplyOutcome::Entry(stamped) => stamped,
            _ => return Err(SessionError::storage("append_entry did not persist")),
        };
        Ok((committed_record, committed_entry))
    }

    async fn append_record_entry_and_record_owned(
        &self,
        before: LaneRecord,
        entry: ProvisionedEntry,
        lane: &str,
        after: LaneRecord,
    ) -> SessionResult<(LaneRecord, Entry, LaneRecord)> {
        let state = self.state.lock().await;
        let before_lane = before.lane().to_string();
        let after_lane = after.lane().to_string();
        state.require_lane(&before_lane)?;
        state.require_lane(lane)?;
        state.require_lane(&after_lane)?;
        state.validate_unused_id(before.id())?;
        state.validate_unused_id(&entry.id)?;
        state.validate_unused_id(after.id())?;
        if before.id() == entry.id || before.id() == after.id() || entry.id == after.id() {
            return Err(SessionError::already_exists(
                "Session mutation ids must be distinct",
            ));
        }
        // Check only the touched lanes through borrowed state predicates. This
        // avoids cloning operation payloads for common non-start triples while
        // still modeling the before record before validating an after-start.
        let before_starts = matches!(before, LaneRecord::OperationStarted(_));
        if before_starts && state.has_open_operation_except(&before_lane, None) {
            return Err(SessionError::storage(format!(
                "Lane {} already has an open operation",
                before_lane
            )));
        }
        if matches!(after, LaneRecord::OperationStarted(_)) {
            let before_frees_matching = match &before {
                LaneRecord::OperationFinished(finished) if before_lane == after_lane => {
                    Some(finished.run_id.as_str())
                }
                _ => None,
            };
            let effective_open = if before_starts && before_lane == after_lane {
                true
            } else {
                state.has_open_operation_except(&after_lane, before_frees_matching)
            };
            if effective_open {
                return Err(SessionError::storage(format!(
                    "Lane {} already has an open operation",
                    after_lane
                )));
            }
        }
        let parent_id = state.require_lane(lane)?;
        let first_seq = state.next_sequence();
        let before_mutation = SessionMutation::Record {
            record: stamp_record(before, first_seq, before_lane, self.clock.now_ms()),
        };
        let entry_timestamp = self.clock.now_ms();
        let entry_mutation = SessionMutation::Entry {
            seq: first_seq + 1,
            timestamp: entry_timestamp,
            lane: Some(lane.to_string()),
            entry: provisioned_into_entry(entry, first_seq + 1, parent_id, entry_timestamp),
        };
        let after_mutation = SessionMutation::Record {
            record: stamp_record(after, first_seq + 2, after_lane, self.clock.now_ms()),
        };
        let mut encoded = Vec::with_capacity(768);
        encode_mutation_into(&before_mutation, &mut encoded);
        encode_mutation_into(&entry_mutation, &mut encoded);
        encode_mutation_into(&after_mutation, &mut encoded);
        drop(state);

        self.append_encoded_bytes(encoded).await?;
        let mut state = self.state.lock().await;
        let committed_before = match state.apply_mutation(before_mutation)? {
            ApplyOutcome::Record(stamped) => stamped,
            _ => return Err(SessionError::storage("before record did not persist")),
        };
        let committed_entry = match state.apply_mutation(entry_mutation)? {
            ApplyOutcome::Entry(stamped) => stamped,
            _ => return Err(SessionError::storage("entry did not persist")),
        };
        let committed_after = match state.apply_mutation(after_mutation)? {
            ApplyOutcome::Record(stamped) => stamped,
            _ => return Err(SessionError::storage("after record did not persist")),
        };
        Ok((committed_before, committed_entry, committed_after))
    }

    async fn append_record_owned(&self, record: LaneRecord) -> SessionResult<LaneRecord> {
        self.append_record_batch_owned(vec![record])
            .await?
            .pop()
            .ok_or_else(|| SessionError::storage("append_record returned no record"))
    }

    async fn append_records_owned(
        &self,
        records: Vec<LaneRecord>,
    ) -> SessionResult<Vec<LaneRecord>> {
        self.append_record_batch_owned(records).await
    }
    async fn set_name_owned(&self, name: Option<&str>) -> SessionResult<()> {
        let state = self.state.lock().await;
        let seq = state.next_sequence();
        let mutation = SessionMutation::FactName {
            seq,
            name: name.map(|s| s.to_string()),
        };
        drop(state);
        self.append_mutation_line(&mutation).await?;
        let mut state = self.state.lock().await;
        state.apply_mutation(mutation)?;
        Ok(())
    }
}

impl JsonlSessionStorage {
    async fn set_label_owned(&self, id: &str, label: Option<&str>) -> SessionResult<()> {
        let state = self.state.lock().await;
        state.validate_target(Some(id))?;
        let seq = state.next_sequence();
        let mutation = SessionMutation::FactLabel {
            seq,
            target_id: id.to_string(),
            label: label.map(|s| s.to_string()),
        };
        drop(state);
        self.append_mutation_line(&mutation).await?;
        let mut state = self.state.lock().await;
        state.apply_mutation(mutation)?;
        Ok(())
    }
}

/// Whether a raw JSONL line is an append of transient assistant-frame progress.
///
/// This intentionally only identifies the record envelope. The nested frame is
/// allowed to fail schema decoding; ordinary records must remain strict.
fn is_assistant_frame_append(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
        return false;
    };
    value.get("kind").and_then(serde_json::Value::as_str) == Some("record")
        && value.get("type").and_then(serde_json::Value::as_str) == Some("assistant_frame")
        && value.get("op").and_then(serde_json::Value::as_str) == Some("append")
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PublicationStage {
    Populating,
    SyncingStagedFile,
    Publishing,
}

pub(super) struct FilePublicationError {
    pub(super) stage: PublicationStage,
    error: SessionError,
}

impl From<FilePublicationError> for SessionError {
    fn from(error: FilePublicationError) -> Self {
        error.error
    }
}

/// Build a complete sibling temporary file, then atomically rename it over the
/// destination. Mirrors TS `publishFileAtomically`.
///
/// The populate callback must create/overwrite `tempPath` with the complete
/// file; the destination is untouched until the rename commits, so a crash
/// while populating leaves only the ignored `.tmp`. Per-destination
/// serialization is the caller's responsibility (the storage holds its `tail`
/// mutex; the repo holds its create-destination set).
pub(super) async fn publish_file_atomically<F>(
    fs: &Arc<dyn FileSystem>,
    destination_path: &str,
    populate: F,
) -> Result<(), FilePublicationError>
where
    F: for<'a> FnOnce(
        &'a Arc<dyn FileSystem>,
        &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = SessionResult<()>> + Send + 'a>,
    >,
{
    let temp_path = format!("{destination_path}.tmp");
    // Mirror the TS `try { populate; rename } catch { remove(tempPath) }` shape:
    // the staged `.tmp` is best-effort removed on ANY failure (staging or
    // rename), so a crash/failure never leaves a partial `.tmp` behind. The
    // original destination is untouched until the rename commits.
    let mut stage = PublicationStage::Populating;
    let result: SessionResult<()> = (async {
        populate(fs, &temp_path).await?;
        // A successful write/flush only establishes visibility. Backends with
        // physical durability support sync the complete staged file before
        // publication, then sync the containing directory after rename.
        stage = PublicationStage::SyncingStagedFile;
        file_result(
            fs.sync_file(&temp_path, false, None).await,
            &format!("Failed to sync staged file {destination_path}"),
        )?;
        stage = PublicationStage::Publishing;
        file_result(
            fs.rename_file(&temp_path, destination_path, None).await,
            &format!("Failed to publish staged file {destination_path}"),
        )?;
        let absolute = file_result(
            fs.absolute_path(destination_path, None).await,
            &format!("Failed to resolve published file {destination_path}"),
        )?;
        if let Some(parent) = absolute.parent() {
            file_result(
                fs.sync_directory(&parent.to_string_lossy(), None).await,
                &format!("Failed to sync publication directory {destination_path}"),
            )?;
        }
        Ok(())
    })
    .await;
    if result.is_err() {
        // Best-effort cleanup; preserve the original error.
        let _ = fs.remove(&temp_path, false, true, None).await;
    }
    result.map_err(|error| FilePublicationError { stage, error })
}

/// Result of scanning a JSONL history for frames a `clear_run` already retired.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetiredFrameGcReport {
    /// Total physical lines after the header.
    pub lines: usize,
    /// `assistant_frame` `append` lines that a later `clear_run` of the same run
    /// makes unreachable.
    pub retired_frames: usize,
    /// Lines that must be kept (everything that is not a retired frame).
    pub kept_lines: usize,
    /// Bytes before / after the rewrite.
    pub bytes_before: usize,
    pub bytes_after: usize,
}

impl RetiredFrameGcReport {
    /// Whether a rewrite would actually change the file.
    pub fn would_rewrite(&self) -> bool {
        self.retired_frames > 0
    }
}

/// Plan (and optionally apply) an offline compaction of retired stream frames.
///
/// Mirrors the write-side half of fork issue DavidHinton-xcpc/pi-rust#14 §4
/// PR-D. Only `assistant_frame` rows whose `op` is `append` are candidates, and
/// only when the **same run** has a later `clear_run` marker (the reducer's
/// retirement rule: an append at or after its own clear marker stays visible —
/// see `cold_frames::retires_append`). Every other line is preserved verbatim,
/// and sequences are never renumbered, so subsequent appends stay consistent.
///
/// The header is kept as-is. A run without a `clear_run` keeps all its frames:
/// `frame_progress::salvage_run_frames` replays them after a crash.
///
/// Retired rows keep their id/seq/lane and are republished with the `frame`
/// payload stripped: the reducer treats a retired row as fully retired
/// regardless of its body (state.rs "the file still holds them, so they stay
/// taken"), so the ID-reservation contract survives compaction through the
/// ordinary replay path — no tombstone sidecar or migration is needed.
///
/// `dry_run = true` only reports; nothing is written.
///
/// Preconditions and staleness contract: the caller must hold the session's
/// exclusive lock (the CLI's `session gc` claims the OS file lock per file).
/// As a deterministic guard for callers without an enforceable lock, the
/// rewrite refuses to publish unless a re-read inside the publication window is
/// byte-identical to the snapshot the plan was built from: an append
/// acknowledged after that snapshot makes compaction fail with an error,
/// leaving the destination untouched, instead of dropping it.
///
/// Unlike `load`, this does **not** repair or interpret the file: a header-only
/// file with no mutations is a no-op, and an unreadable/torn tail is left
/// untouched (the rewrite is refused rather than guessed).
#[allow(clippy::too_many_lines)]
pub async fn compact_retired_frames(
    fs: Arc<dyn FileSystem>,
    path: &str,
    dry_run: bool,
) -> SessionResult<RetiredFrameGcReport> {
    let content = file_result(
        fs.read_text_file(path, None).await,
        &format!("Failed to read session {path}"),
    )?;
    let plan = plan_retired_frame_gc(&content, path)?;
    if dry_run || !plan.would_rewrite() {
        return Ok(plan.report(content.len()));
    }

    let rewritten = plan.encode();
    let report = plan.report(content.len());
    let fs_for_write = fs.clone();
    let path_owned = path.to_string();
    publish_file_atomically(&fs, path, move |fs, temp_path| {
        let rewritten = rewritten.clone();
        let snapshot = content.clone();
        let path_owned = path_owned.clone();
        Box::pin(async move {
            let _ = fs_for_write;
            file_result(
                fs.write_file(temp_path, FileContent::Text(rewritten), None)
                    .await,
                &format!("Failed to stage retired-frame compaction {path_owned}"),
            )?;
            // Last-instant staleness check: the published replacement must
            // still be built from the current file. An append acknowledged
            // after the snapshot read lands here as a mismatch; publication is
            // refused and the staged `.tmp` removed, so the acknowledged bytes
            // stay in the destination. A caller holding the exclusive lock
            // never reaches this arm; the check keeps lock-less callers from
            // silently dropping acknowledged appends.
            let current = file_result(
                fs.read_text_file(&path_owned, None).await,
                &format!("Failed to recheck session {path_owned}"),
            )?;
            if current != snapshot {
                return Err(SessionError::invalid_entry(format!(
                    "Session {path_owned} changed during retired-frame compaction; reopen it and retry"
                )));
            }
            Ok(())
        })
    })
    .await?;
    Ok(report)
}

/// A decided compaction: which physical lines to keep, and which kept lines are
/// retired appends whose payload is stripped on republication.
struct RetiredFrameGcPlan<'a> {
    /// `(raw line, strip payload)` for the header plus every kept line, in
    /// file order.
    kept: Vec<(&'a str, bool)>,
    retired_frames: usize,
}

impl RetiredFrameGcPlan<'_> {
    fn would_rewrite(&self) -> bool {
        self.retired_frames > 0
    }

    /// Encode the replacement file. Retired appends are re-encoded without
    /// their `frame` payload (see the [`compact_retired_frames`] contract); the
    /// authoritative codec round-trips them, so id/seq/lane stay reserved while
    /// the dominant bytes disappear.
    fn encode(&self) -> String {
        let mut rewritten = String::new();
        for (line, strip) in &self.kept {
            if *strip {
                rewritten.push_str(&encode_without_retired_payload(line));
            } else {
                rewritten.push_str(line);
            }
            rewritten.push('\n');
        }
        rewritten
    }

    fn report(&self, bytes_before: usize) -> RetiredFrameGcReport {
        let bytes_after = if self.would_rewrite() {
            self.encode().len()
        } else {
            bytes_before
        };
        RetiredFrameGcReport {
            lines: self.kept.len().saturating_sub(1) + self.retired_frames,
            retired_frames: self.retired_frames,
            kept_lines: self.kept.len().saturating_sub(1),
            bytes_before,
            bytes_after,
        }
    }
}

/// Re-encode one assistant-frame append line without its payload.
fn encode_without_retired_payload(line: &str) -> String {
    match parse_mutation(line) {
        Ok(SessionMutation::Record {
            record: LaneRecord::AssistantFrame(mut frame),
        }) if frame.op == crate::session::types::AssistantFrameOp::Append => {
            frame.frame = None;
            let mut encoded = Vec::new();
            encode_mutation_into(
                &SessionMutation::Record {
                    record: LaneRecord::AssistantFrame(frame),
                },
                &mut encoded,
            );
            // encode_mutation_into terminates with '\n'; the caller adds the
            // newline for every kept line uniformly.
            let encoded = String::from_utf8(encoded).unwrap_or_else(|_| line.to_owned());
            encoded
                .strip_suffix('\n')
                .map(str::to_owned)
                .unwrap_or(encoded)
        }
        // Only decided retired appends get here; anything else stays verbatim.
        _ => line.to_owned(),
    }
}

/// Decide which lines a compaction keeps. An unparseable line is kept
/// verbatim: this pass must never delete something it does not understand.
fn plan_retired_frame_gc<'a>(
    content: &'a str,
    path: &str,
) -> SessionResult<RetiredFrameGcPlan<'a>> {
    let mut physical_lines: Vec<&str> = content.split('\n').collect();
    if physical_lines.last() == Some(&"") {
        physical_lines.pop();
    }
    if physical_lines.is_empty() {
        return Err(SessionError::invalid_entry(format!(
            "Session {path} is empty"
        )));
    }
    parse_header(physical_lines[0])
        .map_err(|e| SessionError::invalid_entry(format!("Session {path} {e}")))?;

    // Pass 1: the last clear_run seq per run. A later clear supersedes an
    // earlier one, so only the maximum matters.
    let mut clears: HashMap<String, u64> = HashMap::new();
    for line in physical_lines.iter().skip(1) {
        if let Ok(SessionMutation::Record {
            record: LaneRecord::AssistantFrame(frame),
        }) = parse_mutation(line)
        {
            if frame.op == crate::session::types::AssistantFrameOp::ClearRun {
                let entry = clears.entry(frame.run_id.clone()).or_insert(frame.base.seq);
                *entry = (*entry).max(frame.base.seq);
            }
        }
    }

    // Pass 2: decide per line. An append already stripped by a previous pass
    // (`frame: null`/absent) is not a candidate again: its identity row is kept
    // verbatim, so the rewrite stays idempotent.
    let mut kept: Vec<(&str, bool)> = Vec::with_capacity(physical_lines.len());
    kept.push((physical_lines[0], false));
    let mut retired = 0usize;
    for line in physical_lines.iter().skip(1) {
        let is_retired_append = matches!(
            parse_mutation(line),
            Ok(SessionMutation::Record {
                record: LaneRecord::AssistantFrame(frame),
            }) if frame.op == crate::session::types::AssistantFrameOp::Append
                && frame.frame.is_some()
                && clears
                    .get(&frame.run_id)
                    .is_some_and(|clear_seq| frame.base.seq < *clear_seq)
        );
        if is_retired_append {
            retired += 1;
            kept.push((line, true));
        } else {
            kept.push((line, false));
        }
    }
    Ok(RetiredFrameGcPlan {
        kept,
        retired_frames: retired,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::memory::{CounterIdGenerator, FakeClock};
    use crate::session::state::SessionState;
    use crate::session::types::{
        AssistantFrameOp, AssistantFrameRecord, EntryOrder, HistoryIdentity, OperationIntent,
        OperationStartedRecord, ProvisionedEntry, ProvisionedKind, RecordBase,
    };

    #[tokio::test]
    async fn context_projection_matches_jsonl_branch_query() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let storage = JsonlSessionStorage::create(
            fs,
            "/context.jsonl",
            header(),
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        )
        .await
        .unwrap();
        for (id, text) in [("e1", "old"), ("e2", "visible"), ("e3", "latest")] {
            storage
                .append_entry(
                    ProvisionedEntry {
                        id: id.into(),
                        kind: ProvisionedKind::Message {
                            message: rpi_ai::UserMessage::new(text, 0).into(),
                            terminate: None,
                        },
                    },
                    "main",
                )
                .await
                .unwrap();
        }
        let bounds = BranchBounds {
            stop_at_type: Some("message".into()),
            ..Default::default()
        };
        let actual = storage.context_on_branch(&bounds, "e3").await.unwrap();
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
        assert_eq!(actual.messages, expected.messages);
    }

    #[tokio::test]
    async fn append_returns_the_owned_payload_but_keeps_storage_defensive() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let jsonl = JsonlSessionStorage::create(
            fs,
            "/owned.jsonl",
            header(),
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        )
        .await
        .unwrap();
        let memory = crate::session::memory::InMemorySessionStorage::new(
            SessionMetadata {
                id: "memory".into(),
                created_at: 0,
                parent_session_id: None,
            },
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        );
        let storages: Vec<Arc<dyn SessionStorage>> = vec![Arc::new(jsonl), Arc::new(memory)];
        for storage in storages {
            let text = "owned append".repeat(4096);
            let original_pointer = text.as_ptr() as usize;
            let expected = text.clone();
            let mut returned = storage
                .append_entry(
                    ProvisionedEntry {
                        id: "entry".into(),
                        kind: ProvisionedKind::Message {
                            message: rpi_ai::UserMessage::new(text, 0).into(),
                            terminate: None,
                        },
                    },
                    "main",
                )
                .await
                .unwrap();
            let Entry::Message(message) = &mut returned else {
                panic!("expected message")
            };
            let rpi_agent::AgentMessage::User(user) = &mut message.message else {
                panic!("expected user")
            };
            let rpi_ai::UserContent::Text(text) = &mut user.content else {
                panic!("expected text")
            };
            assert_eq!(text.as_ptr() as usize, original_pointer);
            text.clear();
            let Entry::Message(stored) = storage.get_entry("entry").await.unwrap().unwrap() else {
                panic!("expected stored message")
            };
            let rpi_agent::AgentMessage::User(user) = stored.message else {
                panic!("expected stored user")
            };
            assert_eq!(user.content, rpi_ai::UserContent::Text(expected));

            let payload = "owned frame".repeat(4096);
            let original_pointer = payload.as_ptr() as usize;
            let expected = payload.clone();
            let mut returned = storage
                .append_record(LaneRecord::AssistantFrame(
                    crate::session::types::AssistantFrameRecord {
                        base: RecordBase {
                            id: "frame".into(),
                            seq: 0,
                            lane: "main".into(),
                            timestamp: 0,
                        },
                        run_id: "run".into(),
                        stream_index: 0,
                        op: crate::session::types::AssistantFrameOp::Append,
                        frame: Some(serde_json::Value::String(payload)),
                    },
                ))
                .await
                .unwrap();
            let LaneRecord::AssistantFrame(frame) = &mut returned else {
                panic!("expected frame")
            };
            let Some(serde_json::Value::String(payload)) = &mut frame.frame else {
                panic!("expected frame payload")
            };
            assert_eq!(payload.as_ptr() as usize, original_pointer);
            payload.clear();
            let records = storage.find_records(&RecordQuery::default()).await.unwrap();
            let LaneRecord::AssistantFrame(frame) = &records[0] else {
                panic!("expected stored frame")
            };
            assert_eq!(frame.frame, Some(serde_json::Value::String(expected)));
        }
    }

    #[tokio::test]
    async fn append_records_batches_frame_records_with_contiguous_sequences() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let storage = JsonlSessionStorage::create(
            fs,
            "/batch.jsonl",
            header(),
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        )
        .await
        .unwrap();
        let frame = |id: &str| {
            LaneRecord::AssistantFrame(crate::session::types::AssistantFrameRecord {
                base: RecordBase {
                    id: id.into(),
                    seq: 0,
                    lane: "main".into(),
                    timestamp: 0,
                },
                run_id: "run".into(),
                stream_index: 0,
                op: crate::session::types::AssistantFrameOp::Append,
                frame: Some(serde_json::json!({"id": id})),
            })
        };
        let returned = storage
            .append_records(vec![frame("frame-1"), frame("frame-2")])
            .await
            .unwrap();
        assert_eq!(
            returned.iter().map(LaneRecord::seq).collect::<Vec<_>>(),
            [1, 2]
        );
        let stored = storage.find_records(&RecordQuery::default()).await.unwrap();
        assert_eq!(stored.len(), 2);
        let mut ids = stored.iter().map(|record| record.id()).collect::<Vec<_>>();
        ids.sort_unstable();
        assert_eq!(ids, ["frame-1", "frame-2"]);
    }

    fn user_msg(text: &str) -> rpi_agent::message::AgentMessage {
        rpi_agent::message::AgentMessage::User(rpi_ai::types::UserMessage::new(text, 1))
    }

    fn header() -> JsonlV4Header {
        JsonlV4Header::new(
            "sess-1".into(),
            1_700_000_000_000,
            "/cwd".into(),
            None,
            None,
            None,
        )
    }

    #[tokio::test]
    async fn replacement_publishes_canonical_history_and_persists_generation() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "replacement.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let appended = storage
            .append_entry(
                ProvisionedEntry {
                    id: "e1".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("replacement"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();
        let progress = storage
            .append_progress(vec![AssistantFrameRecord {
                base: RecordBase {
                    id: "replacement-progress".into(),
                    seq: 0,
                    lane: "main".into(),
                    timestamp: 0,
                },
                run_id: "replacement-run".into(),
                stream_index: 0,
                op: AssistantFrameOp::Append,
                frame: Some(serde_json::json!({"text":"pending"})),
            }])
            .await
            .unwrap();
        let entry = storage.get_entry("e1").await.unwrap().unwrap();
        let stale =
            JsonlSessionStorage::load(fs.clone(), "replacement.jsonl", clock.clone(), ids.clone())
                .await
                .unwrap();
        let state = storage
            .state
            .lock()
            .await
            .clone()
            .into_detached()
            .await
            .unwrap();
        let stale_state = state.clone();
        let stale_entry = entry.clone();
        let identity = storage
            .replace_history_if_revision_and_generation(
                1,
                0,
                HistoryReplacement {
                    state,
                    canonical_mutations: Some(vec![SessionMutation::Entry {
                        seq: appended.seq(),
                        timestamp: entry.base().timestamp,
                        lane: Some("main".into()),
                        entry: entry.clone(),
                    }]),
                },
            )
            .await
            .unwrap();
        assert_eq!(identity.revision, 1);
        assert_eq!(identity.generation, 1);
        assert_eq!(
            storage.history_identity().await.unwrap(),
            HistoryIdentity {
                revision: 1,
                generation: 1
            }
        );
        assert_eq!(storage.history_generation().await.unwrap(), 1);
        // Let the deliberately stale binding reach its CAS/header checks
        // rather than being rejected first by the live writer lease.
        storage.release_writer_lease();
        let stale_error = stale
            .replace_history_if_revision_and_generation(
                1,
                0,
                HistoryReplacement {
                    state: stale_state,
                    canonical_mutations: Some(vec![SessionMutation::Entry {
                        seq: appended.seq(),
                        timestamp: stale_entry.base().timestamp,
                        lane: Some("main".into()),
                        entry: stale_entry,
                    }]),
                },
            )
            .await
            .unwrap_err();
        assert!(stale_error.to_string().contains("header identity conflict"));
        let reopened = JsonlSessionStorage::load(fs, "replacement.jsonl", clock, ids)
            .await
            .unwrap();
        assert_eq!(
            reopened.history_identity().await.unwrap(),
            HistoryIdentity {
                revision: 1,
                generation: 1
            }
        );
        assert_eq!(reopened.history_generation().await.unwrap(), 1);
        assert_eq!(
            reopened.read_progress("replacement-run").await.unwrap(),
            progress
        );
        assert!(reopened.get_entry("e1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn checkpoint_replacement_publishes_metadata_and_reopens() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "checkpoint.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        storage
            .append_entry(
                ProvisionedEntry {
                    id: "checkpoint-entry".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("checkpoint").into(),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();
        let state = storage
            .state
            .lock()
            .await
            .clone()
            .into_detached()
            .await
            .unwrap();
        let before_bytes = storage.history_physical_bytes().await.unwrap();
        assert!(before_bytes.is_some_and(|bytes| bytes > 0));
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
        let stale_checkpoint = state
            .history_checkpoint(HistoryIdentity {
                revision: 1,
                generation: 0,
            })
            .unwrap();
        assert!(storage
            .replace_history_with_checkpoint_if_revision_and_generation(1, 0, stale_checkpoint)
            .await
            .is_err());
        let persisted = storage.history_checkpoint().await.unwrap().unwrap();
        assert!(persisted.receipt_archive.is_some());
        let content = fs.read_text_file("checkpoint.jsonl", None).await.unwrap();
        assert!(content.contains("rpiNativeDurableHistoryCheckpoint"));
        assert!(content.contains("receiptArchive"));
        assert_eq!(content.lines().count(), 1);
        assert_eq!(
            storage.history_physical_bytes().await.unwrap(),
            Some(content.len() as u64),
            "the physical-size observation must describe the published file"
        );

        let reopened = JsonlSessionStorage::load(fs, "checkpoint.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(reopened
            .get_entry("checkpoint-entry")
            .await
            .unwrap()
            .is_some());
        assert_eq!(reopened.history_identity().await.unwrap(), published);
        assert_eq!(
            reopened.history_physical_bytes().await.unwrap(),
            Some(content.len() as u64),
            "reopened JSONL must observe the same published physical image"
        );
    }

    #[tokio::test]
    async fn checkpoint_replacement_accounts_for_appended_history() {
        let temp = tempfile::tempdir().unwrap();
        let (fs, storage, clock, ids) = session_on_disk(&temp).await;
        let initial = storage.history_identity().await.unwrap();
        let checkpoint = SessionState::new().history_checkpoint(initial).unwrap();
        let first = storage
            .replace_history_with_checkpoint_if_revision_and_generation(
                initial.revision,
                initial.generation,
                checkpoint,
            )
            .await
            .unwrap();
        let stale =
            JsonlSessionStorage::load(fs.clone(), "session.jsonl", clock.clone(), ids.clone())
                .await
                .unwrap();
        storage
            .append_entry(provisioned_message("after-checkpoint"), "main")
            .await
            .unwrap();
        let before = fs.read_text_file("session.jsonl", None).await.unwrap();
        storage.release_writer_lease();
        let stale_image = SessionState::new().history_checkpoint(first).unwrap();
        let error = stale
            .replace_history_with_checkpoint_if_revision_and_generation(
                first.revision,
                first.generation,
                stale_image,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("revision conflict"));
        assert_eq!(
            fs.read_text_file("session.jsonl", None).await.unwrap(),
            before
        );
        stale.release_writer_lease();

        let current =
            JsonlSessionStorage::load(fs.clone(), "session.jsonl", clock.clone(), ids.clone())
                .await
                .unwrap();
        let identity = current.history_identity().await.unwrap();
        let state = current
            .state
            .lock()
            .await
            .clone()
            .into_detached()
            .await
            .unwrap();
        let published = current
            .replace_history_with_checkpoint_if_revision_and_generation(
                identity.revision,
                identity.generation,
                state.history_checkpoint(identity).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(published.revision, identity.revision);
        assert_eq!(published.generation, first.generation + 1);
        current.release_writer_lease();

        let reopened = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .unwrap();
        assert_eq!(reopened.history_identity().await.unwrap(), published);
        assert!(reopened
            .get_entry("after-checkpoint")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn replacement_rejects_an_external_append_without_overwriting_it() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "external.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let stale =
            JsonlSessionStorage::load(fs.clone(), "external.jsonl", clock.clone(), ids.clone())
                .await
                .unwrap();
        storage
            .append_entry(
                ProvisionedEntry {
                    id: "external-entry".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("external"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();
        let bytes_before = std::fs::read(temp.path().join("external.jsonl")).unwrap();
        storage.release_writer_lease();
        let error = stale
            .replace_history_if_revision_and_generation(
                0,
                0,
                HistoryReplacement {
                    state: SessionState::new(),
                    canonical_mutations: Some(Vec::new()),
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("revision conflict"));
        assert_eq!(
            std::fs::read(temp.path().join("external.jsonl")).unwrap(),
            bytes_before
        );
        let reopened = JsonlSessionStorage::load(fs, "external.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(reopened
            .get_entry("external-entry")
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn reusable_os_append_keeps_each_acknowledged_entry_visible_to_reload() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "session.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        for index in 0..3 {
            let id = format!("e{index}");
            storage
                .append_entry(
                    ProvisionedEntry {
                        id: id.clone(),
                        kind: ProvisionedKind::Message {
                            message: user_msg("visible 🐈"),
                            terminate: None,
                        },
                    },
                    "main",
                )
                .await
                .unwrap();
            let reader =
                JsonlSessionStorage::load(fs.clone(), "session.jsonl", clock.clone(), ids.clone())
                    .await
                    .unwrap();
            assert!(reader.get_entry(&id).await.unwrap().is_some());
            assert_eq!(
                reader
                    .find_entries(&EntryQuery::default())
                    .await
                    .unwrap()
                    .len(),
                index + 1
            );
        }
    }

    #[tokio::test]
    async fn cached_append_reopens_after_an_atomic_session_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "session.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let provisioned = |id: &str| ProvisionedEntry {
            id: id.into(),
            kind: ProvisionedKind::Message {
                message: user_msg(id),
                terminate: None,
            },
        };
        storage
            .append_entry(provisioned("before"), "main")
            .await
            .unwrap();
        let prefix = fs.read_text_file("session.jsonl", None).await.unwrap();
        fs.write_file("replacement.tmp", FileContent::Text(prefix), None)
            .await
            .unwrap();
        fs.rename_file("replacement.tmp", "session.jsonl", None)
            .await
            .unwrap();
        storage
            .append_entry(provisioned("after"), "main")
            .await
            .unwrap();
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(reloaded.get_entry("after").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn cached_append_reopens_after_a_native_file_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "session.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let entry = |id: &str| ProvisionedEntry {
            id: id.into(),
            kind: ProvisionedKind::Message {
                message: user_msg(id),
                terminate: None,
            },
        };
        storage
            .append_entry(entry("before-native"), "main")
            .await
            .unwrap();
        let path = temp.path().join("session.jsonl");
        let replacement = temp.path().join("replacement.tmp");
        std::fs::write(&replacement, std::fs::read(&path).unwrap()).unwrap();
        // Deliberately bypass FileSystem: editors, plugins and subprocesses can
        // replace a path without updating any process-local generation counter.
        std::fs::rename(&replacement, &path).unwrap();
        storage
            .append_entry(entry("after-native"), "main")
            .await
            .unwrap();
        assert!(storage.get_entry("after-native").await.unwrap().is_some());
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(
            reloaded.get_entry("after-native").await.unwrap().is_some(),
            "an acknowledged append must reach the current file"
        );
    }

    struct RefusingAppend(Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for RefusingAppend {
        fn drop(&mut self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
    #[async_trait::async_trait]
    impl rpi_tools::env::AppendFile for RefusingAppend {
        async fn append(&mut self, _: &[u8]) -> Result<(), rpi_tools::FileError> {
            Err(rpi_tools::FileError::new(
                rpi_tools::FileErrorCode::Unknown,
                "injected append failure",
            ))
        }
    }

    #[tokio::test]
    async fn failed_append_does_not_commit_state_and_discards_the_failed_writer() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let storage = JsonlSessionStorage::create(
            fs,
            "/s.jsonl",
            header(),
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        )
        .await
        .unwrap();
        let freed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        *storage.append.lock().await = Some(Box::new(RefusingAppend(Arc::clone(&freed))));
        let entry = ProvisionedEntry {
            id: "retry".into(),
            kind: ProvisionedKind::Message {
                message: user_msg("retry"),
                terminate: None,
            },
        };
        assert!(storage.append_entry(entry.clone(), "main").await.is_err());
        assert!(storage.get_entry("retry").await.unwrap().is_none());
        assert_eq!(freed.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(storage.append_entry(entry, "main").await.unwrap().seq(), 1);
    }

    /// How a reusable append handle left the file when it reported failure.
    #[derive(Clone, Copy)]
    enum Tear {
        /// The first half of the line landed, then the write failed.
        Half,
        /// The whole line landed, but the write still reported failure.
        Whole,
        /// Bytes that are not a prefix of the line.
        Foreign,
    }

    /// A reusable append handle that writes part of a line and then fails, the
    /// way `write_all` does when the disk fills or an I/O error interrupts it.
    struct TearingAppend {
        fs: Arc<dyn FileSystem>,
        path: String,
        tear: Tear,
    }

    #[async_trait::async_trait]
    impl rpi_tools::env::AppendFile for TearingAppend {
        async fn append(&mut self, bytes: &[u8]) -> Result<(), rpi_tools::FileError> {
            let torn: &[u8] = match self.tear {
                Tear::Half => &bytes[..bytes.len() / 2],
                Tear::Whole => bytes,
                Tear::Foreign => b"XYZ",
            };
            self.fs
                .append_file(
                    &self.path,
                    FileContent::Text(String::from_utf8_lossy(torn).into_owned()),
                    None,
                )
                .await?;
            Err(rpi_tools::FileError::new(
                rpi_tools::FileErrorCode::Unknown,
                "injected partial write",
            ))
        }
    }

    fn provisioned_message(id: &str) -> ProvisionedEntry {
        ProvisionedEntry {
            id: id.into(),
            kind: ProvisionedKind::Message {
                message: user_msg(id),
                terminate: None,
            },
        }
    }

    /// A session on a real directory, so the retry uses the production reusable
    /// append handle rather than the one-shot fallback.
    async fn session_on_disk(
        temp: &tempfile::TempDir,
    ) -> (
        Arc<dyn FileSystem>,
        JsonlSessionStorage,
        Arc<dyn Clock>,
        Arc<dyn IdGenerator>,
    ) {
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "session.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        (fs, storage, clock, ids)
    }

    async fn install_tearing_writer(
        storage: &JsonlSessionStorage,
        fs: &Arc<dyn FileSystem>,
        tear: Tear,
    ) {
        *storage.append.lock().await = Some(Box::new(TearingAppend {
            fs: fs.clone(),
            path: "session.jsonl".into(),
            tear,
        }));
    }

    /// Real OS-backed storage with only rollback truncation unavailable. This
    /// models a second disk error after the append error without a runtime hook.
    struct RefuseRollback(Arc<dyn FileSystem>);
    macro_rules! rollback_failure_fs {
        ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
            #[async_trait::async_trait]
            impl FileSystem for RefuseRollback {
                fn cwd(&self) -> &std::path::Path { self.0.cwd() }
                async fn cleanup(&self) { self.0.cleanup().await; }
                async fn truncate_file(&self, _path: &str, _len: u64, _cancel: Option<&tokio_util::sync::CancellationToken>) -> Result<(), rpi_tools::FileError> {
                    Err(rpi_tools::FileError::new(rpi_tools::FileErrorCode::Unknown, "injected rollback truncation failure"))
                }
                $(async fn $name(&self, $($arg: $ty),*) -> Result<$ret, rpi_tools::FileError> {
                    self.0.$name($($arg),*).await
                })*
            }
        };
    }
    rollback_failure_fs! {
        absolute_path(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> std::path::PathBuf;
        join_path(parts: &[&str], cancel: Option<&tokio_util::sync::CancellationToken>) -> std::path::PathBuf;
        read_text_file(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> String;
        read_text_lines(path: &str, max_lines: Option<usize>, cancel: Option<&tokio_util::sync::CancellationToken>) -> Vec<String>;
        read_binary_file(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> Vec<u8>;
        write_file(path: &str, content: FileContent, cancel: Option<&tokio_util::sync::CancellationToken>) -> ();
        append_file(path: &str, content: FileContent, cancel: Option<&tokio_util::sync::CancellationToken>) -> ();
        open_append_file(path: &str) -> Option<Box<dyn rpi_tools::env::AppendFile>>;
        open_read_file(path: &str) -> Option<Arc<dyn rpi_tools::env::ReadFile>>;
        rename_file(source: &str, dest: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> ();
        file_info(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> rpi_tools::env::FileInfo;
        list_dir(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> Vec<rpi_tools::env::FileInfo>;
        canonical_path(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> std::path::PathBuf;
        exists(path: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> bool;
        create_dir(path: &str, recursive: bool, cancel: Option<&tokio_util::sync::CancellationToken>) -> ();
        remove(path: &str, recursive: bool, force: bool, cancel: Option<&tokio_util::sync::CancellationToken>) -> ();
        create_temp_dir(prefix: Option<&str>, cancel: Option<&tokio_util::sync::CancellationToken>) -> std::path::PathBuf;
        create_temp_file(prefix: &str, suffix: &str, cancel: Option<&tokio_util::sync::CancellationToken>) -> std::path::PathBuf;
    }

    #[tokio::test]
    async fn resource_transition_binding_append_failure_is_old_new_or_strict_recovery_required() {
        use crate::session::{Session, SessionValueWriter, SessionValues};
        const KEY: &str = "rpi.resource-selection.v1";
        for (tear, uncertain) in [
            (Tear::Whole, false),
            (Tear::Half, false),
            (Tear::Whole, true),
            (Tear::Half, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let (fs, mut storage, clock, ids) = session_on_disk(&temp).await;
            storage
                .append_entry(provisioned_message("preserved-message"), "main")
                .await
                .unwrap();
            let old = serde_json::json!({"declaration":{"selection":"A"},"inventory":{"extensions":["A"]},"revision":1});
            let new = serde_json::json!({"declaration":{"selection":"B"},"inventory":{"extensions":["B"]},"revision":2,
                "operationId":"stable-operation","operations":{"stable-operation":{"target":"B","revision":2,"fingerprint":"B-fingerprint"}}});
            SessionValueWriter::new(Session::new(Arc::new(storage.clone()), None))
                .set(KEY, old.clone())
                .await
                .unwrap();
            let before = fs.read_binary_file("session.jsonl", None).await.unwrap();
            let progress_before = fs
                .read_binary_file("session.jsonl.progress.jsonl", None)
                .await
                .unwrap();
            if uncertain {
                storage.fs = Arc::new(RefuseRollback(fs.clone()));
            }
            install_tearing_writer(&storage, &fs, tear).await;
            let writer = SessionValueWriter::new(Session::new(Arc::new(storage.clone()), None));
            assert!(writer.set(KEY, new.clone()).await.is_err());
            let bytes = fs.read_binary_file("session.jsonl", None).await.unwrap();
            assert!(
                bytes.starts_with(&before),
                "old history/binding prefix must survive"
            );
            assert_eq!(
                fs.read_binary_file("session.jsonl.progress.jsonl", None)
                    .await
                    .unwrap(),
                progress_before
            );
            // An error does not advance the in-process reducer, even when the
            // complete new coherent record is already visible on disk.
            assert_eq!(
                SessionValues::load(&Session::new(Arc::new(storage.clone()), None))
                    .await
                    .unwrap()
                    .get(KEY),
                Some(&old)
            );
            if uncertain {
                assert!(
                    writer.set(KEY, new.clone()).await.is_err(),
                    "uncertain owner must refuse further writes"
                );
            }
            let facts = JsonlSessionStorage::read_resource_transition_facts(
                fs.clone(),
                "session.jsonl",
                clock.clone(),
                ids.clone(),
            )
            .await;
            if uncertain && matches!(tear, Tear::Half) {
                assert!(
                    facts.is_err(),
                    "strict transition must require deliberate recovery of a torn record"
                );
                let prefix = JsonlSessionStorage::read_facts(
                    fs.clone(),
                    "session.jsonl",
                    clock.clone(),
                    ids.clone(),
                )
                .await
                .unwrap();
                assert_eq!(prefix.values.get(KEY), Some(&old));
            } else {
                let facts = facts.unwrap();
                assert_eq!(
                    facts.values.get(KEY),
                    Some(if uncertain { &new } else { &old }),
                    "no mixed declaration/inventory/revision/operation facts"
                );
                let reopened = JsonlSessionStorage::load_for_resource_transition(
                    fs.clone(),
                    "session.jsonl",
                    clock.clone(),
                    ids.clone(),
                )
                .await
                .unwrap();
                assert!(reopened
                    .get_entry("preserved-message")
                    .await
                    .unwrap()
                    .is_some());
            }
            assert_eq!(
                fs.read_binary_file("session.jsonl", None).await.unwrap(),
                bytes,
                "inspection/rejected paths never repair the uncertain append"
            );
        }
    }

    #[tokio::test]
    async fn failed_append_that_tore_a_prefix_is_cut_back_before_the_retry() {
        let temp = tempfile::tempdir().unwrap();
        let (fs, storage, clock, ids) = session_on_disk(&temp).await;
        storage
            .append_entry(provisioned_message("kept"), "main")
            .await
            .unwrap();
        install_tearing_writer(&storage, &fs, Tear::Half).await;
        assert!(storage
            .append_entry(provisioned_message("retry"), "main")
            .await
            .is_err());
        storage
            .append_entry(provisioned_message("retry"), "main")
            .await
            .expect("the retry is acknowledged");
        // A later line stops the retry from being the physical last line, so a
        // fragment left in front of it would make the file unopenable.
        storage
            .append_entry(provisioned_message("later"), "main")
            .await
            .unwrap();
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .expect("the session reloads after a torn append and a retry");
        for id in ["kept", "retry", "later"] {
            assert!(
                reloaded.get_entry(id).await.unwrap().is_some(),
                "acknowledged entry {id} must survive reload"
            );
        }
    }

    #[test]
    fn failed_append_start_proves_only_the_fragment_of_its_own_line() {
        let line: &[u8] = b"{\"seq\":2}\n";
        let head: &[u8] = b"h\n{\"seq\":1}\n";
        // Nothing was written: the tail is clean and nothing needs cutting.
        assert_eq!(failed_append_start(head, line), Some(head.len()));
        // A fragment of this line after the last newline is this append's own.
        let torn = [head, b"{\"se"].concat();
        assert_eq!(failed_append_start(&torn, line), Some(head.len()));
        // A fragment that differs from the line is not provably this append's.
        let foreign = [head, b"{\"seq\":3"].concat();
        assert_eq!(failed_append_start(&foreign, line), None);
        let unknown = [head, b"XYZ"].concat();
        assert_eq!(failed_append_start(&unknown, line), None);
        // A whole copy of the line at the end is removed from its start.
        let whole = [head, line].concat();
        assert_eq!(failed_append_start(&whole, line), Some(head.len()));
        // Without a trailing newline, a complete line is still this append's.
        let unterminated = [head, &line[..line.len() - 1]].concat();
        assert_eq!(failed_append_start(&unterminated, line), Some(head.len()));
        assert_eq!(failed_append_start(b"", line), Some(0));
    }

    #[tokio::test]
    async fn acknowledged_retry_after_a_torn_prefix_survives_reload_when_nothing_follows() {
        let temp = tempfile::tempdir().unwrap();
        let (fs, storage, clock, ids) = session_on_disk(&temp).await;
        install_tearing_writer(&storage, &fs, Tear::Half).await;
        assert!(storage
            .append_entry(provisioned_message("retry"), "main")
            .await
            .is_err());
        storage
            .append_entry(provisioned_message("retry"), "main")
            .await
            .expect("the retry is acknowledged");
        // The retry is the last physical line, so load's torn-tail repair would
        // drop the whole line, fragment and acknowledged retry together.
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .expect("the session reloads");
        assert!(
            reloaded.get_entry("retry").await.unwrap().is_some(),
            "an acknowledged append must survive reload"
        );
    }

    #[tokio::test]
    async fn failed_append_that_landed_whole_is_removed_before_the_retry() {
        let temp = tempfile::tempdir().unwrap();
        let (fs, storage, clock, ids) = session_on_disk(&temp).await;
        storage
            .append_entry(provisioned_message("kept"), "main")
            .await
            .unwrap();
        install_tearing_writer(&storage, &fs, Tear::Whole).await;
        assert!(storage
            .append_entry(provisioned_message("rejected"), "main")
            .await
            .is_err());
        // The caller may retry with different content. The rejected line must not
        // reappear on reload and shadow the acknowledged retry.
        storage
            .append_entry(provisioned_message("retry"), "main")
            .await
            .expect("the retry is acknowledged");
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .expect("the session reloads");
        assert!(reloaded.get_entry("retry").await.unwrap().is_some());
        assert!(
            reloaded.get_entry("rejected").await.unwrap().is_none(),
            "a rejected append must not be committed on reload"
        );
    }

    #[tokio::test]
    async fn failed_append_with_an_unknown_tail_stays_uncertain_until_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let (fs, storage, clock, ids) = session_on_disk(&temp).await;
        storage
            .append_entry(provisioned_message("kept"), "main")
            .await
            .unwrap();
        install_tearing_writer(&storage, &fs, Tear::Foreign).await;
        assert!(storage
            .append_entry(provisioned_message("rejected"), "main")
            .await
            .is_err());
        assert!(
            storage
                .append_entry(provisioned_message("retry"), "main")
                .await
                .is_err(),
            "writes must be refused while the tail cannot be proven to be this append's"
        );
        // Reopen is a fresh writer binding; retire the uncertain binding before
        // allowing it to acquire the same OS advisory lease.
        storage.release_writer_lease();
        let reopened =
            JsonlSessionStorage::load(fs.clone(), "session.jsonl", clock.clone(), ids.clone())
                .await
                .expect("reopen repairs the unknown tail");
        reopened
            .append_entry(provisioned_message("retry"), "main")
            .await
            .expect("writes are accepted after reopen");
        let reloaded = JsonlSessionStorage::load(fs, "session.jsonl", clock, ids)
            .await
            .expect("the session reloads");
        assert!(reloaded.get_entry("kept").await.unwrap().is_some());
        assert!(reloaded.get_entry("retry").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn create_append_reload_roundtrips() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "/s.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let entry = storage
            .append_entry(
                ProvisionedEntry {
                    id: "e1".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("hi"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .unwrap();
        assert_eq!(entry.id(), "e1");

        let reloaded = JsonlSessionStorage::load(fs, "/s.jsonl", clock, ids)
            .await
            .unwrap();
        let got = reloaded
            .get_entry("e1")
            .await
            .unwrap()
            .expect("entry exists");
        assert_eq!(got.id(), "e1");
    }

    #[tokio::test]
    async fn read_facts_keeps_preflight_frames_cold_and_source_untouched() {
        use crate::session::types::{AssistantFrameOp, AssistantFrameRecord};
        for damage in ["none", "torn", "duplicate", "unterminated"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("facts.jsonl");
            let mut text = encode_header(&header());
            for (seq, op) in [
                (1, AssistantFrameOp::Append),
                (4, AssistantFrameOp::CommitStream),
            ] {
                text.push_str(&encode_mutation(&SessionMutation::Record {
                    record: LaneRecord::AssistantFrame(AssistantFrameRecord {
                        base: RecordBase {
                            id: format!("frame-{seq}"),
                            seq,
                            lane: "main".into(),
                            timestamp: 1,
                        },
                        run_id: "pending-run".into(),
                        stream_index: 0,
                        op,
                        frame: Some(serde_json::json!({"payload":"cold historical payload"})),
                    }),
                }));
                if seq == 1 {
                    for value_seq in 2..=3 {
                        text.push_str(&encode_mutation(&SessionMutation::Entry {
                            seq: value_seq,
                            timestamp: 1,
                            lane: Some("main".into()),
                            entry: Entry::Custom(crate::session::types::CustomEntry {
                                base: crate::session::types::EntryBase {
                                    entry_type: "custom".into(),
                                    id: format!("value-{value_seq}"), seq: value_seq,
                                    parent_id: if value_seq == 3 { Some("value-2".into()) } else { None },
                                    timestamp: 1,
                                },
                                custom_type: crate::session::values::VALUE_CUSTOM_TYPE.into(),
                                data: Some(serde_json::json!({"key":"rpi.resource-selection.v1","value":value_seq})),
                            }),
                        }));
                    }
                }
            }
            match damage {
                "torn" => text.push_str("{unacknowledged"),
                "duplicate" => {
                    let duplicate = text.lines().last().unwrap().to_owned();
                    text.push_str(&format!("{duplicate}\n"));
                }
                "unterminated" => {
                    text.pop();
                }
                _ => {}
            }
            std::fs::write(&path, &text).unwrap();
            let fs: Arc<dyn FileSystem> =
                Arc::new(rpi_tools::OsExecutionEnv::with_cwd(dir.path().into()));
            let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
            let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
            let facts = JsonlSessionStorage::read_facts(
                fs.clone(),
                path.to_str().unwrap(),
                clock.clone(),
                ids.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                Arc::strong_count(&fs),
                1,
                "facts must not retain the filesystem"
            );
            assert_eq!(facts.metadata.id, header().id);
            assert_eq!(
                facts.values.get("rpi.resource-selection.v1"),
                Some(&serde_json::json!(3))
            );
            // Inspect the same production replay policy: only CommitStream is
            // hot, while the historical Append remains a cold location.
            let loaded = JsonlSessionStorage::load_impl(
                fs,
                path.to_str().unwrap(),
                clock,
                ids,
                ReadPolicy::ReadOnly,
            )
            .await
            .unwrap();
            assert_eq!(
                loaded
                    .state
                    .lock()
                    .await
                    .find_records(&RecordQuery::default())
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                loaded
                    .find_records(&RecordQuery::default())
                    .await
                    .unwrap()
                    .len(),
                2
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
            // Facts extraction must not hydrate the now-invalid cold row.
            std::fs::write(
                &path,
                text.replacen("cold historical payload", "changed frame payload!!", 1),
            )
            .unwrap();
            assert_eq!(loaded.facts().await.unwrap().values, facts.values);
            assert!(loaded.find_records(&RecordQuery::default()).await.is_err());
            drop(loaded);
            std::fs::remove_file(&path).unwrap();
            // The pure DTO remains usable after every storage/file owner and
            // the source itself are gone; it has no lazy payload capability.
            assert_eq!(
                facts.values.get("rpi.resource-selection.v1"),
                Some(&serde_json::json!(3))
            );
        }
    }

    #[tokio::test]
    async fn facts_only_validates_frames_without_retaining_read_locations() {
        use crate::session::types::{AssistantFrameOp, AssistantFrameRecord};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("facts-locations.jsonl");
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::OsExecutionEnv::with_cwd(dir.path().into()));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let mut text = encode_header(&header());
        for seq in 1..=3 {
            text.push_str(&encode_mutation(&SessionMutation::Record {
                record: LaneRecord::AssistantFrame(AssistantFrameRecord {
                    base: RecordBase {
                        id: format!("frame-{seq}"),
                        seq,
                        lane: "main".into(),
                        timestamp: 1,
                    },
                    run_id: "run".into(),
                    stream_index: 0,
                    op: AssistantFrameOp::Append,
                    frame: Some(serde_json::json!({"payload": "historical frame"})),
                }),
            }));
        }
        text.push_str(&encode_mutation(&SessionMutation::Entry {
            seq: 4,
            timestamp: 1,
            lane: Some("main".into()),
            entry: Entry::Custom(crate::session::types::CustomEntry {
                base: crate::session::types::EntryBase {
                    entry_type: "custom".into(),
                    id: "value-4".into(),
                    seq: 4,
                    parent_id: None,
                    timestamp: 1,
                },
                custom_type: crate::session::values::VALUE_CUSTOM_TYPE.into(),
                data: Some(serde_json::json!({"key":"rpi.resource-selection.v1","value":4})),
            }),
        }));
        std::fs::write(&path, &text).unwrap();

        let facts = JsonlSessionStorage::load_impl(
            fs.clone(),
            path.to_str().unwrap(),
            clock.clone(),
            ids.clone(),
            ReadPolicy::FactsOnly,
        )
        .await
        .unwrap();
        assert_eq!(
            facts.state.lock().await.retained_frame_locations(),
            0,
            "facts-only replay must not allocate cold frame locations"
        );
        let facts = facts.facts().await.unwrap();
        assert_eq!(
            facts.values.get("rpi.resource-selection.v1"),
            Some(&serde_json::json!(4))
        );

        // The same rows are still fully validated, so the optimisation cannot
        // turn a corrupt history into a successful preflight.
        let loaded = JsonlSessionStorage::load_impl(
            fs.clone(),
            path.to_str().unwrap(),
            clock.clone(),
            ids.clone(),
            ReadPolicy::ReadOnly,
        )
        .await
        .unwrap();
        assert_eq!(loaded.state.lock().await.retained_frame_locations(), 3);
        drop(loaded);

        // Break only the discarded payload document; the frame metadata that
        // the cold recogniser accepts is untouched, so a lax reader would pass.
        std::fs::write(
            &path,
            text.replacen(
                "\"payload\":\"historical frame\"",
                "\"payload\":\"historical frame\"}",
                1,
            ),
        )
        .unwrap();
        for policy in [ReadPolicy::FactsOnly, ReadPolicy::ReadOnly] {
            assert!(
                JsonlSessionStorage::load_impl(
                    fs.clone(),
                    path.to_str().unwrap(),
                    clock.clone(),
                    ids.clone(),
                    policy,
                )
                .await
                .is_err(),
                "a corrupt historical frame must never pass validation"
            );
        }
    }

    #[tokio::test]
    async fn resource_transition_strict_reads_keep_legacy_frames_cold_and_all_bytes_unchanged() {
        use crate::session::types::{AssistantFrameOp, AssistantFrameRecord};
        for damage in [
            "none",
            "torn",
            "duplicate",
            "unterminated",
            "pending-operation",
            "pending-write",
            "pending-tool",
            "pending-progress",
            "torn-progress",
            "unterminated-progress",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("strict.jsonl");
            let progress_path = dir.path().join("strict.jsonl.progress.jsonl");
            let fs: Arc<dyn FileSystem> =
                Arc::new(rpi_tools::OsExecutionEnv::with_cwd(dir.path().into()));
            let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
            let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
            let storage = JsonlSessionStorage::create(
                fs.clone(),
                path.to_str().unwrap(),
                header(),
                clock.clone(),
                ids.clone(),
            )
            .await
            .unwrap();
            let frame = |seq, op| AssistantFrameRecord {
                base: RecordBase {
                    id: format!("frame-{seq}"),
                    seq,
                    lane: "main".into(),
                    timestamp: 1,
                },
                run_id: "historical-run".into(),
                stream_index: 0,
                op,
                frame: Some(serde_json::json!({"payload":"unrelated cold history"})),
            };
            // Legacy inline payloads remain cold even though the transcript now
            // declares a separate modern progress companion.
            let mut text = std::fs::read_to_string(&path).unwrap();
            for record in [
                frame(1, AssistantFrameOp::Append),
                frame(2, AssistantFrameOp::CommitStream),
            ] {
                text.push_str(&encode_mutation(&SessionMutation::Record {
                    record: LaneRecord::AssistantFrame(record),
                }));
            }
            if damage == "pending-operation" {
                text.push_str(&encode_mutation(&SessionMutation::Record {
                    record: LaneRecord::OperationStarted(OperationStartedRecord {
                        base: RecordBase {
                            id: "pending".into(),
                            seq: 3,
                            lane: "main".into(),
                            timestamp: 1,
                        },
                        source_leaf_id: None,
                        intent: OperationIntent::Run {
                            original_prompt: vec![],
                            initial_messages: vec![],
                            system_prompt_override: None,
                            resume_data: None,
                        },
                    }),
                }));
            }
            if damage == "pending-write" || damage == "pending-tool" {
                let base = RecordBase {
                    id: "dangling".into(),
                    seq: 3,
                    lane: "main".into(),
                    timestamp: 1,
                };
                let record = if damage == "pending-write" {
                    LaneRecord::WriteDeferred(crate::session::types::WriteDeferredRecord {
                        base,
                        run_id: "orphan".into(),
                        target: serde_json::json!({"id":"missing-entry"}),
                    })
                } else {
                    LaneRecord::ToolStarted(crate::session::types::ToolStartedRecord {
                        base,
                        run_id: "orphan".into(),
                        assistant_entry_id: "assistant".into(),
                        tool_index: 0,
                        tool_call_id: "call".into(),
                        tool_name: "echo".into(),
                        effective_args: serde_json::json!({}),
                        result_entry_id: "missing-result".into(),
                        replay: crate::session::types::ToolReplay::Never,
                    })
                };
                text.push_str(&encode_mutation(&SessionMutation::Record { record }));
            }
            if damage == "pending-progress" {
                storage
                    .append_progress(vec![frame(0, AssistantFrameOp::Append)])
                    .await
                    .unwrap();
            }
            drop(storage);
            let mut progress = std::fs::read_to_string(&progress_path).unwrap();
            match damage {
                "torn" => text.push_str("{unacknowledged"),
                "duplicate" => {
                    let last = text.lines().last().unwrap().to_owned();
                    text.push_str(&format!("{last}\n"));
                }
                "unterminated" => {
                    text.pop();
                }
                "torn-progress" => progress.push_str("{unacknowledged"),
                "unterminated-progress" => {
                    progress.pop();
                }
                _ => {}
            }
            std::fs::write(&path, &text).unwrap();
            std::fs::write(&progress_path, &progress).unwrap();
            let history_time = std::fs::metadata(&path).unwrap().modified().unwrap();
            let progress_time = std::fs::metadata(&progress_path)
                .unwrap()
                .modified()
                .unwrap();
            let result = JsonlSessionStorage::read_resource_transition_facts(
                fs.clone(),
                path.to_str().unwrap(),
                clock.clone(),
                ids.clone(),
            )
            .await;
            assert_eq!(result.is_ok(), damage == "none", "{damage}: {result:?}");
            assert_eq!(
                Arc::strong_count(&fs),
                1,
                "facts/errors must detach the filesystem"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{damage}");
            assert_eq!(
                std::fs::read_to_string(&progress_path).unwrap(),
                progress,
                "{damage}"
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().modified().unwrap(),
                history_time
            );
            assert_eq!(
                std::fs::metadata(&progress_path)
                    .unwrap()
                    .modified()
                    .unwrap(),
                progress_time
            );
            // The OS advisory lease is represented by a persistent lock-file
            // directory entry in addition to history and progress companions.
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 3);
            if damage == "none" {
                let loaded = JsonlSessionStorage::load_for_resource_transition(
                    fs.clone(),
                    path.to_str().unwrap(),
                    clock,
                    ids,
                )
                .await
                .unwrap();
                assert_eq!(
                    loaded
                        .state
                        .lock()
                        .await
                        .find_records(&RecordQuery::default())
                        .unwrap()
                        .len(),
                    1,
                    "only CommitStream is resident"
                );
                // Invalidate the source location after replay. Idle proof and
                // facts must still succeed without reading historical payloads;
                // the explicit eager record reader must detect the changed row.
                std::fs::write(
                    &path,
                    text.replacen("unrelated cold history", "different cold history", 1),
                )
                .unwrap();
                loaded.facts().await.unwrap();
                crate::agent_harness::AgentHarness::validate_resource_transition_idle(
                    &crate::session::Session::new(Arc::new(loaded.clone()), None),
                )
                .await
                .unwrap();
                assert!(loaded.find_records(&RecordQuery::default()).await.is_err());
            }
        }
    }

    #[tokio::test]
    async fn writable_reopen_discards_only_stale_staged_publication() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "staged-recovery.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        storage
            .append_entry(provisioned_message("committed"), "main")
            .await
            .unwrap();
        drop(storage);

        let staged = temp.path().join("staged-recovery.jsonl.tmp");
        std::fs::write(&staged, "incomplete publication").unwrap();
        let reopened = JsonlSessionStorage::load(fs, "staged-recovery.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(
            !staged.exists(),
            "stale staging must not survive writable reopen"
        );
        assert!(reopened.get_entry("committed").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn read_only_reopen_preserves_staged_publication_for_owner_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(
            temp.path().to_path_buf(),
        ));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = JsonlSessionStorage::create(
            fs.clone(),
            "staged-read-only.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        drop(storage);
        let staged = temp.path().join("staged-read-only.jsonl.tmp");
        std::fs::write(&staged, "incomplete publication").unwrap();
        let snapshot = JsonlSessionStorage::read_snapshot(fs, "staged-read-only.jsonl", clock, ids)
            .await
            .unwrap();
        assert!(
            staged.exists(),
            "read-only inspection must not mutate staging"
        );
        drop(snapshot);
    }

    #[tokio::test]
    async fn read_snapshot_replays_recoverable_tails_without_writes_or_creation() {
        for damage in ["torn", "duplicate", "unterminated"] {
            let fs: Arc<dyn FileSystem> =
                Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
            let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
            let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
            let storage = JsonlSessionStorage::create(
                fs.clone(),
                "/s.jsonl",
                header(),
                clock.clone(),
                ids.clone(),
            )
            .await
            .unwrap();
            storage.set_name(Some("persisted")).await.unwrap();
            let original = fs.read_text_file("/s.jsonl", None).await.unwrap();
            let damaged = match damage {
                "torn" => format!("{original}{{unacknowledged"),
                "duplicate" => format!("{original}{}\n", original.lines().last().unwrap()),
                "unterminated" => original.trim_end_matches('\n').to_string(),
                _ => unreachable!(),
            };
            fs.write_file("/s.jsonl", FileContent::Text(damaged.clone()), None)
                .await
                .unwrap();
            let file_paths = |files: Vec<rpi_tools::env::FileInfo>| {
                files
                    .into_iter()
                    .map(|file| file.path)
                    .collect::<std::collections::BTreeSet<_>>()
            };
            let files_before = file_paths(fs.list_dir("/", None).await.unwrap());
            let progress_before = fs
                .read_text_file("/s.jsonl.progress.jsonl", None)
                .await
                .unwrap();
            let snapshot = JsonlSessionStorage::read_snapshot(
                fs.clone(),
                "/s.jsonl",
                clock.clone(),
                ids.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                snapshot.get_name().await.unwrap().as_deref(),
                Some("persisted")
            );
            snapshot.set_name(Some("memory-only")).await.unwrap();
            assert_eq!(fs.read_text_file("/s.jsonl", None).await.unwrap(), damaged);
            assert!(JsonlSessionStorage::read_snapshot(
                fs.clone(),
                "/absent.jsonl",
                clock.clone(),
                ids.clone()
            )
            .await
            .is_err());
            assert_eq!(
                file_paths(fs.list_dir("/", None).await.unwrap()),
                files_before
            );
            assert_eq!(
                fs.read_text_file("/s.jsonl.progress.jsonl", None)
                    .await
                    .unwrap(),
                progress_before
            );
            // The accepted writer path retains canonical recovery semantics.
            let restored = JsonlSessionStorage::load(fs.clone(), "/s.jsonl", clock, ids)
                .await
                .unwrap();
            assert_eq!(
                restored.get_name().await.unwrap().as_deref(),
                Some("persisted")
            );
            assert_eq!(fs.read_text_file("/s.jsonl", None).await.unwrap(), original);
        }
    }

    #[tokio::test]
    async fn torn_tail_last_line_is_repaired() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        let _ = JsonlSessionStorage::create(
            fs.clone(),
            "/s.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        // Manually append a valid entry line + a garbage (torn) last line.
        // The first mutation after the header is seq 1 (the header does not
        // consume a sequence number — see `create_append_reload_roundtrips`).
        let valid = encode_mutation(&SessionMutation::Lane {
            seq: 1,
            lane: "main".into(),
            leaf_id: None,
        });
        fs.append_file("/s.jsonl", FileContent::Text(valid), None)
            .await
            .unwrap();
        fs.append_file("/s.jsonl", FileContent::Text("{not json".into()), None)
            .await
            .unwrap();

        let reloaded = JsonlSessionStorage::load(fs.clone(), "/s.jsonl", clock, ids)
            .await
            .unwrap();
        // The torn tail was dropped; the file now ends after the valid lane line.
        let content = fs.read_text_file("/s.jsonl", None).await.unwrap();
        assert!(!content.contains("{not json"));
        // And the storage is usable for further appends.
        let _ = reloaded.get_name().await.unwrap();
    }

    #[tokio::test]
    async fn non_last_syntax_error_is_hard_corruption() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        let _ = JsonlSessionStorage::create(
            fs.clone(),
            "/s.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        // Garbage on line 2 (NOT last), then a valid line 3.
        fs.append_file("/s.jsonl", FileContent::Text("{not json\n".into()), None)
            .await
            .unwrap();
        fs.append_file(
            "/s.jsonl",
            FileContent::Text(encode_mutation(&SessionMutation::Lane {
                seq: 1,
                lane: "main".into(),
                leaf_id: None,
            })),
            None,
        )
        .await
        .unwrap();

        let err = JsonlSessionStorage::load(fs, "/s.jsonl", clock, ids)
            .await
            .err()
            .unwrap();
        assert_eq!(err.code, SessionErrorCode::InvalidEntry);
    }

    #[tokio::test]
    async fn undecodable_assistant_frame_does_not_block_load() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        JsonlSessionStorage::create(fs.clone(), "/s.jsonl", header(), clock.clone(), ids.clone())
            .await
            .unwrap();

        // The envelope is a valid assistant-frame append, but its nested frame
        // variant is not. This is recoverable progress loss, not history loss.
        fs.append_file(
            "/s.jsonl",
            FileContent::Text(
                r#"{"kind":"record","type":"assistant_frame","id":"bad","seq":1,"lane":"main","timestamp":1,"runId":"run","streamIndex":0,"op":"append","frame":{"type":"not_a_real_frame_variant"}}
"#.into(),
            ),
            None,
        )
        .await
        .unwrap();
        fs.append_file(
            "/s.jsonl",
            FileContent::Text(encode_mutation(&SessionMutation::Lane {
                seq: 2,
                lane: "main".into(),
                leaf_id: None,
            })),
            None,
        )
        .await
        .unwrap();

        let reloaded = JsonlSessionStorage::load(fs, "/s.jsonl", clock, ids)
            .await
            .expect("an undecodable assistant frame must not block load");
        assert_eq!(reloaded.get_name().await.unwrap(), None);
        reloaded
            .append_entry(
                ProvisionedEntry {
                    id: "e1".into(),
                    kind: ProvisionedKind::Message {
                        message: user_msg("after recovery"),
                        terminate: None,
                    },
                },
                "main",
            )
            .await
            .expect("session remains writable after skipping frame");
    }

    #[tokio::test]
    async fn schema_error_on_last_line_is_hard_corruption() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        let _ = JsonlSessionStorage::create(
            fs.clone(),
            "/s.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        // A schema error (valid JSON, unknown kind) on the last line is NOT a
        // torn tail.
        fs.append_file(
            "/s.jsonl",
            FileContent::Text("{\"kind\":\"bogus\",\"seq\":2}\n".into()),
            None,
        )
        .await
        .unwrap();
        let err = JsonlSessionStorage::load(fs, "/s.jsonl", clock, ids)
            .await
            .err()
            .unwrap();
        assert_eq!(err.code, SessionErrorCode::InvalidEntry);
    }

    #[tokio::test]
    #[ignore = "synthetic performance comparison for record batch validation"]
    async fn measure_small_batches_with_long_history() {
        use crate::session::types::AbortRequestedRecord;
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let storage = JsonlSessionStorage::create(
            fs,
            "/probe.jsonl",
            header(),
            Arc::new(FakeClock::new()),
            Arc::new(CounterIdGenerator::new()),
        )
        .await
        .unwrap();
        let rec = |i| {
            LaneRecord::AbortRequested(AbortRequestedRecord {
                base: RecordBase {
                    id: format!("probe-{i}"),
                    seq: 0,
                    lane: "main".into(),
                    timestamp: 0,
                },
                run_id: "probe-run".into(),
            })
        };
        storage
            .append_records((0..5000).map(rec).collect())
            .await
            .unwrap();
        let start = std::time::Instant::now();
        for n in (5000..5200).step_by(2) {
            let batch = storage
                .append_records(vec![rec(n), rec(n + 1)])
                .await
                .unwrap();
            assert_eq!(batch[1].seq(), n + 2);
        }
        eprintln!(
            "100 two-record appends after 5000 records: {:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn batch_handoff_is_ordered_atomic_and_survives_reopen() {
        use crate::session::types::{OperationFinishedRecord, OperationOutcome};
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let clock = Arc::new(FakeClock::new());
        let ids = Arc::new(CounterIdGenerator::new());
        let path = "/handoff.jsonl";
        let storage =
            JsonlSessionStorage::create(fs.clone(), path, header(), clock.clone(), ids.clone())
                .await
                .unwrap();
        let base = |id: &str| RecordBase {
            id: id.into(),
            seq: 0,
            lane: "main".into(),
            timestamp: 0,
        };
        let start = |id: &str| {
            LaneRecord::OperationStarted(OperationStartedRecord {
                base: base(id),
                source_leaf_id: None,
                intent: OperationIntent::Run {
                    original_prompt: vec![],
                    initial_messages: vec![],
                    system_prompt_override: None,
                    resume_data: None,
                },
            })
        };
        let finish = |id: &str, run: &str| {
            LaneRecord::OperationFinished(OperationFinishedRecord {
                base: base(id),
                run_id: run.into(),
                outcome: OperationOutcome::Completed,
                error: None,
                result: None,
            })
        };
        storage.append_record(start("A")).await.unwrap();
        let before = fs.read_binary_file(path, None).await.unwrap();
        for batch in [
            vec![finish("end", "other"), start("B")],
            vec![finish("end", "A"), start("B"), start("C")],
            vec![finish("end", "A"), start("end")],
        ] {
            assert!(storage.append_records(batch).await.is_err());
            assert_eq!(fs.read_binary_file(path, None).await.unwrap(), before);
            assert_eq!(
                storage.find_open_operations("main", None).await.unwrap()[0]
                    .base
                    .id,
                "A"
            );
        }
        let batch = storage
            .append_records(vec![finish("end", "A"), start("B")])
            .await
            .unwrap();
        assert_eq!((batch[0].seq(), batch[1].seq()), (2, 3));
        drop(storage);
        let reopened = JsonlSessionStorage::load(fs, path, clock, ids)
            .await
            .unwrap();
        let open = reopened.find_open_operations("main", None).await.unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].base.id, "B");
    }

    #[tokio::test]
    async fn append_record_rejects_second_open_operation() {
        let env = rpi_tools::InMemoryExecutionEnv::with_cwd("/".into());
        let fs: Arc<dyn FileSystem> = Arc::new(env);
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());

        let storage = JsonlSessionStorage::create(fs, "/s.jsonl", header(), clock, ids)
            .await
            .unwrap();
        let started = LaneRecord::OperationStarted(OperationStartedRecord {
            base: RecordBase {
                id: "op-1".into(),
                seq: 0,
                lane: "main".into(),
                timestamp: 0,
            },
            source_leaf_id: None,
            intent: OperationIntent::Run {
                original_prompt: vec![],
                initial_messages: vec![],
                system_prompt_override: None,
                resume_data: None,
            },
        });
        storage.append_record(started).await.unwrap();
        let second = LaneRecord::OperationStarted(OperationStartedRecord {
            base: RecordBase {
                id: "op-2".into(),
                seq: 0,
                lane: "main".into(),
                timestamp: 0,
            },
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

    struct ReviewWriteThenPause {
        fs: Arc<dyn FileSystem>,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        pause_once: bool,
    }

    #[async_trait::async_trait]
    impl rpi_tools::env::AppendFile for ReviewWriteThenPause {
        async fn append(&mut self, bytes: &[u8]) -> Result<(), rpi_tools::FileError> {
            self.fs
                .append_file("/review.jsonl", FileContent::Bytes(bytes.to_vec()), None)
                .await?;
            if self.pause_once {
                self.pause_once = false;
                self.entered.notify_one();
                self.release.notified().await;
            }
            Ok(())
        }
    }

    fn review_entry(id: &str) -> ProvisionedEntry {
        ProvisionedEntry {
            id: id.into(),
            kind: ProvisionedKind::Message {
                message: user_msg(id),
                terminate: None,
            },
        }
    }

    #[tokio::test]
    async fn review_cancelled_append_must_not_erase_the_next_acknowledged_entry() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let storage = Arc::new(
            JsonlSessionStorage::create(
                fs.clone(),
                "/review.jsonl",
                header(),
                clock.clone(),
                ids.clone(),
            )
            .await
            .unwrap(),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *storage.append.lock().await = Some(Box::new(ReviewWriteThenPause {
            fs: fs.clone(),
            entered: entered.clone(),
            release: release.clone(),
            pause_once: true,
        }));
        let task = tokio::spawn({
            let storage = storage.clone();
            async move {
                storage
                    .append_entry(review_entry("cancelled"), "main")
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), entered.notified())
            .await
            .unwrap();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        release.notify_one();
        let acknowledged = storage
            .append_entry(review_entry("acknowledged"), "main")
            .await
            .unwrap();
        assert!(storage.get_entry("acknowledged").await.unwrap().is_some());
        let before = fs.read_text_file("/review.jsonl", None).await.unwrap();
        let reloaded = JsonlSessionStorage::load(fs.clone(), "/review.jsonl", clock, ids)
            .await
            .unwrap();
        let found = reloaded.get_entry("acknowledged").await.unwrap().is_some();
        eprintln!("review cancelled-append: acknowledged_seq={}, durable_lines_before_reload={}, acknowledged_survives={}, physical_file_after_reload={}", acknowledged.seq(), before.lines().count(), found, fs.read_text_file("/review.jsonl", None).await.unwrap().lines().count());
        assert!(
            found,
            "a successful append disappeared on reload after an earlier append future was aborted"
        );
    }

    #[tokio::test]
    async fn review_distinct_entries_with_a_sequence_collision_must_not_be_silently_deleted() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
        let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
        let first = JsonlSessionStorage::create(
            fs.clone(),
            "/review.jsonl",
            header(),
            clock.clone(),
            ids.clone(),
        )
        .await
        .unwrap();
        let second =
            JsonlSessionStorage::load(fs.clone(), "/review.jsonl", clock.clone(), ids.clone())
                .await
                .unwrap();
        let a = first
            .append_entry(review_entry("writer-one"), "main")
            .await
            .unwrap();
        let b = second
            .append_entry(review_entry("writer-two"), "main")
            .await
            .unwrap();
        let before = fs.read_text_file("/review.jsonl", None).await.unwrap();
        let error = match JsonlSessionStorage::load(fs.clone(), "/review.jsonl", clock, ids).await {
            Ok(_) => panic!("divergent same-seq mutation must be rejected"),
            Err(error) => error,
        };
        let after = fs.read_text_file("/review.jsonl", None).await.unwrap();
        eprintln!(
            "review divergent-writers: seqs=({}, {}), error={}, source_unchanged={}",
            a.seq(),
            b.seq(),
            error,
            before == after
        );
        assert!(error.to_string().contains("conflicting mutations"));
        assert_eq!(
            before, after,
            "conflict detection must not rewrite the source file"
        );
    }

    #[test]
    fn review_native_cancelled_append_must_keep_later_acknowledged_data() {
        // Occupy the sole blocking worker to cancel precisely after native I/O
        // is scheduled. This exercises the real OsAppendFile, not a fake writer.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let fs: Arc<dyn FileSystem> = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(directory.path().to_path_buf()));
            let clock: Arc<dyn Clock> = Arc::new(FakeClock::new());
            let ids: Arc<dyn IdGenerator> = Arc::new(CounterIdGenerator::new());
            let storage = JsonlSessionStorage::create(fs.clone(), "native.jsonl", header(), clock.clone(), ids.clone()).await.unwrap();
            storage.append_entry(review_entry("native-seed"), "main").await.unwrap();
            let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || { entered_tx.send(()).unwrap(); release_rx.recv().unwrap(); });
            entered_rx.await.unwrap();
            let mut interrupted = Box::pin(storage.append_entry(review_entry("native-cancelled"), "main"));
            assert!(futures::poll!(interrupted.as_mut()).is_pending());
            drop(interrupted);
            release_tx.send(()).unwrap();
            blocker.await.unwrap();
            let acknowledged = storage.append_entry(review_entry("native-acknowledged"), "main").await.unwrap();
            assert!(storage.get_entry("native-acknowledged").await.unwrap().is_some());
            let before = fs.read_text_file("native.jsonl", None).await.unwrap();
            let reloaded = JsonlSessionStorage::load(fs.clone(), "native.jsonl", clock, ids).await.unwrap();
            let found = reloaded.get_entry("native-acknowledged").await.unwrap().is_some();
            eprintln!("review native OS cancellation: acknowledged_seq={}, lines_before_reload={}, prior_cancelled_write_visible={}, acknowledged_survives_reload={}, lines_after_reload={}", acknowledged.seq(), before.lines().count(), before.contains("native-cancelled"), found, fs.read_text_file("native.jsonl", None).await.unwrap().lines().count());
            assert!(found, "the real native append writer persisted the cancelled write but its missing reducer commit caused a later successful entry to be dropped on reload");
        });
    }

    /// `drain` must not return while an admitted write is still in flight.
    ///
    /// Reuses the `ReviewWriteThenPause` handle' that the review regression
    /// installs: it appends the bytes and then parks, so the write is on the
    /// file but the append future has not resolved. `drain` therefore has to
    /// wait for the *append*, not for the bytes to be handed over.
    ///
    /// The pre-fix contract said "wait for all in-flight appends to settle" while
    /// the body took `self.append` — the lock the writer had already released
    /// before its `await` resolved. Taking `self.tail` is what actually waits,
    /// because every mutating method holds it across stamp -> persist -> apply.
    #[tokio::test]
    async fn drain_waits_for_an_in_flight_append() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let storage = Arc::new(
            JsonlSessionStorage::create(
                fs.clone(),
                "/review.jsonl",
                header(),
                Arc::new(FakeClock::new()),
                Arc::new(CounterIdGenerator::new()),
            )
            .await
            .unwrap(),
        );
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *storage.append.lock().await = Some(Box::new(ReviewWriteThenPause {
            fs: Arc::clone(&fs),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            pause_once: true,
        }));

        let writer = {
            let storage = Arc::clone(&storage);
            tokio::spawn(async move { storage.append_entry(review_entry("parked"), "main").await })
        };
        entered.notified().await;

        let drained =
            tokio::time::timeout(std::time::Duration::from_millis(50), storage.drain()).await;
        assert!(
            drained.is_err(),
            "drain returned while an admitted append was still in flight"
        );

        release.notify_one();
        writer.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), storage.drain())
            .await
            .expect("drain must complete once the append settled");
        assert!(storage.get_entry("parked").await.unwrap().is_some());
    }

    /// The wait must be reachable through the trait object, not just the type.
    ///
    /// The facade and the harness forwarding chain only ever hold
    /// `dyn SessionStorage`. A `drain` that existed only as an inherent method
    /// would leave the production path with nothing to call, which is exactly how
    /// the wait stayed dead code before.
    #[tokio::test]
    async fn drain_through_the_trait_object_waits_for_an_in_flight_append() {
        let fs: Arc<dyn FileSystem> =
            Arc::new(rpi_tools::InMemoryExecutionEnv::with_cwd("/".into()));
        let concrete = Arc::new(
            JsonlSessionStorage::create(
                fs.clone(),
                "/review-dyn.jsonl",
                header(),
                Arc::new(FakeClock::new()),
                Arc::new(CounterIdGenerator::new()),
            )
            .await
            .unwrap(),
        );
        let storage: Arc<dyn SessionStorage> = Arc::clone(&concrete) as Arc<dyn SessionStorage>;
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        *concrete.append.lock().await = Some(Box::new(ReviewWriteThenPause {
            fs: Arc::clone(&fs),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
            pause_once: true,
        }));

        let writer = {
            let storage = Arc::clone(&storage);
            tokio::spawn(async move {
                storage
                    .append_entry(review_entry("parked-dyn"), "main")
                    .await
            })
        };
        entered.notified().await;

        let drained =
            tokio::time::timeout(std::time::Duration::from_millis(50), storage.drain()).await;
        assert!(
            drained.is_err(),
            "the trait entry point returned while an append was still in flight"
        );

        release.notify_one();
        writer.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), storage.drain())
            .await
            .expect("drain must complete once the append settled");
    }
}
