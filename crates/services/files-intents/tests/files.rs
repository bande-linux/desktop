#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;

use bande_intents::{Access, Client, Dict, Reason};
use bande_test_intents::{Change, Owned, stands};
use tempfile::TempDir;
use zbus::zvariant::{OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-files-intents");

struct Person {
    place: TempDir,
}

impl Person {
    fn new() -> Self {
        let place = tempfile::tempdir().unwrap();
        fs::create_dir_all(place.path().join("home/Old")).unwrap();
        fs::write(place.path().join("home/report.txt"), "first").unwrap();
        let program = format!(
            "#!/bin/sh\nexport HOME={home} XDG_DATA_HOME={home}/.local/share\nexec {PROGRAM} \"$@\"\n",
            home = place.path().join("home").display()
        );
        fs::write(place.path().join("program"), program).unwrap();
        let runs = fs::Permissions::from_mode(0o755);
        fs::set_permissions(place.path().join("program"), runs).unwrap();
        Self { place }
    }

    fn program(&self) -> PathBuf {
        self.place.path().join("program")
    }

    fn home(&self) -> PathBuf {
        self.place.path().join("home")
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn bande(owned: &Owned, line: &str) -> Result<String, String> {
    let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

fn token(owned: &Owned, name: &str) -> String {
    let found = bande(owned, &format!("files find --name {name}")).unwrap();
    found.split('\t').next().unwrap().to_owned()
}

fn within(folder: &str) -> Dict {
    let words = |words: &[&str]| -> Value<'static> {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        words.into()
    };
    let grant = HashMap::from([
        ("effects", words(&["read", "read_foreign", "change"])),
        ("within", words(&[&format!("files.file:{folder}")])),
    ]);
    let domains: OwnedValue = Value::from(HashMap::from([("files".to_owned(), grant)]))
        .try_into()
        .unwrap();
    Dict::from([("domains".to_owned(), domains)])
}

#[test]
fn files_are_moved_copied_renamed_and_trashed_and_every_undo_keeps_what_there_is() {
    let person = Person::new();
    let home = person.home();
    let old = home.join("Old");
    let mut owned = Owned::start(person.program());
    let report = token(&owned, "report");
    let folder = token(&owned, "Old");

    bande(&owned, &format!("files copy {report} --to {folder}")).unwrap();
    bande(&owned, &format!("files copy {report} --to {folder}")).unwrap();
    assert_eq!(names(&old), ["report 2.txt", "report.txt"]);
    fs::write(old.join("report 2.txt"), "edited").unwrap();
    let refused = bande(&owned, "undo").unwrap_err();
    assert!(refused.contains("changed again"), "{refused}");
    fs::remove_file(old.join("report 2.txt")).unwrap();

    bande(&owned, &format!("files move {report} --to {folder}")).unwrap();
    assert_eq!(names(&old), ["report 2.txt", "report.txt"]);
    owned.restart();
    bande(&owned, "undo").unwrap();
    assert_eq!(names(&home), ["Old", "report.txt"]);

    bande(&owned, &format!("files update {report} --names final.txt")).unwrap();
    assert_eq!(names(&home), ["Old", "final.txt"]);
    let refused = bande(
        &owned,
        &format!("files update {report} --names ../final.txt"),
    );
    assert!(refused.is_err());
    bande(&owned, &format!("files trash {report} {folder}")).unwrap();
    assert!(names(&home).is_empty());
    let trashed = bande(&owned, "files find --trash").unwrap();
    assert!(
        trashed.contains(&report) && trashed.contains("final.txt"),
        "{trashed}"
    );
    fs::create_dir(home.join("Old")).unwrap();
    bande(&owned, "undo").unwrap();
    assert_eq!(names(&home), ["Old", "Old 2", "final.txt"]);
    assert_eq!(names(&home.join("Old 2")), ["report.txt"]);
    bande(&owned, "undo").unwrap();
    assert_eq!(
        fs::read_to_string(home.join("report.txt")).unwrap(),
        "first"
    );
    let asked = bande(&owned, "files delete-trash --json").unwrap_err();
    assert!(asked.contains("unavailable"), "{asked}");

    let elsewhere = person.place.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(elsewhere.join("secret.txt"), "secret").unwrap();
    symlink(&elsewhere, home.join("Old/out")).unwrap();
    fs::create_dir(home.join("Old/in")).unwrap();
    fs::write(home.join("Old/in/secret.txt"), "mine").unwrap();
    let inner = token(&owned, "secret");
    let empty = bande(&owned, "files find").unwrap();
    let granted = empty
        .lines()
        .find(|line| line.contains("\tOld\t"))
        .and_then(|line| line.split('\t').next())
        .unwrap();
    let client = Client::new(&owned.connect()).limited(within(granted));
    let reference = [format!("files.file:{inner}")];
    let open = || client.open_files(&owned.manifests, &reference, Access::Read);
    assert_eq!(open().unwrap().0[0].size, 4);
    fs::rename(home.join("Old/in"), home.join("Old/away")).unwrap();
    symlink(&elsewhere, home.join("Old/in")).unwrap();
    assert_eq!(open().unwrap_err().reason, Reason::NotFound);
    let outside = [format!("files.file:{report}")];
    let refused = client.open_files(&owned.manifests, &outside, Access::Read);
    assert_eq!(refused.unwrap_err().reason, Reason::NotFound);
}

#[test]
fn an_archive_is_made_and_expanded_into_one_folder_without_what_could_run() {
    let person = Person::new();
    let home = person.home();
    let packed = person.place.path().join("packed/tools");
    fs::create_dir_all(packed.join(".hidden")).unwrap();
    fs::write(packed.join("run.txt"), "#!/bin/sh").unwrap();
    let runs = fs::Permissions::from_mode(0o755);
    fs::set_permissions(packed.join("run.txt"), runs).unwrap();
    fs::write(packed.join(".hidden/a.txt"), "a").unwrap();
    fs::write(packed.join("app.desktop"), "[Desktop Entry]").unwrap();
    let made = Command::new("tar")
        .arg("-czf")
        .arg(home.join("tools.tar.gz"))
        .arg("-C")
        .arg(person.place.path().join("packed"))
        .arg("tools")
        .status()
        .unwrap();
    assert!(made.success());
    let owned = Owned::start(person.program());

    let archive = token(&owned, "tools");
    let told = bande(
        &owned,
        &format!("archives get {archive} --properties names"),
    )
    .unwrap();
    assert!(told.contains("tools/run.txt"), "{told}");
    bande(&owned, &format!("archives extract {archive}")).unwrap();
    let expanded = home.join("tools/tools");
    assert_eq!(names(&expanded), ["run.txt"]);
    assert!(!expanded.join(".hidden").exists());
    let mode = fs::metadata(expanded.join("run.txt"))
        .unwrap()
        .permissions();
    assert_eq!(mode.mode() & 0o111, 0);
    bande(&owned, "undo").unwrap();
    assert!(!home.join("tools").exists());

    let report = token(&owned, "report");
    bande(&owned, &format!("archives create {report} --name old")).unwrap();
    assert!(home.join("old.zip").is_file());
    fs::write(home.join("report.txt"), "second").unwrap();
    bande(&owned, "undo").unwrap();
    assert_eq!(names(&home), ["Old", "report.txt", "tools.tar.gz"]);
}

const PIXEL: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\xda\x63\x64\x60\xf8\x5f\x0f\x00\x02\x87\x01\x80\xeb\x47\xba\x92\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

#[test]
fn a_document_and_a_photo_are_read_in_the_confined_reader() {
    let person = Person::new();
    let home = person.home();
    fs::write(
        home.join("plan.md"),
        "# Plan\n\nThree words here.\n\n## Later\n\nTwo more.\n",
    )
    .unwrap();
    fs::write(home.join("dot.png"), PIXEL).unwrap();
    let owned = Owned::start(person.program());

    let plan = token(&owned, "plan");
    let told = bande(
        &owned,
        &format!("documents get {plan} --properties words --properties outline --properties text"),
    )
    .unwrap();
    assert!(told.contains("outline: - Plan\n  - Later"), "{told}");
    assert!(told.contains("Three words here."), "{told}");
    assert!(told.contains("words: 7"), "{told}");
    let dot = token(&owned, "dot");
    let told = bande(
        &owned,
        &format!("photos get {dot} --properties width --properties height"),
    )
    .unwrap();
    assert!(
        told.contains("height: 1") && told.contains("width: 1"),
        "{told}"
    );
    let refused = bande(&owned, &format!("photos get {plan}")).unwrap_err();
    assert!(refused.contains("not a photo"), "{refused}");
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let person = Person::new();
    stands(
        &person.program(),
        |_| || names(&person.home()).join("\n"),
        &Change {
            find: "files.find",
            intent: "files.create_folder",
            words: &["Project"],
        },
    );
}
