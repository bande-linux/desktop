#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use bande_xdg::{Saver, finish_writes, finish_writes_on_terminate};
use rustix::process::{Signal, getpid, kill_process};

const CHILD: &str = "BANDE_FINISH_WRITES_CHILD";
const WITHIN: Duration = Duration::from_secs(5);
const SLOW_WRITE: Duration = Duration::from_millis(300);

fn change_slowly(file: &Path) -> Saver {
    let saver = Saver::of(file);
    saver.change(|text| {
        std::thread::sleep(SLOW_WRITE);
        format!("{text}changed = true\n")
    });
    saver
}

fn child(how: &str, file: &Path) {
    finish_writes_on_terminate(WITHIN).expect("SIGTERM finishes the writes");
    let started = Command::new("sh")
        .args(["-c", "kill -TERM $$; sleep 10"])
        .status()
        .expect("a program");
    assert_eq!(
        started.signal(),
        Some(Signal::TERM.as_raw()),
        "a program the process starts still ends on SIGTERM"
    );
    drop(change_slowly(file));
    match how {
        "quit" => finish_writes(WITHIN),
        _ => {
            kill_process(getpid(), Signal::TERM).expect("SIGTERM");
            std::thread::sleep(WITHIN * 2);
            panic!("SIGTERM did not end the process");
        }
    }
}

fn quit_at_once(how: &str) -> (std::process::ExitStatus, String) {
    let folder = tempfile::tempdir().expect("temporary folder");
    let file = folder.path().join("app.conf");
    let status = Command::new(std::env::current_exe().expect("this test"))
        .env(CHILD, format!("{how}:{}", file.display()))
        .status()
        .expect("the child");
    (status, std::fs::read_to_string(&file).unwrap_or_default())
}

fn main() {
    if let Some(task) = std::env::var_os(CHILD) {
        let task = task.to_string_lossy().into_owned();
        let (how, file) = task.split_once(':').expect("how and file");
        child(how, Path::new(file));
        return;
    }
    let (status, text) = quit_at_once("quit");
    assert!(status.success(), "{status}");
    assert_eq!(
        text, "changed = true\n",
        "a change made just before quitting is saved"
    );
    let (status, text) = quit_at_once("terminate");
    assert_eq!(status.signal(), Some(Signal::TERM.as_raw()), "{status}");
    assert_eq!(
        text, "changed = true\n",
        "a change made just before SIGTERM is saved"
    );
    println!("test finish_writes ... ok");
}
