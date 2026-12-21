//! Runtime slash commands. See `docs/live-commands.md` for the wire contract.
use crate::{callbacks, CommandHandlerFn, PluginApi, StbStringRef};

pub const UNAVAILABLE: i64 = -1;
pub const INVALID: i64 = -2;
pub const DENIED: i64 = -3;
pub const CONFLICT: i64 = -4;
pub const LIMIT: i64 = -5;

fn supported(api: &PluginApi) -> bool {
    api.struct_size as usize
        >= core::mem::offset_of!(PluginApi, edit_live_commands) + core::mem::size_of::<usize>()
}
/// During plugin registration declare one shared callback. Keep the returned
/// key private with that instance's vtable. Authorization is checked at publish.
pub fn register_handler(api: &PluginApi, handler: CommandHandlerFn) -> Result<i64, i64> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let key =
        api.register_live_command_handler.ok_or(UNAVAILABLE)?(handler, callbacks::free_string);
    if key > 0 {
        Ok(key)
    } else {
        Err(key)
    }
}
/// Submit an atomic edit. A successful insertion returns its first positive
/// token. Pure withdrawal returns zero. All errors preserve the previous set.
pub fn edit(api: &PluginApi, key: i64, json: &str) -> Result<i64, i64> {
    if !supported(api) {
        return Err(UNAVAILABLE);
    }
    let code = api.edit_live_commands.ok_or(UNAVAILABLE)?(
        api.user_data,
        key,
        StbStringRef::from_str(json),
    );
    if code >= 0 {
        Ok(code)
    } else {
        Err(code)
    }
}
#[cfg(feature = "json")]
mod helpers {
    use super::*;
    use serde_json::{json, Value};
    /// Each command has a bare `name`, `description`, optional `arguments`
    /// (literal completion candidates) and optional callback-private `data`.
    pub fn replace_live_commands(
        api: &PluginApi,
        key: i64,
        remove: &[i64],
        commands: &[Value],
    ) -> Result<Vec<i64>, i64> {
        let batch = json!({"remove":remove,"commands":commands}).to_string();
        let first = edit(api, key, &batch)?;
        Ok((0..commands.len()).map(|i| first + i as i64).collect())
    }
    /// Reconcile this registration's entire set atomically. Unchanged
    /// definitions retain their IDs. Passing an empty list withdraws all.
    pub fn sync_live_commands(api: &PluginApi, key: i64, commands: &[Value]) -> Result<(), i64> {
        edit(
            api,
            key,
            &json!({"sync":true,"commands":commands}).to_string(),
        )
        .map(|_| ())
    }
    pub fn register_command_live(api: &PluginApi, key: i64, command: &Value) -> Result<i64, i64> {
        edit(api, key, &json!({"commands":[command]}).to_string())
    }
    /// Replace one definition under the same name. The old token expires.
    pub fn update_command_live(
        api: &PluginApi,
        key: i64,
        token: i64,
        command: &Value,
    ) -> Result<i64, i64> {
        edit(
            api,
            key,
            &json!({"remove":[token],"commands":[command],"update":true}).to_string(),
        )
    }
    pub fn unregister_command_live(api: &PluginApi, key: i64, token: i64) -> Result<(), i64> {
        edit(api, key, &json!({"remove":[token]}).to_string()).map(|_| ())
    }
}
#[cfg(feature = "json")]
pub use helpers::*;
