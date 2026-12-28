use super::*;
use serde_json::{json, Value};
use std::sync::atomic::AtomicUsize;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub(crate) struct Host {
    pub(crate) tool_changes: AtomicUsize,
    pub(crate) catalog_reloads: AtomicUsize,
    pub(crate) reject_catalog: std::sync::atomic::AtomicBool,
    calls: AtomicUsize,
    query_pause: Option<Arc<tokio::sync::Notify>>,
    query_started: tokio::sync::Notify,
    revoked: AtomicUsize,
    aborts: AtomicUsize,
    command_lists: AtomicUsize,
    stop_rounds: AtomicUsize,
    side_sinks: std::sync::Mutex<Vec<SideQuestionSink>>,
}
#[async_trait::async_trait]
impl RuntimeActionHost for Host {
    fn supports_live_tools(&self) -> bool {
        true
    }

    async fn extension_tools_changed(&self) {
        self.tool_changes.fetch_add(1, Ordering::SeqCst);
    }

    fn supports_live_provider_catalogs(&self) -> bool {
        true
    }

    async fn reload_models(&self, args: Value) -> Result<Value, String> {
        assert!(args.as_object().is_some_and(|object| object.is_empty()));
        self.catalog_reloads.fetch_add(1, Ordering::SeqCst);
        if self.reject_catalog.load(Ordering::SeqCst) {
            return Err("rejected".into());
        }
        Ok(json!({"models": 1}))
    }

