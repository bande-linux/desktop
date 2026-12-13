use std::io::{self, Read, Write};
use std::sync::Arc;

use bande_sync::{
    Backend, Capabilities, Condition, Disk, Fault, Here, Listed, Meta, OWN, Result, Staged, Stamp,
    There, Version,
};

use super::tree::{Content, Entry, File, Trashed};
use super::world::{SERVER, Shared, World};

pub struct SimDisk {
    pub shared: Arc<Shared>,
    pub actor: usize,
}

pub struct SimBackend {
    pub shared: Arc<Shared>,
    pub actor: usize,
}

fn here(world: &World, actor: usize, entry: Entry) -> Here {
    match entry {
        Entry::Folder => Here::Folder,
        Entry::Other => Here::Other,
        Entry::File(inode) => match world.disks[actor].files.get(&inode) {
            Some(file) => Here::File {
                stamp: Stamp {
                    inode,
                    size: file.content.len() as u64,
                    modified: file.modified,
                    changed: file.changed,
                },
                exec: file.exec,
            },
            None => Here::Other,
        },
    }
}

struct SimRead<'a> {
    disk: &'a SimDisk,
    inode: u64,
    at: usize,
    first: bool,
}

impl Read for SimRead<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let content = self.disk.step(|world| {
            world.interfere_with_read(self.disk.actor, self.inode, 60);
            world.disks[self.disk.actor]
                .files
                .get(&self.inode)
                .map(|file| file.content.clone())
        });
        let Some(content) = content else {
            return Err(io::ErrorKind::NotFound.into());
        };
        if self.at >= content.len() {
            self.disk.step(|world| {
                let again = world.twice.take().is_some_and(|inode| inode == self.inode);
                if again {
                    world.write_again(self.disk.actor, self.inode);
                } else {
                    world.interfere_with_read(self.disk.actor, self.inode, 200);
                }
            });
            return Ok(0);
        }
        let rest = &content[self.at..];
        let part = if std::mem::take(&mut self.first) {
            rest.len().div_ceil(2)
        } else {
            rest.len()
        };
        let part = part.min(buffer.len());
        buffer[..part].copy_from_slice(&rest[..part]);
        self.at += part;
        Ok(part)
    }
}

struct SimStaged<'a> {
    disk: &'a SimDisk,
    path: String,
    bytes: Vec<u8>,
}

impl Write for SimStaged<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(bytes);
        let content: Content = self.bytes.as_slice().into();
        let actor = self.disk.actor;
        let full = self.disk.step(|world| {
            world.disk_full(actor)?;
            if let Some(inode) = world.disks[actor].inode(&self.path) {
                world.disk_changes(actor, &[&self.path]);
                world.inode_changed(actor, inode, Some(content));
            }
            Ok::<(), Fault>(())
        });
        match full {
            Ok(()) => Ok(bytes.len()),
            Err(_) => Err(io::ErrorKind::StorageFull.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Staged for SimStaged<'_> {
    fn finish(self: Box<Self>) -> Result<()> {
        self.disk.flush(&self.path)
    }
}

impl SimDisk {
    fn step<T>(&self, act: impl FnOnce(&mut World) -> T) -> T {
        self.shared.step(self.actor, act)
    }

    fn reader(&self, inode: Option<u64>) -> Result<Box<dyn Read + '_>> {
        Ok(Box::new(SimRead {
            disk: self,
            inode: inode.ok_or(Fault::Missing)?,
            at: 0,
            first: true,
        }))
    }
}

impl Disk for SimDisk {
    type Trashed = u64;

    fn now(&self) -> i64 {
        self.shared.with(|world| world.clock(self.actor))
    }

    fn uptime(&self) -> i64 {
        self.shared.with(|world| world.time)
    }

    fn open(&self) -> Result<u64> {
        self.step(|world| {
            if world.faults.gone[self.actor] {
                return Err(Fault::Missing);
            }
            Ok(if world.faults.other_root[self.actor] {
                2
            } else {
                1
            })
        })
    }

    fn exchanges(&self) -> bool {
        self.shared.with(|world| world.exchanges)
    }

    fn list(&self, folder: &str) -> Result<Listed> {
        self.step(|world| {
            world.may_read(self.actor, folder)?;
            if world.faults.other_root[self.actor] {
                return match folder {
                    "" => Ok(Listed::default()),
                    _ => Err(Fault::Missing),
                };
            }
            match world.disks[self.actor].entry(folder) {
                Some(Entry::Folder) => {}
                Some(Entry::Other) => return Err(Fault::Changed),
                _ => return Err(Fault::Missing),
            }
            if world.faults.on && !folder.is_empty() && world.random.chance(20) {
                return Err(Fault::Denied);
            }
            let mut items = world.disks[self.actor]
                .children(folder)
                .into_iter()
                .map(|(name, entry)| (name, here(world, self.actor, entry)))
                .collect::<Vec<_>>();
            if let Some(missed) = world.misses(self.actor, folder, items.len()) {
                items.remove(missed);
            }
            Ok(Listed {
                items,
                unnameable: Vec::new(),
            })
        })
    }

