//! Read-only system-prompt provenance for remote clients.
//!
//! The host already records every file it composed into the system prompt in
//! [`AgentHarnessResources::context_files`]: base prompt source, append
//! sources, then project instruction files, in load order. That list is the
//! only authoritative answer to "which instruction files are in effect for
//! this session", so this read returns it verbatim. It deliberately carries no
//! role classification: the host does not retain one, and inferring it from a
//! file name would mislabel an explicit `--append-system-prompt <file>`.
//!
//! Paths only. The prompt text and file bodies never leave the host here.
use rpi_harness::agent_harness::AgentHarness;
use serde_json::{json, Value};

/// Cap on the serialized reply. The list is bounded by the host's own startup
/// read (a handful of files); a larger payload means a future schema.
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
