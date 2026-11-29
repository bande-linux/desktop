use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bande_fs::{RenameError, Task, check_name};
use bande_intents::{
    Done, Job, Limits, List, Perform, Plan, Ref, Refs, Refusal, Row, RowKind, Text, Undo, Unit,
    Wanted,
};
use bande_l10n::{tr, trn};

use crate::audience;
use crate::intents::{self, CreateFolder, File, IfExists, PutBack, Update};
use crate::reach::{Reached, Scope, no_file, not_for_agents};
use crate::store::{CONTENT, DOMAIN, Files, PLACE, read, written};
use crate::transfer::{Doing, Frozen, Stop, Taken, Undoes, changed, name_of, taken};

/// Refuses a name no file may have.
pub fn check(name: &str, parameter: &str) -> Result<(), Refusal> {
    match check_name(name) {
        Ok(()) if !name.contains(char::is_control) => Ok(()),
        Ok(()) | Err(RenameError::Empty | RenameError::ContainsSlash | RenameError::Reserved) => {
            Err(Refusal::invalid(
                parameter,
                vec![tr!("a name without “/” and line breaks")],
            ))
        }
        Err(RenameError::Exists) => Err(taken(name)),
        Err(RenameError::Io(error)) => Err(Refusal::failed(error.to_string())),
    }
}

/// What a plan does it with, in a sentence.
pub fn what(subjects: &[Reached], scope: &Scope) -> String {
    match subjects {
        [only] => tr!("“{name}”", name = only.label(&scope.limits, scope.domain)),
        many => trn!("{count} item", "{count} items", count = many.len() as u64),
    }
}

/// The rows of a plan that tell its things.
pub fn rows(subjects: &[Reached], scope: &Scope) -> Vec<Row> {
    let count = Row::new(RowKind::Count, tr!("Items"), subjects.len().to_string());
    std::iter::once(count)
        .chain(subjects.iter().map(|subject| {
            Row::new(
                RowKind::Path,
                tr!("Item"),
                subject.place(&scope.limits, scope.domain),
            )
        }))
        .collect()
}

/// The undo that puts `files` in the Trash, with what must not have changed since.
pub fn trashing(file: &Ref<File>) -> Result<Undo, Refusal> {
    Ok(Undo::by(intents::Trash {
        files: Refs(vec![file.clone()]),
    })?
    .touching(file, &[PLACE, CONTENT]))
}

pub fn put_back(file: &Ref<File>, place: &Path, made: Option<&Ref<File>>) -> Result<Undo, Refusal> {
    Ok(Undo::by(PutBack {
        files: List(vec![file.clone()]),
        places: List(vec![written(place).into()]),
        made: made.cloned(),
    })?
    .touching(file, &[PLACE]))
}

/// The subjects that are not inside another of them.
pub fn outermost(subjects: Vec<Reached>) -> Vec<Reached> {
    let within = |inner: &Reached, outer: &Reached| {
        inner.trashed.is_none()
            && outer.trashed.is_none()
            && inner.at.path != outer.at.path
            && inner.at.path.starts_with(&outer.at.path)
    };
    let nested: Vec<bool> = subjects
        .iter()
        .map(|inner| subjects.iter().any(|outer| within(inner, outer)))
        .collect();
    subjects
        .into_iter()
        .zip(nested)
        .filter_map(|(subject, nested)| (!nested).then_some(subject))
        .collect()
}

/// Ends the job, or leaves out one of many things.
pub fn left_out(job: &Job, file: &Ref<File>, stop: Stop, many: bool) -> Result<(), Refusal> {
    match stop {
        Stop::This(refusal) if many => {
            job.failed(file.as_str(), refusal);
            Ok(())
        }
        Stop::This(refusal) | Stop::All(refusal) => Err(refusal),
    }
}

/// Ends the job, which has one thing.
pub fn ended(stop: Stop) -> Refusal {
    match stop {
        Stop::This(refusal) | Stop::All(refusal) => refusal,
    }
}

pub fn cancelled() -> Refusal {
    Refusal::conflict(tr!("This was cancelled"))
}

