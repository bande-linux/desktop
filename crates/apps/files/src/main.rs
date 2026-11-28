mod menu_bar;

use std::cell::{Cell, RefCell};
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use accesskit::TreeUpdate;
use bande_app::{
    Cx, Detached, Info, Keys, Kind, Menus, Program, Saved, Settings, TabCarry, TabDrop,
    TabDropTarget, TabHost, View, WindowId,
};
use bande_app_settings::{SettingsWatch, SettingsWindow, Stored, settings_folder};
use bande_backup::client::{Browsing, CannotBrowse, open_browser};
use bande_files::{
    BookmarkEdit, Browser, CarriedTab, Discovery, FilesSettings, FilesView, Location, Request, Row,
    SETTINGS_SIZE, SIDEBAR_FILE, SIDEBAR_WIDTH, SavedTab, ServerAnswer, ServerRequest, ServersSeen,
    Show, ShowRequest, SidebarEdit, TOOLBAR_HEIGHT, ViewMemory, hidden_places, list_columns_file,
    recent_folders_file, rows, serve_file_manager, settings_view, sidebar_file, status_bar_file,
    views_file, volumes_hidden, with_bookmarks, with_place_shown, without_bookmark,
};
use bande_fs::{History, Running, Trash};
use bande_glance::{Action, GlanceLink, Panel, remembered_size, serve_worker};
use bande_inbox::{Inbox, Outbox};
use bande_l10n::tr;
use bande_search::{add_recently_used, recently_used_path, usage_path};
use bande_thumbnails::Thumbnails;
use bande_toolkit::ui::{Event, frame_time};
use bande_toolkit::{
    Appearance, Color, DragAction, DragEvent, FrameRegions, MenuPlacement, Point, Rect, Scene,
    TextSystem, Transfer, Window, WindowEvent,
};
use bande_volumes::{
    EjectFailure, MOUNTS_INTERFACE, MOUNTS_PATH, MOUNTS_SERVICE, eject, follow_mounts, media_roots,
};
use bande_xdg::Saver;
use bande_xdg::{
    Apps, TERMINAL, UserDir, config_dirs, config_home, data_dirs, file_uri, launch_with,
    launch_with_arguments, path_from_file_uri, read_user_dirs, replace_file, spawn_detached,
    user_dir,
};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, MessageIterator};
use zbus::{MatchRule, message};

const APP_ID: &str = "org.bande.Files";
const WINDOW_SIZE: (u32, u32) = (1040, 620);
const GLANCE: &str = "glance";

static INFO: Info = Info {
    id: APP_ID,
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Files"),
    keys: Keys::Standard,
    settings: Some(Settings {
        title: || tr!("Files Settings"),
        size: SETTINGS_SIZE,
        view: settings_window,
    }),
};

fn settings_window(appearance: Appearance) -> Box<dyn View> {
    Box::new(SettingsWindow::<FilesSettings>::new(
        appearance,
        settings_folder(),
        settings_view,
    ))
}

struct BrowserPane {
    view: FilesView,
    title: String,
    carrying: Rc<Cell<bool>>,
    drop_target: TabDropTarget,
}

impl BrowserPane {
    fn tabs_changed(&mut self, window: &mut Window) {
        let title = self.view.title();
        if title != self.title {
            window.set_title(&title);
            self.title = title;
        }
        window.set_cursor(self.view.cursor());
        window.request_redraw();
    }

    fn drag(&mut self, window: &mut Window, drag: DragEvent) {
        if self.carrying.get() {
            let band = Some(self.view.tab_drop_height());
            if let Some(drop) = self.drop_target.event(window, band, drag) {
                self.view.tab_dropped(drop);
            }
            return;
        }
        match drag {
            DragEvent::Entered { position, uris, .. } => {
                let action = self.view.drag_entered(position, &uris);
                window.accept_drag(action);
            }
            DragEvent::Moved(position) => {
                let action = self.view.drag_moved(position);
                window.accept_drag(action);
            }
            DragEvent::Left => self.view.drag_left(),
            DragEvent::Dropped {
                position,
                transfer,
                action,
            } => {
                self.view.dropped(position, &transfer.uris, action);
            }
            DragEvent::Finished(_) => self.view.drag_finished(),
        }
    }
}

enum Pane {
    Browser(Box<BrowserPane>),
    Glance(Box<GlancePane>),
}

impl Pane {
    fn browser(&self) -> Option<&BrowserPane> {
        match self {
            Self::Browser(pane) => Some(pane),
            Self::Glance(_) => None,
        }
    }

    fn inner(&mut self) -> &mut dyn View {
        match self {
            Self::Browser(pane) => pane.as_mut(),
            Self::Glance(pane) => pane.as_mut(),
        }
    }

    fn shared(&self) -> &dyn View {
        match self {
            Self::Browser(pane) => pane.as_ref(),
            Self::Glance(pane) => pane.as_ref(),
        }
    }
}

fn browser(cx: &mut Cx<Files>, id: WindowId) -> Option<(&mut Window, &mut BrowserPane)> {
    match cx.window(id)? {
        (window, Pane::Browser(pane)) => Some((window, pane)),
        (_, Pane::Glance(_)) => None,
    }
}

impl TabHost for Pane {
    type Tab = CarriedTab;

    fn release_tab(&mut self, window: &mut Window, id: u64) -> Option<CarriedTab> {
        let Self::Browser(pane) = self else {
            return None;
        };
        let tab = pane.view.release_tab(id);
        pane.tabs_changed(window);
        tab
    }

    fn adopt_tab(&mut self, window: &mut Window, tab: CarriedTab, index: usize) {
        if let Self::Browser(pane) = self {
            pane.view.adopt_tab(tab, index);
            pane.tabs_changed(window);
        }
    }

    fn slide_tab_to(&mut self, window: &mut Window, id: u64, x: f32) {
        if let Self::Browser(pane) = self {
            pane.view.slide_tab_to(id, x);
            window.request_redraw();
        }
    }

    fn insertion_index(&self, x: f32) -> usize {
        self.browser()
            .map_or(0, |pane| pane.view.tab_layout().insertion_index(x))
    }

    fn grab_point(&self, grab: Point) -> Point {
        self.browser()
            .map_or(grab, |pane| pane.view.tab_grab_point(grab))
    }
}

impl View for Pane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        self.inner().scene(window)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        self.inner().event(window, event)
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.inner().set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.inner().set_active(active);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.shared().sources()
    }

    fn source_ready(&mut self, window: &mut Window, index: usize) -> bool {
        self.inner().source_ready(window, index)
    }

    fn deadline(&self) -> Option<Instant> {
        self.shared().deadline()
    }

    fn tick(&mut self, window: &mut Window, now: Instant) -> bool {
        self.inner().tick(window, now)
    }

    fn animating(&self) -> bool {
        self.shared().animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        self.shared().accessibility()
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.shared().text_input_area()
    }
}

struct GlancePane {
    panel: Panel,
}

