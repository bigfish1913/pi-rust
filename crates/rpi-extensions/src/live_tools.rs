//! Runtime-mutable extension tool table.
//!
//! Static registrations are frozen into a [`RegistrySnapshot`] when a
//! plugin's `rpi_plugin_register` returns. Plugins that discover tools later
//! (for example MCP `tools/list`) register them here through
//! [`PluginApi::register_tool_live`](rpi_plugin_sdk::PluginApi::register_tool_live)
//! and remove them by token. The table is shared by every registration cloned
//! from one [`ActionBridge`](crate::ActionBridge) and invalidated together with
//! the snapshot's `active` flag.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rpi_ai::types::Tool;
use rpi_plugin_sdk::{
    REGISTER_TOOL_LIVE_CAPACITY, REGISTER_TOOL_LIVE_DUPLICATE_NAME,
    REGISTER_TOOL_LIVE_INVALID_SCHEMA, REGISTER_TOOL_LIVE_UNAVAILABLE,
    REGISTER_TOOL_LIVE_UNKNOWN_TOKEN,
};

use crate::registry::{ExtensionTool, RegistrySnapshot};
use crate::tool::PluginToolHandle;

/// Maximum number of live-registered tools shared by one session.
pub const MAX_LIVE_TOOLS: usize = 128;

/// Maximum UTF-8 bytes of one live tool schema (name + description +
/// parameters JSON). Keeps a plugin from making provider requests unboundedly
/// large.
pub const MAX_LIVE_TOOL_SCHEMA_BYTES: usize = 64 * 1024;

/// Maximum combined schema bytes of all live tools in one session.
pub const MAX_LIVE_TOOLS_TOTAL_BYTES: usize = 512 * 1024;

/// Byte size of a live tool's schema fields.
fn schema_bytes(tool: &Tool) -> usize {
    let parameters =
        serde_json::to_string(tool.parameters.as_value()).map_or(usize::MAX, |json| json.len());
    tool.name
        .len()
        .saturating_add(tool.description.len())
        .saturating_add(parameters)
}

/// One live-registered tool and its owner registration.
#[derive(Clone)]
pub struct LiveToolEntry {
    pub token: i32,
    pub owner: u64,
    pub tool: ExtensionTool,
    bytes: usize,
}

struct LiveToolState {
    statics: HashSet<String>,
    entries: Vec<LiveToolEntry>,
    bytes: usize,
    next_token: i32,
}

