//! `bande-agentd`, the broker between the person's agents and Bande Intents
//! (`docs/architecture/intents/agents.md`). An agent reaches nothing but the intents its
//! permissions allow, and who it is, what it may do and which folders it reaches are the broker's,
//! never the agent's.

mod agents;
mod bus;
mod calls;
mod folders;
mod home;
mod log;
mod sets;
mod socket;
mod start;
mod tools;

use std::collections::{HashMap, HashSet};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bande_intents::{Dict, Manifests};
use bande_l10n::tr;
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

use crate::agents::{Agent, Agents};
use crate::calls::Calls;

pub const BUS: &str = "org.bande.Agents";
pub const PATH: &str = "/org/bande/Agents";
const IDLE: Duration = Duration::from_secs(60);
const DENIALS: u32 = 3;

pub(crate) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn was_stopped(agent: &str) -> String {
    tr!(
        "{agent} was stopped. Start it again in Settings.",
        agent = agent
    )
}

/// A connection of an agent, closed when it is stopped.
struct Link {
    agent: String,
    stream: UnixStream,
}

/// A sandboxed run, and the socket made for it alone.
pub(crate) struct Run {
    pub agent: String,
    pub socket: PathBuf,
    pub listener: Arc<std::os::unix::net::UnixListener>,
    pub scope: Option<String>,
}

#[derive(Default)]
struct Links {
    next: u64,
    connections: HashMap<u64, Link>,
    runs: HashMap<String, Run>,
    answered: HashSet<String>,
    started: HashMap<String, String>,
    busy: usize,
}

/// Everything the broker keeps while it runs.
pub(crate) struct Broker {
    pub session: Connection,
    pub agents: Mutex<Agents>,
    pub calls: Calls,
    links: Mutex<Links>,
    last: Mutex<Instant>,
    woken: Condvar,
}

/// Who is calling: which agent, and how it is connected. It comes from the socket the call came
/// in on, never from the agent.
#[derive(Debug, Clone)]
pub(crate) struct Caller {
    pub agent: String,
    pub sandboxed: bool,
    pub remote: bool,
}

impl Broker {
    pub fn touch(&self) {
        *locked(&self.last) = Instant::now();
        self.woken.notify_all();
    }

    /// Keeps the broker from ending while `work` runs.
    pub fn busy<T>(&self, work: impl FnOnce() -> T) -> T {
        locked(&self.links).busy += 1;
        let done = work();
        locked(&self.links).busy -= 1;
        self.touch();
        done
    }

    pub fn manifests(&self) -> Manifests {
        Manifests::installed()
    }

    pub fn agent(&self, name: &str) -> Result<Agent, String> {
        locked(&self.agents).get(name).cloned()
    }

