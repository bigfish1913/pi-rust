use crate::interactive_tui::{extension_arguments::ExtensionArgumentProvider, plugin_autocomplete};
use crate::session::ExtensionSessionCell;
use rpi_extensions::RegistrySnapshot;
use rpi_plugin_sdk::EventTag;
use rpi_tui::{AutocompleteProvider, FilePathAutocompleteProvider};
use serde_json::{json, Value};

pub(super) fn suggest(
    session: &ExtensionSessionCell,
    paths: &FilePathAutocompleteProvider,
    text: &str,
    cursor: usize,
) -> Value {
    // Live arguments are registration metadata. Resolve them independently
    // of the legacy terminal's static completion provider.
    if let Some(prefix) = text.get(..cursor).and_then(|s| s.strip_prefix('/')) {
        if let Some((name, rest)) = prefix.split_once(char::is_whitespace) {
            let current = session.lock().ok().and_then(|s| s.snapshot_arc());
            if let Some(command) = current.and_then(|s| s.live_command(name)) {
                let arg = rest.trim_start();
                let items = command
                    .arguments()
                    .iter()
                    .filter(|s| s.starts_with(arg) && s.as_str() != arg)
                    .map(|s| json!({"text":s,"space":true}))
                    .collect::<Vec<_>>();
                return json!({"start":cursor-arg.len(),"end":cursor,"items":items,"liveArguments":true,"liveCommandId":command.id()});
            }
        }
    }
    let arguments = ExtensionArgumentProvider::new(session.clone());
    let slash_name =
        text[..cursor].starts_with('/') && !text[..cursor].contains(char::is_whitespace);
    let suggestions = arguments
        .get_suggestions(text, cursor)
        .or_else(|| {
            plugin_autocomplete::providers(session.clone())
                .iter()
                .find_map(|p| p.get_suggestions(text, cursor))
        })
        .or_else(|| {
            if slash_name {
                None
            } else {
                paths.get_suggestions(text, cursor)
            }
        });
    let retry = text
        .strip_prefix('/')
        .and_then(|rest| rest.split_whitespace().next())
        .is_some_and(|name| {
            session
                .lock()
                .ok()
                .and_then(|s| s.snapshot_arc())
                .is_some_and(|s| s.argument_suggester(&name.to_ascii_lowercase()).is_some())
        });
    let Some(mut s) = suggestions else {
        return json!({"retry":retry});
    };
    if s.is_path {
        let (_, end) =
            crate::interactive_tui::autocomplete::path_token_bounds(text, s.start, cursor);
        if end > cursor {
            let whole = paths.get_suggestions(text, end);
            s.items.retain(|item| {
                whole
                    .as_ref()
                    .is_some_and(|w| w.items.iter().any(|i| i.text == item.text))
            });
            s.end = end;
        }
    }
    let mut items = Vec::new();
    let mut bytes = 0;
    for item in s.items.into_iter().take(50) {
        let row = json!({"text":item.text,"label":item.label,"description":item.description,"space":item.insert_space,"directory":item.is_directory});
        bytes += row.to_string().len();
        if bytes > 48 * 1024 {
            break;
        }
        items.push(row);
    }
    json!({"start":s.start,"end":s.end,"items":items,"path":s.is_path,"retry":retry})
}

pub(super) fn key(snapshot: Option<&RegistrySnapshot>, request: &Value) -> Result<Value, String> {
    let key = request["key"].as_str().ok_or("expected shortcut key")?;
    let kind = request["kind"]
        .as_str()
        .filter(|k| matches!(*k, "press" | "repeat" | "release"))
        .ok_or("expected shortcut key event")?;
    let claimed = snapshot.filter(|s| s.has_shortcut(key)).is_some_and(|s| {
        let event = json!({"type":"key","key":key,"kind":kind,"ctrl":request["ctrl"] == true,"shift":request["shift"] == true,"alt":request["alt"] == true});
        rpi_extensions::dispatch_data_event_claiming(s, EventTag::Input, &event.to_string())
    });
    Ok(json!({"claimed":claimed}))
}
