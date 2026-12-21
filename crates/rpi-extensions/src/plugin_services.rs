//! Scoped, versioned native plugin request/reply. Providers run without the
//! caller's invocation context and no registration lock spans a callback.
use crate::{plugin_events::topic_valid, ActionBridge, PluginKeepalive, ToolCallContext};
use rpi_plugin_sdk::{
    callbacks::OwnedString,
    guard_or,
    plugin_services::{BUSY, DENIED, DUPLICATE, FAILED, INVALID, UNAVAILABLE, UNKNOWN},
    BeforeAgentStartFn, FreeStringFn, StbString, StbStringRef,
};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginServiceRoute {
    pub from: PathBuf,
    pub to: PathBuf,
    pub service: String,
    pub version: u32,
}

#[derive(Default)]
pub(crate) struct Endpoint {
    bindings: Mutex<HashMap<i64, Arc<Binding>>>,
    closed: AtomicBool,
}
struct Binding {
    name: String,
    version: u32,
    provider: Option<(BeforeAgentStartFn, FreeStringFn)>,
    active: AtomicBool,
    route: OnceLock<Arc<Route>>,
}
struct Route {
    source: Arc<PathBuf>,
    destination: Weak<ActionBridge>,
    provider: Weak<Binding>,
    libraries: Weak<PluginKeepalive>,
    active: Arc<AtomicBool>,
    context: ToolCallContext,
}
#[derive(Hash, PartialEq, Eq)]
struct RequestId {
    source: Arc<PathBuf>,
    session: String,
    service: String,
    version: u32,
    id: String,
}
#[derive(Default)]
pub(crate) struct CallIds(Mutex<HashSet<RequestId>>);

// ToolCallContext is debug-printable. Avoid exposing the IDs and source paths.
impl std::fmt::Debug for CallIds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CallIds(..)")
    }
}
impl CallIds {
    fn reserve(&self, key: RequestId) -> Result<(), i32> {
        let mut seen = self.0.lock().unwrap();
        if seen.contains(&key) {
            return Err(DUPLICATE);
        }
        if seen.len() >= 4096 {
            return Err(BUSY);
        }
        seen.insert(key);
        Ok(())
    }
}
impl Endpoint {
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        for (_, binding) in self.bindings.lock().unwrap().drain() {
            binding.active.store(false, Ordering::Release);
        }
    }
    fn find(&self, name: &str, version: u32, provider: bool) -> Option<Arc<Binding>> {
        self.bindings
            .lock()
            .unwrap()
            .values()
            .find(|b| b.name == name && b.version == version && b.provider.is_some() == provider)
            .cloned()
    }
    fn declare(
        &self,
        name: &str,
        version: u32,
        provider: Option<(BeforeAgentStartFn, FreeStringFn)>,
    ) -> i64 {
        let mut bindings = self.bindings.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return UNAVAILABLE.into();
        }
        if bindings.len() >= 32 {
            return BUSY.into();
        }
        if bindings.values().any(|b| {
            b.name == name && b.version == version && b.provider.is_some() == provider.is_some()
        }) {
            return INVALID.into();
        }
        let token = loop {
            let token = (uuid::Uuid::new_v4().as_u128() as i64) & i64::MAX;
            if token > 0 && !bindings.contains_key(&token) {
                break token;
            }
        };
        bindings.insert(
            token,
            Arc::new(Binding {
                name: name.into(),
                version,
                provider,
                active: AtomicBool::new(true),
                route: OnceLock::new(),
            }),
        );
        token
    }
}
pub(crate) extern "C" fn register(
    name: StbStringRef,
    version: u32,
    handler: Option<BeforeAgentStartFn>,
    free: FreeStringFn,
) -> i64 {
    guard_or(INVALID.into(), || {
        if name.len > 96 || version == 0 {
            return INVALID.into();
        }
        // SAFETY: registration lends a valid name until return.
        let name = unsafe { name.as_str() };
        if !topic_valid(name) {
            return INVALID.into();
        }
        super::with_current_api(|api| {
            let bridge = api.action_bridge.as_ref()?;
            api.with_registry(|registry| {
                let token = bridge
                    .services
                    .declare(name, version, handler.map(|h| (h, free)));
                if token > 0 {
                    registry
                        .services
                        .push((name.into(), version, handler.is_some()));
                }
                token
            })
        })
        .flatten()
        .unwrap_or(UNAVAILABLE.into())
    })
}
pub(crate) extern "C" fn unregister(handle: *mut c_void, token: i64) -> i32 {
    guard_or(UNAVAILABLE, || {
        let Some(bridge) = ActionBridge::resolve_handle(handle as usize) else {
            return UNAVAILABLE;
        };
        if bridge.service_owner().is_none() {
            return UNAVAILABLE;
        }
        let Some(binding) = bridge.services.bindings.lock().unwrap().remove(&token) else {
            return DENIED;
        };
        binding.active.store(false, Ordering::Release);
        0
    })
}

