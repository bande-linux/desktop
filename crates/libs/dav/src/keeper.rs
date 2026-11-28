use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use rustix::fs::{FlockOperation, flock};

const LOCK_FILE: &str = "lock";
const ENDING: Duration = Duration::from_secs(3);
const AGAIN: Duration = Duration::from_millis(20);

/// The lock beside a store that only its owner takes; let go when dropped or at the process's end.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

impl Lock {
    /// Takes the lock of the store in `folder`, waiting a moment for a process that is ending.
    pub fn take(folder: &Path) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(folder.join(LOCK_FILE))?;
        let until = Instant::now() + ENDING;
        loop {
            match flock(&file, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(Self { _file: file }),
                Err(rustix::io::Errno::WOULDBLOCK) if Instant::now() < until => {
                    std::thread::sleep(AGAIN);
                }
                Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// A store a [`Keeper`] keeps, with what syncs it.
pub trait Kept: Sized {
    type Reply;

    fn open() -> io::Result<Self>;

    /// Takes what its sync answered, while no program has it.
    fn answered(&mut self, reply: Self::Reply);
}

type Deliver<R> = Box<dyn Fn(R) + Send>;

enum Slot<T: Kept> {
    Closed,
    Here(T),
    Lent(Deliver<T::Reply>),
}

/// Keeps one store for a process, opened when it is first needed. While the process only serves
/// intents the store is here; a program that starts takes it.
pub struct Keeper<T: Kept> {
    slot: Mutex<Slot<T>>,
}

impl<T: Kept> Default for Keeper<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Kept> Keeper<T> {
    pub const fn new() -> Self {
        Self {
            slot: Mutex::new(Slot::Closed),
        }
    }

    fn slot(&self) -> MutexGuard<'_, Slot<T>> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Does `work` on the store, or without it when a program has it.
    pub fn with<R>(&self, work: impl FnOnce(Option<&mut T>) -> R) -> io::Result<R> {
        let mut slot = self.slot();
        if let Slot::Closed = *slot {
            *slot = Slot::Here(T::open()?);
        }
        Ok(match &mut *slot {
            Slot::Here(store) => work(Some(store)),
            Slot::Closed | Slot::Lent(_) => {
                drop(slot);
                work(None)
            }
        })
    }

    /// Gives the store to the program, which gets what its sync answers through `deliver`.
    pub fn lend(&self, deliver: impl Fn(T::Reply) + Send + 'static) -> io::Result<T> {
        let mut slot = self.slot();
        match std::mem::replace(&mut *slot, Slot::Closed) {
            Slot::Here(store) => {
                *slot = Slot::Lent(Box::new(deliver));
                Ok(store)
            }
            Slot::Closed => {
                let store = T::open()?;
                *slot = Slot::Lent(Box::new(deliver));
                Ok(store)
            }
            Slot::Lent(before) => {
                *slot = Slot::Lent(before);
                Err(io::Error::other("the store is already in use"))
            }
        }
    }

    /// Takes what a sync of the store answered to whoever has it.
    pub fn deliver(&self, reply: T::Reply) {
        match &mut *self.slot() {
            Slot::Here(store) => store.answered(reply),
            Slot::Lent(deliver) => deliver(reply),
            Slot::Closed => {}
        }
    }
}
