//! Stops a sync that would undo much of either side, so that the person can say whether it was
//! meant.

use crate::model::{Result, SECOND};
use crate::store::{Event, Place, Store};

const HOUR: i64 = 3600 * SECOND;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brake {
    /// The side on which this would happen.
    pub side: Place,
    pub kind: Event,
    pub paths: Vec<String>,
}

fn too_much(kind: Event, count: usize, total: usize) -> bool {
    match kind {
        Event::Deleted => {
            count > 500 || count > 20 && count * 10 >= total || count >= 2 && count >= total
        }
        Event::Replaced => count > 100 && count * 3 >= total,
        Event::Reverted => count >= 20,
    }
}

/// `total` is how many files are left to do it to.
pub fn check(
    planned: &[(Place, Event, String)],
    store: &Store,
    now: i64,
    total: usize,
) -> Result<Option<Brake>> {
    for side in [Place::Here, Place::There] {
        for kind in [Event::Deleted, Event::Reverted, Event::Replaced] {
            let paths = planned
                .iter()
                .filter(|(on, what, _)| *on == side && *what == kind)
                .map(|(_, _, path)| path.clone())
                .collect::<Vec<_>>();
            if paths.is_empty() {
                continue;
            }
            let before = store.count_since(now - HOUR, side, kind)?;
            let total = match kind {
                Event::Deleted => total + before,
                _ => total,
            };
            if too_much(kind, paths.len() + before, total) {
                return Ok(Some(Brake { side, kind, paths }));
            }
        }
    }
    Ok(None)
}
