use std::collections::HashMap;
use std::fs;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bande_intents::{
    ComputedList, Describe, Domain, Done, Effect, Find, Found, Intent, Job, Limits, List, Name,
    Owner, Perform, Plan, Record, Ref, Referent, Refs, Refusal, Row, RowKind, Store, Text, Thing,
    Wanted, Words,
};
use bande_l10n::{text, tr};
use bande_monitor::{Catalog, Sampler, SignalError, Snapshot, Stop};
use bande_xdg::{Locale, applications, current_desktops, data_dirs};
use jiff::{SignedDuration, Zoned};

use crate::{APP_ID, FIRST_INTERVAL};

const DOMAIN: &str = "processes";
const PROGRAM: &str = "/usr/bin/bande-monitor";
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const UPTIME: &str = "/proc/uptime";
const FRESH: Duration = Duration::from_secs(2);
const INIT: u32 = 1;
const SESSION_SLICE: &str = "session.slice";
const INIT_SCOPE: &str = "init.scope";
const LOGIN_SCOPE: &str = "session-";
const SCOPE: &str = ".scope";

pub struct App;

impl Referent for App {
    const TYPES: &'static [&'static str] = &["apps.app"];
}

/// A program that runs.
#[derive(Thing)]
#[thing(id = "processes.process", title = text!("Process"))]
pub struct Process {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub app: Option<Ref<App>>,
    /// Percent of one core.
    #[thing(find)]
    pub processor: Option<f64>,
    /// Bytes.
    #[thing(find)]
    pub memory: Option<f64>,
    /// Bytes a second.
    #[thing(find)]
    pub disk: Option<f64>,
    /// Bytes a second.
    #[thing(find)]
    pub network: Option<f64>,
    pub started: Option<Zoned>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Order {
    Processor,
    Memory,
    Disk,
    Network,
}

/// Find processes, those that use the most first.
#[derive(Intent)]
#[intent(id = "processes.find", title = text!("Find Processes"), effects = [Read])]
pub struct FindProcesses {
    /// Words of the name of the process; every process when absent.
    pub text: Option<Text<256>>,
    pub order: Option<Order>,
}

/// Get what processes use.
#[derive(Intent)]
#[intent(id = "processes.get", title = text!("Get Processes"), effects = [Read])]
pub struct GetProcesses {
    pub processes: Refs<Process>,
    pub properties: List<Text<64>, 8>,
}

/// Tell how busy the computer is.
#[derive(Intent)]
#[intent(id = "processes.compute_load", title = text!("Load"), effects = [Read])]
pub struct ComputeLoad {
    /// All of them when empty.
    pub properties: List<Order, 4>,
}

/// How busy the computer is.
#[derive(Record)]
pub struct Load {
    /// Percent of all cores.
    pub processor: Option<f64>,
    /// Bytes.
    pub memory: Option<f64>,
    /// Bytes.
    pub memory_total: Option<f64>,
    /// Bytes a second.
    pub disk: Option<f64>,
    /// Bytes a second.
    pub network: Option<f64>,
}

/// Ask a process to quit, or end it without asking.
#[derive(Intent)]
#[intent(id = "processes.stop", title = text!("Quit Process"), effects = [Disrupt, Critical])]
pub struct StopProcess {
    pub process: Ref<Process>,
    /// End it without asking; what is not saved is lost.
    pub force: bool,
}

#[derive(Debug, Clone)]
struct Used {
    id: Id,
    name: String,
    app: Option<String>,
    processor: f64,
    memory: f64,
    disk: f64,
    network: f64,
}

impl Used {
    fn value(&self, order: Order) -> f64 {
        match order {
            Order::Processor => self.processor,
            Order::Memory => self.memory,
            Order::Disk => self.disk,
            Order::Network => self.network,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Id {
    pid: u32,
    start_ticks: u64,
}

impl Id {
    fn reference(self, boot: &str) -> Ref<Process> {
        let Self { pid, start_ticks } = self;
        Ref::new(&format!("{boot}-{pid:x}-{start_ticks:x}"))
    }

    fn of(reference: &Ref<Process>, boot: &str) -> Option<Self> {
        let mut parts = reference
            .token()
            .strip_prefix(boot)?
            .strip_prefix('-')?
            .split('-');
        let id = Self {
            pid: u32::from_str_radix(parts.next()?, 16).ok()?,
            start_ticks: u64::from_str_radix(parts.next()?, 16).ok()?,
        };
        parts.next().is_none().then_some(id)
    }
}

struct Measured {
    at: Instant,
    used: HashMap<Id, Used>,
}

pub struct Processes {
    boot: String,
    measured: Mutex<Option<Measured>>,
}

fn unread(error: &std::io::Error) -> Refusal {
    Refusal::failed(error.to_string())
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("This process has ended"))
}

fn sample() -> Result<Snapshot, Refusal> {
    let mut sampler = Sampler::live();
    sampler.measure_footprint(true);
    sampler.measure_disk(true);
    sampler.measure_network(true);
    sampler.sample().map_err(|error| unread(&error))?;
    std::thread::sleep(FIRST_INTERVAL);
    sampler.sample().map_err(|error| unread(&error))
}

fn used(snapshot: &Snapshot) -> HashMap<Id, Used> {
    let catalog = Catalog::new(&applications(
        &data_dirs(),
        Locale::from_env().as_ref(),
        &current_desktops(),
    ));
    let mut apps = HashMap::new();
    for group in catalog.group(&snapshot.processes) {
        let Some(app) = group.app else { continue };
        for member in group.members {
            apps.insert(member, app.id.clone());
        }
    }
    let processes = snapshot.processes.iter().enumerate();
    processes
        .map(|(index, process)| {
            let id = Id {
                pid: process.pid,
                start_ticks: process.start_ticks,
            };
            let disk = process.disk.unwrap_or_default();
            let network = process.network.unwrap_or_default();
            let used = Used {
                id,
                name: process.identity.name.clone(),
                app: apps.remove(&index),
                processor: f64::from(process.cpu_percent),
                memory: process.footprint.unwrap_or(process.resident) as f64,
                disk: disk.read_per_second + disk.written_per_second,
                network: network.received_per_second + network.sent_per_second,
            };
            (id, used)
        })
        .collect()
}

fn started(id: Id) -> Option<Zoned> {
    let uptime = fs::read_to_string(UPTIME)
        .inspect_err(|error| tracing::warn!("cannot read {UPTIME}: {error}"))
        .ok()?;
    let Some(uptime) = uptime
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse::<f64>().ok())
    else {
        tracing::warn!("cannot read the uptime in {UPTIME}");
        return None;
    };
    let after = id.start_ticks as f64 / rustix::param::clock_ticks_per_second() as f64;
    SignedDuration::try_from_secs_f64(uptime - after)
        .and_then(|ago| Zoned::now().checked_sub(ago))
        .inspect_err(|error| tracing::warn!("cannot tell when process {} started: {error}", id.pid))
        .ok()
}

impl Processes {
    fn open() -> Result<Self, Refusal> {
        let boot = fs::read_to_string(BOOT_ID).map_err(|error| unread(&error))?;
        Ok(Self {
            boot: boot.trim().replace('-', ""),
            measured: Mutex::default(),
        })
    }