    fn look(&self, path: &str) -> Result<Option<Here>> {
        self.step(|world| {
            world.may_reach(self.actor, path)?;
            world.write_twice(self.actor, path);
            let tree = &world.disks[self.actor];
            Ok(tree.entry(path).map(|entry| here(world, self.actor, entry)))
        })
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read + '_>> {
        let inode = self.step(|world| {
            world.may_read(self.actor, path)?;
            if world.faults.other_root[self.actor] {
                return Ok(None);
            }
            Ok::<_, Fault>(world.disks[self.actor].inode(path))
        })?;
        self.reader(inode)
    }

    fn create(&self, path: &str) -> Result<Box<dyn Staged + '_>> {
        self.step(|world| {
            world.may_reach(self.actor, path)?;
            world.disk_full(self.actor)?;
            world.engine_changes(self.actor, &[path], "create");
            world.disks[self.actor].need_parent(path)?;
            if world.disks[self.actor].entry(path).is_some() {
                return Err(Fault::Exists);
            }
            let inode = world.new_file(self.actor, Arc::from(&b""[..]));
            if let Some(file) = world.disks[self.actor].files.get_mut(&inode) {
                file.placed = false;
            }
            world.disks[self.actor].add(path, Entry::File(inode))
        })?;
        Ok(Box::new(SimStaged {
            disk: self,
            path: path.to_owned(),
            bytes: Vec::new(),
        }))
    }

    fn dress(
        &self,
        path: &str,
        like: Option<&str>,
        modified: i64,
        exec: Option<bool>,
    ) -> Result<()> {
        self.step(|world| {
            let tree = &mut world.disks[self.actor];
            let like = like.and_then(|like| tree.file(like)).map(|file| file.exec);
            let inode = tree.inode(path).ok_or(Fault::Missing)?;
            let file = tree.files.get_mut(&inode).ok_or(Fault::Missing)?;
            file.modified = modified;
            if let Some(exec) = exec.or(like) {
                file.exec = exec;
            }
            world.inode_changed(self.actor, inode, None);
            Ok(())
        })
    }

    fn exchange(&self, one: &str, other: &str) -> Result<()> {
        self.step(|world| {
            world.may_reach(self.actor, other)?;
            world.disk_exchange(self.actor, one, other)
        })
    }

    fn rename(&self, from: &str, to: &str) -> Result<()> {
        self.step(|world| {
            world.may_reach(self.actor, from)?;
            world.may_reach(self.actor, to)?;
            world.disk_rename(self.actor, from, to)
        })
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.step(|world| world.disk_remove(self.actor, path))
    }

    fn remove_folder(&self, path: &str) -> Result<()> {
        self.step(|world| {
            world.may_reach(self.actor, path)?;
            world.engine_changes(self.actor, &[path], "remove folder");
            if world.steady(self.actor, SERVER, path) == Some(&Entry::Folder) {
                world.violate(format!(
                    "{} removed folder {path} here, which is there",
                    self.actor
                ));
            }
            let tree = &mut world.disks[self.actor];
            if tree.entry(path) != Some(Entry::Folder) {
                return Err(Fault::Missing);
            }
            if !tree.children(path).is_empty() {
                return Err(Fault::NotEmpty);
            }
            tree.take_out(path);
            Ok(())
        })
    }

    fn make_folder(&self, path: &str) -> Result<()> {
        self.step(|world| {
            world.may_reach(self.actor, path)?;
            world.engine_changes(self.actor, &[path], "make folder");
            world.disks[self.actor].add(path, Entry::Folder)
        })
    }

    fn flush(&self, path: &str) -> Result<()> {
        self.step(|world| {
            world.may_read(self.actor, path)?;
            world.disk_flush(self.actor, path)
        })
    }

    fn flush_files(&self, paths: &[&str]) -> Result<()> {
        paths.iter().try_for_each(|path| {
            self.flush(path)?;
            self.flush(super::tree::parent(path))
        })
    }

    fn written_to(&self, path: &str) -> Result<Option<bool>> {
        self.step(|world| {
            world.may_read(self.actor, path)?;
            let file = world.disks[self.actor].file(path).ok_or(Fault::Missing)?;
            Ok(world.leases.then_some(file.writers > 0))
        })
    }

    fn trash(&self, path: &str) -> Result<u64> {
        self.step(|world| {
            world.may_reach(self.actor, path)?;
            let staged = world.disks[self.actor].children(OWN).len() > 1;
            if !staged && world.is_steady(self.actor, SERVER, path) {
                world.violate(format!(
                    "{} removed {path} here, which is there",
                    self.actor
                ));
            }
            world.engine_changes(self.actor, &[path], "trash");
            let items = world.disks[self.actor].take_out(path);
            if items.is_empty() {
                return Err(Fault::Missing);
            }
            let token = world.number();
            let trashed = Trashed {
                token,
                path: path.to_owned(),
                items,
            };
            if let Some(inode) = trashed.inode() {
                world.inode_changed(self.actor, inode, None);
            }
            world.disks[self.actor].trash.push(trashed);
            Ok(token)
        })
    }

    fn last_trashed(&self, path: &str) -> Result<Option<u64>> {
        self.step(|world| {
            let tree = &world.disks[self.actor];
            let last = tree.trash.iter().rposition(|item| item.path == path);
            Ok(last.map(|last| tree.trash[last].token))
        })
    }

    fn trashed_written_to(&self, trashed: &u64) -> Result<Option<bool>> {
        self.step(|world| {
            let inode = world.trashed(self.actor, *trashed)?;
            let file = world.disks[self.actor].files.get(&inode);
            let writers = file.ok_or(Fault::Missing)?.writers;
            Ok(world.leases.then_some(writers > 0))
        })
    }

    fn read_trashed<'a>(&'a self, trashed: &'a u64) -> Result<Box<dyn Read + 'a>> {
        let inode = self.step(|world| world.trashed(self.actor, *trashed))?;
        self.reader(Some(inode))
    }

    fn restore(&self, trashed: &u64, to: &str) -> Result<()> {
        self.step(|world| {
            world.may_reach(self.actor, to)?;
            world.engine_changes(self.actor, &[to], "restore");
            let tree = &mut world.disks[self.actor];
            let at = tree
                .trash
                .iter()
                .position(|item| item.token == *trashed)
                .ok_or(Fault::Missing)?;
            tree.need_parent(to)?;
            if tree.entry(to).is_some() {
                return Err(Fault::Exists);
            }
            let item = tree.trash.remove(at);
            for (path, entry) in &item.items {
                let path = format!("{to}{}", &path[item.path.len()..]);
                tree.names.insert(path, *entry);
            }
            if let Some(inode) = item.inode() {
                world.inode_changed(self.actor, inode, None);
            }
            Ok(())
        })
    }
}

