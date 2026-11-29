use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bande_fs::natural_order;
use bande_intents::{
    Describe, Domain, Done, Effect, Find, Found, Job, Limits, Name, Perform, Plan, Reason, Ref,
    Refs, Refusal, RichText, Row, RowKind, Text, Undo, Unit, Wanted,
};
use bande_l10n::{tr, trn};
use bande_mail_core::error::{Error, Result as StoreResult};
use bande_rich_text::markdown;
use bande_toolkit::ui::RichText as Rich;
use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::intents::{
    self, Append, At, Create, FindFolder, Folder, Get, Move, MoveBack, Note, Open, Order, PutBack,
    Restore, Trash, Update,
};
use crate::note;
use crate::store::{self, FolderId, LOCAL, NoteId, Store, Stored, store_path};
use crate::view::{NotesView, now};
use crate::worker::WORKERS;

/// The argument that shows the note whose token follows it.
pub const SHOW_NOTE: &str = "--note=";
const DOMAIN: &str = "notes";
const WORDS: [&str; 2] = ["title", "body"];
const FOLDER: &str = "folder";
const TRASHED: &str = "trashed";
const AT_ONCE: usize = 100;
const TRIES: usize = 3;

pub type Errand = Box<dyn FnOnce(Option<&mut NotesView>) + Send>;

/// The program's window, reached from the threads intents are performed on.
pub trait Desk: Send + Sync + 'static {
    /// Runs `errand` where the window is used; `false`, and not run, when the program only serves.
    fn with_window(&self, errand: Errand) -> Result<bool, Refusal>;

    fn show(&self, token: &str) -> Result<(), Refusal>;
}

/// The notes domain, over the program's own store.
pub fn domain(desk: Arc<dyn Desk>) -> Domain<Notes> {
    Domain::new(move |_| Notes::open(Arc::clone(&desk)))
        .find::<intents::Find>()
        .get::<Get, Note>()
        .find::<FindFolder>()
        .perform::<Create>()
        .perform::<Append>()
        .perform::<Update>()
        .perform::<Move>()
        .perform::<Trash>()
        .perform::<Restore>()
        .perform::<Open>()
        .private::<PutBack>()
        .private::<MoveBack>()
}

/// The notes and the window that may show them. With a window they are changed where it is used,
/// so that what is typed is kept first and shown with the change.
pub struct Notes {
    store: Arc<Mutex<Store>>,
    path: PathBuf,
    desk: Arc<dyn Desk>,
    _lock: File,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failed(error: Error) -> Refusal {
    Refusal::failed(error.to_string())
}

fn unreachable_store(error: &std::io::Error) -> Refusal {
    Refusal::unavailable(error.to_string())
}

fn no_note() -> Refusal {
    Refusal::not_found(tr!("There is no such note"))
}

fn no_folder() -> Refusal {
    Refusal::not_found(tr!("There is no such folder"))
}

fn changed_since() -> Refusal {
    Refusal::conflict(tr!("The note was changed by something else"))
}

fn in_trash() -> Refusal {
    Refusal::conflict(tr!("The note is in the trash"))
}

fn has_pictures() -> Refusal {
    Refusal::conflict(tr!(
        "The note has pictures or attachments that would be lost"
    ))
}

fn at(seconds: i64) -> jiff::Zoned {
    Timestamp::from_second(seconds)
        .unwrap_or(Timestamp::UNIX_EPOCH)
        .to_zoned(TimeZone::system())
}

fn reference(token: &str) -> Ref<Note> {
    Ref::new(token)
}

fn words(text: Option<Text<256>>) -> Vec<String> {
    text.map(|text| {
        text.0
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    })
    .unwrap_or_default()
}

fn has_words(text: &str, words: &[String]) -> bool {
    if words.is_empty() {
        return true;
    }
    let text = text.to_lowercase();
    words.iter().all(|word| text.contains(word.as_str()))
}

fn checked_title(title: Option<Text<255>>) -> Result<Option<String>, Refusal> {
    match title.map(|title| title.0.trim().to_owned()) {
        Some(title) if title.is_empty() || title.contains(char::is_control) => Err(
            Refusal::invalid("title", vec![tr!("one line that is not empty")]),
        ),
        title => Ok(title),
    }
}

fn checked_length(rich: &Rich) -> Result<(), Refusal> {
    match note::is_too_long(rich) {
        true => Err(Refusal::invalid(
            "body",
            vec![tr!("less text, since the note would be too long")],
        )),
        false => Ok(()),
    }
}

struct Folders(BTreeMap<FolderId, (String, store::Folder)>);

impl Folders {
    fn get(&self, id: FolderId) -> Option<&store::Folder> {
        self.0.get(&id).map(|(_, folder)| folder)
    }

    fn reference(&self, id: FolderId) -> Option<Ref<Folder>> {
        self.0.get(&id).map(|(token, _)| Ref::new(token))
    }

