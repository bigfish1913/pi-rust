//! The extension registry — accumulates registrations during a plugin's
//! `rpi_plugin_register` call, then snapshots for the host session.
//!
//! `HostApi` (in [`crate`]) holds an `ExtensionRegistry` behind a `Mutex` while
//! the plugin's register trampolines run; after register completes the host
//! [`take`]s it and builds a [`RegistrySnapshot`] the session keeps for its
//! lifetime. Staleness across a session swap / `/reload` is guarded by a shared
//! `Arc<AtomicBool>` "active" flag ([`assert_active`]).
//!
//! [`take`]: crate::HostApi::take_registry

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rpi_agent::error::AgentError;
use rpi_ai::types::Tool;
use rpi_plugin_sdk::{
    ArgumentSuggesterFn, AutocompleteProviderFn, BeforeAgentStartFn, CommandArgumentCompletionFn,
    CommandHandlerFn, EventHandlerFn, EventTag, FreeStringFn, ImagesRequestFn,
    OAuthRequestControlFn, OAuthRequestFn, ProviderRequestFn, ProviderStreamRequestFn, RenderFn,
    ResourcesDiscoverFn, ToolResultFn, EVENT_TAG_COUNT,
};

use crate::tool::PluginToolHandle;

mod inventory;
pub use inventory::{EventRegistration, RegistrationInventory};

/// A provider package's catalog and authentication policy, supplied through
/// `declare({"providers":[...]})`. Credentials are always resolved by the host.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderManifest {
    pub id: String,
    pub models: Vec<rpi_ai::Model>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "requires_auth_default")]
    pub requires_auth: bool,
}

fn requires_auth_default() -> bool {
    true
}

// ---------------------------------------------------------------------------
// Registered-item records
// ---------------------------------------------------------------------------

/// Explicit system-prompt contributions, separate from the provider-facing
/// schema. No snippet means the tool remains callable but is not listed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ToolPromptMetadata {
    pub prompt_snippet: Option<String>,
    pub prompt_guidelines: Vec<String>,
}

impl ToolPromptMetadata {
    /// Match pi's whitespace handling; cross-tool deduplication happens when
    /// the CLI renders the active tool set.
    pub fn normalized(self) -> Self {
        let mut seen = std::collections::HashSet::new();
        Self {
            prompt_snippet: self
                .prompt_snippet
                .map(|snippet| snippet.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|snippet| !snippet.is_empty()),
            prompt_guidelines: self
                .prompt_guidelines
                .into_iter()
                .map(|rule| rule.trim().to_owned())
                .filter(|rule| !rule.is_empty() && seen.insert(rule.clone()))
                .collect(),
        }
    }
}

/// A tool an extension registered: the provider-facing [`Tool`] schema + the
/// plugin's 4-function handle ([`PluginToolHandle`]) the host drives via
/// [`PluginToolAdapter`](crate::PluginToolAdapter).
///
/// `tool` is public so the host can merge schemas; `handle` is crate-private
/// (only [`PluginToolAdapter`](crate::PluginToolAdapter) drives it). `Clone`
/// derives because [`Tool`] is `Clone` and [`PluginToolHandle`] is `Copy`.
#[derive(Clone)]
pub struct ExtensionTool {
    /// The registered definition, including host-only schema keywords.
    pub tool: Tool,
    /// Optional prompt contributions owned by the same registration as the tool.
    pub prompt: ToolPromptMetadata,
    pub(crate) handle: PluginToolHandle,
    pub(crate) contract: ToolContract,
}

#[derive(Default, Clone)]
pub(crate) struct ToolContract {
    pub renderer: Option<rpi_agent::presentation::ToolRenderer>,
    pub execution_mode: Option<rpi_agent::ToolExecutionMode>,
    pub default_active: Option<bool>,
    pub output: Option<rpi_ai::schema::ToolOutputSchema>,
    pub annotations: Option<rpi_agent::agent_tool::ToolAnnotations>,
    pub sampling: Option<rpi_ai::types::ConstrainedSamplingConfig>,
    pub exposure: rpi_agent::agent_tool::LiveToolExposure,
    pub namespace: Option<rpi_agent::agent_tool::ToolNamespace>,
    pub reaches_tools: Option<rpi_agent::ToolReachability>,
}

impl ToolContract {
    pub(crate) fn parse(tool: &Tool) -> Result<Self, rpi_ai::AiError> {
        use rpi_ai::types::ConstrainedSamplingConfig;
        use rpi_plugin_sdk::{TOOL_ANNOTATIONS_KEY, TOOL_OUTPUT_SCHEMA_KEY, TOOL_SAMPLING_KEY};
        let parameters = tool.parameters.as_value();
        let invalid = || rpi_ai::AiError::Schema {
            message: "invalid native tool metadata".into(),
        };
        let output = parameters
            .get(TOOL_OUTPUT_SCHEMA_KEY)
            .cloned()
            .map(rpi_ai::schema::ToolOutputSchema::compile)
            .transpose()?;
        let annotations = parameters
            .get(TOOL_ANNOTATIONS_KEY)
            .map(|v| {
                if !v
                    .as_object()
                    .is_some_and(|fields| fields.values().all(serde_json::Value::is_boolean))
                {
                    return Err(invalid());
                }
                serde_json::from_value(v.clone()).map_err(|_| invalid())
            })
            .transpose()?;
        let namespace = parameters
            .get("x-rpi-namespace")
            .cloned()
            .map(|value| {
                let namespace: rpi_agent::agent_tool::ToolNamespace =
                    serde_json::from_value(value).map_err(|_| invalid())?;
                namespace.validate().map_err(|_| invalid())?;
                Ok(namespace)
            })
            .transpose()?;
        let reaches_tools = parameters
            .get(rpi_plugin_sdk::TOOL_REACHES_TOOLS_KEY)
            .map(|v| rpi_agent::ToolReachability::from_json(v).ok_or_else(invalid))
            .transpose()?;
        let renderer = parameters
            .get(rpi_plugin_sdk::TOOL_RENDERER_KEY)
            .map(|v| rpi_agent::presentation::ToolRenderer::parse(v).ok_or_else(invalid))
            .transpose()?;
        let execution_mode = parameters
            .get(rpi_plugin_sdk::TOOL_EXECUTION_MODE_KEY)
            .map(|mode| match mode.as_str() {
                Some("sequential") => Ok(rpi_agent::ToolExecutionMode::Sequential),
                Some("parallel") => Ok(rpi_agent::ToolExecutionMode::Parallel),
                _ => Err(invalid()),
            })
            .transpose()?;
        let default_active = parameters
            .get(rpi_plugin_sdk::TOOL_DEFAULT_ACTIVE_KEY)
            .map(|v| v.as_bool().ok_or_else(invalid))
            .transpose()?;
        let exposure = parameters
            .get("x-rpi-exposure")
            .cloned()
            .map(|value| serde_json::from_value(value).map_err(|_| invalid()))
            .transpose()?
            .unwrap_or_default();
        let sampling = match parameters.get(TOOL_SAMPLING_KEY) {
            None => tool.constrained_sampling.clone(),
            Some(serde_json::Value::Bool(false)) => None,
            Some(value) => {
                let config: ConstrainedSamplingConfig =
                    serde_json::from_value(value.clone()).map_err(|_| invalid())?;
                if value.as_object().is_none_or(|fields| fields.len() != 2)
                    || matches!(&config, ConstrainedSamplingConfig::Grammar{variants} if variants.is_empty() || variants.values().any(|s|s.trim().is_empty()))
                {
                    return Err(invalid());
                }
                Some(config)
            }
        };
        Ok(Self {
            renderer,
            execution_mode,
            default_active,
            output,
            annotations,
            sampling,
            exposure,
            namespace,
            reaches_tools,
        })
    }
}

impl ExtensionTool {
    /// Static exposure, after validating and splitting the native schema.
    pub fn exposure(&self) -> rpi_agent::LiveToolExposure {
        self.contract.exposure
    }

    pub fn new(tool: Tool, handle: PluginToolHandle) -> Self {
        Self {
            tool,
            prompt: ToolPromptMetadata::default(),
            handle,
            contract: ToolContract::default(),
        }
    }

    pub(crate) fn try_new(tool: Tool, handle: PluginToolHandle) -> Result<Self, rpi_ai::AiError> {
        let contract = ToolContract::parse(&tool)?;
        Ok(Self {
            contract,
            ..Self::new(tool, handle)
        })
    }

    /// Pass this opaque binding and the session keepalive to the adapter.
    /// Reading the binding does not load a deferred plugin.
    pub fn handle(&self) -> PluginToolHandle {
        self.handle
    }
}

/// A registered slash command and its plugin callback.
/// The host supplies an opaque owner-scoped runtime handle, not plugin memory.
/// The plugin makes its callback safe to invoke from any host thread.
#[derive(Clone)]
pub struct RegisteredCommand {
    pub name: String,
    pub description: String,
    pub handler: CommandHandlerFn,
    pub user_data: *mut std::ffi::c_void,
    /// Argument completions for this command, when the plugin attached them
    /// (pi's `getArgumentCompletions`). `None` — the common case — means the
    /// editor keeps its default behavior after the command name.
    pub completions: Option<RegisteredCommandCompletions>,
}

/// A plugin's argument-completion callback for one slash command.
#[derive(Clone, Copy)]
pub struct RegisteredCommandCompletions {
    pub handler: CommandArgumentCompletionFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}

/// A plugin autocomplete provider stacked ahead of the host's built-in ones
/// (pi's `ui.addAutocompleteProvider`).
#[derive(Clone, Copy)]
pub struct RegisteredAutocompleteProvider {
    pub handler: AutocompleteProviderFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}

/// A keyboard shortcut declared by a native extension (e.g. `"space"` for
/// push-to-talk). The host records it so the TUI can route keys to it; the
/// owning plugin receives the key via its `Input` event handler.
///
/// `key` is a normalized key name (`"space"`, `"enter"`, `"c"`, `"f1"`)
/// matching the editor's keybinding vocabulary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredShortcut {
    pub key: String,
    pub description: String,
    /// The owning extension's display name (host-side only, for diagnostics).
    pub plugin: String,
}

// SAFETY: user_data is an opaque host registry handle (never dereferenced),
// and plugin callbacks support invocation from any host thread.
unsafe impl Send for RegisteredCommand {}
unsafe impl Sync for RegisteredCommand {}

