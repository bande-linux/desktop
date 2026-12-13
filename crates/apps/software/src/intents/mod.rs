mod declared;
mod perform;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bande_dav::References;
use bande_intents::{
    Describe, Domain, Effect, Find, Found, Intent, Limits, List, Name, Ref, Refs, Refusal, Store,
    Text, Undo, Wanted,
};
use bande_l10n::tr;
use bande_packages::flatpak::{self, Permission, permissions};
use bande_packages::{
    Class, Client, Info, Package as Available, Restart, debian_arch, running_release,
};
use bande_toolkit::SessionEnd;
use zbus::blocking::Connection;

use declared::NOTES;
pub use declared::{
    Find as FindPackages, FindUnused, FindUpdate, Get, Install, InstallUpdate, Open, Package,
    Remove, RemoveUnused, StartCheck, Then, Update,
};

use crate::catalog::{Bundle, Component, search};
use crate::media::{Catalogue, catalogue};
use crate::view::Source;
use crate::view::{
    Task, block_text, deb, flatpak_reference, origin_name, problem_text, source_name, sources,
};
use crate::worker::{self, Problem};

const DOMAIN: &str = "software";
const FOLDER: &str = "bande-software";
const REMEMBERED: &str = "packages";
const FRESH: Duration = Duration::from_secs(30);
const KNOWN: usize = 50_000;
const DEB: &str = "deb";
const FLATPAK: &str = "flatpak";
const DEB_UPDATE: &str = "deb-update";
const FLATPAK_UPDATE: &str = "flatpak-update";

/// What the software domain asks of its program: showing a package, and ending the session when
/// installing updates finishes it.
pub trait Program: Send + Sync + 'static {
    /// Opens `arguments` as a launch with them does, showing the app of the first one.
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal>;

    /// Asks for the session to end, restarting or shutting the computer down.
    fn end_session(&self, ending: SessionEnd) -> Result<(), Refusal>;
}