    fn named(&self, reference: &Ref<Folder>, limits: &Limits) -> Result<&store::Folder, Refusal> {
        self.0
            .values()
            .find(|(token, _)| token == reference.token())
            .map(|(_, folder)| folder)
            .filter(|folder| self.covers(folder.id, limits))
            .ok_or_else(no_folder)
    }

    fn parent(&self, folder: &store::Folder) -> Option<&store::Folder> {
        let mut path = folder.path.strip_suffix(&folder.name)?.chars();
        path.next_back()?;
        self.0
            .values()
            .map(|(_, parent)| parent)
            .find(|parent| parent.account == folder.account && parent.path == path.as_str())
            .filter(|_| folder.depth > 0)
    }

    fn covers(&self, id: FolderId, limits: &Limits) -> bool {
        let within = |folder: &store::Folder| {
            self.reference(folder.id)
                .is_some_and(|reference| limits.covers(DOMAIN, reference.as_str()))
        };
        let mut next = self.get(id);
        while let Some(folder) = next {
            if within(folder) {
                return true;
            }
            next = self.parent(folder);
        }
        false
    }

    fn is_shared(&self, id: FolderId) -> bool {
        self.get(id).is_some_and(|folder| folder.shared)
    }

    fn effects(&self, ids: impl IntoIterator<Item = FolderId>) -> Vec<Effect> {
        let mut effects: Vec<Effect> = ids
            .into_iter()
            .map(|id| match self.is_shared(id) {
                true => Effect::Send,
                false => Effect::Change,
            })
            .collect();
        effects.sort();
        effects.dedup();
        effects
    }

    fn title(&self, id: FolderId) -> String {
        self.get(id)
            .map(|folder| folder.title(&WORKERS.accounts()))
            .unwrap_or_default()
    }

    fn is_foreign(&self, by_agent: bool, folder: FolderId) -> bool {
        by_agent || self.is_shared(folder)
    }

    fn thing(&self, folder: &store::Folder) -> Option<Folder> {
        Some(Folder {
            reference: self.reference(folder.id)?,
            title: Name::new(&self.title(folder.id)),
            name: Some(Name::new(&folder.shown_name())),
            parent: self
                .parent(folder)
                .and_then(|parent| self.reference(parent.id)),
        })
    }
}

impl Notes {
    fn open(desk: Arc<dyn Desk>) -> Result<Self, Refusal> {
        let path = store_path().map_err(|error| unreachable_store(&error))?;
        let store = Store::open(&path).map_err(|error| Refusal::unavailable(error.to_string()))?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(path.with_extension("lock"))
            .map_err(|error| unreachable_store(&error))?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::WouldBlock => {
                Refusal::unavailable(tr!("Another program is using the notes. Try again."))
            }
            TryLockError::Error(error) => unreachable_store(&error),
        })?;
        if let Err(error) = WORKERS.read_accounts(&path) {
            tracing::warn!("cannot read the accounts: {error}");
        }
        Ok(Self {
            store: Arc::new(Mutex::new(store)),
            path,
            desk,
            _lock: lock,
        })
    }

    fn read<T>(&self, act: impl FnOnce(&Store) -> StoreResult<T>) -> Result<T, Refusal> {
        act(&locked(&self.store)).map_err(failed)
    }

    fn folders(&self) -> Result<Folders, Refusal> {
        let named = self.read(Store::named_folders)?;
        Ok(Folders(
            named
                .into_iter()
                .map(|(token, folder)| (folder.id, (token, folder)))
                .collect(),
        ))
    }

    fn settled<T: Send + 'static>(
        &self,
        notes: &[NoteId],
        act: impl FnOnce(&Store) -> StoreResult<T> + Send + 'static,
    ) -> Result<T, Refusal> {
        let store = Arc::clone(&self.store);
        let notes = notes.to_vec();
        let waiting = Arc::new(Mutex::new(Some(act)));
        let taken = Arc::clone(&waiting);
        let (answer, answered) = mpsc::channel();
        let errand: Errand = Box::new(move |view| {
            let Some(act) = locked(&taken).take() else {
                return;
            };
            let act = || act(&locked(&store)).map_err(failed);
            let _ = answer.send(match view {
                Some(view) => beside_window(view, &notes, act),
                None => act(),
            });
        });
        let done = match self.desk.with_window(errand)? {
            true => answered.recv().ok(),
            false => {
                let act = locked(&waiting).take();
                act.map(|act| act(&locked(&self.store)).map_err(failed))
            }
        };
        done.unwrap_or_else(|| Err(Refusal::unavailable(tr!("Notes is closing. Try again."))))
    }

    fn sync(&self, folders: &Folders, ids: impl IntoIterator<Item = FolderId>) {
        let mut accounts: Vec<_> = ids
            .into_iter()
            .filter_map(|id| folders.get(id))
            .map(|folder| folder.account)
            .filter(|account| *account != LOCAL)
            .collect();
        accounts.sort_unstable();
        accounts.dedup();
        for account in accounts {
            if let Err(error) = WORKERS.sync(&self.path, account) {
                tracing::warn!("cannot sync the notes: {error}");
            }
        }
    }

    fn reach(
        &self,
        note: &Ref<Note>,
        folders: &Folders,
        limits: &Limits,
    ) -> Result<Stored, Refusal> {
        let token = note.token().to_owned();
        self.read(move |store| store.note_named(&token))?
            .filter(|stored| folders.covers(stored.folder, limits))
            .ok_or_else(no_note)
    }

    fn thing(&self, note: &Ref<Note>, stored: &Stored, folders: &Folders, wanted: &Wanted) -> Note {
        let rich = &stored.note.rich;
        let mut title = match note::title(rich) {
            title if title.is_empty() => tr!("New Note"),
            title => title,
        };
        title.truncate(title.floor_char_boundary(intents::TITLE_BYTES));
        Note {
            reference: note.clone(),
            title: title.into(),
            body: wanted
                .has("body")
                .then(|| RichText(markdown::write_sanitised(&note::body(rich)))),
            folder: folders.reference(stored.folder),
            created: Some(at(stored.note.created)),
            modified: Some(at(stored.note.modified)),
            by_agent: Some(stored.note.by_agent),
            foreign: match folders.is_foreign(stored.note.by_agent, stored.folder) {
                true => WORDS.to_vec(),
                false => Vec::new(),
            },
        }
    }

    fn shown(&self, stored: &Stored, folders: &Folders, limits: &Limits) -> String {
        let readable = limits.allows(DOMAIN, Effect::Read)
            && (limits.allows(DOMAIN, Effect::ReadForeign)
                || !folders.is_foreign(stored.note.by_agent, stored.folder));
        match note::title(&stored.note.rich) {
            title if readable && !title.is_empty() => tr!("“{title}”", title = title),
            _ => tr!("a note"),
        }
    }

    fn made(&self, note: &Ref<Note>, limits: &Limits) -> Result<Note, Refusal> {
        self.describe(note, &Wanted::default(), limits)
    }
}

