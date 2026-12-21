use super::*;
use crate::{registry::ExtensionRegistry, HostApi, NullDiagnostics};
use rpi_plugin_sdk::{live_commands as sdk, PluginApi};

rpi_plugin_sdk::string_handler! {
    fn handler(input, out, owner) {
        let mut request:Value=serde_json::from_str(input).unwrap();
        request["bound"]=json!(!owner.is_null());
        i32::from(!out.write(request.to_string()))
    }
}
struct Fixture {
    a: Arc<HostApi>,
    b: Arc<HostApi>,
    api: PluginApi,
    key: i64,
    other: i64,
    context: ToolCallContext,
    snapshot: RegistrySnapshot,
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
        let a = plugin("a");
        let b = plugin("b");
        let api = a.build_vtable();
        let declare = |host: &Arc<HostApi>| {
            let _guard = crate::enter_current_api(host);
            let key = sdk::register_handler(&host.build_vtable(), handler).unwrap();
            assert_eq!(
                sdk::register_handler(&host.build_vtable(), handler),
                Err(CONFLICT)
            );
            assert_eq!(
                host.take_registry()
                    .unwrap()
                    .registration_inventory()
                    .live_command_handlers,
                1
            );
            key
        };
        let key = declare(&a);
        let other = declare(&b);
        let context = ToolCallContext::new("project");
        context.set_session_id("initial");
        let mut registry = ExtensionRegistry::new();
        registry.register_command(
            "/a-static".into(),
            "original".into(),
            handler,
            std::ptr::null_mut(),
        );
        Self {
            a,
            b,
            api,
            key,
            other,
            context,
            snapshot: registry.snapshot(),
            libraries: PluginKeepalive::empty(),
        }
    }
    fn activate(&self, second: &str) -> Result<(), String> {
        let root = std::env::current_dir().unwrap();
        let a = root.join("a");
        let b = root.join("b");
        let plugins = [
            (a.as_path(), self.a.action_bridge.as_ref().unwrap()),
            (b.as_path(), self.b.action_bridge.as_ref().unwrap()),
        ];
        let grants = [
            LiveCommandGrant {
                plugin: a.clone(),
                prefix: "a-".into(),
            },
            LiveCommandGrant {
                plugin: b.clone(),
                prefix: second.into(),
            },
        ];
        activate(
            plugins.into_iter(),
            &grants,
            vec!["/a-alias".into(), "a-template".into()],
            &self.libraries,
            &self.snapshot,
            self.context.clone(),
        )
    }
}
fn def(name: &str) -> Value {
    json!({"name":name,"description":"test","arguments":["show","status"],"data":{"id":42}})
}

#[tokio::test]
async fn command_owner_identity_and_stale_invocation() {
    let f = Fixture::new();
    let api = &f.api;
    let mut old = *api;
    old.struct_size = std::mem::offset_of!(PluginApi, register_live_command_handler) as u32;
    assert_eq!(sdk::register_handler(&old, handler), Err(UNAVAILABLE));
    assert_eq!(sdk::edit(&old, 1, "{}"), Err(UNAVAILABLE));
    assert_eq!(
        sdk::register_command_live(api, f.key, &def("a-first")),
        Err(DENIED)
    );
    assert!(f.activate("a-long-").is_err());
    f.activate("b-").unwrap();
    assert_eq!(sdk::register_handler(api, handler), Err(UNAVAILABLE));
    assert_eq!(
        sdk::register_command_live(api, f.other, &def("a-first")),
        Err(DENIED)
    );
    let token = sdk::register_command_live(api, f.key, &def("a-first")).unwrap();
    let old = f.snapshot.live_command("/a-first").unwrap();
    assert_eq!(old.id(), token.to_string());
    assert_eq!(old.arguments(), ["show", "status"]);
    let result = old.invoke("a  b").unwrap();
    assert_eq!(
        result,
        json!({"command":"/a-first","args":"a  b","sessionId":"initial","data":{"id":42},"liveCommandId":token.to_string(),"bound":true})
    );
    assert_eq!(
        sdk::unregister_command_live(&f.b.build_vtable(), f.other, token),
        Err(DENIED)
    );
    assert_eq!(
        sdk::update_command_live(api, f.key, token, &def("a-renamed")),
        Err(CONFLICT)
    );
    let changed = sdk::update_command_live(api, f.key, token, &def("a-first")).unwrap();
    assert_ne!(changed, token);
    assert!(old.invoke("").is_err());
    let current = f.snapshot.live_command("a-first").unwrap();
    sdk::unregister_command_live(api, f.key, changed).unwrap();
    assert!(current.invoke("").is_err());
    assert!(f.snapshot.live_commands().is_empty());
    assert!(f.context.was_live_command("/a-first"));
}
#[tokio::test]
async fn batch_preserves_original_on_failed_validation_and_sync_keeps_unchanged_ids() {
    let f = Fixture::new();
    f.activate("b-").unwrap();
    let api = &f.api;
    let set = [def("a-one"), def("a-two")];
    let ids = sdk::replace_live_commands(api, f.key, &[], &set).unwrap();
    let one = f.snapshot.live_command("a-one").unwrap();
    let revision = f.snapshot.live_command_revision();
    for name in [
        "a-static",
        "a-template",
        "a-alias",
        "b-other",
        "a-",
        "a-\n",
        "/a-b",
        "skill:abc",
    ] {
        assert!(sdk::replace_live_commands(api, f.key, &ids, &[def("a-good"), def(name)]).is_err());
    }
    assert_eq!(
        sdk::replace_live_commands(api, f.key, &ids, &[def("a-x"), def("a-x")]),
        Err(CONFLICT)
    );
    let mut large = def("a-big");
    large["data"] = json!("X".repeat(16384));
    assert_eq!(sdk::register_command_live(api, f.key, &large), Err(LIMIT));
    assert_eq!(
        sdk::sync_live_commands(api, f.key, &vec![def("a-x"); 129]),
        Err(LIMIT)
    );
    sdk::sync_live_commands(api, f.key, &set).unwrap();
    assert_eq!(revision, f.snapshot.live_command_revision());
    assert!(one.invoke("").is_ok());
    sdk::sync_live_commands(api, f.key, &[def("a-one"), def("a-three")]).unwrap();
    assert_eq!(
        f.snapshot.live_command("a-one").unwrap().id(),
        ids[0].to_string()
    );
    assert!(f.snapshot.live_command("a-two").is_none());
    assert!(f.snapshot.live_command("a-three").is_some());
    f.context.set_session_id("swapped");
    assert!(one.invoke("").is_err());
    assert!(f.snapshot.live_commands().is_empty());
    sdk::sync_live_commands(api, f.key, &set).unwrap();
    let command = f.snapshot.live_command("a-two").unwrap();
    assert_eq!(command.invoke("").unwrap()["sessionId"], "swapped");
    f.snapshot.active_flag().store(false, Ordering::Release);
    assert!(command.invoke("").is_err());
    assert!(f.snapshot.live_commands().is_empty());
    assert_eq!(sdk::sync_live_commands(api, f.key, &[]), Err(UNAVAILABLE));
}
