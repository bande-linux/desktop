use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::store::read_or_set_aside;

const TRASH_FILE: &str = "trash.json";
const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const MOST: usize = 10_000;
const MOST_BYTES: usize = 64 << 20;

/// A resource that was removed and can be brought back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removed {
    /// The id of the calendar or address book it was in.
    pub collection: String,
    pub href: String,
    pub data: String,
    pub at: u64,
}

/// What was removed from a store, kept beside it for a while.
#[derive(Debug, Default)]
pub struct Trash {
    file: Option<PathBuf>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl Trash {
    /// The trash of the store in `folder`.
    pub fn of(folder: &Path) -> Self {
        Self {
            file: Some(folder.join(TRASH_FILE)),
        }
    }

    /// What is in it, the newest last.
    pub fn all(&self) -> Vec<Removed> {
        let oldest = now().saturating_sub(KEPT_FOR.as_secs());
        let mut kept: Vec<Removed> = self
            .file
            .as_deref()
            .and_then(read_or_set_aside)
            .unwrap_or_default();
        kept.retain(|removed| removed.at >= oldest);
        kept
    }

    fn write(&self, kept: &[Removed]) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        bande_xdg::replace_private_file(file, &serde_json::to_string(kept)?)
    }

    /// Keeps removed resources: the id of the collection, the address and the data of each.
    pub fn keep(&self, removed: &[(&str, &str, &str)]) -> io::Result<()> {
        let mut kept = self.all();
        kept.retain(|known| {
            !removed
                .iter()
                .any(|(collection, href, _)| known.collection == *collection && known.href == *href)
        });
        let at = now();
        kept.extend(removed.iter().map(|(collection, href, data)| Removed {
            collection: (*collection).to_owned(),
            href: (*href).to_owned(),
            data: (*data).to_owned(),
            at,
        }));
        let mut room = MOST_BYTES;
        let fitting = kept
            .iter()
            .rev()
            .take(MOST)
            .take_while(|known| {
                let left = room.checked_sub(known.data.len());
                room = left.unwrap_or(0);
                left.is_some()
            })
            .count();
        if fitting < removed.len() {
            return Err(io::Error::other("too much to keep at once"));
        }
        self.write(&kept[kept.len() - fitting..])
    }

    fn without(&self, gone: impl Fn(&Removed) -> bool) -> io::Result<()> {
        let mut kept = self.all();
        let before = kept.len();
        kept.retain(|removed| !gone(removed));
        match kept.len() == before {
            true => Ok(()),
            false => self.write(&kept),
        }
    }

    /// Takes out what was brought back.
    pub fn forget(&self, collection: &str, href: &str) -> io::Result<()> {
        self.without(|removed| removed.collection == collection && removed.href == href)
    }

    /// Takes out everything that was in a collection that is gone.
    pub fn forget_collection(&self, collection: &str) -> io::Result<()> {
        self.without(|removed| removed.collection == collection)
    }
}
