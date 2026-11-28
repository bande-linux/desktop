use std::ffi::OsStr;
use std::fs::Metadata;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use bande_intents::Refusal;
use bande_l10n::tr;
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, params};
use rustix::rand::{GetRandomFlags, getrandom};

const DATABASE: &str = "references.sqlite";
const VERSION: i32 = 1;
const PATIENCE: Duration = Duration::from_secs(5);
const LASTS: i64 = 30;
const DAY: i64 = 24 * 60 * 60;
const SCHEMA: &str = "
CREATE TABLE file (
    token TEXT PRIMARY KEY,
    path BLOB NOT NULL UNIQUE,
    identity TEXT,
    sort TEXT NOT NULL,
    next BLOB,
    next_identity TEXT,
    opened TEXT,
    agent TEXT,
    used INTEGER NOT NULL
) WITHOUT ROWID;
CREATE INDEX file_by_next ON file (next) WHERE next IS NOT NULL;
CREATE TABLE location (
    token TEXT PRIMARY KEY,
    key TEXT NOT NULL UNIQUE
) WITHOUT ROWID;
";
const COLUMNS: &str = "token, path, identity, sort, next, next_identity, opened, agent";

/// What a file is, whatever its name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity(String);

impl Identity {
    pub fn of(metadata: &Metadata) -> Self {
        let born = metadata
            .created()
            .ok()
            .and_then(|created| created.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        Self(format!("{}:{}:{born}", metadata.dev(), metadata.ino()))
    }

    /// The same with what changes when it is written to.
    pub fn stamp(&self, metadata: &Metadata) -> String {
        format!(
            "{}:{}:{}.{}",
            self.0,
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec()
        )
    }
}

/// The type and owner of a file, which a save keeps.
pub fn sort(metadata: &Metadata) -> String {
    let kind = match metadata.file_type() {
        kind if kind.is_dir() => "folder",
        kind if kind.is_file() => "file",
        kind if kind.is_symlink() => "link",
        _ => "other",
    };
    format!("{kind}:{}", metadata.uid())
}

/// What a token stands for.
#[derive(Debug, Clone)]
pub struct Known {
    pub token: String,
    pub path: PathBuf,
    pub identity: Option<Identity>,
    pub sort: String,
    pub next: Option<(PathBuf, Identity)>,
    pub opened: Option<String>,
    pub agent: Option<String>,
}

/// A file as it was seen, to give a token to.
pub struct Seen {
    pub path: PathBuf,
    pub metadata: Option<Metadata>,
    /// Whether another file at its path takes over its token.
    pub follows: bool,
}

impl Seen {
    pub fn new(path: PathBuf, metadata: Metadata) -> Self {
        Self {
            path,
            metadata: Some(metadata),
            follows: true,
        }
    }
}

/// The tokens that references to files and locations have.
pub struct Tokens {
    database: Mutex<Connection>,
}

fn unavailable(error: rusqlite::Error) -> Refusal {
    Refusal::unavailable(tr!(
        "References to files cannot be kept: {error}",
        error = error.to_string()
    ))
}

fn new_token() -> Result<String, Refusal> {
    let mut bytes = [0u8; 16];
    getrandom(&mut bytes, GetRandomFlags::empty())
        .map_err(|error| Refusal::failed(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn today() -> i64 {
    jiff::Timestamp::now().as_second() / DAY
}

fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn path(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(&bytes))
}

fn known(row: &Row<'_>) -> rusqlite::Result<Known> {
    let next: Option<Vec<u8>> = row.get(4)?;
    let next_identity: Option<String> = row.get(5)?;
    Ok(Known {
        token: row.get(0)?,
        path: path(row.get(1)?),
        identity: row.get::<_, Option<String>>(2)?.map(Identity),
        sort: row.get(3)?,
        next: next.map(path).zip(next_identity.map(Identity)),
        opened: row.get(6)?,
        agent: row.get(7)?,
    })
}

fn connect(folder: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(folder.join(DATABASE))?;
    connection.busy_timeout(PATIENCE)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    connection.pragma_update(None, "synchronous", "FULL")?;
    Ok(connection)
}

fn open(folder: &Path) -> rusqlite::Result<Connection> {
    let database = connect(folder)?;
    if version(&database)? != VERSION {
        database.execute_batch("DROP TABLE IF EXISTS file; DROP TABLE IF EXISTS location;")?;
        database.execute_batch(SCHEMA)?;
        database.pragma_update(None, "user_version", VERSION)?;
    }
    Ok(database)
}

fn version(connection: &Connection) -> rusqlite::Result<i32> {
    connection.pragma_query_value(None, "user_version", |row| row.get(0))
}

impl Tokens {
    pub fn open(folder: &Path) -> Result<Self, Refusal> {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(folder)
            .map_err(|error| Refusal::unavailable(error.to_string()))?;
        let database = open(folder).or_else(|error| match error.sqlite_error_code() {
            Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => {
                tracing::warn!("references to files are lost: {error}");
                std::fs::remove_file(folder.join(DATABASE))
                    .map_err(|error| Refusal::unavailable(error.to_string()))?;
                open(folder).map_err(unavailable)
            }
            _ => Err(unavailable(error)),
        })?;
        database
            .execute(
                "DELETE FROM file WHERE used < ?1 AND sort NOT LIKE 'folder:%'",
                [today() - LASTS],
            )
            .map_err(unavailable)?;
        Ok(Self {
            database: Mutex::new(database),
        })
    }

    fn database(&self) -> MutexGuard<'_, Connection> {
        self.database.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn known(&self, token: &str) -> Result<Option<Known>, Refusal> {
        let database = self.database();
        let found = database
            .query_row(
                &format!("SELECT {COLUMNS} FROM file WHERE token = ?1"),
                [token],
                known,
            )
            .optional()
            .map_err(unavailable)?;
        if found.is_some() {
            database
                .execute(
                    "UPDATE file SET used = ?2 WHERE token = ?1 AND used < ?2",
                    params![token, today()],
                )
                .map_err(unavailable)?;
        }
        Ok(found)
    }

    /// What the token of the file at `path` stands for, if it has one.
    pub fn at(&self, path: &Path) -> Result<Option<Known>, Refusal> {
        self.database()
            .query_row(
                &format!("SELECT {COLUMNS} FROM file WHERE path = ?1"),
                [bytes(path)],
                known,
            )
            .optional()
            .map_err(unavailable)
    }

    /// The tokens of the files that were seen, in their order.
    pub fn of(&self, seen: &[Seen]) -> Result<Vec<String>, Refusal> {
        let mut database = self.database();
        let transaction = database.transaction().map_err(unavailable)?;
        let tokens = seen
            .iter()
            .map(|seen| Self::token_of(&transaction, seen))
            .collect::<Result<Vec<_>, _>>()?;
        transaction.commit().map_err(unavailable)?;
        Ok(tokens)
    }

    fn token_of(database: &Connection, seen: &Seen) -> Result<String, Refusal> {
        let place = bytes(&seen.path);
        let identity = seen.metadata.as_ref().map(Identity::of);
        let sort = seen.metadata.as_ref().map(sort);
        if let Some(Identity(identity)) = &identity {
            let landed: Option<String> = database
                .prepare_cached("SELECT token FROM file WHERE next = ?1 AND next_identity = ?2")
                .and_then(|mut found| {
                    found
                        .query_row(params![place, identity], |row| row.get(0))
                        .optional()
                })
                .map_err(unavailable)?;
            if let Some(token) = landed {
                return Ok(token);
            }
        }
        let found = database
            .prepare_cached(&format!("SELECT {COLUMNS} FROM file WHERE path = ?1"))
            .and_then(|mut found| found.query_row([place], known).optional())
            .map_err(unavailable)?;
        if let Some(found) = found {
            let same = identity.is_none() || found.identity == identity;
            let followed = seen.follows && sort.as_ref() == Some(&found.sort);
            if same || followed || found.identity.is_none() {
                if !same {
                    Self::identify(database, &found.token, &identity, &sort)?;
                }
                return Ok(found.token);
            }
            Self::remove_at(database, &seen.path)?;
        }
        let token = new_token()?;
        database
            .prepare_cached(
                "INSERT INTO file (token, path, identity, sort, used) VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .and_then(|mut insert| {
                insert.execute(params![
                    token,
                    place,
                    identity.map(|identity| identity.0),
                    sort.unwrap_or_default(),
                    today()
                ])
            })
            .map_err(unavailable)?;
        Ok(token)
    }

    fn remove_at(database: &Connection, path: &Path) -> Result<(), Refusal> {
        database
            .execute("DELETE FROM file WHERE path = ?1", [bytes(path)])
            .map(drop)
            .map_err(unavailable)
    }

    fn identify(
        database: &Connection,
        token: &str,
        identity: &Option<Identity>,
        sort: &Option<String>,
    ) -> Result<(), Refusal> {
        database
            .execute(
                "UPDATE file SET identity = ?2, sort = coalesce(?3, sort) WHERE token = ?1",
                params![token, identity.as_ref().map(|identity| &identity.0), sort],
            )
            .map(drop)
            .map_err(unavailable)
    }

    /// The file a token stands for was replaced by a save.
    pub fn follow(&self, token: &str, metadata: &Metadata) -> Result<(), Refusal> {
        Self::identify(
            &self.database(),
            token,
            &Some(Identity::of(metadata)),
            &Some(sort(metadata)),
        )
    }

    /// A token for what is about to be at `path`.
    pub fn reserve(&self, metadata: &Metadata, path: &Path) -> Result<String, Refusal> {
        let token = new_token()?;
        let mut database = self.database();
        let transaction = database.transaction().map_err(unavailable)?;
        Self::remove_at(&transaction, path)?;
        transaction
            .execute(
                "INSERT INTO file (token, path, identity, sort, used) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    token,
                    bytes(path),
                    Identity::of(metadata).0,
                    sort(metadata),
                    today()
                ],
            )
            .and_then(|_| transaction.commit())
            .map_err(unavailable)?;
        Ok(token)
    }

    /// What was reserved gets another place.
    pub fn place(&self, token: &str, path: &Path) -> Result<(), Refusal> {
        let mut database = self.database();
        let transaction = database.transaction().map_err(unavailable)?;
        Self::remove_others(&transaction, token, path)?;
        transaction
            .execute(
                "UPDATE file SET path = ?2, next = NULL, next_identity = NULL WHERE token = ?1",
                params![token, bytes(path)],
            )
            .and_then(|_| transaction.commit())
            .map_err(unavailable)
    }

    fn remove_others(database: &Connection, token: &str, path: &Path) -> Result<(), Refusal> {
        database
            .execute(
                "DELETE FROM file WHERE path = ?2 AND token <> ?1",
                params![token, bytes(path)],
            )
            .map(drop)
            .map_err(unavailable)
    }

    pub fn forget(&self, token: &str) -> Result<(), Refusal> {
        self.database()
            .execute("DELETE FROM file WHERE token = ?1", [token])
            .map(drop)
            .map_err(unavailable)
    }

    /// The file is about to be at `next`, so that it is found again whether it gets there or not.
    pub fn expect(&self, token: &str, next: &Path, identity: &Identity) -> Result<(), Refusal> {
        self.database()
            .execute(
                "UPDATE file SET next = ?2, next_identity = ?3 WHERE token = ?1",
                params![token, bytes(next), identity.0],
            )
            .map(drop)
            .map_err(unavailable)
    }

    /// It is where it was expected, and what was in it with it.
    pub fn moved(
        &self,
        token: &str,
        place: &Path,
        next: &Path,
        identity: &Identity,
    ) -> Result<(), Refusal> {
        if place == next {
            return Ok(());
        }
        let inside = |path: &Path| {
            let mut start = bytes(path).to_vec();
            start.push(b'/');
            start
        };
        let (from, to) = (inside(place), inside(next));
        let length = |start: &[u8]| i64::try_from(start.len()).unwrap_or(i64::MAX);
        let mut database = self.database();
        let transaction = database.transaction().map_err(unavailable)?;
        Self::remove_others(&transaction, token, next)?;
        transaction
            .execute(
                "DELETE FROM file WHERE substr(path, 1, ?2) = ?1",
                params![to, length(&to)],
            )
            .and_then(|_| {
                transaction.execute(
                    "UPDATE file SET path = CAST(?3 || substr(path, ?2 + 1) AS BLOB)
                     WHERE substr(path, 1, ?2) = ?1",
                    params![from, length(&from), to],
                )
            })
            .and_then(|_| {
                transaction.execute(
                    "UPDATE file SET path = ?2, identity = ?3, next = NULL, next_identity = NULL
                     WHERE token = ?1",
                    params![token, bytes(next), identity.0],
                )
            })
            .and_then(|_| transaction.commit())
            .map_err(unavailable)
    }

    /// What was given to another owner when it was opened.
    pub fn opened(&self, token: &str, stamp: &str) -> Result<(), Refusal> {
        self.database()
            .execute(
                "UPDATE file SET opened = ?2 WHERE token = ?1",
                params![token, stamp],
            )
            .map(drop)
            .map_err(unavailable)
    }

    /// Who trashed it.
    pub fn handled_by(&self, token: &str, agent: Option<&str>) -> Result<(), Refusal> {
        self.database()
            .execute(
                "UPDATE file SET agent = ?2 WHERE token = ?1",
                params![token, agent],
            )
            .map(drop)
            .map_err(unavailable)
    }

    /// The tokens of the locations with these keys, in their order.
    pub fn of_locations(&self, keys: &[String]) -> Result<Vec<String>, Refusal> {
        let mut database = self.database();
        let transaction = database.transaction().map_err(unavailable)?;
        let mut tokens = Vec::new();
        for key in keys {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO location (token, key) VALUES (?1, ?2)",
                    params![new_token()?, key],
                )
                .map_err(unavailable)?;
            tokens.push(
                transaction
                    .query_row("SELECT token FROM location WHERE key = ?1", [key], |row| {
                        row.get(0)
                    })
                    .map_err(unavailable)?,
            );
        }
        transaction.commit().map_err(unavailable)?;
        Ok(tokens)
    }

    pub fn location(&self, token: &str) -> Result<Option<String>, Refusal> {
        self.database()
            .query_row(
                "SELECT key FROM location WHERE token = ?1",
                [token],
                |row| row.get(0),
            )
            .optional()
            .map_err(unavailable)
    }
}
