use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use bande_fs::{TrashItem, erase, forget, format_size};
use bande_intents::{
    Done, Effect, Job, Limits, Perform, Plan, Ref, Refs, Refusal, Row, RowKind, Undo, Unit,
};
use bande_l10n::{tr, trn};
use jiff::Zoned;
use jiff::civil::DateTime;

use crate::audience;
use crate::change::{left_out, outermost, rows, trashing, what};
use crate::intents::{self, DeleteTrash, File, Restore};
use crate::reach::{Reached, Scope, no_file};
use crate::store::{DOMAIN, Files, PLACE};
use crate::tokens::{Identity, Seen};
use crate::transfer::{Doing, Frozen, Stop, Taken, changed, name_of};

/// Files to trash or put back.
pub struct Trashing {
    files: Vec<Frozen>,
    scope: Scope,
}

fn restoring(file: &Ref<File>) -> Result<Undo, Refusal> {
    Ok(Undo::by(Restore {
        files: Refs(vec![file.clone()]),
    })?
    .touching(file, &[PLACE]))
}

fn plan(
    subjects: &[Reached],
    effects: Vec<Effect>,
    summary: String,
    scope: Scope,
) -> Plan<Trashing> {
    Plan {
        effects,
        summary,
        rows: rows(subjects, &scope),
        references: subjects
            .iter()
            .map(|subject| subject.file.to_string())
            .collect(),
        prepared: Trashing {
            files: subjects.iter().map(Frozen::of).collect(),
            scope,
        },
    }
}

impl Trashing {
    fn each(
        self,
        owner: &Files,
        job: &Job,
        one: impl Fn(&Frozen, &Scope) -> Result<(), Stop>,
    ) -> Result<Done<Vec<File>>, Refusal> {
        job.expect(Unit::Things, self.files.len() as u64);
        let mut done = Vec::new();
        for frozen in &self.files {
            if job.cancelled() {
                break;
            }
            match one(frozen, &self.scope) {
                Ok(()) => done.push(frozen.file.clone()),
                Err(stop) => left_out(job, &frozen.file, stop, self.files.len() > 1)?,
            }
            job.advance(1);
        }
        Ok(Done {
            output: owner.files(&done)?,
            undo: job.undo()?,
        })
    }
}

impl Files {
    fn put_in_trash(&self, frozen: &Frozen, scope: &Scope, job: &Job) -> Result<(), Stop> {
        let subject = self.same(frozen, scope)?;
        if subject.trashed.is_some() {
            return Ok(());
        }
        job.still(&[audience::of(subject.at.parent())])?;
        let held = subject.at.held();
        let token = frozen.file.token();
        let mut stopped = None;
        let mut expected = None;
        let mut kept = false;
        let put = self.trash.put_held(&held, &subject.at.path, |place| {
            let mut ready = || -> Result<(), Stop> {
                let now = std::fs::symlink_metadata(&held)
                    .map_err(|error| Refusal::failed(error.to_string()))?;
                if Identity::of(&now) != frozen.identity {
                    return Err(changed().into());
                }
                self.tokens.expect(token, place, &frozen.identity)?;
                expected = Some(place.to_path_buf());
                if !kept {
                    job.keep(restoring(&frozen.file)?).map_err(Stop::All)?;
                    kept = true;
                }
                Ok(())
            };
            ready().map_err(|stop| {
                stopped = Some(stop);
                io::Error::other("stopped")
            })
        });
        match put {
            Ok(_) => {
                if let Some(place) = &expected {
                    self.tokens
                        .moved(token, &subject.at.path, place, &frozen.identity)
                        .map_err(Stop::All)?;
                }
                if let Err(refusal) = self.tokens.handled_by(token, scope.limits.agent()) {
                    tracing::warn!("what is in the Trash is not marked as whose it is: {refusal}");
                }
                Ok(())
            }
            Err(error) => {
                if kept {
                    job.not_done().map_err(Stop::All)?;
                }
                Err(stopped.unwrap_or_else(|| {
                    Stop::This(Refusal::unavailable(tr!(
                        "It cannot be moved to the Trash: {error}",
                        error = error.to_string()
                    )))
                }))
            }
        }
    }

    fn put_back_from_trash(&self, frozen: &Frozen, scope: &Scope, job: &Job) -> Result<(), Stop> {
        let subject = self.same(frozen, scope)?;
        let Some(item) = &subject.trashed else {
            return Ok(());
        };
        let parent = item.original.parent().unwrap_or(&self.home);
        if scope.limits.agent().is_some() && !bande_fs::suits_folder(parent) {
            return Err(crate::reach::not_for_agents().into());
        }
        let folder = self.folder_at(parent, scope)?;
        job.still(&[audience::of(&folder.path)])?;
        let name = name_of(&item.original)?;
        let doing = Doing {
            scope,
            job: Some(job),
            when_taken: Taken::KeepBoth,
        };
        let restored = self.shift(&subject, &folder, &name, &doing, &|| {
            trashing(&frozen.file).map(Some)
        })?;
        if restored && let Err(error) = forget(item) {
            tracing::warn!("cannot remove the record of what was in the Trash: {error}");
        }
        Ok(())
    }

    /// What is in the Trash that the caller may reach.
    pub fn in_trash(&self, scope: &Scope) -> Result<Vec<(TrashItem, Metadata)>, Refusal> {
        let containers = self.containers(scope)?;
        Ok(self
            .trash
            .items()
            .into_iter()
            .filter(|item| {
                containers.as_ref().is_none_or(|containers| {
                    containers
                        .iter()
                        .any(|container| item.original.starts_with(&container.path))
                })
            })
            .filter_map(|item| {
                let metadata = std::fs::symlink_metadata(item.path()).ok()?;
                Some((item, metadata))
            })
            .collect())
    }
}

