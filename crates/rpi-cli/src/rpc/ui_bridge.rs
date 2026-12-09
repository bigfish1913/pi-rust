//! Connection-scoped access to the existing extension UI mailboxes.

use std::sync::atomic::{AtomicU8, Ordering};

use rpi_extensions::{EditorTextMailbox, EditorTextMode, ExtensionStatusMailbox};
use serde_json::{json, Value};

pub(crate) const MAX_DRAFT_BYTES: usize = 65_536;
const STATUS: u8 = 1;
const DRAFT: u8 = 2;

pub(crate) struct ExtensionUi {
    status: ExtensionStatusMailbox,
    editor: EditorTextMailbox,
    subscriptions: AtomicU8,
}

impl ExtensionUi {
    pub(crate) fn new(status: ExtensionStatusMailbox, editor: EditorTextMailbox) -> Self {
        Self {
            status,
            editor,
            subscriptions: AtomicU8::new(0),
        }
    }

    pub(crate) fn configure(&self, request: &Value) -> Value {
        let status = request["status"] == true;
        let draft = request["draft"] == true;
        self.subscriptions.store(
            u8::from(status) * STATUS | u8::from(draft) * DRAFT,
            Ordering::Release,
        );
        if !draft {
            self.editor.set_draft("", 0);
        }
        json!({"status":status,"draft":draft})
    }

    pub(crate) fn draft(&self, request: &Value) -> Result<Value, String> {
        if self.subscriptions.load(Ordering::Acquire) & DRAFT == 0 {
            return Err("extension draft observation is disabled".into());
        }
        let text = request["text"]
            .as_str()
            .filter(|text| text.len() <= MAX_DRAFT_BYTES)
            .ok_or("editor draft must be at most 64 KiB")?;
        let cursor = request["cursor"]
            .as_u64()
            .and_then(|cursor| usize::try_from(cursor).ok())
            .filter(|cursor| text.is_char_boundary(*cursor))
            .ok_or("invalid editor cursor")?;
        self.editor.set_draft(text, cursor);
        Ok(json!({"updated":true}))
    }

    pub(crate) fn events(&self, previous: &mut Option<u64>) -> Vec<Value> {
        let enabled = self.subscriptions.load(Ordering::Acquire);
        let mut events = Vec::new();
        if enabled & STATUS != 0 {
            let revision = self.status.revision();
            if *previous != Some(revision) {
                let text = self.status.text();
                let end = text.floor_char_boundary(text.len().min(8192));
                events.push(json!({"type":"extension_status","text":&text[..end]}));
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
        self.editor.set_draft("", 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        bridge.configure(&json!({"status":true}));
        assert_eq!(bridge.events(&mut previous)[0]["text"], "ready");
        assert!(bridge.events(&mut previous).is_empty());
        assert!(bridge.draft(&draft).is_err());
        bridge.configure(&json!({"status":true,"draft":true}));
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
