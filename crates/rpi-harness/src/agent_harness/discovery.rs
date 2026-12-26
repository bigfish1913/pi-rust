//! Run-scoped discovery. Only an executed, successful host search can add tools.
//! The selected adapters already carry the standard persistence and image wrappers.
use super::*;
use rpi_agent::agent_tool::LiveToolExposure;
use rpi_agent::{AgentError, AgentToolResult, ToolResultPartial};
use rpi_ai::types::{Schema, Tool};
use serde_json::{json, Value};

pub const SEARCH_NAME: &str = "tool_search";

pub fn search_tool() -> HarnessTool {
    HarnessTool::new(Arc::new(Search::new(Vec::new())))
}

pub(super) fn deferred(t: &HarnessTool) -> bool {
    t.tool.exposure() == LiveToolExposure::Deferred
}

pub(super) fn defaults(tools: &[HarnessTool]) -> Vec<String> {
    tools
        .iter()
        .filter(|t| !t.tool.hidden() && t.tool.selected_by_default())
        .map(|t| t.tool.schema().name.clone())
        .collect()
}

pub(super) fn append_prompt<'a>(base: &mut String, tools: impl Iterator<Item = &'a HarnessTool>) {
    let mut lines = Vec::new();
    let mut seen: std::collections::HashSet<_> =
        base.lines().map(|line| line.trim().to_owned()).collect();
    for t in tools {
        let Some(meta) = t.tool.live_metadata() else {
            continue;
        };
        if t.tool.hidden() || t.tool.codemode_only() || !t.tool.is_current() {
            continue;
        }
        let snippet = meta
            .prompt_snippet
            .as_ref()
            .map(|s| format!("- {:<5} — {s}", t.tool.schema().name));
        for line in snippet.into_iter().chain(
            meta.prompt_guidelines
                .iter()
                .map(|rule| format!("- {rule}")),
        ) {
            if seen.insert(line.clone()) {
                lines.push(line);
            }
        }
    }
    if !lines.is_empty() {
        if !base.is_empty() {
            base.push_str("\n\n");
        }
        base.push_str(&lines.join("\n"));
    }
}

impl AgentHarness {
    pub(crate) fn codemode_admits(&self, child: &dyn AgentTool) -> bool {
        let Ok(snapshot) = self.tool_registry_snapshot() else {
            return false;
        };
        child.is_current()
            && snapshot.effective.contains(&child.schema().name)
            && snapshot.active_codemode().is_some_and(|entry| {
                entry
                    .reaches_tools()
                    .is_none_or(|scope| scope.permits(&child.schema().name))
            })
            && snapshot.tools.iter().any(|t| {
                t.tool.codemode_only()
                    && t.tool.schema().name == child.schema().name
                    && t.tool.live_registration_owner() == child.live_registration_owner()
            })
    }
}

impl ToolRegistrySnapshot {
    fn active_codemode(&self) -> Option<&dyn AgentTool> {
        self.tools.iter().map(|t| t.tool.as_ref()).find(|tool| {
            tool.is_codemode_entry()
                && tool.is_current()
                && self.effective.contains(&tool.schema().name)
        })
    }

    /// Show inactive entries without offering hidden or retired registrations.
    pub fn selectable_names(&self) -> Vec<&str> {
        self.loadout
            .registered
            .iter()
            .filter(|tool| !tool.hidden())
            .map(|tool| tool.schema().name.as_str())
            .collect()
    }

    /// Names only. This projection carries no grants or registration handles.
    pub fn loadout_names(&self) -> Value {
        let names = |tools: &[Arc<dyn AgentTool>]| {
            tools
                .iter()
                .map(|tool| tool.schema().name.clone())
                .collect::<Vec<_>>()
        };
        json!({"registered": names(&self.loadout.registered), "callable": names(&self.loadout.callable), "declared": names(&self.loadout.declared)})
    }

