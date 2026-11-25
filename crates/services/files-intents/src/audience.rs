use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use bande_intents::Effect;
use rustix::fs::getxattr;

const GROUP_ENTER: u32 = 0o010;
const OTHERS_ENTER: u32 = 0o001;
const ACCESS_LIST: &str = "system.posix_acl_access";
const USER_SHARES: &str = "/var/lib/samba/usershares";
const SAMBA: &str = "/etc/samba/smb.conf";
const EXPORTS: &str = "/etc/exports";
const MORE_EXPORTS: &str = "/etc/exports.d";

static OWN_GROUP: LazyLock<Option<u32>> = LazyLock::new(|| {
    let own = rustix::process::getgid().as_raw();
    let user = std::env::var("USER").unwrap_or_default();
    let groups = fs::read_to_string("/etc/group").ok()?;
    groups.lines().find_map(|line| {
        let mut fields = line.split(':');
        let name = fields.next()?;
        let id: u32 = fields.nth(1)?.parse().ok()?;
        let members = fields.next().unwrap_or_default();
        let alone = members.is_empty() || members == user;
        (id == own && name == user && alone).then_some(id)
    })
});

/// Whether others can be in the group `id`.
pub fn is_shared_group(id: u32) -> bool {
    *OWN_GROUP != Some(id)
}

fn others_enter(folder: &Path) -> bool {
    let Ok(metadata) = fs::metadata(folder) else {
        return true;
    };
    let mode = metadata.mode();
    let by_group = mode & GROUP_ENTER != 0
        && (is_shared_group(metadata.gid())
            || getxattr(folder, ACCESS_LIST, &mut [0u8; 0]).is_ok());
    mode & OTHERS_ENTER != 0 || by_group
}

fn is_remote(folder: &Path) -> bool {
    if bande_volumes::on_connected_volume(folder) {
        return true;
    }
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    bande_volumes::mounted(&table)
        .filter(|mount| folder.starts_with(&mount.point))
        .max_by_key(|mount| mount.point.as_os_str().len())
        .is_none_or(|mount| mount.fs_type == "fuse" || mount.fs_type.starts_with("fuse."))
}

fn lines_of(folder: &str) -> Vec<String> {
    fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path()).ok())
        .flat_map(|text| text.lines().map(str::to_owned).collect::<Vec<_>>())
        .collect()
}

fn exported() -> Vec<PathBuf> {
    let text = |path: &str| -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    };
    let exports = text(EXPORTS).into_iter().chain(lines_of(MORE_EXPORTS));
    let exports = exports.filter_map(|line| {
        let folder = line.split_whitespace().next()?;
        Some(folder.trim_matches('"').to_owned())
    });
    let shares = text(SAMBA).into_iter().chain(lines_of(USER_SHARES));
    let shares = shares.filter_map(|line| {
        let (key, folder) = line.split_once('=')?;
        (key.trim() == "path").then(|| folder.trim().to_owned())
    });
    exports
        .chain(shares)
        .map(PathBuf::from)
        .filter(|folder| folder.is_absolute() && folder.parent().is_some())
        .collect()
}

fn is_shared(folder: &Path) -> bool {
    folder.ancestors().all(others_enter)
        || is_remote(folder)
        || exported().iter().any(|shared| folder.starts_with(shared))
}

/// What writing in `folder` is: others may read it, or only the person can.
pub fn of(folder: &Path) -> Effect {
    match is_shared(folder) {
        true => Effect::Send,
        false => Effect::Change,
    }
}

/// What a change in all of `folders` is.
pub fn of_all<'a>(folders: impl IntoIterator<Item = &'a Path>) -> Vec<Effect> {
    let mut known: Vec<&Path> = Vec::new();
    for folder in folders {
        if !known.contains(&folder) {
            known.push(folder);
        }
    }
    vec![known.into_iter().map(of).max().unwrap_or(Effect::Change)]
}
