use rusqlite::{OptionalExtension, params, params_from_iter};

use super::{
    ENABLED, Mailbox, MailboxId, MessageId, SUMMARY_COLUMNS, Store, Summary, like_pattern,
    search_terms, summary_from, term_filter, term_pattern,
};
use crate::error::Result;
use crate::store::AccountId;

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS message_tokens (
    token TEXT PRIMARY KEY,
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    uid_validity INTEGER NOT NULL,
    uid INTEGER,
    message_id TEXT,
    earlier TEXT,
    UNIQUE (account, path, uid_validity, uid)
);
CREATE TABLE IF NOT EXISTS mailbox_tokens (
    mailbox INTEGER PRIMARY KEY REFERENCES mailboxes(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS thread_tokens (
    account INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    thread TEXT NOT NULL,
    token TEXT NOT NULL UNIQUE,
    PRIMARY KEY (account, thread)
);
CREATE TABLE IF NOT EXISTS shared_mailboxes (
    mailbox INTEGER PRIMARY KEY REFERENCES mailboxes(id) ON DELETE CASCADE
);
";

/// What a search of the messages asks for; absent is no filter.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// The one message to look at, when it is known.
    pub only: Option<MessageId>,
    pub text: String,
    pub from: String,
    pub to: String,
    pub mailbox: Option<MailboxId>,
    pub after: Option<i64>,
    pub before: Option<i64>,
    pub unread: Option<bool>,
    pub flagged: Option<bool>,
    pub answered: Option<bool>,
    pub with_attachments: Option<bool>,
    pub larger_than: Option<i64>,
}

/// A message's place on its server, which is what its token names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub account: AccountId,
    pub path: String,
    pub earlier: Option<String>,
}

const NEW_TOKEN: &str = "lower(hex(randomblob(16)))";

impl Store {
    /// The messages that match, newest first, at most `limit`.
    pub fn query(&self, query: &Query, limit: usize) -> Result<Vec<Summary>> {
        let mut filters = String::new();
        let mut values: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(i64::try_from(limit).unwrap_or(i64::MAX))];
        for (field, term) in search_terms(&query.text) {
            filters.push_str(&term_filter(field, &term, values.len() + 1));
            values.push(Box::new(term_pattern(&term)));
        }
        let mut add = |filter: &str, value: Box<dyn rusqlite::ToSql>| {
            filters.push_str(&filter.replace('?', &format!("?{}", values.len() + 1)));
            values.push(value);
        };
        if !query.from.trim().is_empty() {
            add(
                " AND (m.sender_name LIKE ? ESCAPE '\\' OR m.sender_email LIKE ? ESCAPE '\\')",
                Box::new(like_pattern(&query.from)),
            );
        }
        if !query.to.trim().is_empty() {
            add(
                " AND m.recipients LIKE ? ESCAPE '\\'",
                Box::new(like_pattern(&query.to)),
            );
        }
        let filters_of: [(&str, Option<Box<dyn rusqlite::ToSql>>); 9] = [
            (" AND m.id = ?", query.only.map(|it| Box::new(it) as _)),
            (
                " AND m.mailbox = ?",
                query.mailbox.map(|it| Box::new(it) as _),
            ),
            (" AND m.date >= ?", query.after.map(|it| Box::new(it) as _)),
            (" AND m.date < ?", query.before.map(|it| Box::new(it) as _)),
            (" AND m.seen = ?", query.unread.map(|it| Box::new(!it) as _)),
            (
                " AND m.flagged = ?",
                query.flagged.map(|it| Box::new(it) as _),
            ),
            (
                " AND m.answered = ?",
                query.answered.map(|it| Box::new(it) as _),
            ),
            (
                " AND m.attachments = ?",
                query.with_attachments.map(|it| Box::new(it) as _),
            ),
            (
                " AND m.size > ?",
                query.larger_than.map(|it| Box::new(it) as _),
            ),
        ];
        for (filter, value) in filters_of {
            if let Some(value) = value {
                add(filter, value);
            }
        }
        let sql = format!(
            "SELECT {SUMMARY_COLUMNS} FROM messages m JOIN mailboxes b ON b.id = m.mailbox \
             WHERE m.deleted = 0{filters}{ENABLED} ORDER BY m.date DESC, m.id DESC LIMIT ?1"
        );
        let mut statement = self.connection.prepare(&sql)?;
        let found = statement
            .query_map(params_from_iter(values.iter()), summary_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(found)
    }

