//! One optional, bounded FIFO per committed extension session. No callbacks
//! under host locks, no detached worker owning a library between deliveries.
use crate::{ActionBridge, PluginKeepalive, ToolCallContext};
use rpi_plugin_sdk::{
    guard_or,
    plugin_events::{Handler, BUSY, DENIED, INVALID, UNAVAILABLE},
    StbStringRef,
};
use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{sync_channel, SyncSender},
        Arc, Mutex, OnceLock, Weak,
    },
};

/// A directed host grant for one topic and two exact library paths.
#[derive(serde::Deserialize, Hash, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginEventRoute {
    pub from: PathBuf,
    pub to: PathBuf,
    pub topic: String,
}

#[derive(Default)]
pub(crate) struct Endpoint {
    bindings: Mutex<HashMap<i64, Arc<Binding>>>,
    closed: AtomicBool,
}
struct Binding {
    topic: String,
    handler: Option<Handler>,
    active: AtomicBool,
    route: OnceLock<Outbound>,
}
struct Outbound {
    bridge: Weak<ActionBridge>,
    sender: SyncSender<Delivery>,
    targets: Vec<Target>,
    context: ToolCallContext,
    active: Arc<AtomicBool>,
}
#[derive(Clone)]
struct Target {
    handle: usize,
    listener: Arc<Binding>,
}
struct Delivery {
    publisher: Weak<Binding>,
    session: (String, u64),
    envelope: String,
    targets: Vec<Target>,
}
thread_local! {
    static IN_DELIVERY: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn topic_valid(topic: &str) -> bool {
    (1..=96).contains(&topic.len())
        && topic.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        })
}
impl Endpoint {
    fn declare(&self, topic: &str, handler: Option<Handler>) -> i64 {
        let mut bindings = self.bindings.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return UNAVAILABLE.into();
        }
        if bindings.len() >= 32 {
            return BUSY.into();
        }
        if bindings
            .values()
            .any(|b| b.topic == topic && b.handler.is_some() == handler.is_some())
        {
            return INVALID.into();
        }
        // Random capabilities keep an unrelated registration from using a
        // guessed opaque bridge handle as a publisher or unsubscribe token.
        let token = loop {
            let token = (uuid::Uuid::new_v4().as_u128() as i64) & i64::MAX;
            if token > 0 && !bindings.contains_key(&token) {
                break token;
            }
        };
        bindings.insert(
            token,
            Arc::new(Binding {
                topic: topic.into(),
                handler,
                active: AtomicBool::new(true),
                route: OnceLock::new(),
            }),
        );
        token
    }
    fn find(&self, topic: &str, subscriber: bool) -> Option<Arc<Binding>> {
        self.bindings
            .lock()
            .unwrap()
            .values()
            .find(|b| b.topic == topic && b.handler.is_some() == subscriber)
            .cloned()
    }
    fn revoke(&self, token: i64) -> i32 {
        if let Some(binding) = self.bindings.lock().unwrap().remove(&token) {
            binding.active.store(false, Ordering::Release);
            0
        } else {
            DENIED
        }
    }
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        for (_, binding) in self.bindings.lock().unwrap().drain() {
            binding.active.store(false, Ordering::Release);
        }
    }
}

