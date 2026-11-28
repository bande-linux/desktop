use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use bande_xdg::{percent_decode, percent_encode};
use jiff::civil::DateTime;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, StatxFlags, chmodat, fchmod, fstat, openat,
    statat, statx, unlinkat,
};
use rustix::io::Errno;

use crate::ops::rename_new;

const INFO_SUFFIX: &str = ".trashinfo";
const INFO_HEADER: &str = "[Trash Info]";
const STICKY: u32 = 0o1000;
const DATE_FORMAT: &str = "%Y-%m-%dT%H:%M:%S";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashDir {
    root: PathBuf,
    topdir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashItem {
    pub trash: TrashDir,
    pub id: OsString,
    pub original: PathBuf,
    pub deleted: Option<DateTime>,
}

impl TrashItem {
    pub fn path(&self) -> PathBuf {
        self.trash.files().join(&self.id)
    }

    fn info(&self) -> PathBuf {
        self.trash.info_path(&self.id)
    }

    pub fn name(&self) -> String {
        self.original.file_name().map_or_else(
            || self.id.to_string_lossy().into_owned(),
            |name| name.to_string_lossy().into_owned(),
        )
    }
}

fn not_found(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, message)
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn owned_dir(path: &Path, uid: u32) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == uid)
}

fn usable_root(root: &Path, uid: u32) -> bool {
    owned_dir(root, uid)
        && ["files", "info"].iter().all(|part| {
            let path = root.join(part);
            fs::symlink_metadata(&path).is_err() || owned_dir(&path, uid)
        })
}

impl TrashDir {
    pub fn home(root: PathBuf) -> Self {
        Self { root, topdir: None }
    }

