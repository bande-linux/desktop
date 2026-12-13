#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "simulator/people.rs"]
mod people;
#[path = "simulator/random.rs"]
mod random;
#[path = "simulator/sides.rs"]
mod sides;
#[path = "simulator/tree.rs"]
mod tree;
#[path = "simulator/world.rs"]
mod world;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use bande_sync::{
    Answer, Brake, Event, Held, Look, Pair, Place, Report, Result, Settings, State, Store,
};
use rusqlite::{Connection, OpenFlags};

use people::bande_sync_own;
use random::Random;
use sides::{SimBackend, SimDisk};
use tree::{Entry, Tree};
use world::{Crash, DAY, Go, Numbers, SECOND, SERVER, Shared, Status, World};

const STEPS: u64 = 8_000;

type SimPair = Pair<SimDisk, SimBackend>;
type Ended = (SimPair, Result<Report>);

struct Computer {
    keeper: Connection,
    database: String,
    pair: Option<SimPair>,
    running: Option<JoinHandle<Ended>>,
    brake: Option<Brake>,
    held: BTreeSet<(String, Held)>,
    done: bool,
    saved: bool,
}

static WORLDS: AtomicU64 = AtomicU64::new(0);

fn connect(database: &str) -> Connection {
    Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .unwrap()
}

const TABLES: [&str; 11] = [
    "meta",
    "records",
    "past",
    "intended",
    "staged",
    "taking",
    "trashing",
    "kept",
    "conflicts",
    "events",
    "allowed",
];

impl Computer {
    fn new(actor: usize) -> Self {
        let number = WORLDS.fetch_add(1, Ordering::Relaxed);
        let database = format!("file:sync-{number}-{actor}?mode=memory&cache=shared");
        Self {
            keeper: connect(&database),
            database,
            pair: None,
            running: None,
            brake: None,
            held: BTreeSet::new(),
            done: false,
            saved: false,
        }
    }

    fn pair(&self, shared: &Arc<Shared>, actor: usize) -> SimPair {
        Pair::new(
            SimDisk {
                shared: Arc::clone(shared),
                actor,
            },
            SimBackend {
                shared: Arc::clone(shared),
                actor,
            },
            Store::on(connect(&self.database)).unwrap(),
            Settings {
                computer: format!("c{actor}"),
                left_out: Vec::new(),
            },
            Box::new(move |at| format!("from c{actor}, {}", at / SECOND / 60)),
        )
    }

