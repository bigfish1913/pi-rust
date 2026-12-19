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
