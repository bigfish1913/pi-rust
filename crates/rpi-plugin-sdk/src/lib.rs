//! Stable `#[repr(C)]` ABI contract for rpi **Rust-native (cdylib) plugins**.
//!
//! rpi loads extensions as compiled Rust cdylibs (`.dll`/`.so`/`.dylib`) via
//! `libloading` — **not** TS/jiti. Because we control both sides, the plugin is
//! Rust, but the *boundary* is still a hand-defined C ABI: the two sides may be
//! compiled with different Rust versions / crate versions, so no Rust type with
//! a non-`C` repr or a `Drop` impl may cross. This crate defines exactly those
//! crossing types and the registration contract.
//!
//! ## Soundness rules (load-bearing — verified by an adversarial review)
//!
//! 1. **Every crossing type is `#[repr(C)]`.** Enums used in unions carry
//!    `#[repr(u32)]` so the discriminant width is pinned.
//! 2. **No `Drop` type crosses.** `Vec`/`String`/`serde_json::Value`/`Option` of
//!    those / `Result` never appear in the ABI. Owned data crosses as
//!    [`StbString`] (ptr+len) with an **explicit `free_string`** the producer
//!    exports. [`StbString`] is `Copy` (raw pointers are `Copy`); copying
//!    duplicates the *pointer*, not the allocation, so each allocation is freed
//!    **exactly once** by the side that received it (see [`StbString`] docs).
//! 3. **Owned → JSON round-trip.** Structured host data ([`StableJsonValue`],
//!    tool params, `AgentToolResult`, events) crosses as a JSON string in a
//!    [`StbString`]. `serde_json` with `preserve_order` + `arbitrary_precision`
//!    must be enabled **consistently on host AND plugin** or integers >
//!    `u64`/`i64` lose precision and object keys may reorder — documented as a
//!    an ABI-wide limit. Tool args from the model rarely carry overflow ints, but it is
//!    never silent.
//! 4. **Unions are all-`Copy` payloads.** [`EventPayload`] / [`StepResultPayload`]
//!    variants are `#[repr(C)]` structs of primitives or [`StbString`] only, so
//!    the union is `Copy`-able and a wrong-variant read is `unsafe` (caller
//!    discriminates by `tag`).
//! 5. **Unwinding never crosses the ABI.** Every host→plugin and plugin→host
//!    call is `extern "C"`; both sides wrap dispatch in `catch_unwind`
//!    (abort-on-unwind / log-and-drop). A poisoned mutex or panicking emitter
//!    cannot unwind into the other side.
//!
//! ## Lifetime: the 4-function handle
//!
//! A registered tool drives an execution through **four** plugin-exported
//! functions (see [`ToolExecuteFn`] / [`ToolPollFn`] / [`ToolCancelFn`] /
//! [`ToolDestroyFn`]) — `execute`→[`StepHandle`] (plugin-allocates), `poll`
//! (non-blocking, **borrows** the handle, returns [`StepResult`]), `cancel`
//! (sets an internal `AtomicBool` flag; **idempotent; does NOT free;
//! thread-safe**), `destroy` (frees; **idempotent; called exactly once by the
//! blocking driver**). `cancel` ≠ `destroy`: conflating them is a UAF /
//! double-free. The adapter's blocking driver calls `poll` in a loop until
//! `Done`/`Err`, forwards `Pending` partials, and calls `destroy` once on exit.
//!
//! `poll` is **non-blocking** and MUST observe the cancel flag and return
//! `Done`/`Err` within a bounded number of polls; otherwise a cancelled call
//! leaks a `spawn_blocking` thread forever (those tasks run to completion
//! regardless of outer-future drop).
//!
//! The crate is `std` (not `no_std`): the ABI *types* are `#[repr(C)]` POD with
//! no `Drop` — that is what makes the boundary sound — but plugins and the host
//! are ordinary binaries with `std`, so the constructor/reader helpers and tests
//! use `String`/`Vec`/`serde_json` directly. The `json` feature keeps
//! `serde_json` optional for a plugin that wants to skip it.
//!
//! The optional `provider` feature adds the `provider` module and `export_provider!`
//! for bridging Rust `rpi_ai::Provider` implementations to this ABI. It alone
//! enables the AI, async and HTTP dependencies; the default ABI SDK stays light.

#![deny(unsafe_op_in_unsafe_fn)]

use core::ffi::c_char;
use core::ffi::c_void;
use core::ptr;

#[cfg(feature = "binary")]
pub mod binary;
pub mod callbacks;
#[cfg(feature = "json")]
pub mod dialogs;
#[cfg(feature = "json")]
pub mod events;
pub mod handles;
pub mod live_commands;
pub mod plugin_events;
pub mod plugin_services;
#[cfg(feature = "process")]
pub mod process;
#[cfg(feature = "provider")]
pub mod provider;
#[cfg(feature = "quickjs-allocator")]
pub mod quickjs;
#[cfg(feature = "stdio")]
pub mod stdio;

// ---------------------------------------------------------------------------
// StbString — owned UTF-8 crossing as ptr+len with an explicit free
// ---------------------------------------------------------------------------

/// An owned UTF-8 string crossing the ABI as a `(ptr, len)` pair.
///
/// `Copy` (raw pointers are `Copy`): copying a `StbString` duplicates the
/// **pointer**, not the allocation. The **receiver** of a `StbString` owns the
/// allocation and MUST free it **exactly once** by calling the producer's
/// [`FreeStringFn`] (or [`StbString::free_with`]).
/// Never `free` a `StbString` you did not receive as an owner (e.g. one built
/// from a borrow via [`StbString::from_ref`], which is non-owning — its `free`
/// is a no-op only if the producer guarantees the buffer outlives the call; in
/// practice inputs cross as [`StbStringRef`] instead).
///
/// **Construction ownership contract:**
/// - [`StbString::from_owned`] — takes a `Box<[u8]>` the caller allocated; the
///   `StbString` now owns it; `free` deallocates.
/// - [`StbString::from_boxed_str`] / [`StbString::from_string`] — convenience
///   over `from_owned` (host side, needs `alloc`).
/// - [`StbString::empty`] — null/0; `free` is a no-op.
///
/// **Null `ptr` ⇒ empty** (`len` MUST be 0). A null pointer is never
/// dereferenced.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StbString {
    /// UTF-8 bytes. Null when `len == 0` (empty string).
    pub ptr: *mut c_char,
    /// Byte length (NOT a NUL terminator — the buffer is NOT NUL-terminated).
    pub len: usize,
}

// SAFETY: `StbString` is a plain `(ptr, len)` of raw pointers — no ownership
// transferred across threads by the type itself, and lifetime/aliasing is the
// caller's contract (documented above). It is `Send`+`Sync` so the host and the
// blocking driver can pass it across threads; the *allocation* ownership rules
// above still apply regardless of thread.
unsafe impl Send for StbString {}
unsafe impl Sync for StbString {}

impl StbString {
    /// An empty string: null pointer, zero length. `free` is a no-op.
    pub const fn empty() -> Self {
        Self {
            ptr: ptr::null_mut(),
            len: 0,
        }
    }

    /// Whether this is the empty/null string.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

// Constructors and the raw reader depend only on std, not serde_json. Keep
// them available when the optional JSON feature is disabled: ABI trampolines
// still allocate, copy and reclaim strings in that configuration.
impl StbString {
    /// Wrap an allocation the caller already boxed. The `StbString` takes
    /// ownership: a later `free_with(free_fn)` will deallocate it via the
    /// producer's `free_string`.
    ///
    /// The buffer MUST be UTF-8.
    pub fn from_owned(buf: Box<[u8]>) -> Self {
        let len = buf.len();
        // Stabilize the pointer via `Box::into_raw`; the free fn reconstructs a
        // slice from ptr+len and drops it. Store the element pointer as
        // `*mut c_char` (u8 ↔ c_char on every platform rpi targets). Ownership
        // moves into the `StbString` (we do NOT drop here).
        let ptr = Box::into_raw(buf) as *mut [u8] as *mut u8 as *mut c_char;
        let _ = len;
        Self { ptr, len }
    }

    /// Convenience: from a `String`, transferring ownership. After this the
    /// passed `String` is consumed and must not be reused.
    pub fn from_string(s: String) -> Self {
        Self::from_vec(s.into_bytes())
    }

    /// Convenience: from a `Vec<u8>` (UTF-8), transferring ownership.
    pub fn from_vec(v: Vec<u8>) -> Self {
        Self::from_owned(v.into_boxed_slice())
    }

    /// Convenience: from a boxed `str`.
    pub fn from_boxed_str(s: Box<str>) -> Self {
        let string: String = s.into();
        Self::from_vec(string.into_bytes())
    }

    /// Copy this `StbString`'s bytes into an owned `String` (**without** freeing
    /// the original — the caller still owns the original allocation). Use this
    /// to *read* a received `StbString` into safe Rust; then `free` the original.
    /// Invalid UTF-8 is replaced with the Unicode replacement character.
    ///
    /// # Safety
    /// For a non-null pointer and nonzero length, `ptr` must be valid for
    /// `len` initialized bytes in a single allocation, with `len <= isize::MAX`.
    /// The bytes must remain live and unchanged during this call. A copied
    /// `StbString` does not extend the allocation's lifetime.
    ///
    /// ```compile_fail
    /// use rpi_plugin_sdk::StbString;
    /// let raw = StbString::empty();
    /// // Reading public ABI pointers requires an explicit validity contract.
    /// let text = raw.to_string_lossy();
    /// ```
    pub unsafe fn to_string_lossy(&self) -> String {
        if self.len == 0 || self.ptr.is_null() {
            return String::new();
        }
        // SAFETY: the caller guarantees a live, readable, unchanged buffer.
        // UTF-8 validity is not required by this lossy conversion.
        let slice = unsafe { core::slice::from_raw_parts(self.ptr as *const u8, self.len) };
        String::from_utf8_lossy(slice).into_owned()
    }
}

/// A **borrowed**, non-owning view of a string passed as an *input* to an FFI
/// call. The callee MUST NOT free it and MUST NOT retain it past the call.
///
/// Built from a `&str` on the calling side; the buffer is valid for the
/// duration of the call (the caller's borrow).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StbStringRef {
    /// UTF-8 bytes (valid for the call; NUL-terminated not required).
    pub ptr: *const c_char,
    /// Byte length.
    pub len: usize,
}

unsafe impl Send for StbStringRef {}
unsafe impl Sync for StbStringRef {}

impl StbStringRef {
    /// Empty input.
    pub const fn empty() -> Self {
        Self {
            ptr: ptr::null(),
            len: 0,
        }
    }

    /// Borrow a `&str` for the duration of a call. The caller must outlive the
    /// call (normal borrow rules).
    pub fn from_str(s: &str) -> Self {
        Self {
            ptr: s.as_ptr() as *const c_char,
            len: s.len(),
        }
    }

    /// Read into a safe `&str` for the callee's lifetime `'a`.
    ///
    /// Panics on invalid UTF-8; SDK callback trampolines contain that panic.
    ///
    /// # Safety
    /// The caller guarantees `ptr` is valid for `len` initialized bytes in a
    /// single allocation, with `len <= isize::MAX`, and those bytes remain live
    /// and unchanged for the borrow's lifetime `'a`.
    pub unsafe fn as_str<'a>(&self) -> &'a str {
        if self.len == 0 || self.ptr.is_null() {
            return "";
        }
        let slice = unsafe { core::slice::from_raw_parts(self.ptr as *const u8, self.len) };
        core::str::from_utf8(slice).expect("ABI string input must be valid UTF-8")
    }
}

/// Function pointer a plugin exports to free a [`StbString`] it produced.
/// Empty strings require no deallocation. Transfer each non-empty allocation
/// exactly once; freeing another copy of an already-freed string is invalid.
///
/// The host calls this for every [`StbString`] it receives from the plugin; the
/// plugin calls the **host's** `free_string` (from [`PluginApi`]) for every
/// [`StbString`] it receives from the host.
///
/// # Safety
/// The caller must transfer a live allocation made by this producer exactly
/// once. Calling with a forged, borrowed or already-freed buffer is invalid.
pub type FreeStringFn = unsafe extern "C" fn(s: StbString);

impl StbString {
    /// Free this `StbString` via the given `free_string` fn, if non-null and
    /// non-empty. Consumes ownership (the value is `Copy`, but semantically the
    /// caller relinquishes the allocation).
    ///
    /// After this call the bytes are invalid; do not use the `StbString` again.
    ///
    /// # Safety
    /// A non-empty string must be a live owning allocation created by the
    /// supplied producer. This call transfers it exactly once; no other copy
    /// may be read or freed afterward. Prefer [`callbacks::OwnedString`] for
    /// Rust-side ownership and automatic cleanup.
    ///
    /// ```compile_fail
    /// use rpi_plugin_sdk::{callbacks, StbString};
    /// let raw = StbString::from_string("text".into());
    /// raw.free_with(Some(callbacks::free_string));
    /// ```
    pub unsafe fn free_with(self, free_fn: Option<FreeStringFn>) {
        if let Some(free_fn) = free_fn {
            if !self.is_empty() {
                // SAFETY: the caller supplies the producer and unique ownership.
                unsafe { free_fn(self) };
            }
        }
    }
}

// ---------------------------------------------------------------------------
// StableJsonValue — JSON round-trip helpers (json feature)
// ---------------------------------------------------------------------------

/// Helpers to cross structured data as JSON-in-`StbString`. See the module docs
/// for the precision/order limit.
#[cfg(feature = "json")]
pub mod json {
    use super::StbString;
    use serde_json::Value;

    /// Serialize a `serde_json::Value` into an owning [`StbString`] the receiver
    /// must `free` via the producer's `free_string`.
    pub fn to_stable(value: &Value, free_fn: Option<super::FreeStringFn>) -> StbString {
        let s = serde_json::to_string(value).unwrap_or_else(|_| "null".to_string());
        let stb = StbString::from_string(s);
        // `free_fn` is advisory metadata the receiver needs; the StbString
        // itself carries only ptr+len. Stash nothing — the receiver must know
        // which free fn to use (host's vs plugin's) by direction.
        let _ = free_fn;
        stb
    }

    /// Parse a received [`StbString`] back into a `Value`. Does **not** free the
    /// input — the caller still owns it.
    ///
    /// # Safety
    /// The buffer must satisfy [`StbString::to_string_lossy`]'s validity and
    /// lifetime requirements for the duration of this call.
    ///
    /// ```compile_fail
    /// use rpi_plugin_sdk::{json, StbString};
    /// let raw = StbString::empty();
    /// let value = json::from_stable(&raw);
    /// ```
    pub unsafe fn from_stable(s: &StbString) -> Value {
        // SAFETY: the caller supplies the raw string validity contract.
        let text = unsafe { s.to_string_lossy() };
        if text.is_empty() {
            return Value::Null;
        }
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }
}

// ---------------------------------------------------------------------------
// StableToolSchema — the provider-facing tool definition
// ---------------------------------------------------------------------------

/// A tool's provider-facing schema crossing the ABI. `name` / `description` are
/// raw strings; `parameters` is a JSON Schema serialized to a JSON string (the
/// host parses it into its native `schemars::Schema`).
///
/// All three are owning [`StbString`]s the **plugin** produced; the **host**
/// frees them via the plugin's `free_string` supplied at registration.
/// Copying this struct only copies pointers. For live registration from Rust,
/// use [`LiveToolSchema`] with [`register_tool_live`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StableToolSchema {
    pub name: StbString,
    pub description: StbString,
    /// JSON-encoded JSON Schema for the tool's `parameters`.
    pub parameters: StbString,
}

// ---------------------------------------------------------------------------
// Host context injected into plugin tool arguments
// ---------------------------------------------------------------------------

/// Optional top-level keyword in native tool parameter schemas. Its value is
/// the JSON Schema for `structuredContent`. Hosts with output validation remove
/// this keyword from the model-facing parameter schema.
pub const TOOL_OUTPUT_SCHEMA_KEY: &str = "x-rpi-output-schema";
/// Optional unverified MCP-style boolean hints. No hint grants permission.
pub const TOOL_ANNOTATIONS_KEY: &str = "x-rpi-annotations";
/// Optional data-only call and result presentation for RPC clients.
pub const TOOL_RENDERER_KEY: &str = "x-rpi-renderer";
/// Restrict nested ToolProgram calls to an exact array of tool names or `"all"`.
/// Older hosts may ignore this metadata. It never grants access to a tool.
pub const TOOL_REACHES_TOOLS_KEY: &str = "x-rpi-reaches-tools";
/// Host scheduling hint. Accepted values are `sequential` and `parallel`.
pub const TOOL_EXECUTION_MODE_KEY: &str = "x-rpi-execution-mode";
/// Boolean registration preference, independent of tool exposure and grants.
/// False keeps a tool dormant until the host explicitly selects it.
pub const TOOL_DEFAULT_ACTIVE_KEY: &str = "x-rpi-default-active";
/// Optional provider sampling request. `false` is equivalent to omission.
pub const TOOL_SAMPLING_KEY: &str = "x-rpi-constrained-sampling";

/// Reserved key the host adds to a **plugin** tool call's arguments.
///
/// The model never writes this field and never sees it: the host injects it
/// after the model's arguments are parsed and before the plugin's
/// [`ToolExecuteFn`] runs, so a plugin can tell *which* project and *which*
/// session it is serving without the model having to supply either. (Built-in
/// tools do not need it — they receive the host's `ExecutionToolContext`
/// directly. A plugin tool has no such channel.)
///
/// The value is an object; today:
///
/// ```json
/// { "cwd": "D:\\Projects\\pi-rust",
///   "sessionId": "01adb026-7230-708b-855b-91eab6b056b8" }
/// ```
///
/// Both fields are optional and either may be absent: `cwd` when the host
/// cannot resolve one, `sessionId` for a session that has no id (ephemeral
/// sessions) and on hosts that predate this field. The key itself may be absent
/// entirely. Treat everything under it as best-effort, and prefer a
/// project-scoped fallback when `sessionId` is missing rather than refusing to
/// work.
///
/// Plugins using invocation-bound run actions additionally receive per-call
/// `runtimeHandle` (opaque integer) and `runtimeKey` (capability string). Worker
/// threads use that handle as runtime_action's opaque user_data and include
/// `__rpiRuntimeKey` in action arguments. Never log, persist, expose to the
/// model, or reuse these values across tool calls. Missing values mean the
/// host cannot authenticate worker-originated run actions; fail closed.
///
/// For live tools with object or null arguments, the native host also sets
/// `toolName` and `liveToolToken`. The latter is the positive token returned by
/// [`register_tool_live`]. It is unique within the host process, including
/// across sessions and reloads. A shared execute callback can dispatch by
/// token and verify the name. Reject missing or unknown identities when
/// dispatch requires them. Never persist tokens or use them as authorization.
/// Scalar and array arguments retain their original shape without metadata.
///
/// For invocation-bound tools, `independentRun` is a host-owned boolean that
/// tells the plugin whether this call originated in an independent run. Older
/// hosts may omit it.
///
/// The CLI sets `projectResourcesAllowed` to its effective project resource
/// decision. Hosts that omit this field have supplied no implicit project
/// resource grant. The value applies to the injected workspace `cwd`.
///
/// **Consequence for plugin parameter types:** a plugin must tolerate unknown
/// top-level keys in its arguments. Reading them out of a `serde_json::Value`
/// does that naturally; a `#[serde(deny_unknown_fields)]` parameter struct
/// would reject this key, so do not use one for tool parameters.
///
/// The host's value wins if the model happens to send the same key: this is
/// host truth, not a hint to be merged.
pub const HOST_CONTEXT_KEY: &str = "__rpi";

// ---------------------------------------------------------------------------
// StepResult — the poll() return: Pending | Done | Err (explicit tag + union)
// ---------------------------------------------------------------------------

/// Opaque, plugin-allocated handle for one tool execution drive. Produced by
/// [`ToolExecuteFn`], polled by [`ToolPollFn`], cancelled by [`ToolCancelFn`],
/// freed by [`ToolDestroyFn`] (exactly once, idempotent).
///
/// The handle's interior layout is entirely plugin-private; the host treats it
/// as an opaque pointer.
pub type StepHandle = *mut c_void;

/// Discriminant for [`StepResult`]. `#[repr(u32)]` pins the width so the union
/// payload is sound across compilers.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepResultTag {
    /// `poll` has no terminal result yet; the partial payload may carry progress.
    Pending = 0,
    /// Terminal success; `done.result` is the JSON `AgentToolResult`.
    Done = 1,
    /// Terminal failure; `err.message` is a UTF-8 error string.
    Err = 2,
}

/// A partial/progress result emitted during `Pending`. `progress` is a JSON
/// `AgentToolResult` (the same shape `on_update` carries) — the host forwards it
/// to the adapter's `on_update` callback. May be empty.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StbPending {
    pub progress: StbString,
}

/// Terminal success payload. `result` is a JSON `AgentToolResult`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StbDone {
    pub result: StbString,
}

/// Terminal failure payload. `message` is a UTF-8 error string.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StbErr {
    pub message: StbString,
}

/// The `poll()` return value. Read the `payload` variant matching `tag`.
///
/// All payload variants are `#[repr(C)]` structs of [`StbString`] (Copy), so the
/// union is `Copy`. A wrong-variant read is `unsafe`; always match on `tag`.
#[repr(C)]
#[derive(Clone, Copy)]
pub union StepResultPayload {
    pub pending: StbPending,
    pub done: StbDone,
    pub err: StbErr,
}

