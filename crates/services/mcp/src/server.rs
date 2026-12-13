use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use bande_intents::Manifests;
use bande_l10n::tr;
use serde_json::{Value as Json, json};

use crate::broker::{Broker, Connection};
use crate::tools::{self, Overview};

const VERSIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "2025-06-18"];
const LINE: u64 = 4 * 1024 * 1024;
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL: i64 = -32603;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Requests that wait for the broker, by their id, with what stops the wait.
type Waiting = HashMap<String, Option<UnixStream>>;

struct Server {
    broker: Broker,
    manifests: Manifests,
    out: Mutex<io::Stdout>,
    waiting: Mutex<Waiting>,
}

impl Server {
    fn send(&self, message: &Json) {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        let mut out = locked(&self.out);
        if let Err(error) = out.write_all(&line).and_then(|()| out.flush()) {
            tracing::debug!("the client has gone: {error}");
        }
    }

    fn result(&self, id: &Json, result: Json) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn error(&self, id: &Json, code: i64, message: String) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        }));
    }

    /// Whether the client says, in `_meta` or in the request that still initialises, that it has
    /// the tasks extension.
    fn tasks_capable(params: &Json) -> bool {
        ["_meta", "clientCapabilities"]
            .iter()
            .any(|at| matches!(params[at]["tasks"], Json::Object(_) | Json::Bool(true)))
            || matches!(
                params["clientCapabilities"]["tasks"],
                Json::Object(_) | Json::Bool(true)
            )
    }

    fn capabilities(params: &Json) -> Json {
        let mut capabilities = json!({ "tools": { "listChanged": false } });
        if Self::tasks_capable(params) {
            capabilities["tasks"] = json!({});
        }
        capabilities
    }

    fn initialize(&self, id: &Json, params: &Json) {
        let asked = params["protocolVersion"].as_str().unwrap_or_default();
        let version = VERSIONS
            .iter()
            .find(|version| **version == asked)
            .unwrap_or(&VERSIONS[0]);
        let overview = Overview::of(&self.broker);
        self.result(
            id,
            json!({
                "protocolVersion": version,
                "capabilities": Self::capabilities(params),
                "serverInfo": {
                    "name": "bande-mcp",
                    "title": "Bande",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": tools::instructions(&overview, &self.manifests),
            }),
        );
    }

    /// What a client that has not yet spoken asks for: the versions this speaks and what it can do.
    fn discover(&self, id: &Json, params: &Json) {
        let overview = Overview::of(&self.broker);
        self.result(
            id,
            json!({
                "protocolVersions": VERSIONS,
                "capabilities": Self::capabilities(params),
                "server": {
                    "name": "bande-mcp",
                    "title": "Bande",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "instructions": tools::instructions(&overview, &self.manifests),
            }),
        );
    }

    fn list(&self, id: &Json) {
        let overview = Overview::of(&self.broker);
        self.result(
            id,
            json!({ "tools": tools::list(&overview, &self.manifests) }),
        );
    }

    /// Tells the client how far a call it asked about has come.
    fn progress(&self, token: &Json, done: u64, total: u64) {
        let mut params = json!({ "progressToken": token, "progress": done });
        if total > 0 {
            params["total"] = json!(total);
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": params,
        }));
    }

    fn call(&self, id: &Json, params: &Json) {
        let key = id.to_string();
        let invalid = |message: String| {
            locked(&self.waiting).remove(&key);
            self.error(id, INVALID_PARAMS, message);
        };
        let Some(name) = params["name"].as_str() else {
            invalid(tr!("Name the tool to call"));
            return;
        };
        let arguments = match &params["arguments"] {
            Json::Null => json!({}),
            Json::Object(_) => params["arguments"].clone(),
            _ => {
                invalid(tr!("The arguments are an object"));
                return;
            }
        };
        let token = match &params["_meta"]["progressToken"] {
            Json::Null => None,
            token @ (Json::String(_) | Json::Number(_)) => Some(token.clone()),
            _ => {
                invalid(tr!("The progress token is text or a number"));
                return;
            }
        };
        let asked = self.broker.connect().and_then(|mut connection| {
            match locked(&self.waiting).get_mut(&key) {
                Some(stopper) => *stopper = connection.stopper(),
                None => return Err(Json::Null),
            }
            let told = token.is_some();
            let token = token.clone();
            connection.call_following(name, arguments, told, &move |done, total| match &token {
                Some(token) => self.progress(token, done, total),
                None => tracing::debug!("progress that was not asked for: {done}"),
            })
        });
        if locked(&self.waiting).remove(&key).is_none() {
            return;
        }
        let (text, failed, structured) = match asked {
            Ok(answer) => (answer.to_string(), false, answer),
            Err(error) => (error.to_string(), true, Json::Null),
        };
        let mut result =
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed });
        if structured.is_object() {
            result["structuredContent"] = structured;
        }
        self.result(id, result);
    }

    /// One task of one call, for a client that keeps track of its work. Only for a client that
    /// says it has the tasks extension.
    fn task(&self, id: &Json, params: &Json) {
        let asked = Self::tasks_capable(params);
        let Some(handle) = params["id"].as_str().filter(|_| asked) else {
            let message = match asked {
                true => tr!("Name the task"),
                false => tr!("This client has not said it has the tasks extension"),
            };
            self.error(
                id,
                match asked {
                    true => INVALID_PARAMS,
                    false => METHOD_NOT_FOUND,
                },
                message,
            );
            return;
        };
        let answer = match self.broker.connect() {
            Ok(mut connection) => connection.call("job", json!({ "job": handle })),
            Err(error) => {
                self.broker_lost(id, &error);
                return;
            }
        };
        self.result(id, json!({ "task": task(handle, answer) }));
    }

    /// Answers with the broker's own error, which the client can act on once it is reached.
    fn broker_lost(&self, id: &Json, error: &Json) {
        let message = error
            .get("message")
            .and_then(Json::as_str)
            .unwrap_or_default()
            .to_owned();
        self.error(id, INTERNAL, message);
    }

    /// The client's tasks: one for each of its calls of the last hour. Only for a client that
    /// says it has the tasks extension.
    fn tasks(&self, id: &Json, params: &Json) {
        if !Self::tasks_capable(params) {
            self.error(
                id,
                METHOD_NOT_FOUND,
                tr!("This client has not said it has the tasks extension"),
            );
            return;
        }
        let mut connection = match self.broker.connect() {
            Ok(connection) => connection,
            Err(error) => {
                self.broker_lost(id, &error);
                return;
            }
        };
        let listed = match connection.call("jobs", json!({})) {
            Ok(listed) => listed,
            Err(error) => {
                self.broker_lost(id, &error);
                return;
            }
        };
        let tasks: Vec<Json> = listed["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let job = entry["job"].as_str()?;
                Some(json!({ "id": job, "status": entry["state"] }))
            })
            .collect();
        self.result(id, json!({ "tasks": tasks }));
    }

    /// Stops waiting for a request the client cancelled, ends the job it began, and gives it no
    /// answer.
    fn cancel(&self, params: &Json) {
        let key = params["requestId"].to_string();
        if let Some(Some(mut stopper)) = locked(&self.waiting).remove(&key)
            && let Err(error) = Connection::stop(&mut stopper)
        {
            tracing::debug!("a cancelled call had already ended: {error}");
        }
    }

    fn handle(self: &Arc<Self>, line: &[u8]) -> Option<JoinHandle<()>> {
        let message: Json = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(_) => {
                self.error(&Json::Null, PARSE_ERROR, tr!("This line is not JSON"));
                return None;
            }
        };
        if !message.is_object() {
            self.error(
                &Json::Null,
                INVALID_REQUEST,
                tr!("Each line is one JSON-RPC message"),
            );
            return None;
        }
        let Some(method) = message["method"].as_str().map(str::to_owned) else {
            if let Some(id) = message.get("id")
                && message.get("result").is_none()
                && message.get("error").is_none()
            {
                self.error(
                    id,
                    INVALID_REQUEST,
                    tr!("Each line is one JSON-RPC message"),
                );
            }
            return None;
        };
        let params = message.get("params").cloned().unwrap_or(json!({}));
        let Some(id) = message.get("id").cloned() else {
            if method == "notifications/cancelled" {
                self.cancel(&params);
            }
            return None;
        };
        let work: fn(&Self, &Json, &Json) = match method.as_str() {
            "ping" => {
                self.result(&id, json!({}));
                return None;
            }
            "initialize" => Self::initialize,
            "server/discover" => Self::discover,
            "tools/list" => |server, id, _| server.list(id),
            "tools/call" => Self::call,
            "tasks/get" => |server, id, params| server.task(id, params),
            "tasks/list" => |server, id, params| server.tasks(id, params),
            _ => {
                self.error(
                    &id,
                    METHOD_NOT_FOUND,
                    tr!("There is no method “{method}”", method = method),
                );
                return None;
            }
        };
        let key = id.to_string();
        if method == "tools/call" {
            locked(&self.waiting).insert(key.clone(), None);
        }
        let server = Arc::clone(self);
        let started = std::thread::Builder::new()
            .name("request".to_owned())
            .spawn(move || work(&server, &id, &params));
        match started {
            Ok(handle) => Some(handle),
            Err(error) => {
                locked(&self.waiting).remove(&key);
                tracing::warn!("cannot answer a request: {error}");
                None
            }
        }
    }
}

