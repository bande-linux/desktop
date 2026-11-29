use bande_intents::{Address, Intent, List, Name, Ref, Refs, RichText, Text, Thing, Words};
use bande_l10n::text;
use jiff::Zoned;

/// The most bytes of a subject, as a header line allows.
pub const SUBJECT: usize = 998;
/// The most bytes of a draft whose change can be undone.
pub const EARLIER: usize = 16 * 1024 * 1024;

/// A mail message.
#[derive(Thing)]
#[thing(id = "mail.message", title = text!("Message"))]
pub struct Message {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<SUBJECT>,
    #[thing(foreign, find)]
    pub from: Option<Address>,
    #[thing(foreign)]
    pub to: Option<List<Address, 100>>,
    #[thing(foreign)]
    pub cc: Option<List<Address, 100>>,
    #[thing(find)]
    pub date: Option<Zoned>,
    #[thing(foreign, find)]
    pub subject: Option<Text<SUBJECT>>,
    #[thing(foreign, content)]
    pub body: Option<RichText>,
    pub attachments: Option<List<Ref<Attachment>, 100>>,
    pub thread: Option<Ref<Thread>>,
    #[thing(find)]
    pub mailbox: Option<Ref<Mailbox>>,
    #[thing(find)]
    pub read: Option<bool>,
    pub flagged: Option<bool>,
    pub answered: Option<bool>,
    pub junk: Option<bool>,
    pub colour: Option<Colour>,
}

/// A conversation: a message and the replies to it.
#[derive(Thing)]
#[thing(id = "mail.thread", title = text!("Conversation"))]
pub struct Thread {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<SUBJECT>,
    #[thing(foreign, find)]
    pub subject: Option<Text<SUBJECT>>,
    pub messages: Option<List<Ref<Message>, 1000>>,
    #[thing(find)]
    pub last: Option<Zoned>,
    #[thing(foreign)]
    pub people: Option<List<Address, 100>>,
}

/// A message being written, kept on this computer.
#[derive(Thing)]
#[thing(id = "mail.draft", title = text!("Draft"))]
pub struct Draft {
    pub reference: Ref<Self>,
    pub foreign: Vec<&'static str>,
    pub title: Text<SUBJECT>,
    #[thing(find)]
    pub to: Option<List<Address, 100>>,
    pub cc: Option<List<Address, 100>>,
    pub bcc: Option<List<Address, 100>>,
    #[thing(find)]
    pub subject: Option<Text<SUBJECT>>,
    #[thing(content)]
    pub body: Option<RichText>,
    pub attachments: Option<List<Ref<Attachment>, 100>>,
    /// When it is sent, while it is held to be sent.
    #[thing(find)]
    pub sends: Option<Zoned>,
    pub by_agent: Option<bool>,
}

/// A file attached to a message or a draft.
#[derive(Thing)]
#[thing(id = "mail.attachment", title = text!("Attachment"))]
pub struct Attachment {
    pub reference: Ref<Self>,
    #[thing(foreign, find)]
    pub title: Text<1024>,
    #[thing(foreign, find)]
    pub name: Option<Text<1024>>,
    #[thing(find)]
    pub size: Option<i64>,
    #[thing(find)]
    pub media_type: Option<Text<255>>,
}

/// A mailbox of an account.
#[derive(Thing)]
#[thing(id = "mail.mailbox", title = text!("Mailbox"))]
pub struct Mailbox {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub role: Option<Role>,
    #[thing(find)]
    pub unread: Option<i64>,
    #[thing(find)]
    pub shared: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Role {
    Inbox,
    Drafts,
    Sent,
    Archive,
    Junk,
    Trash,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Colour {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
    Grey,
    None,
}

/// Find messages; what is on this computer, without fetching anything.
#[derive(Intent)]
#[intent(id = "mail.find", title = text!("Find Messages"), effects = [Read, ReadForeign])]
pub struct Find {
    /// Words in the subject, the addresses or the text.
    pub text: Option<Text<256>>,
    pub from: Option<Text<256>>,
    pub to: Option<Text<256>>,
    pub mailbox: Option<Ref<Mailbox>>,
    pub after: Option<Zoned>,
    pub before: Option<Zoned>,
    pub unread: Option<bool>,
    pub flagged: Option<bool>,
    pub answered: Option<bool>,
    pub with_attachments: Option<bool>,
    pub larger_than: Option<i64>,
    /// The one open in the window.
    pub current: bool,
}

/// Find conversations by words of their subject, or the one of a message.
#[derive(Intent)]
#[intent(
    id = "mail.find_thread",
    title = text!("Find Conversations"),
    effects = [Read, ReadForeign]
)]
pub struct FindThread {
    pub text: Option<Text<256>>,
    pub message: Option<Ref<Message>>,
}