/// Return value of [`ToolPollFn`]. The blocking driver matches on `tag`, reads
/// the matching payload, and breaks the loop on `Done`/`Err`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StepResult {
    pub tag: StepResultTag,
    pub payload: StepResultPayload,
}

impl StepResult {
    /// Build a `Pending` with a progress JSON string (may be empty).
    pub fn pending(progress: StbString) -> Self {
        Self {
            tag: StepResultTag::Pending,
            payload: StepResultPayload {
                pending: StbPending { progress },
            },
        }
    }

    /// Build a `Done` with the terminal JSON `AgentToolResult`.
    pub fn done(result: StbString) -> Self {
        Self {
            tag: StepResultTag::Done,
            payload: StepResultPayload {
                done: StbDone { result },
            },
        }
    }

    /// Build an `Err` with an error message.
    pub fn err(message: StbString) -> Self {
        Self {
            tag: StepResultTag::Err,
            payload: StepResultPayload {
                err: StbErr { message },
            },
        }
    }

    /// Access the `pending` payload. Caller MUST guarantee `tag == Pending`.
    ///
    /// # Safety
    /// Undefined behavior if `tag != StepResultTag::Pending`.
    pub unsafe fn pending_payload(&self) -> &StbPending {
        unsafe { &self.payload.pending }
    }

    /// Access the `done` payload. Caller MUST guarantee `tag == Done`.
    ///
    /// # Safety
    /// Undefined behavior if `tag != StepResultTag::Done`.
    pub unsafe fn done_payload(&self) -> &StbDone {
        unsafe { &self.payload.done }
    }

    /// Access the `err` payload. Caller MUST guarantee `tag == Err`.
    ///
    /// # Safety
    /// Undefined behavior if `tag != StepResultTag::Err`.
    pub unsafe fn err_payload(&self) -> &StbErr {
        unsafe { &self.payload.err }
    }
}

// ---------------------------------------------------------------------------
// The 4-function tool lifecycle fn-pointer types
// ---------------------------------------------------------------------------

/// Partial-result callback the **blocking driver** passes to `poll`, wrapped in
/// `catch_unwind` on the host side. The plugin invokes it **synchronously
/// inside `poll()`** when it has a `Pending` partial — never retained, never
/// invoked after `Done`/`Err`.
///
/// `partial` is a JSON `AgentToolResult`; ownership passes to the callback (the
/// host frees it through this tool's registered plugin `free_string`).
pub type ToolPartialCb = extern "C" fn(partial: StbString, user_data: *mut c_void);

/// `execute(tool_call_id, params) -> StepHandle`. Plugin-allocates a drive
/// handle and begins the work (non-blocking — the real progress comes via
/// `poll`). `tool_call_id` is a borrowed [`StbStringRef`] (valid for the call);
/// `params` is an owning JSON string of the tool-call arguments (the plugin
/// frees it via the host's `free_string`). Returns null on allocation failure.
pub type ToolExecuteFn = extern "C" fn(
    tool_call_id: StbStringRef,
    params: StbString,
    free_params: Option<FreeStringFn>,
) -> StepHandle;

/// `poll(handle, partial_cb, user_data) -> StepResult`. **Non-blocking.** Must
/// observe the cancel flag (set by [`ToolCancelFn`]) and return `Done`/`Err`
/// within a bounded number of polls. Borrows `handle` (does not free it).
pub type ToolPollFn = extern "C" fn(
    handle: StepHandle,
    partial_cb: Option<ToolPartialCb>,
    user_data: *mut c_void,
) -> StepResult;

/// `cancel(handle)`. Sets an internal `AtomicBool` (SeqCst) cancel flag.
/// **Idempotent, thread-safe, does NOT free.** The poll loop observes it.
pub type ToolCancelFn = extern "C" fn(handle: StepHandle);

/// `destroy(handle)`. Frees the handle. **Idempotent; called exactly once by the
/// blocking driver on exit** (after the loop sees `Done`/`Err`, or after cancel
/// propagated). Null handle is a no-op.
pub type ToolDestroyFn = extern "C" fn(handle: StepHandle);

/// Host notification that a wake-capable tool may make progress. May be called
/// from any thread, including after unregistration; the opaque token is never
/// dereferenced. Notifications coalesce and are retained until the next poll.
pub type ToolWakeCb = extern "C" fn(callback_data: *mut c_void);

/// Install or unregister a tool wake callback. Installing must notify if work
/// is already ready. `None` unregisters; callbacks racing with removal are safe.
/// The host serializes execute/install/poll/cancel/unregister/destroy per handle.
/// After Pending, the host waits for a wake; plugins must wake for every new
/// opportunity to poll. Partial callbacks remain synchronous within poll only.
pub type ToolSetWakerFn =
    extern "C" fn(handle: StepHandle, callback: Option<ToolWakeCb>, callback_data: *mut c_void);

/// Begin shutdown without blocking: cancel work and reject new work.
/// Must be idempotent; do not join workers or call back into locked host state.
pub type PluginBeginShutdownFn = extern "C" fn(user_data: *mut c_void);
/// Join workers and release resources on a host blocking cleanup thread.
/// Return zero only when no background thread, task, or callback can execute
/// plugin code again. Nonzero retains the library and host context forever;
/// the host never times out shutdown and then unloads live code.
pub type PluginFinishShutdownFn = extern "C" fn(user_data: *mut c_void) -> i32;
/// Register shutdown hooks and their plugin-owned resource context.
/// The host calls begin outside its session locks, then calls finish after all
/// active FFI calls and plugin-owned string frees release their keepalives.
/// The plugin may free `user_data` only after a successful finish.
pub type RegisterPluginLifecycleFn =
    extern "C" fn(PluginBeginShutdownFn, PluginFinishShutdownFn, *mut c_void) -> i32;

// ---------------------------------------------------------------------------
// StablePluginEvent — 33 on() categories (explicit tag + union)
// ---------------------------------------------------------------------------

/// Discriminant for [`StablePluginEvent`], one variant per pi `on()` category
/// (33 total) plus one rpi-specific category (34 total). `#[repr(u32)]` pins
/// the discriminant width.
///
/// The 33 Pi categories (verified against `extensions/types.ts:1203-1244`):
/// project_trust, resources_discover, session_start, session_info_changed,
/// session_before_switch, session_before_fork, session_before_compact,
/// session_compact, session_shutdown, session_before_tree, session_tree,
/// context, before_provider_request, before_provider_headers,
/// after_provider_response, before_agent_start, agent_start, agent_end,
/// agent_settled, turn_start, turn_end, message_start, message_update,
/// message_end, tool_execution_start, tool_execution_update,
/// tool_execution_end, model_select, thinking_level_select, tool_call,
/// tool_result, user_bash, input.
///
/// `BeforeTuiStart` is **rpi-specific** (not a Pi category): dispatched once
/// before the interactive TUI is initialized, so extensions can prepare
/// (connect a server, load a resource) before the UI starts. Appended last so
/// existing discriminants keep their values (ABI-safe for already-compiled
/// plugins).
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventTag {
    ProjectTrust = 0,
    ResourcesDiscover = 1,
    SessionStart = 2,
    SessionInfoChanged = 3,
    SessionBeforeSwitch = 4,
    SessionBeforeFork = 5,
    SessionBeforeCompact = 6,
    SessionCompact = 7,
    SessionShutdown = 8,
    SessionBeforeTree = 9,
    SessionTree = 10,
    Context = 11,
    BeforeProviderRequest = 12,
    BeforeProviderHeaders = 13,
    AfterProviderResponse = 14,
    /// The start of a run, carrying the user prompt (`{"prompt", "imageCount",
    /// "sessionId", "host"}`). Fire-and-forget like every other tag: subscribe to
    /// *observe* the turn. To **change** the system prompt for the run, register a
    /// handler with `register_before_agent_start` — that slot carries an `out`
    /// pointer, which this fire-and-forget signature cannot.
    BeforeAgentStart = 15,
    AgentStart = 16,
    AgentEnd = 17,
    AgentSettled = 18,
    TurnStart = 19,
    /// End of one assistant turn, carrying a JSON `data` payload:
    /// `{"outcome":"stop"|"aborted"|"error", "stopReason":"<raw>",
    /// "toolResultCount":N, "pendingMessages":N}`.
    ///
    /// `outcome` is the normalized value to branch on: `stop` covers a normal
    /// stop, a tool-use continuation and a token-ceiling truncation; `aborted`
    /// means the run was cancelled; `error` covers every other termination.
    ///
    /// `pendingMessages` is how many user messages were still queued (steering
    /// + follow-up) when the turn settled — the data behind an "N queued"
    /// indicator.
    ///
    /// ABI note: hosts before this payload existed sent `turn_end` with an
    /// **empty** payload. Read it via `EventView::data_text()`, which returns
    /// `None` for an empty payload, so a consumer handles both without a
    /// version probe.
    TurnEnd = 20,
    MessageStart = 21,
    MessageUpdate = 22,
    MessageEnd = 23,
    ToolExecutionStart = 24,
    ToolExecutionUpdate = 25,
    ToolExecutionEnd = 26,
    ModelSelect = 27,
    ThinkingLevelSelect = 28,
    ToolCall = 29,
    ToolResult = 30,
    UserBash = 31,
    Input = 32,
    /// rpi-specific: dispatched before the interactive TUI initializes (not a
    /// Pi `on()` category). Appended last so existing discriminants are stable.
    BeforeTuiStart = 33,
    /// Pi `on()` category: dispatched when the TUI shows an interactive prompt
    /// (selector, dialog, etc.) that blocks agent work.
    UiPromptStart = 34,
    /// Pi `on()` category: dispatched when the TUI prompt is dismissed.
    UiPromptEnd = 35,
    /// rpi-specific (not a Pi `on()` category): dispatched whenever the
    /// interactive prompt editor's **text changes** — typing, pasting, deleting,
    /// or a programmatic rewrite. Appended last so existing discriminants are
    /// stable. The payload is `{"chars":N,"empty":bool}`; the draft text itself
    /// is deliberately not shipped, because subscribers (a voice extension
    /// barging in on playback) only need to know *that* the user is composing.
    EditorChange = 36,

    /// Turn-end **payload** event, separate from the [`EventTag::TurnEnd`]
    /// lifecycle tag.
    ///
    /// `TurnEnd` may be sent by a host built against a pre-payload SDK, which
    /// writes it with [`StablePluginEvent::empty`] — a 1-byte write into a
    /// union whose `data` arm is a 16-byte `StbString`. Reading `payload.data`
    /// for such a host would read uninitialized memory, and the ABI handshake
    /// cannot distinguish the two hosts. Carrying the payload under its own tag
    /// removes the ambiguity: a host that does not support it never sends this
    /// tag, so the read is only reachable on hosts that do.
    ///
    /// Appended last so every existing discriminant stays stable.
    TurnEndPayload = 37,
}

/// Number of event categories — `38` (33 Pi `on()` categories + 1 rpi-specific
/// [`EventTag::BeforeTuiStart`] + 2 UI prompt events + 2 rpi-specific payload
/// tags: [`EventTag::EditorChange`] and [`EventTag::TurnEndPayload`]). A test
/// asserts `EVENT_TAG_COUNT == 38` so a future edit that adds/removes a tag is
/// caught.
pub const EVENT_TAG_COUNT: usize = 38;

/// The application name of the host that loads plugins: `"rpi"`.
///
/// This is the **contract's** copy of the host identity, and the host's
/// `APP_NAME` is defined in terms of it, so the two cannot drift. An extension
/// that labels its own output (a trace name, a tag, a `service.name`) should
/// derive from this rather than hardcode a brand — it has no other way to learn
/// what it is embedded in.
///
/// [`HOST_VERSION`] is the matching version. Both are also handed to plugins at
/// runtime in the `BeforeAgentStart` payload's `host` object, which is what an
/// extension should prefer: that value always describes the process actually
/// running, whereas these constants describe the host the plugin was *built*
/// against.
pub const HOST_NAME: &str = "rpi";

/// Version of the [`HOST_NAME`] host that this SDK ships with.
///
/// Because every workspace crate shares one version, this is the host's version
/// as of this SDK release — good for a user agent or a fallback label, and
/// superseded at runtime by the `host.version` field of the `BeforeAgentStart`
/// payload.
/// A preview build sets `RPI_BUILD_VERSION` so the executable and plugin
/// bridge report the full prerelease version without changing the checked-in
/// Cargo workspace version. Empty values are ignored for normal builds.
pub const HOST_VERSION: &str = match option_env!("RPI_BUILD_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

/// Environment variable carrying the id of the session this process serves.
///
/// The host **rewrites** it whenever a session becomes active — at startup and
/// on every in-process swap (`/import`, fork, switch) — so the value always
/// names the session currently being served. It is not an embedder override:
/// a value inherited from a parent process would otherwise make a child `rpi`
/// report its ancestor's session forever. Embedders that need to pin the id set
/// it after the session is active rather than before.
///
/// The id is a plain UTF-8 string (no NUL), which is what makes writing it with
/// `std::env::set_var` sound.
pub const SESSION_ID_ENV: &str = "RPI_SESSION_ID";

/// Environment variable a tracing extension publishes to name the trace a
/// *nested* `rpi` should attach to, and reads back to decide it is a subagent.
///
/// The name is `rpi-langfuse`'s (it owns the `LANGFUSE_` prefix), but the
/// variable is declared here because **three** parties have to agree on it and
/// they live in different crates, two of them in different repositories:
///
/// - the extension writes it (so a launcher can attach a nested run),
/// - the host's `bash`/`powershell` must *not* pass it on to a shell (or a plain
///   `rpi` started from one mistakes itself for a subagent), and
/// - a launcher may set it deliberately, which is the supported nesting path.
///
/// Declaring it once here is what keeps those three in step. The host builds its
/// exclusion list from these declarations, so dropping or renaming the family
/// ([`SUBAGENT_PARENT_ENV`]) is a compile error there rather than a silently
/// re-opened leak, and a newly added member is excluded without the host having
/// to be told. What the compiler still cannot check is the string itself, since
/// `rpi-langfuse` lives in another repository and matches on the *value* — that
/// is pinned by a test. See [`SUBAGENT_PARENT_ENV`] for the whole family.
pub const SUBAGENT_PARENT_TRACE_ID_ENV: &str = "LANGFUSE_PI_PARENT_TRACE_ID";

/// See [`SUBAGENT_PARENT_TRACE_ID_ENV`]. The parent turn's root observation id.
pub const SUBAGENT_PARENT_SPAN_ID_ENV: &str = "LANGFUSE_PI_PARENT_SPAN_ID";

/// See [`SUBAGENT_PARENT_TRACE_ID_ENV`]. The parent's session id.
pub const SUBAGENT_PARENT_SESSION_ID_ENV: &str = "LANGFUSE_PI_PARENT_SESSION_ID";

/// See [`SUBAGENT_PARENT_TRACE_ID_ENV`]. Nesting depth, so a grandchild knows
/// how far down it is.
pub const SUBAGENT_PARENT_DEPTH_ENV: &str = "LANGFUSE_PI_PARENT_DEPTH";

/// Every [`SUBAGENT_PARENT_TRACE_ID_ENV`] sibling, as one slice.
///
/// A host that excludes this channel from a spawned shell should cover the whole
/// slice rather than restating the names, and assert it does — a new entry here
/// that is not excluded is the failure mode this array exists to make testable.
pub const SUBAGENT_PARENT_ENV: &[&str] = &[
    SUBAGENT_PARENT_TRACE_ID_ENV,
    SUBAGENT_PARENT_SPAN_ID_ENV,
    SUBAGENT_PARENT_SESSION_ID_ENV,
    SUBAGENT_PARENT_DEPTH_ENV,
];

/// No-payload marker for events that carry none (e.g. `session_shutdown`).
/// Carries a dummy byte so the empty-struct isn't flagged FFI-unsafe by
/// `improper_ctypes` (zero-sized C structs are rejected regardless of `repr(C)`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventEmpty {
    _opaque: u8,
}

impl EventEmpty {
    /// The one no-payload instance.
    pub const INSTANCE: EventEmpty = EventEmpty { _opaque: 0 };
}

impl Default for EventEmpty {
    fn default() -> Self {
        Self::INSTANCE
    }
}

/// A serialized message lifecycle payload (`message_start`/`message_update`/
/// `message_end`). `message` is JSON. For `message_update`, it follows native
/// Pi's envelope and carries `assistantMessageEvent`; streaming consumers must
/// read its real `text_delta.delta` instead of diffing a cumulative snapshot.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventMessage {
    pub message: StbString,
}

/// A tool-call payload (`tool_call`, `tool_execution_start`/`update`).
/// `tool_call_id` + `tool_name` are raw strings; `params` is the JSON args.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventToolCall {
    pub tool_call_id: StbString,
    pub tool_name: StbString,
    pub params: StbString,
}

/// A tool-result payload (`tool_result`, `tool_execution_end`).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventToolResult {
    pub tool_call_id: StbString,
    pub tool_name: StbString,
    pub result: StbString,
    pub is_error: u8,
}

/// An error/failure payload.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventError {
    pub message: StbString,
}

/// A generic JSON-data payload for the long-tail events whose structured shape
/// the host serializes wholesale (`context`, `before_provider_request`, model
/// select, resources_discover response, etc.). The plugin reads the fields it
/// needs.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct EventData {
    pub data: StbString,
}

/// Payload union for [`StablePluginEvent`]. All variants are `#[repr(C)]` structs
/// of [`StbString`] / primitives (Copy), so the union is Copy. Discriminate by
/// [`StablePluginEvent::tag`] before reading.
#[repr(C)]
#[derive(Clone, Copy)]
pub union EventPayload {
    pub empty: EventEmpty,
    pub message: EventMessage,
    pub tool_call: EventToolCall,
    pub tool_result: EventToolResult,
    pub error: EventError,
    pub data: EventData,
}

/// One event dispatched to a plugin handler. The host translates its native
/// `AgentEvent` / `HarnessEvent` into this and calls every registered handler
/// for the `tag`. Event buffers are borrowed during fan-out: handlers must not
/// free them or retain their pointers. The host frees them after all handlers
/// return. Use `events::EventView` to retain owned payload copies.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct StablePluginEvent {
    pub tag: EventTag,
    pub payload: EventPayload,
}

impl StablePluginEvent {
    /// Build a no-payload event.
    pub fn empty(tag: EventTag) -> Self {
        Self {
            tag,
            payload: EventPayload {
                // Initialize the **largest** union member, not `EventEmpty`.
                //
                // `EventPayload` is a union: writing only `empty` (1 byte)
                // leaves the remaining bytes — which `data` (`StbString`:
                // ptr + len) would read — uninitialized. A reader that checks
                // the tag cannot know whether *this* host wrote the `data` arm,
                // and a tag an older host sent as no-payload must still be
                // readable as "no data".
                //
                // Writing an empty `StbString` here makes every subsequent
                // `payload.data.data` read defined, encoding "no payload" as an
                // empty string rather than as indeterminate bytes.
                data: EventData {
                    data: StbString::empty(),
                },
            },
        }
    }

    /// Build a message event.
    pub fn message(tag: EventTag, message: StbString) -> Self {
        debug_assert!(matches!(
            tag,
            EventTag::MessageStart | EventTag::MessageUpdate | EventTag::MessageEnd
        ));
        Self {
            tag,
            payload: EventPayload {
                message: EventMessage { message },
            },
        }
    }

    /// Build a tool-call event.
    pub fn tool_call(
        tag: EventTag,
        tool_call_id: StbString,
        tool_name: StbString,
        params: StbString,
    ) -> Self {
        debug_assert!(matches!(
            tag,
            EventTag::ToolCall | EventTag::ToolExecutionStart | EventTag::ToolExecutionUpdate
        ));
        Self {
            tag,
            payload: EventPayload {
                tool_call: EventToolCall {
                    tool_call_id,
                    tool_name,
                    params,
                },
            },
        }
    }

    /// Build a tool-result event.
    pub fn tool_result(
        tag: EventTag,
        tool_call_id: StbString,
        tool_name: StbString,
        result: StbString,
        is_error: bool,
    ) -> Self {
        debug_assert!(matches!(
            tag,
            EventTag::ToolResult | EventTag::ToolExecutionEnd
        ));
        Self {
            tag,
            payload: EventPayload {
                tool_result: EventToolResult {
                    tool_call_id,
                    tool_name,
                    result,
                    is_error: is_error as u8,
                },
            },
        }
    }

    /// Build an error event.
    pub fn error(tag: EventTag, message: StbString) -> Self {
        Self {
            tag,
            payload: EventPayload {
                error: EventError { message },
            },
        }
    }

    /// Build a generic data event (JSON in `data`).
    pub fn data(tag: EventTag, data: StbString) -> Self {
        Self {
            tag,
            payload: EventPayload {
                data: EventData { data },
            },
        }
    }
}

