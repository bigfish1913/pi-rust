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
    let tools: [Arc<dyn AgentTool>; 9] = [
        create_bash_tool(&ctx, None),
        create_edit_tool(&ctx),
        create_find_tool(&ctx, None),
        create_grep_tool(&ctx, None),
        create_image_tool(),
        create_ls_tool(&ctx, None),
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
    let defs = es.get("definitions").or_else(|| es.get("$defs"));
    assert!(has_desc(&bs["properties"]["command"]));
    assert!(has_desc(&read.schema().parameters.0["properties"]["path"]));
    assert!(defs.is_some_and(|d| has_desc(&d["ReplaceEditJson"]["properties"]["oldText"])));
}
