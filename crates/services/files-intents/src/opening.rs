use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use bande_fs::{Task, check_name, rename_new, restore_to, usage};
use bande_intents::{
    Access, ComputedList, Done, Effect, Job, LISTED, Limits, Opened, Perform, Plan, Ref, Refusal,
    Row, RowKind, Written,
};
use bande_l10n::tr;
use bande_xdg::{Apps, MimeDatabase, config_dirs, data_dirs, launch_with, show_items};
use rustix::fs::{CWD, OFlags, RenameFlags, renameat_with};
use rustix::io::Errno;

use crate::audience;
use crate::change::{check, ended, what};
use crate::intents::{self, ComputeUsage, File, Reveal, Usage};
use crate::reach::{Held, Reached, Scope, is_hidden, no_file};
use crate::store::{DOMAIN, Files};
use crate::tokens::{Identity, Seen};
use crate::transfer::{Doing, Frozen, Taken, changed};

const ARCHIVES: &str = "org.bande.Archives.desktop";
const RUN: [&str; 6] = [
    "application/x-desktop",
    "application/x-executable",
    "application/x-sharedlib",
    "application/x-pie-executable",
    "application/vnd.appimage",
    "application/x-ms-dos-executable",
];
const VIEWERS: [(&str, &str); 4] = [
    ("image/", "org.bande.Viewer.desktop"),
    ("audio/", "org.bande.Player.desktop"),
    ("video/", "org.bande.Player.desktop"),
    ("text/plain", "org.bande.TextEditor.desktop"),
];
const PDF: (&str, &str) = ("application/pdf", "org.bande.Viewer.desktop");
const LAUNCHER: &str = ".desktop";

static MIME: LazyLock<MimeDatabase> = LazyLock::new(|| MimeDatabase::load(&data_dirs()));

fn untrashed(error: std::io::Error) -> Refusal {
    Refusal::unavailable(tr!(
        "What it replaces cannot be moved to the Trash: {error}",
        error = error.to_string()
    ))
}

fn failed(error: impl ToString) -> Refusal {
    Refusal::failed(error.to_string())
}

impl Perform<Files> for Reveal {
    type Prepared = PathBuf;
    type Output = ();

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<PathBuf>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let file = owner.reach(&self.file, &scope)?;
        if file.trashed.is_some() {
            return Err(no_file());
        }
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Show “{name}” in Files", name = file.label(limits, DOMAIN)),
            rows: vec![Row::new(
                RowKind::Path,
                tr!("Item"),
                file.place(limits, DOMAIN),
            )],
            references: vec![file.file.to_string()],
            prepared: file.at.path,
        })
    }

    fn perform(path: PathBuf, _owner: &Files, _job: &Job) -> Result<Done<()>, Refusal> {
        show_items(&[path], None)?;
        Ok(Done::new(()))
    }
}

/// Files and the applications that open them.
pub struct Opening {
    files: Vec<Frozen>,
    app: Option<String>,
    scope: Scope,
}

fn only_shown() -> Refusal {
    Refusal::unavailable(tr!(
        "This is not opened from here. Show it in Files instead."
    ))
}

fn app_for(file: &Reached, apps: &Apps, opening: &Opening) -> Result<String, Refusal> {
    if file.trashed.is_some() {
        return Err(no_file());
    }
    let mime = match file.at.metadata.is_dir() {
        true => apps.mime_for(&file.at.path),
        false => apps.mime_for(&file.at.held()),
    };
    if RUN.iter().any(|run| *run == mime) {
        return Err(only_shown());
    }
    if opening.scope.limits.agent().is_some() {
        let suits = bande_fs::suits_tree(&file.at.held(), &file.at.shown_name()).map_err(failed)?;
        let viewer = VIEWERS
            .iter()
            .chain([&PDF])
            .find(|(kind, _)| mime.starts_with(kind))
            .filter(|_| suits && file.at.metadata.is_file());
        return match viewer {
            Some((_, viewer)) if opening.app.as_deref().is_none_or(|app| app == *viewer) => {
                Ok((*viewer).to_owned())
            }
            _ => Err(only_shown()),
        };
    }
    let entry = match &opening.app {
        Some(app) => apps.find(app).filter(|entry| entry.opens_files()),
        None => apps.default_for(&mime),
    };
    let entry = entry
        .ok_or_else(|| Refusal::unavailable(tr!("No application opens “{kind}”", kind = mime)))?;
    match entry.id == ARCHIVES {
        true => Err(only_shown()),
        false => Ok(entry.id.clone()),
    }
}

