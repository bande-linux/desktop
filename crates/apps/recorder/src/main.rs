mod intents;

use std::fs;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, WindowId};
use bande_app_menu::Entry as Item;
use bande_audio::Audio;
use bande_inbox::{Inbox, Outbox};
use bande_intents::{Owner, Refusal};
use bande_intents_media::mpris::clock;
use bande_l10n::{text, tr};
use bande_notify::Urgency;
use bande_notify::client::{self, Request, Signal};
use bande_recorder::capture::{self, Format, Reader, Recording};
use bande_recorder::library::{
    Entry, Library, folder, free_path, library_file, recording_name, usable_name,
};
use bande_recorder::view::{Action, Editing, Going, Panel, Row, Shown, parse_time};
use bande_toolkit::Appearance;
use jiff::Timestamp;
use zbus::blocking::Connection;

use crate::intents::Microphone;

const APP_ID: &str = "org.bande.Recorder";
const WINDOW_SIZE: (u32, u32) = (560, 600);
const SHOWN_EVERY: Duration = Duration::from_millis(100);
const HIDDEN_EVERY: Duration = Duration::from_secs(1);
const AUDIO_PATIENCE: Duration = Duration::from_millis(500);
const SHOW: &str = "show-recorder";
const RECORD: &str = "record";
const PAUSE: &str = "pause";
const MARK: &str = "mark";
const OPEN: &str = "default";
const STOP: &str = "stop";

static INFO: Info = Info {
    id: APP_ID,
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Recorder"),
    keys: Keys::Standard,
    settings: None,
};

enum Notice {
    Shown(u32),
    Invoked(u32, String),
    Closed(u32),
}

struct Active {
    id: u64,
    recording: Recording,
}

pub struct Recorder {
    file: PathBuf,
    library: Library,
    unreadable: bool,
    main: Option<WindowId>,
    parked: Option<Panel>,
    audio: Option<Audio>,
    noise: bool,
    active: Option<Active>,
    editing: Option<Editing>,
    problem: Option<String>,
    notices: Inbox<Notice>,
    notice: Option<u32>,
    dismissed: bool,
    measured: Inbox<(u64, Result<Duration, capture::Error>)>,
    trimmed: Inbox<(PathBuf, Format, Result<Duration, capture::Error>)>,
    trimming: usize,
    next: Option<Instant>,
}

