#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "simulator/random.rs"]
mod random;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use bande_fs::Trash;
use bande_sync::{
    Answer, Folder, FolderBackend, Held, Keep, Look, Pair, Refusal, Report, Settings, State, Stop,
    Store, new_id, refusal,
};

use random::Random;
use rustix::fs::{CWD, RenameFlags, renameat_with};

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

struct Live {
    root: PathBuf,
    contents: HashMap<String, &'static str>,
    number: u64,
    writing: Vec<(File, String)>,
    random: Random,
}

impl Live {
    fn files(&self, place: &str) -> Vec<PathBuf> {
        let mut files = Vec::new();
        let mut folders = vec![self.root.join(place)];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                let path = entry.path();
                if entry.file_name() == ".bande-sync" {
                    continue;
                }
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => folders.push(path),
                    Ok(_) => files.push(path),
                    Err(_) => {}
                }
            }
        }
        files
    }

    fn new_content(&mut self, how: &'static str) -> String {
        self.number += 1;
        let length = if self.random.chance(1000) {
            3_000_000
        } else {
            self.random.below(2000)
        };
        let content = format!("{:08}{}", self.number, "x".repeat(length));
        self.contents.insert(content.clone(), how);
        content
    }

    fn took(&mut self, aside: &Path) {
        let gone = fs::metadata(aside).unwrap().ino();
        for (open, content) in &self.writing {
            if open.metadata().unwrap().ino() == gone {
                self.contents.remove(content);
            }
        }
        if let Ok(old) = fs::read_to_string(aside) {
            self.contents.remove(&old);
        }
        fs::remove_file(aside).unwrap();
    }

    fn edit(&mut self) {
        let place = ["one", "two", "there"][self.random.below(3)];
        let files = self.files(place);
        let aside = self.root.join("aside");
        let file = self.random.pick(&files).cloned();
        match (self.random.between(0, 10), file) {
            (0..=3, _) | (_, None) => {
                let folder = ["", "sub", "sub/deep"][self.random.below(3)];
                let folder = self.root.join(place).join(folder);
                let name = format!("f{}", self.random.below(30));
                let content = self.new_content("made");
                fs::write(&aside, &content).unwrap();
                let made = fs::create_dir_all(&folder).and_then(|()| {
                    let flags = RenameFlags::NOREPLACE;
                    Ok(renameat_with(CWD, &aside, CWD, folder.join(name), flags)?)
                });
                if made.is_err() {
                    self.took(&aside);
                }
            }
            (4..=5, Some(file)) => {
                let content = self.new_content("saved");
                fs::write(&aside, &content).unwrap();
                if renameat_with(CWD, &aside, CWD, &file, RenameFlags::EXCHANGE).is_err() {
                    self.contents.remove(&content);
                }
                self.took(&aside);
            }
            (6..=7, Some(file)) if place != "there" => {
                let Ok(mut open) = OpenOptions::new().read(true).write(true).open(&file) else {
                    return;
                };
                let inode = open.metadata().unwrap().ino();
                if self
                    .writing
                    .iter()
                    .any(|(other, _)| other.metadata().unwrap().ino() == inode)
                {
                    return;
                }
                let mut old = String::new();
                open.read_to_string(&mut old).unwrap();
                self.contents.remove(&old);
                open.set_len(0).unwrap();
                open.rewind().unwrap();
                let content = self.new_content("written");
                open.write_all(&content.as_bytes()[..5]).unwrap();
                self.writing.push((open, content));
            }
            (8, Some(file)) => {
                if fs::rename(&file, &aside).is_ok() {
                    self.took(&aside);
                }
            }
            (_, Some(_)) => {
                while let Some((mut open, content)) = self.writing.pop() {
                    open.write_all(&content.as_bytes()[5..]).unwrap();
                }
            }
        }
    }
}

const KILLED: &str = "BANDE_SYNC_KILLED";

#[test]
#[ignore = "is started by the test below, which kills it"]
fn one_that_is_killed() {
    let Ok(root) = std::env::var(KILLED) else {
        return;
    };
    let (root, computer) = root.rsplit_once(' ').unwrap();
    let mut pair = pair(Path::new(root), computer);
    loop {
        let report = pair.run(&Look::default()).unwrap();
        if let State::Braked(brake) = report.state {
            pair.answer(&brake, Answer::Continue).unwrap();
        }
    }
}

