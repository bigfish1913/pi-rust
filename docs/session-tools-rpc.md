# Session tools over JSONL RPC

A trusted controller can invoke one active tool without a model turn or a transcript entry. Check `ready.sessionToolsVersion == 1` and the four entries in `supportedCommands`. The controller owns caller authorization, confirmation, session binding and timeouts. Keep this transport private. Tools run with the session's privileges and may perform external actions.

The catalog excludes the host search helper, CodeMode entry, and live tools with deferred or CodeMode exposure. IDs are scoped to the connection, session and concrete tool binding. Replacing a binding can change its ID even when the JSON schema is identical. Refresh the catalog and obtain a new confirmation after a change. Rejected calls are never retried automatically.

1. Send `list_session_tools` with an `id` and `names`, an array of 1 to 32 candidate names. The response data includes `tools` and `truncated`. Each active match has `name`, `description`, `parameters` and an opaque `schemaId`. Tools that declare structured output also have `outputSchema`. Entries beyond the 56 KiB budget are skipped.
2. Send `call_session_tool` with an `id`, a fresh UUID `callId`, `name`, the matching `schemaId` and an `arguments` object up to 16 KiB. A previously admitted ID is rejected for this connection. The session must be idle. Active registration and schema are checked under the session lease. Normal argument validation, approval and result hooks apply. Continue servicing approval and external-tool requests while waiting.
3. The final response carries `callId`, `isError`, `text` and `truncated`. Text is limited to 8 KiB. Omitting image content also sets `truncated`. Treat a lost reply as an uncertain outcome.
4. Send `cancel_session_tool` on the same connection with its own `id` and the original `callId`. `requested` reports whether a matching outstanding call was signalled. The original call returns `callId` and `cancelled:true` if cancellation wins. Cancellation is cooperative and cannot undo completed effects. Closing the connection also signals cancellation.

Each command uses the normal RPC response envelope. The `id` correlates a single command and `callId` identifies the invocation across commands. A controller should await the final response before reusing the session. While a direct call is pending, the host rejects prompts (including `steer` and `followUp`), resume, compaction and package command invocation. Cancelling the call does not release the lane until cleanup finishes.

## Lost responses

If `supportedCommands` includes `get_session_tool_call`, submit a new command `id` and the original `callId` on the same session connection. The `state` is `pending`, `settled` with the original `result`, `unknown` for a lost outcome, or `notFound`. Only the latest 32 invocation records retain results. A separate set rejects reuse of all admitted UUIDs on the connection. At 4096 unique admissions the connection refuses new invocations. Neither table survives reconnect. An absent result is never proof that execution did not occur. Do not resend a write on an uncertain outcome.

A successful in-process session switch invalidates the catalog IDs and cached results from the previous binding. This also applies when returning to the same durable session. Earlier call IDs remain consumed for the lifetime of the connection. A rejected switch preserves the current catalog and receipts.
