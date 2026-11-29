#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use bande_intents::{Client, Dict, Manifests};
use bande_test_bus::SessionBus;
use bande_test_intents::{Change, stands};
use bande_test_wayland::headless;
use zbus::zvariant::{OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-clock");
const NAME: &str = "org.bande.Clock";
const PATIENCE: Duration = Duration::from_secs(20);
const IDLE: Duration = Duration::from_secs(60);
const SAVED: &str = r#"{"alarms": [{"id": 7, "hour": 7, "minute": 30, "days": 0, "label": "",
    "sound": "mallet", "snooze": true, "enabled": false, "snoozed": null, "date": null,
    "agent": null, "label_by_agent": false}], "timers": [], "cities": []}"#;

fn saved(folder: &Path) -> PathBuf {
    let file = folder.join("bande-clock/clock.json");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, SAVED).unwrap();
    file
}

fn compositor(folder: &Path) -> PathBuf {
    let socket = folder.join("wayland");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut server = headless(640, 480);
        loop {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                server.insert_client(stream).unwrap();
            }
            server.dispatch().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    socket
}

struct Notifications(Sender<String>);

#[zbus::interface(name = "org.freedesktop.Notifications")]
impl Notifications {
    #[expect(clippy::too_many_arguments)]
    fn notify(
        &self,
        _app: String,
        _replaces: u32,
        _icon: String,
        summary: String,
        _body: String,
        _actions: Vec<String>,
        _hints: HashMap<String, OwnedValue>,
        _timeout: i32,
    ) -> u32 {
        self.0.send(summary).unwrap();
        1
    }
}

#[test]
fn a_timer_started_by_an_intent_rings_without_a_window() {
    let folder = tempfile::tempdir().unwrap();
    saved(folder.path());
    let bus = SessionBus::start().unwrap();
    let (rang, rings) = mpsc::channel();
    let shown = bus.connect().unwrap();
    shown
        .object_server()
        .at("/org/freedesktop/Notifications", Notifications(rang))
        .unwrap();
    shown.request_name("org.freedesktop.Notifications").unwrap();
    let manifests = folder.path().join("manifests");
    let socket = compositor(folder.path());
    let written = Command::new(PROGRAM)
        .arg("--write-intents")
        .arg(&manifests)
        .status()
        .unwrap();
    assert!(written.success());
    assert!(
        Manifests::read(&manifests)
            .intent("clock.start_timer")
            .is_some()
    );
    let mut clock = Command::new(PROGRAM)
        .arg("--intents")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_DATA_HOME", folder.path())
        .env("XDG_STATE_HOME", folder.path().join("state"))
        .env("WAYLAND_DISPLAY", &socket)
        .spawn()
        .unwrap();
    let client = Client::new(&bus.connect().unwrap());
    let until = Instant::now() + PATIENCE;
    let arguments = || {
        Dict::from([(
            "length".to_owned(),
            Value::from("PT1S").try_into().expect("an argument"),
        )])
    };
    let prepared = loop {
        match client.prepare(NAME, "clock.start_timer", &arguments()) {
            Ok(prepared) => break prepared,
            Err(refusal) => assert!(Instant::now() < until, "{refusal}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    client.perform(prepared).unwrap();
    let title = rings
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .expect("the timer rings");
    assert_eq!(title, "Timer Done");
    let _ = clock.kill();
    let _ = clock.wait();
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let folder = tempfile::tempdir().unwrap();
    let file = saved(folder.path());
    let socket = compositor(folder.path());
    let program = folder.path().join("clock");
    let script = format!(
        "#!/bin/sh\nexport XDG_DATA_HOME='{}' WAYLAND_DISPLAY='{}'\n[ \"$1\" ] || set -- --intents\nexec '{PROGRAM}' \"$@\"\n",
        folder.path().display(),
        socket.display()
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    stands(
        &program,
        |_| {
            move || {
                let text = fs::read_to_string(&file).unwrap();
                let saved: HashMap<String, serde_json::Value> =
                    serde_json::from_str(&text).unwrap();
                saved["alarms"].to_string()
            }
        },
        &Change {
            find: "clock.find_alarm",
            intent: "clock.trash_alarm",
            words: &["0000000000000007"],
        },
    );
}

#[test]
fn the_program_started_for_an_intent_leaves_a_minute_after_it_is_idle() {
    let folder = tempfile::tempdir().unwrap();
    saved(folder.path());
    let bus = SessionBus::start().unwrap();
    let socket = compositor(folder.path());
    let mut clock = Command::new(PROGRAM)
        .arg("--intents")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_DATA_HOME", folder.path())
        .env("XDG_STATE_HOME", folder.path().join("state"))
        .env("WAYLAND_DISPLAY", &socket)
        .spawn()
        .unwrap();
    let until = Instant::now() + PATIENCE;
    let mut asked = Instant::now();
    {
        let client = Client::new(&bus.connect().unwrap());
        while let Err(refusal) = client.find(NAME, "clock.find_alarm", &Dict::new(), "", 1) {
            assert!(Instant::now() < until, "{refusal}");
            std::thread::sleep(Duration::from_millis(20));
            asked = Instant::now();
        }
    }
    let left = loop {
        if let Some(status) = clock.try_wait().unwrap() {
            break status;
        }
        if asked.elapsed() >= IDLE + PATIENCE {
            let _ = clock.kill();
            let _ = clock.wait();
            panic!("Clock never left");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(left.success());
    assert!(
        asked.elapsed() >= IDLE,
        "Clock left while it could still be asked"
    );
}
