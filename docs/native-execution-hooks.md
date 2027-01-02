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

The ten-second chain deadline includes waiting for one of 32 process-wide worker slots.
Queued callbacks can be cancelled. The chain has a 4 MiB serialized input limit per step,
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

On Windows, a canonical drive or UNC path may use its ordinary spelling
(`C:\plugins\meter.dll` or `\\server\share\meter.dll`) or its verbatim spelling
(`\\?\C:\plugins\meter.dll` or `\\?\UNC\server\share\meter.dll`). Use the
same case and backslashes as the loaded path and escape backslashes in JSON.
Two spellings of the same path and tool count as a duplicate. The host compares
these paths against the loaded registration without opening the policy path
or resolving aliases.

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

## Exposure and namespaces

Static and single live registrations use `x-rpi-exposure` and `x-rpi-namespace`
in the parameter schema. The host removes both keys before sending schemas to
providers. A single live update that omits exposure keeps the previous mode.
Batch definitions set `exposure` and `namespace` at the top level. An embedded
`x-rpi-exposure` in batch parameters rejects the whole batch.

Static and single live registrations accept a boolean `x-rpi-default-active`
(default `true`). A single live update that omits it keeps the previous value.
Live batches use `defaultActive` on the definition. A dormant tool remains in the
registry. Explicit `--tools`, user `defaultTools` or an active tool selection can
opt it in. Exclusions, hidden exposure, resource policies and approvals still
apply. The provider input schema omits this preference.

| Exposure | Initial model declaration | Execution when active |
| --- | --- | --- |
| `direct` (default) | Yes | Model, nested tools and eligible Session Tools |
| `model-only` | Yes | Top-level model call only |
| `deferred` | No | After a successful `tool_search` in the same run |
| `codemode` | No | Child of a host-recognized top-level CodeMode entry |
| `hidden` | No | Cannot be activated or called |

`get_available_tools` and the extended active-tools action return a `loadout`
with three arrays of names. `registered` includes all current registrations.
`callable` follows Pi's composition catalog and includes active direct tools
and all registered deferred and CodeMode tools. `declared` describes the
initial model request before discovery. The catalog grants no access. Real
calls still require an active binding, the appropriate entry point, current
registration, resource policy and approval. Session Tools exclude the CodeMode
entry and the model-only search helper.

`ToolLoadout::get_namespace(tool_name)` resolves a tool's group. A namespace
has a `name`, optional `aliases`, `description` and `instructions`. Catalogs
omit instructions. CodeMode can request them by name or alias through
`tools.describeNamespace(name)` for tools visible to that invocation.
Conflicting matches fail. The optional `namespace` filter on `tool_search`
accepts either the group name or an alias.

Run `python3 scripts/native-exposure-smoke.py <rpi> <plugin-stub> --codemode <codemode>`
to check static and live registrations with a local model fixture.

### Restricting nested tools

An orchestrator can restrict its ToolProgram calls by setting
`x-rpi-reaches-tools` in the static or single live parameter schema. For a
live batch use `reachesTools` on the definition. For example, an orchestrator
with `"reachesTools": ["read", "grep"]` can request those two tools by exact,
case-sensitive name. Namespaces, aliases and patterns do not expand the set.

Use up to 256 distinct nonblank names of at most 200 UTF-8 bytes each. Control
characters and surrounding whitespace are invalid. `[]` excludes all children.
`"all"` adds no restriction. A new registration without a declaration keeps
its existing behavior. A single live schema update that omits the declaration
preserves the current restriction. Invalid declarations reject registration
or the entire live batch.

Each nested invocation inherits its ancestors' restrictions. The resulting
intersection limits the active names, ToolProgram catalog, namespace lookup
and child admission. Existing activation, exposure, registration freshness
and approval checks still apply. A declared list cannot authorize a tool.
Controller catalogs report the declared `reachesTools` separately from model
parameters. The declaration does not restrict other top-level model calls or
sandbox native code. Older hosts may ignore it.

Static restrictions alone do not wait for pending registrations. The host
requires a separate grant for input-dependent discovery.

### Scheduling and prompt metadata

