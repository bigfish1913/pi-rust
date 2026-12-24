//! Declarative, data-only presentation of an extension's own tool. The client
//! always owns error state, approval UI, identity, expansion and raw output.
use crate::{AgentEvent, AgentTool};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::{Arc, Weak};

// A run can outlive a live registration. Do not look up a replacement by name
// or keep a plugin loaded through a retained update callback.
tokio::task_local! {
    pub(crate) static CURRENT: Option<Weak<dyn AgentTool>>;
}

pub(crate) fn binding(tool: &Arc<dyn AgentTool>) -> Option<Weak<dyn AgentTool>> {
    tool.renderer()?;
    Some(Arc::downgrade(tool))
}

/// Project only in the scope of the original tool event. Queue deliveries,
/// saved messages and externally recorded calls have no such binding.
pub fn current_projection(event: &AgentEvent) -> Option<Value> {
    let (name, call, source) = match event {
        AgentEvent::ToolExecutionStart {
            tool_name, args, ..
        } => (tool_name, true, args),
        AgentEvent::ToolExecutionUpdate {
            tool_name,
            partial_result,
            ..
        } => (tool_name, false, &partial_result.details),
        AgentEvent::ToolExecutionEnd {
            tool_name, result, ..
        } => (tool_name, false, &result.details),
        _ => return None,
    };
    let tool = CURRENT
        .try_with(|binding| binding.as_ref()?.upgrade())
        .ok()??;
    if tool.schema().name != *name || !tool.is_current() {
        return None;
    }
    tool.renderer()?.project(call, source)
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum RenderShell {
    #[default]
    Default,
    #[serde(rename = "self")]
    Custom,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ToolSection {
    label: String,
    #[serde(default)]
    fields: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    blocks: Vec<Block>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RendererSpec {
    #[serde(default)]
    render_shell: RenderShell,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_call: Option<ToolSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_result: Option<ToolSection>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Block {
    Text { field: String },
    Badge { field: String },
    Progress { field: String },
    List { field: String },
    Table { field: String, columns: Vec<String> },
}
fn field_name(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 48
        && !key.starts_with("__")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::String(s) => Some(s.chars().take(160).filter(|c| !control(*c)).collect()),
        _ => None,
    }
}
impl Block {
    fn valid(&self) -> bool {
        match self {
            Self::Table { field, columns } => {
                field_name(field)
                    && !columns.is_empty()
                    && columns.len() <= 6
                    && columns
                        .iter()
                        .enumerate()
                        .all(|(i, c)| field_name(c) && !columns[..i].contains(c))
            }
            Self::Text { field }
            | Self::Badge { field }
            | Self::Progress { field }
            | Self::List { field } => field_name(field),
        }
    }
    fn project(&self, source: &Value) -> Option<Value> {
        match self {
            Self::Text { field } => {
                Some(json!({"type":"text","value":scalar(source.get(field)?)?}))
            }
            Self::Badge { field } => {
                Some(json!({"type":"badge","value":scalar(source.get(field)?)?}))
            }
            Self::Progress { field } => Some(
                json!({"type":"progress","value":source.get(field)?.as_u64().filter(|v|*v<=100)?}),
            ),
            Self::List { field } => {
                let items = source
                    .get(field)?
                    .as_array()?
                    .iter()
                    .take(12)
                    .map(scalar)
                    .collect::<Option<Vec<_>>>()?;
                (!items.is_empty()).then(|| json!({"type":"list","items":items}))
            }
            Self::Table { field, columns } => {
                let rows = source
                    .get(field)?
                    .as_array()?
                    .iter()
                    .take(12)
                    .map(|row| {
                        columns
                            .iter()
                            .map(|k| scalar(row.get(k)?))
                            .collect::<Option<Vec<_>>>()
                    })
                    .collect::<Option<Vec<_>>>()?;
                (!rows.is_empty()).then(|| json!({"type":"table","columns":columns,"rows":rows}))
            }
        }
    }
}
fn control(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}
/// A validated, bounded declaration. Only `parse` can construct one.
#[derive(Debug, Clone)]
pub struct ToolRenderer(RendererSpec);

impl ToolRenderer {
    pub fn parse(value: &Value) -> Option<Self> {
        let spec = RendererSpec::deserialize(value).ok()?;
        if spec
            .render_call
            .as_ref()
            .is_some_and(|call| !call.blocks.is_empty())
        {
            return None;
        }
        if spec.render_call.is_none() && spec.render_result.is_none() {
            return None;
        }
        for section in [&spec.render_call, &spec.render_result]
            .into_iter()
            .flatten()
        {
            if section.label.trim().is_empty()
                || section.label.len() > 96
                || section.label.chars().any(control)
                || section.fields.len() > 4
                || section.blocks.len() > 6
                || section.blocks.iter().any(|b| !b.valid())
            {
                return None;
            }
            for (i, key) in section.fields.iter().enumerate() {
                if !field_name(key) || section.fields[..i].contains(key) {
                    return None;
                }
            }
        }
        Some(Self(spec))
    }
    /// Only named scalar fields and declared table columns are projected.
    pub fn project(&self, call: bool, source: &Value) -> Option<Value> {
        let section = if call {
            self.0.render_call.as_ref()
        } else {
            self.0.render_result.as_ref()
        }?;
        let fields: Vec<_> = section
            .fields
            .iter()
            .filter_map(|key| {
                let value = scalar(source.get(key)?)?;
                Some(json!({"name":key,"value":value}))
            })
            .collect();
        let mut result = json!({"version":1,"shell":self.0.render_shell,"slot":if call{"call"}else{"result"},"label":section.label,"fields":fields});
        let mut blocks = Vec::new();
        // Include the JSON array brackets and separators in the wire budget.
        let mut remaining = 16 * 1024 - 2;
        for block in &section.blocks {
            if let Some(projected) = block.project(source) {
                let size =
                    serde_json::to_vec(&projected).ok()?.len() + usize::from(!blocks.is_empty());
                if size <= remaining {
                    remaining -= size;
                    blocks.push(projected);
                }
            }
        }
        if !blocks.is_empty() {
            result["blocks"] = Value::Array(blocks);
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_executable_or_unbounded_fields_and_only_projects_selected_scalars() {
        for bad in [
            json!({}),
            json!({"renderCall":{"label":"x","blocks":[{"type":"text","field":"x"}]}}),
            json!({"renderCall":{"label":"x".repeat(97)}}),
            json!({"renderResult":{"label":"x","fields":["a","b","c","d","e"]}}),
            json!({"renderShell":"html","renderCall":{"label":"x"}}),
            json!({"renderCall":{"label":"\u{1b}[31m"}}),
            json!({"renderResult":{"label":"x","fields":["__rpi"]}}),
            json!({"renderCall":{"label":"x","fields":["a","a"]}}),
            json!({"renderCall":{"label":"x","fields":["a.b"]}}),
            json!({"renderCall":{"label":"x","command":"hidden"}}),
        ] {
            assert!(ToolRenderer::parse(&bad).is_none(), "{bad}");
        }
        let spec=ToolRenderer::parse(&json!({"renderShell":"self","renderCall":{"label":"Example","fields":["path","enabled","other"]}})).unwrap();
        let frame = spec
            .project(
                true,
                &json!({"path":"a\u{1b}\nb","enabled":false,"other":{"secret":1},"private":123}),
            )
            .unwrap();
        assert_eq!(
            frame["fields"],
            json!([{"name":"path","value":"ab"},{"name":"enabled","value":"false"}])
        );
        assert!(spec.project(false, &Value::Null).is_none());
    }
}

#[cfg(test)]
mod block_tests {
    use super::*;
    #[test]
    fn result_blocks_enforce_type_field_and_size_limits() {
        let parse = |blocks: Value| {
            ToolRenderer::parse(&json!({"renderResult":{"label":"report","blocks":blocks}}))
        };
        let list = json!({"type":"list","field":"items"});
        for blocks in [
            json!([{"type":"button","command":"echo"}]),
            json!([{"type":"badge","field":"__rpi"}]),
            json!([{"type":"table","field":"rows","columns":["a","a"]}]),
            json!(vec![list.clone(); 7]),
        ] {
            assert!(parse(blocks).is_none());
        }
        let table = json!({"type":"table","field":"rows","columns":["file","lines"]});
        let spec = parse(json!([table,list,{"type":"progress","field":"percent"}])).unwrap();
        let source = json!({"rows":vec![json!({"file":"work.rs","lines":22,"other":"private"});20],"items":["a",true],"percent":101});
        let result = spec.project(false, &source).unwrap();
        assert_eq!(result["blocks"].as_array().unwrap().len(), 2);
        assert_eq!(result["blocks"][0]["rows"].as_array().unwrap().len(), 12);
        assert!(!result.to_string().contains("private"));
        let huge = json!({"items":vec!["字".repeat(200);12]});
        let repeated = parse(json!(vec![list; 6]))
            .unwrap()
            .project(false, &huge)
            .unwrap();
        assert!(repeated["blocks"].as_array().unwrap().len() < 6);
        assert!(repeated["blocks"].to_string().len() <= 16 * 1024);
    }
}