/// Shared table for tools registered after `rpi_plugin_register`.
pub struct LiveToolTable {
    inner: Mutex<LiveToolState>,
    active: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>>,
    /// Set when the host session cannot accept live tool changes (sealed
    /// exact resources / restart-required).
    sealed: std::sync::atomic::AtomicBool,
    revision: AtomicU64,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for LiveToolTable {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveToolTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LiveToolState {
                statics: HashSet::new(),
                entries: Vec::new(),
                bytes: 0,
                next_token: 1,
            }),
            active: Mutex::new(None),
            sealed: std::sync::atomic::AtomicBool::new(false),
            revision: AtomicU64::new(0),
            on_change: Mutex::new(None),
        }
    }

    /// Bind the table to the session snapshot's static tool names and
    /// lifetime flag. Called once when an [`ExtensionSession`](crate::ExtensionSession)
    /// is assembled.
    pub(crate) fn install(&self, snapshot: &RegistrySnapshot) {
        let names = snapshot
            .tools()
            .iter()
            .map(|entry| entry.tool.name.clone())
            .collect();
        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            *active = Some(Arc::clone(snapshot.active_flag()));
        }
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.statics = names;
    }

    /// Register a callback fired after a successful add or remove. The
    /// callback runs after the table lock is released.
    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_change
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(callback);
    }

    /// Monotonic table revision, bumped on every successful change.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Refuse every later registration and removal: the host session cannot
    /// apply tool registry changes (sealed exact resources). Idempotent.
    pub fn seal(&self) {
        self.sealed.store(true, Ordering::SeqCst);
    }

    /// Whether [`Self::seal`] was called.
    pub fn is_sealed(&self) -> bool {
        self.sealed.load(Ordering::SeqCst)
    }

    fn is_active(&self) -> bool {
        if self.sealed.load(Ordering::SeqCst) {
            return false;
        }
        // Before `install` binds the session snapshot there is no active flag
        // yet; accept registrations from plugins that finish discovery during
        // startup instead of dropping them as UNAVAILABLE. Once installed, the
        // snapshot flag governs.
        match self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            Some(active) => active.load(Ordering::SeqCst),
            None => true,
        }
    }

    fn notify(&self) {
        let callback = self
            .on_change
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    /// Live entries in registration order.
    pub fn entries(&self) -> Vec<LiveToolEntry> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entries
            .clone()
    }

    /// Live tools in registration order.
    pub fn tools(&self) -> Vec<ExtensionTool> {
        self.entries().into_iter().map(|entry| entry.tool).collect()
    }

    /// Register `tool` for `owner`. Returns the positive token on success or a
    /// negative `REGISTER_TOOL_LIVE_*` code.
    pub fn register(&self, owner: u64, tool: Tool, handle: PluginToolHandle) -> i32 {
        if tool.name.trim().is_empty()
            || !tool.parameters.as_value().is_object()
            || tool.name.len() > 128
        {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        }
        let bytes = schema_bytes(&tool);
        if bytes > MAX_LIVE_TOOL_SCHEMA_BYTES {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        }
        if !self.is_active() {
            return REGISTER_TOOL_LIVE_UNAVAILABLE;
        }
        let token = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if inner.tool_names().any(|name| name == tool.name.as_str()) {
                return REGISTER_TOOL_LIVE_DUPLICATE_NAME;
            }
            if inner.entries.len() >= MAX_LIVE_TOOLS
                || inner.bytes.saturating_add(bytes) > MAX_LIVE_TOOLS_TOTAL_BYTES
            {
                return REGISTER_TOOL_LIVE_CAPACITY;
            }
            let token = inner.next_token;
            inner.next_token = inner.next_token.saturating_add(1);
            inner.bytes = inner.bytes.saturating_add(bytes);
            inner.entries.push(LiveToolEntry {
                token,
                owner,
                tool: ExtensionTool::new(tool, handle),
                bytes,
            });
            token
        };
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.notify();
        token
    }

    /// Remove the tool registered under `token` by `owner`. Returns `0` on
    /// success or a negative `REGISTER_TOOL_LIVE_*` code.
    pub fn unregister(&self, owner: u64, token: i32) -> i32 {
        if token <= 0 {
            return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
        }
        if !self.is_active() {
            return REGISTER_TOOL_LIVE_UNAVAILABLE;
        }
        let removed = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            match inner
                .entries
                .iter()
                .position(|entry| entry.token == token && entry.owner == owner)
            {
                Some(index) => {
                    let entry = inner.entries.remove(index);
                    inner.bytes = inner.bytes.saturating_sub(entry.bytes);
                    true
                }
                None => false,
            }
        };
        if !removed {
            return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
        }
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.notify();
        0
    }

    /// Combined static snapshot tools + live entries. Static tools win name
    /// collisions (the live table rejects duplicates on insert, so they can
    /// only overlap if a caller bypassed `register`).
    pub(crate) fn merged_tools(&self, snapshot: &RegistrySnapshot) -> Vec<ExtensionTool> {
        let entries = self.entries();
        let mut tools: Vec<ExtensionTool> = snapshot.tools().to_vec();
        for entry in entries {
            if tools
                .iter()
                .any(|tool| tool.tool.name == entry.tool.tool.name)
            {
                continue;
            }
            tools.push(entry.tool);
        }
        tools
    }
}

impl LiveToolState {
    fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.statics.iter().map(String::as_str).chain(
            self.entries
                .iter()
                .map(|entry| entry.tool.tool.name.as_str()),
        )
    }
}