fn listen(outbox: Outbox<Notice>) {
    let spawned = std::thread::Builder::new()
        .name("notices".to_owned())
        .spawn(move || {
            let listened = Connection::session().and_then(|session| {
                client::listen(&session, |signal| match signal {
                    Signal::ActionInvoked(id, key) => outbox.send(Notice::Invoked(id, key)),
                    Signal::Closed(id) => outbox.send(Notice::Closed(id)),
                    Signal::ActivationToken(..) => true,
                })
            });
            if let Err(error) = listened {
                tracing::warn!("cannot follow Recorder's notifications: {error}");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot follow Recorder's notifications: {error}");
    }
}

fn in_background(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
    {
        tracing::warn!("cannot start the {name} thread: {error}");
    }
}

fn unavailable(error: impl std::fmt::Display) -> Refusal {
    Refusal::unavailable(error.to_string())
}

fn not_going() -> Refusal {
    Refusal::conflict(tr!("This recording is not going on"))
}

fn detail(entry: &Entry) -> String {
    let started = entry.started.to_zoned(bande_datetime::local_zone());
    let mut detail = format!(
        "{} · {} · {}",
        started.strftime("%Y-%m-%d %H:%M"),
        clock(entry.length),
        entry.format.title()
    );
    if !entry.marks.is_empty() {
        let marks: Vec<String> = entry.marks.iter().map(|mark| clock(*mark)).collect();
        detail.push_str(" · ");
        detail.push_str(&tr!("marks {marks}", marks = marks.join(", ")));
    }
    if entry.agent.is_some() {
        detail.push_str(" · ");
        detail.push_str(&tr!("started by an agent"));
    }
    detail
}

fn notify(session: &Connection) -> zbus::Result<u32> {
    let (name, summary, body, stop) = (
        tr!("Recorder"),
        tr!("Recorder is recording"),
        tr!("Recording goes on while Recorder’s window is closed."),
        tr!("Stop"),
    );
    client::notify(
        session,
        &Request {
            app_name: &name,
            replaces_id: 0,
            app_icon: APP_ID,
            summary: &summary,
            body: &body,
            actions: &[(OPEN, ""), (STOP, &stop)],
            urgency: Urgency::Critical,
            sound: None,
            desktop_entry: Some(APP_ID),
        },
    )
}

impl Recorder {
    fn save(&mut self) {
        if self.unreadable {
            return;
        }
        if let Err(error) = self.library.save(&self.file) {
            tracing::warn!("cannot save {}: {error}", self.file.display());
            self.problem = Some(tr!(
                "Recorder could not save its list: {error}",
                error = error.to_string()
            ));
        }
    }

    fn recover(&mut self) {
        let unfinished: Vec<(u64, PathBuf)> = self
            .library
            .recordings
            .iter()
            .filter(|entry| !entry.finished)
            .map(|entry| (entry.id, entry.path.clone()))
            .collect();
        for (id, path) in unfinished {
            let outbox = self.measured.outbox();
            in_background("recovery", move || {
                outbox.send((id, capture::length_of(&path)));
            });
        }
    }

    fn recovered(&mut self, id: u64, length: Result<Duration, capture::Error>) {
        let Some(entry) = self.library.entry_mut(id) else {
            return;
        };
        let empty = fs::metadata(&entry.path).is_ok_and(|metadata| metadata.len() == 0);
        match length {
            Ok(length) => entry.length = length,
            Err(error) => tracing::warn!("cannot measure {}: {error}", entry.path.display()),
        }
        entry.finished = true;
        if empty {
            let _ = fs::remove_file(&entry.path);
        }
        if empty || !entry.path.exists() {
            self.library.recordings.retain(|entry| entry.id != id);
        }
        self.save();
    }

    pub fn microphones(&self) -> Vec<Microphone> {
        self.audio.as_ref().map_or_else(Vec::new, |audio| {
            audio
                .snapshot()
                .inputs
                .into_iter()
                .map(|device| Microphone {
                    name: device.name,
                    description: device.description,
                })
                .collect()
        })
    }

    pub fn going(&self) -> Option<intents::Going> {
        self.active.as_ref().map(|active| intents::Going {
            id: active.id,
            paused: active.recording.paused(),
            length: active.recording.length(),
        })
    }

    pub fn start_recording(
        &mut self,
        cx: &mut Cx<Self>,
        microphone: Option<String>,
        name: Option<String>,
        agent: Option<String>,
    ) -> Result<Entry, Refusal> {
        if self.active.is_some() {
            return Err(Refusal::conflict(tr!("Recorder is recording already")));
        }
        if self.unreadable {
            return Err(unavailable(tr!("Recorder’s list cannot be read")));
        }
        let place = folder();
        fs::create_dir_all(&place).map_err(unavailable)?;
        let started = Timestamp::now();
        let name = name.unwrap_or_else(|| recording_name(started));
        let format = self.library.format;
        let path = free_path(&place, &name, format);
        fs::File::create_new(&path).map_err(unavailable)?;
        let recording = Reader::microphone(microphone.as_deref(), self.noise)
            .and_then(|reader| Recording::start(reader, path.clone(), format));
        let recording = match recording {
            Ok(recording) => recording,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(unavailable(error));
            }
        };
        let entry = Entry {
            id: self.library.new_id(),
            path,
            format,
            started,
            length: Duration::ZERO,
            marks: Vec::new(),
            agent,
            finished: false,
        };
        self.library.recordings.push(entry.clone());
        self.save();
        self.active = Some(Active {
            id: entry.id,
            recording,
        });
        self.problem = None;
        self.next = Some(Instant::now());
        self.settle(cx);
        Ok(entry)
    }

    fn end(&mut self, cx: &mut Cx<Self>) -> Option<Entry> {
        let active = self.active.take()?;
        let last = active.recording.length();
        let outcome = active.recording.finish();
        let entry = self.library.entry_mut(active.id)?;
        entry.finished = true;
        entry.length = match outcome {
            Ok(length) => length,
            Err(error) => {
                tracing::warn!("the recording ended with: {error}");
                self.problem = Some(tr!(
                    "The recording ended early: {error}",
                    error = error.to_string()
                ));
                last
            }
        };
        let entry = entry.clone();
        self.save();
        self.settle(cx);
        Some(entry)
    }

    pub fn stop_recording(&mut self, cx: &mut Cx<Self>, id: u64) -> Result<Entry, Refusal> {
        match self.active.as_ref().is_some_and(|active| active.id == id) {
            true => self.end(cx).ok_or_else(not_going),
            false => Err(not_going()),
        }
    }

    pub fn discard(&mut self, cx: &mut Cx<Self>, id: u64) -> Result<(), Refusal> {
        let entry = self.stop_recording(cx, id)?;
        fs::remove_file(&entry.path).map_err(unavailable)?;
        self.library.recordings.retain(|known| known.id != id);
        self.save();
        self.settle(cx);
        Ok(())
    }

    pub fn set_paused(
        &mut self,
        cx: &mut Cx<Self>,
        id: u64,
        paused: bool,
    ) -> Result<Entry, Refusal> {
        let active = self
            .active
            .as_ref()
            .filter(|active| active.id == id)
            .ok_or_else(not_going)?;
        active.recording.set_paused(paused);
        let entry = self.library.entry(id).cloned().ok_or_else(not_going)?;
        self.settle(cx);
        Ok(entry)
    }

    pub fn add_copy(&mut self, cx: &mut Cx<Self>, path: PathBuf, format: Format, length: Duration) {
        self.library.recordings.push(Entry {
            id: self.library.new_id(),
            path,
            format,
            started: Timestamp::now(),
            length,
            marks: Vec::new(),
            agent: None,
            finished: true,
        });
        self.save();
        self.settle(cx);
    }

    fn mark(&mut self, cx: &mut Cx<Self>) {
        let Some(active) = &self.active else {
            return;
        };
        let at = active.recording.length();
        if let Some(entry) = self.library.entry_mut(active.id) {
            entry.marks.push(at);
        }
        self.save();
        self.settle(cx);
    }

    fn record(&mut self, cx: &mut Cx<Self>) {
        let microphone = self.library.microphone.clone();
        if let Err(refusal) = self.start_recording(cx, microphone, None, None) {
            self.problem = Some(refusal.message);
        }
    }

    fn pause(&mut self, cx: &mut Cx<Self>, paused: bool) {
        if let Some(id) = self.active.as_ref().map(|active| active.id)
            && let Err(refusal) = self.set_paused(cx, id, paused)
        {
            tracing::warn!("cannot pause: {refusal}");
        }
    }

    fn rename(&mut self, id: u64, name: &str) -> Result<(), String> {
        let name = name.trim();
        if !usable_name(name) {
            return Err(tr!(
                "Choose a name without a slash that does not begin with a dot"
            ));
        }
        let entry = self
            .library
            .entry(id)
            .ok_or_else(|| tr!("The recording is gone"))?;
        let extension = entry.format.extension();
        let target = entry.path.with_file_name(format!("{name}.{extension}"));
        if target == entry.path {
            return Ok(());
        }
        bande_xdg::rename_new(&entry.path, &target).map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                tr!("There is already a recording with this name")
            }
            _ => error.to_string(),
        })?;
        if let Some(entry) = self.library.entry_mut(id) {
            entry.path = target;
        }
        self.save();
        Ok(())
    }

    fn trim(&mut self, id: u64, from: &str, to: &str, format: Format) -> Result<(), String> {
        let entry = self
            .library
            .entry(id)
            .cloned()
            .ok_or_else(|| tr!("The recording is gone"))?;
        let time =
            |text: &str| parse_time(text).ok_or_else(|| tr!("Write the times as 1:05 or 1:02:03"));
        let begin = match from.trim() {
            "" => Duration::ZERO,
            text => time(text)?,
        };
        let end = match to.trim() {
            "" => None,
            text if text == clock(entry.length) => None,
            text => Some(time(text)?),
        };
        if end.is_some_and(|end| end <= begin) || begin >= entry.length && !entry.length.is_zero() {
            return Err(tr!(
                "The end must come after the beginning, within the recording"
            ));
        }
        let place = entry.path.parent().map_or_else(folder, Path::to_path_buf);
        let target = free_path(&place, &tr!("{name} (part)", name = entry.name()), format);
        fs::File::create_new(&target).map_err(|error| error.to_string())?;
        let (outbox, into) = (self.trimmed.outbox(), target.clone());
        let spawned = std::thread::Builder::new()
            .name("trim".to_owned())
            .spawn(move || {
                let length = capture::export(&entry.path, &into, format, begin, end);
                outbox.send((into, format, length));
            });
        if let Err(error) = spawned {
            let _ = fs::remove_file(&target);
            return Err(error.to_string());
        }
        self.trimming += 1;
        Ok(())
    }

    fn finish_trim(
        &mut self,
        cx: &mut Cx<Self>,
        path: PathBuf,
        format: Format,
        length: Result<Duration, capture::Error>,
    ) {
        self.trimming = self.trimming.saturating_sub(1);
        match length {
            Ok(length) => self.add_copy(cx, path, format, length),
            Err(error) => {
                let _ = fs::remove_file(&path);
                self.problem = Some(error.to_string());
            }
        }
    }

    fn open_file(&self, cx: &mut Cx<Self>, id: u64) {
        let Some(entry) = self.library.entry(id) else {
            return;
        };
        let token = self
            .main
            .and_then(|main| cx.window(main))
            .and_then(|(window, _)| {
                window
                    .activation_token(APP_ID)
                    .inspect_err(|error| tracing::debug!("no activation token: {error}"))
                    .ok()
            });
        let uri = bande_xdg::file_uri(&entry.path);
        if let Err(error) = bande_xdg::open(&uri, token.as_deref()) {
            tracing::warn!("cannot open {}: {error}", entry.path.display());
        }
    }

    fn reveal(&self, id: u64) {
        if let Some(entry) = self.library.entry(id)
            && let Err(error) = bande_xdg::show_items(&[&entry.path], None)
        {
            tracing::warn!("cannot show {} in Files: {error}", entry.path.display());
        }
    }

    fn save_edit(&mut self, texts: &[String]) {
        let field = |index: usize| texts.get(index).map_or("", String::as_str);
        let saved = match self.editing.clone() {
            Some(Editing::Rename { id, .. }) => self.rename(id, field(0)),
            Some(Editing::Trim { id, format, .. }) => self.trim(id, field(0), field(1), format),
            None => Ok(()),
        };
        match saved {
            Ok(()) => {
                self.editing = None;
                self.problem = None;
            }
            Err(problem) => self.problem = Some(problem),
        }
    }

    fn apply(&mut self, cx: &mut Cx<Self>, action: Action) {
        match action {
            Action::Record => self.record(cx),
            Action::Pause => self.pause(cx, true),
            Action::Resume => self.pause(cx, false),
            Action::Stop => {
                self.end(cx);
            }
            Action::Mark => self.mark(cx),
            Action::Microphone(index) => {
                self.library.microphone = index
                    .checked_sub(1)
                    .and_then(|index| self.microphones().into_iter().nth(index))
                    .map(|microphone| microphone.name);
                self.save();
            }
            Action::Format(format) => {
                self.library.format = format;
                self.save();
            }
            Action::Noise(on) => {
                self.library.noise = on;
                self.noise = on;
                self.save();
            }
            Action::Open(id) => self.open_file(cx, id),
            Action::Reveal(id) => self.reveal(id),
            Action::Rename(id) => {
                self.editing = self.library.entry(id).map(|entry| Editing::Rename {
                    id,
                    name: entry.name(),
                });
            }
            Action::Trim(id) => {
                self.editing = self.library.entry(id).map(|entry| Editing::Trim {
                    id,
                    from: clock(Duration::ZERO),
                    to: clock(entry.length),
                    format: entry.format,
                });
            }
            Action::Choose(format, texts) => {
                if let Some(Editing::Trim { id, .. }) = self.editing {
                    self.editing = Some(Editing::Trim {
                        id,
                        from: texts.first().cloned().unwrap_or_default(),
                        to: texts.get(1).cloned().unwrap_or_default(),
                        format,
                    });
                }
            }
            Action::Save(texts) => self.save_edit(&texts),
            Action::Cancel => self.editing = None,
        }
    }

    fn shown(&self) -> Shown {
        let microphones = self.microphones();
        let mut names = vec![tr!("Default Microphone")];
        names.extend(
            microphones
                .iter()
                .map(|microphone| microphone.description.clone()),
        );
        let microphone = self
            .library
            .microphone
            .as_ref()
            .and_then(|chosen| microphones.iter().position(|it| it.name == *chosen))
            .map_or(0, |index| index + 1);
        let going = match &self.active {
            None => Going::Idle,
            Some(active) if active.recording.paused() => Going::Paused,
            Some(_) => Going::Recording,
        };
        let active = self.active.as_ref().map(|active| active.id);
        Shown {
            microphones: names,
            microphone,
            format: self.library.format,
            noise: capture::can_suppress_noise().then_some(self.noise),
            going,
            marks: active
                .and_then(|id| self.library.entry(id))
                .map_or(0, |entry| entry.marks.len()),
            rows: self
                .library
                .present()
                .into_iter()
                .filter(|entry| Some(entry.id) != active)
                .map(|entry| Row {
                    id: entry.id,
                    name: entry.name(),
                    detail: detail(entry),
                })
                .collect(),
            editing: self.editing.clone(),
            problem: self.problem.clone(),
        }
    }

    fn settle(&mut self, cx: &mut Cx<Self>) {
        let shown = self.shown();
        let (length, level) = self
            .active
            .as_ref()
            .map_or((Duration::ZERO, 0.0), |active| {
                (active.recording.length(), active.recording.take_peak())
            });
        if let Some((window, panel)) = self.main.and_then(|main| cx.window(main)) {
            panel.show(&shown, length, level);
            window.request_redraw();
        } else if let Some(panel) = &mut self.parked {
            panel.show(&shown, length, level);
        }
        self.tell(cx);
        cx.refresh_menus();
    }

    fn tell(&mut self, cx: &Cx<Self>) {
        if self.active.is_none() || self.main.is_some() {
            self.dismissed = false;
        }
        let wanted = self.active.is_some() && self.main.is_none() && !self.dismissed;
        match (wanted, self.notice) {
            (true, None) => {
                let Some(session) = cx.session().cloned() else {
                    return;
                };
                self.notice = Some(0);
                let outbox = self.notices.outbox();
                in_background("notice", move || match notify(&session) {
                    Ok(id) => {
                        outbox.send(Notice::Shown(id));
                    }
                    Err(error) => tracing::warn!("cannot say that Recorder records: {error}"),
                });
            }
            (false, Some(id)) => {
                self.notice = None;
                self.withdraw(cx, id);
            }
            _ => {}
        }
    }

    fn withdraw(&self, cx: &Cx<Self>, id: u32) {
        let Some(session) = cx.session().cloned().filter(|_| id != 0) else {
            return;
        };
        in_background("withdraw", move || {
            if let Err(error) = client::close(&session, id) {
                tracing::debug!("cannot withdraw a notification: {error}");
            }
        });
    }

    fn noticed(&mut self, cx: &mut Cx<Self>, notice: Notice) {
        match notice {
            Notice::Shown(id) => match self.notice {
                Some(0) => self.notice = Some(id),
                _ => self.withdraw(cx, id),
            },
            Notice::Closed(id) if self.notice == Some(id) => {
                self.notice = None;
                self.dismissed = true;
            }
            Notice::Invoked(id, action) if self.notice == Some(id) => match action.as_str() {
                STOP => {
                    self.end(cx);
                }
                _ => self.reopen(cx),
            },
            _ => {}
        }
    }

    fn take_actions(&mut self, cx: &mut Cx<Self>) {
        let actions = self
            .main
            .and_then(|main| cx.window(main))
            .map(|(_, panel)| panel.take_actions())
            .unwrap_or_default();
        for action in actions {
            self.apply(cx, action);
        }
    }
}