    fn agreed(&self) -> BTreeSet<(u64, i64, [u8; 32])> {
        let mut statement = self
            .keeper
            .prepare(
                "SELECT inode, changed, digest FROM records
                 WHERE inode IS NOT NULL AND changed + 3000000000 < here_at",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?.cast_unsigned(),
                    row.get(1)?,
                    row.get(2)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn save(&mut self) {
        if !self.saved {
            self.keeper
                .execute_batch("ATTACH ':memory:' AS old")
                .unwrap();
        }
        for table in TABLES {
            self.keeper
                .execute_batch(&format!(
                    "DROP TABLE IF EXISTS old.{table}; CREATE TABLE old.{table} AS SELECT * FROM main.{table};"
                ))
                .unwrap();
        }
        self.saved = true;
    }

    fn restore(&mut self) -> bool {
        if self.saved {
            for table in TABLES {
                self.keeper
                    .execute_batch(&format!(
                        "DELETE FROM main.{table}; INSERT INTO main.{table} SELECT * FROM old.{table};"
                    ))
                    .unwrap();
            }
        }
        self.saved
    }
}

struct Ending(Arc<Shared>, usize);

impl Drop for Ending {
    fn drop(&mut self) {
        self.0.ended(self.1);
    }
}

struct Simulation {
    shared: Arc<Shared>,
    computers: [Computer; 2],
    random: Random,
    backups: [Option<Tree>; 3],
}

impl Simulation {
    fn new(seed: u64, trace: bool) -> Self {
        let shared = Shared::new(World::new(seed, trace));
        let simulation = Self {
            computers: [Computer::new(0), Computer::new(1)],
            random: Random::new(seed ^ 0xabcd_ef01),
            backups: [None, None, None],
            shared,
        };
        simulation.set_up();
        simulation
    }

    fn set_up(&self) {
        let both = [0, 1].map(|actor| {
            let pair = self.computers[actor].pair(&self.shared, actor);
            let shared = Arc::clone(&self.shared);
            shared.starting(actor);
            std::thread::spawn(move || {
                let _ending = Ending(shared, actor);
                while pair.set_up(&format!("{actor}").repeat(32)).is_err() {}
            })
        });
        for actor in [0, 1] {
            self.shared.wait_first(actor);
        }
        let mut random = self.random.clone();
        while !(self.shared.has_ended(0) && self.shared.has_ended(1)) {
            self.shared.grant_if_running(random.below(2), Go::Steps(1));
        }
        for thread in both {
            thread.join().unwrap();
        }
    }

    fn world<T>(&self, act: impl FnOnce(&mut World) -> T) -> T {
        self.shared.with(act)
    }

    fn start(&mut self, actor: usize, look: Look) {
        let computer = &mut self.computers[actor];
        assert!(computer.running.is_none());
        let mut pair = match computer.pair.take() {
            Some(pair) => pair,
            None => computer.pair(&self.shared, actor),
        };
        let shared = Arc::clone(&self.shared);
        shared.starting(actor);
        shared.with(|world| {
            world.numbers.runs += 1;
            world.begins(actor);
            world.note(|| format!("{actor} starts a run {look:?}"));
        });
        computer.running = Some(std::thread::spawn(move || {
            let _ending = Ending(shared, actor);
            let report = pair.run(&look);
            (pair, report)
        }));
        self.shared.wait_first(actor);
    }

    fn go(&mut self, actor: usize, go: Go) {
        self.shared.grant_if_running(actor, go);
        if self.shared.has_ended(actor) {
            self.collect(actor);
        }
    }

    fn collect(&mut self, actor: usize) {
        let computer = &mut self.computers[actor];
        let Some(thread) = computer.running.take() else {
            return;
        };
        let ended = thread.join();
        self.shared.with(|world| {
            if let Ok((_, Ok(report))) = &ended {
                world.check_brake(actor, report);
            }
            world.steady[actor] = None;
        });
        match ended {
            Ok((pair, report)) => {
                computer.pair = Some(pair);
                let report = report.unwrap_or_else(|fault| {
                    self.shared
                        .with(|world| world.violate(format!("a run failed: {fault:?}")));
                    panic!("a run failed: {fault:?}")
                });
                computer.done = report.state == State::Done;
                computer.held = report.held.clone();
                computer.brake = match report.state {
                    State::Braked(ref brake) => Some(brake.clone()),
                    _ => None,
                };
                self.shared.with(|world| {
                    world.numbers.conflicts += report.conflicts as u64;
                    world.numbers.brakes += u64::from(matches!(report.state, State::Braked(_)));
                    world.note(|| format!("{actor} ends: {report:?}"));
                });
            }
            Err(payload) if payload.is::<Crash>() => {
                computer.pair = None;
                self.shared.with(|world| {
                    world.put_over(actor);
                    world.numbers.crashes += 1;
                    world.note(|| format!("{actor} crashes"));
                });
            }
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn answer(&mut self, actor: usize, answer: Answer) {
        if self.computers[actor].running.is_some() {
            return;
        }
        let Some(brake) = self.computers[actor].brake.take() else {
            return;
        };
        let pair = match self.computers[actor].pair.take() {
            Some(pair) => pair,
            None => self.computers[actor].pair(&self.shared, actor),
        };
        self.world(|world| {
            world.note(|| format!("{actor} answers {answer:?} to {brake:?}"));
            if answer == Answer::PutBack && brake.kind != Event::Deleted {
                for path in &brake.paths {
                    let place = match brake.side {
                        Place::There => actor,
                        Place::Here => SERVER,
                    };
                    world.put_back(path, place);
                }
            }
        });
        let shared = Arc::clone(&self.shared);
        shared.starting(actor);
        let thread = std::thread::spawn(move || {
            let _ending = Ending(shared, actor);
            let answered = pair.answer(&brake, answer);
            (pair, answered)
        });
        self.shared.wait_first(actor);
        while !self.shared.has_ended(actor) {
            self.world(|world| world.pause = [0; 2]);
            self.shared.grant_if_running(actor, Go::Steps(50));
        }
        match thread.join() {
            Ok((pair, answered)) => {
                self.world(|world| world.note(|| format!("  answered: {answered:?}")));
                self.computers[actor].pair = Some(pair);
            }
            Err(payload) if payload.is::<Crash>() => {}
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn some_look(&mut self, actor: usize) -> Look {
        let here = self.random.chance(3000).then(|| {
            let folders = self.world(|world| {
                world.disks[actor]
                    .names
                    .iter()
                    .filter(|(_, entry)| **entry == Entry::Folder)
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>()
            });
            let mut some = folders
                .into_iter()
                .filter(|_| self.random.chance(5000))
                .collect::<BTreeSet<_>>();
            if self.random.chance(5000) {
                some.insert(String::new());
            }
            some
        });
        Look {
            here,
            skip_there: self.random.chance(2000),
            reread: self.random.below(3),
        }
    }

    fn mishap(&mut self) {
        let actor = self.random.below(2);
        match self.random.below(100) {
            0..=19 => {
                if self.computers[actor].running.is_some() {
                    self.world(|world| world.pause = [0; 2]);
                    let after = self.random.chance(5000);
                    self.go(actor, Go::Crash { after });
                    while self.computers[actor].running.is_some() {
                        self.go(actor, Go::Crash { after: false });
                    }
                    if self.random.chance(4000) && self.world(|world| world.power_cuts) {
                        let agreed = self.computers[actor].agreed();
                        self.world(|world| world.power_cut(actor, &agreed));
                    }
                }
            }
            20..=34 => self.world(|world| world.faults.server_away = !world.faults.server_away),
            35..=39 => self.world(|world| world.faults.server_hidden = !world.faults.server_hidden),
            40..=43 => {
                let idle = self.computers[actor].running.is_none();
                self.world(|world| {
                    if idle {
                        world.faults.gone[actor] = !world.faults.gone[actor];
                    }
                });
            }
            44..=47 => {
                let idle = self.computers[actor].running.is_none();
                self.world(|world| {
                    if idle {
                        world.faults.other_root[actor] = !world.faults.other_root[actor];
                    }
                });
            }
            48..=60 => {
                let place = self.random.below(3);
                self.world(|world| world.faults.full[place] = !world.faults.full[place]);
            }
            61..=68 => {
                let place = self.random.below(3);
                let idle = place == SERVER || self.computers[place].running.is_none();
                if idle {
                    self.backups[place] = Some(self.world(|world| world.tree(place).clone()));
                }
            }
            69..=71 => {
                let place = self.random.below(3);
                let idle = if place == SERVER {
                    true
                } else {
                    self.computers[place].running.is_none()
                };
                if idle
                    && self.world(|world| world.restores_backups)
                    && let Some(backup) = &self.backups[place]
                {
                    self.shared
                        .with(|world| world.restore_backup(place, backup));
                }
            }
            72..=76 => {
                if self.computers[actor].running.is_none() {
                    self.computers[actor].pair = None;
                    self.computers[actor].save();
                }
            }
            77 => {
                let restores = self.world(|world| world.restores_databases);
                if restores && self.computers[actor].running.is_none() {
                    self.computers[actor].pair = None;
                    if self.computers[actor].restore() {
                        self.world(|world| {
                            world.forgetful = true;
                            world.note(|| format!("{actor}'s database is restored"));
                        });
                    }
                }
            }
            78..=80 => {
                let jump =
                    self.random.between(0, 3 * 3600) * SECOND + self.random.between(0, SECOND);
                self.world(|world| world.time += jump);
            }
            81 => {
                let jump = self.random.between(1, 40) * DAY;
                self.world(|world| world.time += jump);
            }
            82 => {
                let place = self.random.below(3);
                let skew = self.random.between(-3600 * SECOND, 3600 * SECOND);
                self.world(|world| {
                    world.note(|| format!("the clock of {place} is set"));
                    world.skew[place] = skew;
                });
            }
            _ => self.world(|world| world.time += SECOND),
        }
    }

    fn busy_time(&mut self, rounds: usize) {
        self.world(|world| world.faults.on = true);
        for _ in 0..rounds {
            if self.random.chance(400) {
                self.world(|world| {
                    world.faults = world::Faults {
                        on: true,
                        ..world::Faults::default()
                    };
                });
            }
            match self.random.below(100) {
                0..=14 => self.world(|world| {
                    world.numbers.steps += 1;
                    world.note_seen();
                    world.someone_does_something();
                }),
                15..=18 => self.mishap(),
                19..=22 => {
                    let pause = self.random.between(0, 8 * SECOND);
                    self.world(|world| {
                        world.time += pause;
                        world.run_late();
                    });
                }
                23..=27 => {
                    let actor = self.random.below(2);
                    if self.computers[actor].running.is_none() {
                        let look = self.some_look(actor);
                        self.start(actor, look);
                    }
                }
                28 => {
                    let actor = self.random.below(2);
                    match self.random.below(10) {
                        0..=5 => self.answer(actor, Answer::Continue),
                        6..=8 => self.answer(actor, Answer::PutBack),
                        _ => {}
                    }
                }
                _ => {
                    let mut actor = self.random.below(2);
                    let paused = self.world(|world| {
                        let left = world.pause[actor];
                        world.pause[actor] = left.saturating_sub(1);
                        left > 0
                    });
                    if paused {
                        actor = 1 - actor;
                        if self.computers[actor].running.is_none() {
                            self.start(actor, Look::default());
                        }
                    }
                    if self.computers[actor].running.is_some() {
                        let steps = self.random.below(12) + 1;
                        self.go(actor, Go::Steps(steps));
                    }
                }
            }
            self.check();
        }
    }

    fn check(&self) {
        if let Some(violation) = self.world(|world| world.violation.clone()) {
            panic!("{violation}");
        }
    }

    fn finish_run(&mut self, actor: usize) {
        let mut turns = 0;
        while self.computers[actor].running.is_some() {
            turns += 1;
            if turns > 100 {
                self.world(|world| world.violate("a run does not end".to_owned()));
            }
            self.go(actor, Go::Steps(1000));
            self.check();
        }
    }

    fn quiet(&mut self) {
        self.world(|world| {
            world.numbers.quiets += 1;
            world.note(|| "everything is quiet".to_owned());
            world.faults = world::Faults::default();
            world.crash_soon = [false; 2];
            world.pause = [0; 2];
        });
        for actor in [0, 1] {
            self.finish_run(actor);
        }
        self.world(|world| {
            world.hurry_late();
            if world.random.chance(5000) {
                world.unreadable.iter_mut().for_each(BTreeSet::clear);
            }
            let there = &world.server;
            world.unreadable[SERVER].retain(|path| there.entry(path) == Some(Entry::Folder));
            for place in [0, 1, SERVER] {
                for _ in 0..40 {
                    world.end_writing(place);
                }
            }
            for actor in 0..2 {
                while !world.disks[actor].hidden.is_empty() {
                    world.show(actor);
                }
                let others = world.disks[actor]
                    .names
                    .iter()
                    .filter(|(_, entry)| **entry == Entry::Other)
                    .map(|(path, _)| path.clone())
                    .collect::<Vec<_>>();
                for path in others {
                    world.disks[actor].take_out(&path);
                }
                if world.disks[actor].inode("u.db-wal").is_some() {
                    world.close_database(actor);
                }
            }
        });
        self.check();
        let mut still = 0;
        let mut rounds = 0;
        while still < 4 {
            rounds += 1;
            if rounds > 120 {
                self.world(|world| world.violate("it does not come to rest".to_owned()));
                self.check();
            }
            let actor = rounds % 2;
            self.world(|world| {
                world.time += 60 * SECOND;
                world.run_late();
            });
            let before = self.world(|world| world.changes);
            self.start(actor, Look::default());
            self.finish_run(actor);
            let done = self.computers[actor].done;
            self.answer(actor, Answer::Continue);
            let after = self.world(|world| world.changes);
            let held = &self.computers[actor].held;
            let tries_again = held.iter().any(|(_, why)| *why == Held::Failed);
            still = if (after == before || tries_again) && done {
                still + 1
            } else {
                0
            };
        }
        self.compare_sides();
        self.check_unreadable();
        self.check();
    }

    fn check_unreadable(&self) {
        for actor in [0, 1] {
            let held = &self.computers[actor].held;
            self.world(|world| {
                for path in &world.unreadable[actor].clone() {
                    let told = held.iter().any(|(known, why)| {
                        known == path && *why == Held::Unreadable || tree::within(path, known)
                    });
                    if world.disks[actor].entry(path) == Some(Entry::Folder) && !told {
                        world.violate(format!("{actor} does not say {path} is unreadable"));
                    }
                }
            });
        }
    }

    fn view(&self, place: usize) -> BTreeMap<String, Option<(String, bool)>> {
        let held = self
            .computers
            .iter()
            .flat_map(|computer| &computer.held)
            .filter(|(path, why)| {
                *why != Held::Name || !self.world(|world| world.server.names.contains_key(path))
            })
            .map(|(path, _)| path.clone())
            .collect::<Vec<_>>();
        let is_held = |path: &str| {
            held.iter()
                .any(|held| held == path || tree::within(path, held) || tree::within(held, path))
        };
        self.world(|world| {
            let exec = world.kind.capabilities.exec;
            let mut apart = BTreeSet::new();
            for disk in &world.disks {
                for (path, entry) in &disk.names {
                    if let Entry::File(inode) = entry
                        && is_held(path)
                    {
                        apart.insert(disk.files[inode].content.clone());
                    }
                }
            }
            let mut skipped = Vec::new();
            for tree in [&world.server, &world.disks[0], &world.disks[1]] {
                for (path, entry) in &tree.names {
                    if let Entry::File(inode) = entry
                        && apart.contains(&tree.files[inode].content)
                    {
                        skipped.push(path.clone());
                    }
                }
            }
            let tree = world.tree(place).clone();
            tree.names
                .iter()
                .filter(|(path, _)| {
                    !bande_sync_own(path)
                        && !is_held(path)
                        && !skipped
                            .iter()
                            .any(|skipped| skipped == *path || tree::within(skipped, path))
                })
                .map(|(path, entry)| {
                    let file = match entry {
                        Entry::File(inode) => {
                            let file = &tree.files[inode];
                            let text = String::from_utf8_lossy(&file.content).into_owned();
                            Some((text, exec && file.exec))
                        }
                        _ => None,
                    };
                    (path.clone(), file)
                })
                .collect()
        })
    }

    fn compare_sides(&self) {
        let views = [0, 1, 2].map(|place| self.view(place));
        for actor in [0, 1] {
            if views[actor] != views[SERVER] {
                let differing = views[actor]
                    .iter()
                    .filter(|(path, item)| views[SERVER].get(*path) != Some(item))
                    .chain(
                        views[SERVER]
                            .iter()
                            .filter(|(path, item)| views[actor].get(*path) != Some(item)),
                    )
                    .collect::<Vec<_>>();
                self.world(|world| {
                    world.violate(format!(
                        "computer {actor} and the server differ: {differing:?}"
                    ));
                });
            }
        }
        self.world(|world| {
            let reachable = world.unreadable.iter().all(BTreeSet::is_empty);
            let mut unseen = Vec::new();
            for (content, known) in &world.known {
                let text = String::from_utf8_lossy(content).into_owned();
                if known.status != Status::Free && !world.exists(content) {
                    unseen.push(format!("{text} is nowhere ({known:?})"));
                }
                let in_view = [&world.server, &world.disks[0], &world.disks[1]]
                    .iter()
                    .any(|tree| {
                        tree.names.iter().any(|(path, entry)| {
                            !bande_sync_own(path)
                                && matches!(entry, Entry::File(inode)
                                    if tree.files[inode].content == *content)
                        })
                    });
                if known.status == Status::Live && !in_view && !world.forgetful && reachable {
                    unseen.push(format!("{text} is out of view"));
                }
            }
            unseen.sort();
            if !unseen.is_empty() {
                world.violate(format!("{unseen:?}"));
            }
            world
                .known
                .retain(|content, known| known.status != Status::Free && !content.is_empty());
        });
    }
}

fn simulate(seed: u64, steps: u64, trace: bool) -> Numbers {
    let mut simulation = Simulation::new(seed, trace);
    let shared = Arc::clone(&simulation.shared);
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        while simulation.world(|world| world.numbers.steps) < steps {
            let rounds = 500 + simulation.random.below(2500);
            simulation.busy_time(rounds);
            simulation.quiet();
        }
        simulation.world(|world| world.numbers)
    }));
    match ran {
        Ok(numbers) => numbers,
        Err(_) => {
            let (violation, step, trace) = shared.with(|world| {
                (
                    world.violation.clone(),
                    world.numbers.steps,
                    world.trace.take().unwrap_or_default(),
                )
            });
            for line in trace {
                eprintln!("{line}");
            }
            std::mem::forget(simulation);
            panic!("seed {seed}, at step {step}: {violation:?}");
        }
    }
}

const FOUND: [u64; 48] = [
    50002, 50004, 50013, 50014, 50021, 50033, 50039, 50054, 50084, 50099, 50103, 50145, 50200,
    50217, 50289, 50413, 50657, 50795, 52298, 72686, 80767, 80990, 81178, 83585, 2571, 303133,
    306672, 309403, 310301, 310415, 700099, 700148, 700154, 700210, 700244, 700294, 700365, 700387,
    700392, 700448, 700509, 700522, 700575, 700589, 700596, 702410, 705068, 901685,
];

#[test]
fn nothing_is_lost_and_all_sides_come_to_agree() {
    for seed in FOUND.into_iter().chain(0..4) {
        simulate(seed, STEPS, false);
    }
}

#[test]
#[ignore = "takes long; RUST_SYNC_SEED tells what one seed does, RUST_SYNC_FROM, _SEEDS and _STEPS choose others"]
fn nothing_is_lost_in_the_long_run() {
    let number = |name: &str, otherwise| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(otherwise)
    };
    let steps = number("RUST_SYNC_STEPS", STEPS);
    if let Ok(seed) = std::env::var("RUST_SYNC_SEED") {
        let numbers = simulate(seed.parse().unwrap(), steps, true);
        eprintln!("{numbers:?}");
        return;
    }
    let from = number("RUST_SYNC_FROM", 1000);
    let next = AtomicU64::new(from);
    let end = from + number("RUST_SYNC_SEEDS", 1000);
    let total = Mutex::new((Numbers::default(), Vec::new()));
    std::panic::set_hook(Box::new(|_| {}));
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                loop {
                    let seed = next.fetch_add(1, Ordering::Relaxed);
                    if seed >= end {
                        break;
                    }
                    let ran = std::panic::catch_unwind(|| simulate(seed, steps, false));
                    let mut total = total.lock().unwrap();
                    match ran {
                        Ok(numbers) => total.0.add(&numbers),
                        Err(payload) => {
                            let what = payload
                                .downcast_ref::<String>()
                                .cloned()
                                .unwrap_or_default();
                            eprintln!("{what}");
                            total.1.push(seed);
                        }
                    }
                }
            });
        }
    });
    let (numbers, failed) = total.into_inner().unwrap();
    let _ = std::panic::take_hook();
    eprintln!("{numbers:?}");
    assert!(failed.is_empty(), "seeds that failed: {failed:?}");
}
