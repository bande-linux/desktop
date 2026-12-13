#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bande_intents::{Domain, Done, Effect, Owner, Perform, Plan, Refusal, Store, Unit};
use bande_l10n::text;
use bande_notes::owner::{Desk, Errand};
use bande_test_bus::SessionBus;
use serde_json::{Map, Value as Json, json};
use zbus::blocking::{Connection, Proxy};

const SERVER: &str = env!("CARGO_BIN_EXE_bande-mcp");
const BROKER: &str = "BANDE_TEST_BROKER";
const EVALUATION: &str = include_str!("evaluation.json");
const SERVED: [&str; 2] = ["notes", "files"];
const GENERIC: [&str; 7] = ["find", "get", "intents", "run", "ask", "job", "undo"];
const LIST_BYTES: usize = 3_500 * 4;
const NO_METHOD: i64 = -32601;
const PATIENCE: Duration = Duration::from_secs(5);

struct WithoutWindow;

impl Desk for WithoutWindow {
    fn with_window(&self, _: Errand) -> Result<bool, Refusal> {
        Ok(false)
    }

    fn show(&self, _: &str) -> Result<(), Refusal> {
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Resident,
    Careful,
    Stateless,
}

/// An agent program as the evaluation set sees it: one revision of the protocol, one way of
/// calling the tools, and one way of being started.
struct Program {
    style: Style,
    name: &'static str,
    home: PathBuf,
    open: Option<(Child, ChildStdin, BufReader<ChildStdout>)>,
    asked: u64,
    tools: Vec<String>,
    instructions: String,
}

impl Program {
    fn start(style: Style, name: &'static str, home: &Path) -> Self {
        let mut program = Self {
            style,
            name,
            home: home.to_owned(),
            open: None,
            asked: 0,
            tools: Vec::new(),
            instructions: String::new(),
        };
        let version = match style {
            Style::Resident => Some("2025-06-18"),
            Style::Careful => Some("2025-11-25"),
            Style::Stateless => None,
        };
        if let Some(version) = version {
            program.open = Some(program.spawn());
            let initialized = program.request(
                "initialize",
                json!({ "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": name, "version": "1" } }),
            );
            assert_eq!(initialized["protocolVersion"], version);
            program.instructions = initialized["instructions"].as_str().unwrap().to_owned();
            program.notify("notifications/initialized");
        }
        let listed = program.request("tools/list", json!({}));
        assert!(
            listed.to_string().len() <= LIST_BYTES + 32,
            "the list keeps its budget"
        );
        program.tools = listed["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect();
        program
    }

    fn spawn(&self) -> (Child, ChildStdin, BufReader<ChildStdout>) {
        let mut command = Command::new(SERVER);
        if self.style == Style::Stateless {
            command.env_clear();
        }
        let mut child = command
            .args(["--agent", self.name])
            .env("BANDE_RUNTIME", self.home.join("runtime"))
            .env("BANDE_INTENTS", self.home.join("manifests"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        (child, input, output)
    }

    fn notify(&mut self, method: &str) {
        let (_, input, _) = self.open.as_mut().unwrap();
        writeln!(input, "{}", json!({ "jsonrpc": "2.0", "method": method })).unwrap();
    }

    fn request(&mut self, method: &str, params: Json) -> Json {
        self.asked += 1;
        let id = self.asked;
        let mut params = params;
        if self.style == Style::Stateless {
            params["_meta"] = json!({
                "protocolVersion": "2026-07-28",
                "clientCapabilities": {},
            });
        }
        let line =
            json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params });
        let mut answer = match self.open.as_mut() {
            Some((_, input, output)) => {
                writeln!(input, "{line}").unwrap();
                Self::answer(output, id)
            }
            None => {
                let (mut child, mut input, mut output) = self.spawn();
                writeln!(input, "{line}").unwrap();
                drop(input);
                let answer = Self::answer(&mut output, id);
                assert!(child.wait().unwrap().success());
                answer
            }
        };
        assert_eq!(answer["id"], json!(id), "{answer}");
        answer["result"].take()
    }

