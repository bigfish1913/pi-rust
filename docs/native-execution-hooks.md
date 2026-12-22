# Native execution hooks

A trusted plugin can register an operation callback during initialization with
`rpi_plugin_sdk::register_execution_hook(api, kind, callback, user_data)`.
Use `string_handler!` for the callback. The optional slot follows `replace_live_tools`.
The helper returns `-1` if the host lacks it and `2` for an unknown kind. Older
observers keep their existing return semantics. Registration inventory records
every hook, including duplicates. An exact host profile with no such grants
rejects these registrations.

Each callback receives a JSON object with `kind`, `sessionId` and the following
operation fields. The session ID can be null on a sessionless request.

| Kind | Additional fields | Supported decision beyond continue and block |
| --- | --- | --- |
| `before_input` | `lane`, `index`, `textBlocks`, `value` after resource expansion, before persistence | Replace one nonblank text block. Images remain intact. For image-only input `textBlocks` is zero, `index` is absent and `value` is null. |
| `before_tool_call` | `toolName`, `toolCallId`, `nested`, `value` with validated arguments | Replace arguments. The host revalidates against the selected schema before tool approval. |
| `before_user_bash` | `lane`, `source` (`rpc`, including the independent terminal), `command`, `excludeFromContext` | Handle with text output and a successful exit code. No shell is launched. |
| `before_session_switch` | `lane`, `targetSessionId` | Guard the live session swap. |
| `before_session_fork` | `lane`, `cwd` | Guard the interactive storage fork. |
| `before_session_tree` | `lane`, `targetId`, `summarize`, `label`, `customInstructions` | Guard tree navigation. |
| `before_compact` | `lane`, `runId`, `reason`, `customInstructions` | Guard manual or threshold compaction. |
| `before_provider_request` | `provider`, `model`, `messageCount`, `tools` (names) | Reject a chat request before dispatch. |

Return `{}` or `{"action":"continue"}` to allow the next callback,
`{"action":"replace","value":...}` to update the next callback's input,
`{"action":"block","reason":"..."}` to stop, or
`{"action":"handled","value":"output"}` to finish a user shell request or provide a custom summary.
No callback can synthesize a successful tool search, select a different tool,
or skip approval by returning `handled`. Recorded provider tool calls do not
execute again. Direct RPC calls and nested tool programs use the same checks.

The chain has a ten-second deadline, a 4 MiB serialized input limit per step,
and a 256 KiB output limit. Failed, invalid, unsupported, stale and timed-out
responses fail closed. Cancellation stops waiting and prevents further steps.
In-process native code can keep running after cancellation. The host keeps its
library mapped and counts it against 32 concurrent workers until it exits.
Avoid re-entering the same operation from its own callback. This interface is
for trusted native code and provides no sandbox.

## Context for one request

Register a named source with `register_context_source(api, name, callback, data)`.
Names contain 1–49 ASCII letters, digits, dots, underscores or hyphens. The
callback receives `source`, `latestUser` (the last projected user message),
`sessionId`, `provider`, `model`, `window` and `estimatedTokens`. Return
`continue` to contribute nothing or `{"action":"handled","value":"memory"}`
to append text to the request system prompt. Each source sees the same
pre-injection request. Contributions follow registration order, with at most
128 nonblank contributions and 256 KiB of text in total.

Use `register_context_transform` to register `transform_context` after the
legacy prompt transform and source contributions, before `before_provider_request`.
The input includes `provider`, `model`, `window`, `estimatedTokens`,
`systemPrompt`, `sources` and `value`. Each
source describes a projected message by role and timestamp. User and tool result sources list
editable text with its original block index. Tool results include `toolName`
and `toolCallId`. The projection omits image data, signed text, assistant
reasoning, tool arguments and opaque result details. Indices describe the provider
request and can change between calls.

Each replacement supplies the complete patch. `value` starts as `{}` and holds
the previous callback's patch. Use the following shape to keep messages from
user message 2 onwards and edit its first block.

```json
{
  "action": "replace",
  "value": {
    "dropBefore": 2,
    "systemPrompt": "Answer briefly.",
    "userText": [{"index": 2, "block": 0, "text": "Summarize this task."}]
  }
}
```

All fields are optional. A nonzero cut must start at a user message. Each
`userText` edit selects a distinct unsigned user text block in the retained range.
`toolText` takes the same edit shape for tool result text and preserves its call
ID and error status. The host rejects unknown fields and invalid targets. It
estimates the resulting messages, system prompt and tools using the compaction
heuristic, and rejects an edited request over a known model window. Provider
framing and tokenization can change the actual usage.
The next request starts from the original stored conversation. The tool list,
call identities and execution grants stay under host control.

