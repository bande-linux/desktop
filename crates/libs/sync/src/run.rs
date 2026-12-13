use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;

use crate::backend::{Backend, Meta};
use crate::brake;
use crate::compare::{Action, Node, Plan, Side, compare, within};
use crate::disk::{Disk, Listed};
use crate::model::{
    Agreed, DAY, Digest, Fault, Hashing, Here, OWN, Record, Result, SECOND, Stamp, There, Version,
    ancestors, digest_of, is_usable, join, name, parent, stopping,
};
use crate::names;
use crate::pair::{Digests, Held, Look, Report, Settings, State, Stop};
use crate::server::{LATE, Server};
use crate::store::{Event, Place, Stage, Store};

const SETTLE: i64 = 3 * SECOND;
const REREAD: i64 = 30 * DAY;
const PASSES: usize = 12;
const ROOM: usize = 1000;
const AT_ONCE: usize = 100;
const AT_ONCE_BYTES: u64 = 32 << 20;

#[derive(Debug, Clone, Copy)]
struct Seen {
    stamp: Stamp,
    exec: bool,
    at: i64,
    digest: Digest,
}

struct Fetched {
    stage: Stage,
    digest: Digest,
    stamp: Stamp,
    exec: bool,
    version: Version,
}

pub struct Run<'a, D: Disk, B: Backend> {
    disk: &'a D,
    server: Server<'a, B>,
    store: &'a Store,
    settings: &'a Settings,
    digests: &'a mut Digests,
    label: &'a str,
    records: BTreeMap<String, Record>,
    here: Side,
    there: Side,
    seen_here: HashMap<String, Seen>,
    seen_there: HashMap<String, Version>,
    there_at: i64,
    again: bool,
    touched: Vec<(String, Seen)>,
    flushed: BTreeSet<String>,
    unsettled: Vec<(String, Record)>,
    stuck_here: BTreeSet<(String, Held)>,
    stuck_there: Vec<String>,
    pub report: Report,
}

impl<'a, D: Disk, B: Backend> Run<'a, D, B> {
    pub fn new(
        disk: &'a D,
        server: Server<'a, B>,
        store: &'a Store,
        settings: &'a Settings,
        digests: &'a mut Digests,
        label: &'a str,
    ) -> Result<Self> {
        Ok(Self {
            disk,
            server,
            store,
            settings,
            digests,
            label,
            records: store.records()?,
            here: Side::default(),
            there: Side::default(),
            seen_here: HashMap::new(),
            seen_there: HashMap::new(),
            there_at: 0,
            again: false,
            touched: Vec::new(),
            flushed: BTreeSet::new(),
            unsettled: Vec::new(),
            stuck_here: BTreeSet::new(),
            stuck_there: Vec::new(),
            report: Report::default(),
        })
    }

    pub fn until_done(
        &mut self,
        look: &Look,
        stopped: &dyn Fn() -> Result<Option<Stop>>,
    ) -> Result<()> {
        let ended = self.all(look, stopped);
        let settled = self.settle_all();
        let released = match ended {
            Err(Fault::Away) => Ok(()),
            _ => self.server.release(),
        };
        let seen = &self.seen_here;
        let records = &self.records;
        self.digests.retain(|path, (stamp, ..)| {
            let agreed = records.get(path).and_then(Record::file);
            seen.contains_key(path) && agreed.and_then(|agreed| agreed.stamp) != Some(*stamp)
        });
        ended.and(settled).and(released)
    }

