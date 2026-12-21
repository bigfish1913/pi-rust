//! Cache only explicit, deterministic tool-only registrations. Discovery and
//! first-wins merging still complete synchronously before RPC readiness.
use super::*;
use crate::tool::{PluginToolHandle, ToolFunctions, ToolSource};
use crate::ToolPromptMetadata;
use ring::digest::{Context, SHA256};
use rpi_ai::types::Tool;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read, Write};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    OnceLock,
};

const MAX_ENTRY: u64 = 1024 * 1024;

#[derive(Serialize, Deserialize, PartialEq, Eq, Clone)]
struct Version {
    len: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(windows)]
    created: u64,
}

impl Version {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok()?,
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            created: meta.creation_time(),
        })
    }
}

fn digest(path: &Path) -> Option<[u8; 32]> {
    let mut hash = Context::new(&SHA256);
    let mut file = fs::File::open(path).ok()?;
    let mut buf = [0; 16 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    hash.finish().as_ref().try_into().ok()
}

// A loader may retain an old mapping under the original pathname after close.
// Pin the exact bytes we check and use a fresh pathname for the new mapping.
pub(super) fn stage(source: &Path) -> Result<(tempfile::TempDir, PathBuf), PluginLoadError> {
    let error = |e| PluginLoadError::Stage {
        path: source.to_owned(),
        source: e,
    };
    let dir = tempfile::Builder::new()
        .prefix("rpi-tools-")
        .tempdir()
        .map_err(error)?;
    let module = dir.path().join(
        source
            .file_name()
            .ok_or_else(|| error(std::io::Error::other("missing plugin name")))?,
    );
    fs::copy(source, &module).map_err(error)?;
    Ok((dir, module))
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Declaration {
    tool: Tool,
    prompt: ToolPromptMetadata,
}

fn declarations(plugin: &LoadedPlugin) -> Option<Vec<Declaration>> {
    if !plugin.registry.lazy_tools || !plugin.host_api.as_ref()?.lifecycle.lock().ok()?.is_empty() {
        return None;
    }
    let actual = plugin.registry.registration_inventory();
    let expected = RegistrationInventory {
        tools: actual.tools.clone(),
        ..Default::default()
    };
    if actual != expected || actual.tools.is_empty() {
        return None;
    }
    Some(
        plugin
            .registry
            .registered_tools()
            .iter()
            .map(|item| Declaration {
                tool: item.tool.clone(),
                prompt: item.prompt.clone(),
            })
            .collect(),
    )
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    version: Version,
    sha256: [u8; 32],
    tools: Vec<Declaration>,
}

pub(super) struct CacheEntry {
    file: PathBuf,
    version: Version,
}

fn private(meta: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        true
    }
}

impl CacheEntry {
    pub(super) fn new(root: &Path, path: &Path) -> Option<Self> {
        let mut key = Context::new(&SHA256);
        key.update(env!("CARGO_PKG_VERSION").as_bytes());
        key.update(&RPI_PLUGIN_ABI_VERSION_UNIFIED.to_le_bytes());
        key.update(path.as_os_str().as_encoded_bytes());
        let id = u128::from_le_bytes(key.finish().as_ref()[..16].try_into().ok()?);
        let file = root.join(format!("{id:032x}.tools"));
        Some(Self {
            file,
            version: Version::read(path)?,
        })
    }

    pub(super) fn refresh_image(&self) -> bool {
        fs::symlink_metadata(&self.file).is_ok_and(|meta| meta.is_file() && private(&meta))
            && self.trusted_root()
    }

    fn trusted_root(&self) -> bool {
        self.file
            .parent()
            .and_then(|p| fs::symlink_metadata(p).ok())
            .is_some_and(|m| m.is_dir() && private(&m))
    }

    pub(super) fn read(
        &self,
        path: &Path,
        diagnostics: Arc<dyn PluginDiagnostics>,
        guard: Option<Arc<dyn Send + Sync>>,
    ) -> Option<DeferredPlugin> {
        let meta = fs::symlink_metadata(&self.file).ok()?;
        if !meta.is_file() || !private(&meta) || meta.len() > MAX_ENTRY || !self.trusted_root() {
            return None;
        }
        let mut data = Vec::new();
        fs::File::open(&self.file)
            .ok()?
            .take(MAX_ENTRY + 1)
            .read_to_end(&mut data)
            .ok()?;
        // Reject truncated or corrupted schema and prompt bytes before publication.
        if data.len() <= 32 || data.len() as u64 > MAX_ENTRY {
            return None;
        }
        let (checksum, payload) = data.split_at(32);
        if ring::digest::digest(&SHA256, payload).as_ref() != checksum {
            return None;
        }
        let manifest: Manifest = serde_json::from_slice(payload).ok()?;
        if manifest.version != self.version || manifest.tools.is_empty() {
            return None;
        }
        let mut names = std::collections::HashSet::new();
        for item in &manifest.tools {
            if item.tool.name.trim().is_empty()
                || !item.tool.parameters.as_value().is_object()
                || crate::registry::ExtensionTool::compile_output_schema(&item.tool).is_err()
                || !names.insert(&item.tool.name)
            {
                return None;
            }
        }
        tracing::debug!(path = %path.display(), tools = manifest.tools.len(), "deferred native plugin");
        Some(DeferredPlugin {
            path: path.to_owned(),
            cache: self.file.clone(),
            manifest,
            diagnostics,
            guard,
            loading: tokio::sync::Mutex::new(()),
            loaded: OnceLock::new(),
            closing: AtomicBool::new(false),
        })
    }

    pub(super) fn publish(&self, path: &Path, plugin: &LoadedPlugin) {
        let _ = self.try_publish(path, plugin);
    }

    fn try_publish(&self, path: &Path, plugin: &LoadedPlugin) -> Option<()> {
        let tools = declarations(plugin)?;
        let root = self.file.parent()?;
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(root).ok()?;
        if !self.trusted_root() {
            return None;
        }

        let manifest = Manifest {
            version: self.version.clone(),
            sha256: digest(path)?,
            tools,
        };
        if Version::read(path)? != self.version {
            return None;
        }
        let bytes = serde_json::to_vec(&manifest).ok()?;
        if bytes.len() as u64 + 32 > MAX_ENTRY {
            return None;
        }
        let mut tmp = tempfile::NamedTempFile::new_in(root).ok()?;
        tmp.write_all(ring::digest::digest(&SHA256, &bytes).as_ref())
            .ok()?;
        tmp.write_all(&bytes).ok()?;
        tmp.persist(&self.file).ok()?;
        Some(())
    }
}

pub(super) struct DeferredPlugin {
    path: PathBuf,
    cache: PathBuf,
    manifest: Manifest,
    diagnostics: Arc<dyn PluginDiagnostics>,
    guard: Option<Arc<dyn Send + Sync>>,
    loading: tokio::sync::Mutex<()>,
    loaded: OnceLock<Result<LoadedPlugin, String>>,
    closing: AtomicBool,
}

impl DeferredPlugin {
    pub(super) fn publish_tools(&self, registry: &mut ExtensionRegistry, index: usize) {
        for item in &self.manifest.tools {
            let Ok(tool) = crate::registry::ExtensionTool::try_new(
                item.tool.clone(),
                PluginToolHandle(ToolSource::Deferred(index)),
            ) else {
                continue;
            };
            if !registry.register_definition(tool) {
                registry.register_tool_prompt(&item.tool.name, item.prompt.clone());
            }
        }
    }

    fn load(&self, bridge: Option<Arc<ActionBridge>>) -> Result<LoadedPlugin, String> {
        if self.closing.load(Ordering::SeqCst) {
            return Err("plugin session closed".into());
        }
        if Version::read(&self.path).as_ref() != Some(&self.manifest.version) {
            return Err("plugin changed after discovery, reload extensions".into());
        }
        let (dir, module) = stage(&self.path).map_err(|e| e.to_string())?;
        if digest(&module) != Some(self.manifest.sha256)
            || Version::read(&self.path).as_ref() != Some(&self.manifest.version)
        {
            return Err("plugin changed after discovery, reload extensions".into());
        }
        if self.closing.load(Ordering::SeqCst) {
            return Err("plugin session closed".into());
        }
        let mut registry = ExtensionRegistry::new();
        registry.deferred_registration = true;
        let library = open_library(&self.path, &module).map_err(|e| e.to_string())?;
        let plugin = register_library(
            &self.path,
            None,
            library,
            self.diagnostics.clone(),
            bridge,
            Some(Arc::new((self.guard.clone(), dir))),
            registry,
        )
        .map_err(|failure| failure.error.to_string())?;
        if declarations(&plugin).as_ref() != Some(&self.manifest.tools)
            || Version::read(&self.path).as_ref() != Some(&self.manifest.version)
        {
            return Err(
                "plugin registration differs from cached metadata, reload extensions".into(),
            );
        }
        Ok(plugin)
    }

    pub(super) fn receipt(&self) -> Option<PluginCleanupReceipt> {
        Some(self.loaded.get()?.as_ref().ok()?.cleanup_receipt())
    }

    pub(super) fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(Ok(plugin)) = self.loaded.get() {
            plugin.begin_shutdown();
        }
    }
}