/// The software domain, over the system's package manager and the person's Flatpaks.
/// `changed` is called after packages were installed or removed, or the sources were checked.
pub fn domain(
    program: impl Program,
    changed: impl Fn() + Send + Sync + 'static,
) -> Domain<Packages> {
    let program: Arc<dyn Program> = Arc::new(program);
    let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(changed);
    Domain::new(move |_| Packages::open(Arc::clone(&program), Arc::clone(&changed)))
        .find::<FindPackages>()
        .find::<FindUpdate>()
        .find::<FindUnused>()
        .get::<Get, Package>()
        .perform::<Install>()
        .perform::<Remove>()
        .perform::<InstallUpdate>()
        .perform::<Open>()
        .perform::<RemoveUnused>()
        .perform::<StartCheck>()
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Key {
    Deb(String),
    Flatpak { remote: String, reference: String },
}

impl Key {
    fn line(&self) -> String {
        match self {
            Self::Deb(name) => format!("{name}\n"),
            Self::Flatpak { remote, reference } => format!("{remote}\t{reference}\n"),
        }
    }

    fn parse(line: &str) -> Self {
        match line.split_once('\t') {
            Some((remote, reference)) => Self::Flatpak {
                remote: remote.to_owned(),
                reference: reference.to_owned(),
            },
            None => Self::Deb(line.to_owned()),
        }
    }
}

#[derive(Debug, Clone)]
enum Pending {
    Deb(Available),
    Flatpak(flatpak::Update),
}

struct Held<T> {
    at: Instant,
    value: Arc<T>,
}

fn fresh<T>(held: &Option<Held<T>>) -> Option<Arc<T>> {
    held.as_ref()
        .filter(|held| held.at.elapsed() < FRESH)
        .map(|held| Arc::clone(&held.value))
}

/// What the software domain knows: the catalogue, the updates, and the references it gave.
pub struct Packages {
    system: Connection,
    arch: &'static str,
    references: References,
    remembered: PathBuf,
    kept: Mutex<BTreeSet<Key>>,
    known: Mutex<HashMap<String, Key>>,
    catalogue: Mutex<Option<Held<Catalogue>>>,
    updates: Mutex<Option<Held<Vec<Pending>>>>,
    unused: Mutex<Option<Held<Vec<Key>>>>,
    program: Arc<dyn Program>,
    changed: Arc<dyn Fn() + Send + Sync>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unreachable(error: &std::io::Error) -> Refusal {
    Refusal::unavailable(error.to_string())
}

fn no_package() -> Refusal {
    Refusal::not_found(tr!("There is no such package"))
}

fn no_update() -> Refusal {
    Refusal::not_found(tr!("There is no such update"))
}

pub(crate) fn refused(error: &bande_packages::Error, task: Task, name: &str) -> Refusal {
    let Some(failure) = worker::failure(error) else {
        return Refusal::new(bande_intents::Reason::Declined, tr!("It was cancelled"));
    };
    let message = problem_text(failure.problem, task, name);
    match failure.problem {
        Problem::NotAuthorized => Refusal::new(bande_intents::Reason::Declined, message),
        Problem::NoNetwork | Problem::Locked | Problem::NoPackageKit => {
            Refusal::unavailable(message)
        }
        Problem::NotFound => Refusal::not_found(message),
        _ => Refusal::failed(message),
    }
}

pub(crate) fn unanswered(error: bande_packages::Error) -> Refusal {
    let Some(failure) = worker::failure(&error) else {
        return Refusal::new(bande_intents::Reason::Declined, tr!("It was cancelled"));
    };
    match failure.problem {
        Problem::NoPackageKit => Refusal::unavailable(tr!(
            "Looking up packages needs PackageKit, which isn’t installed"
        )),
        Problem::NoNetwork => Refusal::unavailable(tr!(
            "The package sources can’t be reached. Check your internet connection and try again"
        )),
        Problem::Locked => Refusal::unavailable(tr!(
            "Another installation or update is running. Try again when it finishes"
        )),
        Problem::NotAuthorized => Refusal::new(
            bande_intents::Reason::Declined,
            tr!("Looking up packages wasn’t allowed"),
        ),
        Problem::NotFound => no_package(),
        _ => Refusal::failed(tr!("PackageKit couldn’t look up the packages")),
    }
}

pub(crate) fn flatpak_refused(error: flatpak::Error) -> Refusal {
    let cause = error.cause();
    match error {
        flatpak::Error::Missing => Refusal::unavailable(error.to_string()),
        flatpak::Error::Cancelled => {
            Refusal::new(bande_intents::Reason::Declined, tr!("It was cancelled"))
        }
        flatpak::Error::Failed(details) => match cause {
            flatpak::Cause::NoNetwork => Refusal::unavailable(details),
            _ => Refusal::failed(details),
        },
    }
}

fn permission_word(permission: Permission) -> &'static str {
    match permission {
        Permission::Network => "network",
        Permission::AllFiles => "all_files",
        Permission::Home => "home",
        Permission::ReadOnlyFiles => "read_files",
        Permission::Folders => "folders",
        Permission::Devices => "devices",
        Permission::Audio => "sound",
        Permission::Bluetooth => "bluetooth",
        Permission::Printing => "printing",
        Permission::Ssh => "ssh_keys",
        Permission::X11 => "x11",
        Permission::SessionBus => "session_bus",
        Permission::SystemBus => "system_bus",
        Permission::Settings => "settings",
    }
}

fn app_of<'a>(catalogue: &'a Catalogue, key: &Key) -> Option<&'a Component> {
    match key {
        Key::Deb(name) => catalogue
            .apps
            .iter()
            .find(|app| deb(app) == Some(name.as_str())),
        Key::Flatpak { reference, .. } => {
            let installed = catalogue
                .flatpaks
                .values()
                .find(|installed| installed.reference == *reference);
            catalogue.apps.iter().find(|app| {
                installed.is_some_and(|installed| app.key() == installed.id)
                    || app.bundles.iter().any(|bundle| {
                        matches!(bundle, Bundle::Flatpak { reference: known, .. } if known == reference)
                    })
            })
        }
    }
}

