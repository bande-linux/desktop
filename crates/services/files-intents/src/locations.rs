use std::path::{Path, PathBuf};

use bande_intents::{Describe, Find, Found, Limits, Name, Ref, Refusal, Wanted};
use bande_l10n::tr;
use bande_search::Query;
use bande_volumes::server::Server;
use bande_volumes::{
    Mounted, SavedServer, connected_roots, load_saved_servers, media_roots, mounted,
    mounted_volumes, on_connected_volume,
};
use bande_xdg::{UserDir, user_folder};

use crate::find::matches;
use crate::intents::{FindLocation, Location, LocationKind};
use crate::reach::{Scope, no_file};
use crate::store::{DOMAIN, Files};
use crate::tokens::Seen;

const FOLDERS: [(&str, UserDir); 7] = [
    ("desktop", UserDir::Desktop),
    ("documents", UserDir::Documents),
    ("downloads", UserDir::Downloads),
    ("music", UserDir::Music),
    ("pictures", UserDir::Pictures),
    ("templates", UserDir::Templates),
    ("videos", UserDir::Videos),
];
const HOME: &str = "home";

struct Place {
    key: String,
    name: String,
    kind: LocationKind,
    folder: Option<PathBuf>,
}

fn last_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn server(saved: &SavedServer, mounts: &[Mounted]) -> Option<Place> {
    let mut server = Server::parse(&saved.url)?;
    if server.user.is_none() && !saved.user.is_empty() {
        server.user = Some(saved.user.clone());
    }
    let sources = [
        server.unc(),
        Some(server.nfs_source()),
        Some(server.sftp_source()),
        Some(server.dav_url()),
    ];
    let roots = connected_roots();
    let folder = mounts
        .iter()
        .find(|mount| {
            let is_one = mount
                .point
                .parent()
                .is_some_and(|parent| roots.iter().any(|root| root == parent));
            is_one
                && sources
                    .iter()
                    .flatten()
                    .any(|source| *source == mount.source)
        })
        .map(|mount| mount.point.clone());
    Some(Place {
        key: format!("server:{}", saved.url),
        name: server.volume_name(),
        kind: LocationKind::Server,
        folder,
    })
}

impl Files {
    fn places(&self) -> Vec<Place> {
        let table = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        let mounts: Vec<Mounted> = mounted(&table).collect();
        let saved = load_saved_servers(bande_xdg::state_home().as_deref());
        let servers: Vec<Place> = saved
            .iter()
            .filter_map(|saved| server(saved, &mounts))
            .collect();
        let user = std::env::var("USER").unwrap_or_default();
        let volumes = mounted_volumes(&table, &media_roots(&user))
            .into_iter()
            .filter(|point| {
                servers
                    .iter()
                    .all(|server| server.folder.as_ref() != Some(point))
            })
            .map(|point| Place {
                key: format!("volume:{}", bande_xdg::percent_encode(&point)),
                name: last_name(&point),
                kind: LocationKind::Volume,
                folder: Some(point),
            })
            .collect::<Vec<_>>();
        let home = Place {
            key: format!("folder:{HOME}"),
            name: tr!("Home"),
            kind: LocationKind::Folder,
            folder: Some(self.home.clone()),
        };
        let folders = FOLDERS.into_iter().filter_map(|(key, dir)| {
            let folder = std::fs::canonicalize(user_folder(&self.home, dir)).ok()?;
            (folder.is_dir() && folder != self.home).then(|| Place {
                key: format!("folder:{key}"),
                name: last_name(&folder),
                kind: LocationKind::Folder,
                folder: Some(folder),
            })
        });
        std::iter::once(home)
            .chain(folders)
            .chain(volumes)
            .chain(servers)
            .collect()
    }

    fn may_see(&self, place: &Place, scope: &Scope) -> Result<bool, Refusal> {
        let Some(containers) = self.containers(scope)? else {
            return Ok(true);
        };
        Ok(place.folder.as_ref().is_some_and(|folder| {
            containers
                .iter()
                .any(|container| folder.starts_with(&container.path))
        }))
    }
}

impl Find<Files> for FindLocation {
    type Thing = Location;

    fn find(self, owner: &Files, limits: &Limits) -> Result<Found<Location>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let query = self.text.as_ref().and_then(|text| Query::new(&text.0));
        let mut keys = Vec::new();
        for place in owner.places() {
            let named = query
                .as_ref()
                .is_none_or(|query| matches(query, &place.name));
            if named && owner.may_see(&place, &scope)? {
                keys.push(place.key);
            }
        }
        let references = owner.tokens.of_locations(&keys)?;
        Ok(Found::new(
            references.iter().map(|token| Ref::new(token)).collect(),
        ))
    }
}

impl Describe<Location> for Files {
    fn describe(
        &self,
        location: &Ref<Location>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Location, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let key = self
            .tokens
            .location(location.token())?
            .ok_or_else(no_file)?;
        let place = self
            .places()
            .into_iter()
            .find(|place| place.key == key)
            .ok_or_else(no_file)?;
        if !self.may_see(&place, &scope)? {
            return Err(no_file());
        }
        let folder = match &place.folder {
            Some(path) if wanted.has("folder") => {
                let metadata = match on_connected_volume(path) {
                    true => None,
                    false => std::fs::symlink_metadata(path).ok(),
                };
                let seen = Seen {
                    path: path.clone(),
                    metadata,
                    follows: true,
                };
                self.references(&[seen])?.pop()
            }
            _ => None,
        };
        let free = place
            .folder
            .as_ref()
            .filter(|path| wanted.has("free") && !on_connected_volume(path))
            .and_then(|path| rustix::fs::statvfs(path).ok())
            .and_then(|space| i64::try_from(space.f_bavail * space.f_frsize).ok());
        Ok(Location {
            reference: location.clone(),
            title: Name::new(&place.name),
            name: Some(Name::new(&place.name)),
            kind: Some(place.kind),
            connected: Some(place.folder.is_some()),
            free,
            folder,
        })
    }
}
