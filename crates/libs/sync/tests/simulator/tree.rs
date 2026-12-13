use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use bande_sync::{Fault, Result};

pub type Content = Arc<[u8]>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry {
    Folder,
    File(u64),
    Other,
}

#[derive(Debug, Clone)]
pub struct File {
    pub content: Content,
    pub modified: i64,
    pub changed: i64,
    pub exec: bool,
    pub tag: u64,
    pub id: u64,
    pub step: u64,
    pub writers: usize,
    pub flushed: bool,
    pub placed: bool,
    pub by_engine: bool,
    pub orphaned_by_person: bool,
}

#[derive(Debug, Clone)]
pub struct Trashed {
    pub token: u64,
    pub path: String,
    pub items: Vec<(String, Entry)>,
}

impl Trashed {
    pub fn inode(&self) -> Option<u64> {
        match self.items.first() {
            Some((_, Entry::File(inode))) => Some(*inode),
            _ => None,
        }
    }

    pub fn inodes(&self) -> impl Iterator<Item = u64> + '_ {
        self.items.iter().filter_map(|(_, entry)| match entry {
            Entry::File(inode) => Some(*inode),
            _ => None,
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tree {
    pub names: BTreeMap<String, Entry>,
    pub files: HashMap<u64, File>,
    pub trash: Vec<Trashed>,
    pub hidden: Vec<(String, Vec<(String, Entry)>)>,
    pub ignores_case: bool,
}

pub fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

pub fn name(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, name)| name)
}

pub fn within(path: &str, folder: &str) -> bool {
    folder.is_empty()
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/'))
}

impl Tree {
    pub fn real(&self, path: &str) -> String {
        if !self.ignores_case || self.names.contains_key(path) {
            return path.to_owned();
        }
        let lower = path.to_lowercase();
        if let Some(known) = self
            .names
            .keys()
            .find(|known| known.to_lowercase() == lower)
        {
            return known.clone();
        }
        let above = parent(path);
        if above.is_empty() {
            return path.to_owned();
        }
        format!("{}/{}", self.real(above), name(path))
    }

    pub fn entry(&self, path: &str) -> Option<Entry> {
        if path.is_empty() {
            return Some(Entry::Folder);
        }
        self.names.get(&self.real(path)).copied()
    }

    pub fn file(&self, path: &str) -> Option<&File> {
        match self.entry(path) {
            Some(Entry::File(inode)) => self.files.get(&inode),
            _ => None,
        }
    }

    pub fn inode(&self, path: &str) -> Option<u64> {
        match self.entry(path) {
            Some(Entry::File(inode)) => Some(inode),
            _ => None,
        }
    }

    pub fn children(&self, folder: &str) -> Vec<(String, Entry)> {
        let folder = self.real(folder);
        self.names
            .iter()
            .filter(|(path, _)| parent(path) == folder)
            .map(|(path, entry)| (name(path).to_owned(), *entry))
            .collect()
    }

    pub fn need_parent(&self, path: &str) -> Result<()> {
        match self.entry(parent(path)) {
            Some(Entry::Folder) => Ok(()),
            Some(Entry::Other) => Err(Fault::Changed),
            _ => Err(Fault::Missing),
        }
    }

    pub fn add(&mut self, path: &str, entry: Entry) -> Result<()> {
        self.need_parent(path)?;
        if self.entry(path).is_some() {
            return Err(Fault::Exists);
        }
        let path = self.real(path);
        self.names.insert(path, entry);
        Ok(())
    }

    fn subtree(&self, path: &str) -> Vec<(String, Entry)> {
        self.names
            .iter()
            .filter(|(known, _)| known.as_str() == path || within(known, path))
            .map(|(path, entry)| (path.clone(), *entry))
            .collect()
    }

    pub fn take_out(&mut self, path: &str) -> Vec<(String, Entry)> {
        let path = self.real(path);
        let taken = self.subtree(&path);
        for (path, _) in &taken {
            self.names.remove(path);
        }
        taken
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        if self.entry(from).is_none() {
            return Err(Fault::Missing);
        }
        self.need_parent(to)?;
        let from = self.real(from);
        let same_file = self.ignores_case && from.to_lowercase() == to.to_lowercase();
        if self.entry(to).is_some() && !(same_file && from != to) {
            return Err(Fault::Exists);
        }
        if within(&to.to_lowercase(), &from.to_lowercase()) {
            return Err(Fault::Other(std::io::ErrorKind::InvalidInput.into()));
        }
        let to = format!(
            "{}{}",
            match parent(to) {
                "" => String::new(),
                above => format!("{}/", self.real(above)),
            },
            name(to)
        );
        for (path, entry) in self.take_out(&from) {
            let path = format!("{to}{}", &path[from.len()..]);
            self.names.insert(path, entry);
        }
        Ok(())
    }

    pub fn alive(&self) -> impl Iterator<Item = u64> + '_ {
        let named = self.names.values().filter_map(|entry| match entry {
            Entry::File(inode) => Some(*inode),
            _ => None,
        });
        let hidden = self
            .hidden
            .iter()
            .flat_map(|(_, items)| items)
            .filter_map(|(_, entry)| match entry {
                Entry::File(inode) => Some(*inode),
                _ => None,
            });
        named
            .chain(hidden)
            .chain(self.trash.iter().flat_map(Trashed::inodes))
    }

    pub fn holds(&self, content: &Content) -> bool {
        let on_its_way = format!("{}/new", bande_sync::OWN);
        let named = self
            .names
            .iter()
            .filter(|(path, _)| !within(path, &on_its_way))
            .map(|(_, entry)| entry);
        let hidden = self
            .hidden
            .iter()
            .flat_map(|(_, items)| items)
            .map(|(_, entry)| entry);
        let trashed = self.trash.iter().flat_map(Trashed::inodes);
        named
            .chain(hidden)
            .filter_map(|entry| match entry {
                Entry::File(inode) => Some(*inode),
                _ => None,
            })
            .chain(trashed)
            .any(|inode| {
                self.files
                    .get(&inode)
                    .is_some_and(|file| file.placed && file.content == *content)
            })
    }

    pub fn sweep(&mut self) {
        let alive = self.alive().collect::<std::collections::HashSet<_>>();
        self.files
            .retain(|inode, file| file.writers > 0 || alive.contains(inode));
    }
}