    /// The server's answer to `id`, past what it told meanwhile.
    fn answer(output: &mut BufReader<ChildStdout>, id: u64) -> Json {
        loop {
            let mut line = String::new();
            output.read_line(&mut line).unwrap();
            let said: Json = serde_json::from_str(&line).expect("each line is one message");
            let answered = said.get("id").and_then(Json::as_u64) == Some(id)
                && (said.get("result").is_some() || said.get("error").is_some());
            if answered {
                return said;
            }
        }
    }

    fn call(&mut self, tool: &str, arguments: Json) -> Result<Json, Json> {
        let result = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        let said: Json = serde_json::from_str(result["content"][0]["text"].as_str().unwrap())
            .expect("an answer is one block of JSON text");
        match result["isError"].as_bool().unwrap() {
            true => Err(said),
            false => {
                assert_eq!(
                    result["structuredContent"], said,
                    "the structured content is the answer"
                );
                Ok(said)
            }
        }
    }

    fn act(&mut self, id: &str, arguments: Json) -> Result<Json, Json> {
        match self.style {
            Style::Resident => {
                let direct = id.replace('.', "_");
                match self.tools.contains(&direct) {
                    true => self.call(&direct, arguments),
                    false => self.call("run", json!({ "intent": id, "arguments": arguments })),
                }
            }
            Style::Careful => self.call(
                "run",
                json!({ "intent": id, "arguments": arguments.to_string() }),
            ),
            Style::Stateless => {
                let mut described = self.call("intents", json!({ "id": id }))?;
                let mut call = described["intents"][0]["call"].take();
                call["arguments"]["arguments"] = arguments;
                let tool = call["tool"].as_str().unwrap().to_owned();
                self.call(&tool, call["arguments"].take())
            }
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        if let Some((mut child, input, _)) = self.open.take() {
            drop(input);
            let _ = child.wait();
        }
    }
}

fn filled(value: &Json, who: &str, plans: &str, earlier: &[Json]) -> Json {
    match value {
        Json::String(text) if text == "$plans" => Json::String(plans.to_owned()),
        Json::String(text) if text.starts_with('$') => {
            let (step, pointer) = text[1..].split_once('/').unwrap();
            let pointer = format!("/{pointer}");
            earlier[step.parse::<usize>().unwrap()]
                .pointer(&pointer)
                .unwrap_or_else(|| panic!("{text} is in an earlier answer: {earlier:?}"))
                .clone()
        }
        Json::String(text) => Json::String(text.replace("{who}", who)),
        Json::Array(items) => Json::Array(
            items
                .iter()
                .map(|item| filled(item, who, plans, earlier))
                .collect(),
        ),
        Json::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), filled(item, who, plans, earlier)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn expected(answer: &Json, expect: &Map<String, Json>, who: &str, context: &str) {
    for (pointer, wanted) in expect {
        if let Some(list) = pointer.strip_suffix("/#") {
            let count = answer
                .pointer(list)
                .and_then(Json::as_array)
                .map_or(0, Vec::len);
            match wanted {
                Json::String(least) => {
                    let least: usize = least.strip_prefix(">=").unwrap().parse().unwrap();
                    assert!(count >= least, "{context}: {pointer} {answer}");
                }
                exact => assert_eq!(json!(count), *exact, "{context}: {pointer} {answer}"),
            }
            continue;
        }
        let got = answer.pointer(pointer).cloned().unwrap_or(Json::Null);
        let wanted = wanted.as_str().map(|text| text.replace("{who}", who));
        let fits = match wanted.as_deref() {
            Some(prefix) if prefix.starts_with('^') => got
                .as_str()
                .is_some_and(|text| text.starts_with(&prefix[1..])),
            Some(part) if part.starts_with('~') => {
                got.as_str().is_some_and(|text| text.contains(&part[1..]))
            }
            Some(exact) => got == exact,
            None => false,
        };
        assert!(fits, "{context}: {pointer} is {got} in {answer}");
    }
}

fn serve(bus: &SessionBus, owner: Owner, manifests: &Path) {
    owner.write_manifest(manifests).unwrap();
    let connection = bus.connect().unwrap();
    let name = owner.bus();
    std::mem::forget(owner.serve(&connection).unwrap());
    connection.request_name(name).unwrap();
    std::mem::forget(connection);
}

fn started(connection: &Connection, name: &str) {
    let bus = zbus::blocking::fdo::DBusProxy::new(connection).unwrap();
    let until = Instant::now() + Duration::from_secs(10);
    while !bus.name_has_owner(name.try_into().unwrap()).unwrap() {
        assert!(Instant::now() < until, "{name} starts");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The desktop the tests act through: a private home, the test bus, the owners that answer on it
/// and the broker.
struct Desktop {
    home: tempfile::TempDir,
    /// Held: they end when the tests end.
    _bus: SessionBus,
    settings: Connection,
    _broker: Ended,
}

impl Desktop {
    fn at(&self, path: &str) -> PathBuf {
        self.home.path().join(path)
    }

    fn agents(&self) -> Proxy<'_> {
        Proxy::new(
            &self.settings,
            "org.bande.Agents",
            "/org/bande/Agents",
            "org.bande.Agents",
        )
        .unwrap()
    }

    /// Registers an agent, as the person does in Settings.
    fn admits(&self, name: &str, set: &str, level: &str) {
        let agents = self.agents();
        agents
            .call_method("Add", &(name, "an-agent --only-mcp", false, ""))
            .unwrap();
        agents
            .call_method("Permit", &(name, set, level, false, false))
            .unwrap();
    }
}

fn desktop() -> Desktop {
    let home = tempfile::tempdir().unwrap();
    let at = |path: &str| home.path().join(path);
    for folder in ["Projects/Plans", "runtime", "manifests"] {
        fs::create_dir_all(at(folder)).unwrap();
    }
    // SAFETY: nothing else runs yet, so no other thread reads the environment while it is set.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_STATE_HOME", at("state"));
        std::env::set_var("XDG_CACHE_HOME", at("cache"));
        std::env::set_var("XDG_CONFIG_HOME", at("config"));
        std::env::set_var("XDG_RUNTIME_DIR", at("runtime"));
        std::env::set_var("BANDE_INTENTS", at("manifests"));
    }
    let bus = SessionBus::start().unwrap();
    let socket = bus
        .address()
        .strip_prefix("unix:path=")
        .and_then(|rest| rest.split(',').next())
        .unwrap();
    std::os::unix::fs::symlink(socket, at("runtime/bus")).unwrap();
    // SAFETY: as above; the owners are served after, and each in its own thread.
    unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus.address()) };
    serve(&bus, bande_files_intents::owner(), &at("manifests"));
    let notes = Owner::new("org.bande.Notes", "/usr/bin/bande-notes")
        .with(bande_notes::owner::domain(Arc::new(WithoutWindow)));
    serve(&bus, notes, &at("manifests"));
    serve(&bus, loitering(), &at("manifests"));
    let broker = Ended(
        Command::new(std::env::current_exe().unwrap())
            .env(BROKER, "1")
            .spawn()
            .unwrap(),
    );
    let settings = bus.connect().unwrap();
    started(&settings, "org.bande.Agents");
    Desktop {
        home,
        _bus: bus,
        settings,
        _broker: broker,
    }
}

/// Slow work an agent may start and a test may watch and stop.
///
/// A store that has nothing to look at.
struct Loitering;

impl Store for Loitering {
    fn look(&self, _: &str, _: &[String]) -> Result<String, Refusal> {
        Err(Refusal::not_found("There is nothing to look at"))
    }
}

/// Take a long time over nothing, a step at a time, and stop when cancelled.
#[derive(bande_intents::Intent)]
#[intent(id = "tasks.slow", title = text!("Take a Long Time"), effects = [Change])]
struct TakeAWhile {}

impl Perform<Loitering> for TakeAWhile {
    type Prepared = ();
    type Output = ();

