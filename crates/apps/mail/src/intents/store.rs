use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bande_intents::{
    Access, Address, Describe, Effect, Files, Limits, List, Name, Opened, Ref, Refusal, RichText,
    Store as Kept, Text, Undo, Wanted,
};
use bande_l10n::tr;
use bande_rich_text::Builder;
use bande_rich_text::markdown;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use zbus::blocking::Connection;

use super::DOMAIN;
use super::declared::{
    Attachment, CancelSend, Colour, Draft, EARLIER, Mailbox, MarkBack, Message, MoveBack,
    PutBackDraft, Restore, RestoreDraft, Role, SUBJECT, Send, Thread, Trash, TrashDraft,
};
use crate::compose::Outgoing;
use crate::drafts::{Drafts, Shelf};
use crate::imap::Role as ServerRole;
use crate::message::{Address as Person, Content, Envelope};
use crate::store::{Account, AccountId, Mailbox as Stored, MailboxId, MessageId, Store, Summary};

/// The type of the messages that are open in the window.
pub const MESSAGE: &str = "mail.message";
const ACCOUNT: &str = "accounts.account";
const ATTACHMENT: &str = "attachment";
const OF_MESSAGE: char = 'm';
const OF_DRAFT: char = 'd';

/// The program that shows the mail while it runs.
pub trait Program: std::marker::Send + Sync + 'static {
    /// Shows what changed, and has the open window send the changes of `accounts` to their
    /// servers: `false` when no window is open, so nothing was sent.
    fn changed(&self, accounts: Vec<AccountId>) -> Result<bool, Refusal>;

    /// The message selected in the window, if one is open.
    fn selected(&self) -> Result<Option<MessageId>, Refusal>;

    /// Whether the draft kept at `path` is being written in a window.
    fn is_open(&self, path: PathBuf) -> Result<bool, Refusal>;

    /// Opens `arguments` as a launch does.
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal>;
}

/// The offline store and the drafts of this computer, and the program that shows them.
pub struct Post {
    store: Mutex<Store>,
    pub(super) store_path: PathBuf,
    pub(super) drafts: Drafts,
    pub(super) program: Arc<dyn Program>,
    pub(super) connection: Connection,
    _lock: File,
}

pub(super) fn failed(error: impl ToString) -> Refusal {
    Refusal::failed(error.to_string())
}

pub(super) fn no_message() -> Refusal {
    Refusal::not_found(tr!("There is no such message"))
}

pub(super) fn no_mailbox() -> Refusal {
    Refusal::not_found(tr!("There is no such mailbox"))
}

pub(super) fn no_draft() -> Refusal {
    Refusal::not_found(tr!("There is no such draft"))
}

pub(super) fn no_attachment() -> Refusal {
    Refusal::not_found(tr!("There is no such attachment"))
}

pub(super) fn no_thread() -> Refusal {
    Refusal::not_found(tr!("There is no such conversation"))
}

pub(super) fn being_written() -> Refusal {
    Refusal::conflict(tr!("The draft is being written in a window"))
}

pub(super) fn being_sent() -> Refusal {
    Refusal::conflict(tr!("The draft is being sent and cannot be changed"))
}

