use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};

use bande_intents::{
    Access, Client, Dict, Domain, Done, Effect, Job, Limits, Manifests, Perform, Plan, Ref,
    Refusal, Row, RowKind, Text, Undo, Written,
};
use bande_l10n::tr;
use bande_toolkit::ui::RichText as Rich;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustix::fs::{MemfdFlags, memfd_create};
use sha2::Digest;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::document::{Content, Format as Kind, encode, read};
use crate::encoding::{LineEnding, TextEncoding};
use crate::file::MAX_FILE_BYTES;
use crate::formats::markdown;
use crate::intents::{Append, Create, Document, File, Format, PutBack, Update};
use crate::view::DocumentView;
use crate::worker::WriteError;

const FILES: &str = "files.file";
const CONTENT: &str = "content";
const PLACE: &str = "place";

/// The identity of a file: its device and inode.
pub type Identity = (u64, u64);

pub type Errand = Box<dyn FnOnce(Option<&mut DocumentView>) + Send>;

/// The program's windows, reached from the threads intents are performed on.
pub trait Desk: Send + Sync + 'static {
    /// Runs `errand` where the windows are used, with the view that shows the file `identity` if
    /// one does; `false`, and not run, when the program only serves.
    fn with_view(&self, identity: Identity, errand: Errand) -> Result<bool, Refusal>;
}

/// The documents Text Editor writes, through the owner of the person's files.
pub fn domain(desk: Arc<dyn Desk>) -> Domain<Documents> {
    Domain::new(move |connection| {
        Ok(Documents {
            connection: connection.clone(),
            manifests: Manifests::installed(),
            desk: Arc::clone(&desk),
        })
    })
    .perform::<Create>()
    .perform::<Append>()
    .perform::<Update>()
    .private::<PutBack>()
}

#[derive(Clone)]
pub struct Documents {
    connection: Connection,
    manifests: Manifests,
    desk: Arc<dyn Desk>,
}

fn failed(error: impl std::fmt::Display) -> Refusal {
    Refusal::failed(error.to_string())
}

fn unwritten(error: WriteError) -> Refusal {
    match error {
        WriteError::Unmappable => {
            Refusal::conflict(tr!("The text cannot be written in this format"))
        }
        WriteError::Changed => changed(),
        WriteError::Io(error) => Refusal::failed(error),
    }
}

fn changed() -> Refusal {
    Refusal::conflict(tr!("The document was changed by something else"))
}

fn file_of(document: &Ref<Document>) -> String {
    format!("{FILES}:{}", document.token())
}

fn kind_of(format: Format) -> Kind {
    match format {
        Format::Txt => Kind::Plain,
        Format::Md => Kind::Markdown,
        Format::Rtf => Kind::Rtf,
        Format::Odt => Kind::Odt,
        Format::Docx => Kind::Docx,
    }
}

fn written_kind(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Plain | Kind::Markdown | Kind::Rtf | Kind::Odt | Kind::Docx
    )
}

fn identity(file: &fs::File) -> Result<Identity, Refusal> {
    let metadata = file.metadata().map_err(failed)?;
    Ok((metadata.dev(), metadata.ino()))
}

fn read_all(file: &fs::File) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    match bytes.len() as u64 > MAX_FILE_BYTES {
        true => Err(Refusal::conflict(tr!("The file is larger than 512 MB."))),
        false => Ok(bytes),
    }
}

fn holding(bytes: &[u8]) -> Result<OwnedFd, Refusal> {
    let memory = memfd_create("document", MemfdFlags::CLOEXEC).map_err(failed)?;
    let mut file = fs::File::from(memory);
    file.write_all(bytes).map_err(failed)?;
    Ok(file.into())
}

fn one_line(text: &str, parameter: &str) -> Result<(), Refusal> {
    match text.contains(['\n', '\r']) {
        true => Err(Refusal::invalid(parameter, vec![tr!("one line")])),
        false => Ok(()),
    }
}

