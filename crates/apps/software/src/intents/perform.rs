use std::collections::{HashMap, HashSet};

use bande_fs::format_size;
use bande_intents::{
    Done, Effect, Job, Limits, Perform, Plan, Reason, Ref, Refs, Refusal, Row, RowKind, Undo, Unit,
};
use bande_l10n::{tr, trn};
use bande_packages::flatpak::{self, Canceller, permissions};
use bande_packages::x11::flatpak_needs_x11;
use bande_packages::{Class, Client, Info, Mode, native, update};
use bande_toolkit::SessionEnd;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, Value};

use super::{Install, InstallUpdate, Open, Remove, RemoveUnused, StartCheck, Update};
use super::{
    Key, Package, Packages, Pending, Then, app_of, flatpak_id, flatpak_refused, no_update, refused,
    unanswered,
};
use crate::media::Catalogue;
use crate::view::{Source, Task, origin_name, permission_text, problem_text, source_name};
use crate::worker::{self, Problem, origin};

const DESKTOP: &str = "bande-desktop";
const LOGIND: &str = "org.freedesktop.login1";
const POLKIT: &str = "org.freedesktop.PolicyKit1";

struct Frozen {
    reference: Ref<Package>,
    name: String,
    key: Key,
    version: String,
    id: String,
}

/// What an install or removal froze: the Debian packages, which are one transaction, and the
/// Flatpaks.
pub struct Plans {
    debs: Vec<Frozen>,
    also: Vec<String>,
    flatpaks: Vec<Frozen>,
    keep_data: bool,
}

fn joined(names: &[String]) -> String {
    names.join(", ")
}

fn already_installed(name: &str) -> Refusal {
    Refusal::conflict(tr!("{name} is already installed", name = name))
}

fn not_installed(name: &str) -> Refusal {
    Refusal::conflict(tr!("{name} is not installed", name = name))
}

fn changed_since() -> Refusal {
    Refusal::conflict(tr!("The package changed since this was prepared"))
}

fn needs_x11() -> Refusal {
    Refusal::failed(problem_text(Problem::NeedsX11, Task::Install, ""))
}

fn client(owner: &Packages, job: &Job) -> Result<Client, Refusal> {
    if !job.interactive() {
        return Ok(owner.queries());
    }
    if job.agent().is_some() {
        drop_authorisations(&owner.system)?;
    }
    Ok(Client::new(&owner.system))
}

fn session_of(system: &Connection) -> zbus::Result<OwnedObjectPath> {
    let manager = |method: &str, body: u32| {
        system.call_method(
            Some(LOGIND),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            method,
            &(body,),
        )
    };
    if let Ok(reply) = manager("GetSessionByPID", std::process::id()) {
        return reply.body().deserialize();
    }
    let user: OwnedObjectPath = manager("GetUserByPID", std::process::id())?
        .body()
        .deserialize()?;
    let proxy = zbus::blocking::Proxy::new(system, LOGIND, user, "org.freedesktop.login1.User")?;
    let (_, display): (String, OwnedObjectPath) = proxy.get_property("Display")?;
    Ok(display)
}

fn drop_authorisations(system: &Connection) -> Result<(), Refusal> {
    let dropped = || -> zbus::Result<()> {
        let session = session_of(system)?;
        let proxy =
            zbus::blocking::Proxy::new(system, LOGIND, session, "org.freedesktop.login1.Session")?;
        let id: String = proxy.get_property("Id")?;
        let subject = (
            "unix-session",
            HashMap::from([("session-id", Value::from(id))]),
        );
        system.call_method(
            Some(POLKIT),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "RevokeTemporaryAuthorizations",
            &(subject,),
        )?;
        Ok(())
    };
    dropped().map_err(|error| {
        Refusal::unavailable(tr!(
            "The system’s own permissions cannot be reset: {error}",
            error = error.to_string()
        ))
    })
}

fn package_row(name: &str) -> Row {
    Row::new(RowKind::Thing, tr!("Package"), name)
}

fn deduplicated<T>(references: Refs<T>) -> Vec<Ref<T>> {
    let mut seen = Vec::new();
    for reference in references.0 {
        if !seen.contains(&reference) {
            seen.push(reference);
        }
    }
    seen
}

