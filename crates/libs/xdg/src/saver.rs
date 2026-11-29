use std::collections::HashMap;
use std::io::{self, Read};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use signal_hook::consts::SIGTERM;

type Change = Arc<dyn Fn(&str) -> String + Send + Sync>;

/// Changes a file on a thread of its own, so that a slow disk never holds up a frame. There is
/// one writer per file in a process, so its changes land in the order they were made; each is
/// applied to the file as it is then, under `change_file`'s lock, so a change made by another
/// process in between is kept. Changes that could not be written stay queued and go with the
/// next one. The writer starts with the first change and ends once every handle is gone and the
/// queue is written; dropping the last handle never waits for it.
pub struct Saver {
    shared: Arc<Shared>,
}

struct Shared {
    file: PathBuf,
    state: Mutex<State>,
    woken: Condvar,
}

#[derive(Default)]
struct State {
    queued: Vec<Change>,
    handles: usize,
    writing: bool,
    failed: usize,
    pushed: u64,
    written: u64,
    error: Option<String>,
}

type Savers = HashMap<PathBuf, Weak<Shared>>;

static SAVERS: Mutex<Option<Savers>> = Mutex::new(None);

fn apply(changes: &[Change], text: &str) -> String {
    changes
        .iter()
        .fold(text.to_owned(), |text, change| change(&text))
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self, changes: &[Change]) -> io::Result<()> {
        crate::change_file(&self.file, |text| Ok(apply(changes, text)))
    }

    fn run(self: Arc<Self>) {
        let mut state = self.state();
        loop {
            while state.handles > 0 && state.queued.len() == state.failed {
                state = self
                    .woken
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.queued.is_empty() || (state.handles == 0 && state.queued.len() == state.failed)
            {
                if !state.queued.is_empty() {
                    tracing::warn!(
                        "{} keeps changes that could not be saved",
                        self.file.display()
                    );
                }
                state.writing = false;
                self.woken.notify_all();
                return;
            }
            let changes = state.queued.clone();
            drop(state);
            let written = self.write(&changes);
            state = self.state();
            match written {
                Ok(()) => {
                    state.queued.drain(..changes.len());
                    state.written += changes.len() as u64;
                    state.failed = 0;
                    self.woken.notify_all();
                }
                Err(error) => {
                    tracing::warn!("cannot save {}: {error}", self.file.display());
                    state.failed = changes.len();
                    state.error = Some(error.to_string());
                    self.woken.notify_all();
                }
            }
        }
    }
}

impl Saver {
    /// A handle on the process's writer of `file`.
    pub fn of(file: &Path) -> Self {
        let mut savers = SAVERS.lock().unwrap_or_else(PoisonError::into_inner);
        let savers = savers.get_or_insert_with(HashMap::new);
        savers.retain(|_, shared| shared.strong_count() > 0);
        let shared = match savers.get(file).and_then(Weak::upgrade) {
            Some(shared) => shared,
            None => {
                let shared = Arc::new(Shared {
                    file: file.to_path_buf(),
                    state: Mutex::default(),
                    woken: Condvar::new(),
                });
                savers.insert(file.to_path_buf(), Arc::downgrade(&shared));
                shared
            }
        };
        shared.state().handles += 1;
        Self { shared }
    }

    /// Queues `change`, which gets the file's text as it is when it is written and returns the
    /// text to write. It may get text it was already applied to, so it sets rather than toggles.
    pub fn change(&self, change: impl Fn(&str) -> String + Send + Sync + 'static) {
        let mut state = self.shared.state();
        state.queued.push(Arc::new(change));
        state.pushed += 1;
        self.shared.woken.notify_all();
        if state.writing {
            return;
        }
        let writer = Arc::clone(&self.shared);
        let started = thread::Builder::new()
            .name("save file".to_owned())
            .spawn(move || writer.run());
        match started {
            Ok(_) => state.writing = true,
            Err(error) => {
                tracing::warn!(
                    "{} is saved on this thread: {error}",
                    self.shared.file.display()
                );
                let changes = std::mem::take(&mut state.queued);
                drop(state);
                let written = self.shared.write(&changes);
                let mut state = self.shared.state();
                match written {
                    Ok(()) => state.written += changes.len() as u64,
                    Err(error) => {
                        tracing::warn!("cannot save {}: {error}", self.shared.file.display());
                        state.error = Some(error.to_string());
                        state.queued.splice(0..0, changes);
                    }
                }
            }
        }
    }

