use std::time::Duration;

use bande_bus::logind::{self, ManagerProxyBlocking};
use bande_intents::{
    Describe, Done, Effect, Intent, Job, Limits, List, Name, Perform, Plan, Ref, Refusal, Row,
    RowKind, Store, Text, Thing, Undo, Wanted, Words,
};
use bande_l10n::{text, tr};
use bande_status::devices::battery;
use bande_status::session::facts;
use bande_status::status::Power;
use jiff::Span;
use zbus::blocking::Connection;

use crate::awake::{self, is_awake};

const DOMAIN: &str = "session";
const ONLY: &str = "only";
const AWAKE: &str = "awake";
const BLOCKERS: &str = "blockers";
const BLOCK: &str = "block";
const BLOCKED: [&str; 2] = ["sleep", "shutdown"];
const LISTED: usize = 100;
const BLOCKER_TEXT: usize = 255;

/// The session, and the computer it is on.
#[derive(Thing)]
#[thing(id = "session.session", title = text!("Session"))]
pub struct Session {
    pub reference: Ref<Self>,
    pub title: Name,
    /// Percent.
    pub battery: Option<i64>,
    pub charging: Option<bool>,
    pub battery_left: Option<Span>,
    pub uptime: Option<Span>,
    /// Whether it was asked to stay awake.
    pub awake: Option<bool>,
    pub version: Option<Text<255>>,
    /// What keeps the computer from sleeping, shutting down or restarting.
    pub blockers: Option<List<Text<BLOCKER_TEXT>, LISTED>>,
    pub computer: Option<Name>,
    pub processor: Option<Name>,
    /// Bytes.
    pub memory: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum How {
    Lock,
    Sleep,
}

/// Get facts about the session and the computer.
#[derive(Intent)]
#[intent(id = "session.get", title = text!("Get Session"), effects = [Read])]
pub struct Get {
    pub properties: List<Text<64>, 32>,
}

/// Lock the screen, or put the computer to sleep.
#[derive(Intent)]
#[intent(
    id = "session.pause",
    title = text!("Lock or Sleep"),
    effects = [Change, Disrupt],
    phrases = [
        phrase(text!("lock"), how = "lock"),
        phrase(text!("sleep"), how = "sleep")
    ]
)]
pub struct Pause {
    pub how: How,
}

/// Keep the computer from sleeping by itself for four hours; the screen still locks.
#[derive(Intent)]
#[intent(
    id = "session.start_awake",
    title = text!("Stay Awake"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("stay awake"))]
)]
pub struct StartAwake {}

/// Let the computer sleep by itself again.
#[derive(Intent)]
#[intent(id = "session.stop_awake", title = text!("Stop Staying Awake"), effects = [Change], undo)]
pub struct StopAwake {}

/// The session.
pub struct Sessions {
    connection: Connection,
}

impl Sessions {
    pub(crate) fn new(connection: Connection) -> Self {
        Self { connection }
    }
}

fn only() -> Ref<Session> {
    Ref::new(ONLY)
}

fn reach(reference: &Ref<Session>, limits: &Limits) -> Result<(), Refusal> {
    match *reference == only() && limits.covers(DOMAIN, reference.as_str()) {
        true => Ok(()),
        false => Err(Refusal::not_found(reference.to_string())),
    }
}

impl Store for Sessions {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        match reference == only().as_str() {
            true => Ok(is_awake(&self.connection)?.to_string()),
            false => Err(Refusal::not_found(reference.to_owned())),
        }
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let awake = is_awake(&self.connection)?;
        let left = match awake {
            true => undo.arguments::<StopAwake>().is_some(),
            false => undo.arguments::<StartAwake>().is_some(),
        };
        Ok(left.then_some(undo))
    }
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path)
        .inspect_err(|error| tracing::warn!("cannot read {path}: {error}"))
        .unwrap_or_default()
}

fn span(length: Duration) -> Option<Span> {
    Span::new()
        .try_seconds(i64::try_from(length.as_secs()).ok()?)
        .ok()
}

fn known<T>(what: &str, answer: zbus::Result<T>) -> Option<T> {
    answer
        .inspect_err(|error| tracing::warn!("cannot read {what}: {error}"))
        .ok()
}

fn blockers(system: &Connection) -> zbus::Result<List<Text<BLOCKER_TEXT>, LISTED>> {
    let inhibitors = ManagerProxyBlocking::new(system)?.list_inhibitors()?;
    let shown = inhibitors
        .into_iter()
        .filter(|(what, _, _, mode, ..)| {
            mode == BLOCK && what.split(':').any(|what| BLOCKED.contains(&what))
        })
        .map(|(_, who, why, ..)| {
            let mut shown = format!("{who}: {why}");
            shown.truncate(shown.floor_char_boundary(BLOCKER_TEXT));
            Text::from(shown)
        })
        .take(LISTED);
    Ok(List(shown.collect()))
}