fn beside_window<T>(
    view: &mut NotesView,
    notes: &[NoteId],
    act: impl FnOnce() -> Result<T, Refusal>,
) -> Result<T, Refusal> {
    if notes.iter().any(|note| view.is_composing(*note)) {
        return Err(Refusal::conflict(tr!("The note is being written in now")));
    }
    view.flush().map_err(|error| {
        Refusal::unavailable(tr!(
            "What is typed in Notes cannot be kept: {error}",
            error = error.to_string()
        ))
    })?;
    let done = act();
    view.reload();
    done
}

impl bande_intents::Store for Notes {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let token = Ref::<Note>::parse(reference)
            .ok_or_else(no_note)?
            .token()
            .to_owned();
        let saved = token.clone();
        let stored = match self.settled(&[], move |store| store.note_named(&saved)) {
            Err(refusal) if refusal.reason == Reason::Unavailable => {
                self.read(|store| store.note_named(&token))
            }
            stored => stored,
        }?
        .ok_or_else(no_note)?;
        let parts: Vec<String> = properties
            .iter()
            .map(|property| match property.as_str() {
                FOLDER => stored.folder.to_string(),
                TRASHED => stored.trashed.to_string(),
                _ => note::to_html(&stored.note.rich),
            })
            .collect();
        Ok(parts.join("\n"))
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let stored = |note: &Ref<Note>| self.read(|store| store.note_named(note.token()));
        if let Some(put_back) = undo.arguments::<PutBack>() {
            let unchanged = stored(&put_back.note)?.is_none_or(|stored| {
                note::to_html(&stored.note.rich) == put_back.html.0
                    && stored.note.by_agent == put_back.by_agent
            });
            return Ok((!unchanged).then_some(undo));
        }
        let trashes = undo.arguments::<Trash>().map(|trash| (trash.notes, false));
        let restores = || undo.arguments::<Restore>().map(|back| (back.notes, true));
        if let Some((all, trashed)) = trashes.or_else(restores) {
            let count = all.0.len();
            let mut left = Vec::new();
            for note in all.0 {
                if stored(&note)?.is_some_and(|stored| stored.trashed == trashed) {
                    left.push(note);
                }
            }
            return match left.len() {
                0 => Ok(None),
                some if some == count => Ok(Some(undo)),
                _ if trashed => undo_trash(&left).map(Some),
                _ => undo_restore(&left).map(Some),
            };
        }
        let Some(back) = undo.arguments::<MoveBack>() else {
            return Ok(Some(undo));
        };
        let folders = self.folders()?;
        let mut left = Vec::new();
        for (note, folder) in back.notes.0.into_iter().zip(back.folders.0) {
            if let Some(stored) = stored(&note)?
                && folders.reference(stored.folder).as_ref() != Some(&folder)
            {
                left.push((note, folder));
            }
        }
        match left.is_empty() {
            true => Ok(None),
            false => undo_move(left).map(Some),
        }
    }
}

