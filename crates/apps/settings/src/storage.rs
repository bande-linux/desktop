use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};

use bande_fs::{Trash, tally};
use bande_l10n::text;

use bande_settings_panes::PaneId;

use crate::failure::pane_failed;
use crate::follow::{Update, Updates, spawn};

const LARGE_FILES: usize = 8;
const APP_FOLDERS: [&str; 3] = ["/usr", "/opt", "/var/lib/flatpak"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Apps,
    Documents,
    Trash,
    System,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Storage {
    pub capacity: u64,
    pub available: u64,
    pub categories: Option<Vec<(Category, u64)>>,
    pub largest: Vec<(PathBuf, u64)>,
    pub trash_items: usize,
}

impl Storage {
    pub fn used(&self) -> u64 {
        self.capacity.saturating_sub(self.available)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCommand {
    Measure,
    EmptyTrash,
}

pub(crate) fn disk(root: &Path) -> (u64, u64) {
    rustix::fs::statvfs(root).map_or((0, 0), |stats| {
        (
            stats.f_blocks * stats.f_frsize,
            stats.f_bavail * stats.f_frsize,
        )
    })
}

pub fn categorize(used: u64, apps: u64, documents: u64, trash: u64) -> Vec<(Category, u64)> {
    let system = used.saturating_sub(apps + documents + trash);
    [
        (Category::Apps, apps),
        (Category::Documents, documents),
        (Category::Trash, trash),
        (Category::System, system),
    ]
    .into_iter()
    .filter(|(_, bytes)| *bytes > 0)
    .collect()
}

fn measure(home: &Path, trash: &Trash, updates: &Updates) {
    let (capacity, available) = disk(home);
    let trash_items = trash.items().len();
    let mut storage = Storage {
        capacity,
        available,
        categories: None,
        largest: Vec::new(),
        trash_items,
    };
    if !updates.send(Update::Storage(storage.clone())) {
        return;
    }
    let trash_root = trash.home().root().to_path_buf();
    let trash_bytes = tally(&trash_root, &[], 0).bytes;
    let documents = tally(home, &[&trash_root], LARGE_FILES);
    let apps: u64 = APP_FOLDERS
        .iter()
        .map(|folder| tally(Path::new(folder), &[], 0).bytes)
        .sum();
    storage.categories = Some(categorize(
        storage.used(),
        apps,
        documents.bytes,
        trash_bytes,
    ));
    storage.largest = documents.largest;
    updates.send(Update::Storage(storage));
}

pub fn follow_storage(updates: Updates) -> Sender<StorageCommand> {
    let (sender, receiver) = mpsc::channel();
    spawn("storage", move || {
        let (Some(home), Some(trash)) = (std::env::home_dir(), Trash::for_user()) else {
            return;
        };
        while let Ok(first) = receiver.recv() {
            let mut commands = vec![first];
            commands.extend(receiver.try_iter());
            if commands.contains(&StorageCommand::EmptyTrash)
                && let Err(error) = trash.empty()
            {
                updates.send(pane_failed(
                    PaneId::Storage,
                    text!("Couldn’t empty the Trash."),
                    error,
                ));
            }
            measure(&home, &trash, &updates);
        }
    });
    sender
}
