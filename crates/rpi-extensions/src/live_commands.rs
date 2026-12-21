//! User-granted slash command families. The immutable registration owns the
//! callback. The live table contains only data and weak registration references.
use crate::{ActionBridge, PluginKeepalive, RegistrySnapshot, ToolCallContext};
use rpi_plugin_sdk::{
    callbacks::OwnedString,
    guard_or,
    live_commands::{CONFLICT, DENIED, INVALID, LIMIT, UNAVAILABLE},
    CommandHandlerFn, FreeStringFn, StbString, StbStringRef,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::c_void,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LiveCommandGrant {
    pub plugin: PathBuf,
    pub prefix: String,
}
#[derive(Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Definition {
    name: String,
    description: String,
    #[serde(default)]
    arguments: Vec<String>,
    #[serde(default)]
    data: Value,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    #[serde(default)]
    remove: Vec<i64>,
    #[serde(default)]
    commands: Vec<Definition>,
    #[serde(default)]
    update: bool,
    #[serde(default)]
    sync: bool,
}
fn valid_name(name: &str) -> bool {
    name.len() <= 96
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'-' | b'_'))
}
fn valid_text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 512 && !s.chars().any(char::is_control)
}
struct Handler {
    key: i64,
    invoke: CommandHandlerFn,
    free: FreeStringFn,
}
struct Permission {
    prefix: String,
    table: Weak<Table>,
    owner: u64,
}
#[derive(Default)]
pub(crate) struct Endpoint {
    handler: OnceLock<Handler>,
    permission: OnceLock<Permission>,
    closed: AtomicBool,
}
impl Endpoint {
    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(grant) = self.permission.get() {
            if let Some(table) = grant.table.upgrade() {
                let mut state = table.state.lock().unwrap_or_else(|e| e.into_inner());
                state.entries.retain(|_, entry| entry.owner != grant.owner);
                state.revision = state.revision.wrapping_add(1);
            }
        }
    }
}
struct Session {
    libraries: Weak<PluginKeepalive>,
    active: Arc<AtomicBool>,
    context: ToolCallContext,
    reserved: HashSet<String>,
}
#[derive(Default)]
pub(crate) struct Table {
    session: OnceLock<Session>,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    entries: BTreeMap<String, Arc<Entry>>,
    revision: u64,
}
struct Entry {
    definition: Definition,
    owner: u64,
    bridge: Weak<ActionBridge>,
    token: i64,
    generation: u64,
    size: usize,
}

/// A scoped command reference. Invocation rechecks the exact registration and
/// pins its library through the callback and provider-owned result cleanup.
#[derive(Clone)]
pub struct LiveCommand {
    table: Arc<Table>,
    entry: Arc<Entry>,
}
impl LiveCommand {
    pub fn name(&self) -> &str {
        &self.entry.definition.name
    }
    pub fn description(&self) -> &str {
        &self.entry.definition.description
    }
    pub fn arguments(&self) -> &[String] {
        &self.entry.definition.arguments
    }
    pub fn id(&self) -> String {
        self.entry.token.to_string()
    }
    pub fn invoke(&self, args: &str) -> Result<Value, String> {
        let stale = "live command expired";
        let session = self.table.session.get().ok_or(stale)?;
        let _guard = session.libraries.upgrade().ok_or(stale)?;
        let bridge = self.entry.bridge.upgrade().ok_or(stale)?;
        let handler = bridge.commands.handler.get().ok_or(stale)?;
        if args.len() > 65536 {
            return Err("live command arguments exceed 64 KiB".into());
        }
        let (id, generation) = session.context.event_session().ok_or(stale)?;
        let input = json!({
            "command":format!("/{}",self.name()), "args":args, "liveCommandId":self.id(),
            "sessionId":id, "data":self.entry.definition.data
        })
        .to_string();
        let mut out = StbString::empty();
        let owner = bridge.user_data();
        if !self.current(session, &bridge, generation) {
            return Err(stale.into());
        }
        let rc = (handler.invoke)(StbStringRef::from_str(&input), &mut out, owner);
        let len = out.len;
        // SAFETY: the callback transfers its result to the registered free
        // function, including on error. The library is still pinned here.
        let reply = unsafe { OwnedString::from_raw(out, Some(handler.free)) };
        if rc != 0 || len > 256 * 1024 {
            return Err("live command failed or reply exceeded 256 KiB".into());
        }
        let std::borrow::Cow::Borrowed(text) = reply.as_str_lossy() else {
            return Err("invalid command reply encoding".into());
        };
        if !session.active.load(Ordering::Acquire)
            || session.context.event_session() != Some((id, generation))
        {
            return Err(stale.into());
        }
        serde_json::from_str(text).map_err(|_| "invalid live command JSON reply".into())
    }
    fn current(&self, session: &Session, bridge: &ActionBridge, generation: u64) -> bool {
        let state = self.table.state.lock().unwrap_or_else(|e| e.into_inner());
        session.active.load(Ordering::Acquire)
            && bridge.is_active()
            && !bridge.commands.closed.load(Ordering::Acquire)
            && generation == self.entry.generation
            && session
                .context
                .event_session()
                .is_some_and(|(_, g)| g == generation)
            && state
                .entries
                .get(self.name())
                .is_some_and(|e| Arc::ptr_eq(e, &self.entry))
    }
}
impl RegistrySnapshot {
    pub fn live_commands(&self) -> Vec<LiveCommand> {
        let Some(session) = self.live_commands.session.get() else {
            return vec![];
        };
        let Some((_, generation)) = session.context.event_session() else {
            return vec![];
        };
        let state = self
            .live_commands
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.is_active() {
            return vec![];
        }
        state
            .entries
            .values()
            .filter(|entry| {
                entry.generation == generation
                    && entry.bridge.upgrade().is_some_and(|bridge| {
                        bridge.is_active() && !bridge.commands.closed.load(Ordering::Acquire)
                    })
            })
            .map(|entry| LiveCommand {
                table: self.live_commands.clone(),
                entry: entry.clone(),
            })
            .collect()
    }
    pub fn live_command(&self, name: &str) -> Option<LiveCommand> {
        let name = name.strip_prefix('/').unwrap_or(name);
        self.live_commands()
            .into_iter()
            .find(|command| command.name() == name)
    }
    pub fn live_command_revision(&self) -> (u64, u64) {
        let Some(session) = self.live_commands.session.get() else {
            return (0, 0);
        };
        let generation = session.context.event_session().map_or(0, |(_, g)| g);
        (
            generation,
            self.live_commands
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .revision,
        )
    }
}