impl GlancePane {
    fn act(&mut self, window: &mut Window) {
        for action in self.panel.take_actions() {
            let done = match action {
                Action::Open { app, path } => {
                    let token = window.activation_token(app.app_id()).ok();
                    launch_with(&app, &[path], token.as_deref()).map_err(|error| error.to_string())
                }
                Action::Copy(path) => {
                    self.panel.link().borrow_mut().copy(path);
                    Ok(())
                }
                Action::Move => window.start_move().map_err(|error| error.to_string()),
                Action::Resize(edge) => {
                    window.start_resize(edge).map_err(|error| error.to_string())
                }
                Action::FullScreen(on) if window.toplevel_state().fullscreen != on => window
                    .toggle_full_screen()
                    .map_err(|error| error.to_string()),
                Action::FullScreen(_) => Ok(()),
            };
            if let Err(error) = done {
                tracing::warn!("Glance cannot do that: {error}");
            }
        }
    }
}

impl View for GlancePane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let now = frame_time().presentation;
        let (width, height) = window.size();
        let bounds = Rect::new(0.0, 0.0, width as f32, height as f32);
        let items = match self.panel.paint(bounds, window.scale() as f32, now) {
            Some(items) => items,
            None => {
                window.request_close();
                Vec::new()
            }
        };
        Scene {
            width,
            height,
            background: Color::TRANSPARENT,
            items,
        }
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        let now = frame_time().on_screen();
        let handled = match event {
            WindowEvent::Input(input) => {
                if let Event::PointerMove(pointer) | Event::PointerEnter(pointer) = &input
                    && let Some(cursor) = self.panel.cursor(pointer.position)
                {
                    window.set_cursor(cursor);
                }
                self.panel.handle(&input, now)
            }
            WindowEvent::Accessibility(request) => self.panel.perform(&request, now),
            _ => false,
        };
        self.act(window);
        handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.panel.set_appearance(appearance);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.panel.sources()
    }

    fn source_ready(&mut self, window: &mut Window, index: usize) -> bool {
        self.panel.source_ready(window, index)
    }

    fn deadline(&self) -> Option<Instant> {
        self.panel.deadline()
    }

    fn tick(&mut self, window: &mut Window, now: Instant) -> bool {
        let ticked = self.panel.tick(now);
        self.act(window);
        ticked
    }

    fn animating(&self) -> bool {
        self.panel.animating(frame_time().presentation)
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        self.panel.accessibility()
    }
}

impl View for BrowserPane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let full_screen = window.header_height() == 0;
        window.set_frame_regions(frame_regions(full_screen));
        self.view.set_full_screen(full_screen);
        let (width, height) = window.size();
        let scene = self.view.scene(width, height);
        window.set_header(self.view.header());
        scene
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        self.view
            .set_clipboard_has_files(window.clipboard_has_uris());
        match event {
            WindowEvent::Input(input) => self.view.handle(&input),
            WindowEvent::Accessibility(request) => self.view.perform(&request),
            WindowEvent::Pasted(text) => self.view.pasted(&text),
            WindowEvent::PastedTransfer(transfer) => {
                self.view
                    .pasted_files(&transfer.uris, &transfer.text, transfer.cut)
            }
            WindowEvent::MenuAction(action) => self.view.menu_action(&action),
            WindowEvent::Drag(drag) => {
                self.drag(window, drag);
                true
            }
            WindowEvent::MenuClosed => {
                self.view.menu_closed();
                false
            }
            _ => false,
        }
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.view.set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.view.set_window_active(active);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.view.fds()
    }

    fn source_ready(&mut self, _window: &mut Window, index: usize) -> bool {
        self.view.source_ready(index)
    }

    fn deadline(&self) -> Option<Instant> {
        self.view.deadline()
    }

    fn tick(&mut self, window: &mut Window, now: Instant) -> bool {
        let ticked = self.view.tick(now);
        if let Some(action) = self.view.auto_scroll(now) {
            window.accept_drag(action);
        }
        ticked
    }

    fn animating(&self) -> bool {
        self.view.animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.view.accessibility())
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.view.text_input_area()
    }
}

enum Leaving {
    Quit,
    Close(WindowId),
}

fn browser_windows(cx: &mut Cx<Files>) -> Vec<WindowId> {
    let windows = cx.windows().collect::<Vec<_>>();
    windows
        .into_iter()
        .filter(|window| browser(cx, *window).is_some())
        .collect()
}

struct Files {
    leaving: Option<Leaving>,
    home: PathBuf,
    settings: FilesSettings,
    saver: Option<Saver>,
    settings_watch: Option<SettingsWatch>,
    sidebar_watch: Option<SettingsWatch>,
    excluded: Option<Inbox<Vec<PathBuf>>>,
    search_excluded: Vec<PathBuf>,
    shows: Option<Inbox<ShowRequest>>,
    ejects: Option<Inbox<EjectFailure>>,
    backups: Option<Inbox<Result<Browsing, CannotBrowse>>>,
    servers: Option<Inbox<ServerAnswer>>,
    mounts: Option<Inbox<()>>,
    nearby_inbox: Option<Inbox<ServersSeen>>,
    nearby: ServersSeen,
    network_watch: Option<mpsc::Sender<NetworkWatch>>,
    watching_network: bool,
    recent_folders: Vec<PathBuf>,
    history: Rc<RefCell<History>>,
    trash: Trash,
    glance: GlanceLink,
    panel: Option<WindowId>,
    carrying: Rc<Cell<bool>>,
    carry: TabCarry,
}

fn bookmarks_file() -> Option<PathBuf> {
    config_home().map(|config| config.join("gtk-3.0/bookmarks"))
}

fn read(path: Option<PathBuf>) -> Option<String> {
    path.and_then(|path| std::fs::read_to_string(path).ok())
}

struct Sidebar {
    rows: Vec<Row>,
    hidden: Vec<Location>,
    volumes_shown: bool,
}

fn sidebar(home: &Path) -> Sidebar {
    let layout = read(sidebar_file());
    let rows = rows(
        home,
        read_user_dirs().as_deref(),
        read(bookmarks_file()).as_deref(),
        layout.as_deref(),
    );
    Sidebar {
        rows,
        hidden: hidden_places(layout.as_deref()),
        volumes_shown: !volumes_hidden(layout.as_deref()),
    }
}

fn edit_bookmarks(edit: &BookmarkEdit) -> std::io::Result<()> {
    let file = bookmarks_file().ok_or(std::io::ErrorKind::NotFound)?;
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let edited = match edit {
        BookmarkEdit::Add(folders) => with_bookmarks(&text, folders, None),
        BookmarkEdit::Remove(folder) => without_bookmark(&text, folder),
        BookmarkEdit::Move { folder, before } => {
            with_bookmarks(&text, std::slice::from_ref(folder), before.as_deref())
        }
    };
    replace_file(&file, &edited)
}

fn edit_sidebar(edit: &SidebarEdit) -> std::io::Result<()> {
    if let Some(bookmarks) = &edit.bookmarks {
        edit_bookmarks(bookmarks)?;
    }
    let file = sidebar_file().ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    match &edit.layout {
        Some(layout) => {
            let volumes_shown = !volumes_hidden(read(Some(file.clone())).as_deref());
            replace_file(&file, with_place_shown(layout, None, volumes_shown))
        }
        None => match std::fs::remove_file(&file) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        },
    }
}

impl Files {
    fn store(&mut self, settings: FilesSettings) {
        if let Some(saver) = &self.saver {
            saver.save(settings.to_text());
        }
        self.settings = settings;
    }