fn undo_trash(notes: &[Ref<Note>]) -> Result<Undo, Refusal> {
    let undo = Undo::by(Restore {
        notes: Refs(notes.to_vec()),
    })?;
    Ok(notes
        .iter()
        .fold(undo, |undo, note| undo.touching(note, &[TRASHED])))
}

fn undo_restore(notes: &[Ref<Note>]) -> Result<Undo, Refusal> {
    let undo = Undo::by(Trash {
        notes: Refs(notes.to_vec()),
    })?;
    Ok(notes
        .iter()
        .fold(undo, |undo, note| undo.touching(note, &[TRASHED])))
}

fn undo_move(from: Vec<(Ref<Note>, Ref<Folder>)>) -> Result<Undo, Refusal> {
    let (notes, folders): (Vec<_>, Vec<_>) = from.into_iter().unzip();
    let undo = Undo::by(MoveBack {
        notes: Refs(notes.clone()),
        folders: Refs(folders),
    })?;
    Ok(notes
        .iter()
        .fold(undo, |undo, note| undo.touching(note, &[FOLDER])))
}

impl Describe<Note> for Notes {
    fn describe(
        &self,
        note: &Ref<Note>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Note, Refusal> {
        let folders = self.folders()?;
        let stored = self.reach(note, &folders, limits)?;
        Ok(self.thing(note, &stored, &folders, wanted))
    }
}

impl Describe<Folder> for Notes {
    fn describe(
        &self,
        folder: &Ref<Folder>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Folder, Refusal> {
        let folders = self.folders()?;
        folders
            .thing(folders.named(folder, limits)?)
            .ok_or_else(no_folder)
    }
}

impl Find<Notes> for intents::Find {
    type Thing = Note;

    fn find(self, owner: &Notes, limits: &Limits) -> Result<Found<Note>, Refusal> {
        let folders = owner.folders()?;
        let within = self
            .folder
            .as_ref()
            .map(|folder| folders.named(folder, limits).map(|folder| folder.id))
            .transpose()?;
        let words = words(self.text);
        let seconds = |time: &jiff::Zoned| time.timestamp().as_second();
        let after = self.modified_after.as_ref().map(seconds);
        let before = self.modified_before.as_ref().map(seconds);
        let foreign_allowed = limits.allows(DOMAIN, Effect::ReadForeign);
        let readable = |note: &store::Listed| {
            foreign_allowed || !folders.is_foreign(note.by_agent, note.folder)
        };
        let reachable: Vec<FolderId> = folders
            .0
            .keys()
            .copied()
            .filter(|id| within.is_none_or(|within| within == *id) && folders.covers(*id, limits))
            .collect();
        let mut listed = owner.read(|store| {
            store.list(self.trash, |note, text| {
                reachable.contains(&note.folder)
                    && after.is_none_or(|after| note.modified >= after)
                    && before.is_none_or(|before| note.modified <= before)
                    && (words.is_empty() || (readable(note) && has_words(text, &words)))
            })
        })?;
        if self.order == Some(Order::Title) {
            let title = |note: &store::Listed| match readable(note) {
                true => note.title.clone(),
                false => String::new(),
            };
            listed.sort_by(|one, other| natural_order(&title(one), &title(other)));
        }
        let matched_foreign = (!words.is_empty() || self.order == Some(Order::Title))
            && listed
                .iter()
                .any(|note| readable(note) && folders.is_foreign(note.by_agent, note.folder));
        Ok(Found {
            references: listed.iter().map(|note| reference(&note.token)).collect(),
            matched_foreign,
        })
    }
}

impl Find<Notes> for FindFolder {
    type Thing = Folder;

    fn find(self, owner: &Notes, limits: &Limits) -> Result<Found<Folder>, Refusal> {
        let folders = owner.folders()?;
        let words = words(self.text);
        Ok(Found::new(
            folders
                .0
                .values()
                .filter(|(_, folder)| {
                    folders.covers(folder.id, limits)
                        && has_words(&folders.title(folder.id), &words)
                })
                .map(|(token, _)| Ref::new(token))
                .collect(),
        ))
    }
}

pub struct NewNote {
    folder: FolderId,
    token: String,
    rich: Rich,
    limits: Limits,
}

impl Perform<Notes> for Create {
    type Prepared = NewNote;
    type Output = Note;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<NewNote>, Refusal> {
        let folders = owner.folders()?;
        let folder = match &self.folder {
            Some(folder) => folders.named(folder, limits)?,
            None => folders
                .0
                .values()
                .map(|(_, folder)| folder)
                .find(|folder| folder.account == LOCAL && folders.covers(folder.id, limits))
                .ok_or_else(no_folder)?,
        };
        let title = checked_title(self.title)?;
        let body = self
            .body
            .map(|body| note::from_markdown(&body.0))
            .filter(|body| !body.text.trim().is_empty());
        let rich = match (&title, body) {
            (None, None) => {
                return Err(Refusal::invalid(
                    "title",
                    vec![tr!("one line that is not empty")],
                ));
            }
            (None, Some(body)) => body,
            (Some(title), body) => {
                let titled = note::with_title(&Rich::default(), title);
                match body {
                    Some(body) => note::with_body(&titled, &body),
                    None => titled,
                }
            }
        };
        checked_length(&rich)?;
        Ok(Plan {
            effects: folders.effects([folder.id]),
            summary: tr!("New note: {title}", title = note::title(&rich)),
            rows: vec![
                Row::new(RowKind::Text, tr!("Folder"), folders.title(folder.id)),
                Row::new(RowKind::Text, tr!("Title"), note::title(&rich)),
                Row::new(
                    RowKind::RichText,
                    tr!("Text"),
                    markdown::write_sanitised(&note::body(&rich)),
                ),
            ],
            references: Vec::new(),
            prepared: NewNote {
                folder: folder.id,
                token: owner.read(Store::new_token)?,
                rich,
                limits: limits.clone(),
            },
        })
    }

