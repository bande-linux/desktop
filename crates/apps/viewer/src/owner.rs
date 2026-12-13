use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::Arc;

use bande_content::pdf::edit::{Change, MAX_PLACED, Made, Pages, Refused};
use bande_content::{EDIT_SOURCES, EDIT_TOTAL, EditFailure, MAX_FILE_BYTES, edit_confined};
use bande_intents::{
    Access, Client, Dict, Domain, Done, Effect, Job, Limits, Manifests, Perform, Plan, Ref,
    Refusal, Row, RowKind, Text, Undo, Written,
};
use bande_l10n::tr;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rustix::fs::{MemfdFlags, memfd_create};
use sha2::Digest;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::intents::{CreateFromPages, Document, File, Open, PutBack, UpdateForm};

const FILES: &str = "files.file";
const CONTENT: &str = "content";
const PLACE: &str = "place";
const PDF_MAGIC: &[u8] = b"%PDF-";
const MAGIC_WITHIN: usize = 1024;

type Identity = (u64, u64);

/// The program's windows, reached from the threads intents are performed on.
pub trait Desk: Send + Sync + 'static {
    /// Shows the file at `path` at `page`, from 0, finding `text` there.
    fn show(&self, path: PathBuf, page: Option<usize>, text: Option<String>)
    -> Result<(), Refusal>;

    /// Opens again the windows that show the file at `path`, after it was changed.
    fn changed(&self, path: PathBuf);
}

