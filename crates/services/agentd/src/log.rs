use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use bande_l10n::tr;
use serde::{Deserialize, Serialize};

const EXTENSION: &str = "log";

/// How a logged call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Stored before Perform; still so after an end means it may have been done.
    Begun,
    Done,
    Failed,
    Denied,
    Unanswered,
    Interrupted,
}

/// One thing an agent did or asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub agent: String,
    /// Seconds since 1970.
    pub made: i64,
    pub intent: String,
    pub summary: String,
    pub effects: Vec<String>,
    pub references: Vec<String>,
    /// The plan's token, which its owner logs too.
    pub plan: String,
    /// What makes an identical call the same one.
    pub key: String,
    /// Whether the person was asked.
    pub asked: bool,
    pub outcome: Outcome,
    #[serde(default)]
    pub receipt: String,
    #[serde(default)]
    pub message: String,
}

fn path(folder: &Path, token: &str) -> PathBuf {
    folder.join(format!("{token}.{EXTENSION}"))
}

/// Adds `entry` to the agent's log, a line that replaces any earlier one with its id; the
/// line is on disk when this returns.
pub fn write(folder: &Path, token: &str, entry: &Entry) -> Result<(), String> {
    let mut line = serde_json::to_vec(entry).map_err(|error| error.to_string())?;
    line.push(b'\n');
    let written = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path(folder, token))
        .and_then(|mut file| {
            file.write_all(&line)?;
            file.sync_data()
        });
    written.map_err(|error| {
        tracing::warn!("cannot log for an agent: {error}");
        tr!(
            "What the agent does cannot be logged: {error}",
            error = error
        )
    })
}

/// Every agent's log, also of those that were removed, whose entries stay under their names.
pub fn read_all(folder: &Path) -> Vec<Entry> {
    let logs = match fs::read_dir(folder) {
        Ok(logs) => logs,
        Err(error) => {
            tracing::warn!("cannot read the agents' logs: {error}");
            return Vec::new();
        }
    };
    logs.filter_map(|log| Some(log.ok()?.path()))
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == EXTENSION)
        })
        .filter_map(|path| Some(path.file_stem()?.to_string_lossy().into_owned()))
        .flat_map(|token| read(folder, &token))
        .collect()
}

/// The agent's log, the newest first.
pub fn read(folder: &Path, token: &str) -> Vec<Entry> {
    let text = match fs::read_to_string(path(folder, token)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!("cannot read an agent's log: {error}");
            return Vec::new();
        }
    };
    let mut order = Vec::new();
    let mut latest: HashMap<String, Entry> = HashMap::new();
    for line in text.lines() {
        match serde_json::from_str::<Entry>(line) {
            Ok(entry) => {
                if !latest.contains_key(&entry.id) {
                    order.push(entry.id.clone());
                }
                latest.insert(entry.id.clone(), entry);
            }
            Err(error) => tracing::warn!("an agent's log has a line that cannot be read: {error}"),
        }
    }
    let mut entries: Vec<Entry> = order
        .into_iter()
        .filter_map(|id| latest.remove(&id))
        .collect();
    entries.reverse();
    entries
}
