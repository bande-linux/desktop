use std::cell::{Cell, RefCell};
use std::io::{self, Read, Write};

use crate::backend::{Backend, Capabilities, Condition, Meta};
use crate::model::{
    Agreed, DAY, Digest, Fault, Hashing, OWN, Result, SECOND, There, Version, ancestors, is_within,
    join, name, own, parent, stopping,
};
use crate::names;
use crate::store::{Store, Taking};

const FOLDERS: [&str; 3] = ["new", "replaced", "deleted"];
const KEPT: i64 = 30 * DAY;
pub const LATE: i64 = DAY;
const STALE_LOCK: i64 = 180 * SECOND;
const RENEW: i64 = 20 * SECOND;
const ID_LENGTH: usize = 32;

#[derive(Debug, Default)]
pub struct Turn {
    seen: Option<(Vec<String>, i64)>,
}

#[derive(Debug)]
struct Held {
    token: String,
    renewed: i64,
}

#[derive(Debug, Default)]
pub struct Recovered {
    pub removed: Vec<String>,
    pub stuck: Vec<String>,
}

struct Start(Vec<u8>);

impl Write for Start {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(names::DATABASE.len() - self.0.len());
        if count == 0 && !bytes.is_empty() {
            return Err(io::Error::other("the start is enough"));
        }
        self.0.extend_from_slice(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Kept {
    since: i64,
    name: String,
    path: String,
    digest: Option<Digest>,
    item: There,
}

pub struct Server<'a, B: Backend> {
    pub backend: &'a B,
    pub capabilities: Capabilities,
    store: &'a Store,
    computer: &'a str,
    label: &'a str,
    uptime: &'a dyn Fn() -> i64,
    turn: &'a RefCell<Turn>,
    held: RefCell<Option<Held>>,
    now: Cell<i64>,
}

fn lock() -> String {
    format!("{OWN}/lock")
}

fn computer_of(token: &str) -> &str {
    token
        .split_once('-')
        .map_or(token, |(computer, _)| computer)
}

pub fn read_id(backend: &impl Backend) -> Result<Option<String>> {
    let mut id = Vec::new();
    match backend.read(&format!("{OWN}/id"), &mut id) {
        Ok(_) => {}
        Err(Fault::Missing) => return Ok(None),
        Err(fault) => return Err(fault),
    }
    match String::from_utf8(id) {
        Ok(id) if id.len() == ID_LENGTH => Ok(Some(id)),
        _ => Err(Fault::Away),
    }
}

pub fn set_up(backend: &impl Backend, id: &str) -> Result<String> {
    make_folders(backend)?;
    if let Some(known) = read_id(backend)? {
        return Ok(known);
    }
    let path = format!("{OWN}/id");
    let meta = Meta {
        size: id.len() as u64,
        modified: backend.now()?,
        exec: false,
    };
    let made = if backend.capabilities().conditions {
        backend
            .write(&path, &mut id.as_bytes(), meta, Condition::New)
            .map(drop)
    } else {
        let temporary = own("new", &format!("id-{id}"));
        match backend.write(&temporary, &mut id.as_bytes(), meta, Condition::New) {
            Ok(_) | Err(Fault::Exists) => {}
            Err(fault) => return Err(fault),
        }
        let renamed = backend.rename(&temporary, &path, false);
        if matches!(renamed, Err(Fault::Exists)) {
            remove_own(backend, &temporary)?;
        }
        renamed
    };
    match made {
        Ok(()) | Err(Fault::Exists) => {}
        Err(fault) => return Err(fault),
    }
    read_id(backend)?.ok_or(Fault::Away)
}

fn remove_own(backend: &impl Backend, path: &str) -> Result<()> {
    match backend.remove(path) {
        Ok(()) | Err(Fault::Missing) => Ok(()),
        Err(fault) => Err(fault),
    }
}

fn make_folders(backend: &impl Backend) -> Result<()> {
    let folders =
        std::iter::once(OWN.to_owned()).chain(FOLDERS.map(|name| format!("{OWN}/{name}")));
    for folder in folders {
        match backend.make_folder(&folder) {
            Ok(()) | Err(Fault::Exists) => {}
            Err(fault) => return Err(fault),
        }
    }
    Ok(())
}

impl<'a, B: Backend> Server<'a, B> {
    pub fn new(
        backend: &'a B,
        store: &'a Store,
        computer: &'a str,
        label: &'a str,
        uptime: &'a dyn Fn() -> i64,
        turn: &'a RefCell<Turn>,
    ) -> Result<Self> {
        Ok(Self {
            capabilities: backend.capabilities(),
            now: Cell::new(backend.now()?),
            backend,
            store,
            computer,
            label,
            uptime,
            turn,
            held: RefCell::new(None),
        })
    }