impl Describe<Session> for Sessions {
    fn describe(
        &self,
        reference: &Ref<Session>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Session, Refusal> {
        reach(reference, limits)?;
        let needs_system = ["battery", "charging", "battery_left", BLOCKERS]
            .iter()
            .any(|name| wanted.has(name));
        let system = match needs_system {
            true => known("the system bus", bande_bus::system()),
            false => None,
        };
        let charge = system
            .as_ref()
            .and_then(|system| battery(system).into_present());
        let about = facts(
            &read("/proc/sys/kernel/hostname"),
            &read("/etc/os-release"),
            None,
            &read("/proc/cpuinfo"),
            &read("/proc/meminfo"),
        );
        let machine = rustix::system::sysinfo();
        Ok(Session {
            reference: only(),
            title: Name::new(&tr!("Session")),
            battery: charge.map(|charge| charge.percent.round() as i64),
            charging: charge.map(|charge| matches!(charge.power, Power::Charging { .. })),
            battery_left: charge.and_then(|charge| match charge.power {
                Power::Battery { remaining } => remaining.and_then(span),
                Power::Charging { .. } | Power::Full => None,
            }),
            uptime: u64::try_from(machine.uptime)
                .ok()
                .and_then(|seconds| span(Duration::from_secs(seconds))),
            awake: match wanted.has(AWAKE) {
                true => known("staying awake", is_awake(&self.connection)),
                false => None,
            },
            version: Some(about.system.into()),
            blockers: system
                .filter(|_| wanted.has(BLOCKERS))
                .and_then(|system| known("what keeps the computer on", blockers(&system))),
            computer: Some(Name::new(&about.name)),
            processor: Some(Name::new(&about.chip)),
            memory: i64::try_from(machine.totalram * u64::from(machine.mem_unit)).ok(),
        })
    }
}

fn plan<P>(effect: Effect, summary: String, prepared: P) -> Plan<P> {
    Plan {
        effects: vec![effect],
        rows: vec![Row::new(RowKind::Thing, tr!("Session"), summary.clone())],
        summary,
        references: vec![only().to_string()],
        prepared,
    }
}

impl Perform<Sessions> for Pause {
    type Prepared = How;
    type Output = ();

    fn prepare(self, _owner: &Sessions, limits: &Limits) -> Result<Plan<How>, Refusal> {
        reach(&only(), limits)?;
        Ok(match self.how {
            How::Lock => plan(Effect::Change, tr!("Lock the screen"), self.how),
            How::Sleep => plan(Effect::Disrupt, tr!("Put the computer to sleep"), self.how),
        })
    }

    fn perform(how: How, _owner: &Sessions, _job: &Job) -> Result<Done<()>, Refusal> {
        let system = bande_bus::system()?;
        match how {
            How::Lock => logind::own_session(&system)?.lock()?,
            How::Sleep => {
                let manager = ManagerProxyBlocking::new(&system)?;
                if !logind::sleep(&manager, false)? {
                    return Err(Refusal::unavailable(tr!("This computer cannot sleep now")));
                }
            }
        }
        Ok(Done::new(()))
    }
}

fn turn(owner: &Sessions, job: &Job, (from, on): (bool, bool)) -> Result<Done<()>, Refusal> {
    if is_awake(&owner.connection)? != from {
        return Err(Refusal::conflict(tr!("This was changed by something else")));
    }
    if from == on {
        if on {
            awake::renew(&owner.connection)?;
        }
        return Ok(Done::new(()));
    }
    let undo = match on {
        true => Undo::by(StopAwake {})?,
        false => Undo::by(StartAwake {})?,
    }
    .touching(&only(), &[AWAKE]);
    job.keep(undo.clone())?;
    match on {
        true => awake::start(&owner.connection)?,
        false => awake::stop(&owner.connection)?,
    }
    Ok(Done::undone_by((), undo))
}

impl Perform<Sessions> for StartAwake {
    type Prepared = bool;
    type Output = ();

    fn prepare(self, owner: &Sessions, limits: &Limits) -> Result<Plan<bool>, Refusal> {
        reach(&only(), limits)?;
        let summary = tr!("The computer stays awake for four hours");
        Ok(plan(Effect::Change, summary, is_awake(&owner.connection)?))
    }

    fn perform(from: bool, owner: &Sessions, job: &Job) -> Result<Done<()>, Refusal> {
        turn(owner, job, (from, true))
    }
}

impl Perform<Sessions> for StopAwake {
    type Prepared = bool;
    type Output = ();

    fn prepare(self, owner: &Sessions, limits: &Limits) -> Result<Plan<bool>, Refusal> {
        reach(&only(), limits)?;
        let summary = tr!("The computer may sleep again");
        Ok(plan(Effect::Change, summary, is_awake(&owner.connection)?))
    }

    fn perform(from: bool, owner: &Sessions, job: &Job) -> Result<Done<()>, Refusal> {
        turn(owner, job, (from, false))
    }
}