    fn follow_settings(&mut self, cx: &mut Cx<Self>) {
        if let Some(watch) = &mut self.settings_watch {
            watch.drain();
        }
        if self.saver.as_ref().is_some_and(Saver::busy) {
            return;
        }
        let Some(folder) = settings_folder() else {
            return;
        };
        let settings = FilesSettings::load(&folder);
        if settings == self.settings {
            return;
        }
        if settings.purge_trash && !self.settings.purge_trash {
            purge_trash(self.trash.clone());
        }
        self.settings = settings;
        for id in cx.windows().collect::<Vec<_>>() {
            if let Some((window, pane)) = browser(cx, id) {
                pane.view.apply_settings(&self.settings);
                window.request_redraw();
            }
            self.changed(cx, id);
        }
    }

    fn follow_excluded(&mut self, cx: &mut Cx<Self>) {
        let Some(latest) = self.excluded.as_mut().and_then(|inbox| inbox.drain().pop()) else {
            return;
        };
        self.search_excluded = latest;
        for id in cx.windows().collect::<Vec<_>>() {
            if let Some((window, pane)) = browser(cx, id) {
                pane.view.set_search_excluded(self.search_excluded.clone());
                window.request_redraw();
            }
            self.changed(cx, id);
        }
    }

    fn wait_for_show(&mut self, cx: &mut Cx<Self>) {
        let Some(inbox) = &self.shows else {
            return;
        };
        let fd = inbox.fd();
        let mut fds = [PollFd::new(&fd, PollFlags::IN)];
        let timeout = Timespec {
            tv_sec: SERVICE_WAIT.as_secs() as i64,
            tv_nsec: 0,
        };
        if poll(&mut fds, Some(&timeout)).is_ok_and(|ready| ready > 0) {
            self.follow_shows(cx);
        }
    }

    fn remember_recent_folders(&self) {
        let text: String = self
            .recent_folders
            .iter()
            .map(|folder| format!("{}\n", folder.display()))
            .collect();
        let remembered = recent_folders_file()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
            .and_then(|file| replace_file(&file, &text));
        if let Err(error) = remembered {
            tracing::warn!("cannot remember the recent folders: {error}");
        }
    }

    fn visited(&mut self, folder: PathBuf) {
        if folder.as_os_str().as_encoded_bytes().contains(&b'\n') {
            return;
        }
        self.recent_folders.retain(|known| *known != folder);
        self.recent_folders.insert(0, folder);
        self.recent_folders.truncate(RECENT_FOLDERS);
    }

    fn eject(&self, volume: PathBuf, force: bool) {
        let failures = self.ejects.as_ref().map(Inbox::outbox);
        eject(vec![volume], force, move |failure| {
            if let Some(failures) = &failures {
                failures.send(failure);
            }
        });
    }

    fn ask_server(&self, token: u64, request: ServerRequest) {
        let answers = self.servers.as_ref().map(Inbox::outbox);
        let work = move || {
            let reply = Connection::session().and_then(|session| {
                session
                    .call_method(
                        Some(MOUNTS_SERVICE),
                        MOUNTS_PATH,
                        Some(MOUNTS_INTERFACE),
                        "Connect",
                        &(
                            &request.url,
                            &request.user,
                            &request.password,
                            request.remember,
                            request.reconnect,
                            &request.trusted_key,
                        ),
                    )?
                    .body()
                    .deserialize::<(String, Vec<String>)>()
            });
            let (status, details) = reply.unwrap_or_else(|error| {
                tracing::warn!("cannot connect to the server: {error}");
                ("failed".to_owned(), vec![error.to_string()])
            });
            if let Some(answers) = answers {
                answers.send(ServerAnswer {
                    token,
                    request,
                    status,
                    details,
                });
            }
        };
        if let Err(error) = std::thread::Builder::new()
            .name("connect".to_owned())
            .spawn(work)
        {
            tracing::warn!("cannot start connecting: {error}");
        }
    }

    fn install_server_tools(&self, token: u64, request: ServerRequest, packages: Vec<String>) {
        let answers = self.servers.as_ref().map(Inbox::outbox);
        let work = move || {
            let installed = Connection::session().and_then(|session| {
                session.call_method(
                    Some(MOUNTS_SERVICE),
                    MOUNTS_PATH,
                    Some(MOUNTS_INTERFACE),
                    "Install",
                    &(&packages,),
                )
            });
            let (status, details) = match installed {
                Ok(_) => ("installed".to_owned(), Vec::new()),
                Err(error) => ("failed".to_owned(), vec![error.to_string()]),
            };
            if let Some(answers) = answers {
                answers.send(ServerAnswer {
                    token,
                    request,
                    status,
                    details,
                });
            }
        };
        if let Err(error) = std::thread::Builder::new()
            .name("install".to_owned())
            .spawn(work)
        {
            tracing::warn!("cannot start installing: {error}");
        }
    }

    fn follow_servers(&mut self, cx: &mut Cx<Self>) {
        let answers = self.servers.as_mut().map(Inbox::drain).unwrap_or_default();
        let shown = cx.focused().or_else(|| cx.windows().next());
        for answer in answers {
            if answer.status == "installed" {
                self.ask_server(answer.token, answer.request);
                continue;
            }
            if let Some((window, pane)) = shown.and_then(|id| browser(cx, id)) {
                pane.view.server_answered(answer);
                window.request_redraw();
            }
        }
    }

    fn follow_mounts(&mut self, cx: &mut Cx<Self>) {
        if let Some(mounts) = self.mounts.as_mut() {
            mounts.drain();
        }
        let windows: Vec<_> = cx.windows().collect();
        for id in windows {
            if let Some((window, pane)) = browser(cx, id) {
                pane.view.refresh_volumes();
                window.request_redraw();
            }
        }
    }

    fn follow_nearby(&mut self, cx: &mut Cx<Self>) {
        let Some(list) = self
            .nearby_inbox
            .as_mut()
            .map(Inbox::drain)
            .and_then(|mut lists| lists.pop())
        else {
            return;
        };
        self.nearby.clone_from(&list);
        let windows: Vec<_> = cx.windows().collect();
        for id in windows {
            if let Some((window, pane)) = browser(cx, id) {
                pane.view.set_nearby(list.clone());
                window.request_redraw();
            }
        }
    }

    fn watch_network(&mut self, cx: &mut Cx<Self>) {
        let wanted = browser_windows(cx)
            .into_iter()
            .any(|id| browser(cx, id).is_some_and(|(_, pane)| pane.view.browser().shows_network()));
        if wanted == self.watching_network {
            return;
        }
        self.watching_network = wanted;
        if let Some(watch) = &self.network_watch
            && watch.send(NetworkWatch::Wanted(wanted)).is_err()
        {
            tracing::warn!("cannot look for servers on the network");
        }
    }

    fn open_backups(&self) {
        let Some(outbox) = self.backups.as_ref().map(Inbox::outbox) else {
            return;
        };
        let opening = std::thread::Builder::new()
            .name("backups".to_owned())
            .spawn(move || {
                outbox.send(open_browser());
            });
        if let Err(error) = opening {
            tracing::warn!("cannot open the backups: {error}");
        }
    }

