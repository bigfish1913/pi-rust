//! Optional, loss-detecting observation of execution leases, separate from
//! durable RunEnd callbacks and per-attempt AgentEvents. No transport types.
use crate::agent_harness::{CompactionOutcome, HarnessRunOutcome};
use rpi_agent::{AgentEmitter, AgentEvent};
use serde_json::Value;
use std::{
    future::Future,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct ExecutionIdentity {
    pub execution_id: String,
    pub request_id: Option<Value>,
    pub lane: String,
}

/// A caller-scoped correlation, captured at admission, never inferred from a
/// session's most recently accepted request. Spawned plugin tasks do not inherit it.
#[derive(Clone)]
pub struct ExecutionRequest {
    id: Option<Value>,
    last: Arc<Mutex<Option<ExecutionIdentity>>>,
    admission_cancel: Option<CancellationToken>,
}
tokio::task_local! { static REQUEST: ExecutionRequest; }
impl ExecutionRequest {
    pub fn new(id: Value) -> Self {
        Self {
            id: Some(id),
            last: Default::default(),
            admission_cancel: None,
        }
    }
    /// Observe and cancel a continuation that has no owning RPC command.
    pub fn autonomous() -> Self {
        Self {
            id: None,
            last: Default::default(),
            admission_cancel: None,
        }
    }
    /// Reject admission if this caller abandons the request before taking a lease.
    pub fn with_admission_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.admission_cancel = Some(cancel);
        self
    }
    pub fn admission_cancelled(&self) -> bool {
        self.admission_cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
    pub(crate) fn current_admission_cancelled() -> bool {
        REQUEST.try_with(Self::admission_cancelled).unwrap_or(false)
    }
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        REQUEST.scope(self.clone(), future).await
    }
    pub fn last_execution(&self) -> Option<ExecutionIdentity> {
        self.last.lock().unwrap().clone()
    }
}

#[derive(Clone, Debug)]
pub enum ExecutionOutcome {
    Run(HarnessRunOutcome),
    Compact(CompactionOutcome),
    Skipped,
}
pub enum ExecutionEvent {
    // Admission precedes durable recovery/poll lookup; the durable run may not
    // be known yet. Never advertise the provisional lease ID as that run.
    Started {
        identity: ExecutionIdentity,
    },
    Progress {
        identity: ExecutionIdentity,
        run_id: String,
        event: AgentEvent,
    },
    Released {
        identity: ExecutionIdentity,
        run_id: String,
        outcome: Option<ExecutionOutcome>,
        recovery_required: bool,
        pending_resume: bool,
    },
    SessionProgress(AgentEvent),
    /// Summary generation started or stopped inside this execution. Every start
    /// is followed by its stop on success, failure, unwind and cancellation,
    /// unless the transport itself fails.
    CompactionProgress {
        identity: ExecutionIdentity,
        run_id: String,
        manual: bool,
        active: bool,
    },
    Barrier(oneshot::Sender<()>),
}

// Progress holds a separate budget until it leaves the queue. Two slots remain
// available for Started/Released even when a synchronous tool floods updates.
struct Room {
    _slot: OwnedSemaphorePermit,
    _progress: Option<OwnedSemaphorePermit>,
}

struct QueuedEvent {
    event: ExecutionEvent,
    presentation: Option<Value>,
    // Held until the reader takes the event, including a compaction stop.
    _room: Room,
}

impl QueuedEvent {
    fn new(event: ExecutionEvent, room: Room) -> Self {
        // Project after acquiring capacity, so dropped updates do no rendering work.
        let presentation = match &event {
            ExecutionEvent::Progress { event, .. } => {
                rpi_agent::presentation::current_projection(event)
            }
            _ => None,
        };
        Self {
            event,
            presentation,
            _room: room,
        }
    }
}

pub struct ExecutionReceiver(mpsc::Receiver<QueuedEvent>);
impl ExecutionReceiver {
    /// Receive an event with optional, transient tool presentation metadata.
    pub async fn recv_with_presentation(&mut self) -> Option<(ExecutionEvent, Option<Value>)> {
        self.0
            .recv()
            .await
            .map(|queued| (queued.event, queued.presentation))
    }
    pub fn try_recv_with_presentation(
        &mut self,
    ) -> Result<(ExecutionEvent, Option<Value>), mpsc::error::TryRecvError> {
        self.0
            .try_recv()
            .map(|queued| (queued.event, queued.presentation))
    }
    pub async fn recv(&mut self) -> Option<ExecutionEvent> {
        self.0.recv().await.map(|queued| queued.event)
    }
    pub fn try_recv(&mut self) -> Result<ExecutionEvent, mpsc::error::TryRecvError> {
        self.0.try_recv().map(|queued| queued.event)
    }
}