impl Files {
    pub fn subjects(&self, files: Refs<File>, scope: &Scope) -> Result<Vec<Reached>, Refusal> {
        let mut seen = HashSet::new();
        files
            .0
            .iter()
            .filter(|file| seen.insert(file.as_str().to_owned()))
            .map(|file| self.subject(file, scope))
            .collect()
    }

    /// The things of a job as they are now, for its result.
    pub fn files(&self, files: &[Ref<File>]) -> Result<Vec<File>, Refusal> {
        let wanted = Wanted::of(&["name", "size", "kind", "modified"]);
        files
            .iter()
            .map(|file| self.file(&self.reach(file, &crate::store::anyone())?, &wanted))
            .collect()
    }

    pub fn same(&self, frozen: &Frozen, scope: &Scope) -> Result<Reached, Refusal> {
        let reached = self.subject(&frozen.file, scope)?;
        match reached.at.identity() == frozen.identity {
            true => Ok(reached),
            false => Err(changed()),
        }
    }

    fn check_new_name(
        &self,
        name: &str,
        parameter: &str,
        folder: &Reached,
        scope: &Scope,
    ) -> Result<(), Refusal> {
        check(name, parameter)?;
        if scope.limits.agent().is_some() && bande_fs::is_hidden(name) {
            return Err(not_for_agents());
        }
        match folder.at.inside(name).symlink_metadata() {
            Ok(_) => Err(taken(name)),
            Err(_) => Ok(()),
        }
    }
}

/// A folder to make.
pub struct NewFolder {
    name: String,
    within: Frozen,
    scope: Scope,
}

impl Perform<Files> for CreateFolder {
    type Prepared = NewFolder;
    type Output = File;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<NewFolder>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let within = owner.folder(self.within.as_ref(), &scope)?;
        owner.check_new_name(&self.name.0, "name", &within, &scope)?;
        Ok(Plan {
            effects: vec![audience::of(&within.at.path)],
            summary: tr!("New folder: {name}", name = self.name.0.as_str()),
            rows: vec![
                Row::new(RowKind::Text, tr!("Name"), self.name.0.as_str()),
                Row::new(RowKind::Path, tr!("In"), within.place(limits, DOMAIN)),
            ],
            references: Vec::new(),
            prepared: NewFolder {
                name: self.name.0,
                within: Frozen::of(&within),
                scope,
            },
        })
    }

    fn perform(plan: NewFolder, owner: &Files, job: &Job) -> Result<Done<File>, Refusal> {
        let within = owner.folder(Some(&plan.within.file), &plan.scope)?;
        if within.at.identity() != plan.within.identity {
            return Err(changed());
        }
        job.still(&[audience::of(&within.at.path)])?;
        let folder = owner
            .make(
                Task::NewFolder {
                    folder: within.at.inside(&plan.name),
                },
                &within.at,
                &Doing {
                    scope: &plan.scope,
                    job: Some(job),
                    when_taken: Taken::Refuse,
                },
                Some(&trashing),
            )
            .map_err(ended)?
            .ok_or_else(cancelled)?;
        let reached = owner.reach(&folder, &plan.scope)?;
        Ok(Done {
            output: owner.file(&reached, &Wanted::of(&["name", "kind", "modified"]))?,
            undo: job.undo()?,
        })
    }
}

/// Files to move or copy to another folder.
pub struct Transfer {
    files: Vec<Frozen>,
    to: Frozen,
    new_folder: Option<String>,
    when_taken: Taken,
    scope: Scope,
    copies: bool,
}

