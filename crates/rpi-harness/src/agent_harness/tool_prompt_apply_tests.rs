//! Atomic tools + system prompt replacement for live tool updates.
use super::*;
use async_trait::async_trait;
use rpi_agent::types::{AgentToolResult, ToolResultPartial};
use rpi_agent::{AgentError, AgentTool};
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
use rpi_ai::types::{Schema, Tool};

struct ProbeTool {
    schema: Tool,
}

#[async_trait]
impl AgentTool for ProbeTool {
    fn schema(&self) -> &Tool {
        &self.schema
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

fn live_tool(tool: HarnessTool, owner: u64) -> LiveTool {
    LiveTool { tool, owner }
}

fn probe_tool(name: &str) -> HarnessTool {
    HarnessTool::new(Arc::new(ProbeTool {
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
        .replace_live_tools(
            &previous,
            vec![
                live_tool(probe_tool("remote_lookup"), 1),
                live_tool(live, 1),
            ],
        )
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
    harness
        .replace_live_tools(&[], vec![live_tool(live, 1)])
        .unwrap();
    assert_eq!(
        effective(&harness),
        serde_json::json!(["bash", "live_probe"])
    );
    let lane = harness.lane("main");
    lane.set_active_tools(vec!["live_probe".into()])
        .await
        .unwrap();
    harness
        .replace_live_tools(&previous, vec![live_tool(probe_tool("other"), 1)])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    lane.set_active_tools(vec![]).await.unwrap();
    harness
        .replace_live_tools(&[], vec![live_tool(probe_tool("new"), 1)])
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
        .replace_live_tools(&[], vec![live_tool(probe_tool("live"), 1)])
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["read"]));
    harness.seal_resources(vec![]).unwrap();
    assert!(harness
        .replace_live_tools(&[], vec![live_tool(probe_tool("denied"), 1)])
        .is_err());
    assert_eq!(harness.get_tools().await.unwrap().len(), 2);
    assert_eq!(effective(&harness), serde_json::json!([]));
}

#[tokio::test]
async fn live_tools_explicit_selection_follows_owner_not_name() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("bash")], None)
        .await
        .unwrap();
    harness
        .replace_live_tools(&[], vec![live_tool(probe_tool("query"), 7)])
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
    let refreshed = probe_tool("query");
    let refreshed_binding = Arc::downgrade(&refreshed.tool);
    harness
        .replace_live_tools(
            &[Arc::downgrade(&current.tool)],
            vec![live_tool(refreshed, 7)],
        )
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
    let replacement = probe_tool("query");
    let replacement_binding = Arc::downgrade(&replacement.tool);
    harness
        .replace_live_tools(
            &[Arc::downgrade(&current.tool)],
            vec![live_tool(replacement, 9)],
        )
        .unwrap();
    assert_eq!(effective(&harness), serde_json::json!([]));

    // Selecting the new owner's tool explicitly activates it again.
    lane.set_active_tools(vec!["query".into()]).await.unwrap();
    assert_eq!(effective(&harness), serde_json::json!(["query"]));
    let _ = (refreshed_binding, replacement_binding);
}

#[tokio::test]
async fn client_tool_update_sees_live_registry_and_keeps_removals() {
    let harness = harness().await;
    harness
        .set_tools(vec![probe_tool("read")], None)
        .await
        .unwrap();
    let live_probe = probe_tool("live_probe");
    let live_binding = Arc::downgrade(&live_probe.tool);
    harness
        .replace_live_tools(&[], vec![live_tool(live_probe, 3)])
        .unwrap();

    let apply = |harness: &AgentHarness, previous: Vec<&'static str>, add: Vec<HarnessTool>| {
        harness.update_client_tools(move |current, active| {
            let mut registry: Vec<HarnessTool> = current
                .iter()
                .filter(|tool| !previous.contains(&tool.tool.schema().name.as_str()))
                .cloned()
                .collect();
            for candidate in &add {
                let name = candidate.tool.schema().name.clone();
                if registry.iter().any(|tool| tool.tool.schema().name == name) {
                    return Err(format!("tool name already in use: {name}"));
                }
                registry.push(candidate.clone());
            }
            let mut next_active: Vec<String> = active
                .iter()
                .filter(|name| !previous.contains(&name.as_str()))
                .cloned()
                .collect();
            next_active.extend(add.iter().map(|tool| tool.tool.schema().name.clone()));
            Ok((registry, next_active.clone(), None, next_active))
        })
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
    let replacement = probe_tool("live_probe");
    harness
        .replace_live_tools(&[live_binding], vec![live_tool(replacement, 3)])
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