impl PluginKeepalive {
    pub(crate) async fn resolve_tool(
        self: &Arc<Self>,
        index: usize,
        schema: &Tool,
    ) -> Result<ToolFunctions, String> {
        let deferred = self.deferred.get(index).ok_or("wrong plugin session")?;
        if deferred.closing.load(Ordering::SeqCst) {
            return Err("plugin session closed".into());
        }
        if deferred.loaded.get().is_none() {
            // Coalesce waiters without tying up a blocking thread per invocation.
            // The OnceLock still owns initialization if the first waiter cancels.
            let _loading = deferred.loading.lock().await;
            if deferred.loaded.get().is_none() {
                let owner = self.clone();
                let background = rpi_agent::tool_execution_scope::track_background_tool();
                tokio::task::spawn_blocking(move || {
                    let _background = background;
                    let slot = &owner.deferred[index];
                    slot.loaded.get_or_init(|| {
                        let result = slot.load(owner.action_bridge.clone());
                        if result.is_err()
                            && !slot.closing.load(Ordering::SeqCst)
                            && Version::read(&slot.path).as_ref() == Some(&slot.manifest.version)
                        {
                            let _ = fs::remove_file(&slot.cache);
                        }
                        result
                    });
                    if slot.closing.load(Ordering::SeqCst) {
                        slot.shutdown();
                    }
                })
                .await
                .map_err(|e| e.to_string())?;
            }
        }
        if deferred.closing.load(Ordering::SeqCst) {
            return Err("plugin session closed".into());
        }
        let plugin = deferred
            .loaded
            .get()
            .ok_or("missing plugin registration")?
            .as_ref()
            .map_err(Clone::clone)?;
        plugin
            .registry
            .registered_tools()
            .iter()
            .find_map(|item| match item.handle().0 {
                ToolSource::Native(functions) if &item.tool == schema => Some(functions),
                _ => None,
            })
            .ok_or_else(|| "unrecognized deferred tool".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn deferred_registration_cannot_claim_stdio_or_poison_an_existing_owner() {
        let offset = std::mem::offset_of!(rpi_plugin_sdk::PluginApi, declare);
        let fixture = super::super::tests::build_cdylib_fixture(
            "lazy_stdio",
            &format!(
                r##"
            #[repr(C)]
            struct Text {{ ptr: *const u8, len: usize }}
            #[no_mangle]
            pub extern "C" fn rpi_plugin_register(api: *const u8) -> i32 {{
                let declare: extern "C" fn(Text) -> i32 = unsafe {{ std::ptr::read_unaligned(api.add({offset}).cast()) }};
                let text = br#"{{"ownsStdio":true}}"#;
                declare(Text {{ ptr: text.as_ptr(), len: text.len() }});
                0 // Ignore the registration error to exercise host-side enforcement.
            }}
        "##
            ),
        );
        let path = &fixture.path;
        let deferred = DeferredPlugin {
            path: path.clone(),
            cache: path.with_extension("tools"),
            manifest: Manifest {
                version: Version::read(path).unwrap(),
                sha256: digest(path).unwrap(),
                tools: vec![],
            },
            diagnostics: Arc::new(NullDiagnostics),
            guard: None,
            loading: tokio::sync::Mutex::new(()),
            loaded: OnceLock::new(),
            closing: AtomicBool::new(false),
        };
        let host = Arc::new(crate::actions::runtime_tests::Host::default());
        let bridge = ActionBridge::new(tokio::runtime::Handle::current(), host);
        let stdio = bridge.stdio_lifecycle();
        let error = deferred
            .load(Some(bridge.clone()))
            .err()
            .expect("unexpected activation");
        assert!(
            error.contains("cannot take ownership of process stdio"),
            "{error}"
        );
        stdio
            .claim(0, "original")
            .expect("late registration stole stdio");
        assert!(deferred.load(Some(bridge)).is_err());
        stdio
            .validate()
            .expect("late registration poisoned the existing owner");
    }
}