    fn all(&mut self, look: &Look, stopped: &dyn Fn() -> Result<Option<Stop>>) -> Result<()> {
        self.forget_left_out()?;
        let recovered = self.server.recover()?;
        for path in recovered.removed {
            self.forget(&path)?;
        }
        self.stuck_there = recovered.stuck;
        self.recover_here()?;
        self.server.prune()?;
        self.reread(look.reread)?;
        for pass in 0..PASSES {
            self.again = false;
            self.report.held.clone_from(&self.stuck_here);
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
                |name| self.server.backend.holds(name),
            );
            let mut allowed = self.store.allowed()?;
            if look.here.is_none() && !look.skip_there {
                for path in allowed.clone() {
                    if self.here.is_agreed(&path) && self.there.is_agreed(&path) {
                        self.store.disallow(&path)?;
                        allowed.remove(&path);
                    }
                }
                self.store.forget_superseded(self.there_at - LATE)?;
                for path in self.store.intended_before(self.there_at - LATE)? {
                    if self.here.is_absent(&path) && self.there.is_absent(&path) {
                        self.store.intends_no_more(&path)?;
                    }
                }
            }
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
            let mut blocked = BTreeSet::new();
            self.flush_ahead(&plan)?;
            let mut uploads = self.uploads(&plan).into_iter().peekable();
            let mut new = Vec::new();
            for (path, action) in plan.actions {
                if action == Action::Upload && uploads.peek().is_some_and(|(next, _)| *next == path)
                {
                    self.store.together(|| {
                        uploads
                            .by_ref()
                            .take(AT_ONCE)
                            .try_for_each(|(path, digest)| {
                                self.store.intend(&path, &digest, self.there_at)
                            })
                    })?;
                }
                if ancestors(&path).any(|above| blocked.contains(above)) {
                    continue;
                }
                if action == Action::Take && self.is_new_here(&path) {
                    new.push(path);
                    continue;
                }
                let gives_way = match action {
                    Action::RemoveHere | Action::RemoveFolderHere => {
                        self.there.items.contains_key(&path)
                    }
                    Action::RemoveThere | Action::RemoveFolderThere => {
                        self.here.items.contains_key(&path)
                    }
                    _ => false,
                };
                let makes = matches!(action, Action::MakeHere | Action::MakeThere | Action::Aside);
                let counted = !allowed.contains(&path);
                let before = self.records.contains_key(&path);
                match self.act(&path, action, counted) {
                    Ok(()) => {}
                    Err(fault) if fault.stops() => return Err(fault),
                    Err(fault) => {
                        self.hold(&path, &fault);
                        blocked.insert(path.clone());
                    }
                }
                self.again |= gives_way && !self.records.contains_key(&path);
                if makes && !before && !self.records.contains_key(&path) {
                    blocked.insert(path);
                }
            }
            self.settle_all()?;
            self.take_new(new)?;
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
        self.store.together(|| self.store.settle(path, &record))?;
        self.records.insert(path.to_owned(), record);
        Ok(())
    }

    fn settle_soon(&mut self, path: &str, record: Record) -> Result<()> {
        self.unsettled.push((path.to_owned(), record.clone()));
        self.records.insert(path.to_owned(), record);
        if self.unsettled.len() < AT_ONCE {
            return Ok(());
        }
        self.settle_all()
    }

    fn settle_all(&mut self) -> Result<()> {
        if self.unsettled.is_empty() {
            return Ok(());
        }
        self.store.together(|| {
            let mut settled = self.unsettled.iter();
            settled.try_for_each(|(path, record)| self.store.settle(path, record))
        })?;
        self.unsettled.clear();
        Ok(())
    }

    fn uploads(&self, plan: &Plan) -> Vec<(String, Digest)> {
        let uploads = plan
            .actions
            .iter()
            .filter(|(_, action)| *action == Action::Upload);
        uploads
            .filter_map(|(path, _)| Some((path.clone(), self.seen_here.get(path)?.digest)))
            .collect()
    }

