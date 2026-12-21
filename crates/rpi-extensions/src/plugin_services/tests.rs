use super::*;
use crate::{registry::ExtensionRegistry, HostApi, NullDiagnostics};
use rpi_plugin_sdk::{plugin_services as sdk, PluginApi};
use std::sync::{mpsc::Sender, LazyLock};

// Hold a real foreign callback until the test releases it, independently
// of whether its caller has already timed out.
type Gate = Sender<Sender<()>>;
static GATES: LazyLock<Mutex<HashMap<usize, Gate>>> = LazyLock::new(Default::default);
rpi_plugin_sdk::string_handler! {
    fn provider(input,out,owner) {
        let request:Value=serde_json::from_str(input).unwrap();
        match request["input"].as_str(){
            Some("wait")=>{
                let sender=GATES.lock().unwrap().get(&(owner as usize)).unwrap().clone();
                let (release,wait)=mpsc::channel();
                sender.send(release).unwrap();
                wait.recv_timeout(Duration::from_secs(4)).unwrap();
            }
            Some("reenter")=>{
                let code=call(owner,0,StbStringRef::empty(),StbStringRef::empty(),0,std::ptr::null_mut());
                return i32::from(!out.write(code.to_string()));
            }
            Some("invalid")=>return i32::from(!out.write("oops".into())),
            Some("error")=>{out.write("{}".into());return 1;}
            Some("huge")=>return i32::from(!out.write("0".repeat(65537))),
            _=>{}
        }
        i32::from(!out.write(request.to_string()))
    }
}
struct Fixture {
    root: Arc<ActionBridge>,
    client: Arc<HostApi>,
    server: Arc<HostApi>,
    api: PluginApi,
    token: i64,
    provider: i64,
    context: ToolCallContext,
    active: Arc<AtomicBool>,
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
        let client = plugin("caller");
        let server = plugin("provider");
        let api = client.build_vtable();
        let token = {
            let _guard = crate::enter_current_api(&client);
            sdk::require(&api, "todo.create", 1).unwrap()
        };
        let provider = {
            let _guard = crate::enter_current_api(&server);
            sdk::provide(&server.build_vtable(), "todo.create", 1, provider).unwrap()
        };
        let context = ToolCallContext::new("project");
        context.set_session_id("current");
        Self {
            root,
            client,
            server,
            api,
            token,
            provider,
            context,
            active: Arc::new(AtomicBool::new(true)),
            libraries: PluginKeepalive::empty(),
        }
    }
    fn grant(&self, version: u32) -> PluginServiceRoute {
        let dir = std::env::current_dir().unwrap();
        PluginServiceRoute {
            from: dir.join("client"),
            to: dir.join("server"),
            service: "todo.create".into(),
            version,
        }
    }
    fn install(&self, grants: &[PluginServiceRoute]) -> Result<(), String> {
        let paths = self.grant(1);
        activate(
            [
                (
                    paths.from.as_path(),
                    self.client.action_bridge.as_ref().unwrap(),
                ),
                (
                    paths.to.as_path(),
                    self.server.action_bridge.as_ref().unwrap(),
                ),
            ]
            .into_iter(),
            grants,
            &self.libraries,
            &self.active,
            self.context.clone(),
        )
    }
    fn request(&self, id: &str, input: &str) -> Result<String, i32> {
        sdk::call(&self.api, self.token, id, input, 1000)
    }
    fn waiting(&self, timeout: u32) -> (std::thread::JoinHandle<Result<String, i32>>, Sender<()>) {
        let (entered, receiver) = mpsc::channel();
        let handle = self.server.build_vtable().user_data as usize;
        GATES.lock().unwrap().insert(handle, entered);
        let api = self.api;
        let token = self.token;
        let thread =
            std::thread::spawn(move || sdk::call(&api, token, "waiting", "\"wait\"", timeout));
        let release = receiver.recv_timeout(Duration::from_secs(3)).unwrap();
        GATES.lock().unwrap().remove(&handle);
        (thread, release)
    }
}
#[tokio::test]
async fn routes_are_explicit_versioned_and_bound_to_registration() {
    let f = Fixture::new();
    let other = Fixture::new();
    assert!(!sdk::available(&f.api, f.token));
    assert_eq!(f.request("id", "{}"), Err(DENIED));
    assert!(f.install(&[f.grant(1), f.grant(1)]).is_err());
    f.install(&[f.grant(2)]).unwrap();
    assert!(!sdk::available(&f.api, f.token));
    f.install(&[f.grant(1)]).unwrap();
    assert!(sdk::available(&f.api, f.token));
    assert_eq!(sdk::unregister(&other.api, f.token), Err(DENIED));
    assert_eq!(sdk::call(&other.api, f.token, "x", "{}", 1000), Err(DENIED));
    let invocation = f
        .client
        .action_bridge
        .as_ref()
        .unwrap()
        .for_invocation(false, Default::default());
    {
        let _entered = invocation.enter_invocation();
        assert_eq!(f.request("id", "{}"), Err(DENIED));
    }
    let reply = f
        .request("id", r#"{"caller":"spoof","sessionId":"wrong"}"#)
        .unwrap();
    let event: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(event["caller"], "caller");
    assert_eq!(event["sessionId"], "current");
    assert_eq!(event["version"], 1);
    assert_eq!(event["input"]["caller"], "spoof");
    assert_eq!(event["requestId"], "id");
    assert_eq!(f.request("id", "null"), Err(DUPLICATE));
    assert_eq!(
        f.request("nested", "\"reenter\"").unwrap(),
        BUSY.to_string()
    );
    sdk::unregister(&f.server.build_vtable(), f.provider).unwrap();
    assert!(!sdk::available(&f.api, f.token));
    assert!(f.request("after", "{}").is_err());
    sdk::unregister(&f.api, f.token).unwrap();
    assert_eq!(f.request("new", "{}"), Err(DENIED));
}
#[tokio::test]
async fn timeout_and_withdrawal_do_not_replay_or_release_the_library_early() {
    let f = Fixture::new();
    f.install(&[f.grant(1)]).unwrap();
    let (thread, release) = f.waiting(250);
    assert_eq!(f.request("waiting", "{}"), Err(DUPLICATE));
    assert_eq!(thread.join().unwrap(), Err(UNKNOWN));
    assert_eq!(f.request("waiting", "{}"), Err(DUPLICATE));
    let weak = Arc::downgrade(&f.libraries);
    drop(f);
    assert!(weak.upgrade().is_some());
    release.send(()).unwrap();
    for _ in 0..100 {
        if weak.upgrade().is_none() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(weak.upgrade().is_none());
    let f = Fixture::new();
    f.install(&[f.grant(1)]).unwrap();
    let (thread, release) = f.waiting(2000);
    sdk::unregister(&f.server.build_vtable(), f.provider).unwrap();
    release.send(()).unwrap();
    assert_eq!(thread.join().unwrap(), Err(UNKNOWN));
    assert!(!sdk::available(&f.api, f.token));

    let f = Fixture::new();
    f.install(&[f.grant(1)]).unwrap();
    let (thread, release) = f.waiting(2000);
    f.context.set_session_id("another");
    f.context.set_session_id("current");
    release.send(()).unwrap();
    assert_eq!(thread.join().unwrap(), Err(UNKNOWN));
    assert_eq!(f.request("waiting", "{}"), Err(DUPLICATE));
    f.root.invalidate();
    assert!(!sdk::available(&f.api, f.token));
}
#[tokio::test]
async fn rejects_partial_sdk_slots_bad_payloads_and_excessive_declarations() {
    let f = Fixture::new();
    f.install(&[f.grant(1)]).unwrap();
    let mut old = f.api;
    old.struct_size = core::mem::offset_of!(PluginApi, register_plugin_service) as u32;
    assert!(!sdk::available(&old, f.token));
    assert_eq!(sdk::require(&old, "todo.create", 1), Err(UNAVAILABLE));
    assert_eq!(sdk::call(&old, f.token, "id", "{}", 1), Err(UNAVAILABLE));
    for id in ["", "a b", "*", "a..b"] {
        assert_eq!(f.request(id, "{}"), Err(INVALID));
    }
    for input in ["oops", "", &"x".repeat(65537)] {
        assert_eq!(f.request("id", input), Err(INVALID));
    }
    for timeout in [0, 30001] {
        assert_eq!(
            sdk::call(&f.api, f.token, "id", "{}", timeout),
            Err(INVALID)
        );
    }
    for mode in ["invalid", "huge", "error"] {
        assert_eq!(f.request(mode, &json!(mode).to_string()), Err(FAILED));
    }
    let _guard = crate::enter_current_api(&f.client);
    assert_eq!(sdk::require(&f.api, "todo.create", 1), Err(INVALID));
    assert_eq!(sdk::require(&f.api, "todo.create", 0), Err(INVALID));
    for n in 2..=32 {
        sdk::require(&f.api, "todo.create", n).unwrap();
    }
    assert_eq!(sdk::require(&f.api, "extra", 1), Err(BUSY));
    let inventory = f.client.take_registry().unwrap().registration_inventory();
    assert_eq!(inventory.services.len(), 32);
}

#[test]
fn request_ids_never_evict_earlier_admissions() {
    let ids = CallIds::default();
    let source = Arc::new(PathBuf::from("caller"));
    let key = |id: usize| RequestId {
        source: source.clone(),
        session: "session".into(),
        service: "example".into(),
        version: 1,
        id: id.to_string(),
    };
    for id in 0..4096 {
        ids.reserve(key(id)).unwrap();
    }
    assert_eq!(ids.reserve(key(4096)), Err(BUSY));
    assert_eq!(ids.reserve(key(0)), Err(DUPLICATE));
}