// SAFETY: same contract as `RegisteredCommand` — the handler only reads
// `plugin_free_string` + its opaque `user_data`, and the plugin makes the
// callback safe to invoke from any host thread.
unsafe impl Send for RegisteredCommandCompletions {}
unsafe impl Sync for RegisteredCommandCompletions {}

// SAFETY: same contract as `RegisteredCommand`; the TUI invokes the provider
// from its own thread, so the plugin-side handler must be thread-safe.
unsafe impl Send for RegisteredAutocompleteProvider {}
unsafe impl Sync for RegisteredAutocompleteProvider {}

/// A CLI flag declared by a native extension. Values are supplied by the
/// host's parsed `Args::unknown_flags` map and read by the plugin through the
/// `RuntimeActionId::GetCliFlag` action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegisteredFlag {
    pub name: String,
    pub description: String,
}

/// A registered `on(tag)` event handler. `user_data` is the plugin's opaque
/// context, passed back unchanged on every dispatch. `plugin` is the display
/// name of the owning extension (host-side only — stamped from the cdylib path
/// at registration; not part of the ABI), used for lifecycle veto diagnostics
/// ("extension `foo` aborted `before_tui_start`").
///
/// `priority`/`platforms` are the owning plugin's **declaration** (P2): the
/// snapshot sorts handlers by `priority` (smaller first, stable), and dispatch
/// skips a handler whose non-empty `platforms` excludes the host platform.
/// Both default to `100` / empty (all platforms); a plugin sets them via the
/// unified C ABI `declare` callback.
///
/// SAFETY contract: the plugin guarantees `handler` is safe to call from any
/// thread (the host dispatches from the async emitter thread) and `user_data`
/// is valid for the registry's lifetime. The host never frees `user_data`
/// (plugin-owned).
#[derive(Clone)]
pub struct RegisteredHandler {
    /// Display name of the owning extension (from the cdylib file stem).
    pub plugin: String,
    /// Dispatch order (smaller runs first). Default `100`.
    pub priority: i32,
    /// Platforms this handler's plugin supports (empty = all). Matched against
    /// [`current_platform`].
    pub platforms: Vec<String>,
    ephemeral_stdio_owner: bool,
    pub handler: EventHandlerFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: fn pointers are Send+Sync; `user_data` is an opaque plugin pointer the
// plugin warrants is thread-safe to pass to `handler` from any thread. The host
// only reads it through `handler`.
unsafe impl Send for RegisteredHandler {}
unsafe impl Sync for RegisteredHandler {}

/// A registered `resources_discover` handler (B5b). The `out` [`StbString`] the
/// handler produces is **plugin-owned**, so the host reclaims it via the
/// plugin's own `plugin_free_string` traveled alongside. `user_data` is the
/// plugin's opaque context. SAFETY: same as [`RegisteredHandler`] — the plugin
/// warrants `handler` is callable from any thread and `user_data` is valid for
/// the registry's lifetime; the host never frees `user_data`.
#[derive(Clone, Copy)]
pub struct ResourcesDiscoverHandler {
    pub handler: ResourcesDiscoverFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: fn pointers + an opaque plugin pointer the plugin warrants is
// thread-safe; the host only reads `user_data` through `handler`.
unsafe impl Send for ResourcesDiscoverHandler {}
unsafe impl Sync for ResourcesDiscoverHandler {}

/// A registered prompt or provider-header JSON transform. Same
/// ownership shape as [`ResourcesDiscoverHandler`]: the handler produces a
/// **plugin-owned** `out` [`StbString`] the host reclaims via the plugin's own
/// `plugin_free_string`, which therefore travels alongside. `user_data` is the
/// plugin's opaque context.
///
/// SAFETY: same as [`RegisteredHandler`] — the plugin warrants `handler` is
/// callable from any thread and `user_data` is valid for the registry's
/// lifetime; the host never frees `user_data`.
#[derive(Clone, Copy)]
pub struct JsonTransformHandler {
    pub handler: BeforeAgentStartFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: fn pointers + an opaque plugin pointer the plugin warrants is
// thread-safe; the host only reads `user_data` through `handler`.
unsafe impl Send for JsonTransformHandler {}
unsafe impl Sync for JsonTransformHandler {}

pub type BeforeAgentStartHandler = JsonTransformHandler;
pub type BeforeProviderHeadersHandler = JsonTransformHandler;

/// A registered `tool_result` transform. Same ownership shape as
/// [`BeforeAgentStartHandler`]: the plugin-owned `out` is reclaimed through the
/// plugin's own `plugin_free_string`.
///
/// SAFETY: same as [`RegisteredHandler`].
#[derive(Clone, Copy)]
pub struct ToolResultHandler {
    pub handler: ToolResultFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: fn pointers + an opaque plugin pointer the plugin warrants is
// thread-safe; the host only reads `user_data` through `handler`.
unsafe impl Send for ToolResultHandler {}
unsafe impl Sync for ToolResultHandler {}

/// One argument suggester: command token it answers for + the JSON callback.
/// The TUI picks the suggester whose command matches the draft's command token.
#[derive(Clone)]
pub struct ArgumentSuggester {
    /// Command token WITHOUT the leading slash, lowercased (`msg`, `use`).
    pub command: String,
    pub handler: ArgumentSuggesterFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: same contract as ToolResultHandler — the plugin warrants its
// `user_data` is valid and the handler callable from any thread.
unsafe impl Send for ArgumentSuggester {}
unsafe impl Sync for ArgumentSuggester {}

/// A registered custom provider (B5c). The host wraps `request_fn` in a
/// [`PluggableProvider`](crate::PluggableProvider) impl of `rpi_ai::Provider`;
/// its `stream_simple` drives `request_fn` on `spawn_blocking` (the sync fn
/// can't own a chunked stream), reads the **plugin-owned** `out` JSON (a full
/// assistant message), reclaims it via `plugin_free_string`, parses it to an
/// [`AssistantMessage`](rpi_ai::types::AssistantMessage), and emits it as one
/// terminal `Done` chunk (v1 one-shot, documented divergence from pi's async
/// streaming). `provider_id`/`base_url`/`api_style` carry the provider's
/// identity (copied from the borrowed `StbStringRef`s at registration); the fn
/// pointers + `user_data` live as long as the plugin (keepalive-mapped).
/// `user_data` is the plugin's opaque context, passed back on every
/// `request_fn` call.
///
/// `stream_fn` is the **streaming** capability ([`ProviderStreamRequestFn`],
/// registered through `register_streaming_provider`). When present the host
/// drives it instead of `request_fn`: the plugin emits per-chunk envelopes that
/// the host converts into `AssistantMessageEvent`s *as they arrive*, then the
/// same plugin-owned `out` message still supplies the terminal event. `None`
/// keeps the v1 one-shot behavior, so an existing plugin is unaffected.
///
/// That single signature also carries the cancellation protocol: the host always
/// passes a [`ProviderStreamControl`](rpi_plugin_sdk::ProviderStreamControl), and
/// whether the plugin polls it is the plugin's choice. There is deliberately no
/// separate "cancellable" registration — one method, and the caller decides.
///
/// SAFETY: the plugin warrants `request_fn`/`stream_fn` are callable from any
/// thread (the host calls them from a `spawn_blocking` pool thread) and
/// `user_data` is valid for the plugin's lifetime; the host never frees
/// `user_data`.
#[derive(Clone)]
pub struct RegisteredProvider {
    pub provider_id: String,
    pub base_url: String,
    pub api_style: String,
    pub request_fn: ProviderRequestFn,
    /// Streaming request fn (streaming providers only).
    pub stream_fn: Option<ProviderStreamRequestFn>,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}

/// A provider-owned OAuth implementation. `manifest_json` is validated JSON
/// copied from the plugin; the callback receives action envelopes such as
/// `{\"action\":\"begin\"}` and returns plugin-owned JSON.
#[derive(Clone)]
pub struct RegisteredOAuthProvider {
    /// The owning extension display name, used to scope credentials and
    /// diagnostics. This is host-owned metadata and is not supplied by the
    /// plugin.
    pub plugin: String,
    pub manifest_json: String,
    /// Legacy action callback. Used only when `control_fn` is `None`.
    pub request_fn: OAuthRequestFn,
    /// Cancellable action callback (registered through
    /// `register_oauth_provider_cancellable`). When present the host calls it
    /// instead of `request_fn`, with a control that reflects cancellation.
    pub control_fn: Option<OAuthRequestControlFn>,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: as for RegisteredProvider, the plugin must keep its opaque context
// live and make request_fn safe to call from any host thread.
unsafe impl Send for RegisteredOAuthProvider {}
unsafe impl Sync for RegisteredOAuthProvider {}
// SAFETY: fn pointers + owned `String`s + an opaque plugin pointer the plugin
// warrants is thread-safe; the host never frees `user_data`.
unsafe impl Send for RegisteredProvider {}
unsafe impl Sync for RegisteredProvider {}

/// A one-shot image-generation provider registered through
/// `register_images_provider`. Keyed by API id (`api_style`); first registration
/// wins.
#[derive(Clone)]
pub struct RegisteredImagesProvider {
    pub api_style: String,
    pub request_fn: ImagesRequestFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}
// SAFETY: same as RegisteredProvider; the plugin keeps `user_data` live and its
// callback thread-safe across the mapping lifetime.
unsafe impl Send for RegisteredImagesProvider {}
unsafe impl Sync for RegisteredImagesProvider {}

/// A registered message/markdown/entry renderer (B5c). The interactive TUI
/// consumes all three kinds through the JSON component adapter. `render_fn` produces a
/// **plugin-owned** `out` [`StbString`] the host reclaims via
/// `plugin_free_string`; `user_data` is passed back on every render call. `name`
/// is copied from the borrowed `StbStringRef` at registration.
///
/// SAFETY: same as [`RegisteredProvider`].
#[derive(Clone)]
pub struct RegisteredRenderer {
    pub name: String,
    pub kind: RegisteredRendererKind,
    pub render_fn: RenderFn,
    pub plugin_free_string: FreeStringFn,
    pub user_data: *mut std::ffi::c_void,
}

/// Which render path this renderer targets — mirrors the three distinct
/// `register_*` slots (`register_message_renderer` /
/// `register_markdown_transformer` / `register_entry_renderer`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RegisteredRendererKind {
    Message,
    Markdown,
    Entry,
}
// SAFETY: same as [`RegisteredProvider`] — fn pointers + owned `String` + an
// opaque plugin pointer the plugin warrants is thread-safe.
unsafe impl Send for RegisteredRenderer {}
unsafe impl Sync for RegisteredRenderer {}

/// One flat registration record, for iteration/diagnostics. Built on demand
/// from the typed vecs in [`RegistrySnapshot`].
#[derive(Clone)]
pub enum RegistryEntry {
    Tool(ExtensionTool),
    Command(RegisteredCommand),
    Flag(RegisteredFlag),
}

// ---------------------------------------------------------------------------
// P2 — plugin declarations (priority + platforms)
// ---------------------------------------------------------------------------

/// Default dispatch priority for a plugin that declares none. Handlers run
/// smallest-priority-first; ties break by registration order.
pub const DEFAULT_PRIORITY: i32 = 100;

/// The host platform, as matched against a plugin's declared `platforms`.
/// Platform set used by extension capability declarations.
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "linux") {
        // Termux reports `target_os = "android"` above; a plain Linux is here.
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "unknown"
    }
}

/// Whether a handler with the given declared `platforms` should run on this
/// host. Empty `platforms` = all platforms; a non-empty list requires the host
/// platform to be present (`"all"` is accepted as a wildcard).
pub fn platform_allows(platforms: &[String]) -> bool {
    if platforms.is_empty() {
        return true;
    }
    let here = current_platform();
    platforms
        .iter()
        .any(|p| p.eq_ignore_ascii_case("all") || p.eq_ignore_ascii_case(here))
}

// ---------------------------------------------------------------------------
// ExtensionRegistry — accumulated during register, then snapshotted
// ---------------------------------------------------------------------------

/// Accumulates registrations from one or more plugins' `rpi_plugin_register`
/// calls. Held by [`HostApi`](crate::HostApi) during register; the host then
/// [`take_registry`](crate::HostApi::take_registry) and builds a snapshot.
///
/// Merge semantics mirror pi: **first-registration-wins** on tool/command name
/// collision (a later registration for an existing name is dropped, not an
/// overwrite). Event handlers accumulate (multiple per tag — fan-out).
pub struct ExtensionRegistry {
    pub(crate) live_command_handlers: usize,
    pub(crate) plugin_events: Vec<(String, bool)>,
    pub(crate) services: Vec<(String, u32, bool)>,
    pub(crate) lazy_tools: bool,
    /// Set by the loader only. A late registration cannot renegotiate stdio.
    pub(crate) deferred_registration: bool,
    tools: Vec<ExtensionTool>,
    commands: Vec<RegisteredCommand>,
    flags: Vec<RegisteredFlag>,
    /// Keyboard shortcuts declared by plugins (first-wins by `key`). Recorded
    /// so the TUI can route a key press/release to the owning plugin's `Input`
    /// event handler instead of consuming it as editor text.
    shortcuts: Vec<RegisteredShortcut>,
    /// `handlers[tag as usize]` — all handlers subscribed to that tag.
    handlers: [Vec<RegisteredHandler>; EVENT_TAG_COUNT],
    /// `resources_discover` handlers (B5b). Fan-out on discovery, in registration
    /// order. Unlike event handlers (which key off a tag in a fixed array), these
    /// are a single flat list — `resources_discover` has its own out-param
    /// signature and is never dispatched through the fire-and-forget event path.
    resources_discover: Vec<ResourcesDiscoverHandler>,
    /// `before_agent_start` system-prompt transformers. A flat list for the same
    /// reason as `resources_discover`: this is an out-param handler (the plugin
    /// returns the prompt to install), not a fire-and-forget event subscription,
    /// so it is not indexed by a tag. Chained in registration order.
    before_agent_start: Vec<BeforeAgentStartHandler>,
    before_provider_headers: Vec<BeforeProviderHeadersHandler>,
    pub(crate) execution_hooks: Vec<(String, JsonTransformHandler)>,
    pub(crate) tool_hooks: Vec<crate::execution_hook::ToolHook>,
    /// `tool_result` transforms, chained in registration order.
    tool_result: Vec<ToolResultHandler>,
    /// Autocomplete providers registered by plugins (pi's
    /// `ui.addAutocompleteProvider`). Consulted ahead of the built-in
    /// file/slash providers, in registration order.
    autocomplete: Vec<RegisteredAutocompleteProvider>,
    /// Extension argument suggesters for the TUI autocomplete pipeline. Keyed
    /// by the command token (`/msg`) so the TUI asks exactly the plugin that
    /// registered the command. A bare list mirrors `tool_result`: the TUI
    /// resolves the matching suggester by command name at call time.
    argument_suggesters: Vec<ArgumentSuggester>,
    /// Registered custom providers (B5c). The host wraps each in a
    /// [`PluggableProvider`](crate::PluggableProvider). First-registration-wins on
    /// `provider_id`.
    providers: Vec<RegisteredProvider>,
    images_providers: Vec<RegisteredImagesProvider>,
    provider_manifests: std::collections::BTreeMap<String, ProviderManifest>,
    provider_env_names: std::collections::BTreeMap<String, Vec<String>>,
    /// Provider-owned OAuth implementations. First-registration-wins on the
    /// manifest `id` field.
    oauth_providers: Vec<RegisteredOAuthProvider>,
    /// Registered renderers (B5c), split by kind at registration. First-wins on
    /// `(kind, name)`. The host records these now; TUI consumption is B5e.
    renderers: Vec<RegisteredRenderer>,
    /// P2: the registering plugin's declared dispatch priority. Stamped onto
    /// every handler it registers; a later `declare` also retro-updates them.
    priority: i32,
    /// P2: the registering plugin's declared platforms (empty = all).
    platforms: Vec<String>,
    /// A plugin's `{"ownsStdio":true}` claim: this host process's stdin/stdout
    /// belong to the plugin (an ACP/MCP-style stdio server), so the host must
    /// defer `read_piped_stdin` until after extension load and run the headless
    /// `Rpc` lifecycle instead of Print/TUI. Monotonic across `absorb` (any
    /// claiming plugin projects `true`). The scoped ActionBridge arbitrates
    /// exclusivity before registries are merged. Default `false`.
    owns_stdio: bool,
    ephemeral_stdio_session: bool,
    /// Shared staleness flag. `true` while the session owning this registry is
    /// active; set `false` on swap/`/reload`. Tool/event dispatch checks it.
    active: Arc<AtomicBool>,
}

impl Default for ExtensionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionRegistry {
    /// Build an empty, active registry.
    pub fn new() -> Self {
        let handlers: [Vec<RegisteredHandler>; EVENT_TAG_COUNT] =
            std::array::from_fn(|_| Vec::new());
        Self {
            plugin_events: Vec::new(),
            live_command_handlers: 0,
            services: Vec::new(),
            lazy_tools: false,
            deferred_registration: false,
            tools: Vec::new(),
            commands: Vec::new(),
            flags: Vec::new(),
            shortcuts: Vec::new(),
            handlers,
            resources_discover: Vec::new(),
            before_agent_start: Vec::new(),
            before_provider_headers: Vec::new(),
            execution_hooks: Vec::new(),
            tool_hooks: Vec::new(),
            tool_result: Vec::new(),
            autocomplete: Vec::new(),
            argument_suggesters: Vec::new(),
            providers: Vec::new(),
            images_providers: Vec::new(),
            provider_manifests: std::collections::BTreeMap::new(),
            provider_env_names: Default::default(),
            oauth_providers: Vec::new(),
            renderers: Vec::new(),
            priority: DEFAULT_PRIORITY,
            platforms: Vec::new(),
            owns_stdio: false,
            ephemeral_stdio_session: false,
            active: Arc::new(AtomicBool::new(true)),
        }
    }

