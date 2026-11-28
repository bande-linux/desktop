use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, Saved, WindowId};
use bande_app_menu::{Entry, PRINT, edit_submenu, print_item};
use bande_inbox::Inbox;
use bande_intents::{Owner, Refusal};
use bande_l10n::{Text, text, tr};
use bande_text_editor::{
    CHOICES, COLORS, Desk, DocumentView, Errand, FAMILIES, Format, Identity, LineEnding, Loaded,
    MAX_FILE_BYTES, Message, Opening, Record, Request, Session, Settings, TextEncoding, domain,
    encoding_name, new_id, now, open, read, read_bounded, spawn, stamp,
};
use bande_toolkit::ui::{Alignment, ListMarker};
use bande_watch::{Changes, FolderWatch};

const APP_ID: &str = "org.bande.TextEditor";
const PROGRAM: &str = "/usr/bin/bande-text-editor";
const KEPT_DOCUMENTS: &str = "text-editor-documents";
const WINDOW_SIZE: (u32, u32) = (760, 640);
const STATE: &str = "text-editor";
const ZOOM_STEP: f32 = 1.0;

static INFO: Info = Info {
    id: APP_ID,
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Text Editor"),
    keys: Keys::Standard,
    settings: None,
};

struct TextEditor {
    inbox: Inbox<Message>,
    session: Option<Session>,
    recent: Vec<PathBuf>,
    untitled: u32,
    next_token: u64,
    watch: Option<FolderWatch>,
}

fn item(label: Text, action: &str) -> Entry {
    Entry::item(&label.tr(), action)
}

fn path_of(argument: &str, directory: &Path) -> Option<PathBuf> {
    let path = match argument.starts_with("file://") {
        true => bande_xdg::path_from_file_uri(argument)?,
        false => PathBuf::from(argument),
    };
    Some(match path.is_absolute() {
        true => path,
        false => directory.join(path),
    })
}

fn load(path: &Path, chosen: Option<&'static encoding_rs::Encoding>) -> Result<Loaded, String> {
    read_bounded(path, MAX_FILE_BYTES)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::FileTooLarge => tr!("The file is larger than 512 MB."),
            std::io::ErrorKind::NotFound => tr!("It no longer exists."),
            std::io::ErrorKind::PermissionDenied => tr!("You don’t have permission to open it."),
            _ => error.to_string(),
        })
        .and_then(|bytes| open(path, bytes, chosen))
        .map(|loaded| Loaded {
            stamp: stamp(path),
            ..loaded
        })
}

const VERSION_COMMAND: &str = "version:";

impl TextEditor {
    fn find(&self, cx: &Cx<Self>, token: u64) -> Option<WindowId> {
        cx.windows()
            .find(|window| cx.view(*window).is_some_and(|view| view.token == token))
    }

    fn view(cx: &mut Cx<Self>, window: WindowId) -> Option<&mut DocumentView> {
        cx.window(window).map(|(_, view)| view)
    }

    fn open_view(
        &mut self,
        cx: &mut Cx<Self>,
        id: String,
        untitled: String,
        opened: u128,
        settings: Settings,
        format: Format,
    ) -> Option<(WindowId, u64)> {
        self.next_token += 1;
        let token = self.next_token;
        let outbox = self.inbox.outbox();
        let session = self.session.clone();
        let title = untitled.clone();
        let opening = Opening {
            token,
            id,
            untitled,
            opened,
            settings,
            format,
        };
        let opened = cx.open(Kind::Main, &title, WINDOW_SIZE, move |appearance| {
            DocumentView::new(appearance, opening, outbox, session)
        });
        match opened {
            Ok(window) => Some((window, token)),
            Err(error) => {
                tracing::warn!("cannot open a window: {error}");
                None
            }
        }
    }

    fn next_untitled(&mut self) -> String {
        self.untitled += 1;
        match self.untitled {
            1 => tr!("Untitled"),
            number => tr!("Untitled {number}", number = number),
        }
    }

    fn new_document(&mut self, cx: &mut Cx<Self>) {
        let untitled = self.next_untitled();
        let opened = self.open_view(
            cx,
            new_id(),
            untitled,
            now(),
            Settings::PLAIN,
            Format::Plain,
        );
        if let Some((window, _)) = opened {
            self.serve(cx, window);
        }
    }