fn joined(first: &Rich, second: &Rich) -> Rich {
    if first.text.is_empty() {
        return second.clone();
    }
    let shift = first.text.len() + 1;
    let mut rich = first.clone();
    rich.text.push('\n');
    rich.text.push_str(&second.text);
    rich.runs.extend(
        second.runs.iter().map(|(range, attributes)| {
            (range.start + shift..range.end + shift, attributes.clone())
        }),
    );
    rich.paragraphs.extend(second.paragraphs.iter().copied());
    rich
}

fn replaced(rich: &Rich, find: &str, by: &str) -> (Rich, usize) {
    let found: Vec<usize> = rich.text.match_indices(find).map(|(at, _)| at).collect();
    if found.is_empty() {
        return (rich.clone(), 0);
    }
    let moved = |position: usize| {
        let mut shift = 0isize;
        for &at in &found {
            if at + find.len() <= position {
                shift += by.len() as isize - find.len() as isize;
            } else if at < position {
                let into = (position - at).min(by.len());
                return (at as isize + shift) as usize + into;
            }
        }
        (position as isize + shift) as usize
    };
    let runs = rich
        .runs
        .iter()
        .map(|(range, attributes)| (moved(range.start)..moved(range.end), attributes.clone()))
        .filter(|(range, _)| !range.is_empty())
        .collect();
    let text = rich.text.replace(find, by);
    let rich = Rich {
        text,
        runs,
        paragraphs: rich.paragraphs.clone(),
    };
    (rich, found.len())
}

/// A change to a document's text.
#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    Append(Rich),
    Replace(String, String),
}

impl Edit {
    /// The plain `text` with the edit made, and how many places it changed.
    pub fn apply_plain(&self, text: &str) -> (String, usize) {
        match self {
            Self::Append(body) => {
                let appended = match text.strip_suffix('\n') {
                    Some(kept) => format!("{kept}\n{}\n", body.text),
                    None if text.is_empty() => body.text.clone(),
                    None => format!("{text}\n{}", body.text),
                };
                (appended, 1)
            }
            Self::Replace(find, by) => (
                text.replace(find.as_str(), by),
                text.matches(find.as_str()).count(),
            ),
        }
    }

    fn apply(&self, rich: &Rich) -> (Rich, usize) {
        match self {
            Self::Append(body) => (joined(rich, body), 1),
            Self::Replace(find, by) => replaced(rich, find, by),
        }
    }
}

/// What a document is to become, as Prepare found it.
pub struct Editing {
    file: String,
    name: String,
    edit: Option<Edit>,
    earlier: Vec<u8>,
    later: Vec<u8>,
    identity: Identity,
    limits: Limits,
}

/// What is to be made, as Prepare found it.
pub struct Making {
    within: String,
    name: String,
    bytes: Vec<u8>,
    limits: Limits,
}

impl Documents {
    fn client(&self, limits: &Limits) -> Result<Client, Refusal> {
        Client::passing(&self.connection, limits)
    }

    fn opened(
        &self,
        client: &Client,
        reference: &str,
        access: Access,
    ) -> Result<(fs::File, String, Vec<Effect>), Refusal> {
        let (mut opened, effects) =
            client.open_files(&self.manifests, &[reference.to_owned()], access)?;
        let opened = opened.pop().ok_or_else(changed)?;
        Ok((fs::File::from(opened.file), opened.name, effects))
    }

