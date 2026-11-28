use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use bande_fs::TrashItem;
use bande_intents::{Limits, Reason, Ref, Refusal};
use bande_l10n::tr;
use rustix::fs::{CWD, Mode, OFlags, ResolveFlags, openat, openat2};

use crate::intents;
use crate::store::Files;
use crate::tokens::{Identity, Known, sort};

const ROOT: &str = "/";

/// What a caller may do with the files of one domain.
#[derive(Debug, Clone)]
pub struct Scope {
    pub limits: Limits,
    pub domain: &'static str,
}

impl Scope {
    pub fn new(limits: &Limits, domain: &'static str) -> Self {
        Self {
            limits: limits.clone(),
            domain,
        }
    }

    fn is_agent(&self) -> bool {
        self.limits.agent().is_some()
    }
}

/// A file held open in its folder, so that it is reached in no other way.
pub struct Held {
    pub path: PathBuf,
    pub name: OsString,
    pub metadata: Metadata,
    folder: File,
    item: File,
}

fn through(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

impl Held {
    /// The path of its name in the folder that is held.
    pub fn held(&self) -> PathBuf {
        through(&self.folder).join(&self.name)
    }

    /// The path of the file itself.
    pub fn itself(&self) -> PathBuf {
        through(&self.item)
    }

    pub fn identity(&self) -> Identity {
        Identity::of(&self.metadata)
    }

    pub fn parent(&self) -> &Path {
        self.path.parent().unwrap_or(Path::new(ROOT))
    }

    /// The path of a name in this folder.
    pub fn inside(&self, name: impl AsRef<OsStr>) -> PathBuf {
        self.itself().join(name.as_ref())
    }

    pub fn shown_name(&self) -> String {
        match self.name.is_empty() {
            true => ROOT.to_owned(),
            false => self.name.to_string_lossy().into_owned(),
        }
    }
}

/// A file a reference names, that the caller may reach.
pub struct Reached {
    pub file: Ref<intents::File>,
    pub known: Known,
    pub at: Held,
    /// Where it was, when it is in the Trash.
    pub trashed: Option<TrashItem>,
    container: Option<PathBuf>,
}

pub fn no_file() -> Refusal {
    Refusal::not_found(tr!("There is no such file"))
}

pub fn not_for_agents() -> Refusal {
    Refusal::new(
        Reason::NotGranted,
        tr!("An agent may not make or change this"),
    )
}

fn unreached(error: &io::Error) -> Refusal {
    match error.kind() {
        io::ErrorKind::PermissionDenied => Refusal::failed(error.to_string()),
        _ => no_file(),
    }
}

fn open_beneath(
    base: &File,
    path: &Path,
    flags: OFlags,
    resolve: ResolveFlags,
) -> io::Result<File> {
    Ok(openat2(
        base,
        path,
        flags | OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        resolve | ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    )?
    .into())
}

fn open_root() -> io::Result<File> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    Ok(openat(CWD, ROOT, flags, Mode::empty())?.into())
}

fn hold(base: &File, base_path: &Path, path: &Path, resolve: ResolveFlags) -> io::Result<Held> {
    let outside = || io::Error::from(io::ErrorKind::NotFound);
    let below = path.strip_prefix(base_path).map_err(|_| outside())?;
    let (folder, item) = match below.file_name() {
        None => {
            let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
            let folder = openat(base, "..", flags, Mode::empty())?;
            (File::from(folder), base.try_clone()?)
        }
        Some(name) => {
            let parent = match below.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
            let folder = open_beneath(base, parent, OFlags::DIRECTORY, resolve)?;
            let flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let item = openat(&folder, name, flags, Mode::empty())?;
            (folder, File::from(item))
        }
    };
    Ok(Held {
        path: path.to_path_buf(),
        name: path.file_name().unwrap_or_default().to_os_string(),
        metadata: item.metadata()?,
        folder,
        item,
    })
}

pub fn is_hidden(path: &Path) -> bool {
    path.components()
        .any(|part| bande_fs::is_hidden(&part.as_os_str().to_string_lossy()))
}

impl Files {
    /// What the token of `reference` stands for, wherever a change that was cut short left it.
    pub fn settled(&self, token: &str) -> Result<Option<Known>, Refusal> {
        let Some(known) = self.tokens.known(token)? else {
            return Ok(None);
        };
        let Some((next, identity)) = &known.next else {
            return Ok(Some(known));
        };
        let landed = std::fs::symlink_metadata(next)
            .is_ok_and(|metadata| Identity::of(&metadata) == *identity);
        if !landed {
            return Ok(Some(known));
        }
        self.tokens.moved(token, &known.path, next, identity)?;
        self.tokens.known(token)
    }