fn installing(
    owner: &Packages,
    references: Refs<Package>,
    limits: &Limits,
) -> Result<Plan<Plans>, Refusal> {
    let catalogue = owner.catalogue();
    let queries = owner.queries();
    let mut plans = Plans {
        debs: Vec::new(),
        also: Vec::new(),
        flatpaks: Vec::new(),
        keep_data: true,
    };
    let mut rows = Vec::new();
    for reference in deduplicated(references) {
        let key = owner.key(&reference, limits)?;
        let name = owner.name(&key, &catalogue);
        if matches!(key, Key::Flatpak { .. }) && owner.installed_now(&key)? {
            return Err(already_installed(&name));
        }
        rows.push(package_row(&name));
        let (version, id) = match &key {
            Key::Deb(package) => {
                let found = queries
                    .resolve(std::slice::from_ref(package))
                    .map_err(unanswered)?;
                if found.iter().any(|candidate| {
                    candidate.name == *package && candidate.info == Info::Installed
                }) {
                    return Err(already_installed(&name));
                }
                let chosen = native(&found, package, owner.arch).ok_or_else(|| {
                    Refusal::not_found(problem_text(Problem::NotFound, Task::Install, &name))
                })?;
                rows.push(Row::new(
                    RowKind::Text,
                    tr!("Version"),
                    chosen.version.clone(),
                ));
                rows.push(Row::new(
                    RowKind::Text,
                    tr!("Source"),
                    origin_name(&origin(&chosen.origin)),
                ));
                (chosen.version.clone(), chosen.id.clone())
            }
            Key::Flatpak { remote, reference } => {
                let facts = flatpak::facts(remote, reference, false).map_err(flatpak_refused)?;
                if flatpak_needs_x11(&facts.metadata) {
                    return Err(needs_x11());
                }
                rows.push(Row::new(
                    RowKind::Text,
                    tr!("Version"),
                    facts.version.clone(),
                ));
                rows.push(Row::new(
                    RowKind::Text,
                    tr!("Source"),
                    source_name(&Source::Flatpak(remote.clone())),
                ));
                rows.push(Row::new(
                    RowKind::Size,
                    tr!("Download"),
                    format_size(facts.download.saturating_add(facts.runtime_download)),
                ));
                for permission in permissions(&facts.metadata) {
                    rows.push(Row::new(
                        RowKind::Text,
                        tr!("Permission"),
                        permission_text(permission),
                    ));
                }
                (facts.version, reference.clone())
            }
        };
        let frozen = Frozen {
            reference,
            name,
            version,
            id,
            key,
        };
        match frozen.key {
            Key::Deb(_) => plans.debs.push(frozen),
            Key::Flatpak { .. } => plans.flatpaks.push(frozen),
        }
    }
    if !plans.debs.is_empty() {
        let (pulled, also) = pulled_in(&queries, &plans.debs)?;
        if !also.is_empty() {
            rows.push(Row::new(
                RowKind::Count,
                tr!("Also installed"),
                also.len().to_string(),
            ));
            rows.push(Row::new(
                RowKind::Text,
                tr!("Also installed"),
                joined(&also),
            ));
        }
        rows.push(Row::new(
            RowKind::Size,
            tr!("Download"),
            format_size(pulled.download),
        ));
        if pulled.restart {
            rows.push(Row::new(
                RowKind::Text,
                tr!("Restart"),
                tr!("The computer has to restart afterwards"),
            ));
        }
        plans.also = also;
    }
    let all = names_of(&plans);
    Ok(Plan {
        effects: vec![Effect::Critical],
        summary: tr!("Install {packages}", packages = all),
        rows,
        references: plans
            .debs
            .iter()
            .chain(&plans.flatpaks)
            .map(|frozen| frozen.reference.to_string())
            .collect(),
        prepared: plans,
    })
}

