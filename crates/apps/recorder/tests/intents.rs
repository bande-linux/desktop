#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use bande_intents::client::text;
use bande_intents::{Client, Dict, Effect, Reason};
use bande_recorder::capture::{self, Encoder, Format, RATE};
use bande_recorder::library::{Entry, Library};
use bande_test_bus::SessionBus;
use bande_test_wayland::headless;
use jiff::Timestamp;
use zbus::zvariant::{OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-recorder");
const NAME: &str = "org.bande.Recorder";
const PATIENCE: Duration = Duration::from_secs(20);
const RECORDED: Duration = Duration::from_secs(3);

fn compositor(folder: &Path) -> PathBuf {
    let socket = folder.join("wayland");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let mut server = headless(640, 480);
        loop {
            if let Ok((stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                server.insert_client(stream).unwrap();
            }
            server.dispatch().unwrap();
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    socket
}

fn tone(path: &Path) {
    let mut encoder = Encoder::create(path, Format::Flac, 1).unwrap();
    let frames = RATE as usize * RECORDED.as_secs() as usize;
    let samples: Vec<f32> = (0..frames)
        .map(|frame| (frame as f32 * 440.0 * std::f32::consts::TAU / RATE as f32).sin() / 2.0)
        .collect();
    encoder.push(&samples).unwrap();
    encoder.finish().unwrap();
}

fn argument(value: &str) -> OwnedValue {
    Value::from(value).try_into().unwrap()
}

#[test]
fn a_program_finds_and_trims_a_recording_and_cannot_start_one_unasked() {
    let home = tempfile::tempdir().unwrap();
    let at = |path: &str| home.path().join(path);
    for folder in [
        "Music/Recordings",
        "manifests",
        "runtime",
        "state",
        "config",
    ] {
        fs::create_dir_all(at(folder)).unwrap();
    }
    // SAFETY: this is the only test in this program and nothing else runs yet, so no other
    // thread reads the environment while it is set.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_STATE_HOME", at("state"));
        std::env::set_var("XDG_CACHE_HOME", at("cache"));
        std::env::set_var("XDG_CONFIG_HOME", at("config"));
        std::env::set_var("XDG_RUNTIME_DIR", at("runtime"));
        std::env::set_var("BANDE_INTENTS", at("manifests"));
        std::env::set_var("LANGUAGE", "en");
    }
    let interview = at("Music/Recordings/Interview.flac");
    tone(&interview);
    Library {
        recordings: vec![Entry {
            id: 1,
            path: interview,
            format: Format::Flac,
            started: Timestamp::now(),
            length: RECORDED,
            marks: Vec::new(),
            agent: None,
            finished: true,
        }],
        ..Library::default()
    }
    .save(&at("state/bande-recorder/recordings.json"))
    .unwrap();
    let bus = SessionBus::start().unwrap();
    let files = bus.connect().unwrap();
    let owner = bande_files_intents::owner();
    owner.write_manifest(&at("manifests")).unwrap();
    let name = owner.bus();
    std::mem::forget(owner.serve(&files).unwrap());
    files.request_name(name).unwrap();
    let written = Command::new(PROGRAM)
        .arg("--write-intents")
        .arg(at("manifests"))
        .status()
        .unwrap();
    assert!(written.success());
    let mut recorder = Command::new(PROGRAM)
        .arg("--intents")
        .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
        .env("WAYLAND_DISPLAY", compositor(home.path()))
        .spawn()
        .unwrap();
    let client = Client::new(&bus.connect().unwrap());
    let until = Instant::now() + PATIENCE;
    let found = loop {
        match client.find(NAME, "recordings.find", &Dict::new(), "", 10) {
            Ok(page) => break page.things,
            Err(refusal) => assert!(Instant::now() < until, "{refusal}"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(found.len(), 1, "{found:?}");
    let recording = text(&found[0], "reference").to_owned();
    assert!(recording.starts_with("files.file:"), "{recording}");
    assert_eq!(text(&found[0], "title"), "Interview");

    let arguments = Dict::from([
        ("recording".to_owned(), argument(&recording)),
        ("format".to_owned(), argument("opus")),
        ("begin".to_owned(), argument("PT1S")),
    ]);
    let prepared = client
        .prepare(NAME, "recordings.create_export", &arguments)
        .unwrap();
    let performed = client.perform(prepared).unwrap();
    assert!(performed.receipt().is_some());
    let part = at("Music/Recordings/Interview (part).opus");
    let length = capture::length_of(&part).unwrap();
    assert!(
        length.abs_diff(RECORDED - Duration::from_secs(1)) < Duration::from_millis(100),
        "the part is {length:?}"
    );

    let prepared = client
        .prepare(NAME, "recordings.start", &Dict::new())
        .unwrap();
    assert_eq!(prepared.effects, vec![Effect::Critical]);
    let refused = client.perform(prepared).unwrap_err();
    assert!(
        matches!(refused.reason, Reason::Unavailable | Reason::Declined),
        "{refused}"
    );
    assert_eq!(fs::read_dir(at("Music/Recordings")).unwrap().count(), 2);
    let _ = recorder.kill();
    let _ = recorder.wait();
}
