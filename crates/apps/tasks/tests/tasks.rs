#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use bande_dav::{Client, Precondition, Resource};
use bande_tasks::intents::Held;
use bande_tasks::store::{Account, AccountKind, Library, ListInfo};
use bande_tasks::sync::{apply, sync_list};
use bande_tasks::todo::{TaskObject, Todo};
use bande_tasks::view::TasksView;
use bande_test_bus::xandikos::Xandikos;
use bande_test_intents::{Change, Owned, stands};
use bande_toolkit::Appearance;
use tempfile::TempDir;

const EVENT: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Other//EN\r\nBEGIN:VEVENT\r\n\
UID:standup\r\nDTSTAMP:20261201T080000Z\r\nDTSTART:20261201T090000Z\r\nSUMMARY:Standup\r\n\
END:VEVENT\r\nEND:VCALENDAR\r\n";

fn titles(library: &Library) -> Vec<(String, bool)> {
    let mut titles: Vec<(String, bool)> = library
        .tasks()
        .map(|(_, task)| (task.todo.summary.clone(), task.todo.done()))
        .collect();
    titles.sort();
    titles
}

#[test]
fn a_list_edited_here_and_by_another_client_agrees_offline_and_after_a_conflict() {
    let Some(server) = Xandikos::start().expect("xandikos") else {
        return;
    };
    let other = Client::tasks(None);
    let found = other.discover_calendars(server.url()).expect("lists");
    let url = found.calendars[0].url.clone();
    other
        .put(&format!("{url}standup.ics"), EVENT, &Precondition::Create)
        .expect("an event beside the tasks");
    let folder = TempDir::new().expect("a folder");
    let mut library = Library::load(folder.path().join("bande-tasks"));
    let kind = AccountKind::CalDav {
        server: server.url().into(),
        user: "jane".into(),
        home: found.home.clone(),
    };
    let account = Account {
        id: "jane".into(),
        name: "Jane".into(),
        kind,
    };
    let list = ListInfo::remote("jane", &found.calendars[0], "#3a7bd5");
    library.add_account(account, vec![list]);
    let at = library
        .lists
        .iter()
        .position(|it| it.info.url.is_some())
        .unwrap();
    let sync = |library: &mut Library| {
        let at = library
            .lists
            .iter()
            .position(|it| it.info.url.is_some())
            .unwrap();
        let synced = sync_list(&other, &library.lists[at].for_sync()).expect("a sync");
        assert_eq!(synced.error, None);
        apply(library, synced).conflicts
    };
    library.put(at, TaskObject::new(Todo::new("milk".into(), "Milk")));
    sync(&mut library);
    assert_eq!(
        titles(&library),
        [("Milk".to_owned(), false)],
        "the event is not a task"
    );

    let href = format!("{url}milk.ics");
    let Resource { etag, data, .. } = other.get(&href).expect("the task");
    let done = data
        .replace("STATUS:NEEDS-ACTION", "STATUS:COMPLETED")
        .replace("END:VTODO", "X-OTHER-CLIENT:kept\r\nEND:VTODO");
    other
        .put(&href, &done, &Precondition::Match(etag.expect("an etag")))
        .expect("the other client's change");
    let mut offline = library
        .task(library.find(&library.lists[at].info.id, "milk").unwrap())
        .unwrap()
        .clone();
    offline.todo.summary = "Oat milk".into();
    library.put(at, offline);
    assert_eq!(sync(&mut library), ["Oat milk"]);
    sync(&mut library);
    let all = other.etags(&url).expect("the list");
    let on_server = other
        .multiget(
            &url,
            &all.into_iter().map(|(href, _)| href).collect::<Vec<_>>(),
        )
        .expect("the tasks");
    let mut seen: Vec<(String, bool)> = on_server
        .iter()
        .filter_map(|it| TaskObject::parse(&it.data))
        .map(|task| (task.todo.summary.clone(), task.todo.done()))
        .collect();
    seen.sort();
    assert_eq!(seen, titles(&library), "both clients show the same");
    assert_eq!(seen, [("Milk".into(), true), ("Oat milk".into(), false)]);
    let event = other.get(&format!("{url}standup.ics")).expect("the event");
    assert!(
        event.data.contains("SUMMARY:Standup"),
        "the event stays Calendar’s"
    );

    let milk = library.find(&library.lists[at].info.id, "milk").unwrap();
    let mut again = library.task(milk).unwrap().clone();
    again.todo.set_done(false, jiff::Timestamp::now());
    library.put(at, again);
    sync(&mut library);
    let kept = other.get(&href).expect("the task").data;
    assert!(
        kept.contains("X-OTHER-CLIENT:kept") && kept.contains("NEEDS-ACTION"),
        "{kept}"
    );
}

