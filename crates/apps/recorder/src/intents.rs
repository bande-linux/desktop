use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use bande_app::{Cx, MainLoop};
use bande_intents::client::text;
use bande_intents::{
    Access, Client, Describe, Dict, Domain, Done, Effect, Find, Found, Intent, Job, Limits, List,
    Manifests, Name, Owner, Perform, Plan, Reason, Ref, Referent, Refusal, Row, RowKind, Store,
    Text, Thing, Undo, Wanted, Words, Written, reference_token,
};
use bande_l10n::{text, tr};
use bande_recorder::capture::{self, Format};
use bande_recorder::library::{Entry, Library, folder, library_file, usable_name};
use jiff::{Span, Unit, Zoned};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::{INFO, Recorder};

const DOMAIN: &str = "recordings";
const PROGRAM: &str = "/usr/bin/bande-recorder";
const FILES: &str = "files.file";
const FIND_FILES: &str = "files.find";
const PAGE: u32 = 100;
const STATE: &str = "state";
const PLACE: &str = "place";
const CONTENT: &str = "content";

/// A folder or file.
pub struct File;

impl Referent for File {
    const TYPES: &'static [&'static str] = &[FILES];
}

/// A sound recording, which is a file.
#[derive(Thing)]
#[thing(id = "recordings.recording", title = text!("Recording"), view_of = ["files.file"])]
pub struct Recording {
    pub reference: Ref<Self>,
    #[thing(find)]
    pub title: Name,
    pub length: Option<Span>,
    /// Whether it is being recorded now, also while paused.
    #[thing(find)]
    pub recording: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum ExportFormat {
    Opus,
    Flac,
}

/// Find Recorder's recordings.
#[derive(Intent)]
#[intent(id = "recordings.find", title = text!("Find Recordings"), effects = [Read])]
pub struct FindRecordings {
    /// Words of the name.
    pub text: Option<Text<256>>,
    /// Started after.
    pub after: Option<Zoned>,
}

/// Get a recording's length and whether it is going on.
#[derive(Intent)]
#[intent(id = "recordings.get", title = text!("Get Recording"), effects = [Read])]
pub struct GetRecording {
    pub recording: Ref<Recording>,
    pub properties: List<Text<64>, 8>,
}

/// Start recording sound from a microphone, with the microphone indicator on.
#[derive(Intent)]
#[intent(id = "recordings.start", title = text!("Start Recording"), effects = [Critical])]
pub struct StartRecording {
    /// The microphone's name as Sound settings show it; the default one when absent.
    pub source: Option<Text<255>>,
    /// The recording's file name, without the extension.
    pub name: Option<Text<255>>,
}

/// Stop the recording that is going on, and keep it.
#[derive(Intent)]
#[intent(id = "recordings.stop", title = text!("Stop Recording"), effects = [Change, Disrupt])]
pub struct StopRecording {
    pub recording: Ref<Recording>,
}

/// Pause the recording that is going on.
#[derive(Intent)]
#[intent(id = "recordings.pause", title = text!("Pause Recording"), effects = [Change], undo)]
pub struct PauseRecording {
    pub recording: Ref<Recording>,
}

/// Go on with a paused recording.
#[derive(Intent)]
#[intent(id = "recordings.resume", title = text!("Resume Recording"), effects = [Change], undo)]
pub struct ResumeRecording {
    pub recording: Ref<Recording>,
}

/// Save a copy of a recording, or of a part of it, in another format.
#[derive(Intent)]
#[intent(
    id = "recordings.create_export",
    title = text!("Export Recording"),
    effects = [Change, Send],
    undo
)]
pub struct CreateExport {
    pub recording: Ref<Recording>,
    pub format: ExportFormat,
    /// From the start when absent.
    pub begin: Option<Span>,
    /// To the end when absent.
    pub end: Option<Span>,
    /// The folder; the recordings folder when absent.
    pub within: Option<Ref<File>>,
}

/// What the program has going on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Going {
    pub id: u64,
    pub paused: bool,
    pub length: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Microphone {
    pub name: String,
    pub description: String,
}

pub struct Recordings {
    connection: Connection,
    manifests: Manifests,
    main_loop: MainLoop<Recorder>,
    folder: Mutex<Option<(PathBuf, String)>>,
}