    fn open_path(&mut self, cx: &mut Cx<Self>, path: PathBuf) {
        let path = match bande_volumes::on_connected_volume(&path) {
            true => path,
            false => std::fs::canonicalize(&path).unwrap_or(path),
        };
        let shown = cx.windows().find(|window| {
            cx.view(*window)
                .is_some_and(|view| view.path.as_deref() == Some(path.as_path()))
        });
        if let Some(window) = shown {
            return cx.raise(window, None);
        }
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let opened = self.open_view(cx, new_id(), name, now(), Settings::PLAIN, Format::Plain);
        let Some((window, token)) = opened else {
            return;
        };
        if let Some(view) = Self::view(cx, window) {
            view.start_loading(Some(path.clone()));
        }
        self.load_into(token, path, None);
        self.serve(cx, window);
    }

    fn load_into(&self, token: u64, path: PathBuf, chosen: Option<&'static encoding_rs::Encoding>) {
        let outbox = self.inbox.outbox();
        spawn("open", move || {
            outbox.send(Message::Loaded {
                token,
                loaded: load(&path, chosen),
            });
        });
    }

    fn restore(&mut self, cx: &mut Cx<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        for (id, record) in session.records() {
            if !cx
                .windows()
                .any(|window| cx.view(window).is_some_and(|view| view.id == id))
            {
                self.open_record(cx, &session, id, record);
            }
        }
    }

    fn open_record(&mut self, cx: &mut Cx<Self>, session: &Session, id: String, record: Record) {
        if !record.edited
            && record
                .path
                .as_deref()
                .is_none_or(|path| !bande_volumes::on_connected_volume(path) && !path.exists())
        {
            session.forget(&id);
            return;
        }
        if record.path.is_none() {
            let number = record
                .title
                .rsplit(' ')
                .next()
                .and_then(|number| number.parse::<u32>().ok())
                .unwrap_or(1);
            self.untitled = self.untitled.max(number);
        }
        let settings = Settings {
            monospace: record.monospace,
            page: record.page,
            size: record.size,
        };
        let encoding = TextEncoding::named(&record.encoding, record.bom);
        let format = Format::parse(&record.format).unwrap_or(Format::Plain);
        let Some((window, token)) = self.open_view(
            cx,
            id.clone(),
            record.title.clone(),
            record.opened,
            settings,
            format,
        ) else {
            return;
        };
        if let Some(view) = Self::view(cx, window) {
            view.start_loading(record.path.clone());
            view.rich = record.rich;
            if let Some(encoding) = encoding {
                view.encoding = encoding;
            }
            if let Some(line_ending) = LineEnding::parse(&record.line_ending) {
                view.line_ending = line_ending;
            }
        }
        match (record.edited, record.path) {
            (true, _) => {
                let kept_stamp = record.stamp;
                let (outbox, session, id) = (self.inbox.outbox(), session.clone(), id.clone());
                let kept = match record.rich {
                    true => Format::Rtf,
                    false => Format::Plain,
                };
                spawn("restore", move || {
                    let loaded = session
                        .text(&id)
                        .map_err(|error| error.to_string())
                        .and_then(|bytes| read(bytes, kept, Some(encoding_rs::UTF_8)))
                        .map(|loaded| Loaded {
                            from_disk: false,
                            stamp: kept_stamp,
                            ..loaded
                        });
                    outbox.send(Message::Loaded { token, loaded });
                });
            }
            (false, Some(path)) => {
                self.load_into(token, path, encoding.map(|encoding| encoding.encoding));
            }
            (false, None) => {}
        }
        self.serve(cx, window);
    }

    fn serve(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let Some((shown, view)) = cx.window(window) else {
            return;
        };
        let requests = view.take_requests();
        shown.set_title(&view.title());
        shown.request_redraw();
        for request in requests {
            match request {
                Request::Close => cx.close(window),
                Request::SaveAs => self.ask_save_path(cx, window),
                Request::Open(path) => self.open_path(cx, path),
                Request::Remember(path) => self.remember(&path),
            }
        }
        cx.refresh_menus();
    }

    fn remember(&mut self, path: &Path) {
        if let Some(session) = &self.session {
            session.remember(&mut self.recent, path);
        }
    }

