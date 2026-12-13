use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use bande_intents::Refusal;
use bande_l10n::tr;
use serde_json::{Map, Value as Json, json};
use zbus::blocking::Connection;

const MCP: &str = "/usr/bin/bande-mcp";
const SKILL: &str = "/usr/share/bande/skills/bande-desktop";
const CLIENTS: &str = "bande/agents.d";
const SERVER: &str = "bande";
const VERSION: &str = "2026-07-28";

fn usage() -> Refusal {
    Refusal::invalid(
        "agent",
        vec![
            "bande agent add <name> [--sandbox] [--host <host:port>] [--client <id>] [<command>…]"
                .to_owned(),
            "bande agent test <name>".to_owned(),
            "bande agent skill <folder>".to_owned(),
        ],
    )
}

/// Carries out `bande agent …`.
pub fn run(
    connect: impl FnOnce() -> zbus::Result<Connection>,
    words: &[String],
) -> Result<String, Refusal> {
    match words {
        [add, rest @ ..] if add == "add" => self::add(connect, rest),
        [test, name] if test == "test" => self::test(name),
        [skill, folder] if skill == "skill" => copy_skill(Path::new(folder)),
        _ => Err(usage()),
    }
}

fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_./=:@".contains(&byte));
    match plain {
        true => word.to_owned(),
        false => format!("'{}'", word.replace('\'', r"'\''")),
    }
}

fn server(name: &str) -> Json {
    json!({ "command": MCP, "args": ["--agent", name] })
}

/// How a client is set up, as `bande/agents.d/<id>.json` in the data directories says: the
/// command that starts it with only these tools, its configuration file and the key of its
/// servers there.
struct Client {
    command: String,
    config: PathBuf,
    key: Vec<String>,
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
}

impl Client {
    fn read(id: &str) -> Result<Self, Refusal> {
        let plain = !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
            && !id.starts_with('.');
        if !plain {
            return Err(Refusal::invalid("client", vec![tr!("a client's id")]));
        }
        let path = bande_xdg::data_dirs()
            .into_iter()
            .map(|folder| folder.join(CLIENTS).join(format!("{id}.json")))
            .find(|path| path.is_file())
            .ok_or_else(|| {
                Refusal::not_found(tr!(
                    "No client is described as “{client}”. A client’s package puts {file} in a data folder, or you do.",
                    client = id,
                    file = format!("{CLIENTS}/{id}.json")
                ))
            })?;
        let broken = |path: &Path| {
            Refusal::failed(tr!(
                "{file} does not describe a client: it needs “command”, “config” and “key”.",
                file = path.display().to_string()
            ))
        };
        let bytes = fs::read(&path).map_err(|error| {
            Refusal::failed(tr!(
                "{file} can’t be read: {error}",
                file = path.display().to_string(),
                error = error
            ))
        })?;
        let said: Json = serde_json::from_slice(&bytes).map_err(|_| broken(&path))?;
        let (Some(command), Some(config), Some(key)) = (
            said["command"].as_str(),
            said["config"].as_str(),
            said["key"].as_str(),
        ) else {
            return Err(broken(&path));
        };
        let config = match config.strip_prefix("~/") {
            Some(rest) => home().ok_or_else(|| broken(&path))?.join(rest),
            None => PathBuf::from(config),
        };
        if !config.is_absolute() || key.is_empty() {
            return Err(broken(&path));
        }
        Ok(Self {
            command: command.to_owned(),
            config,
            key: key.split('.').map(str::to_owned).collect(),
        })
    }

    /// The client's configuration with the agent's server in it, keeping everything else.
    fn configured(&self, name: &str) -> Result<Json, Refusal> {
        let written = match fs::read(&self.config) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
            Err(error) => {
                return Err(Refusal::failed(tr!(
                    "{file} can’t be read: {error}",
                    file = self.config.display().to_string(),
                    error = error
                )));
            }
        };
        let not_json = || {
            Refusal::failed(tr!(
                "{file} is not plain JSON, so it is left as it is. Add the server to it yourself.",
                file = self.config.display().to_string()
            ))
        };
        let mut config: Json = serde_json::from_slice(&written).map_err(|_| not_json())?;
        let mut servers = &mut config;
        for key in &self.key {
            let Json::Object(fields) = servers else {
                return Err(not_json());
            };
            servers = fields
                .entry(key.clone())
                .or_insert_with(|| Json::Object(Map::new()));
        }
        let Json::Object(servers) = servers else {
            return Err(not_json());
        };
        servers.insert(SERVER.to_owned(), server(name));
        Ok(config)
    }

    /// Shows the change and writes it after a yes.
    fn offer(&self, name: &str) -> Result<String, Refusal> {
        self.configured(name)?;
        let file = self.config.display().to_string();
        let entry = json!({ SERVER: server(name) });
        let mut out = io::stdout();
        let asked = writeln!(
            out,
            "{}\n{entry:#}",
            tr!(
                "In {file}, under “{key}”:",
                file = file.clone(),
                key = self.key.join(".")
            )
        )
        .and_then(|()| write!(out, "{} ", tr!("Write this? [y/N]")))
        .and_then(|()| out.flush());
        let mut answer = String::new();
        let answered = asked.and_then(|()| io::stdin().lock().read_line(&mut answer));
        if let Err(error) = answered {
            return Err(Refusal::failed(error.to_string()));
        }
        let answer = answer.trim().to_lowercase();
        if answer != "y" && answer != tr!(context = "the answer yes", "y") {
            return Ok(tr!("{file} was left as it was.", file = file));
        }
        let contents = format!("{:#}\n", self.configured(name)?);
        if let Some(folder) = self.config.parent() {
            fs::create_dir_all(folder).map_err(|error| Refusal::failed(error.to_string()))?;
        }
        bande_xdg::replace_file(&self.config, contents).map_err(|error| {
            Refusal::failed(tr!(
                "{file} can’t be written: {error}",
                file = file.clone(),
                error = error
            ))
        })?;
        Ok(tr!("{file} now starts the agent's server.", file = file))
    }
}

