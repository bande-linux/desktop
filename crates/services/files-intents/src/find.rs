use std::collections::{HashMap, HashSet};
use std::fs::Metadata;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use bande_fs::{hidden_names, is_hidden, natural_order};
use bande_intents::{Found, IN_SET, Limits, Ref, Refusal};
use bande_search::{FUZZY, IndexProxyBlocking, Query, fold};

use crate::intents::{File, Find, Order};
use crate::look::{digest, kind, last_used};
use crate::reach::Scope;
use crate::store::{DOMAIN, Files};
use crate::tokens::Seen;

const KEPT: usize = IN_SET + 1;
const ROOM: usize = 4 * KEPT;

struct Candidate {
    path: PathBuf,
    name: String,
    metadata: Metadata,
    follows: bool,
}

impl Candidate {
    fn modified(&self) -> Option<SystemTime> {
        self.metadata.modified().ok()
    }
}

struct Filter<'a> {
    asked: &'a Find,
    name: Option<Query>,
    used: HashMap<PathBuf, u64>,
}

impl Filter<'_> {
    fn takes(&self, candidate: &Candidate) -> bool {
        let asked = self.asked;
        let after = |bound: &Option<jiff::Zoned>| {
            bound.as_ref().is_none_or(|bound| {
                candidate
                    .modified()
                    .is_some_and(|modified| modified >= SystemTime::from(bound.timestamp()))
            })
        };
        let before = asked.modified_before.as_ref().is_none_or(|bound| {
            candidate
                .modified()
                .is_some_and(|modified| modified < SystemTime::from(bound.timestamp()))
        });
        let used = asked.used_after.as_ref().is_none_or(|bound| {
            self.used_at(candidate).is_some_and(|used| {
                i64::try_from(used).is_ok_and(|it| it >= bound.timestamp().as_second())
            })
        });
        let large = asked.larger_than.is_none_or(|bound| {
            candidate.metadata.is_file()
                && i64::try_from(candidate.metadata.len()).is_ok_and(|size| size > bound)
        });
        let of_kind = asked
            .kind
            .is_none_or(|wanted| kind(&candidate.metadata, &candidate.name) == wanted);
        let named = self
            .name
            .as_ref()
            .is_none_or(|query| matches(query, &candidate.name));
        named && after(&asked.modified_after) && before && used && large && of_kind
    }

    fn used_at(&self, candidate: &Candidate) -> Option<u64> {
        self.used.get(&candidate.path).copied()
    }

    fn sort(&self, found: &mut [Candidate]) {
        match self.asked.order.unwrap_or(Order::Name) {
            Order::Name => found.sort_by(|a, b| natural_order(&a.name, &b.name)),
            Order::Modified => found.sort_by_key(|it| std::cmp::Reverse(it.modified())),
            Order::Used => found.sort_by_key(|it| std::cmp::Reverse(self.used_at(it))),
            Order::Size => found.sort_by_key(|it| {
                std::cmp::Reverse(match it.metadata.is_file() {
                    true => it.metadata.len(),
                    false => 0,
                })
            }),
        }
    }
}

/// Whether the words of `query` are in `name`.
pub fn matches(query: &Query, name: &str) -> bool {
    query.score(&fold(name)).is_some_and(|score| score > FUZZY)
}

struct Collected<'a> {
    filter: &'a Filter<'a>,
    found: Vec<Candidate>,
    keeps_all: bool,
    words: Option<Query>,
}

impl Collected<'_> {
    fn add(&mut self, candidate: Candidate) {
        let worded = self
            .words
            .as_ref()
            .is_none_or(|query| matches(query, &candidate.name));
        if !worded || !self.filter.takes(&candidate) {
            return;
        }
        self.found.push(candidate);
        if self.found.len() >= ROOM && !self.keeps_all {
            self.filter.sort(&mut self.found);
            self.found.truncate(KEPT);
        }
    }
}

fn walk(folder: &Path, recursive: bool, collected: &mut Collected<'_>) {
    let Ok(top) = std::fs::metadata(folder) else {
        return;
    };
    let mut pending = vec![folder.to_path_buf()];
    while let Some(folder) = pending.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::debug!("cannot list {}: {error}", folder.display());
                continue;
            }
        };
        let listed_hidden = hidden_names(&folder);
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_hidden(&name) || listed_hidden.contains(&name) {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if recursive && metadata.is_dir() && metadata.dev() == top.dev() {
                pending.push(path.clone());
            }
            collected.add(Candidate {
                path,
                name,
                metadata,
                follows: true,
            });
        }
    }
}

pub fn listed_hidden(path: &Path, root: &Path) -> bool {
    path.ancestors()
        .take_while(|ancestor| *ancestor != root)
        .any(|ancestor| match (ancestor.parent(), ancestor.file_name()) {
            (Some(folder), Some(name)) => hidden_names(folder).contains(&*name.to_string_lossy()),
            _ => false,
        })
}

