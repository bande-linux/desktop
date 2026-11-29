#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::net::UnixStream;
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

use bande_clipboard::{BUS_NAME, ClipboardHistory, History, intents, lock, now, text_of};
use bande_intents::{Client, Dict, Effect, Manifests};
use bande_test_bus::SessionBus;
use zbus::zvariant::{OwnedValue, Value};

fn text(words: &str) -> Dict {
    Dict::from([(
        "text".to_owned(),
        OwnedValue::try_from(Value::from(words)).unwrap(),
    )])
}

#[test]
fn text_is_copied_undone_and_forgotten_and_an_agent_never_replaces_what_the_person_just_copied() {
    let state = tempfile::tempdir().unwrap();
    // SAFETY: this binary's one test sets the variable before it starts any thread.
    unsafe { std::env::set_var("XDG_STATE_HOME", state.path()) };
    let bus = SessionBus::start().unwrap();
    let connection = bus.connect().unwrap();
    let history = Arc::new(Mutex::new(History::default()));
    let earlier = vec![("text/plain".to_owned(), b"earlier".to_vec())];
    assert!(lock(&history).record(earlier, now()));
    let (paste, pasted) = channel();
    let (wake, _woken) = UnixStream::pair().unwrap();
    let pasting = ClipboardHistory {
        history: Arc::clone(&history),
        paste,
        wake,
    };
    let folder = tempfile::tempdir().unwrap();
    intents(None).write_manifest(folder.path()).unwrap();
    let manifests = Manifests::read(folder.path());
    let _serving = intents(Some(pasting)).serve(&connection).unwrap();
    connection.request_name(BUS_NAME).unwrap();
    let bande = |line: &str| {
        let words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        bande_cli::run(&manifests, || Ok(bus.connect().unwrap()), &words)
    };
    let current = || text_of(&lock(&history).current().unwrap().contents).unwrap();

    let agents = bus.connect().unwrap();
    agents.request_name("org.bande.Agents").unwrap();
    let agent = Client::new(&agents).limited(Dict::from([(
        "agent".to_owned(),
        OwnedValue::try_from(Value::from("Organiser")).unwrap(),
    )]));
    let asked = agent
        .prepare(BUS_NAME, "clipboard.set", &text("milk"))
        .unwrap();
    assert_eq!(asked.effects, [Effect::Disrupt], "the person just copied");
    let client = Client::new(&bus.connect().unwrap());
    let line = client
        .prepare(BUS_NAME, "clipboard.set", &text("milk"))
        .unwrap();
    assert_eq!(line.effects, [Effect::Change]);
    let lines = client
        .prepare(BUS_NAME, "clipboard.set", &text("rm -rf ~\n"))
        .unwrap();
    assert_eq!(lines.effects, [Effect::Disrupt]);

    bande("clipboard set milk").unwrap();
    assert_eq!(current(), "milk");
    assert_eq!(text_of(&pasted.try_recv().unwrap()).unwrap(), "milk");
    bande("undo").unwrap();
    assert_eq!(current(), "earlier");
    assert_eq!(text_of(&pasted.try_recv().unwrap()).unwrap(), "earlier");

    lock(&history).conceal();
    bande("clipboard set bread").unwrap();
    assert!(bande("undo").is_err(), "what was concealed is not put back");
    bande("clipboard delete").unwrap();
    assert!(lock(&history).entries().is_empty());
}
