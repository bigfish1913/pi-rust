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
`before_compact` runs for manual, threshold and overflow compactions. After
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

Static and single live registrations accept a boolean `x-rpi-default-active`
(default `true`). A single live update that omits it keeps the previous value.
Live batches use `defaultActive` on the definition. A dormant tool remains in the
registry. Explicit `--tools`, user `defaultTools` or an active tool selection can
opt it in. Exclusions, hidden exposure, resource policies and approvals still
apply. The provider input schema omits this preference.

Use `x-rpi-execution-mode` for a static or single live registration and
`executionMode` for a live batch. Accepted values are `sequential` and `parallel`.
The host strips this field from provider parameters and reports the scheduling
hint in the metadata catalog alongside `promptSnippet` and `promptGuidelines`.
A sequential tool or a session-wide sequential policy serializes the batch.

`direct` keeps the ordinary behavior. `deferred` is discovered through
`tool_search` after a successful search. `codemode` is callable only by a
trusted top-level CodeMode program. `model-only` accepts direct model calls
while active and excludes nested and controller tool calls. `hidden` stays registered for trusted
host integrations and is omitted from provider, search, and model execution
paths. None of these modes grants access or bypasses approval.

`get_available_tools` reports each exposure in its metadata catalog. Hidden
tools stay in the registered set. Selecting a hidden name fails without changing
the selection. Only direct tools can receive a Session Tool binding. The
`scripts/native-exposure-smoke.py` fixture checks all five exposures on both
static and live registrations, including the actual native callback, search,
provider declarations and the optional CodeMode catalog.

### Editing the active selection

RPC `get_available_tools` returns `selectableTools`, `effectiveActiveTools`,
`toolsEditable`, `followsRegistry` and an opaque `toolRevision`. Use the effective
list for checked rows. An inactive or missing tool can still appear in the raw
`activeTools` request. An empty request restores the default selection.

Send the revision as `expectedToolRevision` with `set_active_tools`. The host
checks it while pinning the current registrations. Reload, replacement, session
switch and selection changes invalidate the revision. Refresh on rejection and
let the user review the updated list before trying again. Native `GetActiveTools`
with `includeMetadata` and `SetActiveTools` support the same revision. Older
clients may omit it and keep the previous name-based behavior. The revision is
not an authorization grant.

## Declarative tool presentation

A tool registration may include `x-rpi-renderer` in its parameter schema.
Use the `renderer` field on a live batch definition. Supply at least one section.

```json
{
  "renderShell": "self",
  "renderCall": {"label": "Open document", "fields": ["name"]},
  "renderResult": {"label": "Document opened", "fields": ["pages"]}
}
```

`renderCall` selects top-level argument fields. `renderResult` selects fields
from partial and final result `details`. Choose up to four non-sensitive fields
per section. The host projects strings, numbers and booleans only, removes
control characters and limits strings to 160 characters. Labels have a 96-byte
limit. Unknown keys and invalid fields reject the registration. `renderShell`
defaults to `default` (name first). `self` puts the section first and retains
the actual tool name. Clients own the error indicator, raw content and controls.

Live RPC execution events carry an optional `toolPresentation` object with
`version: 1`, `slot`, `shell`, `label` and `fields`. The host checks the original
registration before projecting. The provider schema, durable messages and
approval payloads stay unchanged. Older clients and reopened history use
the ordinary tool card. Run `scripts/native-tool-presentation-smoke.py` with
the CLI and plugin-stub library to verify static and live tools in both RPC modes.

`renderResult.blocks` can additionally project text, badges, progress, lists
and tables from the same result `details`. For example, a registration can use

```json
{
  "renderResult": {
    "label": "File review",
    "blocks": [
      {"type": "badge", "field": "phase"},
      {"type": "progress", "field": "percent"},
      {"type": "text", "field": "summary"},
      {"type": "list", "field": "warnings"},
      {"type": "table", "field": "files", "columns": ["name", "lines"]}
    ]
  }
}
```