    fn flush_ahead(&mut self, plan: &Plan) -> Result<()> {
        let sent = plan
            .actions
            .iter()
            .filter_map(|(path, action)| match action {
                Action::Upload | Action::Take => Some(path),
                Action::MoveThere(to) => Some(to),
                _ => None,
            });
        self.flushed = sent
            .filter(|path| self.seen_here.contains_key(*path))
            .cloned()
            .collect();
        let paths = self.flushed.iter().map(String::as_str).collect::<Vec<_>>();
        match self.disk.flush_files(&paths) {
            Ok(()) => Ok(()),
            Err(fault) => {
                self.flushed.clear();
                stopping(fault)
            }
        }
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

    fn read_here(&self, path: &str) -> Result<Seen> {
        let at = self.disk.now();
        let before = self.disk.look(path)?;
        let Some(Here::File { stamp, exec }) = before else {
            return Err(Fault::Changed);
        };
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
            let staged = stage.staged();
            if self.disk.look(&staged)?.is_some() {
                match self.end_stage(&stage, &staged) {
                    Ok(()) => {}
                    Err(fault) => {
                        stopping(fault)?;
                        self.stuck_here.insert((stage.path.clone(), Held::Busy));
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
            let is_in_place = match self.read_here(&path) {
                Ok(seen) => seen.digest == digest,
                Err(fault) => {
                    stopping(fault)?;
                    false
                }
            };
            if !is_in_place && let Some(trashed) = self.disk.last_trashed(&path)? {
                match self.end_trashing(&path, &digest, &trashed) {
                    Ok(true) => self.forget(&path)?,
                    Ok(false) => {}
                    Err(fault) => {
                        stopping(fault)?;
                        continue;
                    }
                }
            }
            self.store.trashed(&path)?;
        }
        for conflict in self.store.conflicts()? {
            match self.disk.look(&conflict.copy) {
                Ok(None) => self.store.end_conflict(conflict.id)?,
                Ok(Some(_)) => {}
                Err(fault) => stopping(fault)?,
            }
        }
        let staged = self
            .store
            .staged()?
            .into_iter()
            .map(|stage| stage.name)
            .collect::<BTreeSet<_>>();
        for (name, _) in self.disk.list(OWN)?.items {
            if name != "id" && !staged.contains(&name) {
                match self.disk.trash(&format!("{OWN}/{name}")) {
                    Ok(_) => {}
                    Err(fault) => stopping(fault)?,
                }
            }
        }
        Ok(())
    }

    fn note_placed(&mut self, stage: &Stage) -> Result<()> {
        let Some(fetched) = stage.fetched else {
            return Ok(());
        };
        let seen = match self.read_here(&stage.path) {
            Ok(seen) if seen.digest == fetched => seen,
            Ok(_) | Err(Fault::Changed | Fault::Missing) => return Ok(()),
            Err(fault) => return Err(fault),
        };
        self.disk.flush_files(&[&stage.path])?;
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

    fn end_stage(&mut self, stage: &Stage, staged: &str) -> Result<()> {
        let Some(fetched) = stage.fetched else {
            return self.trash_stage(staged);
        };
        let is_file = matches!(self.disk.look(staged)?, Some(Here::File { .. }));
        if is_file && self.disk.written_to(staged)? != Some(true) {
            let seen = self.read_here(staged)?;
            if seen.digest == fetched {
                return self.trash_stage(staged);
            }
            if Some(seen.digest) == stage.displaced {
                self.disk.flush(parent(&stage.path))?;
                self.disk.flush(OWN)?;
                self.note_placed(stage)?;
                return self.trash_stage(staged);
            }
        }
        self.keep_here(staged, &stage.path, &stage.path, Some(&fetched))
    }

    fn trash_stage(&self, staged: &str) -> Result<()> {
        match self.disk.trash(staged) {
            Ok(_) | Err(Fault::Missing) => Ok(()),
            Err(fault) => Err(fault),
        }
    }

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
        let Some(there) = there else {
            return Ok(());
        };
        match self.read_here(&copy) {
            Ok(seen) => {
                let at = self.disk.now();
                self.store
                    .add_conflict(shown, &copy, &seen.digest, there, at)
            }
            Err(fault) => {
                tracing::warn!("cannot list the conflict copy {copy}: {fault}");
                stopping(fault)
            }
        }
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
            if only.is_some_and(|only| !only.contains(&folder))
                && self.carry_here(&folder, &mut folders)
            {
                continue;
            }
            let Listed { items, unnameable } = match self.disk.list(&folder) {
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
        self.agree_touched()
    }

    fn agree_touched(&mut self) -> Result<()> {
        let mut touched = std::mem::take(&mut self.touched);
        if touched.is_empty() {
            return Ok(());
        }
        touched.sort_by(|(one, _), (other, _)| one.cmp(other));
        let paths = touched
            .iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>();
        if let Err(fault) = self.disk.flush_files(&paths) {
            return stopping(fault);
        }
        self.store.together(|| {
            touched
                .iter()
                .try_for_each(|(path, seen)| self.store.read_again(path, &seen.stamp, seen.at))
        })?;
        for (path, seen) in touched {
            if let Some(Record::File(agreed)) = self.records.get_mut(&path) {
                agreed.stamp = Some(seen.stamp);
                agreed.here_at = seen.at;
            }
        }
        Ok(())
    }

    fn leave_here(&mut self, path: String, why: Held) {
        self.report.held.insert((path.clone(), why));
        self.here.unknown.insert(path);
    }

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
            let read = self.disk.read(&join(folder, base)).and_then(|file| {
                Ok(file
                    .take(names::DATABASE.len() as u64)
                    .read_to_end(&mut start)?)
            });
            match read {
                Ok(_) if start != names::DATABASE => {}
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
        let agreed = known.is_some_and(|known| {
            known.digest == seen.digest && (!keeps_exec || seen.exec == known.exec)
        });
        if agreed {
            self.touched.push((path.clone(), seen));
        }
        self.note_here(path, seen, agreed);
        Ok(())
    }

    fn flush_file(&self, path: &str) -> Result<()> {
        if self.flushed.contains(path) {
            return Ok(());
        }
        self.disk.flush_files(&[path])
    }

    fn list_there(&mut self, skip: bool) -> Result<()> {
        self.there = Side::default();
        self.seen_there.clear();
        self.there_at = self.server.look_at_clock()?;
        for path in self.stuck_there.clone() {
            self.leave_there(path, Held::Failed);
        }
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
                        self.report.held.insert((folder.clone(), Held::Unreadable));
                    }
                    self.there.unknown.insert(folder);
                    continue;
                }
            };
            let in_use = self.in_use_there(&folder, &items)?;
            for (name, item) in items {
                let path = join(&folder, &name);
                if !is_usable(&name) || self.settings.leaves_out(&path) {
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

    fn in_use_there(&self, folder: &str, items: &[(String, There)]) -> Result<BTreeSet<String>> {
        let names = items
            .iter()
            .filter(|(_, item)| matches!(item, There::File(_)))
            .map(|(name, _)| name.as_str())
            .collect::<BTreeSet<_>>();
        let mut in_use = BTreeSet::new();
        for name in &names {
            let Some(base) = names::companion_of(name).filter(|base| names.contains(base)) else {
                continue;
            };
            let path = join(folder, name);
            if self.records.contains_key(&path) || self.here.items.contains_key(&path) {
                continue;
            }
            let is_database = match self.server.is_database(&join(folder, base)) {
                Ok(is_database) => is_database,
                Err(fault) => {
                    stopping(fault)?;
                    true
                }
            };
            if is_database {
                in_use.extend([(*name).to_owned(), base.to_owned()]);
            }
        }
        Ok(in_use)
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
            Ok((digest, read)) if digest == known.digest && capabilities.same(&read, &version) => {
                let known = Agreed {
                    version: Some(read.clone()),
                    there_at: self.there_at,
                    ..known
                };
                self.agree(&path, Record::File(known))?;
                self.note_there(path, read, true);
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

    fn time_here(&self, path: &str) -> Option<Ordering> {
        let agreed = self.file(path)?.stamp?;
        let seen = self.seen_here.get(path)?;
        Some(seen.stamp.modified.cmp(&agreed.modified))
    }

    fn time_there(&self, path: &str, version: &Version) -> Option<Ordering> {
        let agreed = self.file(path)?.version.as_ref()?;
        Some(version.modified.cmp(&agreed.modified))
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
                    if self.time_here(path) == Some(Ordering::Less) {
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
        if action != Action::Upload || self.there.items.contains_key(path) {
            self.settle_all()?;
        }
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
            Action::RemoveFolderThere => self.remove_folder(path, |run, path| {
                if run.disk.look(path)? == Some(Here::Folder) {
                    return Err(Fault::Changed);
                }
                run.server.remove_folder(path)
            }),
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
        let seen = match self.seen(from) {
            Err(Fault::Denied) => return self.take(to, false),
            seen => seen?,
        };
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
        let at = self.disk.now();
        self.disk.rename(from, to)?;
        self.disk.flush(parent(to))?;
        self.disk.flush(parent(from))?;
        let stamp = match self.disk.look(to)? {
            Some(Here::File { stamp, .. }) if stamp.same_but_for_rename(&seen.stamp) => Some(stamp),
            _ => None,
        };
        let moved = Record::File(Agreed {
            stamp,
            here_at: at,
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

    fn gone_here(&self, path: &str) -> Result<()> {
        match self.disk.look(path)? {
            None | Some(Here::Folder) => Ok(()),
            Some(_) => Err(Fault::Changed),
        }
    }

    fn gone_there(&self, path: &str) -> Result<()> {
        match self.server.look(path)? {
            None => self.server.is_ours(),
            Some(There::Folder) => Ok(()),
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
        let known = match self.is_trashed(digest, trashed) {
            Err(Fault::Changed) => false,
            known => known?,
        };
        if !known {
            self.restore(path, trashed)?;
        }
        match self.disk.flush(parent(path)) {
            Ok(()) | Err(Fault::Missing) => Ok(known),
            Err(fault) => Err(fault),
        }
    }

    fn is_trashed(&self, digest: &Digest, trashed: &D::Trashed) -> Result<bool> {
        Ok(self.disk.trashed_written_to(trashed)? != Some(true)
            && digest_of(self.disk.read_trashed(trashed)?)?.0 == *digest)
    }

    fn restore(&self, path: &str, trashed: &D::Trashed) -> Result<()> {
        let mut to = path.to_owned();
        let mut number = 1;
        loop {
            match self.disk.restore(trashed, &to) {
                Ok(()) => return self.disk.flush(parent(&to)),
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
        let time = self.time_here(path);
        let doubtful = replaces.is_some()
            && (seen.stamp.size == 0
                || time != Some(Ordering::Greater)
                || self.store.is_old(&seen.digest)?);
        if let Some(agreed) = &replaces
            && doubtful
            && self.server.capabilities.conditions
        {
            let Some(kept) = self.server.set_aside(path, agreed)? else {
                return Err(Fault::Changed);
            };
            let agreed = Agreed {
                version: None,
                ..agreed.clone()
            };
            self.agree(path, Record::File(agreed))?;
            if let Err(fault) = self.put(path, None, seen) {
                if !fault.stops() {
                    self.server.bring_back(&kept, path)?;
                }
                return Err(fault);
            }
        } else {
            self.put(path, replaces.as_ref(), seen)?;
        }
        if replaces.is_some() {
            self.happened(Place::There, Event::Replaced, counted)?;
            if time == Some(Ordering::Less) {
                self.happened(Place::There, Event::Reverted, counted)?;
            }
        }
        Ok(())
    }

    fn put(&mut self, path: &str, replaces: Option<&Agreed>, seen: Seen) -> Result<()> {
        self.store.intend(path, &seen.digest, self.there_at)?;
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
        if sent != seen.digest {
            match self.disk.flush_files(&[path]) {
                Ok(()) | Err(Fault::Missing) => {}
                Err(fault) => return Err(fault),
            }
        }
        let is_new = replaces.is_none() && version.is_some();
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
        if is_new && unchanged {
            return self.settle_soon(path, agreed);
        }
        self.settled(path, agreed)
    }

    fn is_new_here(&self, path: &str) -> bool {
        !self.here.items.contains_key(path) && !self.records.contains_key(path)
    }

    fn take_new(&mut self, paths: Vec<String>) -> Result<()> {
        let mut paths = paths.into_iter().peekable();
        while paths.peek().is_some() {
            let mut some = Vec::new();
            let mut bytes = 0;
            while some.len() < AT_ONCE && bytes < AT_ONCE_BYTES {
                let Some(path) = paths.next() else { break };
                bytes += self.seen_there.get(&path).map_or(0, |there| there.size);
                some.push(path);
            }
            self.take_some(some)?;
        }
        Ok(())
    }

    fn new_stage(&self, path: String) -> Result<Stage> {
        let number = self.store.next_number()?;
        Ok(Stage {
            name: format!("{}-{number}", self.settings.computer),
            path,
            fetched: None,
            displaced: None,
        })
    }

    fn take_some(&mut self, paths: Vec<String>) -> Result<()> {
        let stages = self.store.together(|| {
            let mut stages = Vec::new();
            for path in paths {
                let stage = self.new_stage(path)?;
                self.store.stage(&stage)?;
                stages.push(stage);
            }
            Ok(stages)
        })?;
        let mut ended = Ok(());
        let mut fetched = Vec::new();
        let mut over = Vec::new();
        for mut stage in stages {
            match self.fetch_new(&mut stage) {
                Ok(Some((stamp, exec, version))) => {
                    let digest = stage.fetched.ok_or(Fault::Changed)?;
                    fetched.push(Fetched {
                        stage,
                        digest,
                        stamp,
                        exec,
                        version,
                    });
                }
                Ok(None) => over.push(stage.name),
                Err(fault) if fault.stops() => {
                    ended = Err(fault);
                    break;
                }
                Err(fault) => {
                    self.hold(&stage.path, &fault);
                    self.drop_stage(&stage, &stage.staged())?;
                }
            }
        }
        self.place_some(fetched, over)?;
        ended
    }

    fn fetch_new(&mut self, stage: &mut Stage) -> Result<Option<(Stamp, bool, Version)>> {
        let staged = stage.staged();
        let path = stage.path.clone();
        let version = self.fetch(&path, stage, &staged)?;
        let digest = stage.fetched.ok_or(Fault::Changed)?;
        if self.store.intended(&path)?.contains(&digest) {
            self.again = true;
            self.disk.trash(&staged).map(drop)?;
            let agreed = Agreed {
                digest,
                exec: version.exec.unwrap_or(false),
                stamp: None,
                here_at: 0,
                version: Some(version),
                there_at: self.there_at,
            };
            self.agree(&path, Record::File(agreed))?;
            return Ok(None);
        }
        let exec = version.exec.filter(|_| self.server.capabilities.exec);
        self.disk.dress(&staged, None, version.modified, exec)?;
        match self.disk.look(&staged)? {
            Some(Here::File { stamp, exec }) => Ok(Some((stamp, exec, version))),
            _ => Err(Fault::Changed),
        }
    }

    fn place_some(&mut self, fetched: Vec<Fetched>, mut over: Vec<String>) -> Result<()> {
        let staged = fetched
            .iter()
            .map(|fetched| fetched.stage.staged())
            .collect::<Vec<_>>();
        let staged = staged.iter().map(String::as_str).collect::<Vec<_>>();
        let flushed = match self.disk.flush_files(&staged) {
            Err(fault) if fault.stops() => return Err(fault),
            flushed => flushed.is_ok(),
        };
        let at = self.disk.now();
        let mut placed = Vec::new();
        for (fetched, staged) in fetched.into_iter().zip(staged) {
            let renamed = if flushed {
                self.disk.rename(staged, &fetched.stage.path)
            } else {
                Err(Fault::Busy)
            };
            match renamed {
                Ok(()) => placed.push(fetched),
                Err(fault) if fault.stops() => return Err(fault),
                Err(fault) => {
                    self.hold(&fetched.stage.path, &fault);
                    self.drop_stage(&fetched.stage, staged)?;
                }
            }
        }
        let folders = placed
            .iter()
            .map(|fetched| parent(&fetched.stage.path).to_owned())
            .chain((!placed.is_empty()).then(|| OWN.to_owned()))
            .collect::<BTreeSet<_>>();
        let mut unflushed = BTreeSet::new();
        for folder in folders {
            if let Err(fault) = self.disk.flush(&folder) {
                stopping(fault)?;
                unflushed.insert(folder);
            }
        }
        let mut records = Vec::new();
        for fetched in placed {
            over.push(fetched.stage.name);
            let path = fetched.stage.path;
            if unflushed.contains(parent(&path)) || unflushed.contains(OWN) {
                self.again = true;
                continue;
            }
            let stamp = match self.disk.look(&path) {
                Ok(Some(Here::File { stamp, .. })) => {
                    Some(stamp).filter(|stamp| stamp.same_but_for_rename(&fetched.stamp))
                }
                Ok(_) => None,
                Err(fault) => {
                    stopping(fault)?;
                    None
                }
            };
            let record = Record::File(Agreed {
                digest: fetched.digest,
                exec: fetched.exec,
                stamp,
                here_at: at,
                version: Some(fetched.version),
                there_at: self.there_at,
            });
            records.push((path, record));
        }
        self.store.together(|| {
            let mut settled = records.iter();
            settled.try_for_each(|(path, record)| self.store.settle(path, record))?;
            over.iter().try_for_each(|name| self.store.unstage(name))
        })?;
        self.report.down += records.len();
        self.records.extend(records);
        Ok(())
    }

    fn fetch(&self, path: &str, stage: &mut Stage, staged: &str) -> Result<Version> {
        let file = self.disk.create(staged)?;
        let mut sink = Hashing::new(file);
        let version = self.server.backend.read(path, &mut sink)?;
        let (_, digest, size) = sink.finish();
        if size != version.size {
            return Err(Fault::Changed);
        }
        stage.fetched = Some(digest);
        Ok(version)
    }

    fn take(&mut self, path: &str, counted: bool) -> Result<()> {
        if self.here.items.contains_key(path) {
            self.seen(path)?;
        }
        let mut stage = self.new_stage(path.to_owned())?;
        let staged = stage.staged();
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
        if self.here.items.contains_key(path) {
            self.store.stage(&stage)?;
        }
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
        let agrees_exec =
            |exec: bool| !keeps_exec || version.exec.is_none_or(|there| there == exec);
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
            self.disk.trash(staged).map(drop)?;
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
            self.disk.trash(staged).map(drop)?;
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
        self.disk.flush(staged)?;
        let Some(Here::File {
            stamp: placed,
            exec,
        }) = self.disk.look(staged)?
        else {
            return Err(Fault::Changed);
        };
        let at = self.disk.now();
        match seen {
            None => self.place(staged, path)?,
            Some(seen) if same_here || seen.digest == fetched => {
                let time = self.time_there(path, &version);
                let doubtful = seen.digest != fetched
                    && (version.size == 0
                        || self.store.superseded(path)?.contains(&fetched)
                        || time != Some(Ordering::Greater)
                        || self.store.is_old(&fetched)?);
                self.replace(stage, staged, path, &seen, doubtful)?;
                self.happened(Place::Here, Event::Replaced, counted)?;
                if time == Some(Ordering::Less) {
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
        let stamp = match self.disk.look(path)? {
            Some(Here::File { stamp, .. }) if stamp.same_but_for_rename(&placed) => Some(stamp),
            _ => None,
        };
        self.report.down += 1;
        let agreed = Agreed {
            digest: fetched,
            exec,
            stamp,
            here_at: at,
            version: Some(version),
            there_at: self.there_at,
        };
        let record = Record::File(agreed);
        self.store.together(|| {
            self.store.settle(path, &record)?;
            self.store.unstage(&stage.name)
        })?;
        self.records.insert(path.to_owned(), record);
        Ok(())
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
        self.disk.flush(parent(path))?;
        self.disk.flush(OWN)
    }

    fn replace(
        &mut self,
        stage: &mut Stage,
        staged: &str,
        path: &str,
        seen: &Seen,
        doubtful: bool,
    ) -> Result<()> {
        let watched = self.disk.written_to(path)? == Some(false);
        if doubtful || !watched || !self.disk.exchanges() {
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