fn only_duplicates(found: Vec<Candidate>) -> Vec<Candidate> {
    let mut sizes: HashMap<u64, usize> = HashMap::new();
    for candidate in &found {
        if candidate.metadata.is_file() && candidate.metadata.len() > 0 {
            *sizes.entry(candidate.metadata.len()).or_default() += 1;
        }
    }
    let mut digests: HashMap<String, HashSet<(u64, u64)>> = HashMap::new();
    let digested: Vec<(Candidate, Option<String>)> = found
        .into_iter()
        .filter(|candidate| {
            candidate.metadata.is_file()
                && sizes
                    .get(&candidate.metadata.len())
                    .is_some_and(|count| *count > 1)
        })
        .map(|candidate| {
            let digest = digest(&candidate.path)
                .inspect_err(|error| tracing::debug!("cannot read a file to compare: {error}"))
                .ok()
                .flatten();
            if let Some(digest) = &digest {
                let itself = (candidate.metadata.dev(), candidate.metadata.ino());
                digests.entry(digest.clone()).or_default().insert(itself);
            }
            (candidate, digest)
        })
        .collect();
    digested
        .into_iter()
        .filter(|(_, digest)| {
            digest
                .as_ref()
                .and_then(|digest| digests.get(digest))
                .is_some_and(|same| same.len() > 1)
        })
        .map(|(candidate, _)| candidate)
        .collect()
}

impl Files {
    fn indexed(&self, text: &str, folder: &Path) -> Result<Vec<PathBuf>, Refusal> {
        let within = folder.to_string_lossy();
        let found = IndexProxyBlocking::new(&self.connection)?.find(
            text,
            &within,
            u32::try_from(KEPT).unwrap_or(u32::MAX),
        )?;
        Ok(found
            .into_iter()
            .filter(|found| found.kind == "file" || found.kind == "folder")
            .filter(|found| found.score > FUZZY)
            .map(|found| PathBuf::from(found.target))
            .filter(|path| path.starts_with(folder))
            .collect())
    }

    /// The folders to look in: `within`, else those the caller may reach, else the home folder.
    pub fn roots(
        &self,
        within: Option<&Ref<File>>,
        scope: &Scope,
    ) -> Result<Vec<PathBuf>, Refusal> {
        if let Some(within) = within {
            let folder = self.reach(within, scope)?;
            return match folder.at.metadata.is_dir() && folder.trashed.is_none() {
                true => Ok(vec![folder.at.path]),
                false => Err(Refusal::conflict(bande_l10n::tr!("This is not a folder"))),
            };
        }
        Ok(match self.containers(scope)? {
            None => vec![self.home.clone()],
            Some(containers) => containers.into_iter().map(|it| it.path).collect(),
        })
    }

    fn collect(
        &self,
        asked: &Find,
        scope: &Scope,
        collected: &mut Collected<'_>,
    ) -> Result<(), Refusal> {
        if asked.trash == Some(true) {
            for (item, metadata) in self.in_trash(scope)? {
                if self.is_of_agent(&item, scope)? {
                    collected.add(Candidate {
                        path: item.path(),
                        name: item.name(),
                        metadata,
                        follows: false,
                    });
                }
            }
            return Ok(());
        }
        let duplicates = asked.duplicates == Some(true);
        let recursive = asked
            .recursive
            .unwrap_or(asked.name.is_some() || asked.text.is_some() || duplicates);
        for root in self.roots(asked.within.as_ref(), scope)? {
            let Some(text) = &asked.text else {
                walk(&root, recursive, collected);
                continue;
            };
            if !root.starts_with(&self.home) {
                collected.words = Query::new(&text.0);
                walk(&root, recursive, collected);
                collected.words = None;
                continue;
            }
            for path in self.indexed(&text.0, &root)? {
                let direct = path.parent() == Some(&root);
                if (recursive || direct)
                    && !listed_hidden(&path, &root)
                    && let Ok(metadata) = std::fs::symlink_metadata(&path)
                {
                    collected.add(Candidate {
                        name: path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        path,
                        metadata,
                        follows: true,
                    });
                }
            }
        }
        Ok(())
    }
}

impl bande_intents::Find<Files> for Find {
    type Thing = File;

    fn find(self, owner: &Files, limits: &Limits) -> Result<Found<File>, Refusal> {
        let scope = Scope::new(limits, DOMAIN);
        let duplicates = self.duplicates == Some(true);
        let sorts_by_use = self.order == Some(Order::Used) || self.used_after.is_some();
        let filter = Filter {
            name: self.name.as_ref().and_then(|name| Query::new(&name.0)),
            used: match sorts_by_use {
                true => last_used(),
                false => HashMap::new(),
            },
            asked: &self,
        };
        let mut collected = Collected {
            filter: &filter,
            found: Vec::new(),
            keeps_all: duplicates,
            words: None,
        };
        owner.collect(&self, &scope, &mut collected)?;
        let mut found = collected.found;
        if duplicates {
            found = only_duplicates(found);
        }
        filter.sort(&mut found);
        found.truncate(KEPT);
        let seen: Vec<Seen> = found
            .into_iter()
            .map(|candidate| Seen {
                path: candidate.path,
                metadata: Some(candidate.metadata),
                follows: candidate.follows,
            })
            .collect();
        Ok(Found {
            references: owner.references(&seen)?,
            matched_foreign: self.name.is_some() || self.text.is_some() || duplicates,
        })
    }
}