    fn edited(
        &self,
        file: String,
        edit: Edit,
        source: &str,
        limits: &Limits,
    ) -> Result<Editing, Refusal> {
        let client = self.client(limits)?;
        let (opened, name, _) = self.opened(&client, &file, Access::Read)?;
        let identity = identity(&opened)?;
        let earlier = read_all(&opened)?;
        let kind = Kind::of(Path::new(&name), &earlier);
        if !written_kind(kind) {
            return Err(Refusal::conflict(tr!(
                "Text Editor does not write this kind of document"
            )));
        }
        let loaded = read(earlier.clone(), kind, None).map_err(Refusal::conflict)?;
        if loaded.lossy || loaded.damaged {
            return Err(Refusal::conflict(tr!(
                "Writing this document back would lose part of it"
            )));
        }
        let again = loaded.rich.as_ref().map(|rich| {
            encode(
                &Content::Rich(rich.clone()),
                kind,
                loaded.encoding,
                loaded.line_ending,
                &name,
            )
        });
        let whole = match (kind, again) {
            (Kind::Rtf, Some(Ok(again))) => again == earlier,
            (Kind::Docx | Kind::Odt, Some(Ok(again))) => parts_of(&earlier)
                .zip(parts_of(&again))
                .is_some_and(|(had, has)| had.is_subset(&has)),
            (Kind::Plain | Kind::Markdown, _) => loaded
                .encoding
                .encode(&loaded.text, loaded.line_ending)
                .is_ok_and(|again| again == earlier),
            _ => false,
        };
        if !whole {
            return Err(Refusal::conflict(tr!(
                "Writing this document back would lose part of it"
            )));
        }
        let edit = match (edit, kind) {
            (Edit::Append(body), Kind::Markdown) => Edit::Append(Rich {
                text: format!("\n{}", markdown::write_sanitised(&body)),
                ..Rich::default()
            }),
            (Edit::Append(_), Kind::Plain) => Edit::Append(Rich {
                text: plain(source),
                ..Rich::default()
            }),
            (edit, _) => edit,
        };
        if let Edit::Append(body) = &edit
            && body.text.trim().is_empty()
        {
            return Err(Refusal::invalid("body", vec![tr!("text")]));
        }
        let content = match loaded.rich.filter(|_| kind != Kind::Markdown) {
            Some(rich) => {
                let (rich, count) = edit.apply(&rich);
                (count > 0).then_some(Content::Rich(rich))
            }
            None => {
                let (text, count) = edit.apply_plain(&loaded.text);
                (count > 0).then(|| Content::Plain(Arc::new(text)))
            }
        };
        let content = content
            .ok_or_else(|| Refusal::conflict(tr!("The document does not have this text")))?;
        let later = encode(&content, kind, loaded.encoding, loaded.line_ending, &name)
            .map_err(unwritten)?;
        Ok(Editing {
            file,
            name,
            edit: Some(edit),
            earlier,
            later,
            identity,
            limits: limits.clone(),
        })
    }

    fn plan(&self, editing: Editing, summary: String) -> Plan<Editing> {
        let rows = vec![Row::new(
            RowKind::Thing,
            tr!("Document"),
            editing.file.clone(),
        )];
        Plan {
            effects: vec![Effect::Change],
            summary,
            rows,
            references: vec![editing.file.clone()],
            prepared: editing,
        }
    }

    fn replace(&self, editing: &Editing, bytes: &[u8]) -> Result<String, Refusal> {
        let client = self.client(&editing.limits)?;
        let (opened, _, _) = self.opened(&client, &editing.file, Access::Read)?;
        if identity(&opened)? != editing.identity || read_all(&opened)? != editing.earlier {
            return Err(changed());
        }
        let content = holding(bytes)?;
        client.replace_file(&self.manifests, content.as_fd(), &editing.file)
    }

    fn perform_edit(
        &self,
        editing: Editing,
        job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        let document = Ref::<Document>::parse(&editing.file).ok_or_else(changed)?;
        let file = Ref::<File>::parse(&editing.file).ok_or_else(changed)?;
        let undo = Undo::by(PutBack {
            document: document.clone(),
            earlier: Text(BASE64.encode(&editing.earlier)),
        })?
        .touching(&file, &[CONTENT]);
        job.keep(undo.clone())?;
        match self.placed(editing) {
            Ok(Placed::OnDisk) => Ok(Done::undone_by(vec![document], undo)),
            Ok(Placed::InWindow) => {
                job.not_done()?;
                Ok(Done::new(vec![document]))
            }
            Err(refusal) => {
                job.not_done()?;
                Err(refusal)
            }
        }
    }

    fn placed(&self, editing: Editing) -> Result<Placed, Refusal> {
        let identity = editing.identity;
        let shared = Arc::new(Mutex::new(Some(editing)));
        let taken = Arc::clone(&shared);
        let (answer, answered) = mpsc::channel();
        let owner = self.clone();
        let errand: Errand = Box::new(move |view| {
            let editing = taken.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(editing) = editing {
                let _ = answer.send(owner.beside(view, &editing));
            }
        });
        match self.desk.with_view(identity, errand)? {
            true => answered.recv().unwrap_or_else(|_| {
                Err(Refusal::unavailable(tr!(
                    "Text Editor is closing. Try again."
                )))
            }),
            false => {
                let editing = shared.lock().unwrap_or_else(PoisonError::into_inner).take();
                self.beside(None, &editing.ok_or_else(changed)?)
            }
        }
    }