pub(super) fn changed_since() -> Refusal {
    Refusal::conflict(tr!("The draft was changed by something else"))
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn at(seconds: i64) -> jiff::Zoned {
    Timestamp::from_second(seconds)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .to_zoned(TimeZone::system())
}

/// Plain text as Markdown that reads as the same text.
pub(super) fn rich(text: &str) -> RichText {
    let mut builder = Builder::default();
    for line in text.replace("\r\n", "\n").split('\n') {
        builder.text(line, &Default::default());
        builder.line_break();
    }
    RichText(markdown::write_sanitised(&builder.finish()))
}

/// The text of a message written from Markdown, which reads well as it is.
pub(super) fn plain(body: &RichText) -> String {
    markdown::sanitise(&body.0)
}

pub(super) fn address(person: &Person) -> Option<Address> {
    let full = person.full();
    (!full.contains(char::is_control) && person.email.contains('@')).then_some(Address(full))
}

pub(super) fn addresses(people: &[Person]) -> List<Address, 100> {
    List(people.iter().filter_map(address).take(100).collect())
}

pub(super) fn people(addresses: &[Address]) -> Vec<Person> {
    addresses
        .iter()
        .flat_map(|address| crate::message::parse_addresses(&address.0))
        .collect()
}

pub(super) fn subject(text: &str) -> Text<SUBJECT> {
    Text::clipped(&text.replace(char::is_control, " "))
}

pub(super) fn account_ref(account: AccountId) -> String {
    format!("{ACCOUNT}:{account}")
}

pub(super) fn attachment_ref(of: char, token: &str, index: usize) -> Ref<Attachment> {
    Ref::new(&format!("{of}{token}-{index}"))
}

fn attachment_of(attachment: &Ref<Attachment>) -> Option<(char, &str, usize)> {
    let token = attachment.token();
    let of = token.chars().next()?;
    let (named, index) = token.get(1..)?.split_once('-')?;
    Some((of, named, index.parse().ok()?))
}

impl Post {
    pub(super) fn open(
        program: Arc<dyn Program>,
        connection: &Connection,
    ) -> Result<Self, Refusal> {
        let unavailable = |error: &dyn std::fmt::Display| Refusal::unavailable(error.to_string());
        let store_path =
            bande_mail_core::accounts::store_path().map_err(|error| unavailable(&error))?;
        if let Some(folder) = store_path.parent() {
            std::fs::create_dir_all(folder).map_err(|error| unavailable(&error))?;
        }
        let store = Store::open(&store_path).map_err(|error| unavailable(&error))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(store_path.with_extension("lock"))
            .map_err(|error| unavailable(&error))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                Refusal::unavailable(tr!("Another program is using the mail. Try again."))
            }
            TryLockError::Error(error) => unavailable(&error),
        })?;
        let drafts = Drafts::open().map_err(|error| unavailable(&error))?;
        let post = Self {
            store: Mutex::new(store),
            store_path,
            drafts,
            program,
            connection: connection.clone(),
            _lock: lock,
        };
        put_back_held(&post.drafts, &post.connection);
        Ok(post)
    }

    pub(super) fn selected(&self) -> Result<Option<MessageId>, Refusal> {
        self.program.selected()
    }

    pub(super) fn read<T>(
        &self,
        act: impl FnOnce(&Store) -> crate::error::Result<T>,
    ) -> Result<T, Refusal> {
        act(&locked(&self.store)).map_err(failed)
    }

    pub(super) fn accounts(&self) -> Result<Vec<Account>, Refusal> {
        Ok(self
            .read(Store::accounts)?
            .into_iter()
            .filter(|account| account.enabled)
            .collect())
    }

    pub(super) fn covers_mailbox(
        &self,
        mailbox: &Stored,
        limits: &Limits,
    ) -> Result<bool, Refusal> {
        let token = self.read(|store| store.mailbox_token(mailbox.id))?;
        Ok(limits.covers(DOMAIN, Ref::<Mailbox>::new(&token).as_str())
            || limits.covers(DOMAIN, &account_ref(mailbox.account)))
    }

    pub(super) fn mailbox_ref(&self, mailbox: MailboxId) -> Result<Ref<Mailbox>, Refusal> {
        Ok(Ref::new(&self.read(|store| store.mailbox_token(mailbox))?))
    }

    /// The mailbox a reference names, if the caller may reach it.
    pub(super) fn mailbox(
        &self,
        mailbox: &Ref<Mailbox>,
        limits: &Limits,
    ) -> Result<Stored, Refusal> {
        let token = mailbox.token().to_owned();
        let stored = self
            .read(|store| {
                Ok(match store.named_mailbox(&token)? {
                    Some(id) => store.mailbox(id)?,
                    None => None,
                })
            })?
            .ok_or_else(no_mailbox)?;
        match self.covers_mailbox(&stored, limits)? {
            true => Ok(stored),
            false => Err(no_mailbox()),
        }
    }

    pub(super) fn message_ref(&self, id: MessageId) -> Result<Option<Ref<Message>>, Refusal> {
        Ok(self
            .read(|store| store.message_token(id))?
            .map(|token| Ref::new(&token)))
    }

    /// The message a reference names, with the mailbox it is in, if the caller may reach it.
    pub(super) fn message(
        &self,
        message: &Ref<Message>,
        limits: &Limits,
    ) -> Result<(Summary, Stored), Refusal> {
        let token = message.token().to_owned();
        let found = self.read(|store| {
            let Some(id) = store.named_message(&token)? else {
                return Ok(None);
            };
            let Some(summary) = store.summary(id)? else {
                return Ok(None);
            };
            Ok(store
                .mailbox(summary.mailbox)?
                .map(|mailbox| (summary, mailbox)))
        })?;
        let (summary, mailbox) = found.ok_or_else(no_message)?;
        let enabled = self
            .accounts()?
            .iter()
            .any(|account| account.id == mailbox.account);
        match enabled && self.covers_mailbox(&mailbox, limits)? {
            true => Ok((summary, mailbox)),
            false => Err(no_message()),
        }
    }

    pub(super) fn is_shared(&self, mailbox: MailboxId) -> Result<bool, Refusal> {
        self.read(|store| store.is_shared(mailbox))
    }

    /// What changing messages in these mailboxes causes.
    pub(super) fn effects(&self, mailboxes: &[MailboxId]) -> Result<Vec<Effect>, Refusal> {
        let mut effects = Vec::new();
        for mailbox in mailboxes {
            effects.push(match self.is_shared(*mailbox)? {
                true => Effect::Send,
                false => Effect::Change,
            });
        }
        effects.sort();
        effects.dedup();
        if effects.is_empty() {
            effects.push(Effect::Change);
        }
        Ok(effects)
    }

    pub(super) fn with_role(
        &self,
        account: AccountId,
        role: ServerRole,
    ) -> Result<Option<Stored>, Refusal> {
        self.read(|store| store.mailbox_with_role(account, role))
    }

    /// The raw message, fetched from its own server when only its header is on this computer.
    pub(super) fn raw(&self, summary: &Summary, mailbox: &Stored) -> Result<Vec<u8>, Refusal> {
        if let Some(body) = self.read(|store| store.body(summary.id))? {
            return Ok(body);
        }
        let account = self
            .accounts()?
            .into_iter()
            .find(|account| account.id == mailbox.account)
            .ok_or_else(no_message)?;
        super::server::fetch(&account, &self.store_path, mailbox, summary.uid)?;
        self.read(|store| store.body(summary.id))?
            .ok_or_else(|| Refusal::unavailable(tr!("The message is not on its server any more")))
    }

    /// The account a draft is sent from.
    pub(super) fn sender(&self, outgoing: &Outgoing) -> Result<Option<Account>, Refusal> {
        Ok(self.accounts()?.into_iter().find(|account| {
            account
                .email
                .eq_ignore_ascii_case(&outgoing.draft.from.email)
        }))
    }

    pub(super) fn covers_draft(
        &self,
        outgoing: &Outgoing,
        limits: &Limits,
    ) -> Result<bool, Refusal> {
        match self.sender(outgoing)? {
            Some(account) => self.covers_account(account.id, limits),
            None => Ok(limits.within(DOMAIN).is_none()),
        }
    }

    /// Whether the caller may reach the drafts of an account.
    pub(super) fn covers_account(
        &self,
        account: AccountId,
        limits: &Limits,
    ) -> Result<bool, Refusal> {
        if limits.covers(DOMAIN, &account_ref(account)) {
            return Ok(true);
        }
        match self.with_role(account, ServerRole::Drafts)? {
            Some(drafts) => self.covers_mailbox(&drafts, limits),
            None => Ok(false),
        }
    }

    /// The draft a reference names on one of `shelves`, if the caller may reach it.
    pub(super) fn draft(
        &self,
        draft: &Ref<Draft>,
        shelves: &[Shelf],
        limits: &Limits,
    ) -> Result<(Shelf, Outgoing), Refusal> {
        let shelf = self
            .drafts
            .shelf_of(draft.token())
            .filter(|shelf| shelves.contains(shelf))
            .ok_or_else(no_draft)?;
        let outgoing = self
            .drafts
            .read(draft.token(), shelf)
            .map_err(failed)?
            .ok_or_else(no_draft)?;
        match self.covers_draft(&outgoing, limits)? {
            true => Ok((shelf, outgoing)),
            false => Err(no_draft()),
        }
    }

    /// Refuses to change a draft that a window has open.
    pub(super) fn not_open(&self, token: &str) -> Result<(), Refusal> {
        match self
            .program
            .is_open(self.drafts.path(token, Shelf::Drafts))?
        {
            true => Err(being_written()),
            false => Ok(()),
        }
    }

    /// Shows the change and sends what changed to the servers of `accounts`.
    pub(super) fn changed(&self, mut accounts: Vec<AccountId>) {
        accounts.sort_unstable();
        accounts.dedup();
        match self.program.changed(accounts.clone()) {
            Ok(true) => {}
            Ok(false) => super::server::push(self.store_path.clone(), accounts),
            Err(refusal) => {
                tracing::warn!("cannot show the change: {refusal}");
                super::server::push(self.store_path.clone(), accounts);
            }
        }
    }

    fn draft_thing(
        &self,
        reference: &Ref<Draft>,
        shelf: Shelf,
        outgoing: &Outgoing,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Draft {
        let draft = &outgoing.draft;
        let mine = outgoing.by_agent.is_some() && outgoing.by_agent.as_deref() == limits.agent();
        let sends = match shelf {
            Shelf::Outbox => std::fs::metadata(self.drafts.path(reference.token(), shelf))
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| jiff::Timestamp::try_from(modified).ok())
                .map(|modified| (modified + super::send::DELAY).to_zoned(TimeZone::system())),
            _ => None,
        };
        Draft {
            reference: reference.clone(),
            foreign: match mine {
                true => Vec::new(),
                false => vec!["title", "to", "cc", "bcc", "subject", "body", "attachments"],
            },
            title: match draft.subject.trim() {
                "" => tr!("New Message").into(),
                shown => subject(shown),
            },
            to: Some(addresses(&draft.to)),
            cc: Some(addresses(&draft.cc)),
            bcc: Some(addresses(&draft.bcc)),
            subject: Some(subject(&draft.subject)),
            body: wanted.has("body").then(|| rich(&draft.body)),
            attachments: Some(List(
                (0..draft.attachments.len().min(100))
                    .map(|index| attachment_ref(OF_DRAFT, reference.token(), index))
                    .collect(),
            )),
            sends,
            by_agent: Some(outgoing.by_agent.is_some()),
        }
    }

    fn message_thing(
        &self,
        reference: &Ref<Message>,
        summary: &Summary,
        mailbox: &Stored,
        wanted: &Wanted,
    ) -> Result<Message, Refusal> {
        let header = self
            .read(|store| store.header(summary.id))?
            .unwrap_or_default();
        let envelope = Envelope::parse(&header);
        let body = match wanted.has("body") {
            true => Some(self.raw(summary, mailbox)?),
            false => self.read(|store| store.body(summary.id))?,
        };
        let content = body.as_deref().map(Content::parse);
        let thread = match &summary.thread {
            Some(thread) => Some(Ref::new(
                &self.read(|store| store.thread_token(summary.account, thread))?,
            )),
            None => None,
        };
        Ok(Message {
            reference: reference.clone(),
            title: subject(&summary.subject),
            from: address(&summary.sender),
            to: Some(addresses(&envelope.to)),
            cc: Some(addresses(&envelope.cc)),
            date: Some(at(summary.date)),
            subject: Some(subject(&summary.subject)),
            body: match wanted.has("body") {
                true => content.as_ref().map(|content| rich(&content.text())),
                false => None,
            },
            attachments: content.as_ref().map(|content| {
                List(
                    (0..content.every_attachment().count().min(100))
                        .map(|index| attachment_ref(OF_MESSAGE, reference.token(), index))
                        .collect(),
                )
            }),
            thread,
            mailbox: Some(self.mailbox_ref(mailbox.id)?),
            read: Some(summary.flags.seen),
            flagged: Some(summary.flags.flagged),
            answered: Some(summary.flags.answered),
            junk: Some(mailbox.role == Some(ServerRole::Junk)),
            colour: Some(colour(summary)),
        })
    }

    /// The attachment a reference names, with its content, if the caller may reach it.
    pub(super) fn attachment(
        &self,
        attachment: &Ref<Attachment>,
        limits: &Limits,
    ) -> Result<(crate::message::Attachment, Vec<Effect>), Refusal> {
        let (of, token, index) = attachment_of(attachment).ok_or_else(no_attachment)?;
        match of {
            OF_MESSAGE => {
                let (summary, mailbox) = self.message(&Ref::new(token), limits)?;
                let raw = self.raw(&summary, &mailbox)?;
                let content = Content::parse(&raw);
                let found = content.every_attachment().nth(index).cloned();
                Ok((found.ok_or_else(no_attachment)?, vec![Effect::ReadForeign]))
            }
            OF_DRAFT => {
                let (_, outgoing) = self.draft(
                    &Ref::new(token),
                    &[Shelf::Drafts, Shelf::Outbox, Shelf::Trash],
                    limits,
                )?;
                let mine =
                    outgoing.by_agent.is_some() && outgoing.by_agent.as_deref() == limits.agent();
                let effects = match mine {
                    true => vec![Effect::Read],
                    false => vec![Effect::ReadForeign],
                };
                let found = outgoing.draft.attachments.into_iter().nth(index);
                Ok((found.ok_or_else(no_attachment)?, effects))
            }
            _ => Err(no_attachment()),
        }
    }

    fn mailbox_thing(&self, mailbox: &Stored, accounts: &[Account]) -> Result<Mailbox, Refusal> {
        let name = Name::new(&shown_name(mailbox));
        let account = accounts
            .iter()
            .find(|account| account.id == mailbox.account)
            .map(|account| account.label().to_owned())
            .unwrap_or_default();
        let title = match accounts.len() {
            1 => name.clone(),
            _ => Name::new(&tr!(
                "{mailbox} in {account}",
                mailbox = name.as_str().to_owned(),
                account = account
            )),
        };
        Ok(Mailbox {
            reference: self.mailbox_ref(mailbox.id)?,
            title,
            name: Some(name),
            role: Some(role(mailbox.role)),
            unread: Some(i64::from(mailbox.unread)),
            shared: Some(self.is_shared(mailbox.id)?),
        })
    }

    pub(super) fn thread(
        &self,
        thread: &Ref<Thread>,
        limits: &Limits,
    ) -> Result<(AccountId, Vec<(Summary, Stored)>), Refusal> {
        let token = thread.token().to_owned();
        let (account, key) = self
            .read(|store| store.named_thread(&token))?
            .ok_or_else(no_thread)?;
        let summaries = self.read(|store| store.thread_messages(account, &key))?;
        let mut reached = Vec::new();
        for summary in summaries {
            let mailbox = self
                .read(|store| store.mailbox(summary.mailbox))?
                .ok_or_else(no_thread)?;
            if self.covers_mailbox(&mailbox, limits)? {
                reached.push((summary, mailbox));
            }
        }
        match reached.is_empty() {
            true => Err(no_thread()),
            false => Ok((account, reached)),
        }
    }
}

