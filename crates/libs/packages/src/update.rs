//! Applying package updates: downloads them, stages offline ones for the next restart, installs
//! the rest now.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::Path;

use zbus::blocking::Connection;

use crate::flatpak;
use crate::{
    Class, Client, Error, Mode, Package, Progress, Restart, Status, offline, running_release,
};

const REBOOT_REQUIRED: &str = "/run/reboot-required";

/// Where the flow is while it applies the updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Downloading,
    Installing,
}

/// An update to a Debian package, with when applying it can be done without the rest of a
/// restart.
pub struct Update {
    pub id: String,
    pub class: Class,
}

impl Update {
    /// The classes of the updates in `found`, as PackageKit's update details tell them.
    pub fn of(client: &Client, found: Vec<Package>) -> Result<Vec<Self>, Error> {
        if found.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<String> = found.iter().map(|package| package.id.clone()).collect();
        let restarts: HashMap<String, Restart> = client
            .update_details(&ids)?
            .into_iter()
            .map(|detail| (detail.id, detail.restart))
            .collect();
        let release = running_release();
        Ok(found
            .into_iter()
            .map(|package| Self {
                class: Class::of(
                    &package,
                    restarts.get(&package.id).copied().unwrap_or_default(),
                    &release,
                ),
                id: package.id,
            })
            .collect())
    }
}

/// How applying the updates went.
pub enum Applied {
    /// Nothing was installed: the packages were downloaded and now wait for a restart.
    Staged { count: usize },
    /// The live ones were installed, with the Flatpaks counted in; how many wait for a restart,
    /// and whether one finishes them.
    Installed {
        count: usize,
        staged: usize,
        restart: bool,
    },
}

/// Why the updates could not be applied, with where the flow was.
pub struct Failed {
    pub error: Error,
    pub phase: Phase,
}

fn failed(phase: Phase, error: Error) -> Failed {
    Failed { error, phase }
}

/// Whether installing the updates would touch what only a restart can change.
pub fn pulls_offline(client: &Client, ids: &[String]) -> Result<bool, Error> {
    let release = running_release();
    Ok(!ids.is_empty()
        && client
            .update(ids, Mode::Simulate, &|_| {})?
            .packages
            .iter()
            .any(|package| Class::of(package, Restart::None, &release) == Class::Offline))
}

/// Downloads the updates and stages them for the next restart.
pub fn prepare(
    system: &Connection,
    client: &Client,
    ids: &[String],
    progress: &dyn Fn(Option<u32>),
) -> Result<(), Error> {
    client
        .download(ids, &|seen: Progress| progress(seen.percent))
        .and_then(|()| offline::trigger(system))
}

/// Installs the updates: `debs` through PackageKit and the Flatpaks beforehand; `flatpaks` is how
/// many of them were installed. Offline-class packages, and everything when those pull the rest
/// after them, are staged for the restart.
pub fn apply(
    system: &Connection,
    client: &Client,
    debs: &[Update],
    flatpaks: usize,
    progress: &dyn Fn(Phase, Option<u32>),
) -> Result<Applied, Failed> {
    let (offline, now): (Vec<&Update>, Vec<&Update>) = debs
        .iter()
        .partition(|update| update.class == Class::Offline);
    let now_ids: Vec<String> = now.iter().map(|update| update.id.clone()).collect();
    let waiting =
        pulls_offline(client, &now_ids).map_err(|error| failed(Phase::Installing, error))?;
    if now.is_empty() || waiting {
        let ids: Vec<String> = debs.iter().map(|update| update.id.clone()).collect();
        prepare(system, client, &ids, &|percent| {
            progress(Phase::Downloading, percent)
        })
        .map_err(|error| failed(Phase::Downloading, error))?;
        return Ok(Applied::Staged { count: debs.len() });
    }
    let installing = Cell::new(false);
    let applied = client
        .update(&now_ids, Mode::Apply, &|seen: Progress| {
            installing.set(
                installing.get() || matches!(seen.status, Status::Installing | Status::Removing),
            );
            let phase = match installing.get() {
                true => Phase::Installing,
                false => Phase::Downloading,
            };
            progress(phase, seen.percent);
        })
        .map_err(|error| failed(Phase::Installing, error))?;
    if !offline.is_empty() {
        let ids: Vec<String> = offline.iter().map(|update| update.id.clone()).collect();
        prepare(system, client, &ids, &|percent| {
            progress(Phase::Downloading, percent)
        })
        .map_err(|error| failed(Phase::Downloading, error))?;
    }
    let staged = offline.len();
    let restart = staged > 0
        || applied.restart
        || now.iter().any(|update| update.class == Class::Boot)
        || Path::new(REBOOT_REQUIRED).exists();
    Ok(Applied::Installed {
        count: now.len() + flatpaks,
        staged,
        restart,
    })
}

/// Updates the Flatpaks in `references`, or only downloads them.
pub fn update_flatpaks(
    references: &[String],
    download_only: bool,
    progress: &dyn Fn(Phase, Option<u32>),
) -> Result<(), flatpak::Error> {
    if references.is_empty() {
        return Ok(());
    }
    flatpak::update(
        references,
        download_only,
        &|percent| {
            let phase = match download_only {
                true => Phase::Downloading,
                false => Phase::Installing,
            };
            progress(phase, percent);
        },
        &flatpak::Canceller::default(),
    )
}
