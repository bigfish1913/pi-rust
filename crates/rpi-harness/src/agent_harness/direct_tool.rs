//! Single live tool calls made by an authenticated session controller.
use super::*;
use rpi_agent::{agent_tool::LiveToolExposure, AgentError, AgentToolResult, ToolResultPartial};
use rpi_ai::types::{Tool, ToolCall};

impl AgentHarness {
    /// Only directly callable entries are eligible. Keep original adapter identity
    /// until admission, including when two registrations have identical schemas.
    pub fn session_tools(&self, names: &[String]) -> HarnessResult<Vec<Arc<dyn AgentTool>>> {
        let snapshot = self.tool_registry_snapshot()?;
        Ok(snapshot
            .tools
            .into_iter()
            .map(|t| t.tool)
            .filter(|t| {
                let name = &t.schema().name;
                names.contains(name)
                    && snapshot.effective.contains(name)
                    && t.is_current()
                    && t.tool_source() != "search"
                    && !t.is_codemode_entry()
                    && t.exposure() == LiveToolExposure::Direct
            })
            .collect())
    }

    fn direct_current(&self, expected: &Arc<dyn AgentTool>, binding: &str) -> bool {
        self.session.binding_id() == binding
            && self
                .session_tools(std::slice::from_ref(&expected.schema().name))
                .is_ok_and(|items| items.len() == 1 && Arc::ptr_eq(&items[0], expected))
    }

    /// No messages, model requests, or additional tool grants. A cancellation
    /// keeps the admission slot until the tool and its background work drain.
    pub async fn call_session_tool(
        &self,
        call: ToolCall,
        expected: Arc<dyn AgentTool>,
        session: String,
        cancel: CancellationToken,
    ) -> HarnessResult<(AgentToolResult, bool)> {
        let binding = self.session.binding_id();
        if self.session_id() != session {
            return Err(HarnessError::agent("tool session changed"));
        }
        self.call_bound_session_tool(call, expected, binding, cancel)
            .await
    }

    /// Invoke only in the exact live binding observed by the controller.
    /// A session can switch away and back while a task awaits admission.
    pub async fn call_bound_session_tool(
        &self,
        call: ToolCall,
        expected: Arc<dyn AgentTool>,
        binding: String,
        cancel: CancellationToken,
    ) -> HarnessResult<(AgentToolResult, bool)> {
        let gate = self.message_writes.lock().await;
        if self.session.binding_id() != binding {
            return Err(HarnessError::agent("tool session changed"));
        }
        if self.pending_resume().is_some() || cancel.is_cancelled() || call.recorded.is_some() {
            return Err(HarnessError::agent("tool call is not admissible"));
        }
        let (run_id, signal, _) = self.acquire_slot_locked(OperationKind::Run, true)?;
        let _lease = ActiveRunLease {
            harness: self,
            run_id,
        };
        self.validate_native_durable_current_locked(&gate).await?;
        let snap = self.snapshot_config()?;
        if call.name != expected.schema().name || !self.direct_current(&expected, &binding) {
            return Err(HarnessError::agent("tool is unavailable or changed"));
        }
        let tool = crate::image_tool::wrap(Arc::new(DirectBinding {
            inner: expected,
            harness: self.clone(),
            binding,
        }));
        drop(gate);
        let config = AgentLoopConfig {
            model: std::sync::Arc::new(snap.model.clone()),
            convert_to_llm: Self::build_convert_to_llm(None),
            convert_to_llm_incremental: None,
            transform_context: None,
            get_api_key: None,
            should_stop_after_turn: None,
            prepare_next_turn: None,
            after_tool_results: None,
            get_steering_messages: None,
            get_follow_up_messages: None,
            pending_message_count: None,
            before_tool_call: snap.before_tool_call,
            after_tool_call: snap.after_tool_call,
            provider_hooks: snap.provider_hooks,
            tool_execution: snap.tool_execution.to_agent_mode(),
            thinking_level: snap.thinking_level,
            api_key: None,
            timeout: None,
            stream_idle_timeout: None,
            max_retries: None,
            max_retry_delay: None,
            cache_retention: Default::default(),
            session_id: Some(self.session_id()),
            signal: signal.clone(),
        };
        let scope = Arc::new(rpi_agent::tool_execution_scope::ToolExecutionScope::default());
        let work =
            scope.run_foreground(rpi_agent::agent_loop::run_direct_tool(tool, call, &config));
        tokio::pin!(work);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {signal.cancel(); work.await}
            result = &mut work => result,
        };
        scope.wait_idle().await;
        result.map_err(|e| HarnessError::agent(e.to_string()))
    }
}

// Approval may suspend while another request disables or retires this binding.
struct DirectBinding {
    inner: Arc<dyn AgentTool>,
    harness: AgentHarness,
    binding: String,
}
#[async_trait::async_trait]
impl AgentTool for DirectBinding {
    fn schema(&self) -> &Tool {
        self.inner.schema()
    }
    fn output_schema(&self) -> Option<&rpi_ai::schema::ToolOutputSchema> {
        self.inner.output_schema()
    }
    fn annotations(&self) -> Option<&rpi_agent::agent_tool::ToolAnnotations> {
        self.inner.annotations()
    }
    fn namespace(&self) -> Option<&rpi_agent::agent_tool::ToolNamespace> {
        self.inner.namespace()
    }
    fn reaches_tools(&self) -> Option<&rpi_agent::agent_tool::ToolReachability> {
        self.inner.reaches_tools()
    }
    fn preparation_owner(&self) -> Option<u64> {
        self.inner.preparation_owner()
    }
    fn renderer(&self) -> Option<&rpi_agent::presentation::ToolRenderer> {
        self.inner.renderer()
    }
    fn prompt_snippet(&self) -> Option<&str> {
        self.inner.prompt_snippet()
    }
    fn prompt_guidelines(&self) -> &[String] {
        self.inner.prompt_guidelines()
    }
    fn execution_mode(&self) -> rpi_agent::ToolExecutionMode {
        self.inner.execution_mode()
    }
    fn exposure(&self) -> rpi_agent::agent_tool::LiveToolExposure {
        self.inner.exposure()
    }
    fn model_only(&self) -> bool {
        self.inner.model_only()
    }
    fn hidden(&self) -> bool {
        self.inner.hidden()
    }
    fn label(&self) -> &str {
        self.inner.label()
    }
    fn prepare_arguments(&self, args: serde_json::Value) -> Result<serde_json::Value, AgentError> {
        self.inner.prepare_arguments(args)
    }
    async fn execute(
        &self,
        id: &str,
        args: serde_json::Value,
        signal: CancellationToken,
        update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, AgentError> {
        if !self.harness.direct_current(&self.inner, &self.binding) {
            return Err(AgentError::tool("tool access changed during approval"));
        }
        self.inner.execute(id, args, signal, update).await
    }
}