    fn ask_save_path(&self, cx: &mut Cx<Self>, window: WindowId) {
        let Some(view) = cx.view(window) else {
            return;
        };
        let (token, name) = (view.token, view.name());
        let Some(bus) = cx.session().cloned() else {
            return tracing::warn!("cannot choose where to save: no session bus");
        };
        let outbox = self.inbox.outbox();
        let title = tr!("Save As");
        spawn("save as", move || {
            let path = bande_app::choose_save_file(&bus, &title, &name)
                .inspect_err(|error| tracing::warn!("cannot choose where to save: {error}"))
                .ok()
                .flatten();
            outbox.send(Message::SaveTo { token, path });
        });
    }

    fn ask_open(&self, cx: &Cx<Self>) {
        let Some(bus) = cx.session().cloned() else {
            return tracing::warn!("cannot choose files: no session bus");
        };
        let outbox = self.inbox.outbox();
        let title = tr!("Open");
        spawn("choose", move || {
            let paths = bande_app::choose_files(&bus, &title, None)
                .inspect_err(|error| tracing::warn!("cannot choose files: {error}"))
                .unwrap_or_default();
            outbox.send(Message::Chosen(paths));
        });
    }

    fn file_menu(&self, view: Option<&DocumentView>) -> Entry {
        let windowed = view.is_some();
        let edited = view.is_some_and(DocumentView::is_edited);
        let on_disk = view.is_some_and(|view| view.path.is_some() && !view.loading);
        let text_format = view.is_some_and(|view| view.format.is_text());
        let recent = self
            .recent
            .iter()
            .enumerate()
            .map(|(index, path)| Entry::item(&path.to_string_lossy(), &format!("recent:{index}")))
            .chain([
                Entry::separator(),
                item(text!("Clear Menu"), "clear-recent").enabled(!self.recent.is_empty()),
            ])
            .collect();
        let reopen = CHOICES
            .iter()
            .map(|encoding| {
                Entry::item(
                    &encoding_name(TextEncoding {
                        encoding,
                        bom: false,
                    }),
                    &format!("reopen:{}", encoding.name()),
                )
            })
            .collect();
        Entry::submenu(
            &tr!("File"),
            vec![
                item(text!("New"), "new").shortcut("Ctrl+N"),
                item(text!("Open…"), "open").shortcut("Ctrl+O"),
                Entry::submenu(&tr!("Open Recent"), recent),
                Entry::separator(),
                item(text!("Save"), "save")
                    .shortcut("Ctrl+S")
                    .enabled(windowed),
                item(text!("Save As…"), "save-as")
                    .shortcut("Shift+Ctrl+S")
                    .enabled(windowed),
                Self::revert_menu(view, on_disk, edited),
                print_item(windowed),
                Entry::submenu(&tr!("Reopen with Encoding"), reopen)
                    .enabled(on_disk && !edited && text_format),
            ],
        )
    }

    fn revert_menu(view: Option<&DocumentView>, on_disk: bool, edited: bool) -> Entry {
        let versions = view.map(DocumentView::versions).unwrap_or_default();
        let mut entries = vec![item(text!("Last Saved"), "revert").enabled(on_disk && edited)];
        if !versions.is_empty() {
            entries.push(Entry::separator());
        }
        let zone = bande_datetime::local_zone();
        let formats = bande_datetime::DateFormats::from_env();
        for &version in versions {
            let label = jiff::Timestamp::from_second(version as i64).map_or_else(
                |_| version.to_string(),
                |at| {
                    let at = at.to_zoned(zone.clone());
                    format!("{} {}", formats.short_day(&at), formats.clock(&at))
                },
            );
            entries.push(Entry::item(&label, &format!("{VERSION_COMMAND}{version}")));
        }
        Entry::submenu(&tr!("Revert To"), entries).enabled(on_disk)
    }

