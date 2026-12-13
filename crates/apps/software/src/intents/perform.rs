use std::collections::HashMap;

use bande_fs::format_size;
use bande_intents::{
    Done, Effect, Job, Limits, Perform, Plan, Reason, Ref, Refs, Refusal, Row, RowKind, Undo, Unit,
};
use bande_l10n::tr;
use bande_packages::flatpak::{self, Canceller, permissions};
use bande_packages::x11::flatpak_needs_x11;
use bande_packages::{Client, Info, Mode, native};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedObjectPath, Value};

use super::{Install, Remove, StartCheck};
use super::{Key, Package, Packages, flatpak_id, flatpak_refused, refused, unanswered};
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

fn deduplicated(references: Refs<Package>) -> Vec<Ref<Package>> {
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
            .filter(|package| package.info == Info::Installing && also.contains(&package.name))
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
                        return Err(Refusal::invalid(
                            "keep_data",
                            vec![tr!("on: a Flatpak’s own files are kept when it is removed")],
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
            flatpak::uninstall(&frozen.id, &|_| {}, &Canceller::default()).map_err(flatpak_refused);
        if let Err(refusal) = removed {
            job.not_done()?;
            job.failed(frozen.reference.as_str(), refusal);
            continue;
        }
        if let Err(error) = flatpak::uninstall_unused() {
            tracing::warn!(
                "cannot remove the unused runtimes of {}: {error}",
                flatpak_id(&frozen.id)
            );
        }
        job.advance(1);
    }
    Ok(())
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
