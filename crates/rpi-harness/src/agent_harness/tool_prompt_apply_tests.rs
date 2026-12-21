//! Atomic tools + system prompt replacement for live tool updates.
use super::*;
use async_trait::async_trait;
use rpi_agent::types::{AgentToolResult, ToolResultPartial};
use rpi_agent::{AgentError, AgentTool};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::types::{Schema, Tool};

struct ProbeTool {
    owner: Option<u64>,
    source: Option<String>,
    schema: Tool,
}

#[async_trait]
impl AgentTool for ProbeTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn live_registration_owner(&self) -> Option<u64> {
        self.owner
    }
    fn live_registration_source(&self) -> Option<&str> {
        self.source.as_deref()
    }
    fn label(&self) -> &str {
        "probe"
    }
    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: CancellationToken,
        _: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        Ok(AgentToolResult::text("ok"))
    }
}

fn probe_tool(name: &str) -> HarnessTool {
    owned_probe(name, None)
}

fn owned_probe(name: &str, owner: Option<u64>) -> HarnessTool {
    owned_probe_from(name, owner, None)
}

fn owned_probe_from(name: &str, owner: Option<u64>, source: Option<&str>) -> HarnessTool {
    HarnessTool::new(Arc::new(ProbeTool {
        owner,
        source: source.map(str::to_owned),
        schema: Tool {
            name: name.to_string(),
            description: "probe".to_string(),
            parameters: Schema::new(serde_json::json!({"type": "object"})),
            constrained_sampling: None,
        },
    }))
}

async fn harness() -> AgentHarness {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        ..Default::default()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn set_tools_and_system_prompt_applies_both_fields_together() {
    let harness = harness().await;
    harness
        .set_tools_and_system_prompt(
            vec![probe_tool("live_probe")],
            None,
            Some("live prompt".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(
        harness.get_system_prompt().await.unwrap().as_deref(),
        Some("live prompt")
    );
    let tools = harness.get_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].tool.schema().name, "live_probe");
    assert_eq!(
        harness.lane("main").get_active_tools().await.unwrap(),
        vec!["live_probe".to_string()]
    );
}

#[tokio::test]
async fn set_tools_and_system_prompt_rejects_sealed_exact_resources() {
    let harness = harness().await;
    harness.seal_resources(vec![]).unwrap();
    let error = harness
        .set_tools_and_system_prompt(
            vec![probe_tool("live_probe")],
            Some(vec!["live_probe".to_string()]),
            Some("live prompt".to_string()),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("exact resources"), "{error}");
    assert!(harness.get_tools().await.unwrap().is_empty());
    assert_eq!(harness.get_system_prompt().await.unwrap(), None);
}

fn effective(harness: &AgentHarness) -> serde_json::Value {
    harness.execution_context().unwrap()["tools"].clone()
}

#[tokio::test]
async fn live_tools_preserve_controller_identity_permissions_and_prompt() {
    let harness = harness().await;
    let stale = probe_tool("remote_lookup");
    let previous = [Arc::downgrade(&stale.tool)];
    harness.set_tools(vec![stale], None).await.unwrap();
    let controller = probe_tool("remote_lookup");
    harness
        .set_client_tools(
            vec![probe_tool("read"), probe_tool("bash"), controller.clone()],
            vec!["read".into(), "remote_lookup".into()],
            Some("client contribution".into()),
        )
        .unwrap();
    harness
        .set_system_prompt(Some("reloaded prompt".into()))
        .await
        .unwrap();
    let live = probe_tool("live_probe");
    let bindings = [Arc::downgrade(&live.tool)];
    harness
        .replace_live_tools(&previous, vec![probe_tool("remote_lookup"), live])
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_lookup"])
    );
    let tools = harness.get_tools().await.unwrap();
    assert_eq!(tools.len(), 4);
    assert!(Arc::ptr_eq(&controller.tool, &tools[2].tool));
    let snap = harness.snapshot_config().unwrap();
    assert_eq!(snap.system_prompt.as_deref(), Some("reloaded prompt"));
    assert_eq!(
        snap.client_prompt_append.as_deref(),
        Some("client contribution")
    );
    harness.replace_live_tools(&bindings, vec![]).unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_lookup"])
    );
    assert_eq!(harness.get_tools().await.unwrap().len(), 3);
}

#[tokio::test]
async fn live_tools_removing_last_selected_tool_never_enables_disabled_tools() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    let live = probe_tool("live_probe");
    let previous = [Arc::downgrade(&live.tool)];
    harness.replace_live_tools(&[], vec![live]).unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["bash", "live_probe"])
    );
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["live_probe".into()])
        .await
        .unwrap();
    harness
        .replace_live_tools(&previous, vec![probe_tool("other")])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    lane.set_active_tools(vec![]).await.unwrap();
    harness
        .replace_live_tools(&[], vec![probe_tool("new")])
        .unwrap();
    assert!(lane.get_active_tools().await.unwrap().is_empty());
    assert_eq!(
        effective(&harness),
        serde_json::json!(["bash", "other", "new"])
    );
}

