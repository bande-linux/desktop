use std::io::{Read, Write};

use crate::model::{Result, There, Version};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Writes are refused when the known version, named by a strong tag, is no longer there.
    pub conditions: bool,
    /// A rename can replace a file in one step.
    pub replaces: bool,
    /// A second name can be given to a file.
    pub links: bool,
    /// Removing a folder that is not empty is refused.
    pub refuses_full_folders: bool,
    /// The executable bit is kept.
    pub exec: bool,
    /// Names that differ in case only are one name.
    pub ignores_case: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Condition<'a> {
    New,
    Known(&'a Version),
}

#[derive(Debug, Clone, Copy)]
pub struct Meta {
    pub size: u64,
    pub modified: i64,
    pub exec: bool,
}

/// What a server is asked for, one request at a time. Paths are relative to the folder there.
/// After `Away`, what was asked for may have been done or not.
pub trait Backend {
    fn capabilities(&self) -> Capabilities;
    /// The server's clock, in nanoseconds since 1970.
    fn now(&self) -> Result<i64>;
    fn list(&self, folder: &str) -> Result<Vec<(String, There)>>;
    fn stat(&self, path: &str) -> Result<Option<There>>;
    /// The version is the one that was read: `Changed` when that cannot be said.
    fn read(&self, path: &str, sink: &mut dyn Write) -> Result<Version>;
    /// The version is the one in the answer. Without `conditions`, only `New` is asked for, and
    /// only for names nobody else uses.
    fn write(
        &self,
        path: &str,
        source: &mut dyn Read,
        meta: Meta,
        condition: Condition<'_>,
    ) -> Result<Option<Version>>;
    /// Refuses a `to` that exists unless `replace`, which is asked for only with `replaces`.
    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()>;
    /// Asked for only with `links`; refuses a `to` that exists.
    fn link(&self, from: &str, to: &str) -> Result<()>;
    /// Asked for only for files that are this computer's own.
    fn remove(&self, path: &str) -> Result<()>;
    /// Without `refuses_full_folders`, asked for only for this computer's own.
    fn remove_folder(&self, path: &str) -> Result<()>;
    /// Refuses a name that exists.
    fn make_folder(&self, path: &str) -> Result<()>;
    /// Whether the server can hold a file of this name.
    fn holds(&self, name: &str) -> bool;
}

impl Capabilities {
    /// Whether the two are one version. Where only sizes and times say so, they are believed only
    /// when the time is old enough: see [`Self::certain`].
    pub fn same(&self, one: &Version, other: &Version) -> bool {
        let exec = match (one.exec, other.exec) {
            (Some(one), Some(other)) if self.exec => one == other,
            _ => true,
        };
        exec && if self.conditions {
            one.tag.is_some() && one.tag == other.tag
        } else {
            let id = match (&one.id, &other.id) {
                (Some(one), Some(other)) => one == other,
                _ => true,
            };
            id && one.size == other.size && one.modified == other.modified
        }
    }

    /// Whether a version seen at `seen_at`, by the server's clock, cannot have changed since
    /// without its size or time changing.
    pub fn certain(&self, version: &Version, seen_at: i64) -> bool {
        self.conditions || version.modified.saturating_add(2 * crate::model::SECOND) < seen_at
    }
}
