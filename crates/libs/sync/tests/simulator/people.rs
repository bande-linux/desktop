use std::sync::Arc;

use super::tree::{Content, Entry, parent, within};
use super::world::{SERVER, Status, World};

const NAMES: [&str; 14] = [
    "a",
    "b",
    "c",
    "d",
    "Notes.txt",
    "notes.txt",
    "x:y",
    "sub",
    "deep",
    "r.odt",
    "s.odt",
    "t",
    "u.db",
    "v",
];

impl World {
    fn in_view(&mut self, place: usize) -> Vec<(String, Entry)> {
        self.tree(place)
            .names
            .iter()
            .filter(|(path, _)| !bande_sync_own(path))
            .map(|(path, entry)| (path.clone(), *entry))
            .collect()
    }

    pub fn someone_writes(&mut self, place: usize, path: &str) {
        self.aim = Some(path.to_owned());
        self.write_over(place);
        self.aim = None;
    }

    pub fn someone_is_at(&mut self, place: usize, path: &str) {
        if bande_sync_own(path) || place == SERVER && self.faults.server_hidden {
            return;
        }
        self.aim = Some(path.to_owned());
        match self.random.below(10) {
            0 => self.write_over(place),
            1 => self.save(place),
            2 | 8 | 9 => self.begin_writing(place),
            3 => self.remove(place, true),
            4 => self.rename(place, true),
            5 => self.change_kind(place),
            6 => self.touch(place),
            _ => self.create(place),
        }
        self.aim = None;
    }

    fn some_file(&mut self, place: usize) -> Option<(String, u64)> {
        if let Some(aim) = self.aim.clone() {
            let inode = self.tree(place).inode(&aim)?;
            return Some((self.tree(place).real(&aim), inode));
        }
        let files = self
            .in_view(place)
            .into_iter()
            .filter_map(|(path, entry)| match entry {
                Entry::File(inode) => Some((path, inode)),
                _ => None,
            })
            .collect::<Vec<_>>();
        self.random.pick(&files).cloned()
    }

    fn some_folder(&mut self, place: usize) -> String {
        if let Some(aim) = self.aim.clone() {
            return match self.tree(place).entry(&aim) {
                Some(_) => self.tree(place).real(&aim),
                None => String::new(),
            };
        }
        let mut folders = vec![String::new(), String::new()];
        folders.extend(
            self.in_view(place)
                .into_iter()
                .filter(|(_, entry)| *entry == Entry::Folder)
                .map(|(path, _)| path),
        );
        self.random.pick(&folders).cloned().unwrap_or_default()
    }

    fn some_name(&mut self, place: usize) -> String {
        if let Some(aim) = self.aim.clone() {
            return if self.tree(place).entry(&aim).is_none() {
                self.tree(place).real(&aim)
            } else {
                format!("{aim}/{}", self.random.below(9))
            };
        }
        let folder = self.some_folder(place);
        let mut name = self.random.pick(&NAMES).copied().unwrap_or("a").to_owned();
        if self.random.chance(3000) {
            name = format!("f{}", self.random.below(40));
        }
        if folder.is_empty() {
            name
        } else {
            format!("{folder}/{name}")
        }
    }

    fn person_at(&mut self, place: usize, paths: &[&str], what: &str) -> bool {
        if place == SERVER && paths.iter().any(|path| self.is_put_to(path)) {
            return false;
        }
        let shown = paths
            .iter()
            .map(|path| self.shown(place, path))
            .collect::<Vec<_>>();
        self.note(|| format!("person at {place}: {what} {paths:?} {shown:?}"));
        self.disturbs(place, paths);
        if place != SERVER {
            self.disk_changes(place, paths);
        }
        true
    }

    fn touched(&mut self, place: usize, inode: u64, content: Option<Content>) {
        if place != SERVER {
            self.inode_changed(place, inode, content);
            return;
        }
        let time = self.server_time();
        let tag = self.number();
        let step = self.numbers.steps;
        if let Some(file) = self.server.files.get_mut(&inode)
            && let Some(content) = content
        {
            file.content = content;
            file.modified = time;
            file.tag = tag;
            file.step = step;
            file.by_engine = false;
        }
    }