fn installed_flatpaks() -> Result<HashSet<String>, Refusal> {
    let mut references = HashSet::new();
    for installed in [flatpak::installed(), flatpak::installed_runtimes()] {
        match installed {
            Ok(installed) => {
                references.extend(installed.into_iter().map(|installed| installed.reference));
            }
            Err(flatpak::Error::Missing) => {}
            Err(error) => return Err(flatpak_refused(error)),
        }
    }
    Ok(references)
}

fn flatpak_id(reference: &str) -> &str {
    reference.split('/').nth(1).unwrap_or(reference)
}

fn keys_of(app: &Component, catalogue: &Catalogue) -> Vec<Key> {
    let installed = catalogue.flatpaks.get(app.key());
    sources(app)
        .into_iter()
        .filter_map(|source| match source {
            Source::Debian => deb(app).map(|name| Key::Deb(name.to_owned())),
            Source::Flatpak(remote) => {
                let reference = installed
                    .filter(|installed| installed.origin == remote)
                    .map(|installed| installed.reference.as_str())
                    .or_else(|| flatpak_reference(app, &remote))?;
                Some(Key::Flatpak {
                    reference: reference.to_owned(),
                    remote,
                })
            }
        })
        .collect()
}

impl Packages {
    fn open(
        program: Arc<dyn Program>,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, Refusal> {
        let folder = bande_xdg::data_home()
            .ok_or_else(|| Refusal::unavailable(tr!("Neither XDG_DATA_HOME nor HOME is set")))?
            .join(FOLDER);
        fs::create_dir_all(&folder).map_err(|error| unreachable(&error))?;
        let references = References::of(&folder).map_err(|error| unreachable(&error))?;
        let remembered = folder.join(REMEMBERED);
        let kept = match fs::read_to_string(&remembered) {
            Ok(text) => text.lines().map(Key::parse).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(error) => return Err(unreachable(&error)),
        };
        let system =
            Connection::system().map_err(|error| Refusal::unavailable(error.to_string()))?;
        Ok(Self {
            system,
            arch: debian_arch(),
            references,
            remembered,
            kept: Mutex::new(kept),
            known: Mutex::default(),
            catalogue: Mutex::default(),
            updates: Mutex::default(),
            unused: Mutex::default(),
            program,
            changed,
        })
    }

    fn queries(&self) -> Client {
        Client::background(&self.system)
    }

    fn catalogue(&self) -> Arc<Catalogue> {
        let mut held = locked(&self.catalogue);
        if let Some(catalogue) = fresh(&held) {
            return catalogue;
        }
        let mut loaded = catalogue();
        loaded.apps.retain(|app| !app.needs_x11);
        let loaded = Arc::new(loaded);
        *held = Some(Held {
            at: Instant::now(),
            value: Arc::clone(&loaded),
        });
        loaded
    }

    fn updates(&self) -> Result<Arc<Vec<Pending>>, Refusal> {
        let mut held = locked(&self.updates);
        if let Some(updates) = fresh(&held) {
            return Ok(updates);
        }
        let debs = self.queries().updates().map_err(unanswered)?;
        let flatpaks = flatpak::updates(false).unwrap_or_else(|error| {
            if error != flatpak::Error::Missing {
                tracing::warn!("cannot look for Flatpak updates: {error}");
            }
            Vec::new()
        });
        let pending = Arc::new(
            debs.into_iter()
                .map(Pending::Deb)
                .chain(flatpaks.into_iter().map(Pending::Flatpak))
                .collect(),
        );
        *held = Some(Held {
            at: Instant::now(),
            value: Arc::clone(&pending),
        });
        Ok(pending)
    }

    /// The packages that nothing needs anymore: Debian packages nothing depends on, and Flatpak
    /// runtimes nothing runs with.
    fn unused(&self) -> Result<Arc<Vec<Key>>, Refusal> {
        let mut held = locked(&self.unused);
        if let Some(unused) = fresh(&held) {
            return Ok(unused);
        }
        let debs = worker::unused().map_err(|reason| {
            tracing::warn!("cannot list the packages that are no longer needed: {reason}");
            Refusal::failed(tr!(
                "The packages that are no longer needed could not be listed"
            ))
        })?;
        let runtimes = flatpak::unused().or_else(|error| match error {
            flatpak::Error::Missing => Ok(Vec::new()),
            error => Err(flatpak_refused(error)),
        })?;
        let listed = Arc::new(
            debs.into_iter()
                .map(Key::Deb)
                .chain(runtimes.into_iter().map(|installed| Key::Flatpak {
                    remote: installed.origin,
                    reference: installed.reference,
                }))
                .collect::<Vec<Key>>(),
        );
        *held = Some(Held {
            at: Instant::now(),
            value: Arc::clone(&listed),
        });
        Ok(listed)
    }

    fn forget(&self) {
        *locked(&self.catalogue) = None;
        *locked(&self.updates) = None;
        *locked(&self.unused) = None;
    }

    fn changed(&self) {
        self.forget();
        (self.changed)();
    }

    fn token(&self, key: &Key) -> String {
        let token = match key {
            Key::Deb(name) => self.references.token(DEB, name),
            Key::Flatpak { remote, reference } => self
                .references
                .token(&format!("{FLATPAK}:{remote}"), reference),
        };
        let mut known = locked(&self.known);
        if known.len() >= KNOWN {
            known.clear();
        }
        known.insert(token.clone(), key.clone());
        token
    }

    fn package(&self, key: &Key) -> Ref<Package> {
        Ref::new(&self.token(key))
    }

    fn remember(&self, key: &Key) -> Ref<Package> {
        let mut kept = locked(&self.kept);
        if kept.insert(key.clone()) {
            let listed: String = kept.iter().map(Key::line).collect();
            if let Err(error) = bande_xdg::replace_private_file(&self.remembered, listed) {
                tracing::warn!("cannot remember the package {key:?}: {error}");
            }
        }
        drop(kept);
        self.package(key)
    }

    fn key(&self, reference: &Ref<Package>, limits: &Limits) -> Result<Key, Refusal> {
        match limits.covers(DOMAIN, reference.as_str()) {
            true => self.key_of(reference.token()),
            false => Err(no_package()),
        }
    }

    fn key_of(&self, token: &str) -> Result<Key, Refusal> {
        if let Some(key) = locked(&self.known).get(token) {
            return Ok(key.clone());
        }
        let catalogue = self.catalogue();
        let catalogued = catalogue
            .apps
            .iter()
            .flat_map(|app| keys_of(app, &catalogue));
        let installed = catalogue.flatpaks.values().map(|installed| Key::Flatpak {
            remote: installed.origin.clone(),
            reference: installed.reference.clone(),
        });
        let kept: Vec<Key> = locked(&self.kept).iter().cloned().collect();
        let found = catalogued
            .chain(installed)
            .chain(kept)
            .find(|key| self.token(key) == token);
        found.ok_or_else(no_package)
    }

    fn update_token(&self, pending: &Pending) -> String {
        match pending {
            Pending::Deb(package) => self.references.token(DEB_UPDATE, &package.id),
            Pending::Flatpak(update) => self.references.token(
                FLATPAK_UPDATE,
                &format!("{}\n{}", update.reference, update.version),
            ),
        }
    }

    fn update(&self, reference: &Ref<Update>, limits: &Limits) -> Result<Pending, Refusal> {
        if !limits.covers(DOMAIN, reference.as_str()) {
            return Err(no_update());
        }
        self.updates()?
            .iter()
            .find(|pending| self.update_token(pending) == reference.token())
            .cloned()
            .ok_or_else(no_update)
    }

    fn name(&self, key: &Key, catalogue: &Catalogue) -> String {
        match (app_of(catalogue, key), key) {
            (Some(app), _) => app.name.clone(),
            (None, Key::Deb(name)) => name.clone(),
            (None, Key::Flatpak { reference, .. }) => flatpak_id(reference).to_owned(),
        }
    }

    fn deb_installed(&self, name: &str) -> Result<bool, Refusal> {
        let found = self.queries().resolve_installed(name).map_err(unanswered)?;
        Ok(found.iter().any(|package| package.name == name))
    }

    fn installed_debs(&self, keys: &[Key]) -> Result<HashSet<String>, Refusal> {
        let names: BTreeSet<String> = keys
            .iter()
            .filter_map(|key| match key {
                Key::Deb(name) => Some(name.clone()),
                Key::Flatpak { .. } => None,
            })
            .collect();
        if names.is_empty() {
            return Ok(HashSet::new());
        }
        let names: Vec<String> = names.into_iter().collect();
        let found = self.queries().resolve(&names).map_err(unanswered)?;
        Ok(found
            .into_iter()
            .filter(|package| package.info == Info::Installed)
            .map(|package| package.name)
            .collect())
    }

    fn still(&self, packages: Refs<Package>, installed: bool) -> Vec<Ref<Package>> {
        packages
            .0
            .into_iter()
            .filter(|reference| {
                self.key_of(reference.token())
                    .and_then(|key| self.installed_now(&key))
                    .inspect_err(|refusal| {
                        tracing::warn!("cannot tell what is left to undo: {}", refusal.message);
                    })
                    .map_or(true, |now| now == installed)
            })
            .collect()
    }

    fn installed_now(&self, key: &Key) -> Result<bool, Refusal> {
        match key {
            Key::Deb(name) => self.deb_installed(name),
            Key::Flatpak { reference, .. } => Ok(installed_flatpaks()?.contains(reference)),
        }
    }

    fn describe_deb(
        &self,
        name: &str,
        installed: bool,
        wanted: &Wanted,
        thing: &mut Package,
    ) -> Result<(), Refusal> {
        let queries = self.queries();
        let described = ["summary", "notes"]
            .iter()
            .any(|property| wanted.has(property));
        if described && thing.summary.is_none() {
            let found = queries.resolve(&[name.to_owned()]).map_err(unanswered)?;
            if let Some(chosen) = found.iter().find(|package| package.name == name) {
                let details = queries
                    .details(std::slice::from_ref(&chosen.id))
                    .map_err(unanswered)?;
                if let Some(details) = details.first() {
                    thing.summary = Some(Text::clipped(&details.summary));
                    thing.notes = wanted
                        .has("notes")
                        .then(|| Text::clipped(&details.description));
                }
            }
        }
        if ["version", "size", "source"]
            .iter()
            .any(|property| wanted.has(property))
        {
            let facts = worker::details(&queries, self.arch, name).map_err(unanswered)?;
            thing.version = facts
                .installed
                .clone()
                .or(facts.available.clone())
                .map(|version| Text::clipped(&version));
            let size = match installed {
                true => facts.size,
                false => facts.download,
            };
            let known = facts.installed.is_some() || facts.available.is_some();
            thing.size = known.then(|| i64::try_from(size).unwrap_or(i64::MAX));
            thing.source =
                (!facts.origin.is_empty()).then(|| Name::new(&origin_name(&facts.origin)));
        }
        if wanted.has("restart") && !installed {
            let found = queries.resolve(&[name.to_owned()]).map_err(unanswered)?;
            if let Some(chosen) = bande_packages::native(&found, name, self.arch) {
                let pulled = worker::pulled(&queries, std::slice::from_ref(&chosen.id))
                    .map_err(unanswered)?;
                thing.restart = Some(pulled.restart);
            }
        }
        Ok(())
    }

    fn describe_flatpak(
        &self,
        remote: &str,
        reference: &str,
        installed: bool,
        wanted: &Wanted,
        thing: &mut Package,
    ) -> Result<(), Refusal> {
        thing.restart = Some(false);
        thing.source = Some(Name::new(&source_name(&Source::Flatpak(remote.to_owned()))));
        if !["version", "size", "permissions"]
            .iter()
            .any(|property| wanted.has(property))
        {
            return Ok(());
        }
        let facts = flatpak::facts(remote, reference, installed).map_err(flatpak_refused)?;
        thing.version = (!facts.version.is_empty()).then(|| Text::clipped(&facts.version));
        let size = match installed {
            true => facts.size,
            false => facts.download.saturating_add(facts.runtime_download),
        };
        thing.size = Some(i64::try_from(size).unwrap_or(i64::MAX));
        thing.permissions = Some(List(
            permissions(&facts.metadata)
                .into_iter()
                .map(|permission| Text::from(permission_word(permission)))
                .collect(),
        ));
        Ok(())
    }
}

impl Store for Packages {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<Package>::parse(reference).ok_or_else(no_package)?;
        let key = self.key_of(reference.token())?;
        let mut looked = String::new();
        for property in properties {
            match property.as_str() {
                "installed" => {
                    looked.push_str(&format!("installed={}\n", self.installed_now(&key)?))
                }
                _ => return Err(Refusal::invalid("properties", vec!["installed".to_owned()])),
            }
        }
        Ok(looked)
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(remove) = undo.arguments::<Remove>() {
            let left = self.still(remove.packages, true);
            let keep_data = remove.keep_data;
            return left_undo(
                Remove {
                    packages: Refs(left.clone()),
                    keep_data,
                },
                &left,
            );
        }
        if let Some(install) = undo.arguments::<Install>() {
            let left = self.still(install.packages, false);
            return left_undo(
                Install {
                    packages: Refs(left.clone()),
                },
                &left,
            );
        }
        Ok(Some(undo))
    }
}

