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

fn row_values(rows: &[Dict]) -> Vec<String> {
    rows.iter()
        .map(|row| text(row, "value").to_owned())
        .collect()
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
    let script = format!(
        "#!/bin/sh\nexport DBUS_SYSTEM_BUS_ADDRESS='{}'\n[ \"$1\" ] || set -- --intents\nexec '{}' \"$@\"\n",
        system.address(),
        env!("CARGO_BIN_EXE_bande-software")
    );
    fs::write(&program, script).unwrap();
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
}