fn failed(error: impl std::fmt::Display) -> Refusal {
    Refusal::failed(error.to_string())
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("There is no such recording"))
}

fn not_going() -> Refusal {
    Refusal::conflict(tr!("This recording is not going on"))
}

fn argument(value: Value<'_>) -> Result<OwnedValue, Refusal> {
    OwnedValue::try_from(value).map_err(failed)
}

fn span(length: Duration) -> Span {
    let milliseconds = i64::try_from(length.as_millis()).unwrap_or(i64::MAX);
    Span::new()
        .try_milliseconds(milliseconds)
        .unwrap_or_else(|_| Span::new())
}

fn duration(span: &Span, parameter: &str) -> Result<Duration, Refusal> {
    span.total(Unit::Millisecond)
        .ok()
        .filter(|milliseconds| *milliseconds >= 0.0)
        .map(|milliseconds| Duration::from_millis(milliseconds as u64))
        .ok_or_else(|| Refusal::invalid(parameter, vec!["PT1M30S".to_owned()]))
}

fn effect(agent: Option<&str>, maker: Option<&str>) -> Effect {
    match agent.is_some() && agent != maker {
        true => Effect::Disrupt,
        false => Effect::Change,
    }
}

impl Recordings {
    fn open(connection: &Connection, main_loop: &MainLoop<Recorder>) -> Self {
        Self {
            connection: connection.clone(),
            manifests: Manifests::installed(),
            main_loop: main_loop.clone(),
            folder: Mutex::new(None),
        }
    }

    fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Recorder, &mut Cx<Recorder>) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        match self.main_loop.run_started(work)? {
            Some(answer) => answer,
            None => Err(Refusal::unavailable(tr!(
                "Recorder could not start or is quitting. Try again in a moment."
            ))),
        }
    }

    fn going(&self) -> Result<Option<Going>, Refusal> {
        Ok(self.main_loop.run(|program, _| program.going())?.flatten())
    }

    fn files_bus(&self) -> Result<String, Refusal> {
        self.manifests
            .intent(FIND_FILES)
            .map(|(manifest, _)| manifest.bus.clone())
            .ok_or_else(|| Refusal::unavailable(tr!("Bande’s file service is not installed")))
    }

    fn listed(&self, within: Option<&str>) -> Result<HashMap<String, String>, Refusal> {
        let bus = self.files_bus()?;
        let client = Client::new(&self.connection);
        let mut arguments = Dict::new();
        arguments.insert("recursive".to_owned(), argument(Value::from(false))?);
        if let Some(within) = within {
            arguments.insert("within".to_owned(), argument(Value::from(within))?);
        }
        let mut listed = HashMap::new();
        let mut cursor = String::new();
        loop {
            let page = client.find(&bus, FIND_FILES, &arguments, &cursor, PAGE)?;
            for thing in &page.things {
                listed.insert(
                    text(thing, "name").to_owned(),
                    text(thing, "reference").to_owned(),
                );
            }
            cursor = page.cursor;
            if cursor.is_empty() {
                return Ok(listed);
            }
        }
    }

    /// The recordings folder as the files owner names it, found from the home folder down.
    fn folder(&self) -> Result<(PathBuf, String), Refusal> {
        let mut known = self.folder.lock().unwrap_or_else(PoisonError::into_inner);
        let path = folder();
        if let Some(known) = known.as_ref().filter(|(known, _)| *known == path) {
            return Ok(known.clone());
        }
        let home = std::env::home_dir()
            .ok_or_else(|| Refusal::unavailable(tr!("There is no home folder")))?;
        let below = path.strip_prefix(&home).map_err(|_| {
            Refusal::unavailable(tr!("The recordings folder is outside the home folder"))
        })?;
        let mut within: Option<String> = None;
        for component in below.components() {
            let Component::Normal(name) = component else {
                return Err(gone());
            };
            let name = name.to_string_lossy();
            let found = self.listed(within.as_deref())?.remove(name.as_ref());
            within = Some(found.ok_or_else(gone)?);
        }
        let reference = within.ok_or_else(gone)?;
        *known = Some((path.clone(), reference.clone()));
        Ok((path, reference))
    }

    fn reached(&self, limits: &Limits) -> Result<(PathBuf, String), Refusal> {
        let (path, reference) = self.folder()?;
        match limits.covers(DOMAIN, &reference) {
            true => Ok((path, reference)),
            false => Err(gone()),
        }
    }

    fn reference(&self, entry: &Entry) -> Result<Ref<Recording>, Refusal> {
        let (_, folder) = self.folder()?;
        let name = entry
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(gone)?;
        let file = self.listed(Some(&folder))?.remove(&name).ok_or_else(gone)?;
        let token = reference_token(&file, FILES).ok_or_else(gone)?;
        Ok(Ref::new(token))
    }

    fn entry(&self, recording: &Ref<Recording>, limits: &Limits) -> Result<Entry, Refusal> {
        let (path, _) = self.reached(limits)?;
        let file = format!("{FILES}:{}", recording.token());
        let (mut opened, _) =
            Client::new(&self.connection).open_files(&self.manifests, &[file], Access::Read)?;
        let opened = opened.pop().ok_or_else(gone)?;
        let metadata = fs::File::from(opened.file).metadata().map_err(failed)?;
        let identity = Some((metadata.dev(), metadata.ino()));
        Library::read(&library_file())
            .map_err(failed)?
            .recordings
            .into_iter()
            .find(|entry| {
                entry.path.parent() == Some(path.as_path()) && entry.identity() == identity
            })
            .ok_or_else(gone)
    }

    fn thing(&self, reference: Ref<Recording>, entry: &Entry) -> Result<Recording, Refusal> {
        let going = self.going()?.filter(|going| going.id == entry.id);
        Ok(Recording {
            reference,
            title: Name::new(&entry.name()),
            length: Some(span(going.map_or(entry.length, |going| going.length))),
            recording: Some(going.is_some()),
        })
    }
}

