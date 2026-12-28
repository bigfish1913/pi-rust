use super::*;
use crate::{agent_harness::AgentHarness, events::RunEndEvent, types::AgentHarnessOptions};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn release_follows_run_end_callbacks_and_their_durable_context_writes() {
    let provider = FauxProvider::new(FauxScript::new().with_text("done"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(256, failed.clone());
    harness.set_execution_observer(Some(observer));
    let entered = CancellationToken::new();
    let callback_entered = entered.clone();
    let (release, released) = std::sync::mpsc::sync_channel(1);
    let released = Mutex::new(released);
    let callback_harness = harness.clone();
    let _subscription = harness.events().on::<RunEndEvent, _>(move |_| {
        callback_entered.cancel();
        released
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                callback_harness
                    .lane("main")
                    .send_message(
                        rpi_ai::UserMessage::new("callback context", 0).into(),
                        crate::types::SendMessageOptions {
                            trigger_turn: Some(false),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            })
        });
    });
    let request = ExecutionRequest::new(serde_json::json!("request"));
    let run_harness = harness.clone();
    let run_request = request.clone();
    let run = tokio::spawn(async move {
        run_request
            .scope(run_harness.lane("main").prompt_text("hello", vec![]))
            .await
    });
    tokio::time::timeout(Duration::from_secs(5), entered.cancelled())
        .await
        .unwrap();
    assert!(harness
        .lane("main")
        .active_operation()
        .await
        .unwrap()
        .is_some());
    while let Ok(event) = events.try_recv() {
        assert!(
            !matches!(event, ExecutionEvent::Released { .. }),
            "RunEnd is not lease release"
        );
    }
    release.send(()).unwrap();
    let result = run.await.unwrap().unwrap();
    let terminal = loop {
        match tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .unwrap()
            .unwrap()
        {
            ExecutionEvent::Released {
                identity,
                run_id,
                recovery_required,
                outcome,
                ..
            } => {
                assert_eq!(run_id, result.run_id);
                assert!(!recovery_required);
                assert!(matches!(outcome, Some(ExecutionOutcome::Run(_))));
                break identity;
            }
            _ => {}
        }
    };
    assert_eq!(terminal.request_id, Some(serde_json::json!("request")));
    assert_eq!(
        terminal.execution_id,
        request.last_execution().unwrap().execution_id
    );
    assert!(harness
        .lane("main")
        .active_operation()
        .await
        .unwrap()
        .is_none());
    let messages = harness
        .session()
        .view("main")
        .find_entries(&crate::session::types::EntryQuery::default())
        .await
        .unwrap();
    assert!(messages.iter().any(|message| serde_json::to_string(message)
        .unwrap()
        .contains("callback context")));
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn overflow_and_reader_loss_fail_closed_instead_of_losing_release() {
    for close_reader in [false, true] {
        let failed = CancellationToken::new();
        let (observer, receiver) = ExecutionObserver::channel(3, failed.clone());
        let first = ExecutionLease::new(observer.clone(), "main");
        let second = ExecutionLease::new(observer, "main");
        if close_reader {
            drop(receiver);
        }
        first.release("first".into(), false);
        second.release("second".into(), false);
        assert!(failed.is_cancelled());
    }
}

fn tool_partial() -> AgentEvent {
    AgentEvent::ToolExecutionUpdate {
        tool_call_id: "call".into(),
        tool_name: "bash".into(),
        args: serde_json::json!({}),
        partial_result: Arc::new(rpi_agent::types::AgentToolResult::default()),
    }
}

#[tokio::test]
async fn tool_partial_flood_preserves_start_release_and_barrier_order() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(4, failed.clone());
    let lease = ExecutionLease::new(observer.clone(), "main");
    let emitter = lease.emitter(Arc::new(rpi_agent::CollectorEmitter::default()), "run");
    for _ in 0..1000 {
        emitter.try_emit(tool_partial());
    }
    lease.release("run".into(), false);
    assert_eq!(observer.dropped_progress(), 998);
    assert!(!failed.is_cancelled());
    let flush_observer = observer.clone();
    let flush = tokio::spawn(async move { flush_observer.flush().await });
    let mut sequence = Vec::new();
    loop {
        match events.recv().await.unwrap() {
            ExecutionEvent::Started { .. } => sequence.push("start"),
            ExecutionEvent::Progress {
                event: AgentEvent::ToolExecutionUpdate { .. },
                ..
            } => sequence.push("partial"),
            ExecutionEvent::Released { .. } => sequence.push("release"),
            ExecutionEvent::Barrier(done) => {
                let _ = done.send(());
                break;
            }
            _ => panic!("unexpected event"),
        }
    }
    flush.await.unwrap();
    assert_eq!(sequence, ["start", "partial", "partial", "release"]);
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn awaited_message_boundaries_backpressure_without_consuming_release_capacity() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(3, failed.clone());
    let lease = ExecutionLease::new(observer.clone(), "main");
    observer
        .send(ExecutionEvent::SessionProgress(AgentEvent::TurnStart))
        .await;
    // The progress budget is full, but the second async event waits, not drops.
    let next_observer = observer.clone();
    let mut next =
        Box::pin(next_observer.send(ExecutionEvent::SessionProgress(AgentEvent::AgentStart)));
    assert!(futures::poll!(&mut next).is_pending());
    assert_eq!(observer.dropped_progress(), 0);
    lease.release("run".into(), false);
    assert!(!failed.is_cancelled());
    assert!(matches!(
        events.recv().await,
        Some(ExecutionEvent::Started { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(ExecutionEvent::SessionProgress(AgentEvent::TurnStart))
    ));
    next.await;
    assert!(matches!(
        events.recv().await,
        Some(ExecutionEvent::Released { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(ExecutionEvent::SessionProgress(AgentEvent::AgentStart))
    ));
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn compaction_stop_keeps_its_slot_when_the_queue_is_full() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(3, failed.clone());
    let lease = ExecutionLease::new(observer.clone(), "main");
    let span = observer
        .compaction_started(lease.identity.clone(), "run".into(), true)
        .await;
    assert!(span.is_some());
    // No progress budget is left: partials are dropped, the stop is not.
    observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
    assert_eq!(observer.dropped_progress(), 1);
    drop(span);
    lease.release("run".into(), false);
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(match event {
            ExecutionEvent::Started { .. } => "started",
            ExecutionEvent::CompactionProgress { active: true, .. } => "compacting",
            ExecutionEvent::CompactionProgress { active: false, .. } => "compacted",
            ExecutionEvent::Released { .. } => "released",
            _ => "other",
        });
    }
    assert_eq!(seen, ["started", "compacting", "compacted", "released"]);
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn compaction_start_waits_for_a_slow_reader_and_stops_on_reader_loss() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(3, failed.clone());
    let identity = ExecutionIdentity {
        execution_id: "execution".into(),
        request_id: None,
        lane: "main".into(),
    };
    observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
    let mut start = Box::pin(observer.compaction_started(identity.clone(), "run".into(), false));
    assert!(futures::poll!(&mut start).is_pending());
    assert!(!failed.is_cancelled());
    assert!(events.recv().await.is_some());
    let span = tokio::time::timeout(Duration::from_secs(1), start)
        .await
        .unwrap();
    assert!(span.is_some());
    let mut blocked = Box::pin(observer.compaction_started(identity, "run".into(), false));
    assert!(futures::poll!(&mut blocked).is_pending());
    drop(events);
    assert!(tokio::time::timeout(Duration::from_secs(1), blocked)
        .await
        .unwrap()
        .is_none());
    assert!(failed.is_cancelled());
}

/// Drain the queue and return the compaction `active` flags in delivery order.
fn compaction_flags(events: &mut ExecutionReceiver) -> Vec<bool> {
    let mut flags = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let ExecutionEvent::CompactionProgress { active, .. } = event {
            flags.push(active);
        }
    }
    flags
}

#[tokio::test]
async fn the_smallest_queue_delivers_compaction_start_and_stop_to_a_draining_reader() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(3, failed.clone());
    let reader = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            if let ExecutionEvent::CompactionProgress { run_id, active, .. } = event {
                seen.push((run_id, active));
            }
        }
        seen
    });
    let start = |run: &str| {
        let identity = ExecutionIdentity {
            execution_id: run.into(),
            request_id: None,
            lane: run.into(),
        };
        tokio::time::timeout(
            Duration::from_secs(1),
            observer.compaction_started(identity, run.into(), false),
        )
    };
    // An open compaction on one lane does not block a start on another.
    let first = start("first").await.unwrap();
    let second = start("second").await.unwrap();
    drop(first);
    drop(second);
    drop(observer);
    let seen = tokio::time::timeout(Duration::from_secs(1), reader)
        .await
        .unwrap()
        .unwrap();
    let expected = [
        ("first", true),
        ("second", true),
        ("first", false),
        ("second", false),
    ];
    assert_eq!(
        seen,
        expected.map(|(run, active)| (run.to_string(), active))
    );
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn outstanding_compaction_stops_are_bounded_without_using_lifecycle_slots() {
    let failed = CancellationToken::new();
    let (observer, mut events) = ExecutionObserver::channel(3, failed.clone());
    let lease = ExecutionLease::new(observer.clone(), "main");
    assert!(matches!(
        events.try_recv(),
        Ok(ExecutionEvent::Started { .. })
    ));
    let start = || observer.compaction_started(lease.identity.clone(), "run".into(), false);
    let mut spans = Vec::new();
    for _ in 0..3 {
        spans.push(
            tokio::time::timeout(Duration::from_secs(1), start())
                .await
                .unwrap()
                .unwrap(),
        );
        assert_eq!(compaction_flags(&mut events), [true]);
    }
    let mut waiting = Box::pin(start());
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(spans);
    assert!(futures::poll!(&mut waiting).is_pending());
    drop(waiting);
    observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
    lease.release("run".into(), false);
    for _ in 0..3 {
        assert!(matches!(
            events.try_recv(),
            Ok(ExecutionEvent::CompactionProgress { active: false, .. })
        ));
    }
    assert!(matches!(
        events.try_recv(),
        Ok(ExecutionEvent::SessionProgress(_))
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(ExecutionEvent::Released { .. })
    ));
    assert!(events.try_recv().is_err());
    assert!(!failed.is_cancelled());
}

