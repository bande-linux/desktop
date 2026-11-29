use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use bande_search::fold;
use bande_xdg::{UserDir, user_folder};
use serde::{Deserialize, Serialize};

use crate::tags::Tags;

pub const EXTENSIONS: [&str; 13] = [
    "mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "aif", "aiff", "wv", "mka", "wma",
];
pub const PLAYLIST_EXTENSION: &str = "m3u8";
const PLAYLIST_NAME: &str = "#PLAYLIST:";
const TOKEN_BYTES: usize = 8;

/// One song file in the Music folder.
#[derive(Debug, Clone)]
pub struct Track {
    pub token: String,
    pub path: PathBuf,
    pub tags: Tags,
    pub added: i64,
}

impl Track {
    pub fn title(&self) -> String {
        self.tags.title.clone().unwrap_or_else(|| {
            self.path
                .file_stem()
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
        })
    }

    pub fn album_artist(&self) -> Option<&str> {
        self.tags
            .album_artist
            .as_deref()
            .or(self.tags.artist.as_deref())
    }

    fn words(&self) -> String {
        fold(&format!(
            "{} {} {} {}",
            self.title(),
            self.tags.artist.as_deref().unwrap_or_default(),
            self.tags.album_artist.as_deref().unwrap_or_default(),
            self.tags.album.as_deref().unwrap_or_default()
        ))
    }

    pub fn matches(&self, words: &[String]) -> bool {
        contains_words(&self.words(), words)
    }
}

fn contains_words(folded: &str, words: &[String]) -> bool {
    words.iter().all(|word| folded.contains(word.as_str()))
}

pub fn has_words(text: &str, words: &[String]) -> bool {
    contains_words(&fold(text), words)
}

pub fn words(text: &str) -> Vec<String> {
    fold(text).split_whitespace().map(str::to_owned).collect()
}

#[derive(Debug, Clone)]
pub struct Album {
    pub token: String,
    pub name: String,
    pub artist: Option<String>,
    pub tracks: Vec<usize>,
}

#[derive(Debug, Clone)]
pub struct Artist {
    pub token: String,
    pub name: String,
    pub tracks: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Playlist {
    pub token: String,
    pub name: String,
    pub file: PathBuf,
    pub entries: Vec<PathBuf>,
}

/// What a file's size and change time were when its tags were read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Read {
    pub path: String,
    pub size: u64,
    pub modified: i64,
    pub tags: Option<Tags>,
}

/// The tokens given out, so that a reference names the same thing after a restart.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Tokens {
    tracks: HashMap<String, String>,
    albums: HashMap<String, String>,
    artists: HashMap<String, String>,
    playlists: HashMap<String, String>,
    #[serde(skip)]
    pub changed: bool,
}