    pub fn for_volume(topdir: &Path, uid: u32) -> io::Result<Self> {
        let shared = topdir.join(".Trash");
        let usable_shared = fs::symlink_metadata(&shared)
            .is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().mode() & STICKY != 0);
        if usable_shared {
            let root = shared.join(uid.to_string());
            if create_private_dir(&root).is_ok() && usable_root(&root, uid) {
                return Ok(Self {
                    root,
                    topdir: Some(topdir.to_path_buf()),
                });
            }
        }
        let root = topdir.join(format!(".Trash-{uid}"));
        create_private_dir(&root)?;
        if !usable_root(&root, uid) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the volume's trash folder is not usable",
            ));
        }
        Ok(Self {
            root,
            topdir: Some(topdir.to_path_buf()),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn files(&self) -> PathBuf {
        self.root.join("files")
    }

    fn info_dir(&self) -> PathBuf {
        self.root.join("info")
    }

    fn info_path(&self, id: &OsString) -> PathBuf {
        let mut name = id.clone();
        name.push(INFO_SUFFIX);
        self.info_dir().join(name)
    }

    fn stored_path(&self, original: &Path) -> PathBuf {
        self.topdir
            .as_deref()
            .and_then(|topdir| original.strip_prefix(topdir).ok())
            .map_or_else(|| original.to_path_buf(), Path::to_path_buf)
    }

    fn original_path(&self, stored: PathBuf) -> Option<PathBuf> {
        let Some(topdir) = &self.topdir else {
            return Some(stored);
        };
        stored
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
            .then(|| topdir.join(stored))
    }

    fn reserve(&self, original: &Path, deleted: DateTime) -> io::Result<(OsString, PathBuf)> {
        create_private_dir(&self.info_dir())?;
        create_private_dir(&self.files())?;
        let name = original
            .file_name()
            .ok_or_else(|| not_found("the item has no name"))?
            .to_os_string();
        let contents = format!(
            "{INFO_HEADER}\nPath={}\nDeletionDate={}\n",
            percent_encode(&self.stored_path(original)),
            deleted.strftime(DATE_FORMAT)
        );
        for attempt in 1u64.. {
            let mut id = name.clone();
            if attempt > 1 {
                id.push(format!(".{attempt}"));
            }
            let info = self.info_path(&id);
            if self.files().join(&id).symlink_metadata().is_ok() {
                continue;
            }
            match OpenOptions::new().write(true).create_new(true).open(&info) {
                Ok(mut file) => {
                    if let Err(error) = file
                        .write_all(contents.as_bytes())
                        .and_then(|()| file.sync_data())
                    {
                        let _ = fs::remove_file(&info);
                        return Err(error);
                    }
                    return Ok((id, info));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("no free name in the trash"))
    }

    pub fn put(&self, path: &Path, deleted: DateTime) -> io::Result<TrashItem> {
        self.put_from(path, path, deleted, |_| Ok(()))
    }

    fn put_from(
        &self,
        item: &Path,
        path: &Path,
        deleted: DateTime,
        mut landing: impl FnMut(&Path) -> io::Result<()>,
    ) -> io::Result<TrashItem> {
        let deleted = deleted
            .with()
            .subsec_nanosecond(0)
            .build()
            .unwrap_or(deleted);
        let id = loop {
            let (id, info) = self.reserve(path, deleted)?;
            let target = self.files().join(&id);
            match landing(&target).and_then(|()| rename_new(item, &target)) {
                Ok(()) => break id,
                Err(error) => {
                    let _ = fs::remove_file(info);
                    if error.kind() != io::ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
            }
        };
        Ok(TrashItem {
            trash: self.clone(),
            id,
            original: path.to_path_buf(),
            deleted: Some(deleted),
        })
    }

    pub fn items(&self) -> Vec<TrashItem> {
        let Ok(entries) = fs::read_dir(self.info_dir()) else {
            return Vec::new();
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let file_name = entry.file_name();
                let id = file_name.as_bytes().strip_suffix(INFO_SUFFIX.as_bytes())?;
                self.item(OsString::from(OsStr::from_bytes(id)))
            })
            .collect()
    }

    fn item(&self, id: OsString) -> Option<TrashItem> {
        let text = fs::read_to_string(self.info_path(&id)).ok()?;
        let (stored, deleted) = parse_info(&text)?;
        self.files().join(&id).symlink_metadata().ok()?;
        Some(TrashItem {
            trash: self.clone(),
            original: self.original_path(stored)?,
            id,
            deleted,
        })
    }
}

fn parse_info(text: &str) -> Option<(PathBuf, Option<DateTime>)> {
    let mut lines = text.lines().map(str::trim);
    lines.find(|line| *line == INFO_HEADER)?;
    let mut path = None;
    let mut deleted = None;
    for line in lines.take_while(|line| !line.starts_with('[')) {
        if let Some(value) = line.strip_prefix("Path=") {
            path = Some(percent_decode(value));
        } else if let Some(value) = line.strip_prefix("DeletionDate=") {
            deleted = DateTime::strptime(DATE_FORMAT, value).ok();
        }
    }
    Some((path?, deleted))
}

pub fn remove_all(path: &Path) -> io::Result<()> {
    prune(path, &mut Pruning::new(&|_, _| false))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Stamp {
    pub(crate) fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn of_status(status: &Stat) -> Self {
        Self {
            device: status.st_dev,
            inode: status.st_ino,
            size: status.st_size as u64,
            modified: (status.st_mtime, status.st_mtime_nsec as i64),
            changed: (status.st_ctime, status.st_ctime_nsec as i64),
        }
    }
}

/// What is left of a removal that keeps what `keeps` is told of, by path and stamp.
pub(crate) struct Pruning<'a> {
    keeps: &'a dyn Fn(&Path, Stamp) -> bool,
    pub(crate) kept: Vec<PathBuf>,
    pub(crate) removed: bool,
}

impl<'a> Pruning<'a> {
    pub(crate) fn new(keeps: &'a dyn Fn(&Path, Stamp) -> bool) -> Self {
        Self {
            keeps,
            kept: Vec::new(),
            removed: false,
        }
    }
}

/// Removes `path` and what is below it, except what `pruning` keeps and the folders it is in.
pub(crate) fn prune(path: &Path, pruning: &mut Pruning<'_>) -> io::Result<()> {
    pruning.kept.clear();
    let status = fs::symlink_metadata(path)?;
    if !status.is_dir() {
        if (pruning.keeps)(path, Stamp::of(&status)) {
            pruning.kept.push(path.to_path_buf());
            return Ok(());
        }
        fs::remove_file(path)?;
        pruning.removed = true;
        return Ok(());
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(crossing_mounts());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = openat(
        CWD,
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mount = mount_of(&parent)?;
    remove_tree(&parent, name, path, mount, pruning)
}

type MountKey = (u64, u32, u32);

fn mount_of(directory: &OwnedFd) -> io::Result<MountKey> {
    let status = statx(
        directory,
        c"",
        AtFlags::EMPTY_PATH,
        StatxFlags::MNT_ID | StatxFlags::TYPE,
    )?;
    Ok((
        status.stx_mnt_id,
        status.stx_dev_major,
        status.stx_dev_minor,
    ))
}

fn crossing_mounts() -> io::Error {
    io::Error::new(
        io::ErrorKind::CrossesDevices,
        "refusing to delete across a mount point",
    )
}

fn open_tree(parent: &OwnedFd, name: &OsStr) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match openat(parent, name, flags, Mode::empty()) {
        Err(Errno::ACCESS) => {
            chmodat(parent, name, Mode::RWXU, AtFlags::empty())?;
            openat(parent, name, flags, Mode::empty())
        }
        opened => opened,
    }
}

fn remove_tree(
    parent: &OwnedFd,
    name: &OsStr,
    path: &Path,
    mount: MountKey,
    pruning: &mut Pruning<'_>,
) -> io::Result<()> {
    let directory = open_tree(parent, name)?;
    if mount_of(&directory)? != mount {
        return Err(crossing_mounts());
    }
    let status = fstat(&directory)?;
    let opened_up = status.st_mode & 0o300 != 0o300;
    if opened_up {
        let _ = fchmod(&directory, Mode::RWXU);
    }
    for entry in Dir::read_from(&directory)? {
        let entry = entry?;
        let child = OsStr::from_bytes(entry.file_name().to_bytes());
        if child == "." || child == ".." {
            continue;
        }
        let status = statat(&directory, child, AtFlags::SYMLINK_NOFOLLOW)?;
        let inner = path.join(child);
        if FileType::from_raw_mode(status.st_mode) == FileType::Directory {
            remove_tree(&directory, child, &inner, mount, pruning)?;
        } else if (pruning.keeps)(&inner, Stamp::of_status(&status)) {
            pruning.kept.push(inner);
        } else {
            unlinkat(&directory, child, AtFlags::empty())?;
            pruning.removed = true;
        }
    }
    let removed = unlinkat(parent, name, AtFlags::REMOVEDIR);
    if opened_up
        && removed.is_err()
        && let Err(error) = fchmod(&directory, Mode::from_raw_mode(status.st_mode & 0o7777))
    {
        tracing::warn!(
            "cannot give {} its permissions back: {error}",
            path.display()
        );
    }
    match removed {
        Err(Errno::NOTEMPTY) if pruning.kept.iter().any(|kept| kept.starts_with(path)) => Ok(()),
        Err(Errno::NOTEMPTY) if (pruning.keeps)(path, Stamp::of_status(&status)) => {
            pruning.kept.push(path.to_path_buf());
            Ok(())
        }
        removed => Ok(removed?),
    }
}

#[derive(Debug, Clone)]
pub struct Trash {
    home: TrashDir,
    uid: u32,
    volumes: bool,
}

struct Mounts {
    table: fs::File,
    points: Vec<PathBuf>,
}

static MOUNTS: Mutex<Option<Mounts>> = Mutex::new(None);

fn mounts_changed(table: &fs::File) -> bool {
    let mut fds = [PollFd::new(table, PollFlags::PRI)];
    poll(&mut fds, Some(&Timespec::default())).map_or(true, |_| !fds[0].revents().is_empty())
}

fn read_mount_points(mut table: &fs::File) -> io::Result<Vec<PathBuf>> {
    let mut text = String::new();
    table.seek(SeekFrom::Start(0))?;
    table.read_to_string(&mut text)?;
    Ok(bande_volumes::mounted(&text)
        .map(|mount| mount.point)
        .collect())
}

fn mount_points() -> Vec<PathBuf> {
    let mut mounts = MOUNTS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(known) = mounts.as_ref()
        && !mounts_changed(&known.table)
    {
        return known.points.clone();
    }
    let read = fs::File::open("/proc/self/mountinfo").and_then(|table| {
        let points = read_mount_points(&table)?;
        Ok(Mounts { table, points })
    });
    match read {
        Ok(read) => mounts.insert(read).points.clone(),
        Err(error) => {
            tracing::warn!("cannot read the mount table to find trash folders on volumes: {error}");
            *mounts = None;
            Vec::new()
        }
    }
}

fn volume_of(root: &Path, uid: u32) -> Option<&Path> {
    let parent = root.parent()?;
    let name = root.file_name()?.to_str()?;
    if name == format!(".Trash-{uid}") {
        return Some(parent);
    }
    (name == uid.to_string() && parent.file_name()? == ".Trash")
        .then(|| parent.parent())
        .flatten()
}

fn topdir(path: &Path) -> io::Result<PathBuf> {
    let device = fs::symlink_metadata(path)?.dev();
    let mut top = path
        .parent()
        .ok_or_else(|| not_found("the item has no folder"))?
        .to_path_buf();
    while let Some(parent) = top.parent() {
        if fs::metadata(parent)?.dev() != device {
            break;
        }
        top = parent.to_path_buf();
    }
    Ok(top)
}

impl Trash {
    pub fn new(home: PathBuf, uid: u32) -> Self {
        Self {
            home: TrashDir::home(home),
            uid,
            volumes: true,
        }
    }

    pub fn isolated(home: PathBuf, uid: u32) -> Self {
        Self {
            volumes: false,
            ..Self::new(home, uid)
        }
    }

    pub fn for_user() -> Option<Self> {
        Some(Self::new(
            bande_xdg::data_home()?.join("Trash"),
            rustix::process::getuid().as_raw(),
        ))
    }

    pub fn home(&self) -> &TrashDir {
        &self.home
    }

    fn home_device(&self) -> Option<u64> {
        let mut probe = self.home.root.as_path();
        loop {
            if let Ok(metadata) = fs::metadata(probe) {
                return Some(metadata.dev());
            }
            probe = probe.parent()?;
        }
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.dirs().iter().any(|dir| path.starts_with(&dir.root))
    }

    fn dir_for(&self, path: &Path) -> io::Result<TrashDir> {
        let device = fs::symlink_metadata(path)?.dev();
        if self.home_device() == Some(device) {
            return Ok(self.home.clone());
        }
        TrashDir::for_volume(&topdir(path)?, self.uid)
    }

    pub(crate) fn available_for(&self, path: &Path) -> bool {
        std::path::absolute(path).is_ok_and(|path| self.dir_for(&path).is_ok())
    }

    fn outside(&self, path: &Path) -> io::Result<()> {
        match self.contains(path) {
            true => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the item is already in the trash",
            )),
            false => Ok(()),
        }
    }

    pub fn put(&self, path: &Path) -> io::Result<TrashItem> {
        self.outside(path)?;
        let path = std::path::absolute(path)?;
        self.dir_for(&path)?
            .put(&path, bande_datetime::now().datetime())
    }

    /// Puts `item` in the trash of where `original` is, as what was there. `landing` is told the
    /// place it gets just before it gets it, and stops it with an error.
    pub fn put_held(
        &self,
        item: &Path,
        original: &Path,
        landing: impl FnMut(&Path) -> io::Result<()>,
    ) -> io::Result<TrashItem> {
        self.outside(original)?;
        self.dir_for(original)?
            .put_from(item, original, bande_datetime::now().datetime(), landing)
    }

    /// The item kept at `path` in a trash.
    pub fn item_at(&self, path: &Path) -> Option<TrashItem> {
        let root = path.parent()?.parent()?;
        let dir = match root == self.home.root {
            true => self.home.clone(),
            false => TrashDir {
                root: root.to_path_buf(),
                topdir: Some(volume_of(root, self.uid)?.to_path_buf()),
            },
        };
        let own = dir.files() == path.parent()? && usable_root(root, self.uid);
        own.then(|| dir.item(path.file_name()?.to_os_string()))?
    }

    fn dirs(&self) -> Vec<TrashDir> {
        let uid = self.uid;
        let mut dirs = vec![self.home.clone()];
        if !self.volumes {
            return dirs;
        }
        for topdir in mount_points() {
            if bande_volumes::on_connected_volume(&topdir) {
                continue;
            }
            let shared = topdir.join(".Trash");
            let shared_is_dir =
                fs::symlink_metadata(&shared).is_ok_and(|metadata| metadata.is_dir());
            for root in [
                shared.join(uid.to_string()),
                topdir.join(format!(".Trash-{uid}")),
            ] {
                let real = (shared_is_dir || !root.starts_with(&shared))
                    && usable_root(&root, uid)
                    && root.join("info").is_dir();
                if real && !dirs.iter().any(|known| known.root == root) {
                    dirs.push(TrashDir {
                        root,
                        topdir: Some(topdir.clone()),
                    });
                }
            }
        }
        dirs
    }

    pub fn items(&self) -> Vec<TrashItem> {
        self.dirs().iter().flat_map(TrashDir::items).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.dirs().iter().all(|dir| {
            fs::read_dir(dir.info_dir()).map_or(true, |mut entries| {
                !entries.any(|entry| {
                    entry.is_ok_and(|entry| {
                        let name = entry.file_name();
                        name.as_bytes()
                            .strip_suffix(INFO_SUFFIX.as_bytes())
                            .is_some_and(|id| {
                                dir.files()
                                    .join(OsStr::from_bytes(id))
                                    .symlink_metadata()
                                    .is_ok()
                            })
                    })
                })
            })
        })
    }

    pub fn empty(&self) -> io::Result<()> {
        self.items().iter().try_for_each(erase)
    }

    pub fn purge(&self, before: DateTime) -> io::Result<()> {
        let old = self
            .items()
            .into_iter()
            .filter(|item| item.deleted.is_some_and(|deleted| deleted < before));
        for item in old {
            match erase(&item) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

pub fn restore_to(item: &TrashItem, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)?;
    }
    rename_new(&item.path(), destination)?;
    forget(item)
}

pub fn forget(item: &TrashItem) -> io::Result<()> {
    fs::remove_file(item.info())
}

pub fn erase(item: &TrashItem) -> io::Result<()> {
    match remove_all(&item.path()) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    forget(item)
}
