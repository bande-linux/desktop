use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use bande_inbox::Outbox;
use bande_watch::{Changes, FolderWatch};

use crate::library::{
    self, Library, PLAYLIST_EXTENSION, Read, Tokens, music_folder, new_token, playlists_folder,
    playlists_in, walk,
};
use crate::offer;
use crate::tags::Reader;

const TAGS_FILE: &str = "bande-music/tags.json";
const TOKENS_FILE: &str = "bande-music/tokens.json";
const SHOWN_EVERY: usize = 500;
const SETTLING: Duration = Duration::from_secs(1);

struct Inner {
    library: Arc<Library>,
    read: Vec<Read>,
    tokens: Tokens,
    scanned: bool,
}

/// The library, kept up to date with the Music folder by a thread of its own, and reached by the
/// windows, the player and the intents alike.
pub struct Catalog {
    inner: Mutex<Inner>,
    settled: Condvar,
    listeners: Mutex<Vec<Outbox<()>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn cache_file() -> Option<PathBuf> {
    bande_xdg::cache_home().map(|cache| cache.join(TAGS_FILE))
}

fn tokens_file() -> Option<PathBuf> {
    bande_xdg::state_home().map(|state| state.join(TOKENS_FILE))
}

fn load<T: serde::de::DeserializeOwned + Default>(file: Option<&Path>) -> T {
    let Some(file) = file else {
        return T::default();
    };
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            tracing::warn!("cannot read {}: {error}", file.display());
            T::default()
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => T::default(),
        Err(error) => {
            tracing::warn!("cannot read {}: {error}", file.display());
            T::default()
        }
    }
}

fn save<T: serde::Serialize>(file: Option<&Path>, value: &T) {
    let Some(file) = file else {
        return;
    };
    let written = serde_json::to_vec(value)
        .map_err(io::Error::other)
        .and_then(|bytes| {
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            bande_xdg::replace_private_file(file, bytes)
        });
    if let Err(error) = written {
        tracing::warn!("cannot save {}: {error}", file.display());
    }
}

