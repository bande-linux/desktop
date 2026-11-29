use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use accesskit::TreeUpdate;
use bande_app::View;
use bande_l10n::tr;
use bande_search::fold;
use bande_toolkit::ui::{
    BUTTON_HEIGHT, Button, Cell, Column, Context, Event, FreeLayout, Key, Label, Row, SearchField,
    TEXT_FIELD_HEIGHT, Table, Ui, Widget, WidgetId,
};
use bande_toolkit::{Appearance, Rect, Scene, TextSystem, Window, WindowEvent};

use crate::library::Library;
use crate::playback::Queued;

const SIDEBAR_WIDTH: f32 = 180.0;
const MARGIN: f32 = 12.0;
const BAR_HEIGHT: f32 = BUTTON_HEIGHT + 2.0 * MARGIN;
const BUTTON_WIDTH: f32 = 84.0;
const ARTIST_WIDTH: f32 = 180.0;
const ALBUM_WIDTH: f32 = 200.0;
const LENGTH_WIDTH: f32 = 72.0;
const COUNT_WIDTH: f32 = 80.0;
const TITLE_WIDTH: f32 = 260.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Songs,
    Albums,
    Artists,
    Playlists,
}

const SECTIONS: [Section; 4] = [
    Section::Songs,
    Section::Albums,
    Section::Artists,
    Section::Playlists,
];