    pub fn look_at_clock(&self) -> Result<i64> {
        self.now.set(self.backend.now()?);
        Ok(self.now.get())
    }

    fn own_name(&self, folder: &str, path: &str) -> Result<String> {
        let number = self.store.next_number()?;
        let name = names::kept_name(self.computer, self.now.get(), number, path);
        Ok(own(folder, &name))
    }

    fn lock_names(&self, folder: &str) -> Result<Option<Vec<String>>> {
        match self.backend.list(folder) {
            Ok(items) => {
                let mut names = items.into_iter().map(|(name, _)| name).collect::<Vec<_>>();
                names.sort();
                Ok(Some(names))
            }
            Err(Fault::Missing) => Ok(None),
            Err(fault) => Err(fault),
        }
    }

    fn take_lock(&self) -> Result<Held> {
        let lock = lock();
        for _ in 0..3 {
            match self.backend.make_folder(&lock) {
                Ok(()) => {
                    let number = self.store.next_number()?;
                    let token = format!("{}-{number}", self.computer);
                    let path = join(&lock, &token);
                    let meta = Meta {
                        size: 0,
                        modified: self.now.get(),
                        exec: false,
                    };
                    let began = (self.uptime)();
                    match self
                        .backend
                        .write(&path, &mut io::empty(), meta, Condition::New)
                    {
                        Ok(_) => {}
                        Err(fault) => {
                            if let Err(cleared) = self.clear_lock(&lock, &[token]) {
                                tracing::warn!("cannot clean up the lock: {cleared}");
                            }
                            return Err(fault);
                        }
                    }
                    if self.lock_names(&lock)?.as_deref() != Some(std::slice::from_ref(&token)) {
                        if let Err(cleared) = self.clear_lock(&lock, &[token]) {
                            tracing::warn!("cannot clean up the lock: {cleared}");
                        }
                        return Err(Fault::Locked);
                    }
                    self.turn.borrow_mut().seen = None;
                    return Ok(Held {
                        token,
                        renewed: began,
                    });
                }
                Err(Fault::Exists) => {}
                Err(fault) => return Err(fault),
            }
            let Some(names) = self.lock_names(&lock)? else {
                continue;
            };
            let now = (self.uptime)();
            let left_behind =
                !names.is_empty() && names.iter().all(|name| computer_of(name) == self.computer);
            let stale = match &self.turn.borrow().seen {
                _ if left_behind => true,
                Some((seen, since)) => *seen == names && now - since > STALE_LOCK,
                None => false,
            };
            if !stale {
                let mut turn = self.turn.borrow_mut();
                if turn.seen.as_ref().is_none_or(|(seen, _)| *seen != names) {
                    turn.seen = Some((names, now));
                }
                return Err(Fault::Locked);
            }
            self.end_turns_of(&names)?;
            self.break_lock(&names)?;
        }
        Err(Fault::Locked)
    }