    fn follow_backups(&mut self, cx: &mut Cx<Self>) {
        let outcomes = self.backups.as_mut().map(Inbox::drain).unwrap_or_default();
        let shown = cx.focused().or_else(|| cx.windows().next());
        for outcome in outcomes {
            if let Some((window, pane)) = shown.and_then(|id| browser(cx, id)) {
                pane.view.backups_opened(outcome);
                window.request_redraw();
            }
        }
    }

    fn follow_ejects(&mut self, cx: &mut Cx<Self>) {
        let failures = self.ejects.as_mut().map(Inbox::drain).unwrap_or_default();
        let shown = cx.focused().or_else(|| cx.windows().next());
        for failure in failures {
            if let Some((window, pane)) = shown.and_then(|id| browser(cx, id)) {
                pane.view.present_eject_failure(failure);
                window.request_redraw();
            }
        }
    }

    fn follow_shows(&mut self, cx: &mut Cx<Self>) {
        let requests = self.shows.as_mut().map(Inbox::drain).unwrap_or_default();
        for request in requests {
            let mut opened = None;
            for arguments in show_arguments(&request) {
                match self.open_window(cx, &arguments, None) {
                    Ok(window) => opened = Some(window),
                    Err(error) => tracing::warn!("cannot open a window: {error}"),
                }
            }
            if let Some(window) = opened {
                cx.raise(window, request.token);
            }
        }
    }

    fn load_sidebars(&mut self, cx: &mut Cx<Self>) {
        if let Some(watch) = &mut self.sidebar_watch {
            watch.drain();
        }
        let sidebar = sidebar(&self.home);
        for id in cx.windows().collect::<Vec<_>>() {
            if let Some((window, pane)) = browser(cx, id) {
                pane.view.set_sidebar(sidebar.rows.clone());
                pane.view
                    .set_hidden_places(sidebar.hidden.clone(), sidebar.volumes_shown);
                window.request_redraw();
            }
        }
    }

    fn open_window(
        &self,
        cx: &mut Cx<Self>,
        arguments: &[String],
        directory: Option<&Path>,
    ) -> Result<WindowId, bande_app::Error> {
        let info = arguments.first().is_some_and(|flag| flag == INFO_FLAG);
        let select = info || arguments.first().is_some_and(|flag| flag == SELECT_FLAG);
        let user_dirs = read_user_dirs();
        let mut targets = arguments
            .iter()
            .skip(usize::from(select))
            .filter(|argument| *argument != NEW_WINDOW_FLAG)
            .map(String::as_str);
        let location = start_location(
            targets.next(),
            self.settings.new_window.location(
                &self.home,
                user_dirs.as_deref(),
                self.recent_folders.first().map(PathBuf::as_path),
                self.settings.new_window_folder.as_deref(),
            ),
            directory,
        );
        let reveal = match &location {
            Location::Folder(path) if select || !bande_volumes::quick_is_dir(path) => {
                let mut paths = vec![path.clone()];
                paths.extend(targets.filter_map(|target| {
                    match start_location(Some(target), Location::Recents, directory) {
                        Location::Folder(other) if other.parent() == path.parent() => Some(other),
                        _ => None,
                    }
                }));
                Some(paths)
            }
            _ => None,
        };
        let mut browser = Browser::open(
            match reveal.as_ref().and_then(|paths| paths.first()) {
                Some(path) => Location::Folder(
                    path.parent()
                        .map_or_else(|| self.home.clone(), PathBuf::from),
                ),
                None => location,
            },
            self.trash.clone(),
        );
        if let Some(paths) = reveal {
            browser.reveal_all(&paths);
        }
        let mut view = self.new_view(browser)?;
        if info {
            view.show_inspector();
        }
        self.open_view(cx, view, WINDOW_SIZE)
    }

    fn open_tab_holder(
        &self,
        cx: &mut Cx<Self>,
        size: (u32, u32),
    ) -> Result<WindowId, bande_app::Error> {
        let holder = Browser::open(Location::Recents, self.trash.clone());
        let mut view = self.new_view(holder)?;
        view.clear_tabs();
        self.open_view(cx, view, size)
    }

    fn open_view(
        &self,
        cx: &mut Cx<Self>,
        mut view: FilesView,
        size: (u32, u32),
    ) -> Result<WindowId, bande_app::Error> {
        let title = view.title();
        view.set_terminal_installed(cx.installed(TERMINAL_APP_ID));
        let carrying = Rc::clone(&self.carrying);
        let window = cx.open(Kind::Main, &title.clone(), size, |appearance| {
            view.set_appearance(appearance);
            Pane::Browser(Box::new(BrowserPane {
                view,
                title,
                carrying,
                drop_target: TabDropTarget::default(),
            }))
        })?;
        Ok(window)
    }

    fn new_view(&self, browser: Browser) -> Result<FilesView, bande_app::Error> {
        let sidebar = sidebar(&self.home);
        let apps = Apps::load(data_dirs(), &config_dirs());
        let user_dirs = read_user_dirs();
        let thumbnails = Thumbnails::for_user(apps.data_dirs());
        let mut view = FilesView::new(
            browser,
            sidebar.rows,
            apps,
            Appearance::default().palette(),
            TextSystem::new(),
        )?;
        view.set_hidden_places(sidebar.hidden, sidebar.volumes_shown);
        view.share_history(Rc::clone(&self.history));
        view.set_default_view(self.settings.default_view);
        view.apply_settings(&self.settings);
        if let Some(thumbnails) = thumbnails {
            view.set_thumbnails(thumbnails);
        }
        view.set_templates(user_dir(
            &self.home,
            user_dirs.as_deref(),
            UserDir::Templates,
        ));
        if let Some(file) = views_file() {
            view.set_view_memory(ViewMemory::load(file));
        }
        if let Some(file) = status_bar_file() {
            view.set_status_bar_file(file);
        }
        if let Some(file) = list_columns_file() {
            view.set_list_columns_file(file);
        }
        if let (Some(xbel), Some(usage)) = (recently_used_path(), usage_path()) {
            view.set_recents_sources(xbel, usage);
        }
        view.set_search_excluded(self.search_excluded.clone());
        view.set_media(media_roots(&std::env::var("USER").unwrap_or_default()));
        view.set_nearby(self.nearby.clone());
        view.set_glance(Rc::clone(&self.glance));
        Ok(view)
    }

    fn detach_tab(&mut self, cx: &mut Cx<Self>, from: WindowId, index: usize, grab: Point) {
        let Some((window, pane)) = browser(cx, from) else {
            return;
        };
        let Some(title) = pane.view.tab_titles().into_iter().nth(index) else {
            return;
        };
        let drag = match window.start_window_drag(Transfer::text(&title)) {
            Ok(drag) => drag,
            Err(error) => {
                tracing::warn!("cannot drag the tab out: {error}");
                return;
            }
        };
        let size = window.size();
        let Some(tab) = pane.view.take_tab(index) else {
            return;
        };
        pane.tabs_changed(window);
        let detached = Detached {
            id: tab.id(),
            tab,
            index,
            drag,
            grab,
            size,
        };
        self.carrying.set(true);
        let mut carry = std::mem::take(&mut self.carry);
        carry.detach(cx, from, detached, &mut |cx, size| {
            self.open_tab_holder(cx, size)
        });
        self.carry = carry;
        self.carrying.set(self.carry.is_carrying());
    }

