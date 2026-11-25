use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bande_fs::{Trash, TrashItem, forget, with_runnable};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Stat, Timespec,
    Timestamps, XattrFlags, fchmod, fgetxattr, flistxattr, fsetxattr, fstat, fstatfs, fsync,
    futimens, linkat, mkdirat, open, openat2, renameat, renameat_with, statat, syncfs, unlinkat,
};
use rustix::io::Errno;
use rustix::path::Arg;
use rustix::time::{ClockId, clock_gettime};

use crate::backend::{Backend, Capabilities, Condition, Meta};
use crate::disk::{Disk, Listed, Staged};
use crate::model::{Fault, Here, OWN, Result, SECOND, Stamp, There, Version, name, parent};
use crate::watch::Watch;

const ACCESS_LIST: &[u8] = b"system.posix_acl_access";
const MANY: usize = 100;
const F_SETSIG: libc::c_int = 10;
const NETWORKED: [i64; 9] = [
    0x6969,
    0x517b,
    0xfe53_4d42,
    0xff53_4d42,
    0x6573_5546,
    0x5346_414f,
    0x00c3_6400,
    0x0102_1997,
    0x7375_7245,
];

type Stats = (Vec<(String, Stat)>, Vec<String>);

struct Tree {
    root: OwnedFd,
    device: u64,
}

fn nanoseconds(seconds: i64, nanoseconds: i64) -> i64 {
    seconds.saturating_mul(SECOND).saturating_add(nanoseconds)
}

fn timespec(time: i64) -> Timespec {
    Timespec {
        tv_sec: time.div_euclid(SECOND),
        tv_nsec: time.rem_euclid(SECOND),
    }
}

fn clock(id: ClockId) -> i64 {
    let time = clock_gettime(id);
    nanoseconds(time.tv_sec, time.tv_nsec)
}

fn runs(mode: u32) -> bool {
    mode & 0o100 != 0
}

fn stamp(stat: &Stat) -> Stamp {
    Stamp {
        inode: stat.st_ino,
        size: stat.st_size.cast_unsigned(),
        modified: nanoseconds(stat.st_mtime, stat.st_mtime_nsec.cast_signed()),
        changed: nanoseconds(stat.st_ctime, stat.st_ctime_nsec.cast_signed()),
    }
}

impl Tree {
    fn open(path: &Path) -> Result<Self> {
        let root = open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let device = fstat(&root)?.st_dev;
        Ok(Self { root, device })
    }

    fn at(&self, path: &str, flags: OFlags, mode: Mode) -> Result<OwnedFd> {
        let path = if path.is_empty() { "." } else { path };
        Ok(openat2(
            &self.root,
            path,
            flags | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            mode,
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )?)
    }

    fn folder(&self, path: &str) -> Result<OwnedFd> {
        self.at(path, OFlags::RDONLY | OFlags::DIRECTORY, Mode::empty())
    }

    fn file(&self, path: &str) -> Result<File> {
        let file = self.at(path, OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty())?;
        regular(file)
    }

    fn parent(&self, path: &str) -> Result<OwnedFd> {
        self.folder(parent(path))
    }