Set `x-rpi-execution-mode` in a static or single live tool's parameter schema,
or `executionMode` on a live batch definition. The values are `sequential`
and `parallel` (default). An update to a single live tool that omits the mode
keeps its existing schedule. A sequential call serializes the model's batch.
A per-tool hint cannot override a session-wide sequential policy.

The host reports `executionMode`, `promptSnippet` and `promptGuidelines` in
the metadata catalog. These are separate from provider input parameters.
A ToolProgram list includes nonempty guidelines only for tools visible to
that invocation. Namespace instructions still require an explicit lookup.

For each provider request the CLI builds its default tool descriptions and
rules from the tools declared on that request. A deferred tool contributes
hints only after discovery in the current run. The skill list requires a
visible `read` tool. Reload replaces the generated prompt and its resources
for subsequent runs. Explicit system prompts, appended text and project
instructions retain their original content. Request hooks still run afterward.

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

### Waiting for a live namespace

A plugin with live tool registration can announce an asynchronous discovery
attempt. Call these optional SDK helpers from the owning registration handle.

| Action | Helper | Result |
| --- | --- | --- |
| 36 | `register_pending_namespace(api, &namespace)` | A fresh `generation` and `connecting` status |
| 37 | `settle_pending_namespace(api, name, generation, status, None)` | One `ready` or `failed` settlement for that attempt |
| 38 | `get_pending_namespaces(api)` | Connecting entries owned by this registration |

Keep the generation with the attempt. Publish the tools through the existing
live registration API with matching namespace metadata and names of the form
`<namespace>__<tool>`, then settle as `ready`. Settle as `failed` on an error.
The host rejects duplicate, stale and foreign settlements and discards diagnostics.
The C ABI layout is unchanged. Older hosts return status 2 for unknown actions.
Rust callers matching `RuntimeActionId` exhaustively must handle the three new variants.

A recognized top-level CodeMode tool following the live registry can see
`pendingNamespaces` in its ToolProgram `list` response for namespaces missing
when the invocation started. Listings omit instructions, owner IDs and tokens.
Explicit selections, sealed or reviewed resources, child runs, nested programs
and CodeMode registrations with a restricted tool list keep a fixed catalog.

```json
{"op":"wait_namespace","name":"mcp__demo","generation":1,"timeoutMs":2000}
```

Use the canonical name and generation from the listing. The timeout is 1–5000 ms
and defaults to 2000 ms. All waits on the invocation share a five-second deadline
starting at the first wait. The response status is `ready`, `failed`, `retired`
or `timeout`. Cancellation stops the wait. A reconnect requires a new invocation.

After `ready`, refresh `list` and use `describe_namespace` for an unambiguous
name or alias. Waiting starts no tool. Only active, default-enabled direct or
CodeMode tools with matching owner and publication tokens may join the current
invocation. Existing names keep their original bindings. Normal validation,
approval, execution checkpoints, image handling and cancellation still apply.

### Input-dependent discovery for native tools

A plugin can register one `register_reaches_tools` callback to identify
connections needed by its own top-level tools. The user must grant each tool
separately in `plugin-discovery.json` in the user agent directory. Use at most
32 unique pairs of an absolute library path and an exact tool name.

```json
[{"plugin":"/absolute/path/to/runner.so","tool":"runner"}]
```

The tool must declare its static reachability and follow the live registry.
Explicit selections and nested programs keep their initial catalogs. CodeMode
continues to use `wait_namespace` separately. Removing a grant and reloading
revokes the callback for subsequent invocations.

After approval and the execution checkpoint, the callback receives `kind`
(`reaches_tools`), `toolName` and the prepared `input`. It receives no pending
list, registration IDs or wait handle. Return `{}` to skip waiting or return a
replacement such as the following.

```json
{"action":"replace","value":["demo","mcp__docs__lookup"]}
```

Use exact namespace names, aliases or canonical names such as
`mcp__demo__echo`. An array can contain up to 256 nonempty strings of at most
200 UTF-8 bytes each. `[]` skips waiting. The string `"all"` selects every
eligible connection. Invalid responses fail the tool call. The host captures
connecting generations before calling the plugin. Matching connections share a
five-second deadline. A failed, retired or timed-out connection adds nothing.