impl Transfer {
    fn plan(
        files: Refs<File>,
        to: &Ref<File>,
        new_folder: Option<Text<255>>,
        if_exists: Option<IfExists>,
        copies: bool,
        owner: &Files,
        limits: &Limits,
    ) -> Result<Plan<Self>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let to = owner.folder(Some(to), &scope)?;
        let subjects = outermost(owner.subjects(files, &scope)?);
        if let Some(name) = &new_folder {
            owner.check_new_name(&name.0, "new_folder", &to, &scope)?;
        }
        if subjects
            .iter()
            .any(|subject| to.at.path.starts_with(&subject.at.path))
        {
            return Err(Refusal::conflict(match copies {
                true => tr!("A folder can’t be copied into itself."),
                false => tr!("A folder can’t be moved into itself."),
            }));
        }
        let ends = subjects
            .iter()
            .filter(|_| !copies)
            .map(|subject| subject.at.parent())
            .chain([to.at.path.as_path()]);
        let effects = audience::of_all(ends);
        let things = what(&subjects, &scope);
        let place = match &new_folder {
            Some(name) => name.0.clone(),
            None => to.label(limits, DOMAIN),
        };
        let mut rows = rows(&subjects, &scope);
        rows.push(Row::new(RowKind::Path, tr!("To"), to.place(limits, DOMAIN)));
        if let Some(name) = &new_folder {
            rows.push(Row::new(RowKind::Text, tr!("New folder"), name.0.as_str()));
        }
        Ok(Plan {
            effects,
            summary: match copies {
                true => tr!("Copy {things} to {place}", things = things, place = place),
                false => tr!("Move {things} to {place}", things = things, place = place),
            },
            rows,
            references: subjects
                .iter()
                .map(|subject| subject.file.to_string())
                .collect(),
            prepared: Self {
                files: subjects.iter().map(Frozen::of).collect(),
                to: Frozen::of(&to),
                new_folder: new_folder.map(|name| name.0),
                when_taken: match if_exists {
                    Some(IfExists::Skip) => Taken::Skip,
                    Some(IfExists::KeepBoth) | None => Taken::KeepBoth,
                },
                scope,
                copies,
            },
        })
    }

    fn perform(self, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        let mut to = owner.folder(Some(&self.to.file), &self.scope)?;
        if to.at.identity() != self.to.identity {
            return Err(changed());
        }
        let mut made = None;
        if let Some(name) = &self.new_folder {
            job.still(&[audience::of(&to.at.path)])?;
            let undo: Undoes<'_> = match self.copies {
                true => &trashing,
                false => &|folder| {
                    Undo::by(PutBack {
                        files: List(Vec::new()),
                        places: List(Vec::new()),
                        made: Some(folder.clone()),
                    })
                },
            };
            let task = Task::NewFolder {
                folder: to.at.inside(name),
            };
            let folder = owner
                .make(
                    task,
                    &to.at,
                    &Doing {
                        scope: &self.scope,
                        job: Some(job),
                        when_taken: Taken::Refuse,
                    },
                    Some(undo),
                )
                .map_err(ended)?
                .ok_or_else(cancelled)?;
            to = owner.folder(Some(&folder), &self.scope)?;
            made = Some(folder);
        }
        match self.copies {
            true => job.expect(Unit::Bytes, owner.bytes(&self.files, &self.scope)),
            false => job.expect(Unit::Things, self.files.len() as u64),
        }
        let mut done = Vec::new();
        for frozen in &self.files {
            if job.cancelled() {
                break;
            }
            match self.one(frozen, &to, made.as_ref(), owner, job) {
                Ok(file) => done.extend(file),
                Err(stop) => left_out(job, &frozen.file, stop, self.files.len() > 1)?,
            }
            if !self.copies {
                job.advance(1);
            }
        }
        Ok(Done {
            output: owner.files(&done)?,
            undo: job.undo()?,
        })
    }

    fn one(
        &self,
        frozen: &Frozen,
        to: &Reached,
        made: Option<&Ref<File>>,
        owner: &Files,
        job: &Job,
    ) -> Result<Option<Ref<File>>, Stop> {
        let subject = owner.same(frozen, &self.scope)?;
        if to.at.path.starts_with(&subject.at.path) {
            return Err(changed().into());
        }
        let name = match &subject.trashed {
            Some(item) => name_of(&item.original)?,
            None => PathBuf::from(&subject.at.name),
        };
        let doing = Doing {
            scope: &self.scope,
            job: Some(job),
            when_taken: self.when_taken,
        };
        if self.copies {
            job.still(&[audience::of(&to.at.path)])?;
            let task = Task::CopyTo {
                from: subject.at.held(),
                to: to.at.inside(&name),
            };
            let undo: Option<Undoes<'_>> = match made {
                Some(_) => None,
                None => Some(&trashing),
            };
            return owner.make(task, &to.at, &doing, undo);
        }
        if subject.at.parent() == to.at.path {
            return Ok(Some(frozen.file.clone()));
        }
        job.still(&audience::of_all([
            subject.at.parent(),
            to.at.path.as_path(),
        ]))?;
        let place = subject.at.path.clone();
        let moved = owner.shift(&subject, &to.at, &name, &doing, &|| match subject.trashed {
            Some(_) => trashing(&frozen.file).map(Some),
            None => put_back(&frozen.file, &place, made).map(Some),
        })?;
        if moved
            && let Some(item) = &subject.trashed
            && item
                .path()
                .symlink_metadata()
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
            && let Err(error) = bande_fs::forget(item)
        {
            tracing::warn!("cannot remove the record of what was in the Trash: {error}");
        }
        Ok(moved.then(|| frozen.file.clone()))
    }
}