pub(crate) fn activate<'a>(
    plugins: impl Iterator<Item = (&'a Path, &'a Arc<ActionBridge>)>,
    grants: &[PluginServiceRoute],
    libraries: &Arc<PluginKeepalive>,
    active: &Arc<AtomicBool>,
    context: ToolCallContext,
) -> Result<(), String> {
    if grants.is_empty() {
        return Ok(());
    }
    if grants.len() > 128 || context.service_ids().is_none() {
        return Err("unsupported plugin service configuration".into());
    }
    let plugins: HashMap<_, _> = plugins.collect();
    let mut seen = HashSet::new();
    let mut ready = Vec::new();
    for grant in grants {
        if !topic_valid(&grant.service)
            || grant.version == 0
            || !grant.from.is_absolute()
            || !grant.to.is_absolute()
            || grant.from == grant.to
            || !seen.insert((&grant.from, &grant.service, grant.version))
        {
            return Err("invalid or ambiguous plugin service route".into());
        }
        let (Some(from), Some(to)) = (
            plugins.get(grant.from.as_path()),
            plugins.get(grant.to.as_path()),
        ) else {
            continue;
        };
        let Some(client) = from.services.find(&grant.service, grant.version, false) else {
            continue;
        };
        let Some(provider) = to.services.find(&grant.service, grant.version, true) else {
            continue;
        };
        if client.route.get().is_some() {
            return Err("plugin service route already installed".into());
        }
        ready.push((
            client,
            Arc::new(Route {
                source: Arc::new(grant.from.clone()),
                destination: Arc::downgrade(to),
                provider: Arc::downgrade(&provider),
                libraries: Arc::downgrade(libraries),
                active: active.clone(),
                context: context.clone(),
            }),
        ));
    }
    for (client, route) in ready {
        client
            .route
            .set(route)
            .map_err(|_| "service route already installed")?;
    }
    Ok(())
}

