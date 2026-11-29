use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use bande_l10n::tr;
use serde_json::{Map, Value as Json, json};

const SANDBOXED: &str = "/run/bande-agent";
const AGENTS: &str = "org.bande.Agents";
const LINE: u64 = 4 * 1024 * 1024;

/// Who this adapter speaks for, as the command line says.
pub struct Broker {
    agent: String,
    remote: bool,
}

/// One connection to the broker, which has accepted the agent's name.
pub struct Connection {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

fn unavailable(message: String) -> Json {
    json!({ "error": "unavailable", "message": message })
}

fn runtime() -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(folder) = std::env::var_os("BANDE_RUNTIME") {
        return folder.into();
    }
    PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw()))
}

fn bus_address(path: &Path) -> String {
    let escaped: String = path
        .to_string_lossy()
        .bytes()
        .map(|byte| match byte {
            b'-' | b'_' | b'/' | b'.' | b'*' => char::from(byte).to_string(),
            _ if byte.is_ascii_alphanumeric() => char::from(byte).to_string(),
            _ => format!("%{byte:02x}"),
        })
        .collect();
    format!("unix:path={escaped}")
}

/// Has the session bus start the broker, which listens before it takes its name.
fn start_broker(bus: &Path) -> zbus::Result<()> {
    let connection =
        zbus::blocking::connection::Builder::address(bus_address(bus).as_str())?.build()?;
    zbus::blocking::fdo::DBusProxy::new(&connection)?
        .start_service_by_name(AGENTS.try_into()?, 0)?;
    Ok(())
}

fn reached() -> Result<UnixStream, Json> {
    if Path::new(SANDBOXED).exists() {
        return UnixStream::connect(SANDBOXED).map_err(|error| {
            unavailable(tr!(
                "Bande's agent broker cannot be reached: {error}",
                error = error
            ))
        });
    }
    let runtime = runtime();
    let socket = runtime.join("bande/agents");
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(stream);
    }
    start_broker(&runtime.join("bus")).map_err(|error| {
        unavailable(tr!(
            "Bande's agent broker cannot be started: {error}. Is bande-agent installed?",
            error = error
        ))
    })?;
    UnixStream::connect(&socket).map_err(|error| {
        unavailable(tr!(
            "Bande's agent broker cannot be reached: {error}",
            error = error
        ))
    })
}

impl Broker {
    /// Reads `--agent <name>` and `--remote`; nothing else is taken.
    pub fn from_words(words: &[String]) -> Option<Self> {
        let mut agent = None;
        let mut remote = std::env::var_os("SSH_CONNECTION").is_some();
        let mut words = words.iter();
        while let Some(word) = words.next() {
            match word.as_str() {
                "--agent" => agent = Some(words.next()?.clone()),
                "--remote" => remote = true,
                other => agent = Some(other.strip_prefix("--agent=")?.to_owned()),
            }
        }
        Some(Self {
            agent: agent.filter(|agent| !agent.trim().is_empty())?,
            remote,
        })
    }

    /// A new connection that the broker has accepted for the agent, or the broker's error.
    pub fn connect(&self) -> Result<Connection, Json> {
        let stream = reached()?;
        let reader = stream.try_clone().map(BufReader::new).map_err(|error| {
            unavailable(tr!(
                "Bande's agent broker cannot be reached: {error}",
                error = error
            ))
        })?;
        let mut connection = Connection { stream, reader };
        let mut hello = Map::new();
        hello.insert("agent".to_owned(), Json::String(self.agent.clone()));
        if self.remote {
            hello.insert("remote".to_owned(), Json::Bool(true));
        }
        let said = connection.exchange(&Json::Object(hello))?;
        match said.get("agent") {
            Some(_) => Ok(connection),
            None => Err(said
                .get("error")
                .cloned()
                .unwrap_or_else(|| unavailable(tr!("The agent broker did not answer")))),
        }
    }
}

impl Connection {
    /// What stops the call that waits on this connection; the broker keeps any job it began.
    pub fn stopper(&self) -> Option<UnixStream> {
        self.stream
            .try_clone()
            .inspect_err(|error| tracing::warn!("a call cannot be cancelled: {error}"))
            .ok()
    }

    fn exchange(&mut self, line: &Json) -> Result<Json, Json> {
        let lost = |error: std::io::Error| {
            unavailable(tr!(
                "The connection to the agent broker was lost: {error}",
                error = error
            ))
        };
        let mut written = line.to_string().into_bytes();
        written.push(b'\n');
        self.stream.write_all(&written).map_err(lost)?;
        let mut answer = Vec::new();
        let read = self
            .reader
            .by_ref()
            .take(LINE)
            .read_until(b'\n', &mut answer)
            .map_err(lost)?;
        if read == 0 {
            return Err(unavailable(tr!("The agent broker ended the connection")));
        }
        serde_json::from_slice(&answer)
            .map_err(|_| unavailable(tr!("The agent broker gave an answer that is not JSON")))
    }

    /// Calls one of the broker's tools: its answer, or the error it gave.
    pub fn call(&mut self, tool: &str, arguments: Json) -> Result<Json, Json> {
        let mut said = self.exchange(&json!({ "id": 1, "tool": tool, "arguments": arguments }))?;
        if let Some(answer) = said.get_mut("answer") {
            return Ok(answer.take());
        }
        match said.get_mut("error") {
            Some(error) => Err(error.take()),
            None => Err(unavailable(tr!("The agent broker did not answer"))),
        }
    }
}