Progress must be an integer from 0 to 100. A list selects scalar values and a
table selects named scalar columns from an array of records. Each declaration
supports up to six blocks, six columns and twelve rows per block. The host
omits malformed or oversized blocks and limits the combined block payload to
16 KiB. The native clients render text literally and keep original results and
errors accessible. These display blocks cannot trigger client actions.

## prepare_loadout

`register_prepare_loadout(api, handler, data)` registers a callback for a tool's
model-facing declarations. Enable it with a separate `plugin-loadout.json` in
the user agent directory. Each grant matches a loaded library path and a tool
owned by that registration. An inactive, replaced or ungranted tool cannot
apply the callback. Removing the grant and reloading revokes the route.

```json
[{"plugin":"/absolute/path/to/plugin.dylib","tool":"codemode"}]
```

For each provider request the active callbacks receive `toolName`, `declared`,
`callable` and `registered`. The entries include exposure, namespace summaries
and prompt guidelines. A recognized CodeMode root following the registry can
also see `pendingNamespaces`. The callback can inspect the registry and alter
presentation across the current model declarations. Review the plugin before
granting access. Every handler sees the original descriptions.

```json
{"action":"replace","value":{"descriptions":{"codemode":"Run a small JavaScript tool program."},"hiddenDeclarations":["lookup"]}}
```

A description may contain up to 8192 bytes. Invalid targets or fields discard
the whole patch. Later descriptions override earlier ones and hidden names
accumulate. The host regenerates its own default tool hints, guidelines and
read-dependent skill listing from the final declarations for each request.
Explicit system prompts and appended user or project instructions are preserved.
Schemas, active selection, ToolProgram access, transcript and approvals are unchanged.
`scripts/native-loadout-smoke.py` verifies provider requests and registry state
with a real native library.

## reachesTools

An orchestrating tool can declare which registered tools a nested ToolProgram may
reach with `x-rpi-reaches-tools`. Use the string `"all"` or an array of exact
tool names. The host strips this private keyword from provider parameters and
includes the public `reachesTools` field in catalogs.

A CodeMode entry without a declaration keeps the existing all-tools behavior.
A declared list narrows only nested ToolProgram admission. It does not grant
permissions, activate a tool, bypass approvals, or override session and live
tool revocation. Hidden and model-only tools remain unavailable. Nested programs inherit the intersection of their own and ancestor limits.
Names match exactly, with at most 256 names of 200 bytes each. This native
restriction is separate from input-dependent discovery hints in TypeScript Pi.

### Input-dependent discovery

`register_reaches_tools` is an optional callback for top-level native tools.
The user grants the exact library and tool in `plugin-discovery.json`, with
the same `[ { "plugin": "/absolute/plugin.dylib", "tool": "example" } ]`
shape as the separate loadout policy. The tool must also declare its static
`x-rpi-reaches-tools` scope. CodeMode keeps its own on-demand wait mechanism.

The callback receives `toolName` and `input` after argument preparation and
approval. Return `{"action":"replace","value":["mcp__docs__read"]}` to wait for
matching pending namespaces, `"all"` as the value to wait for all eligible
namespaces or `[]` to skip waiting. A word may contain a namespace name or
alias. Up to 256 nonempty words of 200 bytes each share a five-second deadline.

These hints only select discovery work. The original static limits still apply
to catalog and execution. Only direct tools from a matching publication may
join the invocation. Program code receives no pending list or wait handle.
An unavailable, expired or timed-out publication contributes no new capability.
Test with `scripts/native-discovery-hints-smoke.py` and paths to the CLI,
plugin-stub and live MCP adapter.

## Pending namespaces

Before asynchronous discovery, call `register_pending_namespace(api, &namespace)`
and keep the returned `generation` with that attempt. Publish the tools as one
live batch with the same `namespace` metadata and names of the form
`<namespace>__<tool>`. Then call
`settle_pending_namespace(api, name, generation, "ready", None)`. Use `"failed"`
on errors or cancellation. The host discards diagnostic text. A second settlement,
a missing generation or a stale attempt fails. The registration action
`get_pending_namespaces` returns that registration's connecting entries only.
Actions 36 through 38 are optional and keep the existing C ABI layout.

