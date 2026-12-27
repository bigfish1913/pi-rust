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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rpi_agent::agent_tool::LiveToolMetadata;
use rpi_ai::types::Tool;
mod batch;
mod pending;
mod review;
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
    pub source: Option<String>,
    pub tool: ExtensionTool,
    pub metadata: LiveToolMetadata,
    bytes: usize,
}

struct LiveToolState {
    pending: pending::Registry,
    review: Option<review::Review>,
    active: Option<Arc<AtomicBool>>,
    sealed: bool,
    owners: HashSet<u64>,
    statics: HashSet<String>,
    controller: HashSet<String>,
    entries: Vec<LiveToolEntry>,
    bytes: usize,
}

// A shared native callback can serve several sessions, including sessionless
// agents and overlapping generations during reload. Never recycle its key.
static LAST_TOKEN: AtomicI32 = AtomicI32::new(0);

fn allocate_token(last: &AtomicI32) -> Option<i32> {
    allocate_range(last, 1)
}

fn allocate_range(last: &AtomicI32, count: i32) -> Option<i32> {
    if count == 0 {
        return Some(0);
    }
    #[allow(deprecated)] // Keep the workspace Rust 1.88 MSRV.
    last.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
        n.checked_add(count)
    })
    .ok()
    .map(|n| n + 1)
}