    fn format_menu(view: Option<&DocumentView>) -> Entry {
        let windowed = view.is_some();
        let monospace = view.is_some_and(|view| view.settings.monospace);
        let page = view.is_some_and(|view| view.settings.page);
        let current = view.map(|view| view.encoding.encoding);
        let encodings = CHOICES
            .iter()
            .map(|encoding| {
                Entry::item(
                    &encoding_name(TextEncoding {
                        encoding,
                        bom: false,
                    }),
                    &format!("encoding:{}", encoding.name()),
                )
                .radio(current == Some(*encoding))
            })
            .collect();
        let ending = view.map(|view| view.line_ending);
        let endings = LineEnding::ALL
            .into_iter()
            .map(|line_ending| {
                Entry::item(
                    &bande_text_editor::line_ending_title(line_ending.name()),
                    &format!("line-ending:{}", line_ending.name()),
                )
                .radio(ending == Some(line_ending))
            })
            .collect();
        let rich = view.is_some_and(|view| view.rich);
        let text_format = view.is_none_or(|view| view.format.is_text());
        let wrapping = [
            item(text!("Wrap to Window"), "wrap-window").radio(windowed && !page),
            item(text!("Wrap to Page"), "wrap-page").radio(windowed && page),
        ];
        let mut entries = match rich {
            true => Self::rich_entries(view),
            false => vec![
                Entry::submenu(
                    &tr!("Font"),
                    vec![
                        item(text!("Monospaced"), "font-monospace").radio(windowed && monospace),
                        item(text!("Proportional"), "font-proportional")
                            .radio(windowed && !monospace),
                        Entry::separator(),
                        item(text!("Bigger"), "bigger").shortcut("Ctrl+="),
                        item(text!("Smaller"), "smaller").shortcut("Ctrl+-"),
                        item(text!("Actual Size"), "actual-size").shortcut("Ctrl+0"),
                    ],
                ),
                Entry::separator(),
                item(text!("Make Rich Text"), "make-rich"),
            ],
        };
        entries.push(Entry::separator());
        entries.extend(wrapping);
        if text_format {
            entries.push(Entry::separator());
            entries.push(Entry::submenu(&tr!("Text Encoding"), encodings));
            entries.push(Entry::submenu(&tr!("Line Endings"), endings));
        }
        Entry::submenu(
            &tr!("Format"),
            entries
                .into_iter()
                .map(|entry| entry.enabled(windowed))
                .collect(),
        )
    }

    fn rich_entries(view: Option<&DocumentView>) -> Vec<Entry> {
        let (attributes, paragraph) = view.map(DocumentView::attributes).unwrap_or_default();
        let families = FAMILIES
            .iter()
            .map(|(key, family)| {
                Entry::item(&style_title("family", key), &format!("style:family:{key}"))
                    .radio(attributes.family.as_deref() == *family)
            })
            .collect();
        let colors = COLORS
            .iter()
            .map(|(key, color)| {
                let current = attributes.color.map(|color| {
                    u32::from(color.r) << 16 | u32::from(color.g) << 8 | u32::from(color.b)
                });
                Entry::item(&style_title("color", key), &format!("style:color:{key}"))
                    .radio(current == *color)
            })
            .collect();
        let alignments = [
            ("start", Alignment::Start),
            ("center", Alignment::Center),
            ("end", Alignment::End),
            ("justify", Alignment::Justify),
        ]
        .into_iter()
        .map(|(key, alignment)| {
            Entry::item(&style_title("align", key), &format!("style:align:{key}"))
                .radio(paragraph.alignment == alignment)
        })
        .collect();
        let lists = [
            ("none", None),
            ("bullet", Some(ListMarker::Bullet)),
            ("number", Some(ListMarker::Number)),
        ]
        .into_iter()
        .map(|(key, list)| {
            Entry::item(&style_title("list", key), &format!("style:list:{key}"))
                .radio(paragraph.list == list)
        })
        .chain([
            Entry::separator(),
            item(text!("Increase Indent"), "style:indent"),
            item(text!("Decrease Indent"), "style:outdent"),
        ])
        .collect();
        let headings = (0..=3)
            .map(|level| {
                Entry::item(
                    &style_title("heading", &level.to_string()),
                    &format!("style:heading:{level}"),
                )
            })
            .collect();
        vec![
            Entry::submenu(
                &tr!("Font"),
                vec![
                    item(text!("Bold"), "style:bold")
                        .shortcut("Ctrl+B")
                        .check(attributes.bold),
                    item(text!("Italic"), "style:italic")
                        .shortcut("Ctrl+I")
                        .check(attributes.italic),
                    item(text!("Underline"), "style:underline")
                        .shortcut("Ctrl+U")
                        .check(attributes.underline),
                    item(text!("Strikethrough"), "style:strikethrough")
                        .check(attributes.strikethrough),
                    Entry::separator(),
                    item(text!("Bigger"), "style:bigger").shortcut("Ctrl+="),
                    item(text!("Smaller"), "style:smaller").shortcut("Ctrl+-"),
                    Entry::separator(),
                    Entry::submenu(&tr!("Typeface"), families),
                    Entry::submenu(&tr!("Color"), colors),
                ],
            ),
            Entry::submenu(&tr!("Alignment"), alignments),
            Entry::submenu(&tr!("List"), lists),
            Entry::submenu(&tr!("Styles"), headings),
            Entry::separator(),
            item(text!("Make Plain Text"), "make-plain"),
        ]
    }