pub(crate) extern "C" fn register(topic: StbStringRef, handler: Option<Handler>) -> i64 {
    guard_or(INVALID.into(), || {
        if topic.len > 96 {
            return INVALID.into();
        }
        // SAFETY: plugin lends valid input until this call returns.
        let topic = unsafe { topic.as_str() };
        if !topic_valid(topic) {
            return INVALID.into();
        }
        super::with_current_api(|api| {
            let bridge = api.action_bridge.as_ref()?;
            api.with_registry(|registry| {
                let token = bridge.plugin_events.declare(topic, handler);
                if token > 0 {
                    registry
                        .plugin_events
                        .push((topic.into(), handler.is_some()));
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
        if bridge.event_owner().is_none() {
            return UNAVAILABLE;
        }
        bridge.plugin_events.revoke(token)
    })
}
pub(crate) extern "C" fn publish(handle: *mut c_void, token: i64, payload: StbStringRef) -> i32 {
    guard_or(INVALID, || {
        if IN_DELIVERY.get() {
            return BUSY;
        }
        if payload.len > 65536 {
            return INVALID;
        }
        let Some(bridge) = ActionBridge::resolve_handle(handle as usize) else {
            return UNAVAILABLE;
        };
        let Some((owner, name)) = bridge.event_owner() else {
            return UNAVAILABLE;
        };
        let Some(binding) = bridge
            .plugin_events
            .bindings
            .lock()
            .unwrap()
            .get(&token)
            .cloned()
        else {
            return DENIED;
        };
        let Some(route) = binding.route.get() else {
            return DENIED;
        };
        if !route.active.load(Ordering::Acquire) || !binding.active.load(Ordering::Acquire) {
            return UNAVAILABLE;
        }
        let Some(session) = route.context.event_session() else {
            return UNAVAILABLE;
        };
        // SAFETY: the plugin lends these bytes for this call only.
        let Ok(data) = serde_json::from_str::<serde_json::Value>(unsafe { payload.as_str() })
        else {
            return INVALID;
        };
        let targets: Vec<_> = route
            .targets
            .iter()
            .filter(|t| t.listener.active.load(Ordering::Acquire))
            .cloned()
            .collect();
        if targets.is_empty() {
            return DENIED;
        }
        let envelope = serde_json::json!({
            "topic": binding.topic, "publisher": name, "ownerId": owner,
            "sessionId": session.0, "data": data
        })
        .to_string();
        let count = targets.len();
        match route.sender.try_send(Delivery {
            publisher: Arc::downgrade(&binding),
            targets,
            session,
            envelope,
        }) {
            Ok(()) => count as i32,
            Err(std::sync::mpsc::TrySendError::Full(_)) => BUSY,
            Err(_) => UNAVAILABLE,
        }
    })
}

fn deliver(event: Delivery, libraries: &Weak<PluginKeepalive>) {
    let Some(publisher) = event.publisher.upgrade() else {
        return;
    };
    let Some(route) = publisher.route.get() else {
        return;
    };
    for target in event.targets {
        let Some(_guard) = libraries.upgrade() else {
            return;
        };
        if !route
            .bridge
            .upgrade()
            .is_some_and(|bridge| bridge.is_active())
            || !route.active.load(Ordering::Acquire)
            || !publisher.active.load(Ordering::Acquire)
            || route.context.event_session().as_ref() != Some(&event.session)
        {
            return;
        }
        if !target.listener.active.load(Ordering::Acquire) {
            continue;
        }
        if let Some(handler) = target.listener.handler {
            IN_DELIVERY.set(true);
            let rc = handler(
                StbStringRef::from_str(&event.envelope),
                target.handle as *mut c_void,
            );
            IN_DELIVERY.set(false);
            if rc != 0 {
                tracing::warn!(rc,topic=%publisher.topic,"plugin event handler failed");
            }
        }
    }
}

pub(crate) fn activate<'a>(
    plugins: impl Iterator<Item = (&'a Path, &'a Arc<ActionBridge>)>,
    routes: &[PluginEventRoute],
    libraries: &Arc<PluginKeepalive>,
    active: &Arc<AtomicBool>,
    context: ToolCallContext,
) -> Result<(), String> {
    if routes.is_empty() {
        return Ok(());
    }
    if routes.len() > 128
        || routes.iter().any(|r| {
            !topic_valid(&r.topic) || !r.from.is_absolute() || !r.to.is_absolute() || r.from == r.to
        })
    {
        return Err("invalid plugin event route".into());
    }
    let plugins: HashMap<_, _> = plugins.collect();
    let mut sources = HashMap::new();
    let mut seen = HashSet::new();
    for grant in routes {
        if !seen.insert(grant) {
            continue;
        }
        let (Some(from), Some(to)) = (
            plugins.get(grant.from.as_path()),
            plugins.get(grant.to.as_path()),
        ) else {
            continue;
        };
        let Some(publisher) = from.plugin_events.find(&grant.topic, false) else {
            continue;
        };
        let Some(listener) = to.plugin_events.find(&grant.topic, true) else {
            continue;
        };
        if publisher.route.get().is_some() {
            return Err("plugin event routes already installed".into());
        }
        let (_, _, targets) = sources
            .entry((&grant.from, &grant.topic))
            .or_insert_with(|| (publisher, Arc::downgrade(from), Vec::new()));
        targets.push(Target {
            handle: to.user_data() as usize,
            listener,
        });
    }
    if sources.is_empty() {
        return Ok(());
    }
    let (sender, receiver) = sync_channel(64);
    let weak = Arc::downgrade(libraries);
    std::thread::Builder::new()
        .name("rpi-plugin-events".into())
        .spawn(move || {
            for event in receiver {
                deliver(event, &weak);
            }
        })
        .map_err(|e| e.to_string())?;
    for (publisher, bridge, targets) in sources.into_values() {
        publisher
            .route
            .set(Outbound {
                bridge,
                sender: sender.clone(),
                targets,
                context: context.clone(),
                active: active.clone(),
            })
            .map_err(|_| "plugin event routes already installed")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{registry::ExtensionRegistry, HostApi, NullDiagnostics};
    use rpi_plugin_sdk::{plugin_events as sdk, PluginApi};
    use std::{
        sync::{
            mpsc::{channel, Receiver, Sender},
            LazyLock,
        },
        time::Duration,
    };
    type Receipt = (serde_json::Value, Sender<()>);
    static RECEIVERS: LazyLock<Mutex<HashMap<usize, Sender<Receipt>>>> =
        LazyLock::new(Default::default);
    rpi_plugin_sdk::plugin_event_handler! {
        fn record(input,owner){
            // Synchronous republishing cannot create an unbounded feedback loop.
            if publish(owner, 0, StbStringRef::from_str("{}")) != BUSY {return 1;}
            let (release,wait)=channel();
            let receipt=(serde_json::from_str(input).unwrap(),release);
            let sender=RECEIVERS.lock().unwrap().get(&(owner as usize)).cloned().unwrap();
            sender.send(receipt).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            0
        }
    }
    rpi_plugin_sdk::plugin_event_handler! {fn failed(_input,_owner){1}}
    struct Fixture {
        root: Arc<ActionBridge>,
        source: Arc<HostApi>,
        listener: Arc<HostApi>,
        api: PluginApi,
        reader: PluginApi,
        publisher: i64,
        subscription: i64,
        received: Receiver<Receipt>,
        context: ToolCallContext,
        libraries: Arc<PluginKeepalive>,
    }
    impl Fixture {
        fn new() -> Self {
            let root = ActionBridge::new(
                tokio::runtime::Handle::current(),
                Arc::new(crate::actions::runtime_tests::Host::default()),
            );
            let plugin = |name| {
                HostApi::with_action_bridge(
                    name,
                    ExtensionRegistry::new(),
                    Arc::new(NullDiagnostics),
                    root.clone(),
                )
            };
            let source = plugin("sender");
            let listener = plugin("receiver");
            let api = source.build_vtable();
            let reader = listener.build_vtable();
            let publisher = {
                let _guard = crate::enter_current_api(&source);
                sdk::publisher(&api, "todo.changed").unwrap()
            };
            let subscription = {
                let _guard = crate::enter_current_api(&listener);
                sdk::subscribe(&reader, "todo.changed", record).unwrap()
            };
            let (tx, received) = channel();
            RECEIVERS
                .lock()
                .unwrap()
                .insert(reader.user_data as usize, tx);
            let context = ToolCallContext::new("project");
            context.set_session_id("session");
            Self {
                root,
                source,
                listener,
                api,
                reader,
                publisher,
                subscription,
                received,
                context,
                libraries: PluginKeepalive::empty(),
            }
        }
        fn route(&self) {
            let dir = std::env::current_dir().unwrap();
            let from = dir.join("sender");
            let to = dir.join("receiver");
            let route = || PluginEventRoute {
                from: from.clone(),
                to: to.clone(),
                topic: "todo.changed".into(),
            };
            let plugins = [
                (from.as_path(), self.source.action_bridge.as_ref().unwrap()),
                (to.as_path(), self.listener.action_bridge.as_ref().unwrap()),
            ];
            let active = Arc::new(AtomicBool::new(true));
            let install = |routes: &[PluginEventRoute]| {
                activate(
                    plugins.into_iter(),
                    routes,
                    &self.libraries,
                    &active,
                    self.context.clone(),
                )
            };
            assert!(install(&[
                route(),
                PluginEventRoute {
                    topic: "*".into(),
                    ..route()
                }
            ])
            .is_err());
            install(&[PluginEventRoute {
                topic: "wrong.topic".into(),
                ..route()
            }])
            .unwrap();
            assert_eq!(self.send("{}"), Err(DENIED));
            install(&[route(), route()]).unwrap();
        }
        fn send(&self, body: &str) -> Result<usize, i32> {
            sdk::publish(&self.api, self.publisher, body)
        }
        fn recv(&self) -> Receipt {
            self.received.recv_timeout(Duration::from_secs(3)).unwrap()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            RECEIVERS
                .lock()
                .unwrap()
                .remove(&(self.reader.user_data as usize));
        }
    }
    #[tokio::test]
    async fn explicit_paths_owner_tokens_and_host_envelope() {
        let f = Fixture::new();
        let other = Fixture::new();
        assert_eq!(f.send("{}"), Err(DENIED));
        assert_eq!(sdk::publisher(&f.api, "late"), Err(UNAVAILABLE));
        assert_eq!(sdk::unregister(&other.reader, f.subscription), Err(DENIED));
        f.route();
        assert_eq!(sdk::publish(&other.api, f.publisher, "{}"), Err(DENIED));
        assert_eq!(f.send("not json"), Err(INVALID));
        assert_eq!(f.send(&"a".repeat(65537)), Err(INVALID));
        let child = f
            .source
            .action_bridge
            .as_ref()
            .unwrap()
            .for_invocation(true, Default::default());
        {
            let _guard = child.enter_invocation();
            assert_eq!(f.send("{}"), Err(UNAVAILABLE));
        }
        assert_eq!(
            f.send(r#"{"publisher":"spoof","topic":"SessionStart","ownerId":0}"#),
            Ok(1)
        );
        let (event, done) = f.recv();
        assert_eq!(event["publisher"], "sender");
        assert_eq!(event["sessionId"], "session");
        assert_eq!(
            event["ownerId"],
            f.source
                .action_bridge
                .as_ref()
                .unwrap()
                .live_tool_owner()
                .unwrap()
        );
        assert_eq!(event["topic"], "todo.changed");
        assert_eq!(event["data"]["publisher"], "spoof");
        assert!(other.received.try_recv().is_err());
        done.send(()).unwrap();
        sdk::unregister(&f.reader, f.subscription).unwrap();
        assert_eq!(f.send("{}"), Err(DENIED));
        assert_eq!(sdk::unregister(&f.reader, f.subscription), Err(DENIED));
        sdk::unregister(&f.api, f.publisher).unwrap();
        assert_eq!(f.send("{}"), Err(DENIED));
    }
    #[tokio::test]
    async fn slow_subscriber_bounds_queue_and_old_generations_are_dropped() {
        let f = Fixture::new();
        f.route();
        assert_eq!(f.send("1"), Ok(1));
        let (_, done) = f.recv();
        for _ in 0..64 {
            assert_eq!(f.send("2"), Ok(1));
        }
        assert_eq!(f.send("3"), Err(BUSY));
        f.context.set_session_id("next");
        f.context.set_session_id("session");
        done.send(()).unwrap();
        for _ in 0..200 {
            if f.send("4") == Ok(1) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let (event, done) = f.recv();
        assert_eq!(event["data"], 4);
        f.send("5").unwrap();
        f.root.invalidate();
        done.send(()).unwrap();
        assert_eq!(f.send("6"), Err(UNAVAILABLE));
        assert!(f.received.recv_timeout(Duration::from_millis(100)).is_err());
    }
    #[tokio::test]
    async fn declarations_are_bounded_and_cannot_be_cached_as_lazy_tools() {
        let f = Fixture::new();
        let _guard = crate::enter_current_api(&f.listener);
        for bad in ["", "a..b", "*", "a/b", "a b"] {
            assert_eq!(sdk::subscribe(&f.reader, bad, failed), Err(INVALID));
        }
        assert_eq!(
            sdk::subscribe(&f.reader, "todo.changed", failed),
            Err(INVALID)
        );
        for i in 1..32 {
            sdk::subscribe(&f.reader, &format!("topic{i}"), failed).unwrap();
        }
        assert_eq!(sdk::subscribe(&f.reader, "extra", failed), Err(BUSY));
        let inventory = f.listener.take_registry().unwrap().registration_inventory();
        assert_eq!(inventory.plugin_events.len(), 32);
        assert_eq!(inventory.plugin_events[0], ("todo.changed".into(), true));
        let mut old = f.reader;
        old.struct_size = core::mem::offset_of!(PluginApi, register_plugin_event) as u32;
        assert_eq!(sdk::publisher(&old, "todo.changed"), Err(UNAVAILABLE));
        assert_eq!(sdk::publish(&old, 1, "{}"), Err(UNAVAILABLE));
        assert_eq!(sdk::unregister(&old, 1), Err(UNAVAILABLE));
    }

    #[tokio::test]
    async fn fanout_survives_errors_and_revocation_suppresses_queued_callbacks() {
        let f = Fixture::new();
        let failed_plugin = HostApi::with_action_bridge(
            "other",
            ExtensionRegistry::new(),
            Arc::new(NullDiagnostics),
            f.root.clone(),
        );
        {
            let _guard = crate::enter_current_api(&failed_plugin);
            sdk::subscribe(&failed_plugin.build_vtable(), "todo.changed", failed).unwrap();
        }
        let dir = std::env::current_dir().unwrap();
        let from = dir.join("sender");
        let to = dir.join("receiver");
        let other = dir.join("other");
        let plugins = [
            (from.as_path(), f.source.action_bridge.as_ref().unwrap()),
            (to.as_path(), f.listener.action_bridge.as_ref().unwrap()),
            (
                other.as_path(),
                failed_plugin.action_bridge.as_ref().unwrap(),
            ),
        ];
        let routes = [other.clone(), to.clone()].map(|to| PluginEventRoute {
            from: from.clone(),
            to,
            topic: "todo.changed".into(),
        });
        activate(
            plugins.into_iter(),
            &routes,
            &f.libraries,
            &Arc::new(AtomicBool::new(true)),
            f.context.clone(),
        )
        .unwrap();
        let exact = format!("\"{}\"", "a".repeat(65534));
        assert_eq!(f.send(&exact), Ok(2));
        let (event, release) = f.recv();
        assert_eq!(event["data"].as_str().unwrap().len(), 65534);
        assert_eq!(f.send("1"), Ok(2));
        sdk::unregister(&f.reader, f.subscription).unwrap();
        release.send(()).unwrap();
        assert_eq!(f.send("2"), Ok(1));
        assert!(f.received.recv_timeout(Duration::from_millis(100)).is_err());
        f.source
            .action_bridge
            .as_ref()
            .unwrap()
            .plugin_events
            .close();
        assert_eq!(f.send("3"), Err(DENIED));
    }
}