    fn break_lock(&self, expected: &[String]) -> Result<()> {
        let aside = self.own_name("new", "lock")?;
        match self.backend.rename(&lock(), &aside, false) {
            Ok(()) => {}
            Err(Fault::Missing | Fault::Exists) => return Ok(()),
            Err(fault) => return Err(fault),
        }
        self.turn.borrow_mut().seen = None;
        let names = self.lock_names(&aside)?.unwrap_or_default();
        if names != expected {
            match self.backend.rename(&aside, &lock(), false) {
                Ok(()) | Err(Fault::Exists) => {}
                Err(fault) => return Err(fault),
            }
            return Err(Fault::Locked);
        }
        self.clear_lock(&aside, &names)
    }

    fn end_turns_of(&self, names: &[String]) -> Result<()> {
        for name in names {
            let computer = computer_of(name);
            if computer != self.computer {
                self.clear_temporaries(computer)?;
            }
        }
        Ok(())
    }

    fn clear_lock(&self, folder: &str, names: &[String]) -> Result<()> {
        for name in names {
            match self.backend.remove(&join(folder, name)) {
                Ok(()) | Err(Fault::Missing) => {}
                Err(fault) => return Err(fault),
            }
        }
        match self.backend.remove_folder(folder) {
            Ok(()) | Err(Fault::Missing | Fault::NotEmpty) => Ok(()),
            Err(fault) => Err(fault),
        }
    }

    fn hold(&self) -> Result<()> {
        let now = (self.uptime)();
        let is_late = self
            .held
            .borrow()
            .as_ref()
            .is_some_and(|mine| now - mine.renewed > STALE_LOCK / 2);
        if is_late {
            self.release()?;
        }
        self.keep_hold()
    }

    fn keep_hold(&self) -> Result<()> {
        if self.capabilities.conditions {
            return Ok(());
        }
        let mut held = self.held.borrow_mut();
        let now = (self.uptime)();
        match held.as_mut() {
            None => *held = Some(self.take_lock()?),
            Some(mine) if now - mine.renewed > RENEW => {
                if now - mine.renewed > STALE_LOCK / 2 {
                    *held = None;
                    return Err(Fault::Locked);
                }
                let number = self.store.next_number()?;
                let token = format!("{}-{number}", self.computer);
                let renewed =
                    self.backend
                        .rename(&join(&lock(), &mine.token), &join(&lock(), &token), false);
                match renewed {
                    Ok(()) => {
                        *mine = Held {
                            token,
                            renewed: now,
                        };
                        let names = self.lock_names(&lock())?;
                        if names.as_deref() != Some(std::slice::from_ref(&mine.token)) {
                            let token = mine.token.clone();
                            *held = None;
                            if let Err(cleared) = self.clear_lock(&lock(), &[token]) {
                                tracing::warn!("cannot clean up the lock: {cleared}");
                            }
                            return Err(Fault::Locked);
                        }
                    }
                    Err(Fault::Missing) => {
                        *held = None;
                        return Err(Fault::Locked);
                    }
                    Err(fault) => return Err(fault),
                }
            }
            Some(_) => {}
        }
        Ok(())
    }

    pub fn release(&self) -> Result<()> {
        let Some(mine) = self.held.borrow_mut().take() else {
            return Ok(());
        };
        let names = [mine.token];
        if self.lock_names(&lock())?.as_deref() != Some(&names) {
            return Ok(());
        }
        match self.break_lock(&names) {
            Ok(()) | Err(Fault::Locked) => Ok(()),
            Err(fault) => Err(fault),
        }
    }

    fn retry_without_folders<T>(&self, ask: impl Fn() -> Result<T>) -> Result<T> {
        match ask() {
            Err(Fault::Missing) => {
                make_folders(self.backend)?;
                ask()
            }
            other => other,
        }
    }

    pub fn look(&self, path: &str) -> Result<Option<There>> {
        let item = self.backend.stat(path)?;
        if item.is_none() || !self.capabilities.ignores_case {
            return Ok(item);
        }
        let mut found = None;
        for part in ancestors(path).chain(std::iter::once(path)) {
            let items = match self.backend.list(parent(part)) {
                Ok(items) => items,
                Err(Fault::Missing) => return Ok(None),
                Err(fault) => return Err(fault),
            };
            found = items
                .into_iter()
                .find(|(known, _)| known == name(part))
                .map(|(_, item)| item);
            if found.is_none() {
                return Ok(None);
            }
        }
        Ok(found)
    }

