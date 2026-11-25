#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use bande_intents::{Client, Dict, Reason, Refusal};
use bande_notes::note::{Note, from_plain};
use bande_notes::store::{Store, Stored};
use bande_test_bus::SessionBus;
use bande_test_intents::{Change, Owned, stands};
use bande_test_wayland::keys::{KEY_A, KEY_B};
use bande_test_wayland::{Frames, chord, headless};
use tempfile::TempDir;
use zbus::zvariant::{OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-notes");
const APP: &str = "org.bande.Notes";
const SAVED: Duration = Duration::from_secs(2);
const PATIENCE: Duration = Duration::from_secs(60);

struct Kept {
    home: TempDir,
}

impl Kept {
    fn new() -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn store(&self) -> Store {
        Store::open(&self.home.path().join("data/bande-notes/notes.sqlite3")).unwrap()
    }

    fn with_note(text: &str) -> (Self, String) {
        let kept = Self::new();
        let store = kept.store();
        let local = store.folders().unwrap()[0].id;
        let note = Note::new(from_plain(text), 1_700_000_000);
        store.create_named(local, "abc", &note).unwrap();
        drop(store);
        (kept, "abc".to_owned())
    }

    fn serving(&self) -> PathBuf {
        let path = self.home.path().join("serve");
        let data = self.home.path().join("data");
        let script = format!(
            "#!/bin/sh\nexport XDG_DATA_HOME={}\n[ $# = 0 ] && set -- --intents\nexec {PROGRAM} \"$@\"\n",
            data.display()
        );
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn notes(&self) -> Vec<Stored> {
        let store = self.store();
        store
            .list(false, |_, _| true)
            .unwrap()
            .into_iter()
            .filter_map(|listed| store.stored(listed.id).unwrap())
            .collect()
    }

    fn texts(&self) -> String {
        self.notes()
            .into_iter()
            .map(|stored| stored.note.rich.text)
            .collect::<Vec<_>>()
            .join("|")
    }
}

fn bande(owned: &Owned, words: &[&str]) -> Result<String, String> {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

#[test]
fn notes_are_written_trashed_and_put_back_without_a_window() {
    let (kept, token) = Kept::with_note("Groceries\nbread");
    let mut owned = Owned::start(kept.serving());
    bande(&owned, &["notes", "append", &token, "- **milk**"]).unwrap();
    assert_eq!(kept.texts(), "Groceries\nbread\nmilk");
    bande(
        &owned,
        &["notes", "append", &token, "eggs", "--at", "start"],
    )
    .unwrap();
    assert_eq!(kept.texts(), "Groceries\neggs\nbread\nmilk");
    bande(&owned, &["notes", "update", &token, "--title", "Food"]).unwrap();
    assert_eq!(kept.texts(), "Food\neggs\nbread\nmilk");
    owned.restart();
    for earlier in [
        "Groceries\neggs\nbread\nmilk",
        "Groceries\nbread\nmilk",
        "Groceries\nbread",
    ] {
        bande(&owned, &["undo"]).unwrap();
        assert_eq!(kept.texts(), earlier);
    }
    bande(&owned, &["notes", "trash", &token]).unwrap();
    assert_eq!(kept.texts(), "");
    let trashed = bande(&owned, &["notes", "find", "--trash"]).unwrap();
    assert!(trashed.contains("Groceries"), "{trashed}");
    bande(&owned, &["undo"]).unwrap();
    assert_eq!(kept.texts(), "Groceries\nbread");
    bande(&owned, &["notes", "create", "--title", "Plan"]).unwrap();
    let found = bande(&owned, &["notes", "find", "plan"]).unwrap();
    assert!(found.contains("Plan"), "{found}");
    bande(&owned, &["undo"]).unwrap();
    assert_eq!(kept.texts(), "Groceries\nbread");
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let (kept, token) = Kept::with_note("Groceries\nbread");
    stands(
        &kept.serving(),
        |_| || kept.texts(),
        &Change {
            find: "notes.find",
            intent: "notes.append",
            words: &[&token, "milk"],
        },
    );
}

fn append(client: &Client, token: &str, body: &str) -> Result<String, Refusal> {
    let value = |text: String| OwnedValue::try_from(Value::from(text)).unwrap();
    let arguments: Dict = HashMap::from([
        ("note".to_owned(), value(format!("notes.note:{token}"))),
        ("body".to_owned(), value(body.to_owned())),
    ]);
    let prepared = client.prepare(APP, "notes.append", &arguments)?;
    let performed = client.perform(prepared)?;
    Ok(performed.receipt().unwrap_or_default().to_owned())
}

#[test]
fn what_is_typed_and_what_an_intent_writes_are_both_kept() {
    let kept = Kept::new();
    let manifests = tempfile::tempdir().unwrap();
    let written = Command::new(PROGRAM)
        .arg("--write-intents")
        .arg(manifests.path())
        .status()
        .unwrap();
    assert!(written.success());
    let bus = SessionBus::start().unwrap();
    let mut server = headless(1200, 800);
    let mut frames = Frames::start();
    let (client_end, server_end) = UnixStream::pair().unwrap();
    server.insert_client(server_end).unwrap();
    let home = |folder: &str| -> PathBuf { Path::new(kept.home.path()).join(folder) };
    let mut app = Command::new(PROGRAM)
        .arg("--new-note")
        .env("WAYLAND_SOCKET", "0")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("XDG_DATA_HOME", home("data"))
        .env("XDG_STATE_HOME", home("state"))
        .stdin(Stdio::from(OwnedFd::from(client_end)))
        .spawn()
        .unwrap();
    frames.run_until(&mut server, || !kept.notes().is_empty());
    let store = kept.store();
    let token = store.list(false, |_, _| true).unwrap()[0].token.clone();
    let until = Instant::now() + PATIENCE;
    while kept.texts() != "a" {
        assert!(Instant::now() < until, "nothing can be typed");
        if kept.texts().is_empty() {
            chord(&mut server, &[KEY_A]);
        }
        let saved = Instant::now() + SAVED;
        frames.run_until(&mut server, || Instant::now() > saved);
    }

    let pause = Instant::now() + Duration::from_millis(100);
    chord(&mut server, &[KEY_B]);
    frames.run_until(&mut server, || Instant::now() > pause);
    let client = Client::new(&bus.connect().unwrap());
    let wanted = token.clone();
    let appending = thread::spawn(move || append(&client, &wanted, "added"));
    frames.run_until(&mut server, || appending.is_finished());
    let receipt = appending.join().unwrap().expect("the text is added");
    assert_eq!(kept.texts(), "ab\nadded", "what was typed is kept first");

    chord(&mut server, &[KEY_A]);
    let until = Instant::now() + PATIENCE;
    frames.run_until(&mut server, || {
        assert!(Instant::now() < until, "{}", kept.texts());
        kept.texts() == "aba\nadded"
    });
    let connection = bus.connect().unwrap();
    let manifests = bande_intents::Manifests::read(manifests.path());
    let undoing = thread::spawn(move || Client::new(&connection).undo(&manifests, &receipt));
    frames.run_until(&mut server, || undoing.is_finished());
    let refused = undoing.join().unwrap().err().expect("a conflict");
    assert_eq!(refused.reason, Reason::Conflict);
    assert_eq!(kept.texts(), "aba\nadded");
    app.kill().unwrap();
    app.wait().unwrap();
}