fn agents(
    connection: &Connection,
    method: &str,
    body: &(&str, &str, bool, &str),
) -> Result<(), Refusal> {
    connection
        .call_method(
            Some("org.bande.Agents"),
            "/org/bande/Agents",
            Some("org.bande.Agents"),
            method,
            body,
        )
        .map(|_| ())
        .map_err(|error| match bande_bus::is_unowned(&error) {
            true => Refusal::unavailable(tr!("Install bande-agent to connect agents.")),
            false => Refusal::from(error),
        })
}

fn add(
    connect: impl FnOnce() -> zbus::Result<Connection>,
    words: &[String],
) -> Result<String, Refusal> {
    let mut name = None;
    let mut sandboxed = false;
    let mut host = String::new();
    let mut client = None;
    let mut command = Vec::new();
    let mut words = words.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "--sandbox" if command.is_empty() => sandboxed = true,
            "--host" if command.is_empty() => host = words.next().ok_or_else(usage)?.clone(),
            "--client" if command.is_empty() => {
                client = Some(Client::read(words.next().ok_or_else(usage)?)?);
            }
            _ if name.is_none() => name = Some(word.clone()),
            _ => command.push(word.clone()),
        }
    }
    let name = name.ok_or_else(usage)?;
    let command = match (command.is_empty(), &client) {
        (false, _) => command.join(" "),
        (true, Some(client)) => client.command.clone(),
        (true, None) => return Err(usage()),
    };
    let connection = connect().map_err(Refusal::from)?;
    agents(&connection, "Add", &(&name, &command, sandboxed, &host))?;
    let mut text = [
        tr!(
            "{agent} is added. Give it permissions in Settings, under Agents.",
            agent = name.clone()
        ),
        format!("{MCP} --agent {}", shell_word(&name)),
        json!({ "mcpServers": { SERVER: server(&name) } }).to_string(),
        tr!(
            "For an agent with a shell, the skill is in {folder}",
            folder = format!("{SKILL}/")
        ),
    ]
    .join("\n");
    if let Some(client) = client {
        text.push('\n');
        match client.offer(&name) {
            Ok(offered) => text.push_str(&offered),
            Err(refusal) => {
                text.push_str(&refusal.message);
                return Err(Refusal {
                    message: text,
                    ..refusal
                });
            }
        }
    }
    Ok(text)
}

/// A client of the agent's server, as an agent program would be.
struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    asked: u64,
}

impl Session {
    fn start(name: &str) -> Result<Self, Refusal> {
        let mut child = Command::new(MCP)
            .args(["--agent", name])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|error| {
                Refusal::unavailable(tr!(
                    "{program} can’t be started: {error}. Install bande-agent.",
                    program = MCP,
                    error = error
                ))
            })?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(Refusal::failed(tr!("The server can’t be talked to")));
        };
        Ok(Self {
            child,
            input: Some(input),
            output: BufReader::new(output),
            asked: 0,
        })
    }

    fn request(&mut self, method: &str, params: Json) -> Result<Json, Refusal> {
        self.asked += 1;
        let lost =
            |error: io::Error| Refusal::failed(tr!("The server stopped: {error}", error = error));
        let line =
            json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params });
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| Refusal::failed(tr!("The server can’t be talked to")))?;
        writeln!(input, "{line}").map_err(lost)?;
        let mut answer = String::new();
        if self.output.read_line(&mut answer).map_err(lost)? == 0 {
            return Err(Refusal::failed(tr!("The server ended without an answer")));
        }
        let answer: Json = serde_json::from_str(&answer)
            .map_err(|_| Refusal::failed(tr!("The server gave an answer that is not JSON")))?;
        match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(Refusal::failed(
                answer["error"]["message"].as_str().unwrap_or_default(),
            )),
        }
    }

    fn call(&mut self, tool: &str, arguments: Json) -> Result<Json, Refusal> {
        let result = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )?;
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        let said: Json = serde_json::from_str(text).unwrap_or_else(|_| json!({ "message": text }));
        match result["isError"].as_bool() {
            Some(true) => Err(Refusal::failed(said["message"].as_str().unwrap_or(text))),
            _ => Ok(said),
        }
    }

    fn finished(&mut self, tool: &str, arguments: Json) -> Result<Json, Refusal> {
        let mut said = self.call(tool, arguments)?;
        loop {
            let Some(job) = said["job"]
                .as_str()
                .filter(|_| said["state"].is_string())
                .map(str::to_owned)
            else {
                return Ok(said);
            };
            said = self.call("job", json!({ "job": job }))?;
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.input.take());
        if let Err(error) = self.child.wait() {
            tracing::debug!("the server was already reaped: {error}");
        }
    }
}