/// Return codes an [`EventHandlerFn`] may return.
///
/// `0` means success; the host continues to the next handler. A **nonzero**
/// return means the handler handled an error — the host logs it and (for the
/// ordinary agent/observe fan-out) continues to other handlers (one handler's
/// error does not abort the fan-out, mirroring pi's per-handler try/catch).
///
/// [`EVENT_HANDLER_ABORT`] is the **veto** code: the handler wants to stop the
/// current lifecycle phase. It is honored only by the host's lifecycle
/// dispatch (e.g. `before_tui_start` / `session_start` / `session_shutdown`);
/// the ordinary observe fan-out treats it like any other nonzero (log +
/// continue), because the agent loop must not be vetoed mid-run.
pub const EVENT_HANDLER_CONTINUE: i32 = 0;
/// The handler handled an error but the fan-out should continue (default
/// nonzero semantics — equivalent to any other nonzero code).
pub const EVENT_HANDLER_ERROR: i32 = 1;
/// **Veto**: stop the current lifecycle phase. Honored only by the host's
/// lifecycle dispatch; the observe fan-out logs + continues (see the module
/// docs on [`EVENT_HANDLER_CONTINUE`]).
pub const EVENT_HANDLER_ABORT: i32 = 2;
/// **Claim**: the handler consumed this event and the host should not fall back
/// to its own default handling. Honored only by dispatch paths that ask
/// extensions to arbitrate (currently `EventTag::Input` key routing, via
/// [`EVENT_HANDLER_CLAIMED`]); the ordinary observe fan-out treats it like any
/// other nonzero (log + continue).
///
/// Lets a handler subscribe to a key yet decline it while its feature is off:
/// return [`EVENT_HANDLER_CONTINUE`] to pass the key through to normal editor
/// handling, or this to swallow it.
pub const EVENT_HANDLER_CLAIMED: i32 = 3;

/// Handler fn pointer registered via `register_event_handler(tag, handler)`.
/// `user_data` is the plugin's opaque context. Return `0` on success; nonzero
/// signals a handled error (the host logs it; dispatch continues to other
/// handlers — one handler's error does not abort the fan-out). The one
/// exception: when the host dispatches a **lifecycle** event through its
/// veto-aware path, returning [`EVENT_HANDLER_ABORT`] stops the fan-out and
/// aborts that phase (see the constants above).
pub type EventHandlerFn = extern "C" fn(event: StablePluginEvent, user_data: *mut c_void) -> i32;

/// `resources_discover` handler signature (B5b). Unlike [`EventHandlerFn`]
/// (fire-and-forget, `i32` only), this carries an owning `out` so the plugin
/// can hand `{skillPaths, promptPaths, themePaths}` back to the host. `cwd` and
/// `reason` are borrowed inputs ([`StbStringRef`]); `out` is plugin-produced
/// and reclaimed via the `plugin_free_string` the host stored alongside the
/// handler at registration. `user_data` is the plugin's opaque context. Returns
/// `0` on success (host reads `out`); nonzero on a handled error (host logs +
/// skips this handler, fan-out continues — mirrors pi `runner.ts:1179-1188`).
pub type ResourcesDiscoverFn = extern "C" fn(
    cwd: StbStringRef,
    reason: StbStringRef,
    out: *mut StbString,
    user_data: *mut c_void,
) -> i32;

/// `before_agent_start` handler signature. Unlike [`EventHandlerFn`]
/// (fire-and-forget, `i32` only), this carries an owning `out` so the plugin can
/// hand back a system prompt to install for the run — pi's
/// `BeforeAgentStartEventResult` (`extensions/types.ts:1394`), whose
/// `systemPrompt` becomes `forceSystemPrompt` (`runner.ts:1347`).
///
/// `event_json` is a borrowed envelope with the same fields the
/// [`EventTag::BeforeAgentStart`] broadcast carries (`prompt`, `imageCount`,
/// `sessionId`, `host`) plus the live `systemPrompt` the run would otherwise
/// use. `out` is plugin-produced JSON `{"systemPrompt": "..."}` (or an empty
/// object for "no change"), reclaimed via the `plugin_free_string` the host
/// stored at registration.
///
/// Returns `0` on success (host reads `out`); nonzero on a handled error (host
/// logs the plugin's message and leaves the prompt untouched, then continues the
/// fan-out — mirrors pi, which isolates a throwing handler).
///
/// **Replacement, not append**: the returned text becomes the system prompt. A
/// plugin that wants to append reads `event_json.systemPrompt` and returns the
/// two concatenated, which is what pi requires of its extensions too.
/// SAFETY: the plugin warrants `user_data` is valid for the registry's lifetime
/// and the handler is callable from any thread.
pub type BeforeAgentStartFn =
    extern "C" fn(event_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// JSON header transform with the same output ownership and thread-safety
/// contract as [`BeforeAgentStartFn`]. See [`PluginApi::register_before_provider_headers`].
pub type BeforeProviderHeadersFn =
    extern "C" fn(event_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// `tool_result` transform signature: pi's `tool_result` handler, which may
/// return changed `content`, `structuredContent` or `details` for a finished tool call
/// (`ToolResultEventResult`). The [`EventTag::ToolResult`] broadcast only
/// observes.
///
/// `event_json` is a borrowed envelope `{"toolCallId", "toolName", "input",
/// "content", "details", "isError"}`: `input` holds the arguments the tool ran with,
/// `content` is the result in the shape a plugin tool returns (`text` and
/// `image` blocks, `image` carrying base64 `data` and `mimeType`). `out` is
/// plugin-produced JSON with the fields to replace, `{"content": [...]}`,
/// `{"details": ...}` or `{"structuredContent": ...}` in any combination.
/// The optional `structuredContent` field in the event can hold any JSON value,
/// including null. Replacing `content` without supplying `structuredContent`
/// clears it before the next handler. An empty patch preserves all fields.
/// The host reclaims output via `plugin_free_string` given at registration.
///
/// Handlers chain in registration order, each seeing the previous one's
/// result. A nonzero return or a panic leaves the result as it was and the
/// fan-out continues. The `rpi` host offers every finished result, including
/// error results and immediate preparation failures such as argument-schema
/// validation or a missing tool (`"isError": true`, for example a bash exit
/// != 0 with its output); a transform cannot change whether the call failed.
/// The reason of a call vetoed by a `ToolCall` handler is offered too, as the
/// text of an error result with `"details": {"blocked": true}`; the first
/// non-empty `text` block returned becomes the reason the model reads. If the
/// transforms cannot run, including when `/reload` invalidates the captured
/// snapshot before dispatch, the host withholds the result rather than pass it
/// on. Recorded calls keep their recorded result without running hooks again.
/// Handlers run on a blocking thread, so slow work (re-encoding an image) does
/// not stall the runtime.
///
/// SAFETY: the plugin warrants `user_data` is valid for the registry's lifetime
/// and the handler is callable from any thread.
pub type ToolResultFn =
    extern "C" fn(event_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// Argument suggester for the TUI autocomplete pipeline (see
/// [`PluginApi::register_argument_suggester`]). Same JSON-in/JSON-out shape as
/// [`ToolResultFn`]: the request is borrowed and must not be freed; `out` is
/// plugin-owned and reclaimed via the registered `plugin_free_string`.
pub type ArgumentSuggesterFn =
    extern "C" fn(request_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

// ---------------------------------------------------------------------------
// Runtime actions — uniform JSON-RPC dispatch by RuntimeActionId
// ---------------------------------------------------------------------------

/// Identifier for a host runtime action the plugin may invoke via
/// `PluginApi::runtime_action`. One slot dispatches all actions; the numeric
/// id crosses the FFI boundary as a `u32` and the host validates it with
/// [`TryFrom<u32>`] before constructing this enum. Args/results cross as JSON
/// strings.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeActionId {
    /// Send `message` (stored AgentMessage or Pi customType/content/display/
    /// details) or `text`. Options `triggerTurn` and `deliverAs` can be flat or
    /// nested under `options`. Default: idle append, active steer. Use explicit
    /// `triggerTurn: true` to start an idle run. `nextTurn` always defers.
    /// A top-level `expected: {sessionId}` rejects delivery if the session
    /// changed before admission. Require `GetSessionBranch` to report
    /// `scopedSend: true` before using this guard.
    SendMessage = 0,
    /// Send user `text`, starting an idle run by default. Accepts the same
    /// delivery options and top-level session guard as [`Self::SendMessage`].
    SendUserMessage = 1,
    /// Append without starting a run. `{"customType": ..., "data": ...}` stores
    /// extension data; `{"message": ...}` queues context until the active turn
    /// settles. The returned `entryId` can be reserved before its entry exists.
    AppendEntry = 2,
    SetSessionName = 3,
    /// Pass `{"includeMetadata":true}` to also request `catalog` on supporting
    /// hosts. `liveOnly` filters that list. `includeSchemas` includes parameters.
    /// A registration worker may pass `{"livePublication":["name"]}` for an
    /// owner-only preflight. On reviewed hosts this records proposed names and
    /// returns `reviewed`, `allowed` names and `current` tokens for this owner.
    /// It never grants access. Do not forward the response to the model.
    /// `{"liveDiscovery":"anchor_tool"}` from a registration worker returns
    /// `liveDiscovery` with the host tool context when the anchor is active.
    /// Require `projectStartupApproved: true` before starting background
    /// processes from project configuration. Missing context disables startup.
    GetActiveTools = 4,
    SetActiveTools = 5,
    /// Args: `{"model": id}`, or `{"modelAndThinking": {"model": id, "level": label}}`
    /// to change both settings or neither. Older hosts reject the combined form.
    SetModel = 6,
    GetThinkingLevel = 7,
    SetThinkingLevel = 8,
    Compact = 9,
    GetSystemPrompt = 10,
    NewSession = 11,
    Fork = 12,
    NavigateTree = 13,
    SwitchSession = 14,
    Reload = 15,
    /// Read a parsed CLI flag by name. Args: `{"name":"flag"}`; result:
    /// `{"value": <bool|string|null>}`.
    GetCliFlag = 16,
    /// Open/poll/cancel a host-provided interactive UI request. The payload is
    /// a JSON object with `op` (`open`, `poll`, or `cancel`) and a unique
    /// `requestId`; hosts without an attached TUI return an explicit error.
    UiDialog = 17,
    /// Publish a short status string for the host's UI (TUI footer).
    /// Args: `{"key":"langfuse","value":"langfuse ✓ (trace sent)"}`; an
    /// empty/absent `value` clears that key. Result: `{"ok":true,"changed":bool}`.
    /// Headless hosts accept the write but have nothing to render.
    /// Legacy footer text (`key`, `value`). Use UiComponent for registered UI.
    SetStatus = 18,
    /// Put text into the interactive editor (the prompt input box) instead of
    /// sending it. Args: `{"text":"...", "mode":"append"|"replace",
    /// "autoSendMs": 3000}` (omit/`0` for manual send only). Result:
    /// `{"ok":true,"chars":N}`. A headless host has no editor and accepts the
    /// write without rendering it, mirroring [`RuntimeActionId::SetStatus`].
    SetEditorText = 19,
    /// Query custom entries on the current main branch. Args:
    /// `{"customTypes":["durable-state","other-custom-type"],"afterSeq":42,
    /// "limit":20,"order":"newestFirst"}`. `customTypes` is required and
    /// non-empty; the other fields are optional. Default order: `oldestFirst`.
    /// `afterSeq` is exclusive: `seq > afterSeq` for oldestFirst, `seq < afterSeq`
    /// for newestFirst. Ordering and
    /// limit apply globally across types, within the selected branch only.
    /// Result: `{"entries":[...],"count":N,"filtered":true}`. Empty `{}`,
    /// unknown keys and legacy `customType`/`custom_type`/`custom_types`/
    /// `after_seq` query arguments are errors, including mixed old/new requests.
    /// This does not change AppendEntry's singular `customType` write argument.
    /// Type identifiers match exactly (including case and whitespace).
    /// Consumers must require `filtered == true`: older ABI-compatible hosts
    /// may ignore the query and return the unfiltered branch instead.
    GetSessionBranch = 20,
    /// Inspect or finish a plugin-owned stdio server lifecycle. Args:
    /// `{"op":"status"}` or `{"op":"finish","exitCode":0}`. Only the
    /// declaring owner may finish; the host performs normal session shutdown.
    StdioLifecycle = 21,
    /// Plugin-owned text component lifecycle and content updates.
    UiComponent = 22,
    /// Safe live execution metadata (no credentials, endpoints or headers).
    /// Args: `{}`; result: model identity, thinkingLevel, tools, cwd, sessionId.
    GetExecutionContext = 23,
    // Wire id 24 is retired and must not be reused.
    /// Read-only, host-managed side question. Registration-level commands may
    /// use start(question), status, cancel, hide and show. Never changes the
    /// main transcript or its queues. Presentation and execution stay in host.
    SideQuestion = 25,
    /// Enumerate the registered slash commands. Args: `{}`; result:
    /// `{"commands":[{"name":"…","description":"…","source":"builtin"|"extension"|"prompt"}]}`.
    ///
    /// Worth having as an action because the ABI had no way to enumerate
    /// commands at all: a remote client saw an empty completion list and could
    /// not tell it apart from "this host has no commands". `GetActiveTools` is
    /// about tools, not slash commands.
    ///
    /// A host with no extension registry returns an **empty list** rather than
    /// an error: "none registered" is a real answer, and a client should
    /// degrade to "no completion available" instead of surfacing a failure.
    ///
    /// `source` is `builtin` for the host's own commands, `extension` for ones
    /// a plugin registered, and `prompt` for a prompt template; clients use it
    /// to decide how to dispatch a chosen entry.
    ListCommands = 26,
    /// Abort the current run on the main lane. Args: `{}`; result:
    /// `{"aborted": true, "runId": "…"}` when a run was cancelled, or
    /// `{"aborted": false}` when the lane was already idle — aborting an idle
    /// lane is a no-op, not an error, so a plugin's stop button is idempotent.
    ///
    /// The abort is cooperative: the host observes the cancellation at its next
    /// await point, so the run may emit further stream events after this action
    /// returns.
    ///
    /// Queued messages the user staged during the run are **reclaimed** as part
    /// of the abort and returned in `steer` / `followUp`, because the loop
    /// drains that queue into the transcript when it observes the cancellation
    /// (see `agent_loop`'s `drain_steering`). A caller with a remote queue
    /// restores them instead of losing them.
    ///
    /// Each entry is `{"text": "…", "images": [{mediaType, data}]}` — text and
    /// its own attachments together. A flat image list would lose the pairing
    /// as soon as two queued messages carry different pictures.
    Abort = 27,
    /// Relay host UI-dialog requests to an external UI.
    ///
    /// Args:
    /// * `{"op":"take"}` — take every request the host has **not** reserved for
    ///   a plugin (i.e. ids that do not start with the reserved prefix),
    ///   removing them from the mailbox. Result:
    ///   `{"requests":[{"requestId","toolCallId","ui"}]}` (possibly empty).
    /// * `{"op":"respond","requestId":"…","answer":…}` and
    ///   `{"op":"cancel","requestId":"…"}` — behave like the corresponding
    ///   `UiDialog` ops.
    ///
    /// Exists because the TUI and plugins share one dialog mailbox: without a
    /// relay, a third-party extension's question pops up on the terminal while
    /// the user is watching a remote client, and is effectively lost.
    RelayUiDialog = 28,
    /// Finish the current turn, then stop — the gentle counterpart of `Abort`.
    ///
    /// `Abort` interrupts the in-flight provider call and running tools; this
    /// only prevents the loop from starting another turn, so the current answer
    /// is not truncated. That is what a user means by "stop after this round".
    ///
    /// Args: `{}`; result: `{"requested": true}`.
    ///
    /// The flag is one-shot: it is consumed at the next turn boundary and
    /// cleared when a new run starts. Setting it while idle is a harmless no-op.
    StopRound = 29,
    /// Invocation-bound nested tool execution (protocol version 1).
    ToolProgram = 30,
    /// Re-read the model/provider catalog from disk **without** reloading
    /// extensions.
    ///
    /// Why this exists next to `Reload` (`15`): `Reload` re-runs extension
    /// discovery and swaps the whole `ExtensionSession`. That swap invalidates
    /// the old `RegistrySnapshot`, so the **in-flight run** — which captured
    /// its emitter at run start — silently stops receiving plugin events
    /// (`dispatch_to_handlers` drops everything from a stale snapshot). The
    /// TUI keeps rendering (it uses the broadcast emitter), so the session
    /// looks alive while every plugin event is dead until the next run.
    ///
    /// `ReloadModels` is the cheap counterpart: it re-reads `models.json`,
    /// re-resolves the provider catalog and swaps the runtime bindings, but
    /// **never touches the extension registry, the emitter, or the event
    /// snapshot**. A running turn is unaffected.
    ///
    /// Args: `{}`; result: `{"models": <count>}`.
    ReloadModels = 31,
    /// Read the interactive prompt editor's current draft (pi's
    /// `ui.getEditorText`).
    ///
    /// Args: `{}`; result: `{"text": "…"}`. Never an error: a host with no
    /// editor (RPC, print, headless) returns an empty string, so a plugin can
    /// degrade instead of branching on the failure.
    ///
    /// This is the pull counterpart of [`EventTag::EditorChange`], which
    /// deliberately ships no draft text. An extension that needs the draft when
    /// *it* decides to look (rather than on every keystroke) calls this; one
    /// that wants to contribute candidates registers an autocomplete provider
    /// through [`PluginApi::register_autocomplete_provider`].
    GetEditorText = 32,
    /// Start or control an independent, invocation-bound, in-memory run.
    /// Start takes `input`, `maxTurns` (0 disables the ceiling, otherwise 1–32),
    /// `timeoutSeconds` (10–1800), and optional `tools`.
    /// Poll, cancel and dispose take `runId`. The caller must dispose finished
    /// runs. Tool selection can only narrow the parent's active tools.
    IndependentRun = 33,
    /// Publish a one-way UI notification with `message` and optional
    /// `notifyType` (`info`, `warning`, or `error`). The action acknowledges
    /// queueing without waiting for the user's response.
    UiNotify = 34,
    /// Read the current main session context estimate, window and compaction
    /// settings. Accepts `{}`. No messages, credentials or control handles.
    GetContextUsage = 35,
    /// Declare a connecting namespace for this plugin registration.
    RegisterPendingNamespace = 36,
    /// Settle a namespace with its name, generation and ready or failed status.
    SettlePendingNamespace = 37,
    /// List connecting namespaces owned by this registration.
    GetPendingNamespaces = 38,
    /// Append a user-granted plugin usage adjustment. Host supplies identity.
    AppendUsage = 39,
    /// Read the effective non-secret session settings. Takes an empty object.
    GetSettings = 40,
    /// Read the active model and protocol capabilities. Takes an empty object.
    GetCapabilities = 41,
}

/// Error returned when a plugin passes a numeric runtime-action id that this
/// ABI does not define.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownRuntimeActionId(pub u32);

impl core::fmt::Display for UnknownRuntimeActionId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "unknown runtime action id {}", self.0)
    }
}

impl std::error::Error for UnknownRuntimeActionId {}

impl TryFrom<u32> for RuntimeActionId {
    type Error = UnknownRuntimeActionId;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::SendMessage),
            1 => Ok(Self::SendUserMessage),
            2 => Ok(Self::AppendEntry),
            3 => Ok(Self::SetSessionName),
            4 => Ok(Self::GetActiveTools),
            5 => Ok(Self::SetActiveTools),
            6 => Ok(Self::SetModel),
            7 => Ok(Self::GetThinkingLevel),
            8 => Ok(Self::SetThinkingLevel),
            9 => Ok(Self::Compact),
            10 => Ok(Self::GetSystemPrompt),
            11 => Ok(Self::NewSession),
            12 => Ok(Self::Fork),
            13 => Ok(Self::NavigateTree),
            14 => Ok(Self::SwitchSession),
            15 => Ok(Self::Reload),
            16 => Ok(Self::GetCliFlag),
            17 => Ok(Self::UiDialog),
            18 => Ok(Self::SetStatus),
            19 => Ok(Self::SetEditorText),
            20 => Ok(Self::GetSessionBranch),
            21 => Ok(Self::StdioLifecycle),
            22 => Ok(Self::UiComponent),
            23 => Ok(Self::GetExecutionContext),
            25 => Ok(Self::SideQuestion),
            26 => Ok(Self::ListCommands),
            27 => Ok(Self::Abort),
            28 => Ok(Self::RelayUiDialog),
            29 => Ok(Self::StopRound),
            30 => Ok(Self::ToolProgram),
            31 => Ok(Self::ReloadModels),
            32 => Ok(Self::GetEditorText),
            33 => Ok(Self::IndependentRun),
            34 => Ok(Self::UiNotify),
            35 => Ok(Self::GetContextUsage),
            36 => Ok(Self::RegisterPendingNamespace),
            37 => Ok(Self::SettlePendingNamespace),
            38 => Ok(Self::GetPendingNamespaces),
            39 => Ok(Self::AppendUsage),
            40 => Ok(Self::GetSettings),
            41 => Ok(Self::GetCapabilities),
            other => Err(UnknownRuntimeActionId(other)),
        }
    }
}

