use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use bande_content::pdf::edit::{Change, Made, Pages, Refused};
use bande_content::{EditFailure, Failure, edit_confined, read_file};
use bande_l10n::tr;
use sha2::{Digest, Sha256};

/// A change to the pages of the open document, at the page `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageEdit {
    Rotate { at: usize, clockwise: bool },
    Remove { at: usize },
    Move { at: usize, earlier: bool },
    Insert { at: usize, from: PathBuf },
    Extract { at: usize, to: PathBuf },
}

/// What a page edit left: the file it wrote, what was there before when it changed the open
/// document, the page to show, and the content the file was left with.
pub struct PageEdited {
    pub path: PathBuf,
    pub earlier: Option<Vec<u8>>,
    pub page: usize,
    pub left: [u8; 32],
}

impl PageEdit {
    /// Whether it changes the open document rather than making a new one.
    pub fn changes_document(&self) -> bool {
        !matches!(self, Self::Extract { .. })
    }

    fn pages(&self, count: usize) -> Option<(Vec<Pages>, usize)> {
        let at = match *self {
            Self::Rotate { at, .. }
            | Self::Remove { at }
            | Self::Move { at, .. }
            | Self::Insert { at, .. }
            | Self::Extract { at, .. } => at,
        };
        if at >= count {
            return None;
        }
        let one = |page: usize| Pages::one(0, page, 0);
        Some(match *self {
            Self::Rotate { clockwise, .. } => {
                let turns = if clockwise { 1 } else { 3 };
                let pages = (0..count)
                    .map(|page| Pages::one(0, page, if page == at { turns } else { 0 }))
                    .collect();
                (pages, at)
            }
            Self::Remove { .. } if count > 1 => (
                (0..count).filter(|page| *page != at).map(one).collect(),
                at.min(count - 2),
            ),
            Self::Remove { .. } => return None,
            Self::Move { earlier, .. } => {
                let other = match earlier {
                    true => at.checked_sub(1)?,
                    false => Some(at + 1).filter(|other| *other < count)?,
                };
                let mut order: Vec<usize> = (0..count).collect();
                order.swap(at, other);
                (order.into_iter().map(one).collect(), other)
            }
            Self::Insert { .. } => {
                let mut pages: Vec<Pages> = (0..=at).map(one).collect();
                pages.push(Pages {
                    source: 1,
                    first: 0,
                    last: None,
                    turns: 0,
                });
                pages.extend((at + 1..count).map(one));
                (pages, at + 1)
            }
            Self::Extract { .. } => (vec![one(at)], 0),
        })
    }

    /// Makes the edit to the document at `path`, which has `count` pages, in a confined worker.
    pub fn make(&self, path: &Path, count: usize) -> Result<PageEdited, String> {
        let (pages, shown) = self
            .pages(count)
            .ok_or_else(|| tr!("This page cannot be changed that way."))?;
        if let Self::Extract { to, .. } = self
            && same_file(to, path)
        {
            return Err(tr!(
                "A page cannot be saved over the document it comes from."
            ));
        }
        let earlier = read_file(path).map_err(|failure| failed_read(failure, false))?;
        let read: [u8; 32] = Sha256::digest(&earlier).into();
        let mut sources = vec![earlier.as_slice()];
        let inserted = match self {
            Self::Insert { from, .. } => {
                Some(read_file(from).map_err(|failure| failed_read(failure, true))?)
            }
            _ => None,
        };
        sources.extend(inserted.as_deref());
        let made = match self.changes_document() {
            true => Made::Update,
            false => Made::New,
        };
        let change = Change {
            pages: Some(pages),
            fields: Vec::new(),
        };
        let new = !self.changes_document();
        let edited =
            edit_confined(&sources, &change, made).map_err(|failure| failure_text(failure, new))?;
        let left: [u8; 32] = Sha256::digest(&edited.bytes).into();
        let (target, earlier) = match self {
            Self::Extract { to, .. } => (to.clone(), None),
            _ => (path.to_path_buf(), Some(earlier)),
        };
        if self.changes_document() && !still_holds(path, &read)? {
            return Err(tr!("The document was changed by something else"));
        }
        bande_xdg::replace_file(&target, edited.bytes).map_err(|error| {
            tracing::warn!("cannot write {}: {error}", target.display());
            tr!("You may not have permission to change it, or the disk is full.")
        })?;
        Ok(PageEdited {
            path: target,
            left,
            earlier,
            page: shown,
        })
    }
}