#[test]
#[ignore = "takes long; RUST_SYNC_KILLS says how long, RUST_SYNC_IN where"]
fn nothing_is_lost_when_it_is_killed() {
    let place = std::env::var("RUST_SYNC_IN").unwrap_or_else(|_| "/var/tmp".to_owned());
    let root = tempfile::tempdir_in(place).unwrap();
    let path = root.path().to_owned();
    for computer in ["one", "two"] {
        pair(&path, computer);
    }
    let mut live = Live {
        root: path.clone(),
        contents: HashMap::new(),
        number: 0,
        writing: Vec::new(),
        random: Random::new(u64::from(std::process::id())),
    };
    let start = |computer: &str| {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "one_that_is_killed", "--ignored"])
            .env(KILLED, format!("{} {computer}", path.display()))
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut running = ["one", "two"].map(start);
    let kills = std::env::var("RUST_SYNC_KILLS").map_or(20, |kills| kills.parse().unwrap());
    for _ in 0..kills {
        let until = Instant::now() + Duration::from_millis(live.random.below(5000) as u64);
        while Instant::now() < until {
            live.edit();
            std::thread::sleep(Duration::from_millis(live.random.below(300) as u64));
        }
        let which = live.random.below(2);
        running[which].kill().unwrap();
        running[which].wait().unwrap();
        running[which] = start(["one", "two"][which]);
    }
    for child in &mut running {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    while let Some((mut open, content)) = live.writing.pop() {
        open.write_all(&content.as_bytes()[5..]).unwrap();
    }
    let mut still = 0;
    let mut pairs = ["one", "two"].map(|computer| pair(&path, computer));
    while still < 3 {
        settle();
        let mut moved = 0;
        for pair in &mut pairs {
            let report = pair.run(&Look::default()).unwrap();
            let count = report.up + report.down + report.removed_here + report.removed_there;
            moved += count + report.held.len() + usize::from(report.state != State::Done);
            if let State::Braked(brake) = report.state {
                pair.answer(&brake, Answer::Continue).unwrap();
            }
        }
        still = if moved == 0 { still + 1 } else { 0 };
    }
    let held = ["one", "two", "there"].map(|place| {
        let from = path.join(place);
        live.files(place)
            .into_iter()
            .map(|file| (file.strip_prefix(&from).unwrap().to_owned(), text(&file)))
            .collect::<BTreeMap<_, _>>()
    });
    assert_eq!(held[0], held[2]);
    assert_eq!(held[1], held[2]);
    let seen = held[2].values().collect::<HashSet<_>>();
    let lost = live
        .contents
        .iter()
        .filter(|(content, _)| !seen.contains(content))
        .map(|(content, how)| (&content[..8], *how))
        .collect::<Vec<_>>();
    assert!(lost.is_empty(), "{lost:?} of {}", live.contents.len());
    eprintln!("{} contents, {} files", live.number, held[2].len());
}

#[test]
#[ignore = "takes long; RUST_SYNC_IN says where"]
fn many_files_cost_little_when_nothing_changed() {
    let place = std::env::var("RUST_SYNC_IN").unwrap_or_else(|_| "/var/tmp".to_owned());
    let root = tempfile::tempdir_in(place).unwrap();
    let path = root.path();
    for folder in 0..1000 {
        let folder = path.join(format!("one/{folder}"));
        fs::create_dir_all(&folder).unwrap();
        for file in 0..100 {
            fs::write(
                folder.join(format!("a file {file}")),
                format!("{file}").repeat(500),
            )
            .unwrap();
        }
    }
    let memory = || {
        let status = text(Path::new("/proc/self/status"));
        let lines = status.lines().filter(|line| line.starts_with("Vm"));
        let wanted = lines.filter(|line| line.contains("RSS") || line.contains("HWM"));
        wanted.collect::<Vec<_>>().join(" ")
    };
    let written = || {
        let io = text(Path::new("/proc/self/io"));
        let line = io.lines().find(|line| line.starts_with("wchar")).unwrap();
        line.rsplit_once(' ').unwrap().1.parse::<u64>().unwrap()
    };
    for computer in ["one", "two"] {
        let mut pair = pair(path, computer);
        for number in 1..=3 {
            settle();
            let (began, before) = (Instant::now(), written());
            let report = sync(&mut pair);
            let (took, wrote) = (began.elapsed(), written() - before);
            let done = (report.up, report.down);
            eprintln!(
                "{computer} {number}: {took:?}, {wrote} bytes, {done:?}, {}",
                memory()
            );
            if number == 3 {
                assert_eq!(done, (0, 0));
                assert!(took < Duration::from_secs(10) && wrote < 4096);
            }
        }
    }
}
