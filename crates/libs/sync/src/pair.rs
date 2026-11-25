use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use crate::backend::{Backend, Meta};
use crate::brake::{self, Brake};
use crate::compare::{Action, Node, Plan, Side, compare, within};
use crate::disk::Disk;
use crate::model::{
    Agreed, DAY, Digest, Fault, Hashing, Here, OWN, Record, Result, SECOND, Stamp, There, Version,
    ancestors, digest_of, is_within, join, name, parent,
};
use crate::names;
use crate::server::{self, Server, Turn};
use crate::store::{Conflict, Event, Place, Stage, Store};

const SETTLE: i64 = 3 * SECOND;
const REREAD: i64 = 30 * DAY;
const PASSES: usize = 12;
const ROOM: usize = 1000;

#[derive(Debug, Clone)]
pub struct Settings {
    /// Tells this computer's names on the server from others': letters and digits only.
    pub computer: String,
    /// Folders and files the person left out.
    pub left_out: Vec<String>,
}

/// Where to look. What is not looked at is taken to be as it was agreed on; everything done is
/// checked again in its place.
#[derive(Debug, Clone, Default)]
pub struct Look {
    /// Only these folders here.
    pub here: Option<BTreeSet<String>>,
    /// Only what is here.
    pub skip_there: bool,
    /// How many files on the server to read again although nothing says they changed.
    pub reread: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    FolderMissing,
    AnotherFolder,
    ServerFolderMissing,
    AnotherServerFolder,
}

#[derive(Debug, PartialEq, Eq)]
pub enum State {
    Done,
    /// The server is away, or another computer has its turn.
    Waiting,
    SignIn,
    Braked(Brake),
    Stopped(Stop),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    /// Some program is writing to it, or did just now.
    Busy,
    Full,
    Name,
    Denied,
    /// A link, a special file or another file system.
    Special,
    Unreadable,
    /// A database in use.
    InUse,
    Failed,
}

#[derive(Debug)]
pub struct Report {
    pub state: State,
    pub up: usize,
    pub down: usize,
    pub removed_here: usize,
    pub removed_there: usize,
    pub moved: usize,
    pub conflicts: usize,
    /// What is left as it is for now, and why.
    pub held: BTreeSet<(String, Held)>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Preview {
    pub here: usize,
    pub there: usize,
    pub up: usize,
    pub down: usize,
    pub same: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    This,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Continue,
    PutBack,
}

pub struct Pair<D: Disk, B: Backend> {
    pub disk: D,
    pub backend: B,
    store: Store,
    settings: Settings,
    label: Box<dyn Fn(i64) -> String + Send>,
    turn: RefCell<Turn>,
    digests: HashMap<String, (Stamp, i64, Digest)>,
}

#[derive(Debug, Clone, Copy)]
struct Seen {
    stamp: Stamp,
    exec: bool,
    at: i64,
    digest: Digest,
}

struct Run<'a, D: Disk, B: Backend> {
    disk: &'a D,
    server: Server<'a, B>,
    store: &'a Store,
    settings: &'a Settings,
    digests: &'a mut HashMap<String, (Stamp, i64, Digest)>,
    label: &'a str,
    records: BTreeMap<String, Record>,
    here: Side,
    there: Side,
    seen_here: HashMap<String, Seen>,
    seen_there: HashMap<String, Version>,
    there_at: i64,
    again: bool,
    report: Report,
}

fn stopping(fault: Fault) -> Result<()> {
    if fault.stops() { Err(fault) } else { Ok(()) }
}

fn marker_of(disk: &impl Disk) -> Result<String> {
    let mut marker = String::new();
    disk.read(&format!("{OWN}/id"))?
        .take(64)
        .read_to_string(&mut marker)?;
    Ok(marker)
}

fn usable(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\0'])
}

impl<D: Disk, B: Backend> Pair<D, B> {
    pub fn new(
        disk: D,
        backend: B,
        store: Store,
        settings: Settings,
        label: Box<dyn Fn(i64) -> String + Send>,
    ) -> Self {
        Self {
            disk,
            backend,
            store,
            settings,
            label,
            turn: RefCell::default(),
            digests: HashMap::new(),
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn is_set_up(&self) -> Result<bool> {
        Ok(self.store.text("root")?.is_some())
    }

    /// Marks both folders as this pair's. `id` is for the server's, if it has none yet.
    pub fn set_up(&self, id: &str) -> Result<()> {
        let id = server::set_up(&self.backend, id)?;
        let root = self.disk.open()?;
        match self.disk.make_folder(OWN) {
            Ok(()) | Err(Fault::Exists) => {}
            Err(fault) => return Err(fault),
        }
        let marker = format!("{OWN}/id");
        match self.disk.create(&marker) {
            Ok(mut file) => {
                file.write_all(id.as_bytes())?;
                file.finish()?;
            }
            Err(Fault::Exists) => {
                if marker_of(&self.disk)? != id {
                    return Err(Fault::Exists);
                }
            }
            Err(fault) => return Err(fault),
        }
        self.disk.flush(OWN)?;
        self.disk.flush("")?;
        self.store.together(|| {
            self.store.set_text("id", &id)?;
            self.store.set_text("root", &root.to_string())
        })
    }

    /// Goes on with the folder that is now in place of the one that was set up, which has its
    /// mark.
    pub fn accept_folder(&self) -> Result<()> {
        let root = self.disk.open()?;
        self.store.set_text("root", &root.to_string())
    }

    fn check_here(&self) -> Result<Option<Stop>> {
        let root = match self.disk.open() {
            Ok(root) => root,
            Err(Fault::Missing | Fault::Gone) => return Ok(Some(Stop::FolderMissing)),
            Err(fault) => return Err(fault),
        };
        let id = self.store.text("id")?.unwrap_or_default();
        match marker_of(&self.disk) {
            Ok(found) if found == id => {}
            Ok(_) | Err(Fault::Missing) => return Ok(Some(Stop::AnotherFolder)),
            Err(fault) => return Err(fault),
        }
        let known = self.store.text("root")?.unwrap_or_default();
        Ok((known != root.to_string()).then_some(Stop::AnotherFolder))
    }

    fn check_there(&self) -> Result<Option<Stop>> {
        let id = self.store.text("id")?;
        Ok(match server::read_id(&self.backend)? {
            None => Some(Stop::ServerFolderMissing),
            found if found == id => None,
            Some(_) => Some(Stop::AnotherServerFolder),
        })
    }

    fn stopped(&self) -> Result<Option<Stop>> {
        match self.check_here()? {
            Some(stop) => Ok(Some(stop)),
            None => self.check_there(),
        }
    }

    /// Counts what the first sync would do, reading no content.
    pub fn preview(&self) -> Result<Preview> {
        self.disk.open()?;
        let mut here = BTreeMap::new();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let items = match self.disk.list(&folder) {
                Ok((items, _)) => items,
                Err(fault) if folder.is_empty() => return Err(fault),
                Err(fault) => {
                    stopping(fault)?;
                    continue;
                }
            };
            for (name, item) in items {
                let path = join(&folder, &name);
                if self.settings.leaves_out(&path) {
                    continue;
                }
                match item {
                    Here::Folder => folders.push(path),
                    Here::File { stamp, .. } => {
                        here.insert(path, stamp.size);
                    }
                    Here::Other => {}
                }
            }
        }
        let mut preview = Preview {
            here: here.len(),
            ..Preview::default()
        };
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            for (name, item) in self.backend.list(&folder)? {
                let path = join(&folder, &name);
                if !usable(&name) || self.settings.leaves_out(&path) {
                    continue;
                }
                match item {
                    There::Folder => folders.push(path),
                    There::File(version) => {
                        preview.there += 1;
                        match here.remove(&path) {
                            Some(size) if size == version.size => preview.same += 1,
                            Some(_) => {
                                preview.up += 1;
                                preview.down += 1;
                            }
                            None => preview.down += 1,
                        }
                    }
                    There::Other => {}
                }
            }
        }
        preview.up += here.len();
        Ok(preview)
    }

