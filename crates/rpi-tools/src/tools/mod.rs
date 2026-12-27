//! Native `AgentTool` implementations and their shared helpers.

pub mod bash;
pub mod edit;
pub mod edit_diff;
pub mod external;
pub mod powershell;
pub mod read;
pub mod tool_context;
pub mod write;

pub use bash::{create_bash_tool, BashExecution, BashPrepare, BashToolOptions};
pub use edit::create_edit_tool;
pub use external::{
    create_external_tool, validate_external_tool_definitions, ExternalToolBackend,
    ExternalToolDefinition,
};
pub use powershell::create_powershell_tool;
pub use read::{create_read_tool, ProcessedImage, ReadImageProcessor, ReadToolOptions};
pub use tool_context::ExecutionToolContext;
pub use write::create_write_tool;

/// Keep the four coding tools' schemas small on every model turn. Generate from
/// the execution types so required fields, nullable options and bounds stay in
/// sync. Only these built-ins use this projection, never caller-provided schemas.
fn coding_parameters<T: schemars::JsonSchema>() -> serde_json::Value {
    let mut settings = schemars::gen::SchemaSettings::draft07();
    settings.meta_schema = None;
    settings.inline_subschemas = true;
    let mut root = settings.into_generator().into_root_schema_for::<T>();
    root.schema.metadata = None;
    if let Some(object) = &mut root.schema.object {
        for property in object.properties.values_mut() {
            if let schemars::schema::Schema::Object(field) = property {
                // Rust numeric formats and null defaults are annotations only.
                field.format = None;
                if let Some(meta) = &mut field.metadata {
                    if meta
                        .default
                        .as_ref()
                        .is_some_and(serde_json::Value::is_null)
                    {
                        meta.default = None;
                    }
                }
            }
        }
    }
    serde_json::to_value(root).expect("built-in coding schema is serializable")
}