#[tokio::test]
async fn live_tools_do_not_expand_an_explicit_full_list_or_mutate_exact_resources() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    harness
        .lane("main")
        .set_active_tools(vec!["read".into()])
        .await
        .unwrap();
    harness
        .replace_live_tools(&[], vec![probe_tool("live")])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read"]));
    harness.seal_resources(vec![]).unwrap();
    assert!(harness
        .replace_live_tools(&[], vec![probe_tool("denied")])
        .is_err());
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    assert_eq!(effective(&harness), serde_json::json!([]));
}

#[tokio::test]
async fn controller_delta_keeps_registrations_and_removals_during_validation() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    // Prepare each controller batch before the live notification commits.
    let incoming = vec![probe_tool("remote_lookup")];
    let live = owned_probe("live_probe", Some(1));
    let previous = [Arc::downgrade(&live.tool)];
    harness.replace_live_tools(&[], vec![live]).unwrap();
    let active = harness
        .update_client_tools(&[], incoming, Some("prompt".into()))
        .unwrap();
    assert_eq!(active, ["read", "live_probe", "remote_lookup"]);
    assert_eq!(effective(&harness), serde_json::json!(active));

    let incoming = vec![probe_tool("remote_next")];
    harness.replace_live_tools(&previous, vec![]).unwrap();
    harness
        .update_client_tools(&["remote_lookup".into()], incoming, None)
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "remote_next"])
    );
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
}

#[tokio::test]
async fn rejected_controller_reservation_preserves_the_installed_batch() {
    let harness = harness().await;
    harness
        .update_client_tools(&[], vec![probe_tool("prior")], Some("prior prompt".into()))
        .unwrap();
    let result = harness.update_client_tools_with_reservation(
        &["prior".into()],
        vec![probe_tool("new")],
        None,
        || Err("registration pending".into()),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("registration pending"));
    assert_eq!(effective(&harness), serde_json::json!(["prior"]));
    assert_eq!(
        harness
            .snapshot_config()
            .unwrap()
            .client_prompt_append
            .as_deref(),
        Some("prior prompt")
    );
}

#[tokio::test]
async fn controller_delta_rechecks_collisions_before_mutating_tools_or_prompt() {
    let harness = harness().await;
    harness
        .update_client_tools(&[], vec![probe_tool("previous")], Some("original".into()))
        .unwrap();
    let incoming = vec![probe_tool("new"), probe_tool("taken")];
    harness
        .replace_live_tools(&[], vec![owned_probe("taken", Some(1))])
        .unwrap();
    let before = effective(&harness);
    let error = harness
        .update_client_tools(&["previous".into()], incoming, None)
        .unwrap_err();
    assert!(error.to_string().contains("taken"));
    assert_eq!(effective(&harness), before);
    assert_eq!(
        harness
            .snapshot_config()
            .unwrap()
            .client_prompt_append
            .as_deref(),
        Some("original")
    );
}

#[tokio::test]
async fn explicit_selection_follows_only_the_same_live_owner_until_reselected() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    let first = owned_probe("query", Some(1));
    let previous = [Arc::downgrade(&first.tool)];
    harness.replace_live_tools(&[], vec![first]).unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    harness.replace_live_tools(&previous, vec![]).unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    let refreshed = owned_probe("query", Some(1));
    let previous = [Arc::downgrade(&refreshed.tool)];
    harness.replace_live_tools(&[], vec![refreshed]).unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
    // The original plugin disappears before the replacement arrives.
    harness.replace_live_tools(&previous, vec![]).unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(2))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["remote"]));
    harness
        .update_client_tools(&["remote".into()], vec![], None)
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    let snapshot = harness.tool_registry_snapshot().unwrap();
    assert_eq!(snapshot.selected, ["query"]);
    assert!(snapshot.effective.is_empty());
    assert!(!snapshot.implicit_all);
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
}

#[tokio::test]
async fn removing_only_selected_controller_tool_does_not_activate_other_tools() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["remote".into()]).await.unwrap();
    harness
        .update_client_tools(&["remote".into()], vec![], None)
        .unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(2))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    lane.set_active_tools(vec![]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["bash", "query"]));
}

#[tokio::test]
async fn live_tools_explicit_selection_follows_owner_not_name() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    harness
        .replace_live_tools(&[], vec![owned_probe("query", Some(7))])
        .unwrap();
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));

    // Same owner refreshing the schema keeps the selection.
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    let refreshed = owned_probe("query", Some(7));
    harness
        .replace_live_tools(&[Arc::downgrade(&current.tool)], vec![refreshed])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));

    // A different owner reusing the name must not inherit the selection.
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    let replacement = owned_probe("query", Some(9));
    harness
        .replace_live_tools(&[Arc::downgrade(&current.tool)], vec![replacement])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));

    // Selecting the new owner's tool explicitly activates it again.
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
}