/// Get messages, with their text, which is fetched from the account's own server when it is not
/// on this computer yet; it does not mark them as read.
#[derive(Intent)]
#[intent(id = "mail.get", title = text!("Get Messages"), effects = [Read, ReadForeign])]
pub struct Get {
    pub messages: Refs<Message>,
    pub properties: List<Text<64>, 32>,
}

/// Find mailboxes by words of their names.
#[derive(Intent)]
#[intent(id = "mail.find_mailbox", title = text!("Find Mailboxes"), effects = [Read])]
pub struct FindMailbox {
    pub text: Option<Text<256>>,
}

/// Find the drafts on this computer.
#[derive(Intent)]
#[intent(
    id = "mail.find_draft",
    title = text!("Find Drafts"),
    effects = [Read, ReadForeign]
)]
pub struct FindDraft {
    /// Words in the subject or the text.
    pub text: Option<Text<256>>,
    pub to: Option<Text<256>>,
    /// Those held to be sent.
    pub scheduled: Option<bool>,
}

/// Get drafts, with their text.
#[derive(Intent)]
#[intent(id = "mail.get_draft", title = text!("Get Drafts"), effects = [Read, ReadForeign])]
pub struct GetDraft {
    pub drafts: Refs<Draft>,
    pub properties: List<Text<64>, 32>,
}

/// Write a draft; it stays on this computer until it is saved or sent.
#[derive(Intent)]
#[intent(
    id = "mail.create_draft",
    title = text!("New Message"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("new message to {to}"))]
)]
pub struct CreateDraft {
    pub to: List<Address, 100>,
    pub cc: List<Address, 100>,
    pub bcc: List<Address, 100>,
    pub subject: Option<Text<SUBJECT>>,
    pub body: Option<RichText>,
    pub attachments: List<Ref<File>, 50>,
    pub sign: bool,
    pub encrypt: bool,
}

/// Change a draft on this computer.
#[derive(Intent)]
#[intent(id = "mail.update_draft", title = text!("Change Draft"), effects = [Change], undo)]
pub struct UpdateDraft {
    pub draft: Ref<Draft>,
    pub to: Option<List<Address, 100>>,
    pub cc: Option<List<Address, 100>>,
    pub bcc: Option<List<Address, 100>>,
    pub subject: Option<Text<SUBJECT>>,
    pub body: Option<RichText>,
    /// Files that take the place of the attachments.
    pub attachments: Option<List<Ref<File>, 50>>,
    pub sign: Option<bool>,
    pub encrypt: Option<bool>,
}

/// Remove a draft on this computer, so that it can be brought back.
#[derive(Intent)]
#[intent(id = "mail.trash_draft", title = text!("Delete Draft"), effects = [Change], undo)]
pub struct TrashDraft {
    pub draft: Ref<Draft>,
}

/// Bring back a removed draft.
#[derive(Intent)]
#[intent(id = "mail.restore_draft", title = text!("Restore Draft"), effects = [Change], undo)]
pub struct RestoreDraft {
    pub draft: Ref<Draft>,
}

/// Write a reply to a message, quoting it, as a draft on this computer.
#[derive(Intent)]
#[intent(id = "mail.create_reply", title = text!("Reply"), effects = [Change], undo)]
pub struct CreateReply {
    pub message: Ref<Message>,
    /// To everyone the message went to.
    pub to_all: bool,
    pub cc: List<Address, 100>,
    pub bcc: List<Address, 100>,
    /// Comes before the quoted message.
    pub body: Option<RichText>,
    pub attachments: List<Ref<File>, 50>,
    pub sign: bool,
    pub encrypt: bool,
}