/// Validate schema strings mirrored from [`PluginApi::register_tool_live`].
/// Kept public(crate) so the trampoline shares the exact same checks.
pub(crate) fn validate_live_tool(
    schema: *const rpi_plugin_sdk::StableToolSchema,
    free: rpi_plugin_sdk::FreeStringFn,
) -> Result<Tool, i32> {
    if schema.is_null() {
        return Err(REGISTER_TOOL_LIVE_INVALID_SCHEMA);
    }
    // SAFETY: the plugin guarantees `schema` is valid for this call; strings
    // are copied out immediately and freed through the plugin's free fn.
    let (name, description, parameters) = unsafe {
        let schema = &*schema;
        let name = rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.name, Some(free));
        let description =
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.description, Some(free));
        let parameters =
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.parameters, Some(free));
        (
            name.to_string_lossy(),
            description.to_string_lossy(),
            parameters.to_string_lossy(),
        )
    };
    let Ok(parameters_value) = serde_json::from_str::<serde_json::Value>(&parameters) else {
        return Err(REGISTER_TOOL_LIVE_INVALID_SCHEMA);
    };
    if name.trim().is_empty() || !parameters_value.is_object() {
        return Err(REGISTER_TOOL_LIVE_INVALID_SCHEMA);
    }
    Ok(Tool {
        name,
        description,
        parameters: rpi_ai::types::Schema::new(parameters_value),
        constrained_sampling: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rpi_plugin_sdk::callbacks;
    use rpi_plugin_sdk::{
        FreeStringFn, StbString, StbStringRef, StepHandle, StepResult, ToolPartialCb,
    };

    extern "C" fn execute(
        _: StbStringRef,
        params: StbString,
        free: Option<FreeStringFn>,
    ) -> StepHandle {
        let _ = unsafe { callbacks::OwnedString::from_raw(params, free) };
        std::ptr::null_mut()
    }
    extern "C" fn poll(
        _: StepHandle,
        _: Option<ToolPartialCb>,
        _: *mut std::ffi::c_void,
    ) -> StepResult {
        StepResult::err(StbString::from_string("not executed".into()))
    }
    extern "C" fn cleanup(_: StepHandle) {}

    fn handle() -> PluginToolHandle {
        PluginToolHandle {
            execute_fn: execute,
            poll_fn: poll,
            cancel_fn: cleanup,
            destroy_fn: cleanup,
            plugin_free_string: crate::host_free_string,
            set_waker_fn: None,
            runtime_handle: None,
        }
    }

    fn tool(name: &str) -> Tool {
        Tool {
            name: name.into(),
            description: "dynamic".into(),
            parameters: rpi_ai::types::Schema::new(serde_json::json!({"type":"object"})),
            constrained_sampling: None,
        }
    }

    fn snapshot_with(tool: Tool) -> RegistrySnapshot {
        let mut registry = crate::registry::ExtensionRegistry::new();
        registry.register_tool(tool, handle());
        registry.snapshot()
    }

    #[test]
    fn live_tools_add_remove_and_reject_duplicates() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let changes_for_cb = Arc::clone(&changes);
        table.set_on_change(Arc::new(move || {
            changes_for_cb.fetch_add(1, Ordering::SeqCst);
        }));

        assert_eq!(
            table.register(7, tool("static_tool"), handle()),
            REGISTER_TOOL_LIVE_DUPLICATE_NAME
        );
        let token = table.register(7, tool("dynamic_tool"), handle());
        assert!(token > 0);
        assert_eq!(table.revision(), 1);
        assert_eq!(changes.load(Ordering::SeqCst), 1);
        assert_eq!(table.entries().len(), 1);
        assert_eq!(table.tools()[0].tool.name, "dynamic_tool");
        assert_eq!(
            table.register(7, tool("dynamic_tool"), handle()),
            REGISTER_TOOL_LIVE_DUPLICATE_NAME
        );
        assert_eq!(table.unregister(7, token), 0);
        assert_eq!(table.revision(), 2);
        assert_eq!(changes.load(Ordering::SeqCst), 2);
        assert!(table.entries().is_empty());
        assert_eq!(table.unregister(7, token), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
    }

    #[test]
    fn unregister_requires_the_owning_registration() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        let token = table.register(7, tool("dynamic_tool"), handle());
        assert_eq!(table.unregister(8, token), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
        assert_eq!(table.unregister(7, token), 0);
    }

    #[test]
    fn live_tools_are_invalidated_with_the_snapshot() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        let token = table.register(7, tool("dynamic_tool"), handle());
        assert!(token > 0);
        snapshot.active_flag().store(false, Ordering::SeqCst);
        assert_eq!(
            table.register(7, tool("another"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        assert_eq!(table.unregister(7, token), REGISTER_TOOL_LIVE_UNAVAILABLE);
    }

    #[test]
    fn merged_tools_append_live_entries_after_static_tools() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        table.register(7, tool("dynamic_tool"), handle());
        let merged = table.merged_tools(&snapshot);
        let names: Vec<_> = merged
            .iter()
            .map(|entry| entry.tool.name.as_str())
            .collect();
        assert_eq!(names, ["static_tool", "dynamic_tool"]);
    }

    #[test]
    fn live_tools_enforce_capacity() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        for index in 0..MAX_LIVE_TOOLS {
            assert!(table.register(7, tool(&format!("tool_{index}")), handle()) > 0);
        }
        assert_eq!(
            table.register(7, tool("overflow"), handle()),
            REGISTER_TOOL_LIVE_CAPACITY
        );
    }

    #[test]
    fn sealed_table_rejects_register_and_unregister() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        let token = table.register(7, tool("dynamic_tool"), handle());
        assert!(token > 0);
        table.seal();
        assert!(table.is_sealed());
        assert_eq!(
            table.register(7, tool("another"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        assert_eq!(table.unregister(7, token), REGISTER_TOOL_LIVE_UNAVAILABLE);
    }

    #[test]
    fn oversized_schema_and_total_bytes_are_rejected() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot);
        let mut big = tool("big_tool");
        big.description = "x".repeat(MAX_LIVE_TOOL_SCHEMA_BYTES);
        assert_eq!(
            table.register(7, big, handle()),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        let mut accepted = 0;
        loop {
            let mut padded = tool(&format!("padded_{accepted}"));
            padded.description = "x".repeat(MAX_LIVE_TOOL_SCHEMA_BYTES / 2);
            let code = table.register(7, padded, handle());
            if code > 0 {
                accepted += 1;
                assert!(accepted < 64, "total byte cap did not stop registration");
                continue;
            }
            assert!(accepted > 0);
            assert_eq!(code, REGISTER_TOOL_LIVE_CAPACITY);
            break;
        }
    }
}