#[tokio::test]
async fn cancelled_compaction_start_never_delivers_an_unpaired_start() {
    // Fill the progress budget, or every slot with lifecycle events. Then drop
    // the caller after it used the room made by a read, before it used that
    // room, or while it waits. The first case comes first because it is the one
    // where a start can be queued without its stop.
    for capacity in [3, 4] {
        for fill_progress in [true, false] {
            for (read, resume) in [(true, true), (true, false), (false, false)] {
                let case = format!(
                    "capacity={capacity} progress={fill_progress} read={read} resume={resume}"
                );
                let failed = CancellationToken::new();
                let (observer, mut events) = ExecutionObserver::channel(capacity, failed.clone());
                let identity = ExecutionIdentity {
                    execution_id: "execution".into(),
                    request_id: None,
                    lane: "main".into(),
                };
                let fill = if fill_progress {
                    capacity - 2
                } else {
                    capacity
                };
                for _ in 0..fill {
                    observer.publish(if fill_progress {
                        ExecutionEvent::SessionProgress(tool_partial())
                    } else {
                        ExecutionEvent::Started {
                            identity: identity.clone(),
                        }
                    });
                }
                let mut start =
                    Box::pin(observer.compaction_started(identity.clone(), "run".into(), false));
                assert!(futures::poll!(&mut start).is_pending(), "{case}");
                if read {
                    assert!(events.try_recv().is_ok(), "{case}");
                }
                // Drops the span, if any, before the caller is dropped.
                let started = resume && futures::poll!(&mut start).is_ready();
                drop(start);
                let flags = compaction_flags(&mut events);
                if resume {
                    assert_eq!(flags, [true, false], "{case}");
                } else {
                    assert!(flags.is_empty(), "{case}");
                }
                assert_eq!(started, resume, "{case}");

                // The abandoned wait returned its room.
                let span = tokio::time::timeout(
                    Duration::from_secs(1),
                    observer.compaction_started(identity, "run".into(), false),
                )
                .await
                .unwrap();
                assert!(span.is_some(), "{case}");
                drop(span);
                assert_eq!(compaction_flags(&mut events), [true, false], "{case}");
                assert!(!failed.is_cancelled(), "{case}");
            }
        }
    }
}