impl RuntimeActionId {
    /// Every defined action, in ascending id order.
    ///
    /// Kept next to `TryFrom` so adding a variant has one obvious place to
    /// update. The host's trampoline ceiling and the id-consistency tests both
    /// derive from [`Self::MAX`], so a forgotten bump fails a test instead of
    /// silently making the newest action unreachable.
    pub const ALL: &'static [RuntimeActionId] = &[
        Self::SendMessage,
        Self::SendUserMessage,
        Self::AppendEntry,
        Self::SetSessionName,
        Self::GetActiveTools,
        Self::SetActiveTools,
        Self::SetModel,
        Self::GetThinkingLevel,
        Self::SetThinkingLevel,
        Self::Compact,
        Self::GetSystemPrompt,
        Self::NewSession,
        Self::Fork,
        Self::NavigateTree,
        Self::SwitchSession,
        Self::Reload,
        Self::GetCliFlag,
        Self::UiDialog,
        Self::SetStatus,
        Self::SetEditorText,
        Self::GetSessionBranch,
        Self::StdioLifecycle,
        Self::UiComponent,
        Self::GetExecutionContext,
        Self::SideQuestion,
        Self::ListCommands,
        Self::Abort,
        Self::RelayUiDialog,
        Self::StopRound,
        Self::ToolProgram,
        Self::ReloadModels,
        Self::GetEditorText,
        Self::IndependentRun,
        Self::UiNotify,
        Self::GetContextUsage,
        Self::RegisterPendingNamespace,
        Self::SettlePendingNamespace,
        Self::GetPendingNamespaces,
        Self::AppendUsage,
        Self::GetSettings,
        Self::GetCapabilities,
    ];

    /// The highest defined action id.
    ///
    /// The FFI trampoline rejects anything above it, so this must track the
    /// variants — deriving it here (rather than at each call site) is what makes
    /// forgetting impossible.
    pub const MAX: u32 = {
        let mut max = 0u32;
        let mut i = 0;
        while i < Self::ALL.len() {
            let id = Self::ALL[i] as u32;
            if id > max {
                max = id;
            }
            i += 1;
        }
        max
    };
}

/// Read the current session settings projection. Older hosts return status 2.
#[cfg(feature = "json")]
pub fn get_settings(api: &PluginApi) -> Result<serde_json::Value, i32> {
    let (rc, text) = call_action!(api, RuntimeActionId::GetSettings, "{}");
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}
/// Read protocol and live registration metadata without credentials or endpoints.
#[cfg(feature = "json")]
pub fn get_capabilities(api: &PluginApi) -> Result<serde_json::Value, i32> {
    let (rc, text) = call_action!(api, RuntimeActionId::GetCapabilities, "{}");
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}

/// A provider-independent usage adjustment. The host supplies identity and branch fields.
#[cfg(feature = "json")]
#[derive(Clone, Copy, Debug)]
pub struct UsageRecord<'a> {
    pub kind: &'a str,
    pub usage: &'a serde_json::Value,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub note: Option<&'a str>,
}

#[cfg(feature = "json")]
impl UsageRecord<'_> {
    /// Submit once. Do not automatically retry an uncertain write.
    pub fn append(&self, api: &PluginApi) -> Result<serde_json::Value, i32> {
        append_usage(
            api,
            self.usage,
            self.kind,
            self.provider,
            self.model,
            self.note,
        )
    }
}

/// Submit a separate usage adjustment. Status 2 means the host lacks action 39.
/// Never retry a write whose outcome is uncertain.
#[cfg(feature = "json")]
pub fn append_usage(
    api: &PluginApi,
    usage: &serde_json::Value,
    kind: &str,
    provider: Option<&str>,
    model: Option<&str>,
    note: Option<&str>,
) -> Result<serde_json::Value, i32> {
    let mut payload = serde_json::json!({"usage": usage, "kind": kind});
    if let Some(value) = provider {
        payload["provider"] = serde_json::Value::String(value.into());
    }
    if let Some(value) = model {
        payload["model"] = serde_json::Value::String(value.into());
    }
    if let Some(value) = note {
        payload["note"] = serde_json::Value::String(value.into());
    }
    let (rc, text) = call_action!(api, RuntimeActionId::AppendUsage, &payload.to_string());
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}

impl From<RuntimeActionId> for u32 {
    fn from(value: RuntimeActionId) -> Self {
        value as u32
    }
}

/// Runtime-action signature: `runtime_action(action_id, args_json, out,
/// user_data) -> i32`. `args_json` is a borrowed input ([`StbStringRef`]); `out`
/// is an owning output ([`StbString`]) the host produces and the plugin frees
/// via the host's `free_string`. `action_id` is deliberately a raw `u32`, not a
/// Rust enum: an unknown value must be rejected as a normal protocol error
/// rather than materializing an invalid enum discriminant. Returns `0` on
/// success, nonzero on error.
pub type RuntimeActionFn = extern "C" fn(
    action_id: u32,
    args_json: StbStringRef,
    out: *mut StbString,
    user_data: *mut c_void,
) -> i32;

// ---------------------------------------------------------------------------
// PluginApi — host-provided API struct the plugin calls
// ---------------------------------------------------------------------------

