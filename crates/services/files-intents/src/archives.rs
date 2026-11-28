use std::collections::HashSet;
use std::path::PathBuf;

use bande_fs::{MOST_SCANNED, Task, archive_path, list_archive, split_archive};
use bande_intents::{
    Describe, Done, Intent, Job, Limits, List, Perform, Plan, Ref, Refs, Refusal, Row, RowKind,
    Text, Thing, Unit, Wanted, Words,
};
use bande_l10n::{text, tr};
use rustix::fs::OFlags;

use crate::audience;
use crate::change::{cancelled, check, ended, outermost, rows, trashing, what};
use crate::intents::File;
use crate::opening::opened;
use crate::reach::{Reached, Scope, no_file, not_for_agents};
use crate::store::{Files, anyone};
use crate::transfer::{Doing, Frozen, Taken, changed, taken};

const DOMAIN: &str = "archives";
const MOST_READ: u64 = 100_000;
const MOST_NAMED: usize = 1000;

/// An archive, which is a file.
#[derive(Thing)]
#[thing(id = "archives.archive", title = text!("Archive"), view_of = ["files.file"])]
pub struct Archive {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<1024>,
    #[thing(find)]
    pub items: Option<i64>,
    #[thing(find)]
    pub size: Option<i64>,
    #[thing(find, foreign)]
    pub names: Option<List<Text<4096>, MOST_NAMED>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Format {
    Zip,
    TarGz,
    TarBz2,
    TarXz,
}

impl From<Format> for bande_fs::Format {
    fn from(format: Format) -> Self {
        match format {
            Format::Zip => Self::Zip,
            Format::TarGz => Self::TarGzip,
            Format::TarBz2 => Self::TarBzip2,
            Format::TarXz => Self::TarXz,
        }
    }
}

/// Get what is in an archive.
#[derive(Intent)]
#[intent(id = "archives.get", title = text!("Get Archive"), effects = [Read, ReadForeign])]
pub struct Get {
    pub archive: Ref<Archive>,
    pub properties: List<Text<64>, 8>,
}

/// Make an archive of files and folders.
#[derive(Intent)]
#[intent(id = "archives.create", title = text!("Compress"), effects = [Change, Send], undo)]
pub struct Create {
    pub files: Refs<File>,
    /// Without one, it is named after what is in it.
    pub name: Option<Text<255>>,
    pub format: Option<Format>,
    /// The folder to make it in; that of the first file when absent.
    pub within: Option<Ref<File>>,
}

/// Put what is in an archive in a new folder, without hidden items and application launchers.
#[derive(Intent)]
#[intent(id = "archives.extract", title = text!("Expand"), effects = [Change, Send], undo)]
pub struct Extract {
    pub archive: Ref<Archive>,
    /// The folder to make the new one in; that of the archive when absent.
    pub within: Option<Ref<File>>,
}

fn not_an_archive() -> Refusal {
    Refusal::conflict(tr!("This is not an archive"))
}

fn as_file(archive: &Ref<Archive>) -> Result<Ref<File>, Refusal> {
    Ref::parse(archive.as_str()).ok_or_else(no_file)
}

fn parts(reached: &Reached) -> Result<(bande_fs::Format, String), Refusal> {
    let name = PathBuf::from(reached.shown_name());
    split_archive(&name)
        .filter(|_| reached.at.metadata.is_file())
        .ok_or_else(not_an_archive)
}

impl Describe<Archive> for Files {
    fn describe(
        &self,
        archive: &Ref<Archive>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Archive, Refusal> {
        let reached = self.reach(&as_file(archive)?, &Scope::new(limits, DOMAIN))?;
        let (format, _) = parts(&reached)?;
        let mut names = Vec::new();
        let contents = match ["items", "size", "names"]
            .iter()
            .any(|name| wanted.has(name))
        {
            true => {
                let file = opened(&reached.at, OFlags::NONBLOCK)?;
                list_archive(file, format, MOST_READ, MOST_SCANNED, |name, _, _| {
                    if names.len() < MOST_NAMED {
                        names.push(Text::from(name));
                    }
                })
            }
            false => None,
        };
        let number = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
        Ok(Archive {
            reference: archive.clone(),
            title: reached.shown_name().into(),
            items: contents.map(|contents| number(contents.items)),
            size: contents.map(|contents| number(contents.bytes)),
            names: contents.map(|_| List(names)),
        })
    }
}

impl Files {
    fn beside(
        &self,
        within: Option<&Ref<File>>,
        file: &Reached,
        scope: &Scope,
    ) -> Result<Ref<File>, Refusal> {
        if let Some(within) = within {
            return Ok(within.clone());
        }
        if file.trashed.is_some() {
            return Err(no_file());
        }
        let parent = file.at.parent();
        let metadata = parent
            .symlink_metadata()
            .map_err(|error| Refusal::failed(error.to_string()))?;
        self.container(parent, scope)?;
        self.references(&[crate::tokens::Seen::new(parent.to_path_buf(), metadata)])?
            .pop()
            .ok_or_else(no_file)
    }

    fn still_there(&self, frozen: &Frozen, scope: &Scope) -> Result<Reached, Refusal> {
        let folder = self.folder(Some(&frozen.file), scope)?;
        match folder.at.identity() == frozen.identity {
            true => Ok(folder),
            false => Err(changed()),
        }
    }

