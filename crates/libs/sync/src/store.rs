use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::model::{Agreed, Digest, OWN, Record, Result, Stamp, Version};

const SCHEMA_VERSION: i32 = 1;

const PAST: i64 = 50;
const PAST_GONE: i64 = 100_000;
const NUMBERS: i64 = 1000;

const SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value) WITHOUT ROWID;
CREATE TABLE records(
    path TEXT PRIMARY KEY, digest BLOB, exec INTEGER,
    inode INTEGER, size INTEGER, modified INTEGER, changed INTEGER, here_at INTEGER,
    there_size INTEGER, there_modified INTEGER, tag TEXT, there_exec INTEGER, id TEXT,
    there_at INTEGER, read_at INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE past(id INTEGER PRIMARY KEY, path TEXT, digest BLOB, UNIQUE(path, digest));
CREATE INDEX past_digest ON past(digest);
CREATE INDEX records_digest ON records(digest);
CREATE TABLE intended(
    path TEXT, digest BLOB, at INTEGER NOT NULL, done INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY(path, digest)
) WITHOUT ROWID;
CREATE TABLE staged(
    name TEXT PRIMARY KEY, path TEXT NOT NULL, fetched BLOB, displaced BLOB
) WITHOUT ROWID;
CREATE TABLE taking(
    name TEXT PRIMARY KEY, path TEXT NOT NULL, target TEXT, digest BLOB, missed INTEGER
) WITHOUT ROWID;
CREATE TABLE kept(name TEXT PRIMARY KEY, path TEXT NOT NULL, digest BLOB) WITHOUT ROWID;
CREATE TABLE trashing(path TEXT PRIMARY KEY, digest BLOB NOT NULL) WITHOUT ROWID;
CREATE TABLE conflicts(
    id INTEGER PRIMARY KEY, path TEXT NOT NULL, copy TEXT NOT NULL,
    here BLOB NOT NULL, there BLOB NOT NULL, at INTEGER NOT NULL
);
CREATE TABLE events(at INTEGER NOT NULL, side INTEGER NOT NULL, kind INTEGER NOT NULL);
CREATE TABLE allowed(path TEXT PRIMARY KEY) WITHOUT ROWID;
";

pub struct Store {
    connection: Connection,
    numbers: RefCell<Range<i64>>,
}

/// A file on its way into the folder here, under the engine's own name.
#[derive(Debug, Clone)]
pub struct Stage {
    pub name: String,
    pub path: String,
    /// What was fetched, once all of it was.
    pub fetched: Option<Digest>,
    /// What it replaces, if what it replaces was seen.
    pub displaced: Option<Digest>,
}

impl Stage {
    pub fn staged(&self) -> String {
        format!("{OWN}/{}", self.name)
    }
}

/// Something taken from its place on the server, to be put elsewhere or kept as deleted.
#[derive(Debug, Clone)]
pub struct Taking {
    pub name: String,
    pub path: String,
    pub target: Option<String>,
    /// `None` for a folder.
    pub digest: Option<Digest>,
    /// The server's clock when it was first looked for and not there.
    pub missed: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub id: i64,
    pub path: String,
    pub copy: String,
    pub here: Digest,
    pub there: Digest,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Place {
    Here,
    There,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    Deleted,
    Replaced,
    Reverted,
}

fn record(row: &Row<'_>) -> rusqlite::Result<(String, Record)> {
    let path = row.get(0)?;
    let Some(digest) = row.get::<_, Option<Digest>>(1)? else {
        return Ok((path, Record::Folder));
    };
    let stamp = match row.get::<_, Option<i64>>(3)? {
        Some(inode) => Some(Stamp {
            inode: inode.cast_unsigned(),
            size: row.get::<_, i64>(4)?.cast_unsigned(),
            modified: row.get(5)?,
            changed: row.get(6)?,
        }),
        None => None,
    };
    let version = match row.get::<_, Option<i64>>(8)? {
        Some(size) => Some(Version {
            size: size.cast_unsigned(),
            modified: row.get(9)?,
            tag: row.get(10)?,
            exec: row.get(11)?,
            id: row.get(12)?,
        }),
        None => None,
    };
    Ok((
        path,
        Record::File(Agreed {
            digest,
            exec: row.get(2)?,
            stamp,
            here_at: row.get(7)?,
            version,
            there_at: row.get(13)?,
        }),
    ))
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::on(Connection::open(path)?)
    }

    pub fn on(connection: Connection) -> Result<Self> {
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        let version: i32 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 0 {
            connection.execute_batch(&format!(
                "BEGIN; {SCHEMA} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            ))?;
        }
        Ok(Self {
            connection,
            numbers: RefCell::new(0..0),
        })
    }

    fn change(&self, sql: &str, values: impl rusqlite::Params) -> Result<()> {
        self.connection.prepare_cached(sql)?.execute(values)?;
        Ok(())
    }

    /// Does everything or nothing.
    pub fn together<T>(&self, change: impl FnOnce() -> Result<T>) -> Result<T> {
        let transaction = self.connection.unchecked_transaction()?;
        let ended = change().and_then(|value| Ok(transaction.commit().map(|()| value)?));
        if ended.is_err() {
            self.numbers.replace(0..0);
        }
        ended
    }

    pub fn text(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .connection
            .prepare_cached("SELECT value FROM meta WHERE key = ?1")?
            .query_row([key], |row| row.get(0))
            .optional()?)
    }

    pub fn set_text(&self, key: &str, value: &str) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO meta(key, value) VALUES(?1, ?2)",
            [key, value],
        )
    }

    /// A number never given out before by this database.
    pub fn next_number(&self) -> Result<i64> {
        let mut numbers = self.numbers.borrow_mut();
        if let Some(number) = numbers.next() {
            return Ok(number);
        }
        let end: i64 = self
            .connection
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES('number', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = value + ?1 RETURNING value",
            )?
            .query_row([NUMBERS], |row| row.get(0))?;
        *numbers = end - NUMBERS + 1..end;
        Ok(end - NUMBERS)
    }

    pub fn records(&self) -> Result<BTreeMap<String, Record>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT path, digest, exec, inode, size, modified, changed, here_at, there_size,
                there_modified, tag, there_exec, id, there_at FROM records",
        )?;
        let rows = statement.query_map([], record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn agree(&self, path: &str, record: &Record) -> Result<()> {
        let file = record.file();
        let earlier = self
            .connection
            .prepare_cached(
                "INSERT OR REPLACE INTO past(path, digest)
                 SELECT path, digest FROM records WHERE path = ?1 AND digest <> ?2",
            )?
            .execute(params![path, file.map(|file| file.digest)])?;
        if earlier > 0 {
            self.change(
                "DELETE FROM past WHERE path = ?1 AND id NOT IN
                    (SELECT id FROM past WHERE path = ?1 ORDER BY id DESC LIMIT ?2)",
                params![path, PAST],
            )?;
        }
        let stamp = file.and_then(|file| file.stamp);
        let version = file.and_then(|file| file.version.as_ref());
        self.change(
            "INSERT INTO records(path, digest, exec, inode, size, modified, changed, here_at,
                there_size, there_modified, tag, there_exec, id, there_at)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
             ON CONFLICT(path) DO UPDATE SET digest = ?2, exec = ?3, inode = ?4, size = ?5,
                modified = ?6, changed = ?7, here_at = ?8, there_size = ?9, there_modified = ?10,
                tag = ?11, there_exec = ?12, id = ?13, there_at = ?14",
            params![
                path,
                file.map(|file| file.digest),
                file.map(|file| file.exec),
                stamp.map(|stamp| stamp.inode.cast_signed()),
                stamp.map(|stamp| stamp.size.cast_signed()),
                stamp.map(|stamp| stamp.modified),
                stamp.map(|stamp| stamp.changed),
                file.map(|file| file.here_at),
                version.map(|version| version.size.cast_signed()),
                version.map(|version| version.modified),
                version.and_then(|version| version.tag.as_ref()),
                version.and_then(|version| version.exec),
                version.and_then(|version| version.id.as_ref()),
                file.map(|file| file.there_at),
            ],
        )
    }

    /// The agreed content is still here, read again under a new stamp.
    pub fn read_again(&self, path: &str, stamp: &Stamp, at: i64) -> Result<()> {
        self.change(
            "UPDATE records SET inode = ?2, size = ?3, modified = ?4, changed = ?5, here_at = ?6
             WHERE path = ?1",
            params![
                path,
                stamp.inode.cast_signed(),
                stamp.size.cast_signed(),
                stamp.modified,
                stamp.changed,
                at
            ],
        )
    }

    /// Both sides are seen to have this: what was under way to get there is over.
    pub fn settle(&self, path: &str, record: &Record) -> Result<()> {
        self.agree(path, record)?;
        self.intended_is_done(path)?;
        self.change("DELETE FROM allowed WHERE path = ?1", [path])
    }

    pub fn moved(&self, from: &str, to: &str, record: &Record) -> Result<()> {
        self.together(|| {
            self.agree(to, record)?;
            self.change(
                "UPDATE OR REPLACE past SET path = ?2 WHERE path = ?1",
                [from, to],
            )?;
            self.change("DELETE FROM records WHERE path = ?1", [from])?;
            self.intended_is_done(to)?;
            self.change("DELETE FROM allowed WHERE path = ?1", [from])
        })
    }

    /// Drops the oldest earlier versions of what is gone.
    pub fn prune(&self) -> Result<()> {
        self.change(
            "DELETE FROM past WHERE path NOT IN (SELECT path FROM records) AND id <
                (SELECT max(id) FROM past) - ?1",
            [PAST_GONE],
        )
    }

    /// Whether both sides have agreed on this content anywhere, now or before.
    pub fn is_old(&self, digest: &Digest) -> Result<bool> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT 1 FROM past WHERE digest = ?1
                 UNION ALL SELECT 1 FROM records WHERE digest = ?1",
            )?
            .exists([digest])?)
    }

    pub fn forget(&self, path: &str) -> Result<()> {
        self.together(|| {
            self.change(
                "INSERT OR REPLACE INTO past(path, digest)
                 SELECT path, digest FROM records WHERE path = ?1 AND digest IS NOT NULL",
                [path],
            )?;
            self.change("DELETE FROM records WHERE path = ?1", [path])?;
            self.change("DELETE FROM allowed WHERE path = ?1", [path])
        })
    }

    /// The files whose content on the server was last read longest ago.
    pub fn read_longest_ago(&self, before: i64, count: usize) -> Result<Vec<String>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT path FROM records WHERE digest IS NOT NULL AND read_at < ?1
             ORDER BY read_at LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![before, i64::try_from(count).unwrap_or(i64::MAX)],
            |row| row.get(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn was_read(&self, path: &str, at: i64) -> Result<()> {
        self.change(
            "UPDATE records SET read_at = ?2 WHERE path = ?1",
            params![path, at],
        )
    }

    /// This is about to be sent to the server, by whose clock it is `at`.
    pub fn intend(&self, path: &str, digest: &Digest, at: i64) -> Result<()> {
        self.change(
            "INSERT INTO intended(path, digest, at) VALUES(?1, ?2, ?3)
             ON CONFLICT DO UPDATE SET at = ?3, done = 0 WHERE at <> ?3 OR done <> 0",
            params![path, digest, at],
        )
    }

    pub fn intended_before(&self, at: i64) -> Result<BTreeSet<String>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path FROM intended WHERE done = 0 AND at < ?1")?;
        let rows = statement.query_map([at], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    fn intended_is_done(&self, path: &str) -> Result<()> {
        self.change(
            "UPDATE intended SET done = 1 WHERE path = ?1 AND done = 0",
            [path],
        )
    }

    /// What was sent there before what is agreed on now, within a day: a late write of it is
    /// no edit.
    pub fn superseded(&self, path: &str) -> Result<BTreeSet<Digest>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT digest FROM intended WHERE path = ?1 AND done = 1")?;
        let rows = statement.query_map([path], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn forget_superseded(&self, before: i64) -> Result<()> {
        self.change("DELETE FROM intended WHERE done = 1 AND at < ?1", [before])
    }

    pub fn intends_no_more(&self, path: &str) -> Result<()> {
        self.change("DELETE FROM intended WHERE path = ?1", [path])
    }

    pub fn intended(&self, path: &str) -> Result<BTreeSet<Digest>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT digest FROM intended WHERE path = ?1 AND done = 0")?;
        let rows = statement.query_map([path], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn stage(&self, stage: &Stage) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO staged(name, path, fetched, displaced)
             VALUES(?1, ?2, ?3, ?4)",
            params![stage.name, stage.path, stage.fetched, stage.displaced],
        )
    }

    pub fn staged(&self) -> Result<Vec<Stage>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT name, path, fetched, displaced FROM staged")?;
        let rows = statement.query_map([], |row| {
            Ok(Stage {
                name: row.get(0)?,
                path: row.get(1)?,
                fetched: row.get(2)?,
                displaced: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn unstage(&self, name: &str) -> Result<()> {
        self.change("DELETE FROM staged WHERE name = ?1", [name])
    }

    pub fn take(&self, taking: &Taking) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO taking(name, path, target, digest, missed)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            params![
                taking.name,
                taking.path,
                taking.target,
                taking.digest,
                taking.missed
            ],
        )
    }

    pub fn taking(&self) -> Result<Vec<Taking>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT name, path, target, digest, missed FROM taking")?;
        let rows = statement.query_map([], |row| {
            Ok(Taking {
                name: row.get(0)?,
                path: row.get(1)?,
                target: row.get(2)?,
                digest: row.get(3)?,
                missed: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn taken(&self, name: &str) -> Result<()> {
        self.change("DELETE FROM taking WHERE name = ?1", [name])
    }

    /// What was taken away stays under its new name on the server until it is old. `digest` is
    /// what it is to have then, where its version does not say so for certain.
    pub fn keep(&self, taking: &Taking, digest: Option<&Digest>) -> Result<()> {
        self.together(|| {
            self.change(
                "INSERT OR IGNORE INTO kept(name, path, digest) VALUES(?1, ?2, ?3)",
                params![taking.name, taking.path, digest],
            )?;
            self.taken(&taking.name)
        })
    }

    pub fn kept(&self) -> Result<BTreeMap<String, (String, Option<Digest>)>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT name, path, digest FROM kept")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn dropped(&self, name: &str) -> Result<()> {
        self.change("DELETE FROM kept WHERE name = ?1", [name])
    }

    /// A file is about to be moved to Trash, if this is its content.
    pub fn trash(&self, path: &str, digest: &Digest) -> Result<()> {
        self.change(
            "INSERT OR REPLACE INTO trashing(path, digest) VALUES(?1, ?2)",
            params![path, digest],
        )
    }

    pub fn trashing(&self) -> Result<Vec<(String, Digest)>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT path, digest FROM trashing")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn trashed(&self, path: &str) -> Result<()> {
        self.change("DELETE FROM trashing WHERE path = ?1", [path])
    }

    pub fn add_conflict(
        &self,
        path: &str,
        copy: &str,
        here: &Digest,
        there: &Digest,
        at: i64,
    ) -> Result<()> {
        self.change(
            "INSERT INTO conflicts(path, copy, here, there, at) VALUES(?1, ?2, ?3, ?4, ?5)",
            params![path, copy, here, there, at],
        )
    }

    pub fn conflicts(&self) -> Result<Vec<Conflict>> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT id, path, copy, here, there, at FROM conflicts ORDER BY at")?;
        let rows = statement.query_map([], |row| {
            Ok(Conflict {
                id: row.get(0)?,
                path: row.get(1)?,
                copy: row.get(2)?,
                here: row.get(3)?,
                there: row.get(4)?,
                at: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn end_conflict(&self, id: i64) -> Result<()> {
        self.change("DELETE FROM conflicts WHERE id = ?1", [id])
    }

    pub fn happened(&self, at: i64, side: Place, kind: Event) -> Result<()> {
        self.change(
            "INSERT INTO events(at, side, kind) VALUES(?1, ?2, ?3)",
            params![at, side as i64, kind as i64],
        )
    }

    /// How often it happened after `since`; earlier events are forgotten.
    pub fn count_since(&self, since: i64, side: Place, kind: Event) -> Result<usize> {
        self.change("DELETE FROM events WHERE at < ?1", [since])?;
        let count: i64 = self
            .connection
            .prepare_cached("SELECT count(*) FROM events WHERE side = ?1 AND kind = ?2")?
            .query_row(params![side as i64, kind as i64], |row| row.get(0))?;
        Ok(usize::try_from(count).unwrap_or(0))
    }

    pub fn allow(&self, path: &str) -> Result<()> {
        self.change("INSERT OR IGNORE INTO allowed(path) VALUES(?1)", [path])
    }

    pub fn disallow(&self, path: &str) -> Result<()> {
        self.change("DELETE FROM allowed WHERE path = ?1", [path])
    }

    pub fn allowed(&self) -> Result<BTreeSet<String>> {
        let mut statement = self.connection.prepare_cached("SELECT path FROM allowed")?;
        let rows = statement.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}
