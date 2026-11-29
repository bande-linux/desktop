use std::path::{Path, PathBuf};
use std::sync::Arc;

use bande_l10n::tr;
use serde_json::{Value as Json, json};
use zbus::fdo;
use zbus::message::Header;

use crate::agents::Agent;
use crate::sets::{Level, SETS};
use crate::{Broker, PATH, folders, home, locked, log, socket, start};

const MOST_LOGGED: usize = 1000;

struct Agents(Arc<Broker>);

/// The program behind a caller, if it runs as one of the person's own, outside any sandbox.
fn program(bus: &zbus::blocking::Connection, sender: &str) -> Option<(u32, PathBuf)> {
    let name = zbus::names::BusName::try_from(sender.to_owned()).ok()?;
    let process = bande_bus::connected_process(bus, name).ok()??;
    let root = format!("/proc/{}", process.pid);
    let same = std::fs::read_link(format!("{root}/ns/mnt")).ok()?
        == std::fs::read_link("/proc/self/ns/mnt").ok()?;
    let sandboxed = Path::new(&format!("{root}/root/.flatpak-info")).exists();
    let executable = std::fs::read_link(format!("{root}/exe")).ok()?;
    (same && !sandboxed).then_some((process.pid, executable))
}

fn refused() -> fdo::Error {
    fdo::Error::AccessDenied(tr!("A program in a sandbox cannot change agents"))
}

fn shown(agent: &Agent, connected: bool) -> Json {
    let permissions: Vec<Json> = SETS
        .iter()
        .map(|set| {
            let permission = agent.permission(set.id);
            let level = permission.map_or(Level::Off, |permission| permission.level);
            json!({
                "set": set.id,
                "title": set.title.tr(),
                "reads": set.reads.tr(),
                "changes": set.changes.map(|changes| changes.tr()),
                "folders": set.folders,
                "level": level,
                "ask": permission.is_some_and(|permission| permission.ask),
                "foreign": permission.map_or(agent.sandboxed, |permission| permission.foreign),
                "given": permission.map(|permission| {
                    permission.folders.iter().map(|folder| folder.path.clone()).collect::<Vec<_>>()
                }).unwrap_or_default(),
            })
        })
        .collect();
    json!({
        "name": agent.name,
        "command": agent.command,
        "sandboxed": agent.sandboxed,
        "host": agent.host,
        "connected": connected,
        "stopped": agent.stopped,
        "permissions": permissions,
    })
}

impl Agents {
    async fn admit(&self, header: &Header<'_>) -> fdo::Result<(u32, PathBuf)> {
        let sender = header.sender().ok_or_else(refused)?.to_string();
        let bus = self.0.session.clone();
        blocking::unblock(move || program(&bus, &sender))
            .await
            .ok_or_else(refused)
    }

    async fn work<T: Send + 'static>(
        &self,
        header: &Header<'_>,
        work: impl FnOnce(&Arc<Broker>, (u32, PathBuf)) -> Result<T, String> + Send + 'static,
    ) -> fdo::Result<T> {
        let caller = self.admit(header).await?;
        let broker = Arc::clone(&self.0);
        blocking::unblock(move || broker.busy(|| work(&broker, caller)))
            .await
            .map_err(fdo::Error::Failed)
    }
}

#[zbus::interface(name = "org.bande.Agents")]
impl Agents {
    /// The agents, their permissions and whether each is connected, as JSON.
    async fn agents(&self, #[zbus(header)] header: Header<'_>) -> fdo::Result<String> {
        self.work(&header, |broker, _| {
            let list = locked(&broker.agents).list.clone();
            let shown: Vec<Json> = list
                .iter()
                .map(|agent| shown(agent, broker.connected(&agent.name)))
                .collect();
            Ok(Json::Array(shown).to_string())
        })
        .await
    }

