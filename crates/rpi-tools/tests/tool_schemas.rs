//! Built-in tool JSON schemas omit struct-level developer doc comments
//! while preserving model-facing field descriptions.

use std::sync::Arc;

use rpi_agent::agent_tool::AgentTool;
use rpi_tools::tools::*;
use rpi_tools::InMemoryExecutionEnv;
use serde_json::Value;

fn fresh_context() -> ExecutionToolContext {
    let env = Arc::new(InMemoryExecutionEnv::with_cwd("/tmp/work".into()));
    ExecutionToolContext::new(env.clone(), Some(env))
}

fn has_desc(prop: &Value) -> bool {
    prop["description"].as_str().is_some_and(|s| !s.is_empty())
}

#[test]
fn builtin_tool_schemas_omit_struct_descriptions() {
    let ctx = fresh_context();
    let tools: [Arc<dyn AgentTool>; 5] = [
        create_bash_tool(&ctx, None),
        create_edit_tool(&ctx),
        create_powershell_tool(&ctx),
        create_read_tool(&ctx, None),
        create_write_tool(&ctx),
    ];
    for tool in tools {
        let name = &tool.schema().name;
        let schema = &tool.schema().parameters.0;
        assert_eq!(schema.get("description"), None, "{name}");
        for key in ["definitions", "$defs"] {
            if let Some(defs) = schema.get(key).and_then(Value::as_object) {
                for (def_name, def) in defs {
                    assert_eq!(def.get("description"), None, "{name}.{def_name}");
                }
            }
        }
    }
}

#[test]
fn builtin_tool_schemas_preserve_field_descriptions() {
    let ctx = fresh_context();
    let bash = create_bash_tool(&ctx, None);
    let read = create_read_tool(&ctx, None);
    let edit = create_edit_tool(&ctx);
    let bs = &bash.schema().parameters.0;
    let es = &edit.schema().parameters.0;
    assert!(has_desc(&bs["properties"]["command"]));
    assert!(has_desc(&read.schema().parameters.0["properties"]["path"]));
    assert!(has_desc(
        &es["properties"]["edits"]["items"]["properties"]["oldText"]
    ));
}

#[test]
fn coding_schemas_are_compact_and_keep_input_constraints() {
    let ctx = fresh_context();
    let tools = [
        create_read_tool(&ctx, None),
        create_bash_tool(&ctx, None),
        create_edit_tool(&ctx),
        create_write_tool(&ctx),
    ];
    let mut bytes = 0;
    for tool in &tools {
        let schema = tool.schema();
        let params = &schema.parameters.0;
        let json = serde_json::to_string(params).unwrap();
        bytes += schema.description.len() + json.len();
        for key in [
            "$schema",
            "title",
            "definitions",
            "$ref",
            "format",
            "default",
        ] {
            assert!(!json.contains(&format!("\"{key}\":")), "{json}");
        }
        let validator = jsonschema::JSONSchema::compile(params).unwrap();
        assert!(!validator.is_valid(&serde_json::json!({})));
        let (valid, invalid) = match schema.name.as_str() {
            "read" => (
                serde_json::json!({"path":"a", "offset":null}),
                serde_json::json!({"path":"a", "offset":-1}),
            ),
            "bash" => (
                serde_json::json!({"command":"ls", "timeout":null}),
                serde_json::json!({"command":"ls", "timeout":{}}),
            ),
            "edit" => (
                serde_json::json!({"path":"a", "edits":[{"oldText":"x", "newText":"y"}]}),
                serde_json::json!({"path":"a", "edits":[{"oldText":"x"}]}),
            ),
            "write" => (
                serde_json::json!({"path":"a", "content":""}),
                serde_json::json!({"path":"a"}),
            ),
            _ => unreachable!(),
        };
        assert!(validator.is_valid(&valid), "{json}");
        assert!(!validator.is_valid(&invalid), "{json}");
    }
    // Stable size proxy independent of the provider's tokenizer and envelope.
    assert!(
        bytes <= 2400,
        "four tool descriptions and schemas grew to {bytes} bytes"
    );
}

#[test]
fn headless_bash_omits_only_the_ui_label_and_accepts_recorded_calls() {
    let interactive = create_bash_tool(&fresh_context(), None);
    let headless = create_bash_tool(&fresh_context().with_bash_labels(false), None);
    let mut expected = interactive.schema().parameters.0.clone();
    let fields = expected["properties"].as_object_mut().unwrap();
    assert!(fields.remove("description").is_some());
    assert_eq!(headless.schema().parameters.0, expected);
    let validator = jsonschema::JSONSchema::compile(&expected).unwrap();
    assert!(validator.is_valid(&serde_json::json!({"command":"ls", "description":"List files"})));
}
