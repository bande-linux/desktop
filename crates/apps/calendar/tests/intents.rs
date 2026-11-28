#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use accesskit::Role;
use bande_calendar::edit::new_event;
use bande_calendar::intents::Held;
use bande_calendar::settings::CalendarSettings;
use bande_calendar::store::{Account, AccountKind, CalendarInfo, Library};
use bande_calendar::ui::CalendarView;
use bande_datetime::DateFormats;
use bande_dav::xml::parse_multistatus;
use bande_dav::{Client, Service};
use bande_inbox::Inbox;
use bande_test_bus::xandikos::Xandikos;
use bande_test_intents::{Change, Owned, stands};
use bande_toolkit::ui::{Event, Key, Modifiers};
use bande_toolkit::{Appearance, TextSystem};
use tempfile::TempDir;

const WORK: &str = "work";

fn calendar() -> CalendarInfo {
    CalendarInfo {
        id: WORK.into(),
        account: "local".into(),
        url: None,
        name: "Work".into(),
        color: "#3366CC".into(),
        read_only: false,
        visible: false,
        ctag: None,
        sync_token: None,
        refreshed: None,
        opened: false,
        shared: true,
    }
}

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("a folder"))
    }

    fn data(&self) -> PathBuf {
        self.0.path().join("bande-calendar")
    }

    fn program(&self) -> PathBuf {
        let home = self.0.path().display();
        let script = self.0.path().join("calendar");
        let program = env!("CARGO_BIN_EXE_bande-calendar");
        let text = format!(
            "#!/bin/sh\nexport XDG_DATA_HOME={home} XDG_CONFIG_HOME={home} TZ=Europe/Stockholm\n\
             [ $# -gt 0 ] || set -- --intents\nexec {program} \"$@\"\n"
        );
        fs::write(&script, text).expect("a script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("permissions");
        script
    }

    fn shared_calendar(&self) {
        let mut library = Library::load(self.data());
        library.add_calendar(calendar());
    }

    fn titles(&self) -> Vec<String> {
        let mut titles: Vec<String> = Library::load(self.data())
            .calendars
            .iter()
            .flat_map(|calendar| &calendar.objects)
            .filter_map(|stored| stored.parsed.as_ref())
            .flat_map(|object| object.events.iter().map(|event| event.summary.clone()))
            .collect();
        titles.sort();
        titles
    }
}

fn bande(owned: &Owned, words: &[&str]) -> Result<String, String> {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

fn references(found: &str) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(found).expect("JSON");
    json.as_array()
        .expect("things")
        .iter()
        .map(|thing| thing["reference"].as_str().expect("a reference").to_owned())
        .collect()
}

#[test]
fn events_are_made_changed_removed_and_undone_while_no_window_is_open() {
    let home = Home::new();
    home.shared_calendar();
    let owned = Owned::start(home.program());
    let at = |day: u8| format!("2026-12-{day:02}T09:00:00[Europe/Stockholm]");
    bande(
        &owned,
        &[
            "calendar",
            "create",
            "Standup",
            &at(1),
            "--repeats",
            "FREQ=DAILY;COUNT=5",
        ],
    )
    .unwrap();
    let find = |text: &str| {
        let window = ["--starts-after", "2026-12-01T00:00:00[Europe/Stockholm]"];
        let words = [&["calendar", "find", text], &window[..], &["--json"]].concat();
        references(&bande(&owned, &words).unwrap())
    };
    let days = find("standup");
    assert_eq!(days.len(), 5);
    let update = [
        "calendar",
        "update",
        &days[2],
        "--span",
        "this-and-following",
        "--title",
        "Planning",
    ];
    bande(&owned, &update).unwrap();
    assert_eq!((find("standup").len(), find("planning").len()), (2, 3));
    bande(&owned, &["undo"]).unwrap();
    assert_eq!((find("standup").len(), find("planning").len()), (5, 0));
    bande(&owned, &["calendar", "trash", &days[1]]).unwrap();
    assert_eq!(find("standup").len(), 4);
    bande(&owned, &["calendar", "trash", &days[0], "--span", "all"]).unwrap();
    assert_eq!(home.titles(), Vec::<String>::new());
    let gone = bande(&owned, &["calendar", "find", "--trash", "on", "--json"]).unwrap();
    bande(&owned, &["calendar", "restore", &references(&gone)[0]]).unwrap();
    assert_eq!(find("standup").len(), 4);

    let weekly = [
        "calendar",
        "create",
        "Choir",
        &at(1),
        "--repeats",
        "FREQ=WEEKLY;COUNT=3",
    ];
    bande(&owned, &weekly).unwrap();
    let weeks = find("choir");
    bande(&owned, &["calendar", "trash", &weeks[0]]).unwrap();
    let later = ["calendar", "update", &weeks[1], "--starts", &at(14)];
    bande(&owned, &later).unwrap();
    assert_eq!(find("choir").len(), 2);
    let rest = [
        "calendar",
        "trash",
        &weeks[1],
        "--span",
        "this-and-following",
    ];
    bande(&owned, &rest).unwrap();
    assert_eq!(home.titles(), ["Standup"]);

    let shared = bande(
        &owned,
        &["calendar", "create", "Secret", &at(1), "--calendar", WORK],
    );
    assert!(shared.unwrap_err().contains("allowed"));
    let invited = [
        "calendar",
        "create",
        "Lunch",
        &at(1),
        "--attendees",
        "ann@fjord.example",
    ];
    assert!(bande(&owned, &invited).is_err());
    assert_eq!(home.titles(), ["Standup"]);
}