impl Perform<Files> for intents::Open {
    type Prepared = Opening;
    type Output = ();

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Opening>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let files = self
            .files
            .0
            .iter()
            .map(|file| owner.reach(file, &scope))
            .collect::<Result<Vec<_>, _>>()?;
        let app = self.app.map(|app| match app.token().ends_with(LAUNCHER) {
            true => app.token().to_owned(),
            false => format!("{}{LAUNCHER}", app.token()),
        });
        let opening = Opening {
            files: files.iter().map(Frozen::of).collect(),
            app,
            scope: scope.clone(),
        };
        let apps = Apps::load(data_dirs(), &config_dirs());
        for file in &files {
            app_for(file, &apps, &opening)?;
        }
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Open {things}", things = what(&files, &scope)),
            rows: crate::change::rows(&files, &scope),
            references: files.iter().map(|file| file.file.to_string()).collect(),
            prepared: opening,
        })
    }

    fn perform(opening: Opening, owner: &Files, _job: &Job) -> Result<Done<()>, Refusal> {
        let apps = Apps::load(data_dirs(), &config_dirs());
        let mut together: Vec<(String, Vec<PathBuf>)> = Vec::new();
        for frozen in &opening.files {
            let file = owner.reach(&frozen.file, &opening.scope)?;
            if file.at.identity() != frozen.identity {
                return Err(changed());
            }
            let app = app_for(&file, &apps, &opening)?;
            match together.iter_mut().find(|(known, _)| *known == app) {
                Some((_, paths)) => paths.push(file.at.path),
                None => together.push((app, vec![file.at.path])),
            }
        }
        for (app, paths) in together {
            let entry = apps
                .find(&app)
                .ok_or_else(|| Refusal::unavailable(tr!("The application is not installed")))?;
            launch_with(entry, &paths, None).map_err(failed)?;
        }
        Ok(Done::new(()))
    }
}

/// A folder to measure.
pub struct Measuring {
    folder: Frozen,
    depth: usize,
    scope: Scope,
}

impl Perform<Files> for ComputeUsage {
    type Prepared = Measuring;
    type Output = ComputedList<Usage>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Measuring>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let folder = owner.folder_to_read(self.within.as_ref(), &scope)?;
        Ok(Plan {
            effects: vec![Effect::Read],
            summary: tr!(
                "Compute what takes space in “{name}”",
                name = folder.label(limits, DOMAIN)
            ),
            rows: vec![Row::new(
                RowKind::Path,
                tr!("In"),
                folder.place(limits, DOMAIN),
            )],
            references: vec![folder.file.to_string()],
            prepared: Measuring {
                folder: Frozen::of(&folder),
                depth: self
                    .depth
                    .and_then(|depth| usize::try_from(depth.0).ok())
                    .unwrap_or(1),
                scope,
            },
        })
    }

    fn perform(
        plan: Measuring,
        owner: &Files,
        _job: &Job,
    ) -> Result<Done<ComputedList<Usage>>, Refusal> {
        let folder = owner.folder_to_read(Some(&plan.folder.file), &plan.scope)?;
        let itself = folder.at.itself();
        let agent = plan.scope.limits.agent().is_some();
        let listed = |path: &Path| !agent || !is_hidden(path.strip_prefix(&itself).unwrap_or(path));
        let mut found = Vec::new();
        for (path, bytes) in usage(&itself, plan.depth, LISTED, listed) {
            let below = path.strip_prefix(&itself).map_err(failed)?;
            if let Ok(metadata) = path.symlink_metadata() {
                found.push((Seen::new(folder.at.path.join(below), metadata), bytes));
            }
        }
        let (seen, sizes): (Vec<Seen>, Vec<u64>) = found.into_iter().unzip();
        let values = owner
            .references(&seen)?
            .into_iter()
            .zip(sizes)
            .filter(|(file, _)| owner.reach(file, &plan.scope).is_ok())
            .map(|(file, bytes)| Usage {
                file,
                size: i64::try_from(bytes).unwrap_or(i64::MAX),
            })
            .collect();
        Ok(Done::new(ComputedList(values)))
    }
}

fn not_saved_here() -> Refusal {
    Refusal::new(
        bande_intents::Reason::NotGranted,
        tr!("Saving here is not permitted"),
    )
}

/// Opens a file that is held, to read it.
pub fn opened(at: &Held, flags: OFlags) -> Result<std::fs::File, Refusal> {
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(i32::try_from(flags.bits()).unwrap_or(0))
        .open(at.itself())
        .map_err(failed)
}

impl Files {
    fn folder_to_read(
        &self,
        reference: Option<&Ref<File>>,
        scope: &Scope,
    ) -> Result<Reached, Refusal> {
        let folder = match reference {
            Some(reference) => self.reach(reference, scope)?,
            None => self.reach(&self.home_folder()?, scope)?,
        };
        match folder.at.metadata.is_dir() && folder.trashed.is_none() {
            true => Ok(folder),
            false => Err(Refusal::conflict(tr!("This is not a folder"))),
        }
    }

