use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags, openat, readlinkat, statat};
use rustix::io::Errno;

use super::name_of;

pub(super) fn open_folder(folder: impl AsFd, name: &OsStr) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(openat(folder, name, flags, Mode::empty())?)
}

pub(crate) fn children(folder: &File) -> io::Result<Vec<OsString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(folder)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name != "." && name != ".." {
            names.push(name.to_os_string());
        }
    }
    names.sort();
    Ok(names)
}

pub(crate) enum Item {
    Link(PathBuf),
    Folder(Rc<File>),
    File(File),
    Special,
}

/// A name in a folder that is held open, so that what the folder's path leads to can change
/// meanwhile without anything outside it being reached.
pub(crate) struct Spot {
    folder: Rc<File>,
    name: OsString,
    path: PathBuf,
}

impl Spot {
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        let name = name_of(path)?.to_os_string();
        let folder = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        Ok(Self {
            folder: Rc::new(File::from(openat(
                CWD,
                folder,
                OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )?)),
            name,
            path: path.to_path_buf(),
        })
    }

    pub(crate) fn enter(&self, folder: &Rc<File>, name: &OsStr) -> Self {
        Self {
            folder: Rc::clone(folder),
            name: name.to_os_string(),
            path: self.path.join(name),
        }
    }

    pub(super) fn folder(&self) -> &File {
        &self.folder
    }

    pub(super) fn name(&self) -> &OsStr {
        &self.name
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// Opens what is there now, without following a link.
    pub(crate) fn open(&self) -> io::Result<(Metadata, Item)> {
        let status = statat(&self.folder, &self.name, AtFlags::SYMLINK_NOFOLLOW)?;
        let open = |flags: OFlags| -> io::Result<File> {
            let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            Ok(openat(&self.folder, &self.name, flags, Mode::empty())?.into())
        };
        match FileType::from_raw_mode(status.st_mode) {
            FileType::Symlink => {
                let link = open(OFlags::PATH)?;
                let target = readlinkat(&link, "", Vec::new())?;
                let target = PathBuf::from(OsStr::from_bytes(target.as_bytes()));
                Ok((link.metadata()?, Item::Link(target)))
            }
            FileType::Directory => {
                let folder = open(OFlags::RDONLY | OFlags::DIRECTORY)?;
                Ok((folder.metadata()?, Item::Folder(Rc::new(folder))))
            }
            FileType::RegularFile => {
                let file = open(OFlags::RDONLY | OFlags::NONBLOCK)?;
                let metadata = file.metadata()?;
                match metadata.is_file() {
                    true => Ok((metadata, Item::File(file))),
                    false => Err(Errno::AGAIN.into()),
                }
            }
            _ => Ok((open(OFlags::PATH)?.metadata()?, Item::Special)),
        }
    }
}