    fn perform(new: NewNote, owner: &Notes, job: &Job) -> Result<Done<Note>, Refusal> {
        let folders = owner.folders()?;
        folders.get(new.folder).ok_or_else(no_folder)?;
        job.still(&folders.effects([new.folder]))?;
        let note = reference(&new.token);
        let undo = Undo::by(Trash {
            notes: Refs(vec![note.clone()]),
        })?
        .touching(&note, &[WORDS[0], FOLDER, TRASHED]);
        job.keep(undo.clone())?;
        let written = note::Note {
            by_agent: job.agent().is_some(),
            ..note::Note::new(new.rich, now())
        };
        owner.settled(&[], move |store| {
            store.create_named(new.folder, &new.token, &written)
        })?;
        owner.sync(&folders, [new.folder]);
        Ok(Done::undone_by(owner.made(&note, &new.limits)?, undo))
    }
}

enum Edit {
    First(Rich),
    Last(Rich),
    Parts(Option<String>, Option<Rich>),
    Whole(Rich, bool, String),
}

impl Edit {
    fn of(&self, rich: &Rich) -> Rich {
        match self {
            Self::First(body) => note::added_first(rich, body),
            Self::Last(body) => note::added_last(rich, body),
            Self::Parts(title, body) => {
                let titled = title
                    .as_ref()
                    .map_or_else(|| rich.clone(), |title| note::with_title(rich, title));
                match body {
                    Some(body) => note::with_body(&titled, body),
                    None => titled,
                }
            }
            Self::Whole(rich, ..) => rich.clone(),
        }
    }

    fn adds(&self) -> bool {
        matches!(self, Self::First(_) | Self::Last(_))
    }

    fn finds(&self, stored: &Stored) -> Result<(), Refusal> {
        match self {
            Self::Whole(_, _, written) if stored.note.rich != note::from_html(written) => {
                Err(changed_since())
            }
            _ => Ok(()),
        }
    }

    fn checked(&self, rich: &Rich) -> Result<(), Refusal> {
        match self {
            Self::Whole(..) => Ok(()),
            _ => checked_length(rich),
        }
    }
}

/// A note, what to do to its text, and what it was then.
pub struct Edits {
    note: Ref<Note>,
    edit: Edit,
    before: Stored,
    limits: Limits,
}

impl Notes {
    fn current(&self, note: &Ref<Note>, id: NoteId) -> Result<Stored, Refusal> {
        let token = note.token().to_owned();
        let stored = self
            .settled(&[id], move |store| store.note_named(&token))?
            .ok_or_else(no_note)?;
        match stored {
            stored if stored.trashed => Err(in_trash()),
            stored if stored.note.extras => Err(has_pictures()),
            stored => Ok(stored),
        }
    }

    fn prepare_edit(
        &self,
        note: Ref<Note>,
        edit: Edit,
        limits: &Limits,
        summary: impl FnOnce(String) -> String,
    ) -> Result<Plan<Edits>, Refusal> {
        let folders = self.folders()?;
        let id = self.reach(&note, &folders, limits)?.id;
        let before = self.current(&note, id)?;
        edit.finds(&before)?;
        edit.checked(&edit.of(&before.note.rich))?;
        let shown = self.shown(&before, &folders, limits);
        let mut rows = vec![Row::new(RowKind::Thing, tr!("Note"), shown.clone())];
        let (title, body) = match &edit {
            Edit::First(body) | Edit::Last(body) => (None, Some(body.clone())),
            Edit::Parts(title, body) => (title.clone(), body.clone()),
            Edit::Whole(..) => (None, None),
        };
        rows.extend(title.map(|title| Row::new(RowKind::Text, tr!("Title"), title)));
        rows.extend(body.map(|body| {
            Row::new(
                RowKind::RichText,
                tr!("Text"),
                markdown::write_sanitised(&body),
            )
        }));
        Ok(Plan {
            effects: folders.effects([before.folder]),
            summary: summary(shown),
            rows,
            references: vec![note.to_string()],
            prepared: Edits {
                note,
                edit,
                before,
                limits: limits.clone(),
            },
        })
    }