    fn tab_drop(&mut self, cx: &mut Cx<Self>, window: WindowId, drop: TabDrop) {
        let mut carry = std::mem::take(&mut self.carry);
        carry.drop_event(cx, window, drop, &mut |cx, size| {
            self.open_tab_holder(cx, size)
        });
        self.carry = carry;
        self.carrying.set(self.carry.is_carrying());
    }

    fn show_glance(&mut self, cx: &mut Cx<Self>) {
        if self.panel.is_some_and(|panel| cx.view(panel).is_some()) {
            return;
        }
        let link = Rc::clone(&self.glance);
        let (width, height) = remembered_size();
        let size = (width.round() as u32, height.round() as u32);
        match cx.open(Kind::Panel(GLANCE), &tr!("Glance"), size, |appearance| {
            Pane::Glance(Box::new(GlancePane {
                panel: Panel::new(link, TextSystem::new(), appearance, true),
            }))
        }) {
            Ok(panel) => self.panel = Some(panel),
            Err(error) => tracing::warn!("cannot show Glance: {error}"),
        }
    }

    fn copy_from_glance(&mut self, cx: &mut Cx<Self>) {
        let Some(path) = self.glance.borrow_mut().take_copied() else {
            return;
        };
        let key = cx.focused().filter(|id| browser(cx, *id).is_some());
        if let Some((window, _)) = key.and_then(|id| browser(cx, id)) {
            window.copy_transfer(Transfer::uris(vec![file_uri(&path)]));
        }
    }

    fn place_glance(&mut self, cx: &mut Cx<Self>, owner: WindowId) {
        let Some(panel) = self.panel.filter(|_| browser(cx, owner).is_some()) else {
            return;
        };
        let Some(rect) = self.glance.borrow_mut().take_origin() else {
            return;
        };
        let Some(anchor) = browser(cx, owner).and_then(|(window, _)| window.anchor(rect)) else {
            return;
        };
        if let Some((window, _)) = cx.window(panel)
            && let Err(error) = window.set_panel_origin(&anchor)
        {
            tracing::warn!("Glance cannot zoom from the item: {error}");
        }
    }

    fn hand_over_operations(&mut self, cx: &mut Cx<Self>, operations: Vec<Running>) {
        if operations.is_empty() {
            return;
        }
        let heir = browser_windows(cx).into_iter().next();
        if let Some((shown, pane)) = heir.and_then(|window| browser(cx, window)) {
            pane.view.adopt_operations(operations);
            shown.request_redraw();
        }
    }

    fn stop_operations(&mut self, cx: &mut Cx<Self>) {
        for window in browser_windows(cx) {
            if let Some((shown, pane)) = browser(cx, window) {
                pane.view.stop_operations();
                shown.request_redraw();
            }
        }
    }

    fn leave_when_idle(&mut self, cx: &mut Cx<Self>) {
        let busy = browser_windows(cx)
            .into_iter()
            .any(|window| browser(cx, window).is_some_and(|(_, pane)| pane.view.busy()));
        if busy {
            return;
        }
        match self.leaving.take() {
            Some(Leaving::Quit) => cx.quit(),
            Some(Leaving::Close(window)) => cx.close(window),
            None => {}
        }
    }