    /// The agent and the limits its calls are passed with, read again for every call so a change
    /// in Settings counts at once.
    pub fn limits(&self, caller: &Caller) -> Result<(Agent, Dict), String> {
        let agent = self.agent(&caller.agent)?;
        if agent.stopped {
            return Err(was_stopped(&agent.name));
        }
        if agent.sandboxed != caller.sandboxed {
            return Err(tr!(
                "{agent} is not connected the way it was added.",
                agent = agent.name.clone()
            ));
        }
        let domains = sets::domains(&agent.permissions, !caller.remote);
        let mut limits = Dict::new();
        let mut put = |name: &str, value: Value<'_>| {
            if let Ok(value) = OwnedValue::try_from(value) {
                limits.insert(name.to_owned(), value);
            }
        };
        put("agent", Value::from(agent.name.as_str()));
        put("domains", Value::from(domains));
        if limits.len() != 2 {
            return Err(tr!(
                "The permissions of {agent} can’t be passed on.",
                agent = agent.name.clone()
            ));
        }
        Ok((agent, limits))
    }

    fn admitted(&self, agent: &str) -> Result<(), String> {
        match locked(&self.agents).get(agent) {
            Ok(found) if found.stopped => Err(was_stopped(agent)),
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn link(&self, agent: &str, stream: &UnixStream) -> Result<u64, String> {
        let stream = stream
            .try_clone()
            .map_err(|error| tr!("The connection can’t be kept: {error}", error = error))?;
        let mut links = locked(&self.links);
        self.admitted(agent)?;
        links.next += 1;
        let id = links.next;
        links.connections.insert(
            id,
            Link {
                agent: agent.to_owned(),
                stream,
            },
        );
        links.answered.insert(agent.to_owned());
        drop(links);
        self.changed();
        Ok(id)
    }

    fn unlink(&self, id: u64) {
        locked(&self.links).connections.remove(&id);
        self.changed();
        self.touch();
    }

    pub fn connected(&self, agent: &str) -> bool {
        let links = locked(&self.links);
        links.connections.values().any(|link| link.agent == agent)
            || links.runs.values().any(|run| run.agent == agent)
    }

    /// Lets a stopped agent connect again.
    pub fn restart(&self, agent: &str) {
        locked(&self.links).answered.remove(agent);
        let mut agents = locked(&self.agents);
        if let Ok(found) = agents.get_mut(agent)
            && (found.stopped || found.numbers.denials > 0)
        {
            found.stopped = false;
            found.numbers.denials = 0;
            if let Err(error) = agents.save() {
                tracing::warn!("{error}");
            }
        }
    }

    pub fn answered(&self, agent: &str) -> bool {
        locked(&self.links).answered.contains(agent)
    }

    /// Ends everything the agent has open: its connections, its runs and what was started for it.
    pub fn stop(&self, agent: &str) {
        {
            let mut agents = locked(&self.agents);
            if let Ok(found) = agents.get_mut(agent)
                && !found.stopped
            {
                found.stopped = true;
                if let Err(error) = agents.save() {
                    tracing::warn!("{error}");
                }
            }
        }
        let (runs, started) = {
            let mut links = locked(&self.links);
            for link in links
                .connections
                .values()
                .filter(|link| link.agent == agent)
            {
                if let Err(error) = link.stream.shutdown(std::net::Shutdown::Both) {
                    tracing::debug!("a connection was already closed: {error}");
                }
            }
            let ended: Vec<String> = links
                .runs
                .iter()
                .filter(|(_, run)| run.agent == agent)
                .map(|(token, _)| token.clone())
                .collect();
            let runs: Vec<Run> = ended
                .iter()
                .filter_map(|token| links.runs.remove(token))
                .collect();
            (runs, links.started.remove(agent))
        };
        for run in runs {
            start::end_run(&self.session, &run);
        }
        if let Some(unit) = started {
            start::stop_unit(&self.session, &unit);
        }
        for (_, call) in self.calls.list(agent) {
            if !call.has_ended() {
                call.stop();
            }
        }
        self.changed();
    }

    /// Counts a question that was not allowed; Stop This Agent, and the third of them, stop the
    /// agent.
    pub fn denied(&self, agent: &str, stop: bool) {
        let denials = {
            let mut agents = locked(&self.agents);
            let Ok(found) = agents.get_mut(agent) else {
                return;
            };
            found.numbers.denials += 1;
            let denials = found.numbers.denials;
            if let Err(error) = agents.save() {
                tracing::warn!("{error}");
            }
            denials
        };
        if stop || denials >= DENIALS {
            tracing::info!("an agent is stopped after it was denied");
            self.stop(agent);
        }
    }

    /// Keeps a run unless its agent is stopped or removed, which ends the run instead.
    pub fn add_run(&self, token: String, run: Run) -> Result<(), String> {
        let mut links = locked(&self.links);
        if let Err(error) = self.admitted(&run.agent) {
            drop(links);
            start::end_run(&self.session, &run);
            return Err(error);
        }
        links.runs.insert(token, run);
        drop(links);
        self.changed();
        Ok(())
    }

    pub fn end_run(&self, token: &str) {
        let run = locked(&self.links).runs.remove(token);
        if let Some(run) = run {
            start::end_run(&self.session, &run);
        }
        self.changed();
        self.touch();
    }

    pub fn started(&self, agent: &str, unit: String) {
        locked(&self.links).started.insert(agent.to_owned(), unit);
    }

    pub fn take_started(&self, agent: &str) -> Option<String> {
        locked(&self.links).started.remove(agent)
    }

    /// Tells Settings that what it shows of the agents changed.
    pub fn changed(&self) {
        let emitted = self
            .session
            .emit_signal(None::<&str>, PATH, BUS, "Changed", &());
        if let Err(error) = emitted {
            tracing::debug!("cannot tell that the agents changed: {error}");
        }
    }

    fn is_idle(&self) -> bool {
        let links = locked(&self.links);
        links.connections.is_empty()
            && links.runs.is_empty()
            && links.started.is_empty()
            && links.busy == 0
            && self.calls.running() == 0
    }

    fn wait_until_idle(&self) {
        let mut last = locked(&self.last);
        loop {
            let rest = IDLE.saturating_sub(last.elapsed());
            if rest.is_zero() {
                drop(last);
                if self.is_idle() {
                    return;
                }
                last = locked(&self.last);
                *last = Instant::now();
                continue;
            }
            last = self
                .woken
                .wait_timeout(last, rest)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
    }
}

fn folder() -> Result<PathBuf, String> {
    bande_xdg::state_home()
        .map(|state| state.join("bande/agents"))
        .ok_or_else(|| "neither XDG_STATE_HOME nor HOME is set".to_owned())
}

fn serve() -> Result<(), String> {
    let session = bande_bus::session().map_err(|error| error.to_string())?;
    let agents = Agents::open(folder()?).map_err(|error| error.to_string())?;
    let calls = Calls::from_logs(&agents);
    let broker = Arc::new(Broker {
        session: session.clone(),
        agents: Mutex::new(agents),
        calls,
        links: Mutex::default(),
        last: Mutex::new(Instant::now()),
        woken: Condvar::new(),
    });
    let listening = socket::listen(&broker)?;
    bus::serve(&broker)?;
    session
        .request_name(BUS)
        .map_err(|error| error.to_string())?;
    let bus = session.clone();
    let left = Arc::clone(&broker);
    std::thread::Builder::new()
        .name("bus".to_owned())
        .spawn(move || {
            bande_bus::serve_until_closed(&bus);
            tracing::warn!("the session bus closed");
            left.touch();
            std::process::exit(0);
        })
        .map_err(|error| error.to_string())?;
    broker.wait_until_idle();
    socket::close(&listening);
    if let Err(error) = session.release_name(BUS) {
        tracing::warn!("cannot let go of {BUS}: {error}");
    }
    Ok(())
}

/// The broker's `main`: serves until no agent is connected, nothing runs and nothing was asked
/// for a minute.
pub fn run() -> ExitCode {
    match serve() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}