    /// Holds what is at `path` for a caller kept to `container`, if it is kept to one.
    pub fn hold(
        &self,
        path: &Path,
        container: Option<&Known>,
        scope: &Scope,
    ) -> Result<Held, Refusal> {
        let resolve = match scope.is_agent() {
            true => ResolveFlags::NO_XDEV,
            false => ResolveFlags::empty(),
        };
        let root = open_root().map_err(|error| unreached(&error))?;
        let held = match container {
            None => hold(&root, Path::new(ROOT), path, ResolveFlags::empty()),
            Some(container) => {
                let base = hold(
                    &root,
                    Path::new(ROOT),
                    &container.path,
                    ResolveFlags::empty(),
                )
                .map_err(|error| unreached(&error))?;
                if sort(&base.metadata) != container.sort {
                    return Err(no_file());
                }
                hold(&base.item, &container.path, path, resolve)
            }
        }
        .map_err(|error| unreached(&error))?;
        if scope.is_agent() {
            let base = container.map_or(self.home.as_path(), |container| &container.path);
            let own = rustix::process::getuid().as_raw()
                == std::os::unix::fs::MetadataExt::uid(&held.metadata);
            if !own || is_hidden(path.strip_prefix(base).unwrap_or(path)) {
                return Err(no_file());
            }
        }
        Ok(held)
    }

    /// The folder the caller is kept to that `path` is in; `None` when it is kept to none.
    pub fn container(&self, path: &Path, scope: &Scope) -> Result<Option<Known>, Refusal> {
        match self.containers(scope)? {
            None => Ok(None),
            Some(containers) => containers
                .into_iter()
                .filter(|container| path.starts_with(&container.path))
                .max_by_key(|container| container.path.as_os_str().len())
                .map(Some)
                .ok_or_else(no_file),
        }
    }

    /// The folders the caller is kept to; `None` when it is kept to none.
    pub fn containers(&self, scope: &Scope) -> Result<Option<Vec<Known>>, Refusal> {
        let Some(within) = scope.limits.within(scope.domain) else {
            return Ok(None);
        };
        within
            .iter()
            .filter_map(|reference| Ref::<intents::File>::parse(reference))
            .filter_map(|folder| self.settled(folder.token()).transpose())
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }

    /// The file `reference` names, if the caller may reach it.
    pub fn reach(&self, reference: &Ref<intents::File>, scope: &Scope) -> Result<Reached, Refusal> {
        let mut known = self.settled(reference.token())?.ok_or_else(no_file)?;
        let trashed = self.trash.item_at(&known.path);
        let (at, container) = match &trashed {
            None => {
                let container = self.container(&known.path, scope)?;
                let at = self.hold(&known.path, container.as_ref(), scope)?;
                (at, container)
            }
            Some(item) => {
                if scope.is_agent() && known.agent.as_deref() != scope.limits.agent() {
                    return Err(no_file());
                }
                let container = self.container(&item.original, scope)?;
                let anyone = Scope {
                    limits: Limits::default(),
                    domain: scope.domain,
                };
                (self.hold(&known.path, None, &anyone)?, container)
            }
        };
        let identity = at.identity();
        if known.identity.as_ref() != Some(&identity) {
            let followed =
                trashed.is_none() && (known.identity.is_none() || known.sort == sort(&at.metadata));
            if !followed {
                return Err(no_file());
            }
            self.tokens.follow(&known.token, &at.metadata)?;
            known.identity = Some(identity);
        }
        Ok(Reached {
            file: reference.clone(),
            known,
            at,
            trashed,
            container: container.map(|container| container.path),
        })
    }

    /// A folder to put something in.
    pub fn folder(
        &self,
        reference: Option<&Ref<intents::File>>,
        scope: &Scope,
    ) -> Result<Reached, Refusal> {
        let reached = match reference {
            Some(reference) => self.reach(reference, scope)?,
            None => self.reach(&self.home_folder()?, scope)?,
        };
        if !reached.at.metadata.is_dir() || reached.trashed.is_some() {
            return Err(Refusal::conflict(tr!("This is not a folder")));
        }
        if scope.is_agent() && !bande_fs::suits_folder(&reached.at.path) {
            return Err(not_for_agents());
        }
        Ok(reached)
    }

    /// A file to change or move, which the folder a caller is kept to is not.
    pub fn subject(
        &self,
        reference: &Ref<intents::File>,
        scope: &Scope,
    ) -> Result<Reached, Refusal> {
        let reached = self.reach(reference, scope)?;
        if reached.container.as_deref() == Some(&reached.at.path) || reached.at.name.is_empty() {
            return Err(no_file());
        }
        let name = match &reached.trashed {
            Some(item) => item.original.file_name().unwrap_or_default(),
            None => &reached.at.name,
        };
        self.check_agent(&reached.at.held(), name, scope)?;
        if scope.is_agent()
            && reached.trashed.is_none()
            && !bande_fs::suits_folder(reached.at.parent())
        {
            return Err(not_for_agents());
        }
        Ok(reached)
    }

    /// Refuses an agent what it may not make or change under the name `name`.
    pub fn check_agent(&self, path: &Path, name: &OsStr, scope: &Scope) -> Result<(), Refusal> {
        if !scope.is_agent() {
            return Ok(());
        }
        let suits = match name.to_str() {
            Some(name) => bande_fs::suits_tree(path, name)
                .map_err(|error| Refusal::failed(error.to_string()))?,
            None => false,
        };
        match suits {
            true => Ok(()),
            false => Err(not_for_agents()),
        }
    }
}
