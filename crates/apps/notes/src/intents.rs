use bande_intents::{Intent, List, Name, Ref, Refs, RichText, Text, Thing, Words};
use bande_l10n::text;

use crate::note::MAX_NOTE_BYTES;

pub const TITLE_BYTES: usize = 65536;

/// A note.
#[derive(Thing)]
#[thing(id = "notes.note", title = text!("Note"))]
pub struct Note {
    pub reference: Ref<Self>,
    pub title: Text<TITLE_BYTES>,
    /// What comes after the title.
    #[thing(content)]
    pub body: Option<RichText>,
    #[thing(find)]
    pub folder: Option<Ref<Folder>>,
    pub created: Option<jiff::Zoned>,
    #[thing(find)]
    pub modified: Option<jiff::Zoned>,
    pub by_agent: Option<bool>,
    pub foreign: Vec<&'static str>,
}

/// A folder of notes, on this computer or in an account.
#[derive(Thing)]
#[thing(id = "notes.folder", title = text!("Notes Folder"))]
pub struct Folder {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub parent: Option<Ref<Folder>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Order {
    Modified,
    Title,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum At {
    Start,
    End,
}

/// Find notes by words, folder and when they last changed.
#[derive(Intent)]
#[intent(id = "notes.find", title = text!("Find Notes"), effects = [Read, ReadForeign])]
pub struct Find {
    /// Words that are all in the note.
    pub text: Option<Text<256>>,
    pub folder: Option<Ref<Folder>>,
    pub modified_after: Option<jiff::Zoned>,
    pub modified_before: Option<jiff::Zoned>,
    pub order: Option<Order>,
    /// Those in the trash, where a note stays for 30 days.
    pub trash: bool,
}

/// Get the text of notes and what is known of them.
#[derive(Intent)]
#[intent(id = "notes.get", title = text!("Get Notes"), effects = [Read, ReadForeign])]
pub struct Get {
    pub notes: Refs<Note>,
    pub properties: List<Text<64>, 32>,
}

/// Find the folders notes are kept in.
#[derive(Intent)]
#[intent(id = "notes.find_folder", title = text!("Find Notes Folders"), effects = [Read])]
pub struct FindFolder {
    pub text: Option<Text<256>>,
}

/// Write a new note, on this computer unless a folder is given.
#[derive(Intent)]
#[intent(
    id = "notes.create",
    title = text!("New Note"),
    effects = [Change, Send],
    undo,
    phrases = [phrase(text!("new note {title}"))]
)]
pub struct Create {
    /// The first line; without it, the first line of the body is the title.
    pub title: Option<Text<255>>,
    pub body: Option<RichText>,
    pub folder: Option<Ref<Folder>>,
}

/// Add text to a note, after what is there unless it says start, which is below the title.
#[derive(Intent)]
#[intent(id = "notes.append", title = text!("Add to Note"), effects = [Change, Send], undo)]
pub struct Append {
    pub note: Ref<Note>,
    pub body: RichText,
    pub at: Option<At>,
}

/// Change the title of a note, or all the text below it.
#[derive(Intent)]
#[intent(id = "notes.update", title = text!("Change Note"), effects = [Change, Send], undo)]
pub struct Update {
    pub note: Ref<Note>,
    pub title: Option<Text<255>>,
    pub body: Option<RichText>,
}

/// Move notes to another folder.
#[derive(Intent)]
#[intent(id = "notes.move", title = text!("Move Notes"), effects = [Change, Send], undo)]
pub struct Move {
    pub notes: Refs<Note>,
    pub folder: Ref<Folder>,
}

/// Move notes to the trash.
#[derive(Intent)]
#[intent(id = "notes.trash", title = text!("Delete Notes"), effects = [Change, Send], undo)]
pub struct Trash {
    pub notes: Refs<Note>,
}

/// Bring notes back from the trash.
#[derive(Intent)]
#[intent(id = "notes.restore", title = text!("Restore Notes"), effects = [Change, Send], undo)]
pub struct Restore {
    pub notes: Refs<Note>,
}

/// Show a note to the person.
#[derive(Intent)]
#[intent(
    id = "notes.open",
    title = text!("Open Note"),
    effects = [Show],
    phrases = [phrase(text!("open note {note}"))]
)]
pub struct Open {
    pub note: Ref<Note>,
}

#[derive(Intent)]
#[intent(id = "notes.put_back", title = text!("Change Note"), effects = [Change, Send])]
pub struct PutBack {
    pub note: Ref<Note>,
    pub html: Text<MAX_NOTE_BYTES>,
    pub by_agent: bool,
    pub written: Text<MAX_NOTE_BYTES>,
}

#[derive(Intent)]
#[intent(id = "notes.move_back", title = text!("Move Notes"), effects = [Change, Send])]
pub struct MoveBack {
    pub notes: Refs<Note>,
    pub folders: Refs<Folder>,
}
