//! What is due and when, kept through restarts and sleeps: a program adds work named by a key
//! that arrives at a wall-clock time, and [`Timers`] calls what it was given when the earliest is
//! due, re-reading the clock when the machine wakes. An entry is taken before its work runs — it
//! leaves the kept list on disk at that moment — so nothing runs twice, whatever ends the program
//! in between. The folder holds one `timers.json` for the program that owns it.

use std::io::{self, Write, pipe};
use std::os::fd::OwnedFd;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use jiff::Timestamp;
use rustix::event::{PollFd, PollFlags};
use rustix::io::{Errno, read};
use rustix::time::{
    Itimerspec, TimerfdClockId, TimerfdFlags, TimerfdTimerFlags, Timespec, timerfd_create,
    timerfd_settime,
};

const DISARMED: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 0,
};
const FILE: &str = "timers.json";

/// Work that arrived: the key it was added under, and when it was due.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub key: String,
    pub when: Timestamp,
}

/// What is kept: one key and the time it arrives, as seconds since 1970.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Kept {
    key: String,
    when: i64,
}

/// The kept list, as it is on disk.
#[derive(Debug)]
struct KeptFile {
    path: PathBuf,
    kept: Vec<Kept>,
    spoken_failures: u32,
}

impl KeptFile {
    /// What the kept list says in `path`; a file that is not there yet is one with nothing in it.
    fn read(path: PathBuf) -> Self {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) if text.trim().is_empty() => return Self::nothing(path),
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::nothing(path),
            Err(error) => {
                tracing::warn!("cannot read {}: {error}", path.display());
                return Self::nothing(path);
            }
        };
        let kept = serde_json::from_str(&text).unwrap_or_else(|error| {
            tracing::warn!("cannot read {}: {error}", path.display());
            Vec::new()
        });
        Self {
            path,
            kept,
            spoken_failures: 0,
        }
    }

    fn nothing(path: PathBuf) -> Self {
        Self {
            path,
            kept: Vec::new(),
            spoken_failures: 0,
        }
    }

    fn written(&self) -> Result<(), io::Error> {
        let mut listed = self.kept.clone();
        listed.sort_by_key(|kept| kept.when);
        bande_xdg::replace_private_file(&self.path, serde_json::to_string(&listed)?)?;
        Ok(())
    }
}

/// What is due and when, for one owner of a folder. What is added is kept when the program ends.
#[derive(Debug)]
pub struct Timers {
    kept: Arc<Mutex<KeptFile>>,
    kick: Mutex<io::PipeWriter>,
}

impl Timers {
    fn locked(&self) -> MutexGuard<'_, KeptFile> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps what is due in `folder`, reading what an earlier run kept, and calls `arrive` for
    /// each entry in its own thread at its time; `arrive` may add work again.
    pub fn open(
        folder: impl Into<PathBuf>,
        arrive: Arc<dyn Fn(Due) + Send + Sync>,
    ) -> Result<Self, io::Error> {
        let kept = Arc::new(Mutex::new(KeptFile::read(folder.into().join(FILE))));
        let (read, kick) = pipe()?;
        rustix::fs::fcntl_setfl(&read, rustix::fs::OFlags::NONBLOCK)
            .map_err(|error| io::Error::other(error.to_string()))?;
        let waiting = Arc::clone(&kept);
        thread::Builder::new()
            .name("timers".to_owned())
            .spawn(move || wait(waiting, read.into(), Arc::clone(&arrive)))?;
        Ok(Self {
            kept,
            kick: Mutex::new(kick),
        })
    }

    /// Adds or moves work named `key`, arriving at `when`.
    pub fn add(&self, when: Timestamp, key: &str) -> Result<(), io::Error> {
        if key.is_empty() || key.len() > 128 {
            return Err(io::Error::other(bande_l10n::tr!(
                "The name of what is to arrive is not one the timers can keep"
            )));
        }
        let changed = {
            let mut kept = self.locked();
            kept.kept.retain(|held| held.key != key);
            kept.kept.push(Kept {
                key: key.to_owned(),
                when: when.as_second(),
            });
            kept.written()
        };
        if let Err(error) = &changed {
            tracing::warn!("cannot keep what is to arrive: {error}");
        }
        self.roused();
        changed
    }

    /// Takes work named `key` away — when the disk will not have it gone, it stays kept.
    pub fn forget(&self, key: &str) -> Result<(), io::Error> {
        let changed = {
            let mut kept = self.locked();
            let taken: Vec<Kept> = kept
                .kept
                .iter()
                .filter(|held| held.key == key)
                .cloned()
                .collect();
            if taken.is_empty() {
                return Ok(());
            }
            kept.kept.retain(|held| held.key != key);
            match kept.written() {
                Err(error) => {
                    kept.kept.extend(taken);
                    Err(error)
                }
                changed => changed,
            }
        };
        if let Err(error) = &changed {
            tracing::warn!("cannot keep what is away: {error}");
        }
        self.roused();
        changed
    }