/// A generic command-handler fn (for `register_command`). `args_json` is a
/// borrowed `{"args":"...","command":"/..."}` envelope; `out` is owning
/// JSON output reclaimed with the host `free_string`. The TUI understands
/// `{kind:"message",text}`, `{kind:"selector",items:[...]}`,
/// `{kind:"editor",initialText}`, and `{kind:"input",title,placeholder}`
/// responses; selector/editor/input submissions call the same handler with an
/// `action` field in `args`. `user_data` is the registering plugin's opaque
/// runtime handle (or null when no action bridge exists), scoped to that
/// registration. Pass it to runtime_action; never cache it across registrations.
pub type CommandHandlerFn =
    extern "C" fn(args_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// A plugin autocomplete provider, stacked on top of the host's built-in one
/// (pi's `ui.addAutocompleteProvider`).
///
/// `query_json` is a borrowed envelope:
///
/// ```json
/// {"text":"#Bud","cursor":4,"line":"#Bud","linePrefix":"#Bud"}
/// ```
///
/// `text` is the whole draft, `cursor` a **byte** offset into it (UTF-8 boundary
/// aligned), `line` the current line, `linePrefix` the text before the caret on
/// that line. Return code `0` means "here are suggestions" and `out` must hold
/// (owning, reclaimed with the `plugin_free_string` passed to
/// [`PluginApi::register_autocomplete_provider`]):
///
/// ```json
/// {"items":[{"text":"#Budget.xlsx","label":"Budget.xlsx",
///             "description":"Excel · focused","insertSpace":false}]}
/// ```
///
/// Return code `1` (or an empty `items` array) means "no opinion": the host
/// falls through to its built-in provider, so a plugin only wins the candidates
/// it actually produces. Any other return code is logged and treated as `1`.
///
/// `insertSpace` defaults to `true` when absent, matching the editor's
/// file/slash acceptance; a `#`-style insertion sets it to `false` so the caret
/// lands right after the inserted name. `isDirectory` defaults to `false` and
/// only affects display.
pub type AutocompleteProviderFn =
    extern "C" fn(query_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// Argument completions for one registered slash command (pi's
/// `RegisteredCommand.getArgumentCompletions`).
///
/// `args_json` is a borrowed `{"argumentPrefix":"con"}` envelope holding the
/// text after the command name and its trailing space. `out` is owning and
/// reclaimed with the `plugin_free_string` passed to
/// [`PluginApi::register_command_completions`]. Return `0` with
/// `{"items":[{"text":"connect","description":"Connect the bridge"}]}`, or
/// `1` (or empty `items`) for "no completions" — which is not an error and
/// leaves the editor's default behavior alone.
pub type CommandArgumentCompletionFn =
    extern "C" fn(args_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// A render/transform fn (for the renderer registrars). `input_json` is borrowed;
/// `out` is owning output the plugin frees via host `free_string`.
///
/// The host passes JSON envelopes: markdown transformers receive
/// `{"markdown":"..."}`; message renderers receive the message/custom-entry
/// payload (for example `{"customType":"token-usage","usage":{...}}`);
/// entry renderers receive `{"customType":"...","data":...}`. Message and
/// entry renderers return `{"text":"...","markdown":true|false}` or
/// `{"lines":["..."]}` for terminal UI. Entry renderers may instead return
/// `{"display":false}` with status `0` to claim an entry without displaying it:
/// no component, spacer or raw-text fallback is added. Only the boolean `false`
/// hides; it takes precedence over `text` and `lines`. This is entry-only and
/// requires a host implementing explicit visibility (older hosts may fall back
/// to raw text). Non-zero status still means unhandled, not hidden.
/// Markdown transformers return `{"markdown":"..."}`. The rendered value is
/// one transcript row/component, not an arbitrary component tree.
pub type RenderFn =
    extern "C" fn(input_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// A provider-injection factory fn (for `register_provider`). `req_json` is a
/// borrowed request envelope; `out` is an owning response the plugin frees.
/// The host wraps this into a `Provider` impl (B4/B5).
///
/// **One-shot.** The plugin returns the complete assistant message and the host
/// emits it as a single terminal chunk (no progressive rendering). A provider
/// that can stream should use [`ProviderStreamRequestFn`] via
/// `register_streaming_provider` instead; both slots stay registered so an
/// existing plugin keeps its behavior unchanged.
pub type ProviderRequestFn =
    extern "C" fn(req_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// Chunk kind for [`ProviderStreamControl::is_cancelled`]. **Appended last** so a
/// plugin compiled against an older, shorter struct reads only the fields it
/// knows about.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderChunkKind {
    /// A chunk that carries model output (`text_delta`, `thinking_delta`, …).
    /// A cancelled request has no one left to deliver it to.
    Content = 0,
    /// A structural or accounting chunk (`start`, `*_start`, `*_end`, `usage`).
    /// Still acknowledged while the request winds down. A host that already
    /// emitted its aborted terminal discards these cleanup chunks.
    Structural = 1,
}

/// The plugin's synchronous control surface over the host, passed to a **v2**
/// streaming request fn.
///
/// The fields are plain fn pointers plus an opaque pointer, so the struct is
/// `Copy` and needs no deallocation. The host owns it for the duration of the
/// request and it must not be retained.
///
/// `is_cancelled` is the cheap check a plugin's request loop makes between
/// chunks (poll it, do not block on it). `wait_cancelled_ms` is the blocking
/// variant for a plugin whose loop is not able to poll — an SSE frame read, a
/// sleep between retries — and it must return promptly on cancellation rather
/// than waiting out the full timeout.
///
/// ```ignore
/// // Inside a v2 request fn, before handing a delta to `emit`:
/// if control.is_cancelled(control.user_data, ProviderChunkKind::Content as u32) != 0 {
///     return 1; // stop producing; the host is already gone
/// }
/// ```
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ProviderStreamControl {
    /// `is_cancelled(control_user_data, chunk_kind: u32) -> i32`. Nonzero when
    /// the caller has gone away. `chunk_kind` lets the host still admit the
    /// structural chunks a partial message needs: pass
    /// [`ProviderChunkKind::Content`] (0) for model output and
    /// [`ProviderChunkKind::Structural`] (1) otherwise. Never blocking, never
    /// frees anything.
    pub is_cancelled: extern "C" fn(user_data: *mut c_void, chunk_kind: u32) -> i32,
    /// `wait_cancelled_ms(control_user_data, timeout_ms) -> i32`. Blocks up to
    /// `timeout_ms` waiting for cancellation, returning nonzero the moment it is
    /// observed. `timeout_ms == 0` is a non-blocking poll (same as
    /// `is_cancelled` with [`ProviderChunkKind::Content`]). Safe to call from the
    /// request thread: it only touches the host's cancellation latch, which is
    /// always present in the snapshot and never holds another lock.
    pub wait_cancelled_ms: extern "C" fn(user_data: *mut c_void, timeout_ms: u32) -> i32,
    /// Host-owned opaque handle, passed back unchanged to both fields above.
    pub user_data: *mut c_void,
}

/// Completion signal a **v2** streaming provider calls **after** its request fn
/// has returned.
///
/// Retained in the ABI for a future host that can keep the plugin's own stream
/// alive past the request fn. This host does **not** use it: the plugin receives
/// `None` and must therefore finish inside its request fn (which it can do
/// promptly on cancellation by polling [`ProviderStreamControl`]). Keeping the
/// type documented — rather than deleting it — is what makes a future host able
/// to add the capability without another signature change.
///
/// `message_json` is a **plugin-owned** owning [`StbString`] holding the final
/// assistant message.
pub type ProviderStreamCompletionFn =
    extern "C" fn(message_json: StbString, user_data: *mut c_void) -> i32;

/// Per-chunk callback a **streaming** provider invokes while the response is
/// still being produced (for `register_streaming_provider`).
///
/// `event_json` is an **owning** [`StbString`] the plugin produces and transfers
/// to the host: the host reclaims it with the **producer's** `plugin_free_string`
/// — the one the plugin passed to `register_streaming_provider` — exactly like a
/// tool's partial-progress chunk. The host must not use its own `free_string`
/// for it: the allocation belongs to the plugin's SDK instance.
///
/// The callback is invoked **synchronously inside the request fn**, on the same
/// thread, only for the duration of that call — a plugin must never retain
/// `emit`, `emit_user_data`, or the struct they live in past the request.
/// Returns `0` on success; nonzero means the host rejected the chunk (a malformed
/// envelope), which a plugin may ignore or treat as a request failure.
pub type ProviderStreamEmitFn = extern "C" fn(event_json: StbString, user_data: *mut c_void) -> i32;

/// A **streaming** provider-injection fn (for `register_streaming_provider`).
///
/// Same request envelope and final-response contract as [`ProviderRequestFn`],
/// plus a per-chunk channel and the cancellation protocol:
///
/// - `req_json` — borrowed `{ model, context, options, capabilities }` envelope
///   (never freed by the plugin). `capabilities` is absent on hosts that predate
///   it; see `recorded` below.
/// - `emit` + `emit_user_data` — the host's per-chunk callback. `emit` is `None`
///   only if the host cannot accept chunks; a plugin then degrades to buffering
///   and returning the message through `out`. While the caller is cancelled the
///   host acknowledges structural cleanup chunks and rejects content chunks
///   (nonzero rc). Cleanup chunks are discarded after the aborted terminal.
/// - `control` — pointer to the host's [`ProviderStreamControl`], present on
///   **every** call. It is `null` only against a host that cannot describe its
///   control surface; a plugin then treats the request as not cancellable and
///   behaves as if cancellation never happens. The plugin must not retain it: it
///   is valid only for the duration of the request fn.
/// - `completion` — reserved; always `None` on this host (see
///   [`ProviderStreamCompletionFn`]). A plugin must return its final message
///   through `out` and may not expect to keep streaming after returning.
/// - `out` — owning, plugin-owned, plugin-freed response holding the **final**
///   `AssistantMessage` JSON (identical to the one-shot contract).
/// - `user_data` — the opaque value the plugin registered with.
///
/// Call order: zero or more `emit` chunks, then exactly one return. The host
/// derives the terminal `Done`/`Error` event from `out` (or from a nonzero rc),
/// so a plugin that emits deltas still must fill `out`.
///
/// **Cancellation is opt-in per chunk, not per registration.** There is one
/// streaming registration and one signature; whether a plugin checks `control` is
/// up to it. A plugin that ignores `control` behaves exactly like the simpler
/// fire-and-forget shape (the host still stops forwarding content and terminates
/// the run on `Aborted`) — it just keeps generating until it finishes on its own.
///
/// Chunk envelope (JSON object with a `type` discriminator). `contentIndex` is the
/// index of the block inside the final message; each index may be started once,
/// but blocks may be opened in any order:
///
/// ```json
/// {"type":"start"}
/// {"type":"text_start","contentIndex":0}
/// {"type":"text_delta","contentIndex":0,"delta":"hello "}
/// {"type":"text_end","contentIndex":0,"content":"hello world"}
/// {"type":"thinking_start","contentIndex":1}
/// {"type":"thinking_delta","contentIndex":1,"delta":"considering"}
/// {"type":"thinking_end","contentIndex":1,"content":"considering..."}
/// {"type":"toolcall_start","contentIndex":2,"id":"call_1","name":"echo"}
/// {"type":"toolcall_delta","contentIndex":2,"delta":"{\"text\""}
/// {"type":"toolcall_end","contentIndex":2,"id":"call_1","name":"echo","arguments":{}}
/// {"type":"usage","usage":{"input":1,"output":2}}
/// ```
///
/// Unknown `type` values are ignored (forward compatibility). A `*_delta` may
/// carry an optional `partial` object (a full assistant message) to override the
/// host-side accumulated snapshot; otherwise the host accumulates deltas itself.
///
/// A `toolcall_end` may carry `recorded` when the call already ran upstream: the
/// host then uses the recording as the tool result and never executes the call
/// locally. Its shape is `{"version":1,"isError":false,"result":{"content":[...],"terminate":false}}`,
/// and a call without the key executes as usual. A host that predates
/// `recorded` ignores it and executes the call, so a plugin may send `recorded`
/// only when the request's top-level `capabilities.recordedToolCalls` is at
/// least `1`. That value is the highest recording version the host decodes; a
/// host that advertises `n` decodes every version from `1` to `n`. The
/// `provider` bridge applies this check itself.
/// The host holds `out` to every recorded `toolcall_end`: a final call with the
/// same `id`, `name` and `arguments` but no `recorded` key gets the streamed
/// recording, and a missing, repeated or conflicting call ends the turn with an
/// error instead of running it.
pub type ProviderStreamRequestFn = extern "C" fn(
    req_json: StbStringRef,
    emit: Option<ProviderStreamEmitFn>,
    emit_user_data: *mut c_void,
    control: *const ProviderStreamControl,
    completion: Option<ProviderStreamCompletionFn>,
    completion_user_data: *mut c_void,
    out: *mut StbString,
    user_data: *mut c_void,
) -> i32;

/// One-shot image-generation API callback. The host sends JSON
/// `{"model": ImagesModel, "context": ImagesContext, "options": ImagesOptions}`
/// and the plugin writes a plugin-owned `AssistantImages` JSON object into
/// `out`. Nonzero rc or malformed JSON surfaces as an error image result.
pub type ImagesRequestFn =
    extern "C" fn(req_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// OAuth provider callback. The host sends a JSON action envelope and the
/// plugin returns a JSON response. Actions are `begin`, `exchange`,
/// `refresh`, and `revoke`; token material remains plugin-owned and is never
/// placed in normal agent events.
pub type OAuthRequestFn =
    extern "C" fn(req_json: StbStringRef, out: *mut StbString, user_data: *mut c_void) -> i32;

/// Register an OAuth provider using a JSON manifest plus one action callback.
/// The manifest is copied by the host and should include `id`, `displayName`,
/// `scopes`, `supportsPkce`, and optional `capabilities`.
pub type OAuthRegisterFn = OAuthRequestFn;

/// Cancellation poll for one OAuth action: returns nonzero once the host no
/// longer wants the result. It never blocks and never frees anything.
pub type OAuthRequestCancelledFn = extern "C" fn(user_data: *mut c_void) -> i32;

/// Cancellation view for one OAuth action, passed to an [`OAuthRequestControlFn`].
///
/// The host lends the struct for a single action call and the plugin must not
/// retain it. Poll it through [`OAuthRequestControl::poll_cancelled`], which also
/// tolerates a host that supplies only a prefix of the struct.
///
/// `struct_size` is the first field, so a plugin can read how much the host
/// supplied before it touches any later field. Fields are only ever appended.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct OAuthRequestControl {
    /// `sizeof(OAuthRequestControl)` as the host built it.
    pub struct_size: u32,
    /// `is_cancelled(user_data) -> i32`: nonzero once the action is cancelled.
    pub is_cancelled: OAuthRequestCancelledFn,
    /// Host-owned opaque handle, passed back unchanged to `is_cancelled`.
    pub user_data: *mut c_void,
}

extern "C" fn never_cancelled(_user_data: *mut c_void) -> i32 {
    0
}

impl OAuthRequestControl {
    /// A control that is never cancelled. A legacy callback uses it to run a
    /// control-aware action with no host cancellation available.
    pub fn uncancellable() -> Self {
        Self {
            struct_size: core::mem::size_of::<Self>() as u32,
            is_cancelled: never_cancelled,
            user_data: core::ptr::null_mut(),
        }
    }

    /// Whether the host has cancelled the action. A null control, or one whose
    /// `struct_size` does not reach `user_data`, reports `false`.
    ///
    /// # Safety
    /// `control` must be null or point to a control that the host keeps valid
    /// until the action callback returns.
    pub unsafe fn poll_cancelled(control: *const Self) -> bool {
        // SAFETY: `struct_size` is the leading u32, so reading it needs only the
        // four bytes every host supplies.
        let Some(size) = (unsafe { control.cast::<u32>().as_ref() }).copied() else {
            return false;
        };
        let reached = core::mem::offset_of!(Self, user_data) + core::mem::size_of::<*mut c_void>();
        if (size as usize) < reached {
            return false;
        }
        let base = control.cast::<u8>();
        // SAFETY: the host's `struct_size` covers both fields read here, and the
        // caller keeps the control valid for the call.
        let (is_cancelled, user_data) = unsafe {
            (
                base.add(core::mem::offset_of!(Self, is_cancelled))
                    .cast::<OAuthRequestCancelledFn>()
                    .read(),
                base.add(core::mem::offset_of!(Self, user_data))
                    .cast::<*mut c_void>()
                    .read(),
            )
        };
        is_cancelled(user_data) != 0
    }
}

/// OAuth action callback that can observe cancellation through an
/// [`OAuthRequestControl`]. The envelope and output contract match
/// [`OAuthRequestFn`]. A host that supports cancellation passes a non-null
/// `control` to every call. The callback must poll it during any long wait and
/// return promptly with a nonzero status once it reports cancellation.
///
/// A legacy fallback registered through `register_oauth_provider` may pass a
/// control from [`OAuthRequestControl::uncancellable`], which is never cancelled.
pub type OAuthRequestControlFn = extern "C" fn(
    req_json: StbStringRef,
    control: *const OAuthRequestControl,
    out: *mut StbString,
    user_data: *mut c_void,
) -> i32;

// ---------------------------------------------------------------------------
// Unified ABI — single struct, version inside
// ---------------------------------------------------------------------------

/// The unified ABI version.
pub const RPI_PLUGIN_ABI_VERSION_UNIFIED: u32 = 4;

/// The unversioned symbol for the unified ABI.
pub const REGISTER_SYMBOL_UNIFIED: &[u8] = b"rpi_plugin_register\0";

/// Optional export that opts a library into repeated, concurrent registration
/// in one mapped image. See [`export_shared_plugin!`] for the contract.
pub const SHARED_SESSIONS_SYMBOL_V1: &[u8] = b"rpi_plugin_shared_sessions_v1\0";

/// The host-provided API struct. The first two fields (`abi_version`
/// and `struct_size`) are contract-identity markers that survive future
/// signature changes: a plugin reads them from the pointer before anything
/// else, so even if the entrypoint arity changes, the version check remains
/// robust.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PluginApi {
    /// Contract identity. First field so a plugin can validate before reading
    /// anything else, independent of the entrypoint arity.
    pub abi_version: u32,
    /// `sizeof(PluginApi)` as the host built it. Lets a plugin detect a host
    /// that predates slots it wants (host_struct_size < plugin's expected
    /// offset). Future hosts may grow this struct; old plugins check
    /// `struct_size` before accessing new fields.
    pub struct_size: u32,

    // --- Host API ---
    /// Host's `free_string` — the plugin calls this for every [`StbString`] it
    /// *receives* from the host (outputs of actions, event payloads, inputs to
    /// execute). Never null.
    pub free_string: FreeStringFn,

    // --- registrars (plugin → host "register X into the host") ---
    pub register_tool: Option<
        extern "C" fn(
            schema: *const StableToolSchema,
            execute_fn: ToolExecuteFn,
            poll_fn: ToolPollFn,
            cancel_fn: ToolCancelFn,
            destroy_fn: ToolDestroyFn,
            plugin_free_string: FreeStringFn,
        ) -> i32,
    >,
    pub register_command: Option<
        extern "C" fn(
            name: StbStringRef,
            description: StbStringRef,
            handler: CommandHandlerFn,
        ) -> i32,
    >,
    pub register_shortcut:
        Option<extern "C" fn(key: StbStringRef, description: StbStringRef) -> i32>,
    pub register_flag: Option<extern "C" fn(name: StbStringRef, description: StbStringRef) -> i32>,
    pub register_provider: Option<
        extern "C" fn(
            provider_id: StbStringRef,
            base_url: StbStringRef,
            api_style: StbStringRef,
            request_fn: ProviderRequestFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    pub register_message_renderer: Option<
        extern "C" fn(
            name: StbStringRef,
            render_fn: RenderFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    pub register_markdown_transformer: Option<
        extern "C" fn(
            name: StbStringRef,
            render_fn: RenderFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Register a renderer for session custom entries. The host invokes it with
    /// `{"customType":"...","data":...}` and accepts the same single-row
    /// output as [`RenderFn`]: `{"text":"...","markdown":true|false}` or
    /// `{"lines":["..."]}`, or `{"display":false}` for an explicitly hidden
    /// entry (no component, spacer or fallback text). A renderer is tried in
    /// registration order; the first valid JSON response with status `0` wins,
    /// including a hidden response. Non-zero means unhandled. No ABI change is
    /// needed; hosts predating explicit visibility may still render raw text.
    pub register_entry_renderer: Option<
        extern "C" fn(
            name: StbStringRef,
            render_fn: RenderFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    pub register_event_handler: Option<
        extern "C" fn(tag: EventTag, handler: EventHandlerFn, user_data: *mut c_void) -> i32,
    >,
    pub register_resources_discover: Option<
        extern "C" fn(
            handler: ResourcesDiscoverFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    pub runtime_action: RuntimeActionFn,
    pub dispatch_event:
        Option<extern "C" fn(event: StablePluginEvent, user_data: *mut c_void) -> i32>,
    pub user_data: *mut c_void,

    // --- declarations ---
    /// Declare this plugin's host-side preferences as a JSON object, e.g.
    /// `{"priority":60,"platforms":["linux","macos"]}`. Nullable: host does
    /// not support declarations yet (plugin skips the call; host applies
    /// defaults: priority `100`, all platforms).
    pub declare: Option<extern "C" fn(json: StbStringRef) -> i32>,

    /// Register a system-prompt transformer for the run (pi's
    /// `before_agent_start` returning `systemPrompt`).
    ///
    /// **Appended last on purpose.** A plugin compiled against a shorter
    /// `PluginApi` indexes every earlier field by offset, so a slot inserted in
    /// the middle would make an old plugin read the new host's fields at the
    /// wrong offsets. Appending keeps every existing offset valid, which is what
    /// lets this ship without an ABI version bump; a plugin checks
    /// `struct_size` (or the slot for `None`) before using it.
    ///
    /// Nullable: a host that predates this slot leaves it `None`, the plugin
    /// skips the call, and the prompt is left alone — exactly that host's
    /// behavior before this slot existed.
    pub register_before_agent_start: Option<
        extern "C" fn(
            handler: BeforeAgentStartFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,

    /// Register a provider-owned OAuth flow. Appended for ABI compatibility;
    /// older plugins compiled against a shorter struct remain valid.
    pub register_oauth_provider: Option<
        extern "C" fn(
            manifest_json: StbStringRef,
            request_fn: OAuthRequestFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,

    /// Register a **streaming** custom provider (see
    /// [`ProviderStreamRequestFn`]). Appended after `register_oauth_provider` so
    /// every earlier field keeps its offset — a plugin compiled against a shorter
    /// [`PluginApi`] stays valid without an ABI version bump.
    ///
    /// Nullable: `register_entrypoint` fills slots absent from an older host's
    /// vtable with `None`; a plugin that cannot find the slot should fall back to
    /// `register_provider` (one-shot) rather than refuse to load.
    ///
    /// `provider_id`/`base_url`/`api_style` mirror `register_provider` and are
    /// copied by the host at registration. A streaming registration for an id
    /// that already has a one-shot registration **replaces** it: streaming is a
    /// strict superset of the one-shot contract, so a plugin registering both
    /// ends up on the richer path.
    pub register_streaming_provider: Option<
        extern "C" fn(
            provider_id: StbStringRef,
            base_url: StbStringRef,
            api_style: StbStringRef,
            request_fn: ProviderStreamRequestFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Optional wake-driven tool registration, appended for ABI compatibility.
    /// Fall back to `register_tool` when an older host supplies None.
    pub register_tool_with_wake: Option<
        extern "C" fn(
            schema: *const StableToolSchema,
            execute_fn: ToolExecuteFn,
            poll_fn: ToolPollFn,
            cancel_fn: ToolCancelFn,
            destroy_fn: ToolDestroyFn,
            plugin_free_string: FreeStringFn,
            set_waker_fn: ToolSetWakerFn,
        ) -> i32,
    >,

    /// Optional plugin shutdown hooks, appended after wake-driven tools.
    pub register_plugin_lifecycle: Option<RegisterPluginLifecycleFn>,

    /// Set explicit prompt metadata for a tool already registered by this plugin.
    /// `metadata_json` is an object with optional `promptSnippet` (string) and
    /// `promptGuidelines` (string array), matching pi's tool definition fields.
    /// Both arguments are borrowed and copied before this call returns.
    ///
    /// Returns 0 on success, 1 for an unknown tool, 2 for malformed metadata,
    /// and -1 outside registration. Appended without changing StableToolSchema
    /// or the ABI version. Older hosts supply None: skip the call; the tool's
    /// schema and execution remain available without any prompt contribution.
    pub register_tool_prompt:
        Option<extern "C" fn(name: StbStringRef, metadata_json: StbStringRef) -> i32>,
    /// Cancellable OAuth registration, appended after `register_tool_prompt`.
    /// Its callback takes an [`OAuthRequestControl`] and must poll it during long
    /// waits. A host that predates this slot leaves it `None`. Plugins should
    /// register through [`register_oauth_provider_cancellable`], which falls back
    /// to `register_oauth_provider` on such a host.
    pub register_oauth_provider_cancellable: Option<
        extern "C" fn(
            manifest_json: StbStringRef,
            request_fn: OAuthRequestControlFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Register a [`ToolResultFn`] transform, appended after
    /// `register_oauth_provider_cancellable`. A host that predates this slot
    /// does not reach it with `struct_size`: register through
    /// [`register_tool_result`], which checks that and returns `-1` on such a
    /// host, whose tool results then stay as the tools returned them.
    pub register_tool_result: Option<
        extern "C" fn(
            handler: ToolResultFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Stack an autocomplete provider on top of the host's built-in one
    /// (pi's `ui.addAutocompleteProvider`). Appended after
    /// `register_tool_result` so every earlier offset stays valid; older hosts
    /// supply `None`.
    ///
    /// The handler (see [`AutocompleteProviderFn`]) is consulted **before** the
    /// built-in providers, so a plugin can win the candidates it recognizes
    /// while everything else keeps the file/slash behavior. `plugin_free_string`
    /// reclaims the handler's `out` strings — the same producer-owns convention
    /// as tools, not the host-owns one used by command handlers.
    ///
    /// Returns `0` once registered, `-1` outside registration.
    pub register_autocomplete_provider: Option<
        extern "C" fn(
            handler: AutocompleteProviderFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Attach argument completions to a slash command this plugin already
    /// registered (pi's `getArgumentCompletions`). Appended after
    /// `register_autocomplete_provider`; older hosts supply `None`.
    ///
    /// Args for [`CommandArgumentCompletionFn`] are the text after the command
    /// name and its trailing space, so `/office con` yields
    /// `{"argumentPrefix":"con"}`. Re-registering the same name replaces the
    /// previous handler (the last registration wins, matching how a command
    /// handler is replaced).
    ///
    /// Returns `0` on success, `1` for a command this plugin never registered,
    /// and `-1` outside registration or on a host without the slot.
    pub register_command_completions: Option<
        extern "C" fn(
            name: StbStringRef,
            handler: CommandArgumentCompletionFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Register an argument suggester for the TUI autocomplete pipeline,
    /// appended after `register_tool_result`. Appended last on purpose so
    /// older hosts (shorter `struct_size`) simply never reach it; plugins
    /// must treat `None` as "no argument suggestions on this host".
    ///
    /// `command` is the slash-command token the suggestions annotate (with or
    /// without the leading `/`; the host normalizes). Re-registering the same
    /// command replaces the previous suggester. The host calls the handler
    /// only when the editor draft starts with that command token.
    ///
    /// The handler receives a borrowed JSON request
    /// `{"command":"/msg","args":""}` and writes an owning response
    /// `{"items":[{"value":"…","label":"…","description":"…"}]}` into `out`.
    /// `value` is what the completion inserts; `label` is what renders;
    /// `description` is the optional right-hand hint. An empty or missing
    /// `items` array means "no suggestions".
    ///
    /// **Full-candidate-list contract:** the host calls the suggester with an
    /// EMPTY `args` and caches the returned list **per command**; narrowing
    /// against the typed prefix happens in the host, locally per keystroke.
    /// Return every valid candidate — do NOT filter on `args` (a filtered
    /// list would shrink the host's cached frame and lose candidates when the
    /// user deletes a character). Plugins that need query-dependent results
    /// must instead return the full list and let the host narrow.
    ///
    /// Contract notes for plugins:
    /// - the host calls the handler from a background worker with a **500 ms
    ///   bounded wait**; a late response is reclaimed and dropped — it can
    ///   never block typing. At most one call per command is in flight; keep
    ///   the implementation cheap and cache-heavy (it runs at most once per
    ///   refresh window per command, not per keystroke).
    /// - response caps: at most 64 items, each string field at most 256
    ///   characters including any truncation ellipsis (host-side; longer
    ///   entries are truncated, oversized responses are dropped before the
    ///   host copies them).
    /// - narrowing/matching (host-side, per keystroke): rows whose `value`
    ///   starts with the typed prefix rank first, then rows whose `label`
    ///   contains it, then rows whose `value` contains it; an exact value
    ///   match is excluded (it is the just-completed selection). Keep
    ///   `value` a clean instance token so prefix matching stays predictable.
    /// - the strings cross the ABI like every other callback: request is
    ///   borrowed (do not free), response is plugin-owned and reclaimed via
    ///   the registered `plugin_free_string`.
    ///
    /// Returns 0 on registration success, nonzero when the host rejects the
    /// registration.
    pub register_argument_suggester: Option<
        extern "C" fn(
            command: StbStringRef,
            handler: ArgumentSuggesterFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Register a tool after `rpi_plugin_register` has returned, appended
    /// after `register_argument_suggester` so every earlier offset stays
    /// valid; older hosts supply `None`.
    ///
    /// Same schema and `execute → poll → cancel → destroy` handle contract as
    /// [`PluginApi::register_tool`], but callable from any plugin thread while
    /// the registration is still active. `host_handle` must be the value the
    /// plugin captured from [`PluginApi::user_data`] during registration; the
    /// host uses it to recover the session bridge (the same pattern as
    /// [`PluginApi::runtime_action`]). The host borrows the schema struct but
    /// takes ownership of all three strings on every call. It frees them with
    /// `plugin_free_string` before returning, including on error. Never reuse
    /// or free those fields or their copies after the call.
    ///
    /// Returns a positive opaque token on success that identifies the tool for
    /// [`PluginApi::unregister_tool_live`], or a negative error code:
    /// [`REGISTER_TOOL_LIVE_UNSUPPORTED`], [`REGISTER_TOOL_LIVE_INVALID_SCHEMA`],
    /// [`REGISTER_TOOL_LIVE_DUPLICATE_NAME`], [`REGISTER_TOOL_LIVE_CAPACITY`],
    /// or [`REGISTER_TOOL_LIVE_UNAVAILABLE`] (sealed session, invalidated
    /// registration, or a host that cannot refresh its live tool set).
    ///
    /// The host refreshes its tool list on change. New tools become visible to
    /// the model on the next run, not the run already in flight. A host that
    /// does not support live updates leaves this slot `None`.
    pub register_tool_live: Option<
        extern "C" fn(
            schema: *const StableToolSchema,
            execute_fn: ToolExecuteFn,
            poll_fn: ToolPollFn,
            cancel_fn: ToolCancelFn,
            destroy_fn: ToolDestroyFn,
            plugin_free_string: FreeStringFn,
            host_handle: *mut c_void,
        ) -> i32,
    >,
    /// Remove a tool registered through [`PluginApi::register_tool_live`],
    /// appended after `register_tool_live`; older hosts supply `None`.
    ///
    /// `token` is the positive token returned by `register_tool_live`.
    /// Returns `0` when the tool was removed, or a negative error code:
    /// [`REGISTER_TOOL_LIVE_UNSUPPORTED`], [`REGISTER_TOOL_LIVE_UNKNOWN_TOKEN`],
    /// or [`REGISTER_TOOL_LIVE_UNAVAILABLE`] when the registration was already
    /// invalidated or is shutting down (an invalidated or sealed table refuses
    /// removal too).
    ///
    /// Calls already in flight finish and destroy their own step handles; no
    /// new call is admitted for a removed tool.
    pub unregister_tool_live: Option<extern "C" fn(token: i32, host_handle: *mut c_void) -> i32>,

    /// Register a request-scoped header transformer during plugin registration.
    /// The host passes JSON with `headers`, `sessionId`, `agentId`, `provider`
    /// and `model`. Return `{"headers":{"X-Trace":"value","X-Old":null}}` via
    /// the output slot. Names are case insensitive. Later handlers see prior
    /// changes. Invalid patches and nonzero returns leave headers unchanged.
    /// Use `string_handler!` and `callbacks::free_string`. Older hosts expose
    /// `None` through `register_entrypoint`. Observer events remain read-only.
    pub register_before_provider_headers: Option<
        extern "C" fn(
            handler: BeforeProviderHeadersFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
    /// Atomically replace a live definition on the same registration, retaining
    /// its name and execution callbacks. Consumes all schema strings on every
    /// outcome. A positive new token retires the old token. Errors leave the
    /// existing binding intact. Appended to preserve all earlier ABI offsets.
    pub update_tool_live: Option<
        extern "C" fn(
            token: i32,
            schema: *const StableToolSchema,
            plugin_free_string: FreeStringFn,
            host_handle: *mut c_void,
        ) -> i32,
    >,
    /// Atomic delta for a single plugin instance. The borrowed JSON object has
    /// `remove` (owned tokens) and `tools` (definitions with shared callbacks).
    /// Returns the first of consecutive positive tokens in input order, zero
    /// for removal only, or a negative registration error. No partial commits.
    pub replace_live_tools: Option<
        extern "C" fn(
            batch: StbStringRef,
            execute: ToolExecuteFn,
            poll: ToolPollFn,
            cancel: ToolCancelFn,
            destroy: ToolDestroyFn,
            free: FreeStringFn,
            host_handle: *mut c_void,
        ) -> i32,
    >,
    /// Optional named JSON guard or transformer. Borrowed input, producer-owned
    /// response and thread-safe user data follow `BeforeAgentStartFn`. See
    /// [`register_execution_hook`] for supported operations and return values.
    pub register_execution_hook:
        Option<extern "C" fn(StbStringRef, BeforeAgentStartFn, FreeStringFn, *mut c_void) -> i32>,
    /// Named JSON channels are deliberately separate from the host event union.
    /// `None` declares a publisher. A callback declares a subscription.
    pub register_plugin_event:
        Option<extern "C" fn(StbStringRef, Option<plugin_events::Handler>) -> i64>,
    pub publish_plugin_event: Option<extern "C" fn(*mut c_void, i64, StbStringRef) -> i32>,
    pub unregister_plugin_event: Option<extern "C" fn(*mut c_void, i64) -> i32>,
    /// Optional request/reply services. See [`plugin_services`].
    pub register_plugin_service: Option<plugin_services::Register>,
    pub call_plugin_service: Option<plugin_services::Call>,
    pub unregister_plugin_service: Option<extern "C" fn(*mut c_void, i64) -> i32>,
    /// Optional registration-time callback and post-registration catalog edits.
    pub register_live_command_handler: Option<extern "C" fn(CommandHandlerFn, FreeStringFn) -> i64>,
    pub edit_live_commands: Option<extern "C" fn(*mut c_void, i64, StbStringRef) -> i64>,
    /// Replace the declared model catalog for an existing provider id at
    /// runtime. `provider_id` and `models_json` (a JSON array of model objects
    /// in the same shape as `declare.providers[].models`) are borrowed for this
    /// call only. `host_handle` is the plugin's captured `PluginApi::user_data`.
    /// The host validates the provider identity, schema and size bounds, stores
    /// the live manifest, and refreshes provider bindings without reloading
    /// extensions. Returns `0` on success or a negative
    /// `UPDATE_PROVIDER_CATALOG_*` code. Appended last to preserve all earlier
    /// ABI offsets; older hosts expose `None`.
    pub update_provider_catalog:
        Option<extern "C" fn(StbStringRef, StbStringRef, *mut c_void) -> i32>,
    /// Register a one-shot image-generation API provider keyed by API id (for
    /// example `package-images`). `api_style` is borrowed for this call and
    /// copied by the host; `request_fn` follows [`ImagesRequestFn`]. The first
    /// registration for an API id wins. Appended last to preserve all earlier
    /// ABI offsets; older hosts expose `None`.
    pub register_images_provider: Option<
        extern "C" fn(
            api_style: StbStringRef,
            request_fn: ImagesRequestFn,
            plugin_free_string: FreeStringFn,
            user_data: *mut c_void,
        ) -> i32,
    >,
}
unsafe impl Send for PluginApi {}
unsafe impl Sync for PluginApi {}

/// Register an image-generation API provider through the appended vtable slot.
/// Returns 0 on success, -1 when the host predates the slot or rejects it.
pub fn register_images_provider(api: &PluginApi, api_style: &str, request: ImagesRequestFn) -> i32 {
    if (api.struct_size as usize)
        < core::mem::offset_of!(PluginApi, register_images_provider)
            + core::mem::size_of_val(&api.register_images_provider)
    {
        return -1;
    }
    let Some(register) = api.register_images_provider else {
        return -1;
    };
    register(
        StbStringRef::from_str(api_style),
        request,
        callbacks::free_string,
        std::ptr::null_mut(),
    )
}

/// Register during plugin initialization. `before_input`, `message_end_input`,
/// `before_tool_call`, `before_user_bash`, `before_session_switch`,
/// `before_session_fork`, `before_session_tree`, `before_compact` and
/// `before_provider_request` receive
/// an object with `kind`, `sessionId` and operation fields. Return `{}` or
/// `{"action":"continue"}`, `{"action":"block","reason":"..."}`, or
/// `{"action":"replace","value":...}` for input text and tool arguments.
/// `before_user_bash` may return `{"action":"handled","value":"output"}`
/// to finish without launching a shell. Empty or malformed output fails closed.
/// `transform_context` replaces a request-only patch. `custom_compaction`
/// may handle a prepared cut with a summary string. See the host's native
/// execution hooks documentation for the input and patch formats.
/// Returns -1 on an old host, 2 for an unknown hook and 0 on success.
pub fn register_execution_hook(
    api: &PluginApi,
    kind: &str,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    let end =
        core::mem::offset_of!(PluginApi, register_execution_hook) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return -1;
    }
    api.register_execution_hook.map_or(-1, |register| {
        register(
            StbStringRef::from_str(kind),
            handler,
            callbacks::free_string,
            data,
        )
    })
}

/// Register one argument preparer for this plugin instance's own tools. Receives
/// `toolName`, `toolCallId` and raw arguments in `value`. Return `{}` to keep,
/// `{"action":"replace","value":{...}}` to rewrite, or `block` to reject.
/// The resulting arguments still pass through validation and approval.
pub fn register_prepare_arguments(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "prepare_arguments", handler, data)
}

/// Select pending namespaces to await from this registration's prepared input.
/// Return a replacement of `"all"` or namespace names, aliases or qualified names. This callback
/// never grants access to a tool. Requires a separate discovery policy.
pub fn register_reaches_tools(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "reaches_tools", handler, data)
}

/// Register a provider declaration callback. The host binds this callback to
/// the granted tool and ignores changes outside the original declarations.
pub fn register_prepare_loadout(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "prepare_loadout", handler, data)
}

/// Register an editor for unsigned generated assistant and tool-result text.
/// Requires plugin-generated-edits.json on hosts supporting scoped edits.
pub fn register_message_end(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "message_end_edit", handler, data)
}

/// Register an opted-in editor for new user and custom input messages.
/// The host invokes it once before durable admission when the plugin is named
/// by `plugin-input-edits.json`.
pub fn register_message_end_input(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "message_end_input", handler, data)
}

/// Register a settlement boundary callback. Requires a separate user grant.
/// Return a replacement object containing `entries` and/or `continue`.
pub fn register_agent_before_settle(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "agent_before_settle", handler, data)
}

/// Register one user-granted error/usage transformer. Only fields authorized by
/// `plugin-tool-outcomes.json` appear in `value` and may be replaced. Legacy
/// tool-result observers and transformations receive no new authority.
pub fn register_tool_outcome(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "tool_outcome", handler, data)
}

/// Declare a namespace whose tools are still connecting. The declaration is
/// owned by this plugin registration and disappears on reload.
#[cfg(feature = "json")]
pub fn register_pending_namespace(
    api: &PluginApi,
    namespace: &serde_json::Value,
) -> Result<serde_json::Value, i32> {
    let payload = serde_json::json!({"namespace":namespace});
    let (rc, text) = call_action!(
        api,
        RuntimeActionId::RegisterPendingNamespace,
        &payload.to_string()
    );
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}

/// Mark a pending namespace ready or failed.
#[cfg(feature = "json")]
pub fn settle_pending_namespace(
    api: &PluginApi,
    name: &str,
    generation: u64,
    status: &str,
    error: Option<&str>,
) -> Result<serde_json::Value, i32> {
    let mut payload = serde_json::json!({"name":name,"generation":generation,"status":status});
    if let Some(error) = error {
        payload["error"] = serde_json::Value::String(error.into());
    }
    let (rc, text) = call_action!(
        api,
        RuntimeActionId::SettlePendingNamespace,
        &payload.to_string()
    );
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}

/// Read pending namespaces for this plugin registration.
#[cfg(feature = "json")]
pub fn get_pending_namespaces(api: &PluginApi) -> Result<serde_json::Value, i32> {
    let (rc, text) = call_action!(api, RuntimeActionId::GetPendingNamespaces, "{}");
    if rc != 0 {
        return Err(rc);
    }
    serde_json::from_str(&text).map_err(|_| -2)
}

/// Supply request-local system text from a named context source. The callback
/// can continue without contributing or return `{"action":"handled","value":"..."}`.
/// Use `GetContextUsage` to inspect the active source inventory.
pub fn register_context_source(
    api: &PluginApi,
    name: &str,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, &format!("context_source:{name}"), handler, data)
}

/// Apply a request-local context patch after all sources have contributed.
pub fn register_context_transform(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "transform_context", handler, data)
}

/// Supply a summary for a host-selected compaction cut.
pub fn register_compaction_handler(
    api: &PluginApi,
    handler: BeforeAgentStartFn,
    data: *mut c_void,
) -> i32 {
    register_execution_hook(api, "custom_compaction", handler, data)
}

/// Register an OAuth provider whose action callback can observe cancellation.
///
/// Uses `register_oauth_provider_cancellable` when the host provides it. An older
/// host leaves that slot `None`, so `legacy_request_fn` is registered through
/// `register_oauth_provider` instead. Actions on that host run to completion
/// because the host cannot cancel them. `legacy_request_fn` should call
/// `request_fn` with [`OAuthRequestControl::uncancellable`]. Returns the host's
/// registration status, or `-1` when the host offers neither slot.
pub fn register_oauth_provider_cancellable(
    api: &PluginApi,
    manifest_json: &str,
    request_fn: OAuthRequestControlFn,
    legacy_request_fn: OAuthRequestFn,
    user_data: *mut c_void,
) -> i32 {
    let free = callbacks::free_string;
    if let Some(register) = api.register_oauth_provider_cancellable {
        register(
            StbStringRef::from_str(manifest_json),
            request_fn,
            free,
            user_data,
        )
    } else if let Some(register) = api.register_oauth_provider {
        register(
            StbStringRef::from_str(manifest_json),
            legacy_request_fn,
            free,
            user_data,
        )
    } else {
        -1
    }
}

/// Register a `tool_result` transform (see [`ToolResultFn`]).
///
/// Returns the host's registration status, or `-1` when the host predates the
/// slot (its `struct_size` does not reach it) or leaves it `None`.
pub fn register_tool_result(api: &PluginApi, handler: ToolResultFn, user_data: *mut c_void) -> i32 {
    let end =
        core::mem::offset_of!(PluginApi, register_tool_result) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return -1;
    }
    match api.register_tool_result {
        Some(register) => register(handler, callbacks::free_string, user_data),
        None => -1,
    }
}

/// Register an autocomplete provider (see [`AutocompleteProviderFn`]).
///
/// Returns the host's registration status, or `-1` when the host predates the
/// slot (its `struct_size` does not reach it) or leaves it `None`. A plugin on
/// such a host keeps the built-in file/slash completion only.
pub fn register_autocomplete_provider(
    api: &PluginApi,
    handler: AutocompleteProviderFn,
    user_data: *mut c_void,
) -> i32 {
    let end = core::mem::offset_of!(PluginApi, register_autocomplete_provider)
        + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return -1;
    }
    match api.register_autocomplete_provider {
        Some(register) => register(handler, callbacks::free_string, user_data),
        None => -1,
    }
}

/// Attach argument completions to a command this plugin registered (see
/// [`CommandArgumentCompletionFn`]).
///
/// Returns `0` on success, `1` for an unknown command, and `-1` when the host
/// predates the slot or leaves it `None`.
pub fn register_command_completions(
    api: &PluginApi,
    name: &str,
    handler: CommandArgumentCompletionFn,
    user_data: *mut c_void,
) -> i32 {
    let end = core::mem::offset_of!(PluginApi, register_command_completions)
        + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return -1;
    }
    match api.register_command_completions {
        Some(register) => register(
            StbStringRef::from_str(name),
            handler,
            callbacks::free_string,
            user_data,
        ),
        None => -1,
    }
}

/// Returned when the host has no live tool registration slot or its
/// `struct_size` does not reach it.
pub const REGISTER_TOOL_LIVE_UNSUPPORTED: i32 = -1;
/// Returned when the live tool schema is null, not an object, or otherwise
/// rejected.
pub const REGISTER_TOOL_LIVE_INVALID_SCHEMA: i32 = -2;
/// Returned when a tool with the same name is already registered.
pub const REGISTER_TOOL_LIVE_DUPLICATE_NAME: i32 = -3;
/// Returned when the session's dynamic tool table is full.
pub const REGISTER_TOOL_LIVE_CAPACITY: i32 = -4;
/// Returned when the registration is shutting down or the session cannot
/// accept live tool changes.
pub const REGISTER_TOOL_LIVE_UNAVAILABLE: i32 = -5;
/// Returned by `unregister_tool_live` for a token that is unknown or already
/// removed.
pub const REGISTER_TOOL_LIVE_UNKNOWN_TOKEN: i32 = -6;

/// Borrowed inputs for [`register_tool_live`]. The caller retains all strings.
#[derive(Clone, Copy, Debug)]
pub struct LiveToolSchema<'a> {
    pub name: &'a str,
    pub description: &'a str,
    /// JSON-encoded JSON Schema for the tool's parameters.
    pub parameters: &'a str,
}

/// Register a tool at runtime (see [`PluginApi::register_tool_live`]).
///
/// Returns [`REGISTER_TOOL_LIVE_UNSUPPORTED`] without allocating if the host
/// lacks the slot. Otherwise the host receives fresh copies of the strings
/// and frees them before returning a positive token or a negative error code.
/// The borrowed schema can be reused after either outcome.
///
/// ```
/// use rpi_plugin_sdk::{register_tool_live, LiveToolSchema, PluginApi,
///     ToolExecuteFn, ToolPollFn, ToolCancelFn, ToolDestroyFn};
/// # fn install(api: &PluginApi, execute: ToolExecuteFn, poll: ToolPollFn,
/// #            cancel: ToolCancelFn, destroy: ToolDestroyFn) -> i32 {
/// let schema = LiveToolSchema {
///     name: "echo",
///     description: "Echo a message",
///     parameters: r#"{"type":"object"}"#,
/// };
/// register_tool_live(api, schema, execute, poll, cancel, destroy)
/// # }
/// ```
pub fn register_tool_live(
    api: &PluginApi,
    schema: LiveToolSchema<'_>,
    execute_fn: ToolExecuteFn,
    poll_fn: ToolPollFn,
    cancel_fn: ToolCancelFn,
    destroy_fn: ToolDestroyFn,
) -> i32 {
    let end = core::mem::offset_of!(PluginApi, register_tool_live) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return REGISTER_TOOL_LIVE_UNSUPPORTED;
    }
    let Some(register) = api.register_tool_live else {
        return REGISTER_TOOL_LIVE_UNSUPPORTED;
    };
    let owned = owned_live_schema(schema);
    register(
        &owned,
        execute_fn,
        poll_fn,
        cancel_fn,
        destroy_fn,
        callbacks::free_string,
        api.user_data,
    )
}

fn owned_live_schema(schema: LiveToolSchema<'_>) -> StableToolSchema {
    StableToolSchema {
        name: StbString::from_string(schema.name.to_owned()),
        description: StbString::from_string(schema.description.to_owned()),
        parameters: StbString::from_string(schema.parameters.to_owned()),
    }
}

/// Replace the description and parameter schema of `token` without a gap.
/// The name must be unchanged. Store the new positive token for dispatch and
/// withdrawal. Negative `REGISTER_TOOL_LIVE_*` results leave `token` valid
/// if it was valid before the attempt. Older hosts return `REGISTER_TOOL_LIVE_UNSUPPORTED`.
pub fn update_tool_live(api: &PluginApi, token: i32, schema: LiveToolSchema<'_>) -> i32 {
    let end = core::mem::offset_of!(PluginApi, update_tool_live) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return REGISTER_TOOL_LIVE_UNSUPPORTED;
    }
    let Some(update) = api.update_tool_live else {
        return REGISTER_TOOL_LIVE_UNSUPPORTED;
    };
    update(
        token,
        &owned_live_schema(schema),
        callbacks::free_string,
        api.user_data,
    )
}

/// Publish an atomic delta. Each definition contains `name`, `description`,
/// `parameters` (an object), and optional `defaultActive` (true), `exposure`
/// (`direct`, `model-only`, `deferred`, `codemode` or `hidden`), `executionMode`,
/// `promptSnippet`, `promptGuidelines`, `namespace`, `renderer`,
/// `outputSchema`, `annotations` and `constrainedSampling`. All new
/// entries share these callbacks. Only the supplied tokens are retired. Use an
/// empty `remove` for bulk registration, or empty definitions for withdrawal.
/// Errors preserve the original catalog. Older hosts return `REGISTER_TOOL_LIVE_UNSUPPORTED`.
#[cfg(feature = "json")]
pub fn replace_live_tools(
    api: &PluginApi,
    remove: &[i32],
    tools: &[serde_json::Value],
    execute: ToolExecuteFn,
    poll: ToolPollFn,
    cancel: ToolCancelFn,
    destroy: ToolDestroyFn,
) -> Result<Vec<i32>, i32> {
    let end = core::mem::offset_of!(PluginApi, replace_live_tools) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return Err(REGISTER_TOOL_LIVE_UNSUPPORTED);
    }
    let replace = api
        .replace_live_tools
        .ok_or(REGISTER_TOOL_LIVE_UNSUPPORTED)?;
    let batch = serde_json::json!({"remove":remove, "tools":tools}).to_string();
    let first = replace(
        StbStringRef::from_str(&batch),
        execute,
        poll,
        cancel,
        destroy,
        callbacks::free_string,
        api.user_data,
    );
    if first < 0 {
        return Err(first);
    }
    if (first == 0) != tools.is_empty() {
        return Err(REGISTER_TOOL_LIVE_UNAVAILABLE);
    }
    (0..tools.len())
        .map(|i| {
            i32::try_from(i)
                .ok()
                .and_then(|i| first.checked_add(i))
                .ok_or(REGISTER_TOOL_LIVE_UNAVAILABLE)
        })
        .collect()
}