    fn create(&mut self, place: usize) {
        let path = self.some_name(place);
        if self.tree(place).entry(&path).is_some() || self.tree(place).need_parent(&path).is_err() {
            return;
        }
        if !self.person_at(place, &[&path], "create") {
            return;
        }
        let content = self.new_content();
        self.name_made(&path);
        let inode = self.new_file(place, content);
        let added = self.tree(place).add(&path, Entry::File(inode));
        debug_assert!(added.is_ok());
    }

    fn write_over(&mut self, place: usize) {
        let Some((path, inode)) = self.some_file(place) else {
            return;
        };
        if !self.person_at(place, &[&path], "write over") {
            return;
        }
        let old = self.tree(place).files[&inode].content.clone();
        self.free(&old);
        self.name_made(&path);
        self.same_length = self.aim.as_ref().map(|_| old.len());
        let content = self.new_content();
        self.touched(place, inode, Some(content));
    }

    fn save(&mut self, place: usize) {
        let Some((path, _)) = self.some_file(place) else {
            return;
        };
        if !self.person_at(place, &[&path], "save") {
            return;
        }
        let Some(old) = self
            .tree(place)
            .file(&path)
            .map(|file| file.content.clone())
        else {
            return;
        };
        self.free(&old);
        self.name_made(&path);
        if let Some(inode) = self.tree(place).inode(&path)
            && let Some(file) = self.tree(place).files.get_mut(&inode)
        {
            file.orphaned_by_person = true;
        }
        let content = self.new_content();
        let inode = self.new_file(place, content);
        self.tree(place).names.insert(path, Entry::File(inode));
        self.tree(place).sweep();
    }

    fn begin_writing(&mut self, place: usize) {
        if place == SERVER && self.kind.capabilities.conditions {
            return;
        }
        let Some((path, inode)) = self.some_file(place) else {
            return;
        };
        let file = &self.tree(place).files[&inode];
        if file.writers > 0 {
            return;
        }
        let old = file.content.clone();
        if !self.person_at(place, &[&path], "begin writing") {
            return;
        }
        if place != SERVER && self.random.chance(5000) {
            self.free(&old);
            self.name_made(&path);
            let shown = self.random.below(old.len() + 1);
            self.inode_changed(place, inode, Some(old[..shown].into()));
        }
        if let Some(file) = self.tree(place).files.get_mut(&inode) {
            file.writers = 1;
        }
    }

    pub fn end_writing(&mut self, place: usize) {
        let mut writing = self
            .tree(place)
            .files
            .iter()
            .filter(|(_, file)| file.writers > 0)
            .map(|(inode, _)| *inode)
            .collect::<Vec<_>>();
        writing.sort_unstable();
        let Some(inode) = self.random.pick(&writing).copied() else {
            return;
        };
        let path = self
            .tree(place)
            .names
            .iter()
            .find(|(_, entry)| **entry == Entry::File(inode))
            .map(|(path, _)| path.clone());
        let kept = place == SERVER && path.as_deref().is_some_and(bande_sync_own);
        let shown = path.clone().unwrap_or_default();
        if !self.person_at(place, &[&shown], "end writing") {
            return;
        }
        self.name_made(&shown);
        let gone = !self.tree(place).alive().any(|alive| alive == inode);
        let in_trash = self
            .tree(place)
            .trash
            .iter()
            .any(|trashed| trashed.inodes().any(|known| known == inode));
        let old = self.tree(place).files[&inode].content.clone();
        self.free(&old);
        let content = self.new_content();
        if gone {
            self.free(&content);
        } else if let Some(known) = self.known.get_mut(&content) {
            if in_trash {
                known.status = Status::Removed;
            } else if kept {
                known.status = Status::Unseen;
            }
        }
        self.touched(place, inode, Some(content));
        if let Some(file) = self.tree(place).files.get_mut(&inode) {
            file.writers = 0;
            if place != SERVER && gone && !file.orphaned_by_person {
                self.violate(format!("a file was removed while it was written ({inode})"));
            }
        }
        self.tree(place).sweep();
    }

    fn remove(&mut self, place: usize, whole_folder: bool) {
        let path = if whole_folder {
            self.some_folder(place)
        } else {
            self.some_file(place)
                .map(|(path, _)| path)
                .unwrap_or_default()
        };
        if path.is_empty() {
            return;
        }
        if !self.person_at(place, &[&path], "remove") {
            return;
        }
        let taken = self.tree(place).take_out(&path);
        self.lost_by_person(place, &taken);
    }

