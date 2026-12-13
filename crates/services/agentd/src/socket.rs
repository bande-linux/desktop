use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bande_l10n::tr;
use serde_json::{Value as Json, json};

use crate::agents::{handle, private_folder};
use crate::tools::Request;
use crate::{Broker, Caller, Run, locked, tools};

/// The longest line a client may send: a whole note or draft, and what names it.
const LINE: u64 = 2 * 1024 * 1024;
const HELLO: &str = r#"{"agent": "…"}"#;

pub struct Listening {
    path: PathBuf,
    listener: Arc<UnixListener>,
}

fn runtime() -> Result<PathBuf, String> {
    bande_xdg::runtime_dir()
        .map(|runtime| runtime.join("bande"))
        .ok_or_else(|| "XDG_RUNTIME_DIR is not set".to_owned())
}

fn bound(path: &Path) -> Result<UnixListener, String> {
    if UnixStream::connect(path).is_ok() {
        return Err(format!("another broker listens on {}", path.display()));
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot clear {}: {error}", path.display())),
    }
    let listener = UnixListener::bind(path)
        .map_err(|error| format!("cannot listen on {}: {error}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("cannot keep {} private: {error}", path.display()))?;
    Ok(listener)
}

/// Listens for direct connections, whose first line names the agent.
pub fn listen(broker: &Arc<Broker>) -> Result<Listening, String> {
    let folder = runtime()?;
    private_folder(&folder)
        .map_err(|error| format!("cannot make {}: {error}", folder.display()))?;
    let path = folder.join("agents");
    let listener = Arc::new(bound(&path)?);
    accept(broker, &listener, None)?;
    Ok(Listening { path, listener })
}

pub fn close(listening: &Listening) {
    stop_listening(&listening.listener);
    if let Err(error) = fs::remove_file(&listening.path) {
        tracing::debug!("the socket was already gone: {error}");
    }
}

pub fn stop_listening(listener: &UnixListener) {
    if let Err(error) = rustix::net::shutdown(listener, rustix::net::Shutdown::Both) {
        tracing::debug!("a socket stopped listening already: {error}");
    }
}

/// Makes the socket of one sandboxed run of `agent`: everything that connects to it is that run.
pub fn listen_for_run(
    broker: &Arc<Broker>,
    agent: &str,
    scope: Option<String>,
) -> Result<(String, PathBuf), String> {
    let token = handle()?;
    let folder = runtime()?.join("runs").join(&token);
    private_folder(&folder)
        .map_err(|error| tr!("The run can’t be made: {error}", error = error))?;
    let path = folder.join("socket");
    let listener = Arc::new(bound(&path)?);
    let caller = Caller {
        agent: agent.to_owned(),
        sandboxed: true,
        remote: false,
    };
    accept(broker, &listener, Some(caller))?;
    broker.add_run(
        token.clone(),
        Run {
            agent: agent.to_owned(),
            socket: path.clone(),
            listener,
            scope,
        },
    )?;
    Ok((token, path))
}

fn accept(
    broker: &Arc<Broker>,
    listener: &Arc<UnixListener>,
    run: Option<Caller>,
) -> Result<(), String> {
    let broker = Arc::clone(broker);
    let listener = Arc::clone(listener);
    std::thread::Builder::new()
        .name("listen".to_owned())
        .spawn(move || {
            for stream in listener.incoming() {
                let stream = match stream {
                    Ok(stream) => stream,
                    Err(error) => {
                        tracing::debug!("stopped listening: {error}");
                        return;
                    }
                };
                if !is_own(&stream) {
                    tracing::warn!("refused a connection of another user");
                    continue;
                }
                let (broker, run) = (Arc::clone(&broker), run.clone());
                let started = std::thread::Builder::new()
                    .name("agent".to_owned())
                    .spawn(move || serve(&broker, stream, run));
                if let Err(error) = started {
                    tracing::warn!("cannot answer an agent: {error}");
                }
            }
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn is_own(stream: &UnixStream) -> bool {
    rustix::net::sockopt::socket_peercred(stream)
        .is_ok_and(|peer| peer.uid == rustix::process::getuid())
}

fn send(stream: &mut UnixStream, answer: &Json) -> bool {
    let mut line = answer.to_string().into_bytes();
    line.push(b'\n');
    stream.write_all(&line).is_ok()
}

/// Everything the requests of one connection write with: their answers and the progress its
/// calls report while a caller waits.
#[derive(Clone)]
struct Answering(Arc<Mutex<UnixStream>>);

impl Answering {
    fn says(&self, answer: &Json) -> bool {
        send(&mut locked(&self.0), answer)
    }
}

/// The requests of one connection that are being answered, by their id, so that a later line can
/// stop one.
#[derive(Default)]
struct Open(std::sync::Mutex<HashMap<String, Arc<Request>>>);

impl Open {
    fn key(id: &Json) -> String {
        id.to_string()
    }

    /// Remembers a request that a later line can stop. One without an id is never remembered:
    /// none can be told apart to stop. A second request with the same id, while the first is
    /// answered, is not remembered and not answered but refused.
    fn begin(&self, id: &Json, request: &Arc<Request>) -> bool {
        if id.is_null() {
            return true;
        }
        let mut held = locked(&self.0);
        if held.contains_key(&Self::key(id)) {
            return false;
        }
        held.insert(Self::key(id), Arc::clone(request));
        true
    }

    /// Answers a request and stops remembering it.
    fn done(&self, id: &Json, answer: &Json, answering: &Answering) {
        locked(&self.0).remove(&Self::key(id));
        if !answering.says(answer) {
            tracing::debug!("a connection had gone before its answer was written");
        }
    }

    /// Stops the job of the request another line on the connection names.
    fn stopped(&self, id: &Json) {
        match locked(&self.0).get(&Self::key(id)) {
            Some(request) => request.stop(),
            None => tracing::debug!("a request that was asked to stop had already ended"),
        }
    }
}

fn read_line(reader: &mut BufReader<UnixStream>) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    match reader.by_ref().take(LINE + 1).read_until(b'\n', &mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) if line.len() as u64 > LINE => None,
        Ok(_) => Some(line),
    }
}

/// Who the first line of a direct connection says it is.
fn hello(line: &[u8], run: Option<&Caller>) -> Result<Option<Caller>, String> {
    let said: Json = serde_json::from_slice(line)
        .map_err(|_| tr!("The first line names the agent: {example}", example = HELLO))?;
    let Some(agent) = said.get("agent").and_then(Json::as_str) else {
        return match run {
            Some(_) => Ok(None),
            None => Err(tr!(
                "The first line names the agent: {example}",
                example = HELLO
            )),
        };
    };
    match run {
        Some(run) if run.agent == agent => Ok(Some(run.clone())),
        Some(_) => Err(tr!("This connection belongs to another agent.")),
        None => Ok(Some(Caller {
            agent: agent.to_owned(),
            sandboxed: false,
            remote: said.get("remote").and_then(Json::as_bool).unwrap_or(false),
        })),
    }
}

fn serve(broker: &Arc<Broker>, stream: UnixStream, run: Option<Caller>) {
    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(error) => {
            tracing::warn!("cannot answer an agent: {error}");
            return;
        }
    };
    let mut reader = BufReader::new(stream);
    let mut pending = None;
    let caller = match run {
        Some(run) => run,
        None => {
            let Some(line) = read_line(&mut reader) else {
                return;
            };
            match hello(&line, None) {
                Ok(Some(caller)) => match broker.agent(&caller.agent) {
                    Ok(agent) if !agent.sandboxed => caller,
                    Ok(agent) => {
                        send(
                            &mut writer,
                            &json!({ "error": { "error": "access_denied", "message": tr!(
                            "{agent} runs in a sandbox; start it from Settings or with bande-agent run.",
                            agent = agent.name
                        ) } }),
                        );
                        return;
                    }
                    Err(message) => {
                        send(
                            &mut writer,
                            &json!({ "error": { "error": "access_denied", "message": message } }),
                        );
                        return;
                    }
                },
                Ok(None) => return,
                Err(message) => {
                    send(
                        &mut writer,
                        &json!({ "error": { "error": "invalid_argument", "message": message } }),
                    );
                    return;
                }
            }
        }
    };
    let link = match broker.link(&caller.agent, &writer) {
        Ok(link) => link,
        Err(message) => {
            send(
                &mut writer,
                &json!({ "error": { "error": "access_denied", "message": message } }),
            );
            return;
        }
    };
    if !caller.sandboxed && !send(&mut writer, &json!({ "agent": caller.agent })) {
        broker.unlink(link);
        return;
    }
    if caller.sandboxed
        && let Some(line) = read_line(&mut reader)
    {
        match hello(&line, Some(&caller)) {
            Ok(Some(_)) => {
                send(&mut writer, &json!({ "agent": caller.agent }));
            }
            Ok(None) => pending = Some(line),
            Err(message) => {
                send(
                    &mut writer,
                    &json!({ "error": { "error": "access_denied", "message": message } }),
                );
                broker.unlink(link);
                return;
            }
        }
    }
    let answering = Answering(Arc::new(Mutex::new(writer)));
    let open: Arc<Open> = Arc::new(Open::default());
    while let Some(line) = pending.take().or_else(|| read_line(&mut reader)) {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let message: Json = match serde_json::from_slice(&line) {
            Ok(message) => message,
            Err(_) => {
                answering.says(&tools::unsaid());
                continue;
            }
        };
        if let Some(id) = message.get("stop") {
            open.stopped(id);
            continue;
        }
        let id = message.get("id").cloned().unwrap_or(Json::Null);
        let told = message
            .get("progress")
            .and_then(Json::as_bool)
            .unwrap_or(false);
        let request = Arc::new(Request::new(id.clone(), told, &answering.0));
        if !open.begin(&id, &request) {
            let refused = json!({ "id": id, "error": {
                "error": "invalid_argument",
                "message": tr!("A request with this id is already being answered"),
            } });
            if !answering.says(&refused) {
                tracing::debug!("a connection had gone before its answer was written");
            }
            continue;
        }
        let answerer = {
            let (broker, caller, open, answering, id) = (
                Arc::clone(broker),
                caller.clone(),
                Arc::clone(&open),
                answering.clone(),
                id.clone(),
            );
            move || {
                let answer = tools::answer(&broker, &caller, &request, &message);
                open.done(&id, &answer, &answering);
            }
        };
        let answered = std::thread::Builder::new()
            .name("answer".to_owned())
            .spawn(answerer);
        if let Err(error) = answered {
            tracing::warn!("cannot answer a request: {error}");
            open.done(
                &id,
                &json!({ "id": id, "error": {
                    "error": "unavailable",
                    "message": tr!("This request can’t be answered now"),
                } }),
                &answering,
            );
        }
    }
    broker.unlink(link);
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use serde_json::json;

    use super::*;

    fn remember(open: &Open, id: Json) -> bool {
        let (ours, _) = UnixStream::pair().unwrap();
        let request = Arc::new(Request::new(id.clone(), false, &Arc::new(Mutex::new(ours))));
        open.begin(&id, &request)
    }

    #[test]
    fn a_second_request_with_the_same_id_is_not_remembered() {
        let open = Open::default();
        let id = Json::from(1);
        assert!(remember(&open, id.clone()));
        assert!(
            !remember(&open, id.clone()),
            "the first request is still being answered"
        );
        let (ours, _) = UnixStream::pair().unwrap();
        let answering = Answering(Arc::new(Mutex::new(ours)));
        open.done(&id, &json!({ "id": 1 }), &answering);
        assert!(remember(&open, id.clone()), "the id is free once answered");
        assert!(
            remember(&open, Json::Null),
            "a request without an id is never remembered"
        );
        assert!(
            remember(&open, Json::Null),
            "and cannot crowd another out, for none can be stopped by name"
        );
    }
}
