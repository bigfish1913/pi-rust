//! Runtime-mutable provider model catalogs.
use crate::registry::{ProviderManifest, RegistrySnapshot};
use rpi_ai::Model;
use rpi_plugin_sdk::{
    UPDATE_PROVIDER_CATALOG_CAPACITY, UPDATE_PROVIDER_CATALOG_INVALID,
    UPDATE_PROVIDER_CATALOG_UNAVAILABLE, UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Maximum models one live provider catalog may publish.
pub const MAX_LIVE_PROVIDER_MODELS: usize = 2048;
/// Maximum bytes of one live provider catalog JSON payload.
pub const MAX_LIVE_PROVIDER_CATALOG_BYTES: usize = 4 * 1024 * 1024;

struct State {
    active: Option<Arc<AtomicBool>>,
    sealed: bool,
    retained: HashSet<u64>,
    owners: BTreeMap<String, u64>,
    static_manifests: BTreeMap<String, ProviderManifest>,
    registered_apis: BTreeMap<String, BTreeSet<String>>,
    entries: BTreeMap<String, (u64, ProviderManifest)>,
}

/// Shared live overlay for provider manifests. Static manifests stay in the
/// snapshot; this table can replace a manifest for an owner's registered
/// provider id and drops those replacements when that owner retires.
pub struct LiveProviderCatalogTable {
    inner: Mutex<State>,
    enabled: AtomicBool,
    on_change: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for LiveProviderCatalogTable {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveProviderCatalogTable {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(State {
                active: None,
                sealed: false,
                retained: HashSet::new(),
                owners: BTreeMap::new(),
                static_manifests: BTreeMap::new(),
                registered_apis: BTreeMap::new(),
                entries: BTreeMap::new(),
            }),
            enabled: AtomicBool::new(true),
            on_change: Mutex::new(None),
        }
    }

    pub(crate) fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    /// Hide live entries and reject further updates for exact-resource sessions.
    pub fn seal(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sealed = true;
        inner.entries.clear();
    }

    /// Bind the overlay to one session snapshot and provider ownership map.
    pub(crate) fn install(&self, snapshot: &RegistrySnapshot, owners: BTreeMap<String, u64>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active.is_some() || inner.sealed {
            // A bridge cannot carry its callbacks into a second session, and a
            // sealed session rejects live catalogs. Fail closed like live tools.
            inner.sealed = true;
            inner.entries.clear();
            return;
        }
        inner.static_manifests = snapshot.provider_manifests_map().clone();
        inner.registered_apis.clear();
        for provider in snapshot.providers() {
            inner
                .registered_apis
                .entry(provider.provider_id.clone())
                .or_default()
                .insert(
                    crate::provider::api_from_style(&provider.api_style)
                        .as_str()
                        .to_owned(),
                );
        }
        inner.retained = owners.values().copied().collect();
        inner.owners = owners;
        inner.active = Some(snapshot.active_flag().clone());
    }

    pub fn set_on_change(&self, callback: Arc<dyn Fn() + Send + Sync>) {
        *self
            .on_change
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(callback);
    }

    fn notify(&self) {
        let callback = self
            .on_change
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    pub fn manifest(&self, id: &str) -> Option<ProviderManifest> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.sealed {
            return None;
        }
        let active = inner
            .active
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire));
        if !active {
            return None;
        }
        inner.entries.get(id).map(|(_, manifest)| manifest.clone())
    }

    pub(crate) fn update(&self, owner: u64, provider_id: &str, bytes: &[u8]) -> i32 {
        if !self.enabled.load(Ordering::Acquire) {
            return UPDATE_PROVIDER_CATALOG_UNAVAILABLE;
        }
        if provider_id.trim().is_empty() || provider_id.len() > 256 {
            return UPDATE_PROVIDER_CATALOG_INVALID;
        }
        if bytes.len() > MAX_LIVE_PROVIDER_CATALOG_BYTES {
            return UPDATE_PROVIDER_CATALOG_CAPACITY;
        }
        let Ok(models) = serde_json::from_slice::<Vec<Model>>(bytes) else {
            return UPDATE_PROVIDER_CATALOG_INVALID;
        };
        if models.len() > MAX_LIVE_PROVIDER_MODELS {
            return UPDATE_PROVIDER_CATALOG_CAPACITY;
        }
        if models
            .iter()
            .any(|model| model.id.trim().is_empty() || model.provider != provider_id)
        {
            return UPDATE_PROVIDER_CATALOG_INVALID;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.sealed {
            return UPDATE_PROVIDER_CATALOG_UNAVAILABLE;
        }
        let Some(active) = &inner.active else {
            return UPDATE_PROVIDER_CATALOG_UNAVAILABLE;
        };
        if !active.load(Ordering::Acquire)
            || !inner.retained.contains(&owner)
            || inner.owners.get(provider_id) != Some(&owner)
        {
            return if inner.owners.contains_key(provider_id) {
                UPDATE_PROVIDER_CATALOG_UNAVAILABLE
            } else {
                UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER
            };
        }
        if models.iter().any(|model| {
            !inner
                .registered_apis
                .get(provider_id)
                .is_some_and(|apis| apis.contains(model.api.as_str()))
        }) {
            return UPDATE_PROVIDER_CATALOG_INVALID;
        }
        let mut manifest = inner
            .static_manifests
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| ProviderManifest {
                id: provider_id.to_string(),
                models: Vec::new(),
                api_key_env: None,
                requires_auth: true,
            });
        manifest.models = models;
        inner
            .entries
            .insert(provider_id.to_string(), (owner, manifest));
        drop(inner);
        self.notify();
        0
    }

    pub(crate) fn retire_owner(&self, owner: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.retained.remove(&owner);
        inner
            .entries
            .retain(|_, (entry_owner, _)| *entry_owner != owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{ExtensionRegistry, RegisteredProvider};
    use rpi_plugin_sdk::{StbString, StbStringRef};

    extern "C" fn request(_: StbStringRef, _: *mut StbString, _: *mut std::ffi::c_void) -> i32 {
        1
    }

    fn snapshot() -> Arc<RegistrySnapshot> {
        let mut registry = ExtensionRegistry::new();
        let model = Model::new(
            "first",
            "First",
            rpi_ai::Api::Faux,
            "acme",
            "https://example",
        );
        assert!(registry.apply_declaration_json(
            &serde_json::json!({"providers":[{"id":"acme","models":[model]}]}).to_string()
        ));
        assert!(!registry.register_provider(RegisteredProvider {
            provider_id: "acme".into(),
            base_url: "https://example".into(),
            api_style: "faux".into(),
            request_fn: request,
            stream_fn: None,
            plugin_free_string: rpi_plugin_sdk::callbacks::free_string,
            user_data: std::ptr::null_mut(),
        }));
        Arc::new(registry.snapshot())
    }

    fn models_json(ids: &[&str]) -> String {
        serde_json::to_string(
            &ids.iter()
                .map(|id| Model::new(*id, *id, rpi_ai::Api::Faux, "acme", "https://example"))
                .collect::<Vec<_>>(),
        )
        .unwrap()
    }

    #[test]
    fn live_catalog_overlays_one_owned_provider_and_retires_with_owner() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        snapshot.attach_live_provider_catalogs(table.clone());
        let owners = BTreeMap::from([("acme".to_string(), 7)]);
        table.install(&snapshot, owners);
        let bytes = models_json(&["first", "second"]);
        assert_eq!(table.update(7, "acme", bytes.as_bytes()), 0);
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            2
        );
        assert_eq!(snapshot.provider_manifest("acme").unwrap().models.len(), 1);
        assert_eq!(
            table.update(9, "acme", bytes.as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        let other_models = serde_json::to_string(&[Model::new(
            "x",
            "x",
            rpi_ai::Api::Faux,
            "other",
            "https://example",
        )])
        .unwrap();
        assert_eq!(
            table.update(7, "other", other_models.as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER
        );
        assert_eq!(
            table.update(7, "acme", b"not json"),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
        let wrong = serde_json::to_string(&[Model::new(
            "x",
            "x",
            rpi_ai::Api::Faux,
            "other",
            "https://example",
        )])
        .unwrap();
        assert_eq!(
            table.update(7, "acme", wrong.as_bytes()),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
        let wrong_api = serde_json::to_string(&[Model::new(
            "x",
            "x",
            rpi_ai::Api::OpenaiCompletions,
            "acme",
            "https://example",
        )])
        .unwrap();
        assert_eq!(
            table.update(7, "acme", wrong_api.as_bytes()),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
        table.retire_owner(7);
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            1
        );
    }

    #[test]
    fn disabled_table_rejects_updates() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        table.disable();
        assert_eq!(
            table.update(7, "acme", models_json(&["x"]).as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
    }

    #[test]
    fn sealed_table_hides_overlay_and_rejects_updates() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        assert_eq!(
            table.update(7, "acme", models_json(&["first", "second"]).as_bytes()),
            0
        );
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            2
        );
        table.seal();
        assert_eq!(
            table.update(7, "acme", models_json(&["first"]).as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            1
        );
    }

    #[test]
    fn second_install_seals_a_reused_bridge_table() {
        let first = snapshot();
        let second = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        first.attach_live_provider_catalogs(table.clone());
        second.attach_live_provider_catalogs(table.clone());
        let owners = BTreeMap::from([("acme".to_string(), 7)]);
        table.install(&first, owners.clone());
        assert_eq!(
            table.update(7, "acme", models_json(&["first"]).as_bytes()),
            0
        );
        table.install(&second, owners);
        assert_eq!(
            table.update(7, "acme", models_json(&["first"]).as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        assert_eq!(
            second
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sealing_live_tools_seals_provider_catalog_updates() {
        let host = Arc::new(crate::actions::runtime_tests::Host::default());
        let root = crate::actions::ActionBridge::new(tokio::runtime::Handle::current(), host);
        let plugin = root.for_plugin("acme-plugin");
        let owner = plugin
            .live_tool_owner()
            .expect("plugin bridge owns callbacks");
        let snapshot = snapshot();
        let table = Arc::clone(root.live_provider_catalogs());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), owner)]));
        root.seal_live_tools();
        assert_eq!(
            table.update(owner, "acme", models_json(&["first", "second"]).as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trampoline_update_provider_catalog_applies_overlay_and_notifies_host() {
        let host = Arc::new(crate::actions::runtime_tests::Host::default());
        let root =
            crate::actions::ActionBridge::new(tokio::runtime::Handle::current(), host.clone());
        let plugin = root.for_plugin("acme-plugin");
        let owner = plugin
            .live_tool_owner()
            .expect("plugin bridge owns callbacks");
        let snapshot = snapshot();
        let table = Arc::clone(root.live_provider_catalogs());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), owner)]));
        let bytes = models_json(&["first", "second"]);
        assert_eq!(
            crate::trampoline_update_provider_catalog(
                StbStringRef::from_str("acme"),
                StbStringRef::from_str(&bytes),
                plugin.user_data(),
            ),
            0
        );
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            2
        );
        for _ in 0..200 {
            if host.catalog_reloads.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(host.catalog_reloads.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn trampoline_reports_argument_ownership_and_lookup_errors() {
        let host = Arc::new(crate::actions::runtime_tests::Host::default());
        let root = crate::actions::ActionBridge::new(tokio::runtime::Handle::current(), host);
        let owner_bridge = root.for_plugin("owner");
        let other_bridge = root.for_plugin("other");
        let owner = owner_bridge.live_tool_owner().unwrap();
        let snapshot = snapshot();
        let table = Arc::clone(root.live_provider_catalogs());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), owner)]));
        let bytes = models_json(&["first"]);
        let unknown = serde_json::to_string(&[Model::new(
            "x",
            "x",
            rpi_ai::Api::Faux,
            "missing",
            "https://example",
        )])
        .unwrap();
        let call = |bridge: &Arc<crate::actions::ActionBridge>, provider: &str, json: &str| {
            crate::trampoline_update_provider_catalog(
                StbStringRef::from_str(provider),
                StbStringRef::from_str(json),
                bridge.user_data(),
            )
        };
        assert_eq!(call(&owner_bridge, "acme", &bytes), 0);
        assert_eq!(
            call(&other_bridge, "acme", &bytes),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        assert_eq!(
            call(&owner_bridge, "missing", &unknown),
            UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER
        );
        assert_eq!(
            call(&owner_bridge, "acme", "not json"),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
        assert_eq!(
            crate::trampoline_update_provider_catalog(
                StbStringRef::from_str("acme"),
                StbStringRef::from_str(&bytes),
                std::ptr::null_mut(),
            ),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
        assert_eq!(
            crate::trampoline_update_provider_catalog(
                StbStringRef {
                    ptr: std::ptr::null(),
                    len: 0,
                },
                StbStringRef::from_str(&bytes),
                owner_bridge.user_data(),
            ),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
    }
}