    fn lost_by_person(&mut self, place: usize, taken: &[(String, Entry)]) {
        for (path, entry) in taken {
            if let Entry::File(inode) = entry
                && let Some(file) = self.tree(place).files.get_mut(inode)
            {
                file.orphaned_by_person = true;
                let content = file.content.clone();
                self.person_removed(path, &content);
            }
        }
        self.tree(place).sweep();
    }

    fn rename(&mut self, place: usize, folder: bool) {
        let from = if folder {
            self.some_folder(place)
        } else {
            self.some_file(place)
                .map(|(path, _)| path)
                .unwrap_or_default()
        };
        if from.is_empty() {
            return;
        }
        let to = if self.random.chance(1000) {
            let name = super::tree::name(&from);
            let swapped = if name.chars().any(char::is_uppercase) {
                name.to_lowercase()
            } else {
                name.to_uppercase()
            };
            match parent(&from) {
                "" => swapped,
                above => format!("{above}/{swapped}"),
            }
        } else {
            self.some_name(place)
        };
        if to == from || within(&to.to_lowercase(), &from.to_lowercase()) {
            return;
        }
        let same = self.tree(place).ignores_case && to.to_lowercase() == from.to_lowercase();
        if self.tree(place).need_parent(&to).is_err()
            || !same && self.tree(place).entry(&to).is_some()
        {
            return;
        }
        if !self.person_at(place, &[&from, &to], "rename") {
            return;
        }
        let moved = self
            .tree(place)
            .names
            .keys()
            .filter(|path| **path == from || within(path, &from))
            .map(|path| format!("{to}{}", &path[from.len()..]))
            .collect::<Vec<_>>();
        for path in moved {
            self.name_made(&path);
        }
        let inode = self.tree(place).inode(&from);
        let renamed = self.tree(place).rename(&from, &to);
        debug_assert!(renamed.is_ok());
        if place != SERVER
            && let Some(inode) = inode
        {
            self.inode_changed(place, inode, None);
        }
    }

    fn make_folder(&mut self, place: usize) {
        let path = self.some_name(place);
        if path.matches('/').count() > 3
            || self.tree(place).entry(&path).is_some()
            || self.tree(place).need_parent(&path).is_err()
            || !self.person_at(place, &[&path], "make folder")
        {
            return;
        }
        let added = self.tree(place).add(&path, Entry::Folder);
        debug_assert!(added.is_ok());
    }

    fn change_kind(&mut self, place: usize) {
        let file = self.random.chance(5000);
        let path = if file {
            self.some_file(place)
                .map(|(path, _)| path)
                .unwrap_or_default()
        } else {
            self.some_folder(place)
        };
        if path.is_empty() || !self.person_at(place, &[&path], "change kind") {
            return;
        }
        let taken = self.tree(place).take_out(&path);
        self.lost_by_person(place, &taken);
        if file {
            let added = self.tree(place).add(&path, Entry::Folder);
            debug_assert!(added.is_ok());
            if self.random.chance(5000) {
                let inner = format!("{path}/in");
                let content = self.new_content();
                self.name_made(&inner);
                let inode = self.new_file(place, content);
                let added = self.tree(place).add(&inner, Entry::File(inode));
                debug_assert!(added.is_ok());
            }
        } else {
            let content = self.new_content();
            self.name_made(&path);
            let inode = self.new_file(place, content);
            let added = self.tree(place).add(&path, Entry::File(inode));
            debug_assert!(added.is_ok());
        }
    }

    fn copy(&mut self, place: usize) {
        let Some((_, inode)) = self.some_file(place) else {
            return;
        };
        let to = self.some_name(place);
        if self.tree(place).entry(&to).is_some()
            || self.tree(place).need_parent(&to).is_err()
            || !self.person_at(place, &[&to], "copy to")
        {
            return;
        }
        let content = self.tree(place).files[&inode].content.clone();
        self.name_made(&to);
        let copy = self.new_file(place, content);
        let added = self.tree(place).add(&to, Entry::File(copy));
        debug_assert!(added.is_ok());
    }