fn left_undo<I: Intent>(intent: I, left: &[Ref<Package>]) -> Result<Option<Undo>, Refusal> {
    match left.is_empty() {
        true => Ok(None),
        false => perform::undoing(intent, left).map(Some),
    }
}

impl Find<Packages> for FindPackages {
    type Thing = Package;

    fn find(self, packages: &Packages, limits: &Limits) -> Result<Found<Package>, Refusal> {
        let catalogue = packages.catalogue();
        let text = self.text.map(|text| text.0).unwrap_or_default();
        let described = limits.allows(DOMAIN, Effect::ReadForeign);
        let mut seen = HashSet::new();
        let keys: Vec<Key> = search(&catalogue.apps, &text, described)
            .into_iter()
            .filter_map(|index| catalogue.apps.get(index))
            .flat_map(|app| keys_of(app, &catalogue))
            .filter(|key| seen.insert(key.clone()))
            .collect();
        let (debs, flatpaks) = match self.installed {
            Some(_) => (packages.installed_debs(&keys)?, installed_flatpaks()?),
            None => (HashSet::new(), HashSet::new()),
        };
        let installed = |key: &Key| match key {
            Key::Deb(name) => debs.contains(name),
            Key::Flatpak { reference, .. } => flatpaks.contains(reference),
        };
        let references = keys
            .iter()
            .filter(|key| self.installed.is_none_or(|wanted| installed(key) == wanted))
            .map(|key| packages.package(key))
            .filter(|reference| limits.covers(DOMAIN, reference.as_str()))
            .collect();
        Ok(Found {
            references,
            matched_foreign: described && !text.trim().is_empty(),
        })
    }
}

