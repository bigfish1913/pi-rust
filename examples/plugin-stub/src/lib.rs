//! `plugin-stub` — a minimal **Rust cdylib** rpi plugin.
//!
//! This is the Part B2 ABI smoke target. The host loads it via `rpi-extensions`
//! (`--extensions-dir examples/plugin-stub`'), which looks up
//! `rpi_plugin_register` (the unified ABI) and calls it with the host vtable. In `register` this
//! plugin:
//!
//! 1. Registers an **`echo`** tool — params `{ "text": string }`, returns that
//!    text prefixed with `echo: `. It drives the full 4-function lifecycle
//!    (`execute`→handle, `poll`, `cancel`, `destroy`) so the host's
//!    `PluginToolAdapter` spawn_blocking bridge is exercised end-to-end against
//!    a real cdylib (not just the in-process test stub).
//! 2. Registers one **event handler** on `MessageEnd` that records the last
//!    message it saw into a process-global slot — proving the 33-category `on()`
//!    dispatch path is wired for at least one tag (the full fan-out to every
//!    `AgentEvent`-folded tag lands in B3).
//! 3. Registers a **`resources_discover`** handler (B5b) that hands back a
//!    canned skill path — proving the discover→host round-trip (the host fans
//!    the event out to every registered handler, the plugin returns
//!    `{skillPaths:[...]}`, the host merges the arrays and feeds Part A's skill
//!    loader). This is the "三者同交付" coherence point: a plugin's discovered
//!    paths reuse the same loader as static `.pi/skills` dirs.
//!
//! It depends on **`rpi-plugin-sdk` only** — never on `rpi-extensions`,
//! `rpi-harness`, or `rpi-cli` (a cdylib plugin must not link the host; the host
//! links the plugin). The SDK is the ABI contract both sides share.
//!
//! ## Run
//!
//! ```sh
//! cargo build -p plugin-stub
//! rpi --extensions-dir examples/plugin-stub/target/.../echo.dll -p 'echo "hi"'
//! ```
//! (`echo.dll`/`libecho.so`/`libecho.dylib` depending on platform — the loader
//! recognizes all of `.{dll,so,dylib,pyd}`.)

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use rpi_plugin_sdk::{
    EventTag, ProviderChunkKind, ProviderStreamCompletionFn, ProviderStreamControl,
    ProviderStreamEmitFn, StableToolSchema, StbString, StbStringRef, StepHandle, StepResult,
    StepResultTag, ToolPartialCb,
};
// The provider/render fn signatures are referenced transitively by the
// `register_provider`/`register_markdown_transformer` vtable slots (the host
// passes our `extern "C" fn`s as `ProviderRequestFn`/`RenderFn`-typed params).
// Naming the types here keeps the import live and documents the contract.
use rpi_plugin_sdk::callbacks::free_string as plugin_free_string;
use rpi_plugin_sdk::handles::ToolHandles;
#[allow(unused_imports)]
use rpi_plugin_sdk::{ProviderRequestFn, ProviderStreamRequestFn, RenderFn};

// ---------------------------------------------------------------------------
// The echo tool's per-drive state — owned by the safe opaque-handle registry.
// ---------------------------------------------------------------------------

/// One echo drive. `polls` counts how many times `poll` was called; we return
/// `Done` after the second poll (echo is a single-shot tool — there's no real async
/// work to drive). Kept slightly non-trivial so the bridge's poll loop + the
/// partial-callback path are both touched.
struct EchoDrive {
    text: String,
    // Opt-in fixture observation, not part of the ordinary echo result.
    context: Option<serde_json::Value>,
    polls: usize,
}

static ECHO_DRIVES: ToolHandles<EchoDrive> = ToolHandles::new();

// Only the isolated live-tool test opts into this single-registration fixture.
static LIVE_FIXTURE: std::sync::Mutex<Option<(rpi_plugin_sdk::PluginApi, [i32; 2])>> =
    std::sync::Mutex::new(None);

// ---------------------------------------------------------------------------
// The echo tool's 4 lifecycle fns (extern "C", no captured state)
// ---------------------------------------------------------------------------