#[test]
fn an_event_made_while_no_window_is_open_reaches_the_server() {
    let Some(server) = Xandikos::start().expect("xandikos") else {
        return;
    };
    let client = Client::new(Service::CalDav, None);
    let found = client.discover_calendars(server.url()).expect("calendars");
    let home = Home::new();
    Library::load(home.data()).add_account(
        Account {
            id: "jane".into(),
            name: "Jane".into(),
            kind: AccountKind::CalDav {
                server: server.url().into(),
                user: "jane".into(),
                home: found.home,
                addresses: found.addresses,
            },
        },
        vec![CalendarInfo {
            id: WORK.into(),
            account: "jane".into(),
            url: Some(found.calendars[0].url.clone()),
            shared: false,
            ..calendar()
        }],
    );
    let owned = Owned::start(home.program());
    let at = "2026-12-01T09:00:00[Europe/Stockholm]";
    let words = ["calendar", "create", "Review", at, "--calendar", WORK];
    bande(&owned, &words).unwrap();
    let invited = [&words[..], &["--attendees", "ann@fjord.example"]].concat();
    assert!(bande(&owned, &invited).unwrap_err().contains("allowed"));
    let until = Instant::now() + Duration::from_secs(20);
    let pushed = || client.etags(&found.calendars[0].url).expect("events").len();
    while pushed() == 0 {
        assert!(Instant::now() < until, "the event never reached the server");
        std::thread::sleep(Duration::from_millis(50));
    }
    bande(&owned, &["undo"]).unwrap();
    while pushed() > 0 {
        assert!(Instant::now() < until, "the undo never reached the server");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home::new();
    stands(
        &home.program(),
        |_| || home.titles().join(", "),
        &Change {
            find: "calendar.find_calendar",
            intent: "calendar.create",
            words: &["Lunch", "2026-12-01T12:00:00[Europe/Stockholm]"],
        },
    );
}

#[test]
fn a_change_shows_in_the_open_window_and_waits_for_what_is_being_typed() {
    let folder = tempfile::tempdir().expect("a folder");
    let mut library = Library::load(folder.path().to_path_buf());
    let now = jiff::Zoned::now();
    let start = now.date().at(9, 0, 0, 0);
    let object = new_event(start, start, false, "Lunch", now.time_zone());
    let held = Held {
        calendar: library.calendars[0].info.id.clone(),
        uid: object.uid().to_owned(),
    };
    library.put_object(0, object.clone());
    let mut view = CalendarView::new(
        library,
        Appearance::default().palette(),
        TextSystem::new(),
        DateFormats::from_env(),
        CalendarSettings::default(),
        now,
        Inbox::new().expect("an inbox").outbox(),
    );
    let mut renamed = object;
    renamed.events[0].summary = "Dinner".to_owned();
    view.scene(1000, 700);
    let rename = renamed.clone();
    assert!(
        view.change_for_program(std::slice::from_ref(&held), move |library| {
            library.put_object(0, rename);
            true
        })
    );
    view.scene(1000, 700);
    let shows = |view: &CalendarView, text: &str| {
        view.accessibility().nodes.iter().any(|(_, node)| {
            node.label().is_some_and(|label| label.contains(text))
                || node.value().is_some_and(|value| value.contains(text))
        })
    };
    assert!(shows(&view, "Dinner"));

    let event = view
        .accessibility()
        .nodes
        .into_iter()
        .find(|(_, node)| node.label().is_some_and(|label| label.contains("Dinner")))
        .expect("the event");
    view.perform(&accesskit::ActionRequest {
        action: accesskit::Action::Click,
        target_tree: accesskit::TreeId::ROOT,
        target_node: event.0,
        data: None,
    });
    view.scene(1000, 700);
    view.scene(1000, 700);
    assert!(
        view.accessibility()
            .nodes
            .iter()
            .any(|(_, node)| node.role() == Role::TextInput)
    );
    view.handle(&Event::Key {
        key: Key::Character('!'),
        modifiers: Modifiers::default(),
    });
    assert!(
        !view.change_for_program(std::slice::from_ref(&held), |library| {
            library.remove_object(0, 0);
            true
        })
    );
    assert_eq!(view.library().calendars[0].objects.len(), 1);
    view.change_library(|library| library.remove_object(0, 0));
    assert_eq!(
        view.library().calendars[0].objects.len(),
        1,
        "what is edited stays"
    );
}

#[test]
fn a_calendar_someone_else_can_read_is_known_from_its_server() {
    let shared = |properties: &str| {
        let body = format!(
            "<d:multistatus xmlns:d=\"DAV:\" xmlns:cs=\"http://calendarserver.org/ns/\"><d:response>\
             <d:href>/work/</d:href><d:propstat><d:prop><d:current-user-principal><d:href>/me/</d:href>\
             </d:current-user-principal>{properties}</d:prop></d:propstat></d:response></d:multistatus>"
        );
        let status = parse_multistatus(&body).expect("XML");
        status.entries[0].shared("https://fjord.example/work/")
    };
    let owner = |path: &str| format!("<d:owner><d:href>{path}</d:href></d:owner>");
    assert!(!shared(""));
    assert!(!shared(&owner("https://fjord.example/me/")));
    assert!(shared(&owner("/ann/")));
    assert!(!shared("<d:share-access><d:not-shared/></d:share-access>"));
    assert!(shared("<d:share-access><d:shared-owner/></d:share-access>"));
    assert!(shared(
        "<d:invite><d:sharee><d:href>mailto:ann@fjord.example</d:href></d:sharee></d:invite>"
    ));
    assert!(shared(
        "<cs:invite><cs:user><d:href>/ann/</d:href></cs:user></cs:invite>"
    ));
}