fn pulled_in(client: &Client, debs: &[Frozen]) -> Result<(worker::Pulled, Vec<String>), Refusal> {
    let ids: Vec<String> = debs.iter().map(|frozen| frozen.id.clone()).collect();
    let pulled = worker::pulled(client, &ids)
        .map_err(|error| refused(&error, Task::Install, &names(debs)))?;
    let mut also: Vec<String> = pulled
        .packages
        .iter()
        .filter(|package| package.info == Info::Installing)
        .filter(|package| !debs.iter().any(|frozen| frozen.id == package.id))
        .map(|package| package.name.clone())
        .collect();
    also.sort();
    also.dedup();
    Ok((pulled, also))
}

fn names(frozen: &[Frozen]) -> String {
    let names: Vec<String> = frozen.iter().map(|frozen| frozen.name.clone()).collect();
    joined(&names)
}

fn names_of(plans: &Plans) -> String {
    let names: Vec<String> = plans
        .debs
        .iter()
        .chain(&plans.flatpaks)
        .map(|frozen| frozen.name.clone())
        .collect();
    joined(&names)
}

pub(super) fn undoing<I: bande_intents::Intent>(
    intent: I,
    touched: &[Ref<Package>],
) -> Result<Undo, Refusal> {
    Ok(touched.iter().fold(Undo::by(intent)?, |undo, reference| {
        undo.touching(reference, &["installed"])
    }))
}

fn step<T>(job: &Job, done: Result<T, Refusal>) -> Result<T, Refusal> {
    if done.is_err() {
        job.not_done()?;
    }
    done
}

impl Perform<Packages> for Install {
    type Prepared = Plans;
    type Output = ();

    fn prepare(self, owner: &Packages, limits: &Limits) -> Result<Plan<Plans>, Refusal> {
        installing(owner, self.packages, limits)
    }

    fn perform(plans: Plans, owner: &Packages, job: &Job) -> Result<Done<()>, Refusal> {
        let client = client(owner, job)?;
        job.expect(
            Unit::Things,
            (plans.debs.len() + plans.flatpaks.len()) as u64,
        );
        let done = install(&plans, owner, &client, job);
        owner.changed();
        done?;
        Ok(Done {
            output: (),
            undo: job.undo()?,
        })
    }
}

fn install(plans: &Plans, owner: &Packages, client: &Client, job: &Job) -> Result<(), Refusal> {
    if job.cancelled() {
        return Ok(());
    }
    if !plans.debs.is_empty() {
        let wanted: Vec<String> = plans
            .debs
            .iter()
            .filter_map(|frozen| match &frozen.key {
                Key::Deb(name) => Some(name.clone()),
                Key::Flatpak { .. } => None,
            })
            .collect();
        let named = names(&plans.debs);
        let found = client.resolve(&wanted).map_err(unanswered)?;
        let same = plans.debs.iter().zip(&wanted).all(|(frozen, name)| {
            native(&found, name, owner.arch).is_some_and(|chosen| chosen.id == frozen.id)
        });
        if !same {
            return Err(changed_since());
        }
        let (pulled, also) = pulled_in(client, &plans.debs)?;
        if also != plans.also {
            return Err(changed_since());
        }
        let new: Vec<&String> = pulled
            .packages
            .iter()
            .filter(|package| also.contains(&package.name))
            .map(|package| &package.name)
            .collect();
        let references: Vec<Ref<Package>> = plans
            .debs
            .iter()
            .map(|frozen| owner.remember(&frozen.key))
            .chain(
                new.into_iter()
                    .map(|name| owner.remember(&Key::Deb(name.clone()))),
            )
            .collect();
        if job.cancelled() {
            return Ok(());
        }
        let undo = Remove {
            packages: Refs(references.clone()),
            keep_data: true,
        };
        job.keep(undoing(undo, &references)?)?;
        let ids: Vec<String> = plans.debs.iter().map(|frozen| frozen.id.clone()).collect();
        let installed = client
            .install(&ids, Mode::Apply, &|_| {})
            .map_err(|error| refused(&error, Task::Install, &named));
        step(job, installed)?;
        job.advance(plans.debs.len() as u64);
    }
    for frozen in &plans.flatpaks {
        if job.cancelled() {
            return Ok(());
        }
        let Key::Flatpak { remote, reference } = &frozen.key else {
            continue;
        };
        let facts = match flatpak::facts(remote, reference, false) {
            Ok(facts) => facts,
            Err(error) => {
                job.failed(frozen.reference.as_str(), flatpak_refused(error));
                continue;
            }
        };
        if facts.version != frozen.version {
            job.failed(frozen.reference.as_str(), changed_since());
            continue;
        }
        let undo = Remove {
            packages: Refs(vec![owner.remember(&frozen.key)]),
            keep_data: true,
        };
        job.keep(undoing(undo, std::slice::from_ref(&frozen.reference))?)?;
        let installed = flatpak::install(remote, reference, &|_| {}, &Canceller::default())
            .map_err(flatpak_refused);
        if let Err(refusal) = installed {
            job.not_done()?;
            job.failed(frozen.reference.as_str(), refusal);
            continue;
        }
        job.advance(1);
    }
    Ok(())
}

