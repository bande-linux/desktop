use std::collections::HashMap;
use std::io;
use std::os::fd::OwnedFd;
use std::process::Stdio;

use rustix::fs::{FileType, OFlags, fcntl_getfl, fstat};
use serde::Deserialize;

use crate::client::Version;
use crate::restic::{Repository, Stopper, seconds};
use crate::source::literal_pattern;

const LONGEST_PATH: usize = 4096;
const SNAPSHOT_ID: usize = 64;
const PERMISSIONS: u32 = 0o7777;
const FILE: &str = "file";
const ROOT: u32 = 0;
const LIST_LOCK_WAIT: &str = "40s";
const RESTORE_LOCK_WAIT: &str = "120s";

#[derive(Deserialize)]
struct Hits {
    snapshot: String,
    #[serde(default)]
    matches: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    uid: Option<u32>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    mode: u32,
    #[serde(default)]
    mtime: String,
}

pub fn is_plain_path(path: &str) -> bool {
    path.len() <= LONGEST_PATH
        && !path.contains('\0')
        && path.strip_prefix('/').is_some_and(|rest| {
            rest.split('/')
                .all(|part| !part.is_empty() && part != "." && part != "..")
        })
}

pub fn is_snapshot_id(id: &str) -> bool {
    id.len() == SNAPSHOT_ID
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn is_pipe_to_write(pipe: &OwnedFd) -> bool {
    let fifo =
        fstat(pipe).is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Fifo);
    let writable = fcntl_getfl(pipe).is_ok_and(|flags| flags.contains(OFlags::WRONLY));
    fifo && writable
}

fn owned_files(output: &[u8], paths: &[String], caller: u32) -> io::Result<Vec<(String, Node)>> {
    let hits: Vec<Hits> = serde_json::from_slice(output).map_err(io::Error::other)?;
    Ok(hits
        .into_iter()
        .filter(|hits| is_snapshot_id(&hits.snapshot))
        .flat_map(|hits| {
            let snapshot = hits.snapshot;
            hits.matches
                .into_iter()
                .map(move |node| (snapshot.clone(), node))
        })
        .filter(|(_, node)| {
            node.kind == FILE
                && paths.contains(&node.path)
                && (caller == ROOT || node.uid == Some(caller))
        })
        .collect())
}

fn find(
    repository: &Repository,
    stopper: &Stopper,
    host: &str,
    paths: &[String],
    snapshot: Option<&str>,
    caller: u32,
    wait: &str,
) -> io::Result<Vec<(String, Node)>> {
    let mut args = ["find", "--json", "--path", "--retry-lock", wait]
        .map(str::to_owned)
        .to_vec();
    match snapshot {
        Some(snapshot) => args.extend(["--snapshot".to_owned(), snapshot.to_owned()]),
        None => args.extend(["--host".to_owned(), host.to_owned()]),
    }
    args.push("--".to_owned());
    args.extend(paths.iter().map(|path| literal_pattern(path)));
    let output = repository.output(stopper, &args, Stdio::piped())?;
    owned_files(&output, paths, caller)
}

pub fn list(
    repository: &Repository,
    stopper: &Stopper,
    host: &str,
    paths: &[String],
    caller: u32,
) -> io::Result<Vec<Version>> {
    let saved: HashMap<String, u64> = repository
        .snapshots(stopper, host)?
        .into_iter()
        .map(|snapshot| {
            let saved = snapshot.seconds();
            (snapshot.id, saved)
        })
        .collect();
    Ok(find(
        repository,
        stopper,
        host,
        paths,
        None,
        caller,
        LIST_LOCK_WAIT,
    )?
    .into_iter()
    .filter_map(|(snapshot, node)| match saved.get(&snapshot) {
        Some(&saved) => Some(Version {
            saved,
            path: node.path,
            snapshot,
            modified: seconds(&node.mtime),
            size: node.size,
            mode: node.mode & PERMISSIONS,
        }),
        None => {
            tracing::warn!("cannot tell when the backup {snapshot} was made");
            None
        }
    })
    .collect())
}

pub fn restore(
    repository: &Repository,
    stopper: &Stopper,
    host: &str,
    path: &str,
    snapshot: &str,
    caller: u32,
    into: OwnedFd,
) -> io::Result<()> {
    let ours = repository
        .snapshots(stopper, host)?
        .iter()
        .any(|ours| ours.id == snapshot);
    let paths = [path.to_owned()];
    let held = ours
        && find(
            repository,
            stopper,
            host,
            &paths,
            Some(snapshot),
            caller,
            RESTORE_LOCK_WAIT,
        )?
        .iter()
        .any(|(found, _)| found == snapshot);
    if !held {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the backup does not hold that file",
        ));
    }
    repository.output(
        stopper,
        &[
            "dump",
            "--retry-lock",
            RESTORE_LOCK_WAIT,
            "--",
            snapshot,
            path,
        ],
        Stdio::from(into),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    const SNAPSHOT: &str = "4f7a0c1e9b2d3a5f6e7d8c9b0a1f2e3d4c5b6a7980f1e2d3c4b5a69788f9e0d1";

    #[test]
    fn a_path_is_plain_only_when_absolute_and_without_steps_back() {
        assert!(is_plain_path("/home/ada/Report [draft].odt"));
        for path in [
            "",
            "/",
            "home/ada",
            "/home//ada",
            "/home/./ada",
            "/home/../root",
            "/home/ada/",
        ] {
            assert!(!is_plain_path(path), "{path}");
        }
        assert!(is_snapshot_id(SNAPSHOT));
        assert!(!is_snapshot_id("latest"));
    }

    #[test]
    fn only_the_callers_own_files_at_the_asked_paths_are_listed() {
        let output = format!(
            r#"[{{"matches":[
                {{"path":"/home/ada/notes.txt","type":"file","uid":1000,"size":5,"mode":420,"mtime":"2026-11-01T10:00:00Z"}},
                {{"path":"/home/ada/notes.txt.bak","type":"file","uid":1000,"size":5,"mtime":"2026-11-01T10:00:00Z"}},
                {{"path":"/home/ada/folder","type":"dir","uid":1000,"mtime":"2026-11-01T10:00:00Z"}}
            ],"hits":3,"snapshot":"{SNAPSHOT}"}},
            {{"matches":[{{"path":"/home/ada/notes.txt","type":"file","uid":1001,"size":7,"mtime":"2026-11-02T10:00:00Z"}}],"hits":1,"snapshot":"other"}}]"#
        );
        let paths = ["/home/ada/notes.txt", "/home/ada/folder"].map(str::to_owned);
        let owned = owned_files(output.as_bytes(), &paths, 1000).unwrap();
        let found: Vec<(&str, &str, u64)> = owned
            .iter()
            .map(|(snapshot, node)| (snapshot.as_str(), node.path.as_str(), node.size))
            .collect();
        assert_eq!(found, [(SNAPSHOT, "/home/ada/notes.txt", 5)]);
        assert!(
            owned_files(output.as_bytes(), &paths, 1001)
                .unwrap()
                .is_empty()
        );
        assert!(owned_files(b"[]", &paths, 1000).unwrap().is_empty());
    }
}
