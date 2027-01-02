//! Run-local persistence barrier at the actual tool execution boundary.
//! UI ToolExecutionStart precedes preparation/authorization and cannot provide
//! either durable execution intent or the effective arguments used by recovery.
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rpi_agent::{AgentError, AgentTool, AgentToolResult, ToolExecutionMode, ToolResultPartial};
use rpi_ai::types::Tool;
use tokio_util::sync::CancellationToken;

use crate::{agent_harness::AgentHarness, settle::SettleState};

/// Keep the root registration pinned when a program imports a live child.
pub(crate) struct LateBinding {
    session: String,
    root_name: String,
    root_owner: Option<u64>,
    root_token: Option<i32>,
    code: bool,
}

pub(crate) struct ToolExecutionBarrier {
    /// Late publications must still belong to the original session at execution.
    pub(crate) late_binding: Option<Arc<LateBinding>>,
    pub(crate) tool: Arc<dyn AgentTool>,
    pub(crate) harness: AgentHarness,
    pub(crate) settle: Arc<SettleState>,
    pub(crate) write_error: Arc<Mutex<Option<String>>>,
    pub(crate) signal: CancellationToken,
}

#[async_trait]
impl AgentTool for ToolExecutionBarrier {
    fn schema(&self) -> &Tool {
        self.tool.schema()
    }
    fn output_schema(&self) -> Option<&rpi_ai::schema::ToolOutputSchema> {
        self.tool.output_schema()
    }
    fn annotations(&self) -> Option<&rpi_agent::agent_tool::ToolAnnotations> {
        self.tool.annotations()
    }
    fn namespace(&self) -> Option<&rpi_agent::agent_tool::ToolNamespace> {
        self.tool.namespace()
    }
    fn reaches_tools(&self) -> Option<&rpi_agent::agent_tool::ToolReachability> {
        self.tool.reaches_tools()
    }
    fn preparation_owner(&self) -> Option<u64> {
        self.tool.preparation_owner()
    }
    fn renderer(&self) -> Option<&rpi_agent::presentation::ToolRenderer> {
        self.tool.renderer()
    }
    fn prompt_snippet(&self) -> Option<&str> {
        self.tool.prompt_snippet()
    }
    fn prompt_guidelines(&self) -> &[String] {
        self.tool.prompt_guidelines()
    }
    fn exposure(&self) -> rpi_agent::agent_tool::LiveToolExposure {
        self.tool.exposure()
    }
    fn model_only(&self) -> bool {
        self.tool.model_only()
    }
    fn hidden(&self) -> bool {
        self.tool.hidden()
    }
    fn is_codemode_entry(&self) -> bool {
        self.tool.is_codemode_entry()
    }
    fn default_active(&self) -> bool {
        self.tool.default_active()
    }
    fn selected_by_default(&self) -> bool {
        self.tool.selected_by_default()
    }
    fn live_metadata(&self) -> Option<&rpi_agent::agent_tool::LiveToolMetadata> {
        self.tool.live_metadata()
    }
    fn is_current(&self) -> bool {
        self.tool.is_current()
            && self.late_binding.as_ref().is_none_or(|binding| {
                self.harness.session().binding_id() == binding.session
                    && self.harness.tool_registry_snapshot().is_ok_and(|snapshot| {
                        snapshot.follows_registry
                            && snapshot.effective.contains(&self.tool.schema().name)
                            && snapshot.tools.iter().any(|t| {
                                t.tool.schema().name == binding.root_name
                                    && t.tool.is_current()
                                    && t.tool.is_codemode_entry() == binding.code
                                    && t.tool.preparation_owner() == binding.root_owner
                                    && t.tool.live_registration_token() == binding.root_token
                                    && snapshot.effective.contains(&t.tool.schema().name)
                                    && t.tool
                                        .reaches_tools()
                                        .is_none_or(|scope| scope.permits(&self.tool.schema().name))
                            })
                            && snapshot.tools.iter().any(|t| {
                                t.tool.live_registration_token()
                                    == self.tool.live_registration_token()
                                    && t.tool.live_registration_owner()
                                        == self.tool.live_registration_owner()
                                    && t.tool.schema().name == self.tool.schema().name
                            })
                    })
            })
    }
    fn live_registration_token(&self) -> Option<i32> {
        self.tool.live_registration_token()
    }
    fn live_registration_owner(&self) -> Option<u64> {
        self.tool.live_registration_owner()
    }
    fn label(&self) -> &str {
        self.tool.label()
    }
    fn execution_mode(&self) -> ToolExecutionMode {
        self.tool.execution_mode()
    }
    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        self.tool.prepare_arguments(args)
    }
    async fn execute(
        &self,
        tool_call_id: &str,
        params: serde_json::Value,
        signal: CancellationToken,
        on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if signal.is_cancelled() || self.signal.is_cancelled() {
            return Err(AgentError::Abort);
        }
        let parent = rpi_agent::tool_program::nested_parent();
        let code = self.tool.is_codemode_entry();
        let mut discovery = None;
        if parent.is_none()
            && (code || self.tool.reaches_tools().is_some())
            && !rpi_agent::tool_execution_scope::is_child_execution()
            && self
                .harness
                .tool_registry_snapshot()
                .is_ok_and(|s| s.follows_registry)
        {
            if let Some(program) = rpi_agent::tool_program::current() {
                let harness = self.harness.clone();
                let settle = self.settle.clone();
                let write_error = self.write_error.clone();
                let run_signal = self.signal.clone();
                let binding = Arc::new(LateBinding {
                    session: harness.session().binding_id(),
                    root_name: self.tool.schema().name.clone(),
                    root_owner: self.tool.preparation_owner(),
                    root_token: self.tool.live_registration_token(),
                    code,
                });
                if !code {
                    discovery = binding
                        .root_owner
                        .map(|owner| (program.clone(), owner, binding.session.clone()));
                }
                program.bind_live_catalog(Arc::new(move || {
                    let snapshot = harness.tool_registry_snapshot().ok()?;
                    if !snapshot.follows_registry
                        || run_signal.is_cancelled()
                        || harness.session().binding_id() != binding.session
                    {
                        return None;
                    }
                    Some(
                        snapshot
                            .tools
                            .into_iter()
                            .filter(|t| {
                                t.tool.live_registration_token().is_some()
                                    && t.tool.default_active()
                                    && snapshot.effective.contains(&t.tool.schema().name)
                            })
                            .map(|t| {
                                Arc::new(ToolExecutionBarrier {
                                    late_binding: Some(binding.clone()),
                                    tool: crate::image_tool::wrap(t.tool),
                                    harness: harness.clone(),
                                    settle: settle.clone(),
                                    write_error: write_error.clone(),
                                    signal: run_signal.clone(),
                                }) as Arc<dyn AgentTool>
                            })
                            .collect(),
                    )
                }));
            }
        }
        if parent.is_some()
            && serde_json::to_vec(&params).map_or(true, |bytes| bytes.len() > 1024 * 1024)
        {
            return Err(AgentError::tool("nested prepared arguments exceed 1 MiB"));
        }
        let checkpoint = if let Some(parent) = &parent {
            self.settle
                .start_nested_tool(
                    &self.harness,
                    parent,
                    tool_call_id,
                    &self.tool.schema().name,
                    &params,
                )
                .await
        } else {
            self.settle
                .start_tool(
                    &self.harness,
                    tool_call_id,
                    &self.tool.schema().name,
                    &params,
                )
                .await
        };
        if let Err(error) = checkpoint {
            let message = error.to_string();
            self.write_error
                .lock()
                .unwrap()
                .get_or_insert(message.clone());
            // Cancel the RUN, not only this call's child token. The existing
            // batch machinery still joins already executing parallel peers.
            self.signal.cancel();
            tracing::warn!(%error, tool_call_id, "refusing execution without a durable tool checkpoint");
            return Err(AgentError::tool(message));
        }
        // The native observation receives effective arguments only after the
        // existing Never-replay checkpoint has ACKed, still before effects. It
        // is not a substitute for that checkpoint or an execution authority.
        if parent.is_some() {
            if let Some(observation) = rpi_agent::tool_program_observation::current_observation() {
                if let Err(message) = observation.prepared(&params).await {
                    self.write_error
                        .lock()
                        .unwrap()
                        .get_or_insert(message.clone());
                    self.signal.cancel();
                    return Err(AgentError::tool(message));
                }
            }
        }
        // Cancellation may arrive during either storage await. Acknowledged
        // intent/prepared arguments are not proof execute was entered.
        if signal.is_cancelled() || self.signal.is_cancelled() {
            return Err(AgentError::Abort);
        }
        if let Some((program, owner, session)) = discovery {
            if session != self.harness.session().binding_id() || !self.tool.is_current() {
                return Err(AgentError::tool("discovery root retired"));
            }
            let event = serde_json::json!({"owner": owner, "toolName": self.tool.schema().name, "input": params});
            if let Some(hints) = self
                .harness
                .check_operation("reaches_tools", event, signal.clone())
                .await
                .map_err(|e| AgentError::tool(e.to_string()))?
            {
                program
                    .await_hints(&hints)
                    .await
                    .map_err(AgentError::tool)?;
                if session != self.harness.session().binding_id()
                    || self.tool.preparation_owner() != Some(owner)
                    || !self.tool.is_current()
                {
                    return Err(AgentError::tool("discovery root retired"));
                }
            }
            if signal.is_cancelled() || self.signal.is_cancelled() {
                return Err(AgentError::Abort);
            }
        }
        // A user can disable either binding while an approval or checkpoint is pending.
        // Recheck both right before the native effect without widening the run snapshot.
        let result = if (self.late_binding.is_some() && !self.is_current())
            || (self.tool.codemode_only() && !self.harness.codemode_admits(self.tool.as_ref()))
        {
            Err(AgentError::tool("nested tool access was withdrawn"))
        } else {
            self.tool
                .execute(tool_call_id, params, signal, on_update)
                .await
        };
        if let Some(parent) = parent {
            if let Err(error) = self.harness.append_custom_entry("rpi.tool_program.finished.v1", Some(serde_json::json!({"rootToolCallId":parent.root_id,"parentToolCallId":parent.parent_id,"requestId":tool_call_id,"isError":result.is_err()}))).await {
                self.signal.cancel();
                self.write_error.lock().unwrap().get_or_insert(error.to_string());
                // Preserve the actual effect result (including terminate/usage)
                // while the run reports the persistence failure separately.
            }
        }
        result
    }
}
