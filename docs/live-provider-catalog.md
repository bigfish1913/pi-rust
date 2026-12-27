# Live provider catalogs

Trusted native plugins can replace the declared model catalog of an existing
provider id at runtime. This lets a provider package refresh its model list (for
example after discovering models or credentials change) without unloading
extensions or invalidating the current session snapshot. Provider
implementations, auth policy and the extension registry stay unchanged.

## Authorization

The CLI accepts updates only for an explicitly approved library and provider
pair. Add the following field to the user's agent-home `settings.json` and
start a new session or run `/reload`. Project settings and plugin declarations
cannot grant access. Use the canonical absolute path of the loaded library.

```json
{
  "liveProviderCatalogs": [
    {"plugin": "/opt/rpi/libacme.dylib", "provider": "acme"}
  ]
}
```

Only grant this to a trusted library. A published model can select a new
endpoint for requests using this provider's credentials. The first library
implementing an ID owns all of its routes. Another library with the same ID
cannot inherit this approval. The owner needs a static provider declaration
and a registered implementation for every published API. Each registration
uses a fresh approval list of up to 128 entries. Remove the entry and reload
to revoke access. Exact resource sessions do not accept updates.

## Plugin SDK

Call `rpi_plugin_sdk::update_provider_catalog` after startup from a command or
session event. Pass a JSON array of complete model objects and keep the active
model in the list. This example assumes that `acme-large` is the active model.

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
| `0` | The host accepted a candidate for asynchronous refresh. |
| `UPDATE_PROVIDER_CATALOG_UNSUPPORTED` | The host predates the appended ABI slot. |
| `UPDATE_PROVIDER_CATALOG_INVALID` | Blank or oversized provider id, unparseable models JSON, empty model id, a model whose `provider` differs from `provider_id`, duplicate API and model ID, request headers, or an unregistered API. |
| `UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER` | The session has no registered provider with this id. |
| `UPDATE_PROVIDER_CATALOG_CAPACITY` | More than 2048 models or more than 4 MiB of JSON. |
| `UPDATE_PROVIDER_CATALOG_UNAVAILABLE` | Missing approval or declaration, disabled or retired binding, sealed session, or an ID owned by another library. |

## Runtime behavior

The host coalesces queued updates for each provider and processes the latest
list through `ReloadModels`. A zero return code acknowledges scheduling only.
Check `get_available_models` before selecting a new model. During resolution,
only the refresh task sees the candidate. Publication retains `requiresAuth`
and `apiKeyEnv` from the static manifest. The provider and its selected model
change together. A concurrent model selection wins and triggers re-resolution.

The active provider, wire API and exact model ID must still resolve. If they
change, the configuration is invalid, or the host is busy with a reload, the
previous catalog and bindings stay in place. The plugin can resubmit a corrected
list after the host becomes available. Existing requests keep their bindings.

`RegistrySnapshot::provider_manifest` returns the static declaration.
`effective_provider_manifest` includes committed updates for new provider
adapters, authentication status and model resolution. A full reload retires the
previous plugin handles and starts with the static catalog. Switch back to a
statically available model before a full reload if the current model exists
only in the live catalog.

## Limits

- Provider IDs must be nonblank and at most 256 bytes.
- Send at most 2048 models and 4 MiB of JSON per call.
- Use nonblank IDs unique within each API. Every model must name the owning provider.
- Omit model headers. Keep endpoints and model metadata free of secrets.