    fn stop_round(&self, args: Value) -> Result<Value, String> {
        assert!(args.get("__rpiRuntimeKey").is_none());
        self.stop_rounds.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"requested":true}))
    }

    async fn list_commands(&self, args: Value) -> Result<Value, String> {
        assert!(args.get("__rpiRuntimeKey").is_none());
        self.command_lists.fetch_add(1, Ordering::SeqCst);
        Ok(
            json!({"commands":[{"name":"integrated","description":"both actions coexist","source":"extension"}]}),
        )
    }

    async fn side_question(
        &self,
        owner: u64,
        args: Value,
        sink: SideQuestionSink,
    ) -> Result<Value, String> {
        assert!(args.get("__rpiRuntimeKey").is_none());
        sink(json!({"op":"register","id":"btw-test","type":"text","slot":"overlay"}))?;
        self.side_sinks.lock().unwrap().push(sink);
        Ok(json!({"owner":owner}))
    }
    async fn abort(&self, args: Value) -> Result<Value, String> {
        self.aborts.fetch_add(1, Ordering::SeqCst);
        assert!(
            args.get("__rpiRuntimeKey").is_none(),
            "capabilities must not reach action payloads"
        );
        // No run is active in this mock: mirror the idle-lane no-op contract so
        // the test also pins "idle abort is not an error".
        Ok(json!({"aborted": false}))
    }
    async fn send_message(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn send_user_message(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn append_entry(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn set_session_name(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn append_usage(
        &self,
        args: Value,
        current: Box<dyn FnOnce(String) -> bool + Send>,
    ) -> Result<Value, String> {
        if !current("session".into()) {
            return Err("expired usage grant".into());
        }
        Ok(args)
    }
    async fn get_settings(&self, _: Value) -> Result<Value, String> {
        self.query_started.notify_one();
        if let Some(pause) = &self.query_pause {
            pause.notified().await;
        }
        Ok(json!({"cacheRetention":"short"}))
    }
    async fn get_capabilities(&self, _: Value) -> Result<Value, String> {
        Ok(json!({"provider":{"id":"fixture"}}))
    }
    async fn get_active_tools(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn set_active_tools(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn set_model(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn get_thinking_level(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn set_thinking_level(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn compact(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn get_system_prompt(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn new_session(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn fork(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn navigate_tree(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn switch_session(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn reload(&self, _: Value) -> Result<Value, String> {
        unreachable!()
    }
    async fn independent_run(&self, owner: u64, args: Value) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(
            rpi_agent::tool_execution_scope::invocation_signal().is_some(),
            "dispatch must retain the originating invocation's cancellation"
        );
        assert!(
            args.get("__rpiRuntimeKey").is_none(),
            "capabilities must not reach action payloads"
        );
        Ok(json!({"owner":owner}))
    }
    async fn get_execution_context(&self, _: Value) -> Result<Value, String> {
        Ok(json!({"tools":["goal"]}))
    }
    fn cancel_child_agents(&self, _: u64) {
        self.revoked.fetch_add(1, Ordering::SeqCst);
    }
}
fn call(id: usize, args: Value) -> (i32, Value) {
    call_action(RuntimeActionId::IndependentRun, id, args)
}

pub(super) fn call_action(action: RuntimeActionId, id: usize, args: Value) -> (i32, Value) {
    call_raw_action(action.into(), id, args)
}

fn call_raw_action(action: u32, id: usize, args: Value) -> (i32, Value) {
    let mut out = StbString::empty();
    let text = args.to_string();
    let rc = trampoline_runtime_action(
        action,
        StbStringRef::from_str(&text),
        &mut out,
        id as *mut c_void,
    );
    // SAFETY: the trampoline returned a live host allocation to its caller.
    let owned = unsafe {
        rpi_plugin_sdk::callbacks::OwnedString::from_raw(out, Some(crate::host_free_string))
    };
    (rc, serde_json::from_str(&owned.to_string_lossy()).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn legacy_goal_observes_child_restriction() {
    let root = ActionBridge::new(Handle::current(), Arc::new(Host::default()));
    for (name, child, expected) in [
        (
            "librpi_goal",
            true,
            json!({"tools":["goal"],"childAgent":false}),
        ),
        (
            "librpi_goal-v0.3.0-staged",
            true,
            json!({"tools":["goal"],"childAgent":false}),
        ),
        ("librpi_goal", false, json!({"tools":["goal"]})),
        ("librpi_other", true, json!({"tools":["goal"]})),
    ] {
        let plugin = root.for_plugin(name);
        let invocation = plugin.for_invocation(child, CancellationToken::new());
        assert_eq!(
            call_action(
                RuntimeActionId::GetExecutionContext,
                invocation.user_data() as usize,
                json!({}),
            ),
            (0, expected)
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_runs_require_a_live_top_level_invocation_and_its_capability() {
    let host = Arc::new(Host::default());
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("research");
    let child = plugin.for_invocation(true, CancellationToken::new());
    let parent = plugin.for_invocation(false, CancellationToken::new());
    assert_eq!(
        call(plugin.user_data() as usize, json!({"op":"start"})).0,
        1
    );
    assert_eq!(
        call(parent.user_data() as usize, json!({"op":"start"})).0,
        1
    );
    assert_eq!(
        call(
            parent.user_data() as usize,
            json!({"op":"start","__rpiRuntimeKey":"guessed"})
        )
        .0,
        1
    );
    assert_eq!(
        call(
            child.user_data() as usize,
            json!({"op":"start","__rpiRuntimeKey":child.invocation_key()})
        )
        .0,
        1
    );
    // A child synchronous callback cannot spoof another invocation's ID/key.
    {
        let _guard = child.enter_invocation();
        assert_eq!(
            call(
                parent.user_data() as usize,
                json!({"op":"start","__rpiRuntimeKey":parent.invocation_key()})
            )
            .0,
            1
        );
    }
    let accepted = call(
        parent.user_data() as usize,
        json!({"op":"start","__rpiRuntimeKey":parent.invocation_key()}),
    );
    assert_eq!(accepted.0, 0);
    assert_eq!(
        accepted.1["owner"],
        plugin.plugin_identity.as_ref().unwrap().0
    );
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    parent.invocation.as_ref().unwrap().signal.cancel();
    assert_eq!(
        call(
            parent.user_data() as usize,
            json!({"op":"start","__rpiRuntimeKey":parent.invocation_key()})
        )
        .0,
        1
    );
}

#[test]
fn retired_action_id_is_rejected_at_the_abi_boundary() {
    assert_eq!(
        call_raw_action(24, 0, json!({"op":"start"})),
        (2, json!({"error":"unknown runtime action id 24"})),
    );
}

#[tokio::test]
async fn dropped_candidate_and_unknown_handles_are_rejected_without_pointer_dereference() {
    let host = Arc::new(Host::default());
    let old = ActionBridge::new(Handle::current(), host.clone());
    let old_id = old.user_data() as usize;
    let candidate = ActionBridge::new(Handle::current(), host);
    let candidate_id = candidate.user_data() as usize;
    drop(candidate); // Failed reload: old bridge is still active.
    assert!(ActionBridge::resolve_handle(old_id).is_some());
    assert!(ActionBridge::resolve_handle(candidate_id).is_none());
    assert_eq!(
        call(candidate_id, json!({})).1["error"],
        "expired runtime handle"
    );
    assert_eq!(
        call(usize::MAX, json!({})).1["error"],
        "expired runtime handle"
    );
    let replacement = ActionBridge::new(Handle::current(), Arc::new(Host::default()));
    assert_ne!(replacement.user_data() as usize, candidate_id);
}

#[tokio::test]
async fn owner_scan_does_not_upgrade_or_pin_unrelated_bridges() {
    let root = ActionBridge::new(Handle::current(), Arc::new(Host::default()));
    let plugin = root.for_plugin("retiring");
    let invocation = plugin.for_invocation(false, CancellationToken::new());
    let own = [&root, &plugin, &invocation];
    for bridge in own {
        bridge.user_data();
        assert_eq!(Arc::strong_count(bridge), 1);
    }

    let unrelated = ActionBridge::new(Handle::current(), Arc::new(Host::default()));
    let unrelated_plugin = unrelated.for_plugin("unrelated");
    let unrelated_invocation = unrelated_plugin.for_invocation(false, CancellationToken::new());
    let unrelated_ids: Vec<_> = [&unrelated, &unrelated_plugin, &unrelated_invocation]
        .into_iter()
        .map(|bridge| bridge.user_data() as usize)
        .collect();

    // Hold the exact scan used by invalidate at the former race window. The
    // global upgrade-before-owner-filter pinned other sessions' invocations
    // until this vector was dropped, delaying immediate handle retirement.
    let live = root.bridges_for_owner();
    assert_eq!(live.len(), own.len());
    assert!(live
        .iter()
        .all(|bridge| Arc::ptr_eq(&bridge.active, &root.active)));
    for bridge in own {
        assert_eq!(Arc::strong_count(bridge), 2);
    }
    for bridge in [&unrelated, &unrelated_plugin, &unrelated_invocation] {
        assert_eq!(Arc::strong_count(bridge), 1);
    }
    drop(unrelated_invocation);
    drop(unrelated_plugin);
    drop(unrelated);
    for id in unrelated_ids {
        assert!(ActionBridge::resolve_handle(id).is_none());
    }
    drop(live);
    for bridge in own {
        assert_eq!(Arc::strong_count(bridge), 1);
    }
}

#[tokio::test]
async fn finishing_an_invocation_does_not_unload_its_plugin_owner() {
    let host = Arc::new(Host::default());
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("research");
    let invocation = plugin.for_invocation(false, CancellationToken::new());
    let id = invocation.user_data() as usize;
    drop(invocation);
    assert!(ActionBridge::resolve_handle(id).is_none());
    assert_eq!(host.revoked.load(Ordering::SeqCst), 0);
    root.invalidate();
    assert_eq!(host.revoked.load(Ordering::SeqCst), 1);
}

mod cancel_wait;
mod cleanup;
mod driver;
mod pacing;
mod streaming;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn side_questions_use_plugin_owner_and_stale_sinks_cannot_resurrect_panels() {
    let host = Arc::new(Host::default());
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("btw");
    let invoke = |bridge: &Arc<ActionBridge>| {
        let mut out = StbString::empty();
        let rc = trampoline_runtime_action(
            RuntimeActionId::SideQuestion.into(),
            StbStringRef::from_str(r#"{"op":"start","question":"q","owner":999}"#),
            &mut out,
            bridge.user_data(),
        );
        // SAFETY: trampoline transfers its output allocation to this caller.
        let output = unsafe {
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(out, Some(crate::host_free_string))
        };
        (
            rc,
            serde_json::from_str::<Value>(&output.to_string_lossy()).unwrap(),
        )
    };
    assert_eq!(invoke(&root).0, 1);
    let invocation = plugin.for_invocation(false, CancellationToken::new());
    assert_eq!(invoke(&invocation).0, 1);
    let value = invoke(&plugin);
    assert_eq!(value.0, 0);
    assert_eq!(value.1["owner"], plugin.plugin_identity.as_ref().unwrap().0);
    assert!(!root.extension_status_mailbox().panels().is_empty());
    root.invalidate();
    assert!(root.extension_status_mailbox().panels().is_empty());
    let sink = host.side_sinks.lock().unwrap()[0].clone();
    assert!(sink(json!({"op":"register","id":"btw-test","type":"text"})).is_err());
    assert!(root.extension_status_mailbox().panels().is_empty());
}

/// A newly appended action id must also bump the trampoline's `max_action_id`,
/// or it dispatches to `2` (unknown id) instead of reaching the host.
///
/// This pins the highest id end-to-end through the FFI entrypoint, which is the
/// one place the enum value, the `TryFrom` table and the ceiling have to agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn abort_reaches_the_host_and_is_not_blocked_by_the_action_id_ceiling() {
    let host = Arc::new(Host::default());
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("stopper");
    let mut out = StbString::empty();
    let rc = trampoline_runtime_action(
        RuntimeActionId::Abort.into(),
        StbStringRef::from_str("{}"),
        &mut out,
        plugin.user_data(),
    );
    // SAFETY: the trampoline returned a live host allocation to its caller.
    let owned = unsafe {
        rpi_plugin_sdk::callbacks::OwnedString::from_raw(out, Some(crate::host_free_string))
    };
    let value: Value = serde_json::from_str(&owned.to_string_lossy()).unwrap();
    assert_eq!(rc, 0, "Abort must dispatch, not fail as an unknown id");
    assert_eq!(value, json!({"aborted": false}));
    assert_eq!(host.aborts.load(Ordering::SeqCst), 1);
}

/// Independently developed wire actions must survive integration together.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn integrated_commands_abort_dialog_and_stop_round_dispatch_without_renumbering() {
    let host = Arc::new(Host::default());
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("integrated-actions");
    for (id, expected) in [
        (
            26,
            json!({"commands":[{"name":"integrated","description":"both actions coexist","source":"extension"}]}),
        ),
        (27, json!({"aborted":false})),
        (28, json!({"requests":[]})),
        (29, json!({"requested":true})),
    ] {
        let mut out = StbString::empty();
        let rc = trampoline_runtime_action(
            id,
            StbStringRef::from_str("{}"),
            &mut out,
            plugin.user_data(),
        );
        assert_eq!(rc, 0, "action {id} must reach its own host method");
        // SAFETY: a successful trampoline call returns a live host allocation.
        let owned = unsafe {
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(out, Some(crate::host_free_string))
        };
        let value: Value = serde_json::from_str(&owned.to_string_lossy()).unwrap();
        assert_eq!(value, expected);
    }
    assert!(root.ui_dialog_mailbox().external_takeover());
    root.ui_dialog_mailbox().release_takeover();
    assert!(!root.ui_dialog_mailbox().external_takeover());
    assert_eq!(host.command_lists.load(Ordering::SeqCst), 1);
    assert_eq!(host.aborts.load(Ordering::SeqCst), 1);
    assert_eq!(host.stop_rounds.load(Ordering::SeqCst), 1);
    let mut out = StbString::empty();
    assert_eq!(
        trampoline_runtime_action(
            RuntimeActionId::MAX + 1,
            StbStringRef::from_str("{}"),
            &mut out,
            plugin.user_data()
        ),
        2
    );
    assert_eq!(host.command_lists.load(Ordering::SeqCst), 1);
    assert_eq!(host.aborts.load(Ordering::SeqCst), 1);
    assert_eq!(host.stop_rounds.load(Ordering::SeqCst), 1);
}

#[path = "../../../rpi-agent/tests/common/mod.rs"]
mod agent_common;
mod tool_program;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_queries_require_a_live_plugin_and_reject_narrowed_or_stale_invocations() {
    let root = ActionBridge::new(Handle::current(), Arc::new(Host::default()));
    let plugin = root.for_plugin("catalog");
    let child = plugin.for_invocation(true, CancellationToken::new());
    let token = CancellationToken::new();
    let parent = plugin.for_invocation(false, token.clone());
    let query = |action, bridge: &Arc<ActionBridge>, args| {
        call_action(action, bridge.user_data() as usize, args).0
    };
    let actions = [
        RuntimeActionId::GetSettings,
        RuntimeActionId::GetCapabilities,
    ];
    for action in actions {
        assert_eq!(query(action, &root, json!({})), 1);
        assert_eq!(query(action, &plugin, json!({"raw":true})), 1);
        assert_eq!(query(action, &plugin, json!({})), 0);
        assert_eq!(query(action, &parent, json!({})), 1);
        assert_eq!(
            query(
                action,
                &parent,
                json!({"__rpiRuntimeKey":parent.invocation_key()})
            ),
            0
        );
        assert_eq!(
            query(
                action,
                &child,
                json!({"__rpiRuntimeKey":child.invocation_key()})
            ),
            1
        );
        let _guard = child.enter_invocation();
        assert_eq!(query(action, &plugin, json!({})), 1);
    }
    token.cancel();
    for action in actions {
        assert_eq!(
            query(
                action,
                &parent,
                json!({"__rpiRuntimeKey":parent.invocation_key()})
            ),
            1
        );
    }
    root.invalidate();
    for action in actions {
        assert_eq!(query(action, &plugin, json!({})), 1);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retirement_during_settings_lookup_discards_the_old_result() {
    let resume = Arc::new(tokio::sync::Notify::new());
    let host = Arc::new(Host {
        query_pause: Some(resume.clone()),
        ..Default::default()
    });
    let root = ActionBridge::new(Handle::current(), host.clone());
    let plugin = root.for_plugin("catalog");
    let id = plugin.user_data() as usize;
    let read = tokio::task::spawn_blocking(move || {
        call_action(RuntimeActionId::GetSettings, id, json!({}))
    });
    let started = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        host.query_started.notified(),
    )
    .await;
    root.invalidate();
    resume.notify_one();
    started.unwrap();
    let (status, data) = read.await.unwrap();
    assert_eq!(status, 1);
    assert!(data.get("cacheRetention").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_namespace_actions_require_the_registration_handle() {
    use RuntimeActionId::{
        GetPendingNamespaces as List, RegisterPendingNamespace as Begin,
        SettlePendingNamespace as End,
    };
    let root = ActionBridge::new(tokio::runtime::Handle::current(), Arc::new(Host::default()));
    let first = root.for_plugin("same");
    let second = root.for_plugin("same");
    let request = json!({"namespace":{"name":"docs","instructions":"private"}});
    let call = |bridge: &Arc<ActionBridge>, action, payload| {
        call_action(action, bridge.user_data() as usize, payload)
    };
    assert_ne!(call(&root, Begin, request.clone()).0, 0);
    let (rc, reply) = call(&first, Begin, request.clone());
    assert_eq!(rc, 0);
    let generation = reply["generation"].as_u64().unwrap();
    let finish = json!({"name":"docs","generation":generation,"status":"failed","error":"private"});
    assert_ne!(call(&second, End, finish.clone()).0, 0);
    assert_eq!(call(&second, List, json!({})).1["namespaces"], json!([]));
    assert_ne!(call(&first, List, json!({"owner":1})).0, 0);
    for child in [false, true] {
        let invocation = first.for_invocation(child, CancellationToken::new());
        assert_ne!(call(&invocation, Begin, request.clone()).0, 0);
        assert_ne!(call(&invocation, List, json!({})).0, 0);
        assert_ne!(call(&invocation, End, finish.clone()).0, 0);
        assert_ne!(
            call(
                &first,
                List,
                json!({"__rpiRuntimeKey":invocation.invocation_key()})
            )
            .0,
            0
        );
    }
    let (rc, pending) = call(&first, List, json!({}));
    assert_eq!(rc, 0);
    assert_eq!(pending["namespaces"][0]["generation"], generation);
    assert!(!pending.to_string().contains("private"));
    let (rc, settled) = call(&first, End, finish.clone());
    assert_eq!(rc, 0);
    assert!(!settled.to_string().contains("private"));
    assert_ne!(call(&first, End, finish).0, 0);
    root.seal_live_tools();
    assert_ne!(call(&first, Begin, request).0, 0);
}