    fn measured(&self) -> Result<MutexGuard<'_, Option<Measured>>, Refusal> {
        let mut measured = self.measured.lock().unwrap_or_else(PoisonError::into_inner);
        let fresh = measured
            .as_ref()
            .is_some_and(|measured| measured.at.elapsed() < FRESH);
        if !fresh {
            *measured = Some(Measured {
                used: used(&sample()?),
                at: Instant::now(),
            });
        }
        Ok(measured)
    }

    fn find(&self, reference: &Ref<Process>, limits: &Limits) -> Result<Used, Refusal> {
        let id = Id::of(reference, &self.boot)
            .filter(|_| limits.covers(DOMAIN, reference.as_str()))
            .ok_or_else(gone)?;
        let measured = self.measured()?;
        let found = measured
            .as_ref()
            .and_then(|measured| measured.used.get(&id));
        found.cloned().ok_or_else(gone)
    }
}

impl Store for Processes {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        Err(Refusal::not_found(reference.to_owned()))
    }
}

impl Find<Processes> for FindProcesses {
    type Thing = Process;

    fn find(self, processes: &Processes, limits: &Limits) -> Result<Found<Process>, Refusal> {
        let order = self.order.unwrap_or(Order::Processor);
        let wanted = self.text.map(|text| text.0.to_lowercase());
        let words: Vec<&str> = wanted
            .iter()
            .flat_map(|text| text.split_whitespace())
            .collect();
        let measured = processes.measured()?;
        let mut found: Vec<&Used> = measured
            .iter()
            .flat_map(|measured| measured.used.values())
            .filter(|used| {
                let name = used.name.to_lowercase();
                words.iter().all(|word| name.contains(word))
            })
            .collect();
        found.sort_by(|a, b| {
            b.value(order)
                .total_cmp(&a.value(order))
                .then(a.id.pid.cmp(&b.id.pid))
        });
        Ok(Found::new(
            found
                .into_iter()
                .map(|used| used.id.reference(&processes.boot))
                .filter(|reference| limits.covers(DOMAIN, reference.as_str()))
                .collect(),
        ))
    }
}

