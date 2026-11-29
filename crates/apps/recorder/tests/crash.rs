#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use bande_recorder::capture::{self, Format, Reader, Recording};
use gstreamer as gst;

const TEST: &str = "a_recording_survives_a_crash_up_to_its_last_second";
const RECORDING: &str = "BANDE_RECORDER_RECORDING";
const RECORDED: Duration = Duration::from_secs(3);
const LAST_SECOND: Duration = Duration::from_secs(1);
const PATIENCE: Duration = Duration::from_secs(20);

fn record_until_killed(path: &Path) -> ! {
    gst::init().unwrap();
    let source = gst::ElementFactory::make("audiotestsrc")
        .property("is-live", true)
        .build()
        .unwrap();
    let format = match path.extension().and_then(|it| it.to_str()) {
        Some("flac") => Format::Flac,
        _ => Format::Opus,
    };
    let reader = Reader::live(source, false).unwrap();
    let _recording = Recording::start(reader, path.to_path_buf(), format).unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn a_recording_survives_a_crash_up_to_its_last_second() {
    if let Some(path) = std::env::var_os(RECORDING) {
        record_until_killed(Path::new(&path));
    }
    let folder = tempfile::tempdir().unwrap();
    for format in Format::ALL {
        let path = folder
            .path()
            .join(format!("crashed.{}", format.extension()));
        std::fs::File::create_new(&path).unwrap();
        let mut recorder = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(RECORDING, &path)
            .spawn()
            .unwrap();
        let until = Instant::now() + PATIENCE;
        while std::fs::metadata(&path).unwrap().len() == 0 {
            assert!(Instant::now() < until, "nothing was written");
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(RECORDED);
        recorder.kill().unwrap();
        recorder.wait().unwrap();
        let kept = capture::length_of(&path).unwrap();
        assert!(
            kept + LAST_SECOND >= RECORDED,
            "{} keeps {kept:?} of {RECORDED:?}",
            format.title()
        );
    }
}
