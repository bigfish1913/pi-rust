//! Bounded independent runs owned by plugin invocations.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use rpi_agent::{AgentEmitter, AgentEvent, AgentMessage};
use rpi_ai::types::AssistantMessageEvent;
use rpi_harness::agent_harness::{AgentHarness, ChildHarness, HarnessRunOutcome};
use rpi_harness::session::memory::{InMemorySessionStorage, SystemClock};
use rpi_harness::session::session::DefaultIdGenerator;
use rpi_harness::session::types::SessionMetadata;
use rpi_harness::session::Session;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

pub(super) mod observations;
use observations::{Observations, ObservedChild};

const MAX_JOBS: usize = 16;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_EVENTS: usize = 8192;
const DEFAULT_INPUT_BYTES: usize = 24_000;
const MAX_TASK_BYTES_ENV: &str = "RPI_SUBAGENT_MAX_TASK_BYTES";
const MAX_CONFIGURED_TASK_BYTES: usize = 1024 * 1024;
// Allow the delegating extension to wrap a full-size task with its instructions.
const INPUT_WRAPPER_BYTES: usize = 512;

fn input_byte_limit(setting: Result<String, std::env::VarError>) -> Result<usize, String> {
    match setting {
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_INPUT_BYTES),
        Err(_) => Err(format!("{MAX_TASK_BYTES_ENV} must be valid UTF-8")),
        Ok(value) => value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=MAX_CONFIGURED_TASK_BYTES).contains(value))
            .map(|task_bytes| DEFAULT_INPUT_BYTES.max(task_bytes + INPUT_WRAPPER_BYTES))
            .ok_or_else(|| {
                format!("{MAX_TASK_BYTES_ENV} must be an integer between 1 and {MAX_CONFIGURED_TASK_BYTES}")
            }),
    }
}

fn run_input(args: &Value, max_bytes: usize) -> Result<&str, String> {
    args.get("input")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty() && text.len() <= max_bytes)
        .ok_or_else(|| format!("run input must contain 1-{max_bytes} UTF-8 bytes"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Default)]
pub(super) struct IndependentRuns {
    jobs: Arc<Mutex<HashMap<String, Arc<Job>>>>,
    revoked: Arc<Mutex<HashSet<u64>>>,
    active: Arc<AtomicUsize>,
    tasks: crate::host::cli_tasks::CliTaskScope,
    observations: Arc<Mutex<Observations>>,
}

// Owned preparation holds the shared registry state and its own admission.
struct RunPreparation {
    jobs: Arc<Mutex<HashMap<String, Arc<Job>>>>,
    revoked: Arc<Mutex<HashSet<u64>>>,
    active: Arc<AtomicUsize>,
    admission: crate::host::cli_tasks::CliTaskAdmission,
    signal: CancellationToken,
    observations: Arc<Mutex<Observations>>,
}

struct Permit(Arc<AtomicUsize>);
impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Job {
    owner: u64,
    cancel: CancellationToken,
    invocation_signal: Option<CancellationToken>,
    state: Mutex<State>,
    settled: Condvar,
    observation: Arc<ObservedChild>,
}

#[derive(Default)]
struct State {
    deltas: VecDeque<String>,
    bytes: usize,
    events: usize,
    turns: u32,
    result: Option<Value>,
    error: Option<String>,
    /// Supervisory metadata (host UI roster): when the child started/finished
    /// (unix ms). The finish timestamp is recorded when the run settles.
    ///
    /// `u64` (not `u128`): the roster serializes these into JSON and reads them
    /// back with `as_u64`, so the type must not be able to exceed that range.
    started_ms: u64,
    finished_ms: Option<u64>,
    agent_started_at: Option<Instant>,
    first_model_progress: bool,
}

struct Start {
    input: String,
    turns: u32,
    timeout: u64,
    tools: Option<Vec<String>>,
    tool_call_id: Option<String>,
}

impl State {
    fn is_finished(&self) -> bool {
        self.result.is_some() || self.error.is_some()
    }

    fn mark_finished(&mut self) {
        self.finished_ms.get_or_insert_with(now_ms);
    }
}