    /// Queues `change` like [`Saver::change`] and waits until it is written, after every change
    /// queued before it, so that its caller can tell whether it was saved.
    pub fn change_and_wait(
        &self,
        change: impl Fn(&str) -> String + Send + Sync + 'static,
    ) -> io::Result<()> {
        self.change(change);
        let mut state = self.shared.state();
        let target = state.pushed;
        loop {
            if state.written >= target {
                return Ok(());
            }
            let stuck = state.failed > 0 && state.queued.len() == state.failed;
            if !state.writing || stuck {
                return Err(io::Error::other(
                    state
                        .error
                        .clone()
                        .unwrap_or_else(|| "not saved".to_owned()),
                ));
            }
            state = self
                .shared
                .woken
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The file's text with every change that is still queued applied, so that what is read
    /// while a change is on its way already shows it.
    pub fn read(&self) -> io::Result<String> {
        let state = self.shared.state();
        let text = match std::fs::read_to_string(&self.shared.file) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            read => read?,
        };
        Ok(apply(&state.queued, &text))
    }
}

/// Waits, for at most `within`, until the changes already queued for every file are written, and
/// logs any that were not.
pub fn finish_writes(within: Duration) {
    let deadline = Instant::now() + within;
    let live: Vec<Arc<Shared>> = SAVERS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .flat_map(|savers| savers.values().filter_map(Weak::upgrade))
        .collect();
    for shared in live {
        let mut state = shared.state();
        while state.writing && state.queued.len() > state.failed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = shared
                .woken
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if !state.queued.is_empty() {
            tracing::warn!(
                "{} change(s) to {} were not saved before the end",
                state.queued.len(),
                shared.file.display()
            );
        }
    }
}

/// Makes SIGTERM finish the queued writes, for at most `within`, before it ends the process as
/// it would have. Programs the process starts get SIGTERM as before.
pub fn finish_writes_on_terminate(within: Duration) -> io::Result<()> {
    let (mut asked, wake) = UnixStream::pair()?;
    thread::Builder::new()
        .name("finish writes".to_owned())
        .spawn(move || {
            if asked.read_exact(&mut [0]).is_err() {
                return;
            }
            finish_writes(within);
            if let Err(error) = signal_hook::low_level::emulate_default_handler(SIGTERM) {
                tracing::warn!("cannot end as SIGTERM asked: {error}");
            }
        })?;
    signal_hook::low_level::pipe::register(SIGTERM, wake).map(drop)
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.shared.state().handles -= 1;
        self.shared.woken.notify_all();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    fn writers() -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("own threads")
            .flatten()
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|name| name.trim() == "save file")
            })
            .count()
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let until = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < until, "{what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_closed_window_never_waits_and_its_writer_finishes_alone() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = tempfile::tempdir().expect("temporary folder");
        let file = folder.path().join("app.conf");
        let reader = Saver::of(&file);
        reader.read().expect("read");
        assert_eq!(writers(), 0, "a read starts no writer");
        drop(reader);

        let (release, held) = mpsc::channel::<()>();
        let (entered, writing) = mpsc::channel::<()>();
        let (held, entered) = (Mutex::new(held), Mutex::new(entered));
        let once = AtomicBool::new(false);
        let first = Saver::of(&file);
        first.change(move |text| {
            if !once.swap(true, Ordering::AcqRel)
                && let (Ok(held), Ok(entered)) = (held.lock(), entered.lock())
            {
                let _ = entered.send(());
                let _ = held.recv_timeout(Duration::from_secs(10));
            }
            format!("{text}a = 1\n")
        });
        writing
            .recv_timeout(Duration::from_secs(10))
            .expect("the writer starts writing");
        let dropped = Instant::now();
        drop(first);
        assert!(
            dropped.elapsed() < Duration::from_secs(1),
            "closing waited for the disk"
        );
        let second = Saver::of(&file);
        second.change(|text| format!("{text}b = 2\n"));
        assert_eq!(
            writers(),
            1,
            "the writer still running takes the new change"
        );
        assert!(second.read().expect("read").contains("b = 2"));
        drop(second);
        release.send(()).expect("release the write");
        eventually("the writer ends once the queue is written", || {
            writers() == 0
        });
        assert_eq!(
            std::fs::read_to_string(&file).expect("saved text"),
            "a = 1\nb = 2\n"
        );
    }

    #[test]
    fn a_change_that_could_not_be_written_goes_with_the_next() {
        let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
        let folder = tempfile::tempdir().expect("temporary folder");
        let locked = folder.path().join("locked");
        std::fs::create_dir(&locked).expect("folder");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500))
            .expect("read-only folder");
        if std::fs::write(locked.join("probe"), "").is_ok() {
            eprintln!("skipped: a read-only folder can be written here");
            return;
        }
        let file = locked.join("app.conf");
        let saver = Saver::of(&file);
        saver.change(|text| format!("{text}a = 1\n"));
        eventually("the write fails", || saver.shared.state().failed == 1);
        assert!(
            saver.read().expect("read").contains("a = 1"),
            "the change still shows"
        );
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700))
            .expect("writable folder");
        saver.change(|text| format!("{text}b = 2\n"));
        drop(saver);
        eventually("both changes land", || {
            std::fs::read_to_string(&file).is_ok_and(|text| text == "a = 1\nb = 2\n")
        });
    }
}
