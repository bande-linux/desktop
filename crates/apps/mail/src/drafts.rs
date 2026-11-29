use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::compose::{Outgoing, keep_unsent, read_unsent};

const TOKEN_LENGTH: usize = 32;
const HEAD: u64 = 64 * 1024;
const KEPT_IN_TRASH: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const KEPT: &str = "eml";
const SENDING: &str = "sending";

/// Where a draft of this computer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shelf {
    Drafts,
    Trash,
    /// Frozen, waiting to be sent.
    Outbox,
}

impl Shelf {
    fn folder(self) -> &'static str {
        match self {
            Self::Drafts => "",
            Self::Trash => "trash",
            Self::Outbox => "outbox",
        }
    }
}

/// A draft kept on this computer under its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    pub token: String,
    pub outgoing: Outgoing,
}

/// What the list of drafts shows of one, read from its header alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heading {
    pub token: String,
    pub subject: String,
    pub by_agent: Option<String>,
}

/// A held draft that was being sent when Mail ended, and may have gone out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interrupted {
    pub token: String,
    pub subject: String,
    pub message_id: String,
}

/// The drafts that intents make, which stay on this computer until the person saves or sends
/// them: each a message file named by its token, in the folder, its trash or its outbox.
#[derive(Debug, Clone)]
pub struct Drafts {
    folder: PathBuf,
}

static SETTLED: Mutex<bool> = Mutex::new(false);