A top-level CodeMode invocation following the live registry can see other
publishers' pending namespaces from the same session in ToolProgram `list`.
Only namespaces still missing from its initial catalog qualify. Explicit selections,
exact resource profiles, nested programs and restricted name lists stay fixed.
Listings omit instructions. `describe_namespace` resolves an unambiguous name or
alias against the effective catalog and returns the full namespace on demand.

`wait_namespace` takes `name`, `generation` and `timeoutMs` (1 to 5000, default
2000). The status is `ready`, `failed`, `retired` or `timeout`. A successful wait
can add default-active direct or CodeMode children to this invocation. The host
matches the original owner and publication tokens against current selection,
keeps the original binding of any existing name and rechecks admission on start.
The same execution journal, image processing, validation, approval and cancellation
apply. Waiting never starts a child. Refresh `list` after a successful wait.

## Plugin usage records

Use `rpi_plugin_sdk::UsageRecord` with `.append(api)` or call the existing
`rpi_plugin_sdk::append_usage` helper. Both send the same optional action 39.
To enable metering, list canonical absolute library paths
in the user agent directory's `plugin-usage.json`. For example, a single
metering plugin uses `["/opt/rpi/plugins/libmeter.so"]`. The host adds the
plugin filename and records an independent `adjustment` against the current
lane, its current leaf when present and any open operation. The request cannot
supply an entry ID or claim a different plugin. The record never enters the
model prompt. Only report work not already accounted for by the host.

The host adds the current tool call ID to adjustment details when the callback
has an authenticated invocation. Nested ToolProgram adjustments also identify
`parentToolCallId`, `rootToolCallId` and `rootToolName`. A plugin cannot supply
these identity fields. Registration-level adjustments outside a tool omit them.
`scripts/native-usage-smoke.py` accepts an optional `--codemode` library to
exercise both invocation paths and check the stored branch association.

Supply `kind` (1–64 bytes), a complete `Usage`, and optional `provider`, `model`
and `note` strings of at most 1024 bytes each. Counters are nonnegative and
limited to `u32::MAX`. Reasoning tokens and one-hour writes are subsets of
output and cache writes. Costs must be finite and nonnegative. Do not retry
an uncertain write automatically.

## message_end replacement

A trusted plugin can use `register_message_end` to request edits to unsigned
text in a new assistant message or tool result. The user must list the absolute
library path in `plugin-generated-edits.json` in the agent directory. Supply an
array of at most 32 unique paths. A missing or invalid file disables the editor.
Reload after removing a path to revoke it. Input, settlement and tool outcome
grants do not confer this permission. Ordinary `MessageEnd` event subscribers remain read-only. The editable hook is
kept on a separate host action and cannot be enabled by event registration. An authorized editor receives `{kind:"message_end", message:<AgentMessage>}`.
Return `{}` to keep the current message or `{"action":"replace","value":<AgentMessage>}`
with the edited text. Each handler sees the preceding accepted edit. Invalid
edits are discarded and the original operation continues. Cancellation drops
late replies. Existing input entries and injected messages keep their own
persistence and delivery rules.

To edit new user and custom messages, register `register_message_end_input`
and grant the absolute plugin library path in a separate JSON array in
`plugin-input-edits.json`. A generated-message hook or a pre-settlement
grant cannot enable input access. The callback receives `kind: "message_end"`
with `input: true` before admission. It can edit nonempty unsigned text in place.
The normal input policy still checks the edited user prompt. Reserved notices,
images and non-text blocks keep their identity. Inputs larger than the hook
frame budget bypass editing. Queued messages retain the accepted edit and
entry ID across delivery and recovery. Revoking access affects future inputs.

The role, block order, tool calls and arguments, provider signatures, result
identity, details, usage, status and other metadata must remain unchanged.
The loop uses the accepted message for `message_end`, turn history, the next
request and the session journal. Streaming deltas, `after_response` and
`tool_execution_end` still expose the original values. This hook cannot redact
data already sent to a stream consumer. Run `scripts/native-message-end-smoke.py`
with the CLI and plugin-stub library paths to check both edits and rejection.

## agent_before_settle