    pub fn is_ours(&self) -> Result<()> {
        match self.backend.stat(&format!("{OWN}/id"))? {
            Some(There::File(_)) => Ok(()),
            _ => Err(Fault::Away),
        }
    }

    pub fn digest(&self, path: &str) -> Result<(Digest, Version)> {
        let mut sink = Hashing::new(std::io::sink());
        let version = self.backend.read(path, &mut sink)?;
        Ok((sink.finish().1, version))
    }

    pub fn is_database(&self, path: &str) -> Result<bool> {
        let mut start = Start(Vec::new());
        let read = self.backend.read(path, &mut start);
        if start.0.len() == names::DATABASE.len() {
            return Ok(start.0 == names::DATABASE);
        }
        read.map(|_| false)
    }

    fn is_known(&self, path: &str, agreed: &Agreed) -> Result<bool> {
        let version = match self.backend.stat(path)? {
            Some(There::File(version)) => version,
            Some(_) => return Ok(false),
            None => return Err(Fault::Missing),
        };
        let same = agreed.version.as_ref().is_some_and(|known| {
            self.capabilities.same(known, &version)
                && self.capabilities.certain(&version, agreed.there_at)
        });
        Ok(same || self.digest(path)?.0 == agreed.digest)
    }

    fn is_empty_folder(&self, path: &str) -> Result<bool> {
        Ok(self.backend.stat(path)? == Some(There::Folder) && self.backend.list(path)?.is_empty())
    }

    fn rename_to_free(&self, from: &str, path: &str) -> Result<String> {
        match self.backend.rename(from, path, false) {
            Ok(()) => return Ok(path.to_owned()),
            Err(Fault::Exists) => {}
            Err(fault) => return Err(fault),
        }
        for number in 1.. {
            let free = names::conflict_path(path, self.label, number);
            match self.backend.rename(from, &free, false) {
                Ok(()) => return Ok(free),
                Err(Fault::Exists) => {}
                Err(fault) => return Err(fault),
            }
        }
        Err(Fault::Exists)
    }

    fn make_parents(&self, path: &str) -> Result<()> {
        for above in ancestors(path) {
            match self.backend.make_folder(above) {
                Ok(()) | Err(Fault::Exists) => {}
                Err(Fault::Missing) => return Ok(()),
                Err(fault) => return Err(fault),
            }
        }
        Ok(())
    }

    fn put_back(&self, name: &str, path: &str) -> Result<()> {
        let mut tried = self.rename_to_free(name, path);
        if matches!(tried, Err(Fault::Missing)) && self.backend.stat(name)?.is_some() {
            self.make_parents(path)?;
            tried = self.rename_to_free(name, path);
            if matches!(tried, Err(Fault::Missing)) {
                tried = self.rename_to_free(name, crate::model::name(path));
            }
        }
        match tried {
            Ok(_) | Err(Fault::Missing) => Ok(()),
            Err(fault) => Err(fault),
        }
    }

    fn put_back_folder(&self, name: &str, path: &str) -> Result<()> {
        let target = self.backend.stat(path)?;
        if target != Some(There::Folder) || self.backend.stat(name)? != Some(There::Folder) {
            return self.put_back(name, path);
        }
        for (child, item) in self.backend.list(name)? {
            let from = join(name, &child);
            let to = join(path, &child);
            match item {
                There::Folder => self.put_back_folder(&from, &to)?,
                _ => self.put_back(&from, &to)?,
            }
        }
        match self.backend.list(name) {
            Ok(items) if items.is_empty() => self.backend.remove_folder(name),
            Ok(_) | Err(Fault::Missing) => Ok(()),
            Err(fault) => Err(fault),
        }
    }

