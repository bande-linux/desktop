use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Instant;

use accesskit::TreeUpdate;
use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, Saved, View, WindowId};
use bande_app_menu::Entry;
use bande_inbox::Inbox;
use bande_intents::{Owner, Refusal};
use bande_l10n::{Text, text, tr};
use bande_toolkit::ui::{Ui, WidgetId};
use bande_toolkit::{Appearance, Rect, Scene, Window, WindowEvent};
use bande_viewer::owner::{Desk, domain};
use bande_viewer::{
    FileView, InfoPanel, PageEdit, Request, Row, Saving, SidebarMode, WORKER_FLAG, Zoom,
    argument_path, document_rows, file_rows, info_ui, picture_rows,
};

static INFO: Info = Info {
    id: "org.bande.Viewer",
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Viewer"),
    keys: Keys::Standard,
    settings: None,
};

const PROGRAM: &str = "/usr/bin/bande-viewer";
const WINDOW_SIZE: (u32, u32) = (900, 680);
const INFO_SIZE: (u32, u32) = (380, 460);
const INFO_TAG: &str = "info";
const FILES_APP_ID: &str = "org.bande.Files";

const OPEN: &str = "open";
const SHOW_IN_FILES: &str = "show-in-files";
const PROPERTIES: &str = "properties";
const COPY: &str = "copy";
const SIDEBAR: &str = "sidebar";
const ACTUAL_SIZE: &str = "actual-size";
const ZOOM_TO_FIT: &str = "zoom-to-fit";
const ZOOM_IN: &str = "zoom-in";
const ZOOM_OUT: &str = "zoom-out";
const SLIDESHOW: &str = "slideshow";
const PLAY: &str = "play";
const ROTATE_LEFT: &str = "rotate-left";
const ROTATE_RIGHT: &str = "rotate-right";
const FLIP_HORIZONTAL: &str = "flip-horizontal";
const FLIP_VERTICAL: &str = "flip-vertical";
const SAVE_ROTATION: &str = "save-rotation";
const TRASH: &str = "trash";
const UNDO_TRASH: &str = "undo-trash";
const FIND: &str = "find";
const FIND_NEXT: &str = "find-next";
const FIND_PREVIOUS: &str = "find-previous";
const THUMBNAILS: &str = "thumbnails";
const CONTENTS: &str = "contents";
const NEXT: &str = "next";
const ROTATE_PAGE_LEFT: &str = "rotate-page-left";
const ROTATE_PAGE_RIGHT: &str = "rotate-page-right";
const MOVE_PAGE_UP: &str = "move-page-up";
const MOVE_PAGE_DOWN: &str = "move-page-down";
const DELETE_PAGE: &str = "delete-page";
const INSERT_PAGES: &str = "insert-pages";
const EXTRACT_PAGE: &str = "extract-page";
const UNDO_PAGES: &str = "undo-pages";
const PREVIOUS: &str = "previous";

enum Pane {
    Main(Box<FileView>),
    Info(Box<Ui>, WidgetId),
}

#[derive(Clone, Copy)]
enum PagesTo {
    Insert(usize),
    Extract(usize),
}

struct Viewer {
    chosen: Option<Inbox<PathBuf>>,
    copies: Option<Inbox<(WindowId, PathBuf)>>,
    pages_to: Option<Inbox<(WindowId, PathBuf, PagesTo, PathBuf)>>,
    info: Option<WindowId>,
}

impl Viewer {
    fn open_window(&mut self, cx: &mut Cx<Self>, paths: Vec<PathBuf>) -> Option<WindowId> {
        let title = paths
            .first()
            .map(|path| bande_viewer::file_name(path))
            .unwrap_or_else(|| tr!("Viewer"));
        let opened = cx
            .open(Kind::Main, &title, WINDOW_SIZE, |appearance| {
                Pane::Main(Box::new(FileView::new(appearance, paths)))
            })
            .inspect_err(|error| tracing::warn!("cannot open a window: {error}"))
            .ok();
        cx.refresh_menus();
        opened
    }

    fn open_paths(&mut self, cx: &mut Cx<Self>, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        let empty = cx.windows().find(
            |window| matches!(cx.view(*window), Some(Pane::Main(view)) if view.paths().is_empty()),
        );
        if let Some(window) = empty
            && let Some((shown, Pane::Main(view))) = cx.window(window)
        {
            view.add(paths);
            shown.request_redraw();
            return cx.raise(window, None);
        }
        self.open_window(cx, paths);
    }