Only active, default-enabled direct tools within the original reachability
scope can join the current invocation. A hint starts no tool. Child execution
still checks session binding, current registrations, selection and approval.

### Projecting declarations for one model request

`register_prepare_loadout` lets a declared tool propose a description or
omit declarations from an outgoing model request. In the standalone CLI,
grant the exact library and tool in the user agent directory's
`plugin-loadout.json`.

```json
[{"plugin":"/opt/rpi/plugins/libreview.so","tool":"review"}]
```

Use up to 32 unique pairs of canonical absolute paths and tool names.
The policy is independent of `plugin-discovery.json`. Remove a grant and
reload resources to revoke it. Shared Host sessions, sealed resources and
independent child runs do not activate these projections.

Only grant trusted libraries. The callback can inspect schemas and metadata
for the registered catalog, including inactive and hidden tools. It can also
change the presentation of other declared tools. It receives `kind`, `toolName`
and three ordered lists with the original descriptions.

* `declared` contains the tools declared for this request before projection.
* `callable` contains eligible children of the granted tool within the run's
  current exposure and reachability restrictions. Normal approval still applies.
* `registered` contains the session's current registrations. Entries include
  exposure, namespace summaries and prompt guidelines. Namespace instructions,
  registration handles and conversation messages are omitted.

A recognized CodeMode entry following the registry without a restricted name
list can also receive `pendingNamespaces` for connecting groups. Return `{}`
for no changes or a replacement such as the following.

```json
{"action":"replace","value":{"descriptions":{"review":"Check the current changes."},"hiddenDeclarations":["read"]}}
```

Descriptions must be nonblank and at most 8192 UTF-8 bytes. Unknown targets,
unknown fields and invalid descriptions discard the entire handler response.
Later descriptions take precedence and hidden names accumulate. The host
ignores stale responses after cancellation, session switch or registry change.

The native hook runs per model request after system prompt generation. A hidden
tool can still appear in the system prompt and remains callable under its
existing permissions. To disable a tool, change the selection or access policy.
The projection leaves schemas, history and the active registry unchanged.
`scripts/native-loadout-smoke.py` checks the actual model request and calls an
omitted tool through the Session Tools API.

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
registration before projecting. Calls recorded upstream and injected messages
receive no local presentation. The provider schema, durable messages and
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
16 KiB. Clients should display text literally and keep original results and
errors accessible. These display blocks cannot trigger client actions.

Rust consumers can opt into `ExecutionReceiver::recv_with_presentation` and
`try_recv_with_presentation` to receive the event and its optional metadata.
The original receiver methods and `ExecutionEvent` variants are unchanged.

## Provider cache controls

The user agent directory's `settings.json` accepts `cacheRetention` with a
value of `none`, `short` or `long`. The default is `short`. A new CLI session
reads this preference when constructing its stream options. The read-only
settings action exposes the normalized value. The provider request event uses
the same lowercase spelling. The streaming plugin request envelope keeps
`None`, `Short` and `Long` for older SDKs. The new SDK accepts both forms.

The JSON SDK helpers `get_settings` and `get_capabilities` use read-only
runtime actions 40 and 41. Call them on a live plugin registration or an
authenticated top-level invocation. Child invocations and retired handles are
rejected. Older hosts return unsupported status 2. Neither action grants any
new write or execution authority.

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

On these two OpenAI-compatible protocols the session policy owns
`prompt_cache_key`, `prompt_cache_retention` and `prompt_cache_options`.
They override any values for those fields in the model's sampling parameters.

These preferences control request hints. A remote service determines actual
retention and cache hits. `scripts/native-cache-controls-smoke.py` checks the
read-only plugin projection and the outbound shapes with three loopback APIs.

## Context overflow recovery

The host classifies explicit provider capacity errors and compatible `length`
or silent context overflow responses separately from rate limits, quota and
extension policy failures. When compaction is enabled and the completed
assistant has no pending tool calls, the host persists the failed assistant
attempt, writes one durable compaction entry, rebuilds the branch context and
retries the provider request once. The failed response is excluded from the
retry context. A second overflow ends the run without another retry.

The recovery is bound to the current session generation and leaf. A reload,
cancellation, concurrent write or durable validation failure stops recovery.
Tool batches are never replayed by this path. A response with unfinished tool
calls is left to the ordinary failure and recovery machinery. `none` or a
non-capacity provider error does not trigger this recovery.

