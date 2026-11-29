#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use bande_intents::client::text;
use bande_intents::{Dict, Reason};
use bande_test_bus::SessionBus;
use bande_test_intents::Owned;
use zbus::object_server::{ObjectServer, SignalEmitter};
use zbus::zvariant::{OwnedObjectPath, Value};

const INSTALLED: &str = "bande-test-hello;1.0;all;installed:debian-forky-main";
const NEWER: &str = "bande-test-hello;2.0;all;debian-forky-main";
const EXTRAS: &str = "bande-test-extras;1.0;all;installed:debian-forky-main";
const FILTER_INSTALLED: u64 = 1 << 2;
const SIMULATE: u64 = 1 << 2;
const INFO_INSTALLED: u32 = 1;
const INFO_AVAILABLE: u32 = 2;
const INFO_NORMAL: u32 = 5;
const INFO_REMOVING: u32 = 13;
const EXIT_SUCCESS: u32 = 1;

type Calls = Arc<Mutex<Vec<(String, u64)>>>;

struct PackageKit(Calls);

#[zbus::interface(name = "org.freedesktop.PackageKit")]
impl PackageKit {
    async fn create_transaction(
        &self,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> OwnedObjectPath {
        let path = OwnedObjectPath::try_from("/transaction").unwrap();
        let _ = server.remove::<Transaction, _>(&path).await;
        server
            .at(&path, Transaction(Arc::clone(&self.0)))
            .await
            .unwrap();
        path
    }
}

struct Transaction(Calls);

impl Transaction {
    fn called(&self, method: &str, flags: u64) {
        self.0.lock().unwrap().push((method.to_owned(), flags));
    }
}

#[zbus::interface(name = "org.freedesktop.PackageKit.Transaction")]
impl Transaction {
    fn set_hints(&self, _hints: Vec<String>) {}

    async fn get_updates(&self, _filter: u64, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        Self::package(&emitter, INFO_NORMAL, NEWER, "").await.unwrap();
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    async fn resolve(
        &self,
        filter: u64,
        names: Vec<String>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        if names.iter().any(|name| name == "bande-test-hello") {
            Self::package(&emitter, INFO_INSTALLED, INSTALLED, "A greeting")
                .await
                .unwrap();
            if filter & FILTER_INSTALLED == 0 {
                Self::package(&emitter, INFO_AVAILABLE, NEWER, "A greeting")
                    .await
                    .unwrap();
            }
        }
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    async fn get_details(
        &self,
        ids: Vec<String>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        for id in ids {
            let details = HashMap::from([
                ("package-id", Value::from(id)),
                ("summary", Value::from("A greeting")),
                ("size", Value::from(4096_u64)),
                ("download-size", Value::from(1024_u64)),
            ]);
            emitter
                .emit("org.freedesktop.PackageKit.Transaction", "Details", &(details,))
                .await
                .unwrap();
        }
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    async fn remove_packages(
        &self,
        flags: u64,
        ids: Vec<String>,
        _allow_deps: bool,
        _autoremove: bool,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.called("RemovePackages", flags);
        for id in ids.iter().map(String::as_str).chain([EXTRAS]) {
            Self::package(&emitter, INFO_REMOVING, id, "").await.unwrap();
        }
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    async fn install_packages(
        &self,
        flags: u64,
        _ids: Vec<String>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) {
        self.called("InstallPackages", flags);
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    async fn refresh_cache(&self, _force: bool, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) {
        self.called("RefreshCache", 0);
        Self::finished(&emitter, EXIT_SUCCESS, 0).await.unwrap();
    }

    #[zbus(signal)]
    async fn package(
        emitter: &SignalEmitter<'_>,
        info: u32,
        id: &str,
        summary: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn finished(emitter: &SignalEmitter<'_>, exit: u32, runtime: u32) -> zbus::Result<()>;
}

fn row_values(rows: &[Dict]) -> Vec<String> {
    rows.iter().map(|row| text(row, "value").to_owned()).collect()
}

#[test]
fn an_update_names_its_package_whose_removal_lists_what_goes_with_it_and_waits_for_allow() {
    let system = SessionBus::start().unwrap();
    let calls = Calls::default();
    let _daemon = zbus::blocking::connection::Builder::address(system.address())
        .unwrap()
        .serve_at("/org/freedesktop/PackageKit", PackageKit(Arc::clone(&calls)))
        .unwrap()
        .name("org.freedesktop.PackageKit")
        .unwrap()
        .build()
        .unwrap();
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
            &[package.clone()],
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
    let removals = calls.lock().unwrap().clone();
    assert!(
        removals
            .iter()
            .all(|(method, flags)| method != "RemovePackages" || flags & SIMULATE != 0),
        "{removals:?}"
    );

    let check = client
        .prepare(owned.name(), "software.start_check", &Dict::new())
        .unwrap();
    assert_eq!(check.effects, vec![bande_intents::Effect::Disrupt]);
    client.perform(check).unwrap();
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|(method, _)| method == "RefreshCache")
    );
}