impl Store for Recordings {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let recording = Ref::<Recording>::parse(reference).ok_or_else(gone)?;
        let entry = self.entry(&recording, &Limits::default())?;
        let going = self.going()?.filter(|going| going.id == entry.id);
        Ok(match going {
            Some(going) if going.paused => "paused",
            Some(_) => "recording",
            None => "stopped",
        }
        .to_owned())
    }
}

impl Find<Recordings> for FindRecordings {
    type Thing = Recording;

    fn find(self, owner: &Recordings, limits: &Limits) -> Result<Found<Recording>, Refusal> {
        if !folder().is_dir() {
            return Ok(Found::new(Vec::new()));
        }
        let (path, folder) = owner.reached(limits)?;
        let words: Vec<String> = self
            .text
            .map(|text| text.0.to_lowercase())
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let after = self.after.map(|after| after.timestamp());
        let library = Library::read(&library_file()).map_err(failed)?;
        let listed = owner.listed(Some(&folder))?;
        let references = library
            .present()
            .into_iter()
            .filter(|entry| entry.path.parent() == Some(path.as_path()))
            .filter(|entry| after.is_none_or(|after| entry.started > after))
            .filter(|entry| {
                let name = entry.name().to_lowercase();
                words.iter().all(|word| name.contains(word.as_str()))
            })
            .filter_map(|entry| {
                let name = entry.path.file_name()?.to_string_lossy();
                let file = listed.get(name.as_ref())?;
                Some(Ref::new(reference_token(file, FILES)?))
            })
            .collect();
        Ok(Found::new(references))
    }
}

impl Describe<Recording> for Recordings {
    fn describe(
        &self,
        recording: &Ref<Recording>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Recording, Refusal> {
        let entry = self.entry(recording, limits)?;
        self.thing(Ref::new(recording.token()), &entry)
    }
}

pub struct Starting {
    microphone: Option<String>,
    name: Option<String>,
}

impl Perform<Recordings> for StartRecording {
    type Prepared = Starting;
    type Output = Recording;

