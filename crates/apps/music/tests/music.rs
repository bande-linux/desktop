#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use bande_intents::{Client, Dict, Manifests};
use bande_test_bus::SessionBus;
use bande_test_intents::{Change, stands};
use bande_test_wayland::headless;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-music");
const NAME: &str = "org.bande.Music";
const PLAYER: &str = "org.mpris.MediaPlayer2.bande_music";
const PATIENCE: Duration = Duration::from_secs(30);
const RATE: u32 = 8000;
const PLAYLIST: &str = "0123456789abcdef";

fn chunk(id: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut chunk = id.to_vec();
    chunk.extend_from_slice(&(data.len() as u32).to_le_bytes());
    chunk.extend_from_slice(data);
    if data.len() % 2 == 1 {
        chunk.push(0);
    }
    chunk
}

fn write_song(path: &Path, title: &str, artist: &str, album: &str, track: u32, seconds: u32) {
    let mut info = b"INFO".to_vec();
    for (id, text) in [
        (b"INAM", title.to_owned()),
        (b"IART", artist.to_owned()),
        (b"IPRD", album.to_owned()),
        (b"ITRK", track.to_string()),
    ] {
        info.extend(chunk(id, format!("{text}\0").as_bytes()));
    }
    let mut format = Vec::new();
    format.extend_from_slice(&1u16.to_le_bytes());
    format.extend_from_slice(&1u16.to_le_bytes());
    format.extend_from_slice(&RATE.to_le_bytes());
    format.extend_from_slice(&(RATE * 2).to_le_bytes());
    format.extend_from_slice(&2u16.to_le_bytes());
    format.extend_from_slice(&16u16.to_le_bytes());
    let mut body = b"WAVE".to_vec();
    body.extend(chunk(b"fmt ", &format));
    body.extend(chunk(b"LIST", &info));
    body.extend(chunk(b"data", &vec![0; (RATE * 2 * seconds) as usize]));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, chunk(b"RIFF", &body)).unwrap();
}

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

struct Home {
    folder: tempfile::TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Self {
            folder: tempfile::tempdir().unwrap(),
        };
        for folder in ["Music", "config", "data", "state", "cache", "runtime"] {
            fs::create_dir_all(home.at(folder)).unwrap();
        }
        fs::set_permissions(home.at("runtime"), fs::Permissions::from_mode(0o700)).unwrap();
        home
    }

    fn at(&self, folder: &str) -> PathBuf {
        self.folder.path().join(folder)
    }

    fn environment(&self) -> Vec<(&'static str, PathBuf)> {
        vec![
            ("HOME", self.folder.path().to_path_buf()),
            ("XDG_CONFIG_HOME", self.at("config")),
            ("XDG_DATA_HOME", self.at("data")),
            ("XDG_CACHE_HOME", self.at("cache")),
            ("XDG_RUNTIME_DIR", self.at("runtime")),
            ("PULSE_SERVER", PathBuf::from("unix:/nonexistent")),
        ]
    }

    fn serve(&self, bus: &SessionBus) -> Child {
        Command::new(PROGRAM)
            .arg("--intents")
            .envs(self.environment())
            .env("XDG_STATE_HOME", self.at("state"))
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("WAYLAND_DISPLAY", compositor(self.folder.path()))
            .env_remove("WAYLAND_SOCKET")
            .spawn()
            .unwrap()
    }
}