    fn name_written(
        &self,
        folder: &Held,
        written: &Written,
        scope: &Scope,
    ) -> Result<Ref<File>, Refusal> {
        check_name(&written.temporary).map_err(|_| Refusal::invalid("files", Vec::new()))?;
        check(&written.name, "files")?;
        let temporary = folder.inside(&written.temporary);
        let metadata = temporary.symlink_metadata().map_err(failed)?;
        let own = metadata.is_file()
            && metadata.uid() == rustix::process::getuid().as_raw()
            && metadata.nlink() == 1;
        if !own {
            return Err(no_file());
        }
        self.check_agent(&temporary, std::ffi::OsStr::new(&written.name), scope)?;
        match &written.replaces {
            Some(replaced) => self.replace(folder, written, replaced, &temporary, &metadata, scope),
            None => self
                .make(
                    Task::MoveTo {
                        from: temporary,
                        to: folder.inside(&written.name),
                    },
                    folder,
                    &Doing {
                        scope,
                        job: None,
                        when_taken: Taken::KeepBoth,
                    },
                    None,
                )
                .map_err(ended)?
                .ok_or_else(changed),
        }
    }

    fn replace(
        &self,
        folder: &Held,
        written: &Written,
        replaced: &str,
        temporary: &Path,
        checked: &std::fs::Metadata,
        scope: &Scope,
    ) -> Result<Ref<File>, Refusal> {
        let (file, target, stamp) = self.opened_target(replaced, scope)?;
        if target.at.parent() != folder.path || target.at.name != written.name.as_str() {
            return Err(changed());
        }
        self.exchange(&file, &target, &stamp, temporary, checked)
    }

    fn opened_target(
        &self,
        replaced: &str,
        scope: &Scope,
    ) -> Result<(Ref<File>, Reached, String), Refusal> {
        let file =
            Ref::<File>::parse(replaced).ok_or_else(|| Refusal::invalid("files", Vec::new()))?;
        let target = self.subject(&file, scope)?;
        let stamp = target.at.identity().stamp(&target.at.metadata);
        let is_one = target.at.metadata.is_file()
            && target.trashed.is_none()
            && target.known.opened.as_deref() == Some(&stamp);
        match is_one {
            true => Ok((file, target, stamp)),
            false => Err(changed()),
        }
    }

    /// Writes `content` beside the file `replaced`, which Open gave, and puts it in its place.
    fn replace_with(
        &self,
        content: std::fs::File,
        replaced: &str,
        scope: &Scope,
    ) -> Result<Ref<File>, Refusal> {
        let (file, target, stamp) = self.opened_target(replaced, scope)?;
        if !scope
            .limits
            .allows(DOMAIN, audience::of(target.at.parent()))
        {
            return Err(not_saved_here());
        }
        if !content.metadata().map_err(failed)?.is_file() {
            return Err(no_file());
        }
        let held = target.at.held();
        let temporary = bande_fs::partial_path(held.parent().unwrap_or(Path::new("/")));
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(OFlags::NOFOLLOW.bits() as i32)
            .open(&temporary)
            .map_err(failed)?;
        let made = match out.metadata() {
            Ok(made) => Identity::of(&made),
            Err(error) => {
                let _ = std::fs::remove_file(&temporary);
                return Err(failed(error));
            }
        };
        let placed = std::io::Seek::rewind(&mut &content)
            .and_then(|()| std::io::copy(&mut &content, &mut out))
            .and_then(|_| out.sync_all())
            .and_then(|()| out.metadata())
            .map_err(failed)
            .and_then(|checked| {
                self.check_agent(&temporary, &target.at.name, scope)?;
                self.exchange(&file, &target, &stamp, &temporary, &checked)
            });
        let still_ours = temporary
            .symlink_metadata()
            .is_ok_and(|now| Identity::of(&now) == made);
        if placed.is_err() && still_ours {
            let _ = std::fs::remove_file(&temporary);
        }
        placed
    }

