mod catalog;
mod intents;
mod library;
mod offer;
mod owner;
mod playback;
mod tags;
mod view;

use std::os::fd::BorrowedFd;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;

use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, WindowId};
use bande_app_menu::Entry;
use bande_inbox::Inbox;
use bande_intents::Owner;
use bande_l10n::{Text, text, tr};
use bande_media_mpris::{Identity, Mpris, Remote};

use catalog::Catalog;
use library::Library;
use offer::{ALBUM_ARGUMENT, ARTIST_ARGUMENT, PLAYLIST_ARGUMENT};
use playback::{Playing, Queued, queued};
use view::{Request, Section, Shelf};

static INFO: Info = Info {
    id: "org.bande.Music",
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Music"),
    keys: Keys::Standard,
    settings: None,
};

static MPRIS: Identity = Identity {
    bus_name: "org.mpris.MediaPlayer2.bande_music",
    desktop_entry: "org.bande.Music",
    name: || tr!("Music"),
    track_path: "/org/bande/Music/Track",
};

const WINDOW_SIZE: (u32, u32) = (960, 620);
const NEW_WINDOW: &str = "new-window";
const FIND: &str = "find";
const TOGGLE: &str = "toggle";
const NEXT: &str = "next";
const PREVIOUS: &str = "previous";
const SECTION_PREFIX: &str = "section:";
const SECTIONS: [(Section, &str, &str); 4] = [
    (Section::Songs, "songs", "Ctrl+1"),
    (Section::Albums, "albums", "Ctrl+2"),
    (Section::Artists, "artists", "Ctrl+3"),
    (Section::Playlists, "playlists", "Ctrl+4"),
];

pub struct MusicApp {
    catalog: Arc<Catalog>,
    library: Arc<Library>,
    changed: Option<Inbox<()>>,
    waiting: Vec<String>,
    playing: Playing,
    mpris: Option<Mpris>,
    remote: Option<Inbox<Remote>>,
}

impl MusicApp {
    fn open_window(&mut self, cx: &mut Cx<Self>) {
        let library = Arc::clone(&self.library);
        let opened = cx.open(Kind::Main, &tr!("Music"), WINDOW_SIZE, |appearance| {
            Shelf::new(appearance, library)
        });
        match opened {
            Ok(_) => self.sync(cx),
            Err(error) => tracing::warn!("cannot open a window: {error}"),
        }
    }

    fn start_mpris(&mut self, cx: &Cx<Self>) {
        let Some(connection) = cx.session().cloned() else {
            return;
        };
        let inbox = match Inbox::new() {
            Ok(inbox) => inbox,
            Err(error) => return tracing::warn!("cannot serve media controls: {error}"),
        };
        match Mpris::serve(connection, MPRIS, inbox.outbox()) {
            Ok(mpris) => {
                self.mpris = Some(mpris);
                self.remote = Some(inbox);
            }
            Err(error) => tracing::warn!("cannot serve media controls: {error}"),
        }
    }

    /// The tokens of the queue and where in it the player is.
    pub fn queued(&self) -> (Vec<String>, usize) {
        let tokens = self
            .playing
            .queue()
            .iter()
            .map(|queued| queued.token.clone())
            .collect();
        (tokens, self.playing.at())
    }

    pub fn replace_queue(&mut self, cx: &mut Cx<Self>, queue: Vec<Queued>, at: usize, play: bool) {
        self.playing.set_queue(queue, at, play);
        self.sync(cx);
    }

    pub fn append(&mut self, cx: &mut Cx<Self>, more: Vec<Queued>) {
        self.playing.append(more);
        self.sync(cx);
    }

    fn sync(&mut self, cx: &mut Cx<Self>) {
        let now = self.playing.now_playing(&self.library);
        let title = now.title.as_ref().map(|title| match &now.artist {
            Some(artist) => tr!(
                "{title} — {artist}",
                title = title.clone(),
                artist = artist.clone()
            ),
            None => title.clone(),
        });
        let playing = self.playing.is_playing();
        let has_queue = now.has_queue;
        let windows: Vec<WindowId> = cx.windows().collect();
        for window in windows {
            if let Some((shown, shelf)) = cx.window(window) {
                shelf.set_playing(title.clone(), playing, has_queue);
                shown.request_redraw();
            }
        }
        if let Some(mpris) = &self.mpris {
            mpris.update(Some(now));
        }
        cx.refresh_menus();
    }

    fn library_changed(&mut self, cx: &mut Cx<Self>) {
        self.library = self.catalog.library();
        let windows: Vec<WindowId> = cx.windows().collect();
        for window in windows {
            if let Some((shown, shelf)) = cx.window(window) {
                shelf.set_library(Arc::clone(&self.library));
                shown.request_redraw();
            }
        }
        for argument in std::mem::take(&mut self.waiting) {
            self.play_argument(cx, &argument);
        }
        self.sync(cx);
    }

    fn play_argument(&mut self, cx: &mut Cx<Self>, argument: &str) -> bool {
        let settled = self.catalog.is_settled();
        let library = self.catalog.library();
        let indices = if let Some(token) = argument.strip_prefix(ALBUM_ARGUMENT) {
            library.album(token).map(|album| album.tracks.clone())
        } else if let Some(token) = argument.strip_prefix(ARTIST_ARGUMENT) {
            library.artist(token).map(|artist| artist.tracks.clone())
        } else if let Some(token) = argument.strip_prefix(PLAYLIST_ARGUMENT) {
            library
                .playlist(token)
                .map(|playlist| library.playlist_tracks(playlist))
        } else {
            return false;
        };
        let Some(indices) = indices else {
            if !settled {
                self.waiting.push(argument.to_owned());
            }
            return true;
        };
        let queue = queued(&library, &indices);
        if !queue.is_empty() {
            self.replace_queue(cx, queue, 0, true);
        }
        true
    }