/// Shared table for tools registered after `rpi_plugin_register`.
pub struct LiveToolTable {
    inner: Mutex<LiveToolState>,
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
                pending: Default::default(),
                review: None,
                active: None,
                sealed: false,
                owners: HashSet::new(),
                statics: HashSet::new(),
                controller: HashSet::new(),
                entries: Vec::new(),
                bytes: 0,
            }),
            revision: AtomicU64::new(0),
            on_change: Mutex::new(None),
        }
    }

    /// Publish names, lifetime and the owners retained by this session together.
    /// A bridge cannot carry callback pointers into a second session.
    pub(crate) fn install(
        &self,
        snapshot: &RegistrySnapshot,
        owners: impl IntoIterator<Item = u64>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if inner.active.is_some() || inner.sealed {
            inner.sealed = true;
            return;
        }
        inner.statics = snapshot
            .tools()
            .iter()
            .map(|entry| entry.tool.name.clone())
            .collect();
        let owners = owners.into_iter().collect();
        inner.pending.install(&owners);
        inner.owners = owners;
        inner.active = Some(Arc::clone(snapshot.active_flag()));
    }

    // Serialized with plugin publication, including registrations that have
    // not reached the asynchronous Harness refresh yet. Never call back into
    // the Harness under this lock.
    pub(crate) fn set_controller_names(&self, names: &[String]) -> Result<(), String> {
        let mut state = self
            .inner
            .lock()
            .map_err(|_| "live tool table unavailable")?;
        if let Some(entry) = state
            .entries
            .iter()
            .find(|entry| names.contains(&entry.tool.tool.name))
        {
            return Err(format!(
                "reserved external tool name: {}",
                entry.tool.tool.name
            ));
        }
        state.controller = names.iter().cloned().collect();
        Ok(())
    }

    /// Retire callbacks synchronously before the loader starts plugin shutdown.
    pub(crate) fn retire_owner(&self, owner: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        inner.pending.retire(owner);
        if inner.owners.remove(&owner) {
            let previous = inner.entries.len();
            inner.entries.retain(|entry| entry.owner != owner);
            if inner.entries.len() != previous {
                inner.bytes = inner.entries.iter().map(|entry| entry.bytes).sum();
                self.revision.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    /// Register a callback fired after a successful add or remove. The
    /// callback runs after the table lock is released.
    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_change
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(callback);
    }

    /// Monotonic table revision, bumped on each registration and removal.
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Hide live entries and reject further changes for exact-resource sessions.
    pub fn seal(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .sealed = true;
    }

    /// Whether this table has been sealed.
    pub fn is_sealed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .sealed
    }

    pub(crate) fn is_active(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_active()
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

    /// Check admission against the original token, even if the name has been reused.
    pub(crate) fn admits(&self, token: i32) -> bool {
        self.registration_identity(token).is_some()
    }

    pub(crate) fn registration_identity(&self, token: i32) -> Option<(u64, Option<String>)> {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if !inner.is_active() {
            return None;
        }
        inner
            .entries
            .iter()
            .find(|entry| entry.token == token)
            .map(|entry| (entry.owner, entry.source.clone()))
    }

    pub(crate) fn identity(&self, token: i32) -> Option<(u64, LiveToolMetadata, Option<String>)> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.is_active() {
            return None;
        }
        inner
            .entries
            .iter()
            .find(|e| e.token == token)
            .map(|e| (e.owner, e.metadata.clone(), e.source.clone()))
    }

    /// Live entries in registration order.
    pub fn entries(&self) -> Vec<LiveToolEntry> {
        let inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if !inner.is_active() {
            return Vec::new();
        }
        inner.entries.clone()
    }

    /// Live tools in registration order.
    pub fn tools(&self) -> Vec<ExtensionTool> {
        self.entries().into_iter().map(|entry| entry.tool).collect()
    }

    /// Register `tool` for `owner`. Returns the positive token on success or a
    /// negative `REGISTER_TOOL_LIVE_*` code.
    #[cfg(test)]
    pub(crate) fn register(&self, owner: u64, tool: Tool, handle: PluginToolHandle) -> i32 {
        self.register_with_source(owner, None, tool, handle)
    }

    pub(crate) fn register_with_source(
        &self,
        owner: u64,
        source: Option<&str>,
        tool: Tool,
        handle: PluginToolHandle,
    ) -> i32 {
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
        let Ok(definition) = ExtensionTool::try_new(tool, handle) else {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        };
        let tool = &definition.tool;
        let token = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if !inner.is_active() || !inner.owners.contains(&owner) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            if inner.tool_names().any(|name| name == tool.name.as_str()) {
                return REGISTER_TOOL_LIVE_DUPLICATE_NAME;
            }
            if !inner.permitted(owner, std::iter::once(tool.name.as_str())) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            if inner.entries.len() >= MAX_LIVE_TOOLS
                || inner.bytes.saturating_add(bytes) > MAX_LIVE_TOOLS_TOTAL_BYTES
            {
                return REGISTER_TOOL_LIVE_CAPACITY;
            }
            let Some(token) = allocate_token(&LAST_TOKEN) else {
                return REGISTER_TOOL_LIVE_CAPACITY;
            };
            inner.bytes = inner.bytes.saturating_add(bytes);
            inner.entries.push(LiveToolEntry {
                token,
                owner,
                source: source.map(str::to_owned),
                metadata: LiveToolMetadata {
                    exposure: definition.exposure(),
                    default_active: definition.contract.default_active.unwrap_or(true),
                    ..Default::default()
                },
                tool: definition,
                bytes,
            });
            self.revision.fetch_add(1, Ordering::AcqRel);
            token
        };
        self.notify();
        token
    }

    /// A successful replacement has one publication and a fresh admission fence.
    pub(crate) fn update(&self, owner: u64, token: i32, mut tool: Tool) -> i32 {
        let bytes = schema_bytes(&tool);
        if bytes > MAX_LIVE_TOOL_SCHEMA_BYTES || !tool.parameters.as_value().is_object() {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        }
        let Ok(mut contract) = crate::registry::ToolContract::parse(&tool) else {
            return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
        };
        let next = {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if !inner.is_active() || !inner.owners.contains(&owner) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            let Some(index) = inner
                .entries
                .iter()
                .position(|e| e.token == token && e.owner == owner)
            else {
                return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
            };
            let old = &inner.entries[index];
            if old.tool.tool.name != tool.name {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            }
            // Preserve omitted restrictions across schema-only updates. Keep
            // the stored schema and byte budgets consistent with the contract.
            let bytes = if let (None, Some(reach)) =
                (&contract.reaches_tools, &old.tool.contract.reaches_tools)
            {
                tool.parameters.0[rpi_plugin_sdk::TOOL_REACHES_TOOLS_KEY] = reach.to_json();
                contract.reaches_tools = Some(reach.clone());
                schema_bytes(&tool)
            } else {
                bytes
            };
            let bytes = bytes + batch::metadata_size(&old.metadata);
            if bytes > MAX_LIVE_TOOL_SCHEMA_BYTES {
                return REGISTER_TOOL_LIVE_INVALID_SCHEMA;
            }
            let total = inner.bytes - old.bytes + bytes;
            if total > MAX_LIVE_TOOLS_TOTAL_BYTES {
                return REGISTER_TOOL_LIVE_CAPACITY;
            }
            let Some(next) = allocate_token(&LAST_TOKEN) else {
                return REGISTER_TOOL_LIVE_CAPACITY;
            };
            let entry = &mut inner.entries[index];
            // A schema-only update must not turn a restricted live tool into a direct tool.
            if tool.parameters.as_value().get("x-rpi-exposure").is_none() {
                contract.exposure = entry.metadata.exposure;
            }
            entry.metadata.exposure = contract.exposure;
            // Keep the registration and its published metadata in sync on schema-only updates.
            let active = contract
                .default_active
                .unwrap_or(entry.metadata.default_active);
            contract.default_active = Some(active);
            entry.metadata.default_active = active;
            // A schema-only replacement must not relax sequential scheduling.
            contract.execution_mode = contract
                .execution_mode
                .or(entry.tool.contract.execution_mode);
            entry.tool.tool = tool;
            entry.tool.contract = contract;
            entry.bytes = bytes;
            entry.token = next;
            inner.bytes = total;
            self.revision.fetch_add(1, Ordering::AcqRel);
            next
        };
        self.notify();
        next
    }

    /// Remove the tool registered under `token` by `owner`. Returns `0` on
    /// success or a negative `REGISTER_TOOL_LIVE_*` code.
    pub(crate) fn unregister(&self, owner: u64, token: i32) -> i32 {
        if token <= 0 {
            return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
        }
        {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if !inner.is_active() || !inner.owners.contains(&owner) {
                return REGISTER_TOOL_LIVE_UNAVAILABLE;
            }
            let Some(index) = inner
                .entries
                .iter()
                .position(|entry| entry.token == token && entry.owner == owner)
            else {
                return REGISTER_TOOL_LIVE_UNKNOWN_TOKEN;
            };
            let entry = inner.entries.remove(index);
            inner.bytes -= entry.bytes;
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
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
    fn is_active(&self) -> bool {
        !self.sealed
            && self
                .active
                .as_ref()
                .is_some_and(|active| active.load(Ordering::SeqCst))
    }

    fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.statics
            .iter()
            .chain(&self.controller)
            .map(String::as_str)
            .chain(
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
        let bytes = schema
            .name
            .len
            .saturating_add(schema.description.len)
            .saturating_add(schema.parameters.len);
        let name_len = schema.name.len;
        let name = rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.name, Some(free));
        let description =
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.description, Some(free));
        let parameters =
            rpi_plugin_sdk::callbacks::OwnedString::from_raw(schema.parameters, Some(free));
        // Adopt all three buffers before rejecting, but never copy or parse
        // oversized input (including whitespace that JSON would discard).
        if name_len > 128 || bytes > MAX_LIVE_TOOL_SCHEMA_BYTES {
            return Err(REGISTER_TOOL_LIVE_INVALID_SCHEMA);
        }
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
pub(crate) mod tests {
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
        PluginToolHandle::native(crate::tool::ToolFunctions {
            execute_fn: execute,
            poll_fn: poll,
            cancel_fn: cleanup,
            destroy_fn: cleanup,
            plugin_free_string: crate::host_free_string,
            set_waker_fn: None,
            runtime_handle: None,
        })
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

    pub(crate) fn register_via_ffi(bridge: &Arc<crate::ActionBridge>) -> i32 {
        let schema = rpi_plugin_sdk::StableToolSchema {
            name: StbString::from_string("dynamic".into()),
            description: StbString::from_string("description".into()),
            parameters: StbString::from_string("{}".into()),
        };
        crate::trampoline_register_tool_live(
            &schema,
            execute,
            poll,
            cleanup,
            cleanup,
            crate::host_free_string,
            bridge.user_data(),
        )
    }

    #[test]
    fn raw_schema_is_bounded_before_json_normalization_and_freed_once() {
        use std::sync::atomic::AtomicUsize;
        static FREES: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn count_free(value: StbString) {
            FREES.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the strings below are owned SDK allocations.
            unsafe { crate::host_free_string(value) };
        }
        for (params, expected) in [
            (
                format!("{}{{}}", " ".repeat(MAX_LIVE_TOOL_SCHEMA_BYTES)),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA,
            ),
            ("{".into(), REGISTER_TOOL_LIVE_INVALID_SCHEMA),
            ("{}".into(), rpi_plugin_sdk::REGISTER_TOOL_LIVE_UNSUPPORTED),
        ] {
            let schema = rpi_plugin_sdk::StableToolSchema {
                name: StbString::from_string("dynamic".into()),
                description: StbString::from_string("description".into()),
                parameters: StbString::from_string(params),
            };
            let result = crate::trampoline_register_tool_live(
                &schema,
                execute,
                poll,
                cleanup,
                cleanup,
                count_free,
                std::ptr::null_mut(),
            );
            assert_eq!(result, expected);
            assert_eq!(FREES.swap(0, Ordering::SeqCst), 3);
        }
    }

    #[test]
    fn rebinding_cannot_publish_callbacks_under_another_snapshot() {
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("first")), [7]);
        assert!(table.register(7, tool("dynamic"), handle()) > 0);
        let replacement = snapshot_with(tool("second"));
        table.install(&replacement, [8]);
        assert!(table.is_sealed());
        assert_eq!(table.merged_tools(&replacement).len(), 1);
        assert_eq!(
            table.register(8, tool("new"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
    }

    #[test]
    fn exhausted_token_counter_never_wraps() {
        let last = AtomicI32::new(i32::MAX - 1);
        assert_eq!(allocate_token(&last), Some(i32::MAX));
        assert_eq!(allocate_token(&last), None);
        assert_eq!(allocate_token(&last), None);
    }

    #[test]
    fn shared_callback_tokens_distinguish_sessions_and_reload_generations() {
        let first = LiveToolTable::new();
        let second = LiveToolTable::new();
        first.install(&snapshot_with(tool("static")), [7]);
        second.install(&snapshot_with(tool("static")), [8]);
        let a = first.register(7, tool("shared"), handle());
        let b = second.register(8, tool("shared"), handle());
        assert!(a > 0 && b > 0 && a != b);
        assert_eq!(second.unregister(8, a), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
        first.seal();
        assert!(!first.admits(a));
        assert!(second.admits(b));
    }

    #[tokio::test]
    async fn early_seal_and_invalidation_block_live_callbacks() {
        let snapshot = snapshot_with(tool("static"));
        for early_seal in [true, false] {
            let host = Arc::new(crate::actions::runtime_tests::Host::default());
            let root = crate::ActionBridge::new(tokio::runtime::Handle::current(), host);
            let plugin = root.for_plugin("plugin");
            let owner = plugin.live_tool_owner().unwrap();
            let table = root.live_tools();
            assert_eq!(register_via_ffi(&plugin), REGISTER_TOOL_LIVE_UNAVAILABLE);
            if early_seal {
                root.seal_live_tools();
            }
            table.install(&snapshot, [owner]);
            if !early_seal {
                assert!(register_via_ffi(&plugin) > 0);
                root.invalidate();
            }
            assert_eq!(register_via_ffi(&plugin), REGISTER_TOOL_LIVE_UNAVAILABLE);
            assert_eq!(
                table.register(owner, tool("another"), handle()),
                REGISTER_TOOL_LIVE_UNAVAILABLE
            );
            assert!(table.entries().is_empty());
        }
    }

    #[test]
    fn exact_review_rejects_cross_owner_and_retires_every_old_reference() {
        use serde_json::json;
        let table = LiveToolTable::new();
        table.require_review();
        table.install(&snapshot_with(tool("static")), [7, 8]);
        assert_eq!(
            table.register(7, tool("report"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        assert!(table.entries().is_empty());
        let names = vec!["report".to_owned()];
        assert!(table.review_names(1, 8, &names, true).is_err());
        assert!(table.review_names(0, 7, &names, true).is_err());
        assert!(table.review_names(1, 7, &["unseen".into()], true).is_err());
        table.review_names(1, 7, &names, true).unwrap();
        let first = table.register(7, tool("report"), handle());
        assert!(first > 0);
        assert_eq!(
            table.publication_scope(7, &[]).unwrap()["current"],
            json!([first])
        );
        assert_eq!(
            table.publication_scope(8, &[]).unwrap()["current"],
            json!([])
        );
        let batch =
            json!({"remove":[first],"tools":[{"name":"extra","parameters":{},"description":""}]})
                .to_string();
        assert_eq!(
            table.replace_batch(7, batch.as_bytes(), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        assert!(table.admits(first));
        assert_eq!(table.review_state().unwrap()["revision"], 3);
        table.review_names(3, 7, &names, false).unwrap();
        assert!(!table.admits(first));
        assert_eq!(
            table.update(7, first, tool("report")),
            REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
        );
        assert_eq!(
            table.register(7, tool("report"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        assert_eq!(
            table.register(8, tool("report"), handle()),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
        table.review_names(5, 7, &names, true).unwrap();
        let next = table.register(7, tool("report"), handle());
        assert!(next > 0 && next != first && !table.admits(first));
        table.retire_owner(7);
        assert!(!table.admits(next));
        assert!(table.review_names(6, 7, &names, false).is_err());
    }

    #[test]
    fn output_schema_is_part_of_the_atomic_live_definition_and_is_hidden_from_inputs() {
        use rpi_agent::AgentTool;
        use serde_json::json;
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static")), [7]);
        let publish = |remove: &[i32], output: serde_json::Value| {
            table.replace_batch(7, json!({"remove":remove,"tools":[{
                "name":"structured","description":"demo","parameters":{"type":"object"},"outputSchema":output
            }]}).to_string().as_bytes(), handle())
        };
        let first = publish(&[], json!({"type":"integer"}));
        assert!(first > 0);
        let revision = table.revision();
        assert_eq!(
            publish(&[first], json!(null)),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert_eq!(table.revision(), revision);
        assert!(table.admits(first));
        let adapter = crate::PluginToolAdapter::from_registration(
            &table.entries()[0].tool,
            crate::PluginKeepalive::empty(),
        );
        assert_eq!(
            adapter.schema().parameters.as_value(),
            &json!({"type":"object"})
        );
        assert!(adapter.output_schema().unwrap().is_valid(&json!(7)));
        assert!(!adapter.output_schema().unwrap().is_valid(&json!("7")));
        let mut replacement = tool("structured");
        replacement.parameters = rpi_ai::types::Schema::new(
            json!({"type":"object","x-rpi-output-schema":{"type":"string"}}),
        );
        let next = table.update(7, first, replacement);
        assert!(next > 0 && !table.admits(first));
        let adapter = crate::PluginToolAdapter::from_registration(
            &table.entries()[0].tool,
            crate::PluginKeepalive::empty(),
        );
        assert_eq!(
            adapter.output_schema().unwrap().definition(),
            &json!({"type":"string"})
        );
    }

    #[test]
    fn annotations_and_sampling_stay_with_each_valid_registration() {
        use rpi_agent::AgentTool;
        use serde_json::json;
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static")), [7]);
        let publish = |remove: &[i32], hints: serde_json::Value, sampling: serde_json::Value| {
            table.replace_batch(
                7,
                json!({"remove":remove,"tools":[{
                    "name":"query","description":"fixture","parameters":{"type":"object"},
                    "annotations":hints,"constrainedSampling":sampling
                }]})
                .to_string()
                .as_bytes(),
                handle(),
            )
        };
        let hints = json!({"readOnlyHint":false, "destructiveHint":true});
        let config = json!({"type":"json_schema","strict":"prefer"});
        let first = publish(&[], hints.clone(), config.clone());
        assert!(first > 0);
        let revision = table.revision();
        for (bad_hints, bad_config) in [
            (json!({"readOnlyHint":null}), json!(false)),
            (json!({"grant":true}), json!(false)),
            (json!({}), json!(true)),
            (json!({}), json!({"type":"grammar","variants":{}})),
            (
                json!({}),
                json!({"type":"json_schema","strict":"require","extra":0}),
            ),
        ] {
            assert_eq!(
                publish(&[first], bad_hints, bad_config),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
        }
        assert_eq!(table.revision(), revision);
        let adapter = || {
            crate::PluginToolAdapter::from_registration(
                &table.entries()[0].tool,
                crate::PluginKeepalive::empty(),
            )
        };
        let before = adapter();
        assert_eq!(json!(before.annotations()), hints);
        assert_eq!(json!(before.schema().constrained_sampling), config);
        assert_eq!(
            before.schema().parameters.as_value(),
            &json!({"type":"object"})
        );
        let next = publish(&[first], json!({}), json!(false));
        assert!(next > 0 && !table.admits(first));
        assert!(adapter().schema().constrained_sampling.is_none());
        assert_eq!(json!(adapter().annotations()), json!({}));
        let grammar = json!({"type":"grammar","variants":{"openai_regex":"[ab]+"}});
        assert!(publish(&[next], json!({}), grammar.clone()) > 0);
        assert_eq!(json!(adapter().schema().constrained_sampling), grammar);
    }

    #[test]
    fn atomic_batch_is_owner_scoped_and_rejects_invalid_deltas_without_publication() {
        use serde_json::json;
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static")), [7, 8]);
        let changes = Arc::new(AtomicU64::new(0));
        let count = changes.clone();
        table.set_on_change(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let replace = |owner, remove: &[i32], tools: serde_json::Value| {
            table.replace_batch(
                owner,
                json!({"remove":remove,"tools":tools})
                    .to_string()
                    .as_bytes(),
                handle(),
            )
        };
        let def =
            |name: &str| json!({"name":name,"description":"demo","parameters":{"type":"object"}});
        let mut a = def("one");
        a["namespace"] = json!({"name":"demo","aliases":["sample"]});
        a["parameters"]["x-rpi-exposure"] = json!("hidden");
        assert_eq!(
            replace(7, &[], json!([a])),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        a["parameters"]
            .as_object_mut()
            .unwrap()
            .remove("x-rpi-exposure");
        a["defaultActive"] = json!(false);
        a["exposure"] = json!("deferred");
        for mode in [json!(null), json!("invalid"), json!(true)] {
            a["executionMode"] = mode;
            assert_eq!(
                replace(7, &[], json!([a])),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
        }
        a["executionMode"] = json!("sequential");
        a["parameters"]["x-rpi-execution-mode"] = json!("parallel");
        assert_eq!(
            replace(7, &[], json!([a])),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        a["parameters"] = json!({"type":"object"});
        a["promptSnippet"] = json!("  test   prompt ");
        a["promptGuidelines"] = json!([" rule ", "rule"]);
        let first = replace(7, &[], json!([a, def("two")]));
        assert!(first > 0);
        let entries = table.entries();
        assert_eq!(entries[1].token, first + 1);
        assert!(entries[0]
            .tool
            .contract
            .namespace
            .as_ref()
            .unwrap()
            .matches("sample"));
        assert_eq!(
            entries[0].tool.exposure(),
            rpi_agent::LiveToolExposure::Deferred
        );
        let meta = &entries[0].metadata;
        assert_eq!(
            meta.exposure,
            rpi_agent::agent_tool::LiveToolExposure::Deferred
        );
        assert!(!meta.default_active);
        assert_eq!(meta.prompt_snippet.as_deref(), Some("test prompt"));
        assert_eq!(meta.prompt_guidelines, ["rule"]);
        assert_eq!(
            replace(8, &[first], json!([def("x")])),
            REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
        );
        assert_eq!(
            replace(7, &[first, first], json!([])),
            REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
        );
        table.set_controller_names(&["controller".into()]).unwrap();
        for name in ["static", "two", "x", "controller"] {
            assert_eq!(
                replace(7, &[first], json!([def("x"), def(name)])),
                REGISTER_TOOL_LIVE_DUPLICATE_NAME
            );
        }
        let mut bad = def("bad");
        bad["exposure"] = json!("unknown");
        assert_eq!(
            replace(7, &[first], json!([def("ok"), bad])),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        let mut huge = def("big");
        huge["promptSnippet"] = json!("a".repeat(MAX_LIVE_TOOL_SCHEMA_BYTES));
        assert_eq!(
            replace(7, &[first], json!([huge])),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        let too_many: Vec<_> = (0..MAX_LIVE_TOOLS).map(|i| def(&format!("t{i}"))).collect();
        assert_eq!(
            replace(7, &[first], json!(too_many)),
            REGISTER_TOOL_LIVE_CAPACITY
        );
        assert!(table.admits(first) && table.admits(first + 1));
        assert_eq!((table.revision(), changes.load(Ordering::Relaxed)), (1, 1));
        let next = replace(7, &[first], json!([def("one"), def("three")]));
        assert!(next > 0 && !table.admits(first) && table.admits(first + 1));
        assert_eq!((table.revision(), changes.load(Ordering::Relaxed)), (2, 2));
        assert_eq!(replace(7, &[first + 1, next, next + 1], json!([])), 0);
        assert!(table.entries().is_empty());
        assert_eq!(table.inner.lock().unwrap().bytes, 0);
        assert_eq!((table.revision(), changes.load(Ordering::Relaxed)), (3, 3));
        table.seal();
        assert_eq!(
            replace(7, &[], json!([def("x")])),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
    }

    #[test]
    fn live_registration_records_host_source_identity() {
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static_tool")), [7]);
        let token =
            table.register_with_source(7, Some("/plugins/a.dll"), tool("dynamic"), handle());
        assert!(token > 0);
        assert_eq!(
            table.registration_identity(token),
            Some((7, Some("/plugins/a.dll".into())))
        );
        assert_eq!(table.entries()[0].source.as_deref(), Some("/plugins/a.dll"));
        assert!(table.admits(token));
    }

    #[test]
    fn controller_reservations_fence_live_registration_before_and_after_install() {
        let table = LiveToolTable::new();
        // Reload installs the previous controller names before loading plugins.
        table.set_controller_names(&["remote".into()]).unwrap();
        let snapshot = snapshot_with(tool("static_tool"));
        table.install(&snapshot, [7]);
        assert_eq!(
            table.register(7, tool("remote"), handle()),
            REGISTER_TOOL_LIVE_DUPLICATE_NAME
        );
        assert_eq!(table.revision(), 0);
        let token = table.register(7, tool("peer"), handle());
        assert!(token > 0);
        // Even before Harness refresh, an accepted plugin tool already owns its name.
        assert!(table.set_controller_names(&["peer".into()]).is_err());
        assert_eq!(
            table.register(7, tool("remote"), handle()),
            REGISTER_TOOL_LIVE_DUPLICATE_NAME
        );
        table.set_controller_names(&[]).unwrap();
        assert!(table.register(7, tool("other"), handle()) > 0);
        assert!(table.entries().iter().all(|e| e.tool.tool.name != "remote"));
        assert!(table.register(7, tool("remote"), handle()) > 0);
        assert!(table.admits(token));
    }

    #[test]
    fn live_tools_add_remove_and_reject_duplicates() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot, [7]);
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
        assert!(table.admits(token));
        assert_eq!(table.unregister(7, token), 0);
        assert!(!table.admits(token));
        assert_eq!(table.revision(), 2);
        assert_eq!(changes.load(Ordering::SeqCst), 2);
        assert!(table.entries().is_empty());
        assert_eq!(table.unregister(7, token), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
    }

    #[test]
    fn reachability_survives_live_updates_and_malformed_replacements_do_not_publish() {
        use rpi_agent::AgentTool;
        use rpi_plugin_sdk::TOOL_REACHES_TOOLS_KEY as KEY;
        use serde_json::json;
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("anchor")), [7]);
        let publish = |remove: &[i32], reach: serde_json::Value, params: serde_json::Value| {
            table.replace_batch(7,json!({"remove":remove,"tools":[{"name":"bridge","description":"bridge","parameters":params,"reachesTools":reach}]}).to_string().as_bytes(),handle())
        };
        let first = publish(&[], json!(["read"]), json!({"type":"object"}));
        assert!(first > 0);
        let current = table.update(7, first, tool("bridge"));
        assert!(current > first && !table.admits(first));
        let adapter = crate::PluginToolAdapter::from_registration(
            &table.tools()[0],
            crate::PluginKeepalive::empty(),
        );
        assert_eq!(adapter.reaches_tools().unwrap().to_json(), json!(["read"]));
        assert!(adapter.schema().parameters.as_value().get(KEY).is_none());
        for invalid in [json!(null), json!(true), json!(["read", "read"])] {
            assert_eq!(
                publish(&[current], invalid.clone(), json!({})),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
            let mut invalid_update = tool("bridge");
            invalid_update.parameters.0[KEY] = invalid;
            assert_eq!(
                table.update(7, current, invalid_update),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
        }
        assert_eq!(
            publish(&[current], json!([]), json!({(KEY):"all"})),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert!(table.admits(current));
        let next = publish(&[current], json!([]), json!({}));
        assert!(next > current && !table.admits(current));
        assert!(!table.tools()[0]
            .contract
            .reaches_tools
            .as_ref()
            .unwrap()
            .permits("read"));
    }

    #[test]
    fn live_exposure_survives_schema_updates_and_retires_old_bindings() {
        use rpi_agent::LiveToolExposure::{Hidden, ModelOnly};
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static")), [7]);
        let mut definition = tool("private");
        definition.parameters.0["x-rpi-exposure"] = serde_json::json!("hidden");
        let first = table.register(7, definition.clone(), handle());
        assert_eq!(table.identity(first).unwrap().1.exposure, Hidden);
        let next = table.update(7, first, tool("private"));
        assert!(!table.admits(first));
        assert_eq!(table.identity(next).unwrap().1.exposure, Hidden);
        assert_eq!(table.tools()[0].exposure(), Hidden);
        definition.parameters.0["x-rpi-exposure"] = serde_json::json!("invalid");
        assert_eq!(
            table.update(7, next, definition.clone()),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert!(table.admits(next));
        definition.parameters.0["x-rpi-exposure"] = serde_json::json!("model-only");
        let last = table.update(7, next, definition);
        assert!(!table.admits(next));
        assert_eq!(table.identity(last).unwrap().1.exposure, ModelOnly);
        assert_eq!(table.tools()[0].exposure(), ModelOnly);
    }

    #[test]
    fn invalid_renderer_cannot_replace_or_attach_to_a_live_registration() {
        use serde_json::json;
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("anchor")), [7]);
        let publish = |remove: &[i32],
                       parameters: serde_json::Value,
                       renderer: serde_json::Value| {
            let batch = json!({"remove":remove, "tools":[{"name":"report", "description":"report", "parameters":parameters, "renderer":renderer}]});
            table.replace_batch(7, batch.to_string().as_bytes(), handle())
        };
        let valid = json!({"renderCall":{"label":"Report"}});
        let token = publish(&[], json!({"type":"object"}), valid.clone());
        assert!(token > 0);
        let revision = table.revision();
        for invalid in [
            json!(null),
            json!({"renderCall":{"label":"Report", "command":"untrusted"}}),
        ] {
            assert_eq!(
                publish(&[token], json!({"type":"object"}), invalid),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
        }
        assert_eq!(
            publish(
                &[token],
                json!({"type":"object","x-rpi-renderer":valid}),
                valid
            ),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert_eq!(revision, table.revision());
        assert!(table.admits(token));
        let next = table.update(7, token, tool("report"));
        assert!(next > token && !table.admits(token));
        assert!(table.tools()[0].contract.renderer.is_none());
    }

    #[test]
    fn live_scheduling_is_validated_and_survives_schema_only_updates() {
        use rpi_agent::{AgentTool, ToolExecutionMode};
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("anchor")), [7]);
        let definition = |mode: &str| {
            let mut t = tool("scheduled");
            t.parameters.0[rpi_plugin_sdk::TOOL_EXECUTION_MODE_KEY] = mode.into();
            t
        };
        let mode = || {
            let adapter = crate::PluginToolAdapter::from_registration(
                &table.tools()[0],
                crate::PluginKeepalive::empty(),
            );
            assert!(adapter
                .schema()
                .parameters
                .as_value()
                .get(rpi_plugin_sdk::TOOL_EXECUTION_MODE_KEY)
                .is_none());
            adapter.execution_mode()
        };
        let first = table.register(7, definition("sequential"), handle());
        assert!(first > 0);
        assert_eq!(mode(), ToolExecutionMode::Sequential);
        assert_eq!(
            table.update(7, first, definition("bad")),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert!(table.admits(first));
        let next = table.update(7, first, tool("scheduled"));
        assert!(next > first && !table.admits(first));
        assert_eq!(mode(), ToolExecutionMode::Sequential);
        assert!(table.update(7, next, definition("parallel")) > next);
        assert_eq!(mode(), ToolExecutionMode::Parallel);
    }

    #[test]
    fn single_registration_preserves_dormancy_and_rejects_non_boolean_defaults() {
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("anchor")), [7]);
        let definition = |v: serde_json::Value| {
            let mut t = tool("opt_in");
            t.parameters = rpi_ai::types::Schema::new(
                serde_json::json!({"type":"object","x-rpi-default-active":v}),
            );
            t
        };
        for invalid in [
            serde_json::json!(null),
            serde_json::json!("false"),
            serde_json::json!(0),
        ] {
            assert_eq!(
                table.register(7, definition(invalid), handle()),
                REGISTER_TOOL_LIVE_INVALID_SCHEMA
            );
        }
        let first = table.register(7, definition(false.into()), handle());
        assert!(first > 0 && !table.entries()[0].metadata.default_active);
        let next = table.update(7, first, tool("opt_in"));
        assert!(next > first && !table.entries()[0].metadata.default_active);
        assert!(table.update(7, next, definition(true.into())) > next);
        assert!(table.entries()[0].metadata.default_active);
    }

    #[test]
    fn update_is_atomic_preserves_order_and_rejects_stale_or_foreign_tokens() {
        let table = LiveToolTable::new();
        table.install(&snapshot_with(tool("static")), [7, 8]);
        let first = table.register(7, tool("first"), handle());
        for i in 1..MAX_LIVE_TOOLS {
            assert!(table.register(7, tool(&format!("other_{i}")), handle()) > 0);
        }
        let revision = table.revision();
        assert_eq!(
            table.update(8, first, tool("first")),
            REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
        );
        assert_eq!(
            table.update(7, first, tool("rename")),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        let mut new = tool("first");
        new.description = "x".repeat(MAX_LIVE_TOOL_SCHEMA_BYTES);
        assert_eq!(
            table.update(7, first, new.clone()),
            REGISTER_TOOL_LIVE_INVALID_SCHEMA
        );
        assert_eq!(table.revision(), revision);
        assert!(table.admits(first));
        new.description = "updated".into();
        let second = table.update(7, first, new);
        assert!(second > 0 && table.admits(second));
        assert!(!table.admits(first));
        assert_eq!(table.revision(), revision + 1);
        assert_eq!(
            table.update(7, first, tool("first")),
            REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
        );
        assert_eq!(table.unregister(7, first), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
        assert_eq!(table.entries()[0].tool.tool.description, "updated");
        assert_eq!(table.entries().len(), MAX_LIVE_TOOLS);
        table.seal();
        assert_eq!(
            table.update(7, second, tool("first")),
            REGISTER_TOOL_LIVE_UNAVAILABLE
        );
    }

    #[test]
    fn unregister_requires_the_owning_registration() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot, [7, 8]);
        let token = table.register(7, tool("dynamic_tool"), handle());
        assert_eq!(table.unregister(8, token), REGISTER_TOOL_LIVE_UNKNOWN_TOKEN);
        assert_eq!(table.unregister(7, token), 0);
    }

    #[test]
    fn pending_generations_are_session_scoped_and_pin_publication_tokens() {
        use rpi_plugin_sdk::RuntimeActionId::{
            GetPendingNamespaces as List, RegisterPendingNamespace as Begin,
            SettlePendingNamespace as End,
        };
        use serde_json::json;
        let snapshot = snapshot_with(tool("anchor"));
        let table = LiveToolTable::new();
        let other = LiveToolTable::new();
        let request = json!({"namespace":{"name":"docs","aliases":["d"],"instructions":"private"}});
        let begin =
            || table.pending_action(7, Begin, request.clone()).unwrap()["generation"].clone();
        let end = |owner, generation, status| {
            table.pending_action(
                owner,
                End,
                json!({"name":"docs","generation":generation,"status":status}),
            )
        };
        let old = begin();
        table.install(&snapshot, [7, 8]);
        other.install(&snapshot_with(tool("other")), [7]);
        assert!(other.pending_snapshot().is_empty());
        let new = begin();
        assert!(end(7, old, "ready").is_err());
        assert!(end(8, new.clone(), "failed").is_err());
        assert!(end(7, json!(null), "ready").is_err());
        assert_eq!(
            table.pending_action(8, List, json!({})).unwrap()["namespaces"],
            json!([])
        );
        let listing = table.pending_action(7, List, json!({})).unwrap();
        assert_eq!(listing["namespaces"][0]["generation"], new);
        assert!(!listing.to_string().contains("private"));
        let publish = |owner| {
            table.replace_batch(owner, json!({"remove":[],"tools":[{"name":"docs__read","description":"read","parameters":{"type":"object"},"namespace":{"name":"docs"}}]}).to_string().as_bytes(),handle())
        };
        let token = publish(7);
        assert!(token > 0);
        end(7, new.clone(), "ready").unwrap();
        assert!(end(7, new, "failed").is_err());
        assert_eq!(table.unregister(7, token), 0);
        assert!(publish(8) > token);
        assert_eq!(
            table.pending_snapshot()[0].publication,
            rpi_agent::tool_program::Publication::Ready(vec![token])
        );
        end(7, begin(), "failed").unwrap();
        assert_eq!(
            table.pending_snapshot()[0].publication,
            rpi_agent::tool_program::Publication::Failed
        );
        let retry = begin();
        table.retire_owner(7);
        assert!(table.pending_snapshot().is_empty());
        assert!(end(7, retry, "ready").is_err());
        table.pending_action(8, Begin, request.clone()).unwrap();
        snapshot.active_flag().store(false, Ordering::SeqCst);
        assert!(table.pending_snapshot().is_empty());
        assert!(table.pending_action(8, Begin, request).is_err());
    }

    #[test]
    fn reviewed_sessions_never_export_pending_namespaces() {
        use rpi_plugin_sdk::RuntimeActionId::RegisterPendingNamespace;
        let table = LiveToolTable::new();
        table.require_review();
        table.install(&snapshot_with(tool("static")), [7]);
        table
            .pending_action(
                7,
                RegisterPendingNamespace,
                serde_json::json!({"namespace":{"name":"docs"}}),
            )
            .unwrap();
        assert!(table.pending_snapshot().is_empty());
    }

    #[test]
    fn live_tools_are_invalidated_with_the_snapshot() {
        let snapshot = snapshot_with(tool("static_tool"));
        let table = LiveToolTable::new();
        table.install(&snapshot, [7]);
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
        table.install(&snapshot, [7]);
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
        table.install(&snapshot, [7]);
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
        table.install(&snapshot, [7]);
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
        table.install(&snapshot, [7]);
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
