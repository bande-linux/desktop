use bande_intents::{
    Between, IN_SET, Intent, List, Name, Record, Ref, Referent, Refs, Text, Thing, Url, Words,
};
use bande_l10n::text;
use jiff::{Span, Zoned};

/// A file or folder.
#[derive(Thing)]
#[thing(id = "files.file", title = text!("File"))]
pub struct File {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<1024>,
    #[thing(find, foreign)]
    pub name: Option<Text<1024>>,
    #[thing(find)]
    pub size: Option<i64>,
    #[thing(find)]
    pub kind: Option<Kind>,
    #[thing(find)]
    pub modified: Option<Zoned>,
    pub created: Option<Zoned>,
    pub used: Option<Zoned>,
    pub access: Option<Access>,
    #[thing(foreign)]
    pub origin: Option<Url>,
    #[thing(content)]
    pub digest: Option<Text<64>>,
    pub trashed: Option<bool>,
}

/// A server, a volume or a standard folder.
#[derive(Thing)]
#[thing(id = "files.location", title = text!("Location"))]
pub struct Location {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub kind: Option<LocationKind>,
    #[thing(find)]
    pub connected: Option<bool>,
    #[thing(find)]
    pub free: Option<i64>,
    #[thing(find)]
    pub folder: Option<Ref<File>>,
}

/// An application.
pub struct App;

impl Referent for App {
    const TYPES: &'static [&'static str] = &["apps.app"];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Kind {
    Folder,
    Picture,
    Sound,
    Video,
    Document,
    Spreadsheet,
    Presentation,
    Archive,
    Other,
}

/// Who else on this computer can read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Access {
    Private,
    Group,
    Others,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum LocationKind {
    Server,
    Volume,
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Order {
    Name,
    Modified,
    Used,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum IfExists {
    KeepBoth,
    Skip,
}

/// Find files and folders that are not hidden.
#[derive(Intent)]
#[intent(id = "files.find", title = text!("Find Files"), effects = [Read, ReadForeign])]
pub struct Find {
    /// Words of the name.
    pub name: Option<Text<255>>,
    /// Words of the name or of what is in it, as Search finds them.
    pub text: Option<Text<256>>,
    pub kind: Option<Kind>,
    /// The folder to look in; the home folder when absent.
    pub within: Option<Ref<File>>,
    /// Whether to look in the folders within it too; they are when there are words or duplicates
    /// to find and it is absent.
    pub recursive: Option<bool>,
    pub modified_after: Option<Zoned>,
    pub modified_before: Option<Zoned>,
    pub used_after: Option<Zoned>,
    /// Bytes.
    pub larger_than: Option<i64>,
    /// Only files with the same content as another one that is found.
    pub duplicates: Option<bool>,
    /// What is in the Trash instead.
    pub trash: Option<bool>,
    pub order: Option<Order>,
}

/// Get what is known of files.
#[derive(Intent)]
#[intent(id = "files.get", title = text!("Get Files"), effects = [Read, ReadForeign])]
pub struct Get {
    pub files: Refs<File>,
    pub properties: List<Text<64>, 32>,
}

/// Find saved servers, mounted volumes and standard folders.
#[derive(Intent)]
#[intent(id = "files.find_location", title = text!("Find Locations"), effects = [Read])]
pub struct FindLocation {
    pub text: Option<Text<256>>,
}

/// Make a new folder.
#[derive(Intent)]
#[intent(id = "files.create_folder", title = text!("New Folder"), effects = [Change, Send], undo)]
pub struct CreateFolder {
    pub name: Text<255>,
    /// The folder to make it in; the home folder when absent.
    pub within: Option<Ref<File>>,
}

/// Move files and folders to another folder.
#[derive(Intent)]
#[intent(id = "files.move", title = text!("Move Files"), effects = [Change, Send], undo)]
pub struct Move {
    pub files: Refs<File>,
    pub to: Ref<File>,
    /// The name of a folder to make there, to move them to.
    pub new_folder: Option<Text<255>>,
    pub if_exists: Option<IfExists>,
}

/// Copy files and folders to another folder.
#[derive(Intent)]
#[intent(id = "files.copy", title = text!("Copy Files"), effects = [Change, Send], undo)]
pub struct Copy {
    pub files: Refs<File>,
    pub to: Ref<File>,
    /// The name of a folder to make there, to copy them to.
    pub new_folder: Option<Text<255>>,
    pub if_exists: Option<IfExists>,
}

/// Give files and folders other names.
#[derive(Intent)]
#[intent(id = "files.update", title = text!("Rename Files"), effects = [Change, Send], undo)]
pub struct Update {
    pub files: Refs<File>,
    /// Their new names, in the same order.
    pub names: List<Text<255>, 1000>,
}

/// Move files and folders to the Trash.
#[derive(Intent)]
#[intent(id = "files.trash", title = text!("Move to Trash"), effects = [Change, Send], undo)]
pub struct Trash {
    pub files: Refs<File>,
}

/// Put what is in the Trash back where it was.
#[derive(Intent)]
#[intent(id = "files.restore", title = text!("Put Back"), effects = [Change, Send], undo)]
pub struct Restore {
    pub files: Refs<File>,
}

/// Show where a file is, in Files.
#[derive(Intent)]
#[intent(id = "files.reveal", title = text!("Show in Files"), effects = [Show])]
pub struct Reveal {
    pub file: Ref<File>,
}

/// Open files for the person.
#[derive(Intent)]
#[intent(id = "files.open", title = text!("Open Files"), effects = [Show])]
pub struct Open {
    pub files: Refs<File>,
    /// The application to open them in; the one the person chose for their kind when absent.
    pub app: Option<Ref<App>>,
}

/// Compute what takes the most space in a folder.
#[derive(Intent)]
#[intent(id = "files.compute_usage", title = text!("Compute Space Used"), effects = [Read])]
pub struct ComputeUsage {
    /// The home folder when absent.
    pub within: Option<Ref<File>>,
    /// How many folders deep to tell items of their own; 1 is what is in the folder itself.
    pub depth: Option<Between<1, 8>>,
}

#[derive(Record)]
pub struct Usage {
    pub file: Ref<File>,
    pub size: i64,
}

/// Delete what is in the Trash for good.
#[derive(Intent)]
#[intent(id = "files.delete_trash", title = text!("Empty Trash"), effects = [Critical])]
pub struct DeleteTrash {
    /// Only what was put there longer ago than this.
    pub older_than: Option<Span>,
}

#[derive(Intent)]
#[intent(id = "files.put_back", title = text!("Put Back"), effects = [Change, Send])]
pub struct PutBack {
    pub files: List<Ref<File>, IN_SET>,
    pub places: List<Text<16384>, IN_SET>,
    pub made: Option<Ref<File>>,
}