impl Files {
    /// How much there is to copy.
    pub fn bytes(&self, files: &[Frozen], scope: &Scope) -> u64 {
        files
            .iter()
            .filter_map(|frozen| self.reach(&frozen.file, scope).ok())
            .map(|reached| match reached.at.metadata.is_dir() {
                true => bande_fs::tally(&reached.at.itself(), &[], 0).bytes,
                false => reached.at.metadata.len(),
            })
            .sum()
    }
}

impl Perform<Files> for intents::Move {
    type Prepared = Transfer;
    type Output = Vec<File>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Transfer>, Refusal> {
        Transfer::plan(
            self.files,
            &self.to,
            self.new_folder,
            self.if_exists,
            false,
            owner,
            limits,
        )
    }

    fn perform(plan: Transfer, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        plan.perform(owner, job)
    }
}

impl Perform<Files> for intents::Copy {
    type Prepared = Transfer;
    type Output = Vec<File>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Transfer>, Refusal> {
        Transfer::plan(
            self.files,
            &self.to,
            self.new_folder,
            self.if_exists,
            true,
            owner,
            limits,
        )
    }

    fn perform(plan: Transfer, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        plan.perform(owner, job)
    }
}

/// Files to give other names.
pub struct Renames {
    files: Vec<(Frozen, String)>,
    scope: Scope,
}

impl Perform<Files> for Update {
    type Prepared = Renames;
    type Output = Vec<File>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Renames>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let files = self.files.0.len();
        let subjects = owner.subjects(self.files, &scope)?;
        if subjects.len() != files || self.names.0.len() != files {
            return Err(Refusal::invalid(
                "names",
                vec![tr!("one name for each file")],
            ));
        }
        let agent = limits.agent().is_some();
        let mut wanted = HashSet::new();
        for (subject, name) in subjects.iter().zip(&self.names.0) {
            check(&name.0, "names")?;
            if subject.trashed.is_some() {
                return Err(no_file());
            }
            let extension = |name: &Path| name.extension().map(std::ffi::OsStr::to_os_string);
            let keeps_extension =
                extension(Path::new(&name.0)) == extension(Path::new(&subject.at.name));
            if agent && (!keeps_extension || bande_fs::is_hidden(&name.0)) {
                return Err(not_for_agents());
            }
            if !wanted.insert(subject.at.parent().join(&name.0)) {
                return Err(taken(&name.0));
            }
        }
        for (subject, name) in subjects.iter().zip(&self.names.0) {
            let target = subject.at.parent().join(&name.0);
            if target != subject.at.path && target.symlink_metadata().is_ok() {
                return Err(taken(&name.0));
            }
        }
        let effects = audience::of_all(subjects.iter().map(|subject| subject.at.parent()));
        let mut rows = rows(&subjects, &scope);
        rows.extend(
            self.names
                .0
                .iter()
                .map(|name| Row::new(RowKind::Text, tr!("New name"), name.0.as_str())),
        );
        let things = what(&subjects, &scope);
        Ok(Plan {
            effects,
            summary: match self.names.0.as_slice() {
                [name] => tr!(
                    "Rename {things} to “{name}”",
                    things = things,
                    name = name.0.as_str()
                ),
                _ => tr!("Rename {things}", things = things),
            },
            rows,
            references: subjects
                .iter()
                .map(|subject| subject.file.to_string())
                .collect(),
            prepared: Renames {
                files: subjects
                    .iter()
                    .map(Frozen::of)
                    .zip(self.names.0.into_iter().map(|name| name.0))
                    .collect(),
                scope,
            },
        })
    }

    fn perform(plan: Renames, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        job.expect(Unit::Things, plan.files.len() as u64);
        let mut done = Vec::new();
        for (frozen, name) in &plan.files {
            if job.cancelled() {
                break;
            }
            let renamed = owner.same(frozen, &plan.scope).map_err(Stop::This);
            let renamed = renamed.and_then(|subject| {
                job.still(&[audience::of(subject.at.parent())])?;
                let place = subject.at.path.clone();
                if subject.at.name == name.as_str() {
                    return Ok(true);
                }
                let folder = owner.folder_at(subject.at.parent(), &plan.scope)?;
                owner.shift(
                    &subject,
                    &folder,
                    Path::new(name),
                    &Doing {
                        scope: &plan.scope,
                        job: Some(job),
                        when_taken: Taken::Refuse,
                    },
                    &|| put_back(&frozen.file, &place, None).map(Some),
                )
            });
            match renamed {
                Ok(true) => done.push(frozen.file.clone()),
                Ok(false) => {}
                Err(stop) => left_out(job, &frozen.file, stop, plan.files.len() > 1)?,
            }
            job.advance(1);
        }
        Ok(Done {
            output: owner.files(&done)?,
            undo: job.undo()?,
        })
    }
}