/// Puts what was held to be sent when Mail last ended among the drafts, once a process and
/// before anything is sent, and tells the person of those that may have gone out.
pub fn put_back_held(drafts: &Drafts, connection: &Connection) {
    let interrupted = match drafts.settle() {
        Ok(interrupted) => interrupted,
        Err(error) => return tracing::warn!("cannot put back the held messages: {error}"),
    };
    for message in interrupted {
        let subject = match message.subject.trim() {
            "" => tr!("A message"),
            subject => tr!("“{subject}”", subject = subject.to_owned()),
        };
        let told = bande_notify::client::notify(
            connection,
            &bande_notify::client::Request {
                app_name: "",
                replaces_id: 0,
                app_icon: "org.bande.Mail",
                summary: &tr!("{subject} may have been sent", subject = subject),
                body: &tr!(
                    "Mail ended while sending it. It is in Drafts on this computer and was not sent again."
                ),
                actions: &[],
                urgency: bande_notify::Urgency::Normal,
                sound: None,
                desktop_entry: Some("org.bande.Mail"),
            },
        );
        if let Err(error) = told {
            tracing::warn!(
                "cannot tell that {} may have been sent: {error}",
                message.message_id
            );
        }
    }
}

pub(super) fn shown_name(mailbox: &Stored) -> String {
    match mailbox.role {
        Some(ServerRole::Inbox) => tr!("Inbox"),
        _ => mailbox.name.clone(),
    }
}