impl Describe<Process> for Processes {
    fn describe(
        &self,
        reference: &Ref<Process>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Process, Refusal> {
        let used = self.find(reference, limits)?;
        let name = Name::new(&used.name);
        Ok(Process {
            reference: reference.clone(),
            title: name.clone(),
            name: Some(name),
            app: used.app.as_deref().map(Ref::new),
            processor: Some(used.processor),
            memory: Some(used.memory),
            disk: Some(used.disk),
            network: Some(used.network),
            started: match wanted.has("started") {
                true => started(used.id),
                false => None,
            },
        })
    }
}

impl Perform<Processes> for ComputeLoad {
    type Prepared = Vec<Order>;
    type Output = ComputedList<Load>;

    fn prepare(self, _owner: &Processes, _limits: &Limits) -> Result<Plan<Vec<Order>>, Refusal> {
        Ok(Plan {
            effects: vec![Effect::Read],
            summary: tr!("Load"),
            rows: vec![Row::new(RowKind::Text, tr!("Load"), tr!("The computer"))],
            references: Vec::new(),
            prepared: self.properties.0,
        })
    }

    fn perform(
        wanted: Vec<Order>,
        _owner: &Processes,
        _job: &Job,
    ) -> Result<Done<ComputedList<Load>>, Refusal> {
        let snapshot = sample()?;
        let has = |order: Order| wanted.is_empty() || wanted.contains(&order);
        let memory = has(Order::Memory);
        let network = snapshot
            .interfaces
            .iter()
            .map(|interface| interface.received_per_second + interface.sent_per_second)
            .sum();
        let disk = snapshot.disk.read_per_second + snapshot.disk.written_per_second;
        let busy = f64::from(snapshot.cpu.user + snapshot.cpu.system);
        Ok(Done::new(ComputedList(vec![Load {
            processor: has(Order::Processor).then_some(busy * 100.0),
            memory: memory.then_some(snapshot.memory.used as f64),
            memory_total: memory.then_some(snapshot.memory.total as f64),
            disk: has(Order::Disk).then_some(disk),
            network: has(Order::Network).then_some(network),
        }])))
    }
}

fn is_the_sessions(id: Id) -> Result<bool, Refusal> {
    if id.pid == INIT || id.pid == std::process::id() {
        return Ok(true);
    }
    let group =
        fs::read_to_string(format!("/proc/{}/cgroup", id.pid)).map_err(|error| {
            match error.kind() {
                std::io::ErrorKind::NotFound => gone(),
                _ => unread(&error),
            }
        })?;
    Ok(group.trim().rsplit('/').any(|part| {
        part == SESSION_SLICE
            || part == INIT_SCOPE
            || (part.starts_with(LOGIN_SCOPE) && part.ends_with(SCOPE))
    }))
}

impl Perform<Processes> for StopProcess {
    type Prepared = (Id, bool);
    type Output = ();

    fn prepare(self, processes: &Processes, limits: &Limits) -> Result<Plan<(Id, bool)>, Refusal> {
        let used = processes.find(&self.process, limits)?;
        refuse_the_sessions(used.id)?;
        let shown = Name::new(&used.name).as_str().to_owned();
        let summary = match self.force {
            true => tr!("End without asking: {process}", process = shown.as_str()),
            false => tr!("Quit: {process}", process = shown.as_str()),
        };
        let mut rows = vec![Row::new(RowKind::Thing, tr!("Process"), shown)];
        if self.force {
            rows.push(Row::new(
                RowKind::Loss,
                tr!("Process"),
                tr!("What is not saved is lost"),
            ));
        }
        Ok(Plan {
            effects: vec![match self.force {
                true => Effect::Critical,
                false => Effect::Disrupt,
            }],
            summary,
            rows,
            references: vec![self.process.to_string()],
            prepared: (used.id, self.force),
        })
    }

    fn perform(
        (id, force): (Id, bool),
        _processes: &Processes,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        refuse_the_sessions(id)?;
        let how = match force {
            true => Stop::ForceQuit,
            false => Stop::Quit,
        };
        bande_monitor::stop(id.pid, id.start_ticks, how).map_err(|error| match error {
            SignalError::PermissionDenied => {
                Refusal::failed(tr!("This process belongs to another user"))
            }
            SignalError::Exited => gone(),
            SignalError::Failed(error) => unread(&error),
        })?;
        Ok(Done::new(()))
    }
}

fn refuse_the_sessions(id: Id) -> Result<(), Refusal> {
    match is_the_sessions(id)? {
        true => Err(Refusal::failed(tr!(
            "The session needs this process. Log out instead."
        ))),
        false => Ok(()),
    }
}

pub fn owner() -> Owner {
    Owner::new(APP_ID, PROGRAM).with(
        Domain::new(|_| Processes::open())
            .find::<FindProcesses>()
            .get::<GetProcesses, Process>()
            .perform::<ComputeLoad>()
            .perform::<StopProcess>(),
    )
}