#[tokio::test]
async fn dropped_compaction_caller_leaves_a_slow_client_without_an_unpaired_start() {
    for queued in [1, 2] {
        let provider = FauxProvider::new(
            FauxScript::new()
                .with_text("## Goal\nSummary")
                .with_tokens_per_second(0.1),
        );
        let harness = AgentHarness::create(AgentHarnessOptions {
            model: provider.default_model().clone(),
            models: vec![provider],
            compaction: crate::types::CompactionSettings {
                enabled: false,
                reserve_tokens: 100,
                keep_recent_tokens: 20,
            },
            ..Default::default()
        })
        .await
        .unwrap();
        for n in 0..12 {
            harness
                .append_message(
                    rpi_ai::UserMessage::new(format!("turn {n}: {}", "words ".repeat(40)), n)
                        .into(),
                )
                .await
                .unwrap();
        }
        let failed = CancellationToken::new();
        let (observer, mut events) = ExecutionObserver::channel(4, failed.clone());
        harness.set_execution_observer(Some(observer.clone()));
        // The client reads nothing. With one permit left the start is queued and
        // the summary runs; with none left the caller waits to queue the start.
        for _ in 0..queued {
            observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
        }
        let compacting = CancellationToken::new();
        let signal = compacting.clone();
        let mut watch = harness.events().watch(|| ());
        watch.start(Arc::new(move |event| {
            use crate::events::HarnessEvent::CompactionProgress;
            if matches!(event, CompactionProgress(progress) if progress.active) {
                signal.cancel();
            }
        }));
        {
            // No request scope, as for an uncorrelated client. The listener runs in
            // the same poll that then waits for the queue or the summary.
            let lane = harness.lane("main");
            let compact = lane.compact(None);
            tokio::pin!(compact);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    biased;
                    _ = &mut compact => panic!("compaction must still be waiting"),
                    _ = compacting.cancelled() => {}
                }
            })
            .await
            .unwrap();
        }
        let flags = compaction_flags(&mut events);
        if queued == 1 {
            assert_eq!(flags, [true, false]);
        } else {
            assert!(flags.is_empty());
        }
        assert!(!failed.is_cancelled());
    }
}

