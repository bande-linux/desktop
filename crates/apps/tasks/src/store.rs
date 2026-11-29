use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use bande_dav::{Cached, Pending, RemoteCalendar, Trash, href_for, new_uid, read_or_set_aside};
use bande_l10n::tr;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::todo::{TaskObject, has_todo};

pub const LOCAL_ACCOUNT: &str = "local";
const ACCOUNTS_FILE: &str = "accounts.json";
const LISTS_DIR: &str = "lists";
const PROGRAM: &str = "bande-tasks";
const EXTENSION: &str = "ics";

/// The colours new lists take in turn.
pub const COLOURS: [&str; 6] = [
    "#3a7bd5", "#e0533d", "#2e9e5b", "#d98a1c", "#8e5bc9", "#c2477a",
];

/// Where Tasks keeps its accounts and the offline copy of every list.
pub fn data_dir() -> PathBuf {
    bande_xdg::data_home()
        .unwrap_or_else(std::env::temp_dir)
        .join(PROGRAM)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountKind {
    Local,
    CalDav {
        server: String,
        user: String,
        home: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub name: String,
    pub kind: AccountKind,
}

/// What a list's server does not have yet of the list itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Unsent {
    Make,
    Rename,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListInfo {
    pub id: String,
    pub account: String,
    pub url: Option<String>,
    pub name: String,
    pub colour: String,
    pub read_only: bool,
    pub ctag: Option<String>,
    pub sync_token: Option<String>,
    /// Others can read it.
    pub shared: bool,
    #[serde(default)]
    pub unsent: Option<Unsent>,
    /// Its server no longer has it, and it keeps tasks typed here that were not sent.
    #[serde(default)]
    pub gone: bool,
}

impl ListInfo {
    pub fn local(name: &str, colour: &str) -> Self {
        Self {
            id: new_uid(),
            account: LOCAL_ACCOUNT.to_owned(),
            url: None,
            name: name.to_owned(),
            colour: colour.to_owned(),
            read_only: false,
            ctag: None,
            sync_token: None,
            shared: false,
            unsent: None,
            gone: false,
        }
    }

    pub fn remote(account: &str, list: &RemoteCalendar, colour: &str) -> Self {
        Self {
            url: Some(list.url.clone()),
            account: account.to_owned(),
            name: list.name.clone(),
            colour: list.color.clone().unwrap_or_else(|| colour.to_owned()),
            read_only: list.read_only,
            shared: list.shared,
            ..Self::local("", colour)
        }
    }
}

/// One resource of a list's offline copy. One without a to-do keeps only its address and tag,
/// so that the sync knows it and Calendar keeps it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    pub href: String,
    pub etag: Option<String>,
    pub data: String,
    pub pending: Option<Pending>,
    #[serde(skip)]
    pub parsed: Option<TaskObject>,
}

impl Cached for Stored {
    fn fresh(href: String, etag: Option<String>, data: String, pending: Option<Pending>) -> Self {
        let data = match pending.is_none() && !has_todo(&data) {
            true => String::new(),
            false => data,
        };
        Self::new(href, etag, data, pending)
    }

    fn href(&self) -> &str {
        &self.href
    }

    fn data(&self) -> &str {
        &self.data
    }

    fn pending(&self) -> Option<Pending> {
        self.pending
    }

    fn set_etag(&mut self, etag: Option<String>) {
        self.etag = etag;
    }

    fn set_pending(&mut self, pending: Option<Pending>) {
        self.pending = pending;
    }
}

impl Stored {
    pub fn new(href: String, etag: Option<String>, data: String, pending: Option<Pending>) -> Self {
        let parsed = TaskObject::parse(&data);
        Self {
            href,
            etag,
            data,
            pending,
            parsed,
        }
    }

    pub fn shown(&self) -> Option<&TaskObject> {
        self.parsed
            .as_ref()
            .filter(|_| self.pending != Some(Pending::Delete))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskList {
    pub info: ListInfo,
    pub items: Vec<Stored>,
}

impl TaskList {
    pub fn new(info: ListInfo) -> Self {
        Self {
            info,
            items: Vec::new(),
        }
    }

    pub fn find(&self, uid: &str) -> Option<usize> {
        self.items
            .iter()
            .position(|stored| stored.shown().is_some_and(|task| task.todo.uid == uid))
    }

    /// What a sync needs: the pending data, and the address and tag of the rest.
    pub fn for_sync(&self) -> Self {
        Self {
            info: self.info.clone(),
            items: self
                .items
                .iter()
                .map(|stored| Stored {
                    href: stored.href.clone(),
                    etag: stored.etag.clone(),
                    data: match stored.pending {
                        Some(_) => stored.data.clone(),
                        None => String::new(),
                    },
                    pending: stored.pending,
                    parsed: None,
                })
                .collect(),
        }
    }

    /// Whether it holds tasks made or changed here that its server does not have.
    pub fn has_unsent_tasks(&self) -> bool {
        self.items
            .iter()
            .any(|stored| matches!(stored.pending, Some(Pending::Create | Pending::Update)))
    }

    /// Whether its server lacks something of it.
    pub fn has_pending(&self) -> bool {
        self.info.unsent.is_some() || self.items.iter().any(|stored| stored.pending.is_some())
    }
}

fn list_file(dir: &Path, id: &str) -> PathBuf {
    let name: String = id
        .chars()
        .map(
            |character| match character.is_ascii_alphanumeric() || character == '-' {
                true => character,
                false => '_',
            },
        )
        .collect();
    dir.join(LISTS_DIR).join(format!("{name}.json"))
}

fn list_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir.join(LISTS_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|it| it == "json"))
        .collect();
    files.sort();
    files
}

/// A task: its list and its place there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Found {
    pub list: usize,
    pub item: usize,
}