    fn stat(&self, path: &str) -> Result<Option<Stat>> {
        let folder = match self.parent(path) {
            Ok(folder) => folder,
            Err(Fault::Missing) => return Ok(None),
            Err(fault) => return Err(fault),
        };
        match statat(&folder, name(path), AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => Ok(Some(stat)),
            Err(Errno::NOENT) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn list(&self, path: &str) -> Result<Stats> {
        let folder = self.folder(path)?;
        let mut items = Vec::new();
        let mut unnameable = Vec::new();
        for entry in Dir::read_from(&folder)? {
            let entry = entry?;
            let raw = entry.file_name();
            let Ok(name) = raw.to_str() else {
                unnameable.push(raw.to_string_lossy().into_owned());
                continue;
            };
            if name == "." || name == ".." {
                continue;
            }
            match statat(&folder, raw, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => items.push((name.to_owned(), stat)),
                Err(Errno::NOENT) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok((items, unnameable))
    }

    fn kind(&self, stat: &Stat) -> Option<FileType> {
        (stat.st_dev == self.device)
            .then(|| FileType::from_raw_mode(stat.st_mode))
            .filter(|kind| matches!(kind, FileType::RegularFile | FileType::Directory))
    }

    fn here(&self, stat: &Stat) -> Here {
        match self.kind(stat) {
            Some(FileType::RegularFile) => Here::File {
                stamp: stamp(stat),
                exec: runs(stat.st_mode),
            },
            Some(_) => Here::Folder,
            None => Here::Other,
        }
    }

    fn there(&self, stat: &Stat) -> There {
        match self.kind(stat) {
            Some(FileType::RegularFile) => There::File(version(stat)),
            Some(_) => There::Folder,
            None => There::Other,
        }
    }

    fn create(&self, path: &str) -> Result<File> {
        Ok(self
            .at(
                path,
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL,
                Mode::from_raw_mode(0o666),
            )?
            .into())
    }

    fn rename(&self, from: &str, to: &str, flags: RenameFlags) -> Result<()> {
        let source = self.parent(from)?;
        let target = self.parent(to)?;
        rename_at(source, name(from), target, name(to), flags)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        Ok(unlinkat(self.parent(path)?, name(path), AtFlags::empty())?)
    }

    fn remove_folder(&self, path: &str) -> Result<()> {
        match unlinkat(self.parent(path)?, name(path), AtFlags::REMOVEDIR) {
            Err(Errno::EXIST) => Err(Fault::NotEmpty),
            other => Ok(other?),
        }
    }

    fn make_folder(&self, path: &str, mode: u32) -> Result<()> {
        Ok(mkdirat(
            self.parent(path)?,
            name(path),
            Mode::from_raw_mode(mode),
        )?)
    }
}

fn version(stat: &Stat) -> Version {
    let stamp = stamp(stat);
    Version {
        size: stamp.size,
        modified: stamp.modified,
        tag: None,
        exec: Some(runs(stat.st_mode)),
        id: Some(stamp.inode.to_string()),
    }
}

fn regular(file: OwnedFd) -> Result<File> {
    match FileType::from_raw_mode(fstat(&file)?.st_mode) {
        FileType::RegularFile => Ok(file.into()),
        _ => Err(Fault::Changed),
    }
}

fn open_trashed(trashed: &TrashItem) -> Result<File> {
    regular(open(
        trashed.path(),
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn written_to(file: &File) -> Result<Option<bool>> {
    let fd = file.as_raw_fd();
    // SAFETY: the descriptor is open for as long as `file` lives. A lease broken before it is
    // given back signals SIGURG, which is ignored unless the program handles it.
    let taken = unsafe {
        if libc::fcntl(fd, F_SETSIG, libc::SIGURG) == -1 {
            return Ok(None);
        }
        libc::fcntl(fd, libc::F_SETLEASE, libc::F_RDLCK)
    };
    if taken == -1 {
        return Ok(match io::Error::last_os_error().raw_os_error() {
            Some(libc::EAGAIN) => Some(true),
            _ => None,
        });
    }
    // SAFETY: as above; the lease taken there is given back.
    unsafe { libc::fcntl(fd, libc::F_SETLEASE, libc::F_UNLCK) };
    Ok(Some(false))
}

fn set_time(file: impl AsFd, time: i64) -> Result<()> {
    let time = timespec(time);
    Ok(futimens(
        file,
        &Timestamps {
            last_access: time,
            last_modification: time,
        },
    )?)
}

fn copy_attributes(from: &File, to: &File) -> Result<()> {
    let mut names = vec![0; 64 * 1024];
    let length = match flistxattr(from, &mut names) {
        Ok(length) => length,
        Err(Errno::OPNOTSUPP) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for name in names[..length].split(|byte| *byte == 0) {
        if !name.starts_with(b"user.") && name != ACCESS_LIST {
            continue;
        }
        let mut value = vec![0; 64 * 1024];
        let length = match fgetxattr(from, name, &mut value) {
            Ok(length) => length,
            Err(Errno::NODATA) => continue,
            Err(error) => return Err(error.into()),
        };
        fsetxattr(to, name, &value[..length], XattrFlags::empty())?;
    }
    Ok(())
}

fn rename_at(
    from: impl AsFd,
    name: impl Arg,
    to: impl AsFd,
    new: impl Arg,
    flags: RenameFlags,
) -> Result<()> {
    match renameat_with(from, name, to, new, flags) {
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => Err(Fault::Unsupported),
        other => Ok(other?),
    }
}

fn flush_done(folder: &OwnedFd) -> Result<()> {
    fsync(folder).map_err(|error| {
        tracing::warn!("cannot flush a folder: {error}");
        Fault::Away
    })
}

/// The synced folder on this computer.
pub struct Folder {
    path: PathBuf,
    trash: Trash,
    watch: Option<Arc<Watch>>,
    tree: RefCell<Option<Arc<Tree>>>,
    exchanges: Cell<bool>,
}

struct NewFile(File);

impl Write for NewFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Staged for NewFile {
    fn finish(self: Box<Self>) -> Result<()> {
        Ok(fsync(&self.0)?)
    }
}

impl Folder {
    pub fn new(path: PathBuf, trash: Trash) -> Self {
        Self {
            path,
            trash,
            watch: None,
            tree: RefCell::new(None),
            exchanges: Cell::new(true),
        }
    }

    /// Folders are watched before they are listed.
    #[must_use]
    pub fn watched(mut self, watch: Arc<Watch>) -> Self {
        self.watch = Some(watch);
        self
    }

    fn tree(&self) -> Result<Arc<Tree>> {
        self.tree.borrow().clone().ok_or(Fault::Gone)
    }
}

impl Disk for Folder {
    type Trashed = TrashItem;

    fn now(&self) -> i64 {
        clock(ClockId::Realtime)
    }

    fn uptime(&self) -> i64 {
        clock(ClockId::Boottime)
    }

    fn open(&self) -> Result<u64> {
        let tree = Tree::open(&self.path)?;
        let inode = fstat(&tree.root)?.st_ino;
        self.tree.replace(Some(Arc::new(tree)));
        Ok(inode)
    }

    fn exchanges(&self) -> bool {
        self.exchanges.get()
    }

    fn list(&self, folder: &str) -> Result<Listed> {
        if let Some(watch) = &self.watch {
            watch.add(&self.path.join(folder));
        }
        let tree = self.tree()?;
        let (items, unnameable) = tree.list(folder)?;
        let items = items
            .into_iter()
            .map(|(name, stat)| (name, tree.here(&stat)))
            .collect();
        Ok(Listed { items, unnameable })
    }

    fn look(&self, path: &str) -> Result<Option<Here>> {
        let tree = self.tree()?;
        Ok(tree.stat(path)?.map(|stat| tree.here(&stat)))
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read + '_>> {
        Ok(Box::new(self.tree()?.file(path)?))
    }

    fn create(&self, path: &str) -> Result<Box<dyn Staged + '_>> {
        Ok(Box::new(NewFile(self.tree()?.create(path)?)))
    }

    fn dress(
        &self,
        path: &str,
        like: Option<&str>,
        modified: i64,
        exec: Option<bool>,
    ) -> Result<()> {
        let tree = self.tree()?;
        let file = tree.file(path)?;
        let like = like.map(|like| tree.file(like)).transpose()?;
        let mode = match &like {
            Some(like) => {
                copy_attributes(like, &file)?;
                fstat(like)?.st_mode
            }
            None => fstat(&file)?.st_mode,
        };
        let mode = exec.map_or(mode, |exec| with_runnable(mode, exec));
        fchmod(&file, Mode::from_raw_mode(mode & 0o777))?;
        set_time(&file, modified)?;
        Ok(fsync(&file)?)
    }

    fn exchange(&self, one: &str, other: &str) -> Result<()> {
        let exchanged = self.tree()?.rename(one, other, RenameFlags::EXCHANGE);
        if matches!(exchanged, Err(Fault::Unsupported)) {
            self.exchanges.set(false);
        }
        exchanged
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.tree()?.rename(from, to, RenameFlags::NOREPLACE)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.tree()?.remove_file(path)
    }

    fn remove_folder(&self, path: &str) -> Result<()> {
        self.tree()?.remove_folder(path)
    }

    fn make_folder(&self, path: &str) -> Result<()> {
        let mode = if path == OWN { 0o700 } else { 0o777 };
        self.tree()?.make_folder(path, mode)
    }

    fn flush(&self, path: &str) -> Result<()> {
        let item = self
            .tree()?
            .at(path, OFlags::RDONLY | OFlags::NONBLOCK, Mode::empty())?;
        Ok(fsync(&item)?)
    }

    fn flush_files(&self, paths: &[&str]) -> Result<()> {
        if paths.len() > MANY {
            return Ok(syncfs(&self.tree()?.root)?);
        }
        let folders = paths.iter().map(|path| parent(path));
        let folders = folders.collect::<BTreeSet<_>>();
        let mut all = paths.iter().copied().chain(folders);
        all.try_for_each(|path| self.flush(path))
    }

    fn written_to(&self, path: &str) -> Result<Option<bool>> {
        written_to(&self.tree()?.file(path)?)
    }

    fn trash(&self, path: &str) -> Result<TrashItem> {
        let tree = self.tree()?;
        tree.parent(path)?;
        if statat(CWD, &self.path, AtFlags::empty())?.st_ino != fstat(&tree.root)?.st_ino {
            return Err(Fault::Gone);
        }
        Ok(self.trash.put(&self.path.join(path))?)
    }

    fn last_trashed(&self, path: &str) -> Result<Option<TrashItem>> {
        let path = self.path.join(path);
        let mut last = None;
        for item in self.trash.items() {
            if item.original != path {
                continue;
            }
            let stat = match statat(CWD, item.path(), AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            let changed = stamp(&stat).changed;
            if last.as_ref().is_none_or(|(at, _)| *at < changed) {
                last = Some((changed, item));
            }
        }
        Ok(last.map(|(_, item)| item))
    }

    fn trashed_written_to(&self, trashed: &TrashItem) -> Result<Option<bool>> {
        written_to(&open_trashed(trashed)?)
    }

    fn read_trashed<'a>(&'a self, trashed: &'a TrashItem) -> Result<Box<dyn Read + 'a>> {
        Ok(Box::new(open_trashed(trashed)?))
    }

    fn restore(&self, trashed: &TrashItem, to: &str) -> Result<()> {
        let target = self.tree()?.parent(to)?;
        rename_at(
            CWD,
            trashed.path(),
            &target,
            name(to),
            RenameFlags::NOREPLACE,
        )?;
        if let Err(error) = forget(trashed) {
            tracing::warn!("cannot forget what was in Trash: {error}");
        }
        Ok(())
    }
}

/// A folder on this computer as the other side.
pub struct FolderBackend {
    path: PathBuf,
}

impl FolderBackend {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn tree(&self) -> Result<Tree> {
        Tree::open(&self.path).map_err(|fault| match fault {
            Fault::Missing => Fault::Away,
            fault => fault,
        })
    }
}

impl Backend for FolderBackend {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            conditions: false,
            replaces: true,
            links: true,
            refuses_full_folders: true,
            exec: true,
            ignores_case: false,
        }
    }

    fn now(&self) -> Result<i64> {
        Ok(clock(ClockId::Realtime))
    }

    fn list(&self, folder: &str) -> Result<Vec<(String, There)>> {
        let tree = self.tree()?;
        Ok(tree
            .list(folder)?
            .0
            .into_iter()
            .map(|(name, stat)| (name, tree.there(&stat)))
            .collect())
    }

    fn stat(&self, path: &str) -> Result<Option<There>> {
        let tree = self.tree()?;
        Ok(tree.stat(path)?.map(|stat| tree.there(&stat)))
    }

    fn read(&self, path: &str, sink: &mut dyn Write) -> Result<Version> {
        let mut file = self.tree()?.file(path)?;
        let before = version(&fstat(&file)?);
        io::copy(&mut file, sink)?;
        let after = version(&fstat(&file)?);
        if before != after {
            return Err(Fault::Changed);
        }
        Ok(after)
    }

    fn write(
        &self,
        path: &str,
        source: &mut dyn Read,
        meta: Meta,
        condition: Condition<'_>,
    ) -> Result<Option<Version>> {
        if matches!(condition, Condition::Known(_)) {
            return Err(Fault::Unsupported);
        }
        let mut file = self.tree()?.create(path)?;
        io::copy(source, &mut file)?;
        let mode = fstat(&file)?.st_mode;
        let mode = Mode::from_raw_mode(with_runnable(mode, meta.exec) & 0o777);
        fchmod(&file, mode)?;
        set_time(&file, meta.modified)?;
        fsync(&file)?;
        Ok(Some(version(&fstat(&file)?)))
    }

    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        let tree = self.tree()?;
        let source = tree.parent(from)?;
        let target = tree.parent(to)?;
        if replace {
            renameat(&source, name(from), &target, name(to))?;
        } else {
            tree.rename(from, to, RenameFlags::NOREPLACE)?;
        }
        flush_done(&target)
    }

    fn link(&self, from: &str, to: &str) -> Result<()> {
        let tree = self.tree()?;
        let target = tree.parent(to)?;
        linkat(
            tree.parent(from)?,
            name(from),
            &target,
            name(to),
            AtFlags::empty(),
        )?;
        flush_done(&target)
    }

    fn remove(&self, path: &str) -> Result<()> {
        self.tree()?.remove_file(path)
    }

    fn remove_folder(&self, path: &str) -> Result<()> {
        let tree = self.tree()?;
        let folder = tree.parent(path)?;
        tree.remove_folder(path)?;
        flush_done(&folder)
    }

    fn make_folder(&self, path: &str) -> Result<()> {
        let tree = self.tree()?;
        let folder = tree.parent(path)?;
        tree.make_folder(path, 0o777)?;
        flush_done(&folder)
    }

    fn holds(&self, name: &str) -> bool {
        name.len() <= 255
    }
}

/// Why a folder here cannot be synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Unreachable,
    Networked,
    Trash,
    /// It holds this synced folder, or is in it.
    Within(PathBuf),
}

/// `synced` are the folders of other pairs.
pub fn refusal(path: &Path, synced: &[PathBuf], trash: &Trash) -> Option<Refusal> {
    let Ok(path) = path.canonicalize() else {
        return Some(Refusal::Unreachable);
    };
    let Ok(folder) = Tree::open(&path) else {
        return Some(Refusal::Unreachable);
    };
    match fstatfs(&folder.root) {
        Ok(stats) if NETWORKED.contains(&stats.f_type) => {
            return Some(Refusal::Networked);
        }
        Ok(_) => {}
        Err(_) => return Some(Refusal::Unreachable),
    }
    if trash.contains(&path) || trash.home().root().starts_with(&path) {
        return Some(Refusal::Trash);
    }
    synced
        .iter()
        .filter_map(|other| other.canonicalize().ok())
        .find(|other| path.starts_with(other) || other.starts_with(&path))
        .map(Refusal::Within)
}