/// Files to put back where they were.
pub struct Back {
    files: Vec<(Ref<File>, PathBuf)>,
    made: Option<Ref<File>>,
    scope: Scope,
}

impl Files {
    fn back(&self, file: &Ref<File>, place: &Path, scope: &Scope, job: &Job) -> Result<(), Stop> {
        let subject = self.subject(file, scope)?;
        if subject.at.path == place {
            return Ok(());
        }
        let folder = place.parent().unwrap_or(Path::new("/"));
        job.still(&audience::of_all([subject.at.parent(), folder]))?;
        let folder = self.folder_at(folder, scope)?;
        let name = name_of(place)?;
        let doing = Doing {
            scope,
            job: Some(job),
            when_taken: Taken::KeepBoth,
        };
        self.shift(&subject, &folder, &name, &doing, &|| Ok(None))?;
        Ok(())
    }
}

impl Perform<Files> for PutBack {
    type Prepared = Back;
    type Output = ();

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Back>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let files: Vec<(Ref<File>, PathBuf)> = self
            .files
            .0
            .into_iter()
            .zip(self.places.0.iter().map(|place| read(&place.0)))
            .collect();
        let subjects = files
            .iter()
            .map(|(file, _)| owner.subject(file, &scope))
            .collect::<Result<Vec<_>, _>>()?;
        for (_, place) in &files {
            owner.container(place, &scope)?;
        }
        let ends = subjects
            .iter()
            .map(|subject| subject.at.parent())
            .chain(files.iter().filter_map(|(_, place)| place.parent()));
        Ok(Plan {
            effects: audience::of_all(ends),
            summary: tr!("Put back {things}", things = what(&subjects, &scope)),
            rows: rows(&subjects, &scope),
            references: files.iter().map(|(file, _)| file.to_string()).collect(),
            prepared: Back {
                files,
                made: self.made,
                scope,
            },
        })
    }

    fn perform(plan: Back, owner: &Files, job: &Job) -> Result<Done<()>, Refusal> {
        job.expect(Unit::Things, plan.files.len() as u64);
        for (file, place) in plan.files.iter().rev() {
            if job.cancelled() {
                return Ok(Done::new(()));
            }
            if let Err(stop) = owner.back(file, place, &plan.scope, job) {
                left_out(job, file, stop, true)?;
            }
            job.advance(1);
        }
        if let Some(made) = &plan.made
            && let Ok(folder) = owner.subject(made, &plan.scope)
            && let Err(error) = std::fs::remove_dir(folder.at.held())
            && error.kind() != std::io::ErrorKind::DirectoryNotEmpty
        {
            job.failed(made.as_str(), Refusal::failed(error.to_string()));
        }
        Ok(Done::new(()))
    }
}
