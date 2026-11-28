use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};

/// Replaces a file on a thread of its own, so that a slow disk never holds up a frame. Of several
/// contents queued while one is written, only the newest is written next.
pub struct Saver {
    file: PathBuf,
    queue: Option<Sender<Vec<u8>>>,
    pending: Arc<AtomicUsize>,
    writer: Option<JoinHandle<()>>,
}

fn write_logged(file: &Path, contents: &[u8]) {
    if let Err(error) = crate::replace_file(file, contents) {
        tracing::warn!("cannot save {}: {error}", file.display());
    }
}

impl Saver {
    pub fn new(file: PathBuf) -> Self {
        let (queue, queued) = mpsc::channel::<Vec<u8>>();
        let pending = Arc::new(AtomicUsize::new(0));
        let written = Arc::clone(&pending);
        let target = file.clone();
        let writer = thread::Builder::new()
            .name("save file".to_owned())
            .spawn(move || {
                while let Ok(first) = queued.recv() {
                    let mut taken = 1;
                    let mut newest = first;
                    for next in queued.try_iter() {
                        newest = next;
                        taken += 1;
                    }
                    write_logged(&target, &newest);
                    written.fetch_sub(taken, Ordering::Release);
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
            queue: writer.as_ref().map(|_| queue),
            pending,
            writer,
        }
    }

    pub fn save(&self, contents: impl Into<Vec<u8>>) {
        let contents = contents.into();
        let Some(queue) = &self.queue else {
            write_logged(&self.file, &contents);
            return;
        };
        self.pending.fetch_add(1, Ordering::AcqRel);
        if let Err(unsent) = queue.send(contents) {
            self.pending.fetch_sub(1, Ordering::AcqRel);
            write_logged(&self.file, &unsent.0);
        }
    }

    /// Whether contents are still waiting to be written.
    pub fn busy(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }
}

impl Drop for Saver {
    fn drop(&mut self) {
        self.queue = None;
        if let Some(writer) = self.writer.take()
            && writer.join().is_err()
        {
            tracing::warn!("the thread saving {} panicked", self.file.display());
        }
    }
}