    fn document_command(&mut self, cx: &mut Cx<Self>, window: WindowId, command: &str) -> bool {
        if command == "save-as" {
            self.ask_save_path(cx, window);
            return true;
        }
        if command == PRINT {
            if let Some(view) = Self::view(cx, window) {
                let (title, document) = view.printable();
                cx.print(&title, document);
            }
            return true;
        }
        let Some(view) = Self::view(cx, window) else {
            return false;
        };
        match command {
            "save" => view.save(false),
            "find" => view.show_find(false),
            "find-replace" => view.show_find(true),
            "find-next" => view.find_next(true),
            "find-previous" => view.find_next(false),
            "use-selection" => view.use_selection_for_find(),
            "go-to-line" => view.go_to_line(),
            "font-monospace" => view.set_monospace(true),
            "font-proportional" => view.set_monospace(false),
            "bigger" => view.zoom(Some(ZOOM_STEP)),
            "smaller" => view.zoom(Some(-ZOOM_STEP)),
            "actual-size" => view.zoom(None),
            "wrap-window" => view.set_page(false),
            "wrap-page" => view.set_page(true),
            "make-plain" => view.make_plain(false),
            "make-rich" => view.make_rich(),
            "revert" => {
                let (token, encoding) = (view.token, view.encoding.encoding);
                let Some(path) = view.path.clone() else {
                    return false;
                };
                view.start_loading(Some(path.clone()));
                self.load_into(token, path, Some(encoding));
            }
            _ => {
                if let Some(version) = command
                    .strip_prefix(VERSION_COMMAND)
                    .and_then(|version| version.parse().ok())
                {
                    view.revert_to(version);
                } else if let Some(style) = command.strip_prefix("style:") {
                    return view.style(style);
                } else if let Some(name) = command.strip_prefix("encoding:")
                    && let Some(encoding) = TextEncoding::named(name, false)
                {
                    let bom = view.encoding.bom && encoding.encoding == encoding_rs::UTF_8;
                    view.set_encoding(TextEncoding { bom, ..encoding });
                } else if let Some(name) = command.strip_prefix("line-ending:")
                    && let Some(line_ending) = LineEnding::parse(name)
                {
                    view.set_line_ending(line_ending);
                } else if let Some(name) = command.strip_prefix("reopen:")
                    && let Some(encoding) = TextEncoding::named(name, false)
                    && let Some(path) = view.path.clone()
                {
                    let token = view.token;
                    view.start_loading(Some(path.clone()));
                    self.load_into(token, path, Some(encoding.encoding));
                } else {
                    return false;
                }
            }
        }
        true
    }

    fn message(&mut self, cx: &mut Cx<Self>, message: Message) {
        let token = match &message {
            Message::Chosen(paths) => {
                for path in paths {
                    self.open_path(cx, path.clone());
                }
                return;
            }
            Message::Changed(paths) => return self.reload_changed(cx, paths),
            Message::Loaded { token, .. }
            | Message::Written { token, .. }
            | Message::Counted { token, .. }
            | Message::Versions { token, .. }
            | Message::SaveTo { token, .. } => *token,
        };
        let Some(window) = self.find(cx, token) else {
            return;
        };
        let Some(view) = Self::view(cx, window) else {
            return;
        };
        match message {
            Message::Loaded {
                loaded: Ok(loaded), ..
            } => {
                let remembered = loaded.from_disk.then(|| view.path.clone()).flatten();
                view.loaded(loaded);
                if let Some(path) = remembered {
                    self.remember(&path);
                }
            }
            Message::Loaded {
                loaded: Err(error), ..
            } => view.failed(&error),
            Message::Written {
                revision,
                path,
                outcome,
                ..
            } => view.written(revision, path, outcome),
            Message::Counted {
                revision,
                words,
                characters,
                ..
            } => view.counted(revision, words, characters),
            Message::SaveTo {
                path: Some(path), ..
            } => view.save_to(path),
            Message::Versions { versions, .. } => view.set_versions(versions),
            Message::SaveTo { path: None, .. } => view.cancel_save(),
            Message::Chosen(_) | Message::Changed(_) => {}
        }
        if let Some(view) = Self::view(cx, window)
            && let Some(folder) = view.path.as_deref().and_then(Path::parent)
            && let Some(watch) = &self.watch
            && let Err(error) = watch.watch(folder)
        {
            tracing::warn!("cannot watch {} for changes: {error}", folder.display());
        }
        self.serve(cx, window);
    }

