use std::io::{Read, Write};

use crate::model::{Here, Result};

/// What is in a folder.
#[derive(Debug, Default)]
pub struct Listed {
    pub items: Vec<(String, Here)>,
    /// The names that are not text.
    pub unnameable: Vec<String>,
}

/// What a folder on this computer is asked for, one system call's worth at a time, so that the
/// rules built on it can be tried with anything happening in between. Paths are relative to the
/// folder; nothing is followed out of it.
pub trait Disk {
    type Trashed;

    /// Nanoseconds since 1970.
    fn now(&self) -> i64;
    /// Nanoseconds of a clock that never jumps and counts sleep.
    fn uptime(&self) -> i64;
    /// Opens the folder where it is now: its inode.
    fn open(&self) -> Result<u64>;
    /// Whether two files can be exchanged.
    fn exchanges(&self) -> bool;
    fn list(&self, folder: &str) -> Result<Listed>;
    fn look(&self, path: &str) -> Result<Option<Here>>;
    fn read(&self, path: &str) -> Result<Box<dyn Read + '_>>;
    /// A new file that must not exist.
    fn create(&self, path: &str) -> Result<Box<dyn Staged + '_>>;
    /// Gives `path` the permissions and attributes of `like`, and the time and executable bit it
    /// is to have, and flushes it.
    fn dress(
        &self,
        path: &str,
        like: Option<&str>,
        modified: i64,
        exec: Option<bool>,
    ) -> Result<()>;
    fn exchange(&self, one: &str, other: &str) -> Result<()>;
    /// Renames, refusing a name that exists.
    fn rename(&self, from: &str, to: &str) -> Result<()>;
    fn remove_file(&self, path: &str) -> Result<()>;
    /// Removes an empty folder.
    fn remove_folder(&self, path: &str) -> Result<()>;
    fn make_folder(&self, path: &str) -> Result<()>;
    /// Makes a file's content, or a folder's names, survive a power cut.
    fn flush(&self, path: &str) -> Result<()>;
    /// Makes these files' content and names survive a power cut.
    fn flush_files(&self, paths: &[&str]) -> Result<()>;
    /// Whether some program has the file open for writing. `None` where that cannot be known.
    fn written_to(&self, path: &str) -> Result<Option<bool>>;
    fn trash(&self, path: &str) -> Result<Self::Trashed>;
    /// What was last moved to Trash from there, if it is still in it.
    fn last_trashed(&self, path: &str) -> Result<Option<Self::Trashed>>;
    fn trashed_written_to(&self, trashed: &Self::Trashed) -> Result<Option<bool>>;
    fn read_trashed<'a>(&'a self, trashed: &'a Self::Trashed) -> Result<Box<dyn Read + 'a>>;
    /// Takes it out of Trash, refusing a name that exists.
    fn restore(&self, trashed: &Self::Trashed, to: &str) -> Result<()>;
}

pub trait Staged: Write {
    /// All of it is written: flushes it.
    fn finish(self: Box<Self>) -> Result<()>;
}
