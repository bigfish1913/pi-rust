//! Default tool definitions shared by CLI sessions and native Host bindings.

use std::sync::Arc;

use rpi_agent::AgentTool;
use rpi_harness::types::{HarnessTool, ToolReplay};
use rpi_tools::{
    create_bash_tool, create_edit_tool, create_read_tool, create_write_tool, BashToolOptions,
    ExecutionToolContext, ReadToolOptions,
};

pub(crate) struct BuiltinTool {
    pub(crate) name: &'static str,
    pub(crate) prompt_snippet: &'static str,
    replay: ToolReplay,
    factory: fn(&ExecutionToolContext, &BashToolOptions) -> Arc<dyn AgentTool>,
}

impl BuiltinTool {
    pub(crate) fn create(
        &self,
        context: &ExecutionToolContext,
        bash_options: &BashToolOptions,
    ) -> HarnessTool {
        HarnessTool::new((self.factory)(context, bash_options)).with_replay(self.replay)
    }
}

// Keep the default registration order. Opt in to replay only for tools that
// can safely run again after a crash leaves their previous outcome unknown.
pub(crate) const DEFAULT_TOOLS: &[BuiltinTool] = &[
    BuiltinTool {
        name: "read",
        prompt_snippet: "Read file contents",
        replay: ToolReplay::Safe,
        factory: |context, _| {
            create_read_tool(
                context,
                Some(ReadToolOptions {
                    image_processor: Some(Arc::new(rpi_tools::image_processing::InlineImageProcessor)),
                    ..Default::default()
                }),
            )
        },
    },
    BuiltinTool {
        name: "bash",
        prompt_snippet: "Execute Bash commands (Bash/POSIX syntax, also on Windows)",
        replay: ToolReplay::Never,
        factory: |context, options| create_bash_tool(context, Some(options.clone())),
    },
    BuiltinTool {
        name: "edit",
        prompt_snippet: "Find/replace edits to existing files",
        replay: ToolReplay::Never,
        factory: |context, _| create_edit_tool(context),
    },
    BuiltinTool {
        name: "write",
        prompt_snippet: "Create or overwrite files",
        replay: ToolReplay::Never,
        factory: |context, _| create_write_tool(context),
    },
    BuiltinTool {
        name: "docs",
        prompt_snippet: "Look up rpi commands, extensions, Pi package compatibility and .rpi configuration instead of guessing",
        replay: ToolReplay::Safe,
        factory: |_, _| crate::docs_tool::create_docs_tool(),
    },
];

/// The coding tools registered by the CLI by default.
pub const BUILTIN_TOOL_NAMES: &[&str] = &{
    let mut names = [""; DEFAULT_TOOLS.len()];
    let mut index = 0;
    while index < names.len() {
        names[index] = DEFAULT_TOOLS[index].name;
        index += 1;
    }
    names
};

pub(crate) fn get(name: &str) -> Option<&'static BuiltinTool> {
    DEFAULT_TOOLS.iter().find(|tool| tool.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_names_match_the_constructed_tool_schemas_in_order() {
        let env = Arc::new(rpi_tools::OsExecutionEnv::with_cwd(".".into()));
        let context = ExecutionToolContext::new(env.clone(), Some(env));
        let options = BashToolOptions::default();
        let schema_names: Vec<_> = DEFAULT_TOOLS
            .iter()
            .map(|tool| tool.create(&context, &options).tool.schema().name.clone())
            .collect();

        assert_eq!(
            BUILTIN_TOOL_NAMES,
            &["read", "bash", "edit", "write", "docs"]
        );
        assert_eq!(schema_names, BUILTIN_TOOL_NAMES);
    }
}