impl Job {
    /// Returns whether this call won the transition to a terminal state.
    fn fail(&self, error: impl Into<String>) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let transitioned = !state.is_finished();
        if transitioned {
            self.finish_failure(&mut state, error);
        }
        drop(state);
        self.cancel.cancel();
        transitioned
    }

    // Callers hold `state` and have checked that the job is still running.
    fn finish_failure(&self, state: &mut State, error: impl Into<String>) {
        state.error = Some(error.into());
        state.mark_finished();
        self.observation.finished(true, state.turns);
        self.settled.notify_one();
    }

    fn complete(&self, outcome: HarnessRunOutcome, turns: u32) {
        let completed = matches!(&outcome, HarnessRunOutcome::Completed { .. });
        let mut outcome = crate::extensions_actions::run_outcome_json(outcome);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.is_finished() {
            return;
        }
        let bytes = outcome
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, str::len);
        if state.bytes.saturating_add(bytes) > MAX_OUTPUT {
            state.error = Some("child output limit exceeded".into());
        } else {
            outcome["turns"] = json!(state.turns);
            outcome["turnLimited"] = json!(turns != 0 && state.turns >= turns);
            state.result = Some(outcome);
        }
        state.mark_finished();
        self.observation
            .finished(!completed || state.error.is_some(), state.turns);
        self.settled.notify_one();
    }

    fn observe(&self, event: AgentEvent) {
        let mut limit_hit = false;
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.observation.observe(&event);
            if state.is_finished() {
                return;
            }
            if matches!(event, AgentEvent::AgentStart) {
                state.agent_started_at.get_or_insert_with(Instant::now);
            }
            if matches!(
                &event,
                AgentEvent::MessageStart {
                    message: AgentMessage::Assistant(_),
                    ..
                } | AgentEvent::MessageUpdate { .. }
                    | AgentEvent::RetryScheduled { .. }
                    | AgentEvent::TurnEnd { .. }
            ) {
                state.first_model_progress = true;
            }
            match event {
                AgentEvent::TurnEnd { .. } => state.turns += 1,
                AgentEvent::MessageUpdate {
                    assistant_message_event,
                    ..
                } => {
                    let AssistantMessageEvent::TextDelta { delta, .. } = *assistant_message_event
                    else {
                        return;
                    };
                    if state.bytes.saturating_add(delta.len()) > MAX_OUTPUT
                        || state.events >= MAX_EVENTS
                    {
                        self.finish_failure(&mut state, "child output limit exceeded");
                        limit_hit = true;
                    } else {
                        state.bytes += delta.len();
                        state.events += 1;
                        state.deltas.push_back(delta);
                    }
                }
                _ => {}
            }
        }
        if limit_hit {
            self.cancel.cancel();
        }
    }
}

struct Emitter(Arc<Job>);
impl AgentEmitter for Emitter {
    fn emit(&self, event: AgentEvent) -> futures::future::BoxFuture<'static, ()> {
        self.0.observe(event);
        Box::pin(async {})
    }
    fn try_emit(&self, event: AgentEvent) {
        self.0.observe(event);
    }
}

impl Drop for IndependentRuns {
    fn drop(&mut self) {
        self.begin_shutdown();
    }
}

impl IndependentRuns {
    pub(crate) fn begin_shutdown(&self) {
        self.tasks.seal();
        self.cancel_all();
    }

    #[allow(dead_code)] // Staged until the CLI's complete resource owner is wired.
    pub(crate) async fn wait_shutdown(&self) -> Result<(), String> {
        self.tasks.wait().await
    }