    fn touch(&mut self, place: usize) {
        let Some((path, inode)) = self.some_file(place) else {
            return;
        };
        if !self.person_at(place, &[&path], "touch") {
            return;
        }
        let content = self.tree(place).files[&inode].content.clone();
        self.name_made(&path);
        let exec = self.random.chance(3000);
        self.touched(place, inode, Some(content));
        if let Some(file) = self.tree(place).files.get_mut(&inode) {
            file.exec ^= exec;
            file.flushed &= place == SERVER;
        }
    }

    fn hide(&mut self, place: usize) {
        let path = if self.random.chance(6000) {
            self.some_folder(place)
        } else {
            self.some_file(place)
                .map(|(path, _)| path)
                .unwrap_or_default()
        };
        if place == SERVER || path.is_empty() || !self.tree(place).hidden.is_empty() {
            return;
        }
        self.person_at(place, &[&path], "hide behind a link");
        let taken = self.tree(place).take_out(&path);
        self.tree(place).hidden.push((path.clone(), taken));
        let added = self.tree(place).add(&path, Entry::Other);
        debug_assert!(added.is_ok());
    }

    pub fn show(&mut self, place: usize) {
        let Some((path, items)) = self.tree(place).hidden.last().cloned() else {
            return;
        };
        let replaced = self
            .tree(place)
            .names
            .iter()
            .find_map(|(known, entry)| (*entry == Entry::Other).then(|| known.clone()));
        let at = replaced.unwrap_or_else(|| path.clone());
        self.person_at(place, &[&at], "show again");
        self.tree(place).hidden.pop();
        if self.tree(place).entry(&at) == Some(Entry::Other) {
            self.tree(place).take_out(&at);
        }
        if self.tree(place).entry(&at).is_some() || self.tree(place).need_parent(&at).is_err() {
            self.lost_by_person(place, &items);
            return;
        }
        for (known, entry) in items {
            let to = format!("{at}{}", &known[path.len()..]);
            self.name_made(&to);
            self.tree(place).names.insert(to, entry);
        }
    }

    fn lock_away(&mut self, place: usize) {
        if !self.unreadable[place].is_empty() {
            return self.unreadable[place].clear();
        }
        let path = if self.random.chance(6000) {
            self.some_folder(place)
        } else {
            self.some_file(place)
                .map(|(path, _)| path)
                .unwrap_or_default()
        };
        if !path.is_empty() {
            self.note(|| format!("{path} at {place} is unreadable"));
            self.unreadable[place].insert(path);
        }
    }

    pub fn close_database(&mut self, place: usize) {
        for (_, entry) in self.tree(place).take_out("u.db-wal") {
            if let Entry::File(inode) = entry
                && let Some(file) = self.tree(place).files.get_mut(&inode)
            {
                file.orphaned_by_person = true;
                let content = file.content.clone();
                self.free(&content);
            }
        }
        self.tree(place).sweep();
    }

    fn database(&mut self, place: usize) {
        let journal = "u.db-wal";
        if self.tree(place).entry(journal).is_some() {
            if self.person_at(place, &[journal], "close database") {
                self.close_database(place);
            }
        } else if self.tree(place).inode("u.db").is_some()
            && place != SERVER
            && self.person_at(place, &[journal], "open database")
        {
            let content = self.new_content();
            self.free(&content);
            let inode = self.new_file(place, content);
            let added = self.tree(place).add(journal, Entry::File(inode));
            debug_assert!(added.is_ok());
        }
    }

    pub fn someone_does_something(&mut self) {
        let place = [0, 0, 1, 1, SERVER][self.random.below(5)];
        if place == SERVER && (self.faults.server_hidden) {
            return;
        }
        match self.random.below(100) {
            0..=24 => self.create(place),
            25..=39 => self.write_over(place),
            40..=49 => self.save(place),
            50..=54 => self.begin_writing(place),
            55..=59 => self.end_writing(place),
            60..=67 => self.remove(place, false),
            68..=70 => self.remove(place, true),
            71..=77 => self.rename(place, false),
            78..=81 => self.rename(place, true),
            82..=87 => self.make_folder(place),
            88..=89 => self.change_kind(place),
            90..=91 => self.copy(place),
            92..=94 => self.touch(place),
            95 => self.hide(place),
            96..=97 => {
                if place != SERVER {
                    self.show(place);
                }
            }
            98 if self.random.chance(5000) => self.database(place),
            98 => self.lock_away(place),
            _ => {
                if self.kind.tags && self.random.chance(5000) {
                    self.note(|| "all tags change".to_owned());
                    let mut inodes = self.server.files.keys().copied().collect::<Vec<_>>();
                    inodes.sort_unstable();
                    for inode in inodes {
                        let tag = self.number();
                        if let Some(file) = self.server.files.get_mut(&inode) {
                            file.tag = tag;
                        }
                    }
                }
            }
        }
    }