/// Starts the agent's server as its program would, lists its tools, finds, makes a note and
/// undoes it.
fn test(name: &str) -> Result<String, Refusal> {
    let mut done = Vec::new();
    let failed = |done: &[String], refusal: Refusal| {
        let mut text = done.join("\n");
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&refusal.message);
        Refusal {
            message: text,
            ..refusal
        }
    };
    let mut session = Session::start(name).map_err(|refusal| failed(&done, refusal))?;
    let steps = (|| -> Result<(), Refusal> {
        session.request(
            "initialize",
            json!({ "protocolVersion": VERSION, "capabilities": {}, "clientInfo": { "name": "bande agent test", "version": env!("CARGO_PKG_VERSION") } }),
        )?;
        let listed = session.request("tools/list", json!({}))?;
        let tools: Vec<&str> = listed["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        done.push(tr!("Tools: {tools}", tools = tools.join(", ")));
        let found = session.call("find", json!({}))?;
        let things: usize = found["found"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|kind| kind["things"].as_array().map_or(0, Vec::len))
            .sum();
        done.push(tr!("Found: {count}", count = things.to_string()));
        let made = session.finished(
            "run",
            json!({ "intent": "notes.create", "arguments": {
                "title": tr!("Test of {agent}", agent = name),
                "body": tr!("Made by “bande agent test” and undone at once."),
            } }),
        )?;
        let receipt = made["receipt"].as_str().unwrap_or_default().to_owned();
        done.push(made["summary"].as_str().unwrap_or_default().to_owned());
        let undone = session.finished("undo", json!({ "receipt": receipt }))?;
        done.push(undone["summary"].as_str().unwrap_or_default().to_owned());
        Ok(())
    })();
    match steps {
        Ok(()) => Ok(done.join("\n")),
        Err(refusal) => Err(failed(&done, refusal)),
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        match entry.file_type()?.is_dir() {
            true => copy_tree(&entry.path(), &target)?,
            false => {
                fs::copy(entry.path(), target)?;
            }
        }
    }
    Ok(())
}

fn copy_skill(folder: &Path) -> Result<String, Refusal> {
    let skill = Path::new(SKILL);
    let to = folder.join(skill.file_name().unwrap_or_default());
    copy_tree(skill, &to).map_err(|error| {
        Refusal::failed(tr!(
            "The skill can’t be copied to {folder}: {error}",
            folder = to.display().to_string(),
            error = error
        ))
    })?;
    Ok(tr!(
        "The skill is in {folder}",
        folder = to.display().to_string()
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn a_client_s_config_gains_the_server_in_sorted_order_and_what_is_not_json_is_refused() {
        let place = tempfile::tempdir().unwrap();
        let config = place.path().join("client.json");
        let client = |key: Vec<&str>| Client {
            command: "a-client".to_owned(),
            config: config.clone(),
            key: key.into_iter().map(str::to_owned).collect(),
        };
        fs::write(
            &config,
            r#"{"zLast": 1, "mcpServers": {"other": {"command": "x"}}, "aFirst": [true]}"#,
        )
        .unwrap();
        let written =
            serde_json::to_string(&client(vec!["mcpServers"]).configured("Aide").unwrap()).unwrap();
        assert_eq!(
            written,
            r#"{"aFirst":[true],"mcpServers":{"bande":{"args":["--agent","Aide"],"command":"/usr/bin/bande-mcp"},"other":{"command":"x"}},"zLast":1}"#
        );

        fs::write(&config, r#"{"custom": {"on": 1}}"#).unwrap();
        let written = serde_json::to_string(
            &client(vec!["custom", "servers"])
                .configured("Aide")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            written,
            r#"{"custom":{"on":1,"servers":{"bande":{"args":["--agent","Aide"],"command":"/usr/bin/bande-mcp"}}}}"#
        );

        fs::write(&config, "{ nothing more follows: ").unwrap();
        assert!(client(Vec::new()).configured("Aide").is_err());

        fs::remove_file(&config).unwrap();
        let written =
            serde_json::to_string(&client(vec!["mcpServers"]).configured("Aide").unwrap()).unwrap();
        assert_eq!(
            written,
            r#"{"mcpServers":{"bande":{"args":["--agent","Aide"],"command":"/usr/bin/bande-mcp"}}}"#
        );
    }
}