impl Find<Packages> for FindUpdate {
    type Thing = Update;

    fn find(self, packages: &Packages, limits: &Limits) -> Result<Found<Update>, Refusal> {
        Ok(Found::new(
            packages
                .updates()?
                .iter()
                .map(|pending| Ref::new(&packages.update_token(pending)))
                .filter(|reference: &Ref<Update>| limits.covers(DOMAIN, reference.as_str()))
                .collect(),
        ))
    }
}

impl Find<Packages> for FindUnused {
    type Thing = Package;

    fn find(self, packages: &Packages, limits: &Limits) -> Result<Found<Package>, Refusal> {
        let catalogue = packages.catalogue();
        let unused = packages.unused()?.clone();
        let words: Vec<String> = self
            .text
            .map(|text| text.0.split_whitespace().map(str::to_lowercase).collect())
            .unwrap_or_default();
        let references = unused
            .iter()
            .filter(|key| {
                let name = packages.name(key, &catalogue).to_lowercase();
                words
                    .iter()
                    .all(|word| word.is_empty() || name.contains(word))
            })
            .map(|key| packages.package(key))
            .filter(|reference| limits.covers(DOMAIN, reference.as_str()))
            .collect();
        Ok(Found {
            references,
            matched_foreign: false,
        })
    }
}

