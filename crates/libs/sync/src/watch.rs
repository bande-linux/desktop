use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bande_watch::{Changes, FolderWatch};

use crate::pair::Look;

const SETTLE: Duration = Duration::from_secs(3);

#[derive(Debug, Default)]
struct Noted {
    changed: HashMap<PathBuf, Instant>,
    everything: bool,
    ran_out: bool,
}

/// Notes which folders here may have changed. It is only a hint for where to look.
pub struct Watch {
    root: PathBuf,
    watch: FolderWatch,
    noted: Arc<Mutex<Noted>>,
}

fn lock(noted: &Mutex<Noted>) -> MutexGuard<'_, Noted> {
    noted.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Watch {
    /// `on_change` is called from another thread, at every change.
    pub fn new(
        root: PathBuf,
        on_change: impl Fn() + Send + Clone + 'static,
    ) -> std::io::Result<Self> {
        let noted = Arc::new(Mutex::new(Noted::default()));
        let changed = (Arc::clone(&noted), on_change.clone());
        let overflowed = (Arc::clone(&noted), on_change);
        let watch = FolderWatch::spawn_noting_overflow(
            Changes::Any,
            move |paths| {
                let now = Instant::now();
                let mut noted = lock(&changed.0);
                for path in paths {
                    if let Some(parent) = path.parent() {
                        noted.changed.insert(parent.to_path_buf(), now);
                    }
                    noted.changed.insert(path, now);
                }
                drop(noted);
                changed.1();
            },
            move || {
                lock(&overflowed.0).everything = true;
                overflowed.1();
            },
        )?;
        Ok(Self { root, watch, noted })
    }

    pub(crate) fn add(&self, folder: &Path) {
        if let Err(error) = self.watch.rewatch(folder)
            && error.kind() != std::io::ErrorKind::NotFound
            && !std::mem::replace(&mut lock(&self.noted).ran_out, true)
        {
            tracing::warn!("cannot watch {}: {error}", folder.display());
        }
    }

    /// Whether some folder could not be watched, so that changes are only found by looking.
    pub fn ran_out(&self) -> bool {
        lock(&self.noted).ran_out
    }

    /// Where to look now: what has been quiet for three seconds, or everywhere after an overflow.
    /// `None` while there is nothing.
    pub fn take_settled(&self, now: Instant) -> Option<Look> {
        let mut noted = lock(&self.noted);
        if std::mem::take(&mut noted.everything) {
            noted.changed.clear();
            return Some(Look {
                skip_there: true,
                ..Look::default()
            });
        }
        let settled = noted
            .changed
            .extract_if(|_, at| now.saturating_duration_since(*at) >= SETTLE)
            .filter_map(|(path, _)| {
                let path = path.strip_prefix(&self.root).ok()?;
                Some(path.to_str()?.to_owned())
            })
            .collect::<BTreeSet<_>>();
        (!settled.is_empty()).then_some(Look {
            here: Some(settled),
            skip_there: true,
            reread: 0,
        })
    }
}
