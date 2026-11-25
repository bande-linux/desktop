use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use crate::backend::Backend;
use crate::brake::Brake;
use crate::disk::Disk;
use crate::model::{
    Digest, Fault, Here, OWN, Result, Stamp, There, ancestors, digest_of, is_usable, is_within,
    join, name, parent, stopping,
};
use crate::names;
use crate::run::Run;
use crate::server::{self, Server, Turn};
use crate::store::{Conflict, Event, Place, Store};

/// What files here were read to contain, as of when.
pub type Digests = HashMap<String, (Stamp, i64, Digest)>;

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

#[derive(Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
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

#[derive(Debug, Default)]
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
    digests: Digests,
}

fn marker_of(disk: &impl Disk) -> Result<String> {
    let mut marker = String::new();
    disk.read(&format!("{OWN}/id"))?
        .take(64)
        .read_to_string(&mut marker)?;
    Ok(marker)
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
        let staged = format!("{OWN}/id-new");
        match self.disk.remove_file(&staged) {
            Ok(()) | Err(Fault::Missing) => {}
            Err(fault) => return Err(fault),
        }
        let mut file = self.disk.create(&staged)?;
        file.write_all(id.as_bytes())?;
        file.finish()?;
        match self.disk.rename(&staged, &marker) {
            Ok(()) => {}
            Err(Fault::Exists) => {
                self.disk.remove_file(&staged)?;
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
                Ok(listed) => listed.items,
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
                if !is_usable(&name) || self.settings.leaves_out(&path) {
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
        let mut report = Report::default();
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
        let mut run = Run::new(
            &self.disk,
            server,
            &self.store,
            &self.settings,
            &mut digests,
            &label,
        )?;
        let ended = run.until_done(look, &|| self.stopped());
        *report = run.report;
        self.digests = digests;
        ended
    }

    /// Does what the person chose when asked whether what is listed in the brake was meant.
    pub fn answer(&self, brake: &Brake, answer: Answer) -> Result<()> {
        if answer == Answer::Continue {
            return self.store.together(|| {
                brake
                    .paths
                    .iter()
                    .try_for_each(|path| self.store.allow(path))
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
                    (_, Place::There) => self.trash_file(path),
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

    fn trash_file(&self, path: &str) -> Result<()> {
        if !matches!(self.disk.look(path)?, Some(Here::File { .. })) {
            return Ok(());
        }
        self.disk.trash(path)?;
        self.disk.flush(parent(path))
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
    pub fn leaves_out(&self, path: &str) -> bool {
        ancestors(path)
            .chain(std::iter::once(path))
            .any(|part| names::left_out(name(part)))
            || self
                .left_out
                .iter()
                .any(|left| left == path || is_within(path, left))
    }
}

pub fn new_id() -> Result<String> {
    let mut bytes = [0; 16];
    let mut filled = 0;
    while filled < bytes.len() {
        filled +=
            rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::empty())?;
    }
    Ok(data_encoding::HEXLOWER.encode(&bytes))
}