`register_agent_before_settle` uses the optional execution-hook ABI. A user can
grant access with `plugin-before-settle.json` in the agent directory. The file
contains a JSON array of up to 32 distinct absolute plugin library paths. This
grant allows reading projected context, appending custom entries and requesting
one additional model continuation in a run. Only grant it to trusted libraries.
Remove a path and reload resources to revoke access. Project settings and
existing tool, event and command grants never enable this hook.

For more than one continuation, authorize the same library in the user file
`plugin-continuations.json`. Each entry specifies a positive total per run.

```json
[{"plugin":"/absolute/path/to/library.so","maxContinuations":3}]
```

`continuationsUsed` counts all accepted continuations in the run, including
those requested by other handlers. `maxContinuations` is specific to the
current registration. Limits do not add together. Once its limit is reached,
a handler cannot request another turn or replace a pending continuation's
entries while keeping that request active. It can still cancel a continuation.
Removing the additional grant and reloading restores the one-continuation
limit. The additional grant alone never enables a callback.

The callback runs after the attempt's messages are durable and normal retries
have ended. Each callback receives the current `entries`, `continue`, `outcome`
and `context` preview. The preview includes source entry IDs and types, context
messages, the default provider projection, pending messages and `canContinue`.
An empty response object preserves earlier decisions. A replacement can supply
either field or both. The next handler sees the updated preview.

```json
{"action":"replace","value":{"entries":[{"type":"custom","customType":"example.state","data":{"step":2}},{"type":"custom_message","customType":"example.review","display":true,"content":"Check the remaining item."}],"continue":true}}
```

A patch accepts up to 32 drafts. The basic grant allows `custom` and
`custom_message` drafts with plain strings or unsigned text blocks. The host
assigns identities and timestamps. An invalid draft rejects that handler's
entire patch. Host-reserved types are protected.

To enable additional drafts, add the same library path to a second array in
`plugin-context-drafts.json`. This grant alone does not enable callbacks. The
handler sees `contextDrafts: true` only when both grants match its registration.

- `custom_message` may then include validated inline PNG and JPEG blocks.
- `context_edit` takes `targetId` and `replacement`. A replacement object
  contains `content` with plain text or unsigned text blocks. `null` omits an
  eligible message from model context. The target must be on the active branch
  since its latest compaction. Signed content, tool calls and reserved host
  notices are protected. A tool result may have its text replaced but cannot be
  omitted alone. The latest edit wins. The source transcript stays intact.
- `compaction` takes a validated `summary`, `firstKeptEntryId` and optional
  `details`. Use `null` for no retained tail. A retained range cannot begin
  with an orphan tool result. The host calculates the context size. Meter
  independent usage through `append_usage` with its own grant.

Context edits use a host-reserved append-only entry. A host predating this
feature will ignore the projection and see the original text. Do not use
context edits as data deletion or secret removal. Revocation prevents new
edits and keeps accepted branch history intact.

Valid drafts are appended in order. Storage failure stops the operation and can
leave an already committed prefix. A continuation requires runnable context,
a completed assistant response and remaining turn budget. Cancellation,
StopRound, tool termination and suspended operations cannot trigger a new
provider request. A continuation may execute normal tools and produce further
turns under the existing run budget. Run `scripts/native-before-settle-smoke.py`
with paths to the CLI and plugin-stub library for the grant and revocation test.

## session_compact_failed

`session_compact_failed` observes manual, threshold and overflow failures.
The event carries `runId`, `sessionId`, `lane`, `reason`, `aborted`, `willRetry`
and `fromExtension`. Non-abort failures include `errorMessage` capped at 4096
characters. Provider aborts are recognized even when the run token is still
active. A rejected custom summary sets `fromExtension`. Successful and declined
compactions produce no failure event. Observer decisions are ignored.

Manual and threshold paths set `willRetry` to false. With compaction enabled,
a same-model context capacity error or a length stop below the requested
output limit may trigger one `overflow` compaction and continuation per run.
Only the terminal attempt is omitted from the summary input. Its transcript
entry stays durable. The next provider request uses the committed summary
and retained history, including any completed tool batch. A completed response
reporting input above the window can trigger compaction without continuation.