pub fn new_token() -> io::Result<String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    let mut filled = 0;
    while filled < bytes.len() {
        filled +=
            rustix::rand::getrandom(&mut bytes[filled..], rustix::rand::GetRandomFlags::empty())?;
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn is_token(text: &str) -> bool {
    text.len() == TOKEN_BYTES * 2
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn token_in(map: &mut HashMap<String, String>, key: &str, changed: &mut bool) -> String {
    if let Some(token) = map.get(key) {
        return token.clone();
    }
    match new_token() {
        Ok(token) => {
            map.insert(key.to_owned(), token.clone());
            *changed = true;
            token
        }
        Err(error) => {
            tracing::warn!("cannot make a reference: {error}");
            String::new()
        }
    }
}

impl Tokens {
    fn track(&mut self, path: &str) -> String {
        token_in(&mut self.tracks, path, &mut self.changed)
    }

    fn album(&mut self, (artist, name): &(String, String)) -> String {
        let key = format!("{artist}\u{1f}{name}");
        token_in(&mut self.albums, &key, &mut self.changed)
    }

    fn artist(&mut self, name: &str) -> String {
        token_in(&mut self.artists, name, &mut self.changed)
    }

    fn playlist(&mut self, file: &Path) -> String {
        let stem = file.file_stem().and_then(|stem| stem.to_str());
        match stem.filter(|stem| is_token(stem)) {
            Some(stem) => stem.to_owned(),
            None => token_in(
                &mut self.playlists,
                &file.to_string_lossy(),
                &mut self.changed,
            ),
        }
    }

    pub fn forget_missing(&mut self, read: &[Read]) {
        let tracks: HashSet<&str> = read.iter().map(|read| read.path.as_str()).collect();
        let before = self.tracks.len();
        self.tracks.retain(|path, _| tracks.contains(path.as_str()));
        self.changed |= self.tracks.len() != before;
    }
}

/// Everything Music knows of the Music folder and the playlists.
#[derive(Debug, Default)]
pub struct Library {
    pub folder: PathBuf,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    by_path: HashMap<PathBuf, usize>,
    by_token: HashMap<String, usize>,
}

fn sort_key(track: &Track) -> (String, String, u32, u32, String) {
    (
        fold(track.album_artist().unwrap_or_default()),
        fold(track.tags.album.as_deref().unwrap_or_default()),
        track.tags.disc.unwrap_or(0),
        track.tags.track.unwrap_or(0),
        fold(&track.title()),
    )
}

impl Library {
    pub fn build(
        folder: PathBuf,
        read: &[Read],
        playlists: Vec<(PathBuf, String, Vec<PathBuf>)>,
        tokens: &mut Tokens,
    ) -> Self {
        let mut tracks: Vec<Track> = read
            .iter()
            .map(|read| Track {
                token: tokens.track(&read.path),
                path: PathBuf::from(&read.path),
                tags: read.tags.clone().unwrap_or_default(),
                added: read.modified,
            })
            .collect();
        tracks.sort_by_cached_key(sort_key);
        let mut albums: BTreeMap<(String, String), Album> = BTreeMap::new();
        let mut artists: BTreeMap<String, Artist> = BTreeMap::new();
        for (index, track) in tracks.iter().enumerate() {
            let artist = track.album_artist().map(str::to_owned);
            if let Some(name) = &track.tags.album {
                let key = (fold(artist.as_deref().unwrap_or_default()), fold(name));
                albums
                    .entry(key.clone())
                    .or_insert_with(|| Album {
                        token: tokens.album(&key),
                        name: name.clone(),
                        artist: artist.clone(),
                        tracks: Vec::new(),
                    })
                    .tracks
                    .push(index);
            }
            let names: HashSet<&str> = [track.tags.artist.as_deref(), track.album_artist()]
                .into_iter()
                .flatten()
                .collect();
            for name in names {
                let folded = fold(name);
                artists
                    .entry(folded.clone())
                    .or_insert_with(|| Artist {
                        token: tokens.artist(&folded),
                        name: name.to_owned(),
                        tracks: Vec::new(),
                    })
                    .tracks
                    .push(index);
            }
        }
        let mut playlists: Vec<Playlist> = playlists
            .into_iter()
            .map(|(file, name, entries)| Playlist {
                token: tokens.playlist(&file),
                name,
                file,
                entries,
            })
            .collect();
        playlists.sort_by_cached_key(|playlist| fold(&playlist.name));
        let by_path = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.path.clone(), index))
            .collect();
        let by_token = tracks
            .iter()
            .enumerate()
            .map(|(index, track)| (track.token.clone(), index))
            .collect();
        Self {
            folder,
            tracks,
            albums: albums.into_values().collect(),
            artists: artists.into_values().collect(),
            playlists,
            by_path,
            by_token,
        }
    }

    pub fn track(&self, token: &str) -> Option<usize> {
        self.by_token.get(token).copied()
    }

    pub fn track_at(&self, path: &Path) -> Option<usize> {
        self.by_path.get(path).copied()
    }

    pub fn album(&self, token: &str) -> Option<&Album> {
        self.albums.iter().find(|album| album.token == token)
    }

    pub fn artist(&self, token: &str) -> Option<&Artist> {
        self.artists.iter().find(|artist| artist.token == token)
    }

    pub fn playlist(&self, token: &str) -> Option<&Playlist> {
        self.playlists
            .iter()
            .find(|playlist| playlist.token == token)
    }

    pub fn playlist_tracks(&self, playlist: &Playlist) -> Vec<usize> {
        playlist
            .entries
            .iter()
            .filter_map(|path| self.track_at(path))
            .collect()
    }
}