    fn choose(&mut self, cx: &mut Cx<Self>) {
        let Some(session) = cx.session().cloned() else {
            return;
        };
        if self.chosen.is_none() {
            self.chosen = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot open the chooser: {error}"))
                .ok();
        }
        let Some(outbox) = self.chosen.as_ref().map(Inbox::outbox) else {
            return;
        };
        let title = tr!("Open");
        let filter = (
            tr!("Images and PDF documents"),
            [
                "image/png",
                "image/jpeg",
                "image/gif",
                "image/webp",
                "image/tiff",
                "image/bmp",
                "image/vnd.microsoft.icon",
                "image/heif",
                "image/avif",
                "image/jxl",
                "image/svg+xml",
                "application/pdf",
            ]
            .into_iter()
            .map(|mime| (1, mime.to_owned()))
            .collect(),
        );
        let spawned = std::thread::Builder::new()
            .name("open".to_owned())
            .spawn(
                move || match bande_app::choose_file(&session, &title, Some(filter)) {
                    Ok(Some(path)) => {
                        outbox.send(path);
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!("cannot choose a file: {error}"),
                },
            );
        if let Err(error) = spawned {
            tracing::warn!("cannot open the chooser: {error}");
        }
    }

    fn save_rotation(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let (saving, name) = match cx.view(window) {
            Some(Pane::Main(view)) => (view.rotation_saving(), view.copy_name()),
            _ => return,
        };
        match saving {
            Some(Saving::InPlace) => {
                if let Some((_, Pane::Main(view))) = cx.window(window) {
                    view.save_rotation();
                }
            }
            Some(Saving::Copy) => self.choose_copy(cx, window, name),
            None => {}
        }
    }

    fn choose_copy(&mut self, cx: &mut Cx<Self>, window: WindowId, name: String) {
        let Some(session) = cx.session().cloned() else {
            return;
        };
        if self.copies.is_none() {
            self.copies = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot open the chooser: {error}"))
                .ok();
        }
        let Some(outbox) = self.copies.as_ref().map(Inbox::outbox) else {
            return;
        };
        let title = tr!("Save Rotated Copy");
        let spawned = std::thread::Builder::new()
            .name("save".to_owned())
            .spawn(
                move || match bande_app::choose_save_file(&session, &title, &name) {
                    Ok(Some(path)) => {
                        outbox.send((window, path));
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!("cannot choose where to save: {error}"),
                },
            );
        if let Err(error) = spawned {
            tracing::warn!("cannot open the chooser: {error}");
        }
    }

    fn choose_pages(&mut self, cx: &mut Cx<Self>, window: WindowId, to: PagesTo) {
        let Some(session) = cx.session().cloned() else {
            return;
        };
        let (document, name) = match cx.view(window) {
            Some(Pane::Main(view)) => match view.path() {
                Some(path) => (path.to_path_buf(), view.page_copy_name()),
                None => return,
            },
            _ => return,
        };
        if self.pages_to.is_none() {
            self.pages_to = Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot open the chooser: {error}"))
                .ok();
        }
        let Some(outbox) = self.pages_to.as_ref().map(Inbox::outbox) else {
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("pages".to_owned())
            .spawn(move || {
                let chosen = match to {
                    PagesTo::Insert(_) => {
                        let filter = (
                            tr!("PDF documents"),
                            vec![(1, "application/pdf".to_owned())],
                        );
                        bande_app::choose_file(&session, &tr!("Insert Pages"), Some(filter))
                    }
                    PagesTo::Extract(_) => {
                        bande_app::choose_save_file(&session, &tr!("Save Page"), &name)
                    }
                };
                match chosen {
                    Ok(Some(path)) => {
                        outbox.send((window, document, to, path));
                    }
                    Ok(None) => {}
                    Err(error) => tracing::warn!("cannot choose a file: {error}"),
                }
            });
        if let Err(error) = spawned {
            tracing::warn!("cannot open the chooser: {error}");
        }
    }

    fn main_view(cx: &Cx<Self>) -> Option<&FileView> {
        match cx.view(Self::last_main(cx)?)? {
            Pane::Main(view) => Some(view),
            Pane::Info(..) => None,
        }
    }

    fn last_main(cx: &Cx<Self>) -> Option<WindowId> {
        let main = |window: &WindowId| matches!(cx.view(*window), Some(Pane::Main(_)));
        cx.focused()
            .filter(main)
            .or_else(|| cx.windows().filter(main).last())
    }

    fn info_sections(cx: &Cx<Self>) -> Vec<Vec<Row>> {
        let Some(view) = Self::main_view(cx) else {
            return Vec::new();
        };
        let mut sections = Vec::new();
        if let Some(path) = view.path() {
            sections.push(file_rows(path));
        }
        if let Some(picture) = view.picture() {
            sections.push(picture_rows(picture));
        }
        if let Some(opened) = view.document() {
            sections.push(document_rows(opened));
        }
        sections
    }

    fn show_info(&mut self, cx: &mut Cx<Self>) {
        let sections = Self::info_sections(cx);
        if let Some(window) = self.info.filter(|window| cx.view(*window).is_some()) {
            self.refresh_info(cx, sections);
            return cx.raise(window, None);
        }
        let opened = cx.open(
            Kind::Utility(INFO_TAG),
            &tr!("Properties"),
            INFO_SIZE,
            |appearance| {
                let (ui, panel) = info_ui(appearance, sections);
                Pane::Info(Box::new(ui), panel)
            },
        );
        match opened {
            Ok(window) => self.info = Some(window),
            Err(error) => tracing::warn!("cannot open the inspector: {error}"),
        }
    }

    fn refresh_info(&mut self, cx: &mut Cx<Self>, sections: Vec<Vec<Row>>) {
        let Some(window) = self.info else {
            return;
        };
        if let Some((shown, Pane::Info(ui, panel))) = cx.window(window) {
            ui.update_widget(*panel, |panel: &mut InfoPanel, _| {
                panel.set_sections(sections)
            });
            shown.request_redraw();
        }
    }

    fn print(cx: &mut Cx<Self>, window: WindowId) {
        let Some((_, Pane::Main(view))) = cx.window(window) else {
            return;
        };
        let Some(path) = view.path().map(Path::to_path_buf) else {
            return;
        };
        let title = view.title();
        let document = match view.is_document() {
            true => bande_app::Document::File(path),
            false => bande_app::image_document(path),
        };
        cx.print(&title, document);
    }

    fn show_in_files(cx: &mut Cx<Self>, window: WindowId) {
        let Some((shown, Pane::Main(view))) = cx.window(window) else {
            return;
        };
        let Some(path) = view.path().map(Path::to_path_buf) else {
            return;
        };
        bande_app::show_in_files(Some(shown), vec![path]);
    }

    fn reveal(
        &mut self,
        cx: &mut Cx<Self>,
        path: PathBuf,
        page: Option<usize>,
        text: Option<String>,
    ) -> bool {
        let showing = cx.windows().find(|window| {
            matches!(cx.view(*window), Some(Pane::Main(view)) if view.path() == Some(path.as_path()))
        });
        let Some(window) = showing.or_else(|| self.open_window(cx, vec![path.clone()])) else {
            return false;
        };
        if let Some((shown, Pane::Main(view))) = cx.window(window) {
            view.reveal(page, text);
            shown.request_redraw();
        }
        cx.raise(window, None);
        true
    }

    fn file_changed(cx: &mut Cx<Self>, path: &Path, except: Option<WindowId>) {
        let identity = match std::fs::metadata(path) {
            Ok(metadata) => (metadata.dev(), metadata.ino()),
            Err(error) => {
                tracing::warn!("cannot show {} again: {error}", path.display());
                return;
            }
        };
        let windows: Vec<WindowId> = cx
            .windows()
            .filter(|window| Some(*window) != except)
            .collect();
        for window in windows {
            if let Some((shown, Pane::Main(view))) = cx.window(window)
                && view
                    .path()
                    .and_then(|path| std::fs::metadata(path).ok())
                    .is_some_and(|metadata| (metadata.dev(), metadata.ino()) == identity)
            {
                view.reload();
                shown.request_redraw();
            }
        }
    }

    fn serve(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let requests = match cx.window(window) {
            Some((_, Pane::Main(view))) => view.take_requests(),
            _ => return,
        };
        for request in requests {
            match request {
                Request::ShowInfo => self.show_info(cx),
                Request::Changed if self.info.is_some() => {
                    let sections = Self::info_sections(cx);
                    self.refresh_info(cx, sections);
                }
                Request::Changed => {}
                Request::Open(paths) => self.open_paths(cx, paths),
                Request::Rewrote(path) => Self::file_changed(cx, &path, Some(window)),
            }
        }
        cx.refresh_menus();
    }
}

fn paths(arguments: &[String], directory: &Path) -> Vec<PathBuf> {
    arguments
        .iter()
        .filter(|argument| !argument.starts_with('-'))
        .map(|argument| argument_path(argument, directory))
        .collect()
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWindow {
    paths: Vec<PathBuf>,
    selected: Option<PathBuf>,
}

impl Program for Viewer {
    type View = Pane;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let mut viewer = Self {
            chosen: None,
            copies: None,
            pages_to: None,
            info: None,
        };
        if !arguments.is_empty() {
            let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
            viewer.open_window(cx, paths(&arguments, &directory));
        }
        Ok(viewer)
    }

    fn menus(&self, cx: &Cx<Self>) -> Menus {
        let view = Self::main_view(cx);
        let picture = view.is_some_and(FileView::has_picture);
        let document = view.is_some_and(FileView::is_document);
        let file = view.is_some_and(|view| view.path().is_some());
        let animated = view.is_some_and(FileView::is_animated);
        let copyable = view.is_some_and(FileView::can_copy);
        let contents = view.is_some_and(FileView::has_contents);
        let several = view.is_some_and(FileView::has_sidebar);
        let saving = view.and_then(FileView::rotation_saving);
        let page = view.and_then(FileView::editable_page);
        let pages = view.map_or(0, FileView::page_count);
        let pages_undo = view.is_some_and(FileView::can_undo_pages);
        let item = |key: Text, action: &str, shortcut: Option<&str>, enabled: bool| {
            let entry = Entry::item(&key.tr(), action).enabled(enabled);
            match shortcut {
                Some(shortcut) => entry.shortcut(shortcut),
                None => entry,
            }
        };
        let mut file_menu = vec![item(text!("Open…"), OPEN, Some("Ctrl+O"), true)];
        if cx.installed(FILES_APP_ID) {
            file_menu.push(item(text!("Show in Files"), SHOW_IN_FILES, None, file));
        }
        file_menu.extend([
            item(text!("Properties"), PROPERTIES, Some("Ctrl+I"), file),
            Entry::separator(),
            item(
                text!("Move to Trash"),
                TRASH,
                Some("Delete"),
                view.is_some_and(FileView::can_trash),
            ),
            Entry::separator(),
            bande_app_menu::print_item(file),
        ]);
        let trash_undo = view.is_some_and(FileView::can_undo_trash);
        let mut undos = Vec::new();
        if pages_undo {
            undos.push(item(
                text!("Undo Page Change"),
                UNDO_PAGES,
                Some("Ctrl+Z"),
                true,
            ));
        }
        if trash_undo {
            let shortcut = undos.is_empty().then_some("Ctrl+Z");
            undos.push(item(
                text!("Undo Move to Trash"),
                UNDO_TRASH,
                shortcut,
                true,
            ));
        }
        if undos.is_empty() {
            undos.push(item(
                text!("Undo Move to Trash"),
                UNDO_TRASH,
                Some("Ctrl+Z"),
                false,
            ));
        }
        let edit = [
            undos,
            vec![
                Entry::separator(),
                item(text!("Copy"), COPY, Some("Ctrl+C"), copyable),
                Entry::separator(),
                item(text!("Find"), FIND, Some("Ctrl+F"), document),
                item(text!("Find Next"), FIND_NEXT, Some("Ctrl+G"), document),
                item(
                    text!("Find Previous"),
                    FIND_PREVIOUS,
                    Some("Shift+Ctrl+G"),
                    document,
                ),
            ],
        ]
        .concat();
        let sidebar_key = match view.is_some_and(FileView::sidebar_shown) && several {
            true => text!("Hide Sidebar"),
            false => text!("Show Sidebar"),
        };
        let slideshow_key = match view.is_some_and(FileView::in_slideshow) {
            true => text!("Stop Slideshow"),
            false => text!("Slideshow"),
        };
        let mut view_menu = vec![item(sidebar_key, SIDEBAR, Some("F9"), several)];
        if document {
            view_menu.extend([
                item(text!("Thumbnails"), THUMBNAILS, None, several),
                item(text!("Table of Contents"), CONTENTS, None, contents),
            ]);
        }
        let zoomable = picture || document;
        let turnable = document || picture && view.is_some_and(FileView::can_turn);
        view_menu.extend([
            Entry::separator(),
            item(text!("Actual Size"), ACTUAL_SIZE, Some("Ctrl+0"), zoomable),
            item(text!("Zoom to Fit"), ZOOM_TO_FIT, None, zoomable),
            item(text!("Zoom In"), ZOOM_IN, Some("Ctrl+="), zoomable),
            item(text!("Zoom Out"), ZOOM_OUT, Some("Ctrl+-"), zoomable),
            Entry::separator(),
            item(text!("Play or Pause Animation"), PLAY, None, animated),
            item(slideshow_key, SLIDESHOW, Some("F5"), file && !document),
        ]);
        let go = vec![
            item(text!("Next"), NEXT, Some("Right"), file),
            item(text!("Previous"), PREVIOUS, Some("Left"), file),
        ];
        let mut tools = vec![
            item(
                text!("Rotate Left"),
                ROTATE_LEFT,
                Some("Shift+Ctrl+R"),
                turnable,
            ),
            item(
                text!("Rotate Right"),
                ROTATE_RIGHT,
                Some("Ctrl+R"),
                turnable,
            ),
            Entry::separator(),
            item(
                text!("Flip Horizontal"),
                FLIP_HORIZONTAL,
                None,
                turnable && picture,
            ),
            item(
                text!("Flip Vertical"),
                FLIP_VERTICAL,
                None,
                turnable && picture,
            ),
            Entry::separator(),
            match saving {
                Some(Saving::Copy) => item(
                    text!("Save Rotated Copy…"),
                    SAVE_ROTATION,
                    Some("Ctrl+S"),
                    true,
                ),
                _ => item(
                    text!("Save Rotation"),
                    SAVE_ROTATION,
                    Some("Ctrl+S"),
                    saving.is_some(),
                ),
            },
        ];
        if document {
            let at = |wanted: bool| page.is_some() && wanted;
            tools.extend([
                Entry::separator(),
                item(text!("Rotate Page Left"), ROTATE_PAGE_LEFT, None, at(true)),
                item(
                    text!("Rotate Page Right"),
                    ROTATE_PAGE_RIGHT,
                    None,
                    at(true),
                ),
                item(
                    text!("Move Page Up"),
                    MOVE_PAGE_UP,
                    Some("Alt+Up"),
                    at(page.is_some_and(|page| page > 0)),
                ),
                item(
                    text!("Move Page Down"),
                    MOVE_PAGE_DOWN,
                    Some("Alt+Down"),
                    at(page.is_some_and(|page| page + 1 < pages)),
                ),
                item(text!("Delete Page"), DELETE_PAGE, None, at(pages > 1)),
                Entry::separator(),
                item(
                    text!("Insert Pages from File…"),
                    INSERT_PAGES,
                    None,
                    at(true),
                ),
                item(
                    text!("Save Page as New Document…"),
                    EXTRACT_PAGE,
                    None,
                    at(true),
                ),
            ]);
        }
        Menus {
            menus: vec![
                Entry::submenu(&tr!("File"), file_menu),
                Entry::submenu(&tr!("Edit"), edit),
                Entry::submenu(&tr!("View"), view_menu),
                Entry::submenu(&tr!("Go"), go),
                Entry::submenu(&tr!("Tools"), tools),
            ],
            window: Vec::new(),
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, window: Option<WindowId>, command: &str) {
        match command {
            OPEN => return self.choose(cx),
            PROPERTIES => return self.show_info(cx),
            _ => {}
        }
        let Some(window) = window
            .filter(|window| matches!(cx.view(*window), Some(Pane::Main(_))))
            .or_else(|| Self::last_main(cx))
        else {
            return;
        };
        if command == SHOW_IN_FILES {
            return Self::show_in_files(cx, window);
        }
        if command == bande_app_menu::PRINT {
            return Self::print(cx, window);
        }
        let page = match cx.view(window) {
            Some(Pane::Main(view)) => view.editable_page(),
            _ => None,
        };
        let page_edit = page.and_then(|at| match command {
            ROTATE_PAGE_LEFT => Some(PageEdit::Rotate {
                at,
                clockwise: false,
            }),
            ROTATE_PAGE_RIGHT => Some(PageEdit::Rotate {
                at,
                clockwise: true,
            }),
            MOVE_PAGE_UP => Some(PageEdit::Move { at, earlier: true }),
            MOVE_PAGE_DOWN => Some(PageEdit::Move { at, earlier: false }),
            DELETE_PAGE => Some(PageEdit::Remove { at }),
            _ => None,
        });
        match (command, page) {
            (INSERT_PAGES, Some(at)) => return self.choose_pages(cx, window, PagesTo::Insert(at)),
            (EXTRACT_PAGE, Some(at)) => return self.choose_pages(cx, window, PagesTo::Extract(at)),
            _ => {}
        }
        if let Some(edit) = page_edit
            && let Some((shown, Pane::Main(view))) = cx.window(window)
        {
            view.edit_pages(edit);
            shown.request_redraw();
            return self.serve(cx, window);
        }
        if command == SAVE_ROTATION {
            self.save_rotation(cx, window);
            return self.serve(cx, window);
        }
        if let Some((shown, Pane::Main(view))) = cx.window(window) {
            match command {
                COPY => view.copy(Some(shown)),
                FIND => view.focus_search(),
                FIND_NEXT => view.find_next(true),
                FIND_PREVIOUS => view.find_next(false),
                THUMBNAILS => view.show_sidebar(SidebarMode::Thumbnails),
                CONTENTS => view.show_sidebar(SidebarMode::Contents),
                SIDEBAR => view.toggle_sidebar(),
                ACTUAL_SIZE => view.set_zoom(Zoom::Scale(1.0)),
                ZOOM_TO_FIT => view.set_zoom(Zoom::Fit),
                ZOOM_IN => view.zoom_by(1.0),
                ZOOM_OUT => view.zoom_by(-1.0),
                SLIDESHOW => view.toggle_slideshow(),
                PLAY => view.toggle_playing(),
                ROTATE_LEFT => view.rotate(false),
                ROTATE_RIGHT => view.rotate(true),
                FLIP_HORIZONTAL => view.flip(false),
                FLIP_VERTICAL => view.flip(true),
                TRASH => view.move_to_trash(),
                UNDO_TRASH => view.undo_trash(),
                UNDO_PAGES => view.undo_pages(),
                NEXT => view.go(true),
                PREVIOUS => view.go(false),
                _ => return,
            }
            shown.request_redraw();
        }
        self.serve(cx, window);
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, directory: &Path) {
        self.open_paths(cx, paths(&arguments, directory));
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        self.open_window(cx, Vec::new());
    }

    fn save_window(&self, cx: &Cx<Self>, window: WindowId) -> Option<Saved> {
        let Pane::Main(view) = cx.view(window)? else {
            return None;
        };
        Saved::of(&SavedWindow {
            paths: view.paths().to_vec(),
            selected: view.path().map(Path::to_path_buf),
        })
    }

    fn restore_window(&mut self, cx: &mut Cx<Self>, saved: Saved) {
        let Some(mut window) = saved.read::<SavedWindow>() else {
            return;
        };
        window
            .paths
            .retain(|path| bande_volumes::on_connected_volume(path) || path.exists());
        if window.paths.is_empty() {
            return;
        }
        let selected = window
            .paths
            .iter()
            .position(|path| Some(path) == window.selected.as_ref());
        let opened = self.open_window(cx, window.paths);
        if let Some(selected) = selected
            && let Some(opened) = opened
            && let Some((_, Pane::Main(view))) = cx.window(opened)
        {
            view.select(selected);
        }
    }

    fn window_closed(&mut self, _cx: &mut Cx<Self>, window: WindowId, _view: Pane) {
        if self.info == Some(window) {
            self.info = None;
        }
    }

    fn changed(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        self.serve(cx, window);
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        let desk = Arc::new(OpenWindows(main_loop.clone()));
        Some(Owner::new(INFO.id, PROGRAM).with(domain(desk)))
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        let chosen = self.chosen.iter().map(Inbox::fd);
        chosen
            .chain(self.copies.iter().map(Inbox::fd))
            .chain(self.pages_to.iter().map(Inbox::fd))
            .collect()
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, _index: usize) {
        let chosen = self.chosen.as_mut().map(Inbox::drain).unwrap_or_default();
        self.open_paths(cx, chosen);
        let copies = self.copies.as_mut().map(Inbox::drain).unwrap_or_default();
        for (window, path) in copies {
            if let Some((shown, Pane::Main(view))) = cx.window(window) {
                view.save_copy(path);
                shown.request_redraw();
            }
        }
        let pages_to = self.pages_to.as_mut().map(Inbox::drain).unwrap_or_default();
        for (window, document, to, path) in pages_to {
            let Some((shown, Pane::Main(view))) = cx.window(window) else {
                continue;
            };
            if view.path() != Some(document.as_path()) {
                tracing::debug!(
                    "not changing pages: the window shows {} no longer",
                    document.display()
                );
                continue;
            }
            let edit = match to {
                PagesTo::Insert(at) => PageEdit::Insert { at, from: path },
                PagesTo::Extract(at) => PageEdit::Extract { at, to: path },
            };
            match view.editable_page() {
                Some(_) => view.edit_pages(edit),
                None if view.changing_pages() => view.pages_still_changing(),
                None => tracing::debug!(
                    "not changing pages: {} is not open any more",
                    document.display()
                ),
            }
            shown.request_redraw();
            self.serve(cx, window);
        }
    }
}

impl View for Pane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        match self {
            Self::Main(view) => view.scene(window),
            Self::Info(ui, _) => View::scene(ui.as_mut(), window),
        }
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        match self {
            Self::Main(view) => view.event(window, event),
            Self::Info(ui, _) => View::event(ui.as_mut(), window, event),
        }
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        match self {
            Self::Main(view) => view.set_appearance(appearance),
            Self::Info(ui, _) => ui.set_appearance(appearance),
        }
    }

    fn set_active(&mut self, active: bool) {
        match self {
            Self::Main(view) => view.set_active(active),
            Self::Info(ui, _) => View::set_active(ui.as_mut(), active),
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        match self {
            Self::Main(view) => view.sources(),
            Self::Info(..) => Vec::new(),
        }
    }

    fn source_ready(&mut self, window: &mut Window, index: usize) -> bool {
        match self {
            Self::Main(view) => view.source_ready(window, index),
            Self::Info(..) => false,
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Main(view) => View::deadline(view.as_ref()),
            Self::Info(ui, _) => ui.deadline(),
        }
    }

    fn tick(&mut self, window: &mut Window, now: Instant) -> bool {
        match self {
            Self::Main(view) => View::tick(view.as_mut(), window, now),
            Self::Info(..) => true,
        }
    }

    fn animating(&self) -> bool {
        match self {
            Self::Main(view) => view.animating(),
            Self::Info(ui, _) => ui.is_animating(),
        }
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        match self {
            Self::Main(view) => view.accessibility(),
            Self::Info(ui, _) => Some(ui.accessibility()),
        }
    }

    fn text_input_area(&self) -> Option<Rect> {
        match self {
            Self::Main(view) => view.text_input_area(),
            Self::Info(ui, _) => ui.text_input_area(),
        }
    }
}

struct OpenWindows(MainLoop<Viewer>);

impl Desk for OpenWindows {
    fn show(
        &self,
        path: PathBuf,
        page: Option<usize>,
        text: Option<String>,
    ) -> Result<(), Refusal> {
        let shown = self
            .0
            .run_started(move |viewer, cx| viewer.reveal(cx, path, page, text))?;
        match shown {
            Some(true) => Ok(()),
            Some(false) => Err(Refusal::failed(tr!("The document could not be shown"))),
            None => Err(Refusal::unavailable(tr!("Viewer is closing. Try again."))),
        }
    }

    fn changed(&self, path: PathBuf) {
        if let Err(refusal) = self
            .0
            .run(move |_, cx| Viewer::file_changed(cx, &path, None))
        {
            tracing::warn!("cannot show the changed document again: {refusal}");
        }
    }
}

fn main() -> ExitCode {
    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    if let [flag, path] = arguments.as_slice()
        && flag == WORKER_FLAG
    {
        return bande_viewer::run_pdf_worker(Path::new(path));
    }
    let words: Vec<String> = arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    if let Some(code) = bande_thumbnails::serve_worker(&words, &|_, _| None) {
        return code;
    }
    if let Some(code) = bande_content::serve_worker(&words) {
        return code;
    }
    bande_app::run::<Viewer>(&INFO)
}