    /// Makes both sides the same as far as possible now.
    pub fn run(&mut self, look: &Look) -> Result<Report> {
        let mut report = Report {
            state: State::Done,
            up: 0,
            down: 0,
            removed_here: 0,
            removed_there: 0,
            moved: 0,
            conflicts: 0,
            held: BTreeSet::new(),
        };
        let ended = self.run_into(look, &mut report);
        match ended {
            Ok(()) => Ok(report),
            Err(Fault::Away | Fault::Locked) => {
                report.state = State::Waiting;
                Ok(report)
            }
            Err(Fault::SignIn) => {
                report.state = State::SignIn;
                Ok(report)
            }
            Err(Fault::Gone) => {
                report.state = State::Stopped(Stop::FolderMissing);
                Ok(report)
            }
            Err(fault @ Fault::Store(_)) => Err(fault),
            Err(fault) => {
                tracing::warn!("cannot sync now: {fault}");
                report.state = State::Waiting;
                Ok(report)
            }
        }
    }

    fn run_into(&mut self, look: &Look, report: &mut Report) -> Result<()> {
        if let Some(stop) = self.stopped()? {
            report.state = State::Stopped(stop);
            return Ok(());
        }
        let label = (self.label)(self.disk.now());
        let mut digests = std::mem::take(&mut self.digests);
        let uptime = || self.disk.uptime();
        let server = Server::new(
            &self.backend,
            &self.store,
            &self.settings.computer,
            &label,
            &uptime,
            &self.turn,
        )?;
        let mut run = Run {
            disk: &self.disk,
            server,
            store: &self.store,
            settings: &self.settings,
            digests: &mut digests,
            label: &label,
            records: self.store.records()?,
            here: Side::default(),
            there: Side::default(),
            seen_here: HashMap::new(),
            seen_there: HashMap::new(),
            there_at: 0,
            again: false,
            report: std::mem::replace(
                report,
                Report {
                    state: State::Done,
                    up: 0,
                    down: 0,
                    removed_here: 0,
                    removed_there: 0,
                    moved: 0,
                    conflicts: 0,
                    held: BTreeSet::new(),
                },
            ),
        };
        let ended = run.all(look, &|| self.stopped());
        let released = run.server.release();
        *report = run.report;
        let seen = run.seen_here;
        digests.retain(|path, _| seen.contains_key(path));
        self.digests = digests;
        ended.and(released)
    }

    /// Does what the person chose when asked whether what is listed in the brake was meant.
    pub fn answer(&self, brake: &Brake, answer: Answer) -> Result<()> {
        if answer == Answer::Continue {
            return self.store.together(|| {
                brake.paths.iter().try_for_each(|path| self.store.allow(path))
            });
        }
        if let Some(stop) = self.stopped()? {
            return Err(match stop {
                Stop::FolderMissing | Stop::AnotherFolder => Fault::Gone,
                _ => Fault::Away,
            });
        }
        let label = (self.label)(self.disk.now());
        let uptime = || self.disk.uptime();
        let server = Server::new(
            &self.backend,
            &self.store,
            &self.settings.computer,
            &label,
            &uptime,
            &self.turn,
        )?;
        let put_back = || -> Result<()> {
            for path in &brake.paths {
                let moved = match (brake.kind, brake.side) {
                    (Event::Deleted, _) => Ok(()),
                    (_, Place::There) => self
                        .disk
                        .trash(path)
                        .and_then(|_| self.disk.flush(parent(path))),
                    (_, Place::Here) => server.set_aside_unseen(path),
                };
                match moved {
                    Ok(()) | Err(Fault::Missing) => self.store.forget(path)?,
                    Err(fault) => return Err(fault),
                }
            }
            Ok(())
        };
        let ended = put_back();
        ended.and(server.release())
    }

    pub fn conflicts(&self) -> Result<Vec<Conflict>> {
        self.store.conflicts()
    }

    /// Moves the other of a conflict's two files to Trash, if both are still as they were.
    pub fn resolve(&self, conflict: &Conflict, keep: Keep) -> Result<()> {
        self.disk.open()?;
        let unchanged = |path: &str, digest: &Digest| -> Result<bool> {
            match self.disk.look(path)? {
                Some(Here::File { .. }) => Ok(digest_of(self.disk.read(path)?)?.0 == *digest),
                _ => Ok(false),
            }
        };
        if !unchanged(&conflict.path, &conflict.there)?
            || !unchanged(&conflict.copy, &conflict.here)?
        {
            return Err(Fault::Changed);
        }
        match keep {
            Keep::Other => {
                self.disk.trash(&conflict.path)?;
                self.disk.rename(&conflict.copy, &conflict.path)?;
            }
            Keep::This => {
                self.disk.trash(&conflict.copy)?;
            }
        }
        self.store.end_conflict(conflict.id)
    }
}

impl Settings {
    fn leaves_out(&self, path: &str) -> bool {
        ancestors(path)
            .chain(std::iter::once(path))
            .any(|part| names::left_out(name(part)))
            || self
                .left_out
                .iter()
                .any(|left| left == path || is_within(path, left))
    }
}

