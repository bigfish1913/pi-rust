//! The last unacknowledged queue recall on this RPC connection.

use rpi_agent::AgentMessage;
use serde_json::{json, Value};

// The legacy response mirrors data in `result`. Allow room for both copies,
// JSON escaping and the relay envelope even on the stock TCP server.
const CHUNK_BYTES: usize = 32 * 1024;

#[derive(Default)]
pub(crate) struct ReclaimedDrafts(Option<Batch>);

struct Batch {
    id: String,
    messages: Vec<AgentMessage>,
    encoded: Option<(usize, String)>,
}

impl ReclaimedDrafts {
    pub fn available(&self) -> Result<(), String> {
        if self.0.is_some() {
            return Err("read and release the previous recalled drafts first".into());
        }
        Ok(())
    }

    pub fn store(&mut self, messages: impl IntoIterator<Item = AgentMessage>) -> Value {
        let messages: Vec<_> = messages.into_iter().collect();
        if !messages.is_empty() {
            self.0 = Some(Batch {
                id: uuid::Uuid::new_v4().to_string(),
                messages,
                encoded: None,
            });
        }
        self.manifest()
    }

    fn manifest(&self) -> Value {
        self.0.as_ref().map_or(
            Value::Null,
            |batch| json!({"batchId":batch.id,"count":batch.messages.len()}),
        )
    }

    pub fn read(&mut self, msg: &Value) -> Result<Value, String> {
        if msg.get("batchId").is_none() {
            return Ok(self.manifest());
        }
        let batch = self
            .0
            .as_mut()
            .filter(|batch| msg["batchId"].as_str() == Some(batch.id.as_str()))
            .ok_or("unknown recalled draft batch")?;
        let index = number(&msg["index"]).ok_or("invalid recalled draft index")?;
        let offset = number(&msg["offset"]).ok_or("invalid recalled draft offset")?;
        if batch
            .encoded
            .as_ref()
            .is_none_or(|(cached, _)| *cached != index)
        {
            let message = batch
                .messages
                .get(index)
                .ok_or("unknown recalled draft index")?;
            let mut drafts =
                crate::extensions_actions::queued_message_payloads(std::slice::from_ref(message));
            let draft = drafts
                .pop()
                .ok_or("recalled draft contains no user input")?;
            batch.encoded = Some((index, draft.to_string()));
        }
        let (_, encoded) = batch.encoded.as_ref().expect("draft was encoded");
        if offset >= encoded.len() || !encoded.is_char_boundary(offset) {
            return Err("invalid recalled draft offset".into());
        }
        let mut end = (offset + CHUNK_BYTES).min(encoded.len());
        while !encoded.is_char_boundary(end) {
            end -= 1;
        }
        let next = (end < encoded.len()).then_some(end);
        Ok(json!({"chunk":&encoded[offset..end],"nextOffset":next}))
    }

    pub fn release(&mut self, msg: &Value) -> Result<Value, String> {
        let id = msg["batchId"]
            .as_str()
            .ok_or("missing recalled draft batch ID")?;
        if self.0.as_ref().is_some_and(|batch| batch.id != id) {
            return Err("unknown recalled draft batch".into());
        }
        self.0 = None;
        Ok(json!({"released":true}))
    }
}

fn number(value: &Value) -> Option<usize> {
    usize::try_from(value.as_u64()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_preserve_utf8_and_require_release_before_another_recall() {
        let text = "🌎\n".repeat(CHUNK_BYTES);
        let mut drafts = ReclaimedDrafts::default();
        let empty = drafts.read(&json!({})).unwrap();
        assert_eq!(empty, Value::Null);
        let manifest = drafts.store([rpi_ai::UserMessage::new(text.as_str(), 0).into()]);
        assert!(drafts.available().is_err());
        assert_eq!(drafts.read(&json!({})).unwrap(), manifest);
        let mut offset = 0;
        let mut decoded = String::new();
        loop {
            let page = drafts
                .read(&json!({"batchId":manifest["batchId"], "index":0, "offset":offset}))
                .unwrap();
            let chunk = page["chunk"].as_str().unwrap();
            assert!(chunk.len() <= CHUNK_BYTES);
            decoded.push_str(chunk);
            let Some(next) = number(&page["nextOffset"]) else {
                break;
            };
            assert_eq!(next, decoded.len());
            offset = next;
        }
        assert_eq!(
            serde_json::from_str::<Value>(&decoded).unwrap()["text"],
            text
        );
        assert!(drafts.release(&json!({"batchId":"another"})).is_err());
        assert_eq!(drafts.release(&manifest).unwrap()["released"], true);
        assert_eq!(drafts.release(&manifest).unwrap()["released"], true);
        assert!(drafts.available().is_ok());
    }
}