    fn roused(&self) {
        let woken = self
            .kick
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .write(&[1]);
        if let Err(error) = woken {
            tracing::warn!("cannot wake the timers: {error}");
        }
    }
}

/// The waiting thread: takes what is due, wakes `arrive` for each of it in its own thread — so
/// one long run does not hold back the others behind it — and sleeps until the next time or a
/// change, however long the machine slept in between.
fn wait(kept: Arc<Mutex<KeptFile>>, kicked: OwnedFd, arrive: Arc<dyn Fn(Due) + Send + Sync>) {
    let alarm = match timerfd_create(
        TimerfdClockId::Realtime,
        TimerfdFlags::CLOEXEC | TimerfdFlags::NONBLOCK,
    ) {
        Ok(alarm) => alarm,
        Err(error) => return tracing::error!("cannot make the timers’ alarm: {error}"),
    };
    loop {
        for due in take_due(&kept, &alarm) {
            let back = (due.key.clone(), due.when.as_second());
            let arrive = Arc::clone(&arrive);
            if let Err(error) = thread::Builder::new().spawn(move || arrive(due)) {
                tracing::error!("cannot arrive what is due: {error}");
                let mut held = kept.lock().unwrap_or_else(PoisonError::into_inner);
                held.kept.push(Kept {
                    key: back.0,
                    when: back.1,
                });
                if let Err(error) = held.written() {
                    tracing::warn!("cannot keep what could not run: {error}");
                }
                armed(&alarm, Some(Timestamp::now().as_second() + 1));
            }
        }
        let mut watched = [
            PollFd::new(&alarm, PollFlags::IN),
            PollFd::new(&kicked, PollFlags::IN),
        ];
        match rustix::event::poll(&mut watched, None) {
            Ok(_) => {}
            Err(Errno::INTR) => continue,
            Err(error) => return tracing::error!("the timers cannot wait: {error}"),
        }
        drain(&alarm);
        drain(&kicked);
    }
}

/// Takes what is due at the moment and keeps what is left: taken work leaves the kept list on
/// disk before it is returned — when the disk will not have it, nothing is taken, the failure is
/// said once, the work waits longer each time and the alarm tries again — and the alarm is set
/// to the earliest time left.
fn take_due(kept: &Arc<Mutex<KeptFile>>, alarm: &OwnedFd) -> Vec<Due> {
    let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
    let now = Timestamp::now().as_second();
    let (due, later): (Vec<Kept>, Vec<Kept>) =
        kept.kept.iter().cloned().partition(|kept| kept.when <= now);
    kept.kept = later;
    let due = match kept.written() {
        Ok(()) => {
            kept.spoken_failures = 0;
            armed(alarm, kept.kept.iter().map(|kept| kept.when).min());
            due
        }
        Err(error) => {
            if kept.spoken_failures == 0 {
                tracing::error!("cannot take what is due without writing it: {error}");
            }
            kept.spoken_failures = (kept.spoken_failures + 1).min(7);
            let waited = u64::from(kept.spoken_failures).saturating_sub(1).min(6);
            let wait = 1 << waited as u32;
            kept.kept.extend(due);
            armed(alarm, Some(now + wait as i64));
            return Vec::new();
        }
    };
    due.into_iter()
        .filter_map(|kept| {
            Timestamp::from_second(kept.when).ok().map(|when| Due {
                key: kept.key,
                when,
            })
        })
        .collect()
}

/// Sets the alarm to `next`, the earliest time left, or takes it away.
fn armed(alarm: &OwnedFd, next: Option<i64>) {
    if let Err(error) = timerfd_settime(
        alarm,
        TimerfdTimerFlags::ABSTIME | TimerfdTimerFlags::CANCEL_ON_SET,
        &Itimerspec {
            it_interval: DISARMED,
            it_value: match next {
                Some(next) => Timespec {
                    tv_sec: next.max(1),
                    tv_nsec: 0,
                },
                None => DISARMED,
            },
        },
    ) {
        tracing::warn!("cannot set the timers’ alarm: {error}");
    }
}

fn drain(readable: &OwnedFd) {
    let mut read_into = [0; 8];
    loop {
        match read(readable, &mut read_into) {
            Ok(0) | Err(Errno::AGAIN) | Err(Errno::CANCELED) => break,
            Ok(_) => continue,
            Err(Errno::INTR) => continue,
            Err(error) => return tracing::warn!("cannot read the timers’ wake: {error}"),
        }
    }
}
