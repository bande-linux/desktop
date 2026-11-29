use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use bande_l10n::tr;
use zbus::blocking::Connection;

use crate::agents::{Agent, handle};
use crate::{Broker, Run};

const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
pub(crate) const SANDBOX: &str = "/usr/bin/bande-agent";
const BWRAP: &str = "/usr/bin/bwrap";
const TERMINAL: &str = "/usr/bin/bande-terminal";
const SHELL: &str = "/bin/sh";
const SCOPE_PREFIX: &str = "bande-agent-";
const NO_SUCH_UNIT: &str = "org.freedesktop.systemd1.NoSuchUnit";
const ANSWERS_WITHIN: Duration = Duration::from_secs(20);
const ENDS_WITHIN: Duration = Duration::from_secs(10);
const LOOKED_AT_EVERY: Duration = Duration::from_millis(250);
const ALIVE: [&str; 4] = ["activating", "active", "reloading", "deactivating"];

type UnitPath = zbus::zvariant::OwnedObjectPath;
type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    UnitPath,
    u32,
    String,
    UnitPath,
);

#[zbus::proxy(
    interface = "org.freedesktop.systemd1.Manager",
    default_service = "org.freedesktop.systemd1",
    default_path = "/org/freedesktop/systemd1"
)]
trait Units {
    fn stop_unit(&self, name: &str, mode: &str) -> zbus::Result<zbus::zvariant::OwnedObjectPath>;

    fn list_units_by_patterns(&self, states: &[&str], patterns: &[&str])
    -> zbus::Result<Vec<Unit>>;
}

pub fn stop_unit(session: &Connection, unit: &str) {
    let stopped =
        UnitsProxyBlocking::new(session).and_then(|units| units.stop_unit(unit, "replace"));
    match stopped {
        Ok(_) => {}
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == NO_SUCH_UNIT => {
            tracing::debug!("{unit} had already ended");
        }
        Err(error) => tracing::warn!("cannot stop {unit}: {error}"),
    }
}

/// Waits, at most `ENDS_WITHIN`, until no scope started for the agent with `token` is left, so
/// that nothing of it still writes in its home.
pub fn wait_until_ended(session: &Connection, token: &str) {
    let pattern = format!("{SCOPE_PREFIX}{token}-*.scope");
    let units = match UnitsProxyBlocking::new(session) {
        Ok(units) => units,
        Err(error) => {
            tracing::warn!("cannot follow the agent's scopes: {error}");
            return;
        }
    };
    let until = Instant::now() + ENDS_WITHIN;
    loop {
        match units.list_units_by_patterns(&ALIVE, &[&pattern]) {
            Ok(left) if left.is_empty() => return,
            Ok(_) if Instant::now() >= until => {
                tracing::warn!("the agent's scope had not ended after {ENDS_WITHIN:?}");
                return;
            }
            Ok(_) => std::thread::sleep(LOOKED_AT_EVERY),
            Err(error) => {
                tracing::warn!("cannot follow the agent's scopes: {error}");
                return;
            }
        }
    }
}

/// The scope a process runs in, if it is an agent's own; a service, a terminal or an app is never
/// stopped for an agent.
pub fn scope_of(process: u32) -> Option<String> {
    let groups = std::fs::read_to_string(format!("/proc/{process}/cgroup")).ok()?;
    let unit = groups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .rsplit('/')
        .next()?;
    (unit.starts_with(SCOPE_PREFIX) && unit.ends_with(".scope")).then(|| unit.to_owned())
}

/// Ends a sandboxed run: its socket, and the scope of the program that asked for it.
pub fn end_run(session: &Connection, run: &Run) {
    crate::socket::stop_listening(&run.listener);
    if let Some(folder) = run.socket.parent()
        && let Err(error) = std::fs::remove_dir_all(folder)
    {
        tracing::debug!("the run's folder was already gone: {error}");
    }
    if let Some(scope) = &run.scope {
        stop_unit(session, scope);
    }
}

/// Whether this computer can run agents in a sandbox: `bande-agent` and the bubblewrap it uses.
pub fn has_sandbox() -> bool {
    Path::new(SANDBOX).exists() && Path::new(BWRAP).exists()
}

fn command_of(agent: &Agent) -> Result<Vec<String>, String> {
    match agent.sandboxed {
        true if has_sandbox() => Ok(vec![
            SANDBOX.to_owned(),
            "run".to_owned(),
            agent.name.clone(),
        ]),
        true if Path::new(SANDBOX).exists() => Err(tr!(
            "Agents need bubblewrap to run in a sandbox. Install the bubblewrap package."
        )),
        true => Err(tr!(
            "Agents cannot run in a sandbox on this computer yet. Remove it and add it again without Run in a sandbox."
        )),
        false => Ok(vec![
            SHELL.to_owned(),
            "-c".to_owned(),
            agent.command.clone(),
        ]),
    }
}

/// Starts the agent once, in a scope of its own, and says whether it answered.
pub fn connect(broker: &Broker, agent: &Agent) -> Result<String, String> {
    let command = command_of(agent)?;
    broker.restart(&agent.name);
    let unit = format!("{SCOPE_PREFIX}{}-{}.scope", agent.token, handle()?);
    let started = Command::new(SYSTEMD_RUN)
        .args([
            "--user",
            "--scope",
            "--collect",
            "--quiet",
            "--unit",
            &unit,
            "--",
        ])
        .args(&command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = started.map_err(|error| {
        tr!(
            "{agent} cannot be started: {error}",
            agent = agent.name.clone(),
            error = error
        )
    })?;
    broker.started(&agent.name, unit.clone());
    let until = Instant::now() + ANSWERS_WITHIN;
    let mut answered = broker.answered(&agent.name);
    while !answered && Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            break;
        }
        std::thread::sleep(LOOKED_AT_EVERY);
        answered = broker.answered(&agent.name);
    }
    if let Some(unit) = broker.take_started(&agent.name) {
        stop_unit(&broker.session, &unit);
    }
    if let Err(error) = child.wait() {
        tracing::debug!("the agent's start was already reaped: {error}");
    }
    match answered {
        true => Ok(tr!("{agent} answered.", agent = agent.name.clone())),
        false => Err(tr!(
            "{agent} did not answer. Check the command, or use Open in Terminal to see what it says.",
            agent = agent.name.clone()
        )),
    }
}

/// Starts the agent in a terminal, where the person talks to it.
pub fn open_in_terminal(broker: &Broker, agent: &Agent) -> Result<(), String> {
    let command = command_of(agent)?;
    broker.restart(&agent.name);
    let mut child = Command::new(TERMINAL)
        .arg("-e")
        .args(&command)
        .stdin(Stdio::null())
        .spawn()
        .map_err(|error| tr!("The terminal cannot be opened: {error}", error = error))?;
    std::thread::spawn(move || {
        if let Err(error) = child.wait() {
            tracing::debug!("the terminal was already reaped: {error}");
        }
    });
    Ok(())
}
