use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use bande_l10n::tr;
use bande_mail_core::accounts::{Account, AccountId};
use bande_mail_core::error::Result;
use bande_toolkit::ui::RichText;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

use crate::note::{self, Note};

pub type FolderId = i64;
pub type NoteId = i64;

pub const LOCAL: AccountId = 0;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS folders (
    id INTEGER PRIMARY KEY,
    account INTEGER NOT NULL,
    path TEXT NOT NULL,
    name TEXT NOT NULL,
    depth INTEGER NOT NULL DEFAULT 0,
    uid_validity INTEGER,
    uid_next INTEGER,
    present INTEGER,
    modseq INTEGER,
    UNIQUE (account, path)
);
CREATE TABLE IF NOT EXISTS notes (
    id INTEGER PRIMARY KEY,
    folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uuid TEXT NOT NULL,
    uid INTEGER,
    created INTEGER NOT NULL,
    modified INTEGER NOT NULL,
    title TEXT NOT NULL,
    snippet TEXT NOT NULL,
    body TEXT NOT NULL,
    text TEXT NOT NULL,
    extras INTEGER NOT NULL DEFAULT 0,
    dirty INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS notes_by_folder ON notes (folder, modified);
CREATE TABLE IF NOT EXISTS removals (
    id INTEGER PRIMARY KEY,
    folder INTEGER NOT NULL REFERENCES folders(id) ON DELETE CASCADE,
    uid INTEGER NOT NULL,
    uid_validity INTEGER NOT NULL,
    trash INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS note_tokens (
    note INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS folder_tokens (
    folder INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS shared_folders (
    folder INTEGER PRIMARY KEY REFERENCES folders(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS by_agent (
    note INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS trash (
    note INTEGER PRIMARY KEY REFERENCES notes(id) ON DELETE CASCADE,
    uid INTEGER,
    dirty INTEGER NOT NULL,
    at INTEGER NOT NULL
);
";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub id: FolderId,
    pub account: AccountId,
    pub path: String,
    pub name: String,
    pub depth: usize,
    /// Whether the server says that someone else can read it.
    pub shared: bool,
}

/// A folder as the server has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub shared: bool,
}

impl Folder {
    pub fn shown_name(&self) -> String {
        match (self.account, self.depth) {
            (LOCAL, _) | (_, 0) => tr!("Notes"),
            _ => self.name.clone(),
        }
    }

    pub fn title(&self, accounts: &[Account]) -> String {
        let account = account_name(self.account, accounts);
        match (self.account, self.depth) {
            (LOCAL, _) | (_, 0) => tr!("Notes ({account})", account = account),
            _ => format!("{} ({account})", self.name),
        }
    }
}

pub fn account_name(account: AccountId, accounts: &[Account]) -> String {
    match account {
        LOCAL => tr!("On This Computer"),
        _ => accounts
            .iter()
            .find(|known| known.id == account)
            .map(|known| known.label().to_owned())
            .unwrap_or_default(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FolderState {
    pub uid_validity: Option<u32>,
    pub uid_next: Option<u32>,
    pub present: Option<u32>,
    pub modseq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub id: NoteId,
    pub title: String,
    pub snippet: String,
    pub modified: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    pub id: NoteId,
    pub folder: FolderId,
    pub uid: Option<u32>,
    pub note: Note,
    pub dirty: bool,
    pub trashed: bool,
}

/// A note as it is listed, without its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: NoteId,
    pub folder: FolderId,
    pub token: String,
    pub title: String,
    pub modified: i64,
    pub by_agent: bool,
}

/// What became of an edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edited {
    Saved(i64),
    /// The note was changed or removed meanwhile, so the edit is a note of its own.
    Apart(NoteId, i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Removal {
    pub id: i64,
    pub folder: FolderId,
    pub uid: u32,
    pub uid_validity: u32,
    pub trash: bool,
}

pub struct Store {
    connection: Connection,
}

pub fn store_path() -> std::io::Result<PathBuf> {
    bande_xdg::data_home()
        .map(|home| home.join("bande-notes/notes.sqlite3"))
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                tr!("There is no folder for the notes, because neither XDG_DATA_HOME nor HOME is set."),
            )
        })
}

fn stored_from(row: &Row<'_>) -> rusqlite::Result<Stored> {
    let body: String = row.get(5)?;
    Ok(Stored {
        id: row.get(0)?,
        folder: row.get(1)?,
        uid: row.get(3)?,
        note: Note {
            uuid: row.get(2)?,
            created: row.get(4)?,
            modified: row.get(6)?,
            rich: note::from_html(&body),
            extras: row.get(7)?,
            by_agent: row.get(9)?,
        },
        dirty: row.get(8)?,
        trashed: row.get(10)?,
    })
}

const STORED: &str = "SELECT id, folder, uuid, uid, created, body, modified, extras, dirty, \
     EXISTS (SELECT 1 FROM by_agent WHERE note = id), \
     EXISTS (SELECT 1 FROM trash WHERE note = id) FROM notes";
const NOT_TRASHED: &str = "id NOT IN (SELECT note FROM trash)";
const NO_UID: u32 = 0;
const TRASHED_FOR: i64 = 30 * 24 * 60 * 60;

fn escaped_like(text: &str) -> String {
    let mut escaped = String::from("%");
    for character in text.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped.push('%');
    escaped
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.execute_batch(SCHEMA)?;
        connection.execute(
            "INSERT OR IGNORE INTO folders (account, path, name) VALUES (?1, '', '')",
            [LOCAL],
        )?;
        Ok(Self { connection })
    }

    /// Forgets the notes that have been in the trash for longer than it keeps them, and tells
    /// whether there were any.
    pub fn forget_old_trash(&self) -> Result<bool> {
        let forgotten = self.connection.execute(
            "DELETE FROM notes WHERE id IN (SELECT note FROM trash WHERE at < unixepoch() - ?1)",
            [TRASHED_FOR],
        )?;
        Ok(forgotten > 0)
    }

    /// Does all of `act` or nothing; within it, that is the outer one's business.
    pub fn whole<T>(&self, act: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.connection.is_autocommit() {
            return act();
        }
        let transaction =
            Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let done = act()?;
        transaction.commit()?;
        Ok(done)
    }

    pub fn folders(&self) -> Result<Vec<Folder>> {
        let mut statement = self.connection.prepare(
            "SELECT id, account, path, name, depth, \
             EXISTS (SELECT 1 FROM shared_folders WHERE folder = id) \
             FROM folders ORDER BY account, path",
        )?;
        Ok(statement
            .query_map([], |row| {
                Ok(Folder {
                    id: row.get(0)?,
                    account: row.get(1)?,
                    path: row.get(2)?,
                    name: row.get(3)?,
                    depth: row.get::<_, i64>(4)?.max(0) as usize,
                    shared: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn folder(&self, id: FolderId) -> Result<Option<Folder>> {
        Ok(self.folders()?.into_iter().find(|folder| folder.id == id))
    }

    pub fn keep_accounts(&self, accounts: &[AccountId]) -> Result<()> {
        let kept = accounts
            .iter()
            .map(AccountId::to_string)
            .collect::<Vec<_>>()
            .join(",");
        self.connection.execute(
            &format!("DELETE FROM folders WHERE account != {LOCAL} AND account NOT IN ({kept})"),
            [],
        )?;
        Ok(())
    }

    pub fn replace_folders(&mut self, account: AccountId, folders: &[Found]) -> Result<()> {
        let transaction = self.connection.transaction()?;
        let known = {
            let mut statement =
                transaction.prepare("SELECT path FROM folders WHERE account = ?1")?;
            statement
                .query_map([account], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for path in known
            .iter()
            .filter(|path| !folders.iter().any(|folder| folder.path == **path))
        {
            transaction.execute(
                "DELETE FROM folders WHERE account = ?1 AND path = ?2",
                params![account, path],
            )?;
        }
        for folder in folders {
            transaction.execute(
                "INSERT INTO folders (account, path, name, depth) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT (account, path) DO UPDATE SET name = ?3, depth = ?4",
                params![account, folder.path, folder.name, folder.depth as i64],
            )?;
            let sharing = match folder.shared {
                true => {
                    "INSERT OR IGNORE INTO shared_folders \
                     SELECT id FROM folders WHERE account = ?1 AND path = ?2"
                }
                false => {
                    "DELETE FROM shared_folders WHERE folder = \
                     (SELECT id FROM folders WHERE account = ?1 AND path = ?2)"
                }
            };
            transaction.execute(sharing, params![account, folder.path])?;
        }
        Ok(transaction.commit()?)
    }

    pub fn folder_state(&self, folder: FolderId) -> Result<FolderState> {
        Ok(self.connection.query_row(
            "SELECT uid_validity, uid_next, present, modseq FROM folders WHERE id = ?1",
            [folder],
            |row| {
                Ok(FolderState {
                    uid_validity: row.get(0)?,
                    uid_next: row.get(1)?,
                    present: row.get(2)?,
                    modseq: row.get::<_, Option<i64>>(3)?.map(|modseq| modseq as u64),
                })
            },
        )?)
    }

    pub fn set_folder_state(&self, folder: FolderId, state: FolderState) -> Result<()> {
        self.connection.execute(
            "UPDATE folders SET uid_validity = ?2, uid_next = ?3, present = ?4, modseq = ?5 \
             WHERE id = ?1",
            params![
                folder,
                state.uid_validity,
                state.uid_next,
                state.present,
                state.modseq.map(|modseq| modseq as i64)
            ],
        )?;
        Ok(())
    }

    pub fn summaries(&self, folder: FolderId, search: &str) -> Result<Vec<Summary>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT id, title, snippet, modified FROM notes \
             WHERE folder = ?1 AND (text LIKE ?2 ESCAPE '\\') AND {NOT_TRASHED} \
             ORDER BY modified DESC, id DESC"
        ))?;
        Ok(statement
            .query_map(params![folder, escaped_like(search.trim())], |row| {
                Ok(Summary {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    snippet: row.get(2)?,
                    modified: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn stored(&self, id: NoteId) -> Result<Option<Stored>> {
        Ok(self
            .connection
            .query_row(&format!("{STORED} WHERE id = ?1"), [id], stored_from)
            .optional()?)
    }

    fn write_row(&self, id: NoteId, note: &Note, uid: Option<u32>, dirty: bool) -> Result<()> {
        self.connection.execute(
            "UPDATE notes SET uuid = ?2, uid = ?3, created = ?4, modified = ?5, title = ?6, \
             snippet = ?7, body = ?8, text = ?9, extras = ?10, dirty = ?11 WHERE id = ?1",
            params![
                id,
                note.uuid,
                uid,
                note.created,
                note.modified,
                note::title(&note.rich),
                note::snippet(&note.rich),
                note::to_html(&note.rich),
                note.rich.text,
                note.extras,
                dirty,
            ],
        )?;
        let marking = match note.by_agent {
            true => "INSERT OR IGNORE INTO by_agent (note) VALUES (?1)",
            false => "DELETE FROM by_agent WHERE note = ?1",
        };
        self.connection.execute(marking, [id])?;
        Ok(())
    }

    pub fn insert(
        &self,
        folder: FolderId,
        note: &Note,
        uid: Option<u32>,
        dirty: bool,
    ) -> Result<NoteId> {
        self.connection.execute(
            "INSERT INTO notes (folder, uuid, created, modified, title, snippet, body, text) \
             VALUES (?1, '', 0, 0, '', '', '', '')",
            [folder],
        )?;
        let id = self.connection.last_insert_rowid();
        self.write_row(id, note, uid, dirty)?;
        Ok(id)
    }

    pub fn create(&self, folder: FolderId, now: i64) -> Result<NoteId> {
        self.insert(folder, &Note::new(RichText::default(), now), None, true)
    }

    /// Adds a note under a token that was promised before.
    pub fn create_named(&self, folder: FolderId, token: &str, note: &Note) -> Result<NoteId> {
        self.whole(|| {
            let id = self.insert(folder, note, None, true)?;
            self.connection.execute(
                "INSERT INTO note_tokens (note, token) VALUES (?1, ?2)",
                params![id, token],
            )?;
            Ok(id)
        })
    }

    /// Keeps an edit made on the version that was `base`: a note that changed since then, or is
    /// gone, stays as it is and the edit becomes a note in `folder`.
    pub fn edit(
        &self,
        id: NoteId,
        folder: FolderId,
        base: i64,
        rich: &RichText,
        now: i64,
    ) -> Result<Edited> {
        self.whole(|| {
            let stored = self.stored(id)?;
            let by_agent = stored.as_ref().is_some_and(|stored| stored.note.by_agent);
            match stored.filter(|stored| !stored.trashed && stored.note.modified == base) {
                Some(stored) => Ok(Edited::Saved(
                    self.write_text(&stored, rich, by_agent, now)?,
                )),
                None => {
                    let note = Note {
                        by_agent,
                        ..Note::new(rich.clone(), now)
                    };
                    let apart = self.insert(folder, &note, None, true)?;
                    Ok(Edited::Apart(apart, now))
                }
            }
        })
    }

    /// Gives a note new text when it is still `expected`, and tells whether it was.
    pub fn rewrite(
        &self,
        expected: &Stored,
        rich: &RichText,
        by_agent: bool,
        now: i64,
    ) -> Result<bool> {
        self.whole(|| {
            let Some(stored) = self.stored(expected.id)?.filter(|stored| {
                !stored.trashed && stored.folder == expected.folder && stored.note == expected.note
            }) else {
                return Ok(false);
            };
            self.write_text(&stored, rich, by_agent, now)?;
            Ok(true)
        })
    }

    fn write_text(
        &self,
        stored: &Stored,
        rich: &RichText,
        by_agent: bool,
        now: i64,
    ) -> Result<i64> {
        let modified = now.max(stored.note.modified.saturating_add(1));
        let note = Note {
            rich: rich.clone(),
            modified,
            extras: false,
            by_agent,
            ..stored.note.clone()
        };
        self.write_row(stored.id, &note, stored.uid, true)?;
        Ok(modified)
    }

    fn queue_removal(&self, stored: &Stored, trash: bool) -> Result<()> {
        let (Some(uid), Some(validity)) =
            (stored.uid, self.folder_state(stored.folder)?.uid_validity)
        else {
            return Ok(());
        };
        self.connection.execute(
            "INSERT INTO removals (folder, uid, uid_validity, trash) VALUES (?1, ?2, ?3, ?4)",
            params![stored.folder, uid, validity, trash],
        )?;
        Ok(())
    }

    /// Removes a note that was never kept.
    pub fn discard(&self, id: NoteId) -> Result<()> {
        self.connection
            .execute("DELETE FROM notes WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Moves a note to the trash, also on the server, and tells whether it was not there before.
    pub fn trash(&self, id: NoteId, now: i64) -> Result<bool> {
        self.whole(|| {
            let Some(stored) = self.stored(id)?.filter(|stored| !stored.trashed) else {
                return Ok(false);
            };
            self.queue_removal(&stored, true)?;
            self.connection.execute(
                "INSERT INTO trash (note, uid, dirty, at) VALUES (?1, ?2, ?3, ?4)",
                params![id, stored.uid, stored.dirty, now],
            )?;
            self.connection
                .execute("UPDATE notes SET uid = NULL, dirty = 0 WHERE id = ?1", [id])?;
            Ok(true)
        })
    }

    /// Whether the server still has the trashed note, so that bringing it back loses nothing.
    pub fn is_in_place(&self, id: NoteId) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM trash JOIN notes ON notes.id = note \
             WHERE note = ?1 AND trash.uid IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM removals WHERE removals.folder = notes.folder \
              AND removals.uid = trash.uid))",
            [id],
            |row| row.get(0),
        )?)
    }

    /// Brings a note back from the trash, and tells whether it was there.
    pub fn restore(&self, id: NoteId) -> Result<bool> {
        self.whole(|| {
            let trashed: Option<(FolderId, Option<u32>, bool)> = self
                .connection
                .query_row(
                    "SELECT folder, trash.uid, trash.dirty FROM trash \
                     JOIN notes ON notes.id = note WHERE note = ?1",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let Some((folder, uid, dirty)) = trashed else {
                return Ok(false);
            };
            let in_place = match uid {
                Some(uid) => {
                    self.connection.execute(
                        "DELETE FROM removals WHERE folder = ?1 AND uid = ?2",
                        params![folder, uid],
                    )? > 0
                }
                None => true,
            };
            let (uid, dirty) = match in_place {
                true => (uid, dirty),
                false => (None, true),
            };
            self.connection.execute(
                "UPDATE notes SET uid = ?2, dirty = ?3 WHERE id = ?1",
                params![id, uid, dirty],
            )?;
            self.connection
                .execute("DELETE FROM trash WHERE note = ?1", [id])?;
            Ok(true)
        })
    }

    /// Files a note in another folder, and tells whether it was not there before.
    pub fn move_note(&self, id: NoteId, target: FolderId) -> Result<bool> {
        self.whole(|| {
            let Some(stored) = self
                .stored(id)?
                .filter(|stored| !stored.trashed && stored.folder != target)
            else {
                return Ok(false);
            };
            self.queue_removal(&stored, false)?;
            self.connection.execute(
                "UPDATE notes SET folder = ?2, uid = NULL, dirty = 1 WHERE id = ?1",
                params![id, target],
            )?;
            Ok(true)
        })
    }

    /// The notes, or those in the trash, for which `kept` holds, given their text.
    pub fn list(
        &self,
        trash: bool,
        mut kept: impl FnMut(&Listed, &str) -> bool,
    ) -> Result<Vec<Listed>> {
        self.connection.execute(
            "INSERT INTO note_tokens SELECT id, lower(hex(randomblob(16))) FROM notes \
             WHERE id NOT IN (SELECT note FROM note_tokens)",
            [],
        )?;
        let mut statement = self.connection.prepare(
            "SELECT id, folder, token, title, modified, \
             EXISTS (SELECT 1 FROM by_agent WHERE by_agent.note = id), text \
             FROM notes JOIN note_tokens ON note_tokens.note = id \
             WHERE EXISTS (SELECT 1 FROM trash WHERE trash.note = id) = ?1 \
             ORDER BY modified DESC, id DESC",
        )?;
        let mut rows = statement.query([trash])?;
        let mut listed = Vec::new();
        while let Some(row) = rows.next()? {
            let note = Listed {
                id: row.get(0)?,
                folder: row.get(1)?,
                token: row.get(2)?,
                title: row.get(3)?,
                modified: row.get(4)?,
                by_agent: row.get(5)?,
            };
            let text: String = row.get(6)?;
            if kept(&note, &text) {
                listed.push(note);
            }
        }
        Ok(listed)
    }

    pub fn note_named(&self, token: &str) -> Result<Option<Stored>> {
        Ok(self
            .connection
            .query_row(
                &format!("{STORED} JOIN note_tokens ON note_tokens.note = id WHERE token = ?1"),
                [token],
                stored_from,
            )
            .optional()?)
    }

    pub fn new_token(&self) -> Result<String> {
        Ok(self
            .connection
            .query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))?)
    }

    /// Every folder with its token.
    pub fn named_folders(&self) -> Result<Vec<(String, Folder)>> {
        self.connection.execute(
            "INSERT INTO folder_tokens SELECT id, lower(hex(randomblob(16))) FROM folders \
             WHERE id NOT IN (SELECT folder FROM folder_tokens)",
            [],
        )?;
        let mut statement = self
            .connection
            .prepare("SELECT folder, token FROM folder_tokens")?;
        let mut tokens = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<FolderId, String>>>()?;
        Ok(self
            .folders()?
            .into_iter()
            .filter_map(|folder| Some((tokens.remove(&folder.id)?, folder)))
            .collect())
    }

    pub fn known(&self, folder: FolderId) -> Result<Vec<(u32, NoteId, bool)>> {
        let mut statement = self.connection.prepare(
            "SELECT uid, id, dirty FROM notes WHERE folder = ?1 AND uid IS NOT NULL ORDER BY uid",
        )?;
        Ok(statement
            .query_map([folder], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_clean(&self, folder: FolderId, uids: &[u32]) -> Result<()> {
        for uid in uids {
            self.connection.execute(
                "DELETE FROM notes WHERE folder = ?1 AND uid = ?2 AND dirty = 0",
                params![folder, uid],
            )?;
        }
        Ok(())
    }

    pub fn start_over(&self, folder: FolderId) -> Result<()> {
        self.connection.execute(
            &format!("DELETE FROM notes WHERE folder = ?1 AND dirty = 0 AND {NOT_TRASHED}"),
            [folder],
        )?;
        self.connection
            .execute("UPDATE notes SET uid = NULL WHERE folder = ?1", [folder])?;
        self.connection.execute(
            "UPDATE trash SET uid = ?2 WHERE uid IS NOT NULL \
             AND note IN (SELECT id FROM notes WHERE folder = ?1)",
            params![folder, NO_UID],
        )?;
        self.connection
            .execute("DELETE FROM removals WHERE folder = ?1", [folder])?;
        Ok(())
    }

    fn is_by_agent(&self, folder: FolderId, uuid: &str) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM notes JOIN by_agent ON by_agent.note = id \
             WHERE folder = ?1 AND uuid = ?2)",
            params![folder, uuid],
            |row| row.get(0),
        )?)
    }

    /// Keeps a note the server has, unless it is known by now or on its way to be removed there.
    pub fn arrived(&self, folder: FolderId, uid: u32, note: &Note) -> Result<()> {
        self.whole(|| {
            let settled: bool = self.connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM removals WHERE folder = ?1 AND uid = ?2) \
                 OR EXISTS (SELECT 1 FROM notes WHERE folder = ?1 AND uid = ?2)",
                params![folder, uid],
                |row| row.get(0),
            )?;
            if settled {
                return Ok(());
            }
            let replaced: Option<NoteId> = self
                .connection
                .query_row(
                    "SELECT id FROM notes WHERE folder = ?1 AND uuid = ?2 AND dirty = 0 \
                     AND (uid IS NULL OR uid < ?3) ORDER BY id LIMIT 1",
                    params![folder, note.uuid, uid],
                    |row| row.get(0),
                )
                .optional()?;
            let note = Note {
                by_agent: note.by_agent || self.is_by_agent(folder, &note.uuid)?,
                ..note.clone()
            };
            match replaced {
                Some(id) => {
                    self.write_row(id, &note, Some(uid), false)?;
                    self.connection
                        .execute("DELETE FROM trash WHERE note = ?1", [id])?;
                    Ok(())
                }
                None => self.insert(folder, &note, Some(uid), false).map(drop),
            }
        })
    }

    pub fn uuid_taken(&self, folder: FolderId, uuid: &str, except: NoteId) -> Result<bool> {
        Ok(self.connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM notes WHERE folder = ?1 AND uuid = ?2 AND id != ?3)",
            params![folder, uuid, except],
            |row| row.get(0),
        )?)
    }

    pub fn dirty(&self, folder: FolderId) -> Result<Vec<Stored>> {
        let mut statement = self.connection.prepare(&format!(
            "{STORED} WHERE folder = ?1 AND dirty = 1 ORDER BY id"
        ))?;
        Ok(statement
            .query_map([folder], stored_from)?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The server has `sent` as `uid`; one that was moved or removed meanwhile is taken away there.
    pub fn uploaded(&self, sent: &Stored, uuid: &str, uid: Option<u32>) -> Result<()> {
        self.whole(|| {
            let now = self.stored(sent.id)?;
            let trashed = now.as_ref().is_some_and(|now| now.trashed);
            match now.filter(|now| !now.trashed && now.folder == sent.folder) {
                Some(now) => {
                    self.connection.execute(
                        "UPDATE notes SET uuid = ?2, uid = ?3, dirty = ?4 WHERE id = ?1",
                        params![sent.id, uuid, uid, now.note.modified != sent.note.modified],
                    )?;
                }
                None => {
                    let sent = Stored {
                        uid,
                        ..sent.clone()
                    };
                    self.queue_removal(&sent, trashed)?;
                }
            }
            Ok(())
        })
    }

    pub fn removals(&self, folder: FolderId) -> Result<Vec<Removal>> {
        let mut statement = self.connection.prepare(
            "SELECT id, folder, uid, uid_validity, trash FROM removals WHERE folder = ?1 ORDER BY id",
        )?;
        Ok(statement
            .query_map([folder], |row| {
                Ok(Removal {
                    id: row.get(0)?,
                    folder: row.get(1)?,
                    uid: row.get(2)?,
                    uid_validity: row.get(3)?,
                    trash: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// The server was asked for `removal`, and `gone` tells whether it did it; a note that was
    /// brought back meanwhile is then to be uploaded again.
    pub fn removed(&self, removal: &Removal, gone: bool) -> Result<()> {
        self.whole(|| {
            let queued = self.connection.execute(
                "DELETE FROM removals WHERE id = ?1 OR (?2 AND folder = ?3 AND uid = ?4)",
                params![removal.id, gone, removal.folder, removal.uid],
            )?;
            if gone && queued == 0 {
                self.connection.execute(
                    "UPDATE notes SET uid = NULL, dirty = 1 WHERE folder = ?1 AND uid = ?2",
                    params![removal.folder, removal.uid],
                )?;
            }
            Ok(())
        })
    }
}
