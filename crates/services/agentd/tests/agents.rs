#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bande_intents::{Client, Manifests, Owner, Refusal};
use bande_notes::owner::{Desk, Errand};
use bande_test_bus::SessionBus;
use serde_json::{Value as Json, json};
use zbus::blocking::{Connection, Proxy};

const BROKER: &str = env!("CARGO_BIN_EXE_bande-agentd");
const STARTED: Duration = Duration::from_secs(10);

struct WithoutWindow;

impl Desk for WithoutWindow {
    fn with_window(&self, _: Errand) -> Result<bool, Refusal> {
        Ok(false)
    }

    fn show(&self, _: &str) -> Result<(), Refusal> {
        Ok(())
    }
}

struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_for(connection: &Connection, name: &str) {
    let bus = zbus::blocking::fdo::DBusProxy::new(connection).unwrap();
    let until = Instant::now() + STARTED;
    while !bus.name_has_owner(name.try_into().unwrap()).unwrap() {
        assert!(Instant::now() < until, "{name} starts");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn ask<B>(agents: &Proxy<'_>, method: &str, body: &B)
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    agents.call_method(method, body).unwrap();
}

fn ask_text<B>(agents: &Proxy<'_>, method: &str, body: &B) -> String
where
    B: serde::Serialize + zbus::zvariant::DynamicType,
{
    agents.call(method, body).unwrap()
}

fn serve(bus: &SessionBus, owner: Owner, manifests: &Path) -> Connection {
    owner.write_manifest(manifests).unwrap();
    let connection = bus.connect().unwrap();
    let name = owner.bus();
    std::mem::forget(owner.serve(&connection).unwrap());
    connection.request_name(name).unwrap();
    connection
}

struct Agent {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    asked: u64,
}

impl Agent {
    fn connect(socket: &Path, name: &str) -> Self {
        let stream = UnixStream::connect(socket).unwrap();
        let mut agent = Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            stream,
            asked: 0,
        };
        assert_eq!(
            agent.say(&json!({ "agent": name })),
            json!({ "agent": name })
        );
        agent
    }

    fn say(&mut self, line: &Json) -> Json {
        writeln!(self.stream, "{line}").unwrap();
        let mut answer = String::new();
        self.reader.read_line(&mut answer).unwrap();
        serde_json::from_str(&answer).unwrap()
    }

    fn call(&mut self, tool: &str, arguments: Json) -> Result<Json, Json> {
        self.asked += 1;
        let mut answer =
            self.say(&json!({ "id": self.asked, "tool": tool, "arguments": arguments }));
        assert_eq!(answer["id"], json!(self.asked));
        match answer.get_mut("answer") {
            Some(answer) => Ok(answer.take()),
            None => Err(answer["error"].take()),
        }
    }
}

#[test]
fn a_person_adds_an_agent_gives_it_notes_and_a_folder_sees_what_it_did_and_undoes_it() {
    let home = tempfile::tempdir().unwrap();
    let at = |path: &str| home.path().join(path);
    for folder in ["Projects/Plans", "Private", "runtime", "manifests"] {
        fs::create_dir_all(at(folder)).unwrap();
    }
    // SAFETY: this is the only test in this program and nothing else runs yet, so no other
    // thread reads the environment while it is set.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_STATE_HOME", at("state"));
        std::env::set_var("XDG_CACHE_HOME", at("cache"));
        std::env::set_var("XDG_CONFIG_HOME", at("config"));
        std::env::set_var("XDG_RUNTIME_DIR", at("runtime"));
    }
    let bus = SessionBus::start().unwrap();
    let _files = serve(&bus, bande_files_intents::owner(), &at("manifests"));
    let notes = Owner::new("org.bande.Notes", "/usr/bin/bande-notes")
        .with(bande_notes::owner::domain(Arc::new(WithoutWindow)));
    let _notes = serve(&bus, notes, &at("manifests"));
    let manifests = Manifests::read(&at("manifests"));
    let _broker = Ended(
        Command::new(BROKER)
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("BANDE_INTENTS", at("manifests"))
            .spawn()
            .unwrap(),
    );
    let settings = bus.connect().unwrap();
    wait_for(&settings, "org.bande.Agents");
    let agents = Proxy::new(
        &settings,
        "org.bande.Agents",
        "/org/bande/Agents",
        "org.bande.Agents",
    )
    .unwrap();

    ask(
        &agents,
        "Add",
        &("Organiser", "organiser --tools bande", false, ""),
    );
    ask(
        &agents,
        "Permit",
        &("Organiser", "notes", "change", false, false),
    );
    ask(
        &agents,
        "AddFolder",
        &(
            "Organiser",
            at("Projects/Plans").to_string_lossy().into_owned(),
        ),
    );
    ask(
        &agents,
        "Permit",
        &("Organiser", "files", "change", false, false),
    );

    let mut agent = Agent::connect(&at("runtime/bande/agents"), "Organiser");
    let overview = agent.call("intents", json!({})).unwrap();
    let plans = overview["folders"][0]["reference"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(overview["folders"][0]["name"], "Plans");

    let made = agent
        .call("run", json!({ "intent": "notes.create", "arguments": { "title": "Milk", "body": "Buy oat milk" } }))
        .unwrap();
    assert!(
        made["receipt"].as_str().unwrap().starts_with("notes:"),
        "{made}"
    );
    let again = agent
        .call("run", json!({ "intent": "notes.create", "arguments": { "title": "Milk", "body": "Buy oat milk" } }))
        .unwrap();
    assert_eq!(
        again["repeated"], true,
        "a repeated call does not act twice: {again}"
    );
    agent
        .call("notes_create", json!({ "title": "Bread" }))
        .unwrap();
    agent
        .call("run", json!({ "intent": "files.create_folder", "arguments": { "name": "Drafts", "within": plans } }))
        .unwrap();
    assert!(at("Projects/Plans/Drafts").is_dir());
    let used = agent
        .call(
            "run",
            json!({ "intent": "files.compute_usage", "arguments": { "within": plans } }),
        )
        .unwrap();
    assert!(used["value"].is_array(), "{used}");

    let person = Client::new(&settings);
    let private = person
        .find(
            manifests.intent("files.find").unwrap().0.bus.as_str(),
            "files.find",
            &Default::default(),
            "",
            100,
        )
        .unwrap()
        .things
        .into_iter()
        .find(|thing| bande_intents::client::text(thing, "name") == "Private")
        .map(|thing| bande_intents::client::text(&thing, "reference").to_owned())
        .unwrap();
    let outside = agent
        .call("run", json!({ "intent": "files.create_folder", "arguments": { "name": "Taken", "within": private } }))
        .unwrap_err();
    assert_eq!(outside["error"], "not_found", "{outside}");
    assert!(!at("Private/Taken").exists());
    let calendar = agent
        .call("find", json!({ "type": "calendar.event" }))
        .unwrap_err();
    assert_eq!(calendar["error"], "not_granted");
    assert!(
        calendar["message"]
            .as_str()
            .unwrap()
            .contains("Open Settings"),
        "{calendar}"
    );
    let mut posing = Agent {
        stream: UnixStream::connect(at("runtime/bande/agents")).unwrap(),
        reader: BufReader::new(UnixStream::connect(at("runtime/bande/agents")).unwrap()),
        asked: 0,
    };
    posing.reader = BufReader::new(posing.stream.try_clone().unwrap());
    let refused = posing.say(&json!({ "agent": "Someone" }));
    assert_eq!(refused["error"]["error"], "access_denied", "{refused}");

    let logged: Json =
        serde_json::from_str(&ask_text(&agents, "Log", &("Organiser", 10u32))).unwrap();
    let done: Vec<&str> = logged
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["outcome"] == "done")
        .map(|entry| entry["intent"].as_str().unwrap())
        .collect();
    assert_eq!(
        done,
        [
            "files.compute_usage",
            "files.create_folder",
            "notes.create",
            "notes.create"
        ]
    );

    let receipts = person.all_receipts(&manifests);
    assert_eq!(receipts.len(), 3, "{receipts:?}");
    assert!(receipts.iter().all(|receipt| receipt.agent == "Organiser"));
    for receipt in &receipts {
        person.undo(&manifests, &receipt.receipt).unwrap();
    }
    assert!(!at("Projects/Plans/Drafts").exists());
    let found = agent.call("find", json!({ "type": "notes.note" })).unwrap();
    assert_eq!(found["things"], json!([]), "{found}");

    ask(&agents, "Stop", &("Organiser",));
    let mut line = String::new();
    assert_eq!(
        agent.reader.read_line(&mut line).unwrap(),
        0,
        "Stop closes the agent's connection"
    );

    let saved: Json =
        serde_json::from_slice(&fs::read(at("state/bande/agents/agents.json")).unwrap()).unwrap();
    let token = saved[0]["token"].as_str().unwrap();
    let kept = at("data/bande/agent-homes").join(token);
    fs::create_dir_all(&kept).unwrap();
    fs::write(kept.join("key"), "secret").unwrap();
    let cache = kept.join("go/pkg/mod");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("module"), "kept").unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o555)).unwrap();
    ask(&agents, "Remove", &("Organiser",));
    assert!(
        !kept.exists(),
        "a new agent of the same name gets a home of its own"
    );
}