    fn raise(&mut self, cx: &mut Cx<Self>) {
        match cx.focused().or_else(|| cx.windows().next()) {
            Some(window) => cx.raise(window, None),
            None => self.open_window(cx),
        }
    }

    fn requests(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let requests = cx
            .window(window)
            .map(|(_, shelf)| shelf.take_requests())
            .unwrap_or_default();
        for request in requests {
            match request {
                Request::Play(queue, at) => self.playing.set_queue(queue, at, true),
                Request::Toggle => self.playing.toggle(),
                Request::Next => self.playing.go(true),
                Request::Previous => self.playing.go(false),
            }
            self.sync(cx);
        }
    }

    fn shelf(cx: &mut Cx<Self>, window: Option<WindowId>) -> Option<&mut Shelf> {
        let window = window.or_else(|| cx.focused())?;
        let (shown, shelf) = cx.window(window)?;
        shown.request_redraw();
        Some(shelf)
    }
}

impl Program for MusicApp {
    type View = Shelf;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let catalog = Catalog::shared();
        let changed = Inbox::new()
            .inspect_err(|error| tracing::warn!("cannot follow the library: {error}"))
            .ok();
        if let Some(changed) = &changed {
            catalog.listen(changed.outbox());
        }
        let mut music = Self {
            library: catalog.library(),
            catalog,
            changed,
            waiting: Vec::new(),
            playing: Playing::default(),
            mpris: None,
            remote: None,
        };
        music.start_mpris(cx);
        if !cx.launched_in_background() {
            music.open_window(cx);
        }
        let directory = std::env::current_dir().unwrap_or_else(|_| "/".into());
        music.open(cx, arguments, &directory);
        Ok(music)
    }

    fn menus(&self, _cx: &Cx<Self>) -> Menus {
        let item = |key: Text, action: &str, shortcut: &str, enabled: bool| {
            Entry::item(&key.tr(), action)
                .shortcut(shortcut)
                .enabled(enabled)
        };
        let toggle = match self.playing.is_playing() {
            true => text!("Pause"),
            false => text!("Play"),
        };
        let loaded = !self.playing.queue().is_empty();
        let queue = self.playing.queue().len() > 1;
        let view = SECTIONS
            .iter()
            .map(|(section, word, shortcut)| {
                let title = match section {
                    Section::Songs => text!("Songs"),
                    Section::Albums => text!("Albums"),
                    Section::Artists => text!("Artists"),
                    Section::Playlists => text!("Playlists"),
                };
                item(title, &format!("{SECTION_PREFIX}{word}"), shortcut, true)
            })
            .collect();
        Menus {
            menus: vec![
                Entry::submenu(
                    &tr!("File"),
                    vec![
                        item(text!("New Window"), NEW_WINDOW, "Ctrl+N", true),
                        item(text!("Find"), FIND, "Ctrl+F", true),
                    ],
                ),
                Entry::submenu(
                    &tr!("Playback"),
                    vec![
                        item(toggle, TOGGLE, "Space", loaded),
                        item(text!("Next"), NEXT, "Ctrl+Right", queue),
                        item(text!("Previous"), PREVIOUS, "Ctrl+Left", queue),
                    ],
                ),
                Entry::submenu(&tr!("View"), view),
            ],
            window: Vec::new(),
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, window: Option<WindowId>, command: &str) {
        match command {
            NEW_WINDOW => self.open_window(cx),
            TOGGLE => self.playing.toggle(),
            NEXT => self.playing.go(true),
            PREVIOUS => self.playing.go(false),
            FIND => {
                if let Some(shelf) = Self::shelf(cx, window) {
                    shelf.find();
                }
            }
            _ => {
                let section = command.strip_prefix(SECTION_PREFIX).and_then(|word| {
                    SECTIONS
                        .iter()
                        .find(|(_, known, _)| *known == word)
                        .map(|(section, _, _)| *section)
                });
                if let Some(section) = section
                    && let Some(shelf) = Self::shelf(cx, window)
                {
                    shelf.show_section(section);
                }
            }
        }
        self.sync(cx);
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, _directory: &Path) {
        let mut shown = false;
        for argument in arguments
            .iter()
            .filter(|argument| !argument.starts_with("--"))
        {
            shown |= self.play_argument(cx, argument);
        }
        if shown {
            self.raise(cx);
        }
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        self.raise(cx);
    }

    fn changed(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        self.requests(cx, window);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.changed
            .iter()
            .map(Inbox::fd)
            .chain(self.remote.iter().map(Inbox::fd))
            .chain(self.playing.fd())
            .collect()
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, _index: usize) {
        let changed = self.changed.as_mut().map(Inbox::drain).unwrap_or_default();
        if !changed.is_empty() {
            self.library_changed(cx);
        }
        let remote = self.remote.as_mut().map(Inbox::drain).unwrap_or_default();
        for command in remote {
            match command {
                Remote::Raise => self.raise(cx),
                Remote::Quit => cx.quit(),
                command => self.playing.remote(command),
            }
        }
        self.playing.ready();
        self.sync(cx);
    }

    fn keeps_running(&self) -> bool {
        self.playing.is_playing_or_starting()
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        Some(owner::owner(main_loop))
    }
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments == [tags::READER_FLAG] {
        return tags::serve();
    }
    bande_app::run::<MusicApp>(&INFO)
}