impl Perform<Packages> for Remove {
    type Prepared = Plans;
    type Output = ();

    fn prepare(self, owner: &Packages, limits: &Limits) -> Result<Plan<Plans>, Refusal> {
        let catalogue = owner.catalogue();
        let queries = owner.queries();
        let mut plans = Plans {
            debs: Vec::new(),
            also: Vec::new(),
            flatpaks: Vec::new(),
            keep_data: self.keep_data,
        };
        let mut rows = Vec::new();
        for reference in deduplicated(self.packages) {
            let key = owner.key(&reference, limits)?;
            let name = owner.name(&key, &catalogue);
            if !owner.installed_now(&key)? {
                return Err(not_installed(&name));
            }
            rows.push(package_row(&name));
            let id = match &key {
                Key::Deb(_) => String::new(),
                Key::Flatpak { remote, reference } => {
                    if !self.keep_data {
                        rows.push(Row::new(
                            RowKind::Loss,
                            tr!("Also removed"),
                            tr!("The app’s own files in the home folder"),
                        ));
                    }
                    rows.push(Row::new(
                        RowKind::Text,
                        tr!("Source"),
                        source_name(&Source::Flatpak(remote.clone())),
                    ));
                    reference.clone()
                }
            };
            let frozen = Frozen {
                reference,
                name,
                version: String::new(),
                id,
                key,
            };
            match frozen.key {
                Key::Deb(_) => plans.debs.push(frozen),
                Key::Flatpak { .. } => plans.flatpaks.push(frozen),
            }
        }
        let (ids, also) = removal(&queries, &plans.debs)?;
        for (frozen, id) in plans.debs.iter_mut().zip(ids) {
            frozen.id = id;
        }
        if also.iter().any(|name| name == DESKTOP)
            || plans
                .debs
                .iter()
                .any(|frozen| frozen.key == Key::Deb(DESKTOP.to_owned()))
        {
            return Err(Refusal::failed(tr!(
                "The desktop needs this, so it cannot be removed"
            )));
        }
        if !also.is_empty() {
            rows.push(Row::new(
                RowKind::Count,
                tr!("Also removed"),
                also.len().to_string(),
            ));
            rows.push(Row::new(RowKind::Loss, tr!("Also removed"), joined(&also)));
        }
        plans.also = also;
        let all = names_of(&plans);
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: tr!("Remove {packages}", packages = all),
            rows,
            references: plans
                .debs
                .iter()
                .chain(&plans.flatpaks)
                .map(|frozen| frozen.reference.to_string())
                .collect(),
            prepared: plans,
        })
    }

    fn perform(plans: Plans, owner: &Packages, job: &Job) -> Result<Done<()>, Refusal> {
        let client = client(owner, job)?;
        job.expect(
            Unit::Things,
            (plans.debs.len() + plans.flatpaks.len()) as u64,
        );
        let done = remove(&plans, owner, &client, job);
        owner.changed();
        done?;
        Ok(Done {
            output: (),
            undo: job.undo()?,
        })
    }
}

fn removal(client: &Client, debs: &[Frozen]) -> Result<(Vec<String>, Vec<String>), Refusal> {
    let mut ids = Vec::new();
    let mut also = Vec::new();
    for frozen in debs {
        let Key::Deb(name) = &frozen.key else {
            continue;
        };
        let (id, more) = worker::plan_removal(client, name)
            .map_err(|error| refused(&error, Task::Remove, &frozen.name))?;
        ids.push(id);
        also.extend(more);
    }
    also.retain(|name| {
        !debs
            .iter()
            .any(|frozen| frozen.key == Key::Deb(name.clone()))
    });
    also.sort();
    also.dedup();
    Ok((ids, also))
}

