use std::path::{Path, PathBuf};
use std::time::Duration;

use bande_fs::{Answer, Landing, Outcome, Report, Resolution, Task};
use bande_intents::{Job, Ref, Refusal, Undo, Unit};
use bande_l10n::tr;

use crate::intents::File;
use crate::reach::{Held, Reached, Scope};
use crate::store::Files;
use crate::tokens::Identity;

const PATIENCE: Duration = Duration::from_millis(100);

/// Why a thing was not done: alone, or with everything after it.
pub enum Stop {
    This(Refusal),
    All(Refusal),
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::This(refusal)
    }
}

/// What to do where the name is taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    KeepBoth,
    Skip,
    Refuse,
}

/// For whom something is done, and how.
pub struct Doing<'a> {
    pub scope: &'a Scope,
    pub job: Option<&'a Job>,
    pub when_taken: Taken,
}

impl Doing<'_> {
    fn keep(&self, undo: Undo) -> Result<(), Stop> {
        match self.job {
            Some(job) => job.keep(undo).map_err(Stop::All),
            None => Ok(()),
        }
    }

    fn not_done(&self) -> Result<(), Stop> {
        match self.job {
            Some(job) => job.not_done().map_err(Stop::All),
            None => Ok(()),
        }
    }
}

/// The undo of what is made, from its reference.
pub type Undoes<'a> = &'a dyn Fn(&Ref<File>) -> Result<Undo, Refusal>;

/// A file as the plan froze it.
pub struct Frozen {
    pub file: Ref<File>,
    pub identity: Identity,
}

impl Frozen {
    pub fn of(reached: &Reached) -> Self {
        Self {
            file: reached.file.clone(),
            identity: reached.at.identity(),
        }
    }
}

pub fn changed() -> Refusal {
    Refusal::conflict(tr!("The file was replaced or changed since"))
}

pub fn taken(name: &str) -> Refusal {
    Refusal::conflict(tr!(
        "There is already something called “{name}”",
        name = name
    ))
}

fn answered(resolution: Resolution) -> Answer {
    Answer {
        resolution,
        apply_to_all: false,
    }
}

fn identity_at(path: &Path) -> Result<std::fs::Metadata, Refusal> {
    std::fs::symlink_metadata(path).map_err(|error| Refusal::failed(error.to_string()))
}

impl Files {
    /// Runs one file operation, and tells `landing` before its item gets its place.
    fn run(
        &self,
        task: Task,
        doing: &Doing<'_>,
        mut landing: impl FnMut(&Landing) -> Result<(), Stop>,
    ) -> Result<Outcome, Stop> {
        let extracts = matches!(task, Task::ExtractAs { .. });
        let counts = extracts || matches!(task, Task::CopyTo { .. } | Task::Compress { .. });
        let mut total = 0;
        let worker = bande_fs::Job::announcing(task, self.trash.clone())
            .map_err(|error| Refusal::failed(error.to_string()))?;
        let mut stopped = None;
        let mut counted = 0;
        loop {
            match worker.next(PATIENCE) {
                Some(Report::Progress(progress)) => {
                    if let Some(job) = doing.job.filter(|_| counts) {
                        if extracts && progress.bytes_total > total {
                            total = progress.bytes_total;
                            job.expect(Unit::Bytes, total);
                        }
                        job.advance(progress.bytes_done.saturating_sub(counted));
                        counted = counted.max(progress.bytes_done);
                    }
                }
                None => {}
                Some(Report::Conflict(conflict)) => {
                    let resolution = match doing.when_taken {
                        Taken::KeepBoth => Resolution::KeepBoth,
                        Taken::Skip => Resolution::Skip,
                        Taken::Refuse => {
                            let name = conflict.target.file_name().unwrap_or_default();
                            stopped = Some(Stop::This(taken(&name.to_string_lossy())));
                            Resolution::Skip
                        }
                    };
                    worker.answer(answered(resolution));
                }
                Some(Report::Failure(_)) => worker.answer(answered(Resolution::Skip)),
                Some(Report::Landing(place)) => {
                    let resolution = match landing(&place) {
                        Ok(()) => Resolution::Retry,
                        Err(stop) => {
                            stopped = Some(stop);
                            Resolution::Stop
                        }
                    };
                    worker.answer(answered(resolution));
                }
                Some(Report::Finished(outcome)) => {
                    return match stopped {
                        Some(stop) => Err(stop),
                        None => Ok(outcome),
                    };
                }
            }
            if doing.job.is_some_and(Job::cancelled) {
                worker.cancel();
            }
        }
    }

    fn failure(outcome: &Outcome) -> Option<Refusal> {
        if let Some(shortfall) = &outcome.shortfall {
            return Some(Refusal::failed(tr!(
                "There is too little space: {size} more is needed",
                size = bande_fs::format_size(shortfall.needed)
            )));
        }
        outcome
            .failures
            .first()
            .map(|failure| match failure.refusal() {
                Some(bande_fs::Refusal::NeedsPassword) => Refusal::unavailable(tr!(
                    "The archive is protected by a password. Expand it in Files."
                )),
                _ => Refusal::failed(failure.error.to_string()),
            })
    }