    pub fn restore_backup(&mut self, place: usize, backup: &super::tree::Tree) {
        if place == SERVER && self.faults.server_hidden {
            return;
        }
        self.note(|| format!("a backup is restored at {place}"));
        self.numbers.restores += 1;
        self.unreadable[place].clear();
        self.disturbs(place, &[""]);
        let mut before = self.in_view(place);
        for (_, items) in self.tree(place).hidden.clone() {
            before.extend(items);
        }
        let mut back = backup.clone();
        if place != SERVER {
            self.disk_changes(place, &[""]);
            back.trash = self.disks[place].trash.clone();
            back.hidden = Vec::new();
            for (inode, file) in &self.disks[place].files {
                back.files.entry(*inode).or_insert_with(|| file.clone());
            }
            back.names
                .retain(|path, _| !bande_sync_own(path) || !path.contains('/'));
            for (path, entry) in &self.disks[place].names {
                if bande_sync_own(path) {
                    back.names.insert(path.clone(), *entry);
                }
            }
        }
        back.names.retain(|_, entry| *entry != Entry::Other);
        let current = self.tree(place).clone();
        let mut replaced = Vec::new();
        for (path, entry) in &before {
            let Entry::File(inode) = entry else { continue };
            let file = current.files[inode].clone();
            let content = file.content.clone();
            match back.file(path) {
                Some(older) if older.content == content => {}
                Some(older) => {
                    let known_everywhere = !self.forgetful
                        && self
                            .known
                            .get(&older.content)
                            .is_some_and(|known| known.seen_by == [true; 2]);
                    let told = older.modified < file.modified || known_everywhere;
                    replaced.push((path.clone(), content, told));
                }
                None => replaced.push((path.clone(), content, true)),
            }
        }
        let names = back.names.keys().cloned().collect::<Vec<_>>();
        let mut renumbered = std::collections::HashMap::new();
        for entry in back.names.values_mut() {
            if let Entry::File(inode) = entry {
                let file = back.files[inode].clone();
                let unchanged = current
                    .files
                    .get(inode)
                    .is_some_and(|now| now.content == file.content && now.tag == file.tag);
                if !unchanged {
                    let fresh = *renumbered.entry(*inode).or_insert_with(|| {
                        self.next += 1;
                        self.next
                    });
                    let mut file = file;
                    file.tag = fresh;
                    file.id = fresh;
                    file.writers = 0;
                    if place != SERVER {
                        file.changed = self.time + self.skew[place];
                    }
                    file.step = self.numbers.steps;
                    back.files.insert(fresh, file);
                    *entry = Entry::File(fresh);
                }
            }
        }
        for file in back.files.values_mut() {
            file.flushed = true;
            file.writers = 0;
            file.orphaned_by_person = true;
        }
        *self.tree(place) = back;
        self.tree(place).sweep();
        for path in names {
            self.name_made(&path);
        }
        for (path, content, told) in replaced {
            if told {
                self.person_removed(&path, &content);
            } else {
                self.free(&content);
            }
        }
        let contents = self.known.keys().cloned().collect::<Vec<_>>();
        for content in contents {
            if !self.exists(&content) {
                self.free(&content);
            } else if current.holds(&content) && !self.tree(place).holds(&content) {
                self.person_removed("", &content);
            }
        }
    }

    pub fn put_back(&mut self, path: &str, place: usize) {
        let content = self
            .tree(place)
            .file(path)
            .map(|file| Arc::clone(&file.content));
        if let Some(content) = content {
            self.person_removed(path, &content);
        }
    }
}

pub fn bande_sync_own(path: &str) -> bool {
    path == bande_sync::OWN || within(path, bande_sync::OWN)
}