    fn perform_edit(&self, edits: Edits, job: &Job) -> Result<Done<Note>, Refusal> {
        let Edits {
            note,
            edit,
            before,
            limits,
        } = edits;
        for _ in 0..TRIES {
            let stored = self.current(&note, before.id)?;
            let folders = self.folders()?;
            if !folders.covers(stored.folder, &limits) {
                return Err(no_note());
            }
            if !edit.adds() && stored.note != before.note {
                return Err(changed_since());
            }
            edit.finds(&stored)?;
            job.still(&folders.effects([stored.folder]))?;
            let rich = edit.of(&stored.note.rich);
            let (by_agent, keeps) = match edit {
                Edit::Whole(_, by_agent, _) => (by_agent, false),
                _ => (stored.note.by_agent || job.agent().is_some(), true),
            };
            if rich == stored.note.rich && by_agent == stored.note.by_agent {
                return Ok(Done::new(self.made(&note, &limits)?));
            }
            edit.checked(&rich)?;
            let undo = Undo::by(PutBack {
                note: note.clone(),
                html: note::to_html(&stored.note.rich).into(),
                by_agent: stored.note.by_agent,
                written: note::to_html(&rich).into(),
            })?
            .touching(&note, &WORDS[..1]);
            if keeps {
                job.keep(undo.clone())?;
            }
            let folder = stored.folder;
            let done = self.settled(&[stored.id], move |store| {
                store.rewrite(&stored, &rich, by_agent, now())
            })?;
            if done {
                self.sync(&folders, [folder]);
                let thing = self.made(&note, &limits)?;
                return Ok(match keeps {
                    true => Done::undone_by(thing, undo),
                    false => Done::new(thing),
                });
            }
            if keeps {
                job.not_done()?;
            }
        }
        Err(changed_since())
    }
}

impl Perform<Notes> for Append {
    type Prepared = Edits;
    type Output = Note;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Edits>, Refusal> {
        let body = note::from_markdown(&self.body.0);
        if body.text.trim().is_empty() {
            return Err(Refusal::invalid("body", vec![tr!("text")]));
        }
        let edit = match self.at {
            Some(At::Start) => Edit::First(body),
            Some(At::End) | None => Edit::Last(body),
        };
        owner.prepare_edit(self.note, edit, limits, |note| {
            tr!("Add to {note}", note = note)
        })
    }

    fn perform(edits: Edits, owner: &Notes, job: &Job) -> Result<Done<Note>, Refusal> {
        owner.perform_edit(edits, job)
    }
}

impl Perform<Notes> for Update {
    type Prepared = Edits;
    type Output = Note;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Edits>, Refusal> {
        let title = checked_title(self.title)?;
        let body = self.body.map(|body| note::from_markdown(&body.0));
        if title.is_none() && body.is_none() {
            return Err(Refusal::invalid(
                "title",
                vec![tr!("one line that is not empty")],
            ));
        }
        let edit = Edit::Parts(title, body);
        owner.prepare_edit(self.note, edit, limits, |note| {
            tr!("Change {note}", note = note)
        })
    }

    fn perform(edits: Edits, owner: &Notes, job: &Job) -> Result<Done<Note>, Refusal> {
        owner.perform_edit(edits, job)
    }
}

impl Perform<Notes> for PutBack {
    type Prepared = Edits;
    type Output = Note;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Edits>, Refusal> {
        let edit = Edit::Whole(note::from_html(&self.html.0), self.by_agent, self.written.0);
        owner.prepare_edit(self.note, edit, limits, |note| {
            tr!("Put back the earlier text of {note}", note = note)
        })
    }