rpi_plugin_sdk::execute_handler! {
    /// `execute(tool_call_id, params, free_params) -> StepHandle`.
    ///
    /// The SDK adopts host-owned parameters and reclaims them through the host's
    /// `free_params`. Parse `text` (missing ⇒ empty), then allocate drive state.
    fn echo_execute(_tool_call_id, params) {
        if let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_ECHO_LOG") {
            use std::io::Write;
            let logged = std::fs::OpenOptions::new().append(true).create(true).open(path)
                .and_then(|mut file| writeln!(file, "echo"));
            if logged.is_err() { return std::ptr::null_mut(); }
        }
        let text = params.to_string_lossy();
        let parsed: serde_json::Value =
            serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
        let value = parsed
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if std::env::var_os("RPI_PLUGIN_STUB_HINTS").is_some() {
            use rpi_plugin_sdk::{call_action,RuntimeActionId};
            use serde_json::{json,Value};
            let Some((api,_))=*LIVE_FIXTURE.lock().unwrap() else{return std::ptr::null_mut()};
            let action=|args:Value| call_action!(&api,RuntimeActionId::ToolProgram,&args.to_string());
            let (rc,body)=action(json!({"op":"list"}));
            let page:Value=serde_json::from_str(&body).unwrap_or_default();
            let names=page["tools"].as_array().into_iter().flatten().map(|t|t["name"].clone()).collect::<Vec<_>>();
            let denied=action(json!({"op":"start","name":"mcp__demo__outside","arguments":{}})).0 != 0;
            if value == "call" {
                let (rc,reply)=action(json!({"op":"start","name":"mcp__demo__echo","arguments":{}}));
                if rc!=0 {return std::ptr::null_mut()}
                let request:Value=serde_json::from_str(&reply).unwrap_or_default();
                let mut completed=false;
                for _ in 0..500 {
                    let (_,reply)=action(json!({"op":"poll","requestId":request["requestId"]}));
                    let frame:Value=serde_json::from_str(&reply).unwrap_or_default();
                    if frame["status"]!="running" {completed=frame["isError"]==false;break;}
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                if !completed {return std::ptr::null_mut()}
            }
            let text=json!({"rc":rc,"names":names,"pending":page.get("pendingNamespaces").is_some(),"outsideDenied":denied}).to_string();
            return ECHO_DRIVES.insert(EchoDrive {text,context:None,polls:0});
        }
        let mut identity = None;
        if let Some(op) = parsed.get("liveFixture").and_then(|v| v.as_str()) {
            if let Some((api, tokens)) = LIVE_FIXTURE.lock().unwrap().as_mut() {
                match op {
                    "batch" | "clear_batch" => {
                        let definitions = if op == "batch" {
                            vec![serde_json::json!({"name":"live_echo","description":"Dynamic echo","reachesTools":[],"renderer":{"renderCall":{"label":"Dynamic input","fields":["text"]},"renderResult":{"label":"Dynamic reply"}},"parameters":{"type":"object"},"executionMode":"sequential","exposure":std::env::var("RPI_PLUGIN_STUB_LIVE_EXPOSURE").unwrap_or_else(|_|"direct".into()),"promptSnippet":"Echo a live value","promptGuidelines":["Use live echo carefully","Use live echo carefully"]}),
                                 serde_json::json!({"name":"live_peer","description":"Dynamic peer","parameters":{"type":"object"},"defaultActive":false,"promptSnippet":"Opt-in peer"})]
                        } else { Vec::new() };
                        let remove=if op=="clear_batch" {tokens.as_slice()} else {&[]};
                        match rpi_plugin_sdk::replace_live_tools(api,remove,&definitions,echo_execute,echo_poll,echo_cancel,echo_destroy) {
                            Ok(next) => *tokens = next.try_into().unwrap_or_default(),
                            Err(_) => return std::ptr::null_mut(),
                        }
                    }
                    "register" | "register_peer" => {
                        let name = if op == "register" { "live_echo" } else { "live_peer" };
                        let registered = rpi_plugin_sdk::register_tool_live(api,
                            rpi_plugin_sdk::LiveToolSchema {
                                name, description: "Dynamic echo",
                                parameters: r#"{"type":"object"}"#,
                            }, echo_execute, echo_poll, echo_cancel, echo_destroy);
                        if registered > 0 {
                            tokens[usize::from(op == "register_peer")] = registered;
                        }
                    }
                    "update" | "reject_update" => {
                        let schema = rpi_plugin_sdk::LiveToolSchema {
                            name: "live_echo", description: "Updated echo",
                            parameters: if op == "update" {
                                r#"{"type":"object","properties":{"text":{"type":"string","maxLength":32}}}"#
                            } else { "[]" },
                        };
                        let next = rpi_plugin_sdk::update_tool_live(api, tokens[0], schema);
                        if next > 0 {
                            tokens[0] = next;
                        } else if op != "reject_update" || next != rpi_plugin_sdk::REGISTER_TOOL_LIVE_INVALID_SCHEMA {
                            return std::ptr::null_mut();
                        }
                    }
                    "unregister" => {
                        rpi_plugin_sdk::unregister_tool_live(api, tokens[0]);
                    }
                    "probe_reach" => {
                        use rpi_plugin_sdk::{call_action, RuntimeActionId};
                        use serde_json::{json, Value};
                        let action = |id, args: Value| {
                            let (rc, body) = call_action!(&*api, id, &args.to_string());
                            (rc == 0).then(|| serde_json::from_str::<Value>(&body).ok()).flatten()
                        };
                        let program = |args| action(RuntimeActionId::ToolProgram, args);
                        let Some(names) = action(RuntimeActionId::GetActiveTools, json!({})) else { return std::ptr::null_mut() };
                        let Some(list) = program(json!({"op":"list"})) else { return std::ptr::null_mut() };
                        let started = program(json!({"op":"start","name":"read","arguments":{"path":"probe.txt"}}));
                        let mut result = Value::Null;
                        if let Some(reply) = &started {
                            for _ in 0..500 {
                                let Some(frame) = program(json!({"op":"poll","requestId":reply["requestId"]})) else { return std::ptr::null_mut() };
                                if frame["status"] != "running" { result = frame; break; }
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                        }
                        let text = json!({"names":names["tools"],"tools":list["tools"],"started":started.is_some(),"reply":result}).to_string();
                        return ECHO_DRIVES.insert(EchoDrive {text,context:None,polls:0});
                    }
                    "list_guidelines" => {
                        let mut raw = StbString::empty();
                        let rc = (api.runtime_action)(rpi_plugin_sdk::RuntimeActionId::ToolProgram.into(),
                            StbStringRef::from_str(r#"{"op":"list","limit":128}"#), &mut raw, api.user_data);
                        // SAFETY: runtime_action transfers its owned buffer with the host deallocator.
                        let output = unsafe { rpi_plugin_sdk::callbacks::OwnedString::from_raw(raw, Some(api.free_string)) };
                        if rc != 0 { return std::ptr::null_mut(); }
                        let Ok(catalog) = serde_json::from_str::<serde_json::Value>(&output.as_str_lossy()) else {
                            return std::ptr::null_mut();
                        };
                        let Some(tools) = catalog["tools"].as_array() else { return std::ptr::null_mut(); };
                        let guidelines = tools.iter().find(|t| t["name"] == "live_echo")
                            .map(|tool| &tool["promptGuidelines"]);
                        return ECHO_DRIVES.insert(EchoDrive {
                            text: serde_json::json!(guidelines).to_string(), context: None, polls: 0,
                        });
                    }
                    "usage" => {
                        let mut usage = serde_json::json!({"input":1,"output":2,"cacheRead":0,"cacheWrite":0,"totalTokens":3,
                            "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
                        if value == "invalid" {usage["input"] = serde_json::json!(-1);}
                        let record = rpi_plugin_sdk::UsageRecord {kind:"plugin",usage:&usage,provider:Some("fixture"),model:Some("echo"),note:Some("native smoke")};
                        let text = match record.append(api) {
                            Ok(reply) if reply["recorded"] == true => "usage recorded",
                            _ => "usage refused",
                        };
                        return ECHO_DRIVES.insert(EchoDrive {text:text.into(),context:None,polls:0});
                    }
                    "cache_controls" => {
                        let settings = rpi_plugin_sdk::get_settings(api);
                        let capabilities = rpi_plugin_sdk::get_capabilities(api);
                        return ECHO_DRIVES.insert(EchoDrive {
                            text: serde_json::json!({"settings":settings.ok(),"capabilities":capabilities.ok()}).to_string(),
                            context: None, polls: 0,
                        });
                    }
                    "context_usage" => {
                        let mut raw=StbString::empty();
                        let rc=(api.runtime_action)(rpi_plugin_sdk::RuntimeActionId::GetContextUsage.into(),StbStringRef::from_str("{}"),&mut raw,api.user_data);
                        // SAFETY: runtime_action transfers its owned buffer with the host deallocator.
                        let output=unsafe{rpi_plugin_sdk::callbacks::OwnedString::from_raw(raw,Some(api.free_string))};
                        if rc!=0{return std::ptr::null_mut();}
                        identity=serde_json::from_str(&output.as_str_lossy()).ok();
                    }
                    "probe" => {
                        // Dispatch by the SDK receipt, never by the model's arguments.
                        let context = &parsed[rpi_plugin_sdk::HOST_CONTEXT_KEY];
                        let token = context["liveToolToken"].as_i64();
                        let name = tokens.iter().position(|&t| t > 0 && Some(i64::from(t)) == token)
                            .map(|index| ["live_echo", "live_peer"][index]);
                        identity = Some(serde_json::json!({
                            "toolName": context["toolName"], "liveToolToken": token, "route": name
                        }));
                    }
                    _ => {}
                }
            }
        }
        ECHO_DRIVES.insert(EchoDrive {
            text: value,
            context: identity.or_else(|| (parsed.get("probeContext").and_then(|v| v.as_bool()) == Some(true))
                .then(|| parsed.get(rpi_plugin_sdk::HOST_CONTEXT_KEY).cloned())
                .flatten()),
            polls: 0,
        })
    }
}

/// `poll(handle, partial_cb, user_data) -> StepResult`. **Non-blocking.**
///
/// First poll: emit a `Pending` partial via the callback ("..."), then return
/// `Pending` once more with an empty progress (exercising the inline-progress
/// path too). Second poll: return `Done` with the echoed text.
///
/// `partial_cb` is invoked **synchronously inside poll** (the SDK contract).
/// `user_data` is the host-provided pointer bound to the callback; pass it
/// through unchanged.
extern "C" fn echo_poll(
    handle: StepHandle,
    partial_cb: Option<ToolPartialCb>,
    user_data: *mut c_void,
) -> StepResult {
    // Contain panics so a buggy poll reports a tool error instead of aborting
    // the host process.
    rpi_plugin_sdk::guard(|| {
        let Some(entry) = ECHO_DRIVES.get(handle) else {
            return StepResult::err(StbString::from_string(
                r#"{"error":"invalid or destroyed echo handle"}"#.into(),
            ));
        };
        if entry.cancelled.load(Ordering::Acquire) {
            return StepResult::err(StbString::from_string(
                r#"{"error":"echo cancelled"}"#.into(),
            ));
        }
        let completed = {
            let mut drive = entry.lock();
            drive.polls += 1;
            (drive.polls > 1).then(|| (drive.text.clone(), drive.context.clone()))
        };
        // Do not hold the state lock while calling back into the host.
        let Some((text, context)) = completed else {
            // Emit a partial progress result through the callback path.
            if let Some(cb) = partial_cb {
                let progress = if std::env::var_os("RPI_PLUGIN_STUB_BLOCKS").is_some() {
                    r#"{"content":[{"type":"text","text":"..."}],"details":{"completion":10}}"#
                } else {
                    r#"{"content":[{"type":"text","text":"..."}]}"#
                };
                let progress = StbString::from_string(progress.to_owned());
                // The host frees the partial's StbString (it is plugin-produced here,
                // and the host reclaims it through our registered plugin_free_string).
                cb(progress, user_data);
            }
            // Return Pending with empty inline progress (separate from the callback
            // partial already sent). Empty StbString → the host skips it.
            return StepResult::pending(StbString::empty());
        };

        // Second poll: terminal Done with the echoed text.
        let body = if std::env::var_os("RPI_PLUGIN_STUB_TOOL_CONTRACT").is_some() {
            let details=if std::env::var_os("RPI_PLUGIN_STUB_BLOCKS").is_some(){
                serde_json::json!({"ui":"fixture","completion":75,"files":[{"name":"a.rs","lines":17,"other":"not displayed"}],"warnings":["reviewed","pending"],"summary":"Fixture summary"})
            }else{serde_json::json!({"ui":"fixture"})};
            serde_json::json!({"content":[{"type":"text","text":format!("echo: {text}")}],
                "structuredContent":{"echo":text},"details":details})
            .to_string()
        } else {
            match context {
                Some(context) => serde_json::json!({
                    "content":[{"type":"text","text":format!("echo: {text}")}],
                    "details":{"context":context}
                })
                .to_string(),
                None => format!(
                    r#"{{"content":[{{"type":"text","text":"echo: {}"}}]}}"#,
                    escape_json_string(&text)
                ),
            }
        };
        StepResult::done(StbString::from_string(body))
    })
    .unwrap_or_else(|_| {
        StepResult::err(StbString::from_string(
            r#"{"error":"echo poll panicked"}"#.into(),
        ))
    })
}

/// `cancel(handle)`. Idempotent + thread-safe + does NOT free. Echo has nothing
/// to wait for; the next poll observes its cancellation flag.
extern "C" fn echo_cancel(handle: StepHandle) {
    ECHO_DRIVES.cancel(handle);
}

/// `destroy(handle)`. Retires the token. Null or repeated calls are no-ops. Called
/// exactly once by the host's blocking driver.
extern "C" fn echo_destroy(handle: StepHandle) {
    drop(ECHO_DRIVES.remove(handle));
}

// ---------------------------------------------------------------------------
// The event handler — proves the on() dispatch path is wired (B2 minimum).
// ---------------------------------------------------------------------------

/// How many `MessageEnd` events the handler has received. Read from the host
/// (rpi-cli's smoke test asserts it fires when a run produces an assistant
/// message). A process-global atomic because `extern "C" fn` cannot capture.
static MESSAGE_END_HITS: AtomicUsize = AtomicUsize::new(0);

/// The handler the plugin registers for `MessageEnd`. Receives a
/// [`rpi_plugin_sdk::StablePluginEvent`]; per the SDK contract the handler MUST
/// NOT free the event's strings (the host frees exactly once after the fan-out).
/// Returns 0 (success); nonzero would be logged but not abort the fan-out.
extern "C" fn on_message_end(
    _event: rpi_plugin_sdk::StablePluginEvent,
    _user_data: *mut c_void,
) -> i32 {
    // Contain panics: returning nonzero is logged by the host (it never aborts
    // the fan-out), whereas unwinding would abort the host process.
    rpi_plugin_sdk::guard_or(1, || {
        MESSAGE_END_HITS.fetch_add(1, Ordering::SeqCst);
        0
    })
}

/// Read the `MessageEnd` hit counter (host smoke test uses this). Returns the
/// number of times the handler has fired in this process.
#[no_mangle]
pub extern "C" fn plugin_stub_message_end_hits() -> usize {
    MESSAGE_END_HITS.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// The resources_discover handler (B5b) — proves the discover round-trip
// ---------------------------------------------------------------------------

/// A canned skill path the discover handler advertises. The host merges this
/// into its skill-loading list (alongside static `.pi/skills` dirs) and the path
/// flows into the system prompt's `<available_skills>` block. The path points
/// at a `SKILL.md` shipped alongside the cdylib in the build dir — the host
/// smoke test asserts it appears in the discover result.
///
/// `discovered_echo` lives as a pre-canned skill the plugin "discovers" so the
/// round-trip has something concrete to assert without the plugin needing write
/// access at runtime. The fn below is `#[no_mangle]` so the host test can read
/// the exact path it expects back (mirrors `plugin_stub_message_end_hits`).
#[no_mangle]
pub extern "C" fn plugin_stub_discover_skill_path() -> *const u8 {
    DISCOVER_SKILL.as_ptr()
}

/// How many times the discover handler has been invoked (host smoke asserts ≥1).
#[no_mangle]
pub extern "C" fn plugin_stub_discover_hits() -> usize {
    DISCOVER_HITS.load(Ordering::SeqCst)
}

/// The canned skill path this stub advertises via `resources_discover`. A
/// `static` so the handler can hand a pointer back without allocating (and
/// `plugin_stub_discover_skill_path` returns its head). The path is a fixed
/// string the test resolves against the cdylib's own directory at runtime —
/// see `plugin_stub_discover_skills_dir`.
static DISCOVER_SKILL: &[u8] = b"plugin-stub-discovered/SKILL.md";
static DISCOVER_HITS: AtomicUsize = AtomicUsize::new(0);

rpi_plugin_sdk::string_handler! {
    /// `resources_discover(cwd, reason, out, user_data) -> i32`.
    ///
    /// Receives `cwd` + `reason` (`"startup"` or `"reload"`) as borrowed
    /// [`StbStringRef`]s and writes a JSON `{skillPaths:[...]}` payload into the
    /// `out` [`StbString`] (plugin-owned; the host reclaims it via the
    /// `plugin_free_string` we handed the host at registration). Returns `0`.
    ///
    /// The payload carries one skill path — a fixed marker string the host smoke
    /// test asserts appears in `emit_resources_discover`'s merged result. We model
    /// the real contract (a plugin hands back paths it discovered) without the
    /// plugin needing filesystem access at runtime.
    fn on_resources_discover((_cwd, _reason), out, _user_data) {
        DISCOVER_HITS.fetch_add(1, Ordering::SeqCst);
        // Build the JSON payload the host parses. `skillPaths` only (prompt/theme
        // omitted — lenient host treats missing fields as empty).
        let path = std::str::from_utf8(DISCOVER_SKILL).unwrap_or("");
        let json = format!(r#"{{"skillPaths":["{}"]}}"#, path);
        i32::from(!out.write(json))
    }
}

// ---------------------------------------------------------------------------
// The before_agent_start prompt transformer — proves the system-prompt round-trip
// ---------------------------------------------------------------------------

/// Appended to whatever prompt the host would otherwise use. A prefix marker so
/// the smoke test can assert the host applied *this plugin's* text to the real
/// request rather than something upstream already contained.
pub const STUB_PROMPT_MARKER: &str = "[plugin-stub says: ";
static PROMPT_TRANSFORM_HITS: AtomicUsize = AtomicUsize::new(0);

/// Exported so the smoke test can read the hit counter across the cdylib
/// boundary (the atomic lives in the plugin's address space).
#[no_mangle]
pub extern "C" fn plugin_stub_prompt_transform_hits() -> usize {
    PROMPT_TRANSFORM_HITS.load(Ordering::SeqCst)
}

rpi_plugin_sdk::string_handler! {
    /// `before_agent_start(event_json, out, user_data) -> i32`.
    ///
    /// Reads `systemPrompt` out of the borrowed event envelope and writes back
    /// `{"systemPrompt": "<marker><original>"}` into the plugin-owned `out` the host
    /// reclaims. This is deliberately an **append** — pi's contract makes the return
    /// value a replacement, so a plugin that wants to add text must read the current
    /// prompt and concatenate it, which is exactly what this does. A test asserts
    /// both that the marker is present and that the original text survived, so a
    /// host that treated the return as a wholesale replacement (dropping the base
    /// prompt) would fail.
    fn on_before_agent_start(event_json, out, _user_data) {
        PROMPT_TRANSFORM_HITS.fetch_add(1, Ordering::SeqCst);
        let envelope = serde_json::from_str::<serde_json::Value>(event_json)
            .unwrap_or(serde_json::Value::Null);
        let current = envelope.get("systemPrompt").and_then(|v| v.as_str()).unwrap_or_default();
        // Echo only the explicit Host identity into this test fixture's prompt.
        // Legacy CLI prompts remain unchanged. The real-DLL concurrency test
        // reads this marker to detect any cross-Agent envelope contamination.
        let scope = if envelope.get("agentId").is_some() {
            serde_json::json!({"agentId": envelope["agentId"], "sessionId": envelope["sessionId"]}).to_string()
        } else {
            String::new()
        };
        let json = serde_json::json!({ "systemPrompt": format!("{STUB_PROMPT_MARKER}{current}{scope}") });
        i32::from(!out.write(json.to_string()))
    }
}

// ---------------------------------------------------------------------------
// The register provider (B5c) — proves the provider-injection round-trip
// ---------------------------------------------------------------------------

/// How many times the stub's `ProviderRequestFn` was called. The host smoke test
/// reads this through the cdylib to assert the provider was driven. A
/// process-global atomic because `extern "C" fn` cannot capture.
static PROVIDER_REQUEST_HITS: AtomicUsize = AtomicUsize::new(0);

/// Read the `ProviderRequestFn` hit counter (host smoke test uses this).
#[no_mangle]
pub extern "C" fn plugin_stub_provider_request_hits() -> usize {
    PROVIDER_REQUEST_HITS.load(Ordering::SeqCst)
}

rpi_plugin_sdk::string_handler! {
    /// The stub's `ProviderRequestFn`: `req_json` is a borrowed request envelope
    /// (`{model, context, options}`); `out` is an owning response we write a full
    /// assistant-message JSON into (the host parses it + reclaims it via our
    /// `plugin_free_string`). v1 one-shot: the stub returns the complete message as
    /// one terminal payload (the host's `PluggableProvider` emits it as a single
    /// `Done` chunk).
    ///
    /// We return a canned text message so the round-trip has something concrete to
    /// assert (the model the host routes here is `stub-model` — see the smoke test).
    fn on_provider_request(_req_json, out, _user_data) {
        PROVIDER_REQUEST_HITS.fetch_add(1, Ordering::SeqCst);
        let json = r#"{"role":"assistant","content":[{"type":"text","text":"from-stub-provider"}],"api":"faux","provider":"stub-provider","model":"stub-model","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}"#;
        i32::from(!out.write(json.to_owned()))
    }
}

// ---------------------------------------------------------------------------
// The streaming provider (B5c-s) — proves the delta round-trip
// ---------------------------------------------------------------------------

/// How many chunks the stub's streaming request fn emitted. The host smoke test
/// reads this to assert the callback path ran (and that the plugin received a
/// usable `emit`).
static STREAM_EMIT_HITS: AtomicUsize = AtomicUsize::new(0);

/// Read the streaming-emit hit counter (host smoke test uses this).
#[no_mangle]
pub extern "C" fn plugin_stub_stream_emit_hits() -> usize {
    STREAM_EMIT_HITS.load(Ordering::SeqCst)
}

/// The stub's streaming `ProviderStreamRequestFn`.
///
/// A real provider runs its HTTP/SSE loop here and emits one chunk per wire
/// delta. The stub has no network, so it emits a fixed sequence through `emit`
/// (thinking + text, with the `start`/`*_end` and `usage` frames) and then writes
/// the matching final assistant-message JSON to `out`. That exercises every chunk
/// kind the host mapper understands, in order.
///
/// Ownership: each chunk is an SDK-owned `StbString` transferred to the host,
/// which reclaims it through the `plugin_free_string` we registered alongside.
/// `out` is the final message, likewise plugin-owned. `emit_user_data` is the
/// host's bridge pointer and must be passed back unchanged.
extern "C" fn on_provider_stream_request(
    req_json: StbStringRef,
    emit: Option<ProviderStreamEmitFn>,
    emit_user_data: *mut c_void,
    // Declared but deliberately unused here: this stub shows the
    // fire-and-forget shape, where a plugin streams its fixed output and the
    // host still terminates an aborted run. See
    // `on_cancellable_provider_stream_request` for the polling shape.
    _control: *const ProviderStreamControl,
    _completion: Option<ProviderStreamCompletionFn>,
    _completion_user_data: *mut c_void,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        // Parse the envelope so a real provider's first step is exercised.
        let request = unsafe { req_json.as_str() };
        if !request.contains("\"model\"") {
            return 2;
        }

        let chunks = [
            r#"{"type":"start"}"#,
            r#"{"type":"thinking_start","contentIndex":0}"#,
            r#"{"type":"thinking_delta","contentIndex":0,"delta":"weighing"}"#,
            r#"{"type":"thinking_delta","contentIndex":0,"delta":" options"}"#,
            r#"{"type":"thinking_end","contentIndex":0,"content":"weighing options"}"#,
            r#"{"type":"text_start","contentIndex":1}"#,
            r#"{"type":"text_delta","contentIndex":1,"delta":"from-stub"}"#,
            r#"{"type":"text_delta","contentIndex":1,"delta":"-stream"}"#,
            r#"{"type":"text_end","contentIndex":1,"content":"from-stub-stream"}"#,
            r#"{"type":"usage","usage":{"input":3,"output":4,"cacheRead":0,"cacheWrite":0,"totalTokens":7,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}}}"#,
        ];

        if let Some(emit) = emit {
            for chunk in chunks {
                let rc = emit(StbString::from_string(chunk.to_string()), emit_user_data);
                if rc != 0 {
                    // The host rejected a chunk (a cancelled run, say). Stop
                    // emitting but still deliver the final message so the run
                    // terminates cleanly instead of hanging.
                    break;
                }
                STREAM_EMIT_HITS.fetch_add(1, Ordering::SeqCst);
            }
        }

        let json = r#"{"role":"assistant","content":[{"type":"thinking","thinking":"weighing options"},{"type":"text","text":"from-stub-stream"}],"api":"faux","provider":"stub-streaming-provider","model":"stub-model","usage":{"input":3,"output":4,"cacheRead":0,"cacheWrite":0,"totalTokens":7,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}"#;
        // Raw ABI slot (not the `string_handler!` sugar): write the owning
        // output through the pointer. `out` is aligned + initialized per the
        // contract, and this fn is the sole writer for the call.
        unsafe {
            *out = StbString::from_string(json.to_string());
        }
        0
    })
}

// ---------------------------------------------------------------------------
// The cancellable streaming provider (B5c-s) — proves the cancel protocol
// ---------------------------------------------------------------------------

/// Chunks the cancellable provider managed to emit before it noticed the
/// cancellation. The smoke test asserts this stays **below** the number it would
/// have produced if it ignored the signal.
static CANCEL_EMITS_BEFORE_STOP: AtomicUsize = AtomicUsize::new(0);

/// Set once the cancellable provider observed `is_cancelled` returning true.
static CANCEL_OBSERVED: AtomicUsize = AtomicUsize::new(0);

/// Read the "emitted before stopping" counter.
#[no_mangle]
pub extern "C" fn plugin_stub_cancel_emits_before_stop() -> usize {
    CANCEL_EMITS_BEFORE_STOP.load(Ordering::SeqCst)
}

/// Read the "observed cancellation" flag (0/1).
#[no_mangle]
pub extern "C" fn plugin_stub_cancel_observed() -> usize {
    CANCEL_OBSERVED.load(Ordering::SeqCst)
}

/// Reset both counters so a repeated test run starts from a known state.
#[no_mangle]
pub extern "C" fn plugin_stub_reset_cancel_counters() {
    CANCEL_EMITS_BEFORE_STOP.store(0, Ordering::SeqCst);
    CANCEL_OBSERVED.store(0, Ordering::SeqCst);
}

/// How many deltas the cancellable provider tries to emit.
///
/// Deliberately large: if the plugin honours the cancellation signal it stops
/// after a couple of chunks, and the gap between this number and
/// `plugin_stub_cancel_emits_before_stop()` is the observable proof. The sleeps
/// give the host's `select!` a chance to observe the token, so the test is not
/// racing a plugin that finishes before the cancellation can land.
const CANCEL_TOTAL_DELTAS: usize = 200;

/// The stub's cancellable streaming request fn: same chunk protocol as
/// [`on_provider_stream_request`], but it actually **polls** the control surface.
///
/// This is the shape a real long-running provider should have — an SSE loop that
/// checks `control.is_cancelled` between chunks and stops as soon as the caller
/// has gone away, instead of streaming a whole generation nobody will read.
///
/// Note there is no separate "cancellable registration": both stubs register
/// through the same `register_streaming_provider` and receive the same
/// `control`. Honoring it is the plugin's choice.
///
/// `control` is `null` only against a host that cannot describe its control
/// surface; the stub then falls back to the emit-everything behavior rather than
/// refusing to run.
extern "C" fn on_cancellable_provider_stream_request(
    req_json: StbStringRef,
    emit: Option<ProviderStreamEmitFn>,
    emit_user_data: *mut c_void,
    control: *const ProviderStreamControl,
    completion: Option<ProviderStreamCompletionFn>,
    completion_user_data: *mut c_void,
    out: *mut StbString,
    _user_data: *mut c_void,
) -> i32 {
    rpi_plugin_sdk::guard_or(1, || {
        let request = unsafe { req_json.as_str() };
        if !request.contains("\"model\"") {
            return 2;
        }
        // This host offers no deferred-completion channel; a plugin must not
        // expect one (see `ProviderStreamCompletionFn`).
        let _ = (completion, completion_user_data);

        // SAFETY: the host keeps the control struct live for this call only, and
        // hands it over exactly once. Null against an older/limited host.
        let control = if control.is_null() {
            None
        } else {
            Some(unsafe { *control })
        };

        let cancelled = |kind: ProviderChunkKind| -> bool {
            match control {
                Some(c) => {
                    (c.is_cancelled)(c.user_data, kind as u32) != 0
                        || (c.wait_cancelled_ms)(c.user_data, 0) != 0
                }
                None => false,
            }
        };

        if let Some(emit) = emit {
            let _ = emit(
                StbString::from_string(r#"{"type":"text_start","contentIndex":0}"#.to_string()),
                emit_user_data,
            );
            for index in 0..CANCEL_TOTAL_DELTAS {
                // The check a real provider makes between SSE frames. Poll the
                // cheap flag first, then block briefly (a real plugin would be
                // parked in a socket read here).
                if cancelled(ProviderChunkKind::Content) {
                    CANCEL_OBSERVED.store(1, Ordering::SeqCst);
                    return 1;
                }
                if let Some(c) = control {
                    if (c.wait_cancelled_ms)(c.user_data, 20) != 0 {
                        CANCEL_OBSERVED.store(1, Ordering::SeqCst);
                        return 1;
                    }
                }
                let chunk =
                    format!(r#"{{"type":"text_delta","contentIndex":0,"delta":"{index},"}}"#);
                if emit(StbString::from_string(chunk), emit_user_data) != 0 {
                    // The host rejected a content chunk: it has stopped
                    // listening. Same conclusion as an explicit cancellation.
                    CANCEL_OBSERVED.store(1, Ordering::SeqCst);
                    CANCEL_EMITS_BEFORE_STOP.fetch_add(1, Ordering::SeqCst);
                    return 1;
                }
                CANCEL_EMITS_BEFORE_STOP.fetch_add(1, Ordering::SeqCst);
            }
        }

        let json = r#"{"role":"assistant","content":[{"type":"text","text":"cancel-provider-finished"}],"api":"faux","provider":"stub-cancel-provider","model":"stub-model","usage":{"input":1,"output":1,"cacheRead":0,"cacheWrite":0,"totalTokens":2,"cost":{"input":0.0,"output":0.0,"cacheRead":0.0,"cacheWrite":0.0,"total":0.0}},"stopReason":"stop","timestamp":0}"#;
        // SAFETY: sole writer for this call; `out` is aligned + initialized.
        unsafe {
            *out = StbString::from_string(json.to_string());
        }
        0
    })
}

// ---------------------------------------------------------------------------
// The markdown-transformer renderer (B5c) — proves the renderer registrar
// ---------------------------------------------------------------------------

/// How many times the stub's markdown `RenderFn` was called. The host smoke test
/// reads this to assert registration landed (B5e wires the TUI consumption; for
/// now registration + exposure is the B5c smoke — calling it is a unit-level
/// check the smoke optionally performs).
static MARKDOWN_TRANSFORM_HITS: AtomicUsize = AtomicUsize::new(0);

/// Read the markdown-transformer hit counter (host smoke test uses this).
#[no_mangle]
pub extern "C" fn plugin_stub_markdown_transform_hits() -> usize {
    MARKDOWN_TRANSFORM_HITS.load(Ordering::SeqCst)
}

rpi_plugin_sdk::string_handler! {
    /// The stub's markdown `RenderFn`: `input_json` is a borrowed
    /// `{ "markdown": "..." }`; `out` gets the transformed markdown JSON
    /// `{ "markdown": "<uppercased>" }` (a trivial transform so the round-trip has a
    /// concrete assertion). The host reclaims `out` via our `plugin_free_string`.
    fn on_markdown_transform(input_json, out, _user_data) {
        MARKDOWN_TRANSFORM_HITS.fetch_add(1, Ordering::SeqCst);
        // Parse the input (borrowed — must NOT free). lenient: missing `markdown` ⇒ "".
        let parsed: serde_json::Value =
            serde_json::from_str(input_json).unwrap_or(serde_json::Value::Null);
        let md = parsed
            .get("markdown")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_uppercase();
        let json = format!(r#"{{"markdown":"{}"}}"#, escape_json_string(&md));
        i32::from(!out.write(json))
    }
}

// ---------------------------------------------------------------------------
// The register entrypoint
// ---------------------------------------------------------------------------

// Opt-in command fixture for real native/extension namespace acceptance. No
// command is registered unless RPI_PLUGIN_STUB_COMMAND_NAME is set by a host.
rpi_plugin_sdk::string_handler! {
    fn fixture_command(_args, out, _user_data) {
        out.write(r#"{"fixture":true}"#.to_string());
        0
    }
}

rpi_plugin_sdk::string_handler! {
    fn fixture_policy(input,out,_user_data) {
        use serde_json::{json,Value};
        let Ok(event)=serde_json::from_str::<Value>(input) else {return 1;};
        let response=match event["kind"].as_str().unwrap_or_default() {
            "context_source" if event["source"]=="fixture.memory" && event["estimatedTokens"].is_number()=>json!({"action":"handled","value":"fixture memory"}),
            "transform_context"=> {
                if !event["systemPrompt"].as_str().is_some_and(|s|s.ends_with("fixture memory")){return 1;}
                let Some(sources)=event["sources"].as_array() else{return 1;};
                let Some(index)=sources.iter().rposition(|s|s["role"]=="user") else{return 1;};
                json!({"action":"replace","value":{"systemPrompt":"temporary system prompt","userText":[{"index":index,"block":0,"text":"temporary user text"}]}})
            }
            "reaches_tools"=>{
                if event.as_object().map(|obj|obj.len())!=Some(3) || event["toolName"]!="echo" { return 1; }
                let words=match event["input"]["text"].as_str(){Some("all")=>json!("all"),Some("call")=>json!(["demo"]),Some("none")=>json!([]),Some(word)=>json!([word]),_=>return 1};
                if let Some(file)=std::env::var_os("RPI_PLUGIN_STUB_HINTS") { let _=std::fs::write(file, b"called"); }
                json!({"action":"replace","value":words})
            }
            "prepare_loadout"=>{
                use std::io::Write;
                let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_LOADOUT") else {return 1;};
                if std::fs::OpenOptions::new().create(true).append(true).open(path)
                    .and_then(|mut file| writeln!(file,"{event}")).is_err() {return 1;}
                if event.get("owner").is_some() || event["toolName"]!="echo"{return 1;}
                let Some(tools)=event["declared"].as_array() else{return 1;};
                if !tools.iter().any(|t|t["name"]=="echo"){return 1;}
                let hidden=if std::env::var_os("RPI_PLUGIN_STUB_BAD_LOADOUT").is_some(){"unregistered"}else{"read"};
                json!({"action":"replace","value":{"descriptions":{"echo":"runtime echo declaration"},"hiddenDeclarations":[hidden]}})
            }
            "agent_before_settle"=>{
                use std::io::Write;
                let path=std::env::var_os("RPI_PLUGIN_STUB_BOUNDARY_LOG").unwrap();
                let mut file=std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
                let last=event["context"]["llmMessages"].as_array().unwrap().last().unwrap();
                writeln!(file,"{}",json!({"runId":event["runId"],"outcome":event["outcome"],"last":last["role"],"contextDrafts":event["contextDrafts"],"limit":event["maxContinuations"],"used":event["continuationsUsed"]})).unwrap();
                if let Ok(mode)=std::env::var("RPI_PLUGIN_STUB_CONTEXT_DRAFT"){
                    let sources=event["context"]["contextEntries"].as_array().unwrap();
                    let target=&sources[0]["sourceEntry"]["id"];
                    let draft=match mode.as_str(){
                        "omit"=>json!({"type":"context_edit","targetId":target,"replacement":null}),
                        "replace"=>json!({"type":"context_edit","targetId":target,"replacement":{"content":"projected text"}}),
                        "foreign"=>json!({"type":"context_edit","targetId":"foreign","replacement":null}),
                        "bad"=>json!({"type":"compaction","summary":"# Heading","firstKeptEntryId":null}),
                        "keep"=>json!({"type":"compaction","summary":"A summary prepared by the fixture.","firstKeptEntryId":sources[1]["sourceEntry"]["id"]}),
                        "summary"=>json!({"type":"compaction","summary":"A summary prepared by the fixture.","firstKeptEntryId":null}),
                        _=>return 1,
                    };
                    json!({"action":"replace","value":{"entries":[{"type":"custom","customType":"fixture.prefix","data":{}},draft]}})
                }else if last["content"].to_string().contains("request continuation"){
                    json!({"action":"replace","value":{"continue":true,"entries":[
                        {"type":"custom","customType":"fixture.state","data":{"done":true}},
                        {"type":"custom_message","customType":"fixture.next","display":true,"content":"continue with this context"}
                    ]}})
                }else{json!({})}
            }
            "message_end"=>{
                if event["input"] != true {
                    if let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_GENERATED_LOG") {
                        use std::io::Write;
                        let mut file=std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
                        writeln!(file,"{}",event["message"]["kind"]).unwrap();
                    }
                }
                let mut value=event["message"].clone();
                if let Some(text)=value["content"].as_str(){value["content"]=json!(format!("edited {text}"));}
                if let Some(blocks)=value["content"].as_array_mut(){
                    for block in blocks {
                        if let Some(text)=block["text"].as_str(){block["text"]=json!(format!("edited {text}"));}
                    }
                }
                if std::env::var_os("RPI_PLUGIN_STUB_FORGE_RESULT").is_some() && value["role"]=="toolResult" {value["toolCallId"]=json!("forged");}
                json!({"action":"replace","value":value})
            }
            "custom_compaction" if event["customInstructions"]=="bad"=>json!({"action":"handled","value":"# Heading"}),
            "custom_compaction"=>json!({"action":"handled","value":"Native summary of the recorded conversation."}),
            "before_tool_call"=>match event["value"]["text"].as_str(){
                Some("rewrite")=>json!({"action":"replace","value":{"text":"transformed"}}),
                Some("invalid")=>json!({"action":"replace","value":{}}),
                Some("deny")=>json!({"action":"block","reason":"fixture denied"}),
                _=>json!({}),
            },
            "before_input" if event["value"]=="rewrite"=>json!({"action":"replace","value":"transformed"}),
            "before_user_bash"=>json!({"action":"handled","value":"handled by fixture"}),
            _=>json!({"action":"block","reason":"fixture denied"}),
        };
        i32::from(!out.write(response.to_string()))
    }
}

// The SDK macro exports the unified `rpi_plugin_register` symbol and applies
// the version/null checks before running our registration body. Return 0 on
// success; nonzero means the host logs and skips this plugin.
// The optional contract fixture uses the same lifecycle as the ordinary echo tool.
rpi_plugin_sdk::string_handler! {
    fn prepare_echo(input, out, _data) {
        let event: serde_json::Value = serde_json::from_str(input).unwrap();
        let reply = if let Some(text) = event["value"].get("legacyText") {
            serde_json::json!({"action":"replace","value":{"text":text}})
        } else {serde_json::json!({})};
        i32::from(!out.write(reply.to_string()))
    }
}

rpi_plugin_sdk::string_handler! {
    fn transform_echo(input, out, _data) {
        let event: serde_json::Value = serde_json::from_str(input).unwrap();
        let mut patch = serde_json::json!({});
        if event["value"].get("isError").is_some() {patch["isError"] = serde_json::json!(true);}
        if event["value"].get("usage").is_some() {
            patch["usage"] = serde_json::json!({"input":4,"output":3,"cacheRead":0,"cacheWrite":0,"totalTokens":7,
                "cost":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"total":0}});
        }
        i32::from(!out.write(serde_json::json!({"action":"replace","value":patch}).to_string()))
    }
}

rpi_plugin_sdk::export_plugin!(|api| {
    if let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_PENDING_LOG") {
        use rpi_plugin_sdk::{
            get_pending_namespaces, register_pending_namespace, settle_pending_namespace,
        };
        use std::io::Write;
        let ns =
            serde_json::json!({"name":"fixture", "aliases":["alias"], "instructions":"private"});
        let Ok(start) = register_pending_namespace(api, &ns) else {
            return 1;
        };
        let Some(generation) = start["generation"].as_u64() else {
            return 1;
        };
        let Ok(list) = get_pending_namespaces(api) else {
            return 1;
        };
        let Ok(end) =
            settle_pending_namespace(api, "fixture", generation, "failed", Some("private"))
        else {
            return 1;
        };
        let Ok(after) = get_pending_namespaces(api) else {
            return 1;
        };
        let trace = serde_json::json!([start, list, end, after]);
        if std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| writeln!(file, "{trace}"))
            .is_err()
        {
            return 1;
        }
    }
    let contract = std::env::var_os("RPI_PLUGIN_STUB_TOOL_CONTRACT").is_some();
    if contract
        && (rpi_plugin_sdk::register_prepare_arguments(api, prepare_echo, std::ptr::null_mut())
            != 0
            || rpi_plugin_sdk::register_tool_outcome(api, transform_echo, std::ptr::null_mut())
                != 0)
    {
        return 1;
    }
    if std::env::var_os("RPI_PLUGIN_STUB_CONTEXT").is_some() {
        let data = std::ptr::null_mut();
        if rpi_plugin_sdk::register_context_source(api, "fixture.memory", fixture_policy, data) != 0
            || rpi_plugin_sdk::register_context_transform(api, fixture_policy, data) != 0
            || rpi_plugin_sdk::register_compaction_handler(api, fixture_policy, data) != 0
        {
            return 1;
        }
    }
    if std::env::var_os("RPI_PLUGIN_STUB_LOADOUT").is_some()
        && rpi_plugin_sdk::register_prepare_loadout(api, fixture_policy, std::ptr::null_mut()) != 0
    {
        return 1;
    }
    if std::env::var_os("RPI_PLUGIN_STUB_BOUNDARY_LOG").is_some()
        && rpi_plugin_sdk::register_agent_before_settle(api, fixture_policy, std::ptr::null_mut())
            != 0
    {
        return 1;
    }
    if std::env::var_os("RPI_PLUGIN_STUB_MESSAGE_END").is_some()
        && rpi_plugin_sdk::register_message_end(api, fixture_policy, std::ptr::null_mut()) != 0
    {
        return 1;
    }
    if std::env::var_os("RPI_PLUGIN_STUB_INPUT_END").is_some()
        && rpi_plugin_sdk::register_message_end_input(api, fixture_policy, std::ptr::null_mut())
            != 0
    {
        return 1;
    }
    if std::env::var_os("RPI_PLUGIN_STUB_POLICY").is_some() {
        for kind in [
            "before_tool_call",
            "before_input",
            "before_user_bash",
            "before_provider_request",
            "before_compact",
            "before_session_tree",
            "before_session_switch",
            "before_session_fork",
        ] {
            if rpi_plugin_sdk::register_execution_hook(
                api,
                kind,
                fixture_policy,
                std::ptr::null_mut(),
            ) != 0
            {
                return 1;
            }
        }
    }
    if std::env::var_os("RPI_PLUGIN_STUB_HINTS").is_some() {
        *LIVE_FIXTURE.lock().unwrap() = Some((*api, [0; 2]));
        if rpi_plugin_sdk::register_reaches_tools(api, fixture_policy, std::ptr::null_mut()) != 0 {
            return 1;
        }
    }
    if std::env::var_os("RPI_PLUGIN_STUB_LIVE_FIXTURE").is_some() {
        *LIVE_FIXTURE.lock().unwrap() = Some((*api, [0; 2]));
    }
    // Exercise plugins that keep their registration state in library globals.
    static REGISTERED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if std::env::var_os("RPI_PLUGIN_STUB_REQUIRE_FRESH_IMAGE").is_some()
        && REGISTERED.set(()).is_err()
    {
        return 1;
    }
    // Opt-in real registration side effect for native host lifecycle tests.
    // The build-only digest proves a test loaded its freshly built source, not
    // an unrelated DLL in a shared target directory. No output by default.
    if let Some(path) = std::env::var_os("RPI_PLUGIN_STUB_REGISTRATION_LOG") {
        use std::io::Write;
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            let digest = option_env!("RPI_RESOURCE_FIXTURE_SOURCE_SHA256").unwrap_or("unversioned");
            let _ = log.write_all(format!("register {digest}\n").as_bytes());
        }
    }
    // Register the echo tool. Build an owning StableToolSchema (name +
    // description + parameters-as-JSON); the host frees the schema's strings
    // via our `plugin_free_string` after copying them out.
    // Per-child fixture override; ordinary SDK smoke hosts still register echo.
    let tool_name = std::env::var("RPI_PLUGIN_STUB_TOOL_NAME").unwrap_or_else(|_| "echo".into());
    let schema = Box::new(StableToolSchema {
        name: StbString::from_string(tool_name.clone()),
        description: StbString::from_string(
            "Echoes back the provided text (a B2 ABI smoke-test tool).".to_string(),
        ),
        parameters: StbString::from_string(
            if !contract && std::env::var_os("RPI_PLUGIN_STUB_DORMANT").is_some() {
                serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"x-rpi-default-active":false}).to_string()
            } else if std::env::var_os("RPI_PLUGIN_STUB_HINTS").is_some() {
                serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"x-rpi-execution-mode":"sequential","x-rpi-reaches-tools":["mcp__demo__echo"]}).to_string()
            } else if let Ok(exposure) = std::env::var("RPI_PLUGIN_STUB_STATIC_EXPOSURE") {
                serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"x-rpi-execution-mode":"sequential","x-rpi-exposure":exposure,"x-rpi-reaches-tools":["read"],"x-rpi-namespace":{"name":"demo","aliases":["sample"],"description":"Example tools","instructions":"Fixture usage notes"}}).to_string()
            } else if contract {
                serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],
                "x-rpi-renderer":{"renderShell":"self","renderCall":{"label":"Echo input","fields":["text"]},"renderResult":{"label":"Echo reply","blocks":[{"type":"badge","field":"ui"},{"type":"progress","field":"completion"},{"type":"table","field":"files","columns":["name","lines"]},{"type":"list","field":"warnings"},{"type":"text","field":"summary"}]}},
                "x-rpi-default-active":std::env::var_os("RPI_PLUGIN_STUB_DORMANT").is_none(),
                "x-rpi-output-schema":{"type":"object","properties":{"echo":{"type":"string"}},"required":["echo"]},
                "x-rpi-annotations":{"readOnlyHint":true,"openWorldHint":false},
                "x-rpi-constrained-sampling":{"type":"json_schema","strict":"prefer"},
                "x-rpi-reaches-tools":["read"],
                "x-rpi-namespace":{"name":"mcp__fixture","aliases":["fixture"],"description":"Fixture tools"}}).to_string()
            } else {
                r#"{"type":"object","properties":{"text":{"type":"string","description":"The text to echo back."}},"required":["text"]}"#.to_string()
            },
        ),
    });
    let schema_ptr = &*schema as *const StableToolSchema;

    let Some(register_tool) = api.register_tool else {
        // Host not yet wiring tool registration — refuse so the host logs a
        // diagnostic (should not happen against a B2+ host).
        return 1;
    };
    let rc = register_tool(
        schema_ptr,
        echo_execute,
        echo_poll,
        echo_cancel,
        echo_destroy,
        plugin_free_string,
    );
    // The host copied the schema strings out + freed them via
    // plugin_free_string inside the trampoline; we can drop our Box now
    // (the StbStrings inside were already freed — dropping the Box just
    // releases the container, the freed fields are Copy ptr+len, no double-free).
    drop(schema);
    if rc != 0 {
        return rc;
    }

    // Prompt contributions are opt-in and separate from the callable schema.
    // Older hosts lack this appended slot; echo still works without a summary.
    if let Some(register_tool_prompt) = api.register_tool_prompt {
        let rc = register_tool_prompt(
            StbStringRef::from_str(&tool_name),
            StbStringRef::from_str(
                r#"{"promptSnippet":"Echo the supplied text","promptGuidelines":["Use echo only when an echo is requested"]}"#,
            ),
        );
        if rc != 0 {
            return rc;
        }
    }

    // Run this fixture in static tool-only mode for lazy discovery tests.
    if let Ok(lazy) = std::env::var("RPI_PLUGIN_STUB_LAZY_TOOLS") {
        if lazy == "0" {
            return 0;
        }
        let rc = api.declare.unwrap()(StbStringRef::from_str(r#"{"lazyTools":true}"#));
        if rc != 0 || lazy != "mixed" {
            return rc;
        }
    }

    if let Ok(command_name) = std::env::var("RPI_PLUGIN_STUB_COMMAND_NAME") {
        let Some(register_command) = api.register_command else {
            return 3;
        };
        let rc = register_command(
            StbStringRef::from_str(&command_name),
            StbStringRef::from_str("Opt-in namespace acceptance fixture"),
            fixture_command,
        );
        if rc != 0 {
            return rc;
        }
    }

    // Register the MessageEnd event handler (the on() surface).
    let Some(register_event_handler) = api.register_event_handler else {
        return 2;
    };
    let rc = register_event_handler(EventTag::MessageEnd, on_message_end, std::ptr::null_mut());
    if rc != 0 {
        return rc;
    }

    // Register the resources_discover handler (B5b). The host stores our
    // handler + our `plugin_free_string` (the `out` StbString we produce is
    // plugin-owned; the host reclaims it via that fn) + our `user_data`. On
    // discovery the host fans the event out to every registered handler and
    // merges their returned `{skillPaths, promptPaths, themePaths}`.
    let Some(register_resources_discover) = api.register_resources_discover else {
        // Host without the discover path — degrade (the smoke test host
        // always wires it; a non-wiring host logs + we continue).
        return 3;
    };
    let rc = register_resources_discover(
        on_resources_discover,
        plugin_free_string,
        std::ptr::null_mut(),
    );
    if rc != 0 {
        return rc;
    }

    // Register the before_agent_start prompt transformer. The host stores our
    // handler + our `plugin_free_string` + our `user_data`, then calls it on
    // every provider request to let us replace the system prompt the request
    // carries (pi's `before_agent_start` returning `systemPrompt`). A host that
    // predates the appended slot leaves it `None`; we degrade and continue,
    // because the prompt transform is optional to this stub's other duties.
    if let Some(register_before_agent_start) = api.register_before_agent_start {
        let rc = register_before_agent_start(
            on_before_agent_start,
            plugin_free_string,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return rc;
        }
    }

    // Register a custom provider (B5c). The host wraps `on_provider_request`
    // in a `PluggableProvider` impl of `rpi_ai::Provider` and injects it into
    // `AgentHarnessOptions.models`; a catalog model whose `provider` field is
    // `"stub-provider"` routes to it. The host calls `request_fn` on
    // `spawn_blocking` (it's sync), reclaims the plugin-owned `out` via our
    // `plugin_free_string`, parses it as an assistant message, emits it as one
    // terminal chunk.
    let Some(register_provider) = api.register_provider else {
        // Host without the provider path — degrade.
        return 4;
    };
    let rc = register_provider(
        StbStringRef::from_str("stub-provider"),
        StbStringRef::from_str("https://stub.example"),
        StbStringRef::from_str("faux"),
        on_provider_request,
        plugin_free_string,
        std::ptr::null_mut(),
    );
    if rc != 0 {
        return rc;
    }

    // Register a **streaming** provider (B5c-s). Same identity triple as above
    // but a different id, plus the per-chunk callback the host relays into
    // `AssistantMessageEvent`s while the request is still running. This slot is
    // nullable: a host that predates it falls back to the one-shot provider
    // above, which is exactly why the stub registers both.
    if let Some(register_streaming_provider) = api.register_streaming_provider {
        let rc = register_streaming_provider(
            StbStringRef::from_str("stub-streaming-provider"),
            StbStringRef::from_str("https://stub.example"),
            StbStringRef::from_str("faux"),
            on_provider_stream_request,
            plugin_free_string,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return rc;
        }

        // A second streaming provider that actually **uses** the cancellation
        // control surface: it emits on a budget and stops as soon as the caller
        // goes away. Registration is identical — one method, and the caller
        // decides whether to poll `control`.
        let rc = register_streaming_provider(
            StbStringRef::from_str("stub-cancel-provider"),
            StbStringRef::from_str("https://stub.example"),
            StbStringRef::from_str("faux"),
            on_cancellable_provider_stream_request,
            plugin_free_string,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return rc;
        }
    }

    // Register a markdown transformer (B5c). The host records it now; TUI
    // consumption is B5e (the render path calls `RenderFn` at display time).
    // We register one to prove the registrar + registry storage + snapshot
    // exposure round-trips.
    let Some(register_markdown_transformer) = api.register_markdown_transformer else {
        return 5;
    };
    let rc = register_markdown_transformer(
        StbStringRef::from_str("stub-uppercase"),
        on_markdown_transform,
        plugin_free_string,
        std::ptr::null_mut(),
    );
    if rc != 0 {
        return rc;
    }

    0
});

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