    fn end_taking(&self, taking: &Taking, known: bool) -> Result<bool> {
        let mut done = known;
        match (&taking.target, taking.digest) {
            (Some(target), _) if known => match self.backend.rename(&taking.name, target, false) {
                Ok(()) => {}
                Err(Fault::Exists | Fault::Missing) => {
                    done = false;
                    self.put_back(&taking.name, &taking.path)?;
                }
                Err(fault) => return Err(fault),
            },
            (_, Some(_)) if !known => self.put_back(&taking.name, &taking.path)?,
            (_, None) if !known => self.put_back_folder(&taking.name, &taking.path)?,
            _ => {}
        }
        if done && taking.target.is_none() {
            self.keep(taking)?;
        } else {
            self.store.taken(&taking.name)?;
        }
        Ok(done)
    }

    fn keep(&self, taking: &Taking) -> Result<()> {
        let certain = self.capabilities.conditions;
        self.store
            .keep(taking, taking.digest.as_ref().filter(|_| !certain))
    }

    fn take_away(
        &self,
        path: &str,
        agreed: Option<&Agreed>,
        folder: &str,
        target: Option<&str>,
    ) -> Result<Option<String>> {
        self.hold()?;
        let name = self.own_name(folder, path)?;
        let taking = Taking {
            name: name.clone(),
            path: path.to_owned(),
            target: target.map(str::to_owned),
            digest: agreed.map(|agreed| agreed.digest),
            missed: None,
        };
        self.store.take(&taking)?;
        let moved = self.retry_without_folders(|| self.backend.rename(path, &name, false));
        match moved {
            Ok(()) => {}
            Err(fault) => {
                if !fault.stops() {
                    self.store.taken(&name)?;
                }
                return Err(match fault {
                    Fault::Missing => Fault::Changed,
                    fault => fault,
                });
            }
        }
        let known = match agreed {
            Some(agreed) => self.is_known(&name, agreed)?,
            None => self.is_empty_folder(&name)?,
        };
        Ok(self.end_taking(&taking, known)?.then_some(name))
    }

    /// Puts back what was set aside for a write that did not happen.
    pub fn bring_back(&self, kept: &str, path: &str) -> Result<()> {
        self.put_back(kept, path)?;
        self.store.dropped(kept)
    }

    pub fn recover(&self) -> Result<Recovered> {
        let mut recovered = Recovered::default();
        let mut over = Vec::new();
        for taking in self.store.taking()? {
            let path = taking.path.clone();
            match self.recover_taking(taking, &mut over) {
                Ok(true) => recovered.removed.push(path),
                Ok(false) => {}
                Err(fault) => {
                    tracing::warn!("cannot finish what was done to {path}: {fault}");
                    stopping(fault)?;
                    recovered.stuck.push(path);
                }
            }
        }
        if !over.is_empty() && read_id(self.backend)? == self.store.text("id")? {
            over.iter().try_for_each(|name| self.store.taken(name))?;
        }
        if self.store.text("uploading")?.as_deref() == Some("1") {
            self.clear_temporaries(self.computer)?;
            self.store.set_text("uploading", "0")?;
        }
        Ok(recovered)
    }

    fn recover_taking(&self, taking: Taking, over: &mut Vec<String>) -> Result<bool> {
        let item = match self.backend.stat(&taking.name) {
            Ok(item) => item,
            Err(Fault::Missing) => None,
            Err(fault) => return Err(fault),
        };
        let Some(item) = item else {
            let now = self.now.get();
            match taking.missed {
                Some(missed) if now - missed > LATE => over.push(taking.name),
                Some(_) => {}
                None => self.store.take(&Taking {
                    missed: Some(now),
                    ..taking
                })?,
            }
            return Ok(false);
        };
        self.hold()?;
        let known = match (taking.digest, item) {
            (Some(digest), There::File(_)) => self.digest(&taking.name)?.0 == digest,
            (None, There::Folder) => self.backend.list(&taking.name)?.is_empty(),
            _ => false,
        };
        let replacing = is_within(&taking.name, &format!("{OWN}/replaced"));
        if replacing && !known && self.is_still_there(&taking.name, &taking.path)? {
            self.keep_as_it_is(&taking.name, &taking.path)?;
            return Ok(false);
        }
        let gone =
            taking.digest.is_some() && (!replacing || self.backend.stat(&taking.path)?.is_none());
        Ok(self.end_taking(&taking, known)? && gone)
    }