    /// Optional metadata for trusted controllers. Keep schemas out of routine picker responses.
    pub fn catalog(&self, live_only: bool, schemas: bool) -> Value {
        let code_entry = self.active_codemode();
        let search_enabled = self.tools.iter().any(|t| {
            t.tool.tool_source() == "search" && self.effective.contains(&t.tool.schema().name)
        });
        Value::Array(
            self.tools
                .iter()
                .filter(|t| !live_only || t.tool.live_metadata().is_some())
                .map(|t| {
                    let schema = t.tool.schema();
                    let meta = t.tool.live_metadata();
                    let active = self.effective.contains(&schema.name);
                    let mut item = json!({
                        "name": schema.name,
                        "description": schema.description,
                        "source": t.tool.tool_source(),
                        "executionMode": match t.tool.execution_mode() {
                            rpi_agent::ToolExecutionMode::Sequential => "sequential",
                            rpi_agent::ToolExecutionMode::Parallel => "parallel",
                        },
                        "active": active,
                        "defaultActive": !t.tool.hidden() && t.tool.default_active(),
                        "exposure": t.tool.exposure(),
                        "codeModeCallable": active && t.tool.codemode_only() && t.tool.is_current()
                            && code_entry.is_some_and(|entry| entry.reaches_tools().is_none_or(|scope| scope.permits(&schema.name))),
                        "searchable": active && deferred(t) && search_enabled,
                    });
                    if meta.is_some() {
                        item["ownerId"] = json!(t.tool.live_registration_owner());
                    }
                    if meta.is_some() || t.tool.prompt_snippet().is_some() {
                        item["promptSnippet"] = json!(t.tool.prompt_snippet());
                    }
                    if meta.is_some() || !t.tool.prompt_guidelines().is_empty() {
                        item["promptGuidelines"] = json!(t.tool.prompt_guidelines());
                    }
                    if let Some(hints) = t.tool.annotations() {
                        item["annotations"] = json!(hints);
                    }
                    if let Some(namespace) = t.tool.namespace() {
                        item["namespace"] = namespace.listing();
                    }
                    if let Some(reach) = t.tool.reaches_tools() {
                        item["reachesTools"] = reach.to_json();
                    }
                    if schemas {
                        item["parameters"] = schema.parameters.as_value().clone();
                        if let Some(output) = t.tool.output_schema() {
                            item["outputSchema"] = output.definition().clone();
                        }
                    }
                    item
                })
                .collect(),
        )
    }
}

struct Search {
    schema: Tool,
    candidates: Vec<HarnessTool>,
    pending: Mutex<BTreeMap<String, Vec<String>>>,
}
impl Search {
    fn new(candidates: Vec<HarnessTool>) -> Self {
        let parameters = json!({
            "type": "object", "required": ["query"], "additionalProperties": false,
            "properties": {
                "query": {"type":"string", "minLength":1, "maxLength":200},
                "namespace":{"type":"string","minLength":1,"maxLength":96},
                "limit": {"type":"integer", "minimum":1, "maximum":8}
            }
        });
        Self {
            schema: Tool {
                name: SEARCH_NAME.into(),
                description: "Find deferred tools by name or description. Matching tools become callable on the next model request in this run. Search before calling them.".into(),
                parameters: Schema::new(parameters),
                constrained_sampling: None,
            },
            candidates,
            pending: Mutex::default(),
        }
    }
}
#[async_trait::async_trait]
impl AgentTool for Search {
    fn schema(&self) -> &Tool {
        &self.schema
    }
    fn label(&self) -> &str {
        "Tool search"
    }
    fn exposure(&self) -> LiveToolExposure {
        LiveToolExposure::ModelOnly
    }
    fn tool_source(&self) -> &'static str {
        "search"
    }
    async fn execute(
        &self,
        id: &str,
        params: Value,
        signal: CancellationToken,
        _: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if signal.is_cancelled() {
            return Err(AgentError::Abort);
        }
        if rpi_agent::tool_program::nested_parent().is_some() {
            return Err(AgentError::tool("tool_search requires a top-level call"));
        }
        let query = params["query"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 200)
            .ok_or_else(|| AgentError::tool("expected a nonblank search query"))?
            .to_lowercase();
        let namespace = params["namespace"].as_str();
        let limit = params["limit"].as_u64().unwrap_or(5).clamp(1, 8) as usize;
        let mut matches = self
            .candidates
            .iter()
            .filter(|t| t.tool.is_current())
            .filter_map(|t| {
                let s = t.tool.schema();
                let group = t.tool.namespace();
                if namespace.is_some_and(|wanted| !group.is_some_and(|ns| ns.matches(wanted))) {
                    return None;
                }
                let name = s.name.to_lowercase();
                let rank = if name == query {
                    0
                } else if name.contains(&query) {
                    1
                } else {
                    let mut text = format!("{name} {}", s.description.to_lowercase());
                    if let Some(ns) = group.filter(|_| namespace.is_none()) {
                        text.push_str(
                            &format!(
                                " {} {} {}",
                                ns.name,
                                ns.aliases.join(" "),
                                ns.description.as_deref().unwrap_or("")
                            )
                            .to_lowercase(),
                        );
                    }
                    if let Some(properties) = s.parameters.as_value()["properties"].as_object() {
                        for key in properties.keys() {
                            text.push(' ');
                            text.push_str(&key.to_lowercase());
                        }
                    }
                    if !query.split_whitespace().all(|word| text.contains(word)) {
                        return None;
                    }
                    2
                };
                Some((rank, s))
            })
            .collect::<Vec<_>>();
        matches.sort_by_key(|(rank, s)| (*rank, &s.name));
        matches.truncate(limit);
        let names: Vec<_> = matches.iter().map(|(_, s)| s.name.clone()).collect();
        let items: Vec<_> = matches
            .iter()
            .map(|(_, s)| {
                let description = s.description.chars().take(240).collect::<String>();
                json!({"name":s.name, "description":description})
            })
            .collect();
        let mut result = AgentToolResult::text(json!({"matches":items}).to_string());
        result.added_tool_names = names.clone();
        self.pending.lock().unwrap().insert(id.to_owned(), names);
        Ok(result)
    }
}