impl<D: Disk, B: Backend> Run<'_, D, B> {
    fn all(&mut self, look: &Look, stopped: &dyn Fn() -> Result<Option<Stop>>) -> Result<()> {
        self.forget_left_out()?;
        for path in self.server.recover()? {
            self.forget(&path)?;
        }
        self.recover_here()?;
        self.server.prune()?;
        self.reread(look.reread)?;
        for pass in 0..PASSES {
            self.again = false;
            self.report.held.clear();
            let whole = Look::default();
            let look = if pass == 0 { look } else { &whole };
            self.list_here(look.here.as_ref())?;
            self.list_there(look.skip_there)?;
            if let Some(stop) = stopped()? {
                self.report.state = State::Stopped(stop);
                return Ok(());
            }
            let plan = compare(
                &self.records,
                &self.here,
                &self.there,
                self.server.capabilities.ignores_case,
            );
            let allowed = self.store.allowed()?;
            if let Some(brake) = brake::check(
                &self.planned(&plan, &allowed),
                self.store,
                self.disk.now(),
                self.records.values().filter_map(Record::file).count(),
            )? {
                self.report.state = State::Braked(brake);
                return Ok(());
            }
            self.again |= plan.again;
            let waiting = plan
                .taken
                .iter()
                .map(|(path, _)| (path.clone(), Held::Name))
                .collect::<Vec<_>>();
            let mut blocked: Vec<String> = Vec::new();
            for (path, action) in plan.actions {
                if blocked.iter().any(|above| is_within(&path, above)) {
                    self.again = true;
                    continue;
                }
                let makes = matches!(
                    action,
                    Action::MakeHere | Action::MakeThere | Action::Aside
                );
                let counted = !allowed.contains(&path);
                let before = self.records.contains_key(&path);
                match self.act(&path, action, counted) {
                    Ok(()) => {}
                    Err(fault) if fault.stops() => return Err(fault),
                    Err(fault) => {
                        self.hold(&path, &fault);
                        blocked.push(path.clone());
                    }
                }
                if makes && !before && !self.records.contains_key(&path) {
                    blocked.push(path);
                }
            }
            self.report.held.extend(waiting);
            if !self.again {
                break;
            }
        }
        Ok(())
    }

    fn hold(&mut self, path: &str, fault: &Fault) {
        let why = match fault {
            Fault::Changed | Fault::Missing | Fault::Exists | Fault::NotEmpty => {
                self.again = true;
                return;
            }
            Fault::Busy => Held::Busy,
            Fault::Full => Held::Full,
            Fault::Denied => Held::Denied,
            Fault::Refused => Held::Name,
            Fault::Unsupported => Held::Failed,
            other => {
                tracing::warn!("cannot sync {path}: {other}");
                Held::Failed
            }
        };
        self.report.held.insert((path.to_owned(), why));
    }

    fn agree(&mut self, path: &str, record: Record) -> Result<()> {
        self.store.agree(path, &record)?;
        self.records.insert(path.to_owned(), record);
        Ok(())
    }

    fn settled(&mut self, path: &str, record: Record) -> Result<()> {
        self.store.settled(path, &record)?;
        self.records.insert(path.to_owned(), record);
        Ok(())
    }

    fn moved(&mut self, from: &str, to: &str, record: Record) -> Result<()> {
        self.store.moved(from, to, &record)?;
        self.records.remove(from);
        self.records.insert(to.to_owned(), record);
        Ok(())
    }

    fn forget(&mut self, path: &str) -> Result<()> {
        self.store.forget(path)?;
        self.records.remove(path);
        Ok(())
    }

    fn file(&self, path: &str) -> Option<&Agreed> {
        self.records.get(path).and_then(Record::file)
    }

    fn forget_left_out(&mut self) -> Result<()> {
        let left = self
            .records
            .keys()
            .filter(|path| self.settings.leaves_out(path))
            .cloned()
            .collect::<Vec<_>>();
        left.iter().try_for_each(|path| self.forget(path))
    }

    /// The file's version and content, if no program is at it.
    fn read_here(&self, path: &str) -> Result<Seen> {
        let at = self.disk.now();
        let before = self.disk.look(path)?;
        let Some(Here::File { stamp, exec }) = before else {
            return Err(Fault::Changed);
        };
        if self.disk.written_to(path)? == Some(true) {
            return Err(Fault::Busy);
        }
        let digest = digest_of(self.disk.read(path)?)?.0;
        if self.disk.look(path)? != before {
            return Err(Fault::Busy);
        }
        if self.disk.written_to(path)? == Some(true) {
            return Err(Fault::Busy);
        }
        Ok(Seen {
            stamp,
            exec,
            at,
            digest,
        })
    }

    fn recover_here(&mut self) -> Result<()> {
        for stage in self.store.staged()? {
            let staged = format!("{OWN}/{}", stage.name);
            if self.disk.look(&staged)?.is_some() {
                match self.end_stage(&stage, &staged) {
                    Ok(()) => {}
                    Err(fault) => {
                        stopping(fault)?;
                        self.report.held.insert((stage.path.clone(), Held::Busy));
                        continue;
                    }
                }
            } else {
                match self.note_placed(&stage) {
                    Ok(()) => {}
                    Err(fault) => stopping(fault)?,
                }
            }
            self.store.unstage(&stage.name)?;
        }
        for (path, digest) in self.store.trashing()? {
            if let Some(trashed) = self.disk.last_trashed(&path)? {
                match self.end_trashing(&path, &digest, &trashed) {
                    Ok(_) => {}
                    Err(fault) => {
                        stopping(fault)?;
                        continue;
                    }
                }
            }
            self.store.trashed(&path)?;
        }
        let staged = self
            .store
            .staged()?
            .into_iter()
            .map(|stage| stage.name)
            .collect::<BTreeSet<_>>();
        for (name, _) in self.disk.list(OWN)?.0 {
            if name != "id" && !staged.contains(&name) {
                match self.disk.trash(&format!("{OWN}/{name}")) {
                    Ok(_) => {}
                    Err(fault) => stopping(fault)?,
                }
            }
        }
        Ok(())
    }

    /// If what was fetched is in its place here, both sides had it.
    fn note_placed(&mut self, stage: &Stage) -> Result<()> {
        let Some(fetched) = stage.fetched else {
            return Ok(());
        };
        let seen = match self.read_here(&stage.path) {
            Ok(seen) if seen.digest == fetched => seen,
            Ok(_) | Err(Fault::Changed | Fault::Missing) => return Ok(()),
            Err(fault) => return Err(fault),
        };
        self.disk.flush(parent(&stage.path))?;
        self.agree(
            &stage.path,
            Record::File(Agreed {
                digest: fetched,
                exec: seen.exec,
                stamp: Some(seen.stamp),
                here_at: seen.at,
                version: None,
                there_at: 0,
            }),
        )
    }

    /// What is under the engine's own name is either what was fetched or what it displaced.
    fn end_stage(&mut self, stage: &Stage, staged: &str) -> Result<()> {
        let Some(fetched) = stage.fetched else {
            return self.disk.remove_file(staged);
        };
        let is_file = matches!(self.disk.look(staged)?, Some(Here::File { .. }));
        if is_file && self.disk.written_to(staged)? != Some(true) {
            let seen = self.read_here(staged)?;
            if seen.digest == fetched {
                return self.disk.remove_file(staged);
            }
            if Some(seen.digest) == stage.displaced && !stage.older {
                self.disk.flush(parent(&stage.path))?;
                self.disk.flush(OWN)?;
                self.note_placed(stage)?;
                return self.disk.remove_file(staged);
            }
        }
        self.keep_here(staged, &stage.path, &stage.path, Some(&fetched))
    }

    /// Gives a file or folder here the name of a conflict copy of `path`.
    fn keep_here(
        &mut self,
        from: &str,
        path: &str,
        shown: &str,
        there: Option<&Digest>,
    ) -> Result<()> {
        let mut number = 1;
        let copy = loop {
            let copy = names::conflict_path(path, self.label, number);
            match self.disk.rename(from, &copy) {
                Ok(()) => break copy,
                Err(Fault::Exists) => number += 1,
                Err(Fault::Missing) if self.disk.look(from)?.is_some() => {
                    let path = name(path).to_owned();
                    return self.keep_here(from, &path, shown, there);
                }
                Err(fault) => return Err(fault),
            }
        };
        self.disk.flush(parent(&copy))?;
        if parent(from) != parent(&copy) {
            self.disk.flush(parent(from))?;
        }
        self.report.conflicts += 1;
        self.again = true;
        if let Some(there) = there
            && let Ok(seen) = self.read_here(&copy)
        {
            let at = self.disk.now();
            self.store
                .add_conflict(shown, &copy, &seen.digest, there, at)?;
        }
        Ok(())
    }

    fn reread(&mut self, count: usize) -> Result<()> {
        if count == 0 || self.server.capabilities.conditions {
            return Ok(());
        }
        let now = self.server.look_at_clock()?;
        for path in self.store.read_longest_ago(now - REREAD, count)? {
            let digest = match self.server.digest(&path) {
                Ok((digest, _)) => digest,
                Err(fault) => {
                    stopping(fault)?;
                    continue;
                }
            };
            self.store.was_read(&path, now)?;
            if let Some(Record::File(agreed)) = self.records.get(&path)
                && agreed.digest != digest
            {
                let agreed = Agreed {
                    version: None,
                    ..agreed.clone()
                };
                self.agree(&path, Record::File(agreed))?;
            }
        }
        Ok(())
    }

    fn list_here(&mut self, only: Option<&BTreeSet<String>>) -> Result<()> {
        self.here = Side::default();
        self.seen_here.clear();
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            if only.is_some_and(|only| !only.contains(&folder)) && self.carry_here(&folder, &mut folders)
            {
                continue;
            }
            let (items, unnameable) = match self.disk.list(&folder) {
                Ok(items) => items,
                Err(fault) if folder.is_empty() || fault.stops() => return Err(fault),
                Err(fault) => {
                    let why = match fault {
                        Fault::Missing => {
                            self.again = true;
                            None
                        }
                        Fault::Changed => Some(Held::Special),
                        _ => Some(Held::Unreadable),
                    };
                    if let Some(why) = why {
                        self.report.held.insert((folder.clone(), why));
                    }
                    self.here.unknown.insert(folder);
                    continue;
                }
            };
            if folder.is_empty() && !items.iter().any(|(name, _)| name == OWN) {
                return Err(Fault::Gone);
            }
            for name in unnameable {
                self.report.held.insert((join(&folder, &name), Held::Name));
            }
            let in_use = self.in_use_here(&folder, &items)?;
            for (name, item) in items {
                let path = join(&folder, &name);
                if self.settings.leaves_out(&path) {
                    continue;
                }
                if in_use.contains(&name) {
                    self.leave_here(path, Held::InUse);
                    continue;
                }
                if !self.server.backend.holds(&name) && !self.records.contains_key(&path) {
                    self.leave_here(path, Held::Name);
                    continue;
                }
                match item {
                    Here::Folder => {
                        self.here.items.insert(path.clone(), Node::Folder);
                        folders.push(path);
                    }
                    Here::Other => self.leave_here(path, Held::Special),
                    Here::File { stamp, exec } => self.see_here(path, stamp, exec)?,
                }
            }
        }
        Ok(())
    }

    fn leave_here(&mut self, path: String, why: Held) {
        self.report.held.insert((path.clone(), why));
        self.here.unknown.insert(path);
    }

    /// A folder that is not looked at is as it was agreed on. `false` if that cannot be said.
    fn carry_here(&mut self, folder: &str, folders: &mut Vec<String>) -> bool {
        if !folder.is_empty() && self.records.get(folder) != Some(&Record::Folder) {
            return false;
        }
        let mut files = Vec::new();
        let mut below = Vec::new();
        let records: Vec<_> = if folder.is_empty() {
            self.records.iter().collect()
        } else {
            within(&self.records, folder).collect()
        };
        for (path, record) in records {
            if parent(path) != folder {
                continue;
            }
            match record {
                Record::Folder => below.push(path.clone()),
                Record::File(agreed) => match agreed.stamp {
                    Some(stamp) if stamp.changed.saturating_add(SETTLE) < agreed.here_at => {
                        files.push((
                            path.clone(),
                            Seen {
                                stamp,
                                exec: agreed.exec,
                                at: agreed.here_at,
                                digest: agreed.digest,
                            },
                        ));
                    }
                    _ => return false,
                },
            }
        }
        for (path, seen) in files {
            self.note_here(path, seen, true);
        }
        for path in below {
            self.here.items.insert(path.clone(), Node::Folder);
            folders.push(path);
        }
        true
    }

    fn note_here(&mut self, path: String, seen: Seen, agreed: bool) {
        self.here.items.insert(
            path.clone(),
            Node::File {
                agreed,
                digest: Some(seen.digest),
                id: None,
            },
        );
        self.seen_here.insert(path, seen);
    }

    fn in_use_here(&self, folder: &str, items: &[(String, Here)]) -> Result<BTreeSet<String>> {
        let names = items
            .iter()
            .filter(|(_, item)| matches!(item, Here::File { .. }))
            .map(|(name, _)| name.as_str())
            .collect::<BTreeSet<_>>();
        let mut in_use = BTreeSet::new();
        for name in &names {
            let Some(base) = names::companion_of(name).filter(|base| names.contains(base)) else {
                continue;
            };
            let mut start = Vec::new();
            let read = self
                .disk
                .read(&join(folder, base))
                .and_then(|file| Ok(file.take(16).read_to_end(&mut start)?));
            match read {
                Ok(_) if !names::is_database(&start) => {}
                Ok(_) => {
                    in_use.insert(base.to_owned());
                    in_use.insert((*name).to_owned());
                }
                Err(fault) => {
                    stopping(fault)?;
                    in_use.insert(base.to_owned());
                    in_use.insert((*name).to_owned());
                }
            }
        }
        Ok(in_use)
    }

    fn see_here(&mut self, path: String, stamp: Stamp, exec: bool) -> Result<()> {
        let keeps_exec = self.server.capabilities.exec;
        let known = self.file(&path).cloned();
        if let Some(known) = &known
            && known.stamp == Some(stamp)
            && stamp.changed.saturating_add(SETTLE) < known.here_at
        {
            let seen = Seen {
                stamp,
                exec,
                at: known.here_at,
                digest: known.digest,
            };
            self.note_here(path, seen, !keeps_exec || exec == known.exec);
            return Ok(());
        }
        let now = self.disk.now();
        if (now - stamp.changed).abs() <= SETTLE {
            self.leave_here(path, Held::Busy);
            return Ok(());
        }
        let cached = self
            .digests
            .get(&path)
            .filter(|(seen, at, _)| *seen == stamp && stamp.changed.saturating_add(SETTLE) < *at)
            .copied();
        let seen = match cached {
            Some((_, at, digest)) => Seen {
                stamp,
                exec,
                at,
                digest,
            },
            None => match self.read_here(&path) {
                Ok(seen) => seen,
                Err(fault) if fault.stops() => return Err(fault),
                Err(Fault::Busy | Fault::Missing | Fault::Changed) => {
                    self.leave_here(path, Held::Busy);
                    return Ok(());
                }
                Err(_) => {
                    self.leave_here(path, Held::Unreadable);
                    return Ok(());
                }
            },
        };
        self.digests
            .insert(path.clone(), (seen.stamp, seen.at, seen.digest));
        let mut agreed = false;
        if let Some(known) = known
            && known.digest == seen.digest
            && (!keeps_exec || seen.exec == known.exec)
        {
            agreed = true;
            match self.flush_file(&path) {
                Ok(()) => {
                    let known = Agreed {
                        stamp: Some(seen.stamp),
                        here_at: seen.at,
                        ..known
                    };
                    self.agree(&path, Record::File(known))?;
                }
                Err(fault) => stopping(fault)?,
            }
        }
        self.note_here(path, seen, agreed);
        Ok(())
    }

    fn flush_file(&self, path: &str) -> Result<()> {
        self.disk.flush(path)?;
        self.disk.flush(parent(path))
    }

    fn list_there(&mut self, skip: bool) -> Result<()> {
        self.there = Side::default();
        self.seen_there.clear();
        self.there_at = self.server.look_at_clock()?;
        if skip {
            let records = self.records.clone();
            for (path, record) in records {
                match record {
                    Record::Folder => {
                        self.there.items.insert(path, Node::Folder);
                    }
                    Record::File(Agreed {
                        version: Some(version),
                        ..
                    }) => self.note_there(path, version, true),
                    Record::File(_) => {
                        self.there.unknown.insert(path);
                        self.again = true;
                    }
                }
            }
            return Ok(());
        }
        let mut folders = vec![String::new()];
        while let Some(folder) = folders.pop() {
            let items = match self.server.backend.list(&folder) {
                Ok(items) => items,
                Err(Fault::Missing) if folder.is_empty() => return Err(Fault::Away),
                Err(fault) if folder.is_empty() || fault.stops() => return Err(fault),
                Err(fault) => {
                    if matches!(fault, Fault::Missing) {
                        self.again = true;
                    } else {
                        self.report
                            .held
                            .insert((folder.clone(), Held::Unreadable));
                    }
                    self.there.unknown.insert(folder);
                    continue;
                }
            };
            if folder.is_empty() && !items.iter().any(|(name, _)| name == OWN) {
                return Err(Fault::Away);
            }
            let names = items
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<BTreeSet<_>>();
            let mut in_use = BTreeSet::new();
            for name in &names {
                if let Some(base) = names::companion_of(name).filter(|base| names.contains(base))
                    && !self.records.contains_key(&join(&folder, name))
                    && !self.here.items.contains_key(&join(&folder, name))
                {
                    in_use.extend([(*name).to_owned(), base.to_owned()]);
                }
            }
            for (name, item) in items {
                let path = join(&folder, &name);
                if !usable(&name) || self.settings.leaves_out(&path) {
                    continue;
                }
                if in_use.contains(&name) {
                    self.leave_there(path, Held::InUse);
                    continue;
                }
                match item {
                    There::Folder => {
                        self.there.items.insert(path.clone(), Node::Folder);
                        folders.push(path);
                    }
                    There::Other => self.leave_there(path, Held::Special),
                    There::File(version) => self.see_there(path, version)?,
                }
            }
        }
        Ok(())
    }

    fn leave_there(&mut self, path: String, why: Held) {
        self.report.held.insert((path.clone(), why));
        self.there.unknown.insert(path);
    }

    fn note_there(&mut self, path: String, version: Version, agreed: bool) {
        self.there.items.insert(
            path.clone(),
            Node::File {
                agreed,
                digest: None,
                id: version.id.clone(),
            },
        );
        self.seen_there.insert(path, version);
    }

    fn see_there(&mut self, path: String, version: Version) -> Result<()> {
        let capabilities = self.server.capabilities;
        let Some(known) = self.file(&path).cloned() else {
            self.note_there(path, version, false);
            return Ok(());
        };
        let same = known
            .version
            .as_ref()
            .is_some_and(|known| capabilities.same(known, &version));
        if !same || capabilities.certain(&version, known.there_at) {
            self.note_there(path, version, same);
            return Ok(());
        }
        match self.server.digest(&path) {
            Ok((digest, version)) if digest == known.digest => {
                let known = Agreed {
                    version: Some(version.clone()),
                    there_at: self.there_at,
                    ..known
                };
                self.agree(&path, Record::File(known))?;
                self.note_there(path, version, true);
            }
            Ok((_, version)) => {
                let known = Agreed {
                    version: None,
                    ..known
                };
                self.agree(&path, Record::File(known))?;
                self.note_there(path, version, false);
            }
            Err(fault) if fault.stops() => return Err(fault),
            Err(_) => {
                self.there.unknown.insert(path);
                self.again = true;
            }
        }
        Ok(())
    }

    fn reverts_here(&self, path: &str) -> bool {
        self.seen_here.get(path).is_some_and(|seen| {
            self.file(path)
                .and_then(|agreed| agreed.stamp)
                .is_none_or(|stamp| seen.stamp.modified < stamp.modified)
        })
    }

    fn reverts_there(&self, path: &str, version: &Version) -> bool {
        self.file(path)
            .and_then(|agreed| agreed.version.as_ref())
            .is_none_or(|known| version.modified < known.modified)
    }

    fn planned(&self, plan: &Plan, allowed: &BTreeSet<String>) -> Vec<(Place, Event, String)> {
        let mut planned = Vec::new();
        for (path, action) in &plan.actions {
            if allowed.contains(path) {
                continue;
            }
            let Some(agreed) = self.file(path) else {
                continue;
            };
            match action {
                Action::RemoveHere => planned.push((Place::Here, Event::Deleted, path.clone())),
                Action::RemoveThere => planned.push((Place::There, Event::Deleted, path.clone())),
                Action::Upload if self.there.items.contains_key(path) => {
                    planned.push((Place::There, Event::Replaced, path.clone()));
                    if agreed.stamp.is_some() && self.reverts_here(path) {
                        planned.push((Place::There, Event::Reverted, path.clone()));
                    }
                }
                Action::Take if self.here.items.contains_key(path) => {
                    let Some((known, version)) =
                        agreed.version.as_ref().zip(self.seen_there.get(path))
                    else {
                        continue;
                    };
                    if known.size != version.size || known.modified != version.modified {
                        planned.push((Place::Here, Event::Replaced, path.clone()));
                        if version.modified < known.modified {
                            planned.push((Place::Here, Event::Reverted, path.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
        planned
    }

    fn happened(&self, side: Place, kind: Event, counted: bool) -> Result<()> {
        if counted {
            self.store.happened(self.disk.now(), side, kind)?;
        }
        Ok(())
    }

    fn act(&mut self, path: &str, action: Action, counted: bool) -> Result<()> {
        match action {
            Action::Agree => self.settled(path, Record::Folder),
            Action::Forget => {
                self.again = true;
                self.forget(path)
            }
            Action::Aside => {
                self.forget(path)?;
                self.keep_here(path, path, path, None)
            }
            Action::MakeHere => {
                self.disk.make_folder(path)?;
                self.disk.flush(parent(path))?;
                self.settled(path, Record::Folder)
            }
            Action::MakeThere => {
                self.disk.flush(parent(path))?;
                self.server.backend.make_folder(path)?;
                self.settled(path, Record::Folder)
            }
            Action::MoveHere(to) => self.move_here(path, &to),
            Action::MoveThere(to) => self.move_there(path, &to),
            Action::RemoveHere => self.remove_here(path, counted),
            Action::RemoveThere => self.remove_there(path, counted),
            Action::RemoveFolderHere => self.remove_folder(path, |run, path| {
                if run.server.look(path)? == Some(There::Folder) {
                    return Err(Fault::Changed);
                }
                match run.disk.remove_folder(path) {
                    Ok(()) => {
                        run.disk.flush(parent(path))?;
                        Ok(true)
                    }
                    Err(Fault::NotEmpty) => Ok(false),
                    Err(fault) => Err(fault),
                }
            }),
            Action::RemoveFolderThere => {
                self.remove_folder(path, |run, path| {
                    if run.disk.look(path)? == Some(Here::Folder) {
                        return Err(Fault::Changed);
                    }
                    run.server.remove_folder(path)
                })
            }
            Action::Upload => self.upload(path, counted),
            Action::Take => self.take(path, counted),
        }
    }

    fn remove_folder(
        &mut self,
        path: &str,
        remove: impl Fn(&Self, &str) -> Result<bool>,
    ) -> Result<()> {
        if within(&self.records, path).next().is_some() {
            return Ok(());
        }
        if !remove(self, path)? {
            self.again = true;
        }
        self.forget(path)
    }

    fn seen(&self, path: &str) -> Result<Seen> {
        let seen = *self.seen_here.get(path).ok_or(Fault::Changed)?;
        match self.disk.look(path)? {
            Some(Here::File { stamp, exec }) if stamp == seen.stamp && exec == seen.exec => {}
            _ => return Err(Fault::Changed),
        }
        if self.disk.written_to(path)? == Some(true) {
            return Err(Fault::Busy);
        }
        Ok(seen)
    }

    fn move_here(&mut self, from: &str, to: &str) -> Result<()> {
        let seen = self.seen(from)?;
        let Some(agreed) = self.file(from).cloned() else {
            return Err(Fault::Changed);
        };
        let version = self.seen_there.get(to).cloned();
        let same = agreed
            .version
            .as_ref()
            .zip(version.as_ref())
            .is_some_and(|(one, other)| self.server.capabilities.same(one, other));
        if !same {
            return self.take(to, false);
        }
        self.gone_there(from)?;
        self.disk.rename(from, to)?;
        self.disk.flush(parent(to))?;
        self.disk.flush(parent(from))?;
        let stamp = match self.disk.look(to)? {
            Some(Here::File { stamp, .. }) if stamp.same_but_for_rename(&seen.stamp) => Some(stamp),
            _ => None,
        };
        let moved = Record::File(Agreed {
            stamp,
            here_at: self.disk.now(),
            version,
            ..agreed
        });
        self.report.moved += 1;
        self.moved(from, to, moved)
    }

    fn move_there(&mut self, from: &str, to: &str) -> Result<()> {
        let seen = self.seen(to)?;
        let Some(agreed) = self.file(from).cloned() else {
            return Err(Fault::Changed);
        };
        self.gone_here(from)?;
        self.flush_file(to)?;
        match self.disk.flush(parent(from)) {
            Ok(()) | Err(Fault::Missing) => {}
            Err(fault) => return Err(fault),
        }
        if !self.server.rename(from, to, &agreed)? {
            return Err(Fault::Changed);
        }
        let moved = Record::File(Agreed {
            stamp: Some(seen.stamp),
            here_at: seen.at,
            exec: agreed.exec,
            ..agreed
        });
        self.report.moved += 1;
        self.moved(from, to, moved)
    }

    /// A listing made while names change can miss one.
    fn gone_here(&self, path: &str) -> Result<()> {
        match self.disk.look(path)? {
            None | Some(Here::Folder) => Ok(()),
            Some(_) => Err(Fault::Changed),
        }
    }

    fn gone_there(&self, path: &str) -> Result<()> {
        let item = self.server.look(path)?;
        match item {
            None | Some(There::Folder) => Ok(()),
            Some(_) => Err(Fault::Changed),
        }
    }

    fn remove_here(&mut self, path: &str, counted: bool) -> Result<()> {
        let seen = self.seen(path)?;
        self.gone_there(path)?;
        if !self.trash_here(path, &seen.digest)? {
            self.again = true;
            return Ok(());
        }
        self.report.removed_here += 1;
        self.happened(Place::Here, Event::Deleted, counted)?;
        self.forget(path)
    }

    /// Moves a file to Trash, and back if it was not what was seen.
    fn trash_here(&mut self, path: &str, digest: &Digest) -> Result<bool> {
        self.store.trash(path, digest)?;
        let trashed = match self.disk.trash(path) {
            Ok(trashed) => trashed,
            Err(fault) => {
                if !fault.stops() {
                    self.store.trashed(path)?;
                }
                return Err(fault);
            }
        };
        let known = self.end_trashing(path, digest, &trashed)?;
        self.store.trashed(path)?;
        Ok(known)
    }

    fn end_trashing(&mut self, path: &str, digest: &Digest, trashed: &D::Trashed) -> Result<bool> {
        let known = self.disk.trashed_written_to(trashed)? != Some(true)
            && digest_of(self.disk.read_trashed(trashed)?)?.0 == *digest;
        if !known {
            self.restore(path, trashed)?;
        }
        match self.disk.flush(parent(path)) {
            Ok(()) | Err(Fault::Missing) => Ok(known),
            Err(fault) => Err(fault),
        }
    }

    fn restore(&self, path: &str, trashed: &D::Trashed) -> Result<()> {
        let mut to = path.to_owned();
        let mut number = 1;
        loop {
            match self.disk.restore(trashed, &to) {
                Ok(()) => return Ok(()),
                Err(Fault::Exists) => {
                    to = names::conflict_path(path, self.label, number);
                    number += 1;
                }
                Err(Fault::Missing) if !parent(path).is_empty() => {
                    return self.restore(name(path), trashed);
                }
                Err(fault) => return Err(fault),
            }
        }
    }

    fn remove_there(&mut self, path: &str, counted: bool) -> Result<()> {
        let Some(agreed) = self.file(path).cloned() else {
            return Err(Fault::Changed);
        };
        self.gone_here(path)?;
        if !self.server.remove(path, &agreed)? {
            self.again = true;
            return Ok(());
        }
        self.report.removed_there += 1;
        self.happened(Place::There, Event::Deleted, counted)?;
        self.forget(path)
    }

    fn upload(&mut self, path: &str, counted: bool) -> Result<()> {
        let seen = self.seen(path)?;
        let replaces = match self.there.items.get(path) {
            Some(_) => Some(self.file(path).cloned().ok_or(Fault::Changed)?),
            None => None,
        };
        self.flush_file(path)?;
        let reverts = replaces.is_some()
            && (seen.stamp.size == 0
                || self.reverts_here(path)
                || self.store.is_old(&seen.digest)?);
        if let Some(agreed) = &replaces
            && reverts
            && self.server.capabilities.conditions
        {
            if !self.server.set_aside(path, agreed)? {
                return Err(Fault::Changed);
            }
            let agreed = Agreed {
                version: None,
                ..agreed.clone()
            };
            self.agree(path, Record::File(agreed))?;
            self.put(path, None, seen)?;
        } else {
            self.put(path, replaces.as_ref(), seen)?;
        }
        if replaces.is_some() {
            self.happened(Place::There, Event::Replaced, counted)?;
            if reverts {
                self.happened(Place::There, Event::Reverted, counted)?;
            }
        }
        Ok(())
    }

    fn put(&mut self, path: &str, replaces: Option<&Agreed>, seen: Seen) -> Result<()> {
        self.store.intend(path, &seen.digest)?;
        let meta = Meta {
            size: seen.stamp.size,
            modified: seen.stamp.modified,
            exec: seen.exec,
        };
        let mut room = 0;
        let (sent, version) = loop {
            let source = self.disk.read(path)?;
            match self.server.put(path, replaces, source, meta) {
                Err(Fault::Full) if room < ROOM && self.server.make_room()? => room += 1,
                other => break other?,
            }
        };
        self.report.up += 1;
        let unchanged = sent == seen.digest
            && self.disk.look(path)?
                == Some(Here::File {
                    stamp: seen.stamp,
                    exec: seen.exec,
                });
        self.again |= !unchanged || version.is_none();
        let agreed = Record::File(Agreed {
            digest: sent,
            exec: seen.exec,
            stamp: unchanged.then_some(seen.stamp),
            here_at: seen.at,
            version,
            there_at: self.there_at,
        });
        self.settled(path, agreed)
    }

    /// Fetches what is there under the engine's own name here.
    fn fetch(&self, path: &str, stage: &mut Stage, staged: &str) -> Result<Version> {
        let file = self.disk.create(staged)?;
        let mut sink = Hashing::new(file);
        let version = self.server.backend.read(path, &mut sink)?;
        let (file, digest, size) = sink.finish();
        if size != version.size {
            return Err(Fault::Changed);
        }
        file.finish()?;
        stage.fetched = Some(digest);
        Ok(version)
    }

    fn take(&mut self, path: &str, counted: bool) -> Result<()> {
        let number = self.store.next_number()?;
        let mut stage = Stage {
            name: format!("{}-{number}", self.settings.computer),
            path: path.to_owned(),
            fetched: None,
            displaced: None,
            older: false,
        };
        let staged = format!("{OWN}/{}", stage.name);
        self.store.stage(&stage)?;
        let version = match self.fetch(path, &mut stage, &staged) {
            Ok(version) => version,
            Err(fault) if fault.stops() => return Err(fault),
            Err(fault) => {
                match self.disk.remove_file(&staged) {
                    Ok(()) | Err(Fault::Missing) => {}
                    Err(fault) => return Err(fault),
                }
                self.store.unstage(&stage.name)?;
                return Err(fault);
            }
        };
        self.store.stage(&stage)?;
        let ended = self.decide(path, &mut stage, &staged, version, counted);
        if let Err(fault) = ended {
            if !fault.stops() {
                self.drop_stage(&stage, &staged)?;
            }
            return Err(fault);
        }
        self.store.unstage(&stage.name)
    }

    fn drop_stage(&mut self, stage: &Stage, staged: &str) -> Result<()> {
        if self.disk.look(staged)?.is_some() {
            match self.end_stage(stage, staged) {
                Ok(()) => {}
                Err(fault) if fault.stops() => return Err(fault),
                Err(_) => return Ok(()),
            }
        }
        self.store.unstage(&stage.name)
    }

    fn decide(
        &mut self,
        path: &str,
        stage: &mut Stage,
        staged: &str,
        version: Version,
        counted: bool,
    ) -> Result<()> {
        let fetched = stage.fetched.ok_or(Fault::Changed)?;
        let keeps_exec = self.server.capabilities.exec;
        let record = self.file(path).cloned();
        let seen = match self.here.items.get(path) {
            Some(_) => Some(self.seen(path)?),
            None => None,
        };
        let agrees_exec = |exec: bool| !keeps_exec || version.exec.is_none_or(|there| there == exec);
        let intended = self.store.intended(path)?;
        let agreed_at = |stamp: Option<Seen>, exec: bool| Agreed {
            digest: fetched,
            exec,
            stamp: stamp.map(|seen| seen.stamp),
            here_at: stamp.map_or(0, |seen| seen.at),
            version: Some(version.clone()),
            there_at: self.there_at,
        };

        if let Some(seen) = seen
            && seen.digest == fetched
            && agrees_exec(seen.exec)
        {
            self.flush_file(path)?;
            self.disk.remove_file(staged)?;
            let agreed = agreed_at(Some(seen), seen.exec);
            return self.settled(path, Record::File(agreed));
        }
        let touched = record
            .as_ref()
            .filter(|record| record.digest == fetched && agrees_exec(record.exec));
        if let Some(record) = touched {
            self.again = true;
            self.disk.remove_file(staged)?;
            let agreed = Agreed {
                version: Some(version.clone()),
                there_at: self.there_at,
                ..record.clone()
            };
            return self.agree(path, Record::File(agreed));
        }
        let cut_off = match seen {
            Some(seen) if intended.contains(&seen.digest) && version.size < seen.stamp.size => {
                let (start, _) = digest_of(self.disk.read(path)?.take(version.size))?;
                start == fetched
            }
            _ => false,
        };
        if intended.contains(&fetched) || cut_off {
            self.again = true;
            self.disk.remove_file(staged)?;
            let exec = version.exec.unwrap_or(seen.is_some_and(|seen| seen.exec));
            let agreed = agreed_at(None, exec);
            return self.agree(path, Record::File(agreed));
        }

        let same_here = match (&record, seen) {
            (Some(record), Some(seen)) => seen.digest == record.digest,
            _ => false,
        };
        let like = seen.is_some().then_some(path);
        let exec = if keeps_exec { version.exec } else { None };
        self.disk.dress(staged, like, version.modified, exec)?;
        let Some(Here::File { stamp: placed, .. }) = self.disk.look(staged)? else {
            return Err(Fault::Changed);
        };
        match seen {
            None => self.place(staged, path)?,
            Some(seen) if same_here || seen.digest == fetched => {
                let older = same_here
                    && (version.size == 0
                        || self.reverts_there(path, &version)
                        || self.store.is_old(&fetched)?);
                self.replace(stage, staged, path, &seen, older)?;
                self.happened(Place::Here, Event::Replaced, counted)?;
                if older && record.is_some_and(|record| record.version.is_some()) {
                    self.happened(Place::Here, Event::Reverted, counted)?;
                }
            }
            Some(seen) => {
                if self.has_copy(path, &seen.digest, &fetched)? {
                    if !self.trash_here(path, &seen.digest)? {
                        return Err(Fault::Changed);
                    }
                } else {
                    self.keep_here(path, path, path, Some(&fetched))?;
                }
                self.place(staged, path)?;
            }
        }
        self.disk.flush(parent(path))?;
        let (stamp, exec) = match self.disk.look(path)? {
            Some(Here::File { stamp, exec }) if stamp.same_but_for_rename(&placed) => {
                (Some(stamp), exec)
            }
            _ => (None, exec.unwrap_or(false)),
        };
        self.report.down += 1;
        let agreed = Agreed {
            digest: fetched,
            exec,
            stamp,
            here_at: self.disk.now(),
            version: Some(version),
            there_at: self.there_at,
        };
        self.settled(path, Record::File(agreed))
    }

    fn has_copy(&self, path: &str, here: &Digest, there: &Digest) -> Result<bool> {
        for conflict in self.store.conflicts()? {
            if conflict.path == path && conflict.here == *here && conflict.there == *there {
                match self.read_here(&conflict.copy) {
                    Ok(seen) if seen.digest == *here => return Ok(true),
                    Ok(_) => {}
                    Err(fault) => stopping(fault)?,
                }
            }
        }
        Ok(false)
    }

    fn place(&self, staged: &str, path: &str) -> Result<()> {
        self.disk.rename(staged, path)?;
        self.disk.flush(parent(path))
    }

    fn replace(
        &mut self,
        stage: &mut Stage,
        staged: &str,
        path: &str,
        seen: &Seen,
        older: bool,
    ) -> Result<()> {
        let watched = self.disk.written_to(path)? == Some(false);
        if older || !watched || !self.disk.exchanges() {
            if !self.trash_here(path, &seen.digest)? {
                return Err(Fault::Changed);
            }
            return self.place(staged, path);
        }
        stage.displaced = Some(seen.digest);
        self.store.stage(stage)?;
        self.seen(path)?;
        self.disk.exchange(staged, path)?;
        self.end_stage(stage, staged)
    }
}

pub fn new_id() -> Result<String> {
    let mut bytes = [0; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        filled += rustix::rand::getrandom(
            &mut bytes[filled..],
            rustix::rand::GetRandomFlags::empty(),
        )?;
    }
    Ok(data_encoding::HEXLOWER.encode(&bytes))
}
