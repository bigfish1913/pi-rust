mod common;
use std::sync::Arc;

use async_trait::async_trait;
use rpi_agent::{
    AgentError, AgentTool, AgentToolResult, LiveToolExposure, ToolLoadout, ToolNamespace,
};
use rpi_ai::types::Tool;
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct Fixture {
    schema: Tool,
    current: bool,
    namespace: Option<ToolNamespace>,
    exposure: LiveToolExposure,
}

#[async_trait]
impl AgentTool for Fixture {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn namespace(&self) -> Option<&ToolNamespace> {
        self.namespace.as_ref()
    }
    fn exposure(&self) -> LiveToolExposure {
        self.exposure
    }
    fn is_current(&self) -> bool {
        self.current
    }
    fn label(&self) -> &str {
        &self.schema.name
    }
    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: CancellationToken,
        _: Arc<dyn Fn(AgentToolResult) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        Ok(AgentToolResult::text("ok"))
    }
}

fn fixture(name: &str, exposure: LiveToolExposure) -> Arc<dyn AgentTool> {
    make_fixture(name, exposure, true)
}

fn make_fixture(name: &str, exposure: LiveToolExposure, current: bool) -> Arc<dyn AgentTool> {
    Arc::new(Fixture {
        current,
        schema: serde_json::from_value(json!({
            "name": name,
            "description": "fixture",
            "parameters": {"type": "object"}
        }))
        .unwrap(),
        namespace: Some(ToolNamespace {
            name: "mcp__docs".into(),
            aliases: vec!["docs".into()],
            description: Some("Documentation tools".into()),
            instructions: Some("Search before opening".into()),
        }),
        exposure,
    })
}

#[test]
fn namespace_validation_rejects_unsafe_or_duplicate_metadata() {
    let valid = ToolNamespace {
        name: "mcp__docs".into(),
        aliases: vec!["docs".into()],
        description: None,
        instructions: None,
    };
    assert!(valid.validate().is_ok());
    let mut invalid = valid.clone();
    invalid.aliases.extend(["other".into(), "docs".into()]);
    assert!(invalid.validate().is_err());
    invalid.aliases = vec!["bad/name".into()];
    assert!(invalid.validate().is_err());
}

#[test]
fn loadout_separates_registered_callable_and_declared_tools() {
    let tools = vec![
        fixture("direct", LiveToolExposure::Direct),
        make_fixture("retired", LiveToolExposure::Direct, false),
        fixture("off", LiveToolExposure::Direct),
        fixture("later", LiveToolExposure::Deferred),
        fixture("model", LiveToolExposure::ModelOnly),
        fixture("code", LiveToolExposure::CodeMode),
        fixture("hidden", LiveToolExposure::Hidden),
    ];
    let loadout = ToolLoadout::from_tools(
        tools,
        &[
            "direct".into(),
            "retired".into(),
            "model".into(),
            "hidden".into(),
        ],
    );
    assert_eq!(loadout.registered.len(), 6);
    assert_eq!(
        loadout.get_exposure("model"),
        Some(LiveToolExposure::ModelOnly)
    );
    assert_eq!(loadout.get_exposure("missing"), None);
    assert!(
        !rpi_agent::agent_tool::catalog_entry(loadout.registered[0].as_ref())
            .to_string()
            .contains("Search before opening")
    );
    assert_eq!(
        loadout
            .callable
            .iter()
            .map(|tool| tool.schema().name.as_str())
            .collect::<Vec<_>>(),
        vec!["direct", "later", "code"]
    );
    assert_eq!(
        loadout
            .declared
            .iter()
            .map(|tool| tool.schema().name.as_str())
            .collect::<Vec<_>>(),
        vec!["direct", "model"]
    );
    assert!(loadout.get_namespace("docs").is_none());
    assert!(loadout.get_namespace("mcp__docs").is_none());
    assert!(loadout.get_exposure("retired").is_none());
    assert_eq!(loadout.get_namespace("direct").unwrap().aliases, ["docs"]);
    assert_eq!(loadout.prompt_guidelines("direct"), Vec::<String>::new());
}

#[tokio::test]
async fn controller_entrypoint_cannot_impersonate_a_model_or_search() {
    use rpi_ai::types::{ToolCall, ToolCallType};
    for exposure in [
        LiveToolExposure::Hidden,
        LiveToolExposure::ModelOnly,
        LiveToolExposure::Deferred,
        LiveToolExposure::CodeMode,
        LiveToolExposure::Direct,
    ] {
        let call = ToolCall {
            kind: ToolCallType,
            id: "c".into(),
            name: "echo".into(),
            arguments: json!({}),
            thought_signature: None,
            namespace: None,
            recorded: None,
        };
        let result = rpi_agent::agent_loop::run_direct_tool(
            fixture("echo", exposure),
            call,
            &common::base_config(),
        )
        .await;
        assert_eq!(
            result.is_ok(),
            exposure == LiveToolExposure::Direct,
            "{exposure:?}"
        );
    }
}

#[test]
fn static_reachability_is_bounded_and_exact() {
    use rpi_agent::ToolReachability;
    let all = ToolReachability::from_json(&json!("all")).unwrap();
    assert!(all.permits("anything"));
    let names = ToolReachability::from_json(&json!(["read", "mcp__demo__echo"])).unwrap();
    assert!(names.permits("read"));
    assert!(!names.permits("Read"));
    assert!(!names.permits("demo"));
    assert!(!ToolReachability::from_json(&json!([]))
        .unwrap()
        .permits("read"));
    let list: Vec<_> = (0..257).map(|i| format!("t{i}")).collect();
    assert!(ToolReachability::from_json(&json!(&list[..256])).is_some());
    for invalid in [
        json!(list),
        json!(null),
        json!(true),
        json!("read"),
        json!([null]),
        json!(["read", "read"]),
        json!([" "]),
        json!(["read\n"]),
        json!(["é".repeat(101)]),
    ] {
        assert!(ToolReachability::from_json(&invalid).is_none(), "{invalid}");
    }
}
