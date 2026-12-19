//! Optional capture of raw inbound device traffic, for building test fixtures.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::entity::Timestamp;

/// Appends every recorded frame as one JSON line to `<dir>/<source>.jsonl`.
/// Meant for short capture sessions (`--record <dir>`), not for production.
#[derive(Debug)]
pub struct Recorder {
    dir: PathBuf,
    files: Mutex<Vec<(String, File)>>,
}

impl Recorder {
    pub fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        Ok(Self {
            dir: dir.to_owned(),
            files: Mutex::default(),
        })
    }

    /// `source` names the file (e.g. `z2m`), `label` says where the frame
    /// came from (a topic or a device address). Payloads that are JSON are
    /// stored as JSON, anything else as a string.
    pub fn record(&self, source: &str, label: &str, payload: &[u8]) {
        let payload = serde_json::from_slice::<Value>(payload)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(payload).into_owned()));
        let line = json!({ "ts": Timestamp::now(), "from": label, "payload": payload });
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let index = match files.iter().position(|(name, _)| name == source) {
            Some(index) => index,
            None => {
                let path = self.dir.join(format!("{source}.jsonl"));
                match OpenOptions::new().create(true).append(true).open(&path) {
                    Ok(file) => files.push((source.to_owned(), file)),
                    Err(_) => return,
                }
                files.len() - 1
            }
        };
        // Recording is best effort; a full disk must not stop the hub.
        let _ = writeln!(files[index].1, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_one_json_line_per_frame() {
        let dir = std::env::temp_dir().join(format!("casita-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let recorder = Recorder::new(&dir).unwrap();
        recorder.record("z2m", "zigbee2mqtt/a", br#"{"humidity":55}"#);
        recorder.record("z2m", "zigbee2mqtt/b", b"online");

        let text = std::fs::read_to_string(dir.join("z2m.jsonl")).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["from"], "zigbee2mqtt/a");
        assert_eq!(lines[0]["payload"]["humidity"], 55);
        assert_eq!(lines[1]["payload"], "online");
        assert!(lines[0]["ts"].as_i64().unwrap() > 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