struct Home(TempDir);

impl Home {
    fn program(&self) -> PathBuf {
        let (home, script) = (self.0.path().display(), self.0.path().join("tasks"));
        let program = env!("CARGO_BIN_EXE_bande-tasks");
        let text = format!(
            "#!/bin/sh\nexport XDG_DATA_HOME={home} XDG_CONFIG_HOME={home}\n\
             [ $# -gt 0 ] || set -- --intents\nexec {program} \"$@\"\n"
        );
        std::fs::write(&script, text).expect("a script");
        let mode = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&script, mode).expect("permissions");
        script
    }

    fn titles(&self) -> Vec<(String, bool)> {
        titles(&Library::load(self.0.path().join("bande-tasks")))
    }
}

#[test]
fn milk_goes_on_the_shopping_list_without_a_question_and_undo_takes_it_back() {
    let home = Home(TempDir::new().expect("a folder"));
    let mut library = Library::load(home.0.path().join("bande-tasks"));
    let mut family = ListInfo::local("Family", "#e0533d");
    (family.id, family.shared) = ("family".into(), true);
    library.add_list(family);
    drop(library);
    let owned = Owned::start(home.program());
    let run = |line: &str| {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
    };
    run("tasks create-list Shopping").unwrap();
    let found: serde_json::Value =
        serde_json::from_str(&run("tasks find-list shopping --json").unwrap()).unwrap();
    let shopping = found[0]["reference"].as_str().unwrap().to_owned();
    run(&format!("tasks create Milk --list {shopping}")).unwrap();
    assert_eq!(home.titles(), [("Milk".to_owned(), false)]);
    let found: serde_json::Value =
        serde_json::from_str(&run("tasks find milk --json").unwrap()).unwrap();
    let milk = found[0]["reference"].as_str().unwrap().to_owned();
    run(&format!("tasks set-done {milk} --done on")).unwrap();
    assert_eq!(home.titles(), [("Milk".to_owned(), true)]);
    run("undo").unwrap();
    assert_eq!(home.titles(), [("Milk".to_owned(), false)]);
    let library = Library::load(home.0.path().join("bande-tasks"));
    let (found, _) = library.tasks().next().unwrap();
    let held = Held::of(&library, found).unwrap();
    let mut view = TasksView::new(library, Appearance::default());
    view.select_held(&held);
    view.draw(1040, 640);
    let shown = view.ui().accessibility().nodes;
    let shows = |text: &str| {
        shown.iter().any(|(_, node)| {
            node.label().is_some_and(|it| it.contains(text))
                || node.value().is_some_and(|it| it.contains(text))
        })
    };
    assert!(shows("Milk") && shows("Shopping"), "the window shows it");
    let family = run("tasks create Secret --list family");
    assert!(
        family.unwrap_err().contains("allowed"),
        "a shared list asks first"
    );
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home(TempDir::new().expect("a folder"));
    let change = Change {
        find: "tasks.find_list",
        intent: "tasks.create",
        words: &["Milk"],
    };
    stands(
        &home.program(),
        |_| || format!("{:?}", home.titles()),
        &change,
    );
}