    fn reload_changed(&mut self, cx: &mut Cx<Self>, paths: &[PathBuf]) {
        let windows: Vec<WindowId> = cx.windows().collect();
        for window in windows {
            let Some(view) = Self::view(cx, window) else {
                continue;
            };
            let Some(path) = paths.iter().find(|path| view.reloads_from(path)).cloned() else {
                continue;
            };
            let (token, encoding) = (view.token, view.encoding.encoding);
            view.start_reloading();
            self.load_into(token, path, Some(encoding));
            self.serve(cx, window);
        }
    }
}

impl Program for TextEditor {
    type View = DocumentView;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let session = cx.state_file(STATE).map(Session::new);
        let recent = session.as_ref().map(Session::recent).unwrap_or_default();
        let mut program = Self {
            inbox: Inbox::new()?,
            session,
            recent,
            untitled: 0,
            next_token: 0,
            watch: None,
        };
        let outbox = program.inbox.outbox();
        program.watch = FolderWatch::spawn(Changes::Saved, move |paths| {
            outbox.send(Message::Changed(paths));
        })
        .inspect_err(|error| tracing::warn!("cannot watch documents for changes: {error}"))
        .ok();
        let directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        for argument in arguments {
            if let Some(path) = path_of(&argument, &directory) {
                program.open_path(cx, path);
            }
        }
        Ok(program)
    }

    fn menus(&self, cx: &Cx<Self>) -> Menus {
        let view = cx.focused().and_then(|window| cx.view(window));
        let windowed = view.is_some();
        let find = vec![
            item(text!("Find"), "find")
                .shortcut("Ctrl+F")
                .enabled(windowed),
            item(text!("Find and Replace…"), "find-replace")
                .shortcut("Ctrl+H")
                .enabled(windowed),
            item(text!("Find Next"), "find-next")
                .shortcut("Ctrl+G")
                .enabled(windowed),
            item(text!("Find Previous"), "find-previous")
                .shortcut("Shift+Ctrl+G")
                .enabled(windowed),
            item(text!("Use Selection for Find"), "use-selection").enabled(windowed),
            Entry::separator(),
            item(text!("Go to Line…"), "go-to-line")
                .shortcut("Ctrl+L")
                .enabled(windowed),
        ];
        let documents = cx
            .windows()
            .filter_map(|window| cx.view(window))
            .map(|view| Entry::item(&view.title(), &format!("window:{}", view.token)))
            .collect();
        Menus {
            menus: vec![
                self.file_menu(view),
                edit_submenu(find),
                Self::format_menu(view),
            ],
            window: documents,
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, window: Option<WindowId>, command: &str) {
        match command {
            "new" => return self.new_document(cx),
            "open" => return self.ask_open(cx),
            "clear-recent" => {
                self.recent.clear();
                if let Some(session) = &self.session {
                    session.write_recent(&self.recent);
                }
                return;
            }
            _ => {}
        }
        if let Some(index) = command.strip_prefix("recent:") {
            if let Some(path) = index
                .parse::<usize>()
                .ok()
                .and_then(|index| self.recent.get(index).cloned())
            {
                self.open_path(cx, path);
            }
            return;
        }
        if let Some(token) = command.strip_prefix("window:") {
            if let Some(shown) = token.parse().ok().and_then(|token| self.find(cx, token)) {
                cx.raise(shown, None);
            }
            return;
        }
        if let Some(window) = window.or_else(|| cx.focused())
            && self.document_command(cx, window, command)
        {
            self.serve(cx, window);
        }
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, directory: &Path) {
        for argument in arguments {
            if let Some(path) = path_of(&argument, directory) {
                self.open_path(cx, path);
            }
        }
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        self.new_document(cx);
    }

    fn save_window(&self, cx: &Cx<Self>, window: WindowId) -> Option<Saved> {
        Saved::of(&cx.view(window)?.id)
    }

    fn restore_window(&mut self, cx: &mut Cx<Self>, saved: Saved) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let Some(wanted) = saved.read::<String>() else {
            return;
        };
        let record = session.records().into_iter().find(|(id, _)| *id == wanted);
        if let Some((id, record)) = record {
            self.open_record(cx, &session, id, record);
        }
    }

    fn windows_restored(&mut self, cx: &mut Cx<Self>) {
        self.restore(cx);
    }

    fn changed(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        self.serve(cx, window);
    }

    fn window_closed(&mut self, cx: &mut Cx<Self>, _window: WindowId, view: DocumentView) {
        view.forget();
        let Some(folder) = view.path.as_deref().and_then(Path::parent) else {
            return;
        };
        let shared = cx.windows().any(|window| {
            cx.view(window)
                .is_some_and(|other| other.path.as_deref().and_then(Path::parent) == Some(folder))
        });
        if !shared && let Some(watch) = &self.watch {
            watch.unwatch(folder);
        }
    }

    fn should_close(&mut self, cx: &mut Cx<Self>, window: WindowId) -> bool {
        let Some(view) = Self::view(cx, window) else {
            return true;
        };
        if view.loading || !view.is_edited() || view.is_empty_untitled() {
            return true;
        }
        view.ask_to_save();
        self.serve(cx, window);
        false
    }

    fn should_quit(&mut self, cx: &mut Cx<Self>) -> bool {
        let windows: Vec<WindowId> = cx.windows().collect();
        for window in windows {
            if let Some(view) = Self::view(cx, window) {
                view.flush();
            }
        }
        true
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        let state = bande_xdg::state_home().map(|state| state.join("bande").join(KEPT_DOCUMENTS));
        let desk = Arc::new(OpenWindows(main_loop.clone()));
        Some(Owner::new(APP_ID, PROGRAM).with(domain(desk, state)))
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.inbox.fd()]
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, _index: usize) {
        for message in self.inbox.drain() {
            self.message(cx, message);
        }
    }
}