fn arguments(pairs: &[(&str, Value<'static>)]) -> Dict {
    pairs
        .iter()
        .map(|(name, value)| {
            (
                (*name).to_owned(),
                value.try_clone().unwrap().try_into().unwrap(),
            )
        })
        .collect()
}

fn text(thing: &Dict, name: &str) -> String {
    thing
        .get(name)
        .and_then(|value| String::try_from(value.try_clone().ok()?).ok())
        .unwrap_or_default()
}

fn eventually<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let until = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = found() {
            return found;
        }
        assert!(Instant::now() < until, "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn playing(connection: &Connection) -> Option<(String, String)> {
    let player = Proxy::new(
        connection,
        PLAYER,
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .ok()?;
    let status: String = player.get_property("PlaybackStatus").ok()?;
    let metadata: HashMap<String, OwnedValue> = player.get_property("Metadata").ok()?;
    let title = metadata
        .get("xesam:title")
        .and_then(|title| String::try_from(title.try_clone().ok()?).ok())
        .unwrap_or_default();
    Some((status, title))
}

#[test]
fn a_new_album_plays_through_intents_and_answers_media_keys() {
    let home = Home::new();
    let bus = SessionBus::start().unwrap();
    let mut music = home.serve(&bus);
    let client = Client::new(&bus.connect().unwrap());
    let none = eventually("Music answers", || {
        client
            .find(NAME, "music.find_album", &Dict::new(), "", 10)
            .ok()
    });
    assert!(none.things.is_empty());

    let album = home.at("Music/Ada/Night Songs");
    write_song(
        &album.join("02 b.wav"),
        "Second Light",
        "Ada",
        "Night Songs",
        2,
        3,
    );
    write_song(
        &album.join("01 a.wav"),
        "First Light",
        "Ada",
        "Night Songs",
        1,
        3,
    );
    let found = eventually("the new album is found", || {
        let asked = arguments(&[("text", Value::from("night"))]);
        let page = client.find(NAME, "music.find_album", &asked, "", 10).ok()?;
        page.things.into_iter().next()
    });
    assert_eq!(text(&found, "title"), "Night Songs");
    let reference = text(&found, "reference");

    let songs = client
        .find(
            NAME,
            "music.find",
            &arguments(&[("album", Value::from(reference.clone()))]),
            "",
            10,
        )
        .unwrap();
    let titles: Vec<String> = songs
        .things
        .iter()
        .map(|song| text(song, "title"))
        .collect();
    assert_eq!(
        titles,
        ["First Light", "Second Light"],
        "in the album's order"
    );

    let prepared = client
        .prepare(
            NAME,
            "music.start",
            &arguments(&[("album", Value::from(reference))]),
        )
        .unwrap();
    let performed = client.perform(prepared).unwrap();
    let receipt = text(&performed.result, "receipt");
    let watching = bus.connect().unwrap();
    eventually("the album plays from its first song", || {
        (playing(&watching)? == ("Playing".to_owned(), "First Light".to_owned())).then_some(())
    });

    let player = Proxy::new(
        &watching,
        PLAYER,
        "/org/mpris/MediaPlayer2",
        "org.mpris.MediaPlayer2.Player",
    )
    .unwrap();
    let _: () = player.call("Next", &()).unwrap();
    eventually("the next song plays", || {
        (playing(&watching)?.1 == "Second Light").then_some(())
    });

    let manifests = folder_manifests();
    client.undo(&manifests, &receipt).unwrap();
    eventually("the earlier, empty queue is back", || {
        (playing(&watching)?.0 == "Stopped").then_some(())
    });
    music.kill().unwrap();
    music.wait().unwrap();
}

fn folder_manifests() -> Manifests {
    let folder = tempfile::tempdir().unwrap();
    let written = Command::new(PROGRAM)
        .arg("--write-intents")
        .arg(folder.path())
        .status()
        .unwrap();
    assert!(written.success());
    Manifests::read(folder.path())
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home::new();
    let playlists = home.at("data/bande-music/playlists");
    fs::create_dir_all(&playlists).unwrap();
    let playlist = playlists.join(format!("{PLAYLIST}.m3u8"));
    fs::write(&playlist, "#EXTM3U\n#PLAYLIST:Mornings\n").unwrap();
    let program = home.at("music");
    let exports: String = home
        .environment()
        .iter()
        .map(|(name, value)| format!("export {name}='{}'\n", value.display()))
        .collect();
    let script = format!(
        "#!/bin/sh\n{exports}unset WAYLAND_DISPLAY WAYLAND_SOCKET\n[ \"$1\" ] || set -- --intents\nexec '{PROGRAM}' \"$@\"\n"
    );
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let reference = format!("music.playlist:{PLAYLIST}");
    stands(
        &program,
        |_| move || fs::read_to_string(&playlist).unwrap_or_default(),
        &Change {
            find: "music.find_playlist",
            intent: "music.update_playlist",
            words: &[&reference, "Evenings"],
        },
    );
}