#[tokio::test]
async fn reader_loss_unblocks_an_awaited_progress_budget() {
    let failed = CancellationToken::new();
    let (observer, events) = ExecutionObserver::channel(3, failed.clone());
    observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
    let mut next = Box::pin(observer.send(ExecutionEvent::SessionProgress(AgentEvent::AgentStart)));
    assert!(futures::poll!(&mut next).is_pending());
    drop(events);
    tokio::time::timeout(Duration::from_secs(1), next)
        .await
        .unwrap();
    assert!(failed.is_cancelled());
}

#[tokio::test]
async fn partial_reader_loss_and_unexpected_sync_boundary_loss_still_fail_closed() {
    for close_reader in [false, true] {
        let failed = CancellationToken::new();
        let (observer, events) = ExecutionObserver::channel(3, failed.clone());
        observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
        if close_reader {
            drop(events);
            observer.publish(ExecutionEvent::SessionProgress(tool_partial()));
        } else {
            observer.publish(ExecutionEvent::SessionProgress(AgentEvent::AgentStart));
        }
        assert!(failed.is_cancelled());
        assert_eq!(observer.dropped_progress(), 0);
    }
}

#[tokio::test]
async fn request_scope_is_not_inherited_by_an_autonomous_task() {
    let failed = CancellationToken::new();
    let (observer, mut receiver) = ExecutionObserver::channel(8, failed);
    let request = ExecutionRequest::new(serde_json::json!("parent"));
    request
        .scope(async {
            let owned = ExecutionLease::new(observer.clone(), "main");
            assert_eq!(owned.identity.request_id, Some(serde_json::json!("parent")));
            tokio::spawn(async move {
                let autonomous = ExecutionLease::new(observer, "main");
                assert!(autonomous.identity.request_id.is_none());
            })
            .await
            .unwrap();
        })
        .await;
    assert!(receiver.try_recv().is_ok());
}