/// One call of the agent as a task tells it: what it is doing while it runs, and how it ended.
fn task(handle: &str, answer: Result<Json, Json>) -> Json {
    match answer {
        Ok(answer) => match answer["state"].as_str() {
            Some(state @ ("running" | "waiting")) => json!({
                "id": handle,
                "status": state,
                "progress": { "done": answer["done"], "total": answer["total"] },
                "say": answer["say"],
                "job": answer["job"],
            }),
            _ if answer["cancelled"].as_bool() == Some(true) => {
                json!({ "id": handle, "status": "cancelled", "result": answer })
            }
            _ => json!({ "id": handle, "status": "completed", "result": answer }),
        },
        Err(error) => json!({ "id": handle, "status": "failed", "error": error }),
    }
}

/// Answers the client on standard input and output until it closes its side, then lets the
/// requests it sent finish.
pub fn serve(broker: Broker) -> ExitCode {
    let server = Arc::new(Server {
        broker,
        manifests: Manifests::installed(),
        out: Mutex::new(io::stdout()),
        waiting: Mutex::default(),
    });
    let mut input = io::stdin().lock();
    let mut working: Vec<JoinHandle<()>> = Vec::new();
    loop {
        let mut line = Vec::new();
        match input.by_ref().take(LINE).read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) if line.iter().all(u8::is_ascii_whitespace) => continue,
            Ok(read) if read as u64 == LINE && line.last() != Some(&b'\n') => {
                server.error(
                    &Json::Null,
                    INVALID_REQUEST,
                    tr!("This message is too long"),
                );
                if let Err(error) = input.skip_until(b'\n') {
                    tracing::warn!("cannot read from the client: {error}");
                    break;
                }
                continue;
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!("cannot read from the client: {error}");
                break;
            }
        }
        working.retain(|handle| !handle.is_finished());
        working.extend(server.handle(&line));
    }
    for handle in working {
        if handle.join().is_err() {
            tracing::warn!("a request ended without an answer");
        }
    }
    ExitCode::SUCCESS
}
