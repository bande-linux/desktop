use std::cmp::Reverse;
use std::collections::HashMap;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{fs, io, thread};

use bande_backup::client::{self, BackupProxy, HOUR, MOST_PATHS, Status, phase, problem};
use bande_intents::{
    Access, Client, Describe, Dict, Done, Effect, Find, Found, Intent, Job, Limits, List,
    Manifests, Name, Perform, Plan, Ref, Referent, Refs, Refusal, Row, RowKind, Store, Text, Thing,
    Undo, Wanted, Written, give,
};
use bande_l10n::{text, tr, trn};
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use rustix::fs::{AtFlags, Mode, OFlags, openat, unlinkat};
use rustix::pipe::{PipeFlags, pipe_with};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;

const DOMAIN: &str = "backups";
const ONLY: &str = "only";
const LAST: &str = "last";
const RUNNING_PHASES: [&str; 4] = [
    phase::CONNECTING,
    phase::BACKING_UP,
    phase::TIDYING,
    phase::VERIFYING,
];
const SEEN_FOR: Duration = Duration::from_secs(60);
const MOST_SEEN: usize = 256;
const LISTING_LIMIT: Duration = Duration::from_secs(120);
const RESTORE_LIMIT: Duration = Duration::from_secs(660);
const RESTORED: &str = ".bande-restore-";
const PERMISSIONS: u32 = 0o7777;
const OWNER_READ_AND_WRITE: u32 = 0o600;

static NEXT_RESTORED: AtomicU64 = AtomicU64::new(0);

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

/// A file of the files owner.
pub struct File;

impl Referent for File {
    const TYPES: &'static [&'static str] = &["files.file"];
}

/// A file as a backup holds it.
#[derive(Thing)]
#[thing(id = "backups.version", title = text!("Version"))]
pub struct Version {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub file: Option<Ref<File>>,
    /// When what it holds was last changed.
    #[thing(find)]
    pub made: Option<Zoned>,
    #[thing(find)]
    pub size: Option<i64>,
}

/// Find the versions of files that the backups hold, the newest first.
#[derive(Intent)]
#[intent(
    id = "backups.find_version",
    title = text!("Find Versions"),
    effects = [Read, ReadForeign]
)]
pub struct FindVersion {
    pub files: Refs<File>,
    pub before: Option<Zoned>,
}

/// Put back files as one version held them, next to what is there.
#[derive(Intent)]
#[intent(
    id = "backups.restore",
    title = text!("Restore from Backup"),
    effects = [Change, Send]
)]
pub struct Restore {
    pub files: Refs<File>,
    pub version: Ref<Version>,
    /// The folder to put them in.
    pub to: Ref<File>,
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

/// The backup service, reached on the system bus for each call, and the files owner.
pub struct Backups {
    connection: Connection,
    seen: Mutex<HashMap<String, Seen>>,
}

struct Seen {
    at: Instant,
    versions: Vec<client::Version>,
}

struct Picked {
    file: Ref<File>,
    path: String,
    name: String,
}

impl Backups {
    pub fn new(connection: &Connection) -> Self {
        Self {
            connection: connection.clone(),
            seen: Mutex::new(HashMap::new()),
        }
    }

    fn picked(&self, files: &[Ref<File>], limits: &Limits) -> Result<Vec<Picked>, Refusal> {
        let references: Vec<String> = files.iter().map(|file| file.as_str().to_owned()).collect();
        let (opened, _) = Client::passing(&self.connection, limits)?.open_files(
            &Manifests::installed(),
            &references,
            Access::Read,
        )?;
        opened
            .into_iter()
            .map(|opened| {
                let path = fs::read_link(format!("/proc/self/fd/{}", opened.file.as_raw_fd()))
                    .map_err(failed)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| unnamed())?;
                Ok(Picked {
                    file: Ref::parse(&opened.reference)
                        .ok_or_else(|| Refusal::not_found(opened.reference.clone()))?,
                    path,
                    name: opened.name,
                })
            })
            .collect()
    }

    fn versions(&self, paths: &[&str]) -> Result<Vec<client::Version>, Refusal> {
        let status = set_up()?;
        let system = Builder::system()?.method_timeout(LISTING_LIMIT).build()?;
        let proxy = BackupProxy::new(&system)?;
        let mut versions = Vec::new();
        for some in paths.chunks(MOST_PATHS) {
            versions.extend(proxy.versions(some).map_err(unread(&status))?);
        }
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.len() > MOST_SEEN {
            seen.clear();
        }
        for path in paths {
            seen.insert(
                (*path).to_owned(),
                Seen {
                    at: Instant::now(),
                    versions: versions
                        .iter()
                        .filter(|version| version.path == *path)
                        .cloned()
                        .collect(),
                },
            );
        }
        Ok(versions)
    }

