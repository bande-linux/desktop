use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use bande_intents::Manifests;
use bande_l10n::tr;
use serde_json::{Value as Json, json};

use crate::broker::Broker;
use crate::tools::{self, Overview};

const VERSIONS: [&str; 3] = ["2026-07-28", "2025-11-25", "2025-06-18"];
const LINE: u64 = 4 * 1024 * 1024;
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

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
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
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
        let answered = self.broker.connect().and_then(|mut connection| {
            match locked(&self.waiting).get_mut(&key) {
                Some(stopper) => *stopper = connection.stopper(),
                None => return Err(Json::Null),
            }
            connection.call(name, arguments)
        });
        if locked(&self.waiting).remove(&key).is_none() {
            return;
        }
        let (text, failed) = match answered {
            Ok(answer) => (answer.to_string(), false),
            Err(error) => (error.to_string(), true),
        };
        self.result(
            id,
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed }),
        );
    }

    /// Stops waiting for a request the client cancelled, and gives it no answer.
    fn cancel(&self, params: &Json) {
        let key = params["requestId"].to_string();
        if let Some(Some(stopper)) = locked(&self.waiting).remove(&key)
            && let Err(error) = stopper.shutdown(std::net::Shutdown::Both)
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
            "tools/list" => |server, id, _| server.list(id),
            "tools/call" => Self::call,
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