    fn prepare(self, owner: &Recordings, limits: &Limits) -> Result<Plan<Starting>, Refusal> {
        fs::create_dir_all(folder()).map_err(failed)?;
        owner.reached(limits)?;
        let name = self.name.map(|name| name.0.trim().to_owned());
        if name.as_deref().is_some_and(|name| !usable_name(name)) {
            return Err(Refusal::invalid("name", vec![tr!("a file name")]));
        }
        let (microphones, going) =
            owner.with(|program, _| Ok((program.microphones(), program.going())))?;
        if going.is_some() {
            return Err(Refusal::conflict(tr!("Recorder is recording already")));
        }
        let microphone = match &self.source {
            None => None,
            Some(source) => Some(
                microphones
                    .iter()
                    .find(|microphone| {
                        microphone.description == source.0 || microphone.name == source.0
                    })
                    .ok_or_else(|| {
                        Refusal::invalid(
                            "source",
                            microphones
                                .iter()
                                .map(|it| it.description.clone())
                                .collect(),
                        )
                    })?,
            ),
        };
        let shown = microphone.map_or_else(
            || tr!("the default microphone"),
            |it| it.description.clone(),
        );
        let mut rows = vec![Row::new(RowKind::Text, tr!("Microphone"), shown.clone())];
        if let Some(name) = &name {
            rows.push(Row::new(RowKind::Text, tr!("Name"), name.clone()));
        }
        rows.push(Row::new(
            RowKind::Path,
            tr!("In"),
            folder().to_string_lossy().into_owned(),
        ));
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: tr!("Record sound from {microphone}", microphone = shown),
            rows,
            references: Vec::new(),
            prepared: Starting {
                microphone: microphone.map(|it| it.name.clone()),
                name,
            },
        })
    }

    fn perform(
        starting: Starting,
        owner: &Recordings,
        job: &Job,
    ) -> Result<Done<Recording>, Refusal> {
        let agent = job.agent().map(str::to_owned);
        let entry = owner.with(move |program, cx| {
            program.start_recording(cx, starting.microphone, starting.name, agent)
        })?;
        match owner.reference(&entry) {
            Ok(reference) => owner.thing(reference, &entry).map(Done::new),
            Err(refusal) => {
                let id = entry.id;
                if let Err(unstopped) = owner.with(move |program, cx| program.discard(cx, id)) {
                    tracing::warn!(
                        "cannot take back a recording that cannot be named: {unstopped}"
                    );
                }
                Err(refusal)
            }
        }
    }
}

pub struct Turning {
    recording: Ref<Recording>,
    id: u64,
}

fn turning(
    owner: &Recordings,
    recording: Ref<Recording>,
    limits: &Limits,
    paused: Option<bool>,
) -> Result<(Turning, Entry), Refusal> {
    let entry = owner.entry(&recording, limits)?;
    let going = owner
        .going()?
        .filter(|going| going.id == entry.id)
        .ok_or_else(not_going)?;
    if paused.is_some_and(|paused| paused != going.paused) {
        return Err(Refusal::conflict(match going.paused {
            true => tr!("The recording is paused"),
            false => tr!("The recording is not paused"),
        }));
    }
    Ok((
        Turning {
            recording: Ref::new(recording.token()),
            id: entry.id,
        },
        entry,
    ))
}

fn turn_plan(effect: Effect, summary: String, turning: Turning) -> Plan<Turning> {
    Plan {
        effects: vec![effect],
        rows: vec![Row::new(
            RowKind::Thing,
            tr!("Recording"),
            turning.recording.as_str(),
        )],
        summary,
        references: vec![turning.recording.as_str().to_owned()],
        prepared: turning,
    }
}

impl Perform<Recordings> for StopRecording {
    type Prepared = Turning;
    type Output = Recording;

    fn prepare(self, owner: &Recordings, limits: &Limits) -> Result<Plan<Turning>, Refusal> {
        let (turning, entry) = turning(owner, self.recording, limits, None)?;
        let summary = tr!("Stop recording {name}", name = entry.name());
        Ok(turn_plan(
            effect(limits.agent(), entry.agent.as_deref()),
            summary,
            turning,
        ))
    }

    fn perform(
        turning: Turning,
        owner: &Recordings,
        _job: &Job,
    ) -> Result<Done<Recording>, Refusal> {
        let id = turning.id;
        let entry = owner.with(move |program, cx| program.stop_recording(cx, id))?;
        owner.thing(turning.recording, &entry).map(Done::new)
    }
}