fn remove(plans: &Plans, owner: &Packages, client: &Client, job: &Job) -> Result<(), Refusal> {
    if job.cancelled() {
        return Ok(());
    }
    if !plans.debs.is_empty() {
        let (ids, also) = removal(client, &plans.debs)?;
        let frozen: Vec<&String> = plans.debs.iter().map(|frozen| &frozen.id).collect();
        if ids.iter().collect::<Vec<_>>() != frozen || also != plans.also {
            return Err(changed_since());
        }
        let references: Vec<Ref<Package>> = plans
            .debs
            .iter()
            .filter_map(|frozen| match &frozen.key {
                Key::Deb(name) => Some(name),
                Key::Flatpak { .. } => None,
            })
            .chain(&also)
            .map(|name| owner.remember(&Key::Deb(name.clone())))
            .collect();
        if job.cancelled() {
            return Ok(());
        }
        let undo = Install {
            packages: Refs(references.clone()),
        };
        job.keep(undoing(undo, &references)?)?;
        let removed = client
            .remove(&ids, Mode::Apply, &|_| {})
            .map_err(|error| refused(&error, Task::Remove, &names(&plans.debs)));
        step(job, removed)?;
        job.advance(plans.debs.len() as u64);
    }
    for frozen in &plans.flatpaks {
        if job.cancelled() {
            return Ok(());
        }
        let undo = Install {
            packages: Refs(vec![owner.remember(&frozen.key)]),
        };
        job.keep(undoing(undo, std::slice::from_ref(&frozen.reference))?)?;
        let removed =
            flatpak::uninstall(&frozen.id, !plans.keep_data, &|_| {}, &Canceller::default())
                .map_err(flatpak_refused);
        if let Err(refusal) = removed {
            job.not_done()?;
            job.failed(frozen.reference.as_str(), refusal);
            continue;
        }
        job.advance(1);
    }
    Ok(())
}

/// One unused package that was prepared, with the reference it was prepared as.
struct Swept {
    reference: String,
    key: Key,
    id: String,
}

/// What removing unused packages froze.
pub struct Sweeping {
    swept: Vec<Swept>,
    also: Vec<String>,
}

impl Perform<Packages> for RemoveUnused {
    type Prepared = Sweeping;
    type Output = ();

    fn prepare(self, owner: &Packages, limits: &Limits) -> Result<Plan<Sweeping>, Refusal> {
        let catalogue = owner.catalogue();
        let queries = owner.queries();
        let unused = owner.unused()?;
        let mut swept: Vec<Swept> = Vec::new();
        let mut rows = Vec::new();
        for reference in deduplicated(self.packages) {
            let key = owner.key(&reference, limits)?;
            let name = owner.name(&key, &catalogue);
            if !unused.contains(&key) {
                return Err(Refusal::conflict(tr!(
                    "{name} is needed after all",
                    name = name.clone()
                )));
            }
            rows.push(package_row(&name));
            let id = match &key {
                Key::Deb(_) => String::new(),
                Key::Flatpak { reference, .. } => reference.clone(),
            };
            swept.push(Swept {
                reference: reference.to_string(),
                key,
                id,
            });
        }
        let debs: Vec<String> = swept
            .iter()
            .filter_map(|swept| match &swept.key {
                Key::Deb(name) => Some(name.clone()),
                Key::Flatpak { .. } => None,
            })
            .collect();
        let mut also = Vec::new();
        if !debs.is_empty() {
            let found = queries.resolve(&debs).map_err(unanswered)?;
            let mut ids = Vec::new();
            for name in &debs {
                let id = found
                    .iter()
                    .find(|package| package.name == *name && package.info == Info::Installed)
                    .map(|package| package.id.clone())
                    .ok_or_else(|| not_installed(name))?;
                ids.push(id);
            }
            for (swept, id) in swept
                .iter_mut()
                .filter(|swept| matches!(swept.key, Key::Deb(_)))
                .zip(ids.iter())
            {
                swept.id = id.clone();
            }
            let simulated = queries
                .remove_with_unneeded(&ids, Mode::Simulate, &|_| {})
                .map_err(|error| refused(&error, Task::Remove, &joined(&debs)))?;
            also = simulated
                .packages
                .iter()
                .filter(|package| package.info == Info::Removing && !debs.contains(&package.name))
                .map(|package| package.name.clone())
                .collect();
            also.sort();
            also.dedup();
            if !also.is_empty() {
                rows.push(Row::new(
                    RowKind::Count,
                    tr!("Also removed"),
                    also.len().to_string(),
                ));
                rows.push(Row::new(RowKind::Loss, tr!("Also removed"), joined(&also)));
            }
        }
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: trn!(
                "Remove 1 unused package",
                "Remove {count} unused packages",
                count = swept.len()
            ),
            rows,
            references: swept.iter().map(|swept| swept.reference.clone()).collect(),
            prepared: Sweeping { swept, also },
        })
    }

    fn perform(plans: Sweeping, owner: &Packages, job: &Job) -> Result<Done<()>, Refusal> {
        let client = client(owner, job)?;
        job.expect(Unit::Things, plans.swept.len() as u64);
        let done = sweep(&plans, owner, &client, job);
        owner.changed();
        done?;
        Ok(Done::new(()))
    }
}