impl Program for Recorder {
    type View = Panel;

    fn start(cx: &mut Cx<Self>, _arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let file = library_file();
        let (library, unreadable) = match Library::read(&file) {
            Ok(library) => (library, false),
            Err(error) => {
                tracing::warn!("cannot read {}: {error}", file.display());
                (Library::default(), true)
            }
        };
        let audio = Audio::start()
            .inspect_err(|error| tracing::info!("no microphones to choose from: {error}"))
            .ok()
            .inspect(|audio| {
                if !audio.wait_connected(AUDIO_PATIENCE) {
                    tracing::info!("PipeWire has not answered yet");
                }
            });
        let notices = Inbox::new()?;
        listen(notices.outbox());
        let noise = library.noise && capture::can_suppress_noise();
        let mut recorder = Self {
            file,
            library,
            unreadable,
            main: None,
            parked: Some(Panel::new(Appearance::default())),
            audio,
            noise,
            active: None,
            editing: None,
            problem: unreadable.then(|| {
                tr!("Recorder’s list of recordings cannot be read, so nothing is added to it.")
            }),
            notices,
            notice: None,
            dismissed: false,
            measured: Inbox::new()?,
            trimmed: Inbox::new()?,
            trimming: 0,
            next: None,
        };
        recorder.recover();
        recorder.settle(cx);
        Ok(recorder)
    }