pub fn music_folder() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(user_folder(Path::new(&home), UserDir::Music))
}

pub fn playlists_folder() -> Option<PathBuf> {
    bande_xdg::data_home().map(|data| data.join("bande-music/playlists"))
}

pub fn is_music(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            EXTENSIONS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(extension))
        })
}

/// A file found in the Music folder: its path, size and change time.
pub struct Found {
    pub path: String,
    pub size: u64,
    pub modified: i64,
}

/// The song files beneath `folder`, without hidden files or links, every folder looked in, and
/// whether every one of them could be read through.
pub fn walk(folder: &Path) -> (Vec<Found>, Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut folders = Vec::new();
    let mut complete = true;
    let mut waiting = vec![folder.to_path_buf()];
    while let Some(next) = waiting.pop() {
        let entries = match fs::read_dir(&next) {
            Ok(entries) => entries,
            Err(error) => {
                if next != folder || error.kind() != io::ErrorKind::NotFound {
                    tracing::debug!("cannot look in {}: {error}", next.display());
                }
                complete &= next != folder && error.kind() == io::ErrorKind::NotFound;
                continue;
            }
        };
        folders.push(next);
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::debug!("cannot look through a folder: {error}");
                    complete = false;
                    continue;
                }
            };
            let path = entry.path();
            let hidden = entry.file_name().as_encoded_bytes().starts_with(b".");
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    complete &= error.kind() == io::ErrorKind::NotFound;
                    continue;
                }
            };
            if hidden || metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                waiting.push(path);
            } else if metadata.is_file() && is_music(&path) {
                match path.to_str() {
                    Some(text) => files.push(Found {
                        path: text.to_owned(),
                        size: metadata.len(),
                        modified: metadata.mtime(),
                    }),
                    None => tracing::debug!("{} has a name that is not text", path.display()),
                }
            }
        }
    }
    (files, folders, complete)
}

/// Reads the playlist `file`: its name and the files it lists.
pub fn read_playlist(file: &Path, text: &str) -> (String, Vec<PathBuf>) {
    let folder = file.parent().unwrap_or(Path::new("/"));
    let mut name = None;
    let mut entries = Vec::new();
    for line in text.lines().map(str::trim) {
        if let Some(named) = line.strip_prefix(PLAYLIST_NAME) {
            name = Some(named.trim().to_owned()).filter(|named| !named.is_empty());
        } else if !line.is_empty() && !line.starts_with('#') && !is_stream(line) {
            entries.push(bande_xdg::path_from_file_uri(line).unwrap_or_else(|| folder.join(line)));
        }
    }
    let name = name.unwrap_or_else(|| {
        file.file_stem()
            .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned())
    });
    (name, entries)
}

fn is_stream(line: &str) -> bool {
    line.contains("://") && !line.starts_with("file://")
}

/// Whether writing the playlist `text` again keeps all of it: no stream addresses and no lines
/// other than its name.
pub fn is_rewritable(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .all(|line| match line.starts_with('#') {
            true => line == "#EXTM3U" || line.starts_with(PLAYLIST_NAME),
            false => !is_stream(line),
        })
}

/// The playlist `name` of `entries`, as an M3U file.
pub fn write_playlist(name: &str, entries: &[PathBuf]) -> String {
    let mut text = format!("#EXTM3U\n{PLAYLIST_NAME}{name}\n");
    for entry in entries {
        let line = entry.to_string_lossy();
        match line.contains(['\n', '\r']) || line.trim() != line {
            true => text.push_str(&bande_xdg::file_uri(entry)),
            false => text.push_str(&line),
        }
        text.push('\n');
    }
    text
}

pub fn playlists_in(folder: &Path) -> Vec<(PathBuf, String, Vec<PathBuf>)> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| matches!(extension, "m3u" | "m3u8"))
        })
        .filter_map(|file| {
            let text = fs::read_to_string(&file)
                .inspect_err(|error| {
                    tracing::warn!("cannot read the playlist {}: {error}", file.display());
                })
                .ok()?;
            let (name, entries) = read_playlist(&file, &text);
            Some((file, name, entries))
        })
        .collect()
}
