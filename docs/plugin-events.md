# Native plugin events

Two trusted native plugins loaded by the same CLI session can exchange named
JSON events. No model request is involved. A sender declares a topic and a
receiver subscribes during `rpi_plugin_register`. The user chooses which
pairs can communicate. With no grants, no events are delivered.

## Grant a route

Create `plugin-events.json` under the user agent directory (normally
`~/.rpi/agent`). Use the canonical absolute paths of the loaded libraries.
For example, to share task counts from an event-enabled Todo build with an
event-enabled Run Stats build, use an array like this one with your paths.

```json
[
  {
    "from": "/opt/rpi/plugins/librpi_todo.so",
    "to": "/opt/rpi/plugins/librpi_run_stats.so",
    "topic": "todo.changed"
  }
]
```

The grant is directional and applies to every CLI session using that agent
home and those paths. Protect the files and directories. Replacing a library
at the same path retains the grant on the next load. Paths identify trusted
install locations, not binary digests. Project configuration, plugin display
names and wildcard patterns cannot grant access. This channel is disabled for
shared Host sessions and exact resource profiles. The file does not load or
enable plugins. Native plugins still run in process with the user's privileges.

Use `/reload` or restart after edits. Removing the file and successfully
reloading disconnects all routes. A malformed file disconnects the new
registration generation and produces a warning. A reload rejected before the
session swap leaves the original generation running. Each route needs a
matching active publisher and subscriber. Duplicate routes deliver once.
The regular JSON file is limited to 64 KiB and 128 routes.

## SDK

Use `rpi_plugin_sdk::plugin_events`. The SDK checks the size of the optional
vtable tail. Keep each token with its own registration's `PluginApi` and
handle `UNAVAILABLE` on older hosts. Declaring a binding grants no route.

```rust
// During sender registration, save the token with this instance.
let token = plugin_events::publisher(api, "todo.changed")?;
// Later, after the state change commits.
let queued = plugin_events::publish(api, token, r#"{"completed":1,"total":3}"#)?;
```

```rust
rpi_plugin_sdk::plugin_event_handler! {
    fn changed(input, owner) {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(input) else { return 1 };
        // Resolve the receiving instance by owner. Validate event["data"]
        // before using it. Copy any values needed after the callback.
        0
    }
}
// During receiver registration.
let subscription = plugin_events::subscribe(api, "todo.changed", changed)?;
// On withdrawal of this subscription.
plugin_events::unregister(api, subscription)?;
```

The callback receives the subscriber's original opaque `user_data` and a
borrowed UTF-8 envelope. The host sets `topic`, `publisher` (display name),
`ownerId` (publisher registration) and `sessionId`. Only `data` comes from the
sender. Custom events cannot emit or veto lifecycle events. The older
`dispatch_event` slot retains its legacy acknowledgement behavior.

Each instance can declare 32 bindings. A topic has 1–96 ASCII bytes with
nonempty dot-separated segments of letters, digits, `_` or `-`. The same
instance can declare a topic once per direction. `unregister` accepts either
kind of token. New declarations require another load.

## Delivery contract

- `publish` accepts one JSON value of at most 64 KiB and returns the number
  of recipients queued. Keep secrets out of the payload. A receipt does not
  confirm handling. No replay, disk queue or automatic retry is provided.
- A single worker drains up to 64 queued events in FIFO order for each
  connected session. Publication never waits for a handler. Keep callbacks
  short. A stuck callback delays other subscribers in that session. Nonzero
  callback returns are logged and fan-out continues. Direct recursive
  publication on the callback thread is rejected.
- The host rechecks revocation, registration lifetime and session generation
  before delivery. Queued events cannot follow a switch away and back to the
  same session ID. An admitted callback may finish after withdrawal. Its
  library stays mapped until it returns.
- `UNAVAILABLE` means an unsupported host or invalid context. `INVALID` means
  invalid input or a duplicate declaration. `DENIED` covers missing routes
  and unknown tokens. `BUSY` covers quota, queue and recursion limits.

To run the integration check, build both companion libraries with the
`rpi-extension` helper `tools/build-plugin-events.py`, then point
`RPI_EVENT_PLUGIN_DIR` at its `target/debug` directory and run
`cargo test -p rpi-cli --test native_plugin_events -- --nocapture`. The test
uses a temporary agent home and verifies the command and footer after real
Todo commits, route changes and reloads.
