use super::*;
use serde_json::{json, Value};
use std::sync::Barrier;

static LOCK: Mutex<()> = Mutex::new(());
static EVENTS: Mutex<Vec<(EventTag, Value)>> = Mutex::new(Vec::new());
static TRANSFORMS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

rpi_plugin_sdk::event_handler! { fn capture(event, _data) {
    if let Some(text) = event.data_text() {
        if let Ok(value) = serde_json::from_str(&text) {
            EVENTS.lock().unwrap().push((event.tag(), value));
        }
    }
    0
} }
rpi_plugin_sdk::string_handler! { fn transform(input, output, _data) {
    let Ok(value) = serde_json::from_str::<Value>(input) else { return 1; };
    let prompt = format!("scope:{}", value["agentId"].as_str().unwrap_or("none"));
    TRANSFORMS.lock().unwrap().push(value);
    i32::from(!output.write(json!({"systemPrompt":prompt}).to_string()))
} }
use rpi_plugin_sdk::callbacks::free_string as free;

fn registry() -> Arc<RegistrySnapshot> {
    let mut registry = crate::registry::ExtensionRegistry::new();
    for tag in [
        EventTag::BeforeAgentStart,
        EventTag::BeforeProviderRequest,
        EventTag::BeforeProviderHeaders,
        EventTag::AfterProviderResponse,
    ] {
        registry.register_event_handler(
            "scoped-context".into(),
            tag,
            capture,
            std::ptr::null_mut(),
        );
    }
    registry.register_before_agent_start(transform, free, std::ptr::null_mut());
    Arc::new(registry.snapshot())
}
fn hooks(
    snapshot: Arc<RegistrySnapshot>,
    identity: ExtensionProviderContext,
) -> ExtensionProviderHooks {
    ExtensionProviderHooks {
        snapshot,
        _keepalive: Arc::new(PluginKeepalive::new(Vec::new(), None)),
        context: None,
        last_before_agent_start: Mutex::new(None),
        last_forced_prompt: Mutex::new(None),
    }
    .with_context(identity)
}
fn model() -> Model {
    Model::new(
        "fixture-model",
        "fixture-model",
        rpi_ai::Api::AnthropicMessages,
        "fixture-provider",
        "https://example.invalid",
    )
}
fn prompt() -> Context {
    Context::new(vec![Message::User(rpi_ai::types::UserMessage::new(
        "fixture prompt",
        42,
    ))])
}

#[test]
fn shared_registry_concurrent_bindings_keep_transform_and_all_event_identities_separate() {
    let _lock = LOCK.lock().unwrap();
    EVENTS.lock().unwrap().clear();
    TRANSFORMS.lock().unwrap().clear();
    let registry = registry();
    let barrier = Arc::new(Barrier::new(8));
    std::thread::scope(|scope| {
        for index in 0..8 {
            let hook = hooks(
                registry.clone(),
                ExtensionProviderContext {
                    agent_id: Some(format!("agent-{index}")),
                    session_id: (index % 2 == 0).then(|| format!("session-{index}")),
                },
            );
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                let model = model();
                let mut context = prompt();
                let expected_prompt = format!("scope:agent-{index}");
                assert_eq!(
                    hook.transform_context(&model, &context)
                        .unwrap()
                        .system_prompt,
                    Some(expected_prompt.clone())
                );
                // Repeated provider turns retain the single transform result.
                assert_eq!(
                    hook.transform_context(&model, &context)
                        .unwrap()
                        .system_prompt,
                    Some(expected_prompt.clone())
                );
                context.system_prompt = Some(expected_prompt);
                hook.before_request(&model, &context, &SimpleStreamOptions::default());
                hook.before_request(&model, &context, &SimpleStreamOptions::default());
                let message = AssistantMessage::empty(
                    model.api.clone(),
                    "fixture-provider",
                    "fixture-model",
                    43,
                );
                hook.after_response(&model, &message);
            });
        }
    });
    let transforms = TRANSFORMS.lock().unwrap();
    assert_eq!(
        transforms.len(),
        8,
        "same prompt timestamp in other Agents cannot deduplicate this Agent"
    );
    let events = EVENTS.lock().unwrap();
    assert_eq!(events.len(), 8 * 6);
    for index in 0..8 {
        let id = format!("agent-{index}");
        let session = if index % 2 == 0 {
            json!(format!("session-{index}"))
        } else {
            Value::Null
        };
        let own: Vec<_> = events
            .iter()
            .filter(|(_, value)| value["agentId"] == id)
            .collect();
        assert_eq!(own.len(), 6);
        assert_eq!(
            own.iter()
                .filter(|(tag, _)| *tag == EventTag::BeforeAgentStart)
                .count(),
            1
        );
        for (_, value) in own {
            assert_eq!(value["sessionId"], session);
        }
        let transformed = transforms
            .iter()
            .find(|value| value["agentId"] == id)
            .unwrap();
        assert_eq!(transformed["sessionId"], session);
    }
}