#[derive(Debug, Default)]
pub struct Library {
    dir: Option<PathBuf>,
    pub accounts: Vec<Account>,
    pub lists: Vec<TaskList>,
    pub trash: Trash,
    held: Option<BTreeSet<usize>>,
    revision: u64,
    unsaved: Option<String>,
}

impl Library {
    pub fn load(dir: PathBuf) -> Self {
        let accounts: Vec<Account> =
            read_or_set_aside(&dir.join(ACCOUNTS_FILE)).unwrap_or_default();
        let mut lists: Vec<TaskList> = list_files(&dir)
            .iter()
            .filter_map(|file| read_or_set_aside::<TaskList>(file))
            .filter(|list| accounts.iter().any(|it| it.id == list.info.account))
            .collect();
        for list in &mut lists {
            for stored in &mut list.items {
                stored.parsed = TaskObject::parse(&stored.data);
            }
        }
        let mut library = Self {
            trash: Trash::of(&dir),
            dir: Some(dir),
            accounts,
            lists,
            ..Self::default()
        };
        library.ensure_local();
        library.sort_lists();
        library
    }

    /// Reads everything again, after a change that was not saved.
    pub fn read_again(&mut self) {
        if let Some(dir) = self.dir.clone() {
            let revision = self.revision;
            *self = Self::load(dir);
            self.revision += revision + 1;
        }
    }

    /// Why a list could not be saved, if one could not since this was last asked.
    pub fn take_unsaved(&mut self) -> Option<String> {
        self.unsaved.take()
    }

    fn ensure_local(&mut self) {
        if !self.accounts.iter().any(|it| it.kind == AccountKind::Local) {
            self.accounts.insert(
                0,
                Account {
                    id: LOCAL_ACCOUNT.to_owned(),
                    name: String::new(),
                    kind: AccountKind::Local,
                },
            );
            self.save_accounts();
        }
        if self.lists.is_empty() {
            self.add_list(ListInfo::local("", COLOURS[0]));
        }
    }

    fn sort_lists(&mut self) {
        let accounts = &self.accounts;
        let place = |info: &ListInfo| accounts.iter().position(|it| it.id == info.account);
        self.lists.sort_by(|a, b| {
            (place(&a.info), a.info.name.to_lowercase())
                .cmp(&(place(&b.info), b.info.name.to_lowercase()))
        });
    }

    pub fn save_accounts(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let written = serde_json::to_string_pretty(&self.accounts)
            .map_err(std::io::Error::other)
            .and_then(|text| bande_xdg::replace_private_file(&dir.join(ACCOUNTS_FILE), &text));
        if let Err(error) = written {
            tracing::warn!("cannot save the accounts: {error}");
        }
    }

