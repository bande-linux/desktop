#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use accesskit::{Action, ActionRequest, TreeId};
use bande_calendar::intents::Held;
use bande_calendar::store::{Account, AccountKind, Library};
use bande_calendar::{edit::new_event, settings::CalendarSettings, ui::CalendarView};
use bande_dav::{Client, Service};
use bande_test_bus::xandikos::Xandikos;
use bande_test_intents::{Change, Owned, stands};
use bande_toolkit::ui::{Event, Key, Modifiers};
use bande_toolkit::{Appearance, TextSystem};
use tempfile::TempDir;

const DAY: &str = "2026-12-01T09:00:00[Europe/Stockholm]";
const ANN: &str = "ann@fjord.example";
const FROM: &str = "--starts-after 2026-12-01T00:00:00[Europe/Stockholm]";

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("a folder"))
    }

    fn library(&self) -> Library {
        Library::load(self.0.path().join("bande-calendar"))
    }

    fn program(&self) -> PathBuf {
        let (home, script) = (self.0.path().display(), self.0.path().join("calendar"));
        let program = env!("CARGO_BIN_EXE_bande-calendar");
        let text = format!(
            "#!/bin/sh\nexport XDG_DATA_HOME={home} XDG_CONFIG_HOME={home} TZ=Europe/Stockholm\n\
             [ $# -gt 0 ] || set -- --intents\nexec {program} \"$@\"\n"
        );
        std::fs::write(&script, text).expect("a script");
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&script, mode).expect("permissions");
        script
    }

    fn titles(&self) -> Vec<String> {
        let library = self.library();
        let objects = library.calendars.iter().flat_map(|it| &it.objects);
        let events = objects
            .filter_map(|it| it.parsed.as_ref())
            .flat_map(|it| &it.events);
        let mut titles: Vec<String> = events.map(|event| event.summary.clone()).collect();
        titles.sort();
        titles
    }
}

fn bande(owned: &Owned, line: &str) -> Result<String, String> {
    let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

fn references(json: &str) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(json).expect("JSON");
    let things = json.as_array().expect("things").iter();
    things
        .map(|it| it["reference"].as_str().expect("a reference").into())
        .collect()
}

