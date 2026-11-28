mod filter;
mod host;
mod inside;
mod proxy;
mod sandbox;
mod signals;
mod terminal;

use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::ExitCode;

use bande_l10n::tr;
use bande_notify::Urgency;
use bande_notify::client::{self, Request};
use zbus::blocking::Connection;

pub use host::Host;
pub use inside::inside;
pub use sandbox::{HELPER, Sandbox};

const BROKER: &str = "org.bande.Agents";
const BROKER_PATH: &str = "/org/bande/Agents";
const HOMES: &str = "bande/agent-homes";
const RUNS: &str = "bande";
const ICON: &str = "network-transmit-symbolic";

type Run = (String, String, String, String, Vec<String>);

fn refused(error: zbus::Error) -> String {
    match error {
        zbus::Error::MethodError(_, Some(message), _) => message,
        error => tr!(
            "The agent cannot be started: {error}",
            error = error.to_string()
        ),
    }
}

/// The folder name an agent's home is kept under: its name, with what a file name cannot hold
/// written as `%` and its hexadecimal bytes.
fn home_name(agent: &str) -> String {
    agent
        .bytes()
        .enumerate()
        .map(|(index, byte)| match byte {
            b'.' if index == 0 => "%2E".to_owned(),
            byte if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b' ') => {
                char::from(byte).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

fn private_folder(folder: &PathBuf) -> Result<(), String> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(folder)
        .map_err(|error| {
            tr!(
                "The agent’s home cannot be made: {error}",
                error = error.to_string()
            )
        })
}

fn tell_first_connection(session: &Connection, agent: &str, host: &Host) {
    let summary = tr!(
        "{agent} is sending to {host}",
        agent = agent.to_owned(),
        host = host.to_string()
    );
    let body = tr!(
        "What {agent} reads goes to {host}, under whichever account its program uses.",
        agent = agent.to_owned(),
        host = host.to_string()
    );
    let told = client::notify(
        session,
        &Request {
            app_name: &tr!("Agents"),
            replaces_id: 0,
            app_icon: ICON,
            summary: &summary,
            body: &body,
            actions: &[],
            urgency: Urgency::Normal,
            sound: None,
            desktop_entry: None,
        },
    );
    if let Err(error) = told {
        tracing::warn!("cannot say that {agent} reaches {host}: {error}");
    }
}

fn run_agent(agent: &str) -> Result<u8, String> {
    let session = bande_bus::session().map_err(refused)?;
    let (socket, run, command, host, folders): Run = session
        .call_method(Some(BROKER), BROKER_PATH, Some(BROKER), "Run", &(agent,))
        .and_then(|reply| reply.body().deserialize())
        .map_err(refused)?;
    let host = Host::parse(&host)?;
    let person_home = std::env::home_dir().ok_or_else(|| tr!("Your home folder is not known."))?;
    let home = bande_xdg::data_home()
        .ok_or_else(|| tr!("Your home folder is not known."))?
        .join(HOMES)
        .join(home_name(agent));
    private_folder(&home)?;
    let runtime = bande_xdg::runtime_dir().ok_or_else(|| tr!("XDG_RUNTIME_DIR is not set."))?;
    let sandbox = Sandbox {
        helper: PathBuf::from(HELPER),
        broker: PathBuf::from(socket),
        command,
        host: host.clone(),
        folders: folders.into_iter().map(PathBuf::from).collect(),
        home,
        person_home,
        run: runtime
            .join(RUNS)
            .join(format!("sandbox-{}", home_name(&run))),
    };
    let (told, agent) = (session.clone(), agent.to_owned());
    let first = move || {
        if let Some(host) = &host {
            tell_first_connection(&told, &agent, host);
        }
    };
    sandbox.launch(first)
}

/// `bande-agent run <name>`: runs the agent the person added under `name` in its sandbox, for as
/// long as it runs.
pub fn run(agent: &str) -> ExitCode {
    match run_agent(agent) {
        Ok(code) => ExitCode::from(code),
        Err(text) => {
            eprintln!("{text}");
            ExitCode::FAILURE
        }
    }
}