    /// Waits with writing lists until [`Library::write_held`], so that a change of many tasks
    /// writes each list once.
    pub fn hold(&mut self) {
        self.held.get_or_insert_with(BTreeSet::new);
    }

    /// Does `work` within a hold, writing at its end only when nobody held before.
    fn within_hold<R>(&mut self, work: impl FnOnce(&mut Self) -> R) -> R {
        let outer = self.held.is_some();
        self.hold();
        let done = work(self);
        if !outer {
            self.write_held();
        }
        done
    }

    /// Writes the lists changed since [`Library::hold`].
    pub fn write_held(&mut self) {
        for index in self.held.take().unwrap_or_default() {
            self.save(index);
        }
    }

    /// Counts the changes, for those who follow them.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn save(&mut self, index: usize) {
        self.revision += 1;
        if let Some(held) = &mut self.held {
            held.insert(index);
            return;
        }
        let (Some(dir), Some(list)) = (&self.dir, self.lists.get(index)) else {
            return;
        };
        let file = list_file(dir, &list.info.id);
        let written = serde_json::to_string(list)
            .map_err(std::io::Error::other)
            .and_then(|text| bande_xdg::replace_private_file(&file, &text));
        if let Err(error) = written {
            tracing::warn!("cannot save {}: {error}", file.display());
            self.unsaved = Some(error.to_string());
        }
    }

    pub fn add_list(&mut self, info: ListInfo) -> usize {
        let id = info.id.clone();
        self.lists.push(TaskList::new(info));
        self.save(self.lists.len() - 1);
        self.sort_lists();
        self.list_index(&id).unwrap_or(0)
    }

    pub fn add_account(&mut self, account: Account, lists: Vec<ListInfo>) {
        self.accounts.push(account);
        self.save_accounts();
        for info in lists {
            self.add_list(info);
        }
    }

    /// Takes the lists an account has on its server now, keeping what is known of those it had.
    pub fn update_account(&mut self, id: &str, kind: AccountKind, lists: Vec<ListInfo>) {
        let Some(account) = self.accounts.iter_mut().find(|account| account.id == id) else {
            return;
        };
        account.kind = kind;
        self.save_accounts();
        self.set_lists(id, lists);
    }

    /// Takes the lists the server of `account` has now: adds those that are new, follows those
    /// that changed there and forgets those that are gone, but for what was not sent yet: a list
    /// not made there yet stays, and one with unsent tasks stays as gone until they are moved
    /// or discarded. Returns whether a list was added or is on the server again, to sync it.
    pub fn set_lists(&mut self, account: &str, lists: Vec<ListInfo>) -> bool {
        if self.account(account).is_none() {
            return false;
        }
        for index in (0..self.lists.len()).rev() {
            let info = &self.lists[index].info;
            if info.account == account
                && info.unsent != Some(Unsent::Make)
                && !info.gone
                && !lists.iter().any(|found| found.url == info.url)
            {
                self.lists[index].info.gone = true;
                self.save(index);
            }
        }
        let mut added = false;
        for info in lists {
            let known = self
                .lists
                .iter()
                .position(|list| list.info.account == account && list.info.url == info.url);
            match known {
                Some(index) => {
                    let kept = &mut self.lists[index].info;
                    let made = kept.unsent == Some(Unsent::Make);
                    if made {
                        kept.unsent = Some(Unsent::Rename);
                    }
                    let back = std::mem::take(&mut kept.gone);
                    if back {
                        (kept.ctag, kept.sync_token) = (None, None);
                        added = true;
                    }
                    let changed = made
                        || back
                        || (kept.read_only, kept.shared) != (info.read_only, info.shared)
                        || (kept.unsent.is_none()
                            && (kept.name != info.name || kept.colour != info.colour));
                    if changed {
                        (kept.read_only, kept.shared) = (info.read_only, info.shared);
                        if kept.unsent.is_none() {
                            (kept.name, kept.colour) = (info.name, info.colour);
                        }
                        self.save(index);
                    }
                }
                None => {
                    self.add_list(info);
                    added = true;
                }
            }
        }
        self.forget_gone();
        self.sort_lists();
        added
    }

    fn forget_gone(&mut self) {
        for index in (0..self.lists.len()).rev() {
            let list = &self.lists[index];
            if list.info.gone && !list.has_unsent_tasks() {
                self.remove_list(index);
            }
        }
    }

    pub fn remove_list(&mut self, index: usize) {
        if index >= self.lists.len() {
            return;
        }
        let list = self.lists.remove(index);
        self.revision += 1;
        if let Some(dir) = &self.dir
            && let Err(error) = std::fs::remove_file(list_file(dir, &list.info.id))
        {
            tracing::warn!("cannot remove {}: {error}", list.info.name);
        }
        if let Err(error) = self.trash.forget_collection(&list.info.id) {
            tracing::warn!("cannot forget what was removed: {error}");
        }
        if self.lists.is_empty() {
            self.ensure_local();
        }
    }

    pub fn remove_account(&mut self, id: &str) {
        if id == LOCAL_ACCOUNT {
            return;
        }
        while let Some(index) = self.lists.iter().position(|list| list.info.account == id) {
            self.remove_list(index);
        }
        self.accounts.retain(|account| account.id != id);
        self.save_accounts();
    }

    /// Renames and colours a list, as a change to send for a list on a server.
    pub fn rename_list(&mut self, index: usize, name: &str, colour: &str) {
        if let Some(list) = self.lists.get_mut(index) {
            (list.info.name, list.info.colour) = (name.to_owned(), colour.to_owned());
            if list.info.url.is_some() {
                list.info.unsent.get_or_insert(Unsent::Rename);
            }
            self.save(index);
        }
    }

    pub fn account(&self, id: &str) -> Option<&Account> {
        self.accounts.iter().find(|account| account.id == id)
    }

    pub fn list_index(&self, id: &str) -> Option<usize> {
        self.lists.iter().position(|list| list.info.id == id)
    }

    pub fn task(&self, found: Found) -> Option<&TaskObject> {
        self.lists.get(found.list)?.items.get(found.item)?.shown()
    }

    pub fn find(&self, list: &str, uid: &str) -> Option<Found> {
        let list = self.list_index(list)?;
        let item = self.lists[list].find(uid)?;
        Some(Found { list, item })
    }

    /// Every task that is shown, with where it is.
    pub fn tasks(&self) -> impl Iterator<Item = (Found, &TaskObject)> {
        self.lists.iter().enumerate().flat_map(|(list, kept)| {
            kept.items
                .iter()
                .enumerate()
                .filter_map(move |(item, stored)| Some((Found { list, item }, stored.shown()?)))
        })
    }

    /// The tasks in `list` that are part of `uid`, and theirs, the nearest first.
    pub fn subtasks(&self, list: usize, uid: &str) -> Vec<Found> {
        let mut found = Vec::new();
        let mut parents = vec![uid.to_owned()];
        while let Some(parent) = parents.pop() {
            for (at, task) in self.tasks().filter(|(at, _)| at.list == list) {
                if task.todo.parent.as_deref() == Some(parent.as_str())
                    && task.todo.uid != uid
                    && !found.contains(&at)
                {
                    found.push(at);
                    parents.push(task.todo.uid.clone());
                }
            }
        }
        found
    }

    fn local(&self, list: usize) -> bool {
        self.lists
            .get(list)
            .is_some_and(|list| list.info.account == LOCAL_ACCOUNT)
    }

    /// Stores `task` in `list`, replacing the one with its UID, as a change to send for a list
    /// on a server. Returns where it is, or nothing where it cannot be written.
    pub fn put(&mut self, list: usize, task: TaskObject) -> Option<usize> {
        let local = self.local(list);
        let target = self.lists.get_mut(list)?;
        if target.info.read_only {
            return None;
        }
        let data = task.to_ics(Timestamp::now());
        let href = href_for(target.info.url.as_deref(), &task.todo.uid, EXTENSION);
        let at = target.find(&task.todo.uid).or_else(|| {
            target
                .items
                .iter()
                .position(|stored| stored.href == href && stored.pending == Some(Pending::Delete))
        });
        let index = match at {
            Some(index) => {
                let stored = target.items.get_mut(index)?;
                if stored.parsed.as_ref().is_some_and(|it| it.read_only) {
                    return None;
                }
                stored.pending = match (local, stored.pending) {
                    (true, _) => None,
                    (false, Some(Pending::Create)) => Some(Pending::Create),
                    (false, _) => Some(Pending::Update),
                };
                stored.data = data;
                stored.parsed = Some(task);
                index
            }
            None => {
                target.items.push(Stored {
                    href,
                    etag: None,
                    data,
                    pending: (!local).then_some(Pending::Create),
                    parsed: Some(task),
                });
                target.items.len() - 1
            }
        };
        self.save(list);
        Some(index)
    }

    fn removable(&self, found: Found) -> bool {
        self.lists.get(found.list).is_some_and(|list| {
            !list.info.read_only
                && list
                    .items
                    .get(found.item)
                    .is_some_and(|stored| stored.parsed.as_ref().is_none_or(|it| !it.read_only))
        })
    }

    fn remove(&mut self, found: Found) -> bool {
        if !self.removable(found) {
            return false;
        }
        let local = self.local(found.list);
        let Some(target) = self.lists.get_mut(found.list) else {
            return false;
        };
        let local = local || target.info.gone;
        let Some(stored) = target.items.get_mut(found.item) else {
            return false;
        };
        match (local, stored.pending) {
            (true, _) | (false, Some(Pending::Create)) => {
                target.items.remove(found.item);
            }
            (false, _) => stored.pending = Some(Pending::Delete),
        }
        self.save(found.list);
        true
    }

    /// Removes the tasks at `found` and keeps them in the trash, each list written once.
    pub fn trash(&mut self, found: &[Found]) -> std::io::Result<()> {
        let mut last_first = found.to_vec();
        last_first.sort_by_key(|at| (at.list, std::cmp::Reverse(at.item)));
        last_first.dedup();
        if !last_first.iter().all(|at| self.removable(*at)) {
            return Err(std::io::Error::other(tr!(
                "A task in it belongs to an event or to a list that cannot be changed here."
            )));
        }
        let removed: Vec<(&str, &str, &str)> = last_first
            .iter()
            .filter_map(|at| {
                let list = self.lists.get(at.list)?;
                let stored = list.items.get(at.item)?;
                Some((
                    list.info.id.as_str(),
                    stored.href.as_str(),
                    stored.data.as_str(),
                ))
            })
            .collect();
        self.trash.keep(&removed)?;
        self.within_hold(|library| {
            for at in &last_first {
                library.remove(*at);
            }
        });
        Ok(())
    }

    /// Moves the task at `found` to `list`; returns where it is now.
    pub fn move_task(&mut self, found: Found, list: usize) -> Option<Found> {
        let task = self.task(found)?.clone();
        if found.list == list {
            return Some(found);
        }
        if task.read_only || self.lists.get(found.list)?.info.read_only {
            return None;
        }
        let uid = task.todo.uid.clone();
        let to = self.lists.get(list)?.info.id.clone();
        let moved =
            self.within_hold(|library| library.put(list, task).is_some() && library.remove(found));
        match moved {
            true => self.find(&to, &uid),
            false => None,
        }
    }

    /// Puts a removed task back at its own address, so other clients see it return.
    pub fn restore(&mut self, list: usize, href: &str, data: String) -> Option<usize> {
        let local = self.local(list);
        let target = self.lists.get_mut(list)?;
        if target.info.read_only {
            return None;
        }
        let index = match target.items.iter().position(|stored| stored.href == href) {
            Some(index) => {
                let stored = &mut target.items[index];
                stored.pending = match (local, stored.pending) {
                    (true, _) => None,
                    (false, Some(Pending::Create)) => Some(Pending::Create),
                    (false, _) => Some(Pending::Update),
                };
                stored.parsed = TaskObject::parse(&data);
                stored.data = data;
                index
            }
            None => {
                let pending = (!local).then_some(Pending::Create);
                let stored = Stored::new(href.to_owned(), None, data, pending);
                target.items.push(stored);
                target.items.len() - 1
            }
        };
        self.save(list);
        Some(index)
    }
}