    fn held(&self, path: &str, snapshot: &str) -> Result<client::Version, Refusal> {
        let known = |versions: &[client::Version]| {
            versions
                .iter()
                .find(|version| version.snapshot == snapshot)
                .cloned()
        };
        let remembered = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(path)
            .filter(|seen| seen.at.elapsed() < SEEN_FOR)
            .and_then(|seen| known(&seen.versions));
        match remembered {
            Some(version) => Ok(version),
            None => known(&self.versions(&[path])?).ok_or_else(not_held),
        }
    }
}

fn failed(error: impl ToString) -> Refusal {
    Refusal::failed(error.to_string())
}

fn unnamed() -> Refusal {
    Refusal::unavailable(tr!("This file’s name cannot be looked up in the backup"))
}

fn not_held() -> Refusal {
    Refusal::not_found(tr!("The backup does not hold this version"))
}

fn version_reference(snapshot: &str, file: &Ref<File>) -> Ref<Version> {
    Ref::new(&format!("{snapshot}.{}", file.token()))
}

fn version_parts(version: &Ref<Version>) -> Result<(&str, Ref<File>), Refusal> {
    version
        .token()
        .split_once('.')
        .filter(|(snapshot, file)| !snapshot.is_empty() && !file.is_empty())
        .map(|(snapshot, file)| (snapshot, Ref::new(file)))
        .ok_or_else(|| Refusal::not_found(version.to_string()))
}

fn distinct(mut versions: Vec<client::Version>) -> Vec<client::Version> {
    versions.sort_by(|left, right| {
        (&left.path, left.modified, left.size, Reverse(left.saved)).cmp(&(
            &right.path,
            right.modified,
            right.size,
            Reverse(right.saved),
        ))
    });
    versions.dedup_by(|later, kept| {
        later.path == kept.path && later.modified == kept.modified && later.size == kept.size
    });
    versions.sort_by_key(|version| Reverse(version.modified));
    versions
}

fn version_thing(reference: Ref<Version>, file: Ref<File>, version: &client::Version) -> Version {
    Version {
        reference,
        title: Name::new(&tr!("Version")),
        file: Some(file),
        made: i64::try_from(version.modified).ok().and_then(zoned),
        size: i64::try_from(version.size).ok(),
    }
}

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

fn away(status: &Status) -> Refusal {
    Refusal::unavailable(match status.on_network {
        true => tr!("{disk} can’t be reached", disk = status.disk_name.clone()),
        false => tr!("{disk} isn’t connected", disk = status.disk_name.clone()),
    })
}

fn present() -> Result<Status, Refusal> {
    let status = set_up()?;
    match status.phase == phase::DISK_AWAY {
        true => Err(away(&status)),
        false => Ok(status),
    }
}

fn unread(status: &Status) -> impl Fn(zbus::Error) -> Refusal {
    move |error| {
        let away_now = match &error {
            zbus::Error::FDO(error) => matches!(**error, zbus::fdo::Error::FileNotFound(_)),
            zbus::Error::MethodError(name, _, _) => {
                name.as_str() == "org.freedesktop.DBus.Error.FileNotFound"
            }
            _ => false,
        };
        match away_now {
            true => away(status),
            false => unreached(error),
        }
    }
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
        .saturating_add(HOUR)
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
        let status = present()?;
        let summary = tr!("Back up to {disk} now", disk = status.disk_name.clone());
        Ok(plan(Effect::Change, summary, &status, ()))
    }

    fn perform((): (), _owner: &Backups, job: &Job) -> Result<Done<()>, Refusal> {
        if runs(&present()?) {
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
        let system = bande_bus::system()?;
        BackupProxy::new(&system)?.stop().map_err(unreached)?;
        Ok(Done::new(()))
    }
}

impl Describe<Version> for Backups {
    fn describe(
        &self,
        reference: &Ref<Version>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Version, Refusal> {
        reach(&only(), limits)?;
        let (snapshot, file) = version_parts(reference)?;
        let picked = self
            .picked(&[file], limits)?
            .pop()
            .ok_or_else(|| Refusal::not_found(reference.to_string()))?;
        let version = self.held(&picked.path, snapshot)?;
        Ok(version_thing(reference.clone(), picked.file, &version))
    }
}

impl Find<Backups> for FindVersion {
    type Thing = Version;