#[tokio::test]
async fn staged_outcome_is_not_proof_of_durable_finalization() {
    let (observer, mut events) = ExecutionObserver::channel(8, CancellationToken::new());
    let mut lease = ExecutionLease::new(observer, "main");
    lease.durable_intent = true;
    lease.outcome = Some(ExecutionOutcome::Skipped);
    lease.release("run".into(), false);
    assert!(matches!(
        events.recv().await.unwrap(),
        ExecutionEvent::Started { .. }
    ));
    assert!(matches!(
        events.recv().await.unwrap(),
        ExecutionEvent::Released {
            recovery_required: true,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn suspended_polls_release_distinct_leases_without_a_terminal_run_end() {
    use rpi_ai::{
        providers::faux::{faux_assistant_message, DeferredPoll, FauxStep},
        types::{DeferredHandle, StopReason},
        Provider,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    let script = FauxScript::new();
    let provider = FauxProvider::new(script.clone());
    let handle = DeferredHandle {
        provider: provider.id().into(),
        model_id: provider.default_model().id.clone(),
        api: provider.default_model().api.as_str().into(),
        id: "parked".into(),
        expires_at: None,
        poll_after_ms: None,
        data: None,
    };
    let mut parked = faux_assistant_message("", StopReason::Deferred);
    parked.deferred = Some(handle.clone());
    script.set_responses(vec![FauxStep::Message(parked)]);
    provider.push_deferred_poll(DeferredPoll::StillDeferred(DeferredHandle {
        id: "parked-again".into(),
        ..handle.clone()
    }));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap();
    let (observer, mut events) = ExecutionObserver::channel(256, CancellationToken::new());
    harness.set_execution_observer(Some(observer));
    let ends = Arc::new(AtomicUsize::new(0));
    let count = ends.clone();
    let _callback = harness.events().on::<RunEndEvent, _>(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let first = ExecutionRequest::new(serde_json::json!("first"));
    let result = first
        .scope(harness.lane("main").prompt_text("hello", vec![]))
        .await
        .unwrap();
    assert!(matches!(
        result.outcome,
        HarnessRunOutcome::Suspended { .. }
    ));
    let poll = ExecutionRequest::new(serde_json::json!("poll"));
    let resumed = poll.scope(harness.resume(&handle.id)).await.unwrap();
    assert_eq!(result.run_id, resumed.run_id);
    assert_ne!(
        first.last_execution().unwrap().execution_id,
        poll.last_execution().unwrap().execution_id
    );
    let mut releases = 0;
    while let Ok(event) = events.try_recv() {
        if let ExecutionEvent::Released {
            recovery_required,
            outcome,
            run_id,
            ..
        } = event
        {
            assert_eq!(run_id, result.run_id);
            assert!(!recovery_required);
            assert!(matches!(
                outcome,
                Some(ExecutionOutcome::Run(HarnessRunOutcome::Suspended { .. }))
            ));
            releases += 1;
        }
    }
    assert_eq!(releases, 2);
    assert_eq!(ends.load(Ordering::SeqCst), 0);
    assert_eq!(
        harness
            .session()
            .find_open_operations("main", None)
            .await
            .unwrap()
            .len(),
        1
    );
}