    fn beside(
        &self,
        view: Option<&mut DocumentView>,
        editing: &Editing,
    ) -> Result<Placed, Refusal> {
        let Some(view) = view else {
            return self
                .replace(editing, &editing.later)
                .map(|_| Placed::OnDisk);
        };
        if view.is_composing() {
            return Err(Refusal::conflict(tr!(
                "The document is being written in now"
            )));
        }
        if view.loading {
            return Err(Refusal::conflict(tr!(
                "The document is being opened in Text Editor"
            )));
        }
        if !view.is_edited() {
            return self
                .replace(editing, &editing.later)
                .map(|_| Placed::OnDisk);
        }
        match editing.edit.as_ref().is_some_and(|edit| view.change(edit)) {
            true => Ok(Placed::InWindow),
            false => Err(Refusal::conflict(tr!(
                "{name} has changes in Text Editor that are not saved",
                name = editing.name.clone()
            ))),
        }
    }
}

enum Placed {
    OnDisk,
    InWindow,
}

fn parts_of(package: &[u8]) -> Option<std::collections::BTreeSet<String>> {
    let archive = zip::ZipArchive::new(std::io::Cursor::new(package)).ok()?;
    archive
        .file_names()
        .map(|name| name.ok().map(std::borrow::Cow::into_owned))
        .collect()
}

fn plain(source: &str) -> String {
    source
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
        .collect()
}

fn named(name: &str, format: Option<Format>) -> Result<(String, Kind), Refusal> {
    let name = name.trim();
    let bad = name.is_empty()
        || name.starts_with('.')
        || name.contains(['/', '\0'])
        || name.chars().any(char::is_control);
    if bad {
        return Err(Refusal::invalid("name", vec![tr!("a file name")]));
    }
    let by_name = Kind::by_extension(Path::new(name)).or_else(|| {
        Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("txt"))
            .then_some(Kind::Plain)
    });
    let kind = format.map(kind_of).or(by_name).unwrap_or(Kind::Markdown);
    Ok(match by_name == Some(kind) {
        true => (name.to_owned(), kind),
        false => (format!("{name}.{}", kind.extension()), kind),
    })
}

impl Perform<Documents> for Create {
    type Prepared = Making;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Making>, Refusal> {
        let (name, kind) = named(&self.name.0, self.format)?;
        let body = self.body.as_ref().map_or("", |body| body.0.as_str());
        let content = match kind {
            Kind::Plain => Content::Plain(Arc::new(plain(body))),
            _ => Content::Rich(markdown::read_sanitised(body)),
        };
        let bytes =
            encode(&content, kind, TextEncoding::UTF8, LineEnding::Lf, &name).map_err(unwritten)?;
        let within = format!("{FILES}:{}", self.within.token());
        let client = owner.client(limits)?;
        let (_, _, caused) = owner.opened(&client, &within, Access::Folder)?;
        let mut effects: Vec<Effect> = caused
            .into_iter()
            .filter(|effect| matches!(effect, Effect::Change | Effect::Send))
            .collect();
        if effects.is_empty() {
            effects.push(Effect::Change);
        }
        Ok(Plan {
            effects,
            summary: tr!("Write the new document {name}", name = name.clone()),
            rows: vec![
                Row::new(RowKind::Text, tr!("Name"), name.clone()),
                Row::new(RowKind::Thing, tr!("In"), within.clone()),
            ],
            references: vec![within.clone()],
            prepared: Making {
                within,
                name,
                bytes,
                limits: limits.clone(),
            },
        })
    }