    fn serve(&mut self, cx: &mut Cx<Self>, id: WindowId, request: Request) {
        if let Request::ShowGlance = request {
            self.show_glance(cx);
            self.place_glance(cx, id);
            return;
        }
        if let Request::NewWindow = request {
            if let Err(error) = self.open_window(cx, &[], None) {
                tracing::warn!("cannot open a window: {error}");
            }
            return;
        }
        if let Request::DetachTab { index, grab } = request {
            self.detach_tab(cx, id, index, grab);
            return;
        }
        if let Request::TabDrop(drop) = request {
            self.tab_drop(cx, id, drop);
            return;
        }
        match request {
            Request::StopAndLeave { quitting } => {
                self.leaving = Some(match quitting {
                    true => Leaving::Quit,
                    false => Leaving::Close(id),
                });
                self.stop_operations(cx);
                self.leave_when_idle(cx);
                return;
            }
            Request::Leave { quitting } => {
                match quitting {
                    true => {
                        if self.should_quit(cx) {
                            cx.quit();
                        }
                    }
                    false => cx.close(id),
                }
                return;
            }
            Request::OperationsDone => {
                self.leave_when_idle(cx);
                return;
            }
            _ => {}
        }
        let Some((window, pane)) = browser(cx, id) else {
            return;
        };
        match request {
            Request::Open { app, files } => {
                let token = window.activation_token(app.app_id()).ok();
                match launch_with(&app, &files, token.as_deref()) {
                    Ok(()) => {
                        let opened = files
                            .iter()
                            .filter(|file| !file.is_dir())
                            .map(|file| (file.clone(), pane.view.mime_for(file)))
                            .collect();
                        add_recently_used(opened, app.name.clone(), app.exec.clone());
                    }
                    Err(error) => tracing::warn!("cannot open with {}: {error}", app.id),
                }
            }
            Request::Compress { app, files } => {
                let token = window.activation_token(app.app_id()).ok();
                let arguments: Vec<String> =
                    std::iter::once(COMPRESS_FLAG.to_owned())
                        .chain(files.iter().map(|file| {
                            file.to_str().map_or_else(|| file_uri(file), str::to_owned)
                        }))
                        .collect();
                if let Err(error) = launch_with_arguments(&app, &arguments, token.as_deref()) {
                    tracing::warn!("cannot compress with {}: {error}", app.id);
                }
            }
            Request::CopyFiles { paths, cut } => {
                let uris = paths.iter().map(|path| file_uri(path)).collect();
                let transfer = Transfer::uris(uris);
                window.copy_transfer(if cut { transfer.cut() } else { transfer });
            }
            Request::StartDrag { paths, grab } => {
                let icon = pane.view.drag_icon(grab);
                let uris = paths.iter().map(|path| file_uri(path)).collect();
                let actions = [DragAction::Copy, DragAction::Move];
                if let Err(error) = window.start_drag(Transfer::uris(uris), &actions, Some(icon)) {
                    tracing::warn!("cannot start dragging: {error}");
                    pane.view.drag_finished();
                }
            }
            Request::OpenBackups => self.open_backups(),
            Request::PasteFiles => {
                if let Err(error) = window.paste_transfer() {
                    tracing::warn!("cannot paste: {error}");
                }
            }
            Request::Clipboard(request) => {
                if let Err(error) = window.serve_clipboard(request) {
                    tracing::warn!("cannot use the clipboard: {error}");
                }
            }
            Request::ShowMenu { menu, at } => {
                if let Err(error) = window.show_menu(menu, MenuPlacement::AtPoint(at)) {
                    tracing::warn!("cannot show the menu: {error}");
                }
            }
            Request::ForgetServer(url) => call_mounts_aside("Forget", (url,)),
            Request::InstallDiscovery => call_mounts_aside("InstallDiscovery", ()),
            Request::Compose { app, arguments } => {
                let token = window.activation_token(app.app_id()).ok();
                if let Err(error) = launch_with_arguments(&app, &arguments, token.as_deref()) {
                    tracing::warn!("cannot write the mail with {}: {error}", app.id);
                }
            }
            Request::ConnectServer { token, request } => self.ask_server(token, request),
            Request::InstallServerTools {
                token,
                request,
                packages,
            } => self.install_server_tools(token, request, packages),
            Request::Eject(volume) => self.eject(volume, false),
            Request::ForceEject(volume) => self.eject(volume, true),
            Request::NewWindow
            | Request::ShowGlance
            | Request::StopAndLeave { .. }
            | Request::Leave { .. }
            | Request::OperationsDone
            | Request::DetachTab { .. }
            | Request::TabDrop(_) => {}
            Request::OpenTerminal(folder) => open_terminal(window, &folder),
            Request::EditSidebar(edit) => {
                if let Err(error) = edit_sidebar(&edit) {
                    tracing::warn!("cannot change the sidebar: {error}");
                }
                self.load_sidebars(cx);
            }
            Request::LookUp(text) => window.look_up(text),
            Request::ShowEmojiPicker => {
                if let Err(error) = window.show_emoji_picker() {
                    tracing::warn!("cannot show the emoji picker: {error}");
                }
            }
            Request::PlaySound(name) => play_sound(name),
            Request::ShowHidden(show) => self.store(FilesSettings {
                show_hidden: show,
                ..self.settings.clone()
            }),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedWindow {
    tabs: Vec<SavedTab>,
    active: usize,
}

impl Program for Files {
    type View = Pane;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let home = std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from);
        let trash = Trash::for_user().ok_or("no home folder for the Trash")?;
        let folder = settings_folder();
        let settings = folder
            .as_deref()
            .map(FilesSettings::load)
            .unwrap_or_default();
        let saver = folder
            .as_deref()
            .map(|folder| Saver::new(folder.join(FilesSettings::FILE)));
        let settings_watch = folder.as_deref().and_then(|folder| {
            purge_trash_daily(trash.clone(), folder.to_path_buf());
            SettingsWatch::start(folder, FilesSettings::FILE)
        });
        let excluded = Inbox::new()
            .inspect_err(|error| tracing::warn!("cannot follow the Search privacy list: {error}"))
            .ok();
        if let Some(inbox) = &excluded {
            let folders = inbox.outbox();
            bande_search::follow_policy(home.clone(), move |policy| folders.send(policy.excluded));
        }
        let sidebar_watch = sidebar_file()
            .as_deref()
            .and_then(Path::parent)
            .and_then(|folder| SettingsWatch::start(folder, SIDEBAR_FILE));
        let shows = Inbox::new()
            .inspect_err(|error| tracing::warn!("cannot show folders for other apps: {error}"))
            .ok();
        if let Some((session, inbox)) = cx.session().zip(shows.as_ref())
            && let Err(error) = serve_file_manager(session, inbox.outbox())
        {
            tracing::warn!("cannot serve org.freedesktop.FileManager1: {error}");
        }
        let recent_folders = read(recent_folders_file())
            .unwrap_or_default()
            .lines()
            .filter(|line| !line.is_empty())
            .map(PathBuf::from)
            .collect();
        let mut files = Self {
            leaving: None,
            home,
            settings,
            saver,
            settings_watch,
            sidebar_watch,
            excluded,
            search_excluded: Vec::new(),
            shows,
            servers: Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot follow connections: {error}"))
                .ok(),
            mounts: mount_changes(),
            nearby_inbox: nearby_changes(),
            backups: Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot wait for backups: {error}"))
                .ok(),
            nearby: ServersSeen::default(),
            network_watch: network_watch(),
            watching_network: false,
            ejects: Inbox::new()
                .inspect_err(|error| tracing::warn!("cannot report eject failures: {error}"))
                .ok(),
            recent_folders,
            history: Rc::default(),
            trash,
            glance: GlanceLink::default(),
            panel: None,
            carrying: Rc::new(Cell::new(false)),
            carry: TabCarry::default(),
        };
        if arguments.iter().any(|argument| argument == SERVICE_FLAG) {
            files.wait_for_show(cx);
        } else if !arguments.is_empty() {
            let directory = std::env::current_dir().ok();
            files.open_window(cx, &arguments, directory.as_deref())?;
        }
        Ok(files)
    }

    fn menus(&self, cx: &Cx<Self>) -> Menus {
        cx.focused()
            .and_then(|id| cx.view(id))
            .and_then(Pane::browser)
            .or_else(|| {
                cx.windows()
                    .filter_map(|id| cx.view(id).and_then(Pane::browser))
                    .last()
            })
            .map_or_else(menu_bar::windowless_menus, |pane| {
                menu_bar::app_menus(&pane.view, &self.recent_folders)
            })
    }

    fn command(&mut self, cx: &mut Cx<Self>, window: Option<WindowId>, command: &str) {
        if command == menu_bar::CLEAR_RECENT_FOLDERS {
            self.recent_folders.clear();
            self.remember_recent_folders();
            cx.refresh_menus();
            return;
        }
        let Some(window) =
            window.filter(|window| cx.view(*window).and_then(Pane::browser).is_some())
        else {
            if command == menu_bar::NEW_WINDOW {
                self.reopen(cx);
            }
            return;
        };
        let recent = command
            .strip_prefix(menu_bar::RECENT_FOLDER)
            .and_then(|index| index.parse::<usize>().ok())
            .and_then(|index| self.recent_folders.get(index).cloned());
        if command == bande_app_menu::PRINT {
            let printable = browser(cx, window).and_then(|(_, pane)| pane.view.printable());
            if let Some((title, document)) = printable {
                cx.print(&title, document);
            }
            return;
        }
        let Some((shown, pane)) = browser(cx, window) else {
            return;
        };
        if let Some(folder) = recent {
            pane.view.go(Location::Folder(folder));
            shown.request_redraw();
            self.changed(cx, window);
            return;
        }
        pane.view
            .set_clipboard_has_files(shown.clipboard_has_uris());
        if pane.view.menu_action(command) {
            shown.request_redraw();
            self.changed(cx, window);
        }
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, directory: &Path) {
        if arguments.iter().any(|argument| argument == SERVICE_FLAG) {
            return;
        }
        if let Err(error) = self.open_window(cx, &arguments, Some(directory)) {
            tracing::warn!("cannot open a window: {error}");
        }
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        if let Err(error) = self.open_window(cx, &[], None) {
            tracing::warn!("cannot open a window: {error}");
        }
    }

    fn save_window(&self, cx: &Cx<Self>, window: WindowId) -> Option<Saved> {
        let view = &cx.view(window)?.browser()?.view;
        Saved::of(&SavedWindow {
            tabs: view.saved_tabs(),
            active: view.active_tab(),
        })
    }

    fn restore_window(&mut self, cx: &mut Cx<Self>, saved: Saved) {
        let Some(mut window) = saved.read::<SavedWindow>() else {
            return;
        };
        let active = window
            .tabs
            .get(window.active)
            .map(|tab| tab.location.clone());
        window.tabs.retain(SavedTab::still_there);
        let Some(first) = window.tabs.first() else {
            return;
        };
        let active = active
            .and_then(|active| window.tabs.iter().position(|tab| tab.location == active))
            .unwrap_or(0);
        let browser = Browser::open(first.location.clone(), self.trash.clone());
        let opened = self.new_view(browser).and_then(|mut view| {
            view.restore_tabs(&window.tabs, active);
            self.open_view(cx, view, WINDOW_SIZE)
        });
        if let Err(error) = opened {
            tracing::warn!("cannot reopen a window: {error}");
        }
    }

    fn changed(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        self.copy_from_glance(cx);
        let requests = browser(cx, window)
            .map(|(_, pane)| pane.view.take_requests())
            .unwrap_or_default();
        for request in requests {
            self.serve(cx, window, request);
        }
        if let Some((shown, pane)) = browser(cx, window) {
            let title = pane.view.title();
            if title != pane.title {
                shown.set_title(&title);
                pane.title = title;
                if let Some(folder) = pane.view.browser().current_folder() {
                    self.visited(folder);
                }
            }
            shown.set_cursor(pane.view.cursor());
            shown.request_redraw();
        }
        self.place_glance(cx, window);
        self.watch_network(cx);
        cx.refresh_menus();
    }

    fn window_closed(&mut self, cx: &mut Cx<Self>, window: WindowId, view: Pane) {
        if self.panel == Some(window) {
            self.panel = None;
            if self.glance.borrow().is_open() {
                self.show_glance(cx);
            }
        }
        if let Pane::Browser(mut closed) = view {
            self.hand_over_operations(cx, closed.view.take_operations());
        }
        self.watch_network(cx);
        self.remember_recent_folders();
    }

    fn should_close(&mut self, cx: &mut Cx<Self>, window: WindowId) -> bool {
        self.remember_recent_folders();
        let busy = browser(cx, window).is_some_and(|(_, pane)| pane.view.busy());
        if !busy || browser_windows(cx).into_iter().any(|other| other != window) {
            return true;
        }
        if let Some((shown, pane)) = browser(cx, window) {
            pane.view.ask_before_leaving(false);
            shown.request_redraw();
        }
        false
    }

    fn should_quit(&mut self, cx: &mut Cx<Self>) -> bool {
        self.remember_recent_folders();
        let busy = browser_windows(cx)
            .into_iter()
            .find(|window| browser(cx, *window).is_some_and(|(_, pane)| pane.view.busy()));
        let Some(window) = busy else {
            return true;
        };
        if let Some((shown, pane)) = browser(cx, window) {
            pane.view.ask_before_leaving(true);
            shown.request_redraw();
        }
        false
    }

    fn close_tab(&mut self, cx: &mut Cx<Self>, window: WindowId) -> bool {
        let closed = browser(cx, window)
            .is_some_and(|(_, pane)| pane.view.close_tab(pane.view.active_tab()));
        if closed {
            self.changed(cx, window);
        }
        closed
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.settings_watch
            .iter()
            .map(SettingsWatch::fd)
            .chain(self.sidebar_watch.iter().map(SettingsWatch::fd))
            .chain(self.excluded.iter().map(Inbox::fd))
            .chain(self.shows.iter().map(Inbox::fd))
            .chain(self.ejects.iter().map(Inbox::fd))
            .chain(self.servers.iter().map(Inbox::fd))
            .chain(self.mounts.iter().map(Inbox::fd))
            .chain(self.nearby_inbox.iter().map(Inbox::fd))
            .chain(self.backups.iter().map(Inbox::fd))
            .collect()
    }

    fn installed_changed(&mut self, cx: &mut Cx<Self>) {
        let terminal = cx.installed(TERMINAL_APP_ID);
        let windows: Vec<WindowId> = cx.windows().collect();
        for id in windows {
            if let Some((_, pane)) = browser(cx, id) {
                pane.view.set_terminal_installed(terminal);
                pane.view.reload_apps();
            }
        }
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, index: usize) {
        let settings = self.settings_watch.iter().count();
        let sidebar = settings + self.sidebar_watch.iter().count();
        let excluded = sidebar + self.excluded.iter().count();
        let shows = excluded + self.shows.iter().count();
        let ejects = shows + self.ejects.iter().count();
        let servers = ejects + self.servers.iter().count();
        let mounts = servers + self.mounts.iter().count();
        let nearby = mounts + self.nearby_inbox.iter().count();
        if index < settings {
            self.follow_settings(cx);
        } else if index < sidebar {
            self.load_sidebars(cx);
        } else if index < excluded {
            self.follow_excluded(cx);
        } else if index < shows {
            self.follow_shows(cx);
        } else if index < ejects {
            self.follow_ejects(cx);
        } else if index < servers {
            self.follow_servers(cx);
        } else if index < mounts {
            self.follow_mounts(cx);
        } else if index < nearby {
            self.follow_nearby(cx);
        } else {
            self.follow_backups(cx);
        }
    }
}

fn mounts_answer<T: serde::de::DeserializeOwned + zbus::zvariant::Type + Default>(
    session: &Connection,
    method: &str,
) -> T {
    session
        .call_method(
            Some(MOUNTS_SERVICE),
            MOUNTS_PATH,
            Some(MOUNTS_INTERFACE),
            method,
            &(),
        )
        .and_then(|reply| reply.body().deserialize())
        .unwrap_or_default()
}

fn call_mounts_aside<B>(method: &'static str, body: B)
where
    B: serde::Serialize + zbus::zvariant::DynamicType + Send + 'static,
{
    let spawned = std::thread::Builder::new()
        .name(method.to_owned())
        .spawn(move || {
            let called = Connection::session().and_then(|session| {
                session.call_method(
                    Some(MOUNTS_SERVICE),
                    MOUNTS_PATH,
                    Some(MOUNTS_INTERFACE),
                    method,
                    &body,
                )
            });
            if let Err(error) = called {
                tracing::warn!("{method} failed: {error}");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot start {method}: {error}");
    }
}

fn nearby_list(session: &Connection) -> ServersSeen {
    let unresponsive: Vec<String> = mounts_answer(session, "Unresponsive");
    let discovery: String = mounts_answer(session, "NearbyAvailability");
    ServersSeen {
        nearby: mounts_answer(session, "Nearby"),
        unresponsive: unresponsive.into_iter().map(PathBuf::from).collect(),
        discovery: match discovery.as_str() {
            "missing" => Discovery::Missing,
            "installing" => Discovery::Installing,
            _ => Discovery::Ready,
        },
    }
}

fn follow_nearby_servers(outbox: Outbox<ServersSeen>) -> zbus::Result<()> {
    let session = Connection::session()?;
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .interface(MOUNTS_INTERFACE)?
        .member("NearbyChanged")?
        .build();
    let changes = MessageIterator::for_match_rule(rule, &session, None)?;
    outbox.send(nearby_list(&session));
    for _ in changes {
        outbox.send(nearby_list(&session));
    }
    Ok(())
}

fn nearby_changes() -> Option<Inbox<ServersSeen>> {
    let inbox = Inbox::new()
        .inspect_err(|error| tracing::warn!("cannot follow nearby servers: {error}"))
        .ok()?;
    let outbox = inbox.outbox();
    let spawned = std::thread::Builder::new()
        .name("nearby servers".to_owned())
        .spawn(move || {
            if let Err(error) = follow_nearby_servers(outbox) {
                tracing::warn!("cannot follow nearby servers: {error}");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot follow nearby servers: {error}");
    }
    Some(inbox)
}

fn watch_network_with_mounts() -> zbus::Result<Connection> {
    let session = Connection::session()?;
    session.call_method(
        Some(MOUNTS_SERVICE),
        MOUNTS_PATH,
        Some(MOUNTS_INTERFACE),
        "Watch",
        &(),
    )?;
    Ok(session)
}

enum NetworkWatch {
    Wanted(bool),
    MountsStarted,
}

fn follow_mounts_service(watch: &mpsc::Sender<NetworkWatch>) -> zbus::Result<()> {
    let session = Connection::session()?;
    let bus = DBusProxy::new(&session)?;
    for change in bus.receive_name_owner_changed_with_args(&[(0, MOUNTS_SERVICE)])? {
        let started = change.args().is_ok_and(|args| args.new_owner().is_some());
        if started && watch.send(NetworkWatch::MountsStarted).is_err() {
            break;
        }
    }
    Ok(())
}

fn network_watch() -> Option<mpsc::Sender<NetworkWatch>> {
    let (watch, events) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("network watch".to_owned())
        .spawn(move || {
            let mut wanted = false;
            let mut _watching = None;
            for event in events {
                match event {
                    NetworkWatch::Wanted(on) => wanted = on,
                    NetworkWatch::MountsStarted if !wanted => continue,
                    NetworkWatch::MountsStarted => {}
                }
                _watching = wanted.then(watch_network_with_mounts).and_then(|watching| {
                    watching
                        .inspect_err(|error| {
                            tracing::warn!("cannot look for servers on the network: {error}")
                        })
                        .ok()
                });
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot look for servers on the network: {error}");
        return None;
    }
    let restarts = watch.clone();
    let following = std::thread::Builder::new()
        .name("mounts service".to_owned())
        .spawn(move || {
            if let Err(error) = follow_mounts_service(&restarts) {
                tracing::warn!("cannot follow the mounts service: {error}");
            }
        });
    if let Err(error) = following {
        tracing::warn!("cannot follow the mounts service: {error}");
    }
    Some(watch)
}

fn mount_changes() -> Option<Inbox<()>> {
    let inbox = Inbox::new()
        .inspect_err(|error| tracing::warn!("cannot follow mounts: {error}"))
        .ok()?;
    let outbox = inbox.outbox();
    if let Err(error) = follow_mounts(move || {
        outbox.send(());
    }) {
        tracing::warn!("cannot follow mounts: {error}");
    }
    Some(inbox)
}

const INFO_FLAG: &str = "--info";
const NEW_WINDOW_FLAG: &str = "--new-window";
const SELECT_FLAG: &str = "--select";
const RECENT_FOLDERS: usize = 10;
const SERVICE_FLAG: &str = "--gapplication-service";
const SERVICE_WAIT: Duration = Duration::from_secs(5);
const PURGE_AFTER_DAYS: i64 = 30;
const PURGE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const TERMINAL_APP_ID: &str = "org.bande.Terminal";
const TERMINAL_DIRECTORY: &str = "--working-directory";
const COMPRESS_FLAG: &str = "--compress";
const TRASH_URI: &str = "trash:///";
const RECENTS_URI: &str = "recent:///";

fn frame_regions(full_screen: bool) -> FrameRegions {
    FrameRegions {
        sidebar: SIDEBAR_WIDTH,
        toolbar: if full_screen { TOOLBAR_HEIGHT } else { 0.0 },
    }
}

fn play_sound(name: &'static str) {
    let played = std::thread::Builder::new()
        .name("sound".to_owned())
        .spawn(move || match zbus::blocking::Connection::session() {
            Ok(session) => bande_sound::play(&session, name),
            Err(error) => tracing::debug!("cannot play {name}: {error}"),
        });
    if let Err(error) = played {
        tracing::warn!("cannot play {name}: {error}");
    }
}

fn open_terminal(window: &mut Window, folder: &Path) {
    let token = window.activation_token(TERMINAL_APP_ID).ok();
    let command = [
        TERMINAL.to_owned(),
        TERMINAL_DIRECTORY.to_owned(),
        folder.to_string_lossy().into_owned(),
    ];
    if let Err(error) = spawn_detached(TERMINAL_APP_ID, &command, None, token.as_deref()) {
        tracing::warn!("cannot open a terminal: {error}");
    }
}

fn purge_trash(trash: Trash) {
    let spawned = std::thread::Builder::new()
        .name("purge".to_owned())
        .spawn(move || purge_old_items(&trash));
    if let Err(error) = spawned {
        tracing::warn!("cannot empty old items from the Trash: {error}");
    }
}

fn purge_old_items(trash: &Trash) {
    let before = jiff::Zoned::now()
        .datetime()
        .checked_sub(jiff::Span::new().days(PURGE_AFTER_DAYS));
    let purged = match before {
        Ok(before) => trash.purge(before),
        Err(error) => return tracing::warn!("cannot date the Trash: {error}"),
    };
    if let Err(error) = purged {
        tracing::warn!("cannot remove old items from the Trash: {error}");
    }
}

fn purge_trash_daily(trash: Trash, folder: PathBuf) {
    let spawned = std::thread::Builder::new()
        .name("purge".to_owned())
        .spawn(move || {
            loop {
                if FilesSettings::load(&folder).purge_trash {
                    purge_old_items(&trash);
                }
                std::thread::sleep(PURGE_INTERVAL);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot empty old items from the Trash: {error}");
    }
}

fn show_arguments(request: &ShowRequest) -> Vec<Vec<String>> {
    match request.show {
        Show::Folders => request.uris.iter().map(|uri| vec![uri.clone()]).collect(),
        Show::Properties => request
            .uris
            .iter()
            .map(|uri| vec![INFO_FLAG.to_owned(), uri.clone()])
            .collect(),
        Show::Items => {
            let mut groups: Vec<(Option<PathBuf>, Vec<String>)> = Vec::new();
            for uri in &request.uris {
                let parent =
                    path_from_file_uri(uri).and_then(|path| path.parent().map(PathBuf::from));
                match groups.iter_mut().find(|(known, _)| *known == parent) {
                    Some((_, group)) => group.push(uri.clone()),
                    None => groups.push((parent, vec![SELECT_FLAG.to_owned(), uri.clone()])),
                }
            }
            groups.into_iter().map(|(_, group)| group).collect()
        }
    }
}

fn start_location(
    argument: Option<&str>,
    fallback: Location,
    directory: Option<&Path>,
) -> Location {
    let Some(argument) = argument else {
        return fallback;
    };
    if argument == TRASH_URI || argument == "trash:" {
        return Location::Trash;
    }
    if argument == RECENTS_URI {
        return Location::Recents;
    }
    let path = path_from_file_uri(argument).unwrap_or_else(|| PathBuf::from(argument));
    Location::Folder(directory.map_or(path.clone(), |directory| directory.join(&path)))
}

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if let Some(code) = serve_worker(&arguments) {
        return code;
    }
    bande_app::run::<Files>(&INFO)
}