pub(crate) extern "C" fn register(invoke: CommandHandlerFn, free: FreeStringFn) -> i64 {
    guard_or(INVALID, || {
        super::with_current_api(|api| {
            let bridge = api.action_bridge.as_ref()?;
            api.with_registry(|registry| {
                let key = ((uuid::Uuid::new_v4().as_u128() as i64) & i64::MAX).max(1);
                if bridge
                    .commands
                    .handler
                    .set(Handler { key, invoke, free })
                    .is_err()
                {
                    return CONFLICT;
                }
                registry.live_command_handlers += 1;
                key
            })
        })
        .flatten()
        .unwrap_or(UNAVAILABLE)
    })
}

pub(crate) fn activate<'a>(
    plugins: impl Iterator<Item = (&'a Path, &'a Arc<ActionBridge>)>,
    grants: &[LiveCommandGrant],
    reserved: Vec<String>,
    libraries: &Arc<PluginKeepalive>,
    snapshot: &RegistrySnapshot,
    context: ToolCallContext,
) -> Result<(), String> {
    if grants.len() > 128 {
        return Err("too many command grants".into());
    }
    let plugins: HashMap<_, _> = plugins.collect();
    let mut paths = HashSet::new();
    let mut prefixes: Vec<&str> = vec![];
    for grant in grants {
        let prefix = &grant.prefix;
        if !grant.plugin.is_absolute()
            || !paths.insert(&grant.plugin)
            || !valid_name(prefix)
            || !prefix.ends_with('-')
            || prefix.len() > 32
            || prefixes
                .iter()
                .any(|p| p.starts_with(prefix) || prefix.starts_with(p))
        {
            return Err("invalid or overlapping live command namespace".into());
        }
        prefixes.push(prefix);
    }
    let reserved = reserved
        .iter()
        .chain(snapshot.commands().iter().map(|c| &c.name))
        .chain(snapshot.suggester_names())
        .map(|name| name.trim_start_matches('/').to_owned())
        .collect();
    snapshot
        .live_commands
        .session
        .set(Session {
            libraries: Arc::downgrade(libraries),
            active: snapshot.active_flag().clone(),
            context,
            reserved,
        })
        .map_err(|_| "command table already installed")?;
    for grant in grants {
        let Some(bridge) = plugins.get(grant.plugin.as_path()) else {
            continue;
        };
        let Some(owner) = bridge.live_tool_owner() else {
            continue;
        };
        if bridge.commands.handler.get().is_some() {
            bridge
                .commands
                .permission
                .set(Permission {
                    owner,
                    prefix: grant.prefix.clone(),
                    table: Arc::downgrade(&snapshot.live_commands),
                })
                .map_err(|_| "command permission already installed")?;
        }
    }
    Ok(())
}