fn sweep(plans: &Sweeping, owner: &Packages, client: &Client, job: &Job) -> Result<(), Refusal> {
    owner.forget();
    let unused = owner.unused()?;
    if plans.swept.iter().any(|swept| !unused.contains(&swept.key)) {
        return Err(changed_since());
    }
    if job.cancelled() {
        return Ok(());
    }
    let debs: Vec<&Swept> = plans
        .swept
        .iter()
        .filter(|swept| matches!(swept.key, Key::Deb(_)))
        .collect();
    if !debs.is_empty() {
        let ids: Vec<String> = debs.iter().map(|swept| swept.id.clone()).collect();
        let chosen: Vec<String> = debs
            .iter()
            .filter_map(|swept| match &swept.key {
                Key::Deb(name) => Some(name.clone()),
                Key::Flatpak { .. } => None,
            })
            .collect();
        let named = joined(&chosen);
        let simulated = client
            .remove_with_unneeded(&ids, Mode::Simulate, &|_| {})
            .map_err(|error| refused(&error, Task::Remove, &named))?;
        let mut also: Vec<String> = simulated
            .packages
            .iter()
            .filter(|package| package.info == Info::Removing && !chosen.contains(&package.name))
            .map(|package| package.name.clone())
            .collect();
        also.sort();
        also.dedup();
        if also != plans.also {
            return Err(changed_since());
        }
        if job.cancelled() {
            return Ok(());
        }
        let removed = client
            .remove_with_unneeded(&ids, Mode::Apply, &|_| {})
            .map_err(|error| refused(&error, Task::Remove, &named));
        step(job, removed)?;
        job.advance(debs.len() as u64);
    }
    for swept in plans
        .swept
        .iter()
        .filter(|swept| matches!(swept.key, Key::Flatpak { .. }))
    {
        if job.cancelled() {
            return Ok(());
        }
        let Key::Flatpak { reference, .. } = &swept.key else {
            continue;
        };
        let removed = flatpak::uninstall(reference, false, &|_| {}, &Canceller::default())
            .map_err(flatpak_refused);
        if let Err(refusal) = removed {
            job.not_done()?;
            job.failed(swept.reference.as_str(), refusal);
            continue;
        }
        job.advance(1);
    }
    Ok(())
}

/// One update that was prepared, with the reference it was prepared as.
struct Chosen {
    reference: Ref<Update>,
    pending: Pending,
}

/// What installing updates froze: the updates, and what to do once they are installed.
pub struct Updating {
    chosen: Vec<Chosen>,
    then: Then,
}

fn pending_name(pending: &Pending, owner: &Packages, catalogue: &Catalogue) -> String {
    match pending {
        Pending::Deb(package) => owner.name(&Key::Deb(package.name.clone()), catalogue),
        Pending::Flatpak(update) => match update.name.is_empty() {
            true => flatpak_id(&update.reference).to_owned(),
            false => update.name.clone(),
        },
    }
}