/// Remove a runtime-registered tool (see [`PluginApi::unregister_tool_live`]).
///
/// Returns `0` when the tool was removed, [`REGISTER_TOOL_LIVE_UNKNOWN_TOKEN`]
/// for an unknown token, or [`REGISTER_TOOL_LIVE_UNSUPPORTED`] when the host
/// predates the slot.
pub fn unregister_tool_live(api: &PluginApi, token: i32) -> i32 {
    let end =
        core::mem::offset_of!(PluginApi, unregister_tool_live) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return REGISTER_TOOL_LIVE_UNSUPPORTED;
    }
    match api.unregister_tool_live {
        Some(unregister) => unregister(token, api.user_data),
        None => REGISTER_TOOL_LIVE_UNSUPPORTED,
    }
}

/// Returned when the host predates `update_provider_catalog` or its
/// `struct_size` does not reach the slot.
pub const UPDATE_PROVIDER_CATALOG_UNSUPPORTED: i32 = -1;
/// Returned when the provider id or models JSON is invalid or exceeds bounds.
pub const UPDATE_PROVIDER_CATALOG_INVALID: i32 = -2;
/// Returned when no provider with this id is registered in the session.
pub const UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER: i32 = -3;
/// Returned when the catalog exceeds the host model-count or byte budget.
pub const UPDATE_PROVIDER_CATALOG_CAPACITY: i32 = -4;
/// Returned when the plugin binding was disabled, retired, sealed, or another
/// plugin owns the provider id.
pub const UPDATE_PROVIDER_CATALOG_UNAVAILABLE: i32 = -5;

/// Replace the model catalog for an existing provider id at runtime.
///
/// The models JSON is an array in the same shape as `declare.providers[].models`.
/// The host validates every model's `provider` equals `provider_id` and its
/// `api` matches one of the provider's registered wire API styles, keeps the
/// registration's auth policy, and triggers a catalog-only refresh. Returns `0`
/// on success or a negative [`UPDATE_PROVIDER_CATALOG_UNSUPPORTED`],
/// [`UPDATE_PROVIDER_CATALOG_INVALID`], [`UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER`],
/// [`UPDATE_PROVIDER_CATALOG_CAPACITY`] or [`UPDATE_PROVIDER_CATALOG_UNAVAILABLE`]
/// code.
pub fn update_provider_catalog(api: &PluginApi, provider_id: &str, models_json: &str) -> i32 {
    let end =
        core::mem::offset_of!(PluginApi, update_provider_catalog) + core::mem::size_of::<usize>();
    if (api.struct_size as usize) < end {
        return UPDATE_PROVIDER_CATALOG_UNSUPPORTED;
    }
    match api.update_provider_catalog {
        Some(update) => update(
            StbStringRef::from_str(provider_id),
            StbStringRef::from_str(models_json),
            api.user_data,
        ),
        None => UPDATE_PROVIDER_CATALOG_UNSUPPORTED,
    }
}

/// Unified ABI plugin entrypoint signature: `(api)`. The version is read from
/// `api->abi_version`.
pub type RpiPluginRegisterUnified = extern "C" fn(api: *const PluginApi) -> i32;

// ===========================================================================
// Panic containment
// ===========================================================================

/// Status code a plugin's register entrypoint returns when its body panicked.
///
/// A panic must never unwind past the plugin's `extern "C"` entrypoint: Rust
/// turns such an unwind into a **process abort** (`panic in a function that
/// cannot unwind`), which would take down the whole host. The SDK catches the
/// panic and returns this code instead, so the host can skip the plugin with a
/// diagnostic.
pub const REGISTER_PANIC_STATUS: i32 = 70;

/// Run `body`, converting a panic into [`Err`] instead of letting it unwind.
///
/// Plugin authors must wrap the body of **every** `extern "C"` entrypoint they
/// export (tool `execute`/`poll`/`cancel`, event handlers, provider/render
/// callbacks, runtime actions) with this (or an equivalent `catch_unwind`).
/// Unwinding out of an `extern "C"` function aborts the process.
pub fn guard<R>(body: impl FnOnce() -> R) -> Result<R, Box<dyn std::any::Any + Send>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(body))
}

/// Like [`guard`], but returns `fallback` on panic. Handy for entrypoints that
/// must return a value rather than a `Result`.
pub fn guard_or<R>(fallback: R, body: impl FnOnce() -> R) -> R {
    guard(body).unwrap_or(fallback)
}

/// Export a unified ABI plugin entrypoint under `rpi_plugin_register`.
///
/// The unified ABI has no version suffix in the symbol name; the version lives
/// inside the [`PluginApi`] struct (first field `abi_version`).
///
/// The expression receives `&PluginApi` and returns the plugin-defined
/// registration status code.
///
/// ```ignore
/// rpi_plugin_sdk::export_plugin!(|api| {
///     if let Some(declare) = api.declare {
///         declare(rpi_plugin_sdk::StbStringRef::from_str(
///             r#"{"priority":60,"platforms":["linux"]}"#,
///         ));
///     }
///     // ... register tools and handlers through `api` ...
///     0
/// });
/// ```
#[macro_export]
macro_rules! export_plugin {
    ($body:expr) => {
        // The loader calls this ABI entrypoint with a live vtable pointer.
        #[allow(clippy::not_unsafe_ptr_arg_deref)]
        #[no_mangle]
        pub extern "C" fn rpi_plugin_register(api: *const $crate::PluginApi) -> i32 {
            // SAFETY: host guarantees `api` is valid for this call.
            unsafe { $crate::register_entrypoint(api, $body) }
        }
    };
}

/// Export a plugin that supports multiple registrations in one library image.
///
/// A Host may register concurrently and may stop, reload, or fail one
/// registration while others continue. Keep session state and host callback
/// context with their owning registration or with individual call handles.
/// Any shared state must be thread safe and independent of session lifetimes.
/// A shutdown callback must release only its own registration's resources,
/// including after a partially failed registration. Closing the last session
/// does not reset library globals. Older hosts use the standard entrypoint.
#[macro_export]
macro_rules! export_shared_plugin {
    ($body:expr) => {
        $crate::export_plugin!($body);

        #[no_mangle]
        pub extern "C" fn rpi_plugin_shared_sessions_v1() {}
    };
}

/// Unified ABI entrypoint helper: reads `abi_version` and `struct_size` from
/// the struct pointer before dereferencing anything else. This survives future
/// signature changes because the pointer is always the first argument.
///
/// # Safety
///
/// `api` must point to a properly aligned, readable ABI header followed by
/// `struct_size` readable bytes of the host's initialized vtable. It may be a
/// shorter, older layout of [`PluginApi`]. The mandatory prefix through
/// `user_data` must be present, and optional trailing slots must be complete.
pub unsafe fn register_entrypoint(
    api: *const PluginApi,
    body: impl FnOnce(&PluginApi) -> i32,
) -> i32 {
    if api.is_null() {
        return 2;
    }
    // SAFETY: caller guarantees `api` is valid; we check null above.
    // Read the version and size fields first — they're at known offsets
    // regardless of future struct growth.
    let (abi_version, struct_size) = unsafe { ((*api).abi_version, (*api).struct_size) };
    if abi_version != RPI_PLUGIN_ABI_VERSION_UNIFIED {
        // Mismatch: refuse to register. The host logs "ABI version mismatch"
        // and skips loading this plugin.
        return 1;
    }
    let host_size = struct_size as usize;
    let known_size = core::mem::size_of::<PluginApi>();
    let required_size = core::mem::offset_of!(PluginApi, declare);
    // All trailing fields are nullable function-pointer slots. Do not accept a
    // truncated mandatory prefix or a partial function pointer.
    if host_size < required_size
        || (host_size < known_size
            && (host_size - required_size) % core::mem::size_of::<*const ()>() != 0)
    {
        return 3;
    }
    let mut normalized = core::mem::MaybeUninit::<PluginApi>::zeroed();
    // SAFETY: copy only bytes the host advertises and this SDK knows. The
    // mandatory prefix contains every non-null function pointer; all missing
    // trailing fields are Option<extern "C" fn>, whose zero representation is
    // None. No reference to the larger PluginApi is formed over the old layout.
    let api = unsafe {
        core::ptr::copy_nonoverlapping(
            api.cast::<u8>(),
            normalized.as_mut_ptr().cast::<u8>(),
            host_size.min(known_size),
        );
        normalized.assume_init()
    };
    // Contain panics: unwinding out of the plugin's `extern "C"` shim aborts
    // the process, so convert a panic into a status code the host can report.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| body(&api))) {
        Ok(code) => code,
        Err(_) => REGISTER_PANIC_STATUS,
    }
}