pub fn is_token(token: &str) -> bool {
    token.len() == TOKEN_LENGTH && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn missing(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

impl Drafts {
    /// The drafts of the person, under the data folder.
    pub fn open() -> io::Result<Self> {
        let folder = bande_xdg::data_home()
            .ok_or_else(|| io::Error::other("there is no data folder"))?
            .join("bande-mail/drafts");
        Self::at(folder)
    }

    pub fn at(folder: PathBuf) -> io::Result<Self> {
        for shelf in [Shelf::Drafts, Shelf::Trash, Shelf::Outbox] {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(folder.join(shelf.folder()))?;
        }
        Ok(Self { folder })
    }

    pub fn new_token() -> String {
        let token = bande_mail_core::mime::unique_token;
        format!("{}{}", token(), token())
            .chars()
            .take(TOKEN_LENGTH)
            .collect()
    }

    pub fn path(&self, token: &str, shelf: Shelf) -> PathBuf {
        self.folder
            .join(shelf.folder())
            .join(format!("{token}.{KEPT}"))
    }

    fn marker(&self, token: &str) -> PathBuf {
        self.folder
            .join(Shelf::Outbox.folder())
            .join(format!("{token}.{SENDING}"))
    }

    /// The draft `token` on `shelf`, if it is there.
    pub fn read(&self, token: &str, shelf: Shelf) -> io::Result<Option<Outgoing>> {
        if !is_token(token) {
            return Ok(None);
        }
        match read_unsent(self.path(token, shelf)) {
            Ok(outgoing) => Ok(Some(outgoing)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The raw file of the draft, to tell later whether it changed.
    pub fn bytes(&self, token: &str, shelf: Shelf) -> io::Result<Option<Vec<u8>>> {
        match std::fs::read(self.path(token, shelf)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if missing(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Writes `outgoing` as the draft `token`, replacing what was there.
    pub fn write(&self, token: &str, outgoing: &Outgoing) -> io::Result<()> {
        let outgoing = Outgoing {
            unsent: Some(self.path(token, Shelf::Drafts)),
            ..outgoing.clone()
        };
        keep_unsent(&outgoing)
    }

    fn tokens(&self, shelf: Shelf) -> io::Result<Vec<(String, PathBuf)>> {
        let mut tokens = Vec::new();
        for entry in std::fs::read_dir(self.folder.join(shelf.folder()))? {
            let path = entry?.path();
            let token = match (path.file_stem(), path.extension()) {
                (Some(stem), Some(extension)) if extension == KEPT => {
                    stem.to_string_lossy().into_owned()
                }
                _ => continue,
            };
            if is_token(&token) {
                tokens.push((token, path));
            }
        }
        tokens.sort();
        Ok(tokens)
    }

    /// The subjects of the drafts on `shelf`, without reading their text and attachments.
    pub fn headings(&self, shelf: Shelf) -> io::Result<Vec<Heading>> {
        let mut headings = Vec::new();
        for (token, path) in self.tokens(shelf)? {
            let mut head = Vec::new();
            match std::fs::File::open(&path) {
                Ok(file) => file.take(HEAD).read_to_end(&mut head)?,
                Err(error) if missing(&error) => continue,
                Err(error) => return Err(error),
            };
            let (subject, by_agent) = crate::compose::heading(&head);
            headings.push(Heading {
                token,
                subject,
                by_agent,
            });
        }
        Ok(headings)
    }

    pub fn list(&self, shelf: Shelf) -> io::Result<Vec<Kept>> {
        let mut kept = Vec::new();
        for (token, path) in self.tokens(shelf)? {
            match read_unsent(path) {
                Ok(outgoing) => kept.push(Kept { token, outgoing }),
                Err(error) if missing(&error) => {}
                Err(error) => tracing::warn!("cannot read the draft {token}: {error}"),
            }
        }
        Ok(kept)
    }

    /// Moves the draft between shelves: false when it is not on `from`.
    pub fn shelve(&self, token: &str, from: Shelf, to: Shelf) -> io::Result<bool> {
        if !is_token(token) {
            return Ok(false);
        }
        let path = self.path(token, to);
        match std::fs::rename(self.path(token, from), &path) {
            Ok(()) => {
                if to != Shelf::Drafts
                    && let Err(error) = std::fs::File::open(&path)
                        .and_then(|file| file.set_modified(SystemTime::now()))
                {
                    tracing::warn!("cannot note when the draft {token} was moved: {error}");
                }
                Ok(true)
            }
            Err(error) if missing(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn shelf_of(&self, token: &str) -> Option<Shelf> {
        if !is_token(token) {
            return None;
        }
        [Shelf::Drafts, Shelf::Trash, Shelf::Outbox]
            .into_iter()
            .find(|shelf| self.path(token, *shelf).exists())
    }

    pub fn remove(&self, token: &str, shelf: Shelf) -> io::Result<()> {
        match std::fs::remove_file(self.path(token, shelf)) {
            Err(error) if !missing(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// Marks the held draft as being sent, with the `Message-ID` it goes out with.
    pub fn mark_sending(&self, token: &str, message_id: &str) -> io::Result<()> {
        bande_xdg::replace_private_file(&self.marker(token), message_id)
    }

    pub fn is_sending(&self, token: &str) -> bool {
        self.marker(token).exists()
    }

    /// Forgets a held draft that was sent.
    pub fn sent(&self, token: &str) -> io::Result<()> {
        self.remove(token, Shelf::Outbox)?;
        self.unmark(token)
    }

    /// Forgets that the held draft was being sent.
    pub fn unmark(&self, token: &str) -> io::Result<()> {
        match std::fs::remove_file(self.marker(token)) {
            Err(error) if !missing(&error) => Err(error),
            _ => Ok(()),
        }
    }

    /// Puts what an earlier run held back among the drafts, once a process: nothing is sent
    /// again by itself. Gives those that were being sent. Drafts in the trash for 30 days are
    /// removed.
    pub fn settle(&self) -> io::Result<Vec<Interrupted>> {
        let mut settled = SETTLED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *settled {
            return Ok(Vec::new());
        }
        *settled = true;
        if let Err(error) = self.empty_trash() {
            tracing::warn!("cannot remove the old drafts in the trash: {error}");
        }
        let mut interrupted = Vec::new();
        for held in self.list(Shelf::Outbox)? {
            let message_id = match std::fs::read_to_string(self.marker(&held.token)) {
                Ok(message_id) => Some(message_id),
                Err(error) if missing(&error) => None,
                Err(error) => return Err(error),
            };
            self.shelve(&held.token, Shelf::Outbox, Shelf::Drafts)?;
            if let Some(message_id) = message_id {
                self.unmark(&held.token)?;
                interrupted.push(Interrupted {
                    token: held.token,
                    subject: held.outgoing.draft.subject,
                    message_id,
                });
            }
        }
        Ok(interrupted)
    }

    fn empty_trash(&self) -> io::Result<()> {
        for (token, path) in self.tokens(Shelf::Trash)? {
            let modified = match std::fs::metadata(&path).and_then(|metadata| metadata.modified()) {
                Ok(modified) => modified,
                Err(error) if missing(&error) => continue,
                Err(error) => return Err(error),
            };
            if modified.elapsed().is_ok_and(|kept| kept > KEPT_IN_TRASH) {
                self.remove(&token, Shelf::Trash)?;
            }
        }
        Ok(())
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }
}
