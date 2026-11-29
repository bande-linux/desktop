use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bande_l10n::tr;
use bande_xdg::{UserDir, replace_private_file, state_home, user_folder};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::capture::Format;

/// A recording Recorder made, with what the file does not hold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub path: PathBuf,
    pub format: Format,
    pub started: Timestamp,
    pub length: Duration,
    pub marks: Vec<Duration>,
    pub agent: Option<String>,
    pub finished: bool,
}

impl Entry {
    pub fn name(&self) -> String {
        self.path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    pub fn identity(&self) -> Option<(u64, u64)> {
        let metadata = std::fs::metadata(&self.path).ok()?;
        Some((metadata.dev(), metadata.ino()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Library {
    pub format: Format,
    pub noise: bool,
    pub microphone: Option<String>,
    pub recordings: Vec<Entry>,
}

impl Default for Library {
    fn default() -> Self {
        Self {
            format: Format::Opus,
            noise: false,
            microphone: None,
            recordings: Vec::new(),
        }
    }
}

pub fn library_file() -> PathBuf {
    state_home()
        .unwrap_or_else(std::env::temp_dir)
        .join("bande-recorder/recordings.json")
}

/// Where new recordings go.
pub fn folder() -> PathBuf {
    let home = std::env::home_dir().unwrap_or_default();
    user_folder(&home, UserDir::Music).join(tr!("Recordings"))
}

impl Library {
    pub fn read(file: &Path) -> io::Result<Self> {
        match std::fs::read(file) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, file: &Path) -> io::Result<()> {
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        replace_private_file(
            file,
            serde_json::to_vec_pretty(self).map_err(io::Error::other)?,
        )
    }

    /// The recordings whose files are still there, newest first.
    pub fn present(&self) -> Vec<&Entry> {
        let mut present: Vec<&Entry> = self
            .recordings
            .iter()
            .filter(|entry| entry.path.is_file())
            .collect();
        present.sort_by_key(|entry| std::cmp::Reverse(entry.started));
        present
    }

    pub fn entry(&self, id: u64) -> Option<&Entry> {
        self.recordings.iter().find(|entry| entry.id == id)
    }

    pub fn entry_mut(&mut self, id: u64) -> Option<&mut Entry> {
        self.recordings.iter_mut().find(|entry| entry.id == id)
    }

    pub fn new_id(&self) -> u64 {
        let now = u64::try_from(Timestamp::now().as_microsecond()).unwrap_or_default();
        let last = self.recordings.iter().map(|entry| entry.id).max();
        last.map_or(now, |last| now.max(last + 1))
    }
}

/// The name of a recording started at `started`.
pub fn recording_name(started: Timestamp) -> String {
    let local = started.to_zoned(bande_datetime::local_zone());
    tr!(
        "Recording {date}",
        date = local.strftime("%Y-%m-%d %H.%M.%S").to_string()
    )
}

/// Whether `name` can be a file's name in a folder as it is.
pub fn usable_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
        && !name.chars().any(char::is_control)
        && name.len() <= 200
}

/// A path in `folder` for `name` with `format`'s extension that nothing has yet.
pub fn free_path(folder: &Path, name: &str, format: Format) -> PathBuf {
    let file = |name: &str| folder.join(format!("{name}.{}", format.extension()));
    let first = file(name);
    if !first.exists() {
        return first;
    }
    (2u32..)
        .map(|number| file(&format!("{name} {number}")))
        .find(|path| !path.exists())
        .unwrap_or(first)
}