#[derive(Clone)]
pub struct ExecutionObserver {
    // Ordinary traffic and outstanding compaction stops each have a separate
    // bound. Both travel through the same FIFO to preserve release ordering.
    sender: mpsc::Sender<QueuedEvent>,
    stops: Arc<Semaphore>,
    slots: Arc<Semaphore>,
    progress: Arc<Semaphore>,
    dropped_progress: Arc<AtomicU64>,
    failed: CancellationToken,
}
impl ExecutionObserver {
    pub fn channel(capacity: usize, failed: CancellationToken) -> (Self, ExecutionReceiver) {
        assert!(
            capacity >= 3,
            "execution queue needs two lifecycle slots plus progress"
        );
        let (sender, receiver) = mpsc::channel(capacity * 2);
        (
            Self {
                sender,
                stops: Arc::new(Semaphore::new(capacity)),
                slots: Arc::new(Semaphore::new(capacity)),
                progress: Arc::new(Semaphore::new(capacity.saturating_sub(2))),
                dropped_progress: Default::default(),
                failed,
            },
            ExecutionReceiver(receiver),
        )
    }
    /// Only synchronous tool partials can be dropped: ToolExecutionEnd carries
    /// their complete result. Assistant deltas and message boundaries are not
    /// disposable (compact-delta clients cannot reconstruct a missing delta).
    pub fn dropped_progress(&self) -> u64 {
        self.dropped_progress.load(Ordering::Relaxed)
    }
    fn is_progress(event: &ExecutionEvent) -> bool {
        matches!(
            event,
            ExecutionEvent::Progress { .. }
                | ExecutionEvent::SessionProgress(_)
                | ExecutionEvent::CompactionProgress { .. }
        )
    }
    fn is_tool_partial(event: &ExecutionEvent) -> bool {
        matches!(
            event,
            ExecutionEvent::Progress {
                event: AgentEvent::ToolExecutionUpdate { .. },
                ..
            } | ExecutionEvent::SessionProgress(AgentEvent::ToolExecutionUpdate { .. })
        )
    }
    // Admission/release and tool on_update cannot await. Lifecycle loss and
    // reader loss are transport failures; tool-partial congestion is not.
    pub(crate) fn publish(&self, event: ExecutionEvent) {
        let progress = if Self::is_progress(&event) {
            match self.progress.clone().try_acquire_owned() {
                Ok(permit) => Some(permit),
                Err(_) if Self::is_tool_partial(&event) && !self.sender.is_closed() => {
                    self.dropped_progress.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                Err(_) => {
                    self.failed.cancel();
                    return;
                }
            }
        } else {
            None
        };
        let Ok(slot) = self.slots.clone().try_acquire_owned() else {
            self.failed.cancel();
            return;
        };
        let room = Room {
            _slot: slot,
            _progress: progress,
        };
        self.enqueue(event, room);
    }
    fn enqueue(&self, event: ExecutionEvent, room: Room) {
        if self.sender.try_send(QueuedEvent::new(event, room)).is_err() {
            self.failed.cancel();
        }
    }
    /// Wait for queue room. `None` means the transport failed or closed.
    async fn reserve(&self, progress: bool) -> Option<Room> {
        let reserve = async {
            let progress = if progress {
                Some(self.progress.clone().acquire_owned().await.ok()?)
            } else {
                None
            };
            let slot = self.slots.clone().acquire_owned().await.ok()?;
            Some(Room {
                _slot: slot,
                _progress: progress,
            })
        };
        let room = tokio::select! {
            biased;
            _ = self.failed.cancelled() => return None,
            _ = self.sender.closed() => None,
            room = reserve => room,
        };
        if room.is_none() {
            self.failed.cancel();
        }
        room
    }
    async fn send(&self, event: ExecutionEvent) {
        if let Some(room) = self.reserve(Self::is_progress(&event)).await {
            self.enqueue(event, room);
        }
    }
    /// Report a compaction start. Waiting for room applies backpressure, so a
    /// slow reader is not a transport failure. Nothing awaits after the start is
    /// queued: a caller dropped here leaves either no event or a span that sends
    /// the stop.
    ///
    /// Reserve a stop separately from normal progress. Once a start is read,
    /// another lane can start even on a three-slot queue. A stalled reader
    /// backpressures new spans when all stop permits are outstanding.
    pub(crate) async fn compaction_started(
        &self,
        identity: ExecutionIdentity,
        run_id: String,
        manual: bool,
    ) -> Option<CompactionSpan> {
        let stop_slot = tokio::select! {
            biased;
            _ = self.failed.cancelled() => return None,
            _ = self.sender.closed() => { self.failed.cancel(); return None; },
            permit = self.stops.clone().acquire_owned() => permit.ok()?,
        };
        let room = self.reserve(true).await?;
        let event = |active| ExecutionEvent::CompactionProgress {
            identity: identity.clone(),
            run_id: run_id.clone(),
            manual,
            active,
        };
        let stop = Room {
            _slot: stop_slot,
            _progress: None,
        };
        let span = CompactionSpan(Some((self.clone(), event(false), stop)));
        self.enqueue(event(true), room);
        Some(span)
    }
    pub async fn flush(&self) {
        let (done, drained) = oneshot::channel();
        self.send(ExecutionEvent::Barrier(done)).await;
        tokio::select! {
            _ = self.failed.cancelled() => {},
            result = drained => { if result.is_err() { self.failed.cancel(); } }
        }
    }
    pub(crate) fn session_emitter(&self, inner: Arc<dyn AgentEmitter>) -> Arc<dyn AgentEmitter> {
        Arc::new(ObservedEmitter {
            inner,
            observer: self.clone(),
            identity: None,
            run_id: String::new(),
        })
    }
}

/// Queues the compaction stop when dropped.
pub(crate) struct CompactionSpan(Option<(ExecutionObserver, ExecutionEvent, Room)>);
impl Drop for CompactionSpan {
    fn drop(&mut self) {
        if let Some((observer, stop, room)) = self.0.take() {
            observer.enqueue(stop, room);
        }
    }
}

pub(crate) struct ExecutionLease {
    pub identity: ExecutionIdentity,
    pub observer: ExecutionObserver,
    pub outcome: Option<ExecutionOutcome>,
    pub finalized: bool,
    // Set BEFORE attempting durable intent: a failed append may have landed.
    pub durable_intent: bool,
}
impl ExecutionLease {
    pub fn new(observer: ExecutionObserver, lane: &str) -> Self {
        let request = REQUEST.try_with(Clone::clone).ok();
        let identity = ExecutionIdentity {
            execution_id: uuid::Uuid::new_v4().to_string(),
            request_id: request.as_ref().and_then(|r| r.id.clone()),
            lane: lane.to_string(),
        };
        if let Some(request) = request {
            *request.last.lock().unwrap() = Some(identity.clone());
        }
        observer.publish(ExecutionEvent::Started {
            identity: identity.clone(),
        });
        Self {
            identity,
            observer,
            outcome: None,
            finalized: false,
            durable_intent: false,
        }
    }
    pub fn emitter(&self, inner: Arc<dyn AgentEmitter>, run_id: &str) -> Arc<dyn AgentEmitter> {
        Arc::new(ObservedEmitter {
            inner,
            observer: self.observer.clone(),
            identity: Some(self.identity.clone()),
            run_id: run_id.into(),
        })
    }
    pub fn release(self, run_id: String, pending_resume: bool) {
        self.observer.publish(ExecutionEvent::Released {
            identity: self.identity,
            run_id,
            outcome: self.outcome,
            recovery_required: self.durable_intent && !self.finalized,
            pending_resume,
        });
    }
}
struct ObservedEmitter {
    inner: Arc<dyn AgentEmitter>,
    observer: ExecutionObserver,
    identity: Option<ExecutionIdentity>,
    run_id: String,
}
impl ObservedEmitter {
    fn progress(&self, event: AgentEvent) -> ExecutionEvent {
        match &self.identity {
            Some(identity) => ExecutionEvent::Progress {
                identity: identity.clone(),
                run_id: self.run_id.clone(),
                event,
            },
            None => ExecutionEvent::SessionProgress(event),
        }
    }
}
impl AgentEmitter for ObservedEmitter {
    fn tool_program_observer(
        &self,
    ) -> Option<Arc<dyn rpi_agent::tool_program_observation::ToolProgramObserver>> {
        self.inner.tool_program_observer()
    }
    fn emit(&self, event: AgentEvent) -> futures::future::BoxFuture<'static, ()> {
        let observed = self.progress(event.clone());
        let inner = self.inner.emit(event);
        let observer = self.observer.clone();
        Box::pin(async move {
            inner.await;
            observer.send(observed).await;
        })
    }
    fn emit_injected(&self, event: AgentEvent) -> futures::future::BoxFuture<'static, ()> {
        let observed = self.progress(event.clone());
        let inner = self.inner.emit_injected(event);
        let observer = self.observer.clone();
        Box::pin(async move {
            inner.await;
            observer.send(observed).await;
        })
    }
    fn try_emit(&self, event: AgentEvent) {
        self.observer.publish(self.progress(event.clone()));
        self.inner.try_emit(event);
    }
}

#[cfg(test)]
mod tests;