// ===========================================================================
// Tests (need std + serde_json)
// ===========================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// A panicking `register` body must NOT unwind out of the entrypoint shim;
    /// it must come back as `REGISTER_PANIC_STATUS` so the host can skip the
    /// plugin instead of the process aborting.
    #[test]
    fn register_entrypoint_contains_panics() {
        let mut api = std::mem::MaybeUninit::<PluginApi>::uninit();
        let api_ptr = api.as_mut_ptr();
        // Set the version/size fields so the entrypoint gets past the checks
        // and into the body (which panics).
        unsafe {
            (*api_ptr).abi_version = RPI_PLUGIN_ABI_VERSION_UNIFIED;
            (*api_ptr).struct_size = core::mem::size_of::<PluginApi>() as u32;
        }
        let rc = unsafe {
            register_entrypoint(api_ptr, |_api| {
                panic!("plugin register exploded");
            })
        };
        assert_eq!(rc, REGISTER_PANIC_STATUS);
    }

    #[test]
    fn guard_returns_value_and_contains_panic() {
        assert_eq!(guard(|| 41 + 1).ok(), Some(42));
        assert!(guard(|| -> i32 { panic!("nope") }).is_err());
        assert_eq!(guard_or(-1, || -> i32 { panic!("nope") }), -1);
    }

    // A test allocator + free fn so we can verify the own/free contract
    // without a real plugin's free_string.
    std::thread_local! {
        static FREED: std::cell::Cell<usize> = std::cell::Cell::new(0);
    }

    unsafe extern "C" fn test_free(s: StbString) {
        if s.is_empty() || s.ptr.is_null() {
            return;
        }
        // SAFETY: the test transfers a live SDK allocation exactly once.
        unsafe { callbacks::free_string(s) };
        FREED.with(|freed| freed.set(freed.get() + 1));
    }

    fn reset_freed() -> usize {
        FREED.with(|freed| freed.replace(0))
    }

    fn freed_count() -> usize {
        FREED.with(std::cell::Cell::get)
    }

    // A no-op `runtime_action` impl for the vtable-construction tests (closures
    // can't coerce to `extern "C" fn`, so we use a real fn).
    extern "C" fn noop_runtime_action(
        _action_id: u32,
        _args: StbStringRef,
        _out: *mut StbString,
        _user_data: *mut c_void,
    ) -> i32 {
        0
    }

    #[test]
    fn stbstring_round_trip_and_free_once() {
        let prev = reset_freed();
        let _ = prev;
        let s = StbString::from_string("hello, pi".to_string());
        assert_eq!(s.len, 9);
        // SAFETY: s owns a live allocation, freed below.
        assert_eq!(unsafe { s.to_string_lossy() }, "hello, pi");
        // SAFETY: this test transfers its live SDK allocation exactly once.
        unsafe { s.free_with(Some(test_free)) };
        assert_eq!(freed_count(), 1);
    }

    #[test]
    fn lossy_copy_accepts_non_utf8_and_does_not_free_or_modify_the_buffer() {
        let _ = reset_freed();
        let s = StbString::from_vec(vec![b'a', 0xff, b'b']);
        // SAFETY: s owns three initialized, unchanged bytes until free below.
        let first = unsafe { s.to_string_lossy() };
        // SAFETY: copying did not consume or free the original allocation.
        let second = unsafe { s.to_string_lossy() };
        assert_eq!(first, "a\u{fffd}b");
        assert_eq!(first, second);
        assert_eq!(freed_count(), 0);
        // SAFETY: this test transfers its live SDK allocation exactly once.
        unsafe { s.free_with(Some(test_free)) };
        assert_eq!(freed_count(), 1);
        assert_eq!(first, "a\u{fffd}b");
    }

    #[test]
    fn empty_stbstring_free_is_noop() {
        let _ = reset_freed();
        // SAFETY: this test transfers its live SDK allocation exactly once.
        unsafe { StbString::empty().free_with(Some(test_free)) };
        assert_eq!(freed_count(), 0);
    }

    #[cfg(feature = "json")]
    #[test]
    fn json_round_trip_preserves_structure() {
        let val = serde_json::json!({ "name": "echo", "args": [1, 2, 3], "ok": true });
        let stb = json::to_stable(&val, None);
        // SAFETY: stb owns a live allocation, freed below.
        let back = unsafe { json::from_stable(&stb) };
        assert_eq!(val, back);
        // SAFETY: this test transfers its live SDK allocation exactly once.
        unsafe { stb.free_with(Some(test_free)) };
        let _ = reset_freed();
    }

    #[test]
    fn step_result_done_round_trip() {
        let result_json = StbString::from_string(r#"{"content":[{"text":"hi"}]}"#.to_string());
        let sr = StepResult::done(result_json);
        assert_eq!(sr.tag, StepResultTag::Done);
        // SAFETY: tag == Done.
        let done = unsafe { sr.done_payload() };
        assert_eq!(
            // SAFETY: the initialized Done result is live until test_free below.
            unsafe { done.result.to_string_lossy() },
            r#"{"content":[{"text":"hi"}]}"#
        );
        // SAFETY: this test transfers its live SDK allocation exactly once.
        unsafe { done.result.free_with(Some(test_free)) };
        let _ = reset_freed();
    }

    #[test]
    fn step_result_pending_and_err() {
        let prog = StbString::from_string("...".to_string());
        let srp = StepResult::pending(prog);
        assert_eq!(srp.tag, StepResultTag::Pending);
        // SAFETY: tag == Pending.
        unsafe {
            assert_eq!(srp.pending_payload().progress.to_string_lossy(), "...");
        }
        unsafe { srp.pending_payload().progress.free_with(Some(test_free)) };

        let msg = StbString::from_string("boom".to_string());
        let sre = StepResult::err(msg);
        assert_eq!(sre.tag, StepResultTag::Err);
        // SAFETY: tag == Err.
        unsafe {
            assert_eq!(sre.err_payload().message.to_string_lossy(), "boom");
            sre.err_payload().message.free_with(Some(test_free));
        }
        let _ = reset_freed();
    }

    #[test]
    fn event_tag_count_is_38() {
        // Enumerate every tag; a compile-time + runtime guarantee that the
        // 37-category surface is intact (33 Pi on() categories + the
        // rpi-specific BeforeTuiStart + 2 UI prompt events + EditorChange).
        let tags = [
            EventTag::ProjectTrust,
            EventTag::ResourcesDiscover,
            EventTag::SessionStart,
            EventTag::SessionInfoChanged,
            EventTag::SessionBeforeSwitch,
            EventTag::SessionBeforeFork,
            EventTag::SessionBeforeCompact,
            EventTag::SessionCompact,
            EventTag::SessionShutdown,
            EventTag::SessionBeforeTree,
            EventTag::SessionTree,
            EventTag::Context,
            EventTag::BeforeProviderRequest,
            EventTag::BeforeProviderHeaders,
            EventTag::AfterProviderResponse,
            EventTag::BeforeAgentStart,
            EventTag::AgentStart,
            EventTag::AgentEnd,
            EventTag::AgentSettled,
            EventTag::TurnStart,
            EventTag::TurnEnd,
            EventTag::MessageStart,
            EventTag::MessageUpdate,
            EventTag::MessageEnd,
            EventTag::ToolExecutionStart,
            EventTag::ToolExecutionUpdate,
            EventTag::ToolExecutionEnd,
            EventTag::ModelSelect,
            EventTag::ThinkingLevelSelect,
            EventTag::ToolCall,
            EventTag::ToolResult,
            EventTag::UserBash,
            EventTag::Input,
            EventTag::BeforeTuiStart,
            EventTag::UiPromptStart,
            EventTag::UiPromptEnd,
            EventTag::EditorChange,
            EventTag::TurnEndPayload,
        ];
        assert_eq!(tags.len(), EVENT_TAG_COUNT);
        assert_eq!(EVENT_TAG_COUNT, 38);
        // Distinct discriminants 0..=36.
        let mut discs: Vec<u32> = tags.iter().map(|t| *t as u32).collect();
        discs.sort();
        assert_eq!(discs, (0..38).collect::<Vec<u32>>());
    }

    #[test]
    fn event_payloads_construct_and_free() {
        let m = StbString::from_string("msg".to_string());
        let ev = StablePluginEvent::message(EventTag::MessageEnd, m);
        assert_eq!(ev.tag, EventTag::MessageEnd);
        // SAFETY: tag == MessageEnd (message variant).
        unsafe {
            assert_eq!(ev.payload.message.message.to_string_lossy(), "msg");
            ev.payload.message.message.free_with(Some(test_free));
        }

        let tc = StablePluginEvent::tool_call(
            EventTag::ToolCall,
            StbString::from_string("call_1".to_string()),
            StbString::from_string("echo".to_string()),
            StbString::from_string("{}".to_string()),
        );
        // SAFETY: tag == ToolCall (tool_call variant).
        unsafe {
            assert_eq!(tc.payload.tool_call.tool_name.to_string_lossy(), "echo");
            tc.payload.tool_call.tool_call_id.free_with(Some(test_free));
            tc.payload.tool_call.tool_name.free_with(Some(test_free));
            tc.payload.tool_call.params.free_with(Some(test_free));
        }
        let _ = reset_freed();
    }

    #[test]
    fn plugin_api_is_pod_and_sized() {
        // The API struct is a plain old data struct: every fn pointer is
        // non-Drop, the struct has no Drop impl.
        let api = PluginApi {
            abi_version: RPI_PLUGIN_ABI_VERSION_UNIFIED,
            struct_size: core::mem::size_of::<PluginApi>() as u32,
            free_string: test_free,
            register_tool: None,
            register_command: None,
            register_shortcut: None,
            register_flag: None,
            register_provider: None,
            register_message_renderer: None,
            register_markdown_transformer: None,
            register_entry_renderer: None,
            register_event_handler: None,
            register_resources_discover: None,
            runtime_action: noop_runtime_action,
            dispatch_event: None,
            user_data: core::ptr::null_mut(),
            declare: None,
            register_before_agent_start: None,
            register_oauth_provider: None,
            register_streaming_provider: None,
            register_tool_with_wake: None,
            register_plugin_lifecycle: None,
            register_tool_prompt: None,
            register_oauth_provider_cancellable: None,
            register_tool_result: None,
            register_autocomplete_provider: None,
            register_command_completions: None,
            register_argument_suggester: None,
            register_tool_live: None,
            unregister_tool_live: None,
            register_before_provider_headers: None,
            update_tool_live: None,
            replace_live_tools: None,
            register_execution_hook: None,
            register_plugin_event: None,
            publish_plugin_event: None,
            unregister_plugin_event: None,
            register_plugin_service: None,
            call_plugin_service: None,
            unregister_plugin_service: None,
            register_live_command_handler: None,
            edit_live_commands: None,
            update_provider_catalog: None,
            register_images_provider: None,
        };
        // All optional slots are null → plugin must degrade.
        assert!(api.register_tool.is_none());
        assert!(api.register_event_handler.is_none());
        assert!(api.register_resources_discover.is_none());
        assert!(api.register_before_agent_start.is_none());
        // Copy (POD) — no UB from a plain copy.
        let _copy = api;
        assert!(!core::mem::needs_drop::<PluginApi>());
        assert!(!core::mem::needs_drop::<StbString>());
        assert!(!core::mem::needs_drop::<StepResult>());
        assert!(!core::mem::needs_drop::<StablePluginEvent>());
        assert!(!core::mem::needs_drop::<StableToolSchema>());
        assert!(
            !core::mem::needs_drop::<ProviderStreamControl>(),
            "the control struct is fn pointers + a u32: it must stay Copy/POD"
        );
        assert!(!core::mem::needs_drop::<OAuthRequestControl>());
    }

    /// New vtable slots must be **appended**, never inserted.
    ///
    /// A plugin compiled against a shorter `PluginApi` reads every field by
    /// offset. Inserting a slot in the middle would make that plugin read the
    /// new host's fields at the wrong offsets — silently, since both sides just
    /// see pointers. Appending is what lets a slot ship without an ABI version
    /// bump. This pins the three fields at the end and the identity markers at
    /// the front, so a future edit that inserts in the middle fails here.
    #[test]
    fn vtable_grows_only_at_the_end() {
        use core::mem::{align_of, size_of};

        // Identity markers stay first: a plugin reads these before anything
        // else, independent of the entrypoint arity.
        assert_eq!(core::mem::offset_of!(PluginApi, abi_version), 0);
        assert_eq!(
            core::mem::offset_of!(PluginApi, struct_size),
            size_of::<u32>()
        );

        // The most recently added slot is last, and the ones before it are
        // adjacent — i.e. nothing was wedged in between them.
        let declare = core::mem::offset_of!(PluginApi, declare);
        let prompt_slot = core::mem::offset_of!(PluginApi, register_before_agent_start);
        assert_eq!(
            prompt_slot,
            declare + size_of::<Option<extern "C" fn(StbStringRef) -> i32>>(),
            "register_before_agent_start must be appended right after `declare`; \
             inserting a slot earlier shifts every later offset and breaks \
             plugins built against the previous layout"
        );
        let oauth_slot = core::mem::offset_of!(PluginApi, register_oauth_provider);
        assert_eq!(
            oauth_slot,
            prompt_slot
                + size_of::<
                    Option<extern "C" fn(BeforeAgentStartFn, FreeStringFn, *mut c_void) -> i32>,
                >(),
            "register_oauth_provider must stay adjacent to register_before_agent_start"
        );
        let streaming_slot = core::mem::offset_of!(PluginApi, register_streaming_provider);
        assert_eq!(
            streaming_slot,
            oauth_slot
                + size_of::<
                    Option<
                        extern "C" fn(
                            StbStringRef,
                            OAuthRequestFn,
                            FreeStringFn,
                            *mut c_void,
                        ) -> i32,
                    >,
                >(),
            "register_streaming_provider must be appended after register_oauth_provider \
             so an older plugin's every offset stays valid"
        );
        assert_eq!(
            streaming_slot
                + size_of::<
                    Option<
                        extern "C" fn(
                            StbStringRef,
                            StbStringRef,
                            StbStringRef,
                            ProviderStreamRequestFn,
                            FreeStringFn,
                            *mut c_void,
                        ) -> i32,
                    >,
                >(),
            core::mem::offset_of!(PluginApi, register_tool_with_wake),
            "wake registration must follow streaming registration"
        );
        let lifecycle = core::mem::offset_of!(PluginApi, register_plugin_lifecycle);
        assert_eq!(
            lifecycle,
            core::mem::offset_of!(PluginApi, register_tool_with_wake) + size_of::<usize>()
        );
        let tool_prompt = core::mem::offset_of!(PluginApi, register_tool_prompt);
        assert_eq!(tool_prompt, lifecycle + size_of::<usize>());
        let cancellable = core::mem::offset_of!(PluginApi, register_oauth_provider_cancellable);
        assert_eq!(
            cancellable,
            tool_prompt + size_of::<usize>(),
            "register_oauth_provider_cancellable must be appended after register_tool_prompt"
        );
        let tool_result = core::mem::offset_of!(PluginApi, register_tool_result);
        assert_eq!(
            tool_result,
            cancellable + size_of::<usize>(),
            "register_tool_result must be appended after register_oauth_provider_cancellable"
        );
        let autocomplete = core::mem::offset_of!(PluginApi, register_autocomplete_provider);
        assert_eq!(
            autocomplete,
            tool_result + size_of::<usize>(),
            "register_autocomplete_provider must be appended after register_tool_result"
        );
        let command_completions = core::mem::offset_of!(PluginApi, register_command_completions);
        assert_eq!(
            command_completions,
            autocomplete + size_of::<usize>(),
            "register_command_completions must be appended after register_autocomplete_provider"
        );
        let argument_suggester = core::mem::offset_of!(PluginApi, register_argument_suggester);
        assert_eq!(
            argument_suggester,
            command_completions + size_of::<usize>(),
            "register_argument_suggester must be appended after register_command_completions"
        );
        let register_tool_live = core::mem::offset_of!(PluginApi, register_tool_live);
        assert_eq!(
            register_tool_live,
            argument_suggester + size_of::<usize>(),
            "register_tool_live must be appended after register_argument_suggester"
        );
        let unregister_tool_live = core::mem::offset_of!(PluginApi, unregister_tool_live);
        assert_eq!(
            unregister_tool_live,
            register_tool_live + size_of::<usize>(),
            "unregister_tool_live must be appended after register_tool_live"
        );
        let headers = core::mem::offset_of!(PluginApi, register_before_provider_headers);
        assert_eq!(headers, unregister_tool_live + size_of::<usize>());
        let update = core::mem::offset_of!(PluginApi, update_tool_live);
        assert_eq!(update, headers + size_of::<usize>());
        let batch = core::mem::offset_of!(PluginApi, replace_live_tools);
        assert_eq!(batch, update + size_of::<usize>());
        let hook = core::mem::offset_of!(PluginApi, register_execution_hook);
        assert_eq!(hook, batch + size_of::<usize>());
        let slot = size_of::<usize>();
        assert_eq!(
            core::mem::offset_of!(PluginApi, register_plugin_event),
            hook + slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, publish_plugin_event),
            hook + 2 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, unregister_plugin_event),
            hook + 3 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, register_plugin_service),
            hook + 4 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, call_plugin_service),
            hook + 5 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, unregister_plugin_service),
            hook + 6 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, register_live_command_handler),
            hook + 7 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, edit_live_commands),
            hook + 8 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, update_provider_catalog),
            hook + 9 * slot
        );
        assert_eq!(
            core::mem::offset_of!(PluginApi, register_images_provider),
            hook + 10 * slot
        );
        assert_eq!(size_of::<PluginApi>(), hook + 11 * slot);
        assert_eq!(align_of::<PluginApi>(), align_of::<*const ()>());
    }

    #[test]
    fn runtime_action_ids_are_explicitly_validated() {
        let ids = [
            RuntimeActionId::SendMessage,
            RuntimeActionId::SendUserMessage,
            RuntimeActionId::AppendEntry,
            RuntimeActionId::SetSessionName,
            RuntimeActionId::GetActiveTools,
            RuntimeActionId::SetActiveTools,
            RuntimeActionId::SetModel,
            RuntimeActionId::GetThinkingLevel,
            RuntimeActionId::SetThinkingLevel,
            RuntimeActionId::Compact,
            RuntimeActionId::GetSystemPrompt,
            RuntimeActionId::NewSession,
            RuntimeActionId::Fork,
            RuntimeActionId::NavigateTree,
            RuntimeActionId::SwitchSession,
            RuntimeActionId::Reload,
            RuntimeActionId::GetCliFlag,
            RuntimeActionId::UiDialog,
            RuntimeActionId::SetStatus,
            RuntimeActionId::SetEditorText,
            RuntimeActionId::GetSessionBranch,
            RuntimeActionId::StdioLifecycle,
            RuntimeActionId::UiComponent,
            RuntimeActionId::GetExecutionContext,
            RuntimeActionId::SideQuestion,
            RuntimeActionId::ListCommands,
            RuntimeActionId::Abort,
            RuntimeActionId::RelayUiDialog,
            RuntimeActionId::StopRound,
            RuntimeActionId::ToolProgram,
            RuntimeActionId::ReloadModels,
            RuntimeActionId::GetEditorText,
            RuntimeActionId::IndependentRun,
            RuntimeActionId::UiNotify,
            RuntimeActionId::GetContextUsage,
            RuntimeActionId::RegisterPendingNamespace,
            RuntimeActionId::SettlePendingNamespace,
            RuntimeActionId::GetPendingNamespaces,
            RuntimeActionId::AppendUsage,
            RuntimeActionId::GetSettings,
            RuntimeActionId::GetCapabilities,
        ];

        // Stable wire ids must not depend on which proposal was merged first.
        for expected in ids {
            let raw = u32::from(expected);
            assert_eq!(RuntimeActionId::try_from(raw), Ok(expected));
            assert_eq!(u32::from(expected), raw);
        }
        assert_eq!(
            RuntimeActionId::try_from(24),
            Err(UnknownRuntimeActionId(24))
        );
        assert_eq!(u32::from(RuntimeActionId::SideQuestion), 25);
        assert_eq!(u32::from(RuntimeActionId::ListCommands), 26);
        assert_eq!(u32::from(RuntimeActionId::Abort), 27);
        assert_eq!(u32::from(RuntimeActionId::RelayUiDialog), 28);
        assert_eq!(u32::from(RuntimeActionId::StopRound), 29);
        assert_eq!(u32::from(RuntimeActionId::ToolProgram), 30);
        assert_eq!(u32::from(RuntimeActionId::ReloadModels), 31);
        assert_eq!(u32::from(RuntimeActionId::GetEditorText), 32);
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::ListCommands));
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::Abort));
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::RelayUiDialog));
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::StopRound));
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::ReloadModels));
        assert!(RuntimeActionId::ALL.contains(&RuntimeActionId::GetEditorText));
        assert_eq!(u32::from(RuntimeActionId::IndependentRun), 33);
        assert_eq!(u32::from(RuntimeActionId::UiNotify), 34);
        assert_eq!(u32::from(RuntimeActionId::GetContextUsage), 35);
        assert_eq!(u32::from(RuntimeActionId::RegisterPendingNamespace), 36);
        assert_eq!(u32::from(RuntimeActionId::SettlePendingNamespace), 37);
        assert_eq!(u32::from(RuntimeActionId::GetPendingNamespaces), 38);
        assert_eq!(
            RuntimeActionId::try_from(42),
            Err(UnknownRuntimeActionId(42))
        );
        assert_eq!(u32::from(RuntimeActionId::GetSettings), 40);
        assert_eq!(u32::from(RuntimeActionId::GetCapabilities), 41);
        assert_eq!(u32::from(RuntimeActionId::AppendUsage), 39);
        assert_eq!(RuntimeActionId::MAX, 41);
        // One past the highest defined id is rejected (nothing is silently
        // accepted), and so is the u32 ceiling.
        let one_past_last = RuntimeActionId::MAX + 1;
        assert_eq!(
            RuntimeActionId::try_from(one_past_last),
            Err(UnknownRuntimeActionId(one_past_last))
        );
        assert_eq!(
            RuntimeActionId::try_from(u32::MAX),
            Err(UnknownRuntimeActionId(u32::MAX))
        );
    }

    #[cfg(feature = "json")]
    #[test]
    fn cache_queries_preserve_old_host_unsupported_status() {
        extern "C" fn old_host(_: u32, _: StbStringRef, _: *mut StbString, _: *mut c_void) -> i32 {
            2
        }
        let mut api = entrypoint_test_api();
        api.runtime_action = old_host;
        assert_eq!(
            register_pending_namespace(&api, &serde_json::json!({"name":"docs"})),
            Err(2)
        );
        assert_eq!(
            settle_pending_namespace(&api, "docs", 1, "ready", None),
            Err(2)
        );
        assert_eq!(get_pending_namespaces(&api), Err(2));
        assert_eq!(get_settings(&api), Err(2));
        assert_eq!(get_capabilities(&api), Err(2));
        assert_eq!(
            append_usage(&api, &serde_json::json!({}), "meter", None, None, None),
            Err(2)
        );
    }

    fn entrypoint_test_api() -> PluginApi {
        PluginApi {
            abi_version: RPI_PLUGIN_ABI_VERSION_UNIFIED,
            struct_size: core::mem::size_of::<PluginApi>() as u32,
            free_string: test_free,
            register_tool: None,
            register_command: None,
            register_shortcut: None,
            register_flag: None,
            register_provider: None,
            register_message_renderer: None,
            register_markdown_transformer: None,
            register_entry_renderer: None,
            register_event_handler: None,
            register_resources_discover: None,
            runtime_action: noop_runtime_action,
            dispatch_event: None,
            user_data: core::ptr::null_mut(),
            declare: None,
            register_before_agent_start: None,
            register_oauth_provider: None,
            register_streaming_provider: None,
            register_tool_with_wake: None,
            register_plugin_lifecycle: None,
            register_tool_prompt: None,
            register_oauth_provider_cancellable: None,
            register_tool_result: None,
            register_autocomplete_provider: None,
            register_command_completions: None,
            register_argument_suggester: None,
            register_tool_live: None,
            unregister_tool_live: None,
            register_before_provider_headers: None,
            update_tool_live: None,
            replace_live_tools: None,
            register_execution_hook: None,
            register_plugin_event: None,
            publish_plugin_event: None,
            unregister_plugin_event: None,
            register_plugin_service: None,
            call_plugin_service: None,
            unregister_plugin_service: None,
            register_live_command_handler: None,
            edit_live_commands: None,
            update_provider_catalog: None,
            register_images_provider: None,
        }
    }

    #[test]
    fn provider_catalog_update_checks_tail_and_forwards_borrowed_refs() {
        #[derive(Default)]
        struct Host {
            status: i32,
            seen: [String; 2],
        }
        extern "C" fn update(
            provider_id: StbStringRef,
            models_json: StbStringRef,
            user_data: *mut c_void,
        ) -> i32 {
            let host = unsafe { &mut *(user_data as *mut Host) };
            host.seen = [
                unsafe { provider_id.as_str() }.to_owned(),
                unsafe { models_json.as_str() }.to_owned(),
            ];
            host.status
        }
        let mut api = entrypoint_test_api();
        let mut host = Host {
            status: 5,
            ..Default::default()
        };
        api.user_data = &mut host as *mut Host as *mut c_void;
        let update_end = core::mem::offset_of!(PluginApi, update_provider_catalog)
            + core::mem::size_of::<usize>();
        api.struct_size = (update_end - 1) as u32;
        assert_eq!(
            update_provider_catalog(&api, "acme", "[]"),
            UPDATE_PROVIDER_CATALOG_UNSUPPORTED
        );
        api.struct_size = update_end as u32;
        assert_eq!(
            update_provider_catalog(&api, "acme", "[]"),
            UPDATE_PROVIDER_CATALOG_UNSUPPORTED
        );
        api.update_provider_catalog = Some(update);
        assert_eq!(update_provider_catalog(&api, "acme", "[]"), 5);
        assert_eq!(host.seen, ["acme", "[]"]);
    }

    mod live_tools {
        use super::*;

        const SCHEMA: LiveToolSchema<'static> = LiveToolSchema {
            name: "echo",
            description: "Echo a message",
            parameters: r#"{"type":"object"}"#,
        };

        fn install(api: &PluginApi, schema: LiveToolSchema<'_>) -> i32 {
            extern "C" fn execute(
                _: StbStringRef,
                _: StbString,
                _: Option<FreeStringFn>,
            ) -> StepHandle {
                ptr::null_mut()
            }
            extern "C" fn poll(
                _: StepHandle,
                _: Option<ToolPartialCb>,
                _: *mut c_void,
            ) -> StepResult {
                StepResult::done(StbString::empty())
            }
            extern "C" fn noop(_: StepHandle) {}
            register_tool_live(api, schema, execute, poll, noop, noop)
        }

        #[derive(Default)]
        struct Host {
            status: i32,
            received: [String; 3],
            frees: usize,
        }

        extern "C" fn register(
            schema: *const StableToolSchema,
            _: ToolExecuteFn,
            _: ToolPollFn,
            _: ToolCancelFn,
            _: ToolDestroyFn,
            free: FreeStringFn,
            handle: *mut c_void,
        ) -> i32 {
            // SAFETY: the test lends the host exclusively for this synchronous
            // call. The helper transfers each field once, even on rejection.
            let (host, schema) = unsafe { (&mut *handle.cast::<Host>(), &*schema) };
            host.received = [schema.name, schema.description, schema.parameters].map(|field| {
                let text = stb_text!(field);
                // SAFETY: return each owned field to its producer exactly once.
                unsafe { free(field) };
                host.frees += 1;
                text
            });
            host.status
        }

        #[test]
        fn missing_or_short_slots_skip_the_host() {
            let mut api = entrypoint_test_api();
            assert_eq!(install(&api, SCHEMA), REGISTER_TOOL_LIVE_UNSUPPORTED);
            assert_eq!(
                unregister_tool_live(&api, 1),
                REGISTER_TOOL_LIVE_UNSUPPORTED
            );

            let mut host = Host::default();
            api.user_data = ptr::from_mut(&mut host).cast();
            api.register_tool_live = Some(register);
            api.struct_size = core::mem::offset_of!(PluginApi, register_tool_live) as u32;
            assert_eq!(install(&api, SCHEMA), REGISTER_TOOL_LIVE_UNSUPPORTED);
            api.struct_size = core::mem::offset_of!(PluginApi, unregister_tool_live) as u32 - 1;
            assert_eq!(install(&api, SCHEMA), REGISTER_TOOL_LIVE_UNSUPPORTED);
            assert_eq!(host.frees, 0);
        }

        #[test]
        fn update_checks_tail_and_transfers_strings_on_both_outcomes() {
            extern "C" fn update(
                token: i32,
                schema: *const StableToolSchema,
                free: FreeStringFn,
                handle: *mut c_void,
            ) -> i32 {
                // SAFETY: test owns the synchronous host and the transferred strings.
                let host = unsafe { &mut *handle.cast::<Host>() };
                let s = unsafe { &*schema };
                for field in [s.name, s.description, s.parameters] {
                    unsafe { free(field) };
                    host.frees += 1;
                }
                if token == 7 {
                    8
                } else {
                    REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
                }
            }
            let mut api = entrypoint_test_api();
            let mut host = Host::default();
            api.user_data = ptr::from_mut(&mut host).cast();
            assert_eq!(
                update_tool_live(&api, 7, SCHEMA),
                REGISTER_TOOL_LIVE_UNSUPPORTED
            );
            api.update_tool_live = Some(update);
            api.struct_size = core::mem::offset_of!(PluginApi, replace_live_tools) as u32 - 1;
            assert_eq!(
                update_tool_live(&api, 7, SCHEMA),
                REGISTER_TOOL_LIVE_UNSUPPORTED
            );
            api.struct_size += 1;
            assert_eq!(update_tool_live(&api, 7, SCHEMA), 8);
            assert_eq!(
                update_tool_live(&api, 9, SCHEMA),
                REGISTER_TOOL_LIVE_UNKNOWN_TOKEN
            );
            assert_eq!(host.frees, 6);
        }

        #[cfg(feature = "json")]
        #[test]
        fn batch_probes_the_appended_slot_and_maps_tokens_in_order() {
            extern "C" fn exec(
                _: StbStringRef,
                _: StbString,
                _: Option<FreeStringFn>,
            ) -> StepHandle {
                ptr::null_mut()
            }
            extern "C" fn poll(
                _: StepHandle,
                _: Option<ToolPartialCb>,
                _: *mut c_void,
            ) -> StepResult {
                StepResult::done(StbString::empty())
            }
            extern "C" fn noop(_: StepHandle) {}
            extern "C" fn replace(
                _: StbStringRef,
                _: ToolExecuteFn,
                _: ToolPollFn,
                _: ToolCancelFn,
                _: ToolDestroyFn,
                _: FreeStringFn,
                _: *mut c_void,
            ) -> i32 {
                42
            }
            let submit = |api: &PluginApi| {
                replace_live_tools(
                    api,
                    &[1],
                    &[serde_json::json!({}), serde_json::json!({})],
                    exec,
                    poll,
                    noop,
                    noop,
                )
            };
            let mut api = entrypoint_test_api();
            assert_eq!(submit(&api), Err(REGISTER_TOOL_LIVE_UNSUPPORTED));
            api.replace_live_tools = Some(replace);
            api.struct_size = core::mem::offset_of!(PluginApi, register_execution_hook) as u32 - 1;
            assert_eq!(submit(&api), Err(REGISTER_TOOL_LIVE_UNSUPPORTED));
            api.struct_size += 1;
            assert_eq!(submit(&api).unwrap(), [42, 43]);
        }

        #[test]
        fn host_reclaims_fresh_copies_on_success_and_error() {
            let mut api = entrypoint_test_api();
            api.register_tool_live = Some(register);
            // Exactly enough room for registration, without the removal slot.
            api.struct_size = core::mem::offset_of!(PluginApi, unregister_tool_live) as u32;
            let name = String::from(SCHEMA.name);
            let schema = LiveToolSchema {
                name: &name,
                ..SCHEMA
            };
            reset_freed();
            for status in [
                42,
                REGISTER_TOOL_LIVE_DUPLICATE_NAME,
                REGISTER_TOOL_LIVE_UNAVAILABLE,
            ] {
                let mut host = Host {
                    status,
                    ..Host::default()
                };
                api.user_data = ptr::from_mut(&mut host).cast();
                assert_eq!(install(&api, schema), status);
                assert_eq!(
                    host.received,
                    [schema.name, schema.description, schema.parameters]
                );
                assert_eq!(host.frees, 3);
                assert_eq!(freed_count(), 0, "must not use the host's deallocator");
            }
            assert_eq!(name, SCHEMA.name);
        }
    }

    #[test]
    fn register_entrypoint_version_mismatch_refuses() {
        let api = entrypoint_test_api();
        assert_eq!(RPI_PLUGIN_ABI_VERSION_UNIFIED, 4);

        // A future version is rejected by the pre-dereference check.
        let mut future_api = api;
        future_api.abi_version = RPI_PLUGIN_ABI_VERSION_UNIFIED + 1;
        let rc = unsafe {
            register_entrypoint(&future_api, |_| {
                panic!("body must not run on version mismatch");
            })
        };
        assert_eq!(rc, 1);

        // Right version → body runs, rc propagated.
        let rc = unsafe { register_entrypoint(&api, |_| 0) };
        assert_eq!(rc, 0);
        let rc = unsafe { register_entrypoint(&api, |_| 42) };
        assert_eq!(rc, 42);

        // Null api → refuse.
        let rc = unsafe { register_entrypoint(core::ptr::null(), |_| 0) };
        assert_ne!(rc, 0);
        let _ = reset_freed();
    }

    #[test]
    fn register_entrypoint_accepts_short_vtables_without_reading_missing_slots() {
        extern "C" fn declare(_: StbStringRef) -> i32 {
            7
        }
        extern "C" fn provider(
            _: StbStringRef,
            _: StbStringRef,
            _: StbStringRef,
            _: ProviderRequestFn,
            _: FreeStringFn,
            _: *mut c_void,
        ) -> i32 {
            0
        }
        for size in [
            core::mem::offset_of!(PluginApi, declare),
            core::mem::offset_of!(PluginApi, register_before_agent_start),
            core::mem::offset_of!(PluginApi, register_oauth_provider),
            core::mem::offset_of!(PluginApi, register_streaming_provider),
            core::mem::offset_of!(PluginApi, register_tool_with_wake),
            core::mem::offset_of!(PluginApi, register_plugin_lifecycle),
            core::mem::offset_of!(PluginApi, register_tool_prompt),
            core::mem::offset_of!(PluginApi, register_oauth_provider_cancellable),
            core::mem::offset_of!(PluginApi, register_before_provider_headers),
        ] {
            let mut api = entrypoint_test_api();
            api.struct_size = size as u32;
            api.register_provider = Some(provider);
            api.declare = Some(declare);
            // Allocate exactly the old layout's size, with pointer alignment.
            let mut old = vec![0usize; size / core::mem::size_of::<usize>()];
            // SAFETY: both buffers are valid for size bytes; the old layout is
            // a fully initialized prefix ending at a complete field boundary.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    (&api as *const PluginApi).cast::<u8>(),
                    old.as_mut_ptr().cast::<u8>(),
                    size,
                );
            }
            let mut called = false;
            let rc = unsafe {
                register_entrypoint(old.as_ptr().cast(), |api| {
                    called = true;
                    assert_eq!(api.struct_size, size as u32);
                    assert!(api.register_before_provider_headers.is_none());
                    assert!(api.register_streaming_provider.is_none());
                    assert!(api.register_tool_with_wake.is_none());
                    assert!(api.register_plugin_lifecycle.is_none());
                    assert!(api.register_tool_prompt.is_none());
                    assert!(api.register_oauth_provider_cancellable.is_none());
                    assert!(
                        api.register_provider.is_some(),
                        "one-shot fallback remains available"
                    );
                    if size > core::mem::offset_of!(PluginApi, declare) {
                        assert_eq!((api.declare.unwrap())(StbStringRef::from_str("{}")), 7);
                    } else {
                        assert!(api.declare.is_none());
                    }
                    0
                })
            };
            assert_eq!(rc, 0);
            assert!(
                called,
                "the plugin registration body must run on an older host"
            );
        }
    }

    #[test]
    fn register_entrypoint_rejects_incomplete_mandatory_fields_or_slots() {
        for size in [
            core::mem::offset_of!(PluginApi, declare) - 1,
            core::mem::offset_of!(PluginApi, register_streaming_provider) + 1,
            core::mem::offset_of!(PluginApi, register_oauth_provider_cancellable) + 1,
        ] {
            let mut api = entrypoint_test_api();
            api.struct_size = size as u32;
            let rc = unsafe { register_entrypoint(&api, |_| panic!("incomplete ABI layout")) };
            assert_eq!(rc, 3);
        }
    }

    #[test]
    fn oauth_request_control_layout_is_pinned() {
        use core::mem::{align_of, offset_of, size_of};
        // Three words after the leading u32, with the pointers aligned: the
        // same shape on 32-bit and 64-bit targets.
        assert_eq!(offset_of!(OAuthRequestControl, struct_size), 0);
        assert_eq!(
            offset_of!(OAuthRequestControl, is_cancelled),
            size_of::<*const ()>()
        );
        assert_eq!(
            offset_of!(OAuthRequestControl, user_data),
            2 * size_of::<*const ()>()
        );
        assert_eq!(size_of::<OAuthRequestControl>(), 3 * size_of::<*const ()>());
        assert_eq!(align_of::<OAuthRequestControl>(), align_of::<*const ()>());
        assert!(!core::mem::needs_drop::<OAuthRequestControl>());
    }

    extern "C" fn cancelled_now(_: *mut c_void) -> i32 {
        1
    }

    #[test]
    fn oauth_request_control_is_polled_only_when_the_host_supplied_it() {
        let mut control = OAuthRequestControl::uncancellable();
        // SAFETY: null is an accepted input; the other controls are live locals.
        assert!(!unsafe { OAuthRequestControl::poll_cancelled(core::ptr::null()) });
        assert!(!unsafe { OAuthRequestControl::poll_cancelled(&control) });
        control.is_cancelled = cancelled_now;
        assert!(unsafe { OAuthRequestControl::poll_cancelled(&control) });
        // A host that supplied only the leading u32, or stopped before
        // `user_data`, is never polled through the missing fields.
        control.struct_size = core::mem::size_of::<u32>() as u32;
        assert!(!unsafe { OAuthRequestControl::poll_cancelled(&control) });
        control.struct_size = core::mem::offset_of!(OAuthRequestControl, user_data) as u32;
        assert!(!unsafe { OAuthRequestControl::poll_cancelled(&control) });
    }

    std::thread_local! {
        static OAUTH_SLOT: std::cell::Cell<&'static str> = const { std::cell::Cell::new("") };
    }

    extern "C" fn record_cancellable_oauth(
        _: StbStringRef,
        _: OAuthRequestControlFn,
        _: FreeStringFn,
        _: *mut c_void,
    ) -> i32 {
        OAUTH_SLOT.with(|slot| slot.set("cancellable"));
        1
    }

    extern "C" fn record_legacy_oauth(
        _: StbStringRef,
        _: OAuthRequestFn,
        _: FreeStringFn,
        _: *mut c_void,
    ) -> i32 {
        OAUTH_SLOT.with(|slot| slot.set("legacy"));
        1
    }

    extern "C" fn unused_control_request(
        _: StbStringRef,
        _: *const OAuthRequestControl,
        _: *mut StbString,
        _: *mut c_void,
    ) -> i32 {
        0
    }

    extern "C" fn unused_legacy_request(_: StbStringRef, _: *mut StbString, _: *mut c_void) -> i32 {
        0
    }

    #[test]
    fn oauth_registration_prefers_cancellable_slot_and_falls_back_to_legacy() {
        let manifest = r#"{"id":"acme"}"#;
        let register = |api: &PluginApi| {
            register_oauth_provider_cancellable(
                api,
                manifest,
                unused_control_request,
                unused_legacy_request,
                core::ptr::null_mut(),
            )
        };

        // A current host offers both slots: the cancellable one is used.
        let mut current = entrypoint_test_api();
        current.register_oauth_provider = Some(record_legacy_oauth);
        current.register_oauth_provider_cancellable = Some(record_cancellable_oauth);
        assert_eq!(register(&current), 1);
        assert_eq!(OAUTH_SLOT.with(std::cell::Cell::get), "cancellable");

        // A host that predates the slot: its vtable ends where the slot begins.
        // The entrypoint normalizes the missing slot to `None`, so the legacy
        // slot receives the registration.
        let size = core::mem::offset_of!(PluginApi, register_oauth_provider_cancellable);
        let mut old = entrypoint_test_api();
        old.struct_size = size as u32;
        old.register_oauth_provider = Some(record_legacy_oauth);
        old.register_oauth_provider_cancellable = None;
        let mut buffer = vec![0usize; size / core::mem::size_of::<usize>()];
        // SAFETY: the buffer holds exactly the old layout's `size` bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (&old as *const PluginApi).cast::<u8>(),
                buffer.as_mut_ptr().cast::<u8>(),
                size,
            );
        }
        let rc = unsafe {
            register_entrypoint(buffer.as_ptr().cast(), |api| {
                assert!(api.register_oauth_provider_cancellable.is_none());
                register(api)
            })
        };
        assert_eq!(rc, 1);
        assert_eq!(OAUTH_SLOT.with(std::cell::Cell::get), "legacy");

        // A host with neither slot cannot register the provider.
        let mut none = entrypoint_test_api();
        none.register_oauth_provider = None;
        assert_eq!(register(&none), -1);
    }
}
