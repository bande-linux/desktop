use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const BLOCK: u64 = 512;

/// What is in a folder, with the largest files first.
#[derive(Debug, Default)]
pub struct Tally {
    pub bytes: u64,
    pub largest: Vec<(PathBuf, u64)>,
}

impl Tally {
    fn add(&mut self, most: usize, path: &Path, bytes: u64) {
        let at = self.largest.partition_point(|(_, known)| *known >= bytes);
        if at < most {
            self.largest.insert(at, (path.to_path_buf(), bytes));
            self.largest.truncate(most);
        }
    }
}

/// How much what is below `root` takes on its disk, without `skip`, and the `most` largest files.
pub fn tally(root: &Path, skip: &[&Path], most: usize) -> Tally {
    let mut tally = Tally::default();
    let Ok(top) = fs::metadata(root) else {
        return tally;
    };
    tally.bytes = measure(
        root,
        top.dev(),
        skip,
        0,
        &mut |path, _, bytes, is_folder| {
            if !is_folder {
                tally.add(most, path, bytes);
            }
        },
    );
    tally
}

/// The items at most `depth` folders below `root` that take the most, at most `most` of those
/// `listed` takes.
pub fn usage(
    root: &Path,
    depth: usize,
    most: usize,
    listed: impl Fn(&Path) -> bool,
) -> Vec<(PathBuf, u64)> {
    let mut tally = Tally::default();
    if let Ok(top) = fs::metadata(root) {
        measure(root, top.dev(), &[], 0, &mut |path, level, bytes, _| {
            if level <= depth && listed(path) {
                tally.add(most, path, bytes);
            }
        });
    }
    tally.largest
}

fn measure(
    folder: &Path,
    device: u64,
    skip: &[&Path],
    level: usize,
    each: &mut impl FnMut(&Path, usize, u64, bool),
) -> u64 {
    let Ok(entries) = fs::read_dir(folder) else {
        return 0;
    };
    let mut total = 0;
    let mut folders = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.dev() != device || skip.contains(&path.as_path()) {
            continue;
        }
        let own = metadata.blocks() * BLOCK;
        if metadata.is_dir() {
            folders.push((path, own));
        } else if metadata.is_file() {
            each(&path, level + 1, own, false);
            total += own;
        }
    }
    for (path, own) in folders {
        let bytes = own + measure(&path, device, skip, level + 1, each);
        each(&path, level + 1, bytes, true);
        total += bytes;
    }
    total
}
