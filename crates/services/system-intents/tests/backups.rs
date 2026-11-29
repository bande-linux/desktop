#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use bande_backup::client::{OBJECT_PATH, Status, phase};
use bande_test_bus::SessionBus;
use bande_test_intents::{Change, Owned, stands};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");

#[derive(Clone)]
struct Backup(Arc<Mutex<&'static str>>);

impl Backup {
    fn phase(&self) -> &'static str {
        *self.0.lock().unwrap()
    }

    fn set(&self, phase: &'static str) {
        *self.0.lock().unwrap() = phase;
    }
}

#[zbus::interface(name = "org.bande.Backup")]
impl Backup {
    #[zbus(property(emits_changed_signal = "false"))]
    fn status(&self) -> Status {
        Status {
            phase: self.phase().to_owned(),
            disk_name: "Archive".to_owned(),
            last_success: 1_700_000_000,
            ..Status::default()
        }
    }

    fn back_up_now(&self) {
        self.set(phase::BACKING_UP);
    }

    fn release(&self) {
        self.set(phase::IDLE);
    }
}

#[test]
fn the_owner_stands_what_every_owner_must_and_answers_the_command_line() {
    let system = SessionBus::start().unwrap();
    // SAFETY: this binary's only test sets this before it starts the owner or anything that
    // connects, so no other thread reads the environment yet.
    unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", system.address()) };
    let service = system.connect().unwrap();
    let backup = Backup(Arc::new(Mutex::new(phase::IDLE)));
    service
        .object_server()
        .at(OBJECT_PATH, backup.clone())
        .unwrap();
    service.request_name("org.bande.Backup").unwrap();

    let owned = Owned::start(PROGRAM);
    let words = ["backups", "get"].map(str::to_owned);
    let answer = bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words).unwrap();
    assert!(answer.contains("Archive"), "{answer}");
    drop(owned);

    stands(
        Path::new(PROGRAM),
        |_| {
            let backup = backup.clone();
            move || backup.phase().to_owned()
        },
        &Change {
            find: "backups.get",
            intent: "backups.start",
            words: &[],
        },
    );
}
