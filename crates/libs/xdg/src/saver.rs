use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread::{self, JoinHandle};

type Change = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Changes a file on a thread of its own, so that a slow disk never holds up a frame. There is
/// one per file in a process, so its changes land in the order they were made; each is applied
/// to the file as it is then, under `change_file`'s lock, so a change made by another process in
/// between is kept.
pub struct Saver {
    file: PathBuf,
    queued: Arc<Mutex<Vec<Change>>>,
    wake: Option<Sender<()>>,
    writer: Option<JoinHandle<()>>,
}

type Savers = HashMap<PathBuf, Weak<Saver>>;

static SAVERS: Mutex<Option<Savers>> = Mutex::new(None);

fn apply(changes: &[Change], text: &str) -> String {
    changes
        .iter()
        .fold(text.to_owned(), |text, change| change(&text))
}

impl Saver {
    /// The process's saver of `file`.
    pub fn of(file: &Path) -> Arc<Self> {
        let mut savers = SAVERS.lock().unwrap_or_else(PoisonError::into_inner);
        let savers = savers.get_or_insert_with(HashMap::new);
        savers.retain(|_, saver| saver.strong_count() > 0);
        if let Some(saver) = savers.get(file).and_then(Weak::upgrade) {
            return saver;
        }
        let saver = Arc::new(Self::start(file.to_path_buf()));
        savers.insert(file.to_path_buf(), Arc::downgrade(&saver));
        saver
    }

    fn start(file: PathBuf) -> Self {
        let queued: Arc<Mutex<Vec<Change>>> = Arc::default();
        let (wake, woken) = mpsc::channel::<()>();
        let (pending, target) = (Arc::clone(&queued), file.clone());
        let writer = thread::Builder::new()
            .name("save file".to_owned())
            .spawn(move || {
                while woken.recv().is_ok() {
                    let changes = pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .clone();
                    if changes.is_empty() {
                        continue;
                    }
                    let written = crate::change_file(&target, |text| Ok(apply(&changes, text)));
                    if let Err(error) = written {
                        tracing::warn!("cannot save {}: {error}", target.display());
                    }
                    pending
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .drain(..changes.len());
                }
            })
            .inspect_err(|error| {
                tracing::warn!(
                    "{} is saved on the window's thread: {error}",
                    file.display()
                )
            })
            .ok();
        Self {
            file,
            queued,
            wake: writer.as_ref().map(|_| wake),
            writer,
        }
    }

    /// Queues `change`, which gets the file's text as it is when it is written and returns the
    /// text to write. It may get text it was already applied to, so it sets rather than toggles.
    pub fn change(&self, change: impl Fn(&str) -> String + Send + Sync + 'static) {
        let change: Change = Arc::new(change);
        let Some(wake) = &self.wake else {
            if let Err(error) = crate::change_file(&self.file, |text| Ok(change(text))) {
                tracing::warn!("cannot save {}: {error}", self.file.display());
            }
            return;
        };
        self.queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(change);
        if wake.send(()).is_err() {
            tracing::warn!("cannot save {}: its writer has ended", self.file.display());
        }
    }

    /// The file's text with every change that is still queued applied, so that what is read
    /// while a change is on its way already shows it.
    pub fn read(&self) -> io::Result<String> {
        let text = match std::fs::read_to_string(&self.file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            read => read?,
        };
        let queued = self
            .queued
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Ok(apply(&queued, &text))
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.wake = None;
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::warn!("the thread saving {} panicked", self.file.display());
        }
    }
}
