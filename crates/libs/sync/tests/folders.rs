#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use bande_fs::Trash;
use bande_sync::{
    Folder, FolderBackend, Held, Keep, Look, Pair, Refusal, Report, Settings, State, Stop, Store,
    new_id, refusal,
};

type FolderPair = Pair<Folder, FolderBackend>;

fn pair(root: &Path, computer: &str) -> FolderPair {
    let here = root.join(computer);
    fs::create_dir_all(&here).unwrap();
    fs::create_dir_all(root.join("there")).unwrap();
    let pair = Pair::new(
        Folder::new(
            here,
            Trash::isolated(root.join(format!("trash-{computer}")), 1000),
        ),
        FolderBackend::new(root.join("there")),
        Store::open(&root.join(format!("{computer}.db"))).unwrap(),
        Settings {
            computer: computer.to_owned(),
            left_out: vec!["private".to_owned()],
        },
        Box::new({
            let computer = computer.to_owned();
            move |_| format!("from {computer}, 25 Nov 14:02")
        }),
    );
    if !pair.is_set_up().unwrap() {
        pair.set_up(&new_id().unwrap()).unwrap();
    }
    pair
}

fn settle() {
    std::thread::sleep(Duration::from_millis(3100));
}

fn sync(pair: &mut FolderPair) -> Report {
    let report = pair.run(&Look::default()).unwrap();
    assert_eq!(report.state, State::Done, "{report:?}");
    report
}

fn text(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

#[test]
fn real_folders_are_kept_the_same() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut one = pair(root, "one");
    let mut two = pair(root, "two");
    let (here, there, other) = (root.join("one"), root.join("there"), root.join("two"));

    fs::create_dir(here.join("sub")).unwrap();
    fs::create_dir(here.join("private")).unwrap();
    fs::write(here.join("private/secret"), "mine").unwrap();
    fs::write(here.join("sub/run.sh"), "#!").unwrap();
    fs::set_permissions(here.join("sub/run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    File::open(here.join("sub/run.sh"))
        .unwrap()
        .set_modified(time)
        .unwrap();
    fs::write(here.join("Report.odt"), "first").unwrap();
    std::os::unix::fs::symlink("/etc/passwd", here.join("link")).unwrap();
    assert!(
        sync(&mut one)
            .held
            .iter()
            .any(|(_, why)| *why == Held::Busy)
    );
    settle();
    let report = sync(&mut one);
    assert!(report.held.contains(&("link".to_owned(), Held::Special)));
    sync(&mut two);
    assert_eq!(text(&other.join("Report.odt")), "first");
    let kept = fs::metadata(other.join("sub/run.sh")).unwrap();
    assert_eq!(kept.permissions().mode() & 0o100, 0o100);
    assert_eq!(kept.modified().unwrap(), time);
    assert!(!there.join("private").exists() && !there.join("link").exists());

    settle();
    fs::write(here.join("Report.odt"), "from one").unwrap();
    fs::write(other.join("Report.odt"), "from two").unwrap();
    fs::rename(here.join("sub"), here.join("moved")).unwrap();
    let mut writing = OpenOptions::new()
        .append(true)
        .open(other.join("sub/run.sh"))
        .unwrap();
    settle();
    sync(&mut one);
    assert_eq!(text(&there.join("Report.odt")), "from one");
    let report = sync(&mut two);
    assert!(report.held.contains(&("sub/run.sh".to_owned(), Held::Busy)));
    let copy = other.join("Report (from two, 25 Nov 14.02).odt");
    assert_eq!(text(&copy), "from two");
    assert_eq!(text(&other.join("Report.odt")), "from one");
    writing.write_all(b"later").unwrap();
    drop(writing);
    settle();
    sync(&mut two);
    assert_eq!(text(&other.join("moved/run.sh")), "#!");
    assert_eq!(text(&other.join("sub/run.sh")), "#!later");

    let conflict = two.conflicts().unwrap().remove(0);
    settle();
    sync(&mut two);
    two.resolve(&conflict, Keep::Other).unwrap();
    assert_eq!(text(&other.join("Report.odt")), "from two");
    settle();
    sync(&mut two);
    sync(&mut one);
    assert_eq!(text(&here.join("Report.odt")), "from two");
    settle();
    let quiet = sync(&mut one);
    assert_eq!((quiet.up, quiet.down, quiet.moved), (0, 0, 0));

    fs::rename(&here, root.join("away")).unwrap();
    let stopped = one.run(&Look::default()).unwrap().state;
    assert_eq!(stopped, State::Stopped(Stop::FolderMissing));
    fs::create_dir(&here).unwrap();
    let stopped = one.run(&Look::default()).unwrap().state;
    assert_eq!(stopped, State::Stopped(Stop::AnotherFolder));
    fs::remove_dir(&here).unwrap();
    fs::rename(root.join("away"), &here).unwrap();
    sync(&mut one);
    assert_eq!(
        refusal(
            &here.join("sub"),
            std::slice::from_ref(&here),
            &Trash::isolated(root.join("t"), 1000)
        ),
        Some(Refusal::Within(here.canonicalize().unwrap()))
    );
}