pub(super) fn role(role: Option<ServerRole>) -> Role {
    match role {
        Some(ServerRole::Inbox) => Role::Inbox,
        Some(ServerRole::Drafts) => Role::Drafts,
        Some(ServerRole::Sent) => Role::Sent,
        Some(ServerRole::Archive) => Role::Archive,
        Some(ServerRole::Junk) => Role::Junk,
        Some(ServerRole::Trash) => Role::Trash,
        _ => Role::None,
    }
}

pub(super) const COLOURS: [Colour; 7] = [
    Colour::Red,
    Colour::Orange,
    Colour::Yellow,
    Colour::Green,
    Colour::Blue,
    Colour::Purple,
    Colour::Grey,
];

pub(super) fn colour(summary: &Summary) -> Colour {
    match summary.flags.flagged {
        true => COLOURS
            .get(usize::from(summary.flags.color))
            .copied()
            .unwrap_or(Colour::Red),
        false => Colour::None,
    }
}

/// The message as text that is the same as long as what intents change is.
pub(super) fn meaning(summary: &Summary, mailbox: &Stored) -> String {
    format!(
        "{} {} {} {} {}",
        mailbox.account,
        mailbox.path,
        summary.flags.seen,
        summary.flags.flagged,
        summary.flags.color
    )
}

