//! Read-only system-prompt provenance for remote clients.
//!
//! The host records paths as it builds the system prompt at startup or reload.
//! This returns the resulting list in composition order, including base prompt,
//! append, and instruction files.
//!
//! Paths only. The prompt text and file bodies never leave the host here.
use rpi_harness::agent_harness::AgentHarness;
use serde_json::{json, Value};

/// Maximum serialized provenance reply size.
pub(crate) const MAX_RESPONSE_BYTES: usize = 16 * 1024;

pub(crate) async fn context_files(harness: &AgentHarness) -> Result<Value, String> {
    let resources = harness
        .get_resources()
        .await
        .map_err(|error| error.to_string())?;
    let files: Vec<Value> = resources
        .context_files
        .iter()
        .enumerate()
        .map(|(order, path)| json!({"path": path, "order": order}))
        .collect();
    let reply = json!({"version": 1, "files": files});
    if serde_json::to_vec(&reply)
        .map_err(|error| error.to_string())?
        .len()
        > MAX_RESPONSE_BYTES
    {
        return Err("context file provenance exceeds 16 KiB".into());
    }
    Ok(reply)
}
