#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;

use bande_intents::client::text;
use bande_intents::{Dict, Reason};
use bande_test_bus::SessionBus;
use bande_test_bus::packagekit::{FakePackageKit, SIMULATE};
use bande_test_intents::Owned;

const INSTALLED: &str = "bande-test-hello;1.0;all;installed:debian-forky-main";
const NEWER: &str = "bande-test-hello;2.0;all;debian-forky-main";
const EXTRAS: &str = "bande-test-extras;1.0;all;installed:debian-forky-main";
const ORPHAN: &str = "bande-test-orphan;1.0;all;installed:debian-forky-main";
const FOLLOWER: &str = "bande-test-follower;1.0;all;installed:debian-forky-main";
const UNUSED: &str = "bande-test-orphan";

fn row_values(rows: &[Dict]) -> Vec<String> {
    rows.iter()
        .map(|row| text(row, "value").to_owned())
        .collect()
}

fn owner_script(system: &SessionBus, extra: &str) -> String {
    format!(
        "#!/bin/sh\nexport DBUS_SYSTEM_BUS_ADDRESS='{}'\n{extra}\n[ \"$1\" ] || set -- --intents\nexec '{}' \"$@\"\n",
        system.address(),
        env!("CARGO_BIN_EXE_bande-software")
    )
}

fn write_program(path: &std::path::Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn an_update_names_its_package_whose_removal_lists_what_goes_with_it_and_waits_for_allow() {
    let system = SessionBus::start().unwrap();
    let packagekit = FakePackageKit::start(&system, &[NEWER]).unwrap();
    packagekit.install(INSTALLED);
    packagekit.offer(NEWER);
    packagekit.pull_in(EXTRAS);
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("software");
    write_program(&program, &owner_script(&system, ""));
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let owned = Owned::start(program);
    let client = owned.client();

    let updates = client
        .find(owned.name(), "software.find_update", &Dict::new(), "", 10)
        .unwrap()
        .things;
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(text(&updates[0], "title"), "bande-test-hello");
    let package = text(&updates[0], "package").to_owned();
    let got = client
        .get(
            owned.name(),
            "software.get",
            std::slice::from_ref(&package),
            &["installed".to_owned(), "version".to_owned()],
            &Dict::new(),
        )
        .unwrap();
    assert_eq!(text(&got[0], "version"), "1.0");

    let install = owned.arguments("software.install", &[&package]);
    let refused = client
        .prepare(owned.name(), "software.install", &install)
        .unwrap_err();
    assert_eq!(refused.reason, Reason::Conflict);

    let remove = owned.arguments("software.remove", &[&package, "off"]);
    let prepared = client
        .prepare(owned.name(), "software.remove", &remove)
        .unwrap();
    assert_eq!(prepared.effects, vec![bande_intents::Effect::Critical]);
    assert!(
        row_values(&prepared.rows).contains(&"bande-test-extras".to_owned()),
        "{:?}",
        prepared.rows
    );
    assert_eq!(
        client.perform(prepared).unwrap_err().reason,
        Reason::Unavailable
    );
    let removals = packagekit.take_calls();
    assert!(
        removals
            .iter()
            .all(|call| call.method != "RemovePackages" || call.flags & SIMULATE != 0),
        "{removals:?}"
    );

    let check = client
        .prepare(owned.name(), "software.start_check", &Dict::new())
        .unwrap();
    assert_eq!(check.effects, vec![bande_intents::Effect::Disrupt]);
    client.perform(check).unwrap();
    assert!(
        packagekit
            .take_calls()
            .iter()
            .any(|call| call.method == "RefreshCache")
    );

    let update = client
        .prepare(owned.name(), "software.install_update", &Dict::new())
        .unwrap();
    assert_eq!(update.effects, vec![bande_intents::Effect::Critical]);
    assert!(
        row_values(&update.rows).contains(&"bande-test-hello".to_owned()),
        "{:?}",
        update.rows
    );
    assert_eq!(
        client.perform(update).unwrap_err().reason,
        Reason::Unavailable
    );
    assert!(
        packagekit
            .take_calls()
            .iter()
            .all(|call| call.method != "UpdatePackages" || call.flags & SIMULATE != 0),
        "no update is applied before it is allowed"
    );
}

#[test]
fn unused_packages_are_found_and_removed_with_what_only_they_needed() {
    let system = SessionBus::start().unwrap();
    let packagekit = FakePackageKit::start(&system, &[]).unwrap();
    packagekit.install(ORPHAN);
    packagekit.pull_in(FOLLOWER);
    let folder = tempfile::tempdir().unwrap();
    let bin = folder.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(
        bin.join("apt-get"),
        format!(
            "#!/bin/sh\nprintf '%s\\n' 'The following packages were automatically installed and are no longer required:' '  something-else' 'The following packages will be REMOVED:' '  {UNUSED}  not!a&name*' '0 upgraded, 0 newly installed, 1 to remove and 0 not upgraded.'\n"
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("apt-get"), fs::Permissions::from_mode(0o755)).unwrap();
    let program = folder.path().join("software");
    write_program(
        &program,
        &owner_script(
            &system,
            &format!("export PATH=\"{0}:$PATH\"", bin.display()),
        ),
    );
    let owned = Owned::start(program);
    let client = owned.client();

    let found = client
        .find(owned.name(), "software.find_unused", &Dict::new(), "", 10)
        .unwrap()
        .things;
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(text(&found[0], "title"), UNUSED);
    let package = text(&found[0], "reference").to_owned();

    let arguments = owned.arguments("software.remove_unused", &[&package]);
    let prepared = client
        .prepare(owned.name(), "software.remove_unused", &arguments)
        .unwrap();
    assert_eq!(prepared.effects, vec![bande_intents::Effect::Critical]);
    let removed = row_values(&prepared.rows);
    assert!(
        removed.contains(&"bande-test-follower".to_owned()),
        "{removed:?}"
    );
    assert_eq!(
        client.perform(prepared).unwrap_err().reason,
        Reason::Unavailable
    );
    let calls = packagekit.take_calls();
    assert!(
        calls
            .iter()
            .all(|call| call.method != "RemovePackages" || call.flags & SIMULATE != 0),
        "nothing is removed before it is allowed: {calls:?}"
    );
    assert!(
        calls.iter().any(|call| call.method == "RemovePackages"
            && call.flags & SIMULATE != 0
            && call.args == vec![ORPHAN.to_owned()]),
        "only the unused package is simulated for removal: {calls:?}"
    );
}