    fn one(&self, file: &Ref<File>) -> Result<File, Refusal> {
        let wanted = Wanted::of(&["name", "size", "kind", "modified"]);
        self.file(&self.reach(file, &anyone())?, &wanted)
    }
}

/// An archive to make.
pub struct Packing {
    files: Vec<Frozen>,
    within: Frozen,
    name: String,
    scope: Scope,
}

impl Perform<Files> for Create {
    type Prepared = Packing;
    type Output = File;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Packing>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let subjects = outermost(owner.subjects(self.files, &scope)?);
        let first = subjects.first().ok_or_else(no_file)?;
        if subjects.iter().any(|subject| subject.trashed.is_some()) {
            return Err(no_file());
        }
        let mut names = HashSet::new();
        for subject in &subjects {
            if !names.insert(&subject.at.name) {
                return Err(taken(&subject.label(limits, DOMAIN)));
            }
        }
        let within = owner.beside(self.within.as_ref(), first, &scope)?;
        let within = owner.folder(Some(&within), &scope)?;
        let format = bande_fs::Format::from(self.format.unwrap_or(Format::Zip));
        let name = match self.name {
            Some(name)
                if split_archive(&PathBuf::from(&name.0)).is_some_and(|it| it.0 == format) =>
            {
                name.0
            }
            Some(name) => format!("{}{}", name.0, format.suffix()),
            None => {
                let sources: Vec<PathBuf> = subjects
                    .iter()
                    .map(|subject| subject.at.path.clone())
                    .collect();
                archive_path(&sources, &within.at.itself(), format)
                    .and_then(|path| Some(path.file_name()?.to_string_lossy().into_owned()))
                    .ok_or_else(no_file)?
            }
        };
        check(&name, "name")?;
        if limits.agent().is_some() && bande_fs::is_hidden(&name) {
            return Err(not_for_agents());
        }
        let mut described = rows(&subjects, &scope);
        described.push(Row::new(RowKind::Text, tr!("Archive"), name.as_str()));
        described.push(Row::new(
            RowKind::Path,
            tr!("In"),
            within.place(limits, DOMAIN),
        ));
        Ok(Plan {
            effects: vec![audience::of(&within.at.path)],
            summary: tr!(
                "Compress {things} to “{name}”",
                things = what(&subjects, &scope),
                name = name.as_str()
            ),
            rows: described,
            references: subjects
                .iter()
                .map(|subject| subject.file.to_string())
                .collect(),
            prepared: Packing {
                files: subjects.iter().map(Frozen::of).collect(),
                within: Frozen::of(&within),
                name,
                scope,
            },
        })
    }

    fn perform(plan: Packing, owner: &Files, job: &Job) -> Result<Done<File>, Refusal> {
        let within = owner.still_there(&plan.within, &plan.scope)?;
        let subjects = plan
            .files
            .iter()
            .map(|frozen| owner.same(frozen, &plan.scope))
            .collect::<Result<Vec<_>, _>>()?;
        job.still(&[audience::of(&within.at.path)])?;
        job.expect(Unit::Bytes, owner.bytes(&plan.files, &plan.scope));
        let task = Task::Compress {
            sources: subjects.iter().map(|subject| subject.at.held()).collect(),
            archive: within.at.inside(&plan.name),
        };
        let doing = Doing {
            scope: &plan.scope,
            job: Some(job),
            when_taken: Taken::KeepBoth,
        };
        let archive = owner
            .make(task, &within.at, &doing, Some(&trashing))
            .map_err(ended)?
            .ok_or_else(cancelled)?;
        Ok(Done {
            output: owner.one(&archive)?,
            undo: job.undo()?,
        })
    }
}

/// An archive to expand.
pub struct Unpacking {
    archive: Frozen,
    within: Frozen,
    name: String,
    scope: Scope,
}

impl Perform<Files> for Extract {
    type Prepared = Unpacking;
    type Output = File;

    fn prepare(self, owner: &Files, limits: &Limits) -> Result<Plan<Unpacking>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let archive = owner.reach(&as_file(&self.archive)?, &scope)?;
        let (_, stem) = parts(&archive)?;
        let within = owner.beside(self.within.as_ref(), &archive, &scope)?;
        let within = owner.folder(Some(&within), &scope)?;
        let name = match stem.trim_start_matches('.') {
            "" => tr!("Archive"),
            name => name.to_owned(),
        };
        let shown = archive.label(limits, DOMAIN);
        Ok(Plan {
            effects: vec![audience::of(&within.at.path)],
            summary: tr!("Expand “{name}”", name = shown),
            rows: vec![
                Row::new(RowKind::Path, tr!("Archive"), archive.place(limits, DOMAIN)),
                Row::new(RowKind::Path, tr!("In"), within.place(limits, DOMAIN)),
                Row::new(
                    RowKind::Text,
                    tr!("Left out"),
                    tr!("Hidden items and application launchers, and the right to run anything"),
                ),
            ],
            references: vec![archive.file.to_string()],
            prepared: Unpacking {
                archive: Frozen::of(&archive),
                within: Frozen::of(&within),
                name,
                scope,
            },
        })
    }

    fn perform(plan: Unpacking, owner: &Files, job: &Job) -> Result<Done<File>, Refusal> {
        let archive = owner.reach(&plan.archive.file, &plan.scope)?;
        if archive.at.identity() != plan.archive.identity {
            return Err(changed());
        }
        let (format, _) = parts(&archive)?;
        let within = owner.still_there(&plan.within, &plan.scope)?;
        job.still(&[audience::of(&within.at.path)])?;
        let task = Task::ExtractAs {
            archive: archive.at.itself(),
            format,
            folder: within.at.inside(&plan.name),
        };
        let doing = Doing {
            scope: &plan.scope,
            job: Some(job),
            when_taken: Taken::KeepBoth,
        };
        let folder = owner
            .make(task, &within.at, &doing, Some(&trashing))
            .map_err(ended)?
            .ok_or_else(cancelled)?;
        Ok(Done {
            output: owner.one(&folder)?,
            undo: job.undo()?,
        })
    }
}
