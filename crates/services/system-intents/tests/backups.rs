#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd as StdFd};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bande_backup::client::{OBJECT_PATH, Status, Version, phase};
use bande_intents::Dict;
use bande_test_bus::SessionBus;
use bande_test_intents::{Change, Owned, stands};
use zbus::zvariant::{OwnedFd, OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");
const FILES_BUS: &str = "org.bande.Test.Files";
const EARLIER: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const SAME: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const LATEST: &str = "3333333333333333333333333333333333333333333333333333333333333333";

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

fn version(path: &str, snapshot: &str, saved: u64, modified: u64, size: u64) -> Version {
    Version {
        path: path.to_owned(),
        snapshot: snapshot.to_owned(),
        saved,
        modified,
        size,
        mode: 0o644,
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

    fn stop(&self) {
        self.set(phase::IDLE);
    }

    fn versions(&self, paths: Vec<String>) -> Vec<Version> {
        paths
            .iter()
            .flat_map(|path| {
                [
                    version(path, EARLIER, 1_000, 100, 7),
                    version(path, SAME, 2_000, 100, 7),
                    version(path, LATEST, 3_000, 300, 5),
                ]
            })
            .collect()
    }

    fn restore(&self, _path: String, snapshot: String, into: OwnedFd) {
        File::from(StdFd::from(into))
            .write_all(snapshot.as_bytes())
            .unwrap();
    }
}

struct Files(PathBuf);

#[zbus::interface(name = "org.bande.Intents.Files")]
impl Files {
    #[allow(clippy::type_complexity)]
    fn open(
        &self,
        references: Vec<String>,
        access: String,
        _limits: HashMap<String, OwnedValue>,
    ) -> (
        Vec<(OwnedFd, String, HashMap<String, OwnedValue>)>,
        Vec<String>,
    ) {
        let opened = references
            .into_iter()
            .map(|reference| {
                let path = match reference.as_str() {
                    "files.file:notes" => self.0.join("notes.txt"),
                    "files.file:folder" => self.0.clone(),
                    _ => panic!("{reference}"),
                };
                let about = HashMap::from([(
                    "name".to_owned(),
                    OwnedValue::try_from(Value::from("notes.txt")).unwrap(),
                )]);
                (
                    StdFd::from(File::open(path).unwrap()).into(),
                    reference,
                    about,
                )
            })
            .collect();
        let effect = if access == "read" {
            "read_foreign"
        } else {
            "change"
        };
        (opened, vec![effect.to_owned()])
    }

    fn register(
        &self,
        folder: OwnedFd,
        files: Vec<(String, String, String)>,
        _limits: HashMap<String, OwnedValue>,
    ) -> Vec<String> {
        let folder = StdFd::from(folder);
        files
            .iter()
            .map(|(temporary, name, _)| {
                let kept = format!("{name} 2");
                rustix::fs::renameat(
                    folder.as_fd(),
                    temporary.as_str(),
                    folder.as_fd(),
                    kept.as_str(),
                )
                .unwrap();
                "files.file:restored".to_owned()
            })
            .collect()
    }
}

fn serve_files(owned: &Owned, home: &Path, manifests: &Path) -> zbus::blocking::Connection {
    fs::write(
        manifests.join(format!("{FILES_BUS}.json")),
        format!(
            r#"{{"bus":"{FILES_BUS}","program":"/usr/bin/true","things":{{"files.file":{{"title":{{"en":"File"}},"properties":{{}}}}}}}}"#
        ),
    )
    .unwrap();
    let files = owned.connect();
    files
        .object_server()
        .at("/org/bande/Intents", Files(home.to_owned()))
        .unwrap();
    files.request_name(FILES_BUS).unwrap();
    files
}

fn find_versions(owned: &Owned, arguments: &Dict) -> Vec<(String, i64)> {
    let found = owned
        .client()
        .find(owned.name(), "backups.find_version", arguments, "", 10)
        .unwrap();
    found
        .things
        .iter()
        .map(|thing| {
            let reference = <&str>::try_from(&*thing["reference"]).unwrap();
            (
                reference.to_owned(),
                i64::try_from(&*thing["size"]).unwrap(),
            )
        })
        .collect()
}

#[test]
fn the_owner_stands_what_every_owner_must_and_answers_the_command_line() {
    let system = SessionBus::start().unwrap();
    let manifests = tempfile::tempdir().unwrap();
    // SAFETY: this binary's only test sets these before it starts the owner or anything that
    // connects, so no other thread reads the environment yet.
    unsafe {
        std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", system.address());
        std::env::set_var("BANDE_INTENTS", manifests.path());
    }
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

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("notes.txt"), "now").unwrap();
    let _files = serve_files(&owned, home.path(), manifests.path());
    let versions = find_versions(
        &owned,
        &owned.arguments("backups.find_version", &["files.file:notes"]),
    );
    assert_eq!(
        versions,
        [
            (format!("backups.version:{LATEST}.notes"), 5),
            (format!("backups.version:{SAME}.notes"), 7),
        ],
        "one version for each content, the newest first"
    );
    let before = find_versions(
        &owned,
        &owned.arguments(
            "backups.find_version",
            &["files.file:notes", "1970-01-01T00:02:00Z"],
        ),
    );
    assert_eq!(
        before,
        [(format!("backups.version:{SAME}.notes"), 7)],
        "only versions made before are listed"
    );

    let restoring = owned.arguments(
        "backups.restore",
        &["files.file:notes", &versions[1].0, "files.file:folder"],
    );
    let client = owned.client();
    let prepared = client
        .prepare(owned.name(), "backups.restore", &restoring)
        .unwrap();
    let performed = client.perform(prepared).unwrap();
    assert!(performed.receipt().is_some(), "{performed:?}");
    let read = |name: &str| fs::read_to_string(home.path().join(name)).unwrap();
    assert_eq!(read("notes.txt"), "now", "the file there is kept");
    assert_eq!(read("notes.txt 2"), SAME);
    assert_eq!(
        fs::read_dir(home.path()).unwrap().count(),
        2,
        "nothing is left behind"
    );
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
