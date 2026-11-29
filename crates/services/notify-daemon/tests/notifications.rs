#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;

use bande_notify::Urgency;
use bande_notify::client::{NotificationsProxy, Request, notify};
use bande_test_intents::{Change, Owned, stands};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-notify");
const APP: &str = "org.example.Radio";

fn install_app() -> tempfile::TempDir {
    let data = tempfile::tempdir().unwrap();
    let applications = data.path().join("applications");
    std::fs::create_dir(&applications).unwrap();
    std::fs::write(
        applications.join(format!("{APP}.desktop")),
        "[Desktop Entry]\nType=Application\nName=Radio\nExec=radio\n",
    )
    .unwrap();
    // SAFETY: this binary's one test sets the variables before it starts any thread.
    unsafe {
        std::env::set_var("XDG_DATA_HOME", data.path());
        std::env::set_var("XDG_DATA_DIRS", data.path());
    }
    data
}

fn post(connection: &zbus::blocking::Connection, summary: &str) {
    notify(
        connection,
        &Request {
            app_name: "Radio",
            replaces_id: 0,
            app_icon: "",
            summary,
            body: "",
            actions: &[],
            urgency: Urgency::Critical,
            sound: None,
            desktop_entry: Some(APP),
        },
    )
    .unwrap();
}

fn bande(owned: &Owned, line: &str) -> Result<String, String> {
    let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

#[test]
fn notifications_are_found_made_and_dismissed_and_the_owner_stands_what_every_owner_must() {
    let _data = install_app();
    let owned = Owned::start(PROGRAM);
    post(&owned.connect(), "Tonight's concert");
    let found = bande(&owned, "notifications find concert").unwrap();
    assert!(found.contains("Tonight"), "{found}");
    bande(&owned, "notifications create Tea").unwrap();
    assert!(
        bande(&owned, "notifications find tea")
            .unwrap()
            .contains("Tea")
    );
    bande(&owned, "undo").unwrap();
    let left = bande(&owned, "notifications find tea").unwrap();
    assert!(!left.contains("Tea"), "{left}");
    bande(&owned, "notifications dismiss --app org.example.Radio").unwrap();
    let after = bande(&owned, "notifications find concert").unwrap();
    assert!(!after.contains("Tonight"), "{after}");
    drop(owned);

    stands(
        Path::new(PROGRAM),
        |bus| {
            let connection = bus.connect().unwrap();
            post(&connection, "Now playing");
            move || {
                format!(
                    "{:?}",
                    NotificationsProxy::new(&connection).unwrap().get_apps()
                )
            }
        },
        &Change {
            find: "notifications.find_rule",
            intent: "notifications.set_rule",
            words: &["org.example.Radio", "quiet"],
        },
    );
}