## Generated message editors

`register_message_end` requests permission to read newly generated assistant
messages and tool results and replace their unsigned text. In the standalone
CLI, put up to 32 unique canonical absolute library paths in the user agent
directory's `plugin-generated-edits.json`, for example
`["/opt/rpi/plugins/libreview.so"]`. Missing or invalid grants disable this
editor. Remove a path and reload resources to revoke it. Shared Host and sealed
resource sessions do not activate these grants. Input editing, tool outcomes,
settlement and read-only `MessageEnd` subscriptions grant no output editing.

The internal `message_end_edit` hook delivers `{"kind":"message_end","message":…}`
once per finalized message in registration order. Return `{}` to keep it or
`{"action":"replace","value":…}` with the complete replacement message.
Each editor sees earlier valid edits. Only the text of unsigned text blocks
can change. Signatures, tool calls, result identity, errors, block order,
structured data and accounting are protected. A rejected edit leaves the last
accepted value intact. Cancellation or a stale registration discards the edit.

Streaming deltas, provider responses and tool execution events retain the
original data. `MessageEnd`, subsequent requests and session history use the
accepted text. Treat this as permission to read sensitive output and change
future model input. It cannot redact data already observed during streaming.
`scripts/native-message-end-smoke.py` checks this contract with the real CLI.

## Input message editors

A plugin may register `message_end_input` with
`register_message_end_input`. The callback is inactive until the user grants
the plugin in `plugin-input-edits.json`.

The host invokes the callback once for a new user message or ordinary custom
message, before queue or durable admission. The event contains `kind:
"message_end"`, `input: true`, `sessionId`, `lane`, and the complete `message`
object. A replacement must preserve the message envelope and every content
block except the text of an unsigned text block. Plain user text may be
replaced with another non-empty string. Images, tool calls, signatures,
identities, timestamps and custom data remain host-owned.

The host validates the replacement against the previously accepted message.
The admitted value is persisted and reused by queue delivery and recovery, so
the editor is not invoked a second time for the same input.
Internal `rpi.*` custom messages are excluded. The grant is bound to the
current plugin generation and session context.

## Plugin usage records

Use `rpi_plugin_sdk::UsageRecord::append` or `append_usage` for work outside
normal model accounting. Both use action 39. Older hosts return status 2.
Check `get_capabilities` for `appendUsageGranted` before submitting. Each
accepted call adds a new record. Never retry an uncertain write automatically.

In the standalone CLI, put a JSON array of up to 128 unique canonical absolute
library paths in the user agent directory's `plugin-usage.json`, for example
`["/opt/rpi/plugins/libmeter.so"]`. Reload resources after changing grants.
Other plugin permissions and project settings confer no metering access.

Supply `kind` (1–64 bytes), a complete `usage` breakdown and optional
`provider`, `model` and `note` strings (up to 1024 bytes each). The host
requires nonnegative counts up to `u32::MAX` and finite nonnegative costs.
Reasoning and one-hour cache writes cannot exceed output and cache writes,
respectively. The host stamps the plugin filename and, for authenticated
invocations, `toolCallId` in the recorded details. Nested ToolProgram calls add
`parentToolCallId`, `rootToolCallId` and `rootToolName`. The bridge rejects
caller-supplied identity fields and independent child invocations.

The host records an `adjustment` on the current lane, linked to its current
leaf and open operation when present. It contributes to session `get_stats`
without creating a message or sending accounting metadata to the model.
`scripts/native-usage-smoke.py` checks direct calls and accepts `--codemode`
for a nested call through a local CodeMode library.

## Pre-settlement drafts

`register_agent_before_settle` registers an optional `agent_before_settle`
callback using the existing execution hook ABI. This grant exposes the
projected conversation and pending messages to the library. It also permits
appending custom data, adding text to model context and requesting one
continuation per run by default. Each continuation can incur model charges
and run tools under the normal permission and budget checks.