    pub(crate) fn registered_tools(&self) -> &[ExtensionTool] {
        &self.tools
    }

    /// Returns `false` when inserted. Duplicate names and invalid output
    /// schemas leave the existing registry unchanged and return `true`.
    pub fn register_tool(&mut self, tool: Tool, handle: PluginToolHandle) -> bool {
        ExtensionTool::try_new(tool, handle).map_or(true, |tool| self.register_definition(tool))
    }

    pub(crate) fn register_definition(&mut self, tool: ExtensionTool) -> bool {
        if self
            .tools
            .iter()
            .any(|existing| existing.tool.name == tool.tool.name)
        {
            // First-wins: keep the prior, drop the new handle. We must destroy
            // the dropped handle's allocation? No — `handle` is just fn pointers
            // + a FreeStringFn (all Copy, no allocation). Dropping it is a no-op.
            // A real per-tool plugin allocation only exists after `execute`
            // produces a StepHandle; we never call execute for a dropped
            // registration, so nothing to free.
            return true;
        }
        self.tools.push(tool);
        false
    }

    /// Attach prompt metadata only to a tool in this plugin-local registry.
    /// Metadata follows the tool through first-wins merge and snapshot/reload.
    pub fn register_tool_prompt(&mut self, name: &str, prompt: ToolPromptMetadata) -> bool {
        let Some(tool) = self.tools.iter_mut().find(|tool| tool.tool.name == name) else {
            return false;
        };
        tool.prompt = prompt.normalized();
        true
    }

    /// Register a slash command (first-wins by name). `true` if a prior was kept.
    pub fn register_command(
        &mut self,
        name: String,
        description: String,
        handler: CommandHandlerFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        if self.commands.iter().any(|c| c.name == name) {
            return true;
        }
        self.commands.push(RegisteredCommand {
            name,
            description,
            handler,
            user_data,
            completions: None,
        });
        false
    }

    /// Attach argument completions to a command this plugin registered.
    ///
    /// Attaches to the command already in the registry, so it never creates a
    /// command that does not exist. Returns `false` when no command of that
    /// name is registered (including the case where a different plugin won the
    /// name first-wins, whose command therefore has no such callback).
    pub fn set_command_completions(
        &mut self,
        name: &str,
        handler: CommandArgumentCompletionFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        let Some(command) = self.commands.iter_mut().find(|c| c.name == name) else {
            return false;
        };
        command.completions = Some(RegisteredCommandCompletions {
            handler,
            plugin_free_string,
            user_data,
        });
        true
    }

    /// Register an autocomplete provider for the editor (append order).
    pub fn register_autocomplete_provider(
        &mut self,
        handler: AutocompleteProviderFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) {
        self.autocomplete.push(RegisteredAutocompleteProvider {
            handler,
            plugin_free_string,
            user_data,
        });
    }