impl Describe<Package> for Packages {
    fn describe(
        &self,
        reference: &Ref<Package>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Package, Refusal> {
        let key = self.key(reference, limits)?;
        let catalogue = self.catalogue();
        let app = app_of(&catalogue, &key);
        let installed = self.installed_now(&key)?;
        let name = Name::new(&self.name(&key, &catalogue));
        let mut thing = Package {
            reference: reference.clone(),
            title: name.clone(),
            name: Some(name),
            summary: app.map(|app| Text::clipped(&app.summary)),
            notes: app.filter(|_| wanted.has("notes")).map(|app| {
                let blocks: Vec<String> = app.description.iter().map(block_text).collect();
                Text::<NOTES>::clipped(&blocks.join("\n\n"))
            }),
            version: None,
            size: None,
            installed: Some(installed),
            restart: None,
            source: None,
            permissions: None,
        };
        match &key {
            Key::Deb(name) => self.describe_deb(name, installed, wanted, &mut thing)?,
            Key::Flatpak { remote, reference } => {
                self.describe_flatpak(remote, reference, installed, wanted, &mut thing)?
            }
        }
        Ok(thing)
    }
}

fn restarts(client: &Client, package: &Available) -> Result<bool, bande_packages::Error> {
    let restart = client
        .update_details(std::slice::from_ref(&package.id))?
        .first()
        .map(|detail| detail.restart)
        .unwrap_or(Restart::None);
    Ok(Class::of(package, restart, &running_release()) == Class::Offline)
}

impl Describe<Update> for Packages {
    fn describe(
        &self,
        reference: &Ref<Update>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Update, Refusal> {
        let pending = self.update(reference, limits)?;
        let catalogue = self.catalogue();
        let queries = self.queries();
        Ok(match pending {
            Pending::Deb(package) => {
                let key = Key::Deb(package.name.clone());
                let size = match wanted.has("size") {
                    true => queries
                        .details(std::slice::from_ref(&package.id))
                        .map_err(unanswered)?
                        .first()
                        .map(|details| i64::try_from(details.download).unwrap_or(i64::MAX)),
                    false => None,
                };
                let restart = match wanted.has("restart") {
                    true => Some(restarts(&queries, &package).map_err(unanswered)?),
                    false => None,
                };
                Update {
                    reference: reference.clone(),
                    title: Name::new(&self.name(&key, &catalogue)),
                    package: Some(self.remember(&Key::Deb(package.name.clone()))),
                    version: Some(Text::clipped(&package.version)),
                    size,
                    restart,
                }
            }
            Pending::Flatpak(update) => {
                let installed = catalogue.flatpaks.get(&update.id);
                Update {
                    reference: reference.clone(),
                    title: Name::new(&update.name),
                    package: installed.map(|installed| {
                        self.package(&Key::Flatpak {
                            remote: installed.origin.clone(),
                            reference: installed.reference.clone(),
                        })
                    }),
                    version: Some(Text::clipped(&update.version)),
                    size: None,
                    restart: Some(false),
                }
            }
        })
    }
}
