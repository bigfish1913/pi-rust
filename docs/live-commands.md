# Live native slash commands

Trusted native plugins can add, update or withdraw slash commands while a CLI
session is running. The terminal, `/help`, plugin `ListCommands` and RPC
`get_commands` use the current catalog. The existing registration-time
`register_command` API and static command results are unchanged.

## Grant a prefix

Create `plugin-commands.json` in the user agent directory, normally
`~/.rpi/agent`. Use the canonical absolute path of each loaded library.
For example, a Todo plugin that publishes `/todo-0` can use this grant.

```json
[
  {"plugin":"/opt/rpi/plugins/librpi_todo.so","prefix":"todo-"}
]
```

The regular file can contain up to 128 grants in 64 KiB. Each plugin may hold
one nonoverlapping prefix. Prefixes begin with a lowercase ASCII letter, end
with `-`, and contain up to 32 lowercase letters, digits, hyphens or underscores.
The command needs at least one more character. Invalid policy disables the
live catalog for the new generation. User grants follow the installation path
across projects and upgrades. Protect that directory and install trusted native
code only. No wildcard, project-local, event or service permission authorizes
command publication. Exact resource profiles and shared Host sessions do not
activate this file.

Use `/reload` or restart after changing permissions. Plugin publications and
withdrawals take effect without reloading. The editor refreshes its completion
list on the next render tick. Command submission resolves the current binding.
Previously published names remain local in the terminal after withdrawal so
old command arguments cannot fall through to the model in that CLI binding.

## Plugin SDK

Use `rpi_plugin_sdk::live_commands`. During registration call
`register_handler(api, handler)` once and keep its private key with that
instance's `PluginApi`. Use `string_handler!` for the shared callback. Older
hosts return `UNAVAILABLE`. Registration only declares a callback. Publication
requires a committed session and a matching grant. Publish from a session
event, command, or registration worker after startup.

```rust
let definition = serde_json::json!({
    "name": "todo-0",
    "description": "Show Todo #0 (pending)",
    "arguments": ["show", "status"],
    "data": 0
});
let token = live_commands::register_command_live(api, key, &definition)?;
```

| SDK helper | Effect |
| --- | --- |
| `register_command_live` | Add a new name and receive its token. |
| `update_command_live` | Replace a definition under its original name and rotate the token. |
| `unregister_command_live` | Retire one owned token. |
| `replace_live_commands` | Apply a set of removals and additions in one transaction. Returns new tokens in input order. |
| `sync_live_commands` | Reconcile a registration's entire set, preserving unchanged definitions and tokens. An empty set withdraws all. |

The JSON helpers use the SDK's default `json` feature. The raw `edit` helper
accepts a JSON object with optional `remove` (token array), `commands`
(definition array), `update` and `sync` flags. `update` requires one removal and
one addition of the same name. `sync` accepts only the desired definitions.
The host validates the whole edit before publishing. A conflicting name,
invalid token, unauthorized prefix or quota failure leaves the catalog intact.

- Supply bare command names of up to 96 bytes using the prefix alphabet.
  Built-ins, their aliases, static commands, argument suggesters and prompt
  templates are reserved. `skill:` is outside the allowed alphabet.
- `description` and each of up to 32 literal argument candidates are nonblank,
  free of control characters and limited to 512 UTF-8 bytes. `data` is optional
  callback-only JSON. Keep private text out of visible metadata.
- Limits are 128 active commands, 16 KiB of definition fields per command,
  256 KiB aggregate and 256 KiB per edit. A CLI binding remembers at most
  4096 distinct published names across reloads.
- The callback receives `command` with a leading slash, the argument string
  `args`, `liveCommandId`, `sessionId`, the registered `data` and its original
  opaque registration handle. The host limits arguments to 64 KiB and the JSON
  reply to 256 KiB. Normal message, selector, editor and input replies work.
  Dialog continuations keep the original command binding. Keep synchronous
  handlers short. A callback already admitted may finish after withdrawal.
- Rebuild the catalog after session changes. Old references cannot invoke a
  replacement, even if the new command uses the same name. The library stays
  mapped through the callback and its registered string deallocator.

## RPC

Dynamic entries include `liveCommandId` (an opaque string) and `arguments`.
Pass the ID from `get_commands` back when executing a previously selected row.
A stale ID fails before the handler runs. Name-only calls resolve whatever is
current at admission. IDs are local to the running process and convey no
publication rights. Refresh the catalog after reconnecting.

```json
{"type":"execute_command","id":"request-1","command":"todo-0","liveCommandId":"42","args":"status"}
```

For an end-to-end check, build the companion Todo command preview and set
`RPI_LIVE_COMMAND_TODO` to the library's absolute path when running
`cargo test -p rpi-cli --lib live_todo_command_surfaces -- --nocapture`.