impl Kept for Post {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let unlimited = Limits::default();
        if let Some(draft) = Ref::<Draft>::parse(reference) {
            let shelf = self.drafts.shelf_of(draft.token()).ok_or_else(no_draft)?;
            let bytes = self
                .drafts
                .bytes(draft.token(), shelf)
                .map_err(failed)?
                .ok_or_else(no_draft)?;
            return Ok(format!("{shelf:?} {}", ring_digest(&bytes)));
        }
        let message = Ref::<Message>::parse(reference).ok_or_else(no_message)?;
        let (summary, mailbox) = self.message(&message, &unlimited)?;
        Ok(meaning(&summary, &mailbox))
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let on =
            |draft: &Ref<Draft>, shelf: Shelf| self.drafts.shelf_of(draft.token()) == Some(shelf);
        if let Some(trash) = undo.arguments::<TrashDraft>() {
            return Ok(on(&trash.draft, Shelf::Drafts).then_some(undo));
        }
        if let Some(restore) = undo.arguments::<RestoreDraft>() {
            return Ok(on(&restore.draft, Shelf::Trash).then_some(undo));
        }
        if let Some(earlier) = undo.arguments::<PutBackDraft>() {
            let now = self
                .drafts
                .bytes(earlier.draft.token(), Shelf::Drafts)
                .map_err(failed)?;
            return Ok((now.as_deref() != Some(earlier.earlier.0.as_bytes())).then_some(undo));
        }
        if let Some(cancel) = undo.arguments::<CancelSend>() {
            if on(&cancel.draft, Shelf::Outbox) {
                self.drafts
                    .shelve(cancel.draft.token(), Shelf::Outbox, Shelf::Drafts)
                    .map_err(failed)?;
            }
            return Ok(None);
        }
        if let Some(send) = undo.arguments::<Send>() {
            return Ok(on(&send.draft, Shelf::Drafts).then_some(undo));
        }
        let changed = undo.arguments::<MoveBack>().is_some()
            || undo.arguments::<MarkBack>().is_some()
            || undo.arguments::<Trash>().is_some()
            || undo.arguments::<Restore>().is_some();
        Ok(changed.then_some(undo))
    }
}