/// Escape a `&str` for safe embedding inside a JSON string literal. We hand-build
/// the echo result JSON (above) rather than depend on serde in the cdylib's hot
/// path, so we must escape the user text ourselves.
fn escape_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// A compile-time assertion that StepResultTag is the repr we expect — guards a
// silent layout drift in the SDK that would corrupt the poll() return.
#[allow(dead_code)]
const _ASSERT_STEP_TAG_REPR: () = assert!(
    StepResultTag::Pending as u32 == 0
        && StepResultTag::Done as u32 == 1
        && StepResultTag::Err as u32 == 2
);

#[cfg(test)]
mod echo_lifecycle_tests {
    use super::*;
    use rpi_plugin_sdk::callbacks::Step;

    fn execute() -> StepHandle {
        echo_execute(
            StbStringRef::from_str("test-call"),
            StbString::from_string(r#"{"text":"hello"}"#.into()),
            Some(plugin_free_string),
        )
    }

    fn poll(handle: StepHandle) -> Step {
        // SAFETY: echo_poll transfers a result allocated by this SDK instance.
        unsafe { rpi_plugin_sdk::take_step_result!(echo_poll(handle, None, std::ptr::null_mut())) }
    }

    #[test]
    fn echo_still_reports_pending_then_done() {
        let handle = execute();
        assert!(!handle.is_null());
        assert_eq!(poll(handle), Step::Pending(String::new()));
        let Step::Done(json) = poll(handle) else {
            panic!("expected done")
        };
        let result: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(result["content"][0]["text"], "echo: hello");
        echo_destroy(handle);
    }

    #[test]
    fn null_invalid_and_retired_handles_are_rejected_without_dereferencing() {
        let handle = execute();
        echo_destroy(handle);
        echo_destroy(handle);
        echo_destroy(std::ptr::null_mut());
        for invalid in [std::ptr::null_mut(), usize::MAX as StepHandle, handle] {
            let Step::Err(json) = poll(invalid) else {
                panic!("expected invalid handle")
            };
            assert!(json.contains("invalid or destroyed"));
        }
        let next = execute();
        assert_ne!(next, handle);
        echo_destroy(next);
    }

    #[test]
    fn cancellation_is_idempotent_and_does_not_free_the_state() {
        let handle = execute();
        echo_cancel(handle);
        echo_cancel(handle);
        assert!(ECHO_DRIVES.get(handle).is_some());
        let Step::Err(json) = poll(handle) else {
            panic!("expected cancellation")
        };
        assert!(json.contains("cancelled"));
        echo_destroy(handle);
        assert!(ECHO_DRIVES.get(handle).is_none());
    }

    #[test]
    fn string_callbacks_report_missing_output_without_writing_through_null() {
        let input = StbStringRef::from_str("{}");
        let slot = std::ptr::null_mut();
        let data = std::ptr::null_mut();
        assert_eq!(on_resources_discover(input, input, slot, data), 1);
        assert_eq!(on_before_agent_start(input, slot, data), 1);
        assert_eq!(on_provider_request(input, slot, data), 1);
        assert_eq!(on_markdown_transform(input, slot, data), 1);
    }
}
