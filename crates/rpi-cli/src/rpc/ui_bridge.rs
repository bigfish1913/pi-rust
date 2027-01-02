//! Connection-scoped access to the existing extension UI mailboxes.

mod completion;

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rpi_extensions::{EditorTextMailbox, EditorTextMode, ExtensionStatusMailbox};
use serde_json::{json, Value};

pub(crate) const MAX_DRAFT_BYTES: usize = 65_536;
const STATUS: u8 = 1;
const DRAFT: u8 = 2;
const WORKSPACE: u8 = 4;
const COMMANDS: u8 = 8;

/// Track the generation without holding a plugin image or a session lock
/// between polls. A reload can restart the revision at the same number.
#[derive(Default)]
pub(crate) struct CommandChanges {
    snapshot: Option<std::sync::Weak<rpi_extensions::RegistrySnapshot>>,
    revision: (u64, u64),
    reloads: u64,
}
impl CommandChanges {
    pub(crate) fn changed(
        &mut self,
        ui: &ExtensionUi,
        cell: Option<&crate::session::ExtensionSessionCell>,
    ) -> bool {
        if ui.subscriptions.load(Ordering::Acquire) & COMMANDS == 0 {
            return false;
        }
        let reloads = ui.reloads.load(Ordering::Acquire);
        let reloaded = std::mem::replace(&mut self.reloads, reloads) != reloads;
        let current = cell.and_then(|cell| cell.lock().ok()?.snapshot_arc());
        let Some(snapshot) = current else {
            return self.snapshot.take().is_some() || reloaded;
        };
        let revision = snapshot.live_command_revision();
        let weak = Arc::downgrade(&snapshot);
        if !reloaded
            && self.snapshot.as_ref().is_some_and(|old| old.ptr_eq(&weak))
            && self.revision == revision
        {
            return false;
        }
        self.snapshot = Some(weak);
        self.revision = revision;
        true
    }
}

// A side thread can outlive the window. Keep the wire snapshot bounded and
// select display fields explicitly; the host still owns the full history.
pub(crate) fn side_view(view: Option<Value>) -> Value {
    let Some(mut view) = view else {
        return Value::Null;
    };
    let turns = view["turns"].take();
    // Native already bounds retained side history and each active reply.
    // Omit redundant top-level text, but retain every admitted turn.
    json!({"threadId":view["threadId"],"owner":view["owner"],"focusRevision":view["focusRevision"],"status":view["status"],"turns":turns,"queued":view["queued"].as_array().map(Vec::len).unwrap_or_default(),"historyTruncated":view["historyTruncated"]})
}

pub(crate) struct ExtensionUi {
    status: ExtensionStatusMailbox,
    started: std::time::Instant,
    editor: EditorTextMailbox,
    subscriptions: AtomicU8,
    reloads: AtomicU64,
    paths: OnceLock<rpi_tui::FilePathAutocompleteProvider>,
    prompt: Mutex<Option<Arc<rpi_extensions::RegistrySnapshot>>>,
}

impl ExtensionUi {
    pub(crate) fn new(status: ExtensionStatusMailbox, editor: EditorTextMailbox) -> Self {
        Self {
            status,
            started: std::time::Instant::now(),
            editor,
            subscriptions: AtomicU8::new(0),
            reloads: AtomicU64::new(0),
            paths: OnceLock::new(),
            prompt: Mutex::new(None),
        }
    }