## Context budget

Call `RuntimeActionId::GetContextUsage` (35) with `{}` to read the main session
estimate used by the CLI. The result contains `sessionId`, `tokens`, `window`,
`percent`, `threshold`, `reserveTokens`, `keepRecentTokens`, `compactionEnabled`,
`estimated` and `trailingTokens`. The additional `inventory` lists named
`sources` in registration order and counts `transformers` and `compactionHandlers`.
The usage query reflects the latest measured provider request and trailing
messages. When request-only sources or transforms are installed, automatic
compaction estimates the stored projection separately to avoid using the
transformed request as its baseline. Storage failure, an unsupported host or a session change during the
query returns an error. No transcript or child-agent controls are returned.

## Custom compaction

Use `register_compaction_handler` for `custom_compaction`.
`before_compact` runs for explicit requests and automatic threshold cuts. After
the host prepares a cut, `custom_compaction` receives `lane`, `runId`, `reason`
(`manual` or `threshold`), `customInstructions`, `tokensBefore`, `reserveTokens`,
`keepRecentTokens`, `retainedCount`, `previousSummary`, `splitTurn`, `history`
and `turnPrefix`. The last two fields contain the same serialized conversation
text used for built-in summaries, which may include sensitive tool data and
reasoning. Register this callback only in a trusted plugin.

Return `{"action":"handled","value":"The user selected the second draft."}`
to supply a summary. Returning `continue` throughout the chain uses built-in
summarization. A block or invalid summary fails the operation without a model
fallback. The host validates the summary, preserves the retained tail, appends
file metadata and writes the compaction entry without attributing model usage
to a plugin. A rejection after tool execution settles that run before any
further model request.

Run the loopback test with a freshly built CLI and fixture. Use the platform's
library suffix in the second argument.

```sh
cargo build --locked -p rpi-cli -p plugin-stub
python3 -B scripts/native-context-smoke.py target/debug/rpi target/debug/libplugin_stub.dylib
```

## Tool declarations and argument preparation

`replace_live_tools` accepts optional `annotations` and `constrainedSampling`
beside `parameters`. Static tools and single live registrations can use
`x-rpi-annotations` and `x-rpi-constrained-sampling` at the root of the parameter
schema. Supply each field only once. Invalid definitions leave a live batch
unchanged. The host removes these private keywords from provider parameters.

```json
{
  "name": "lookup",
  "description": "Look up an item by key",
  "parameters": {"type":"object","properties":{"key":{"type":"string"}},"required":["key"]},
  "annotations": {"readOnlyHint":true,"openWorldHint":false},
  "constrainedSampling": {"type":"json_schema","strict":"prefer"}
}
```

`readOnlyHint`, `destructiveHint`, `idempotentHint` and `openWorldHint` are
optional booleans from the author. Catalogs preserve explicit `false`. They have
no effect on approval, search, availability or execution. Sampling accepts
`false`, a JSON schema request (`prefer` or `require`) or a grammar request with
nonempty `openai_lark` or `openai_regex` variants. The selected provider controls
which requests it supports. The host still validates input locally.

Register `rpi_plugin_sdk::register_prepare_arguments` once during initialization.
This callback receives `kind`, `toolName`, `toolCallId` and `value` only for tools
owned by its registration. Use `toolName` to select the relevant tool. Return
`{}` to keep the input, `{"action":"replace","value":{"key":"example"}}` to
supply an object, or a block decision to reject the call. Keep the callback free
of side effects. Input validation, `before_tool_call` and approval run afterwards.
The host skips recorded calls. Registering callbacks keeps the library eager.

## Optional outcome changes

`register_tool_outcome` is separate from the existing content redactors. It
uses the execution hook ABI, just like argument preparation. Hosts predating
these hooks return `-1` or `2`. Registration alone leaves the callback inactive.
To allow a trusted plugin to adjust outcomes, put a regular file named
`plugin-tool-outcomes.json` in the user agent directory and reload resources.

```json
[
  {"plugin":"/opt/rpi/plugins/libmeter.so","tool":"lookup","usage":true},
  {"plugin":"/opt/rpi/plugins/libclassifier.so","tool":"lookup","isError":true}
]
```

Each grant matches the transformer library's canonical absolute installation
path and an exact target tool name. It applies across projects and subsequent
replacements at that path or tool name. Protect the directory. `isError` can
change whether a workflow proceeds. `usage` can change recorded accounting.
Grant each field independently. A malformed or duplicate policy disables this
channel in the replacement generation. The limits are 128 grants and 64 KiB.
Shared Host and exact resource sessions do not enable this policy.

