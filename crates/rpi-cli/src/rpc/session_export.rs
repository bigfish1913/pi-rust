//! Serve a native export through bounded reads from a connection-owned file.

use std::io::{Read, Seek, SeekFrom};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use rpi_harness::agent_harness::AgentHarness;
use serde_json::{json, Value};

use crate::export::{export_session, ExportFormat};

const CHUNK_BYTES: u64 = 32 * 1024;

pub(crate) struct SessionExport {
    file: tempfile::NamedTempFile,
    id: String,
    bytes: u64,
    name: String,
}

impl SessionExport {
    pub(crate) async fn prepare(harness: &AgentHarness, request: &Value) -> Result<Self, String> {
        let (format, extension) = match request["format"].as_str() {
            None | Some("md" | "markdown") => (ExportFormat::Markdown, "md"),
            Some("html") => (ExportFormat::Html, "html"),
            Some("jsonl") => (ExportFormat::Jsonl, "jsonl"),
            _ => return Err("export format must be md, html, or jsonl".into()),
        };
        let file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        export_session(harness, format, file.path()).await?;
        let bytes = file
            .as_file()
            .metadata()
            .map_err(|error| error.to_string())?
            .len();
        let session_id = harness.session().storage().metadata().id;
        let name = harness
            .get_name()
            .await
            .map_err(|error| error.to_string())?;
        // Use only filename characters portable across the terminal clients.
        let stem = name.as_deref().unwrap_or_default().trim();
        let stem = if !stem.is_empty()
            && stem.len() <= 120
            && stem.chars().all(|character| {
                character.is_alphanumeric() || matches!(character, ' ' | '-' | '_')
            }) {
            stem
        } else {
            &session_id
        };
        Ok(Self {
            file,
            id: uuid::Uuid::new_v4().to_string(),
            bytes,
            name: format!("rpi-{stem}.{extension}"),
        })
    }
}

#[derive(Default)]
pub(crate) struct Exports(Option<SessionExport>);

impl Exports {
    pub(crate) fn start(&mut self, export: SessionExport) -> Value {
        let receipt = json!({"exportId":export.id,"bytes":export.bytes,"fileName":export.name});
        self.0 = Some(export);
        receipt
    }

    fn current(&mut self, request: &Value) -> Result<&mut SessionExport, String> {
        self.0
            .as_mut()
            .filter(|export| request["exportId"].as_str() == Some(&export.id))
            .ok_or_else(|| "session export has expired".into())
    }

    pub(crate) fn read(&mut self, request: &Value) -> Result<Value, String> {
        let export = self.current(request)?;
        let offset = request["offset"]
            .as_u64()
            .filter(|offset| *offset <= export.bytes)
            .ok_or("invalid session export offset")?;
        let end = offset + (export.bytes - offset).min(CHUNK_BYTES);
        let mut bytes = vec![0; (end - offset) as usize];
        let file = export.file.as_file_mut();
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| error.to_string())?;
        file.read_exact(&mut bytes)
            .map_err(|error| error.to_string())?;
        Ok(json!({"offset":offset,"nextOffset":end,"data":STANDARD.encode(bytes)}))
    }

    pub(crate) fn release(&mut self, request: &Value) -> Result<Value, String> {
        self.current(request)?;
        self.0 = None;
        Ok(json!({"released":true}))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn export_reads_are_bounded_repeatable_and_released_by_id() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let content = "表".repeat(CHUNK_BYTES as usize / 3 + 5);
        file.write_all(content.as_bytes()).unwrap();
        let mut exports = Exports::default();
        let receipt = exports.start(SessionExport {
            file,
            id: "fixture".into(),
            bytes: content.len() as u64,
            name: "rpi-fixture.md".into(),
        });
        assert_eq!(receipt["bytes"], content.len());
        let first_request = json!({"exportId":"fixture","offset":0});
        let first = exports.read(&first_request).unwrap();
        assert_eq!(first["nextOffset"], CHUNK_BYTES);
        assert_eq!(exports.read(&first_request).unwrap(), first);
        let last = exports
            .read(&json!({"exportId":"fixture","offset":CHUNK_BYTES}))
            .unwrap();
        assert_eq!(last["nextOffset"], content.len());
        let mut joined = STANDARD.decode(first["data"].as_str().unwrap()).unwrap();
        joined.extend(STANDARD.decode(last["data"].as_str().unwrap()).unwrap());
        assert_eq!(joined, content.as_bytes());
        assert!(exports.release(&json!({"exportId":"unrelated"})).is_err());
        assert_eq!(exports.release(&first_request).unwrap()["released"], true);
        assert!(exports.read(&first_request).is_err());
    }
}