impl Perform<Packages> for InstallUpdate {
    type Prepared = Updating;
    type Output = ();

    fn prepare(self, owner: &Packages, limits: &Limits) -> Result<Plan<Updating>, Refusal> {
        let catalogue = owner.catalogue();
        let queries = owner.queries();
        let references: Vec<Ref<Update>> = match self.updates {
            Some(updates) => deduplicated(updates),
            None => owner
                .updates()?
                .iter()
                .map(|pending| Ref::new(&owner.update_token(pending)))
                .collect(),
        };
        let chosen: Vec<Chosen> = references
            .iter()
            .map(|reference| {
                owner.update(reference, limits).map(|pending| Chosen {
                    reference: reference.clone(),
                    pending,
                })
            })
            .collect::<Result<_, Refusal>>()?;
        if chosen.is_empty() {
            return Err(no_update());
        }
        let mut rows = Vec::new();
        for chosen in &chosen {
            let name = pending_name(&chosen.pending, owner, &catalogue);
            rows.push(Row::new(RowKind::Thing, tr!("Update"), name));
        }
        let debs: Vec<bande_packages::Package> = chosen
            .iter()
            .filter_map(|chosen| match &chosen.pending {
                Pending::Deb(package) => Some(package.clone()),
                Pending::Flatpak(_) => None,
            })
            .collect();
        let deb_ids: Vec<String> = debs.iter().map(|package| package.id.clone()).collect();
        let classes = update::Update::of(&queries, debs).map_err(unanswered)?;
        if !deb_ids.is_empty() {
            let download: u64 = queries
                .details(&deb_ids)
                .map_err(unanswered)?
                .iter()
                .map(|details| details.download)
                .sum();
            if download > 0 {
                rows.push(Row::new(
                    RowKind::Size,
                    tr!("Download"),
                    format_size(download),
                ));
            }
        }
        let live: Vec<String> = classes
            .iter()
            .filter(|update| update.class != Class::Offline)
            .map(|update| update.id.clone())
            .collect();
        let pulls_offline = update::pulls_offline(&queries, &live).map_err(unanswered)?;
        let restart = classes
            .iter()
            .any(|update| matches!(update.class, Class::Offline | Class::Boot))
            || pulls_offline;
        let then = self.then.unwrap_or(Then::Nothing);
        match (restart, then) {
            (_, Then::Restart) => rows.push(Row::new(
                RowKind::Text,
                tr!("Restart"),
                tr!("The computer restarts afterwards"),
            )),
            (_, Then::ShutDown) => rows.push(Row::new(
                RowKind::Text,
                tr!("Shut Down"),
                tr!("The computer shuts down afterwards"),
            )),
            (true, Then::Nothing) => rows.push(Row::new(
                RowKind::Text,
                tr!("Restart"),
                tr!("The computer has to restart afterwards"),
            )),
            (false, Then::Nothing) => {}
        }
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: trn!(
                "Install 1 update",
                "Install {count} updates",
                count = chosen.len()
            ),
            rows,
            references: references
                .iter()
                .map(Ref::as_str)
                .map(str::to_owned)
                .collect(),
            prepared: Updating { chosen, then },
        })
    }

    fn perform(updates: Updating, owner: &Packages, job: &Job) -> Result<Done<()>, Refusal> {
        let client = client(owner, job)?;
        job.expect(Unit::Things, updates.chosen.len() as u64);
        let done = update_all(&updates, owner, &client, job);
        owner.changed();
        done?;
        Ok(Done::new(()))
    }
}