The callback receives `kind`, `toolName`, `toolCallId` and only the granted
fields under `value`. A missing original usage is represented as `null`. Return
`{}` to continue or `{"action":"replace","value":{"isError":true}}` to patch.
Usage requires a complete `Usage` object with nonnegative counters up to
4,294,967,295 and finite nonnegative costs. A malformed or unauthorized patch
leaves the original outcome unchanged. Callbacks run in registration order.
The host adds nested costs after these changes. A successful result must still
pass output schema validation. Failed validation, rejected approvals, replay,
cancellation and infrastructure failures cannot be reclassified here.

Run `python3 scripts/native-tool-contract-smoke.py <rpi> <plugin-stub>` with
local builds to exercise preparation, validation, grant activation and revocation
in a temporary agent directory.

## Exposure modes

Native registrations may set `x-rpi-exposure` to `direct`, `deferred`,
`codemode`, `model-only` or `hidden`. Live batch definitions use the same value
as `exposure`. The host keeps this value outside the provider input schema.

`direct` keeps the ordinary behavior. `deferred` is discovered through
`tool_search` after a successful search. `codemode` is callable only by a
trusted top-level CodeMode program. `model-only` appears in the provider tool
list but a model tool call is rejected. `hidden` stays registered for trusted
host integrations and is omitted from provider, search, and model execution
paths. None of these modes grants access or bypasses approval.

The tool catalog reports `modelOnly` and `hidden` for controllers. Catalog
selection and execution still recheck the current registration. A replacement
or reload cannot turn an old hidden or model-only binding into a callable one.

## reachesTools

An orchestrating tool can declare which registered tools a nested ToolProgram may
reach with `x-rpi-reaches-tools`. Use the string `"all"` or an array of exact
tool names. The host strips this private keyword from provider parameters and
includes the public `reachesTools` field in catalogs.

A CodeMode entry without a declaration keeps the existing all-tools behavior.
A declared list narrows only nested ToolProgram admission. It does not grant
permissions, activate a tool, bypass approvals, or override session and live
tool revocation. Hidden and model-only tools remain unavailable. Names are
matched exactly and the declaration is limited to 256 names of 200 bytes each.

## Pending namespaces

A plugin that connects to an external tool service asynchronously can publish a
namespace before its tools are ready through the appended runtime actions.
`rpi_plugin_sdk::register_pending_namespace` accepts the same namespace object
used by tool contracts and returns a generation. When connection completes,
call `settle_pending_namespace(name, "ready", None)`. A failed connection uses
`"failed"` and a bounded error message. `get_pending_namespaces` returns only
connecting namespaces owned by the current plugin registration.

The pending state is registration-scoped and is removed when the plugin bridge
is invalidated or reloaded. A tool callback, child invocation, and unrelated
plugin cannot register or settle another plugin's namespace. The actions are
appended runtime IDs, so older hosts return an unsupported action result and
remain ABI compatible. This first host slice exposes the state to trusted
extension code. CodeMode waiting and UI presentation consume the pending list
in a follow-up integration once the client has a stable catalog revision.

## Plugin usage records

A plugin may append a host-owned usage record with
`rpi_plugin_sdk::append_usage`. The host validates the complete `Usage` object,
then stores a branch-scoped usage record with the supplied `kind`, optional
provider/model and note. The record does not start a run, change the transcript,
or alter the current assistant usage.

Counters are nonnegative and limited to `u32::MAX`. Reasoning cannot exceed
output tokens and one-hour cache writes cannot exceed total cache writes. Costs
must be finite and nonnegative. Notes and labels are bounded. The active
session and lane own the record, so a stale plugin bridge cannot append after
reload. Older hosts return an unsupported runtime action result.

## message_end replacement

A trusted plugin may register the `message_end` execution hook. The callback
receives `{kind:"message_end", message:<AgentMessage>}` after the message has
settled and before the host persists it through the settle barrier. Return
`{}` to keep the message or `{"action":"replace","value":<AgentMessage>}` to
replace it. The replacement must keep the same message role. Invalid JSON,
role changes, stale registrations and cancellation fail closed and leave the
run's identity barrier incomplete. The hook never changes tool approval,
`isError`, output Schema validation, or message ordering.

## session_compact_failed

The `session_compact_failed` execution hook is an observation event emitted by
the host after a manual compaction failure. Its payload includes `reason`,
`errorMessage`, `aborted`, `willRetry` and `fromExtension`. The callback result
is ignored. A failed observer cannot change the compaction outcome or revive a
cancelled operation. The event is stale-safe and uses the same registration
lifetime and blocking callback limits as the other execution hooks.