thread_local! {
    static IN_SERVICE: Cell<bool> = const { Cell::new(false) };
}
static WORKERS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(16);
struct Admission {
    client: Arc<Binding>,
    caller: Arc<ActionBridge>,
    provider: Arc<Binding>,
    destination: Arc<ActionBridge>,
    route: Arc<Route>,
    session: (String, u64),
    _keepalive: Arc<PluginKeepalive>,
}
impl Admission {
    fn resolve(handle: usize, token: i64) -> Result<Self, i32> {
        let caller = ActionBridge::resolve_handle(handle).ok_or(UNAVAILABLE)?;
        caller.service_owner().ok_or(DENIED)?;
        let client = caller
            .services
            .bindings
            .lock()
            .unwrap()
            .get(&token)
            .cloned()
            .ok_or(DENIED)?;
        let route = client.route.get().cloned().ok_or(DENIED)?;
        let session = route.context.event_session().ok_or(UNAVAILABLE)?;
        let provider = route.provider.upgrade().ok_or(DENIED)?;
        let destination = route.destination.upgrade().ok_or(DENIED)?;
        let _keepalive = route.libraries.upgrade().ok_or(UNAVAILABLE)?;
        let admission = Self {
            client,
            caller,
            provider,
            destination,
            route,
            session,
            _keepalive,
        };
        if !admission.current() {
            return Err(UNAVAILABLE);
        }
        Ok(admission)
    }
    fn current(&self) -> bool {
        self.client.active.load(Ordering::Acquire)
            && self.provider.active.load(Ordering::Acquire)
            && self.route.active.load(Ordering::Acquire)
            && self.caller.is_active()
            && self.destination.is_active()
            && self.route.context.event_session().as_ref() == Some(&self.session)
    }
    fn execute(&self, request: &str, deadline: Instant) -> Result<String, i32> {
        let (handler, free) = self.provider.provider.ok_or(DENIED)?;
        let mut raw = StbString::empty();
        if !self.current() || Instant::now() >= deadline {
            return Err(UNKNOWN);
        }
        let rc = handler(
            StbStringRef::from_str(request),
            &mut raw,
            self.destination.user_data(),
        );
        let len = raw.len;
        // SAFETY: the provider transfers ownership even on failure. Its exact
        // deallocator and library are pinned by this admission until drop.
        let reply = unsafe { OwnedString::from_raw(raw, Some(free)) };
        if rc != 0 || len > 65536 {
            return Err(FAILED);
        }
        let std::borrow::Cow::Borrowed(text) = reply.as_str_lossy() else {
            return Err(FAILED);
        };
        serde_json::from_str::<Value>(text).map_err(|_| FAILED)?;
        Ok(text.into())
    }
    fn run(self, id: &str, input: Value, timeout: u32) -> Result<String, i32> {
        let deadline = Instant::now() + Duration::from_millis(timeout.into());
        let (owner, caller) = self.caller.service_owner().ok_or(DENIED)?;
        let request = json!({
            "service":self.client.name, "version":self.client.version,
            "sessionId":self.session.0, "caller":caller, "ownerId":owner,
            "requestId":id, "input":input
        })
        .to_string();
        let permit = WORKERS.try_acquire().map_err(|_| BUSY)?;
        self.route
            .context
            .service_ids()
            .ok_or(UNAVAILABLE)?
            .reserve(RequestId {
                source: self.route.source.clone(),
                session: self.session.0.clone(),
                service: self.client.name.clone(),
                version: self.client.version,
                id: id.into(),
            })?;
        let (tx, rx) = mpsc::sync_channel(1);
        let admission = Arc::new(self);
        let worker = admission.clone();
        std::thread::Builder::new()
            .name("rpi-plugin-service".into())
            .spawn(move || {
                let _permit = permit;
                IN_SERVICE.set(true);
                let _ = tx.send(worker.execute(&request, deadline));
            })
            .map_err(|_| FAILED)?;
        let result = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .map_err(|_| UNKNOWN)?;
        if !admission.current() || Instant::now() >= deadline {
            return Err(UNKNOWN);
        }
        result
    }
}

pub(crate) extern "C" fn call(
    handle: *mut c_void,
    token: i64,
    id: StbStringRef,
    input: StbStringRef,
    timeout: u32,
    out: *mut StbString,
) -> i32 {
    guard_or(INVALID, || {
        if IN_SERVICE.get() {
            return BUSY;
        }
        let admission = match Admission::resolve(handle as usize, token) {
            Ok(a) => a,
            Err(code) => return code,
        };
        if out.is_null() && timeout == 0 && id.len == 0 && input.len == 0 {
            return 0;
        }
        if out.is_null() || !(1..=30_000).contains(&timeout) || id.len > 96 || input.len > 65536 {
            return INVALID;
        }
        // SAFETY: the caller lends these inputs until return. The worker uses
        // owned serialized data and never receives the caller's output slot.
        let (id, input) = unsafe { (id.as_str(), input.as_str()) };
        if !topic_valid(id) {
            return INVALID;
        }
        let Ok(input) = serde_json::from_str(input) else {
            return INVALID;
        };
        match admission.run(id, input, timeout) {
            Ok(text) => {
                // SAFETY: the caller supplies an exclusive, non-null output slot.
                unsafe {
                    *out = StbString::from_string(text);
                }
                0
            }
            Err(code) => code,
        }
    })
}

#[cfg(test)]
mod tests;
