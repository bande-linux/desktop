use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::process::Stdio;
use std::thread::{self, JoinHandle};

use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{
    OptionalActions, Termios, isatty, tcgetattr, tcgetwinsize, tcsetattr, tcsetwinsize,
};
use signal_hook::consts::SIGWINCH;

use crate::filter::Filter;
use crate::signals;

const READ_AT_ONCE: usize = 1 << 16;

/// A pseudo-terminal of the agent's own in place of the terminal it was started in, which passes
/// the person's keys in and only what [`Filter`] lets through out.
pub struct Terminal {
    master: File,
    slave: OwnedFd,
    ttys: [bool; 3],
}

fn standard(index: usize) -> BorrowedFd<'static> {
    match index {
        0 => rustix::stdio::stdin(),
        1 => rustix::stdio::stdout(),
        _ => rustix::stdio::stderr(),
    }
}

fn first_tty() -> Option<BorrowedFd<'static>> {
    [0, 1, 2].map(standard).into_iter().find(|fd| isatty(fd))
}

impl Terminal {
    /// A terminal of its own when any of the standard streams is a terminal.
    pub fn open() -> io::Result<Option<Self>> {
        let Some(real) = first_tty() else {
            return Ok(None);
        };
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        let slave = rustix::fs::open(
            name.as_c_str(),
            OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        tcsetattr(&slave, OptionalActions::Now, &tcgetattr(real)?)?;
        tcsetwinsize(&master, tcgetwinsize(real)?)?;
        Ok(Some(Self {
            master: File::from(master),
            slave,
            ttys: [0, 1, 2].map(|index| isatty(standard(index))),
        }))
    }

    /// The agent's standard stream `index`: its own terminal where it had one, or else what it was
    /// given.
    pub fn stdio(&self, index: usize) -> io::Result<Stdio> {
        match self.ttys[index] {
            true => Ok(Stdio::from(self.slave.try_clone()?)),
            false => Ok(Stdio::inherit()),
        }
    }

    /// Passes keys and output until the agent's side of the terminal has closed, with the real
    /// terminal raw meanwhile.
    pub fn relay(self) -> io::Result<Relayed> {
        let Self {
            master,
            slave,
            ttys,
        } = self;
        drop(slave);
        let shown = match ttys {
            [_, true, _] => Some(File::from(standard(1).try_clone_to_owned()?)),
            [_, _, true] => Some(File::from(standard(2).try_clone_to_owned()?)),
            _ => None,
        };
        let raw = match ttys[0] {
            true => Some(Raw::new()?),
            false => None,
        };
        let resized = master.try_clone()?;
        signals::on(SIGWINCH, move || pass_size(&resized))?;
        if ttys[0] {
            let mut keys = master.try_clone()?;
            thread::Builder::new()
                .name("keys".to_owned())
                .spawn(move || pass_keys(&mut keys))?;
        }
        let output = thread::Builder::new()
            .name("output".to_owned())
            .spawn(move || pass_output(master, shown))?;
        Ok(Relayed { output, raw })
    }
}

pub struct Relayed {
    output: JoinHandle<()>,
    raw: Option<Raw>,
}

impl Relayed {
    /// How the real terminal was before, to give it back when ending early.
    pub fn saved(&self) -> Option<Termios> {
        self.raw.as_ref().map(|raw| raw.saved.clone())
    }

    pub fn finish(self) {
        if self.output.join().is_err() {
            tracing::warn!("the agent's output stopped");
        }
    }
}

struct Raw {
    saved: Termios,
}

impl Raw {
    fn new() -> io::Result<Self> {
        let saved = tcgetattr(io::stdin())?;
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        Ok(Self { saved })
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        restore(&self.saved);
    }
}

pub fn restore(saved: &Termios) {
    if let Err(error) = tcsetattr(io::stdin(), OptionalActions::Now, saved) {
        tracing::warn!("cannot give the terminal back as it was: {error}");
    }
}

fn pass_size(master: &File) {
    let Some(real) = first_tty() else {
        return;
    };
    match tcgetwinsize(real) {
        Ok(size) => {
            if let Err(error) = tcsetwinsize(master, size) {
                tracing::debug!("cannot pass the terminal's size: {error}");
            }
        }
        Err(error) => tracing::debug!("cannot read the terminal's size: {error}"),
    }
}

fn pass_keys(master: &mut File) {
    let mut keys = vec![0; READ_AT_ONCE];
    let mut stdin = io::stdin().lock();
    loop {
        match stdin.read(&mut keys) {
            Ok(0) => return,
            Ok(read) => {
                if let Err(error) = master.write_all(&keys[..read]) {
                    tracing::debug!("the agent no longer takes keys: {error}");
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                tracing::debug!("the keys stopped: {error}");
                return;
            }
        }
    }
}

fn pass_output(mut master: File, mut shown: Option<File>) {
    let mut filter = Filter::default();
    let mut output = vec![0; READ_AT_ONCE];
    loop {
        let read = match master.read(&mut output) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                tracing::debug!("the agent's terminal has closed: {error}");
                break;
            }
        };
        let passed = filter.pass(&output[..read]);
        if let Some(out) = &mut shown
            && let Err(error) = out.write_all(&passed)
        {
            tracing::debug!("the terminal is gone: {error}");
            return;
        }
    }
    if let Some(out) = &mut shown
        && let Err(error) = out.write_all(&filter.finish())
    {
        tracing::debug!("the terminal is gone: {error}");
    }
}