    pub(crate) fn cancel_owner(&self, owner: u64) {
        self.revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner);
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, job| {
                if job.owner == owner {
                    job.fail("owning plugin unloaded");
                    false
                } else {
                    true
                }
            });
    }

    pub(crate) fn cancel_all(&self) {
        for job in self.jobs.lock().unwrap_or_else(|e| e.into_inner()).values() {
            job.fail("parent session closed or changed");
        }
    }

    /// Supervisory roster for the host UI: every child this host still holds
    /// (running **and** terminated-but-not-disposed), newest first. Each row is
    /// self-contained — `childId`/`status`/`turns`/`startedMs`/`finishedMs`/
    /// `error` — so a panel can render without polling each run.
    ///
    /// Status vocabulary matches `poll`: `running` / `done` / `failed`.
    pub(crate) fn roster(&self) -> Vec<Value> {
        let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut rows: Vec<Value> = jobs
            .iter()
            .map(|(id, job)| {
                let state = job.state.lock().unwrap_or_else(|e| e.into_inner());
                let status = if state.error.is_some() {
                    "failed"
                } else if state.result.is_some() {
                    "done"
                } else {
                    "running"
                };
                json!({
                    "childId": id,
                    "status": status,
                    "turns": state.turns,
                    "startedMs": state.started_ms,
                    "finishedMs": state.finished_ms,
                    "error": state.error,
                })
            })
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row["startedMs"].as_u64()));
        rows
    }

    /// Host-initiated stop of one child by id (the panel's Stop button).
    ///
    /// Unlike `handle_existing` this is **not** owner-scoped: the caller is the
    /// host itself (one registry per host), not a plugin. Unknown id = `Err`
    /// (never a silent success).
    pub(crate) fn stop(&self, child_id: &str) -> Result<Value, String> {
        let job = {
            let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            jobs.get(child_id).cloned()
        };
        let job = job.ok_or_else(|| format!("unknown childId `{child_id}`"))?;
        let cancelled = job.fail("child cancelled by user");
        Ok(json!({
            "childId": child_id,
            "status": if cancelled { "cancelled" } else { "already-finished" },
        }))
    }

    pub(super) async fn start_run(
        &self,
        parent: &AgentHarness,
        owner: u64,
        args: &Value,
        tool_call_id: Option<String>,
    ) -> Result<Value, String> {
        let max_bytes = input_byte_limit(std::env::var(MAX_TASK_BYTES_ENV))?;
        let input = run_input(args, max_bytes)?;
        self.start(
            parent,
            owner,
            Start {
                input: input.into(),
                turns: bounded_number(args, "maxTurns", 0, 32)? as u32,
                timeout: bounded_number(args, "timeoutSeconds", 10, 1800)?,
                tools: parse_tools(args)?,
                tool_call_id,
            },
        )
        .await
    }

    pub(super) fn handle_run(&self, owner: u64, args: &Value) -> Result<Value, String> {
        let op = args
            .get("op")
            .and_then(Value::as_str)
            .ok_or("missing run op")?;
        let id = args
            .get("runId")
            .and_then(Value::as_str)
            .ok_or("missing runId")?;
        self.handle_existing(owner, op, id)
    }

    fn handle_existing(&self, owner: u64, op: &str, id: &str) -> Result<Value, String> {
        let job = {
            let jobs = self.jobs.lock().unwrap_or_else(|e| e.into_inner());
            jobs.get(id)
                .filter(|job| job.owner == owner)
                .cloned()
                .ok_or("unknown runId for this plugin")?
        };
        match op {
            "poll" => {
                let mut state = job.state.lock().unwrap_or_else(|e| e.into_inner());
                let status = if state.error.is_some() {
                    "failed"
                } else if state.result.is_some() {
                    "done"
                } else {
                    "running"
                };
                // Bound each ABI response as well as the lifetime output budget.
                let mut deltas = Vec::new();
                let mut bytes = 0;
                while let Some(delta) = state.deltas.front() {
                    if !deltas.is_empty() && bytes + delta.len() > 64 * 1024 {
                        break;
                    }
                    bytes += delta.len();
                    deltas.push(state.deltas.pop_front().expect("front exists"));
                }
                // Terminal result is delivered only after queued deltas drain.
                let drained = state.deltas.is_empty();
                Ok(
                    json!({"runId":id, "status":if drained {status} else {"running"}, "deltas":deltas,
                    "turns":state.turns, "result":if drained {state.result.clone()} else {None},
                    "error":if drained {state.error.clone()} else {None}}),
                )
            }
            "cancel" | "dispose" => {
                job.fail("child cancelled");
                if op == "dispose" {
                    self.jobs
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(id);
                }
                Ok(json!({"runId":id,"status":if op == "dispose" {"disposed"} else {"cancelled"}}))
            }
            _ => Err(format!("unknown run op `{op}`")),
        }
    }

    async fn start(
        &self,
        parent: &AgentHarness,
        owner: u64,
        request: Start,
    ) -> Result<Value, String> {
        let preparation = RunPreparation {
            jobs: self.jobs.clone(),
            revoked: self.revoked.clone(),
            active: self.active.clone(),
            admission: self.tasks.admit()?,
            signal: self.tasks.signal(),
            observations: self.observations.clone(),
        };
        self.tasks
            .call(Self::prepare_start(
                preparation,
                parent.clone(),
                owner,
                request,
            ))
            .await?
    }

    async fn prepare_start(
        preparation: RunPreparation,
        parent: AgentHarness,
        owner: u64,
        request: Start,
    ) -> Result<Value, String> {
        if preparation.signal.is_cancelled() {
            return Err("native auxiliary resources are retiring".into());
        }
        let invocation_signal = rpi_agent::tool_execution_scope::invocation_signal();
        if invocation_signal
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err("parent tool invocation cancelled".into());
        }
        let Start {
            input,
            turns,
            timeout,
            tools,
            tool_call_id,
        } = request;
        let id = parent.session().id_generator().next();
        let parent_id = parent.session().storage().metadata().id.clone();
        let observation = Arc::new(ObservedChild::new(
            id.clone(),
            parent_id.clone(),
            tool_call_id,
            &input,
        ));
        let job = Arc::new(Job {
            owner,
            cancel: preparation.signal.child_token(),
            invocation_signal,
            settled: Condvar::new(),
            state: Mutex::new(State {
                started_ms: now_ms(),
                ..State::default()
            }),
            observation: observation.clone(),
        });
        // Reserve before awaiting construction so concurrent starts cannot exceed the cap.
        let permit;
        {
            let revoked = preparation
                .revoked
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if revoked.contains(&owner) {
                return Err("owning plugin unloaded".into());
            }
            let mut jobs = preparation.jobs.lock().unwrap_or_else(|e| e.into_inner());
            // Serialize publication with shutdown's cancellation sweep.
            if preparation.signal.is_cancelled() {
                return Err("native auxiliary resources are retiring".into());
            }
            if jobs.len() >= MAX_JOBS {
                return Err("child capacity reached; dispose finished children".into());
            }
            let mut active = preparation.active.load(Ordering::Acquire);
            loop {
                if active >= MAX_JOBS {
                    return Err("child cleanup still in progress; retry later".into());
                }
                match preparation.active.compare_exchange_weak(
                    active,
                    active + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(current) => active = current,
                }
            }
            permit = Permit(preparation.active.clone());
            jobs.insert(id.clone(), job.clone());
        }
        let session = Session::new(
            Arc::new(InMemorySessionStorage::new(
                SessionMetadata {
                    id: id.clone(),
                    created_at: 0,
                    parent_session_id: Some(parent_id),
                },
                Arc::new(SystemClock),
                Arc::new(DefaultIdGenerator::new()),
            )),
            None,
        );
        let emitter = Arc::new(Emitter(job.clone()));
        let child = match parent
            .create_independent_run(session, emitter, turns, tools)
            .await
        {
            Ok(child) => child,
            Err(error) => {
                preparation
                    .jobs
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return Err(error.to_string());
            }
        };
        let worker = job.clone();
        preparation
            .observations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(observation);
        let execution_scope = child.execution_scope.clone();
        let cleanup_harness = child.harness.clone();
        // The watchdog must not depend on the executor that polls the child.
        let submitted_at = Instant::now();
        let watchdog = job.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("rpi-child-watchdog".into())
            .spawn(move || watchdog.watch(submitted_at, WatchdogLimits::new(timeout)))
        {
            tracing::warn!(%error, "could not start independent run watchdog");
        }
        let settlement = preparation.admission.clone();
        preparation
            .admission
            .spawn(&tokio::runtime::Handle::current(), async move {
                let _permit = permit;
                match std::panic::AssertUnwindSafe(run_child(
                    child,
                    worker.clone(),
                    input,
                    turns,
                    timeout,
                ))
                .catch_unwind()
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => settlement.mark_unknown(),
                    Err(_) => {
                        worker.fail("child runner panicked");
                        if cleanup_harness.close().await.is_err() {
                            settlement.mark_unknown();
                        }
                    }
                }
                // Keep the permit until any background driver has exited.
                execution_scope.wait_idle().await;
            });
        Ok(json!({"runId":id,"sessionId":id,"status":"running"}))
    }
}