    fn prepare(self, _: &Loitering, _: &bande_intents::Limits) -> Result<Plan<()>, Refusal> {
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: "Take a long time".to_owned(),
            rows: Vec::new(),
            references: Vec::new(),
            prepared: (),
        })
    }

    fn perform(_: (), _: &Loitering, job: &bande_intents::Job) -> Result<Done<()>, Refusal> {
        job.expect(Unit::Things, 100);
        let mut done = 0;
        while done < 100 {
            std::thread::sleep(Duration::from_millis(50));
            if job.cancelled() {
                break;
            }
            job.advance(1);
            done += 1;
        }
        Ok(Done::new(()))
    }
}

fn loitering() -> Owner {
    Owner::new("org.bande.Loiter", "/usr/bin/bande-loiter")
        .with(Domain::new(|_: &_| Ok(Loitering)).perform::<TakeAWhile>())
}

/// A stateless client that stays connected, so that it can cancel while a call is answered.
struct Caller {
    asked: u64,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<Json>,
    child: Child,
}

impl Caller {
    fn start(desktop: &Desktop, agent: &str) -> Self {
        let mut child = Command::new(SERVER)
            .args(["--agent", agent])
            .env("BANDE_RUNTIME", desktop.at("runtime"))
            .env("BANDE_INTENTS", desktop.at("manifests"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (said, lines) = mpsc::channel();
        std::thread::spawn(move || {
            let mut output = BufReader::new(output);
            let mut line = String::new();
            while output.read_line(&mut line).unwrap_or(0) > 0 {
                if let Ok(message) = serde_json::from_str::<Json>(&line)
                    && said.send(message).is_err()
                {
                    return;
                }
                line.clear();
            }
        });
        Self {
            asked: 0,
            input: Some(input),
            lines,
            child,
        }
    }

    /// Asks something, as a stateless client does, and gives the request's id.
    fn asks(&mut self, method: &str, params: Json, capable: bool, token: Option<&Json>) -> u64 {
        self.asked += 1;
        let mut meta = json!({ "protocolVersion": "2026-07-28", "clientCapabilities": {} });
        if capable {
            meta["clientCapabilities"]["tasks"] = json!({});
        }
        if let Some(token) = token {
            meta["progressToken"] = token.clone();
        }
        let mut params = params;
        params["_meta"] = meta;
        let line =
            json!({ "jsonrpc": "2.0", "id": self.asked, "method": method, "params": params });
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
        self.asked
    }

    /// Tells something that needs no answer.
    fn tells(&mut self, method: &str, params: Json) {
        let line = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        writeln!(self.input.as_mut().unwrap(), "{line}").unwrap();
    }

    /// The answer to `id`, telling `saw` of each notification that comes first.
    fn answered(&self, id: u64, saw: &mut dyn FnMut(&Json)) -> Json {
        let until = Instant::now() + PATIENCE;
        loop {
            let rest = until.saturating_duration_since(Instant::now());
            let Some(said) = self.lines.recv_timeout(rest).ok() else {
                panic!("the answer to {id} did not come");
            };
            let asked = said.get("id").and_then(Json::as_u64) == Some(id)
                && (said.get("result").is_some() || said.get("error").is_some());
            if asked {
                return said;
            }
            saw(&said);
        }
    }

    /// All lines still unread.
    fn unread(&self) -> Vec<Json> {
        self.lines.try_iter().collect()
    }
}

impl Drop for Caller {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.wait();
    }
}

fn main() -> ExitCode {
    if std::env::var_os(BROKER).is_some() {
        return bande_agentd::run();
    }
    let the_desktop = desktop();
    three_unrelated_agent_programs_do_the_evaluation_set_through_bande_mcp(&the_desktop);
    a_stateless_client_waits_with_progress_and_stops_its_own_job(&the_desktop);
    ExitCode::SUCCESS
}

fn a_stateless_client_waits_with_progress_and_stops_its_own_job(desktop: &Desktop) {
    desktop.admits("stopper", "tasks", "change");
    let mut client = Caller::start(desktop, "stopper");

    let asked = client.asks("server/discover", json!({}), true, None);
    let found = client.answered(asked, &mut |_| {})["result"].take();
    assert!(
        found["protocolVersions"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|version| version == "2026-07-28"),
        "{found}"
    );
    assert!(found["capabilities"]["tasks"].is_object(), "{found}");
    assert_eq!(found["server"]["name"], "bande-mcp", "{found}");

    let asked = client.asks("tasks/list", json!({}), false, None);
    let refused = client.answered(asked, &mut |_| {});
    assert_eq!(refused["error"]["code"], NO_METHOD, "{refused}");

    let asked = client.asks("tools/list", json!({}), true, None);
    let tools = client.answered(asked, &mut |_| {})["result"]["tools"].take();
    let names: Vec<&str> = tools
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names[..GENERIC.len()], GENERIC[..], "{names:?}");
    assert!(names.contains(&"tasks_slow"), "{names:?}");
    let find = tools
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["name"] == "find")
        .expect("the list has find");
    assert_eq!(
        find["outputSchema"]["properties"]["things"]["type"],
        "array"
    );

    let run = client.asks(
        "tools/call",
        json!({ "name": "run", "arguments": { "intent": "tasks.slow" } }),
        true,
        Some(&json!("watching")),
    );
    let mut far = 0;
    let mut whole = 0;
    let until = Instant::now() + Duration::from_secs(5);
    while far == 0 || whole == 0 {
        assert!(Instant::now() < until, "the call made no progress");
        let rest = until.saturating_duration_since(Instant::now());
        let Some(said) = client.lines.recv_timeout(rest).ok() else {
            panic!("no progress arrived");
        };
        assert_eq!(said["method"], "notifications/progress", "{said}");
        assert_eq!(said["params"]["progressToken"], "watching", "{said}");
        if let Some(total) = said["params"]["total"].as_u64() {
            whole = total;
        }
        far = far.max(said["params"]["progress"].as_u64().unwrap_or(0));
    }
    assert_eq!(whole, 100, "the whole is told");
    let handed = running_task(&mut client);
    let asked = client.asks("tasks/get", json!({ "id": handed }), true, None);
    let task = client.answered(asked, &mut |_| {})["result"]["task"].take();
    assert_eq!(task["status"], "running", "{task}");
    assert_eq!(task["progress"]["total"], 100, "{task}");
    assert!(task["say"].is_string(), "{task}");

    client.tells("notifications/cancelled", json!({ "requestId": run }));
    waited_until(&mut client, &handed, "cancelled");
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        client
            .unread()
            .iter()
            .all(|said| said.get("id").and_then(Json::as_u64) != Some(run)),
        "a cancelled request gets no answer"
    );

    client.asks(
        "tools/call",
        json!({
            "name": "run",
            "arguments": { "intent": "tasks.slow", "again": true },
        }),
        true,
        None,
    );
    let second = running_task(&mut client);
    assert_ne!(handed, second, "a new run is a new job");
    let asked = client.asks(
        "tools/call",
        json!({ "name": "undo", "arguments": { "job": second } }),
        true,
        None,
    );
    let undone = client.answered(asked, &mut |_| {});
    assert!(
        !undone["result"]["isError"].as_bool().unwrap_or(false),
        "{undone}"
    );
    assert_eq!(
        undone["result"]["structuredContent"]["cancelled"], true,
        "{undone}"
    );
    waited_until(&mut client, &second, "cancelled");
}