    /// Makes something new in `folder` with `task`, which gets it to `name` there, undone by
    /// `undo` of it. Nothing is made when the name is taken and that is to be skipped, or the job is
    /// cancelled.
    pub fn make(
        &self,
        task: Task,
        folder: &Held,
        doing: &Doing<'_>,
        undo: Option<Undoes<'_>>,
    ) -> Result<Option<Ref<File>>, Stop> {
        let mut made: Option<Ref<File>> = None;
        let mut kept = false;
        let outcome = self.run(task, doing, |landing| {
            let name = landing.target.file_name().unwrap_or_default();
            self.check_agent(&landing.staged, name, doing.scope)?;
            let metadata = identity_at(&landing.staged)?;
            let file = match &made {
                Some(file) => file.clone(),
                None => {
                    let staged = landing.staged.file_name().unwrap_or_default();
                    let token = self.tokens.reserve(&metadata, &folder.path.join(staged))?;
                    let file = Ref::new(&token);
                    made = Some(file.clone());
                    file
                }
            };
            self.tokens.expect(
                file.token(),
                &folder.path.join(name),
                &Identity::of(&metadata),
            )?;
            if !kept && let Some(undo) = undo {
                doing.keep(undo(&file)?)?;
                kept = true;
            }
            Ok(())
        });
        match (outcome, made) {
            (Ok(outcome), Some(file)) if !outcome.changes.is_empty() => {
                let landed = outcome.changes.iter().find_map(|change| match change {
                    bande_fs::Change::Created(path) | bande_fs::Change::Moved { to: path, .. } => {
                        path.file_name()
                    }
                    bande_fs::Change::Trashed(_) => None,
                });
                if let Some(name) = landed {
                    self.tokens
                        .place(file.token(), &folder.path.join(name))
                        .map_err(Stop::All)?;
                }
                if let Some(refusal) = Self::failure(&outcome) {
                    tracing::warn!("what was made may not be whole on disk yet: {refusal}");
                }
                Ok(Some(file))
            }
            (outcome, made) => {
                if let Some(made) = &made {
                    self.tokens.forget(made.token())?;
                }
                if kept {
                    doing.not_done()?;
                }
                let outcome = outcome?;
                match Self::failure(&outcome) {
                    Some(refusal) => Err(refusal.into()),
                    None => Ok(None),
                }
            }
        }
    }

    /// Moves `subject` to the name `to` in `folder`, undone by `undo`. It stays when the name is
    /// taken and that is to be skipped, or the job is cancelled.
    pub fn shift(
        &self,
        subject: &Reached,
        folder: &Held,
        to: &Path,
        doing: &Doing<'_>,
        undo: &dyn Fn() -> Result<Option<Undo>, Refusal>,
    ) -> Result<bool, Stop> {
        let token = subject.file.token();
        let mut kept = false;
        let mut expected = None;
        let task = Task::MoveTo {
            from: subject.at.held(),
            to: folder.inside(to),
        };
        let held = subject.at.held();
        let whole = subject.at.identity().stamp(&subject.at.metadata);
        let outcome = self.run(task, doing, |landing| {
            let name = landing.target.file_name().unwrap_or_default();
            let now = identity_at(&held)?;
            if Identity::of(&now).stamp(&now) != whole {
                return Err(changed().into());
            }
            let identity = Identity::of(&identity_at(&landing.staged)?);
            let path = folder.path.join(name);
            self.check_agent(&landing.staged, name, doing.scope)?;
            self.tokens.expect(token, &path, &identity)?;
            expected = Some((path, identity));
            if !kept && let Some(undo) = undo()? {
                doing.keep(undo)?;
                kept = true;
            }
            Ok(())
        });
        match outcome {
            Ok(outcome) if !outcome.changes.is_empty() => {
                if let Some(refusal) = Self::failure(&outcome) {
                    match doing.job {
                        Some(job) => job.failed(token, refusal),
                        None => {
                            tracing::warn!("a moved item was not removed where it was: {refusal}")
                        }
                    }
                }
                if let Some((path, identity)) = &expected {
                    self.tokens
                        .moved(token, &subject.at.path, path, identity)
                        .map_err(Stop::All)?;
                }
                Ok(true)
            }
            outcome => {
                if kept {
                    doing.not_done()?;
                }
                let outcome = outcome?;
                match Self::failure(&outcome) {
                    Some(refusal) => Err(refusal.into()),
                    None => Ok(false),
                }
            }
        }
    }

    /// The folder `path`, made if it is gone and the caller is kept to no folder.
    pub fn folder_at(&self, path: &Path, scope: &Scope) -> Result<Held, Refusal> {
        let container = self.container(path, scope)?;
        if container.is_none() && path.symlink_metadata().is_err() {
            std::fs::create_dir_all(path).map_err(|error| Refusal::failed(error.to_string()))?;
        }
        let held = self.hold(path, container.as_ref(), scope)?;
        match held.metadata.is_dir() {
            true => Ok(held),
            false => Err(Refusal::conflict(tr!("The folder it was in is gone"))),
        }
    }
}

/// `path` in its folder.
pub fn name_of(path: &Path) -> Result<PathBuf, Refusal> {
    path.file_name()
        .map(PathBuf::from)
        .ok_or_else(|| Refusal::failed(tr!("It has no name")))
}