    /// Autocomplete providers in registration order (empty when no plugin
    /// registered one — the TUI then keeps its built-in providers only).
    pub fn autocomplete_providers(&self) -> &[RegisteredAutocompleteProvider] {
        &self.autocomplete
    }

    /// Register a CLI flag (first-wins by name). Returns `true` when an
    /// earlier extension already declared the same flag.
    pub fn register_flag(&mut self, name: String, description: String) -> bool {
        if self.flags.iter().any(|flag| flag.name == name) {
            return true;
        }
        self.flags.push(RegisteredFlag { name, description });
        false
    }

    /// Declare a keyboard shortcut (first-wins by `key`). Returns `true` when an
    /// earlier extension already claimed the same key.
    ///
    /// Recording a shortcut does **not** bind the key to a callback: the owning
    /// plugin receives presses/releases through its `Input` event handler and
    /// decides what to do. The host uses this list only to know which keys are
    /// claimed, so it can route them to extensions instead of the editor.
    pub fn register_shortcut(&mut self, plugin: String, key: String, description: String) -> bool {
        if self.shortcuts.iter().any(|s| s.key == key) {
            return true;
        }
        self.shortcuts.push(RegisteredShortcut {
            key,
            description,
            plugin,
        });
        false
    }

    /// Subscribe a handler to `tag`. Multiple handlers per tag are kept
    /// (fan-out on dispatch). Always inserts; returns `false`. `plugin` is the
    /// owning extension's display name (host-side only, for diagnostics).
    pub fn register_event_handler(
        &mut self,
        plugin: String,
        tag: EventTag,
        handler: EventHandlerFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        let idx = tag as usize;
        if idx < EVENT_TAG_COUNT {
            // Stamp the registering plugin's current declaration (P2). A plugin
            // typically declares BEFORE registering handlers; `apply_declaration`
            // also retro-updates any handler registered before the declare call.
            self.handlers[idx].push(RegisteredHandler {
                plugin,
                priority: self.priority,
                platforms: self.platforms.clone(),
                ephemeral_stdio_owner: self.ephemeral_stdio_session,
                handler,
                user_data,
            });
        }
        false
    }

    /// Apply a plugin's declaration parsed from the unified C ABI `declare` JSON
    /// (`{"priority":60,"platforms":["linux","macos"]}`). Unknown keys are
    /// ignored; malformed values leave the corresponding field unchanged.
    /// Retro-updates any handlers already registered (so declare order doesn't
    /// matter). Returns the number of fields applied.
    pub fn apply_declaration(
        &mut self,
        priority: Option<i32>,
        platforms: Option<Vec<String>>,
    ) -> usize {
        let mut applied = 0;
        if let Some(priority) = priority {
            self.priority = priority;
            for tag_handlers in self.handlers.iter_mut() {
                for h in tag_handlers.iter_mut() {
                    h.priority = priority;
                }
            }
            applied += 1;
        }
        if let Some(platforms) = platforms {
            self.platforms = platforms.clone();
            for tag_handlers in self.handlers.iter_mut() {
                for h in tag_handlers.iter_mut() {
                    h.platforms = platforms.clone();
                }
            }
            applied += 1;
        }
        applied
    }

    /// Parse a v3 `declare` JSON payload and apply it (P2). Recognised keys:
    /// `priority` (integer), `platforms` (array of strings) and `ownsStdio`
    /// (boolean; see [`ExtensionRegistry::declared_owns_stdio`]). Returns `true`
    /// if the payload parsed as JSON (even with no recognised keys), `false` on
    /// a parse error.
    pub fn apply_declaration_json(&mut self, json: &str) -> bool {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
            return false;
        };
        if let Some(providers) = value.get("providers") {
            // Keep the public manifest field source-compatible. The registration
            // owns the full ordered list, including across live catalog updates.
            let Some(entries) = providers.as_array() else {
                return false;
            };
            let mut manifests = Vec::new();
            for mut entry in entries.iter().cloned() {
                let mut names = Vec::new();
                if let Some(value) = entry.get_mut("apiKeyEnv").filter(|v| v.is_array()) {
                    let Ok(list) = serde_json::from_value::<Vec<String>>(value.take()) else {
                        return false;
                    };
                    if list.is_empty()
                        || list.len() > 32
                        || list.iter().any(|n| {
                            n.is_empty()
                                || n.len() > 256
                                || n.contains('=')
                                || n.contains(char::is_control)
                        })
                    {
                        return false;
                    }
                    *value = serde_json::Value::String(list[0].clone());
                    names = list;
                }
                let Ok(manifest) = serde_json::from_value::<ProviderManifest>(entry) else {
                    return false;
                };
                manifests.push((manifest, names));
            }
            if manifests.iter().any(|(manifest, _)| {
                manifest.id.trim().is_empty()
                    || manifest
                        .models
                        .iter()
                        .any(|model| model.id.trim().is_empty() || model.provider != manifest.id)
            }) {
                return false;
            }
            for (manifest, names) in manifests {
                self.provider_env_names.insert(manifest.id.clone(), names);
                self.provider_manifests
                    .insert(manifest.id.clone(), manifest);
            }
        }
        let priority = value
            .get("priority")
            .and_then(|v| v.as_i64())
            .map(|v| v as i32);
        let platforms = value
            .get("platforms")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect::<Vec<String>>()
            });
        if value.get("ownsStdio").and_then(|v| v.as_bool()) == Some(true) {
            self.record_stdio_claim();
            if value["stdioSession"].as_str() == Some("ephemeral") {
                self.ephemeral_stdio_session = true;
                for handler in self.handlers.iter_mut().flatten() {
                    handler.ephemeral_stdio_owner = true;
                }
            }
        }
        if let Some(lazy) = value.get("lazyTools").and_then(|v| v.as_bool()) {
            self.lazy_tools = lazy;
        }
        self.apply_declaration(priority, platforms);
        true
    }

    /// Register a `resources_discover` handler (B5b). Multiple handlers are kept
    /// (fan-out on discovery, registration order). Always inserts; returns `false`.
    pub fn register_resources_discover(
        &mut self,
        handler: ResourcesDiscoverFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        self.resources_discover.push(ResourcesDiscoverHandler {
            handler,
            plugin_free_string,
            user_data,
        });
        false
    }

    /// Register a `before_agent_start` system-prompt transformer. Multiple
    /// handlers are kept (chained in registration order: each sees the prompt the
    /// previous one returned, mirroring pi `runner.ts:1329-1347`). Always
    /// inserts; returns `false`.
    pub fn register_before_agent_start(
        &mut self,
        handler: BeforeAgentStartFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        self.before_agent_start.push(BeforeAgentStartHandler {
            handler,
            plugin_free_string,
            user_data,
        });
        false
    }

    pub fn register_before_provider_headers(
        &mut self,
        handler: rpi_plugin_sdk::BeforeProviderHeadersFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) {
        self.before_provider_headers
            .push(BeforeProviderHeadersHandler {
                handler,
                plugin_free_string,
                user_data,
            });
    }

    /// Register a `tool_result` transform. Multiple handlers are kept and
    /// chained in registration order. Always inserts; returns `false`.
    pub fn register_tool_result(
        &mut self,
        handler: ToolResultFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        self.tool_result.push(ToolResultHandler {
            handler,
            plugin_free_string,
            user_data,
        });
        false
    }

    /// Register an argument suggester for `command` (token without the slash).
    /// Last-registration-wins per command token: re-registering `/msg`
    /// replaces the previous suggester (mirrors command re-registration).
    /// Returns `true` if a prior suggester for the same command was replaced.
    pub fn register_argument_suggester(
        &mut self,
        command: &str,
        handler: ArgumentSuggesterFn,
        plugin_free_string: FreeStringFn,
        user_data: *mut std::ffi::c_void,
    ) -> bool {
        let command = command.trim_start_matches('/').to_ascii_lowercase();
        let prior = self
            .argument_suggesters
            .iter()
            .position(|s| s.command == command);
        let replaced = prior.is_some();
        if let Some(index) = prior {
            self.argument_suggesters[index] = ArgumentSuggester {
                command,
                handler,
                plugin_free_string,
                user_data,
            };
        } else {
            self.argument_suggesters.push(ArgumentSuggester {
                command,
                handler,
                plugin_free_string,
                user_data,
            });
        }
        replaced
    }

    /// The suggester registered for `command` (token without the slash), if any.
    pub fn argument_suggester(&self, command: &str) -> Option<&ArgumentSuggester> {
        let command = command.trim_start_matches('/').to_ascii_lowercase();
        self.argument_suggesters
            .iter()
            .find(|s| s.command == command)
    }

    pub(crate) fn provider_ids(&self) -> Vec<String> {
        self.providers
            .iter()
            .map(|provider| provider.provider_id.clone())
            .collect()
    }

    /// Register a custom provider (B5c). First-registration-wins per
    /// `(provider_id, api_style)` pair (a later duplicate is dropped, mirroring
    /// tool/command first-wins). One provider id may register distinct wire APIs
    /// as separate routes. Returns `true` if a prior provider for the same pair
    /// was kept.
    pub fn register_provider(&mut self, provider: RegisteredProvider) -> bool {
        if self
            .providers
            .iter()
            .any(|p| p.provider_id == provider.provider_id && p.api_style == provider.api_style)
        {
            return true;
        }
        self.providers.push(provider);
        false
    }

    /// Register an image-generation API provider keyed by API id. First
    /// registration for one id wins; returns `true` when a prior record stayed.
    pub fn register_images_provider(&mut self, provider: RegisteredImagesProvider) -> bool {
        if self
            .images_providers
            .iter()
            .any(|existing| existing.api_style == provider.api_style)
        {
            return true;
        }
        self.images_providers.push(provider);
        false
    }