    /// Report a command change once a reload has settled. Without plugins there
    /// is no registry snapshot to compare, so a skills-only reload would go
    /// unreported. With plugins, the registry is swapped before skills and
    /// prompts are installed, so the first change can precede them.
    pub(crate) fn reload_finished(&self) {
        self.reloads.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn configure(
        &self,
        request: &Value,
        snapshot: Option<&Arc<rpi_extensions::RegistrySnapshot>>,
        owned: bool,
    ) -> Value {
        let status = request["status"] == true;
        let draft = request["draft"] == true;
        let command_changes = request["commandChanges"] == true;
        self.subscriptions.store(
            (u8::from(status) * STATUS)
                | (u8::from(draft) * DRAFT)
                | (u8::from(owned && request["workspace"] == true) * WORKSPACE)
                | (u8::from(command_changes) * COMMANDS),
            Ordering::Release,
        );
        if !draft {
            self.editor.set_draft("", 0);
        }
        if !draft {
            self.set_prompt(None);
        }
        let shortcuts = snapshot
            .filter(|s| draft && !s.handlers_for(rpi_plugin_sdk::EventTag::Input).is_empty())
            .into_iter()
            .flat_map(|s| s.shortcuts())
            .map(|s| s.key.as_str())
            .collect::<Vec<_>>();
        json!({"status":status,"draft":draft,"commandChanges":command_changes,"shortcuts":shortcuts,"markdown":owned && snapshot.is_some_and(|s| !s.renderers_of(rpi_extensions::RegisteredRendererKind::Markdown).is_empty())})
    }

    pub(crate) fn workspace_enabled(&self) -> bool {
        self.subscriptions.load(Ordering::Acquire) & WORKSPACE != 0
    }

    pub(crate) fn draft(&self, request: &Value) -> Result<Value, String> {
        if self.subscriptions.load(Ordering::Acquire) & DRAFT == 0 {
            return Err("extension draft observation is disabled".into());
        }
        let (text, cursor) = Self::draft_fields(request)?;
        self.editor.set_draft(text, cursor);
        Ok(json!({"updated":true}))
    }

    fn draft_fields(request: &Value) -> Result<(&str, usize), String> {
        let text = request["text"]
            .as_str()
            .filter(|text| text.len() <= MAX_DRAFT_BYTES)
            .ok_or("editor draft must be at most 64 KiB")?;
        let cursor = request["cursor"]
            .as_u64()
            .and_then(|cursor| usize::try_from(cursor).ok())
            .filter(|cursor| text.is_char_boundary(*cursor))
            .ok_or("invalid editor cursor")?;
        Ok((text, cursor))
    }

    pub(crate) fn input(
        &self,
        kind: &str,
        request: &Value,
        context: &crate::session::ReloadContext,
    ) -> Result<Value, String> {
        if self.subscriptions.load(Ordering::Acquire) & DRAFT == 0 {
            return Err("local extension input is disabled".into());
        }
        if kind == "read_extension_panels" && self.workspace_enabled() {
            return self.panels_page(
                request["revision"]
                    .as_u64()
                    .ok_or("missing panel revision")?,
                request["offset"]
                    .as_u64()
                    .and_then(|offset| offset.try_into().ok())
                    .ok_or("invalid panel offset")?,
            );
        }
        if kind == "extension_document_frame" && self.workspace_enabled() {
            return Ok(crate::interactive_tui::pet::document_frame(
                &self.status,
                request["width"].as_u64().unwrap_or(80).min(1000) as usize,
                request["height"].as_u64().unwrap_or(24).min(1000) as usize,
                (self.started.elapsed().as_millis() / 320) as u64,
            ));
        }
        if kind == "complete_editor" {
            let (text, cursor) = Self::draft_fields(request)?;
            let paths = self.paths.get_or_init(|| {
                rpi_tui::FilePathAutocompleteProvider::with_root(context.cwd.clone())
            });
            return Ok(completion::suggest(
                &context.extension_session,
                paths,
                text,
                cursor,
            ));
        }
        let snapshot = context
            .extension_session
            .lock()
            .map_err(|_| "extension session is unavailable")?
            .snapshot_arc();
        match kind {
            "render_markdown" => {
                let texts = request["blocks"]
                    .as_array()
                    .filter(|v| v.len() <= 256)
                    .ok_or("invalid Markdown blocks")?;
                let transform = crate::interactive_tui::build_markdown_transformer(snapshot);
                let mut result = Vec::with_capacity(texts.len());
                let mut size = 0;
                for block in texts {
                    let raw = block.as_str().ok_or("invalid Markdown block")?;
                    let rendered = transform.as_ref().map(|f| f(raw)).filter(|s| s != raw);
                    size += rendered.as_ref().map_or(0, String::len);
                    if size > 1024 * 1024 {
                        return Err("Markdown result exceeds frame budget".into());
                    }
                    result.push(rendered);
                }
                Ok(json!({"blocks":result}))
            }
            "extension_key" => completion::key(snapshot.as_deref(), request),
            "extension_prompt" => {
                let open = request["open"]
                    .as_bool()
                    .ok_or("expected prompt visibility")?;
                self.set_prompt(snapshot.filter(|_| open));
                Ok(json!({"open":open}))
            }
            _ => Err("unrecognized extension input".into()),
        }
    }

    fn set_prompt(&self, next: Option<Arc<rpi_extensions::RegistrySnapshot>>) {
        use rpi_plugin_sdk::EventTag;
        let mut current = self.prompt.lock().expect("extension prompt");
        if current
            .as_ref()
            .zip(next.as_ref())
            .is_some_and(|(a, b)| Arc::ptr_eq(a, b))
        {
            return;
        }
        let previous = std::mem::replace(&mut *current, next.clone());
        drop(current);
        if let Some(snapshot) = previous.filter(|s| s.is_active()) {
            rpi_extensions::dispatch_empty_event(&snapshot, EventTag::UiPromptEnd);
        }
        if let Some(snapshot) = next {
            rpi_extensions::dispatch_empty_event(&snapshot, EventTag::UiPromptStart);
        }
    }

    fn panels_page(&self, revision: u64, offset: usize) -> Result<Value, String> {
        if self.status.revision() != revision {
            return Err("panel snapshot changed".into());
        }
        let specs = self.status.rpc_panels();
        if offset > specs.len() || self.status.revision() != revision {
            return Err("panel snapshot changed".into());
        }
        let mut panels = Vec::new();
        let mut visibility = json!({});
        let mut bytes = 0;
        let total = specs.len();
        for (index, spec) in specs.into_values().enumerate() {
            if matches!(
                spec.layout,
                rpi_extensions::PanelLayout::EditorAbove
                    | rpi_extensions::PanelLayout::EditorBelow
                    | rpi_extensions::PanelLayout::Footer
            ) && (!spec.title.trim().is_empty()
                || spec.lines.iter().any(|s| !s.trim().is_empty()))
            {
                if let Some(key) = match spec.footer_visibility {
                    rpi_extensions::FooterVisibility::Hidden => Some("hidden"),
                    rpi_extensions::FooterVisibility::Context => Some("context"),
                    _ => None,
                } {
                    let threshold = spec.min_screen_width.max(4) as u64;
                    visibility[key] = json!(visibility[key]
                        .as_u64()
                        .map_or(threshold, |v| v.min(threshold)));
                }
            }
            if index != offset + panels.len() {
                continue;
            }
            let value = serde_json::to_value(spec).map_err(|e| e.to_string())?;
            let size = value.to_string().len();
            if panels.is_empty() || bytes + size <= 384 * 1024 {
                panels.push(value);
                bytes += size;
            }
        }
        let end = offset + panels.len();
        Ok(
            json!({"type":"extension_panels","panels":panels,"footerVisibility":visibility,"revision":revision,"nextOffset":(end<total).then_some(end)}),
        )
    }

    pub(crate) fn events(&self, previous: &mut Option<u64>) -> Vec<Value> {
        let enabled = self.subscriptions.load(Ordering::Acquire);
        let mut events = Vec::new();
        if enabled & STATUS != 0 {
            let revision = self.status.revision();
            if *previous != Some(revision) {
                let document =
                    self.workspace_enabled() && crate::interactive_tui::pet::active(&self.status);
                let text = if document {
                    self.status.text_except(&["rpi.pet"])
                } else {
                    self.status.text()
                };
                let mut end = text.len().min(8192);
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                events.push(
                    json!({"type":"extension_status","text":&text[..end],"document":document}),
                );
                if self.workspace_enabled() {
                    if let Ok(page) = self.panels_page(revision, 0) {
                        events.push(page);
                    } else {
                        return events;
                    }
                }
                *previous = Some(revision);
            }
        } else {
            *previous = None;
        }
        if enabled & DRAFT != 0 {
            for _ in 0..8 {
                let Some(edit) = self.editor.take_pending() else {
                    break;
                };
                if edit.text.len() > MAX_DRAFT_BYTES {
                    events.push(json!({"type":"extension_ui_request","method":"notify",
                        "message":"Extension editor edit exceeds the draft limit"}));
                    continue;
                }
                let mode = match edit.mode {
                    EditorTextMode::Replace => "replace",
                    EditorTextMode::Append => "append",
                };
                events.push(json!({"type":"extension_editor_edit","mode":mode,"text":edit.text,"autoSendMs":edit.auto_send_ms}));
            }
        }
        events
    }
}

impl Drop for ExtensionUi {
    fn drop(&mut self) {
        self.set_prompt(None);
        self.editor.set_draft("", 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_snapshot_forwards_normalized_rgb_and_theme_colors() {
        let status = ExtensionStatusMailbox::new();
        status
            .component(1, json!({"op":"register","id":"meter"}))
            .unwrap();
        status
            .component(
                1,
                json!({"op":"update","id":"meter","text":"50% low",
            "highlights":[{"text":"50%","color":"#Aa00FF"},{"text":"low","color":"warning"}]}),
            )
            .unwrap();
        let bridge = ExtensionUi::new(status.clone(), EditorTextMailbox::new());
        let page = bridge.panels_page(status.revision(), 0).unwrap();
        assert_eq!(
            page["panels"][0]["highlights"],
            json!([
                {"text":"50%","color":"#aa00ff"},{"text":"low","color":"warning"}
            ])
        );
    }

    #[test]
    fn large_panel_snapshot_is_complete_and_cursors_are_revision_bound() {
        let status = ExtensionStatusMailbox::new();
        let lines = vec!["p".repeat(2000); 64].join("\n");
        for id in ["a", "b", "c", "d"] {
            status
                .component(1, json!({"op":"register","id":id,"slot":"editor.above"}))
                .unwrap();
            status
                .component(1, json!({"op":"update","id":id,"title":id,"text":lines}))
                .unwrap();
        }
        let bridge = ExtensionUi::new(status.clone(), EditorTextMailbox::new());
        let rev = status.revision();
        let first = bridge.panels_page(rev, 0).unwrap();
        let offset = first["nextOffset"].as_u64().unwrap() as usize;
        let second = bridge.panels_page(rev, offset).unwrap();
        let titles: Vec<_> = [&first, &second]
            .into_iter()
            .flat_map(|p| p["panels"].as_array().unwrap())
            .map(|p| p["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles, ["a", "b", "c", "d"]);
        assert!(second["nextOffset"].is_null());
        status.remove_owner(1);
        assert!(bridge.panels_page(rev, offset).is_err());
    }

    #[test]
    fn command_changes_are_opted_in_and_detect_reload_at_same_revision() {
        let session = || {
            rpi_extensions::ExtensionSession::from_parts(
                Arc::new(rpi_extensions::ExtensionRegistry::new().snapshot()),
                rpi_extensions::PluginKeepalive::empty(),
                Vec::new(),
                None,
            )
        };
        let cell = Arc::new(Mutex::new(session()));
        let ui = ExtensionUi::new(ExtensionStatusMailbox::new(), EditorTextMailbox::new());
        let mut changes = CommandChanges::default();
        let request = json!({"commandChanges":true});
        assert!(!changes.changed(&ui, Some(&cell)));
        // Neither a local shell nor any other owned surface is required.
        let configured = ui.configure(&request, None, false);
        assert_eq!(configured["commandChanges"], true);
        assert!(changes.changed(&ui, Some(&cell)));
        assert!(!changes.changed(&ui, Some(&cell)));
        // A finished reload counts even when the registry is unchanged.
        ui.reload_finished();
        assert!(changes.changed(&ui, Some(&cell)));
        assert!(!changes.changed(&ui, Some(&cell)));
        *cell.lock().unwrap() = session();
        assert!(changes.changed(&ui, Some(&cell)));
        *cell.lock().unwrap() = rpi_extensions::ExtensionSession::none();
        assert!(changes.changed(&ui, Some(&cell)));
        assert!(!changes.changed(&ui, Some(&cell)));
    }

    #[test]
    fn publishes_status_and_byte_aligned_drafts_only_after_opt_in() {
        let status = ExtensionStatusMailbox::new();
        let editor = EditorTextMailbox::new();
        status.set("fixture", "ready");
        editor
            .handle(json!({"text":"追加","mode":"append","autoSendMs":20}))
            .unwrap();
        let bridge = ExtensionUi::new(status, editor.clone());
        let mut previous = None;
        let draft = json!({"text":"例","cursor":3});
        assert!(bridge.events(&mut previous).is_empty());
        assert!(bridge.draft(&draft).is_err());
        bridge.configure(&json!({"status":true}), None, false);
        assert_eq!(bridge.events(&mut previous)[0]["text"], "ready");
        assert!(bridge.events(&mut previous).is_empty());
        assert!(bridge.draft(&draft).is_err());
        bridge.configure(&json!({"status":true,"draft":true}), None, false);
        assert!(bridge.draft(&json!({"text":"例","cursor":1})).is_err());
        assert!(bridge.draft(&draft).is_ok());
        assert_eq!(editor.draft().cursor, 3);
        assert_eq!(
            bridge.events(&mut previous),
            vec![json!({"type":"extension_editor_edit",
            "mode":"append","text":"追加","autoSendMs":20})]
        );
        drop(bridge);
        assert!(editor.draft().text.is_empty());
    }
}