/// Split the allowed run snapshot before any provider request or tool dispatch.
/// Excluded tools never become candidates. A missing/disabled search entry fails closed.
pub(super) fn prepare(
    tools: &mut Vec<Arc<dyn AgentTool>>,
    registry: &[HarnessTool],
    active: &[String],
    prompt: bool,
) -> Option<Discovery> {
    let candidates: Vec<_> = registry
        .iter()
        .filter(|t| deferred(t) && active.contains(&t.tool.schema().name))
        .cloned()
        .collect();
    let search_enabled = registry
        .iter()
        .any(|t| t.tool.tool_source() == "search" && active.contains(&t.tool.schema().name));
    if candidates.is_empty() {
        if search_enabled {
            tools.retain(|t| t.schema().name != SEARCH_NAME);
        }
        return None;
    }
    if !search_enabled {
        tools.retain(|t| {
            !candidates
                .iter()
                .any(|c| c.tool.schema().name == t.schema().name)
        });
        return None;
    }
    let search = Arc::new(Search::new(candidates));
    let slot = tools
        .iter_mut()
        .find(|t| t.schema().name == SEARCH_NAME)
        .expect("active search binding");
    *slot = search.clone();
    Some(Discovery {
        search,
        prompt,
        unlocked: Default::default(),
    })
}

#[derive(Clone)]
pub(super) struct Discovery {
    unlocked: Arc<Mutex<BTreeMap<String, Arc<dyn AgentTool>>>>,
    search: Arc<Search>,
    prompt: bool,
}
impl Discovery {
    // Only successful searches in this run contribute to a retry. Keep the
    // original guarded adapter, never re-resolve an old grant by name.
    pub(super) fn restore(&self, ctx: &mut AgentContext) {
        let unlocked = self.unlocked.lock().unwrap();
        let mut hints = Vec::new();
        for candidate in &self.search.candidates {
            let name = &candidate.tool.schema().name;
            if let Some(tool) = unlocked.get(name) {
                if candidate.tool.is_current()
                    && !ctx.tools.iter().any(|t| &t.schema().name == name)
                {
                    ctx.tools.push(tool.clone());
                    hints.push(candidate);
                }
            }
        }
        if self.prompt && !hints.is_empty() {
            append_prompt(&mut ctx.system_prompt, hints.into_iter());
        }
    }

    pub(super) fn bind(
        self,
        tools: &mut Vec<Arc<dyn AgentTool>>,
        prior: AfterToolResults,
    ) -> AfterToolResults {
        let mut hidden = BTreeMap::new();
        tools.retain(|tool| {
            let name = &tool.schema().name;
            if self
                .search
                .candidates
                .iter()
                .any(|c| &c.tool.schema().name == name)
            {
                hidden.insert(name.clone(), tool.clone());
                false
            } else {
                true
            }
        });
        Arc::new(move |ctx| {
            let mut pending = std::mem::take(&mut *self.search.pending.lock().unwrap());
            let mut names = std::collections::BTreeSet::new();
            for result in ctx
                .tool_results
                .iter()
                .filter(|r| !r.is_error && r.tool_name == SEARCH_NAME)
            {
                if let Some(found) = pending.remove(&result.tool_call_id) {
                    names.extend(found);
                }
            }
            if names.is_empty() {
                return prior(ctx);
            }
            let mut add = Vec::new();
            let mut metadata = Vec::new();
            for t in &self.search.candidates {
                let name = &t.tool.schema().name;
                if names.contains(name)
                    && t.tool.is_current()
                    && !ctx.context.tools.iter().any(|t| &t.schema().name == name)
                {
                    if let Some(tool) = hidden.get(name) {
                        self.unlocked
                            .lock()
                            .unwrap()
                            .insert(name.clone(), tool.clone());
                        add.push(tool.clone());
                        metadata.push(t);
                    }
                }
            }
            if add.is_empty() {
                return prior(ctx);
            }
            let mut next = ctx.context.clone();
            next.tools.extend(add);
            if self.prompt {
                append_prompt(&mut next.system_prompt, metadata.into_iter());
            }
            let update = prior(ShouldStopAfterTurnContext {
                context: &next,
                ..ctx
            });
            Box::pin(async move {
                let mut result = update.await.unwrap_or_default();
                result.context.get_or_insert(next);
                Some(result)
            })
        })
    }
}