impl Catalog {
    /// The one catalog of this process, which starts reading the Music folder when first asked.
    pub fn shared() -> Arc<Self> {
        static SHARED: OnceLock<Arc<Catalog>> = OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| {
            let catalog = Arc::new(Self {
                inner: Mutex::new(Inner {
                    library: Arc::default(),
                    read: Vec::new(),
                    tokens: load(tokens_file().as_deref()),
                    scanned: false,
                }),
                settled: Condvar::new(),
                listeners: Mutex::default(),
            });
            let scanned = Arc::clone(&catalog);
            let started = thread::Builder::new()
                .name("music-library".to_owned())
                .spawn(move || scanned.keep_up());
            if let Err(error) = started {
                tracing::warn!("cannot read the Music folder: {error}");
                catalog.settle();
            }
            catalog
        }))
    }

    pub fn library(&self) -> Arc<Library> {
        Arc::clone(&locked(&self.inner).library)
    }

    /// The library once the Music folder has been read through, or as far as it is after `wait`.
    pub fn settled(&self, wait: Duration) -> Arc<Library> {
        let inner = locked(&self.inner);
        let (inner, _) = self
            .settled
            .wait_timeout_while(inner, wait, |inner| !inner.scanned)
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&inner.library)
    }

    pub fn is_settled(&self) -> bool {
        locked(&self.inner).scanned
    }

    /// Sends to `outbox` each time the library changed.
    pub fn listen(&self, outbox: Outbox<()>) {
        locked(&self.listeners).push(outbox);
    }

    fn settle(&self) {
        locked(&self.inner).scanned = true;
        self.settled.notify_all();
    }

    fn publish(&self, folder: PathBuf, read: Vec<Read>, complete: bool) {
        let mut inner = locked(&self.inner);
        if complete {
            inner.tokens.forget_missing(&read);
        }
        inner.read = read;
        Self::rebuild(&mut inner, folder);
        inner.scanned |= complete;
        drop(inner);
        self.settled.notify_all();
        self.announce();
    }

    fn rebuild(inner: &mut Inner, folder: PathBuf) {
        let playlists = playlists_folder()
            .map(|folder| playlists_in(&folder))
            .unwrap_or_default();
        let library = Library::build(folder, &inner.read, playlists, &mut inner.tokens);
        inner.library = Arc::new(library);
        if std::mem::take(&mut inner.tokens.changed) {
            save(tokens_file().as_deref(), &inner.tokens);
        }
    }

    fn announce(&self) {
        locked(&self.listeners).retain(|listener| listener.send(()));
    }

    fn reread_playlists(&self) {
        let mut inner = locked(&self.inner);
        let folder = inner.library.folder.clone();
        Self::rebuild(&mut inner, folder);
        drop(inner);
        self.announce();
    }

    /// Writes the playlist `token`, or a new one, and gives its token.
    pub fn write_playlist(
        &self,
        token: Option<&str>,
        name: &str,
        entries: &[PathBuf],
    ) -> io::Result<String> {
        let folder = playlists_folder().ok_or(io::ErrorKind::NotFound)?;
        let (token, file) = match token.and_then(|token| self.library().playlist(token).cloned()) {
            Some(playlist) => (playlist.token, playlist.file),
            None => {
                let token = match token {
                    Some(token) => token.to_owned(),
                    None => new_token()?,
                };
                let file = folder.join(format!("{token}.{PLAYLIST_EXTENSION}"));
                (token, file)
            }
        };
        fs::create_dir_all(&folder)?;
        bande_xdg::replace_file(&file, library::write_playlist(name, entries))?;
        self.reread_playlists();
        Ok(token)
    }

    /// Puts the playlist `token` back as `text`, or removes it.
    pub fn put_back_playlist(&self, token: &str, text: Option<&str>) -> io::Result<()> {
        let folder = playlists_folder().ok_or(io::ErrorKind::NotFound)?;
        let file = self
            .library()
            .playlist(token)
            .map(|playlist| playlist.file.clone())
            .unwrap_or_else(|| folder.join(format!("{token}.{PLAYLIST_EXTENSION}")));
        let done = match text {
            Some(text) => {
                fs::create_dir_all(&folder).and_then(|()| bande_xdg::replace_file(&file, text))
            }
            None => match fs::remove_file(&file) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
                removed => removed,
            },
        };
        self.reread_playlists();
        done
    }

    fn keep_up(self: Arc<Self>) {
        let (rescan, asked) = mpsc::channel();
        let watch = FolderWatch::spawn(Changes::Any, move |_| {
            let _ = rescan.send(());
        })
        .inspect_err(|error| tracing::warn!("cannot follow the Music folder: {error}"))
        .ok();
        let mut cache: HashMap<String, Read> = load::<Vec<Read>>(cache_file().as_deref())
            .into_iter()
            .map(|read| (read.path.clone(), read))
            .collect();
        let mut first = true;
        loop {
            self.scan(&mut cache, watch.as_ref(), first);
            if first {
                self.settle();
                first = false;
            }
            offer::offer_library(&self.library());
            if !wait_for_changes(&asked) {
                return;
            }
        }
    }

    fn scan(&self, cache: &mut HashMap<String, Read>, watch: Option<&FolderWatch>, first: bool) {
        let Some(folder) = music_folder() else {
            return self.publish(PathBuf::new(), Vec::new(), false);
        };
        let playlists = playlists_folder();
        if let Some(playlists) = &playlists
            && let Err(error) = fs::create_dir_all(playlists)
        {
            tracing::warn!("cannot make {}: {error}", playlists.display());
        }
        let (found, folders, complete) = walk(&folder);
        if let Some(watch) = watch {
            for watched in folders.iter().chain(&playlists) {
                if let Err(error) = watch.watch(watched) {
                    tracing::debug!("cannot follow {}: {error}", watched.display());
                }
            }
        }
        let known = |file: &library::Found, read: &Read| {
            read.size == file.size && read.modified == file.modified
        };
        if first {
            let cached: Vec<Read> = found
                .iter()
                .filter_map(|file| cache.get(&file.path).filter(|read| known(file, read)))
                .cloned()
                .collect();
            self.publish(folder.clone(), cached, false);
        }
        let mut reader = Reader::default();
        let mut fresh = 0;
        let mut read = Vec::with_capacity(found.len());
        for file in &found {
            match cache.get(&file.path).filter(|read| known(file, read)) {
                Some(cached) => read.push(cached.clone()),
                None => {
                    let tags = match File::open(&file.path).and_then(|opened| reader.read(opened)) {
                        Ok(Some(tags)) => Some(tags),
                        Ok(None) => {
                            tracing::debug!("cannot decode {} to read its tags", file.path);
                            None
                        }
                        Err(error) => {
                            tracing::debug!("cannot read the tags of {}: {error}", file.path);
                            None
                        }
                    };
                    let new = Read {
                        path: file.path.clone(),
                        size: file.size,
                        modified: file.modified,
                        tags,
                    };
                    if new.tags.is_some() {
                        cache.insert(file.path.clone(), new.clone());
                    }
                    read.push(new);
                    fresh += 1;
                    if fresh % SHOWN_EVERY == 0 {
                        save_cache(cache);
                        self.publish(folder.clone(), read.clone(), false);
                    }
                }
            }
        }
        let before = cache.len();
        if complete {
            let present: HashSet<&str> = found.iter().map(|file| file.path.as_str()).collect();
            cache.retain(|path, _| present.contains(path.as_str()));
        }
        if fresh > 0 || cache.len() != before {
            save_cache(cache);
        }
        self.publish(folder, read, complete);
    }
}

fn save_cache(cache: &HashMap<String, Read>) {
    let mut kept: Vec<&Read> = cache.values().collect();
    kept.sort_by(|one, other| one.path.cmp(&other.path));
    save(cache_file().as_deref(), &kept);
}

fn wait_for_changes(asked: &Receiver<()>) -> bool {
    if asked.recv().is_err() {
        return false;
    }
    let mut until = Instant::now() + SETTLING;
    loop {
        match asked.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(()) => until = Instant::now() + SETTLING,
            Err(RecvTimeoutError::Timeout) => return true,
            Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}
