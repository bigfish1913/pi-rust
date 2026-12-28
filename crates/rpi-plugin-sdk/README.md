# rpi-plugin-sdk

[![crates.io](https://img.shields.io/crates/v/rpi-plugin-sdk.svg)](https://crates.io/crates/rpi-plugin-sdk)
[![docs.rs](https://docs.rs/rpi-plugin-sdk/badge.svg)](https://docs.rs/rpi-plugin-sdk)

The stable `#[repr(C)]` ABI contract for rpi plugins. Depend on this crate, and
nothing else, to build a Rust `cdylib` that extends the `rpi` agent with tools,
providers, slash commands, event handlers, renderers and discovered resources.

The default SDK has **no dependency on the rpi runtime** on purpose. A plugin
must not link the host — both sides share only the ABI types defined here.
The optional `provider` feature adds plugin-side AI helpers, without depending
on the CLI or host loader.

## Install

```toml
[package]
name = "my-rpi-extension"

[lib]
crate-type = ["cdylib"]

[dependencies]
rpi-plugin-sdk = "0.3"
serde_json = "1"
```

## Minimal plugin

```rust
use rpi_plugin_sdk::{export_plugin, StbStringRef};

export_plugin!(|api| {
    // Optional: declare a load priority and the platforms this plugin supports.
    if let Some(declare) = api.declare {
        declare(StbStringRef::from_str(r#"{"priority":60,"platforms":["linux"]}"#));
    }

    // ... register tools, providers, commands and handlers through `api` ...

    0 // status code: 0 = success
});
```

The macro emits the `rpi_plugin_register` symbol. The version lives *inside* the
`PluginApi` struct (`abi_version`, `struct_size`) rather than in the symbol name,
so the entrypoint signature does not change when the struct grows.

## Live tool registration

While the plugin registration is active, call `register_tool_live` with the
session's `PluginApi` and borrowed Rust strings. Pass the same four callbacks
used for a regular tool.

```rust,ignore
let schema = rpi_plugin_sdk::LiveToolSchema {
    name: "echo",
    description: "Echo a message",
    parameters: r#"{"type":"object"}"#,
};
let token = rpi_plugin_sdk::register_tool_live(api, schema, execute, poll, cancel, destroy);
```

Keep a positive token for `unregister_tool_live(api, token)`. A negative value
reports an error. A missing slot or short vtable returns
`REGISTER_TOOL_LIVE_UNSUPPORTED` before any schema allocation. The helper makes
fresh copies for each host call, so the same borrowed schema is safe to reuse.

When calling the raw `PluginApi::register_tool_live` slot directly, transfer
three independently owned `StableToolSchema` strings. The host frees all three
through `plugin_free_string` before returning, even on failure. Copies of the
raw struct share those pointers and must never be reused or freed afterward.

## Tool prompt metadata

Like pi, a tool's provider-facing schema and its system-prompt contributions
are independent. After registering a tool, optionally register `promptSnippet`
and `promptGuidelines` through the appended `PluginApi::register_tool_prompt` slot:

```rust,ignore
if let Some(register_prompt) = api.register_tool_prompt {
    let status = register_prompt(
        StbStringRef::from_str("my_tool"),
        StbStringRef::from_str(r#"{"promptSnippet":"Brief tool summary","promptGuidelines":["Use my_tool for its specific purpose"]}"#),
    );
    if status != 0 { return status; }
}
```

The tool must already exist in the registering plugin's local registry. The host
copies the borrowed arguments immediately. Status codes are `0` (success), `1`
(unknown tool), `2` (invalid metadata object), and `-1` (outside registration).
Missing fields default to no contribution; an empty object clears the metadata.
Snippets and rules are trimmed and empty entries ignored. Only active tools
contribute; rules are deduplicated in active-tool order, even across tools and
core rules. Rules do not require a snippet. Metadata follows the winning tool
through name collisions, snapshots and reload; an extension replacing a built-in
does not inherit the built-in's prompt metadata.

A tool without a snippet is not repeated in the prompt's text list, but its
schema still makes it callable. Older plugins remain compatible: neither
`StableToolSchema` nor the ABI version changes. On older hosts the optional slot
is `None`; skip metadata registration, **not** tool registration. The CLI does not
invent rules for external tools (including `todo`); extensions must opt in.

### Deferred loading for static tools

A self-contained plugin that only registers fixed tools and their prompt
metadata can opt into deferred loading inside `export_plugin!`.

```rust,ignore
if let Some(declare) = api.declare {
    declare(rpi_plugin_sdk::StbStringRef::from_str(r#"{"lazyTools":true}"#));
}
```

This declaration promises that loading and registration have no required
side effects. Tool names, schemas and prompt metadata must stay identical
across sessions, working directories, settings and environment changes. Do
not opt in if the extension needs initialization at startup, sibling files
next to its library, runtime registration, workers or lifecycle callbacks.
Handlers, commands, providers, stdio owners and other mixed registrations load
eagerly. Older hosts ignore the declaration.

Ordinary CLI discovery records eligible registrations in the private agent
home under `cache/plugin-tools-v1`. An unavailable cache falls back to normal
loading. The first launch opens the plugin and writes metadata. On later
launches the host advertises the same tools in discovery order before RPC
readiness. Filtering and prompt contributions still apply. The first call
loads a private copy on a blocking worker, verifies the image digest and
registration, and shares the result with concurrent calls. A changed plugin
or a mismatched registration fails the call. Use `/reload` to rediscover it.
Exact resource selection and shared Host image loading remain eager.

## Editor draft and completion

Pi exposes `ui.getEditorText()` and `ui.addAutocompleteProvider()`; rpi mirrors
both, plus pi's `RegisteredCommand.getArgumentCompletions`.

- `RuntimeActionId::GetEditorText` (`32`): `{}` → `{"text": "...", "cursor": N}`
  where `cursor` is a byte offset. Never an error — a host without an editor
  (RPC, print, headless) returns an empty draft, so degrade instead of branching
  on a failure. The TUI republishes the draft every tick, including cursor-only
  moves. `EventTag::EditorChange` still carries no text by design.
- `PluginApi::register_autocomplete_provider` (helper:
  `register_autocomplete_provider`): the handler receives
  `{"text","cursor","line","linePrefix"}` and returns
  `{"items":[{"text","label"?,"description"?,"insertSpace"?,"isDirectory"?}]}`.
  Return `0` with candidates, or `1` (or an empty list) for "no opinion" — the
  host then asks the next plugin and finally falls back to the built-in
  file/slash providers. Plugin providers run *before* the built-ins. `out` is
  plugin-owned and reclaimed with the `plugin_free_string` registered alongside.
- `PluginApi::register_command_completions` (helper:
  `register_command_completions`): attach `getArgumentCompletions` to a command
  this plugin already registered. The handler receives
  `{"argumentPrefix":"con"}`; status is `0`, `1` (unknown command) or `-1`
  (outside registration / older host).

Both slots are appended to the vtable without changing the ABI version, so an
older host leaves them `None`: skip the registration, never abort the plugin's
own registration over it.

## Safe plugin helpers

`handles::ToolHandles<T>` keeps tool state inside the plugin and returns opaque
numeric `StepHandle` tokens. `get` retains an `Arc`, `lock` serializes state
updates, and `cancel` sets a separate atomic flag without waiting for a poll.
`remove` cancels and retires the token; repeated removal and unknown handles are
no-ops. An in-flight callback keeps its state alive until it returns. Workers
can share the flag through `insert_with_cancel`.

`event_handler!` defines an event callback with a tag-checked `EventView` and
panic containment. Its accessors return owned strings, so handlers never read
the ABI union directly or retain host pointers. Event buffers are borrowed
during fan-out and must not be freed by handlers.

```rust
rpi_plugin_sdk::event_handler! {
    fn observe_message(event, _user_data) {
        if let Some(message) = event.message_text() {
            println!("{message}");
        }
        rpi_plugin_sdk::EVENT_HANDLER_CONTINUE
    }
}
```

These helpers preserve the C ABI. They require an SDK release containing the
helpers; packages using a local path dependency must publish that SDK before
publishing dependent packages.

`string_handler!` adapts command, prompt and runtime-action callbacks to `&str`
inputs and a lifetime-bound `callbacks::Output`. The tuple-input form
`fn discover((cwd, reason), output, user_data)` supports resource discovery.
`Output::write` handles null slots and reclaims earlier writes without freeing
host-owned input. The SDK's
`callbacks::free_string` is the producer-side ABI deallocator to register for
SDK-allocated outputs. The two-argument `execute_handler!` form adapts borrowed
tool call IDs and gives the body an `OwnedString` parameter, reclaiming it even
on refusal or invalid UTF-8 in the call ID. Its three-argument form preserves
raw parameters and their deallocator for custom ABI handling.
`take_step_result!` copies and reclaims a plugin-owned result into the pointer-free
`callbacks::Step` enum. It requires an explicit unsafe call site, just like the
underlying function; the macro cannot prove an arbitrary result's ownership.
`callbacks::take_step_result_with` uses a specified producer's deallocator when
receiving a result from another plugin. These are ABI boundaries: the host must still honor
buffer validity and producer allocation ownership.

`take_step!` is that copy-and-reclaim without a caller-side `unsafe` block: it
asserts the union-arm and ownership contract once, inside the SDK, and returns
the pointer-free `callbacks::Step`. `take_step_with!` does the same with an
explicit producer deallocator for a result from another plugin instance. Keep
`take_step_result!` only for a call site that has to spell the ownership
argument out itself.

`call_action!` is the outbound counterpart: it calls a runtime action and returns
`(status_code, body)`, doing the allocate/call/read/free dance inside the SDK:

```rust
let (rc, body) = rpi_plugin_sdk::call_action!(&api, RuntimeActionId::Abort, "{}");
// rc 0 = the host answered; parse `body` yourself.
```

`stb_text!` copies an ABI string (`StbString` or `StbStringRef`) without freeing
it — for an owned string the plugin is about to hand back, a `StableToolSchema`
field, or a borrowed input valid for the current call. `stb_take!` reads *and*
reclaims an owned string with its producer's deallocator in one step:

```rust
let name = rpi_plugin_sdk::stb_text!(schema.name);           // read only
let params = rpi_plugin_sdk::stb_take!(params, free);        // read + reclaim
```

To discard an owned string without copying it, drop the `callbacks::OwnedString`
that owns it. For a raw `StbString` received at an ABI boundary, `free_with` and
`OwnedString::from_raw` require the caller to establish unique ownership and
supply the producer's deallocator in an explicit `unsafe` call.

Together with `string_handler!`, `execute_handler!` and `event_handler!` these
cover the tool, command, event, renderer and runtime-action shapes, so that code
compiles under `#![deny(unsafe_code)]` — `crates/rpi-plugin-sdk/tests/safe_macros.rs`
exercises it under the lint. Three cases still need an explicit `unsafe` block:

- a hand-rolled trampoline;
- a `ProviderRequestFn` / `ProviderStreamRequestFn`, which reads the request and
  writes `out` directly (see `examples/plugin-stub/src/lib.rs`);
- a tool handle that heap-allocates per-call state (`Box::into_raw` / `from_raw`).

Raw string readers `StbString::to_string_lossy` and `json::from_stable` require
an explicit `unsafe` call: their public ABI pointer/length fields cannot prove
that a buffer is still valid. Keep the allocation live and unchanged during
the copy, and free owned strings exactly once through their producer afterward.
This tightens the Rust source API without changing the C ABI. Code using
`EventView` or the callback trampolines continues to use owned Rust strings in
its handler body.

`callbacks::OwnedString` owns a string together with its producer's deallocator.
It cannot be copied or cloned; moving it transfers ownership, and dropping it
reclaims the allocation even on early returns or unwinding. `from_string` safely
creates an SDK-owned string. Adopting raw ABI output through `from_raw` requires
one explicit unsafe ownership contract, after which reading and cleanup are safe.
`into_raw` transfers ownership back to an ABI receiver without deallocating it.
Raw `StbString::free_with`, `FreeStringFn`, and SDK deallocation callbacks now
require unsafe calls because their public pointer inputs cannot prove unique
ownership or allocator identity. Tool partial callbacks reclaim plugin-produced
buffers through the tool's registered plugin deallocator, never the host allocator.

The optional `process` feature provides `process::ProcessTree` for terminating
descendants and closing inherited pipes. Its Win32/libc calls and owned handles
stay in the SDK; packages can enable `forbid(unsafe_code)` while using the
platform-independent interface.

## Provider plugins

Enable the optional `provider` feature when implementing an `rpi_ai::Provider`:

```toml
[dependencies]
rpi-plugin-sdk = { path = "/path/to/pi-rust/crates/rpi-plugin-sdk", features = ["provider"] }
rpi-ai = { path = "/path/to/pi-rust/crates/rpi-ai", features = ["providers"] }
serde_json = "1"
```

Replace the paths with the same compatible core checkout. Released SDK versions
through 0.6.2 do not include this feature; use the migrated source until a version
containing it is published.

`provider::completions(model, options, anonymous)` returns
`Result<Arc<dyn Provider>, String>` and reuses the OpenAI-compatible protocol
without reading vendor credentials from the process environment. Propagate
client construction errors through a `ContextFactory`; transport failures never
fall back to an unconfigured HTTP client. Changing this helper's return type
from `Arc<dyn Provider>` to `Result<Arc<dyn Provider>, String>` is a Rust source
API break included in the maintainer-managed breaking release. Migrate callers
to a fallible `ContextFactory` and propagate the result with `?`.
`export_provider!` exports a single-provider plugin from a Rust factory. For
multiple providers, keep one `export_plugin!` entrypoint and use
`provider::register` and `provider::drive` for each provider instead.
The bridge forwards streaming events, honors host cancellation and owns a
per-request runtime, so no worker survives plugin unloading.
`provider::host_capabilities()` returns the request's `capabilities` object
(`null` on older hosts) on the request thread while the bridge is driving it, so
a factory can pass it to its provider. On any other thread, including tasks
spawned under `drive_with_context`, it is `null`; read it in the factory. A provider may set `ToolCall::recorded` only when
`recordedToolCalls` is at least `1`; on a host without it, the bridge turns a
final message carrying a recorded call into an error.

The `provider` feature enables `json` and the AI, Tokio and HTTP dependencies.
It is **off by default**; tool-only plugins retain the lightweight ABI SDK,
and `default-features = false` still provides the std-only ABI core.

This replaces the former `rpi-provider-runtime` crate. Remove that dependency,
enable the SDK's `provider` feature, replace `rpi_provider_runtime::` helper
paths with `rpi_plugin_sdk::provider::`, and invoke the export macro as
`rpi_plugin_sdk::export_provider!`.

## Registered TUI text components

Use `RuntimeActionId::UiComponent` (22). Each plugin owns its own component IDs.
Register once, then send content updates without repeating the layout:

```json
{"op":"register","id":"monitor","type":"text","slot":"editor.below","anchor":"top-center","order":10,"width":240,"maxHeight":1,"border":false,"visible":false}
{"op":"update","id":"monitor","text":"TPS 252 · TTFT 0.42s"}
{"op":"show","id":"monitor"}
{"op":"configure","id":"monitor","slot":"sidebar.right","width":40,"maxHeight":8}
{"op":"hide","id":"monitor"}
{"op":"remove","id":"monitor"}
```

Registration is idempotent and preserves existing content, visibility and layout.
`update` accepts `text`, `title` and `highlights`. Layout fields are rejected. `configure`
changes layout while preserving text and visibility. Hidden components retain state.
Updating an unregistered ID returns an error. Plugin unload removes its components.
Use `RuntimeActionId::SetStatus` with `key` and `value` for legacy footer statuses;
the old `panel` payload has been removed.

A highlight matches literal text. Set `color` to `warning`, `error`, or a six-digit
RGB value such as `#16A34A`. The host normalizes RGB to lowercase on the RPC
wire. Theme-only readers keep the original text and skip RGB styling. Text
updates without `highlights` clear earlier styles. The host rejects the entire
update on an invalid color or a control character in a highlight pattern.

```json
{"op":"update","id":"monitor","text":"Quota 80%","highlights":[{"text":"80%","color":"#16a34a"}]}
```

`editor.above` and `editor.below` render immediately above and below the prompt
editor in both regular and fullscreen modes. `footer.after` renders after the
built-in footer. These slots default to left alignment. Set `anchor` to
`top-left`, `top-center`, or `top-right` for horizontal alignment. Regular-mode
sidebars use the same alignment rules. Components in a slot sort by `order`
(default 0), then plugin identity and ID.

`register` and `configure` accept `anchor`, `offsetX`, `offsetY`, `width`,
`maxHeight`, `minScreenWidth`, `border`, and `footerVisibility`. Anchors use the
nine conventional positions from `top-left` to `bottom-right`, with
`left-center` and `right-center`.
Width is 4–240 columns, maxHeight is 1–80 rows. Content is limited to 64 lines,
2048 UTF-8 bytes per line and 256 bytes per title. Controls are stripped by the
renderer and Unicode display widths are respected. Each plugin may register 32
components. Invalid changes preserve the previous state.

`footerVisibility` is a request from a visible, populated `editor.above`,
`editor.below`, or `footer.after` component at widths that meet `minScreenWidth`.
`context` keeps the directory, branch and session row. `hidden` hides the built-in
footer. `full` withdraws the request. The user opts in with `--tui-footer auto`.
When several components request different modes, `hidden` takes precedence over
`context`. Hiding or removing a component withdraws its request.

`sidebar.left` and `sidebar.right` reserve space in fullscreen mode. In regular
mode they appear above the editor. `overlay` uses the visible transcript viewport.
Passive components leave input focus with the current editor. Headless hosts store
the components without rendering them. Older hosts may reject new slots or fields,
or action 22 itself. Plugins can fall back to `footer.after` without
`footerVisibility`. Use `UiDialog` for interactive questions.

## Why a hand-written C ABI

Both sides are Rust, but they are compiled separately and may use different
compiler versions and different versions of this crate. That rules out passing
any Rust type that is not `#[repr(C)]` or that has a `Drop` impl. The design
rules the SDK enforces:

1. **Every crossing type is `#[repr(C)]`**, and enums in unions carry an explicit
   `#[repr(u32)]` so the discriminant width is pinned.
2. **No `Drop` type crosses.** No `Vec`, `String`, `serde_json::Value`, `Option`
   of those, or `Result`. Owned strings cross as `StbString` (pointer + length)
   together with an explicit `free_string` function the producer exports, so each
   allocation is freed exactly once, by the side that received it.
3. **Structured data crosses as JSON** in a `StbString`. `serde_json` must be
   configured consistently on host and plugin (`preserve_order` +
   `arbitrary_precision`), or integers beyond `u64`/`i64` lose precision and
   object key order can change.
4. **Unions hold `Copy` payloads only**, so a variant read is `unsafe` and the
   caller discriminates on the tag.
5. **Unwinding never crosses the boundary.** Every call is `extern "C"`, and both
   sides contain panics with `catch_unwind`; a panic is converted into a status
   code rather than aborting the process.

These are not stylistic preferences — violating any of them is undefined
behaviour at the boundary.

### Query custom entries with runtime actions

`RuntimeActionId::GetSessionBranch` uses the same canonical query as RPC
`get_session_branch`, without the RPC `type`/`id` envelope. For example, pass
this JSON to the runtime-action SDK call:

```rust
let args = serde_json::json!({
    "customTypes": ["durable-state", "other-custom-type"],
    "afterSeq": 42,
    "limit": 20,
    "order": "newestFirst"
});
let action = rpi_plugin_sdk::RuntimeActionId::GetSessionBranch;
// Submit `action` and `args` through the runtime_action slot.
```

`customTypes` is required and non-empty; each identifier must be non-blank.
Identifiers match the exact stored string, preserving case and whitespace.
The other three fields are optional;
order defaults to `oldestFirst`. `afterSeq` is exclusive in the selected order:
`seq > afterSeq` for `oldestFirst`, `seq < afterSeq` for `newestFirst`.
Entries must be on the selected branch and match a requested custom
type; ordering and limit apply globally across those types. The result is
`{"entries":[...],"count":N,"filtered":true}`.

Empty `{}`, unknown keys, and retired `customType`, `custom_type`, `custom_types`,
or `after_seq` query keys fail explicitly, including mixed old/new requests.
This does **not** change `AppendEntry`'s singular `customType` write argument.

This query contract is a breaking change from the older unfiltered action.
Upgrade hosts and consumers together. Consumers requiring filtered semantics
must check for **`filtered == true`** and reject a successful response without
that marker: older hosts can ignore the arguments and return the whole branch.
Action ID 20 and the binary ABI/layout are unchanged, so a successful plugin
load or ABI/size check alone does not prove support for this query contract.
Do not silently fall back to `{}` or replay an unfiltered response.

## Compatibility

The host loader only resolves `rpi_plugin_register`, exported with
`export_plugin!`. The host passes a `PluginApi` containing registration slots,
`runtime_action` and `declare` (priority and platforms).

The SDK checks `abi_version` against `RPI_PLUGIN_ABI_VERSION_UNIFIED` and
requires `struct_size` to cover the `PluginApi` expected by the plugin before
calling its registration body. A mismatch returns a nonzero status and the
host reports a load failure. Extensions using retired entrypoints must be
updated to `export_plugin!` and rebuilt with the current SDK.

## Versioning

A plugin using only the ABI SDK has a version decoupled from the rest of the
family. The optional `provider` helpers also depend on a compatible `rpi-ai`.
ABI compatibility is checked through `abi_version` and
`struct_size`; each optional capability must also be checked before use.
Rebuild extensions when the SDK contract they require changes.

## Examples and docs

- [`examples/plugin-stub`](https://github.com/bigfish1913/pi-rust/tree/main/examples/plugin-stub) —
  a complete plugin registering an `echo` tool with the full four-function
  lifecycle (`execute` → `poll` → `cancel` → `destroy`), an event handler, and a
  resource-discovery handler.
- [Extension authoring guide](https://github.com/bigfish1913/pi-rust/blob/main/docs/extensions/authoring.md) —
  templates, safety rules, testing and release checklist.
- Host-side loader: [`rpi-extensions`](https://crates.io/crates/rpi-extensions).
- Ready-to-install extensions:
  [`pi-rust/rpi-extension`](https://github.com/pi-rust/rpi-extension).

## License

MIT. See [LICENSE](https://github.com/bigfish1913/pi-rust/blob/main/LICENSE)
and [NOTICE](https://github.com/bigfish1913/pi-rust/blob/main/NOTICE).

## Exclusive stdio servers

During registration, `declare {"ownsStdio":true}` requests exclusive ownership
of the process's stdin/stdout. Each plugin has its own runtime context; two
owners cause a startup error, including when their file stems are identical.
Failed registration releases its claim. The host leaves stdio untouched and
runs the normal session lifecycle without rendering a TUI.

Use `RuntimeActionId::StdioLifecycle` (21) with `{"op":"status"}` to check
support and with `{"op":"finish","exitCode":0}` to signal EOF or server
completion. Only the owner can finish, and early completion is retained. The
host dispatches `SessionShutdown` and returns the code. Stop and join plugin
workers in that handler; do not terminate the process from a plugin.

The optional `stdio` feature provides `stdio::StdinLines::poll_line`. It polls
pipe/file input without a background stdin task that can block shutdown.
Wait between `InputLine::Pending` results using the server's own cancellation
mechanism. The caller must exclusively own stdin. Windows console input is
unsupported by this pipe/file server helper.

## Dialog purpose

`UiDialog` (17) keeps its open/poll/cancel protocol. A presentation `kind` such
as `selector` does not imply permission. Omitted `ui.purpose` means `question`;
`purpose: "permission"` requires a nonempty `toolCallId`, a flat single-choice
`confirm`/`selector` and explicit decision metadata on every option:

```json
{
  "op": "open",
  "requestId": "approval-1",
  "toolCallId": "call-1",
  "ui": {
    "purpose": "permission",
    "kind": "confirm",
    "question": "Allow this tool?",
    "options": [
      {"title": "Allow once", "permission": "allow_once"},
      {"title": "Reject", "permission": "reject_once"}
    ]
  }
}
```

Decisions are `allow_once`, `allow_always`, `reject_once`, or `reject_always`.
Titles are nonempty, unique and have no surrounding whitespace. Permission
questions do not accept nested questions, multiple answers or freeform input.
`dialogs::validate` and `dialogs::permission_options` share these checks between
hosts and adapters. Answers retain the selected original title in `values`.
Transport adapters that cannot show ordinary questions cancel them explicitly;
they must not reinterpret them as permission choices.

## Wake-driven tools

`PluginApi::register_tool_with_wake` accepts the existing tool lifecycle and
producer deallocator plus `ToolSetWakerFn`. It is an optional appended slot;
fall back to `register_tool` when it is absent on an older host. Installing a
waker must notify immediately if progress is already available. After returning
`Pending`, notify whenever another poll could make progress. Notifications may
come from any thread and coalesce. The host serializes all lifecycle calls per
handle and passes `None` to unregister before destroy. A racing late wake is safe;
the opaque callback token must never be dereferenced. Partial callbacks still
run synchronously within `poll` and must not be retained.

Opt into registration-scoped resources with `provider::ProviderContext`, a
`provider::ContextFactory`, and `export_provider_with_context!`. The context
lazily starts one runtime worker; concurrent request threads drive their own
streams through its handle, and emit callbacks stay on those request threads.
`context.completions(model, options, anonymous)` returns a fallible provider
using a bounded cache of 16 HTTP clients keyed by origin and effective proxy.
Client construction keeps the existing proxy and idle-timeout rules and
propagates errors. API keys and request headers stay on each request.

For custom registration, `provider_callbacks!(factory)` defines `request` and
`stream` without exporting an entrypoint. `provider_callbacks!(select_factory = selector)`
lets a safe selector choose a `ContextFactory` using the opaque registration pointer.
The pointer is null on legacy registrations.

The optional `PluginApi::register_plugin_lifecycle` slot follows the tool wake
slot without changing earlier offsets or the ABI version. Rust `PluginApi`
struct literals must add `register_plugin_lifecycle: None` (or their registrar).
Register a pair of hooks for each owned resource context:
`begin_shutdown` must be idempotent and return without joining workers, and
`finish_shutdown` joins and releases all work on a blocking cleanup thread.
A zero finish status guarantees that no background plugin code can run again.
The host waits until active FFI calls and producer-side string frees finish;
if shutdown fails, it logs and retains the DLL and host context for the process
lifetime. It never uses a timeout to unload live code. Older hosts use the
context helper's request-scoped runtime/client fallback. Existing `Factory`,
`register`, `drive`, and `export_provider!` remain available.

Run the offline runtime/client construction comparison with:

```sh
cargo test -p rpi-plugin-sdk --features provider --release benchmark_context_resources -- --ignored --nocapture
```

The fixture drives actual context requests with a local faux provider and HTTP
client construction/cache lookup, without network requests. It reports runtime
and client builds plus request p50/p95 for scoped/shared resources, sequential
calls and four concurrent accounts; every response checks account isolation.
Timing includes request driving and is diagnostic, without pass/fail thresholds.

### Request headers

Use the optional `register_before_provider_headers` slot inside `export_plugin!`
to change headers for one provider call. `BeforeProviderHeaders` observers still
see the original options. Each writer sees the model and request headers merged
with earlier changes, plus `provider`, `model`, `agentId` and `sessionId`.
Identities can be null. Providers still apply their own authentication and
transport defaults afterwards. Treat the incoming headers as sensitive.

```rust
use rpi_plugin_sdk::{callbacks::free_string, string_handler};
string_handler! { fn tag_session(input, output, _data) {
    let Ok(event) = serde_json::from_str::<serde_json::Value>(input) else { return 1 };
    let Some(id) = event["sessionId"].as_str() else { return 0 };
    let patch = serde_json::json!({"headers": {"x-session-id": id, "x-old": null}});
    i32::from(!output.write(patch.to_string()))
} }
// In the registration body, if the slot is Some(register), call
// register(tag_session, free_string, std::ptr::null_mut()).
```

A string replaces a header case-insensitively. `null` removes it. Empty output,
a nonzero return, invalid header syntax or a patch over 64 KiB leaves the previous
headers intact. The Shared Host profile requires an exact writer count per DLL
in `nativeHooks.registrations[].beforeProviderHeaders` (default 0, maximum 16).
The `beforeHeaders` observer count grants no write access.