    fn find(self, owner: &Backups, limits: &Limits) -> Result<Found<Version>, Refusal> {
        reach(&only(), limits)?;
        let picked = owner.picked(&self.files.0, limits)?;
        let paths: Vec<&str> = picked.iter().map(|file| file.path.as_str()).collect();
        let before = self.before.map(|before| before.timestamp().as_second());
        let references = distinct(owner.versions(&paths)?)
            .into_iter()
            .filter(|version| {
                before.is_none_or(|before| {
                    i64::try_from(version.modified).is_ok_and(|made| made < before)
                })
            })
            .filter_map(|version| {
                let file = picked.iter().find(|file| file.path == version.path)?;
                Some(version_reference(&version.snapshot, &file.file))
            })
            .collect();
        Ok(Found::new(references))
    }
}

/// What is restored, and the folder it goes in.
pub struct Restoring {
    files: Vec<(Picked, client::Version)>,
    snapshot: String,
    folder: OwnedFd,
    limits: Limits,
}

fn restored_name(folder: &OwnedFd) -> Result<(String, OwnedFd), Refusal> {
    loop {
        let name = format!(
            "{RESTORED}{}-{}",
            std::process::id(),
            NEXT_RESTORED.fetch_add(1, Ordering::Relaxed)
        );
        let made = openat(
            folder,
            name.as_str(),
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::from_raw_mode(OWNER_READ_AND_WRITE),
        );
        match made {
            Ok(file) => return Ok((name, file)),
            Err(rustix::io::Errno::EXIST) => {}
            Err(error) => return Err(failed(error)),
        }
    }
}

fn write_restored(restoring: &Restoring, written: &mut Vec<Written>) -> Result<(), Refusal> {
    let status = set_up()?;
    let system = Builder::system()?.method_timeout(RESTORE_LIMIT).build()?;
    let proxy = BackupProxy::new(&system)?;
    for (file, version) in &restoring.files {
        let (temporary, made) = restored_name(&restoring.folder)?;
        written.push(Written {
            temporary,
            name: file.name.clone(),
            replaces: None,
        });
        rustix::fs::fchmod(
            &made,
            Mode::from_raw_mode(version.mode & PERMISSIONS | OWNER_READ_AND_WRITE),
        )
        .map_err(failed)?;
        let (from, into) = pipe_with(PipeFlags::CLOEXEC).map_err(failed)?;
        let copying =
            thread::spawn(move || io::copy(&mut fs::File::from(from), &mut fs::File::from(made)));
        let restored = proxy.restore(&file.path, &restoring.snapshot, into.as_fd().into());
        drop(into);
        restored.map_err(unread(&status))?;
        copying
            .join()
            .map_err(|_| failed("the restored file could not be written"))?
            .map_err(failed)?;
    }
    Ok(())
}

impl Perform<Backups> for Restore {
    type Prepared = Restoring;
    type Output = Vec<Ref<File>>;

    fn prepare(self, owner: &Backups, limits: &Limits) -> Result<Plan<Restoring>, Refusal> {
        reach(&only(), limits)?;
        if self.files.0.is_empty() {
            return Err(Refusal::invalid("files", Vec::new()));
        }
        let (snapshot, _) = version_parts(&self.version)?;
        let mut files = Vec::new();
        for file in owner.picked(&self.files.0, limits)? {
            let version = owner.held(&file.path, snapshot)?;
            files.push((file, version));
        }
        let (mut opened, effects) = Client::passing(&owner.connection, limits)?.open_files(
            &Manifests::installed(),
            &[self.to.as_str().to_owned()],
            Access::Folder,
        )?;
        let folder = opened
            .pop()
            .ok_or_else(|| Refusal::not_found(tr!("There is no such folder")))?;
        let effect = match effects.contains(&Effect::Send) {
            true => Effect::Send,
            false => Effect::Change,
        };
        let mut rows = vec![Row::new(RowKind::Thing, tr!("Folder"), self.to.to_string())];
        rows.extend(
            files
                .iter()
                .map(|(file, _)| Row::new(RowKind::Thing, tr!("File"), file.file.to_string())),
        );
        Ok(Plan {
            effects: vec![effect],
            summary: trn!(
                "Restore a file from the backup",
                "Restore {count} files from the backup",
                count = files.len()
            ),
            rows,
            references: vec![self.to.to_string()],
            prepared: Restoring {
                files,
                snapshot: snapshot.to_owned(),
                folder: folder.file,
                limits: limits.clone(),
            },
        })
    }

    fn perform(
        restoring: Restoring,
        owner: &Backups,
        _job: &Job,
    ) -> Result<Done<Vec<Ref<File>>>, Refusal> {
        let mut written = Vec::new();
        let registered = write_restored(&restoring, &mut written).and_then(|()| {
            Client::passing(&owner.connection, &restoring.limits)?.register_files(
                &Manifests::installed(),
                restoring.folder.as_fd(),
                &written,
            )
        });
        let references = match registered {
            Ok(references) => references,
            Err(refusal) => {
                for file in &written {
                    if let Err(error) =
                        unlinkat(&restoring.folder, file.temporary.as_str(), AtFlags::empty())
                    {
                        tracing::warn!("cannot remove {}: {error}", file.temporary);
                    }
                }
                return Err(refusal);
            }
        };
        let mut files = Vec::new();
        for reference in &references {
            match Ref::parse(reference) {
                Some(file) => files.push(file),
                None => tracing::warn!("cannot name the restored file: {reference}"),
            }
        }
        let mut arguments = Dict::new();
        give(&mut arguments, "files", Refs(files.clone()))?;
        Ok(Done::undone_by(
            files,
            Undo::elsewhere("files.trash", &arguments),
        ))
    }
}