#[test]
fn events_are_made_changed_removed_and_undone_while_no_window_is_open() {
    let home = Home::new();
    let mut library = home.library();
    let mut work = library.calendars[0].info.clone();
    (work.id, work.name, work.shared) = ("work".into(), "Work".into(), true);
    library.add_calendar(work);
    let owned = Owned::start(home.program());
    let run = |line: &str| bande(&owned, line).unwrap();
    let find = |text: &str| references(&run(&format!("calendar find {text} {FROM} --json")));
    let counts = || (find("standup").len(), find("planning").len());
    run(&format!(
        "calendar create Standup {DAY} --repeats FREQ=DAILY;COUNT=5"
    ));
    let days = find("standup");
    let (first, second, third) = (&days[0], &days[1], &days[2]);
    run(&format!(
        "calendar update {third} --span this-and-following --title Planning"
    ));
    assert_eq!(counts(), (2, 3));
    run("undo");
    assert_eq!(counts(), (5, 0));
    run(&format!("calendar trash {second}"));
    run(&format!("calendar trash {first} --span all"));
    assert_eq!(home.titles(), Vec::<String>::new());
    let gone = references(&run("calendar find --trash on --json"));
    run(&format!("calendar restore {}", gone[0]));
    assert_eq!(find("standup").len(), 4, "the one trashed before stays out");

    run(&format!(
        "calendar create Choir {DAY} --repeats FREQ=WEEKLY;COUNT=3"
    ));
    let weeks = find("choir");
    let (first, second) = (&weeks[0], &weeks[1]);
    run(&format!("calendar trash {first}"));
    run(&format!(
        "calendar update {second} --starts {}",
        DAY.replace("01T", "14T")
    ));
    assert_eq!(find("choir").len(), 2);
    run(&format!(
        "calendar trash {second} --span this-and-following"
    ));
    assert_eq!(
        home.titles(),
        ["Standup"],
        "a series with nothing left goes whole"
    );

    let shared = format!("calendar create Secret {DAY} --calendar work");
    assert!(bande(&owned, &shared).unwrap_err().contains("allowed"));
    assert!(
        bande(
            &owned,
            &format!("calendar create Lunch {DAY} --attendees {ANN}")
        )
        .is_err()
    );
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
    let mut library = home.library();
    let url = found.calendars[0].url.clone();
    let mut work = library.calendars[0].info.clone();
    (work.id, work.account, work.url) = ("work".into(), "jane".into(), Some(url.clone()));
    let kind = AccountKind::CalDav {
        server: server.url().into(),
        user: "jane".into(),
        home: found.home,
        addresses: found.addresses,
    };
    let (id, name) = ("jane".into(), "Jane".into());
    library.add_account(Account { id, name, kind }, vec![work]);
    let owned = Owned::start(home.program());
    let review = format!("calendar create Review {DAY} --calendar work");
    bande(&owned, &review).unwrap();
    let invited = bande(&owned, &format!("{review} --attendees {ANN}"));
    assert!(invited.unwrap_err().contains("allowed"));
    let until = Instant::now() + Duration::from_secs(20);
    let pushed = || client.etags(&url).expect("events").len();
    for (gone, what) in [(false, "the event"), (true, "the undo")] {
        if gone {
            bande(&owned, "undo").unwrap();
        }
        while (pushed() == 0) != gone {
            assert!(Instant::now() < until, "{what} never reached the server");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home::new();
    let change = Change {
        find: "calendar.find_calendar",
        intent: "calendar.create",
        words: &["Lunch", DAY],
    };
    stands(&home.program(), |_| || home.titles().join(", "), &change);
}

#[test]
fn a_change_shows_in_the_open_window_and_waits_for_what_is_being_typed() {
    let home = Home::new();
    let mut library = home.library();
    let now = jiff::Zoned::now();
    let start = now.date().at(9, 0, 0, 0);
    let mut object = new_event(start, start, false, "Lunch", now.time_zone());
    let held = [Held {
        calendar: library.calendars[0].info.id.clone(),
        uid: object.uid().into(),
    }];
    library.put_object(0, object.clone());
    let mut view = CalendarView::new(
        library,
        Appearance::default().palette(),
        TextSystem::new(),
        bande_datetime::DateFormats::from_env(),
        CalendarSettings::default(),
        now,
        bande_inbox::Inbox::new().expect("an inbox").outbox(),
    );
    object.events[0].summary = "Dinner".into();
    view.scene(1000, 700);
    assert!(view.change_for_program(&held, |library| library.put_object(0, object).is_some()));
    view.scene(1000, 700);
    let nodes = view.accessibility().nodes;
    let dinner = |node: &accesskit::Node| node.label().is_some_and(|it| it.contains("Dinner"));
    let (target_node, _) = nodes
        .into_iter()
        .find(|(_, node)| dinner(node))
        .expect("Dinner");
    view.perform(&ActionRequest {
        action: Action::Click,
        target_tree: TreeId::ROOT,
        target_node,
        data: None,
    });
    view.scene(1000, 700);
    view.scene(1000, 700);
    view.handle(&Event::Key {
        key: Key::Character('!'),
        modifiers: Modifiers::default(),
    });
    let remove = |library: &mut Library| {
        library.remove_object(0, 0);
        true
    };
    assert!(
        !view.change_for_program(&held, remove),
        "it is being typed in"
    );
    assert_eq!(view.library().calendars[0].objects.len(), 1);
    view.change_library(|library| library.remove_object(0, 0));
    assert_eq!(
        view.library().calendars[0].objects.len(),
        1,
        "what is edited stays"
    );
}
