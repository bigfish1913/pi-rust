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
fn coding_schemas_match_pi_fields_and_keep_input_constraints() {
    fn check_fields(params: &Value, fields: &[&str], required: &[&str]) {
        let props = params["properties"].as_object().unwrap();
        assert_eq!(props.len(), fields.len(), "{params}");
        assert!(fields.iter().all(|k| props.contains_key(*k)), "{params}");
        let keys = params["required"].as_array().unwrap();
        assert_eq!(keys.len(), required.len(), "{params}");
        assert!(
            required.iter().all(|k| keys.iter().any(|v| v == *k)),
            "{params}"
        );
    }

    let ctx = fresh_context().with_bash_labels(false);
    for tool in [
        create_read_tool(&ctx, None),
        create_bash_tool(&ctx, None),
        create_edit_tool(&ctx),
        create_write_tool(&ctx),
    ] {
        let schema = tool.schema();
        let params = &schema.parameters.0;
        let json = serde_json::to_string(params).unwrap();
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
            "read" => {
                check_fields(params, &["path", "offset", "limit"], &["path"]);
                (
                    serde_json::json!({"path":"a", "offset":null}),
                    serde_json::json!({"path":"a", "offset":-1}),
                )
            }
            "bash" => {
                check_fields(params, &["command", "timeout"], &["command"]);
                (
                    serde_json::json!({"command":"ls", "timeout":null}),
                    serde_json::json!({"command":"ls", "timeout":{}}),
                )
            }
            "edit" => {
                check_fields(params, &["path", "edits"], &["path", "edits"]);
                let fields = &["oldText", "newText"];
                check_fields(&params["properties"]["edits"]["items"], fields, fields);
                (
                    serde_json::json!({"path":"a", "edits":[{"oldText":"x", "newText":"y"}]}),
                    serde_json::json!({"path":"a", "edits":[{"oldText":"x"}]}),
                )
            }
            "write" => {
                check_fields(params, &["path", "content"], &["path", "content"]);
                (
                    serde_json::json!({"path":"a", "content":""}),
                    serde_json::json!({"path":"a"}),
                )
            }
            name => panic!("unexpected tool {name}"),
        };
        assert!(validator.is_valid(&valid), "{json}");
        assert!(!validator.is_valid(&invalid), "{json}");
    }
}

#[test]
fn headless_bash_omits_only_the_ui_label_and_accepts_recorded_calls() {
    let interactive = create_bash_tool(&fresh_context(), None);
    let headless = create_bash_tool(&fresh_context().with_bash_labels(false), None);
    assert_eq!(
        interactive.schema().description,
        headless.schema().description
    );
    let mut expected = interactive.schema().parameters.0.clone();
    let fields = expected["properties"].as_object_mut().unwrap();
    assert!(fields.remove("description").is_some());
    assert_eq!(headless.schema().parameters.0, expected);
    let validator = jsonschema::JSONSchema::compile(&expected).unwrap();
    assert!(validator.is_valid(&serde_json::json!({"command":"ls", "description":"List files"})));
}