/// Forward a message with its attachments, as a draft on this computer.
#[derive(Intent)]
#[intent(id = "mail.create_forward", title = text!("Forward"), effects = [Change], undo)]
pub struct CreateForward {
    pub message: Ref<Message>,
    pub to: List<Address, 100>,
    pub cc: List<Address, 100>,
    pub bcc: List<Address, 100>,
    /// Comes before the forwarded message.
    pub body: Option<RichText>,
    pub attachments: List<Ref<File>, 50>,
    pub sign: bool,
    pub encrypt: bool,
}

/// Move messages to the archive of their account.
#[derive(Intent)]
#[intent(id = "mail.archive", title = text!("Archive Messages"), effects = [Change, Send], undo)]
pub struct Archive {
    pub messages: Refs<Message>,
}

/// Move messages to a mailbox of their account.
#[derive(Intent)]
#[intent(id = "mail.move", title = text!("Move Messages"), effects = [Change, Send], undo)]
pub struct Move {
    pub messages: Refs<Message>,
    pub mailbox: Ref<Mailbox>,
}

/// Move messages to the trash of their account.
#[derive(Intent)]
#[intent(id = "mail.trash", title = text!("Delete Messages"), effects = [Change, Send], undo)]
pub struct Trash {
    pub messages: Refs<Message>,
}

/// Bring messages back from the trash, to where they were.
#[derive(Intent)]
#[intent(id = "mail.restore", title = text!("Restore Messages"), effects = [Change, Send], undo)]
pub struct Restore {
    pub messages: Refs<Message>,
}

/// Mark messages as read or unread, flag them, or move them to or from Junk.
#[derive(Intent)]
#[intent(id = "mail.update", title = text!("Mark Messages"), effects = [Change, Send], undo)]
pub struct Update {
    pub messages: Refs<Message>,
    pub read: Option<bool>,
    pub flagged: Option<bool>,
    /// A flag of this colour, or none.
    pub colour: Option<Colour>,
    pub junk: Option<bool>,
}

/// Show a message to the person, without loading anything from elsewhere.
#[derive(Intent)]
#[intent(
    id = "mail.open",
    title = text!("Show in Mail"),
    effects = [Show],
    phrases = [phrase(text!("open message {message}"))]
)]
pub struct Open {
    pub message: Ref<Message>,
}

/// Show a draft to the person, to finish and send.
#[derive(Intent)]
#[intent(id = "mail.open_draft", title = text!("Show Draft"), effects = [Show])]
pub struct OpenDraft {
    pub draft: Ref<Draft>,
}

/// Send a draft. It is held for a few seconds first, when Cancel Sending takes it back.
#[derive(Intent)]
#[intent(id = "mail.send", title = text!("Send"), effects = [Send])]
pub struct Send {
    pub draft: Ref<Draft>,
    pub at: Option<Zoned>,
}

/// Take back a draft that is held to be sent, before it goes.
#[derive(Intent)]
#[intent(id = "mail.cancel_send", title = text!("Cancel Sending"), effects = [Change], undo)]
pub struct CancelSend {
    pub draft: Ref<Draft>,
}

/// Save attachments as files in a folder.
#[derive(Intent)]
#[intent(
    id = "mail.create_files",
    title = text!("Save Attachments"),
    effects = [Change, Send],
    undo
)]
pub struct CreateFiles {
    pub attachments: Refs<Attachment>,
    pub within: Ref<File>,
}

/// A file of the files owner.
pub struct File;

impl bande_intents::Referent for File {
    const TYPES: &'static [&'static str] = &["files.file"];
}

#[derive(Intent)]
#[intent(id = "mail.put_back_draft", title = text!("Change Draft"), effects = [Change])]
pub struct PutBackDraft {
    pub draft: Ref<Draft>,
    pub earlier: Text<EARLIER>,
}

#[derive(Intent)]
#[intent(id = "mail.move_back", title = text!("Move Messages"), effects = [Change, Send])]
pub struct MoveBack {
    pub messages: Refs<Message>,
    pub mailboxes: Refs<Mailbox>,
}

#[derive(Intent)]
#[intent(id = "mail.mark_back", title = text!("Mark Messages"), effects = [Change, Send])]
pub struct MarkBack {
    pub messages: Refs<Message>,
    /// For each message its earlier flags: `read flagged colour`, as `1 0 3`.
    pub flags: List<Text<16>, { bande_intents::IN_SET }>,
    /// For each message the mailbox it was in, when it was moved to or from Junk.
    pub mailboxes: Refs<Mailbox>,
}
