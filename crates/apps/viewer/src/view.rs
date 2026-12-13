use std::cell::RefCell;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::TreeUpdate;
use bande_app::{Dropping, FileDrop, View};
use bande_inbox::Inbox;
use bande_l10n::{text, tr};
use bande_thumbnails::{Request as ThumbRequest, ThumbnailSize, Thumbnails};
use bande_toolkit::ui::{
    Alert, Button, Context, Event, FreeLayout, Key, SearchField, SecureField, TEXT_FIELD_HEIGHT,
    Ui, WidgetId,
};
use bande_toolkit::{
    Appearance, FrameRegions, Header, HeaderInsets, Image, Radius, Rect, SHEET_INSET, Scene,
    TextSystem, Transfer, WINDOW_HEADER_HEIGHT, Window, WindowButtons, WindowEvent,
};

use crate::canvas::{Canvas, Orientation, Zoom};
use crate::copy::encode_png;
use crate::files::{mime_of_name, neighbour};
use crate::loader::{Loader, Opened};
use crate::pages::{PageEdit, PageEdited, put_back};
use crate::pdf::contents::Contents;
use crate::pdf::document::{Fit, PdfView};
use crate::save::{Refusal, save_jpeg_orientation, save_png_copy};
use crate::sidebar::{SIDEBAR_WIDTH, Sidebar, Thumb};
use crate::tr_with;
use bande_content::pdf::protocol::{Opened as PdfOpened, Render, Use};
use bande_content::pdf::session::{Change, Phase, Session};
use bande_content::{Decoded, Failure, Kind};
use bande_fs::{Trash, TrashItem};

const TOOLBAR_HEIGHT: f32 = WINDOW_HEADER_HEIGHT as f32;
const SIDE: f32 = 12.0;
const GAP: f32 = 4.0;
const SYMBOL_BUTTON: f32 = 28.0;
const SYMBOL_PIXELS: u32 = 16;
const TITLE_GAP: f32 = 16.0;
const SEARCH_WIDTH: f32 = 180.0;
const PASSWORD_WIDTH: f32 = 240.0;
const PASSWORD_FONT: f32 = 13.0;
const SLIDE: Duration = Duration::from_secs(3);
const THUMB_PIXELS: u32 = 256;
const PAGE_THUMB: f32 = 104.0;

