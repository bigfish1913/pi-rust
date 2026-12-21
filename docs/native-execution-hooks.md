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
| `before_compact` | `lane`, `runId`, `reason`, `customInstructions` | Guard manual compaction. |
| `before_provider_request` | `provider`, `model`, `messageCount`, `tools` (names) | Reject a chat request before dispatch. |

Return `{}` or `{"action":"continue"}` to allow the next callback,
`{"action":"replace","value":...}` to update the next callback's input,
`{"action":"block","reason":"..."}` to stop, or
`{"action":"handled","value":"output"}` to finish a user shell request.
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
