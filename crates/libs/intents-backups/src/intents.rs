use bande_backup::client::{BackupProxy, Status, phase, problem};
use bande_intents::{
    Describe, Done, Effect, Intent, Job, Limits, List, Name, Perform, Plan, Ref, Refusal, Row,
    RowKind, Store, Text, Thing, Undo, Wanted,
};
use bande_l10n::{text, tr};
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use zbus::blocking::Connection;

const DOMAIN: &str = "backups";
const ONLY: &str = "only";
const LAST: &str = "last";
const HOURLY: u64 = 3600;
const RUNNING_PHASES: [&str; 4] = [
    phase::PREPARING,
    phase::BACKING_UP,
    phase::TIDYING,
    phase::VERIFYING,
];

/// The backup of this computer.
#[derive(Thing)]
#[thing(id = "backups.backup", title = text!("Backup"))]
pub struct Backup {
    pub reference: Ref<Self>,
    pub title: Name,
    /// The disk or network place it is kept on.
    pub disk: Option<Name>,
    /// When the last backup was finished.
    pub last: Option<Zoned>,
    /// When the next one is due.
    pub next: Option<Zoned>,
    pub running: Option<bool>,
}

/// Get what the backup is kept on, when it last ran and whether it runs.
#[derive(Intent)]
#[intent(id = "backups.get", title = text!("Get Backup"), effects = [Read])]
pub struct Get {
    pub properties: List<Text<64>, 32>,
}

/// Back up now.
#[derive(Intent)]
#[intent(
    id = "backups.start",
    title = text!("Back Up Now"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("back up now"))]
)]
pub struct Start {
    pub at: Option<Zoned>,
}

/// Stop the backup that runs; the next one starts when it is due.
#[derive(Intent)]
#[intent(id = "backups.stop", title = text!("Stop Backup"), effects = [Disrupt])]
pub struct Stop {}

/// The backup service, reached on the system bus for each call.
pub struct Backups;

fn only() -> Ref<Backup> {
    Ref::new(ONLY)
}

fn reach(reference: &Ref<Backup>, limits: &Limits) -> Result<(), Refusal> {
    match *reference == only() && limits.covers(DOMAIN, reference.as_str()) {
        true => Ok(()),
        false => Err(Refusal::not_found(reference.to_string())),
    }
}

fn unreached(error: zbus::Error) -> Refusal {
    match bande_bus::is_unowned(&error) {
        true => Refusal::unavailable(tr!("Backups are not installed")),
        false => Refusal::from(error),
    }
}

fn status() -> Result<Status, Refusal> {
    let system = bande_bus::system()?;
    BackupProxy::new(&system)?.status().map_err(unreached)
}

fn runs(status: &Status) -> bool {
    RUNNING_PHASES.contains(&status.phase.as_str())
}

fn set_up() -> Result<Status, Refusal> {
    let status = status()?;
    match status.phase == phase::NO_DISK {
        true => Err(Refusal::unavailable(tr!(
            "Backups aren’t set up. Choose a disk in Settings ▸ Backup."
        ))),
        false => Ok(status),
    }
}

fn startable() -> Result<Status, Refusal> {
    let status = set_up()?;
    if status.phase == phase::DISK_AWAY {
        return Err(Refusal::unavailable(match status.on_network {
            true => tr!("{disk} can’t be reached", disk = status.disk_name.clone()),
            false => tr!("{disk} isn’t connected", disk = status.disk_name.clone()),
        }));
    }
    Ok(status)
}

fn zoned(seconds: i64) -> Option<Zoned> {
    let at = Timestamp::from_second(seconds).ok()?;
    Some(at.to_zoned(TimeZone::system()))
}

fn last(status: &Status) -> Option<Zoned> {
    zoned(
        i64::try_from(status.last_success)
            .ok()
            .filter(|seconds| *seconds > 0)?,
    )
}

fn next(status: &Status) -> Option<Zoned> {
    let unknown = [phase::NO_DISK, phase::DISK_AWAY, phase::WAITING_FOR_POWER];
    if unknown.contains(&status.phase.as_str())
        || runs(status)
        || status.problem == problem::DISK_FULL
    {
        return None;
    }
    let due = status
        .last_success
        .saturating_add(HOURLY)
        .max(status.paused_until);
    zoned(i64::try_from(due).ok()?.max(Timestamp::now().as_second()))
}

impl Store for Backups {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        match reference == only().as_str() {
            true => Ok(status()?.last_success.to_string()),
            false => Err(Refusal::not_found(reference.to_owned())),
        }
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        Ok(runs(&status()?).then_some(undo))
    }
}

impl Describe<Backup> for Backups {
    fn describe(
        &self,
        reference: &Ref<Backup>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Backup, Refusal> {
        reach(reference, limits)?;
        let status = status()?;
        Ok(Backup {
            reference: only(),
            title: Name::new(&tr!("Backup")),
            disk: (!status.disk_name.is_empty()).then(|| Name::new(&status.disk_name)),
            last: last(&status),
            next: next(&status),
            running: Some(runs(&status)),
        })
    }
}

fn plan<P>(effect: Effect, summary: String, status: &Status, prepared: P) -> Plan<P> {
    Plan {
        effects: vec![effect],
        rows: vec![Row::new(
            RowKind::Thing,
            tr!("Backup"),
            status.disk_name.clone(),
        )],
        summary,
        references: vec![only().to_string()],
        prepared,
    }
}

impl Perform<Backups> for Start {
    type Prepared = ();
    type Output = ();

    fn prepare(self, _owner: &Backups, limits: &Limits) -> Result<Plan<()>, Refusal> {
        reach(&only(), limits)?;
        if self.at.is_some() {
            return Err(Refusal::unavailable(tr!(
                "A backup cannot be started at a later time yet"
            )));
        }
        let status = startable()?;
        let summary = tr!("Back up to {disk} now", disk = status.disk_name.clone());
        Ok(plan(Effect::Change, summary, &status, ()))
    }

    fn perform((): (), _owner: &Backups, job: &Job) -> Result<Done<()>, Refusal> {
        if runs(&startable()?) {
            return Ok(Done::new(()));
        }
        let undo = Undo::by(Stop {})?.touching(&only(), &[LAST]);
        job.keep(undo.clone())?;
        let system = bande_bus::system()?;
        BackupProxy::new(&system)?
            .back_up_now()
            .map_err(unreached)?;
        Ok(Done::undone_by((), undo))
    }
}

impl Perform<Backups> for Stop {
    type Prepared = ();
    type Output = ();

    fn prepare(self, _owner: &Backups, limits: &Limits) -> Result<Plan<()>, Refusal> {
        reach(&only(), limits)?;
        let status = set_up()?;
        let summary = tr!(
            "Stop the running backup to {disk}",
            disk = status.disk_name.clone()
        );
        Ok(plan(Effect::Disrupt, summary, &status, ()))
    }

    fn perform((): (), _owner: &Backups, _job: &Job) -> Result<Done<()>, Refusal> {
        if !runs(&status()?) {
            return Ok(Done::new(()));
        }
        let system = Connection::system()?;
        BackupProxy::new(&system)?.release().map_err(unreached)?;
        Ok(Done::new(()))
    }
}
