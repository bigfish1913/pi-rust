//! Registration-scoped custom JSON events. See `docs/plugin-events.md`.
use crate::{PluginApi, StbStringRef};
use std::ffi::c_void;

/// Borrowed JSON envelope and the subscriber's original `PluginApi::user_data`.
/// Return zero on success. Callbacks must not unwind or retain borrowed bytes.
pub type Handler = extern "C" fn(StbStringRef, *mut c_void) -> i32;

/// No compatible host or inactive registration.
pub const UNAVAILABLE: i32 = -1;
/// Unknown topic, malformed payload or invalid declaration.
pub const INVALID: i32 = -2;
/// No explicit route or a revoked token.
pub const DENIED: i32 = -3;
/// Registration limit, full queue or recursive publication.
pub const BUSY: i32 = -4;

fn supported(api: &PluginApi) -> bool {
    api.struct_size as usize
        >= core::mem::offset_of!(PluginApi, unregister_plugin_event) + core::mem::size_of::<usize>()
}
fn register(api: &PluginApi, topic: &str, handler: Option<Handler>) -> Result<i64, i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let token =
        api.register_plugin_event.ok_or(UNAVAILABLE)?(StbStringRef::from_str(topic), handler);
    if token > 0 {
        Ok(token)
    } else {
        Err(token as i32)
    }
}
/// Declare a publisher during registration. The token alone grants no route.
pub fn publisher(api: &PluginApi, topic: &str) -> Result<i64, i32> {
    register(api, topic, None)
}
/// Subscribe during registration. The host injects the publisher identity.
pub fn subscribe(api: &PluginApi, topic: &str, handler: Handler) -> Result<i64, i32> {
    register(api, topic, Some(handler))
}
/// Returns the queued recipient count. Delivery is best effort, without replay.
pub fn publish(api: &PluginApi, token: i64, payload: &str) -> Result<usize, i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let rc = api.publish_plugin_event.ok_or(UNAVAILABLE)?(
        api.user_data,
        token,
        StbStringRef::from_str(payload),
    );
    if rc < 0 {
        Err(rc)
    } else {
        Ok(rc as usize)
    }
}
/// Retire one publisher or listener. An already admitted callback may finish.
pub fn unregister(api: &PluginApi, token: i64) -> Result<(), i32> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    match api.unregister_plugin_event.ok_or(UNAVAILABLE)?(api.user_data, token) {
        0 => Ok(()),
        rc => Err(rc),
    }
}

/// Define a panic-contained borrowed JSON event callback.
#[macro_export]
macro_rules! plugin_event_handler {
    (fn $name:ident($input:ident,$owner:ident) $body:block) => {
        extern "C" fn $name(raw: $crate::StbStringRef, $owner: *mut ::std::ffi::c_void) -> i32 {
            $crate::guard_or(1, || {
                // SAFETY: the host lends this UTF-8 buffer until callback return.
                let $input = unsafe { raw.as_str() };
                $body
            })
        }
    };
}
