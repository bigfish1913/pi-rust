//! Runtime-mutable provider model catalogs.
use crate::registry::{ProviderManifest, RegistrySnapshot};
use rpi_ai::Model;
use rpi_plugin_sdk::{
    UPDATE_PROVIDER_CATALOG_CAPACITY, UPDATE_PROVIDER_CATALOG_INVALID,
    UPDATE_PROVIDER_CATALOG_UNAVAILABLE, UPDATE_PROVIDER_CATALOG_UNKNOWN_PROVIDER,
};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// User approval of a particular library and provider ID for this session.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCatalogGrant {
    plugin: std::path::PathBuf,
    provider: String,
}

impl crate::ExtensionSession {
    /// Commit the task's validated proposal before releasing the host's
    /// refresh permit. Ordinary ReloadModels calls have no proposal.
    pub fn commit_provider_catalog(&self) {
        if let Some(bridge) = self.action_bridge() {
            let _ =
                CANDIDATE.try_with(|candidate| bridge.live_provider_catalogs().commit(candidate));
        }
    }

    /// Resolve user policy against the first implementation retained at load.
    pub fn activate_provider_catalogs(
        &self,
        grants: &[ProviderCatalogGrant],
    ) -> Result<(), String> {
        let Some(bridge) = self.action_bridge() else {
            return Ok(());
        };
        let table = bridge.live_provider_catalogs();
        let mut approved = BTreeSet::new();
        if grants.len() > 128 {
            return Err("too many provider catalog grants".into());
        }
        let owners = table
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .clone();
        for grant in grants {
            if !grant.plugin.is_absolute()
                || grant.provider.trim().is_empty()
                || grant.provider.len() > 256
            {
                return Err("expected an absolute plugin path and a provider ID".into());
            }
            let Some(&owner) = owners.get(&grant.provider) else {
                continue;
            };
            if self.routable_plugins().any(|(path, registration)| {
                registration.live_tool_owner() == Some(owner)
                    && crate::grant_path::identity(path)
                        == crate::grant_path::identity(&grant.plugin)
            }) {
                approved.insert(grant.provider.clone());
            }
        }
        table
            .approved
            .set(approved)
            .map_err(|_| "provider catalog policy already installed".into())
    }
}

// Only the resolver processing this proposal may see it before publication.
// A different task, provider, or session keeps its committed view.
struct Candidate {
    session: Arc<AtomicBool>,
    owner: u64,
    manifest: Arc<ProviderManifest>,
}

tokio::task_local! {
    static CANDIDATE: Arc<Candidate>;
}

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
    entries: BTreeMap<String, (u64, Arc<ProviderManifest>)>,
    pending: BTreeMap<String, (u64, ProviderManifest)>,
}