    fn names_of(&self, computer: &str, folder: &str) -> Result<Vec<(i64, String, There)>> {
        let folder = format!("{OWN}/{folder}");
        let items = match self.backend.list(&folder) {
            Ok(items) => items,
            Err(Fault::Missing) => return Ok(Vec::new()),
            Err(fault) => return Err(fault),
        };
        Ok(items
            .into_iter()
            .filter_map(|(name, item)| {
                let since = names::kept_since(&name, computer)?;
                Some((since, join(&folder, &name), item))
            })
            .collect())
    }

    fn clear_temporaries(&self, computer: &str) -> Result<()> {
        for (_, path, item) in self.names_of(computer, "new")? {
            match item {
                There::Folder => {
                    let names = self.lock_names(&path)?.unwrap_or_default();
                    self.clear_lock(&path, &names)?;
                }
                _ => match self.backend.remove(&path) {
                    Ok(()) | Err(Fault::Missing) => {}
                    Err(fault) => return Err(fault),
                },
            }
        }
        Ok(())
    }

    fn kept(&self) -> Result<Vec<Kept>> {
        let mut seen = self.store.kept()?;
        let mut items = self.names_of(self.computer, "deleted")?;
        items.extend(self.names_of(self.computer, "replaced")?);
        let mut kept = items
            .into_iter()
            .filter_map(|(since, name, item)| {
                let (path, digest) = seen.remove(&name)?;
                Some(Kept {
                    since,
                    name,
                    path,
                    digest,
                    item,
                })
            })
            .collect::<Vec<_>>();
        kept.sort_by_key(|kept| kept.since);
        Ok(kept)
    }

    fn drop_kept(&self, kept: &Kept) -> Result<bool> {
        if let Some(digest) = kept.digest
            && matches!(kept.item, There::File(_))
            && self.digest(&kept.name)?.0 != digest
        {
            self.put_back(&kept.name, &kept.path)?;
            self.store.dropped(&kept.name)?;
            return Ok(false);
        }
        let dropped = match kept.item {
            There::Folder if self.backend.list(&kept.name)?.is_empty() => {
                self.backend.remove_folder(&kept.name)
            }
            There::File(_) => self.backend.remove(&kept.name),
            _ => return Ok(false),
        };
        match dropped {
            Ok(()) | Err(Fault::Missing) => {
                self.store.dropped(&kept.name)?;
                Ok(true)
            }
            Err(Fault::NotEmpty) => Ok(false),
            Err(fault) => Err(fault),
        }
    }

    fn try_drop(&self, kept: &Kept) -> Result<bool> {
        self.drop_kept(kept).or_else(|fault| {
            tracing::warn!("cannot remove {}: {fault}", kept.name);
            stopping(fault)?;
            Ok(false)
        })
    }

    pub fn prune(&self) -> Result<()> {
        let now = self.now.get();
        let pruned = self.store.text("pruned")?;
        let pruned = pruned.and_then(|at| at.parse::<i64>().ok());
        if pruned.is_some_and(|at| (0..DAY).contains(&(now - at))) {
            return Ok(());
        }
        for kept in self.kept()? {
            if now - kept.since > KEPT {
                self.try_drop(&kept)?;
            }
        }
        self.store.prune()?;
        self.store.set_text("pruned", &now.to_string())
    }