impl Section {
    fn title(self) -> String {
        match self {
            Self::Songs => tr!("Songs"),
            Self::Albums => tr!("Albums"),
            Self::Artists => tr!("Artists"),
            Self::Playlists => tr!("Playlists"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    Section(Section),
    Album(String),
    Artist(String),
    Playlist(String),
}

/// What the window asks the program to do.
pub enum Request {
    Play(Vec<Queued>, usize),
    Toggle,
    Next,
    Previous,
}

enum Choice {
    Section(usize),
    Activate(usize),
    Search(String),
    Asked(Request),
}

type Choices = Rc<RefCell<Vec<Choice>>>;

fn position(keys: &[String]) -> Option<usize> {
    keys.first()?.parse().ok()
}

fn length(milliseconds: Option<u64>) -> String {
    let Some(milliseconds) = milliseconds else {
        return String::new();
    };
    let seconds = milliseconds / 1000;
    match seconds >= 3600 {
        true => format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        ),
        false => format!("{}:{:02}", seconds / 60, seconds % 60),
    }
}

fn has_words(text: &str, words: &[String]) -> bool {
    let text = fold(text);
    words.iter().all(|word| text.contains(word.as_str()))
}

/// The library window: the sections in a sidebar, what is in one, and what plays.
pub struct Shelf {
    ui: Ui,
    host: WidgetId,
    sidebar: WidgetId,
    search: WidgetId,
    table: WidgetId,
    previous: WidgetId,
    toggle: WidgetId,
    next: WidgetId,
    playing: WidgetId,
    choices: Choices,
    library: Arc<Library>,
    shown: Shown,
    words: Vec<String>,
    rows: Vec<usize>,
    requests: Vec<Request>,
}

fn button(title: &str, choices: &Choices, request: fn() -> Request) -> Button {
    let choices = Rc::clone(choices);
    Button::new(title, move || {
        choices.borrow_mut().push(Choice::Asked(request()));
    })
}

impl Shelf {
    pub fn new(appearance: Appearance, library: Arc<Library>) -> Self {
        let choices: Choices = Rc::default();
        let mut host = FreeLayout::new();
        let picked = Rc::clone(&choices);
        let sidebar = Table::new(vec![Column::new(&tr!("Library"), SIDEBAR_WIDTH).flexible()])
            .without_header()
            .sidebar()
            .label(&tr!("Library"))
            .on_selection(move |keys| {
                if let Some(index) = position(keys) {
                    picked.borrow_mut().push(Choice::Section(index));
                }
            });
        let activated = Rc::clone(&choices);
        let table = Table::new(Vec::new())
            .label(&tr!("Music"))
            .on_activate(move |keys| {
                if let Some(index) = position(keys) {
                    activated.borrow_mut().push(Choice::Activate(index));
                }
            });
        let typed = Rc::clone(&choices);
        let search = SearchField::new(&tr!("Search"), "", move |text| {
            typed.borrow_mut().push(Choice::Search(text.to_owned()));
        });
        let sidebar = host.insert(sidebar, Rect::default());
        let search = host.insert(search, Rect::default());
        let table = host.insert(table, Rect::default());
        let previous = host.insert(
            button(&tr!("Previous"), &choices, || Request::Previous),
            Rect::default(),
        );
        let toggle = host.insert(
            button(&tr!("Play"), &choices, || Request::Toggle),
            Rect::default(),
        );
        let next = host.insert(
            button(&tr!("Next"), &choices, || Request::Next),
            Rect::default(),
        );
        let playing = host.insert(Label::new(&tr!("Nothing is playing")), Rect::default());
        let host_id = Widget::id(&host);
        let mut ui = Ui::new(
            Box::new(host),
            Context::new(TextSystem::new(), appearance.palette()),
        );
        ui.set_appearance(appearance);
        let mut shelf = Self {
            ui,
            host: host_id,
            sidebar,
            search,
            table,
            previous,
            toggle,
            next,
            playing,
            choices,
            library,
            shown: Shown::Section(Section::Songs),
            words: Vec::new(),
            rows: Vec::new(),
            requests: Vec::new(),
        };
        let sections = SECTIONS
            .iter()
            .enumerate()
            .map(|(index, section)| Row::new(index.to_string(), vec![Cell::new(section.title())]))
            .collect();
        if let Some(sidebar) = shelf.ui.widget_as::<Table>(shelf.sidebar) {
            sidebar.set_rows(sections);
            sidebar.select_rows(&[0]);
        }
        shelf.show(Shown::Section(Section::Songs));
        shelf.ui.set_focus(shelf.table);
        shelf
    }

    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    pub fn set_library(&mut self, library: Arc<Library>) {
        self.library = library;
        let shown = self.shown.clone();
        let exists = match &shown {
            Shown::Section(_) => true,
            Shown::Album(token) => self.library.album(token).is_some(),
            Shown::Artist(token) => self.library.artist(token).is_some(),
            Shown::Playlist(token) => self.library.playlist(token).is_some(),
        };
        match exists {
            true => self.fill(false),
            false => self.show(Shown::Section(Section::Songs)),
        }
    }

    /// Shows what plays: its title and artist, and whether it plays.
    pub fn set_playing(&mut self, title: Option<String>, playing: bool, has_queue: bool) {
        let text = title.unwrap_or_else(|| tr!("Nothing is playing"));
        if let Some(label) = self.ui.widget_as::<Label>(self.playing) {
            label.set_text(&text);
        }
        let toggle = match playing {
            true => tr!("Pause"),
            false => tr!("Play"),
        };
        if let Some(button) = self.ui.widget_as::<Button>(self.toggle) {
            button.set_title(&toggle);
        }
        for id in [self.previous, self.next] {
            if let Some(button) = self.ui.widget_as::<Button>(id) {
                button.set_enabled(has_queue);
            }
        }
    }

    pub fn show_section(&mut self, section: Section) {
        if let Some(index) = SECTIONS.iter().position(|shown| *shown == section)
            && let Some(sidebar) = self.ui.widget_as::<Table>(self.sidebar)
        {
            sidebar.select_rows(&[index]);
        }
        self.show(Shown::Section(section));
        self.ui.set_focus(self.table);
    }

    pub fn find(&mut self) {
        self.ui.set_focus(self.search);
    }

    fn show(&mut self, shown: Shown) {
        self.shown = shown;
        let songs = || {
            vec![
                Column::new(&tr!("Title"), TITLE_WIDTH)
                    .flexible()
                    .unsortable(),
                Column::new(&tr!("Artist"), ARTIST_WIDTH).unsortable(),
                Column::new(&tr!("Album"), ALBUM_WIDTH).unsortable(),
                Column::new(&tr!("Length"), LENGTH_WIDTH)
                    .numeric()
                    .unsortable(),
            ]
        };
        let count = || {
            Column::new(&tr!("Songs"), COUNT_WIDTH)
                .numeric()
                .unsortable()
        };
        let columns = match &self.shown {
            Shown::Section(Section::Albums) => vec![
                Column::new(&tr!("Album"), TITLE_WIDTH)
                    .flexible()
                    .unsortable(),
                Column::new(&tr!("Artist"), ARTIST_WIDTH).unsortable(),
                count(),
            ],
            Shown::Section(Section::Artists) => vec![
                Column::new(&tr!("Artist"), TITLE_WIDTH)
                    .flexible()
                    .unsortable(),
                count(),
            ],
            Shown::Section(Section::Playlists) => vec![
                Column::new(&tr!("Playlist"), TITLE_WIDTH)
                    .flexible()
                    .unsortable(),
                count(),
            ],
            _ => songs(),
        };
        if let Some(table) = self.ui.widget_as::<Table>(self.table) {
            table.set_columns(columns);
        }
        self.fill(true);
    }

    fn fill(&mut self, from_top: bool) {
        let library = Arc::clone(&self.library);
        let words = &self.words;
        let tracks = |indices: &mut dyn Iterator<Item = usize>| -> Vec<usize> {
            indices
                .filter(|index| library.tracks[*index].matches(words))
                .collect()
        };
        self.rows = match &self.shown {
            Shown::Section(Section::Songs) => tracks(&mut (0..library.tracks.len())),
            Shown::Section(Section::Albums) => (0..library.albums.len())
                .filter(|index| {
                    let album = &library.albums[*index];
                    let text = format!(
                        "{} {}",
                        album.name,
                        album.artist.as_deref().unwrap_or_default()
                    );
                    has_words(&text, words)
                })
                .collect(),
            Shown::Section(Section::Artists) => (0..library.artists.len())
                .filter(|index| has_words(&library.artists[*index].name, words))
                .collect(),
            Shown::Section(Section::Playlists) => (0..library.playlists.len())
                .filter(|index| has_words(&library.playlists[*index].name, words))
                .collect(),
            Shown::Album(token) => library
                .album(token)
                .map(|album| tracks(&mut album.tracks.iter().copied()))
                .unwrap_or_default(),
            Shown::Artist(token) => library
                .artist(token)
                .map(|artist| tracks(&mut artist.tracks.iter().copied()))
                .unwrap_or_default(),
            Shown::Playlist(token) => library
                .playlist(token)
                .map(|playlist| tracks(&mut library.playlist_tracks(playlist).into_iter()))
                .unwrap_or_default(),
        };
        let count = self.rows.len();
        if let Some(table) = self.ui.widget_as::<Table>(self.table) {
            let selected = table.selected_rows();
            table.set_row_count(count, false, false);
            match from_top {
                true if count > 0 => {
                    table.select_rows(&[0]);
                    table.scroll_to_row(0);
                }
                true => {}
                false => {
                    let kept: Vec<usize> =
                        selected.into_iter().filter(|row| *row < count).collect();
                    table.select_rows(&kept);
                }
            }
        }
    }

    fn row(&self, position: usize) -> Option<Row> {
        let index = *self.rows.get(position)?;
        let library = &self.library;
        let key = position.to_string();
        let songs = |count: usize| Cell::new(count.to_string()).tabular().muted();
        let text = |text: Option<&str>| Cell::new(text.unwrap_or_default()).muted();
        Some(match &self.shown {
            Shown::Section(Section::Albums) => {
                let album = library.albums.get(index)?;
                Row::new(
                    key,
                    vec![
                        Cell::new(album.name.as_str()),
                        text(album.artist.as_deref()),
                        songs(album.tracks.len()),
                    ],
                )
            }
            Shown::Section(Section::Artists) => {
                let artist = library.artists.get(index)?;
                Row::new(
                    key,
                    vec![Cell::new(artist.name.as_str()), songs(artist.tracks.len())],
                )
            }
            Shown::Section(Section::Playlists) => {
                let playlist = library.playlists.get(index)?;
                Row::new(
                    key,
                    vec![
                        Cell::new(playlist.name.as_str()),
                        songs(playlist.entries.len()),
                    ],
                )
            }
            _ => {
                let track = library.tracks.get(index)?;
                Row::new(
                    key,
                    vec![
                        Cell::new(track.title()),
                        text(track.tags.artist.as_deref()),
                        text(track.tags.album.as_deref()),
                        Cell::new(length(track.tags.length_ms)).tabular().muted(),
                    ],
                )
            }
        })
    }

    fn fill_visible(&mut self) {
        let mut wanted = Vec::new();
        self.ui.update_widget(self.table, |table: &mut Table, cx| {
            wanted = table.unfilled_rows(cx);
        });
        let rows: Vec<(usize, Row)> = wanted
            .into_iter()
            .filter_map(|position| Some((position, self.row(position)?)))
            .collect();
        if let Some(table) = self.ui.widget_as::<Table>(self.table) {
            for (position, row) in rows {
                table.fill_row(position, row);
            }
        }
    }

    fn activate(&mut self, position: usize) {
        let Some(&index) = self.rows.get(position) else {
            return;
        };
        let library = Arc::clone(&self.library);
        let opened = match &self.shown {
            Shown::Section(Section::Albums) => library
                .albums
                .get(index)
                .map(|album| Shown::Album(album.token.clone())),
            Shown::Section(Section::Artists) => library
                .artists
                .get(index)
                .map(|artist| Shown::Artist(artist.token.clone())),
            Shown::Section(Section::Playlists) => library
                .playlists
                .get(index)
                .map(|playlist| Shown::Playlist(playlist.token.clone())),
            _ => None,
        };
        if let Some(opened) = opened {
            return self.show(opened);
        }
        let queue = self
            .rows
            .iter()
            .filter_map(|index| library.tracks.get(*index))
            .map(|track| Queued {
                token: track.token.clone(),
                path: track.path.clone(),
            })
            .collect();
        self.requests.push(Request::Play(queue, position));
    }

    fn back(&mut self) -> bool {
        let section = match &self.shown {
            Shown::Album(_) => Section::Albums,
            Shown::Artist(_) => Section::Artists,
            Shown::Playlist(_) => Section::Playlists,
            Shown::Section(_) => return false,
        };
        self.show(Shown::Section(section));
        true
    }

    fn take_choices(&mut self) {
        let choices = std::mem::take(&mut *self.choices.borrow_mut());
        for choice in choices {
            match choice {
                Choice::Section(index) => {
                    if let Some(section) = SECTIONS.get(index)
                        && self.shown != Shown::Section(*section)
                    {
                        self.show(Shown::Section(*section));
                    }
                }
                Choice::Activate(position) => self.activate(position),
                Choice::Search(text) => {
                    self.words = fold(&text).split_whitespace().map(str::to_owned).collect();
                    self.fill(true);
                }
                Choice::Asked(request) => self.requests.push(request),
            }
        }
    }

    fn lay_out(&mut self, width: u32, height: u32) {
        let (width, height) = (width as f32, height as f32);
        let sidebar = SIDEBAR_WIDTH.min(width / 3.0);
        let content = width - sidebar;
        let bar = height - BAR_HEIGHT;
        let search_top = MARGIN;
        let table_top = search_top + TEXT_FIELD_HEIGHT + MARGIN;
        let frames = [
            (self.sidebar, Rect::new(0.0, 0.0, sidebar, bar)),
            (
                self.search,
                Rect::new(
                    sidebar + MARGIN,
                    search_top,
                    content - 2.0 * MARGIN,
                    TEXT_FIELD_HEIGHT,
                ),
            ),
            (
                self.table,
                Rect::new(sidebar, table_top, content, (bar - table_top).max(0.0)),
            ),
            (
                self.previous,
                Rect::new(MARGIN, bar + MARGIN, BUTTON_WIDTH, BUTTON_HEIGHT),
            ),
            (
                self.toggle,
                Rect::new(
                    2.0 * MARGIN + BUTTON_WIDTH,
                    bar + MARGIN,
                    BUTTON_WIDTH,
                    BUTTON_HEIGHT,
                ),
            ),
            (
                self.next,
                Rect::new(
                    3.0 * MARGIN + 2.0 * BUTTON_WIDTH,
                    bar + MARGIN,
                    BUTTON_WIDTH,
                    BUTTON_HEIGHT,
                ),
            ),
            (
                self.playing,
                Rect::new(
                    4.0 * MARGIN + 3.0 * BUTTON_WIDTH,
                    bar + MARGIN,
                    (width - 5.0 * MARGIN - 3.0 * BUTTON_WIDTH).max(0.0),
                    BUTTON_HEIGHT,
                ),
            ),
        ];
        if let Some(host) = self.ui.widget_as::<FreeLayout>(self.host) {
            for (id, frame) in frames {
                host.set_frame(id, frame);
            }
        }
    }
}

impl View for Shelf {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        self.lay_out(width, height);
        self.fill_visible();
        Ui::scene(&mut self.ui, width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        let escape = matches!(
            &event,
            WindowEvent::Input(Event::Key {
                key: Key::Escape | Key::Backspace,
                ..
            })
        ) && self.ui.focus() == Some(self.table);
        if escape && self.back() {
            window.request_redraw();
            return true;
        }
        let handled = match window.drive(&mut self.ui, event) {
            Ok(unhandled) => unhandled.is_none(),
            Err(error) => {
                tracing::warn!("{error}");
                false
            }
        };
        self.take_choices();
        handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.ui.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
    }

    fn deadline(&self) -> Option<std::time::Instant> {
        self.ui.deadline()
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.ui.text_input_area()
    }
}