    /// The tokens of messages, in one transaction.
    pub fn message_tokens(&self, ids: &[MessageId]) -> Result<Vec<Option<String>>> {
        let transaction = self.connection.unchecked_transaction()?;
        let tokens = ids
            .iter()
            .map(|id| self.message_token(*id))
            .collect::<Result<_>>()?;
        transaction.commit()?;
        Ok(tokens)
    }

    /// The token that names a message to other programs, made when it has none.
    pub fn message_token(&self, id: MessageId) -> Result<Option<String>> {
        self.connection.execute(
            "UPDATE OR IGNORE message_tokens SET \
             uid_validity = (SELECT b.uid_validity FROM messages m \
             JOIN mailboxes b ON b.id = m.mailbox WHERE m.id = ?1), \
             uid = (SELECT uid FROM messages WHERE id = ?1) \
             WHERE token = (SELECT t.token FROM message_tokens t \
             JOIN mailboxes b ON b.account = t.account AND b.path = t.path \
             JOIN messages m ON m.mailbox = b.id \
             WHERE m.id = ?1 AND t.uid IS NULL AND t.message_id = m.message_id \
             AND b.uid_validity IS NOT NULL LIMIT 1)",
            [id],
        )?;
        self.connection.execute(
            &format!(
                "INSERT OR IGNORE INTO message_tokens (token, account, path, uid_validity, uid, \
                 message_id) SELECT {NEW_TOKEN}, b.account, b.path, b.uid_validity, m.uid, \
                 m.message_id FROM messages m JOIN mailboxes b ON b.id = m.mailbox \
                 WHERE m.id = ?1 AND b.uid_validity IS NOT NULL"
            ),
            [id],
        )?;
        Ok(self
            .connection
            .query_row(
                "SELECT t.token FROM message_tokens t JOIN mailboxes b \
                 ON b.account = t.account AND b.path = t.path AND b.uid_validity = t.uid_validity \
                 JOIN messages m ON m.mailbox = b.id AND m.uid = t.uid WHERE m.id = ?1",
                [id],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// The message a token names, followed to where the person moved it.
    pub fn named_message(&self, token: &str) -> Result<Option<MessageId>> {
        let found: Option<(MessageId, bool)> = self
            .connection
            .query_row(
                "SELECT m.id, t.uid IS NULL FROM message_tokens t \
                 JOIN mailboxes b ON b.account = t.account AND b.path = t.path \
                 JOIN messages m ON m.mailbox = b.id \
                 WHERE t.token = ?1 AND m.deleted = 0 AND ((t.uid IS NOT NULL \
                 AND b.uid_validity = t.uid_validity AND m.uid = t.uid) \
                 OR (t.uid IS NULL AND m.message_id = t.message_id)) \
                 ORDER BY m.id DESC LIMIT 1",
                [token],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((id, moved)) = found else {
            return Ok(None);
        };
        if moved {
            self.connection.execute(
                "UPDATE OR IGNORE message_tokens SET \
                 uid_validity = (SELECT b.uid_validity FROM messages m \
                 JOIN mailboxes b ON b.id = m.mailbox WHERE m.id = ?2), \
                 uid = (SELECT uid FROM messages WHERE id = ?2) WHERE token = ?1",
                params![token, id],
            )?;
        }
        Ok(Some(id))
    }

    /// The server mailbox a message token was in before it was last moved, and where it is.
    pub fn message_place(&self, token: &str) -> Result<Option<Place>> {
        Ok(self
            .connection
            .query_row(
                "SELECT account, path, earlier FROM message_tokens WHERE token = ?1",
                [token],
                |row| {
                    Ok(Place {
                        account: row.get(0)?,
                        path: row.get(1)?,
                        earlier: row.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    /// Follows the tokens of messages that are moved to `target`, by their `Message-ID`.
    pub(super) fn follow_moves(
        &self,
        moved: &[(Mailbox, u32, u32)],
        target: &Mailbox,
    ) -> Result<()> {
        for (mailbox, uid, validity) in moved {
            self.connection.execute(
                "UPDATE OR IGNORE message_tokens SET earlier = path, path = ?5, uid = NULL \
                 WHERE account = ?1 AND path = ?2 AND uid_validity = ?3 AND uid = ?4 \
                 AND message_id IS NOT NULL",
                params![mailbox.account, mailbox.path, validity, uid, target.path],
            )?;
        }
        Ok(())
    }

    /// The token that names a mailbox, made when it has none.
    pub fn mailbox_token(&self, mailbox: MailboxId) -> Result<String> {
        self.connection.execute(
            &format!(
                "INSERT OR IGNORE INTO mailbox_tokens (mailbox, token) VALUES (?1, {NEW_TOKEN})"
            ),
            [mailbox],
        )?;
        Ok(self.connection.query_row(
            "SELECT token FROM mailbox_tokens WHERE mailbox = ?1",
            [mailbox],
            |row| row.get(0),
        )?)
    }

    pub fn named_mailbox(&self, token: &str) -> Result<Option<MailboxId>> {
        Ok(self
            .connection
            .query_row(
                "SELECT mailbox FROM mailbox_tokens WHERE token = ?1",
                [token],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn mailbox_at(&self, account: AccountId, path: &str) -> Result<Option<Mailbox>> {
        Ok(self
            .mailboxes(account)?
            .into_iter()
            .find(|mailbox| mailbox.path == path))
    }

    /// The token of the conversation `thread` of an account, made when it has none.
    pub fn thread_token(&self, account: AccountId, thread: &str) -> Result<String> {
        self.connection.execute(
            &format!(
                "INSERT OR IGNORE INTO thread_tokens (account, thread, token) \
                 VALUES (?1, ?2, {NEW_TOKEN})"
            ),
            params![account, thread],
        )?;
        Ok(self.connection.query_row(
            "SELECT token FROM thread_tokens WHERE account = ?1 AND thread = ?2",
            params![account, thread],
            |row| row.get(0),
        )?)
    }

    pub fn named_thread(&self, token: &str) -> Result<Option<(AccountId, String)>> {
        Ok(self
            .connection
            .query_row(
                "SELECT account, thread FROM thread_tokens WHERE token = ?1",
                [token],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// The messages of a conversation, oldest first, outside Trash and Junk.
    pub fn thread_messages(&self, account: AccountId, thread: &str) -> Result<Vec<Summary>> {
        let mut statement = self.connection.prepare(&format!(
            "SELECT {SUMMARY_COLUMNS} FROM messages m JOIN mailboxes b ON b.id = m.mailbox \
             WHERE b.account = ?1 AND m.thread = ?2 AND m.deleted = 0 \
             AND (b.role IS NULL OR b.role NOT IN ('trash', 'junk')) ORDER BY m.date, m.id"
        ))?;
        let found = statement
            .query_map(params![account, thread], summary_from)?
            .collect::<rusqlite::Result<_>>()?;
        Ok(found)
    }

    /// The conversations whose subject has every word, newest first, at most `limit`.
    pub fn threads(&self, words: &str, limit: usize) -> Result<Vec<(AccountId, String)>> {
        let mut filters = String::new();
        let mut values: Vec<Box<dyn rusqlite::ToSql>> =
            vec![Box::new(i64::try_from(limit).unwrap_or(i64::MAX))];
        for word in words.split_whitespace() {
            filters.push_str(&format!(
                " AND m.subject LIKE ?{} ESCAPE '\\'",
                values.len() + 1
            ));
            values.push(Box::new(like_pattern(word)));
        }
        let mut statement = self.connection.prepare(&format!(
            "SELECT b.account, m.thread FROM messages m JOIN mailboxes b ON b.id = m.mailbox \
             WHERE m.thread IS NOT NULL AND m.deleted = 0 \
             AND (b.role IS NULL OR b.role NOT IN ('trash', 'junk')){filters}{ENABLED} \
             GROUP BY b.account, m.thread ORDER BY max(m.date) DESC LIMIT ?1"
        ))?;
        let found = statement
            .query_map(params_from_iter(values.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(found)
    }

    pub fn is_shared(&self, mailbox: MailboxId) -> Result<bool> {
        Ok(self
            .connection
            .query_row(
                "SELECT 1 FROM shared_mailboxes WHERE mailbox = ?1",
                [mailbox],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Marks which mailboxes of an account others can read.
    pub fn set_shared(&self, account: AccountId, shared: &[String]) -> Result<()> {
        self.connection.execute(
            "DELETE FROM shared_mailboxes WHERE mailbox IN \
             (SELECT id FROM mailboxes WHERE account = ?1)",
            [account],
        )?;
        for path in shared {
            self.connection.execute(
                "INSERT OR IGNORE INTO shared_mailboxes (mailbox) \
                 SELECT id FROM mailboxes WHERE account = ?1 AND path = ?2",
                params![account, path],
            )?;
        }
        Ok(())
    }
}