No overflow retry runs on cancellation, StopRound, a terminal tool-call block,
a resumed tool batch, an invalid summary or a changed branch. Repeated overflow
reports `willRetry: false`. The host detects common provider error messages,
so unrecognized formats may still require manual compaction. Test with
`scripts/native-overflow-smoke.py` and the CLI and plugin-stub library paths.

## Effective settings and capabilities

With the SDK's `json` feature, `get_settings(api)` returns the active model,
thinking level, tools, effective compaction settings, project resource and
startup approval state, and session mode flags. The response omits raw CLI
flags, provider credentials, headers, endpoints and storage directories.
`get_capabilities(api)` reports the supported action IDs, model modalities and
limits, and the current registration's `execGranted` and `appendUsageGranted`.
Action availability alone grants no access. Older hosts return status 2 for
unknown action IDs.

## Host exec

`rpi_plugin_sdk::exec` requires an explicit grant in `plugin-exec.json` in the
user agent directory. Use canonical absolute paths for both the loaded plugin
and the executable. The action accepts the same absolute executable path.

```json
[{"plugin":"/opt/rpi/plugins/libexample.so","commands":["/usr/bin/printf"]}]
```

The host passes an argument vector directly to the program, without shell
interpolation or inherited process environment. The working directory defaults
to the workspace. Relative paths resolve inside it. The host checks the resolved
directory again after the Bash tool policy and approval gate. Windows requires
an `.exe`. Granting an interpreter or a general-purpose tool can allow arbitrary
commands. A cwd restriction does not sandbox filesystem access. Only install
trusted native libraries and protect the authorized executable paths.

Requests accept at most 128 arguments of 4096 bytes each. Execution has a
30-second default deadline, up to 120 seconds. Each output stream has a 1 MiB
limit. Cancellation and overflow terminate the child through the normal host
process cleanup path. Nonzero exits return `stdout`, `stderr`, `code`,
`exitCode` and `killed`. Timeouts and cancellation report errors. Effects of a
started command can survive failure.

Both permission files are user-only regular files of at most 64 KiB with up to
128 grants. Reload resources to apply changes or revoke a grant. A malformed
policy leaves its channel disabled in the new generation. Exact and shared
Host sessions do not activate these grants. The SDK keeps the existing C ABI
layout. The new actions use IDs 39 through 42.

## Provider cache controls

The user agent directory's `settings.json` accepts `cacheRetention` with a
value of `none`, `short` or `long`. The default is `short`. A new CLI session
reads this preference when constructing its stream options. The read-only
settings action exposes the normalized value. The provider request event uses
the same lowercase spelling. The streaming plugin request envelope keeps
`None`, `Short` and `Long` for older SDKs. The new SDK accepts both forms.

`get_capabilities` includes `provider.supportedThinkingLevels` and a bounded
`provider.cache` object. It describes the host's generic protocol behavior
under the current preference. Custom transports manage their own wire behavior.
`provider.nativeRegistration` is null unless a live registration matches the
provider ID. It reports `streaming`, the `declaredModels` count and whether an
OAuth handler is registered. Registration alone does not prove the active
transport path when a built-in provider has the same ID. The query never
returns raw compatibility blobs, credentials or endpoint URLs.

- On OpenAI Responses, a session key is enabled by default. Long retention
  requests `24h` unless model `compat.supportsLongCacheRetention` is false.
  With `compat.supportsExplicitPromptCacheMode` enabled, long retention uses
  `prompt_cache_options.ttl` of `30m` and disabled retention requests explicit
  mode without a key.
- OpenAI Completions uses automatic session keys for the first-party HTTPS
  origin and for compatible models explicitly supporting long retention when
  requested. Set `compat.promptCacheKeyMode` to `enabled`, `disabled` or `auto`
  on Completions or Responses to control key emission. Keys are limited to
  64 Unicode scalar values. `none` suppresses keys and retention fields.
- Anthropic Messages uses the existing ephemeral cache controls. Long retention
  requests `1h` when supported. `none` suppresses cache markers.

These preferences control request hints. A remote service determines actual
retention and cache hits. `scripts/native-cache-controls-smoke.py` checks the
read-only plugin projection and the outbound shapes with three loopback APIs.
