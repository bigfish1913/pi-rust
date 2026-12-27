# Live provider catalogs

Trusted native plugins can replace the declared model catalog of an existing
provider id at runtime. This lets a provider package refresh its model list (for
example after discovering models or credentials change) without unloading
extensions or invalidating the current session snapshot. Provider
implementations, auth policy and the extension registry stay unchanged.

## Plugin SDK

Use `rpi_plugin_sdk::update_provider_catalog` after the session has loaded the
plugin's bridge (for example from a session event or command), not during
`rpi_plugin_register`. The models JSON is an array in the same shape as
`declare.providers[].models`.

```rust
let models = serde_json::json!([
    {
        "id": "acme-large",
        "name": "Acme Large",
        "api": "openai-completions",
        "provider": "acme",
        "baseUrl": "https://api.acme.example/v1",
        "reasoning": true,
        "input": ["text"],
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        "contextWindow": 128000,
        "maxTokens": 8192
    }
]);
let status = rpi_plugin_sdk::update_provider_catalog(&api, "acme", &models.to_string());
assert_eq!(status, 0);
```

The call is synchronous and borrows both strings only for its duration. The
slot is appended to the end of `PluginApi`; older hosts return
`UPDATE_PROVIDER_CATALOG_UNSUPPORTED`.

| Return code | Meaning |
| --- | --- |
| `0` | The catalog was accepted and the host refresh was scheduled. |
| `UPDATE_PROVIDER_CATALOG_UNSUPPORTED` | The host predates the appended ABI slot. |
| `UPDATE_PROVIDER_CATALOG_INVALID` | Blank or oversized provider id, unparseable models JSON, empty model id, a model whose `provider` differs from `provider_id`, or a model whose `api` is not one of the provider's registered wire API styles. |
| `UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER` | The session has no registered provider with this id. |
| `UPDATE_PROVIDER_CATALOG_CAPACITY` | More than 2048 models or more than 4 MiB of JSON. |
| `UPDATE_PROVIDER_CATALOG_UNAVAILABLE` | The plugin binding was disabled, retired, sealed, or another plugin owns the provider id. |

A plugin may only replace catalogs for provider ids its own registration
registered, and a declaration alone is not enough: the same plugin must have
registered the provider implementation. A provider id is owned by the first
plugin that registers it; that plugin may expose several wire-API routes and
owns the shared catalog, while later plugins cannot add routes for that id. The
static manifest's auth policy (`requiresAuth`, `apiKeyEnv`) is retained; only
`models` is replaced.

## Runtime behavior

The updated catalog is an overlay on the session snapshot. It is visible to
`PluggableProvider::models()`, auth status and the reload/resolution paths that
check provider manifests, but `provider_manifest` itself still reports the
static declaration.

After an accepted update the host triggers `ReloadModels`, which re-resolves
providers and the authenticated catalog without reloading extensions. In the
CLI the provider list and the resolved active model are published atomically
through the harness, so an admitted run sees either the old pair or the new
pair. A concurrent model switch wins over the refresh and is re-resolved
against the refreshed catalog; when the refresh no longer resolves the active
model id, it selects another authenticated model of the same provider instead
of abandoning the refresh. A resolution failure that still leaves no model
keeps the previous bindings and catalog intact.

The overlay follows plugin ownership. Unloading, reloading or shutting down a
plugin retires its live catalogs so the next generation does not inherit stale
models. A retried update from an old binding after retirement returns
`UPDATE_PROVIDER_CATALOG_UNAVAILABLE`. Exact-resource sessions seal the table
with live tools, so updates there get the same code.

## Limits and verification

- Provider ids are nonblank and at most 256 bytes; every model id is nonblank.
- At most 2048 models and 4 MiB of JSON per update.
- Keep catalogs free of credentials or private request headers.
- Cover `PluggableProvider::models()`, ownership retirement, sealing, invalid
  input, the ABI trampoline and the `ReloadModels` refresh when changing the
  host integration. Existing session snapshots keep serving the old binding
  until the refresh commits.