fn pause(
    owner: &Recordings,
    turning: Turning,
    job: &Job,
    paused: bool,
) -> Result<Done<Recording>, Refusal> {
    let recording = Ref::<Recording>::new(turning.recording.token());
    let undo = match paused {
        true => Undo::by(ResumeRecording { recording })?,
        false => Undo::by(PauseRecording { recording })?,
    }
    .touching(&turning.recording, &[STATE]);
    job.keep(undo.clone())?;
    let id = turning.id;
    match owner.with(move |program, cx| program.set_paused(cx, id, paused)) {
        Ok(entry) => owner
            .thing(turning.recording, &entry)
            .map(|thing| Done::undone_by(thing, undo)),
        Err(refusal) => {
            if let Err(unkept) = job.not_done() {
                tracing::warn!("cannot leave out an undo that was not needed: {unkept}");
            }
            Err(refusal)
        }
    }
}

impl Perform<Recordings> for PauseRecording {
    type Prepared = Turning;
    type Output = Recording;

    fn prepare(self, owner: &Recordings, limits: &Limits) -> Result<Plan<Turning>, Refusal> {
        let (turning, entry) = turning(owner, self.recording, limits, Some(false))?;
        let summary = tr!("Pause recording {name}", name = entry.name());
        Ok(turn_plan(Effect::Change, summary, turning))
    }

    fn perform(
        turning: Turning,
        owner: &Recordings,
        job: &Job,
    ) -> Result<Done<Recording>, Refusal> {
        pause(owner, turning, job, true)
    }
}

impl Perform<Recordings> for ResumeRecording {
    type Prepared = Turning;
    type Output = Recording;

    fn prepare(self, owner: &Recordings, limits: &Limits) -> Result<Plan<Turning>, Refusal> {
        let (turning, entry) = turning(owner, self.recording, limits, Some(true))?;
        let summary = tr!("Resume recording {name}", name = entry.name());
        Ok(turn_plan(Effect::Change, summary, turning))
    }

    fn perform(
        turning: Turning,
        owner: &Recordings,
        job: &Job,
    ) -> Result<Done<Recording>, Refusal> {
        pause(owner, turning, job, false)
    }
}

pub struct Exporting {
    file: String,
    within: String,
    into_recordings: bool,
    name: String,
    format: Format,
    begin: Duration,
    end: Option<Duration>,
    limits: Limits,
}

fn format_of(format: ExportFormat) -> Format {
    match format {
        ExportFormat::Opus => Format::Opus,
        ExportFormat::Flac => Format::Flac,
    }
}

impl Perform<Recordings> for CreateExport {
    type Prepared = Exporting;
    type Output = Vec<Ref<File>>;

    fn prepare(self, owner: &Recordings, limits: &Limits) -> Result<Plan<Exporting>, Refusal> {
        let entry = owner.entry(&self.recording, limits)?;
        if limits.agent().is_some() && entry.agent.is_some() {
            return Err(Refusal::new(
                Reason::NotGranted,
                tr!("What an agent recorded cannot be exported by an agent"),
            ));
        }
        if owner.going()?.is_some_and(|going| going.id == entry.id) {
            return Err(Refusal::conflict(tr!("The recording is still going on")));
        }
        let begin = self
            .begin
            .as_ref()
            .map(|begin| duration(begin, "begin"))
            .transpose()?;
        let end = self
            .end
            .as_ref()
            .map(|end| duration(end, "end"))
            .transpose()?;
        let begin = begin.unwrap_or_default();
        if end.is_some_and(|end| end <= begin) || begin >= entry.length && !entry.length.is_zero() {
            return Err(Refusal::invalid(
                "end",
                vec![tr!("after the beginning, within the recording")],
            ));
        }
        let format = format_of(self.format);
        let (within, into_recordings) = match &self.within {
            Some(within) => (within.as_str().to_owned(), false),
            None => (owner.reached(limits)?.1, true),
        };
        let client = Client::passing(&owner.connection, limits)?;
        let (_, caused) = client.open_files(
            &owner.manifests,
            std::slice::from_ref(&within),
            Access::Folder,
        )?;
        let mut effects: Vec<Effect> = caused
            .into_iter()
            .filter(|effect| matches!(effect, Effect::Change | Effect::Send))
            .collect();
        if effects.is_empty() {
            effects.push(Effect::Change);
        }
        let name = match (begin.is_zero(), end) {
            (true, None) => format!("{}.{}", entry.name(), format.extension()),
            _ => format!(
                "{}.{}",
                tr!("{name} (part)", name = entry.name()),
                format.extension()
            ),
        };
        let part = format!(
            "{} – {}",
            bande_intents_media::mpris::clock(begin),
            bande_intents_media::mpris::clock(end.unwrap_or(entry.length))
        );
        Ok(Plan {
            effects,
            summary: tr!("Save {name}", name = name.clone()),
            rows: vec![
                Row::new(RowKind::Thing, tr!("Recording"), self.recording.as_str()),
                Row::new(RowKind::Text, tr!("Part"), part),
                Row::new(RowKind::Text, tr!("Name"), name.clone()),
                Row::new(RowKind::Thing, tr!("In"), within.clone()),
            ],
            references: vec![self.recording.as_str().to_owned(), within.clone()],
            prepared: Exporting {
                file: format!("{FILES}:{}", self.recording.token()),
                within,
                into_recordings,
                name,
                format,
                begin,
                end,
                limits: limits.clone(),
            },
        })
    }