    fn perform(edits: Edits, owner: &Notes, job: &Job) -> Result<Done<Note>, Refusal> {
        owner.perform_edit(edits, job)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deed {
    Move,
    Trash,
    Restore,
}

#[derive(Debug, Clone)]
struct Item {
    note: Ref<Note>,
    id: NoteId,
    target: FolderId,
}

impl Deed {
    fn target(self, item: &Item, stored: &Stored) -> FolderId {
        match self {
            Self::Move => item.target,
            Self::Trash | Self::Restore => stored.folder,
        }
    }

    fn is_needed(self, stored: &Stored, in_place: bool, target: FolderId) -> Result<bool, Refusal> {
        match self {
            Self::Move if stored.trashed => Err(in_trash()),
            Self::Move if stored.folder == target => Ok(false),
            Self::Move if stored.note.extras => Err(has_pictures()),
            Self::Restore if stored.trashed && stored.note.extras && !in_place => {
                Err(has_pictures())
            }
            Self::Move => Ok(true),
            Self::Trash => Ok(!stored.trashed),
            Self::Restore => Ok(stored.trashed),
        }
    }

    fn is_still_needed(self, store: &Store, item: &Item, looked: &Stored) -> StoreResult<bool> {
        let Some(stored) = store.note_named(item.note.token())? else {
            return Ok(false);
        };
        Ok(stored.folder == looked.folder
            && matches!(
                self.is_needed(&stored, store.is_in_place(item.id)?, item.target),
                Ok(true)
            ))
    }

    fn does(self, store: &Store, item: &Item) -> StoreResult<bool> {
        match self {
            Self::Move => store.move_note(item.id, item.target),
            Self::Trash => store.trash(item.id, now()),
            Self::Restore => store.restore(item.id),
        }
    }

    fn undo(self, step: &[(Item, Stored)], folders: &Folders) -> Result<Undo, Refusal> {
        let notes: Vec<Ref<Note>> = step.iter().map(|(item, _)| item.note.clone()).collect();
        match self {
            Self::Trash => undo_trash(&notes),
            Self::Restore => undo_restore(&notes),
            Self::Move => undo_move(
                notes
                    .into_iter()
                    .zip(step)
                    .filter_map(|(note, (_, stored))| {
                        Some((note, folders.reference(stored.folder)?))
                    })
                    .collect(),
            ),
        }
    }
}

/// The notes to move, trash or restore.
pub struct Deeds {
    deed: Deed,
    items: Vec<Item>,
    keeps: bool,
    limits: Limits,
}

impl Notes {
    fn prepare_deeds(
        &self,
        deed: Deed,
        notes: Vec<Ref<Note>>,
        targets: &[FolderId],
        keeps: bool,
        limits: &Limits,
    ) -> Result<Plan<Deeds>, Refusal> {
        let folders = self.folders()?;
        let mut items = Vec::with_capacity(notes.len());
        let mut touched = targets.to_vec();
        let mut first = None;
        for (index, note) in notes.into_iter().enumerate() {
            let stored = self.reach(&note, &folders, limits)?;
            touched.push(stored.folder);
            let target = targets.get(index).or(targets.last()).copied();
            items.push(Item {
                note,
                id: stored.id,
                target: target.unwrap_or(stored.folder),
            });
            first.get_or_insert(stored);
        }
        let what = match (&first, items.len()) {
            (Some(stored), 1) => self.shown(stored, &folders, limits),
            (_, count) => trn!("{count} note", "{count} notes", count = count),
        };
        let summary = match deed {
            Deed::Move => match targets {
                [target] => tr!(
                    "Move {notes} to {folder}",
                    notes = what.clone(),
                    folder = folders.title(*target)
                ),
                _ => tr!("Move {notes}", notes = what.clone()),
            },
            Deed::Trash => tr!("Delete {notes}", notes = what.clone()),
            Deed::Restore => tr!("Restore {notes}", notes = what.clone()),
        };
        let mut rows = vec![Row::new(RowKind::Thing, tr!("Notes"), what)];
        if let (Deed::Move, [target]) = (deed, targets) {
            rows.push(Row::new(
                RowKind::Text,
                tr!("Folder"),
                folders.title(*target),
            ));
        }
        Ok(Plan {
            effects: folders.effects(touched),
            summary,
            rows,
            references: items.iter().map(|item| item.note.to_string()).collect(),
            prepared: Deeds {
                deed,
                items,
                keeps,
                limits: limits.clone(),
            },
        })
    }

    fn perform_deeds(&self, deeds: Deeds, job: &Job) -> Result<Done<Vec<Note>>, Refusal> {
        job.expect(Unit::Things, deeds.items.len() as u64);
        let mut done = Vec::new();
        for step in deeds.items.chunks(AT_ONCE) {
            if job.cancelled() {
                break;
            }
            match self.do_step(&deeds, step, job) {
                Ok(some) => done.extend(some),
                Err(refusal) if deeds.items.len() == 1 || refusal.reason == Reason::Unavailable => {
                    return Err(refusal);
                }
                Err(_) => {
                    for item in step {
                        match self.do_step(&deeds, std::slice::from_ref(item), job) {
                            Ok(some) => done.extend(some),
                            Err(refusal) if refusal.reason == Reason::Unavailable => {
                                return Err(refusal);
                            }
                            Err(refusal) => job.failed(item.note.as_str(), refusal),
                        }
                    }
                }
            }
            job.advance(step.len() as u64);
        }
        let things = done
            .iter()
            .map(|note| self.made(note, &deeds.limits))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Done {
            output: things,
            undo: match deeds.keeps {
                true => job.undo()?,
                false => None,
            },
        })
    }

    fn do_step(&self, deeds: &Deeds, step: &[Item], job: &Job) -> Result<Vec<Ref<Note>>, Refusal> {
        let deed = deeds.deed;
        let ids: Vec<NoteId> = step.iter().map(|item| item.id).collect();
        let items = step.to_vec();
        let looked = self.settled(&ids, move |store| {
            items
                .iter()
                .map(|item| {
                    Ok((
                        store.note_named(item.note.token())?,
                        store.is_in_place(item.id)?,
                    ))
                })
                .collect::<StoreResult<Vec<_>>>()
        })?;
        let folders = self.folders()?;
        let mut needed = Vec::new();
        for (item, (stored, in_place)) in step.iter().zip(looked) {
            let stored = stored
                .filter(|stored| folders.covers(stored.folder, &deeds.limits))
                .ok_or_else(no_note)?;
            if folders.get(deed.target(item, &stored)).is_none() {
                return Err(no_folder());
            }
            if deed.is_needed(&stored, in_place, item.target)? {
                needed.push((item.clone(), stored));
            }
        }
        if needed.is_empty() {
            return Ok(Vec::new());
        }
        let touched: Vec<FolderId> = needed
            .iter()
            .flat_map(|(item, stored)| [deed.target(item, stored), stored.folder])
            .collect();
        job.still(&folders.effects(touched.iter().copied()))?;
        if deeds.keeps {
            job.keep(deed.undo(&needed, &folders)?)?;
        }
        let done = self.settled(&ids, move |store| {
            store.whole(|| {
                for (item, looked) in &needed {
                    if !deed.is_still_needed(store, item, looked)? {
                        return Ok(None);
                    }
                }
                let mut done = Vec::with_capacity(needed.len());
                for (item, _) in needed {
                    deed.does(store, &item)?;
                    done.push(item.note);
                }
                Ok(Some(done))
            })
        });
        match done.and_then(|done| done.ok_or_else(changed_since)) {
            Ok(done) => {
                self.sync(&folders, touched);
                Ok(done)
            }
            Err(refusal) => {
                if deeds.keeps {
                    job.not_done()?;
                }
                Err(refusal)
            }
        }
    }
}

impl Perform<Notes> for Move {
    type Prepared = Deeds;
    type Output = Vec<Note>;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Deeds>, Refusal> {
        let target = owner.folders()?.named(&self.folder, limits)?.id;
        owner.prepare_deeds(Deed::Move, self.notes.0, &[target], true, limits)
    }