fn bounded_number(args: &Value, key: &str, min: u64, max: u64) -> Result<u64, String> {
    let value = args
        .get(key)
        .ok_or_else(|| format!("missing {key}"))?
        .as_u64()
        .ok_or_else(|| format!("{key} must be an integer"))?;
    if !(min..=max).contains(&value) {
        return Err(format!("{key} must be between {min} and {max}"));
    }
    Ok(value)
}

fn parse_tools(args: &Value) -> Result<Option<Vec<String>>, String> {
    args.get("tools")
        .map(|value| {
            value
                .as_array()
                .ok_or("tools must be a string array")?
                .iter()
                .map(|tool| {
                    tool.as_str()
                        .map(str::to_owned)
                        .ok_or("tools must be a string array")
                })
                .collect()
        })
        .transpose()
        .map_err(str::to_owned)
}

struct WatchdogLimits {
    startup: Duration,
    first_model: Duration,
    run_timeout: Duration,
    timeout_grace: Duration,
}

impl WatchdogLimits {
    fn new(timeout: u64) -> Self {
        Self {
            startup: Duration::from_secs(60),
            first_model: Duration::from_secs(15 * 60),
            run_timeout: Duration::from_secs(timeout),
            timeout_grace: Duration::from_secs(5),
        }
    }

