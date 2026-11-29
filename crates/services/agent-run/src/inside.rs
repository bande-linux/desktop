use std::io;
use std::net::TcpListener;
use std::os::unix::net::UnixStream;
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;

use rustix::termios::isatty;
use rustix::thread::{
    CapabilitySet, CapabilitySets, clear_ambient_capability_set, set_capabilities,
};
use signal_hook::consts::{SIGINT, SIGQUIT, SIGTSTP};

use crate::proxy;
use crate::sandbox::PROXY_INSIDE;

const SHELL: &str = "/bin/sh";
const NO_NETWORK: &str = "-";

fn forward(listener: TcpListener) {
    for connection in listener.incoming() {
        let tcp = match connection {
            Ok(tcp) => tcp,
            Err(error) => {
                tracing::warn!("the agent's connections stopped: {error}");
                return;
            }
        };
        match UnixStream::connect(PROXY_INSIDE) {
            Ok(unix) => {
                if let Err(error) = thread::Builder::new()
                    .name("connection".to_owned())
                    .spawn(move || proxy::relay(unix, tcp))
                {
                    tracing::warn!("cannot pass a connection on: {error}");
                }
            }
            Err(error) => tracing::warn!("the proxy cannot be reached: {error}"),
        }
    }
}

fn without_capabilities() -> io::Result<()> {
    clear_ambient_capability_set()?;
    set_capabilities(
        None,
        CapabilitySets {
            effective: CapabilitySet::empty(),
            permitted: CapabilitySet::empty(),
            inheritable: CapabilitySet::empty(),
        },
    )?;
    Ok(())
}

fn started(listen: &str) -> io::Result<Option<TcpListener>> {
    let terminal = [
        rustix::stdio::stdin(),
        rustix::stdio::stdout(),
        rustix::stdio::stderr(),
    ]
    .into_iter()
    .find(|fd| isatty(fd));
    if let Some(terminal) = terminal {
        rustix::process::setsid()?;
        rustix::process::ioctl_tiocsctty(terminal)?;
    }
    let listener = match listen {
        NO_NETWORK => None,
        address => Some(TcpListener::bind(address)?),
    };
    without_capabilities()?;
    for signal in [SIGINT, SIGQUIT, SIGTSTP] {
        signal_hook::flag::register(signal, Arc::new(AtomicBool::new(false)))?;
    }
    Ok(listener)
}

/// Inside the sandbox: makes its terminal the agent's, listens where the agent reaches its model's
/// host, gives up the one capability that needed, and runs the agent's command.
pub fn inside(listen: &str, command: &str) -> ExitCode {
    let started = started(listen);
    bande_log::init("bande-agent");
    let listener = match started {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("the sandbox cannot be started: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(listener) = listener
        && let Err(error) = thread::Builder::new()
            .name("forward".to_owned())
            .spawn(move || forward(listener))
    {
        tracing::error!("the agent's connections cannot be passed on: {error}");
        return ExitCode::FAILURE;
    }
    match Command::new(SHELL).arg("-c").arg(command).status() {
        Ok(status) => ExitCode::from(crate::sandbox::exit_code(status)),
        Err(error) => {
            tracing::error!("the agent cannot be started: {error}");
            ExitCode::FAILURE
        }
    }
}