    fn exchange(
        &self,
        file: &Ref<File>,
        target: &Reached,
        stamp: &str,
        temporary: &Path,
        checked: &std::fs::Metadata,
    ) -> Result<Ref<File>, Refusal> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let opened = std::fs::File::from(
            rustix::fs::open(temporary, flags, rustix::fs::Mode::empty()).map_err(failed)?,
        );
        let new = opened.metadata().map_err(failed)?;
        if Identity::of(&new) != Identity::of(checked) {
            return Err(changed());
        }
        opened
            .set_permissions(std::fs::Permissions::from_mode(
                target.at.metadata.mode() & 0o7777,
            ))
            .map_err(failed)?;
        let held = target.at.held();
        let exchange = || renameat_with(CWD, temporary, CWD, &held, RenameFlags::EXCHANGE);
        match exchange() {
            Ok(()) => {}
            Err(Errno::INVAL | Errno::NOSYS | Errno::NOTSUP) => {
                return self.replace_apart(target, stamp, temporary, &new);
            }
            Err(error) => return Err(failed(error)),
        }
        let placed = held
            .symlink_metadata()
            .is_ok_and(|now| Identity::of(&now) == Identity::of(&new));
        if !placed {
            exchange().map_err(failed)?;
            return Err(changed());
        }
        let old = temporary.symlink_metadata().map_err(failed)?;
        let was = Identity::of(&old);
        let kept = match was.stamp(&old) == stamp {
            true => self
                .trash
                .put_held(temporary, &target.at.path, |_| Ok(()))
                .map(drop)
                .map_err(untrashed),
            false => Err(changed()),
        };
        if let Err(refusal) = kept {
            exchange().map_err(failed)?;
            return Err(refusal);
        }
        self.tokens.follow(file.token(), &new)?;
        Ok(file.clone())
    }

    /// Replaces `target` where two files cannot change places at once.
    fn replace_apart(
        &self,
        target: &Reached,
        stamp: &str,
        temporary: &Path,
        new: &std::fs::Metadata,
    ) -> Result<Ref<File>, Refusal> {
        let held = target.at.held();
        let item = self
            .trash
            .put_held(&held, &target.at.path, |_| {
                let now = held.symlink_metadata()?;
                match Identity::of(&now).stamp(&now) == stamp {
                    true => Ok(()),
                    false => Err(std::io::ErrorKind::ResourceBusy.into()),
                }
            })
            .map_err(untrashed)?;
        if let Err(error) = rename_new(temporary, &held) {
            restore_to(&item, &target.at.path).map_err(failed)?;
            return Err(failed(error));
        }
        let placed = held
            .symlink_metadata()
            .is_ok_and(|now| Identity::of(&now) == Identity::of(new));
        if !placed {
            let moved_back = rename_new(&held, temporary);
            restore_to(&item, &target.at.path).map_err(failed)?;
            moved_back.map_err(failed)?;
            return Err(changed());
        }
        self.tokens.follow(target.file.token(), new)?;
        Ok(target.file.clone())
    }
}

impl bande_intents::Files for Files {
    fn open(
        &self,
        reference: &str,
        access: Access,
        limits: &Limits,
    ) -> Result<(Opened, Vec<Effect>), Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let reference = Ref::<File>::parse(reference).ok_or_else(no_file)?;
        let (file, effect, opened) = match access {
            Access::Folder => {
                let folder = self.folder(Some(&reference), &scope)?;
                let effect = audience::of(&folder.at.path);
                let opened = opened(&folder.at, OFlags::DIRECTORY)?;
                (folder, effect, opened)
            }
            Access::Read => {
                let file = self.reach(&reference, &scope)?;
                if !file.at.metadata.is_file() {
                    return Err(Refusal::conflict(tr!("This is not a file")));
                }
                let opened = opened(&file.at, OFlags::NONBLOCK)?;
                let metadata = opened.metadata().map_err(failed)?;
                self.tokens
                    .opened(reference.token(), &Identity::of(&metadata).stamp(&metadata))?;
                (file, Effect::ReadForeign, opened)
            }
        };
        let size = file.at.metadata.len();
        let held = match access {
            Access::Folder => file.at.itself(),
            Access::Read => file.at.held(),
        };
        Ok((
            Opened {
                file: OwnedFd::from(opened),
                reference: reference.to_string(),
                name: file.shown_name(),
                media_type: MIME.for_path(&held),
                size,
            },
            vec![effect],
        ))
    }

    fn register(
        &self,
        folder: OwnedFd,
        written: Vec<Written>,
        limits: &Limits,
    ) -> Result<Vec<String>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let given = std::fs::File::from(folder);
        if let [only] = written.as_slice()
            && only.temporary.is_empty()
            && let Some(replaced) = &only.replaces
        {
            return Ok(vec![
                self.replace_with(given, replaced, &scope)?.to_string(),
            ]);
        }
        let path =
            std::fs::read_link(format!("/proc/self/fd/{}", given.as_raw_fd())).map_err(failed)?;
        let metadata = given.metadata().map_err(failed)?;
        let file = self
            .references(&[Seen::new(path, metadata.clone())])?
            .pop()
            .ok_or_else(no_file)?;
        let folder = self.folder(Some(&file), &scope)?;
        if folder.at.identity() != Identity::of(&metadata) {
            return Err(no_file());
        }
        let effect = audience::of(&folder.at.path);
        if !limits.allows(DOMAIN, effect) {
            return Err(not_saved_here());
        }
        let mut references = Vec::new();
        for written in &written {
            references.push(self.name_written(&folder.at, written, &scope)?.to_string());
        }
        Ok(references)
    }
}