    /// Register the **streaming** form of a custom provider (see
    /// [`RegisteredProvider::stream_fn`]).
    ///
    /// Differs from [`register_provider`](Self::register_provider) in one way:
    /// upgrading a `(provider_id, api_style)` pair that already has a **one-shot**
    /// registration replaces it instead of being dropped, because streaming is a
    /// strict superset of the one-shot contract — losing the upgrade to
    /// first-wins would silently keep the plugin on the non-streaming path. A
    /// registration that arrives when the same pair already has a **streaming**
    /// fn is still dropped (first streaming registration wins). Other API styles
    /// for the same provider id coexist as separate routes. Returns `true` when
    /// an existing streaming provider was kept.
    pub fn register_streaming_provider(&mut self, provider: RegisteredProvider) -> bool {
        debug_assert!(
            provider.stream_fn.is_some(),
            "register_streaming_provider requires stream_fn; use register_provider otherwise"
        );
        if let Some(existing) = self
            .providers
            .iter_mut()
            .find(|p| p.provider_id == provider.provider_id && p.api_style == provider.api_style)
        {
            if existing.stream_fn.is_some() {
                // Two streaming registrations for one pair: first wins, like
                // every other registrar in this registry.
                return true;
            }
            // One-shot → streaming upgrade. Keep the record's slot (and its
            // position) but adopt the richer capability + any identity the
            // plugin re-sent.
            existing.stream_fn = provider.stream_fn;
            existing.request_fn = provider.request_fn;
            existing.base_url = provider.base_url;
            existing.plugin_free_string = provider.plugin_free_string;
            existing.user_data = provider.user_data;
            return false;
        }
        self.providers.push(provider);
        false
    }

    /// Register a provider-owned OAuth implementation. The manifest must be a
    /// JSON object with a non-empty string `id`; malformed manifests are
    /// rejected. Returns `true` when an existing provider won.
    pub fn register_oauth_provider(&mut self, provider: RegisteredOAuthProvider) -> bool {
        let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&provider.manifest_json)
        else {
            return true;
        };
        let Some(id) = manifest.get("id").and_then(serde_json::Value::as_str) else {
            return true;
        };
        if id.trim().is_empty()
            || self.oauth_providers.iter().any(|p| {
                serde_json::from_str::<serde_json::Value>(&p.manifest_json)
                    .ok()
                    .and_then(|v| {
                        v.get("id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .as_deref()
                    == Some(id)
            })
        {
            return true;
        }
        self.oauth_providers.push(provider);
        false
    }

    /// Register a renderer (B5c — message/markdown/entry). First-wins on
    /// `(kind, name)`. Returns `true` if a prior renderer of the same kind+name
    /// was kept.
    pub fn register_renderer(&mut self, renderer: RegisteredRenderer) -> bool {
        if self
            .renderers
            .iter()
            .any(|r| r.kind == renderer.kind && r.name == renderer.name)
        {
            return true;
        }
        self.renderers.push(renderer);
        false
    }

    /// Build a snapshot the host session keeps. The registry's `active` flag is
    /// shared (Arc) so a later `invalidate` on the registry also invalidates the
    /// snapshot — important for cross-session staleness.
    pub fn snapshot(&self) -> RegistrySnapshot {
        // P2: dispatch order is priority-first (smaller first). `sort_by_key` is
        // stable, so equal priorities keep registration order (the prior
        // contract). Sorting per tag here means every snapshot — including the
        // merged session snapshot built via `absorb` — is pre-ordered.
        let mut handlers = self.handlers.clone();
        for tag_handlers in handlers.iter_mut() {
            tag_handlers.sort_by_key(|h| h.priority);
        }
        RegistrySnapshot {
            live_commands: Default::default(),
            live_provider_catalogs: std::sync::RwLock::new(Vec::new()),
            tools: self.tools.clone(),
            commands: self.commands.clone(),
            flags: self.flags.clone(),
            shortcuts: self.shortcuts.clone(),
            handlers,
            resources_discover: self.resources_discover.clone(),
            before_agent_start: self.before_agent_start.clone(),
            before_provider_headers: self.before_provider_headers.clone(),
            execution_hooks: self.execution_hooks.clone(),
            tool_hooks: self.tool_hooks.clone(),
            discovery_grants: Default::default(),
            loadout_grants: Default::default(),
            outcome_grants: Default::default(),
            boundary_grants: Default::default(),
            input_edit_grants: Default::default(),
            generated_edit_grants: Default::default(),
            tool_result: self.tool_result.clone(),
            autocomplete: self.autocomplete.clone(),
            argument_suggesters: self.argument_suggesters.clone(),
            providers: self.providers.clone(),
            images_providers: self.images_providers.clone(),
            provider_manifests: self.provider_manifests.clone(),
            provider_env_names: self.provider_env_names.clone(),
            oauth_providers: self.oauth_providers.clone(),
            renderers: self.renderers.clone(),
            owns_stdio: self.owns_stdio,
            ephemeral_stdio_session: self.ephemeral_stdio_session,
            active: Arc::clone(&self.active),
        }
    }

    /// Mark this registry (and any snapshot sharing its flag) as stale.
    pub fn invalidate(&self) {
        self.active.store(false, Ordering::SeqCst);
    }

    /// Whether this registry is still active (not invalidated).
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    /// P2: the plugin's declared dispatch priority (default [`DEFAULT_PRIORITY`]).
    pub fn declared_priority(&self) -> i32 {
        self.priority
    }

    /// P2: the plugin's declared platforms (empty = all).
    pub fn declared_platforms(&self) -> &[String] {
        &self.platforms
    }

    pub(crate) fn record_stdio_claim(&mut self) {
        self.owns_stdio = true;
    }

    /// Whether this plugin claimed ownership of the host process's stdio
    /// (`declare {"ownsStdio":true}`). Default `false`.
    pub fn declared_owns_stdio(&self) -> bool {
        self.owns_stdio
    }

    /// Absorb another registry's registrations into this one, first-wins on
    /// name (tools/commands) and appending (event handlers). Used by
    /// [`load_dir`](crate::loader::load_dir)/`merge_registries` to fold
    /// per-plugin registries into one session registry in load order. Consumes
    /// `other` (its `active` flag is discarded — the session registry's flag
    /// wins, since it owns session lifetime).
    pub(crate) fn absorb(&mut self, mut other: ExtensionRegistry) {
        for t in other.tools.drain(..) {
            if self.tools.iter().any(|x| x.tool.name == t.tool.name) {
                // first-wins: keep the prior, discard the new. Nothing to free
                // (handle is fn pointers). Emit no diagnostic here — the loader
                // may surface collisions if desired; v1 silent first-wins.
                continue;
            }
            self.tools.push(t);
        }
        for c in other.commands.drain(..) {
            if self.commands.iter().any(|x| x.name == c.name) {
                continue;
            }
            self.commands.push(c);
        }
        for flag in other.flags.drain(..) {
            if self.flags.iter().any(|existing| existing.name == flag.name) {
                continue;
            }
            self.flags.push(flag);
        }
        for shortcut in other.shortcuts.drain(..) {
            if self
                .shortcuts
                .iter()
                .any(|existing| existing.key == shortcut.key)
            {
                continue;
            }
            self.shortcuts.push(shortcut);
        }
        for (tag_idx, handlers) in other.handlers.iter_mut().enumerate() {
            self.handlers[tag_idx].append(handlers);
        }
        self.resources_discover
            .append(&mut other.resources_discover);
        self.before_agent_start
            .append(&mut other.before_agent_start);
        self.before_provider_headers
            .append(&mut other.before_provider_headers);
        self.execution_hooks.append(&mut other.execution_hooks);
        self.tool_hooks.append(&mut other.tool_hooks);
        self.plugin_events.append(&mut other.plugin_events);
        self.live_command_handlers += other.live_command_handlers;
        self.services.append(&mut other.services);
        self.tool_result.append(&mut other.tool_result);
        self.autocomplete.append(&mut other.autocomplete);
        for suggester in other.argument_suggesters.drain(..) {
            if let Some(existing) = self
                .argument_suggesters
                .iter()
                .position(|s| s.command == suggester.command)
            {
                self.argument_suggesters[existing] = suggester;
            } else {
                self.argument_suggesters.push(suggester);
            }
        }
        // The first library to register a provider id owns it: that library
        // may contribute several wire-API routes, but later libraries cannot
        // add routes to the id or bind their own policy to its callback.
        let owned: std::collections::BTreeSet<String> = self
            .providers
            .iter()
            .map(|provider| provider.provider_id.clone())
            .collect();
        let mut adopted = std::collections::BTreeSet::new();
        for p in other.providers.drain(..) {
            if owned.contains(&p.provider_id) {
                continue;
            }
            if adopted.insert(p.provider_id.clone()) {
                // Only the owning library's declaration describes this id; an
                // earlier library's unbound declaration must not bind to it.
                self.provider_env_names.remove(&p.provider_id);
                if let Some(names) = other.provider_env_names.remove(&p.provider_id) {
                    self.provider_env_names.insert(p.provider_id.clone(), names);
                }
                match other.provider_manifests.remove(&p.provider_id) {
                    Some(manifest) => {
                        self.provider_manifests
                            .insert(p.provider_id.clone(), manifest);
                    }
                    None => {
                        self.provider_manifests.remove(&p.provider_id);
                    }
                }
            }
            self.providers.push(p);
        }
        for image_provider in other.images_providers.drain(..) {
            if self
                .images_providers
                .iter()
                .any(|existing| existing.api_style == image_provider.api_style)
            {
                continue;
            }
            self.images_providers.push(image_provider);
        }
        for oauth in other.oauth_providers.drain(..) {
            if self.oauth_providers.iter().any(|existing| {
                let existing_id =
                    serde_json::from_str::<serde_json::Value>(&existing.manifest_json)
                        .ok()
                        .and_then(|value| {
                            value
                                .get("id")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned)
                        });
                let oauth_id = serde_json::from_str::<serde_json::Value>(&oauth.manifest_json)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    });
                existing_id.is_some() && existing_id == oauth_id
            }) {
                continue;
            }
            self.oauth_providers.push(oauth);
        }
        for r in other.renderers.drain(..) {
            if self
                .renderers
                .iter()
                .any(|x| x.kind == r.kind && x.name == r.name)
            {
                continue;
            }
            self.renderers.push(r);
        }
        // stdio ownership is a claim: any claiming plugin makes the merged
        // session own stdio. The live bridge has already checked the exclusive
        // owner; this flag projects that claim into the immutable snapshot.
        self.owns_stdio |= other.owns_stdio;
        self.ephemeral_stdio_session |= other.ephemeral_stdio_session;
    }
}

// ---------------------------------------------------------------------------
// RegistrySnapshot — the host session's immutable view
// ---------------------------------------------------------------------------

