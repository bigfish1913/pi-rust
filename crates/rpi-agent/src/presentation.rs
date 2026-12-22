//! Declarative, data-only presentation of an extension's own tool. The client
//! always owns error state, approval UI, identity, expansion and raw output.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum RenderShell {
    #[default]
    Default,
    #[serde(rename = "self")]
    Custom,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSection {
    label: String,
    #[serde(default)]
    fields: Vec<String>,
}
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct ToolRenderer {
    #[serde(default)]
    render_shell: RenderShell,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_call: Option<ToolSection>,
    #[serde(skip_serializing_if = "Option::is_none")]
    render_result: Option<ToolSection>,
}
fn control(ch: char) -> bool {
    ch.is_control() || matches!(ch,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
}
impl ToolRenderer {
    pub fn parse(value: &Value) -> Option<Self> {
        let spec: Self = serde_json::from_value(value.clone()).ok()?;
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
            {
                return None;
            }
            for (i, key) in section.fields.iter().enumerate() {
                if key.is_empty()
                    || key.len() > 48
                    || key.starts_with("__")
                    || !key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                    || section.fields[..i].contains(key)
                {
                    return None;
                }
            }
        }
        Some(spec)
    }
    /// Render scalar fields only. Do not traverse paths, templates or arbitrary objects.
    pub fn project(&self, call: bool, source: &Value) -> Option<Value> {
        let section = if call {
            self.render_call.as_ref()
        } else {
            self.render_result.as_ref()
        }?;
        let fields: Vec<_> = section
            .fields
            .iter()
            .filter_map(|key| {
                let value = match source.get(key)? {
                    Value::Bool(b) => b.to_string(),
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.chars().take(160).filter(|c| !control(*c)).collect(),
                    _ => return None,
                };
                Some(json!({"name":key,"value":value}))
            })
            .collect();
        Some(
            json!({"version":1,"shell":self.render_shell,"slot":if call{"call"}else{"result"},"label":section.label,"fields":fields}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_executable_or_unbounded_fields_and_only_projects_selected_scalars() {
        for bad in [
            json!({}),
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
