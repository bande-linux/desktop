use std::io::{self, Read, Write};

use sha2::{Digest as _, Sha256};

pub type Digest = [u8; 32];

pub const SECOND: i64 = 1_000_000_000;
pub const DAY: i64 = 24 * 3600 * SECOND;

/// Where the engine keeps its own files, on both sides.
pub const OWN: &str = ".bande-sync";

#[derive(Debug)]
pub enum Fault {
    Missing,
    Exists,
    NotEmpty,
    Changed,
    Busy,
    Full,
    Denied,
    Refused,
    Unsupported,
    Away,
    SignIn,
    Locked,
    Gone,
    Other(io::Error),
    Store(rusqlite::Error),
}

pub type Result<T> = std::result::Result<T, Fault>;

impl Fault {
    /// Whether nothing more can be done for the whole pair now, rather than for one item.
    pub fn stops(&self) -> bool {
        matches!(
            self,
            Self::Away | Self::SignIn | Self::Locked | Self::Gone | Self::Store(_)
        )
    }
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Other(error) => write!(f, "{error}"),
            Self::Store(error) => write!(f, "the state database: {error}"),
            other => write!(f, "{other:?}"),
        }
    }
}

impl std::error::Error for Fault {}

impl From<rusqlite::Error> for Fault {
    fn from(error: rusqlite::Error) -> Self {
        Self::Store(error)
    }
}

impl From<io::Error> for Fault {
    fn from(error: io::Error) -> Self {
        use io::ErrorKind as Kind;
        if error.raw_os_error() == Some(libc::ELOOP) {
            return Self::Changed;
        }
        match error.kind() {
            Kind::NotFound | Kind::NotADirectory => Self::Missing,
            Kind::AlreadyExists => Self::Exists,
            Kind::DirectoryNotEmpty => Self::NotEmpty,
            Kind::StorageFull | Kind::QuotaExceeded | Kind::FileTooLarge => Self::Full,
            Kind::PermissionDenied | Kind::ReadOnlyFilesystem => Self::Denied,
            Kind::InvalidFilename => Self::Refused,
            Kind::ResourceBusy | Kind::WouldBlock => Self::Busy,
            Kind::CrossesDevices | Kind::IsADirectory => Self::Changed,
            Kind::Unsupported => Self::Unsupported,
            _ => Self::Other(error),
        }
    }
}

impl From<rustix::io::Errno> for Fault {
    fn from(error: rustix::io::Errno) -> Self {
        io::Error::from(error).into()
    }
}

/// What identifies a version of a file on this computer. Times are nanoseconds since 1970.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp {
    pub inode: u64,
    pub size: u64,
    pub modified: i64,
    pub changed: i64,
}

impl Stamp {
    /// Equal but for the change time, which a rename alters.
    pub fn same_but_for_rename(&self, other: &Self) -> bool {
        self.inode == other.inode && self.size == other.size && self.modified == other.modified
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Here {
    File { stamp: Stamp, exec: bool },
    Folder,
    Other,
}

/// What identifies a version of a file on the server. `id` follows the file through renames.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub size: u64,
    pub modified: i64,
    pub tag: Option<String>,
    pub exec: Option<bool>,
    pub id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum There {
    File(Version),
    Folder,
    Other,
}

/// What both sides last agreed on for one path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Folder,
    File(Agreed),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreed {
    pub digest: Digest,
    pub exec: bool,
    /// `None` when what is here now was not seen to have this content.
    pub stamp: Option<Stamp>,
    /// This computer's clock just before `stamp` was seen to have this content.
    pub here_at: i64,
    /// `None` when what is there now was not seen to have this content.
    pub version: Option<Version>,
    /// The server's clock just before `version` was seen to have this content.
    pub there_at: i64,
}

impl Record {
    pub fn file(&self) -> Option<&Agreed> {
        match self {
            Self::File(agreed) => Some(agreed),
            Self::Folder => None,
        }
    }
}

/// Passes on what stops the pair.
pub fn stopping(fault: Fault) -> Result<()> {
    if fault.stops() { Err(fault) } else { Ok(()) }
}

/// Whether a server's name for an item can be one here.
pub fn is_usable(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

pub fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

pub fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

pub fn own(folder: &str, name: &str) -> String {
    format!("{OWN}/{folder}/{name}")
}

pub fn is_within(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

pub fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

pub struct Hashing<T> {
    inner: T,
    hasher: Sha256,
    count: u64,
}

impl<T> Hashing<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            hasher: Sha256::new(),
            count: 0,
        }
    }

    pub fn finish(self) -> (T, Digest, u64) {
        (self.inner, self.hasher.finalize().into(), self.count)
    }

    fn take(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
        self.count += bytes.len() as u64;
    }
}

impl<T: Read> Read for Hashing<T> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.take(&buffer[..count]);
        Ok(count)
    }
}

impl<T: Write> Write for Hashing<T> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(bytes)?;
        self.take(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub fn digest_of(reader: impl Read) -> Result<(Digest, u64)> {
    let mut hashing = Hashing::new(reader);
    io::copy(&mut hashing, &mut io::sink())?;
    let (_, digest, count) = hashing.finish();
    Ok((digest, count))
}
