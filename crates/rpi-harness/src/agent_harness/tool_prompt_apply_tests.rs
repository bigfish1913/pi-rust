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