    fn menus(&self, _cx: &Cx<Self>) -> Menus {
        let going = self.going();
        let record = match going {
            Some(_) => text!("Stop Recording"),
            None => text!("Start Recording"),
        };
        let pause = match going {
            Some(going) if going.paused => text!("Resume Recording"),
            _ => text!("Pause Recording"),
        };
        let items = vec![
            Item::item(&record.tr(), RECORD).shortcut("Ctrl+R"),
            Item::item(&pause.tr(), PAUSE)
                .shortcut("Shift+Ctrl+R")
                .enabled(going.is_some()),
            Item::item(&tr!("Add Mark"), MARK)
                .shortcut("Ctrl+M")
                .enabled(going.is_some()),
        ];
        Menus {
            menus: vec![Item::submenu(&tr!("Recording"), items)],
            window: vec![Item::item(&tr!("Recorder"), SHOW)],
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, _window: Option<WindowId>, command: &str) {
        let paused = self.going().map(|going| going.paused);
        match command {
            SHOW => self.reopen(cx),
            RECORD if paused.is_some() => self.apply(cx, Action::Stop),
            RECORD => self.apply(cx, Action::Record),
            PAUSE => self.pause(cx, paused != Some(true)),
            MARK => self.mark(cx),
            _ => {}
        }
        self.settle(cx);
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        if let Some(main) = self.main {
            return cx.raise(main, None);
        }
        let mut panel = self
            .parked
            .take()
            .unwrap_or_else(|| Panel::new(Appearance::default()));
        let opened = cx.open(Kind::Main, &tr!("Recorder"), WINDOW_SIZE, |appearance| {
            bande_app::View::set_appearance(&mut panel, appearance);
            panel
        });
        match opened {
            Ok(main) => self.main = Some(main),
            Err(error) => tracing::warn!("cannot open Recorder: {error}"),
        }
        self.settle(cx);
    }

    fn window_closed(&mut self, cx: &mut Cx<Self>, window: WindowId, panel: Panel) {
        if self.main == Some(window) {
            self.main = None;
            self.parked = Some(panel);
            self.settle(cx);
        }
    }

    fn changed(&mut self, cx: &mut Cx<Self>, _window: WindowId) {
        self.take_actions(cx);
        self.settle(cx);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.notices.fd(), self.measured.fd(), self.trimmed.fd()]
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, index: usize) {
        match index {
            0 => {
                for notice in self.notices.drain() {
                    self.noticed(cx, notice);
                }
            }
            1 => {
                for (id, length) in self.measured.drain() {
                    self.recovered(id, length);
                }
            }
            _ => {
                for (path, format, length) in self.trimmed.drain() {
                    self.finish_trim(cx, path, format, length);
                }
            }
        }
        self.settle(cx);
    }

    fn deadline(&self) -> Option<Instant> {
        self.next
    }

    fn tick(&mut self, cx: &mut Cx<Self>, now: Instant) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.recording.ended())
        {
            self.end(cx);
            self.problem
                .get_or_insert_with(|| tr!("The recording ended because the microphone is gone."));
        }
        self.next = self.active.as_ref().map(|_| {
            now + match self.main {
                Some(_) => SHOWN_EVERY,
                None => HIDDEN_EVERY,
            }
        });
        self.settle(cx);
    }

    fn keeps_running(&self) -> bool {
        self.active.is_some() || self.trimming > 0
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        Some(intents::owner(main_loop))
    }
}

fn main() -> ExitCode {
    bande_app::run::<Recorder>(&INFO)
}
