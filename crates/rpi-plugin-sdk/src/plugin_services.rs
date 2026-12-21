//! Explicitly routed plugin services. See `docs/plugin-services.md`.
use crate::{callbacks, BeforeAgentStartFn, FreeStringFn, PluginApi, StbString, StbStringRef};
use std::ffi::c_void;

pub type Register =
    extern "C" fn(StbStringRef, u32, Option<BeforeAgentStartFn>, FreeStringFn) -> i64;
pub type Call =
    extern "C" fn(*mut c_void, i64, StbStringRef, StbStringRef, u32, *mut StbString) -> i32;
pub const UNAVAILABLE: i32 = -1;
pub const INVALID: i32 = -2;
pub const DENIED: i32 = -3;
pub const BUSY: i32 = -4;
pub const DUPLICATE: i32 = -5;
/// The deadline passed or a registration retired after admission. Do not replay.
pub const UNKNOWN: i32 = -6;
/// The provider failed or produced an invalid reply. Effects are possible.
pub const FAILED: i32 = -7;

fn supported(api: &PluginApi) -> bool {
    api.struct_size as usize
        >= core::mem::offset_of!(PluginApi, unregister_plugin_service)
            + core::mem::size_of::<usize>()
}
fn declare(
    api: &PluginApi,
    name: &str,
    version: u32,
    handler: Option<BeforeAgentStartFn>,
) -> Result<i64, i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let token = api.register_plugin_service.ok_or(UNAVAILABLE)?(
        StbStringRef::from_str(name),
        version,
        handler,
        callbacks::free_string,
    );
    if token > 0 {
        Ok(token)
    } else {
        Err(token as i32)
    }
}
/// Declare a provider during initialization. Use `string_handler!` with the
/// original provider registration handle. The host frees its JSON reply.
pub fn provide(
    api: &PluginApi,
    name: &str,
    version: u32,
    handler: BeforeAgentStartFn,
) -> Result<i64, i32> {
    declare(api, name, version, Some(handler))
}
/// Declare an import during initialization. The user must grant a route separately.
pub fn require(api: &PluginApi, name: &str, version: u32) -> Result<i64, i32> {
    declare(api, name, version, None)
}
/// Check this import without executing the provider or reserving an ID.
pub fn available(api: &PluginApi, token: i64) -> bool {
    supported(api)
        && api.call_plugin_service.is_some_and(|call| {
            call(
                api.user_data,
                token,
                StbStringRef::empty(),
                StbStringRef::empty(),
                0,
                std::ptr::null_mut(),
            ) == 0
        })
}
/// Blocking call for a plugin worker or explicit command. Use a fresh ID for
/// each intended operation. A timeout never means the work was rolled back.
pub fn call(
    api: &PluginApi,
    token: i64,
    id: &str,
    input: &str,
    timeout_ms: u32,
) -> Result<String, i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let mut out = StbString::empty();
    let status = api.call_plugin_service.ok_or(UNAVAILABLE)?(
        api.user_data,
        token,
        StbStringRef::from_str(id),
        StbStringRef::from_str(input),
        timeout_ms,
        &mut out,
    );
    // SAFETY: call transfers its host allocation exactly once on return.
    let reply = unsafe { callbacks::OwnedString::from_raw(out, Some(api.free_string)) };
    if status == 0 {
        Ok(reply.to_string_lossy())
    } else {
        Err(status)
    }
}
/// Revoke a provider or an import. In-flight operations may still finish.
pub fn unregister(api: &PluginApi, token: i64) -> Result<(), i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    match api.unregister_plugin_service.ok_or(UNAVAILABLE)?(api.user_data, token) {
        0 => Ok(()),
        code => Err(code),
    }
}
