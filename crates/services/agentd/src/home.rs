use std::fs;
use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use bande_l10n::tr;
use rustix::fs::{Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

const HOMES: &str = "bande/agent-homes";
const FOLDER: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn folder_name(agent: &str) -> String {
    agent
        .bytes()
        .enumerate()
        .map(|(index, byte)| match byte {
            b'.' if index == 0 => "%2E".to_owned(),
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b' ') => {
                char::from(byte).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

/// The private home a sandboxed agent keeps between runs.
pub fn of(agent: &str) -> Result<PathBuf, String> {
    bande_xdg::data_home()
        .map(|data| data.join(HOMES).join(folder_name(agent)))
        .ok_or_else(|| tr!("Your home folder is not known."))
}

/// Deletes the agent's home, so that another agent given the same name later starts without it.
/// A link in its place is removed itself, never followed, and folders made read-only inside it are
/// made writable first.
pub fn forget(agent: &str) -> Result<(), String> {
    let home = of(agent)?;
    let refused = |error: io::Error| {
        tr!(
            "The agent’s home cannot be removed: {error}",
            error = error.to_string()
        )
    };
    if let Some(homes) = home.parent() {
        match fs::symlink_metadata(homes) {
            Ok(found) if found.is_dir() => {}
            Ok(_) => {
                return Err(refused(io::Error::other(format!(
                    "{} is not a folder",
                    homes.display()
                ))));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(refused(error)),
        }
    }
    let removed = match fs::symlink_metadata(&home) {
        Ok(found) if found.is_dir() => remove_folder(&home),
        Ok(_) => fs::remove_file(&home),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidFilename
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    };
    removed.map_err(refused)
}

fn remove_folder(home: &Path) -> io::Result<()> {
    match fs::remove_dir_all(home) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(&rustix::fs::open(home, FOLDER, Mode::empty())?)?;
            fs::remove_dir_all(home)
        }
        removed => removed,
    }
}

fn make_writable(folder: &OwnedFd) -> io::Result<()> {
    rustix::fs::fchmod(folder, Mode::RWXU)?;
    for entry in Dir::read_from(folder)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..")
            || !matches!(entry.file_type(), FileType::Directory | FileType::Unknown)
        {
            continue;
        }
        match rustix::fs::openat(folder, name, FOLDER, Mode::empty()) {
            Ok(inner) => make_writable(&inner)?,
            Err(Errno::NOTDIR | Errno::LOOP) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}