fn version(world: &World, file: &File) -> Version {
    Version {
        size: file.content.len() as u64,
        modified: file.modified,
        tag: world.kind.tags.then(|| file.tag.to_string()),
        exec: world.kind.capabilities.exec.then_some(file.exec),
        id: world.kind.ids.then(|| file.id.to_string()),
    }
}

fn there(world: &World, entry: Entry) -> There {
    match entry {
        Entry::Folder => There::Folder,
        Entry::Other => There::Other,
        Entry::File(inode) => match world.server.files.get(&inode) {
            Some(file) => There::File(version(world, file)),
            None => There::Other,
        },
    }
}

impl SimBackend {
    fn ask<T>(
        &self,
        what: impl Fn() -> String,
        act: impl FnOnce(&mut World) -> Result<T>,
    ) -> Result<T> {
        self.shared
            .step(self.actor, |world| world.asked(self.actor, &what, act))
    }
}

impl Backend for SimBackend {
    fn capabilities(&self) -> Capabilities {
        self.shared.with(|world| world.kind.capabilities)
    }

    fn now(&self) -> Result<i64> {
        self.ask(|| "now".to_owned(), |world| Ok(world.clock(SERVER)))
    }

    fn list(&self, folder: &str) -> Result<Vec<(String, There)>> {
        self.ask(
            || format!("list {folder:?}"),
            |world| {
                if world.faults.server_hidden {
                    world.saw_hidden[self.actor] = true;
                    return match folder {
                        "" => Ok(Vec::new()),
                        _ => Err(Fault::Missing),
                    };
                }
                world.may_read(SERVER, folder)?;
                if world.server.entry(folder) != Some(Entry::Folder) {
                    return Err(Fault::Missing);
                }
                if world.faults.on && !folder.is_empty() && world.random.chance(20) {
                    return Err(Fault::Denied);
                }
                world.write_twice_there(folder);
                let mut items = world
                    .server
                    .children(folder)
                    .into_iter()
                    .map(|(name, entry)| (name, there(world, entry)))
                    .collect::<Vec<_>>();
                if let Some(missed) = world.misses(self.actor, folder, items.len()) {
                    items.remove(missed);
                }
                Ok(items)
            },
        )
    }

