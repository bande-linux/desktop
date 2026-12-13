use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use sha2::{Digest as _, Sha256};

use bande_sync::{Capabilities, Event, Fault, OWN, Place, Report, Result, State};

use super::random::Random;
use super::tree::{Content, Entry, File, Tree, name, parent, within};

pub const SECOND: i64 = 1_000_000_000;
pub const DAY: i64 = 24 * 3600 * SECOND;
pub const SERVER: usize = 2;

pub struct Crash;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Live,
    Removed,
    Unseen,
    Free,
}

#[derive(Debug, Clone)]
pub struct Known {
    pub status: Status,
    pub number: u64,
    pub removed_from: BTreeSet<String>,
    pub seen_by: [bool; 2],
}

pub struct Kind {
    pub capabilities: Capabilities,
    pub atomic_put: bool,
    pub answers: bool,
    pub tags: bool,
    pub tag_survives_rename: bool,
    pub ids: bool,
    pub sets_time: bool,
    pub coarse_time: bool,
    pub refuses: Option<char>,
}

enum Late {
    Put {
        path: String,
        bytes: Content,
        condition: Option<u64>,
        modified: i64,
        exec: bool,
    },
    Rename {
        from: String,
        to: String,
        replace: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Go {
    Steps(usize),
    Crash { after: bool },
}

#[derive(Default)]
pub struct Faults {
    pub on: bool,
    pub server_away: bool,
    pub server_hidden: bool,
    pub gone: [bool; 2],
    pub other_root: [bool; 2],
    pub full: [bool; 3],
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Numbers {
    pub steps: u64,
    pub runs: u64,
    pub crashes: u64,
    pub power_cuts: u64,
    pub lost_answers: u64,
    pub conflicts: u64,
    pub brakes: u64,
    pub restores: u64,
    pub gaps: u64,
    pub interferences: u64,
    pub replaced_here: u64,
    pub replaced_there: u64,
    pub quiets: u64,
    pub contents: u64,
}

pub struct World {
    pub random: Random,
    pub time: i64,
    pub skew: [i64; 3],
    pub disks: [Tree; 2],
    pending: [Vec<(Tree, BTreeSet<String>)>; 2],
    pub power_cuts: bool,
    pub server: Tree,
    pub kind: Kind,
    pub faults: Faults,
    pub known: HashMap<Content, Known>,
    pub next: u64,
    pub numbers: Numbers,
    pub changes: u64,
    grain: i64,
    pub leases: bool,
    pub exchanges: bool,
    pub crash_soon: [bool; 2],
    pub forgetful: bool,
    refused_full: bool,
    pub twice: Option<u64>,
    pub twice_there: Option<String>,
    pub pause: [usize; 2],
    pub aim: Option<String>,
    pub same_length: Option<usize>,
    pub removed: HashMap<String, Vec<Content>>,
    kept: HashMap<(usize, String), u64>,
    putting: HashMap<String, usize>,
    displaced: HashMap<(usize, String), (Content, i64, bool)>,
    late: Vec<(i64, usize, Late)>,
    pub unreadable: [BTreeSet<String>; 3],
    pub steady: [Option<[BTreeSet<String>; 2]>; 2],
    missed: [bool; 2],
    pub saw_hidden: [bool; 2],
    pub restores_databases: bool,
    pub restores_backups: bool,
    orders_names: bool,
    pub trace: Option<VecDeque<String>>,
    pub violation: Option<String>,
}

struct Baton {
    world: World,
    go: [Option<Go>; 2],
    parked: [bool; 2],
    ended: [bool; 2],
}

pub struct Shared {
    baton: Mutex<Baton>,
    changed: Condvar,
}

fn lock(baton: &Mutex<Baton>) -> MutexGuard<'_, Baton> {
    baton
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Shared {
    pub fn new(world: World) -> Arc<Self> {
        Arc::new(Self {
            baton: Mutex::new(Baton {
                world,
                go: [None; 2],
                parked: [true; 2],
                ended: [true; 2],
            }),
            changed: Condvar::new(),
        })
    }

    pub fn with<T>(&self, act: impl FnOnce(&mut World) -> T) -> T {
        act(&mut lock(&self.baton).world)
    }

    pub fn step<T>(&self, actor: usize, act: impl FnOnce(&mut World) -> T) -> T {
        let mut baton = lock(&self.baton);
        loop {
            match baton.go[actor] {
                Some(Go::Steps(0)) | None => {
                    baton.go[actor] = None;
                    baton.parked[actor] = true;
                    self.changed.notify_all();
                    while baton.go[actor].is_none() {
                        baton = self
                            .changed
                            .wait(baton)
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                    }
                }
                Some(Go::Steps(_)) if baton.world.crash_soon[actor] => {
                    baton.world.crash_soon[actor] = false;
                    drop(baton);
                    std::panic::resume_unwind(Box::new(Crash));
                }
                Some(Go::Steps(left)) => {
                    baton.go[actor] = Some(Go::Steps(left - 1));
                    baton.world.tick();
                    let done = act(&mut baton.world);
                    if baton.world.pause[actor] > 0 && baton.go[actor].is_some() {
                        baton.go[actor] = Some(Go::Steps(0));
                    }
                    return done;
                }
                Some(Go::Crash { after }) => {
                    if after {
                        act(&mut baton.world);
                    }
                    drop(baton);
                    std::panic::resume_unwind(Box::new(Crash));
                }
            }
        }
    }

    pub fn grant_if_running(&self, actor: usize, go: Go) {
        let mut baton = lock(&self.baton);
        if baton.ended[actor] {
            return;
        }
        baton.go[actor] = Some(go);
        baton.parked[actor] = false;
        self.changed.notify_all();
        while !baton.parked[actor] {
            baton = self
                .changed
                .wait(baton)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub fn ended(&self, actor: usize) {
        let mut baton = lock(&self.baton);
        baton.go[actor] = None;
        baton.parked[actor] = true;
        baton.ended[actor] = true;
        self.changed.notify_all();
    }

    pub fn has_ended(&self, actor: usize) -> bool {
        lock(&self.baton).ended[actor]
    }

    pub fn wait_first(&self, actor: usize) {
        let mut baton = lock(&self.baton);
        while !baton.parked[actor] {
            baton = self
                .changed
                .wait(baton)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    pub fn starting(&self, actor: usize) {
        let mut baton = lock(&self.baton);
        baton.parked[actor] = false;
        baton.ended[actor] = false;
    }
}

fn pick_kind(random: &mut Random) -> Kind {
    let mut kind = Kind {
        capabilities: Capabilities {
            conditions: false,
            replaces: true,
            links: true,
            refuses_full_folders: true,
            exec: true,
            ignores_case: random.chance(1500),
        },
        atomic_put: true,
        answers: random.chance(5000),
        tags: false,
        tag_survives_rename: random.chance(5000),
        ids: random.chance(5000),
        sets_time: true,
        coarse_time: random.chance(7000),
        refuses: random.chance(3000).then_some(':'),
    };
    match random.below(10) {
        0..=3 => {}
        4 => kind.capabilities.links = false,
        5 => {
            kind.capabilities.links = random.chance(5000);
            kind.capabilities.replaces = false;
        }
        6 => {
            kind.capabilities.links = false;
            kind.capabilities.refuses_full_folders = false;
            kind.capabilities.exec = false;
            kind.sets_time = false;
            kind.tags = random.chance(5000);
        }
        _ => {
            kind.capabilities.conditions = true;
            kind.capabilities.links = false;
            kind.capabilities.replaces = false;
            kind.capabilities.refuses_full_folders = false;
            kind.capabilities.exec = false;
            kind.tags = true;
            kind.sets_time = false;
            kind.atomic_put = random.chance(6000);
        }
    }
    kind
}

impl Numbers {
    pub fn add(&mut self, other: &Self) {
        self.steps += other.steps;
        self.runs += other.runs;
        self.crashes += other.crashes;
        self.power_cuts += other.power_cuts;
        self.lost_answers += other.lost_answers;
        self.conflicts += other.conflicts;
        self.brakes += other.brakes;
        self.restores += other.restores;
        self.gaps += other.gaps;
        self.interferences += other.interferences;
        self.replaced_here += other.replaced_here;
        self.replaced_there += other.replaced_there;
        self.quiets += other.quiets;
        self.contents += other.contents;
    }
}

impl World {
    pub fn new(seed: u64, trace: bool) -> Self {
        let mut random = Random::new(seed);
        let kind = pick_kind(&mut random);
        let mut skew = [0; 3];
        if random.chance(5000) {
            for skew in &mut skew {
                *skew = random.between(-2 * 3600, 2 * 3600) * SECOND;
            }
        }
        let server = Tree {
            ignores_case: kind.capabilities.ignores_case,
            ..Tree::default()
        };
        let grain = if random.chance(5000) {
            10_000_000
        } else {
            SECOND
        };
        let leases = random.chance(8500);
        let exchanges = random.chance(8500);
        let restores_databases = random.chance(2000);
        let restores_backups = random.chance(5000);
        let orders_names = random.chance(5000);
        Self {
            power_cuts: random.chance(3000),
            random,
            time: 1_700_000_000 * SECOND,
            skew,
            disks: [Tree::default(), Tree::default()],
            pending: [Vec::new(), Vec::new()],
            server,
            kind,
            faults: Faults::default(),
            known: HashMap::new(),
            next: 1,
            numbers: Numbers::default(),
            changes: 0,
            grain,
            leases,
            exchanges,
            crash_soon: [false; 2],
            forgetful: false,
            refused_full: false,
            twice: None,
            twice_there: None,
            pause: [0; 2],
            aim: None,
            same_length: None,
            removed: HashMap::new(),
            kept: HashMap::new(),
            putting: HashMap::new(),
            displaced: HashMap::new(),
            late: Vec::new(),
            unreadable: [const { BTreeSet::new() }; 3],
            steady: [None, None],
            missed: [false; 2],
            saw_hidden: [false; 2],
            restores_databases,
            restores_backups,
            orders_names,
            trace: trace.then(VecDeque::new),
            violation: None,
        }
    }

    pub fn note(&mut self, text: impl FnOnce() -> String) {
        let step = self.numbers.steps;
        if let Some(trace) = &mut self.trace {
            if trace.len() > 100_000 {
                trace.pop_front();
            }
            trace.push_back(format!("{step:7} {}", text()));
        }
    }

    pub fn violate(&mut self, what: String) {
        self.note(|| format!("VIOLATION {what}"));
        if self.violation.is_none() {
            self.violation = Some(what);
        }
    }

    pub fn tick(&mut self) {
        self.numbers.steps += 1;
        self.time += match self.random.below(100) {
            0 if self.faults.on => self.random.between(0, 60 * SECOND),
            1..=5 => self.random.between(0, SECOND),
            6..=50 => 0,
            _ => self.random.between(0, 20_000_000),
        };
        self.run_late();
    }

    pub fn clock(&self, place: usize) -> i64 {
        self.time + self.skew[place]
    }

    fn stamp_time(&self, place: usize) -> i64 {
        self.clock(place) / self.grain * self.grain
    }

    pub fn server_time(&self) -> i64 {
        let now = self.clock(SERVER);
        if self.kind.coarse_time {
            now / SECOND * SECOND
        } else {
            now
        }
    }

    pub fn number(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    pub fn tree(&mut self, place: usize) -> &mut Tree {
        if place == SERVER {
            &mut self.server
        } else {
            &mut self.disks[place]
        }
    }

    pub fn exists(&self, content: &Content) -> bool {
        self.server.holds(content) || self.disks.iter().any(|disk| disk.holds(content))
    }

    pub fn new_content(&mut self) -> Content {
        let number = self.number();
        let length = match self.same_length.take() {
            Some(length) => length.saturating_sub(8),
            None => self.random.below(40) + 1,
        };
        let content: Content = format!("{number:08}{}", "x".repeat(length))
            .into_bytes()
            .into();
        self.known.insert(
            content.clone(),
            Known {
                status: Status::Live,
                number,
                removed_from: BTreeSet::new(),
                seen_by: [false; 2],
            },
        );
        self.numbers.contents += 1;
        self.note(|| format!("  content {number:08}"));
        content
    }

    pub fn new_file(&mut self, place: usize, content: Content) -> u64 {
        let inode = self.number();
        let modified = if place == SERVER {
            self.server_time()
        } else {
            self.stamp_time(place)
        };
        let tag = self.number();
        let file = File {
            content,
            modified,
            changed: modified,
            exec: false,
            tag,
            id: inode,
            step: self.numbers.steps,
            writers: 0,
            flushed: place == SERVER,
            placed: true,
            by_engine: false,
            orphaned_by_person: false,
        };
        self.tree(place).files.insert(inode, file);
        inode
    }

    pub fn free(&mut self, content: &Content) {
        if let Some(known) = self.known.get_mut(content) {
            known.status = Status::Free;
        }
    }

    pub fn name_made(&mut self, path: &str) {
        let key = path.to_lowercase();
        for content in self.removed.remove(&key).unwrap_or_default() {
            if let Some(known) = self.known.get_mut(&content)
                && known.status == Status::Removed
            {
                known.status = Status::Free;
            }
        }
    }

    pub fn person_removed(&mut self, path: &str, content: &Content) {
        let exists = self.exists(content);
        if let Some(known) = self.known.get_mut(content) {
            match known.status {
                Status::Free => {}
                _ if !exists => known.status = Status::Free,
                _ => {
                    known.status = Status::Removed;
                    known.removed_from.insert(path.to_owned());
                    self.removed
                        .entry(path.to_lowercase())
                        .or_default()
                        .push(content.clone());
                }
            }
        }
    }

    fn engine_destroyed(&mut self, content: &Content, by: Option<&Content>, how: &str) {
        let status = self.known.get(content).map(|known| known.status);
        let replaced = status == Some(Status::Removed)
            && by.is_some_and(|by| match (self.known.get(by), self.known.get(content)) {
                (Some(by), Some(known)) => by.number > known.number,
                (None, _) => true,
                _ => false,
            });
        if replaced && !self.exists(content) {
            self.free(content);
            return;
        }
        if matches!(
            status,
            Some(Status::Live | Status::Removed | Status::Unseen)
        ) && !self.exists(content)
        {
            let text = String::from_utf8_lossy(content).into_owned();
            let by = by.map(|by| String::from_utf8_lossy(by).into_owned());
            self.violate(format!("lost {text} ({status:?}) by {how} for {by:?}"));
        }
    }

    pub fn note_seen(&mut self) {
        for actor in 0..2 {
            let disk = &self.disks[actor];
            let contents = disk
                .names
                .iter()
                .filter(|(path, _)| !within(path, OWN))
                .filter_map(|(path, _)| disk.file(path))
                .map(|file| file.content.clone())
                .collect::<Vec<_>>();
            for content in contents {
                if let Some(known) = self.known.get_mut(&content) {
                    known.seen_by[actor] = true;
                }
            }
        }
    }

    pub fn begins(&mut self, actor: usize) {
        let items = |tree: &Tree| {
            tree.names
                .iter()
                .filter(|(path, _)| !path.is_empty() && !within(path, OWN))
                .map(|(path, _)| path.clone())
                .collect::<BTreeSet<_>>()
        };
        self.steady[actor] = Some([items(&self.disks[actor]), items(&self.server)]);
        self.missed[actor] = false;
        self.saw_hidden[actor] = false;
    }

    pub fn disturbs(&mut self, place: usize, paths: &[&str]) {
        let paths = paths
            .iter()
            .map(|path| path.to_lowercase())
            .collect::<Vec<_>>();
        for (actor, steady) in self.steady.iter_mut().enumerate() {
            let Some([here, there]) = steady else {
                continue;
            };
            let steady = match place {
                SERVER => there,
                _ if place == actor => here,
                _ => continue,
            };
            steady.retain(|known| {
                let known = known.to_lowercase();
                !paths
                    .iter()
                    .any(|path| known == *path || within(&known, path))
            });
        }
    }

    pub fn steady(&self, actor: usize, place: usize, path: &str) -> Option<&Entry> {
        let faults = &self.faults;
        let hidden = faults.server_hidden || faults.gone[actor] || faults.other_root[actor];
        let tree = if place == SERVER {
            &self.server
        } else {
            &self.disks[place]
        };
        let steady = self.steady[actor]
            .as_ref()
            .is_some_and(|steady| steady[usize::from(place == SERVER)].contains(path));
        tree.names.get(path).filter(|_| !hidden && steady)
    }

    pub fn is_steady(&self, actor: usize, place: usize, path: &str) -> bool {
        matches!(self.steady(actor, place, path), Some(Entry::File(_)))
    }

    pub fn check_brake(&mut self, actor: usize, report: &Report) {
        let State::Braked(brake) = &report.state else {
            return;
        };
        if brake.kind != Event::Deleted || self.missed[actor] || self.saw_hidden[actor] {
            return;
        }
        let other = match brake.side {
            Place::Here => SERVER,
            Place::There => actor,
        };
        for path in &brake.paths {
            if self.is_steady(actor, other, path) {
                self.violate(format!(
                    "{actor} would delete {path} for being gone at {other}"
                ));
            }
        }
    }

    pub fn trashed(&self, actor: usize, token: u64) -> Result<u64> {
        let mut trash = self.disks[actor].trash.iter();
        let item = trash
            .find(|item| item.token == token)
            .ok_or(Fault::Missing)?;
        item.inode().ok_or(Fault::Changed)
    }

    pub fn misses(&mut self, actor: usize, folder: &str, items: usize) -> Option<usize> {
        let may = self.faults.on && !self.missed[actor] && items > 0;
        if !may || folder == OWN || within(folder, OWN) && !folder.is_empty() {
            return None;
        }
        self.random.chance(30).then(|| {
            self.missed[actor] = true;
            self.note(|| format!("{actor} misses something in {folder:?}"));
            self.random.below(items)
        })
    }

    pub fn may_reach(&self, place: usize, path: &str) -> Result<()> {
        let denied = self.unreadable[place]
            .iter()
            .any(|folder| within(path, folder));
        if denied {
            return Err(Fault::Denied);
        }
        Ok(())
    }

    pub fn may_read(&self, place: usize, path: &str) -> Result<()> {
        if self.unreadable[place].contains(path) {
            return Err(Fault::Denied);
        }
        self.may_reach(place, path)
    }

    pub fn disk_changes(&mut self, actor: usize, paths: &[&str]) {
        if self.power_cuts {
            let before = self.disks[actor].clone();
            let paths = paths
                .iter()
                .flat_map(|path| [parent(path).to_owned(), (*path).to_owned()])
                .collect();
            self.pending[actor].push((before, paths));
            if self.pending[actor].len() > 60 {
                self.pending[actor].remove(0);
            }
        }
    }

    fn flushed(&mut self, actor: usize, path: &str) {
        if !self.power_cuts {
            return;
        }
        if !self.orders_names && self.flush_names(actor, path) {
            return;
        }
        let last = self.pending[actor]
            .iter()
            .rposition(|(_, paths)| paths.contains(path));
        if let Some(last) = last {
            self.pending[actor].drain(..=last);
        }
    }

    fn flush_names(&mut self, actor: usize, folder: &str) -> bool {
        let now = self.disks[actor].clone();
        if now.entry(folder) != Some(Entry::Folder) {
            return true;
        }
        let children = now.children(folder);
        let alive = now.alive().collect::<BTreeSet<_>>();
        let here = children.iter().map(|(_, entry)| *entry).collect::<Vec<_>>();
        let apart = self.pending[actor].iter().any(|(before, _)| {
            before.entry(folder) != Some(Entry::Folder)
                || before.children(folder).iter().any(|(name, entry)| {
                    !children.contains(&(name.clone(), *entry))
                        && match entry {
                            Entry::File(inode) => alive.contains(inode),
                            _ => true,
                        }
                })
        });
        if apart {
            return false;
        }
        let forgets_old = self.random.chance(5000);
        for (before, _) in &mut self.pending[actor] {
            for (name, _) in before.children(folder) {
                let path = match folder {
                    "" => name,
                    _ => format!("{folder}/{name}"),
                };
                if !now.names.contains_key(&path) {
                    before.take_out(&path);
                }
            }
            if forgets_old {
                before
                    .names
                    .retain(|_, entry| !matches!(entry, Entry::File(_)) || !here.contains(entry));
            }
            before
                .trash
                .retain(|trashed| !trashed.items.iter().any(|(_, entry)| here.contains(entry)));
            for (name, entry) in &children {
                let path = match folder {
                    "" => name.clone(),
                    _ => format!("{folder}/{name}"),
                };
                if let Entry::File(inode) = entry
                    && let Some(file) = now.files.get(inode)
                {
                    let known = before.files.entry(*inode).or_insert_with(|| file.clone());
                    known.placed = file.placed;
                }
                before.names.insert(path, *entry);
            }
        }
        true
    }

    pub fn power_cut(&mut self, actor: usize, agreed: &BTreeSet<(u64, i64, [u8; 32])>) {
        self.numbers.power_cuts += 1;
        let count = self.pending[actor].len();
        let keep = self.random.below(count + 1);
        let changed = self.disks[actor]
            .files
            .iter()
            .map(|(inode, file)| (*inode, file.changed))
            .collect::<HashMap<_, _>>();
        self.note(|| format!("power cut on {actor}: {keep} of {count} kept"));
        if keep < count {
            let files_now = self.disks[actor].files.clone();
            let mut back = self.pending[actor].swap_remove(keep).0;
            for (inode, file) in &mut back.files {
                if let Some(now) = files_now.get(inode)
                    && now.flushed
                {
                    let links = file.changed;
                    *file = now.clone();
                    file.changed = links.max(now.changed);
                }
            }
            self.disks[actor] = back;
        }
        self.pending[actor].clear();
        let mut emptied = Vec::new();
        let inodes = {
            let mut inodes = self.disks[actor].files.keys().copied().collect::<Vec<_>>();
            inodes.sort_unstable();
            inodes
        };
        for inode in inodes {
            let empty = self.random.chance(5000);
            if let Some(file) = self.disks[actor].files.get_mut(&inode) {
                file.writers = 0;
                if !file.flushed && empty {
                    let content = std::mem::replace(&mut file.content, Arc::from(&b""[..]));
                    let digest: [u8; 32] = Sha256::digest(&content).into();
                    let changed = changed.get(&inode).copied().unwrap_or_default();
                    if !agreed.contains(&(inode, changed, digest)) {
                        emptied.push(content);
                    }
                }
                file.flushed = true;
            }
        }
        self.disks[actor].sweep();
        for content in emptied {
            self.person_removed("", &content);
        }
        let contents = self.known.keys().cloned().collect::<Vec<_>>();
        for content in contents {
            if !self.exists(&content) {
                self.free(&content);
            }
        }
    }

    pub fn inode_changed(&mut self, actor: usize, inode: u64, content: Option<Content>) {
        let now = self.stamp_time(actor);
        let step = self.numbers.steps;
        if let Some(file) = self.disks[actor].files.get_mut(&inode) {
            file.changed = now;
            if let Some(content) = content {
                file.flushed &= file.content == content;
                file.content = content;
                file.modified = now;
                file.step = step;
            }
        }
    }

    pub fn engine_changes(&mut self, actor: usize, paths: &[&str], what: &str) {
        self.disturbs(actor, paths);
        self.interfere(actor, paths, if what == "exchange" { 1500 } else { 300 });
        self.changed(actor);
        let shown = paths
            .iter()
            .map(|path| self.shown(actor, path))
            .collect::<Vec<_>>();
        self.note(|| format!("{actor} {what} {paths:?} {shown:?}"));
        self.disk_changes(actor, paths);
    }

    fn changed(&mut self, actor: usize) {
        self.changes += 1;
        if self.faults.on && self.random.chance(60) {
            self.crash_soon[actor] = true;
        }
    }

    pub fn interfere(&mut self, place: usize, paths: &[&str], often: u64) {
        if self.faults.on && self.random.chance(often) {
            self.numbers.interferences += 1;
            let path = self
                .random
                .pick(paths)
                .copied()
                .unwrap_or_default()
                .to_owned();
            self.someone_is_at(place, &path);
        }
    }

    pub fn shown(&self, place: usize, path: &str) -> String {
        let tree = if place == SERVER {
            &self.server
        } else {
            &self.disks[place]
        };
        let file = tree.file(path);
        file.map_or_else(String::new, |file| {
            String::from_utf8_lossy(&file.content).into_owned()
        })
    }

    pub fn write_twice_there(&mut self, folder: &str) {
        if !self.faults.on || within(folder, OWN) || folder == OWN || !self.random.chance(100) {
            return;
        }
        let files = self
            .server
            .children(folder)
            .into_iter()
            .filter(|(_, entry)| matches!(entry, Entry::File(_)))
            .map(|(name, _)| match folder {
                "" => name,
                _ => format!("{folder}/{name}"),
            })
            .collect::<Vec<_>>();
        if let Some(path) = self.random.pick(&files).cloned() {
            self.someone_writes(SERVER, &path);
            self.twice_there = Some(path);
        }
    }

    pub fn write_twice(&mut self, actor: usize, path: &str) {
        if self.faults.on && !within(path, OWN) && self.random.chance(40) {
            self.twice = self.disks[actor].inode(path);
            if self.twice.is_some() {
                self.someone_writes(actor, path);
            }
        }
    }

    fn path_of(&self, actor: usize, inode: u64) -> Option<String> {
        let names = &self.disks[actor].names;
        let found = names
            .iter()
            .find(|(_, entry)| **entry == Entry::File(inode));
        found.map(|(path, _)| path.clone())
    }

    pub fn write_again(&mut self, actor: usize, inode: u64) {
        if let Some(path) = self.path_of(actor, inode) {
            self.someone_writes(actor, &path);
        }
    }

    pub fn interfere_with_read(&mut self, actor: usize, inode: u64, often: u64) {
        if let Some(path) = self.path_of(actor, inode) {
            self.interfere(actor, &[&path], often);
        }
    }

    pub fn disk_full(&mut self, actor: usize) -> Result<()> {
        if self.faults.full[actor] && self.random.chance(5000) {
            return Err(Fault::Full);
        }
        Ok(())
    }

    pub fn disk_rename(&mut self, actor: usize, from: &str, to: &str) -> Result<()> {
        self.engine_changes(actor, &[from, to], "rename");
        let inode = self.disks[actor].inode(from);
        self.disks[actor].rename(from, to)?;
        if let Some(inode) = inode {
            self.inode_changed(actor, inode, None);
            self.placed(actor, inode);
        }
        self.written_at_once(actor, to);
        Ok(())
    }

    fn written_at_once(&mut self, actor: usize, path: &str) {
        let told_apart = self.kind.capabilities.conditions || !self.kind.sets_time;
        if !self.faults.on || !told_apart || within(path, OWN) || !self.random.chance(50) {
            return;
        }
        let Some(inode) = self.disks[actor].inode(path) else {
            return;
        };
        let modified = self.disks[actor].files[&inode].modified;
        self.note(|| format!("{path} at {actor} is written in the same tick, keeping its time"));
        self.someone_writes(actor, path);
        if let Some(file) = self.disks[actor].files.get_mut(&inode) {
            file.modified = modified;
        }
    }

    fn placed(&mut self, actor: usize, inode: u64) {
        if let Some(file) = self.disks[actor].files.get_mut(&inode) {
            file.placed = true;
        }
    }

    pub fn disk_exchange(&mut self, actor: usize, one: &str, other: &str) -> Result<()> {
        self.engine_changes(actor, &[one, other], "exchange");
        self.numbers.replaced_here += 1;
        let tree = &mut self.disks[actor];
        let (Some(first), Some(second)) = (tree.entry(one), tree.entry(other)) else {
            return Err(Fault::Missing);
        };
        for (from, to, taken) in [
            (one, other, tree.take_out(one)),
            (other, one, tree.take_out(other)),
        ] {
            for (path, entry) in taken {
                let path = format!("{to}{}", &path[from.len()..]);
                tree.names.insert(path, entry);
            }
        }
        for entry in [first, second] {
            if let Entry::File(inode) = entry {
                self.inode_changed(actor, inode, None);
                self.placed(actor, inode);
            }
        }
        if let Some(by) = self.disks[actor].file(other) {
            let told = self
                .known
                .get(&by.content)
                .is_some_and(|known| known.seen_by[actor]);
            let by = (by.content.clone(), by.modified, told);
            self.displaced.insert((actor, one.to_owned()), by);
        }
        self.written_at_once(actor, other);
        Ok(())
    }

    pub fn disk_remove(&mut self, actor: usize, path: &str) -> Result<()> {
        self.engine_changes(actor, &[path], "remove");
        let Some(file) = self.disks[actor].file(path) else {
            return Err(Fault::Missing);
        };
        let content = file.content.clone();
        let modified = file.modified;
        self.disks[actor].take_out(path);
        self.disks[actor].sweep();
        let by = self.displaced.remove(&(actor, path.to_owned()));
        let newer = by
            .as_ref()
            .is_some_and(|(_, time, _)| *time / SECOND >= modified / SECOND);
        let told = by.as_ref().is_some_and(|(.., told)| *told);
        let by = by.map(|(content, ..)| content);
        let removed = self
            .known
            .get(&content)
            .is_some_and(|known| known.status == Status::Removed);
        if removed
            && (newer || !self.kind.sets_time)
            && (!told || self.forgetful)
            && !self.exists(&content)
        {
            self.free(&content);
        }
        self.engine_destroyed(&content, by.as_ref(), "removing a file here");
        Ok(())
    }

    pub fn disk_flush(&mut self, actor: usize, path: &str) -> Result<()> {
        match self.disks[actor].entry(path) {
            Some(Entry::File(inode)) => {
                if let Some(file) = self.disks[actor].files.get_mut(&inode) {
                    file.flushed = true;
                    for (before, _) in &mut self.pending[actor] {
                        if let Some(old) = before.files.get_mut(&inode) {
                            *old = file.clone();
                        }
                    }
                }
            }
            Some(Entry::Folder) => {}
            Some(Entry::Other) => return Err(Fault::Changed),
            None => return Err(Fault::Missing),
        }
        self.flushed(actor, path);
        Ok(())
    }

    fn lose_answer(&mut self) -> Option<bool> {
        if self.faults.on && self.random.chance(100) {
            self.numbers.lost_answers += 1;
            return Some(self.random.chance(5000));
        }
        None
    }

    pub fn asked<T>(
        &mut self,
        actor: usize,
        what: &dyn Fn() -> String,
        act: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        if self.faults.server_away {
            return Err(Fault::Away);
        }
        let lost = self.lose_answer();
        if lost == Some(false) {
            self.note(|| format!("{actor} {} cut off", what()));
            return Err(Fault::Away);
        }
        let answer = act(self);
        self.note(|| {
            let outcome = answer.as_ref().err().map(|fault| format!("{fault:?}"));
            format!("{actor} {} {}", what(), outcome.unwrap_or_default())
        });
        if lost == Some(true) {
            self.note(|| "  its answer is lost".to_owned());
            return Err(Fault::Away);
        }
        answer
    }

    fn hidden(&self) -> Result<()> {
        if self.faults.server_hidden {
            return Err(Fault::Away);
        }
        Ok(())
    }

    fn check_condition(&self, path: &str, condition: Option<u64>) -> Result<()> {
        match (self.server.entry(path), condition) {
            (None, None) => self.server.need_parent(path),
            (Some(Entry::File(inode)), Some(tag))
                if self
                    .server
                    .files
                    .get(&inode)
                    .is_some_and(|file| file.tag == tag) =>
            {
                Ok(())
            }
            (Some(_), None) => Err(Fault::Exists),
            _ => Err(Fault::Changed),
        }
    }

    fn server_write(
        &mut self,
        path: &str,
        bytes: Content,
        whole: &Content,
        modified: i64,
        exec: bool,
    ) -> u64 {
        let inode = match self.server.inode(path) {
            Some(inode) => inode,
            None => {
                let inode = self.new_file(SERVER, bytes.clone());
                let real = self.server.real(path);
                self.server.names.insert(real, Entry::File(inode));
                inode
            }
        };
        let tag = self.number();
        let step = self.numbers.steps;
        let modified = if self.kind.sets_time {
            if self.kind.coarse_time {
                modified.div_euclid(SECOND) * SECOND
            } else {
                modified
            }
        } else {
            self.server_time()
        };
        let mut old = None;
        if let Some(file) = self.server.files.get_mut(&inode) {
            old = Some(std::mem::replace(&mut file.content, bytes.clone()));
            file.modified = modified;
            file.exec = exec;
            file.tag = tag;
            file.step = step;
            file.by_engine = true;
        }
        if let Some(old) = old {
            self.engine_destroyed(&old, Some(whole), "a write there");
        }
        inode
    }

    pub fn put_begins(
        &mut self,
        actor: usize,
        path: &str,
        bytes: &Content,
        condition: Option<u64>,
        modified: i64,
        exec: bool,
    ) -> Result<()> {
        self.interfere(SERVER, &[path], 400);
        self.hidden()?;
        self.may_reach(SERVER, path)?;
        self.disturbs(SERVER, &[path]);
        self.changed(actor);
        if self.putting.get(path).is_some_and(|by| *by != actor) {
            return Err(Fault::Busy);
        }
        self.check_condition(path, condition)?;
        if self.faults.full[SERVER] && self.random.chance(7000) {
            self.refused_full = true;
            return Err(Fault::Full);
        }
        if !self.kind.atomic_put {
            let shown = self.random.below(bytes.len() + 1);
            self.putting.insert(path.to_owned(), actor);
            self.server_write(path, bytes[..shown].into(), bytes, modified, exec);
        }
        Ok(())
    }

    pub fn put_ends(
        &mut self,
        path: &str,
        bytes: Content,
        condition: Option<u64>,
        modified: i64,
        exec: bool,
    ) -> Result<u64> {
        self.hidden()?;
        if self.kind.atomic_put {
            self.check_condition(path, condition)?;
        } else {
            self.putting.remove(path);
            if self.server.inode(path).is_none() {
                return Err(Fault::Changed);
            }
        }
        Ok(self.server_write(path, bytes.clone(), &bytes, modified, exec))
    }

    pub fn put_over(&mut self, actor: usize) {
        self.putting.retain(|_, by| *by != actor);
    }

    pub fn is_put_to(&self, path: &str) -> bool {
        self.putting
            .keys()
            .any(|put| put == path || within(put, path) || self.server.real(path) == *put)
    }

    pub fn put_later(
        &mut self,
        actor: usize,
        path: &str,
        bytes: Content,
        condition: Option<u64>,
        modified: i64,
        exec: bool,
    ) -> bool {
        if !(self.faults.on && self.kind.atomic_put && self.random.chance(100)) {
            return false;
        }
        self.numbers.lost_answers += 1;
        self.note(|| format!("{actor} put {path} will come late"));
        let due = self.time + self.random.between(0, 600 * SECOND);
        self.late.push((
            due,
            actor,
            Late::Put {
                path: path.to_owned(),
                bytes,
                condition,
                modified,
                exec,
            },
        ));
        true
    }

    pub fn rename_half(&mut self, from: &str, to: &str) -> bool {
        let Some(inode) = self.server.inode(from) else {
            return false;
        };
        let half = self.faults.on
            && self.kind.capabilities.links
            && !self.faults.server_away
            && !self.faults.server_hidden
            && self.may_reach(SERVER, from).is_ok()
            && self.may_reach(SERVER, to).is_ok()
            && self.random.chance(60);
        if half && self.server.add(to, Entry::File(inode)).is_ok() {
            self.disturbs(SERVER, &[to]);
            self.numbers.lost_answers += 1;
            self.note(|| format!("rename {from} {to} is half done"));
            return true;
        }
        false
    }

    pub fn rename_later(&mut self, actor: usize, from: &str, to: &str, replace: bool) -> bool {
        if !(self.faults.on && self.random.chance(60)) {
            return false;
        }
        self.numbers.lost_answers += 1;
        self.note(|| format!("{actor} rename {from} {to} will come late"));
        let due = self.time + self.random.between(0, 1200 * SECOND);
        self.late.push((
            due,
            actor,
            Late::Rename {
                from: from.to_owned(),
                to: to.to_owned(),
                replace,
            },
        ));
        true
    }

    pub fn run_late(&mut self) {
        while let Some(at) = self.late.iter().position(|(due, ..)| *due <= self.time) {
            let (_, actor, late) = self.late.remove(at);
            match late {
                Late::Put {
                    path,
                    bytes,
                    condition,
                    modified,
                    exec,
                } => {
                    let done = self.check_condition(&path, condition);
                    self.note(|| format!("{actor} late put {path} {done:?}"));
                    if done.is_ok() {
                        self.server_write(&path, bytes.clone(), &bytes, modified, exec);
                    }
                }
                Late::Rename { from, to, replace } => {
                    self.disturbs(SERVER, &[&from, &to]);
                    let done = if replace {
                        self.server_replace(actor, &from, &to)
                    } else {
                        self.server.rename(&from, &to)
                    };
                    self.note(|| format!("{actor} late rename {from} {to} {done:?}"));
                }
            }
        }
    }

    pub fn hurry_late(&mut self) {
        for (due, ..) in &mut self.late {
            *due = 0;
        }
        self.run_late();
    }

    pub fn server_rename(
        &mut self,
        actor: usize,
        from: &str,
        to: &str,
        replace: bool,
    ) -> Result<()> {
        self.interfere(SERVER, &[from, to], if replace { 2000 } else { 400 });
        self.hidden()?;
        self.may_reach(SERVER, from)?;
        self.may_reach(SERVER, to)?;
        if within(to, &format!("{OWN}/deleted"))
            && self.is_steady(actor, SERVER, from)
            && self.is_steady(actor, actor, from)
        {
            self.violate(format!("{actor} removed {from} there, which is here"));
        }
        let capabilities = self.kind.capabilities;
        let uploaded =
            within(from, &format!("{OWN}/new")) && capabilities.links && capabilities.replaces;
        if uploaded && !replace || !within(from, OWN) {
            self.can_hold(to);
        }
        self.disturbs(SERVER, &[from, to]);
        self.changed(actor);
        if self.is_put_to(from) || self.is_put_to(to) {
            return Err(Fault::Busy);
        }
        if !replace {
            let shown = self.shown(SERVER, from);
            self.note(|| format!("  {from} is {shown}"));
            self.server.rename(from, to)?;
            self.renamed(to);
            return Ok(());
        }
        self.server_replace(actor, from, to)
    }

    fn server_replace(&mut self, actor: usize, from: &str, to: &str) -> Result<()> {
        let shown = self.shown(SERVER, from);
        self.note(|| format!("  {from} is {shown}"));
        self.server.need_parent(to)?;
        let Some(inode) = self.server.inode(from) else {
            return Err(Fault::Missing);
        };
        if matches!(self.server.entry(to), Some(Entry::Folder | Entry::Other)) {
            return Err(Fault::Changed);
        }
        let displaced = self.server.file(to).cloned();
        self.numbers.replaced_there += u64::from(displaced.is_some());
        self.server.take_out(from);
        let to_real = self.server.real(to);
        self.server.names.insert(to_real, Entry::File(inode));
        if let Some(displaced) = displaced {
            let kept = self.kept.get(&(actor, to.to_owned())).copied();
            if kept.is_some_and(|kept| displaced.step > kept) && !displaced.by_engine {
                self.numbers.gaps += 1;
                self.note(|| format!("  in the gap: {to}"));
                self.free(&displaced.content);
            }
            self.server.sweep();
            let by = self.server.file(to).map(|file| file.content.clone());
            self.engine_destroyed(&displaced.content, by.as_ref(), "a replacing rename there");
        }
        Ok(())
    }

    fn renamed(&mut self, path: &str) {
        if self.kind.tag_survives_rename {
            return;
        }
        let tag = self.number();
        if let Some(inode) = self.server.inode(path)
            && let Some(file) = self.server.files.get_mut(&inode)
        {
            file.tag = tag;
        }
    }

    fn can_hold(&mut self, path: &str) {
        let refused = self.kind.refuses.is_some_and(|no| name(path).contains(no));
        if refused && !within(path, OWN) && self.server.entry(path).is_none() {
            self.violate(format!("made {path} there, which it cannot hold"));
        }
    }

    pub fn server_link(&mut self, actor: usize, from: &str, to: &str) -> Result<()> {
        self.hidden()?;
        self.may_reach(SERVER, from)?;
        self.changed(actor);
        let Some(inode) = self.server.inode(from) else {
            return Err(Fault::Missing);
        };
        self.server.add(to, Entry::File(inode))?;
        let step = self.numbers.steps;
        self.kept.insert((actor, from.to_owned()), step);
        if self.faults.on && self.random.chance(3000) {
            self.pause[actor] = 60;
        }
        Ok(())
    }

    pub fn server_remove(&mut self, path: &str) -> Result<()> {
        self.hidden()?;
        self.changes += 1;
        let Some(file) = self.server.file(path) else {
            return Err(Fault::Missing);
        };
        let content = file.content.clone();
        self.server.take_out(path);
        self.server.sweep();
        let kept = [format!("{OWN}/deleted"), format!("{OWN}/replaced")]
            .iter()
            .any(|folder| within(path, folder));
        if kept {
            let since = name(path)
                .split('-')
                .nth(1)
                .and_then(|at| at.parse::<i64>().ok())
                .unwrap_or(i64::MAX);
            let old = since < (self.clock(SERVER) - 30 * DAY) / SECOND;
            let removed = self
                .known
                .get(&content)
                .is_some_and(|known| known.status == Status::Removed);
            if removed && (old || self.refused_full) && !self.exists(&content) {
                self.free(&content);
            }
        }
        self.engine_destroyed(&content, None, "removing a file there");
        Ok(())
    }

    pub fn server_remove_folder(&mut self, path: &str) -> Result<()> {
        self.interfere(SERVER, &[path], 400);
        self.hidden()?;
        self.may_reach(SERVER, path)?;
        self.changes += 1;
        if self.server.entry(path) != Some(Entry::Folder) {
            return Err(Fault::Missing);
        }
        if !self.server.children(path).is_empty() {
            if self.kind.capabilities.refuses_full_folders {
                return Err(Fault::NotEmpty);
            }
            self.violate(format!("removed a folder there that is not empty: {path}"));
        }
        self.server.take_out(path);
        Ok(())
    }

    pub fn server_make_folder(&mut self, path: &str) -> Result<()> {
        self.hidden()?;
        self.may_reach(SERVER, path)?;
        self.can_hold(path);
        self.changes += 1;
        self.server.add(path, Entry::Folder)
    }
}