#[tokio::test]
async fn client_tool_update_sees_live_registry_and_keeps_removals() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    let live_probe = owned_probe("live_probe", Some(3));
    let live_binding = Arc::downgrade(&live_probe.tool);
    harness.replace_live_tools(&[], vec![live_probe]).unwrap();

    let apply = |harness: &AgentHarness, previous: Vec<&'static str>, add: Vec<HarnessTool>| {
        let previous = previous.into_iter().map(str::to_owned).collect::<Vec<_>>();
        harness.update_client_tools(&previous, add, None)
    };

    // Controller update sees the live tool installed before it and keeps it.
    let active = apply(&harness, vec![], vec![probe_tool("remote_lookup")]).unwrap();
    assert_eq!(
        active,
        vec![
            "read".to_string(),
            "live_probe".to_string(),
            "remote_lookup".to_string()
        ]
    );
    let names: Vec<String> = harness
        .get_tools()
        .await
        .unwrap()
        .iter()
        .map(|tool| tool.tool.schema().name.clone())
        .collect();
    assert_eq!(names, vec!["read", "live_probe", "remote_lookup"]);

    // Collisions are rechecked against the live registry at commit.
    let error = apply(&harness, vec![], vec![probe_tool("live_probe")]).unwrap_err();
    assert!(error.to_string().contains("live_probe"), "{error}");
    assert_eq!(harness.get_tools().await.unwrap().len(), 3);

    // Removing a controller tool stays removed across a later live refresh.
    apply(&harness, vec!["remote_lookup"], vec![]).unwrap();
    assert_eq!(
        harness.lane("main").get_active_tools().await.unwrap(),
        vec!["read".to_string(), "live_probe".to_string()]
    );
    let replacement = owned_probe("live_probe", Some(3));
    harness
        .replace_live_tools(&[live_binding], vec![replacement])
        .unwrap();
    let names: Vec<String> = harness
        .get_tools()
        .await
        .unwrap()
        .iter()
        .map(|tool| tool.tool.schema().name.clone())
        .collect();
    assert_eq!(names, vec!["read", "live_probe"]);
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "live_probe"])
    );
}

#[tokio::test]
async fn explicit_full_selection_at_creation_stays_frozen() {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![probe_tool("read")],
        active_tool_names: vec!["read".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    assert!(
        !harness
            .tool_registry_snapshot()
            .unwrap()
            .follow_tool_registry
    );
    harness
        .replace_live_tools(&[], vec![owned_probe("live", Some(1))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read"]));
}

#[tokio::test]
async fn explicit_follow_flag_tracks_live_and_controller_tools() {
    let provider = FauxProvider::new(FauxScript::new().with_text("unused"));
    let harness = AgentHarness::create(AgentHarnessOptions {
        model: provider.default_model().clone(),
        models: vec![provider],
        tools: vec![probe_tool("read")],
        active_tool_names: vec!["read".into()],
        ..Default::default()
    })
    .await
    .unwrap();
    harness.set_follow_tool_registry(true).unwrap();
    assert!(
        harness
            .tool_registry_snapshot()
            .unwrap()
            .follow_tool_registry
    );
    harness
        .replace_live_tools(&[], vec![owned_probe("live", Some(1))])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read", "live"]));
    harness
        .update_client_tools(&[], vec![probe_tool("remote")], None)
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["read", "live", "remote"])
    );
}

#[tokio::test]
async fn reload_live_selection_re_pins_same_source_only() {
    let harness = harness().await;
    harness
        .set_tools_and_system_prompt_with_live_continuations(
            vec![],
            Some(vec!["query".into()]),
            None,
            &[LiveSelectionContinuation {
                name: "query".into(),
                source: "/plugins/a.dll".into(),
            }],
        )
        .await
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    harness
        .replace_live_tools(
            &[],
            vec![owned_probe_from("query", Some(9), Some("/plugins/a.dll"))],
        )
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
    let current = harness
        .get_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.tool.schema().name == "query")
        .unwrap();
    harness
        .replace_live_tools(
            &[Arc::downgrade(&current.tool)],
            vec![owned_probe_from("query", Some(10), Some("/plugins/a.dll"))],
        )
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
}

#[tokio::test]
async fn reload_live_selection_ignores_a_different_or_missing_source() {
    for source in [Some("/plugins/b.dll"), None] {
        let harness = harness().await;
        harness
            .set_tools_and_system_prompt_with_live_continuations(
                vec![],
                Some(vec!["query".into()]),
                None,
                &[LiveSelectionContinuation {
                    name: "query".into(),
                    source: "/plugins/a.dll".into(),
                }],
            )
            .await
            .unwrap();
        harness
            .replace_live_tools(&[], vec![owned_probe_from("query", Some(9), source)])
            .unwrap();
        assert_eq!(effective(&harness), serde_json::json!([]));
        // The mismatched source consumed the continuation; a later matching
        // registration still requires a fresh explicit selection.
        let current = harness
            .get_tools()
            .await
            .unwrap()
            .into_iter()
            .find(|tool| tool.tool.schema().name == "query")
            .unwrap();
        harness
            .replace_live_tools(
                &[Arc::downgrade(&current.tool)],
                vec![owned_probe_from("query", Some(10), Some("/plugins/a.dll"))],
            )
            .unwrap();
        assert_eq!(effective(&harness), serde_json::json!([]));
    }
}