/// An immutable snapshot of an [`ExtensionRegistry`] the host session keeps for
/// its lifetime. Tools are wrapped in [`ExtensionTool`] so the host can build
/// [`PluginToolAdapter`](crate::PluginToolAdapter)s; event handlers are grouped
/// by tag for the [`ExtensionEmitter`](crate::ExtensionEmitter) to fan out.
///
/// The `active` flag is shared with the source registry, so invalidating the
/// registry (on session swap) invalidates this snapshot too.
pub struct RegistrySnapshot {
    pub(crate) live_commands: Arc<crate::live_commands::Table>,
    pub(crate) loadout_grants: std::sync::OnceLock<crate::execution_hook::ToolRoutes>,
    pub(crate) discovery_grants: std::sync::OnceLock<crate::execution_hook::ToolRoutes>,
    pub(crate) outcome_grants: std::sync::OnceLock<crate::execution_hook::OutcomeGrants>,
    live_provider_catalogs:
        std::sync::RwLock<Vec<Arc<crate::live_provider_catalog::LiveProviderCatalogTable>>>,
    pub(crate) boundary_grants: std::sync::OnceLock<crate::execution_hook::BoundaryGrants>,
    pub(crate) input_edit_grants: std::sync::OnceLock<crate::execution_hook::MessageEditGrants>,
    pub(crate) generated_edit_grants: std::sync::OnceLock<crate::execution_hook::MessageEditGrants>,
    tools: Vec<ExtensionTool>,
    commands: Vec<RegisteredCommand>,
    flags: Vec<RegisteredFlag>,
    shortcuts: Vec<RegisteredShortcut>,
    handlers: [Vec<RegisteredHandler>; EVENT_TAG_COUNT],
    resources_discover: Vec<ResourcesDiscoverHandler>,
    before_agent_start: Vec<BeforeAgentStartHandler>,
    before_provider_headers: Vec<BeforeProviderHeadersHandler>,
    pub(crate) execution_hooks: Vec<(String, JsonTransformHandler)>,
    pub(crate) tool_hooks: Vec<crate::execution_hook::ToolHook>,
    tool_result: Vec<ToolResultHandler>,
    autocomplete: Vec<RegisteredAutocompleteProvider>,
    argument_suggesters: Vec<ArgumentSuggester>,
    providers: Vec<RegisteredProvider>,
    images_providers: Vec<RegisteredImagesProvider>,
    provider_manifests: std::collections::BTreeMap<String, ProviderManifest>,
    provider_env_names: std::collections::BTreeMap<String, Vec<String>>,
    oauth_providers: Vec<RegisteredOAuthProvider>,
    renderers: Vec<RegisteredRenderer>,
    /// A plugin's `{"ownsStdio":true}` claim (merged OR across plugins). The
    /// host reads this after `load_session` to defer `read_piped_stdin` and run
    /// the headless `Rpc` lifecycle. See [`ExtensionRegistry::declared_owns_stdio`].
    owns_stdio: bool,
    ephemeral_stdio_session: bool,
    active: Arc<AtomicBool>,
}

impl RegistrySnapshot {
    pub(crate) fn suggester_names(&self) -> impl Iterator<Item = &String> {
        self.argument_suggesters.iter().map(|s| &s.command)
    }

    /// The extension tools (schema + handle), insertion order.
    pub fn tools(&self) -> &[ExtensionTool] {
        &self.tools
    }

    /// Consume the snapshot into the owned tool list (for building adapters).
    pub fn into_tools(self) -> Vec<ExtensionTool> {
        self.tools
    }

    /// The registered slash commands.
    pub fn commands(&self) -> &[RegisteredCommand] {
        &self.commands
    }

    /// The argument suggester registered for `command` (token without the
    /// slash), if any. The TUI asks exactly the plugin that registered the
    /// command; a snapshot holds at most one suggester per token (absorb is
    /// last-wins).
    pub fn argument_suggester(&self, command: &str) -> Option<&ArgumentSuggester> {
        let command = command.trim_start_matches('/').to_ascii_lowercase();
        self.argument_suggesters
            .iter()
            .find(|s| s.command == command)
    }

    /// The registered CLI flags, insertion order.
    pub fn flags(&self) -> &[RegisteredFlag] {
        &self.flags
    }

    /// Whether any loaded plugin claimed ownership of the host process's stdio
    /// (`declare {"ownsStdio":true}`). The host uses this to defer
    /// `read_piped_stdin` and run the headless `Rpc` lifecycle.
    pub fn ephemeral_stdio_session(&self) -> bool {
        self.owns_stdio && self.ephemeral_stdio_session
    }

    pub fn owns_stdio(&self) -> bool {
        self.owns_stdio
    }

    /// Keyboard shortcuts declared by extensions, insertion order.
    pub fn shortcuts(&self) -> &[RegisteredShortcut] {
        &self.shortcuts
    }

    /// Whether any extension has claimed `key` as a shortcut. Used by the TUI
    /// to route that key to extension `Input` events instead of the editor.
    pub fn has_shortcut(&self, key: &str) -> bool {
        self.shortcuts.iter().any(|s| s.key == key)
    }

    /// Handlers subscribed to `tag` (empty slice if none).
    pub fn handlers_for(&self, tag: EventTag) -> &[RegisteredHandler] {
        let idx = tag as usize;
        if idx < EVENT_TAG_COUNT {
            &self.handlers[idx]
        } else {
            &[]
        }
    }

    pub(crate) fn lifecycle_handlers_for(
        &self,
        tag: EventTag,
    ) -> impl Iterator<Item = &RegisteredHandler> {
        // The launcher owns stdio and has only a temporary session. Other
        // extensions receive these hooks from the actual session process.
        let owner_only = self.ephemeral_stdio_session()
            && matches!(
                tag,
                EventTag::BeforeTuiStart | EventTag::SessionStart | EventTag::SessionShutdown
            );
        self.handlers_for(tag)
            .iter()
            .filter(move |handler| !owner_only || handler.ephemeral_stdio_owner)
    }

    /// The `resources_discover` handlers, registration order (B5b). Empty when
    /// no plugin registered a discovery handler.
    pub fn resources_discover(&self) -> &[ResourcesDiscoverHandler] {
        &self.resources_discover
    }

    pub fn before_provider_headers(&self) -> &[BeforeProviderHeadersHandler] {
        &self.before_provider_headers
    }

    /// The `before_agent_start` system-prompt transformers, registration order.
    /// Empty when no plugin asked to transform the prompt — the common case, and
    /// the one callers treat as "leave the prompt alone".
    pub fn before_agent_start(&self) -> &[BeforeAgentStartHandler] {
        &self.before_agent_start
    }

    /// The `tool_result` transforms, registration order. Empty when no plugin
    /// registered one, in which case tools are not wrapped at all.
    pub fn tool_result(&self) -> &[ToolResultHandler] {
        &self.tool_result
    }

    /// The plugin autocomplete providers, registration order. The TUI stacks
    /// them ahead of its built-in file/slash providers; empty when no plugin
    /// asked to contribute candidates.
    pub fn autocomplete_providers(&self) -> &[RegisteredAutocompleteProvider] {
        &self.autocomplete
    }

    /// The registered custom providers (B5c), registration order. The host wraps
    /// each in a [`PluggableProvider`](crate::PluggableProvider). Empty when no
    /// plugin registered a provider.
    pub fn providers(&self) -> &[RegisteredProvider] {
        &self.providers
    }

    /// The registered image-generation API providers, insertion order.
    pub fn images_providers(&self) -> &[RegisteredImagesProvider] {
        &self.images_providers
    }

    /// Only declarations backed by a successfully registered provider are used.
    pub fn provider_manifest(&self, id: &str) -> Option<&ProviderManifest> {
        self.providers
            .iter()
            .any(|provider| provider.provider_id == id)
            .then(|| self.provider_manifests.get(id))
            .flatten()
    }

    /// Ordered fallback names for a registered provider. The legacy manifest
    /// retains the first name. No environment values enter the snapshot.
    pub fn provider_env_names(&self, id: &str) -> &[String] {
        let Some(manifest) = self.provider_manifest(id) else {
            return &[];
        };
        self.provider_env_names
            .get(id)
            .filter(|list| !list.is_empty())
            .map(Vec::as_slice)
            .unwrap_or_else(|| manifest.api_key_env.as_slice())
    }

    pub(crate) fn provider_manifests_map(
        &self,
    ) -> &std::collections::BTreeMap<String, ProviderManifest> {
        &self.provider_manifests
    }

    pub(crate) fn attach_live_provider_catalogs(
        &self,
        table: Arc<crate::live_provider_catalog::LiveProviderCatalogTable>,
    ) {
        self.live_provider_catalogs
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .push(table);
    }

    /// Effective manifest after applying any owner-published live catalog.
    pub fn effective_provider_manifest(&self, id: &str) -> Option<ProviderManifest> {
        let tables = self
            .live_provider_catalogs
            .read()
            .unwrap_or_else(|error| error.into_inner());
        for table in tables.iter() {
            if let Some(manifest) = table.manifest(id) {
                return Some(manifest);
            }
        }
        self.provider_manifest(id).cloned()
    }

    /// All registered renderers (B5c), registration order, across all three
    /// kinds.
    pub fn renderers(&self) -> &[RegisteredRenderer] {
        &self.renderers
    }

    /// OAuth providers registered by extensions, in registration order.
    pub fn oauth_providers(&self) -> &[RegisteredOAuthProvider] {
        &self.oauth_providers
    }

    /// Find an OAuth provider by its manifest `id`.
    pub fn oauth_provider(&self, provider_id: &str) -> Option<&RegisteredOAuthProvider> {
        self.oauth_providers.iter().find(|provider| {
            serde_json::from_str::<serde_json::Value>(&provider.manifest_json)
                .ok()
                .and_then(|value| {
                    value
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(|id| id == provider_id)
                })
                .unwrap_or(false)
        })
    }

    /// The registered renderers of a specific kind (B5c). The TUI dispatches
    /// message and entry renderers through the same JSON adapter used by the
    /// markdown transformer.
    pub fn renderers_of(&self, kind: RegisteredRendererKind) -> Vec<RegisteredRenderer> {
        self.renderers
            .iter()
            .filter(|r| r.kind == kind)
            .cloned()
            .collect()
    }

    /// A flat iterator of all registrations (tools + commands), for diagnostics.
    pub fn entries(&self) -> Vec<RegistryEntry> {
        let mut v: Vec<RegistryEntry> = Vec::new();
        for t in &self.tools {
            v.push(RegistryEntry::Tool(t.clone()));
        }
        for c in &self.commands {
            v.push(RegistryEntry::Command(c.clone()));
        }
        for flag in &self.flags {
            v.push(RegistryEntry::Flag(flag.clone()));
        }
        v
    }