impl Perform<Files> for intents::Trash {
    type Prepared = Trashing;
    type Output = Vec<File>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Trashing>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let subjects = outermost(owner.subjects(self.files, &scope)?);
        let effects = audience::of_all(subjects.iter().map(|subject| subject.at.parent()));
        let summary = tr!(
            "Move {things} to the Trash",
            things = what(&subjects, &scope)
        );
        Ok(plan(&subjects, effects, summary, scope))
    }

    fn perform(plan: Trashing, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        plan.each(owner, job, |frozen, scope| {
            owner.put_in_trash(frozen, scope, job)
        })
    }
}

impl Perform<Files> for Restore {
    type Prepared = Trashing;
    type Output = Vec<File>;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Trashing>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let subjects = owner.subjects(self.files, &scope)?;
        let effects = audience::of_all(subjects.iter().filter_map(|subject| {
            subject
                .trashed
                .as_ref()
                .and_then(|item| item.original.parent())
        }));
        let summary = tr!("Put back {things}", things = what(&subjects, &scope));
        Ok(plan(&subjects, effects, summary, scope))
    }

    fn perform(plan: Trashing, owner: &Files, job: &Job) -> Result<Done<Vec<File>>, Refusal> {
        plan.each(owner, job, |frozen, scope| {
            owner.put_back_from_trash(frozen, scope, job)
        })
    }
}

/// What is to be deleted for good, as it was.
pub struct Erasing {
    items: Vec<(PathBuf, Identity, Ref<File>)>,
    scope: Scope,
}

fn size(item: &TrashItem, metadata: &Metadata) -> u64 {
    match metadata.is_dir() {
        true => bande_fs::tally(&item.path(), &[], 0).bytes,
        false => metadata.size(),
    }
}

impl Perform<Files> for DeleteTrash {
    type Prepared = Erasing;
    type Output = ();

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Erasing>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let before: Option<DateTime> = self
            .older_than
            .map(|span| Zoned::now().checked_sub(span).map(|limit| limit.datetime()))
            .transpose()
            .map_err(|_| Refusal::invalid("older_than", vec!["P30D".to_owned()]))?;
        let mut items = Vec::new();
        for (item, metadata) in owner.in_trash(&scope)? {
            let is_old =
                before.is_none_or(|before| item.deleted.is_some_and(|deleted| deleted < before));
            if is_old && owner.is_of_agent(&item, &scope)? {
                items.push((item, metadata));
            }
        }
        let total = items
            .iter()
            .map(|(item, metadata)| size(item, metadata))
            .sum();
        let mut dates: Vec<DateTime> = items.iter().filter_map(|(item, _)| item.deleted).collect();
        dates.sort();
        let mut described = vec![
            Row::new(RowKind::Count, tr!("Items"), items.len().to_string()),
            Row::new(RowKind::Size, tr!("Size"), format_size(total)),
        ];
        for (label, date) in [
            (tr!("Oldest"), dates.first()),
            (tr!("Newest"), dates.last()),
        ] {
            if let Some(date) = date {
                described.push(Row::new(
                    RowKind::Text,
                    label,
                    bande_fs::format_civil_date(*date),
                ));
            }
        }
        described.push(Row::new(
            RowKind::Loss,
            tr!("Trash"),
            tr!("This cannot be undone"),
        ));
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: trn!(
                "Delete {count} item in the Trash for good",
                "Delete {count} items in the Trash for good",
                count = items.len() as u64
            ),
            rows: described,
            references: Vec::new(),
            prepared: Erasing {
                items: items
                    .into_iter()
                    .map(|(item, metadata)| {
                        let path = item.path();
                        let identity = Identity::of(&metadata);
                        let file = owner
                            .references(&[Seen::new(path.clone(), metadata)])?
                            .pop();
                        Ok((path, identity, file.ok_or_else(no_file)?))
                    })
                    .collect::<Result<_, Refusal>>()?,
                scope,
            },
        })
    }

    fn perform(plan: Erasing, owner: &Files, job: &Job) -> Result<Done<()>, Refusal> {
        job.expect(Unit::Things, plan.items.len() as u64);
        for (path, identity, file) in &plan.items {
            if job.cancelled() {
                break;
            }
            job.still(&[Effect::Critical])?;
            let item = owner.trash.item_at(path);
            let same = std::fs::symlink_metadata(path)
                .is_ok_and(|metadata| Identity::of(&metadata) == *identity);
            let erased = match item.filter(|_| same) {
                Some(item) if owner.is_of_agent(&item, &plan.scope)? => {
                    erase(&item).map_err(|error| Refusal::failed(error.to_string()))
                }
                _ => Err(changed()),
            };
            if let Err(refusal) = erased {
                job.failed(file.token(), refusal);
            }
            job.advance(1);
        }
        Ok(Done::new(()))
    }
}

impl Files {
    /// Whether an agent that asks trashed `item` itself.
    pub fn is_of_agent(&self, item: &TrashItem, scope: &Scope) -> Result<bool, Refusal> {
        if scope.limits.agent().is_none() {
            return Ok(true);
        }
        let known = self.tokens.at(&item.path())?;
        Ok(known.is_some_and(|known| known.agent.as_deref() == scope.limits.agent()))
    }
}