#[test]
fn explicit_sessionless_context_never_adopts_an_ambient_cli_session() {
    // Isolate the deliberately nonempty environment in a test child, without
    // racing process-global env mutation against the rest of the test suite.
    if std::env::var_os("RPI_TEST_SCOPED_PROVIDER_CONTEXT").is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("provider_hooks::context_tests::explicit_sessionless_context_never_adopts_an_ambient_cli_session")
            .env("RPI_TEST_SCOPED_PROVIDER_CONTEXT", "1")
            .env(rpi_plugin_sdk::SESSION_ID_ENV, "ambient-single-session-must-not-leak")
            .output().unwrap();
        assert!(
            output.status.success(),
            "isolated identity regression failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    assert!(std::env::var(rpi_plugin_sdk::SESSION_ID_ENV).is_ok());
    let identity = ExtensionProviderContext::default();
    let explicit = before_agent_start_event("p", 0, &prompt(), Some(&identity));
    assert!(explicit["sessionId"].is_null());
    assert!(explicit["agentId"].is_null());
    let legacy = before_agent_start_event("p", 0, &prompt(), None);
    assert_eq!(legacy["sessionId"], "ambient-single-session-must-not-leak");
    let hook = hooks(registry(), identity);
    hook.before_request(&model(), &prompt(), &SimpleStreamOptions::default());
    assert!(EVENTS
        .lock()
        .unwrap()
        .iter()
        .all(|(_, value)| value["sessionId"].is_null()));
}

#[test]
fn independent_runs_leave_parent_prompt_and_observer_state_alone() {
    use rpi_agent::tool_execution_scope::ToolExecutionScope;

    let _lock = LOCK.lock().unwrap();
    EVENTS.lock().unwrap().clear();
    TRANSFORMS.lock().unwrap().clear();
    let hook = hooks(registry(), ExtensionProviderContext::default());
    let parent = prompt();
    let request = |ctx: &Context| {
        let patch = hook.transform_context(&model(), ctx);
        hook.before_request(&model(), ctx, &SimpleStreamOptions::default());
        patch
    };
    let original = request(&parent).expect("parent transform");
    // Match the real shared binding, including a child with the parent's timestamp.
    // It must neither reuse the parent's patch nor evict it with its own prompt.
    let barrier = Barrier::new(3);
    let children = std::thread::scope(|threads| {
        let calls: Vec<_> = (42..45)
            .map(|timestamp| {
                let request = &request;
                let barrier = &barrier;
                threads.spawn(move || {
                    barrier.wait();
                    let scope = Arc::new(ToolExecutionScope::default());
                    futures::executor::block_on(scope.run(async {
                        request(&Context::new(vec![Message::User(
                            rpi_ai::types::UserMessage::new("child", timestamp),
                        )]))
                    }))
                })
            })
            .collect();
        calls
            .into_iter()
            .map(|call| call.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(children.iter().all(Option::is_none));
    assert_eq!(request(&parent), Some(original));
    assert_eq!(TRANSFORMS.lock().unwrap().len(), 1);
    let events = EVENTS.lock().unwrap();
    let count = |tag| events.iter().filter(|(t, _)| *t == tag).count();
    assert_eq!(count(EventTag::BeforeAgentStart), 1);
    assert_eq!(count(EventTag::BeforeProviderRequest), 5);
    assert_eq!(count(EventTag::BeforeProviderHeaders), 5);
}

#[test]
fn prompt_callback_can_reenter_without_waiting_or_repeating_side_effects() {
    use std::sync::Weak;

    static ACTIVE: Mutex<Weak<ExtensionProviderHooks>> = Mutex::new(Weak::new());
    rpi_plugin_sdk::string_handler! { fn reenter(_input, output, _data) {
        // Take the reference once so even a broken cache cannot recurse forever.
        let Some(hook) = std::mem::take(&mut *ACTIVE.lock().unwrap()).upgrade() else {
            return 1;
        };
        // Fail promptly on the old lock-across-callback implementation.
        if hook.last_forced_prompt.try_lock().is_err() {
            return 1;
        }
        if hook.transform_context(&model(), &prompt()).is_some() {
            return 1;
        }
        i32::from(!output.write(json!({"systemPrompt":"patched"}).to_string()))
    } }
    let mut registry = crate::registry::ExtensionRegistry::new();
    registry.register_before_agent_start(reenter, free, std::ptr::null_mut());
    let hook = Arc::new(hooks(
        Arc::new(registry.snapshot()),
        ExtensionProviderContext::default(),
    ));
    *ACTIVE.lock().unwrap() = Arc::downgrade(&hook);
    for _ in 0..2 {
        let patch = hook.transform_context(&model(), &prompt()).unwrap();
        assert_eq!(patch.system_prompt.as_deref(), Some("patched"));
    }
}

rpi_plugin_sdk::string_handler! { fn first_headers(input, output, _data) {
    let event: Value = serde_json::from_str(input).unwrap();
    if event["agentId"] != "a1" || event["sessionId"] != "s1" || event["headers"]["X-Model"] != "model" || event.get("apiKey").is_some() {
        return 1;
    }
    i32::from(!output.write(json!({"headers":{"X-Trace":event["sessionId"],"X-Delete":null}}).to_string()))
} }
rpi_plugin_sdk::string_handler! { fn bad_headers(_input, output, _data) {
    output.write(json!({"headers":{"X-Trace":"bad","x-inject":"a\r\nb"}}).to_string());
    0
} }
rpi_plugin_sdk::string_handler! { fn failed_headers(_input, output, _data) {
    output.write(json!({"headers":{"X-Trace":"failed"}}).to_string());
    -1
} }
rpi_plugin_sdk::string_handler! { fn last_headers(input, output, _data) {
    let event: Value = serde_json::from_str(input).unwrap();
    if event["headers"].get("x-delete").is_some() || event["headers"]["x-trace"] != "s1" { return 1; }
    i32::from(!output.write(json!({"headers":{"X-TRACE":"last"}}).to_string()))
} }

#[test]
fn header_only_plugins_chain_per_request_and_keep_observer_approval_separate() {
    let mut registry = crate::registry::ExtensionRegistry::new();
    for callback in [first_headers, bad_headers, failed_headers, last_headers] {
        let mut plugin = crate::registry::ExtensionRegistry::new();
        plugin.register_before_provider_headers(callback, free, std::ptr::null_mut());
        let inventory = plugin.registration_inventory();
        assert_eq!(inventory.before_provider_headers, 1);
        assert!(inventory.event_handlers.is_empty());
        registry.absorb(plugin);
    }
    let session = ExtensionSession::from_parts(
        Arc::new(registry.snapshot()),
        PluginKeepalive::empty(),
        vec![],
        None,
    );
    let hooks = ExtensionProviderHooks::from_session(&session)
        .unwrap()
        .with_context(ExtensionProviderContext {
            agent_id: Some("a1".into()),
            session_id: Some("s1".into()),
        });
    let mut model = model();
    model.headers = Some([("X-Model".into(), "model".into())].into());
    let opts = SimpleStreamOptions {
        headers: Some(
            [
                ("X-Trace".into(), "old".into()),
                ("x-delete".into(), "gone".into()),
            ]
            .into(),
        ),
        session_id: Some("other".into()),
        ..Default::default()
    };
    for _ in 0..2 {
        let patch = hooks.before_request(&model, &prompt(), &opts).unwrap();
        let mut request = opts.clone();
        patch.apply(&mut request);
        assert_eq!(
            request.headers,
            Some([("x-trace".into(), "last".into())].into())
        );
    }
    assert_eq!(opts.headers.unwrap()["X-Trace"], "old");
}

#[tokio::test]
async fn scoped_hooks_never_relabel_another_sessions_payload() {
    for session_id in [None, Some("bound".to_string())] {
        let hook = hooks(
            registry(),
            ExtensionProviderContext {
                session_id,
                ..Default::default()
            },
        );
        for event in [json!({}), json!({"sessionId":"other"})] {
            for kind in ["message_end_edit", "prepare_loadout"] {
                assert!(hook
                    .execution_hook(kind, event.clone(), Default::default())
                    .await
                    .is_err());
            }
        }
    }
}