    /// Whether this snapshot's session is still active.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    /// The shared active flag (for [`assert_active`]).
    pub fn active_flag(&self) -> &Arc<AtomicBool> {
        &self.active
    }
}

/// Staleness guard: `true` while the owning session is still active. Called
/// before dispatching an extension event or driving an extension tool so a
/// stale registry (from a swapped-out session) can't act. Mirrors pi's
/// `ExtensionRuntimeState` active check.
pub fn assert_active(active: &Arc<AtomicBool>) -> bool {
    active.load(Ordering::SeqCst)
}

/// Build an `AgentError` for a stale-registry access.
#[allow(dead_code)]
pub(crate) fn stale_error() -> AgentError {
    AgentError::State("extensions registry is stale (session swapped/reloaded)".into())
}

// Suppress unused-fn warning until B3 wires dispatch through the snapshot.
#[allow(dead_code)]
fn _ensure_handler_accessor_used(snap: &RegistrySnapshot) {
    let _ = snap.handlers_for(EventTag::MessageEnd);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_contract_parses_exposure_and_rejects_unknown_modes() {
        let mut tool = Tool {
            name: "hidden".into(),
            description: "test".into(),
            parameters: rpi_ai::types::Schema::new(
                serde_json::json!({"type":"object","x-rpi-exposure":"hidden"}),
            ),
            constrained_sampling: None,
        };
        assert_eq!(
            ToolContract::parse(&tool).unwrap().exposure,
            rpi_agent::agent_tool::LiveToolExposure::Hidden
        );
        tool.parameters = rpi_ai::types::Schema::new(
            serde_json::json!({"type":"object","x-rpi-exposure":"model-only"}),
        );
        assert_eq!(
            ToolContract::parse(&tool).unwrap().exposure,
            rpi_agent::agent_tool::LiveToolExposure::ModelOnly
        );
        tool.parameters = rpi_ai::types::Schema::new(
            serde_json::json!({"type":"object","x-rpi-exposure":"unknown"}),
        );
        assert!(ToolContract::parse(&tool).is_err());
    }

    #[test]
    fn shortcuts_first_wins_and_merge() {
        let mut first = ExtensionRegistry::new();
        assert!(!first.register_shortcut("voice".into(), "space".into(), "talk".into()));
        // Second claim on the same key is rejected (first-wins).
        assert!(first.register_shortcut("other".into(), "space".into(), "also".into()));
        assert!(!first.register_shortcut("voice".into(), "enter".into(), "send".into()));

        let mut second = ExtensionRegistry::new();
        assert!(!second.register_shortcut("other".into(), "space".into(), "dup".into()));
        assert!(!second.register_shortcut("other".into(), "f1".into(), "help".into()));

        first.absorb(second);
        let snap = first.snapshot();
        assert_eq!(snap.shortcuts().len(), 3);
        assert_eq!(snap.shortcuts()[0].key, "space");
        assert_eq!(snap.shortcuts()[0].plugin, "voice");
        assert_eq!(snap.shortcuts()[1].key, "enter");
        assert_eq!(snap.shortcuts()[2].key, "f1");
        // The claimed-key query the TUI routes on.
        assert!(snap.has_shortcut("space"));
        assert!(!snap.has_shortcut("tab"));
    }

    #[test]
    fn cli_flags_snapshot_and_merge_first_wins() {
        let mut first = ExtensionRegistry::new();
        assert!(!first.register_flag("server".into(), "Start server".into()));
        assert!(first.register_flag("server".into(), "Different description".into()));

        let mut second = ExtensionRegistry::new();
        assert!(!second.register_flag("server".into(), "Second server".into()));
        assert!(!second.register_flag("port".into(), "Listen port".into()));

        first.absorb(second);
        let snapshot = first.snapshot();
        let flags = snapshot.flags();
        assert_eq!(flags.len(), 2);
        assert_eq!(flags[0].name, "server");
        assert_eq!(flags[0].description, "Start server");
        assert_eq!(flags[1].name, "port");
    }

    extern "C" fn noop_handler(
        _ev: rpi_plugin_sdk::StablePluginEvent,
        _ud: *mut std::ffi::c_void,
    ) -> i32 {
        0
    }

    fn handler_of<'a>(
        snap: &'a RegistrySnapshot,
        tag: EventTag,
        i: usize,
    ) -> &'a RegisteredHandler {
        &snap.handlers_for(tag)[i]
    }

    /// Two plugins declaring different priorities: the merged snapshot orders
    /// the lower-priority plugin's handler first (smaller runs first).
    #[test]
    fn priority_orders_handlers_after_merge() {
        let tag = EventTag::SessionStart;

        let mut late = ExtensionRegistry::new();
        late.apply_declaration(Some(200), None);
        late.register_event_handler("late".into(), tag, noop_handler, std::ptr::null_mut());

        let mut early = ExtensionRegistry::new();
        early.apply_declaration(Some(50), None);
        early.register_event_handler("early".into(), tag, noop_handler, std::ptr::null_mut());

        // Absorb in the "wrong" order — snapshot must still sort by priority.
        let mut session = ExtensionRegistry::new();
        session.absorb(late);
        session.absorb(early);
        let snap = session.snapshot();
        assert_eq!(handler_of(&snap, tag, 0).plugin, "early");
        assert_eq!(handler_of(&snap, tag, 1).plugin, "late");
    }

    /// Equal priorities keep registration order (stable sort).
    #[test]
    fn equal_priority_is_stable() {
        let tag = EventTag::TurnEnd;
        let mut reg = ExtensionRegistry::new();
        reg.register_event_handler("a".into(), tag, noop_handler, std::ptr::null_mut());
        reg.register_event_handler("b".into(), tag, noop_handler, std::ptr::null_mut());
        let snap = reg.snapshot();
        assert_eq!(handler_of(&snap, tag, 0).plugin, "a");
        assert_eq!(handler_of(&snap, tag, 1).plugin, "b");
    }

    /// A declaration applied AFTER handlers exist retro-updates them (declare
    /// order does not matter).
    #[test]
    fn declaration_retro_updates_existing_handlers() {
        let tag = EventTag::SessionStart;
        let mut reg = ExtensionRegistry::new();
        reg.register_event_handler("p".into(), tag, noop_handler, std::ptr::null_mut());
        assert_eq!(
            handler_of(&reg.snapshot(), tag, 0).priority,
            DEFAULT_PRIORITY
        );

        assert!(reg.apply_declaration_json(r#"{"priority":7,"platforms":["linux"]}"#));
        let snap = reg.snapshot();
        assert_eq!(handler_of(&snap, tag, 0).priority, 7);
        assert_eq!(
            handler_of(&snap, tag, 0).platforms,
            vec!["linux".to_string()]
        );
    }

    /// Malformed declaration JSON is rejected (returns `false`); recognised keys
    /// apply.
    #[test]
    fn apply_declaration_json_parses_and_rejects() {
        let mut reg = ExtensionRegistry::new();
        assert!(!reg.apply_declaration_json("not json"));
        assert!(reg.apply_declaration_json("{}"));
        assert!(reg.apply_declaration_json(r#"{"priority":3}"#));
        assert_eq!(reg.apply_declaration(Some(3), None), 1);
    }

    /// `declare {"ownsStdio":true}` claims the host process's stdio; it is
    /// monotonic (a later `false` does not un-claim) and merges by OR.
    #[test]
    fn declaration_owns_stdio_is_monotonic_and_merges() {
        let mut reg = ExtensionRegistry::new();
        assert!(!reg.declared_owns_stdio());
        assert!(!reg.snapshot().owns_stdio());

        assert!(reg.apply_declaration_json(r#"{"ownsStdio":true}"#));
        assert!(reg.declared_owns_stdio());
        assert!(reg.snapshot().owns_stdio());

        // A later `false` must not release an established claim.
        assert!(reg.apply_declaration_json(r#"{"ownsStdio":false}"#));
        assert!(reg.declared_owns_stdio());

        // `absorb` ORs ownership across plugins (any claiming plugin wins).
        let mut plain = ExtensionRegistry::new();
        let mut claiming = ExtensionRegistry::new();
        assert!(claiming.apply_declaration_json(r#"{"ownsStdio":true}"#));
        plain.absorb(claiming);
        assert!(plain.declared_owns_stdio());
        assert!(plain.snapshot().owns_stdio());
    }

    #[test]
    fn ephemeral_stdio_lifecycle_only_reaches_the_launcher() {
        let tags = [
            EventTag::BeforeTuiStart,
            EventTag::SessionStart,
            EventTag::SessionShutdown,
        ];
        let mut session = ExtensionRegistry::new();
        let mut launcher = ExtensionRegistry::new();
        for tag in tags {
            session.register_event_handler(
                "session".into(),
                tag,
                noop_handler,
                std::ptr::null_mut(),
            );
            assert_eq!(session.snapshot().lifecycle_handlers_for(tag).count(), 1);
        }
        launcher.register_event_handler(
            "launcher".into(),
            tags[1],
            noop_handler,
            std::ptr::null_mut(),
        );
        assert!(launcher.apply_declaration_json(r#"{"ownsStdio":true,"stdioSession":"ephemeral"}"#));
        launcher.register_event_handler(
            "launcher".into(),
            tags[2],
            noop_handler,
            std::ptr::null_mut(),
        );
        session.absorb(launcher);

        let snapshot = session.snapshot();
        assert_eq!(snapshot.lifecycle_handlers_for(tags[0]).count(), 0);
        for tag in [tags[1], tags[2]] {
            let plugins: Vec<_> = snapshot
                .lifecycle_handlers_for(tag)
                .map(|handler| handler.plugin.as_str())
                .collect();
            assert_eq!(plugins, ["launcher"]);
        }
    }

    #[test]
    fn platform_allows_matches_host_and_wildcard() {
        assert!(platform_allows(&[]));
        assert!(platform_allows(&["all".to_string()]));
        assert!(platform_allows(&["ALL".to_string()]));
        assert!(platform_allows(&[current_platform().to_string()]));
        assert!(!platform_allows(&["nonexistent-os".to_string()]));
        // Empty host subset is fine; a non-matching list is not.
        assert!(!platform_allows(&["definitely-not-this-host".to_string()]));
    }

    extern "C" fn noop_oauth(
        _request: rpi_plugin_sdk::StbStringRef,
        _out: *mut rpi_plugin_sdk::StbString,
        _user_data: *mut std::ffi::c_void,
    ) -> i32 {
        0
    }

    extern "C" fn noop_free(_value: rpi_plugin_sdk::StbString) {}

    #[test]
    fn oauth_manifest_registers_and_deduplicates() {
        let mut reg = ExtensionRegistry::new();
        let make = |manifest: &str| RegisteredOAuthProvider {
            plugin: "test-plugin".to_string(),
            manifest_json: manifest.to_string(),
            request_fn: noop_oauth,
            control_fn: None,
            plugin_free_string: noop_free,
            user_data: std::ptr::null_mut(),
        };
        assert!(!reg.register_oauth_provider(make(r#"{"id":"acme","displayName":"Acme"}"#)));
        assert!(reg.register_oauth_provider(make(r#"{"id":"acme"}"#)));
        assert!(reg.register_oauth_provider(make(r#"{"displayName":"missing-id"}"#)));
        assert_eq!(reg.snapshot().oauth_providers().len(), 1);
    }
}

#[cfg(test)]
mod provider_manifest_tests {
    use super::*;
    use rpi_plugin_sdk::{StbString, StbStringRef};
    extern "C" fn request(_: StbStringRef, _: *mut StbString, _: *mut std::ffi::c_void) -> i32 {
        1
    }
    fn record() -> RegisteredProvider {
        RegisteredProvider {
            provider_id: "package".into(),
            base_url: "http://localhost".into(),
            api_style: "openai-completions".into(),
            request_fn: request,
            stream_fn: None,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        }
    }
    fn declaration(id: &str, model_id: &str) -> String {
        serde_json::json!({"providers":[{"id":id,"models":[rpi_ai::Model::new(model_id, model_id,
            rpi_ai::Api::OpenaiCompletions,"package","http://localhost")]}]})
        .to_string()
    }
    #[test]
    fn catalog_requires_registration_and_stays_with_the_winning_provider() {
        let mut first = ExtensionRegistry::new();
        assert!(first.apply_declaration_json(&declaration("package", "first")));
        assert!(first.snapshot().provider_manifest("package").is_none());
        first.register_provider(record());
        let manifest = first
            .snapshot()
            .provider_manifest("package")
            .unwrap()
            .clone();
        assert!(
            manifest.requires_auth,
            "packages require authentication by default"
        );
        assert_eq!(manifest.models[0].id, "first");
        let mut second = ExtensionRegistry::new();
        second.register_provider(record());
        assert!(second.apply_declaration_json(&declaration("package", "second")));
        first.absorb(second);
        assert_eq!(
            first
                .snapshot()
                .provider_manifest("package")
                .unwrap()
                .models[0]
                .id,
            "first"
        );
    }
    #[test]
    fn declaration_preserves_extended_model_metadata_and_thinking_formats() {
        let mut registry = ExtensionRegistry::new();
        registry.register_provider(record());
        let payload = serde_json::json!({"providers":[{"id":"package","apiKeyEnv":["FIRST_KEY","SECOND_KEY"],"models":[{
            "id":"m",
            "name":"M",
            "api":"openai-completions",
            "provider":"package",
            "baseUrl":"http://localhost",
            "reasoning":true,
            "input":["text","image"],
            "inputLimits":{"maxRequestBytes":4096,"images":{"maxPerRequest":4}},
            "cost":{"input":1.0,"output":2.0,"cacheRead":0.5,"cacheWrite":0.25},
            "contextWindow":1000,
            "maxTokens":100,
            "label":"preset",
            "promptCache":{"short":300},
            "samplingParamsByThinkingLevel":{"high":{"temperature":0.7}},
            "compat":{"openaiCompletions":{
                "thinkingFormat":"qwen-chat-template",
                "supportsOpenAIGrammarTools":true,
                "zaiToolStream":true
            }}
        }]}]});
        assert!(registry.apply_declaration_json(&payload.to_string()));
        let manifest = registry
            .snapshot()
            .provider_manifest("package")
            .cloned()
            .expect("declared catalog");
        assert_eq!(manifest.api_key_env.as_deref(), Some("FIRST_KEY"));
        assert_eq!(
            registry.snapshot().provider_env_names("package"),
            ["FIRST_KEY", "SECOND_KEY"]
        );
        assert!(registry.snapshot().provider_env_names("missing").is_empty());
        let model = &manifest.models[0];
        assert_eq!(
            model.input_limits.as_ref().unwrap().max_request_bytes,
            Some(4096)
        );
        assert_eq!(model.label.as_deref(), Some("preset"));
        assert_eq!(model.prompt_cache.as_ref().unwrap().short, Some(300));
        assert_eq!(
            model
                .resolved_sampling_params(rpi_ai::ThinkingLevel::High)
                .unwrap()["temperature"],
            serde_json::json!(0.7)
        );
        let Some(rpi_ai::StreamingProtocolCompat::OpenaiCompletions(compat)) = &model.compat else {
            panic!("missing completions compat");
        };
        assert_eq!(
            compat.thinking_format,
            Some(rpi_ai::model::OpenaiThinkingFormat::QwenChatTemplate)
        );
        assert_eq!(compat.supports_openai_grammar_tools, Some(true));
        assert_eq!(compat.zai_tool_stream, Some(true));
    }
    #[test]
    fn a_package_cannot_attach_a_catalog_to_another_providers_identity() {
        let mut registry = ExtensionRegistry::new();
        registry.register_provider(record());
        assert!(!registry.apply_declaration_json(&declaration("other", "wrong")));
        assert!(registry.snapshot().provider_manifest("package").is_none());
    }

    fn record_for(api_style: &str) -> RegisteredProvider {
        let mut record = record();
        record.api_style = api_style.into();
        record
    }

    #[test]
    fn provider_registrations_are_keyed_by_id_and_api_style() {
        let mut registry = ExtensionRegistry::new();
        assert!(!registry.register_provider(record_for("openai-completions")));
        assert!(!registry.register_provider(record_for("anthropic-messages")));
        assert!(
            registry.register_provider(record_for("openai-completions")),
            "same id and api style must stay first-wins"
        );
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.providers().len(), 2);
        assert_eq!(snapshot.providers()[0].api_style, "openai-completions");
        assert_eq!(snapshot.providers()[1].api_style, "anthropic-messages");
    }

    #[test]
    fn streaming_upgrade_is_scoped_to_one_api_style() {
        extern "C" fn stream(
            _: StbStringRef,
            _: Option<rpi_plugin_sdk::ProviderStreamEmitFn>,
            _: *mut std::ffi::c_void,
            _: *const rpi_plugin_sdk::ProviderStreamControl,
            _: Option<rpi_plugin_sdk::ProviderStreamCompletionFn>,
            _: *mut std::ffi::c_void,
            _: *mut StbString,
            _: *mut std::ffi::c_void,
        ) -> i32 {
            1
        }
        let mut registry = ExtensionRegistry::new();
        assert!(!registry.register_provider(record_for("openai-completions")));
        assert!(!registry.register_provider(record_for("anthropic-messages")));
        let mut streaming = record_for("openai-completions");
        streaming.stream_fn = Some(stream);
        assert!(!registry.register_streaming_provider(streaming.clone()));
        assert!(
            registry.register_streaming_provider(streaming),
            "second streaming registration for the same pair is dropped"
        );
        let mut other_streaming = record_for("anthropic-messages");
        other_streaming.stream_fn = Some(stream);
        assert!(!registry.register_streaming_provider(other_streaming));
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.providers().len(), 2);
        assert!(snapshot.providers().iter().all(|p| p.stream_fn.is_some()));
    }

    #[test]
    fn absorb_drops_another_librarys_route_for_an_owned_provider_id() {
        let mut first = ExtensionRegistry::new();
        assert!(first.apply_declaration_json(&declaration("package", "first")));
        first.register_provider(record_for("openai-completions"));
        let mut second = ExtensionRegistry::new();
        assert!(second.apply_declaration_json(&declaration("package", "second")));
        assert!(!second.register_provider(record_for("anthropic-messages")));
        first.absorb(second);
        let snapshot = first.snapshot();
        assert_eq!(snapshot.providers().len(), 1);
        assert_eq!(snapshot.providers()[0].api_style, "openai-completions");
        assert_eq!(
            snapshot.provider_manifest("package").unwrap().models[0].id,
            "first"
        );
    }

    #[test]
    fn absorb_does_not_bind_an_unbound_declaration_to_a_later_implementer() {
        let mut first = ExtensionRegistry::new();
        first.register_provider(record_for("openai-completions"));
        let mut second = ExtensionRegistry::new();
        assert!(second.apply_declaration_json(&declaration("package", "second")));
        second.register_provider(record_for("anthropic-messages"));
        first.absorb(second);
        let snapshot = first.snapshot();
        assert_eq!(snapshot.providers().len(), 1);
        assert!(snapshot.provider_manifest("package").is_none());
    }

    #[test]
    fn absorb_drops_an_unbound_declaration_when_a_later_library_implements_the_id() {
        let mut first = ExtensionRegistry::new();
        assert!(first.apply_declaration_json(&declaration("package", "unbound")));
        let mut second = ExtensionRegistry::new();
        assert!(!second.register_provider(record_for("anthropic-messages")));
        first.absorb(second);
        let snapshot = first.snapshot();
        assert_eq!(snapshot.providers().len(), 1);
        assert!(snapshot.provider_manifest("package").is_none());
    }

    #[test]
    fn absorb_keeps_multiple_apis_from_the_owning_library() {
        let mut owner = ExtensionRegistry::new();
        let models = [
            rpi_ai::Model::new(
                "openai-model",
                "OpenAI",
                rpi_ai::Api::OpenaiCompletions,
                "package",
                "http://localhost",
            ),
            rpi_ai::Model::new(
                "anthropic-model",
                "Anthropic",
                rpi_ai::Api::AnthropicMessages,
                "package",
                "http://localhost",
            ),
        ];
        assert!(owner.apply_declaration_json(
            &serde_json::json!({"providers":[{"id":"package","models":models}]}).to_string()
        ));
        assert!(!owner.register_provider(record_for("openai-completions")));
        assert!(!owner.register_provider(record_for("anthropic-messages")));
        let mut session = ExtensionRegistry::new();
        session.absorb(owner);
        let snapshot = session.snapshot();
        assert_eq!(snapshot.providers().len(), 2);
        let manifest = snapshot.provider_manifest("package").unwrap();
        assert_eq!(
            manifest
                .models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["openai-model", "anthropic-model"]
        );
    }
}