    fn stat(&self, path: &str) -> Result<Option<There>> {
        self.ask(
            || format!("stat {path}"),
            |world| {
                if world.faults.server_hidden {
                    return Ok(None);
                }
                world.may_reach(SERVER, path)?;
                Ok(world.server.entry(path).map(|entry| there(world, entry)))
            },
        )
    }

    fn read(&self, path: &str, sink: &mut dyn Write) -> Result<Version> {
        let (inode, before, start) = self.ask(
            || format!("read {path}"),
            |world| {
                if world.faults.server_hidden {
                    return Err(Fault::Missing);
                }
                world.may_read(SERVER, path)?;
                let inode = world.server.inode(path).ok_or(Fault::Missing)?;
                let file = &world.server.files[&inode];
                let start = file.content[..file.content.len() / 2].to_vec();
                Ok((inode, version(world, file), start))
            },
        )?;
        let (content, after) = self.ask(
            || format!("read on {path}"),
            |world| {
                let file = world.server.files.get(&inode).ok_or(Fault::Changed)?;
                let read = (file.content.clone(), version(world, file));
                if world.twice_there.as_deref() == Some(path) {
                    world.twice_there = None;
                    world.someone_writes(SERVER, path);
                } else {
                    world.interfere(SERVER, &[path], 200);
                }
                Ok(read)
            },
        )?;
        if before != after {
            return Err(Fault::Changed);
        }
        sink.write_all(&start)?;
        sink.write_all(&content[start.len()..])?;
        Ok(after)
    }

    fn write(
        &self,
        path: &str,
        source: &mut dyn Read,
        meta: Meta,
        condition: Condition<'_>,
    ) -> Result<Option<Version>> {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        if bytes.len() as u64 != meta.size {
            return Err(Fault::Changed);
        }
        let content: Content = bytes.into();
        let tag = match condition {
            Condition::New => None,
            Condition::Known(version) => version.tag.as_ref().and_then(|tag| tag.parse().ok()),
        };
        if matches!(condition, Condition::Known(_)) && tag.is_none() {
            return Err(Fault::Changed);
        }
        let late = self.shared.step(self.actor, |world| {
            world.kind.capabilities.conditions
                && world.put_later(
                    self.actor,
                    path,
                    content.clone(),
                    tag,
                    meta.modified,
                    meta.exec,
                )
        });
        if late {
            return Err(Fault::Away);
        }
        let begun = self.ask(
            || format!("put {path}"),
            |world| world.put_begins(self.actor, path, &content, tag, meta.modified, meta.exec),
        );
        if let Err(fault) = begun {
            self.shared.with(|world| world.put_over(self.actor));
            return Err(fault);
        }
        let ended = self.ask(
            || format!("put on {path}"),
            |world| {
                let inode = world.put_ends(path, content.clone(), tag, meta.modified, meta.exec)?;
                let file = &world.server.files[&inode];
                Ok(world.kind.answers.then(|| version(world, file)))
            },
        );
        self.shared.with(|world| world.put_over(self.actor));
        ended
    }

    fn rename(&self, from: &str, to: &str, replace: bool) -> Result<()> {
        let late = self.shared.step(self.actor, |world| {
            world.rename_later(self.actor, from, to, replace)
                || !replace && world.rename_half(from, to)
        });
        if late {
            return Err(Fault::Away);
        }
        self.ask(
            || format!("rename {from} {to}"),
            |world| world.server_rename(self.actor, from, to, replace),
        )
    }

    fn link(&self, from: &str, to: &str) -> Result<()> {
        self.ask(
            || format!("link {from} {to}"),
            |world| world.server_link(self.actor, from, to),
        )
    }

    fn remove(&self, path: &str) -> Result<()> {
        self.ask(
            || format!("remove {path}"),
            |world| world.server_remove(path),
        )
    }

    fn remove_folder(&self, path: &str) -> Result<()> {
        self.ask(
            || format!("remove folder {path}"),
            |world| {
                if world.steady(self.actor, self.actor, path) == Some(&Entry::Folder) {
                    world.violate(format!(
                        "{} removed folder {path} there, which is here",
                        self.actor
                    ));
                }
                world.server_remove_folder(path)
            },
        )
    }

    fn make_folder(&self, path: &str) -> Result<()> {
        self.ask(
            || format!("make folder {path}"),
            |world| world.server_make_folder(path),
        )
    }

    fn holds(&self, name: &str) -> bool {
        self.shared.with(|world| {
            world
                .kind
                .refuses
                .is_none_or(|refused| !name.contains(refused))
        })
    }
}