/// Shared live overlay for provider manifests. Static manifests stay in the
/// snapshot; this table can replace a manifest for an owner's registered
/// provider id and drops those replacements when that owner retires.
pub struct LiveProviderCatalogTable {
    inner: Mutex<State>,
    enabled: AtomicBool,
    approved: OnceLock<BTreeSet<String>>,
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
                pending: BTreeMap::new(),
            }),
            enabled: AtomicBool::new(true),
            approved: OnceLock::new(),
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
        inner.pending.clear();
    }

    /// Bind the overlay to one session snapshot and provider ownership map.
    pub(crate) fn install(&self, snapshot: &RegistrySnapshot, owners: BTreeMap<String, u64>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active.is_some() || inner.sealed {
            // A bridge cannot carry its callbacks into a second session, and a
            // sealed session rejects live catalogs. Fail closed like live tools.
            inner.sealed = true;
            inner.entries.clear();
            inner.pending.clear();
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
        let session = inner
            .active
            .as_ref()
            .filter(|flag| flag.load(Ordering::Acquire))?;
        CANDIDATE
            .try_with(|candidate| {
                (Arc::ptr_eq(&candidate.session, session)
                    && candidate.manifest.id == id
                    && inner.retained.contains(&candidate.owner))
                .then(|| (*candidate.manifest).clone())
            })
            .ok()
            .flatten()
            .or_else(|| {
                inner
                    .entries
                    .get(id)
                    .map(|(_, manifest)| (**manifest).clone())
            })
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
        let mut seen = BTreeSet::new();
        if models.iter().any(|model| {
            model.id.trim().is_empty()
                || model.provider != provider_id
                || !seen.insert((model.api.as_str(), &model.id))
                || model.headers.is_some()
        }) {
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
        if !self
            .approved
            .get()
            .is_some_and(|ids| ids.contains(provider_id))
        {
            return UPDATE_PROVIDER_CATALOG_UNAVAILABLE;
        }
        if models.iter().any(|model| {
            !inner
                .registered_apis
                .get(provider_id)
                .is_some_and(|apis| apis.contains(model.api.as_str()))
        }) {
            return UPDATE_PROVIDER_CATALOG_INVALID;
        }
        let Some(policy) = inner.static_manifests.get(provider_id) else {
            return UPDATE_PROVIDER_CATALOG_UNAVAILABLE;
        };
        let manifest = ProviderManifest {
            id: provider_id.into(),
            models,
            api_key_env: policy.api_key_env.clone(),
            requires_auth: policy.requires_auth,
        };
        inner
            .pending
            .insert(provider_id.to_string(), (owner, manifest));
        drop(inner);
        self.notify();
        0
    }

    /// Coalesce updates per provider. Never hold a registry lock across host
    /// callbacks. A failed refresh cannot leave an unusable overlay behind.
    pub(crate) async fn refresh(&self, host: &dyn crate::RuntimeActionHost) {
        let (session, pending) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(flag) = inner.active.clone() else {
                return;
            };
            (flag, std::mem::take(&mut inner.pending))
        };
        for (owner, manifest) in pending.into_values() {
            if !session.load(Ordering::Acquire) || !self.accepts(owner) {
                continue;
            }
            let candidate = Arc::new(Candidate {
                session: session.clone(),
                owner,
                manifest: Arc::new(manifest),
            });
            let result = CANDIDATE
                .scope(
                    Arc::clone(&candidate),
                    host.reload_models(serde_json::json!({})),
                )
                .await;
            if result.is_ok() {
                // Hosts without a separate publication permit commit on return.
                self.commit(&candidate);
            } else {
                tracing::warn!("live provider catalog refresh rejected, keeping previous catalog");
            }
        }
    }

    fn commit(&self, candidate: &Candidate) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.sealed
            && candidate.session.load(Ordering::Acquire)
            && inner
                .active
                .as_ref()
                .is_some_and(|flag| Arc::ptr_eq(flag, &candidate.session))
            && inner.retained.contains(&candidate.owner)
            && inner.owners.get(&candidate.manifest.id) == Some(&candidate.owner)
        {
            inner.entries.insert(
                candidate.manifest.id.clone(),
                (candidate.owner, Arc::clone(&candidate.manifest)),
            );
        }
    }

    fn accepts(&self, owner: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !inner.sealed && inner.retained.contains(&owner)
    }

    #[cfg(test)]
    pub(crate) fn approve_fixture(&self, id: &str) {
        self.approved.set(BTreeSet::from([id.to_string()])).unwrap();
    }

    pub(crate) fn retire_owner(&self, owner: u64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.retained.remove(&owner);
        inner
            .pending
            .retain(|_, (entry_owner, _)| *entry_owner != owner);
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

    #[tokio::test]
    async fn live_catalog_overlays_one_owned_provider_and_retires_with_owner() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        table.approve_fixture("acme");
        snapshot.attach_live_provider_catalogs(table.clone());
        let owners = BTreeMap::from([("acme".to_string(), 7)]);
        table.install(&snapshot, owners);
        let bytes = models_json(&["first", "second"]);
        assert_eq!(table.update(7, "acme", bytes.as_bytes()), 0);
        assert!(table.manifest("acme").is_none());
        table
            .refresh(&crate::actions::runtime_tests::Host::default())
            .await;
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

    #[tokio::test]
    async fn live_provider_catalog_requires_approval_and_commits_only_validated_updates() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        let update = |ids: &[&str]| table.update(7, "acme", models_json(ids).as_bytes());
        assert_eq!(update(&["denied"]), UPDATE_PROVIDER_CATALOG_UNAVAILABLE);
        table.approve_fixture("acme");
        assert_eq!(update(&["twice", "twice"]), UPDATE_PROVIDER_CATALOG_INVALID);
        assert_eq!(update(&["old"]), 0);
        assert_eq!(update(&["latest"]), 0);
        let host = crate::actions::runtime_tests::Host::default();
        table.refresh(&host).await;
        assert_eq!(host.catalog_reloads.load(Ordering::SeqCst), 1);
        assert_eq!(table.manifest("acme").unwrap().models[0].id, "latest");
        assert_eq!(update(&["rejected"]), 0);
        host.reject_catalog.store(true, Ordering::SeqCst);
        table.refresh(&host).await;
        assert_eq!(table.manifest("acme").unwrap().models[0].id, "latest");
        assert_eq!(update(&["stale"]), 0);
        table.retire_owner(7);
        table.refresh(&host).await;
        assert_eq!(host.catalog_reloads.load(Ordering::SeqCst), 2);
        assert_eq!(update(&["again"]), UPDATE_PROVIDER_CATALOG_UNAVAILABLE);
        assert!(table.manifest("acme").is_none());
    }

    #[test]
    fn live_provider_catalog_limits_apply_before_publication() {
        let snapshot = snapshot();
        let table = LiveProviderCatalogTable::new();
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        table.approve_fixture("acme");
        assert_eq!(
            table.update(7, "acme", &vec![0; MAX_LIVE_PROVIDER_CATALOG_BYTES + 1]),
            UPDATE_PROVIDER_CATALOG_CAPACITY
        );
        assert_eq!(
            table.update(
                7,
                "acme",
                models_json(&vec!["x"; MAX_LIVE_PROVIDER_MODELS + 1]).as_bytes()
            ),
            UPDATE_PROVIDER_CATALOG_CAPACITY
        );
        let mut models: Vec<Model> = serde_json::from_str(&models_json(&["x"])).unwrap();
        models[0].headers = Some(BTreeMap::from([("authorization".into(), "fixture".into())]));
        assert_eq!(
            table.update(7, "acme", &serde_json::to_vec(&models).unwrap()),
            UPDATE_PROVIDER_CATALOG_INVALID
        );
        assert!(table.manifest("acme").is_none());
    }

    #[test]
    fn disabled_table_rejects_updates() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        table.approve_fixture("acme");
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        table.disable();
        assert_eq!(
            table.update(7, "acme", models_json(&["x"]).as_bytes()),
            UPDATE_PROVIDER_CATALOG_UNAVAILABLE
        );
    }

    #[tokio::test]
    async fn sealed_table_hides_overlay_and_rejects_updates() {
        let snapshot = snapshot();
        let table = Arc::new(LiveProviderCatalogTable::new());
        table.approve_fixture("acme");
        snapshot.attach_live_provider_catalogs(table.clone());
        table.install(&snapshot, BTreeMap::from([("acme".to_string(), 7)]));
        assert_eq!(
            table.update(7, "acme", models_json(&["first", "second"]).as_bytes()),
            0
        );
        table
            .refresh(&crate::actions::runtime_tests::Host::default())
            .await;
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
        table.approve_fixture("acme");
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
        table.approve_fixture("acme");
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
        table.approve_fixture("acme");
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
        for _ in 0..200 {
            if host.catalog_reloads.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            snapshot
                .effective_provider_manifest("acme")
                .unwrap()
                .models
                .len(),
            2
        );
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
        table.approve_fixture("acme");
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