pub(crate) extern "C" fn edit(handle: *mut c_void, key: i64, request: StbStringRef) -> i64 {
    guard_or(INVALID, || {
        if request.len > 256 * 1024 {
            return LIMIT;
        }
        let Some(bridge) = ActionBridge::resolve_handle(handle as usize) else {
            return UNAVAILABLE;
        };
        if bridge.event_owner().is_none()
            || bridge.commands.handler.get().is_none_or(|h| h.key != key)
        {
            return DENIED;
        }
        let Some(grant) = bridge.commands.permission.get() else {
            return DENIED;
        };
        let Some(table) = grant.table.upgrade() else {
            return UNAVAILABLE;
        };
        // SAFETY: caller lends UTF-8 input during this call.
        let Ok(edit) = serde_json::from_str::<Edit>(unsafe { request.as_str() }) else {
            return INVALID;
        };
        table
            .apply(&bridge, grant, edit)
            .unwrap_or_else(|code| code)
    })
}
impl Table {
    fn apply(
        &self,
        bridge: &Arc<ActionBridge>,
        grant: &Permission,
        edit: Edit,
    ) -> Result<i64, i64> {
        static NEXT: AtomicI64 = AtomicI64::new(1);
        let session = self.session.get().ok_or(UNAVAILABLE)?;
        if edit.commands.len() > 128 || edit.remove.len() > 128 {
            return Err(LIMIT);
        }
        let mut added = Vec::new();
        let mut names = HashSet::new();
        for command in edit.commands {
            if !valid_name(&command.name)
                || !valid_text(&command.description)
                || command.arguments.len() > 32
                || !command.arguments.iter().all(|s| valid_text(s))
            {
                return Err(INVALID);
            }
            if !command.name.starts_with(&grant.prefix) || command.name == grant.prefix {
                return Err(DENIED);
            }
            if session.reserved.contains(&command.name) || !names.insert(command.name.clone()) {
                return Err(CONFLICT);
            }
            let size = command.name.len()
                + command.description.len()
                + command.arguments.iter().map(String::len).sum::<usize>()
                + command.data.to_string().len();
            if size > 16 * 1024 {
                return Err(LIMIT);
            }
            added.push((command, size));
        }
        let mut state = self.state.lock().map_err(|_| UNAVAILABLE)?;
        if !bridge.is_active()
            || bridge.commands.closed.load(Ordering::Acquire)
            || !session.active.load(Ordering::Acquire)
        {
            return Err(UNAVAILABLE);
        }
        let (_, generation) = session.context.event_session().ok_or(UNAVAILABLE)?;
        let mut next = state.entries.clone();
        if edit.sync {
            if edit.update || !edit.remove.is_empty() {
                return Err(INVALID);
            }
            // Keep the IDs of unchanged definitions, including on no-op refresh.
            next.retain(|_, entry| {
                entry.owner != grant.owner
                    || (entry.generation == generation
                        && added.iter().any(|(def, _)| def == &entry.definition))
            });
            added.retain(|(def, _)| {
                !next
                    .get(&def.name)
                    .is_some_and(|entry| entry.owner == grant.owner)
            });
            if next.len() == state.entries.len() && added.is_empty() {
                return Ok(0);
            }
        }
        if edit.update && (edit.remove.len() != 1 || added.len() != 1) {
            return Err(INVALID);
        }
        for token in edit.remove {
            let name = next
                .iter()
                .find(|(_, entry)| entry.token == token && entry.owner == grant.owner)
                .map(|(name, _)| name.clone())
                .ok_or(DENIED)?;
            if edit.update && (added[0].0.name != name || next[&name].generation != generation) {
                return Err(CONFLICT);
            }
            next.remove(&name);
        }
        next.retain(|_, entry| entry.generation == generation);
        if added.iter().any(|(def, _)| next.contains_key(&def.name)) {
            return Err(CONFLICT);
        }
        let total = next.values().map(|entry| entry.size).sum::<usize>()
            + added.iter().map(|(_, size)| size).sum::<usize>();
        if total > 256 * 1024
            || next.len() + added.len() > 128
            || !session.context.record_live_command_names(generation, names)
        {
            return Err(LIMIT);
        }
        let first = if added.is_empty() {
            0
        } else {
            let mut current = NEXT.load(Ordering::Relaxed);
            loop {
                let end = current.checked_add(added.len() as i64).ok_or(LIMIT)?;
                match NEXT.compare_exchange_weak(current, end, Ordering::Relaxed, Ordering::Relaxed)
                {
                    Ok(_) => break current,
                    Err(actual) => current = actual,
                }
            }
        };
        for (offset, (definition, size)) in added.into_iter().enumerate() {
            next.insert(
                definition.name.clone(),
                Arc::new(Entry {
                    definition,
                    owner: grant.owner,
                    bridge: Arc::downgrade(bridge),
                    token: first + offset as i64,
                    generation,
                    size,
                }),
            );
        }
        state.entries = next;

        state.revision = state.revision.wrapping_add(1);
        Ok(first)
    }
}

#[cfg(test)]
mod tests;
