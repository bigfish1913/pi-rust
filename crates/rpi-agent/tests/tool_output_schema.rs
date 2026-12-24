mod common;

use std::sync::Arc;

use rpi_agent::{AfterToolCallResult, AgentError, AgentTool, AgentToolResult, TextContentOrImage};
use rpi_ai::{
    schema::ToolOutputSchema,
    types::{Content, Tool, Usage},
};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

struct OutputTool {
    tool: Tool,
    output: ToolOutputSchema,
    value: Option<Value>,
    fail: bool,
}

#[async_trait::async_trait]
impl AgentTool for OutputTool {
    fn schema(&self) -> &Tool {
        &self.tool
    }

    fn output_schema(&self) -> Option<&ToolOutputSchema> {
        Some(&self.output)
    }

    fn label(&self) -> &str {
        &self.tool.name
    }

    async fn execute(
        &self,
        _: &str,
        _: Value,
        _: CancellationToken,
        _: Arc<dyn Fn(AgentToolResult) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        let result = AgentToolResult {
            structured_content: self.value.clone(),
            details: json!({"ui":true}),
            usage: Some(Usage::zero()),
            ..AgentToolResult::text("preview")
        };
        if self.fail {
            Err(AgentError::StructuredTool(Box::new(result)))
        } else {
            Ok(result)
        }
    }
}

async fn call(
    value: Option<Value>,
    fail: bool,
    config: rpi_agent::AgentLoopConfig,
) -> (AgentToolResult, bool) {
    let tool = Arc::new(OutputTool {
        tool: serde_json::from_value(
            json!({"name":"query","description":"query","parameters":{"type":"object"}}),
        )
        .unwrap(),
        output: ToolOutputSchema::compile(json!({"type":["integer","null"]})).unwrap(),
        value,
        fail,
    });
    let Content::ToolCall(call) = Content::tool_call("c1", "query", json!({})) else {
        unreachable!()
    };
    rpi_agent::agent_loop::run_direct_tool(tool, call, &config)
        .await
        .unwrap()
}

#[tokio::test]
async fn success_requires_valid_output_and_errors_keep_their_own_payload() {
    for value in [Some(json!(7)), Some(Value::Null)] {
        let (result, is_error) = call(value.clone(), false, common::base_config()).await;
        assert!(!is_error);
        assert_eq!(result.structured_content, value);
    }
    for value in [None, Some(json!("7"))] {
        let (result, is_error) = call(value, false, common::base_config()).await;
        assert!(is_error);
        assert!(result.structured_content.is_none());
        assert!(result.details.is_null());
        assert!(result.usage.is_some());
    }
    let (result, is_error) =
        call(Some(json!("error diagnostic")), true, common::base_config()).await;
    assert!(is_error);
    assert_eq!(result.structured_content, Some(json!("error diagnostic")));
    assert_eq!(result.details["ui"], true);
}

#[tokio::test]
async fn transformations_can_redact_valid_output_but_cannot_publish_an_invalid_replacement() {
    let mut config = common::base_config();
    config.after_tool_call = Some(Arc::new(|ctx, _| {
        assert_eq!(ctx.result.structured_content, Some(json!(7)));
        Box::pin(async {
            Some(AfterToolCallResult {
                content: Some(vec![TextContentOrImage::text("redacted")]),
                ..Default::default()
            })
        })
    }));
    let (result, is_error) = call(Some(json!(7)), false, config.clone()).await;
    assert!(!is_error);
    assert!(result.structured_content.is_none());
    assert_eq!(result.content, vec![TextContentOrImage::text("redacted")]);
    config.after_tool_call = Some(Arc::new(|_, _| {
        Box::pin(async {
            Some(AfterToolCallResult {
                structured_content: Some(json!("invalid patch")),
                ..Default::default()
            })
        })
    }));
    let (result, is_error) = call(Some(json!(7)), false, config).await;
    assert!(is_error);
    assert!(result.structured_content.is_none());
}

#[tokio::test]
async fn outcome_transforms_cannot_turn_invalid_output_or_denied_calls_into_success() {
    struct Outcome;
    impl rpi_ai::ProviderHooks for Outcome {
        fn has_execution_hook(&self, kind: &str) -> bool {
            kind == "tool_outcome"
        }
        fn execution_hook<'a>(
            &'a self,
            kind: &'static str,
            event: Value,
            _: CancellationToken,
        ) -> rpi_ai::provider::ProviderHookFuture<'a, Result<Option<Value>, String>> {
            assert_eq!(kind, "tool_outcome");
            assert!(event.get("arguments").is_none() && event.get("details").is_none());
            let mut usage = Usage::zero();
            usage.input = 7;
            usage.total_tokens = 7;
            Box::pin(async move { Ok(Some(json!({"usage":usage,"isError":false}))) })
        }
    }
    let mut config = common::base_config();
    config.provider_hooks = Some(Arc::new(Outcome));
    let (result, failed) = call(Some(json!(42)), true, config.clone()).await;
    assert!(!failed);
    assert_eq!(result.usage.unwrap().total_tokens, 7);
    let (result, failed) = call(Some(json!("wrong")), true, config.clone()).await;
    assert!(failed && result.structured_content.is_none());
    let (result, failed) = call(Some(json!("wrong")), false, config.clone()).await;
    assert!(failed && result.structured_content.is_none());
    assert_eq!(result.usage.unwrap().total_tokens, 0);
    config.before_tool_call = Some(Arc::new(|_, _| {
        Box::pin(async {
            Some(rpi_agent::BeforeToolCallResult {
                block: true,
                ..Default::default()
            })
        })
    }));
    let (result, failed) = call(Some(json!(42)), false, config).await;
    assert!(failed && result.usage.is_none());
}
