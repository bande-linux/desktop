#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Command;

use bande_intents::client::text;
use bande_intents::{Dict, Reason};
use bande_test_intents::Owned;
use zbus::zvariant::Value;

fn the_session_needs(process: u32) -> bool {
    let group = fs::read_to_string(format!("/proc/{process}/cgroup")).unwrap();
    group.trim().rsplit('/').any(|part| {
        part == "session.slice"
            || part == "init.scope"
            || (part.starts_with("session-") && part.ends_with(".scope"))
    })
}

#[test]
fn a_process_is_found_by_name_and_asked_to_quit_unless_the_session_needs_it() {
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("monitor");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" ] || set -- --intents\nexec '{}' \"$@\"\n",
        env!("CARGO_BIN_EXE_bande-monitor")
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let copy = folder.path().join("bande-nap-test");
    fs::copy("/usr/bin/sleep", &copy).unwrap();
    let mut child = Command::new(&copy)
        .arg0("bande-nap-test")
        .arg("60")
        .spawn()
        .unwrap();
    let owned = Owned::start(program);
    let client = owned.client();
    let words = Dict::from([(
        "text".to_owned(),
        Value::from("bande-nap-test").try_into().unwrap(),
    )]);
    let found = client
        .find(owned.name(), "processes.find", &words, "", 10)
        .unwrap()
        .things;
    assert_eq!(found.len(), 1, "{found:?}");
    let reference = text(&found[0], "reference");
    let stop = |force: &str| {
        let arguments = owned.arguments("processes.stop", &[reference, force]);
        client
            .prepare(owned.name(), "processes.stop", &arguments)
            .and_then(|prepared| client.perform(prepared))
    };
    if the_session_needs(child.id()) {
        assert_eq!(stop("on").unwrap_err().reason, Reason::Failed);
        assert_eq!(stop("off").unwrap_err().reason, Reason::Failed);
        assert_eq!(child.try_wait().unwrap(), None);
        child.kill().unwrap();
        child.wait().unwrap();
        return;
    }
    assert_eq!(stop("on").unwrap_err().reason, Reason::Unavailable);
    assert_eq!(child.try_wait().unwrap(), None);
    stop("off").unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(15));
}
