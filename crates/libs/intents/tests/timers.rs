#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use bande_intents::{Due, Timers};
use jiff::Timestamp;

const PATIENCE: Duration = Duration::from_secs(5);

fn arrived(hearing: &Receiver<Due>) -> Due {
    let before = Instant::now();
    hearing.recv_timeout(PATIENCE).unwrap_or_else(|missed| {
        panic!(
            "work arrives at its time: {missed} after {:?}",
            before.elapsed()
        )
    })
}

/// What is kept, as the kept file lists it.
#[derive(serde::Deserialize)]
struct Kept {
    key: String,
}

#[test]
fn work_arrives_at_its_time_and_is_kept_when_the_program_ends() {
    let folder = tempfile::tempdir().unwrap();
    let (telling, hearing) = std::sync::mpsc::channel();
    let timers = Timers::open(
        folder.path(),
        std::sync::Arc::new(move |due| {
            telling.send(due).expect("the test is listening");
        }),
    )
    .unwrap();
    let now = Timestamp::now().as_second();
    timers
        .add(
            Timestamp::from_second(now + 300).unwrap(),
            "back up every Friday",
        )
        .unwrap();
    timers
        .add(Timestamp::from_second(now + 1).unwrap(), "round now")
        .unwrap();
    timers
        .add(Timestamp::from_second(now + 600).unwrap(), "taken away")
        .unwrap();
    timers.forget("taken away").unwrap();

    let near = arrived(&hearing);
    assert_eq!(near.key, "round now");
    assert_eq!(
        near.when,
        Timestamp::from_second(now + 1).unwrap(),
        "work arrives when it is due, not when something else is"
    );

    let kept = std::fs::read_to_string(folder.path().join("timers.json")).unwrap();
    let held: Vec<Kept> = serde_json::from_str(&kept).unwrap();
    let keys: Vec<&str> = held.iter().map(|held| held.key.as_str()).collect();
    assert!(
        keys.contains(&"back up every Friday"),
        "what is not due stays kept: {kept}"
    );
    assert!(!keys.contains(&"round now"), "what ran is taken");
    assert!(!keys.contains(&"taken away"), "what is forgotten is gone");
}