const SIDEBAR_SYMBOL: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><rect x="1.8" y="2.8" width="12.4" height="10.4" rx="2" stroke="#201E1A" stroke-width="1.4" fill="none"/><path d="M6 3v10" stroke="#201E1A" stroke-width="1.4"/></svg>"##;
const ZOOM_OUT_SYMBOL: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><circle cx="7" cy="7" r="4.6" stroke="#201E1A" stroke-width="1.4" fill="none"/><path d="M10.4 10.4 14 14M4.8 7h4.4" stroke="#201E1A" stroke-width="1.4" stroke-linecap="round"/></svg>"##;
const ZOOM_IN_SYMBOL: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><circle cx="7" cy="7" r="4.6" stroke="#201E1A" stroke-width="1.4" fill="none"/><path d="M10.4 10.4 14 14M4.8 7h4.4M7 4.8v4.4" stroke="#201E1A" stroke-width="1.4" stroke-linecap="round"/></svg>"##;
const ROTATE_SYMBOL: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path d="M3.5 7.5A5 5 0 1 1 5 11.5" stroke="#201E1A" stroke-width="1.4" stroke-linecap="round" fill="none"/><path d="M1.8 5.2 3.5 7.6 5.9 5.9" stroke="#201E1A" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/></svg>"##;
const INFO_SYMBOL: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6.2" stroke="#201E1A" stroke-width="1.4" fill="none"/><path d="M8 7.2v4" stroke="#201E1A" stroke-width="1.5" stroke-linecap="round"/><circle cx="8" cy="4.9" r="0.95" fill="#201E1A"/></svg>"##;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    Sidebar,
    ZoomIn,
    ZoomOut,
    RotateLeft,
    Info,
    Search(String),
    Password(String),
    Confirmed { edit: PageEdit, change: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    ShowInfo,
    Changed,
    Open(Vec<PathBuf>),
    Rewrote(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Saving {
    InPlace,
    Copy,
}

type Saved = (PathBuf, Result<(), Refusal>);
/// What Undo puts back: the document it changed and the content that was there.
type Earlier = (PathBuf, Vec<u8>, [u8; 32]);
/// Why pages could not be changed, with `None`, or the undo to put back when undoing failed.
type PagesEdited = Result<PageEdited, (String, Option<Earlier>)>;
const CHANGE_PAGES: &str = "change-pages";
/// The most bytes of earlier pages kept for Undo; older ones are let go.
const UNDO_PAGES_BYTES: usize = 512 << 20;
type Trashed = (PathBuf, Option<PathBuf>, std::io::Result<TrashItem>);

struct TrashedSlot {
    item: TrashItem,
    at: usize,
    replaced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    Thumbnails,
    Contents,
}

type Signals = Rc<RefCell<Vec<Signal>>>;

fn symbol(svg: &str, label: &str, signals: &Signals, signal: Signal) -> Button {
    let signals = Rc::clone(signals);
    let click = move || signals.borrow_mut().push(signal.clone());
    Button::symbol(
        Image::from_svg(svg.as_bytes(), SYMBOL_PIXELS, SYMBOL_PIXELS),
        label,
        click,
    )
    .tooltip(label)
}

fn password_field(signals: &Signals) -> SecureField {
    let signals = Rc::clone(signals);
    SecureField::new(&tr!("Password"), PASSWORD_FONT, move |secret| {
        signals
            .borrow_mut()
            .push(Signal::Password(secret.to_owned()))
    })
}

fn search_field(signals: &Signals, text: &str) -> SearchField {
    let signals = Rc::clone(signals);
    SearchField::new(&tr!("Search"), text, move |text| {
        signals.borrow_mut().push(Signal::Search(text.to_owned()))
    })
}

struct Toolbar {
    sidebar: WidgetId,
    tools: [WidgetId; 4],
    search: WidgetId,
}

pub struct FileView {
    ui: Ui,
    signals: Signals,
    host: WidgetId,
    canvas: WidgetId,
    sidebar: WidgetId,
    document: WidgetId,
    contents: WidgetId,
    password: WidgetId,
    toolbar: Toolbar,
    paths: Vec<PathBuf>,
    current: usize,
    loader: Option<Loader>,
    loading: bool,
    thumbnails: Option<Thumbnails>,
    copies: Option<Inbox<Option<Vec<u8>>>>,
    saves: Option<Inbox<Saved>>,
    saving: Vec<PathBuf>,
    trashing: Option<Inbox<Trashed>>,
    trashed: Option<TrashedSlot>,
    session: Option<Session>,
    sidebar_shown: bool,
    sidebar_mode: SidebarMode,
    shown_page: usize,
    slideshow: Option<Instant>,
    hidden: bool,
    full_screen: bool,
    window_buttons: WindowButtons,
    requests: Vec<Request>,
    drop: FileDrop,
    wanted: Option<(PathBuf, Option<usize>, Option<String>)>,
    page_edits: Option<Inbox<PagesEdited>>,
    editing_pages: bool,
    earlier_pages: Vec<(PathBuf, Vec<u8>, [u8; 32])>,
}

fn failure_text(failure: &Failure) -> String {
    match failure {
        Failure::Unreadable => tr!("The file cannot be read."),
        Failure::NotSupported => tr!("Viewer does not open this kind of file."),
        Failure::Damaged => tr!("The file is damaged or is not in a format Viewer understands."),
        Failure::FileTooLarge => tr!("The file is too large to open."),
        Failure::TimedOut => tr!("The file took too long to open."),
        Failure::MissingDecoder => tr!("Opening this picture needs the libheif1 package."),
        Failure::TooLarge { width, height } => tr_with(
            text!("The image is too large to open ({width} × {height} pixels)."),
            &[("width", width.to_string()), ("height", height.to_string())],
        ),
    }
}

pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

impl FileView {
    pub fn new(appearance: Appearance, paths: Vec<PathBuf>) -> Self {
        let signals: Signals = Rc::default();
        let mut host = FreeLayout::new();
        let sidebar_button = host.insert_in_header(
            symbol(SIDEBAR_SYMBOL, &tr!("Sidebar"), &signals, Signal::Sidebar),
            Rect::default(),
        );
        let tools = [
            (INFO_SYMBOL, text!("Properties"), Signal::Info),
            (ZOOM_OUT_SYMBOL, text!("Zoom Out"), Signal::ZoomOut),
            (ZOOM_IN_SYMBOL, text!("Zoom In"), Signal::ZoomIn),
            (ROTATE_SYMBOL, text!("Rotate Left"), Signal::RotateLeft),
        ]
        .map(|(svg, label, signal)| {
            host.insert_in_header(symbol(svg, &label.tr(), &signals, signal), Rect::default())
        });
        let search = host.insert_in_header(search_field(&signals, ""), Rect::default());
        let sidebar = host.insert(Sidebar::new(), Rect::default());
        let contents = host.insert(Contents::default(), Rect::default());
        let canvas = host.insert(Canvas::new(), Rect::default());
        let document = host.insert(PdfView::new("", Vec::new()), Rect::default());
        let password = host.insert(password_field(&signals), Rect::default());
        let host_id = bande_toolkit::ui::Widget::id(&host);
        let mut ui = Ui::new(
            Box::new(host),
            Context::new(TextSystem::new(), appearance.palette()),
        );
        ui.set_appearance(appearance);
        let several = paths.len() > 1;
        let mut view = Self {
            ui,
            signals,
            host: host_id,
            canvas,
            sidebar,
            document,
            contents,
            password,
            toolbar: Toolbar {
                sidebar: sidebar_button,
                tools,
                search,
            },
            paths,
            current: 0,
            loader: Loader::new()
                .inspect_err(|error| tracing::warn!("cannot start decoding: {error}"))
                .ok(),
            loading: false,
            thumbnails: None,
            copies: None,
            saves: None,
            saving: Vec::new(),
            trashing: None,
            trashed: None,
            session: None,
            sidebar_shown: several,
            sidebar_mode: SidebarMode::Thumbnails,
            shown_page: 0,
            slideshow: None,
            hidden: false,
            full_screen: false,
            window_buttons: WindowButtons::default(),
            requests: Vec::new(),
            drop: FileDrop::default(),
            wanted: None,
            page_edits: None,
            editing_pages: false,
            earlier_pages: Vec::new(),
        };
        view.fill_sidebar();
        view.load_current();
        if view.paths.is_empty() {
            view.show_empty();
        }
        view.ui.set_focus(canvas);
        view
    }

    fn show_empty(&mut self) {
        let (title, detail) = (
            tr!("No file is open"),
            tr!(
                "Open an image or a PDF document with File ▸ Open…, from Files or by dropping it here."
            ),
        );
        self.with_canvas(|canvas| canvas.show_message(&title, &detail));
    }

    pub fn can_trash(&self) -> bool {
        self.trashing.is_none()
            && self
                .path()
                .is_some_and(|path| !bande_volumes::on_connected_volume(path))
    }

    pub fn move_to_trash(&mut self) {
        let Some(path) = self.path().map(Path::to_path_buf) else {
            return;
        };
        if self.trashing.is_some() {
            return;
        }
        let browsing = self.paths.len() == 1;
        let inbox = match Inbox::new() {
            Ok(inbox) => inbox,
            Err(error) => return tracing::warn!("cannot move to the Trash: {error}"),
        };
        let outbox = inbox.outbox();
        let spawned = std::thread::Builder::new()
            .name("trash".to_owned())
            .spawn(move || {
                let next = browsing.then(|| neighbour(&path, true)).flatten();
                let put = Trash::for_user()
                    .ok_or_else(|| std::io::Error::other("there is no home folder"))
                    .and_then(|trash| trash.put(&path));
                outbox.send((path, next, put));
            });
        match spawned {
            Ok(_) => self.trashing = Some(inbox),
            Err(error) => tracing::warn!("cannot move to the Trash: {error}"),
        }
    }

    fn take_trashed(&mut self) -> bool {
        let Some(trashed) = self.trashing.as_mut().map(Inbox::drain) else {
            return false;
        };
        let Some((path, next, put)) = trashed.into_iter().next() else {
            return false;
        };
        self.trashing = None;
        let item = match put {
            Ok(item) => item,
            Err(error) => {
                tracing::warn!("cannot move {} to the Trash: {error}", path.display());
                let title = tr_with(
                    text!("“{name}” could not be moved to the Trash."),
                    &[("name", file_name(&path))],
                );
                let detail = tr!("You may not have permission to move it.");
                let alert = Alert::new(&title, &detail, |_| {}).primary(&tr!("OK"), "ok");
                self.ui.present_dialog(alert);
                return true;
            }
        };
        let Some(at) = self.paths.iter().position(|shown| *shown == path) else {
            let at = self.paths.len();
            self.trashed = Some(TrashedSlot {
                item,
                at,
                replaced: false,
            });
            return true;
        };
        let replaced = next.is_some() && self.paths.len() == 1;
        match next.filter(|_| replaced) {
            Some(next) => self.paths[at] = next,
            None => {
                self.paths.remove(at);
                if self.current > at {
                    self.current -= 1;
                }
                self.current = self.current.min(self.paths.len().saturating_sub(1));
            }
        }
        self.trashed = Some(TrashedSlot { item, at, replaced });
        self.show_current();
        true
    }

    pub fn can_undo_trash(&self) -> bool {
        self.trashed.is_some()
    }

    pub fn undo_trash(&mut self) {
        let Some(TrashedSlot { item, at, replaced }) = self.trashed.take() else {
            return;
        };
        if let Err(error) = bande_fs::restore_to(&item, &item.original) {
            tracing::warn!("cannot put back {}: {error}", item.original.display());
            let title = tr_with(
                text!("“{name}” could not be put back."),
                &[("name", item.name())],
            );
            let detail = tr!("A file with the same name may be in its place.");
            let alert = Alert::new(&title, &detail, |_| {}).primary(&tr!("OK"), "ok");
            return self.ui.present_dialog(alert);
        }
        let at = at.min(self.paths.len());
        match self.paths.get_mut(at) {
            Some(slot) if replaced => *slot = item.original,
            _ => self.paths.insert(at, item.original),
        }
        self.current = at;
        self.show_current();
    }

    fn show_current(&mut self) {
        self.fill_sidebar();
        if self.paths.is_empty() {
            if self.session.take().is_some() {
                self.reset_document();
            }
            self.show_empty();
            self.requests.push(Request::Changed);
            return;
        }
        self.load_current();
    }

    pub fn ui_ref(&self) -> &Ui {
        &self.ui
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn path(&self) -> Option<&Path> {
        self.paths.get(self.current).map(PathBuf::as_path)
    }

    pub fn title(&self) -> String {
        let name = self.path().map(file_name).unwrap_or_else(|| tr!("Viewer"));
        match self.pdf_view().filter(|_| self.is_document()) {
            Some(pdf) if pdf.page_count() > 1 => {
                let (page, count) = pdf.page_label();
                tr_with(
                    text!("{name} (page {page} of {count})"),
                    &[
                        ("name", name),
                        ("page", page.to_string()),
                        ("count", count.to_string()),
                    ],
                )
            }
            _ => name,
        }
    }

    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    pub fn add(&mut self, paths: Vec<PathBuf>) {
        let first = self.paths.len();
        for path in paths {
            if !self.paths.contains(&path) {
                self.paths.push(path);
            }
        }
        if self.paths.len() > first {
            self.current = first;
            self.sidebar_shown = self.paths.len() > 1;
            self.fill_sidebar();
            self.load_current();
        }
    }

    fn with_canvas<T>(&mut self, update: impl FnOnce(&mut Canvas) -> T) -> Option<T> {
        self.ui.widget_as::<Canvas>(self.canvas).map(update)
    }

    fn with_pdf<T>(&mut self, update: impl FnOnce(&mut PdfView) -> T) -> Option<T> {
        self.ui.widget_as::<PdfView>(self.document).map(update)
    }

    fn with_sidebar<T>(&mut self, update: impl FnOnce(&mut Sidebar) -> T) -> Option<T> {
        self.ui.widget_as::<Sidebar>(self.sidebar).map(update)
    }

    pub fn canvas(&self) -> Option<&Canvas> {
        self.ui.widget_ref::<Canvas>(self.canvas)
    }

    fn pdf_view(&self) -> Option<&PdfView> {
        self.ui.widget_ref::<PdfView>(self.document)
    }

    pub fn picture(&self) -> Option<&Decoded> {
        self.canvas().and_then(Canvas::picture)
    }

    pub fn document(&self) -> Option<&PdfOpened> {
        self.session
            .as_ref()
            .filter(|session| session.phase() == Phase::Open)
            .map(Session::opened)
    }

    pub fn is_document(&self) -> bool {
        self.document().is_some()
    }

    pub fn is_loading(&self) -> bool {
        self.loading
            || self
                .session
                .as_ref()
                .is_some_and(|session| session.phase() == Phase::Opening)
    }

    pub fn is_locked(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| matches!(session.phase(), Phase::Locked { .. }))
    }

    fn load_current(&mut self) {
        let Some(path) = self.path().map(Path::to_path_buf) else {
            return;
        };
        let name = file_name(&path);
        self.with_canvas(|canvas| canvas.clear(&name));
        if self.session.take().is_some() {
            self.reset_document();
            self.fill_sidebar();
        }
        self.loading = match self.loader.as_mut() {
            Some(loader) => {
                loader.load(&path);
                true
            }
            None => false,
        };
        let current = self.current;
        self.with_sidebar(|sidebar| sidebar.select(current));
        self.requests.push(Request::Changed);
    }

    fn reset_document(&mut self) {
        let replaced = self
            .ui
            .widget_as::<FreeLayout>(self.host)
            .and_then(|host| host.replace(self.document, PdfView::new("", Vec::new())));
        if let Some(id) = replaced {
            self.document = id;
        }
        let contents = self
            .ui
            .widget_as::<FreeLayout>(self.host)
            .and_then(|host| host.replace(self.contents, Contents::default()));
        if let Some(id) = contents {
            self.contents = id;
        }
        self.shown_page = 0;
    }

    fn show_failure(&mut self, name: String, failure: &Failure) {
        let detail = failure_text(failure);
        let title = tr_with(text!("“{name}” could not be opened."), &[("name", name)]);
        self.with_canvas(|canvas| canvas.show_message(&title, &detail));
    }

    fn take_loaded(&mut self) -> bool {
        let Some(loaded) = self.loader.as_mut().and_then(Loader::take) else {
            return false;
        };
        if Some(loaded.path.as_path()) != self.path() {
            return false;
        }
        self.loading = false;
        let name = file_name(&loaded.path);
        let now = Instant::now();
        match loaded.result {
            Ok(Opened::Image(decoded)) => {
                let label = tr_with(
                    text!("{name}, {width} × {height}"),
                    &[
                        ("name", name),
                        ("width", decoded.width.to_string()),
                        ("height", decoded.height.to_string()),
                    ],
                );
                self.with_canvas(|canvas| canvas.show(decoded, &label, now));
            }
            Ok(Opened::Document) => match Session::open(&loaded.path) {
                Ok(session) => self.session = Some(session),
                Err(error) => {
                    tracing::warn!("cannot start the PDF renderer: {error}");
                    self.show_failure(name, &Failure::Unreadable);
                }
            },
            Err(failure) => self.show_failure(name, &failure),
        }
        self.requests.push(Request::Changed);
        true
    }

    fn take_session(&mut self) -> bool {
        let Some(changes) = self.session.as_mut().map(Session::take) else {
            return false;
        };
        let mut changed = false;
        for change in changes {
            changed = true;
            match change {
                Change::Opened => self.document_opened(),
                Change::Locked => self.document_locked(),
                Change::Failed => {
                    let name = self.path().map(file_name).unwrap_or_default();
                    self.show_failure(name, &Failure::Damaged);
                    self.requests.push(Request::Changed);
                }
                Change::Pixels(render, pixels) if render.purpose == Use::Thumbnail => {
                    if let Some(image) =
                        Image::from_premultiplied(render.width, render.height, pixels)
                    {
                        self.with_sidebar(|sidebar| sidebar.set_image(render.page, image));
                    }
                }
                Change::Pixels(render, pixels) => {
                    self.with_pdf(|pdf| pdf.set_render(render, pixels));
                }
                Change::Text(page, glyphs) => {
                    self.with_pdf(|pdf| pdf.set_text(page, glyphs));
                }
            }
        }
        changed
    }

    fn document_opened(&mut self) {
        let Some(opened) = self
            .session
            .as_ref()
            .map(|session| session.opened().clone())
        else {
            return;
        };
        let name = self.path().map(file_name).unwrap_or_default();
        let replaced = self.ui.widget_as::<FreeLayout>(self.host).and_then(|host| {
            host.replace(self.document, PdfView::new(&name, opened.pages.clone()))
        });
        if let Some(id) = replaced {
            self.document = id;
            self.ui.set_focus(id);
        }
        let contents = self
            .ui
            .widget_as::<FreeLayout>(self.host)
            .and_then(|host| host.replace(self.contents, Contents::new(opened.outline.clone())));
        if let Some(id) = contents {
            self.contents = id;
        }
        if self.paths.len() < 2 {
            let thumbs = (1..=opened.pages.len())
                .map(|page| Thumb {
                    name: page.to_string(),
                    image: None,
                })
                .collect();
            self.with_sidebar(|sidebar| {
                sidebar.set_thumbs(thumbs);
                sidebar.select(0);
            });
            self.sidebar_shown = opened.pages.len() > 1;
        }
        self.sidebar_mode = SidebarMode::Thumbnails;
        self.shown_page = 0;
        let label = self.path().map(file_name).unwrap_or_default();
        self.with_canvas(|canvas| canvas.clear(&label));
        if let Some((path, page, text)) = self.wanted.take()
            && self.path().is_some_and(|open| open == path.as_path())
        {
            self.show_at(page, text);
        }
        self.requests.push(Request::Changed);
    }

    /// Shows the open document at `page`, from 0, finding `text` there, once it is open.
    pub fn reveal(&mut self, page: Option<usize>, text: Option<String>) {
        let path = self.path().map(Path::to_path_buf);
        match (self.session.as_ref().map(Session::phase), path) {
            (Some(Phase::Open), _) => self.show_at(page, text),
            (Some(Phase::Failed), Some(path)) => {
                self.wanted = Some((path, page, text));
                self.load_current();
            }
            (_, Some(path)) => self.wanted = Some((path, page, text)),
            (_, None) => {}
        }
    }

    fn show_at(&mut self, page: Option<usize>, text: Option<String>) {
        if let Some(page) = page {
            self.with_pdf(|pdf| pdf.go_to_page(page));
        }
        if let Some(text) = text {
            let field = search_field(&self.signals, &text);
            let replaced = self
                .ui
                .widget_as::<FreeLayout>(self.host)
                .and_then(|host| host.replace(self.toolbar.search, field));
            if let Some(id) = replaced {
                self.toolbar.search = id;
            }
            self.search(&text);
        }
    }

    /// The page shown in the open document, from 0, when its pages can be changed.
    pub fn editable_page(&self) -> Option<usize> {
        let open = matches!(self.session.as_ref().map(Session::phase), Some(Phase::Open));
        (open && !self.editing_pages && self.path().is_some())
            .then(|| self.pdf_view().map(PdfView::current_page))
            .flatten()
    }

    pub fn page_count(&self) -> usize {
        self.pdf_view().map_or(0, PdfView::page_count)
    }

    /// Changes the pages of the open document, first asking when that shows a signature as
    /// made before the change.
    pub fn edit_pages(&mut self, edit: PageEdit) {
        let signed = self
            .document()
            .is_some_and(|opened| !opened.signatures.is_empty());
        if !signed || !edit.changes_document() {
            return self.start_page_edit(edit);
        }
        let signals = Rc::clone(&self.signals);
        let confirming = edit.clone();
        let alert = Alert::new(
            &tr!("This document is signed."),
            &tr!(
                "Its signatures cover it as it is now. After this change, programs that check signatures show that the document was changed after it was signed."
            ),
            move |choice| {
                signals.borrow_mut().push(Signal::Confirmed {
                    edit: confirming.clone(),
                    change: choice == CHANGE_PAGES,
                })
            },
        )
        .cancel(&tr!("Cancel"), "cancel")
        .primary(&tr!("Change Pages"), CHANGE_PAGES);
        self.ui.present_dialog(alert);
    }

    fn start_page_edit(&mut self, edit: PageEdit) {
        if self.editing_pages {
            return self.pages_still_changing();
        }
        let Some(path) = self.path().map(Path::to_path_buf) else {
            return;
        };
        let count = self.page_count();
        self.run_page_job(move || edit.make(&path, count).map_err(|detail| (detail, None)));
    }

    /// Whether a page change this window asked for is still being made.
    pub fn changing_pages(&self) -> bool {
        self.editing_pages
    }

    /// Tells that a page change the person asked for cannot be made, because their last one is
    /// still being made.
    pub fn pages_still_changing(&mut self) {
        let alert = Alert::new(
            &tr!("The pages could not be changed."),
            &tr!("The document is already being changed."),
            |_| {},
        )
        .primary(&tr!("OK"), "ok");
        self.ui.present_dialog(alert);
    }

    fn run_page_job(&mut self, job: impl FnOnce() -> PagesEdited + Send + 'static) {
        if self.page_edits.is_none() {
            self.page_edits = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot change pages: {error}"))
                .ok();
        }
        let Some(outbox) = self.page_edits.as_ref().map(Inbox::outbox) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("pages".to_owned())
            .spawn(move || {
                outbox.send(job());
            });
        match spawned {
            Ok(_) => self.editing_pages = true,
            Err(error) => tracing::warn!("cannot change pages: {error}"),
        }
    }

    pub fn can_undo_pages(&self) -> bool {
        !self.editing_pages
            && self
                .earlier_pages
                .last()
                .is_some_and(|(path, _, _)| Some(path.as_path()) == self.path())
    }

    pub fn undo_pages(&mut self) {
        if !self.can_undo_pages() {
            return;
        }
        let Some((path, earlier, left)) = self.earlier_pages.pop() else {
            return;
        };
        let page = self.pdf_view().map_or(0, PdfView::current_page);
        self.run_page_job(move || match put_back(&path, &earlier, &left) {
            Ok(restored) => Ok(PageEdited {
                path,
                left: restored,
                earlier: None,
                page,
            }),
            Err(detail) => Err((detail, Some((path, earlier, left)))),
        });
    }

    fn take_page_edits(&mut self) -> bool {
        let done = self
            .page_edits
            .as_mut()
            .map(Inbox::drain)
            .unwrap_or_default();
        let changed = !done.is_empty();
        for edited in done {
            self.editing_pages = false;
            match edited {
                Ok(edited) => {
                    if let Some(earlier) = edited.earlier {
                        self.earlier_pages
                            .push((edited.path.clone(), earlier, edited.left));
                        let mut kept: usize = self
                            .earlier_pages
                            .iter()
                            .map(|(_, earlier, _)| earlier.len())
                            .sum();
                        while kept > UNDO_PAGES_BYTES && self.earlier_pages.len() > 1 {
                            kept -= self
                                .earlier_pages
                                .first()
                                .map_or(0, |(_, earlier, _)| earlier.len());
                            self.earlier_pages.remove(0);
                        }
                    }
                    if Some(edited.path.as_path()) == self.path() {
                        self.wanted = Some((edited.path.clone(), Some(edited.page), None));
                        self.load_current();
                    }
                    self.requests.push(Request::Rewrote(edited.path));
                }
                Err((detail, undo)) => {
                    if let Some(undo) = undo {
                        self.earlier_pages.push(undo);
                    }
                    let alert =
                        Alert::new(&tr!("The pages could not be changed."), &detail, |_| {})
                            .primary(&tr!("OK"), "ok");
                    self.ui.present_dialog(alert);
                }
            }
        }
        if changed {
            self.requests.push(Request::Changed);
        }
        changed
    }

    /// Opens the shown file again after it was changed, at the same page.
    pub fn reload(&mut self) {
        let Some(path) = self.path().map(Path::to_path_buf) else {
            return;
        };
        let page = self.pdf_view().map(PdfView::current_page);
        self.wanted = Some((path, page, None));
        self.load_current();
    }

    fn document_locked(&mut self) {
        let retry = matches!(
            self.session.as_ref().map(Session::phase),
            Some(Phase::Locked { retry: true })
        );
        let name = self.path().map(file_name).unwrap_or_default();
        let title = tr_with(text!("“{name}” is locked."), &[("name", name)]);
        let detail = if retry {
            tr!("The password is incorrect. Try again.")
        } else {
            tr!("Enter the document’s password to open it.")
        };
        self.with_canvas(|canvas| canvas.show_message(&title, &detail));
        let field = password_field(&self.signals);
        let replaced = self
            .ui
            .widget_as::<FreeLayout>(self.host)
            .and_then(|host| host.replace(self.password, field));
        if let Some(id) = replaced {
            self.password = id;
        }
        self.ui.set_focus(self.password);
        self.requests.push(Request::Changed);
    }

    fn fill_sidebar(&mut self) {
        let thumbs = match self.paths.len() > 1 {
            true => self
                .paths
                .iter()
                .map(|path| Thumb {
                    name: file_name(path),
                    image: None,
                })
                .collect(),
            false => Vec::new(),
        };
        let current = self.current;
        self.with_sidebar(|sidebar| {
            sidebar.set_thumbs(thumbs);
            sidebar.select(current);
        });
        self.sidebar_shown = self.paths.len() > 1;
        if self.paths.len() < 2 {
            return;
        }
        if self.thumbnails.is_none() {
            self.thumbnails = Thumbnails::for_user(&bande_xdg::data_dirs());
        }
        let size = ThumbnailSize::for_pixels(THUMB_PIXELS);
        let requests = self
            .paths
            .iter()
            .map(|path| ThumbRequest {
                path: path.clone(),
                mime: mime_of_name(path).to_owned(),
                size,
            })
            .collect();
        if let Some(thumbnails) = &self.thumbnails {
            thumbnails.want(requests);
        }
    }

    fn take_thumbnails(&mut self) -> bool {
        if self.pages_in_sidebar() {
            return false;
        }
        let Some(thumbnails) = self.thumbnails.as_mut() else {
            return false;
        };
        let done = thumbnails.take();
        let mut changed = false;
        for thumbnailed in done {
            let Some(picture) = thumbnailed.picture else {
                continue;
            };
            let Some(index) = self.paths.iter().position(|path| *path == thumbnailed.path) else {
                continue;
            };
            if let Some(image) = Image::from_rgba(picture.width, picture.height, picture.rgba) {
                self.with_sidebar(|sidebar| sidebar.set_image(index, image));
                changed = true;
            }
        }
        changed
    }

    fn pages_in_sidebar(&self) -> bool {
        self.paths.len() < 2 && self.session.is_some()
    }

    pub fn go(&mut self, forward: bool) {
        if self.is_document() && self.paths.len() < 2 {
            let page = self.pdf_view().map_or(0, |pdf| pdf.page_label().0 - 1);
            let target = match forward {
                true => page + 1,
                false => page.saturating_sub(1),
            };
            self.with_pdf(|pdf| pdf.go_to_page(target));
            return;
        }
        if self.paths.len() > 1 {
            let count = self.paths.len();
            self.current = match forward {
                true => (self.current + 1) % count,
                false => (self.current + count - 1) % count,
            };
            return self.load_current();
        }
        let Some(next) = self.path().and_then(|path| neighbour(path, forward)) else {
            return;
        };
        if let Some(path) = self.paths.get_mut(self.current) {
            *path = next;
        }
        self.fill_sidebar();
        self.load_current();
    }

    pub fn select(&mut self, index: usize) {
        if self.is_document() && self.paths.len() < 2 {
            self.with_pdf(|pdf| pdf.go_to_page(index));
            return;
        }
        if index < self.paths.len() && index != self.current {
            self.current = index;
            self.load_current();
        }
    }

    pub fn zoom_by(&mut self, steps: f32) {
        if self.is_document() {
            self.with_pdf(|pdf| pdf.zoom_by(steps));
            return;
        }
        self.with_canvas(|canvas| canvas.zoom_by(steps));
    }

    pub fn set_zoom(&mut self, zoom: Zoom) {
        if self.is_document() {
            let fit = match zoom {
                Zoom::Scale(scale) => Fit::Scale(scale),
                Zoom::Auto | Zoom::Fit => Fit::Width,
            };
            self.with_pdf(|pdf| pdf.set_fit(fit));
            return;
        }
        self.with_canvas(|canvas| canvas.set_zoom(zoom));
    }

    pub fn rotate(&mut self, clockwise: bool) {
        if self.is_document() {
            self.with_pdf(|pdf| pdf.rotate(clockwise));
            return;
        }
        if self.can_turn() {
            self.with_canvas(|canvas| canvas.orient(canvas.orientation().rotated(clockwise)));
        }
    }

    pub fn can_turn(&self) -> bool {
        self.path()
            .is_none_or(|path| !self.saving.iter().any(|saving| saving == path))
    }

    pub fn rotation_saving(&self) -> Option<Saving> {
        if !self.can_turn() {
            return None;
        }
        let canvas = self.canvas()?;
        let picture = canvas.picture()?;
        if canvas.is_animated() || canvas.orientation() == Orientation::default() {
            return None;
        }
        Some(match picture.facts.kind {
            Some(Kind::Jpeg) => Saving::InPlace,
            _ => Saving::Copy,
        })
    }

    pub fn copy_name(&self) -> String {
        let stem = self
            .path()
            .and_then(Path::file_stem)
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!(
            "{}.png",
            tr_with(text!("{name} rotated"), &[("name", stem)])
        )
    }

    pub fn page_copy_name(&self) -> String {
        let stem = self
            .path()
            .and_then(Path::file_stem)
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let page = self.pdf_view().map_or(1, |pdf| pdf.current_page() + 1);
        format!(
            "{}.pdf",
            tr_with(
                text!("{name} page {page}"),
                &[("name", stem), ("page", page.to_string())]
            )
        )
    }

    pub fn save_rotation(&mut self) {
        let Some(path) = self.path().map(Path::to_path_buf) else {
            return;
        };
        let orientation = self.canvas().map(Canvas::orientation).unwrap_or_default();
        self.save_in_background(path.clone(), move || {
            save_jpeg_orientation(&path, orientation)
        });
    }

    pub fn save_copy(&mut self, target: PathBuf) {
        let Some(source) = self
            .picture()
            .and_then(|picture| encode_source(picture, None))
        else {
            return;
        };
        let orientation = self.canvas().map(Canvas::orientation).unwrap_or_default();
        self.save_in_background(target.clone(), move || {
            save_png_copy(&target, source, orientation)
        });
    }

    fn save_in_background(
        &mut self,
        path: PathBuf,
        save: impl FnOnce() -> Result<(), Refusal> + Send + 'static,
    ) {
        if self.saves.is_none() {
            self.saves = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot save: {error}"))
                .ok();
        }
        let Some(outbox) = self.saves.as_ref().map(Inbox::outbox) else {
            return self.refused(&path, Refusal::Unwritable);
        };
        let saving = path.clone();
        let spawned = std::thread::Builder::new()
            .name("save".to_owned())
            .spawn(move || {
                let saved = save();
                outbox.send((path, saved));
            });
        match spawned {
            Ok(_) => self.saving.push(saving),
            Err(error) => tracing::warn!("cannot save: {error}"),
        }
    }

    fn take_saves(&mut self) -> bool {
        let saved = self.saves.as_mut().map(Inbox::drain).unwrap_or_default();
        let changed = !saved.is_empty();
        for (path, result) in saved {
            if let Some(at) = self.saving.iter().position(|saving| *saving == path) {
                self.saving.remove(at);
            }
            match result {
                Ok(()) if Some(path.as_path()) == self.path() => self.load_current(),
                Ok(()) => {}
                Err(refusal) => self.refused(&path, refusal),
            }
        }
        changed
    }

    fn refused(&mut self, path: &Path, refusal: Refusal) {
        let title = tr_with(
            text!("“{name}” could not be saved."),
            &[("name", file_name(path))],
        );
        let detail = match refusal {
            Refusal::Unreadable => tr!("The file cannot be read."),
            Refusal::Unwritable => {
                tr!("You may not have permission to change it, or the disk is full.")
            }
            Refusal::Unusual => tr!(
                "Viewer cannot change this file’s orientation without rewriting the picture, so the file is left as it is."
            ),
        };
        let alert = Alert::new(&title, &detail, |_| {}).primary(&tr!("OK"), "ok");
        self.ui.present_dialog(alert);
    }

    pub fn flip(&mut self, vertical: bool) {
        if self.can_turn() {
            self.with_canvas(|canvas| canvas.orient(canvas.orientation().flipped(vertical)));
        }
    }

    pub fn has_picture(&self) -> bool {
        self.picture().is_some()
    }

    pub fn is_animated(&self) -> bool {
        self.canvas().is_some_and(Canvas::is_animated)
    }

    pub fn toggle_playing(&mut self) {
        let now = Instant::now();
        self.with_canvas(|canvas| canvas.toggle_playing(now));
    }

    pub fn sidebar_shown(&self) -> bool {
        self.sidebar_shown
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_shown = !self.sidebar_shown;
    }

    pub fn sidebar_mode(&self) -> SidebarMode {
        self.sidebar_mode
    }

    pub fn show_sidebar(&mut self, mode: SidebarMode) {
        self.sidebar_mode = mode;
        self.sidebar_shown = true;
    }

    pub fn has_contents(&self) -> bool {
        self.document()
            .is_some_and(|opened| !opened.outline.is_empty())
    }

    pub fn in_slideshow(&self) -> bool {
        self.slideshow.is_some()
    }

    pub fn toggle_slideshow(&mut self) {
        self.slideshow = match self.slideshow {
            Some(_) => None,
            None => Some(Instant::now() + SLIDE),
        };
        let dark = self.slideshow.is_some();
        self.with_canvas(|canvas| {
            canvas.set_dark(dark);
            canvas.set_zoom(Zoom::Fit);
        });
    }

    pub fn focus_search(&mut self) {
        if self.is_document() {
            self.ui.set_focus(self.toolbar.search);
        }
    }

    pub fn search(&mut self, query: &str) {
        let pages = self.pdf_view().map_or(0, PdfView::page_count);
        if !query.is_empty()
            && let Some(session) = self.session.as_mut()
        {
            session.want_text(0..pages);
        }
        let query = query.to_owned();
        self.with_pdf(|pdf| pdf.set_query(&query));
    }

    pub fn find_next(&mut self, forward: bool) {
        self.with_pdf(|pdf| pdf.next_match(forward));
    }

    pub fn matches(&self) -> (Option<usize>, usize) {
        self.pdf_view().map_or((None, 0), PdfView::matches)
    }

    pub fn can_copy(&self) -> bool {
        self.has_picture()
            || self
                .pdf_view()
                .is_some_and(|pdf| pdf.selected_text().is_some())
    }

    pub fn copy(&mut self, window: Option<&mut Window>) {
        if self.is_document() {
            let text = self.pdf_view().and_then(PdfView::selected_text);
            if let (Some(text), Some(window)) = (text, window) {
                window.copy_transfer(Transfer::text(&text));
            }
            return;
        }
        let Some(picture) = self.picture() else {
            return;
        };
        let Some(source) = encode_source(picture, self.canvas().map(Canvas::current_frame)) else {
            return;
        };
        let orientation = self.canvas().map(Canvas::orientation).unwrap_or_default();
        if self.copies.is_none() {
            self.copies = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot copy: {error}"))
                .ok();
        }
        let Some(outbox) = self.copies.as_ref().map(Inbox::outbox) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("copy".to_owned())
            .spawn(move || {
                outbox.send(encode_png(source, orientation));
            });
        if let Err(error) = spawned {
            tracing::warn!("cannot copy: {error}");
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        self.pdf_view().and_then(PdfView::selected_text)
    }

    fn serve_copies(&mut self, window: &mut Window) {
        let Some(copies) = self.copies.as_mut() else {
            return;
        };
        let uris = self
            .paths
            .get(self.current)
            .map(|path| vec![bande_xdg::file_uri(path)])
            .unwrap_or_default();
        for png in copies.drain().into_iter().flatten() {
            window.copy_transfer(Transfer::uris(uris.clone()).with_png(png));
        }
    }

    fn settle(&mut self) {
        loop {
            let signals = std::mem::take(&mut *self.signals.borrow_mut());
            if signals.is_empty() {
                break;
            }
            for signal in signals {
                match signal {
                    Signal::Sidebar => self.toggle_sidebar(),
                    Signal::ZoomIn => self.zoom_by(1.0),
                    Signal::ZoomOut => self.zoom_by(-1.0),
                    Signal::RotateLeft => self.rotate(false),
                    Signal::Info => self.requests.push(Request::ShowInfo),
                    Signal::Search(query) => self.search(&query),
                    Signal::Password(secret) => self.unlock(&secret),
                    Signal::Confirmed { edit, change } => {
                        if change {
                            self.start_page_edit(edit);
                        }
                    }
                }
            }
        }
        if let Some(index) = self.with_sidebar(Sidebar::take_chosen).flatten() {
            self.select(index);
        }
        let chosen = self
            .ui
            .widget_as::<Contents>(self.contents)
            .and_then(Contents::take_chosen);
        if let Some(page) = chosen {
            self.with_pdf(|pdf| pdf.go_to_page(page));
        }
        let zoomable = self.has_picture() || self.is_document();
        for id in self.toolbar.tools.iter().skip(1) {
            if let Some(button) = self.ui.widget_as::<Button>(*id) {
                button.set_enabled(zoomable);
            }
        }
        let has_sidebar = self.has_sidebar();
        if let Some(button) = self.ui.widget_as::<Button>(self.toolbar.sidebar) {
            button.set_enabled(has_sidebar);
        }
    }

    pub fn unlock(&mut self, secret: &str) {
        if let Some(session) = self.session.as_mut() {
            session.unlock(secret);
        }
        let label = self.path().map(file_name).unwrap_or_default();
        self.with_canvas(|canvas| canvas.clear(&label));
    }

    pub fn has_sidebar(&self) -> bool {
        match self.document() {
            Some(opened) if self.paths.len() < 2 => {
                opened.pages.len() > 1 || !opened.outline.is_empty()
            }
            _ => self.paths.len() > 1,
        }
    }

    fn sidebar_visible(&self) -> bool {
        self.sidebar_shown && self.has_sidebar() && self.slideshow.is_none()
    }

    fn sheet(&self, width: f32, height: f32) -> Rect {
        let inset = if self.full_screen || self.slideshow.is_some() {
            0.0
        } else {
            SHEET_INSET as f32
        };
        let left = if self.sidebar_visible() {
            SIDEBAR_WIDTH
        } else {
            inset
        };
        Rect::new(
            left,
            TOOLBAR_HEIGHT,
            (width - left - inset).max(0.0),
            (height - TOOLBAR_HEIGHT - inset).max(0.0),
        )
    }

    fn header_insets(&self) -> HeaderInsets {
        match self.full_screen {
            true => HeaderInsets::WITHOUT_CONTROLS,
            false => HeaderInsets::of(self.window_buttons),
        }
    }

    fn tool_frames(&self, width: f32) -> Vec<(WidgetId, Rect)> {
        let insets = self.header_insets();
        let middle = ((TOOLBAR_HEIGHT - SYMBOL_BUTTON) / 2.0).round();
        let mut frames = vec![(
            self.toolbar.sidebar,
            Rect::new(insets.leading, middle, SYMBOL_BUTTON, SYMBOL_BUTTON),
        )];
        let searching = self.is_document();
        let search_room = if searching { SEARCH_WIDTH + SIDE } else { 0.0 };
        let count = self.toolbar.tools.len() as f32;
        let right = width - insets.trailing;
        let mut x = right - search_room - count * SYMBOL_BUTTON - (count - 1.0) * GAP;
        for id in self.toolbar.tools {
            frames.push((id, Rect::new(x, middle, SYMBOL_BUTTON, SYMBOL_BUTTON)));
            x += SYMBOL_BUTTON + GAP;
        }
        let search = match searching {
            true => Rect::new(
                right - SEARCH_WIDTH,
                ((TOOLBAR_HEIGHT - TEXT_FIELD_HEIGHT) / 2.0).round(),
                SEARCH_WIDTH,
                TEXT_FIELD_HEIGHT,
            ),
            false => Rect::default(),
        };
        frames.push((self.toolbar.search, search));
        frames
    }

    pub fn header(&self, width: f32) -> Header {
        let frames = self.tool_frames(width);
        let after_button = self.header_insets().leading + SYMBOL_BUTTON + TITLE_GAP;
        let title_x = match self.sidebar_visible() {
            true => (SIDEBAR_WIDTH + TITLE_GAP).max(after_button),
            false => after_button,
        };
        Header {
            title_x,
            items: frames
                .iter()
                .map(|(_, frame)| *frame)
                .filter(|frame| frame.width > 0.0)
                .collect(),
            tabs: Vec::new(),
        }
    }

    pub fn paint(&mut self, width: u32, height: u32) -> Scene {
        let (w, h) = (width as f32, height as f32);
        let sheet = self.sheet(w, h);
        let side = Rect::new(
            0.0,
            TOOLBAR_HEIGHT,
            SIDEBAR_WIDTH,
            (h - TOOLBAR_HEIGHT).max(0.0),
        );
        let visible = self.sidebar_visible();
        let contents_shown =
            visible && self.is_document() && self.sidebar_mode == SidebarMode::Contents;
        let document = self.is_document();
        let locked = self.is_locked();
        let password = match locked {
            true => Rect::new(
                (sheet.x + (sheet.width - PASSWORD_WIDTH) / 2.0).round(),
                (sheet.y + sheet.height / 2.0 + 48.0).round(),
                PASSWORD_WIDTH,
                TEXT_FIELD_HEIGHT,
            ),
            false => Rect::default(),
        };
        let frames = self.tool_frames(w);
        let shown = |on: bool, frame: Rect| if on { frame } else { Rect::default() };
        if let Some(host) = self.ui.widget_as::<FreeLayout>(self.host) {
            for (id, frame) in frames {
                host.set_frame(id, frame);
            }
            host.set_frame(self.sidebar, shown(visible && !contents_shown, side));
            host.set_frame(self.contents, shown(contents_shown, side));
            host.set_frame(self.canvas, shown(!document, sheet));
            host.set_frame(self.document, shown(document, sheet));
            host.set_frame(self.password, password);
        }
        let palette = self.ui.context().palette;
        let radius = match sheet.x > 0.0 && !self.full_screen && self.slideshow.is_none() {
            true => Radius::concentric(Radius::XL, SHEET_INSET as f32),
            false => 0.0,
        };
        self.with_canvas(|canvas| canvas.set_radius(radius));
        self.with_pdf(|pdf| pdf.set_radius(radius));
        let (mut items, dialog) = self.ui.paint_layers(width, height);
        items.extend(dialog);
        self.sync_document();
        Scene {
            width,
            height,
            background: palette.chassis,
            items,
        }
    }

    fn sync_document(&mut self) {
        if !self.is_document() {
            return;
        }
        let (mut renders, visible, page) = match self.pdf_view() {
            Some(pdf) => (pdf.wanted(), pdf.visible_pages(), pdf.current_page()),
            None => return,
        };
        let missing = self
            .pdf_view()
            .map(|pdf| pdf.missing_text(visible))
            .unwrap_or_default();
        if self.sidebar_visible()
            && self.sidebar_mode == SidebarMode::Thumbnails
            && self.pages_in_sidebar()
        {
            let display = self.ui.context().display_scale as f32;
            let pages = self
                .document()
                .map(|opened| opened.pages.clone())
                .unwrap_or_default();
            let wanted = self
                .ui
                .widget_ref::<Sidebar>(self.sidebar)
                .map(|sidebar| sidebar.missing(sidebar.shown_rows()))
                .unwrap_or_default();
            renders.extend(wanted.into_iter().filter_map(|index| {
                let (width, height) = *pages.get(index)?;
                let scale = (PAGE_THUMB * display / width).min(PAGE_THUMB * display / height);
                Some(Render {
                    page: index,
                    scale,
                    x: 0,
                    y: 0,
                    width: (width * scale).ceil() as u32,
                    height: (height * scale).ceil() as u32,
                    purpose: Use::Thumbnail,
                })
            }));
        }
        if let Some(session) = self.session.as_mut() {
            session.want(renders);
            session.want_text(missing);
        }
        self.with_pdf(PdfView::forget_far);
        if page != self.shown_page {
            self.shown_page = page;
            if self.pages_in_sidebar() {
                self.with_sidebar(|sidebar| sidebar.select(page));
            }
            self.requests.push(Request::Changed);
        }
    }

    pub fn handle(&mut self, event: &Event) -> bool {
        let handled = self.ui.handle(event);
        let unhandled = !handled && self.key(event);
        self.settle();
        handled || unhandled
    }

    fn key(&mut self, event: &Event) -> bool {
        let Event::Key { key, modifiers } = event else {
            return false;
        };
        if modifiers.control || modifiers.alt || modifiers.logo {
            return false;
        }
        let searching = self.ui.focus() == Some(self.toolbar.search);
        match key {
            Key::Enter if searching => self.find_next(!modifiers.shift),
            Key::Escape if searching => {
                self.ui
                    .update_widget(self.toolbar.search, |field: &mut SearchField, _| {
                        let length = field.text().len();
                        field.select(0..length);
                    });
                self.search("");
                self.ui.set_focus(self.document);
            }
            Key::Right | Key::PageDown if !self.is_document() => self.go(true),
            Key::Left | Key::PageUp if !self.is_document() => self.go(false),
            Key::Right | Key::Left if self.is_document() => self.go(*key == Key::Right),
            Key::Space if self.is_animated() => self.toggle_playing(),
            Key::Escape if self.slideshow.is_some() => self.toggle_slideshow(),
            _ => return false,
        }
        true
    }

    pub fn pump(&mut self) -> bool {
        let loaded = self.take_loaded();
        let document = self.take_session();
        let thumbs = self.take_thumbnails();
        let saved = self.take_saves();
        let trashed = self.take_trashed();
        let edited = self.take_page_edits();
        self.settle();
        loaded || document || thumbs || saved || trashed || edited
    }

    pub fn deadline(&self) -> Option<Instant> {
        if self.hidden {
            return self.ui.deadline();
        }
        let animation = self.canvas().and_then(Canvas::deadline);
        [self.ui.deadline(), animation, self.slideshow]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = self.with_canvas(|canvas| canvas.tick(now)).unwrap_or(false);
        if self.slideshow.is_some_and(|next| next <= now) && !self.loading {
            self.slideshow = Some(now + SLIDE);
            self.go(true);
            changed = true;
        }
        changed
    }

    fn set_hidden(&mut self, hidden: bool) {
        if self.hidden == hidden {
            return;
        }
        self.hidden = hidden;
        if !hidden {
            let now = Instant::now();
            self.with_canvas(|canvas| canvas.resume(now));
            if self.slideshow.is_some() {
                self.slideshow = Some(now + SLIDE);
            }
        }
    }
}

fn encode_source(
    picture: &Decoded,
    frame: Option<usize>,
) -> Option<(u32, u32, std::sync::Arc<Vec<u8>>)> {
    let rgba = match &picture.pixels {
        bande_content::Pixels::Still(levels) => levels.first().map(|level| level.rgba.clone()),
        bande_content::Pixels::Animation(frames) => frames
            .get(frame.unwrap_or(0))
            .map(|frame| frame.rgba.clone()),
    }?;
    Some((picture.width, picture.height, rgba))
}

impl View for FileView {
    fn scene(&mut self, window: &mut Window) -> Scene {
        self.full_screen = window.header_height() == 0;
        window.set_frame_regions(FrameRegions {
            sidebar: if self.sidebar_visible() {
                SIDEBAR_WIDTH
            } else {
                0.0
            },
            toolbar: if self.full_screen {
                TOOLBAR_HEIGHT
            } else {
                0.0
            },
        });
        window.set_title(&self.title());
        let (width, height) = window.size();
        window.set_header(self.header(width as f32));
        self.paint(width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        if let WindowEvent::ToplevelChanged(state) = &event {
            self.set_hidden(state.suspended);
        }
        match self.drop.event(window, &event, Path::is_file) {
            Dropping::Over => return true,
            Dropping::Dropped(paths) => {
                self.requests.push(Request::Open(paths));
                return true;
            }
            Dropping::Other => {}
        }
        let handled = match window.drive(&mut self.ui, event) {
            Ok(Some(WindowEvent::Input(input))) => self.key(&input),
            Ok(Some(_)) => false,
            Ok(None) => true,
            Err(error) => {
                tracing::warn!("{error}");
                false
            }
        };
        self.settle();
        handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.window_buttons = appearance.window_buttons;
        self.ui.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::new();
        if let Some(loader) = &self.loader {
            fds.push(loader.fd());
        }
        if let Some(thumbnails) = &self.thumbnails {
            fds.push(thumbnails.fd());
        }
        if let Some(copies) = &self.copies {
            fds.push(copies.fd());
        }
        if let Some(saves) = &self.saves {
            fds.push(saves.fd());
        }
        if let Some(trashing) = &self.trashing {
            fds.push(trashing.fd());
        }
        if let Some(edits) = &self.page_edits {
            fds.push(edits.fd());
        }
        if let Some(session) = &self.session {
            fds.push(session.fd());
        }
        fds
    }

    fn source_ready(&mut self, window: &mut Window, _index: usize) -> bool {
        self.serve_copies(window);
        self.pump()
    }

    fn deadline(&self) -> Option<Instant> {
        FileView::deadline(self)
    }

    fn tick(&mut self, _window: &mut Window, now: Instant) -> bool {
        FileView::tick(self, now);
        true
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }

    fn text_input_area(&self) -> Option<bande_toolkit::Rect> {
        self.ui.text_input_area()
    }
}