    async fn add(
        &self,
        name: String,
        command: String,
        sandboxed: bool,
        host: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            if sandboxed && !start::has_sandbox() {
                return Err(tr!(
                    "Agents cannot run in a sandbox on this computer yet. Turn off Run in a sandbox to add it."
                ));
            }
            locked(&broker.agents).add(&name, &command, sandboxed, &host)?;
            broker.changed();
            Ok(())
        })
        .await
    }

    /// Stops the agent, forgets its permissions and deletes its private home; what it did stays,
    /// under its name.
    async fn remove(&self, name: String, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            let agent = broker.agent(&name)?;
            broker.stop(&name);
            start::wait_until_ended(&broker.session, &agent.token);
            home::forget(&agent.token)?;
            locked(&broker.agents).remove(&name)?;
            broker.restart(&name);
            broker.changed();
            Ok(())
        })
        .await
    }

    async fn permit(
        &self,
        name: String,
        set: String,
        level: String,
        ask: bool,
        foreign: bool,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            let level = Level::from_word(&level)
                .ok_or_else(|| tr!("A permission is off, read or change."))?;
            locked(&broker.agents).permit(&name, &set, level, ask, foreign)?;
            broker.changed();
            Ok(())
        })
        .await
    }

    async fn add_folder(
        &self,
        name: String,
        path: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            broker.agent(&name)?;
            let folder =
                folders::folder(&broker.session, &broker.manifests(), &PathBuf::from(path))?;
            locked(&broker.agents).add_folder(&name, folder)?;
            broker.changed();
            Ok(())
        })
        .await
    }

    async fn remove_folder(
        &self,
        name: String,
        path: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            locked(&broker.agents).remove_folder(&name, &PathBuf::from(path))?;
            broker.changed();
            Ok(())
        })
        .await
    }

    /// Ends everything the agent has open.
    async fn stop(&self, name: String, #[zbus(header)] header: Header<'_>) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            broker.agent(&name)?;
            broker.stop(&name);
            Ok(())
        })
        .await
    }

    /// Starts the agent once and says whether it answered.
    async fn connect(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<String> {
        self.work(&header, move |broker, _| {
            start::connect(broker, &broker.agent(&name)?)
        })
        .await
    }

    async fn open_in_terminal(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        self.work(&header, move |broker, _| {
            start::open_in_terminal(broker, &broker.agent(&name)?)
        })
        .await
    }

    /// What agents did and asked for, the newest first, as JSON; every agent's when `name` is
    /// empty.
    async fn log(
        &self,
        name: String,
        count: u32,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<String> {
        self.work(&header, move |broker, _| {
            let folder = locked(&broker.agents).folder().to_path_buf();
            let mut entries: Vec<log::Entry> = log::read_all(&folder)
                .into_iter()
                .filter(|entry| name.is_empty() || entry.agent == name)
                .map(|mut entry| {
                    if entry.outcome == log::Outcome::Begun
                        && broker
                            .calls
                            .get(&entry.agent, &entry.id)
                            .is_none_or(|call| call.has_ended())
                    {
                        entry.outcome = log::Outcome::Interrupted;
                    }
                    entry
                })
                .collect();
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.made));
            entries.truncate(
                usize::try_from(count)
                    .unwrap_or(MOST_LOGGED)
                    .min(MOST_LOGGED),
            );
            serde_json::to_string(&entries).map_err(|error| error.to_string())
        })
        .await
    }

    /// Makes the socket of one sandboxed run, for `bande-agent run` only, and names the agent's
    /// private home. The run ends when its caller leaves the bus.
    #[zbus(out_args("socket", "run", "command", "host", "folders", "home"))]
    async fn run(
        &self,
        name: String,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<(String, String, String, String, Vec<String>, String)> {
        let sender = header
            .sender()
            .map(|sender| sender.to_string())
            .unwrap_or_default();
        let (process, program) = self.admit(&header).await?;
        if program != Path::new(start::SANDBOX) {
            return Err(fdo::Error::AccessDenied(tr!(
                "Only the sandbox can start a run"
            )));
        }
        let broker = Arc::clone(&self.0);
        blocking::unblock(move || {
            let agent = broker.agent(&name)?;
            if !agent.sandboxed {
                return Err(tr!(
                    "{agent} does not run in a sandbox.",
                    agent = agent.name
                ));
            }
            let home = home::of(&agent.token)?;
            let scope = start::scope_of(process);
            let (run, socket) = socket::listen_for_run(&broker, &agent.name, scope)?;
            if let Err(error) = watch_run(&broker, &sender, &run) {
                broker.end_run(&run);
                return Err(error);
            }
            let folders = agent
                .permissions
                .iter()
                .filter(|permission| permission.level != Level::Off)
                .flat_map(|permission| permission.folders.iter())
                .map(|folder| folder.path.to_string_lossy().into_owned())
                .collect();
            Ok((
                socket.to_string_lossy().into_owned(),
                run,
                agent.command,
                agent.host,
                folders,
                home.to_string_lossy().into_owned(),
            ))
        })
        .await
        .map_err(fdo::Error::Failed)
    }
}

fn watch_run(broker: &Arc<Broker>, sender: &str, run: &str) -> Result<(), String> {
    let (broker, sender, run) = (Arc::clone(broker), sender.to_owned(), run.to_owned());
    let watched = std::thread::Builder::new()
        .name("run".to_owned())
        .spawn(move || {
            let left = zbus::blocking::fdo::DBusProxy::new(&broker.session).and_then(|proxy| {
                let mut changes =
                    proxy.receive_name_owner_changed_with_args(&[(0, sender.as_str())])?;
                let name = zbus::names::BusName::try_from(sender.clone())?;
                if proxy.name_has_owner(name)? {
                    changes.next();
                }
                Ok(())
            });
            if let Err(error) = left {
                tracing::warn!("cannot follow a run: {error}");
            }
            broker.end_run(&run);
        });
    watched.map(|_| ()).map_err(|error| error.to_string())
}

pub fn serve(broker: &Arc<Broker>) -> Result<(), String> {
    broker
        .session
        .object_server()
        .at(PATH, Agents(Arc::clone(broker)))
        .map(|_| ())
        .map_err(|error| error.to_string())
}