Only grant trusted libraries. In the standalone CLI, put up to 32 unique
canonical absolute library paths in `plugin-before-settle.json` in the user
agent directory, for example `["/opt/rpi/plugins/libreview.so"]`. Remove a
path and reload resources to revoke access. No other grant or project setting
activates the hook. Shared Host sessions, sealed resource sets and independent
child runs do not activate it.

After retries and assistant persistence, the host passes `sessionId`, `lane`,
`runId`, `outcome`, `entries`, `continue` and a `context` preview in registration
order. `context` contains `contextEntries` with source IDs, `contextMessages`,
`llmMessages` using the default converter, `pendingMessages` and `canContinue`.
Each handler sees the projected effects of earlier accepted patches. Return
`{}` to keep them, or replace the draft list and/or the continuation flag.

```json
{"action":"replace","value":{"entries":[{"type":"custom","customType":"review.state","data":{"checked":true}},{"type":"custom_message","customType":"review.next","display":true,"content":"Check remaining items."}],"continue":true}}
```

The host assigns IDs and timestamps. The basic grant accepts up to 32 `custom` or
`custom_message` drafts. Messages contain nonblank strings or up to 32 unsigned
text blocks. An invalid draft rejects that handler's entire patch. Host notices
are reserved. Drafts are validated
before writing. A storage failure can leave a committed prefix. A branch change
or plugin replacement during the callback invalidates pending drafts.

Only a normally completed assistant turn with runnable new user context may
continue. A stop request, cancellation, exhausted turn budget, suspended run
or terminating tool batch prevents continuation. The local CLI contract test
is `scripts/native-before-settle-smoke.py`.

### Allowing more than one continuation

To authorize a library for additional continuations, also list its canonical
absolute path in `plugin-continuations.json` in the user agent directory.

```json
[{"plugin":"/opt/rpi/plugins/libreview.so","maxContinuations":3}]
```

This example allows up to three continuations after the original turn. The
number is a positive 32-bit unsigned integer. The policy accepts up to 32
unique paths. A malformed file or duplicate path discards the extra policy.
Removing the file and reloading resources restores the one-continuation limit.
This file alone cannot enable a callback or grant context editing.

`continuationsUsed` counts accepted continuations across all handlers in the
current run. `maxContinuations` is the current registration's ceiling. Limits
do not add together. A new run starts at zero. `context.canContinue` reflects
both the staged context and the current handler's remaining allowance.
An exhausted handler can still submit drafts for storage. It cannot request
another turn or replace a pending continuation's drafts while keeping that
request active. It can cancel an unprotected request with `"continue":false`.

Use a small limit for trusted libraries. A continuation can itself involve
multiple model requests and tool calls. `RPI_MAX_TURNS_PER_RUN` applies to the
whole run, including its continuations.

### Editing projected context and proposing summaries

Add the same absolute library path to `plugin-context-drafts.json` in the user
agent directory to enable advanced drafts. Both grants must match the same
loaded library. The callback receives `contextDrafts: true` only in that case.
Removing either grant and reloading resources disables future advanced writes.
A later basic handler can preview a batch containing an advanced draft. It
cannot replace that batch or change its continuation decision.

```json
{"action":"replace","value":{"entries":[{"type":"context_edit","targetId":"entry-id","replacement":{"content":"Shorter text"}}]}}
```

Use a `sourceEntry.id` from `context.contextEntries` on the current branch
after its last compaction. A replacement accepts unsigned text up to 64 KiB.
Set `replacement` to `null` to omit an eligible message. A tool result can
change text but must remain paired with its call. Tool calls, signed content,
images, deferred placeholders and host notices cannot be edited. Advanced
`custom_message` drafts can also add images that pass the RPC inline image checks.

```json
{"action":"replace","value":{"entries":[{"type":"compaction","summary":"The parser tests passed.","firstKeptEntryId":null}]}}
```

A null cut keeps no earlier messages. To keep a suffix, supply a visible
entry ID at a valid compaction cut. The host checks the summary, derives
`retainedTail` from the staged projection and estimates `tokensBefore`.
A draft cannot set `usage`. Report usage through the separate `plugin-usage.json`
grant. The host estimates edited context until a newer assistant response
provides a measurement.

Edits and summaries are appended to history. Revocation preserves earlier
writes. Raw history, other branches and older readers can still expose the
source messages. **Never use context edits to erase secrets.**