    fn perform(
        exporting: Exporting,
        owner: &Recordings,
        job: &Job,
    ) -> Result<Done<Vec<Ref<File>>>, Refusal> {
        let client = Client::passing(&owner.connection, &exporting.limits)?;
        let (mut opened, _) = Client::new(&owner.connection).open_files(
            &owner.manifests,
            std::slice::from_ref(&exporting.file),
            Access::Read,
        )?;
        let source = opened.pop().ok_or_else(gone)?;
        let (mut folders, _) = client.open_files(
            &owner.manifests,
            std::slice::from_ref(&exporting.within),
            Access::Folder,
        )?;
        let place = folders.pop().ok_or_else(gone)?;
        let here = PathBuf::from(format!("/proc/self/fd/{}", place.file.as_raw_fd()));
        let from = PathBuf::from(format!("/proc/self/fd/{}", source.file.as_raw_fd()));
        let temporary = bande_fs::partial_path(&here);
        let written = fs::File::create_new(&temporary)
            .map_err(failed)
            .and_then(|_| {
                capture::export(
                    &from,
                    &temporary,
                    exporting.format,
                    exporting.begin,
                    exporting.end,
                )
                .map_err(failed)
            })
            .and_then(|length| {
                fs::File::open(&temporary)
                    .and_then(|file| file.sync_all())
                    .map_err(failed)?;
                let written = Written {
                    temporary: temporary
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    name: exporting.name.clone(),
                    replaces: None,
                };
                let references =
                    client.register_files(&owner.manifests, place.file.as_fd(), &[written])?;
                Ok((references, length))
            });
        let (references, length) = match written {
            Ok(written) => written,
            Err(refusal) => {
                let _ = fs::remove_file(&temporary);
                return Err(refusal);
            }
        };
        let reference = references.into_iter().next().ok_or_else(gone)?;
        let file = Ref::<File>::parse(&reference).ok_or_else(gone)?;
        let listed: OwnedValue = Value::from(vec![reference.clone()])
            .try_into()
            .map_err(failed)?;
        let arguments: Dict = HashMap::from([("files".to_owned(), listed)]);
        let undo = Undo::elsewhere("files.trash", &arguments).touching(&file, &[PLACE, CONTENT]);
        job.keep(undo.clone())?;
        if exporting.into_recordings {
            let format = exporting.format;
            let listed = Client::new(&owner.connection)
                .open_files(
                    &owner.manifests,
                    std::slice::from_ref(&reference),
                    Access::Read,
                )
                .and_then(|(mut opened, _)| opened.pop().ok_or_else(gone))
                .and_then(|opened| {
                    let path = folder().join(opened.name);
                    owner.with(move |program, cx| {
                        program.add_copy(cx, path, format, length);
                        Ok(())
                    })
                });
            if let Err(refusal) = listed {
                tracing::warn!("cannot list the copy among the recordings: {refusal}");
            }
        }
        Ok(Done::undone_by(vec![file], undo))
    }
}

pub fn owner(main_loop: &MainLoop<Recorder>) -> Owner {
    let main_loop = main_loop.clone();
    Owner::new(INFO.id, PROGRAM).with(
        Domain::new(move |connection| Ok(Recordings::open(connection, &main_loop)))
            .find::<FindRecordings>()
            .get::<GetRecording, Recording>()
            .perform::<StartRecording>()
            .perform::<StopRecording>()
            .perform::<PauseRecording>()
            .perform::<ResumeRecording>()
            .perform::<CreateExport>(),
    )
}