/// The one job that runs now, once the agent starts one.
fn running_task(client: &mut Caller) -> String {
    let until = Instant::now() + PATIENCE;
    loop {
        let asked = client.asks("tasks/list", json!({}), true, None);
        let listed = client.answered(asked, &mut |_| {})["result"]["tasks"].take();
        let running: Vec<String> = listed
            .as_array()
            .into_iter()
            .flatten()
            .filter(|task| task["status"] == "running")
            .filter_map(|task| task["id"].as_str().map(str::to_owned))
            .collect();
        match running.len() {
            1 => return running[0].clone(),
            0 => assert!(Instant::now() < until, "no job runs: {listed}"),
            more => panic!("{more} jobs run at once: {listed}"),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `task` is told to be `state`.
fn waited_until(client: &mut Caller, task: &str, state: &str) {
    let until = Instant::now() + PATIENCE;
    loop {
        let asked = client.asks("tasks/get", json!({ "id": task }), true, None);
        let told = client.answered(asked, &mut |_| {})["result"]["task"].take();
        if told["status"] == state {
            return;
        }
        assert!(
            Instant::now() < until,
            "the job {task} was not {state}: {told}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn three_unrelated_agent_programs_do_the_evaluation_set_through_bande_mcp(desktop: &Desktop) {
    let evaluation: Json = serde_json::from_str(EVALUATION).unwrap();
    let home = &desktop.home;
    let at = |path: &str| home.path().join(path);
    let agents = desktop.agents();

    let programs = [
        (Style::Resident, "resident"),
        (Style::Careful, "careful"),
        (Style::Stateless, "stateless"),
    ];
    for (_, who) in programs {
        for (path, contents) in evaluation["home"].as_object().unwrap() {
            let path = at(&path.replace("{who}", who));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents.as_str().unwrap()).unwrap();
        }
        agents
            .call_method("Add", &(who, "an-agent --only-mcp", false, ""))
            .unwrap();
        for permission in evaluation["permissions"].as_array().unwrap() {
            let set = permission["set"].as_str().unwrap();
            let level = permission["level"].as_str().unwrap();
            let ask = permission["ask"].as_bool().unwrap();
            let foreign = permission["foreign"].as_bool().unwrap();
            agents
                .call_method("Permit", &(who, set, level, ask, foreign))
                .unwrap();
            if let Some(folder) = permission["folder"].as_str() {
                let folder = at(folder).to_string_lossy().into_owned();
                agents.call_method("AddFolder", &(who, folder)).unwrap();
            }
        }
    }

    let mut done = 0;
    for (style, who) in programs {
        let mut program = Program::start(style, who, home.path());
        assert_eq!(&program.tools[..GENERIC.len()], GENERIC);
        assert!(program.tools.len() > GENERIC.len(), "{:?}", program.tools);
        assert!(program.tools.iter().all(|tool| {
            tool.len() <= 40
                && tool
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        }));
        if style != Style::Stateless {
            assert!(program.instructions.chars().count() <= 2_000);
            assert!(program.instructions.lines().next().unwrap().chars().count() <= 512);
            assert!(
                program.instructions.contains("\nnotes: "),
                "{}",
                program.instructions
            );
        }
        let overview = program.call("intents", json!({})).unwrap();
        let plans = overview["folders"][0]["reference"]
            .as_str()
            .unwrap()
            .to_owned();

        for request in evaluation["requests"].as_array().unwrap() {
            let domains = request["domains"].as_array().unwrap();
            if !domains
                .iter()
                .all(|domain| SERVED.contains(&domain.as_str().unwrap()))
            {
                continue;
            }
            let context = |step: usize| format!("{who}, “{}”, step {step}", request["request"]);
            let mut answers: Vec<Json> = Vec::new();
            for (number, step) in request["steps"].as_array().unwrap().iter().enumerate() {
                let arguments = filled(&step["arguments"], who, &plans, &answers);
                let answer = match (
                    step["tool"].as_str(),
                    step["act"].as_str(),
                    step["ask"].as_str(),
                ) {
                    (Some(tool), _, _) => program.call(tool, arguments),
                    (_, Some(id), _) => program.act(id, arguments),
                    (_, _, Some(id)) => {
                        let refused = program
                            .call("run", json!({ "intent": id, "arguments": arguments }))
                            .expect_err("run leaves what the person allows to ask");
                        assert_eq!(
                            refused["call"]["tool"],
                            "ask",
                            "{}: {refused}",
                            context(number)
                        );
                        continue;
                    }
                    _ => panic!("{}: a step names a tool, an act or an ask", context(number)),
                };
                let answer = answer.unwrap_or_else(|error| panic!("{}: {error}", context(number)));
                if let Some(expect) = step["expect"].as_object() {
                    expected(&answer, expect, who, &context(number));
                }
                answers.push(answer);
            }
            done += 1;
        }
    }
    assert_eq!(done, 3 * 18);

    let mut stranger = Program::start(Style::Careful, "stranger", home.path());
    assert_eq!(
        stranger.tools, GENERIC,
        "an unknown agent gets no intent of its own"
    );
    let refused = stranger.call("find", json!({})).unwrap_err();
    assert_eq!(refused["error"], "access_denied", "{refused}");
}