    fn perform(deeds: Deeds, owner: &Notes, job: &Job) -> Result<Done<Vec<Note>>, Refusal> {
        owner.perform_deeds(deeds, job)
    }
}

impl Perform<Notes> for MoveBack {
    type Prepared = Deeds;
    type Output = Vec<Note>;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Deeds>, Refusal> {
        let folders = owner.folders()?;
        let targets = self
            .folders
            .0
            .iter()
            .map(|folder| Ok(folders.named(folder, limits)?.id))
            .collect::<Result<Vec<_>, Refusal>>()?;
        owner.prepare_deeds(Deed::Move, self.notes.0, &targets, false, limits)
    }

    fn perform(deeds: Deeds, owner: &Notes, job: &Job) -> Result<Done<Vec<Note>>, Refusal> {
        owner.perform_deeds(deeds, job)
    }
}

impl Perform<Notes> for Trash {
    type Prepared = Deeds;
    type Output = Vec<Note>;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Deeds>, Refusal> {
        owner.prepare_deeds(Deed::Trash, self.notes.0, &[], true, limits)
    }

    fn perform(deeds: Deeds, owner: &Notes, job: &Job) -> Result<Done<Vec<Note>>, Refusal> {
        owner.perform_deeds(deeds, job)
    }
}

impl Perform<Notes> for Restore {
    type Prepared = Deeds;
    type Output = Vec<Note>;

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Deeds>, Refusal> {
        owner.prepare_deeds(Deed::Restore, self.notes.0, &[], true, limits)
    }

    fn perform(deeds: Deeds, owner: &Notes, job: &Job) -> Result<Done<Vec<Note>>, Refusal> {
        owner.perform_deeds(deeds, job)
    }
}

impl Perform<Notes> for Open {
    type Prepared = Ref<Note>;
    type Output = ();

    fn prepare(self, owner: &Notes, limits: &Limits) -> Result<Plan<Ref<Note>>, Refusal> {
        let folders = owner.folders()?;
        let stored = owner.reach(&self.note, &folders, limits)?;
        if stored.trashed {
            return Err(in_trash());
        }
        let shown = owner.shown(&stored, &folders, limits);
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Open {note}", note = shown.clone()),
            rows: vec![Row::new(RowKind::Thing, tr!("Note"), shown)],
            references: vec![self.note.to_string()],
            prepared: self.note,
        })
    }

    fn perform(note: Ref<Note>, owner: &Notes, _job: &Job) -> Result<Done<()>, Refusal> {
        let stored = owner
            .read(|store| store.note_named(note.token()))?
            .ok_or_else(no_note)?;
        if stored.trashed {
            return Err(in_trash());
        }
        let id = stored.id;
        let (answer, typing) = mpsc::channel();
        owner.desk.with_window(Box::new(move |view| {
            let _ = answer.send(view.is_some_and(|view| view.is_typing_beside(id)));
        }))?;
        if typing.recv().unwrap_or(false) {
            return Err(Refusal::conflict(tr!(
                "Another note is being written in now"
            )));
        }
        owner.desk.show(note.token())?;
        Ok(Done::new(()))
    }
}