    pub fn make_room(&self) -> Result<bool> {
        for kept in self.kept()? {
            if matches!(kept.item, There::File(_)) && self.try_drop(&kept)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub fn put(
        &self,
        path: &str,
        replaces: Option<&Agreed>,
        source: Box<dyn Read + '_>,
        meta: Meta,
    ) -> Result<(Digest, Option<Version>)> {
        if self.capabilities.conditions {
            self.put_with_condition(path, replaces, source, meta)
        } else {
            self.put_in_turn(path, replaces, source, meta)
        }
    }

    fn put_with_condition(
        &self,
        path: &str,
        replaces: Option<&Agreed>,
        source: Box<dyn Read + '_>,
        meta: Meta,
    ) -> Result<(Digest, Option<Version>)> {
        let condition = match replaces.map(|agreed| agreed.version.as_ref()) {
            None => Condition::New,
            Some(Some(version)) => Condition::Known(version),
            Some(None) => return Err(Fault::Changed),
        };
        let mut source = Hashing::new(source);
        let answered = match self.backend.write(path, &mut source, meta, condition) {
            Ok(version) => version,
            Err(Fault::Exists | Fault::Missing) => return Err(Fault::Changed),
            Err(fault) => return Err(fault),
        };
        let sent = source.finish().1;
        if answered
            .as_ref()
            .is_some_and(|version| version.tag.is_some())
        {
            return Ok((sent, answered));
        }
        let seen = match self.digest(path) {
            Ok((digest, version)) => (digest == sent).then_some(version),
            Err(Fault::Missing | Fault::Changed) => None,
            Err(fault) => return Err(fault),
        };
        Ok((sent, seen))
    }

    fn put_in_turn(
        &self,
        path: &str,
        replaces: Option<&Agreed>,
        source: Box<dyn Read + '_>,
        meta: Meta,
    ) -> Result<(Digest, Option<Version>)> {
        if self.store.text("uploading")?.as_deref() != Some("1") {
            self.store.set_text("uploading", "1")?;
        }
        let temporary = self.own_name("new", path)?;
        let mut source = Hashing::new(source);
        match self
            .backend
            .write(&temporary, &mut source, meta, Condition::New)
        {
            Ok(_) => {}
            Err(Fault::Missing) => {
                make_folders(self.backend)?;
                return Err(Fault::Changed);
            }
            Err(fault) => {
                if !fault.stops() {
                    remove_own(self.backend, &temporary)?;
                }
                return Err(fault);
            }
        }
        let (_, sent, size) = source.finish();
        self.hold()?;
        let version = match self.backend.stat(&temporary)? {
            Some(There::File(version)) if version.size == size && size == meta.size => version,
            _ => {
                remove_own(self.backend, &temporary)?;
                return Err(Fault::Changed);
            }
        };
        let placed = match replaces {
            None => self.backend.rename(&temporary, path, false),
            Some(agreed) => self.replace_in_turn(&temporary, path, agreed),
        };
        match placed {
            Ok(()) => Ok((sent, Some(version))),
            Err(fault) if fault.stops() => Err(fault),
            Err(fault) => {
                remove_own(self.backend, &temporary)?;
                Err(match fault {
                    Fault::Exists | Fault::Missing => Fault::Changed,
                    fault => fault,
                })
            }
        }
    }

    fn replace_in_turn(&self, temporary: &str, path: &str, agreed: &Agreed) -> Result<()> {
        if !self.capabilities.links || !self.capabilities.replaces {
            let Some(kept) = self.take_away(path, Some(agreed), "replaced", None)? else {
                return Err(Fault::Changed);
            };
            return match self.backend.rename(temporary, path, false) {
                Err(fault) if !fault.stops() => self.bring_back(&kept, path).and(Err(fault)),
                placed => placed,
            };
        }
        self.hold()?;
        let kept = self.own_name("replaced", path)?;
        let taking = Taking {
            name: kept.clone(),
            path: path.to_owned(),
            target: None,
            digest: Some(agreed.digest),
            missed: None,
        };
        self.store.take(&taking)?;
        let replaced = self.replace_kept(temporary, path, agreed, &kept);
        match &replaced {
            Ok(true) => self.keep(&taking)?,
            Err(fault) if fault.stops() => {}
            _ => self.store.taken(&kept)?,
        }
        replaced.map(drop)
    }

    fn replace_kept(
        &self,
        temporary: &str,
        path: &str,
        agreed: &Agreed,
        kept: &str,
    ) -> Result<bool> {
        self.backend.link(path, kept)?;
        match self.replace_linked(temporary, path, agreed, kept) {
            Err(fault) if !fault.stops() => {
                if self.is_still_there(kept, path)? {
                    self.keep_as_it_is(kept, path)?;
                } else {
                    self.put_back(kept, path)?;
                }
                Err(fault)
            }
            replaced => replaced,
        }
    }

    fn replace_linked(
        &self,
        temporary: &str,
        path: &str,
        agreed: &Agreed,
        kept: &str,
    ) -> Result<bool> {
        if !self.is_known(kept, agreed)? {
            return Err(Fault::Changed);
        }
        self.keep_hold()?;
        self.backend.rename(temporary, path, true)?;
        let known = self.is_known(kept, agreed)?;
        if !known {
            self.put_back(kept, path)?;
        }
        Ok(known)
    }

    fn keep_as_it_is(&self, kept: &str, path: &str) -> Result<()> {
        let digest = self.digest(kept)?.0;
        let taking = Taking {
            name: kept.to_owned(),
            path: path.to_owned(),
            target: None,
            digest: Some(digest),
            missed: None,
        };
        self.store.keep(&taking, Some(&digest))
    }

    fn is_still_there(&self, kept: &str, path: &str) -> Result<bool> {
        Ok(matches!(self.backend.stat(path)?, Some(There::File(_)))
            && self.digest(path)?.0 == self.digest(kept)?.0)
    }

    pub fn remove(&self, path: &str, agreed: &Agreed) -> Result<bool> {
        Ok(self
            .take_away(path, Some(agreed), "deleted", None)?
            .is_some())
    }

    pub fn set_aside(&self, path: &str, agreed: &Agreed) -> Result<Option<String>> {
        self.take_away(path, Some(agreed), "replaced", None)
    }

    pub fn set_aside_unseen(&self, path: &str) -> Result<()> {
        self.hold()?;
        if !matches!(self.look(path)?, Some(There::File(_))) {
            return Ok(());
        }
        let name = self.own_name("deleted", path)?;
        self.retry_without_folders(|| self.backend.rename(path, &name, false))?;
        let taking = Taking {
            name,
            path: path.to_owned(),
            target: None,
            digest: None,
            missed: None,
        };
        self.keep(&taking)
    }

    pub fn remove_folder(&self, path: &str) -> Result<bool> {
        if !self.capabilities.refuses_full_folders {
            if self.look(path)? != Some(There::Folder) {
                return Ok(true);
            }
            return match self.take_away(path, None, "deleted", None) {
                Ok(kept) => Ok(kept.is_some()),
                Err(Fault::Changed) => Ok(true),
                Err(fault) => Err(fault),
            };
        }
        match self.backend.remove_folder(path) {
            Ok(()) | Err(Fault::Missing) => Ok(true),
            Err(Fault::NotEmpty) => Ok(false),
            Err(fault) => Err(fault),
        }
    }

    pub fn rename(&self, from: &str, to: &str, agreed: &Agreed) -> Result<bool> {
        if from.to_lowercase() == to.to_lowercase() {
            return Ok(self
                .take_away(from, Some(agreed), "deleted", Some(to))?
                .is_some());
        }
        self.hold()?;
        match self.backend.rename(from, to, false) {
            Ok(()) => Ok(true),
            Err(Fault::Exists | Fault::Missing) => Ok(false),
            Err(fault) => Err(fault),
        }
    }
}
