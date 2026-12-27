use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    remove: Vec<i32>,
    tools: Vec<Definition>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Definition {
    name: String,
    description: String,
    parameters: serde_json::Value,
    #[serde(default, deserialize_with = "read_field")]
    execution_mode: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "read_field")]
    output_schema: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "read_field")]
    renderer: Option<serde_json::Value>,
    #[serde(default)]
    namespace: Option<rpi_agent::agent_tool::ToolNamespace>,
    #[serde(default, deserialize_with = "read_field")]
    reaches_tools: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "read_field")]
    annotations: Option<serde_json::Value>,
    #[serde(default, deserialize_with = "read_field")]
    constrained_sampling: Option<serde_json::Value>,
    #[serde(default = "enabled")]
    default_active: bool,
    #[serde(default)]
    exposure: rpi_agent::agent_tool::LiveToolExposure,
    #[serde(default)]
    prompt_snippet: Option<String>,
    #[serde(default)]
    prompt_guidelines: Vec<String>,
}
fn read_field<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

fn enabled() -> bool {
    true
}

pub(super) fn metadata_size(m: &LiveToolMetadata) -> usize {
    m.prompt_snippet.as_ref().map_or(0, String::len)
        + m.prompt_guidelines.iter().map(String::len).sum::<usize>()
}

impl LiveToolTable {
    #[cfg(test)]
    pub(crate) fn replace_batch(&self, owner: u64, input: &[u8], handle: PluginToolHandle) -> i32 {
        self.replace_batch_from(owner, None, input, handle)
    }
    pub(crate) fn replace_batch_from(
        &self,
        owner: u64,
        source: Option<&str>,
        input: &[u8],
        handle: PluginToolHandle,
    ) -> i32 {
        let Ok(batch) = serde_json::from_slice::<Batch>(input) else {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        };
        if batch.remove.len() > MAX_LIVE_TOOLS || batch.tools.len() > MAX_LIVE_TOOLS {
            return REGISTER_TOOL_LIVE_CAPACITY;
        }
        let remove: HashSet<_> = batch.remove.iter().copied().collect();
        if remove.len() != batch.remove.len() {
            return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
        }
        let mut incoming = Vec::with_capacity(batch.tools.len());
        let mut bytes = 0;
        for mut def in batch.tools {
            if def.name.trim().is_empty()
                || def.name.len() > 128
                || !def.parameters.is_object()
                || def.prompt_guidelines.len() > 64
            {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            }
            let prompt = crate::ToolPromptMetadata {
                prompt_snippet: def.prompt_snippet,
                prompt_guidelines: def.prompt_guidelines,
            }
            .normalized();
            let metadata = LiveToolMetadata {
                default_active: def.default_active,
                exposure: def.exposure,
                prompt_snippet: prompt.prompt_snippet.clone(),
                prompt_guidelines: prompt.prompt_guidelines.clone(),
            };
            let parameters = def
                .parameters
                .as_object_mut()
                .expect("validated parameters object");
            // Batch exposure belongs to the definition. Reject conflicting sources.
            if parameters.contains_key("x-rpi-exposure")
                || parameters.contains_key(rpi_plugin_sdk::TOOL_DEFAULT_ACTIVE_KEY)
            {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            }
            for (key, value) in [
                (rpi_plugin_sdk::TOOL_RENDERER_KEY, def.renderer),
                (rpi_plugin_sdk::TOOL_EXECUTION_MODE_KEY, def.execution_mode),
                (rpi_plugin_sdk::TOOL_OUTPUT_SCHEMA_KEY, def.output_schema),
                (
                    "x-rpi-namespace",
                    def.namespace.map(|namespace| {
                        serde_json::to_value(namespace).expect("namespace serializes")
                    }),
                ),
                (rpi_plugin_sdk::TOOL_REACHES_TOOLS_KEY, def.reaches_tools),
                (rpi_plugin_sdk::TOOL_ANNOTATIONS_KEY, def.annotations),
                (rpi_plugin_sdk::TOOL_SAMPLING_KEY, def.constrained_sampling),
            ] {
                if let Some(value) = value {
                    if parameters.insert(key.into(), value).is_some() {
                        return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
                    }
                }
            }
            let tool = Tool {
                name: def.name,
                description: def.description,
                parameters: rpi_ai::types::Schema::new(def.parameters),
                constrained_sampling: None,
            };
            let size = schema_bytes(&tool) + metadata_size(&metadata);
            if size > MAX_LIVE_TOOL_SCHEMA_BYTES {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            }
            bytes += size;
            let Ok(mut tool) = ExtensionTool::try_new(tool, handle) else {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            };
            tool.contract.default_active = Some(metadata.default_active);
            tool.contract.exposure = metadata.exposure;
            tool.prompt = prompt;
            incoming.push(LiveToolEntry {
                token: 0,
                source: source.map(str::to_owned),
                owner,
                tool,
                metadata,
                bytes: size,
            });
        }
        let first = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !state.is_active() || !state.owners.contains(&owner) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            if remove.is_empty() && incoming.is_empty() {
                return 0;
            }
            let mut found = 0;
            let mut names = state.statics.clone();
            names.extend(state.controller.iter().cloned());
            for entry in &state.entries {
                if remove.contains(&entry.token) && entry.owner == owner {
                    found += 1;
                } else {
                    names.insert(entry.tool.tool.name.clone());
                    bytes += entry.bytes;
                }
            }
            if found != remove.len() {
                return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
            }
            if incoming
                .iter()
                .any(|e| !names.insert(e.tool.tool.name.clone()))
            {
                return REGISTER_TOOL_LIVE_DUPLICATE_NAME;
            }
            if state.entries.len() - found + incoming.len() > MAX_LIVE_TOOLS
                || bytes > MAX_LIVE_TOOLS_TOTAL_BYTES
            {
                return REGISTER_TOOL_LIVE_CAPACITY;
            }
            if !state.permitted(owner, incoming.iter().map(|e| e.tool.tool.name.as_str())) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            let Some(first) = allocate_range(&LAST_TOKEN, incoming.len() as i32) else {
                return REGISTER_TOOL_LIVE_CAPACITY;
            };
            for (i, e) in incoming.iter_mut().enumerate() {
                e.token = first + i as i32;
            }
            state.entries.retain(|e| !remove.contains(&e.token));
            state.entries.extend(incoming);
            state.bytes = bytes;
            self.revision.fetch_add(1, Ordering::AcqRel);
            first
        };
        self.notify();
        first
    }
}