/// Whether the document at `path` still holds the content of the digest `read`, so an edit
/// made from it will not write over what something else left there.
fn still_holds(path: &Path, read: &[u8; 32]) -> Result<bool, String> {
    let mut file = fs::File::open(path).map_err(|_| tr!("The file cannot be read."))?;
    let mut hasher = Sha256::new();
    let mut held = [0u8; 64 * 1024];
    loop {
        match file.read(&mut held) {
            Ok(0) => break,
            Ok(count) => hasher.update(&held[..count]),
            Err(_) => return Err(tr!("The file cannot be read.")),
        }
    }
    Ok(hasher.finalize().as_slice() == read)
}

/// Whether `one` and `other` name the same file, by what they are on the disk.
fn same_file(one: &Path, other: &Path) -> bool {
    let held = |path: &Path| fs::metadata(path).ok().map(|file| (file.dev(), file.ino()));
    match (held(one), held(other)) {
        (Some(one), Some(other)) => one == other,
        _ => false,
    }
}

fn failed_read(failure: Failure, inserted: bool) -> String {
    match failure {
        Failure::FileTooLarge if inserted => tr!("The file to insert is larger than 512 MB."),
        Failure::FileTooLarge => tr!("The file is larger than 512 MB."),
        _ if inserted => tr!("The file to insert cannot be read."),
        _ => tr!("The file cannot be read."),
    }
}

/// Writes `earlier` back over the document at `path` when its content is still what the edit
/// left, `left`; returns what it left the document with.
pub fn put_back(path: &Path, earlier: &[u8], left: &[u8; 32]) -> Result<[u8; 32], String> {
    match read_file(path) {
        Ok(now) if Sha256::digest(&now).as_slice() == left.as_slice() => {}
        Ok(_) => return Err(tr!("The document was changed by something else")),
        Err(_) => return Err(tr!("The file cannot be read.")),
    }
    bande_xdg::replace_file(path, earlier).map_err(|error| {
        tracing::warn!("cannot write {}: {error}", path.display());
        tr!("You may not have permission to change it, or the disk is full.")
    })?;
    Ok(Sha256::digest(earlier).into())
}

fn failure_text(failure: EditFailure, new: bool) -> String {
    match failure {
        EditFailure::Refused(Refused::Unreadable(0)) => {
            tr!("The document is damaged or is not a PDF document.")
        }
        EditFailure::Refused(Refused::Unreadable(_)) => {
            tr!("The file to insert is damaged or is not a PDF document.")
        }
        EditFailure::Refused(Refused::TooMany) => {
            tr!("The document has too many pages to change that way.")
        }
        EditFailure::Refused(Refused::TooLarge) => {
            tr!("The pages are together too large to change that way.")
        }
        EditFailure::Refused(Refused::Locked(0) | Refused::Encrypted) => {
            tr!("Viewer does not change encrypted PDF documents.")
        }
        EditFailure::Refused(Refused::Locked(_)) => {
            tr!("The file to insert is locked with a password.")
        }
        EditFailure::Refused(Refused::NoPage { source: 1.., .. }) => {
            tr!("The file to insert has no pages.")
        }
        EditFailure::Refused(Refused::Damaged) => match new {
            true => tr!("The document is damaged, so its pages cannot be used."),
            false => tr!(
                "The document is damaged, so Viewer cannot add to it. Save its pages as a new document instead."
            ),
        },
        EditFailure::Refused(_) => tr!("This page cannot be changed that way."),
        EditFailure::Worker(failure) => {
            tracing::warn!("the PDF editor failed: {failure:?}");
            tr!("The document could not be changed.")
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_page_is_not_saved_over_the_document_it_comes_from() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("one.pdf");
        std::fs::write(&path, b"read").unwrap();
        let linked = folder.path().join("same.pdf");
        std::fs::hard_link(&path, &linked).unwrap();
        assert!(same_file(&path, &path));
        assert!(same_file(&path, &linked));
        assert!(!same_file(&path, &folder.path().join("other.pdf")));
    }

    #[test]
    fn an_edit_goes_only_into_the_document_that_still_holds_what_was_read() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("one.pdf");
        std::fs::write(&path, b"read").unwrap();
        assert!(still_holds(&path, &Sha256::digest(b"read").into()).unwrap());
        std::fs::write(&path, b"written over").unwrap();
        assert!(!still_holds(&path, &Sha256::digest(b"read").into()).unwrap());
    }

    #[test]
    fn earlier_pages_go_back_only_into_what_the_edit_left() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("one.pdf");
        std::fs::write(&path, b"later").unwrap();
        let left = Sha256::digest(b"later").into();
        put_back(&path, b"earlier", &left).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"earlier");
        std::fs::write(&path, b"to begin with").unwrap();
        assert!(put_back(&path, b"earlier", &left).is_err());
    }
}