pub(super) fn ring_digest(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn earlier(bytes: Vec<u8>) -> Result<Text<EARLIER>, Refusal> {
    match bytes.len() <= EARLIER {
        true => String::from_utf8(bytes).map(Text).map_err(|_| {
            Refusal::unavailable(tr!(
                "This draft cannot be changed in a way that can be undone"
            ))
        }),
        false => Err(Refusal::unavailable(tr!(
            "This draft is too large to be changed in a way that can be undone"
        ))),
    }
}

impl Describe<Message> for Post {
    fn describe(
        &self,
        reference: &Ref<Message>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Message, Refusal> {
        let (summary, mailbox) = self.message(reference, limits)?;
        self.message_thing(reference, &summary, &mailbox, wanted)
    }
}

impl Describe<Thread> for Post {
    fn describe(
        &self,
        reference: &Ref<Thread>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Thread, Refusal> {
        let (_, messages) = self.thread(reference, limits)?;
        let mut people: Vec<Address> = Vec::new();
        let mut references = Vec::new();
        for (summary, _) in &messages {
            if let Some(sender) = address(&summary.sender)
                && !people.contains(&sender)
                && people.len() < 100
            {
                people.push(sender);
            }
            if let Some(message) = self.message_ref(summary.id)?
                && references.len() < 1000
            {
                references.push(message);
            }
        }
        let first = messages
            .first()
            .map(|(summary, _)| summary.subject.as_str());
        let last = messages.iter().map(|(summary, _)| summary.date).max();
        Ok(Thread {
            reference: reference.clone(),
            title: subject(first.unwrap_or_default()),
            subject: first.map(subject),
            messages: Some(List(references)),
            last: last.map(at),
            people: Some(List(people)),
        })
    }
}

impl Describe<Mailbox> for Post {
    fn describe(
        &self,
        reference: &Ref<Mailbox>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Mailbox, Refusal> {
        let mailbox = self.mailbox(reference, limits)?;
        self.mailbox_thing(&mailbox, &self.accounts()?)
    }
}

impl Describe<Draft> for Post {
    fn describe(
        &self,
        reference: &Ref<Draft>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Draft, Refusal> {
        let (shelf, outgoing) = self.draft(
            reference,
            &[Shelf::Drafts, Shelf::Outbox, Shelf::Trash],
            limits,
        )?;
        Ok(self.draft_thing(reference, shelf, &outgoing, wanted, limits))
    }
}

impl Describe<Attachment> for Post {
    fn describe(
        &self,
        reference: &Ref<Attachment>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Attachment, Refusal> {
        let (attachment, _) = self.attachment(reference, limits)?;
        let name: Text<1024> = Text::clipped(&attachment.name.replace(char::is_control, " "));
        Ok(Attachment {
            reference: reference.clone(),
            title: name.clone(),
            name: Some(name),
            size: Some(i64::try_from(attachment.data.len()).unwrap_or(i64::MAX)),
            media_type: Some(Text::clipped(&attachment.mime)),
        })
    }
}

impl Files for Post {
    fn open(
        &self,
        reference: &str,
        access: Access,
        limits: &Limits,
    ) -> Result<(Opened, Vec<Effect>), Refusal> {
        let attachment = Ref::<Attachment>::parse(reference).ok_or_else(no_attachment)?;
        if access != Access::Read {
            return Err(Refusal::invalid("access", vec![tr!("read")]));
        }
        let (attachment, effects) = self.attachment(&attachment, limits)?;
        let memory = rustix::fs::memfd_create(ATTACHMENT, rustix::fs::MemfdFlags::CLOEXEC)
            .map_err(failed)?;
        let mut file = File::from(memory);
        file.write_all(&attachment.data).map_err(failed)?;
        file.seek(SeekFrom::Start(0)).map_err(failed)?;
        Ok((
            Opened {
                file: file.into(),
                reference: reference.to_owned(),
                name: attachment.name,
                media_type: attachment.mime,
                size: u64::try_from(attachment.data.len()).unwrap_or(u64::MAX),
            },
            effects,
        ))
    }
}
