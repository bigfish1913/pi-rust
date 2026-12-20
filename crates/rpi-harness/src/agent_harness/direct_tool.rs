//! Single live tool calls made by an authenticated session controller.
use super::*;
use rpi_agent::AgentToolResult;
use rpi_ai::types::{Tool, ToolCall};

impl AgentHarness {
    /// No names from inactive or shadowed registrations are exported.
    pub fn session_tools(&self, names: &[String]) -> HarnessResult<Vec<Tool>> {
        let snap = self.snapshot_config()?;
        let tools = Self::active_tools(&snap.tools, &snap.active_tool_names);
        Ok(tools
            .iter()
            .filter(|t| names.contains(&t.schema().name))
            .map(|t| t.schema().clone())
            .collect())
    }

    /// No messages, model requests, or additional tool grants. A cancellation
    /// keeps the admission slot until the tool and its background work drain.
    pub async fn call_session_tool(
        &self,
        call: ToolCall,
        expected: &Tool,
        cancel: CancellationToken,
    ) -> HarnessResult<(AgentToolResult, bool)> {
        let gate = self.message_writes.lock().await;
        if self.pending_resume().is_some() || cancel.is_cancelled() || call.recorded.is_some() {
            return Err(HarnessError::agent("tool call is not admissible"));
        }
        let (run_id, signal, _) = self.acquire_slot_locked(OperationKind::Run, false)?;
        let _lease = ActiveRunLease {
            harness: self,
            run_id,
        };
        self.validate_native_durable_current_locked(&gate).await?;
        let snap = self.snapshot_config()?;
        let tools = Self::active_tools(&snap.tools, &snap.active_tool_names);
        let mut matching = tools.into_iter().filter(|t| t.schema().name == call.name);
        let tool = matching
            .next()
            .filter(|t| t.schema() == expected && matching.next().is_none())
            .ok_or_else(|| HarnessError::agent("tool is unavailable or changed"))?;
        drop(gate);
        let config = AgentLoopConfig {
            model: snap.model,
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
            provider_hooks: None,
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
