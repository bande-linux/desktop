#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use bande_test_intents::{Change, Owned, stands};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");
const SYSTEMD: &str = "org.freedesktop.systemd1";
const MANAGER_PATH: &str = "/org/freedesktop/systemd1";
const UNIT_PATH: &str = "/org/freedesktop/systemd1/unit/awake";
const POWER: &str = "org.freedesktop.ScreenSaver";
const POWER_PATH: &str = "/org/bande/Power";
const PROCESS: u32 = 4711;

#[derive(Clone, Default)]
struct Unit(Arc<AtomicU32>);

struct Manager(Unit);

struct KeepAwake;

fn path(path: &'static str) -> OwnedObjectPath {
    ObjectPath::from_static_str(path).unwrap().into()
}

#[zbus::interface(name = "org.freedesktop.systemd1.Manager")]
impl Manager {
    fn get_unit(&self, name: &str) -> OwnedObjectPath {
        assert_eq!(name, "bande-stay-awake.service");
        path(UNIT_PATH)
    }

    fn start_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
        self.0.0.store(PROCESS, Ordering::Relaxed);
        path("/job")
    }

    fn restart_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
        let running = self.0.0.load(Ordering::Relaxed);
        self.0.0.store(running.max(PROCESS) + 1, Ordering::Relaxed);
        path("/job")
    }

    fn stop_unit(&self, _name: &str, _mode: &str) -> OwnedObjectPath {
        self.0.0.store(0, Ordering::Relaxed);
        path("/job")
    }
}

#[zbus::interface(name = "org.bande.Power.KeepAwake")]
impl KeepAwake {
    fn hold(&self, _application: &str, _reason: &str) -> u32 {
        1
    }

    fn release(&self, _cookie: u32) {}
}

#[zbus::interface(name = "org.freedesktop.systemd1.Service")]
impl Unit {
    #[zbus(property, name = "MainPID")]
    fn main_pid(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

fn serve(connection: &Connection) -> Unit {
    let unit = Unit::default();
    let objects = connection.object_server();
    objects.at(UNIT_PATH, unit.clone()).unwrap();
    objects.at(MANAGER_PATH, Manager(unit.clone())).unwrap();
    objects.at(POWER_PATH, KeepAwake).unwrap();
    connection.request_name(POWER).unwrap();
    connection.request_name(SYSTEMD).unwrap();
    unit
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    stands(
        Path::new(PROGRAM),
        |bus| {
            let connection = bus.connect().expect("a connection");
            let unit = serve(&connection);
            move || {
                let _held = &connection;
                unit.0.load(Ordering::Relaxed).to_string()
            }
        },
        &Change {
            find: "session.get",
            intent: "session.start_awake",
            words: &[],
        },
    );
}

#[test]
fn a_sum_is_computed_on_the_command_line() {
    let owned = Owned::start(PROGRAM);
    let words = ["calculator", "compute", "3 * (4 + 5)"].map(str::to_owned);
    let answer = bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words).unwrap();
    assert!(answer.contains("27"), "{answer}");
}
