# Native plugin services

A trusted native plugin can request one JSON reply from another plugin in the
same CLI session. A client declares the service name and protocol version at
registration. The user grants that specific client access to one provider.
The host supplies caller identity and a session ID. Event subscriptions and
service grants are independent.

## User permission

Place `plugin-services.json` in the user agent directory, normally
`~/.rpi/agent`. Substitute the canonical absolute paths of the loaded libraries.

```json
[
  {
    "from": "/opt/rpi/plugins/librpi_workflow.so",
    "to": "/opt/rpi/plugins/librpi_todo.so",
    "service": "todo.create",
    "version": 1
  }
]
```

This grant lets the Workflow plugin ask Todo to create tasks. Treat it as a
write permission. It applies to all CLI projects using that agent home and
those install paths, including future binaries installed at those paths.
Protect the directories. Native plugins run inside the process with the user's
privileges. A service executes with the provider's registration context. It
has no model tool schema, tool permission prompt or implicit tool grants.
Do not expose a generic service dispatcher to model inputs. Continue using
the ordinary tool pipeline for model steps and tool approvals.

The file must be a regular file of at most 64 KiB containing up to 128 grants.
There are no wildcards or project-level grants. Matching uses the exact
positive `u32` version. Duplicate client/name/version routes, self routes,
unknown fields and malformed entries invalidate the entire service file.
Missing plugins or mismatched declarations leave that route unavailable.
Shared Host and exact-resource sessions do not activate the file.

Restart or run `/reload` after edits. Removing a route and successfully
reloading revokes it. Invalid policy leaves the replacement generation
unconnected and emits a warning. A reload rejected before swapping registries
keeps the prior generation. An admitted call may finish after withdrawal.

## SDK

Use `rpi_plugin_sdk::plugin_services`. Three optional ABI slots follow the
native event slots. Older hosts return `UNAVAILABLE` through the SDK helpers.
Each registration can declare up to 32 bindings. Names and request IDs are
1–96 ASCII bytes with dot-separated nonempty segments containing letters,
digits, hyphens or underscores.

```rust
// In the provider's registration callback
let provider = plugin_services::provide(api, "todo.create", 1, create)?;

// In the client's registration callback
let client = plugin_services::require(api, "todo.create", 1)?;

// Later, on the client's command or worker thread
if plugin_services::available(api, client) {
    let reply = plugin_services::call(
        api, client, "review-37", r#"{"text":"Check release notes"}"#, 5000,
    )?;
}
```

Keep each token and API with its own registration. `available` checks a
single declared import without invoking the provider. `unregister(api, token)`
withdraws either kind of binding. Re-register during a subsequent load.

Implement the provider with `string_handler!`. Its `user_data` is its own
registration handle. The borrowed envelope contains `service`, `version`,
`sessionId`, `caller` (display name), `ownerId`, `requestId` and `input`.
Only `input` and `requestId` come from the client. Validate input, check the
session before acting and use conditional writes for branch-dependent state.
Return zero and one JSON value in the output slot. Keep callbacks thread-safe.
The host reclaims provider output with its originating deallocator and gives
the caller a separate host-owned copy.

## Deadlines and side effects

Calls block the requesting thread for up to the requested 1–30000 ms deadline.
The host runs provider callbacks on dedicated threads, with at most 16 active
workers per process. Direct nested service calls and calls from synchronous
tool invocation callbacks are rejected. Use a dedicated worker for long
operations. Input and reply JSON are each limited to 64 KiB.

The host reserves an ID before launching work. The key includes the caller
path, session ID, service name, version and request ID. The same ID cannot
be reused with changed input. Up to 4096 keys are retained across resource
reloads on one CLI binding. No eviction, automatic retry or result replay.
Restarting the process or opening an independent binding clears that protection.

| SDK status | Meaning |
| --- | --- |
| `UNAVAILABLE` | Unsupported host or inactive binding |
| `INVALID` | Invalid declaration, ID, timeout or input |
| `DENIED` | Missing route, wrong owner or forbidden invocation context |
| `BUSY` | Worker capacity, admission limit or direct recursive call |
| `DUPLICATE` | Request ID already reserved |
| `UNKNOWN` | Timed out or the registration or session changed after admission |
| `FAILED` | Worker launch, handler or reply validation failed |

A timeout stops waiting. Native code may still finish, and the worker keeps
the library mapped until its reply is reclaimed. For `DUPLICATE`, `UNKNOWN`
or `FAILED`, inspect durable state before considering a new request.