    fn perform(
        making: Making,
        owner: &Documents,
        job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        let client = owner.client(&making.limits)?;
        let (folder, _, _) = owner.opened(&client, &making.within, Access::Folder)?;
        let here = PathBuf::from(format!(
            "/proc/self/fd/{}",
            std::os::fd::AsRawFd::as_raw_fd(&folder)
        ));
        let temporary = bande_fs::partial_path(&here);
        let made = fs::File::create_new(&temporary)
            .and_then(|mut file| {
                file.write_all(&making.bytes)?;
                file.sync_all()
            })
            .map_err(failed)
            .and_then(|()| {
                let written = Written {
                    temporary: temporary
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    name: making.name.clone(),
                    replaces: None,
                };
                client.register_files(&owner.manifests, folder.as_fd(), &[written])
            });
        let references = match made {
            Ok(references) => references,
            Err(refusal) => {
                let _ = fs::remove_file(&temporary);
                return Err(refusal);
            }
        };
        let reference = references.into_iter().next().ok_or_else(changed)?;
        let file = Ref::<File>::parse(&reference).ok_or_else(changed)?;
        let listed: OwnedValue = Value::from(vec![reference.clone()])
            .try_into()
            .map_err(failed)?;
        let arguments: Dict = HashMap::from([("files".to_owned(), listed)]);
        let undo = Undo::elsewhere("files.trash", &arguments).touching(&file, &[PLACE, CONTENT]);
        job.keep(undo.clone())?;
        let document = Ref::<Document>::parse(&reference).ok_or_else(changed)?;
        Ok(Done::undone_by(vec![document], undo))
    }
}

impl Perform<Documents> for Append {
    type Prepared = Editing;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Editing>, Refusal> {
        let body = markdown::read_sanitised(&self.body.0);
        if body.text.trim().is_empty() && plain(&self.body.0).trim().is_empty() {
            return Err(Refusal::invalid("body", vec![tr!("text")]));
        }
        let editing = owner.edited(
            file_of(&self.document),
            Edit::Append(body),
            &self.body.0,
            limits,
        )?;
        let summary = tr!("Add to {name}", name = editing.name.clone());
        Ok(owner.plan(editing, summary))
    }

    fn perform(
        editing: Editing,
        owner: &Documents,
        job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        owner.perform_edit(editing, job)
    }
}

impl Perform<Documents> for Update {
    type Prepared = Editing;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Editing>, Refusal> {
        one_line(&self.find.0, "find")?;
        one_line(&self.replace.0, "replace")?;
        if self.find.0.is_empty() {
            return Err(Refusal::invalid("find", vec![tr!("text")]));
        }
        let edit = Edit::Replace(self.find.0, self.replace.0);
        let editing = owner.edited(file_of(&self.document), edit, "", limits)?;
        let summary = tr!("Change {name}", name = editing.name.clone());
        let mut plan = owner.plan(editing, summary);
        plan.effects.push(Effect::ReadForeign);
        Ok(plan)
    }

    fn perform(
        editing: Editing,
        owner: &Documents,
        job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        owner.perform_edit(editing, job)
    }
}

impl Perform<Documents> for PutBack {
    type Prepared = Editing;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Editing>, Refusal> {
        let earlier = BASE64
            .decode(&self.earlier.0)
            .map_err(|_| Refusal::invalid("earlier", Vec::new()))?;
        let file = file_of(&self.document);
        let client = owner.client(limits)?;
        let (opened, name, _) = owner.opened(&client, &file, Access::Read)?;
        let editing = Editing {
            identity: identity(&opened)?,
            later: earlier,
            earlier: read_all(&opened)?,
            file,
            name: name.clone(),
            edit: None,
            limits: limits.clone(),
        };
        let summary = tr!("Put back the earlier text of {name}", name = name);
        Ok(owner.plan(editing, summary))
    }

    fn perform(
        editing: Editing,
        owner: &Documents,
        _job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        let document = Ref::<Document>::parse(&editing.file).ok_or_else(changed)?;
        owner.placed(editing)?;
        Ok(Done::new(vec![document]))
    }
}

impl bande_intents::Store for Documents {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let token = reference
            .rsplit_once(':')
            .map_or(reference, |(_, token)| token);
        let client = Client::new(&self.connection);
        let (opened, _, _) = self.opened(&client, &format!("{FILES}:{token}"), Access::Read)?;
        let bytes = read_all(&opened)?;
        let digest = sha2::Sha256::digest(&bytes);
        Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        Ok(Some(undo))
    }
}