struct OpenWindows(MainLoop<TextEditor>);

fn shows(view: &DocumentView, identity: Identity) -> bool {
    view.path
        .as_deref()
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|metadata| (metadata.dev(), metadata.ino()) == identity)
}

impl Desk for OpenWindows {
    fn with_view(&self, identity: Identity, errand: Errand) -> Result<bool, Refusal> {
        let ran = self.0.run(move |editor, cx| {
            let windows: Vec<WindowId> = cx.windows().collect();
            let showing = windows
                .into_iter()
                .find(|window| cx.view(*window).is_some_and(|view| shows(view, identity)));
            match showing {
                Some(window) => {
                    errand(TextEditor::view(cx, window));
                    editor.serve(cx, window);
                }
                None => errand(None),
            }
        })?;
        Ok(ran.is_some())
    }
}

fn main() -> ExitCode {
    bande_app::run::<TextEditor>(&INFO)
}

fn style_title(group: &str, key: &str) -> String {
    match (group, key) {
        ("family", "default") => tr!("System"),
        ("family", "serif") => tr!("Serif"),
        ("family", "display") => tr!("Display"),
        ("family", "monospace") => tr!("Monospaced"),
        ("color", "default") => tr!("Automatic"),
        ("color", "red") => tr!("Red"),
        ("color", "orange") => tr!("Orange"),
        ("color", "green") => tr!("Green"),
        ("color", "blue") => tr!("Blue"),
        ("color", "purple") => tr!("Purple"),
        ("color", "brown") => tr!("Brown"),
        ("color", "gray") => tr!("Gray"),
        ("align", "start") => tr!("Align Left"),
        ("align", "center") => tr!("Center"),
        ("align", "end") => tr!("Align Right"),
        ("align", "justify") => tr!("Justify"),
        ("list", "none") => tr!("None"),
        ("list", "bullet") => tr!("Bullets"),
        ("list", "number") => tr!("Numbers"),
        ("heading", "0") => tr!("Body"),
        ("heading", "1") => tr!("Title"),
        ("heading", "2") => tr!("Heading"),
        ("heading", "3") => tr!("Subheading"),
        (_, other) => other.to_owned(),
    }
}