/// The PDF documents Viewer makes and changes, through the owner of the person's files.
pub fn domain(desk: Arc<dyn Desk>) -> Domain<Documents> {
    Domain::new(move |connection| {
        Ok(Documents {
            connection: connection.clone(),
            manifests: Manifests::installed(),
            desk: Arc::clone(&desk),
        })
    })
    .perform::<CreateFromPages>()
    .perform::<UpdateForm>()
    .perform::<Open>()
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

fn changed() -> Refusal {
    Refusal::conflict(tr!("The document was changed by something else"))
}

fn file_of(document: &Ref<Document>) -> String {
    format!("{FILES}:{}", document.token())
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

fn is_pdf(bytes: &[u8]) -> bool {
    bytes
        .get(..MAGIC_WITHIN.min(bytes.len()))
        .is_some_and(|head| {
            head.windows(PDF_MAGIC.len())
                .any(|window| window == PDF_MAGIC)
        })
}

fn not_pdf(parameter: &str) -> Refusal {
    Refusal::invalid(parameter, vec![tr!("a PDF document")])
}

fn refused(failure: EditFailure, names: &[String]) -> Refusal {
    let named = |index: usize| names.get(index).cloned().unwrap_or_default();
    match failure {
        EditFailure::Refused(Refused::Unreadable(index)) => Refusal::conflict(tr!(
            "{name} is damaged or is not a PDF document",
            name = named(index)
        )),
        EditFailure::Refused(Refused::Locked(index)) => {
            Refusal::conflict(tr!("{name} is locked with a password", name = named(index)))
        }
        EditFailure::Refused(Refused::Encrypted) => {
            Refusal::conflict(tr!("Viewer does not change encrypted PDF documents"))
        }
        EditFailure::Refused(Refused::Damaged) => Refusal::conflict(tr!(
            "The PDF document is damaged; its pages can be saved as a new document"
        )),
        EditFailure::Refused(Refused::NoPages) => {
            Refusal::invalid("pages", vec![tr!("at least one page")])
        }
        EditFailure::Refused(Refused::TooMany) => Refusal::invalid(
            "pages",
            vec![tr!("at most {count} pages", count = MAX_PLACED)],
        ),
        EditFailure::Refused(Refused::TooLarge) => {
            Refusal::conflict(tr!("The pages would together make a document too large"))
        }
        EditFailure::Refused(Refused::NoPage { source, page }) => Refusal::invalid(
            "pages",
            vec![tr!(
                "a page of {name}; it has no page {page}",
                name = named(source),
                page = page + 1
            )],
        ),
        EditFailure::Refused(Refused::NoField(name)) => Refusal::invalid(
            "names",
            vec![tr!(
                "a field of the form; it has no field {name}",
                name = name
            )],
        ),
        EditFailure::Refused(Refused::Value(name)) => Refusal::invalid(
            "values",
            vec![tr!("a value that field {name} takes", name = name)],
        ),
        EditFailure::Refused(Refused::Font(name)) => Refusal::conflict(tr!(
            "The font of field {name} cannot show this text",
            name = name
        )),
        EditFailure::Worker(failure) => {
            tracing::warn!("the PDF editor failed: {failure:?}");
            Refusal::failed(tr!("The PDF document could not be changed"))
        }
    }
}

fn pdf_name(name: &str) -> Result<String, Refusal> {
    let name = name.trim();
    let bad = name.is_empty()
        || name.starts_with('.')
        || name.contains(['/', '\0'])
        || name.chars().any(char::is_control);
    if bad {
        return Err(Refusal::invalid("name", vec![tr!("a file name")]));
    }
    let has_extension = std::path::Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"));
    Ok(match has_extension {
        true => name.to_owned(),
        false => format!("{name}.pdf"),
    })
}

/// The pages `items` name, as ranges of documents counted from 1, with `rotations` in degrees.
pub fn page_ranges(
    items: &[String],
    rotations: &[i64],
    documents: usize,
) -> Result<Vec<Pages>, Refusal> {
    let turns = |degrees: i64| match degrees.rem_euclid(360) {
        0 => Some(0),
        90 => Some(1),
        180 => Some(2),
        270 => Some(3),
        _ => None,
    };
    let count = match items.is_empty() {
        true => documents,
        false => items.len(),
    };
    let rotations: Vec<u8> = match rotations {
        [] => vec![0; count],
        [only] => vec![turns(*only).ok_or_else(bad_rotations)?; count],
        many if many.len() == count => many
            .iter()
            .map(|degrees| turns(*degrees).ok_or_else(bad_rotations))
            .collect::<Result<_, _>>()?,
        _ => return Err(bad_rotations()),
    };
    if items.is_empty() {
        return Ok((0..documents)
            .zip(rotations)
            .map(|(source, turns)| Pages {
                source,
                first: 0,
                last: None,
                turns,
            })
            .collect());
    }
    items
        .iter()
        .zip(rotations)
        .map(|(item, turns)| {
            let bad = || Refusal::invalid("pages", vec![tr!("pages such as 3, 2-5 or 2:1-4")]);
            let (document, pages) = match item.split_once(':') {
                Some((document, pages)) => {
                    (document.trim().parse::<usize>().map_err(|_| bad())?, pages)
                }
                None => (1, item.as_str()),
            };
            let number = |text: &str| text.trim().parse::<usize>().ok().filter(|page| *page > 0);
            let (first, last) = match pages.split_once('-') {
                Some((first, last)) => (
                    number(first).ok_or_else(bad)?,
                    number(last).ok_or_else(bad)?,
                ),
                None => {
                    let page = number(pages).ok_or_else(bad)?;
                    (page, page)
                }
            };
            if document == 0 || document > documents || last < first {
                return Err(bad());
            }
            Ok(Pages {
                source: document - 1,
                first: first - 1,
                last: Some(last - 1),
                turns,
            })
        })
        .collect()
}

fn bad_rotations() -> Refusal {
    Refusal::invalid(
        "rotations",
        vec![tr!(
            "multiples of 90 degrees, one or one for each item of pages"
        )],
    )
}

/// A new PDF, as Prepare made it.
pub struct Making {
    within: String,
    name: String,
    bytes: Vec<u8>,
    limits: Limits,
}

/// What a document is to become, as Prepare found it.
pub struct Editing {
    file: String,
    earlier: Vec<u8>,
    later: Vec<u8>,
    identity: Identity,
    limits: Limits,
}

/// The document to show, as Prepare found it.
pub struct Showing {
    file: String,
    page: Option<usize>,
    text: Option<String>,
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

    fn plan(&self, editing: Editing, rows: Vec<Row>, summary: String) -> Plan<Editing> {
        let mut all = vec![Row::new(
            RowKind::Thing,
            tr!("Document"),
            editing.file.clone(),
        )];
        all.extend(rows);
        Plan {
            effects: vec![Effect::Change],
            summary,
            rows: all,
            references: vec![editing.file.clone()],
            prepared: editing,
        }
    }

    fn replace(&self, editing: &Editing, bytes: &[u8]) -> Result<(), Refusal> {
        let client = self.client(&editing.limits)?;
        let (opened, _, _) = self.opened(&client, &editing.file, Access::Read)?;
        if identity(&opened)? != editing.identity || read_all(&opened)? != editing.earlier {
            return Err(changed());
        }
        let shown = fs::read_link(format!("/proc/self/fd/{}", opened.as_raw_fd()));
        let content = holding(bytes)?;
        client.replace_file(&self.manifests, content.as_fd(), &editing.file)?;
        match shown {
            Ok(path) => self.desk.changed(path),
            Err(error) => tracing::warn!("cannot find the changed document's windows: {error}"),
        }
        Ok(())
    }
}

impl Perform<Documents> for CreateFromPages {
    type Prepared = Making;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Making>, Refusal> {
        let name = pdf_name(&self.name.0)?;
        if self.documents.0.len() > EDIT_SOURCES {
            return Err(Refusal::invalid(
                "documents",
                vec![tr!("at most {count} documents", count = EDIT_SOURCES)],
            ));
        }
        let items: Vec<String> = self.pages.0.into_iter().map(|item| item.0).collect();
        let rotations: Vec<i64> = self.rotations.0.into_iter().map(|turn| turn.0).collect();
        let ranges = page_ranges(&items, &rotations, self.documents.0.len())?;
        let client = owner.client(limits)?;
        let mut sources = Vec::new();
        let mut names = Vec::new();
        let mut total: u64 = 0;
        for document in &self.documents.0 {
            let (opened, name, _) = owner.opened(&client, &file_of(document), Access::Read)?;
            let bytes = read_all(&opened)?;
            total += bytes.len() as u64;
            if total > EDIT_TOTAL {
                return Err(Refusal::conflict(tr!(
                    "The PDF documents together are larger than 2 GB"
                )));
            }
            if !is_pdf(&bytes) {
                return Err(not_pdf("documents"));
            }
            sources.push(bytes);
            names.push(name);
        }
        let borrowed: Vec<&[u8]> = sources.iter().map(Vec::as_slice).collect();
        let change = Change {
            pages: Some(ranges),
            fields: Vec::new(),
        };
        let made = edit_confined(&borrowed, &change, Made::New)
            .map_err(|failure| refused(failure, &names))?;
        let within = format!("{FILES}:{}", self.within.token());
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
            summary: tr!(
                "Make the PDF document {name} of {count} pages",
                name = name.clone(),
                count = made.pages
            ),
            rows: vec![
                Row::new(RowKind::Text, tr!("Name"), name.clone()),
                Row::new(RowKind::Thing, tr!("In"), within.clone()),
                Row::new(RowKind::Count, tr!("Pages"), made.pages.to_string()),
            ],
            references: vec![within.clone()],
            prepared: Making {
                within,
                name,
                bytes: made.bytes,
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
        let here = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd()));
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

impl Perform<Documents> for UpdateForm {
    type Prepared = Editing;
    type Output = Vec<Ref<Document>>;

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Editing>, Refusal> {
        if self.names.0.is_empty() {
            return Err(Refusal::invalid("names", vec![tr!("a field of the form")]));
        }
        if self.names.0.len() != self.values.0.len() {
            return Err(Refusal::invalid(
                "values",
                vec![tr!("one value for each name")],
            ));
        }
        let fields: Vec<(String, String)> = self
            .names
            .0
            .into_iter()
            .zip(self.values.0)
            .map(|(name, value)| (name.0, value.0))
            .collect();
        let file = file_of(&self.document);
        let client = owner.client(limits)?;
        let (opened, name, _) = owner.opened(&client, &file, Access::Read)?;
        let earlier = read_all(&opened)?;
        if !is_pdf(&earlier) {
            return Err(not_pdf("document"));
        }
        let change = Change {
            pages: None,
            fields: fields.clone(),
        };
        let edited = edit_confined(&[&earlier], &change, Made::Update)
            .map_err(|failure| refused(failure, std::slice::from_ref(&name)))?;
        let mut rows: Vec<Row> = fields
            .into_iter()
            .map(|(field, value)| Row::new(RowKind::Text, field, value))
            .collect();
        if edited.breaks_signature {
            rows.push(Row::new(
                RowKind::Loss,
                tr!("Signature"),
                tr!("The document is certified against changes, so its signature will show as broken"),
            ));
        }
        let editing = Editing {
            identity: identity(&opened)?,
            file,
            earlier,
            later: edited.bytes,
            limits: limits.clone(),
        };
        let summary = tr!("Fill in the form {name}", name = name.clone());
        let mut plan = owner.plan(editing, rows, summary);
        plan.effects.push(Effect::ReadForeign);
        Ok(plan)
    }

    fn perform(
        editing: Editing,
        owner: &Documents,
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
        if let Err(refusal) = owner.replace(&editing, &editing.later) {
            job.not_done()?;
            return Err(refusal);
        }
        Ok(Done::undone_by(vec![document], undo))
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
            limits: limits.clone(),
        };
        let summary = tr!("Put back the earlier form of {name}", name = name);
        Ok(owner.plan(editing, Vec::new(), summary))
    }

    fn perform(
        editing: Editing,
        owner: &Documents,
        _job: &Job,
    ) -> Result<Done<Vec<Ref<Document>>>, Refusal> {
        let document = Ref::<Document>::parse(&editing.file).ok_or_else(changed)?;
        owner.replace(&editing, &editing.later)?;
        Ok(Done::new(vec![document]))
    }
}

impl Perform<Documents> for Open {
    type Prepared = Showing;
    type Output = ();

    fn prepare(self, owner: &Documents, limits: &Limits) -> Result<Plan<Showing>, Refusal> {
        let file = file_of(&self.document);
        let client = owner.client(limits)?;
        let (_, name, _) = owner.opened(&client, &file, Access::Read)?;
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Open {name}", name = name),
            rows: vec![Row::new(RowKind::Thing, tr!("Document"), file.clone())],
            references: vec![file.clone()],
            prepared: Showing {
                file,
                page: self.page.map(|page| page.0 as usize - 1),
                text: self
                    .text
                    .map(|text| text.0)
                    .filter(|text| !text.trim().is_empty()),
                limits: limits.clone(),
            },
        })
    }

    fn perform(showing: Showing, owner: &Documents, _job: &Job) -> Result<Done<()>, Refusal> {
        let client = owner.client(&showing.limits)?;
        let (opened, _, _) = owner.opened(&client, &showing.file, Access::Read)?;
        let path =
            fs::read_link(format!("/proc/self/fd/{}", opened.as_raw_fd())).map_err(failed)?;
        owner.desk.show(path, showing.page, showing.text)?;
        Ok(Done::new(()))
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