fn update_all(
    updates: &Updating,
    owner: &Packages,
    client: &Client,
    job: &Job,
) -> Result<(), Refusal> {
    if job.cancelled() {
        return Ok(());
    }
    owner.forget();
    let still: HashSet<String> = owner
        .updates()?
        .iter()
        .map(|pending| owner.update_token(pending))
        .collect();
    let (mut debs, mut flatpaks) = (Vec::new(), Vec::new());
    for chosen in &updates.chosen {
        match still.contains(&owner.update_token(&chosen.pending)) {
            true => match &chosen.pending {
                Pending::Deb(package) => debs.push((package.clone(), chosen.reference.to_string())),
                Pending::Flatpak(update) => {
                    flatpaks.push((update.clone(), chosen.reference.to_string()))
                }
            },
            false => {
                job.not_done()?;
                job.failed(chosen.reference.as_str(), changed_since());
            }
        }
    }
    if debs.is_empty() && flatpaks.is_empty() {
        return Ok(());
    }
    if job.cancelled() {
        return Ok(());
    }
    let flatpak_references: Vec<String> = flatpaks
        .iter()
        .map(|(update, _)| update.reference.clone())
        .collect();
    let mut installed_flatpaks = 0;
    if let Err(error) = update::update_flatpaks(&flatpak_references, false, &|_, _| {}) {
        let refusal = flatpak_refused(error);
        job.not_done()?;
        for (_, reference) in &flatpaks {
            job.failed(reference.as_str(), refusal.clone());
        }
        if debs.is_empty() {
            return Ok(());
        }
    } else {
        installed_flatpaks = flatpaks.len();
        job.advance(flatpaks.len() as u64);
    }
    if !debs.is_empty() {
        if job.cancelled() {
            return Ok(());
        }
        let named = joined(
            &debs
                .iter()
                .map(|(package, _)| package.name.clone())
                .collect::<Vec<_>>(),
        );
        let classes = update::Update::of(
            client,
            debs.iter().map(|(package, _)| package.clone()).collect(),
        )
        .map_err(unanswered)?;
        let installed = update::apply(
            &owner.system,
            client,
            &classes,
            installed_flatpaks,
            &|_, _| {},
        )
        .map_err(|failed| refused(&failed.error, Task::Update, &named));
        step(job, installed)?;
        job.advance(debs.len() as u64);
    }
    if job.cancelled() {
        return Ok(());
    }
    match updates.then {
        Then::Nothing => {}
        Then::Restart => step(job, owner.program.end_session(SessionEnd::Restart))?,
        Then::ShutDown => step(job, owner.program.end_session(SessionEnd::ShutDown))?,
    }
    Ok(())
}

impl Perform<Packages> for Open {
    type Prepared = String;
    type Output = ();

    fn prepare(self, owner: &Packages, limits: &Limits) -> Result<Plan<String>, Refusal> {
        let catalogue = owner.catalogue();
        let key = owner.key(&self.package, limits)?;
        let app = app_of(&catalogue, &key)
            .ok_or_else(|| Refusal::not_found(tr!("There is no app for this package")))?;
        let name = app.name.clone();
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Show {name} in Software", name = name.clone()),
            rows: vec![package_row(&name)],
            references: vec![self.package.to_string()],
            prepared: app.key().to_owned(),
        })
    }

    fn perform(app: String, owner: &Packages, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.program.launch(vec![app])?;
        Ok(Done::new(()))
    }
}

impl Perform<Packages> for StartCheck {
    type Prepared = ();
    type Output = ();

    fn prepare(self, _owner: &Packages, _limits: &Limits) -> Result<Plan<()>, Refusal> {
        Ok(Plan {
            effects: vec![Effect::Disrupt],
            summary: tr!("Check for updates"),
            rows: vec![Row::new(
                RowKind::Text,
                tr!("Sources"),
                tr!("The package lists, the app catalogue and the updates are fetched again"),
            )],
            references: Vec::new(),
            prepared: (),
        })
    }

    fn perform((): (), owner: &Packages, job: &Job) -> Result<Done<()>, Refusal> {
        let client = client(owner, job)?;
        let refreshed = client.refresh(false, &|_| {}).map_err(|error| {
            let refusal = unanswered(error);
            match refusal.reason {
                Reason::Unavailable => refusal,
                reason => Refusal::new(reason, tr!("The package lists could not be fetched")),
            }
        });
        let flatpaks = flatpak::refresh_catalogue().or_else(|error| match error {
            flatpak::Error::Missing => Ok(()),
            error => Err(flatpak_refused(error)),
        });
        owner.changed();
        refreshed?;
        flatpaks?;
        Ok(Done::new(()))
    }
}