    fn next_deadline(&self, submitted_at: Instant, state: &State) -> (Instant, String) {
        let overall = submitted_at + self.run_timeout + self.timeout_grace;
        if let Some(agent_started_at) = state.agent_started_at {
            let first_model = agent_started_at + self.first_model;
            if !state.first_model_progress && first_model < overall {
                return (
                    first_model,
                    format!(
                        "child showed no model progress within {} seconds of agent start",
                        self.first_model.as_secs()
                    ),
                );
            }
        } else {
            let startup = submitted_at + self.startup;
            if startup < overall {
                return (
                    startup,
                    format!(
                        "child did not start its agent loop within {} seconds",
                        self.startup.as_secs()
                    ),
                );
            }
        }
        (
            overall,
            format!(
                "child did not settle within {} seconds plus {} seconds of grace (watchdog)",
                self.run_timeout.as_secs(),
                self.timeout_grace.as_secs()
            ),
        )
    }
}

impl Job {
    /// Bounds the reported state and requests cooperative cancellation. It does
    /// not release the admission permit or prove that child work has stopped.
    fn watch(&self, submitted_at: Instant, limits: WatchdogLimits) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !state.is_finished() {
            let (deadline, failure) = limits.next_deadline(submitted_at, &state);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.finish_failure(&mut state, &failure);
                drop(state);
                self.cancel.cancel();
                tracing::warn!(%failure, "independent run watchdog fired");
                return;
            }
            // Recheck progress under the state lock when the deadline arrives.
            // Progress can only extend this wait, so only settlement must notify.
            (state, _) = self
                .settled
                .wait_timeout(state, remaining)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

async fn run_child(
    child: ChildHarness,
    job: Arc<Job>,
    prompt: String,
    turns: u32,
    timeout: u64,
) -> Result<(), String> {
    let lane = child.harness.lane("main");
    let run = lane.prompt_text(&prompt, Vec::new());
    tokio::pin!(run);
    let parent_abort = async {
        match &child.parent_signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let invocation_abort = async {
        match &job.invocation_signal {
            Some(signal) => signal.cancelled().await,
            None => std::future::pending::<()>().await,
        }
    };
    let result = tokio::select! {
        biased;
        _ = job.cancel.cancelled() => None,
        _ = invocation_abort => {job.fail("parent tool invocation cancelled"); None},
        _ = child.scope.cancelled() => {job.fail("parent run ended"); None},
        _ = parent_abort => {job.fail("parent run cancelled"); None},
        _ = tokio::time::sleep(Duration::from_secs(timeout)) => {job.fail(format!("child timed out after {timeout} seconds")); None},
        result = &mut run => Some(result),
    };
    if let Some(result) = result {
        match result {
            Ok(result) => job.complete(result.outcome, turns),
            Err(error) => {
                job.fail(format!("child run failed: {error}"));
            }
        }
    } else {
        // Abort even if cancellation raced ahead of the run's first poll. A closed
        // harness rejects admission; an admitted run gets its cancellation signal.
        let _ = lane.abort().await;
        let _ = child.harness.close().await;
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut run).await;
    }
    child
        .harness
        .close()
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;
