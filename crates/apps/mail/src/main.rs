mod menus;
mod notices;
mod picker;

use std::cell::RefCell;
use std::os::fd::BorrowedFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Instant, SystemTime};

use accesskit::TreeUpdate;
use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, Saved, Settings, View, WindowId};
use bande_app_settings::{Stored, settings_folder};
use bande_inbox::Inbox;
use bande_intents::{Owner, Refusal as Refused};
use bande_l10n::tr;
use bande_mail::compose::{Draft, MAX_ATTACHMENT, Outgoing, from_mailto, keep_unsent, left_unsent};
use bande_mail::drafts::{Drafts, Heading, Shelf};
use bande_mail::intents::{self, MESSAGE, SHOW_DRAFT, SHOW_MESSAGE, owner, put_back_held};
use bande_mail::message::Attachment;
use bande_mail::portal::choose_save_path;
use bande_mail::settings::{Change, MailSettings, listen};
use bande_mail::store::{AccountId, MessageId, Store};
use bande_mail::ui::{
    COMPOSE_SIZE, ComposeRequest, ComposeView, MESSAGE_SIZE, MailView, MessageView, Mode, Place,
    Request, SETTINGS_SIZE, SettingsView,
};
use bande_mail::worker::Command;
use bande_toolkit::ui::ClipboardRequest;
use bande_toolkit::{
    Appearance, FrameRegions, MenuPlacement, Rect, Scene, TextSystem, Window, WindowError,
    WindowEvent,
};
use bande_xdg::{Apps, config_dirs, data_dirs, path_from_file_uri, replace_file};

use crate::notices::{Announcer, Clicked, Notices};
use crate::picker::{Picked, Picker, Refusal};

const ATTACH_FLAG: &str = "--attach";
const SHARED_FILES: u64 = u64::MAX;
const APP_ID: &str = "org.bande.Mail";
const WINDOW_SIZE: (u32, u32) = (1180, 720);

static INFO: Info = Info {
    id: APP_ID,
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Mail"),
    keys: Keys::Standard,
    settings: Some(Settings {
        title: || tr!("Mail Settings"),
        size: SETTINGS_SIZE,
        view: settings_window,
    }),
};

fn settings_window(appearance: Appearance) -> Box<dyn View> {
    Box::new(SettingsView::new(
        bande_mail_core::accounts::store_path(),
        appearance,
        TextSystem::new(),
    ))
}

fn load_settings() -> MailSettings {
    settings_folder()
        .as_deref()
        .map(MailSettings::load)
        .unwrap_or_default()
}

enum Pane {
    Main(Box<MailView>),
    Compose(Box<ComposeView>),
    Message(Box<MessageView>),
}

impl View for Pane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let full_screen = window.header_height() == 0;
        let (width, height) = window.size();
        match self {
            Self::Main(view) => {
                view.set_full_screen(full_screen);
                let scene = view.scene(width, height);
                window.set_frame_regions(FrameRegions {
                    sidebar: view.sidebar_region(),
                    toolbar: 0.0,
                });
                window.set_header(view.header());
                scene
            }
            Self::Compose(view) => {
                window.set_frame_regions(FrameRegions {
                    sidebar: 0.0,
                    toolbar: 0.0,
                });
                let scene = view.scene(width, height);
                window.set_header(view.header());
                scene
            }
            Self::Message(view) => {
                window.set_frame_regions(FrameRegions {
                    sidebar: 0.0,
                    toolbar: 0.0,
                });
                let scene = view.scene(width, height);
                window.set_header(view.header());
                scene
            }
        }
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        match (self, event) {
            (Self::Main(view), event @ WindowEvent::Drag(_)) => view.dragged(window, &event),
            (Self::Compose(view), event @ WindowEvent::Drag(_)) => view.dragged(window, &event),
            (Self::Main(view), WindowEvent::Input(input)) => {
                let handled = view.handle(&input);
                view.start_text_drag(window);
                handled
            }
            (Self::Compose(view), WindowEvent::Input(input)) => {
                let handled = view.handle(&input);
                view.start_text_drag(window);
                handled
            }
            (Self::Main(view), WindowEvent::Accessibility(request)) => view.perform(&request),
            (Self::Compose(view), WindowEvent::Accessibility(request)) => view.perform(&request),
            (Self::Main(view), WindowEvent::Pasted(text)) => view.pasted(&text),
            (Self::Compose(view), WindowEvent::Pasted(text)) => view.pasted(&text),
            (Self::Compose(view), WindowEvent::PastedTransfer(transfer)) => {
                view.pasted_transfer(&transfer)
            }
            (Self::Main(view), WindowEvent::MenuAction(action)) => view.menu_action(&action),
            (Self::Compose(view), WindowEvent::MenuAction(action)) => view.menu_action(&action),
            (Self::Main(view), WindowEvent::MenuClosed) => view.menu_closed(),
            (Self::Compose(view), WindowEvent::MenuClosed) => view.menu_closed(),
            (Self::Message(view), WindowEvent::Input(input)) => view.handle(&input),
            (Self::Message(view), WindowEvent::Accessibility(request)) => view.perform(&request),
            (Self::Message(view), WindowEvent::MenuAction(action)) => view.menu_action(&action),
            (Self::Message(view), WindowEvent::MenuClosed) => view.menu_closed(),
            _ => false,
        }
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        match self {
            Self::Main(view) => view.set_appearance(appearance),
            Self::Compose(view) => view.set_appearance(appearance),
            Self::Message(view) => view.set_appearance(appearance),
        }
    }

    fn set_active(&mut self, active: bool) {
        match self {
            Self::Main(view) => {
                view.set_window_active(active);
            }
            Self::Message(view) => {
                view.set_window_active(active);
            }
            Self::Compose(_) => {}
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        match self {
            Self::Main(view) => view.fds(),
            Self::Compose(_) => Vec::new(),
            Self::Message(view) => vec![view.fd()],
        }
    }

    fn source_ready(&mut self, _window: &mut Window, _index: usize) -> bool {
        match self {
            Self::Main(view) => view.engine_ready(),
            Self::Compose(_) => false,
            Self::Message(view) => view.arrived(),
        }
    }

    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Main(view) => view.deadline(),
            Self::Compose(view) => view.deadline(),
            Self::Message(view) => view.deadline(),
        }
    }

    fn tick(&mut self, _window: &mut Window, now: Instant) -> bool {
        match self {
            Self::Compose(view) => view.autosave(now),
            Self::Main(view) => view.tick(now),
            Self::Message(_) => {}
        }
        true
    }

    fn animating(&self) -> bool {
        match self {
            Self::Main(view) => view.animating(),
            Self::Compose(view) => view.animating(),
            Self::Message(view) => view.animating(),
        }
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        match self {
            Self::Main(view) => Some(view.accessibility()),
            Self::Compose(view) => Some(view.accessibility()),
            Self::Message(view) => Some(view.accessibility()),
        }
    }

    fn text_input_area(&self) -> Option<Rect> {
        match self {
            Self::Main(view) => view.text_input_area(),
            Self::Compose(view) => view.text_input_area(),
            Self::Message(view) => view.text_input_area(),
        }
    }
}

const MESSAGE_MIME: &str = "message/rfc822";

fn app_wide(command: &str) -> bool {
    matches!(command, "compose" | "add-account" | "get-mail") || command.starts_with("compose-to:")
}

fn shows_alone(apps: &Apps, argument: &str, directory: &Path) -> bool {
    argument.starts_with(SHOW_DRAFT) || message_file(apps, argument, directory).is_some()
}

fn message_file(apps: &Apps, argument: &str, directory: &Path) -> Option<PathBuf> {
    let path = match argument.starts_with("file:") {
        true => path_from_file_uri(argument)?,
        false => directory.join(argument),
    };
    (apps.mime_for(&path) == MESSAGE_MIME).then(|| std::fs::canonicalize(&path).unwrap_or(path))
}

struct Mail {
    store_path: PathBuf,
    main: Option<WindowId>,
    parked: Option<Box<MailView>>,
    apps: Option<Apps>,
    picker: Picker,
    changes: Inbox<Change>,
    notices: Notices,
    drafts: RefCell<Listed>,
}

/// The drafts on this computer as the File menu lists them, and when their folder last changed.
#[derive(Default)]
struct Listed {
    changed: Option<SystemTime>,
    drafts: Vec<(String, String)>,
}

fn save_attachment(name: String, data: Vec<u8>, announcer: Announcer) {
    let spawned = std::thread::Builder::new()
        .name("save-attachment".to_owned())
        .spawn(
            move || match choose_save_path(&tr!("Save Attachment"), &name) {
                Ok(Some(path)) => {
                    if let Err(error) = replace_file(&path, &data) {
                        tracing::warn!("cannot save {}: {error}", path.display());

                        announcer.announce(
                            tr!(
                                "The attachment couldn’t be saved: {error}",
                                error = error.to_string()
                            ),
                            name,
                            false,
                            None,
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!("cannot choose where to save {name}: {error}"),
            },
        );
    if let Err(error) = spawned {
        tracing::warn!("cannot save an attachment: {error}");
    }
}

fn keep_locally(outgoing: &Outgoing) {
    if let Err(error) = keep_unsent(outgoing) {
        tracing::warn!("cannot keep the unsent message: {error}");
    }
}

fn main_view<'a>(
    cx: &'a mut Cx<Mail>,
    main: Option<WindowId>,
    parked: &'a mut Option<Box<MailView>>,
) -> Option<&'a mut MailView> {
    match main.and_then(|main| cx.window(main)) {
        Some((_, Pane::Main(view))) => Some(view),
        _ => parked.as_deref_mut(),
    }
}

fn show_main(cx: &mut Cx<Mail>, mut view: Box<MailView>) -> Result<WindowId, WindowError> {
    let title = view.title();
    cx.open(Kind::Main, &title, WINDOW_SIZE, |appearance| {
        view.set_appearance(appearance);
        Pane::Main(view)
    })
}

impl Mail {
    fn apps(&mut self) -> &Apps {
        self.apps
            .get_or_insert_with(|| Apps::load(data_dirs(), &config_dirs()))
    }

    fn open_compose(&mut self, cx: &mut Cx<Self>, outgoing: Outgoing) -> Option<WindowId> {
        let (senders, bcc_field, known) = main_view(cx, self.main, &mut self.parked)
            .map(|view| {
                (
                    view.accounts(),
                    view.settings().bcc_field,
                    view.correspondents(),
                )
            })
            .unwrap_or_default();
        let mut view = ComposeView::new(
            outgoing,
            senders,
            bcc_field,
            known,
            Appearance::default().palette(),
            TextSystem::new(),
        );
        let title = view.title();
        let opened = cx.open(
            Kind::Secondary("compose"),
            &title,
            COMPOSE_SIZE,
            |appearance| {
                view.set_appearance(appearance);
                Pane::Compose(Box::new(view))
            },
        );
        opened
            .inspect_err(|error| tracing::warn!("cannot open a message window: {error}"))
            .ok()
    }

    fn open_arguments(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, directory: &Path) {
        if arguments.first().is_some_and(|flag| flag == ATTACH_FLAG) {
            let paths = arguments.into_iter().skip(1).map(PathBuf::from).collect();
            self.picker.read(SHARED_FILES, paths);
            return;
        }
        for argument in arguments {
            if let Some(token) = argument.strip_prefix(SHOW_DRAFT) {
                self.open_draft(cx, token);
                continue;
            }
            if let Some(token) = argument.strip_prefix(SHOW_MESSAGE) {
                self.show_named(cx, token);
                continue;
            }
            match message_file(self.apps(), &argument, directory) {
                Some(path) => self.open_message(cx, path),
                None => self.open_argument(cx, &argument),
            }
        }
    }

    fn open_draft(&mut self, cx: &mut Cx<Self>, token: &str) {
        let read = Drafts::open().and_then(|drafts| {
            let path = drafts.path(token, Shelf::Drafts);
            Ok(drafts
                .read(token, Shelf::Drafts)?
                .map(|outgoing| (path, outgoing)))
        });
        let (path, outgoing) = match read {
            Ok(Some(found)) => found,
            Ok(None) => return tracing::warn!("the draft to show is gone"),
            Err(error) => return tracing::warn!("cannot show the draft: {error}"),
        };
        match composing(cx, &path).and_then(|window| cx.window(window)) {
            Some((window, _)) => {
                if let Err(error) = window
                    .activation_token(APP_ID)
                    .and_then(|token| window.activate(&token))
                {
                    tracing::warn!("cannot raise the draft: {error}");
                }
            }
            None => {
                self.open_compose(cx, outgoing);
            }
        }
    }

    fn show_named(&mut self, cx: &mut Cx<Self>, token: &str) {
        let named = Store::open(&self.store_path).and_then(|store| store.named_message(token));
        let id = match named {
            Ok(Some(id)) => id,
            Ok(None) => return tracing::warn!("the message to show is gone"),
            Err(error) => return tracing::warn!("cannot show the message: {error}"),
        };
        if let Some(view) = main_view(cx, self.main, &mut self.parked) {
            view.show_message_quietly(id);
        }
        match self.main {
            Some(main) => self.serve(cx, main),
            None => self.reopen(cx),
        }
    }

    fn local_drafts(&self) -> Vec<(String, String)> {
        let drafts = match Drafts::open() {
            Ok(drafts) => drafts,
            Err(error) => {
                tracing::warn!("cannot list the drafts on this computer: {error}");
                return Vec::new();
            }
        };
        let changed = std::fs::metadata(drafts.folder())
            .and_then(|metadata| metadata.modified())
            .ok();
        let mut listed = self.drafts.borrow_mut();
        if changed.is_none() || listed.changed != changed {
            listed.drafts = match drafts.headings(Shelf::Drafts) {
                Ok(headings) => headings.into_iter().map(heading).collect(),
                Err(error) => {
                    tracing::warn!("cannot list the drafts on this computer: {error}");
                    Vec::new()
                }
            };
            listed.changed = changed;
        }
        listed.drafts.clone()
    }

    fn intents_changed(&mut self, cx: &mut Cx<Self>, accounts: Vec<AccountId>) {
        if let Some(view) = main_view(cx, self.main, &mut self.parked) {
            for account in accounts {
                view.send_command(account, Command::Flush);
            }
            view.reload();
        }
        self.serve_main(cx);
    }

    fn open_message(&mut self, cx: &mut Cx<Self>, path: PathBuf) {
        let windows: Vec<WindowId> = cx.windows().collect();
        let shown = windows.into_iter().find(
            |window| matches!(cx.view(*window), Some(Pane::Message(view)) if view.path() == path),
        );
        if let Some((window, _)) = shown.and_then(|shown| cx.window(shown)) {
            if let Err(error) = window
                .activation_token(APP_ID)
                .and_then(|token| window.activate(&token))
            {
                tracing::warn!("cannot raise the message: {error}");
            }
            return;
        }
        let settings = main_view(cx, self.main, &mut self.parked)
            .map(|view| view.settings().clone())
            .unwrap_or_else(load_settings);
        let created = MessageView::new(
            path,
            &self.store_path,
            settings,
            Appearance::default().palette(),
            TextSystem::new(),
        );
        let mut view = match created {
            Ok(view) => view,
            Err(error) => {
                tracing::warn!("cannot open a message: {error}");
                self.notices.announcer().announce(
                    tr!(
                        "The message couldn’t be opened: {error}",
                        error = error.to_string()
                    ),
                    String::new(),
                    false,
                    None,
                );
                return;
            }
        };
        let title = view.title();
        let opened = cx.open(
            Kind::Secondary("message"),
            &title,
            MESSAGE_SIZE,
            |appearance| {
                view.set_appearance(appearance);
                Pane::Message(Box::new(view))
            },
        );
        if let Err(error) = opened {
            tracing::warn!("cannot open a message window: {error}");
        }
    }

    fn open_argument(&mut self, cx: &mut Cx<Self>, argument: &str) {
        if let Some(message) = argument
            .strip_prefix(bande_mail::offer::MESSAGE_ARGUMENT)
            .and_then(|message| message.parse().ok())
        {
            if let Some(view) = main_view(cx, self.main, &mut self.parked) {
                view.show_message(message);
            }
            self.serve_main(cx);
            return;
        }
        if let Some(draft) = from_mailto(argument) {
            if let Some(view) = main_view(cx, self.main, &mut self.parked) {
                view.compose(draft);
            }
            self.serve_main(cx);
        }
    }

    fn open_url(&mut self, cx: &mut Cx<Self>, window: WindowId, url: &str) {
        if from_mailto(url).is_some() {
            self.open_argument(cx, url);
            return;
        }
        self.open_target(cx, window, url);
    }

    fn add_contact(&mut self, cx: &mut Cx<Self>, window: WindowId, address: &str) {
        let token = cx.window(window).and_then(|(window, _)| {
            window
                .activation_token(APP_ID)
                .map_err(|error| tracing::warn!("cannot get an activation token: {error}"))
                .ok()
        });
        let Some(contacts) = self.apps().find("org.bande.Contacts.desktop").cloned() else {
            return tracing::warn!("Contacts is not installed");
        };
        let arguments = ["--add".to_owned(), address.to_owned()];
        if let Err(error) =
            bande_xdg::launch_with_arguments(&contacts, &arguments, token.as_deref())
        {
            tracing::warn!("cannot open Contacts: {error}");
        }
    }

    fn open_target(&mut self, cx: &mut Cx<Self>, window: WindowId, target: &str) {
        let token = cx.window(window).and_then(|(window, _)| {
            window
                .activation_token(APP_ID)
                .map_err(|error| tracing::warn!("cannot get an activation token: {error}"))
                .ok()
        });
        if let Err(error) = bande_xdg::open_with(self.apps(), target, token.as_deref()) {
            tracing::warn!("cannot open {target}: {error}");
        }
    }

    fn attach(&mut self, cx: &mut Cx<Self>, token: u64, picked: Vec<Picked>) {
        let mut attachments = Vec::new();
        let mut refused = Vec::new();
        for item in picked {
            match item {
                Picked::File(path, data) => {
                    let mime = self.apps().mime_for(&path);
                    let name = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "attachment".to_owned());
                    attachments.push(Attachment { name, mime, data });
                }
                Picked::Refused(path, reason) => refused.push((path, reason)),
            }
        }
        let refusal = (!refused.is_empty()).then(|| {
            refused
                .iter()
                .map(|(path, reason)| refusal(path, *reason))
                .collect::<Vec<_>>()
                .join("\n")
        });
        if token == SHARED_FILES {
            let before: Vec<WindowId> = cx.windows().collect();
            if let Some(view) = main_view(cx, self.main, &mut self.parked) {
                view.compose(Draft {
                    attachments,
                    ..Draft::default()
                });
            }
            self.serve_main(cx);
            let Some(refusal) = refusal else {
                return;
            };
            let windows: Vec<WindowId> = cx.windows().collect();
            let opened = windows.into_iter().find(|window| {
                !before.contains(window) && matches!(cx.view(*window), Some(Pane::Compose(_)))
            });
            match opened {
                Some(window) => {
                    if let Some((_, Pane::Compose(view))) = cx.window(window) {
                        view.show_error(&refusal);
                    }
                    refresh(cx, window);
                }
                None => {
                    tracing::warn!("{refusal}");
                    self.notices
                        .announcer()
                        .announce(refusal, String::new(), false, None);
                }
            }
            return;
        }
        let windows: Vec<WindowId> = cx.windows().collect();
        let Some(window) = windows.into_iter().find(
            |window| matches!(cx.view(*window), Some(Pane::Compose(view)) if view.token() == token),
        ) else {
            return;
        };
        if let Some((_, Pane::Compose(view))) = cx.window(window) {
            view.add_attachments(attachments);
            if let Some(refusal) = refusal {
                view.show_error(&refusal);
            }
        }
        refresh(cx, window);
    }

    fn serve_compose(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let Some((shown, Pane::Compose(view))) = cx.window(window) else {
            return;
        };
        let requests = view.take_requests();
        let sent = view.take_sent();
        let discarded = view.take_discarded();
        let finished = view.finished();
        let token = view.token();
        for request in requests {
            let result = match request {
                ComposeRequest::ChooseFiles => {
                    self.picker.pick(token, tr!("Attach Files"));
                    Ok(())
                }
                ComposeRequest::Attach(paths) => {
                    self.picker.read(token, paths);
                    Ok(())
                }
                ComposeRequest::ShowMenu(menu, at) => {
                    shown.show_menu(menu, MenuPlacement::AtPoint(at))
                }
                ComposeRequest::Clipboard(ClipboardRequest::Paste)
                    if shown.clipboard_has_uris() =>
                {
                    shown.paste_transfer()
                }
                ComposeRequest::Clipboard(request) => shown.serve_clipboard(request),
            };
            if let Err(error) = result {
                tracing::warn!("cannot serve the message window: {error}");
            }
        }
        if let Some(outgoing) = sent {
            keep_locally(&outgoing);
            let delivered =
                main_view(cx, self.main, &mut self.parked).is_some_and(|main| main.send(outgoing));
            if !delivered {
                tracing::warn!("no account sends from this address");
            }
        }
        if let Some(draft) = discarded
            && let Some(main) = main_view(cx, self.main, &mut self.parked)
        {
            main.discard_draft(&draft);
        }
        if finished {
            self.keep_draft(cx, window);
            cx.close(window);
        } else {
            refresh(cx, window);
        }
    }

    fn serve_main(&mut self, cx: &mut Cx<Self>) {
        if self.parked.as_ref().is_some_and(|view| view.has_sheet()) {
            self.show_viewer(cx);
        }
        if let Some(main) = self.main {
            return self.serve(cx, main);
        }
        let requests = self
            .parked
            .as_mut()
            .map(|view| view.take_requests())
            .unwrap_or_default();
        for request in requests {
            match request {
                Request::Compose(outgoing) => {
                    self.open_compose(cx, *outgoing);
                }
                Request::Notify {
                    summary,
                    body,
                    sound,
                    message,
                } => self
                    .notices
                    .announcer()
                    .announce(summary, body, sound, message),
                Request::NotSent { error, outgoing } => {
                    if let Some(opened) = self.open_compose(cx, *outgoing)
                        && let Some((_, Pane::Compose(view))) = cx.window(opened)
                    {
                        view.show_error(&error);
                    }
                }
                _ => {}
            }
        }
        self.show_unread(cx);
    }

    fn show_unread(&mut self, cx: &mut Cx<Self>) {
        let unread =
            main_view(cx, self.main, &mut self.parked).map_or(0, |view| view.taskbar_count());
        self.notices
            .set_badge(u32::try_from(unread).unwrap_or(u32::MAX));
    }

    fn open_clicked(&mut self, cx: &mut Cx<Self>, clicked: Clicked) {
        if let Some(message) = clicked.message
            && let Some(view) = main_view(cx, self.main, &mut self.parked)
        {
            view.show_message(message);
        }
        match self.main {
            Some(main) => {
                cx.raise(main, clicked.token);
                self.serve(cx, main);
            }
            None => self.reopen(cx),
        }
    }

    fn serve(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let requests = match cx.window(window) {
            Some((_, Pane::Main(view))) => view.take_requests(),
            Some((_, Pane::Message(view))) => view.take_requests(),
            Some((_, Pane::Compose(_))) => return self.serve_compose(cx, window),
            None => return,
        };
        for request in requests {
            match request {
                Request::Compose(outgoing) => {
                    self.open_compose(cx, *outgoing);
                }
                Request::OpenSettings => cx.open_settings(),
                Request::OpenMessage(path) => self.open_message(cx, path),
                Request::Attach(paths) => self.picker.read(SHARED_FILES, paths),
                Request::OpenLink(url) => self.open_url(cx, window, &url),
                Request::AddContact(address) => self.add_contact(cx, window, &address),
                Request::OpenAttachment(path) => {
                    self.open_target(cx, window, &path.to_string_lossy())
                }
                Request::SaveAttachment(name, data) => {
                    save_attachment(name, data, self.notices.announcer().clone())
                }
                Request::Notify {
                    summary,
                    body,
                    sound,
                    message,
                } => self
                    .notices
                    .announcer()
                    .announce(summary, body, sound, message),
                Request::NotSent { error, outgoing } => {
                    if let Some(opened) = self.open_compose(cx, *outgoing)
                        && let Some((_, Pane::Compose(view))) = cx.window(opened)
                    {
                        view.show_error(&error);
                    }
                }
                Request::ShowMenu(menu, at) => {
                    if let Some((shown, _)) = cx.window(window)
                        && let Err(error) = shown.show_menu(menu, MenuPlacement::AtPoint(at))
                    {
                        tracing::warn!("cannot show the menu: {error}");
                    }
                }
                Request::Clipboard(request) => {
                    if let Some((shown, _)) = cx.window(window)
                        && let Err(error) = shown.serve_clipboard(request)
                    {
                        tracing::warn!("cannot use the clipboard: {error}");
                    }
                }
            }
        }
        refresh(cx, window);
        self.show_unread(cx);
    }

    fn keep_draft(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        let unsent = match cx.window(window) {
            Some((_, Pane::Compose(view))) => {
                let unsent = view.unsent();
                if unsent.is_none() {
                    view.discard_unsent();
                }
                unsent
            }
            _ => None,
        };
        let Some(outgoing) = unsent else {
            return;
        };
        keep_locally(&outgoing);
        if !main_view(cx, self.main, &mut self.parked).is_some_and(|main| main.save_draft(outgoing))
        {
            tracing::warn!("no account keeps drafts for this address");
        }
    }

    fn show_viewer(&mut self, cx: &mut Cx<Self>) {
        if self.main.is_none() {
            return self.reopen(cx);
        }
        if let Some((window, _)) = self.main.and_then(|main| cx.window(main))
            && let Err(error) = window
                .activation_token(APP_ID)
                .and_then(|token| window.activate(&token))
        {
            tracing::warn!("cannot raise the viewer: {error}");
        }
    }

    fn apply(&mut self, cx: &mut Cx<Self>, change: Change) {
        if change == Change::AddAccount {
            self.show_viewer(cx);
        }
        let Some(view) = main_view(cx, self.main, &mut self.parked) else {
            return;
        };
        match change {
            Change::Settings => view.set_settings(load_settings()),
            Change::Accounts => view.accounts_changed(),
            Change::Remove(id) => view.remove_account(id),
            Change::AddAccount => view.present_setup(Mode::Address),
        }
        if let Some(main) = self.main {
            self.serve(cx, main);
        }
    }

    fn finish(&mut self, cx: &mut Cx<Self>) {
        let windows: Vec<WindowId> = cx.windows().collect();
        for window in windows {
            self.keep_draft(cx, window);
            if let Some((_, Pane::Message(view))) = cx.window(window) {
                view.finish();
            }
        }
        if let Some(view) = main_view(cx, self.main, &mut self.parked) {
            view.finish();
        }
    }
}

fn heading(heading: Heading) -> (String, String) {
    let subject = match heading.subject.trim() {
        "" => tr!("New Message"),
        subject => subject.to_owned(),
    };
    let title = match heading.by_agent {
        Some(agent) => tr!(
            "{subject} — written by {agent}",
            subject = subject,
            agent = agent
        ),
        None => subject,
    };
    (heading.token, title)
}

fn composing(cx: &Cx<Mail>, path: &Path) -> Option<WindowId> {
    cx.windows().find(|window| {
        matches!(cx.view(*window), Some(Pane::Compose(view)) if view.kept_at() == Some(path))
    })
}

struct Running(MainLoop<Mail>);

impl intents::Program for Running {
    fn changed(&self, accounts: Vec<AccountId>) -> Result<bool, Refused> {
        let ran = self
            .0
            .run(move |mail, cx| mail.intents_changed(cx, accounts))?;
        Ok(ran.is_some())
    }

    fn selected(&self) -> Result<Option<MessageId>, Refused> {
        let selected = self
            .0
            .run(|mail, cx| match mail.main.and_then(|main| cx.view(main)) {
                Some(Pane::Main(view)) => view.selected(),
                _ => None,
            })?;
        Ok(selected.flatten())
    }

    fn is_open(&self, path: PathBuf) -> Result<bool, Refused> {
        let open = self.0.run(move |_, cx| composing(cx, &path).is_some())?;
        Ok(open.unwrap_or(false))
    }

    fn launch(&self, arguments: Vec<String>) -> Result<(), Refused> {
        self.0.launch(arguments)
    }
}

fn refresh(cx: &mut Cx<Mail>, window: WindowId) {
    if let Some((shown, pane)) = cx.window(window) {
        let (cursor, title) = match pane {
            Pane::Main(view) => (view.cursor(), view.title()),
            Pane::Compose(view) => (view.cursor(), view.title()),
            Pane::Message(view) => (view.cursor(), view.title()),
        };
        shown.set_cursor(cursor);
        shown.set_title(&title);
        shown.request_redraw();
    }
    cx.refresh_menus();
}

impl Program for Mail {
    type View = Pane;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let store_path = bande_mail_core::accounts::store_path()?;
        let mut view = MailView::new(
            store_path.clone(),
            load_settings(),
            Appearance::default().palette(),
            TextSystem::new(),
        )?;
        let changes = Inbox::new()?;
        listen(changes.outbox());
        match (Drafts::open(), cx.session()) {
            (Ok(drafts), Some(session)) => put_back_held(&drafts, session),
            (Err(error), _) => tracing::warn!("cannot read the drafts on this computer: {error}"),
            (Ok(_), None) => {}
        }
        view.start();
        let apps = Apps::load(data_dirs(), &config_dirs());
        let directory = std::env::current_dir().unwrap_or_default();
        let only_messages = arguments
            .iter()
            .all(|argument| shows_alone(&apps, argument, &directory));
        let (main, parked) = match only_messages {
            true => (None, Some(Box::new(view))),
            false => (Some(show_main(cx, Box::new(view))?), None),
        };
        let mut mail = Self {
            store_path,
            main,
            parked,
            apps: Some(apps),
            picker: Picker::new()?,
            changes,
            notices: Notices::start(APP_ID, cx.session())?,
            drafts: RefCell::default(),
        };
        mail.open_arguments(cx, arguments, &directory);
        if let Some(main) = main {
            mail.serve(cx, main);
        }
        for outgoing in left_unsent() {
            let outgoing = match main_view(cx, mail.main, &mut mail.parked) {
                Some(view) => view.recover(outgoing),
                None => outgoing,
            };
            mail.open_compose(cx, outgoing);
        }
        mail.show_unread(cx);
        Ok(mail)
    }

    fn menus(&self, cx: &Cx<Self>) -> Menus {
        let view = match self.main.and_then(|main| cx.view(main)) {
            Some(Pane::Main(view)) => Some(view.as_ref()),
            _ => self.parked.as_deref(),
        };
        let focused = cx.focused().and_then(|window| cx.view(window));
        if let Some(Pane::Message(message)) = focused {
            return Menus {
                menus: menus::message_menus(message.printable().is_some()),
                window: menus::window_menu(),
            };
        }
        let shown = menus::Shown {
            viewer: self.main.is_some(),
            windowed: cx.windows().next().is_some(),
            composing: matches!(focused, Some(Pane::Compose(_))),
            drafts: self.local_drafts(),
        };
        Menus {
            menus: view
                .map(|view| menus::app_menus(view, shown))
                .unwrap_or_default(),
            window: menus::window_menu(),
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, window: Option<WindowId>, command: &str) {
        if command == menus::VIEWER {
            return self.show_viewer(cx);
        }
        if let Some(token) = command.strip_prefix(menus::OPEN_DRAFT) {
            return self.open_draft(cx, token);
        }
        if command == bande_app_menu::PRINT {
            let printable = match window.and_then(|window| cx.view(window)) {
                Some(Pane::Message(message)) => message.printable(),
                _ => main_view(cx, self.main, &mut self.parked).and_then(|view| view.printable()),
            };
            if let Some((title, text)) = printable {
                cx.print(&title, bande_app::text_document(text, false));
            }
            return;
        }
        let (handled, message) = match window.and_then(|window| cx.window(window)) {
            Some((_, Pane::Main(view))) => (view.menu_action(command), false),
            Some((_, Pane::Compose(view))) => (view.menu_action(command), false),
            Some((_, Pane::Message(view))) => (view.menu_action(command), true),
            None => (false, false),
        };
        let reaches_main = !message || app_wide(command);
        if !handled && reaches_main && (window.is_none() || window != self.main) {
            if let Some(view) = main_view(cx, self.main, &mut self.parked) {
                view.menu_action(command);
            }
            self.serve_main(cx);
        }
        if command == "bcc-field" {
            let shown = main_view(cx, self.main, &mut self.parked)
                .is_some_and(|view| view.settings().bcc_field);
            let windows: Vec<WindowId> = cx.windows().collect();
            for window in windows {
                if let Some((_, Pane::Compose(view))) = cx.window(window) {
                    view.set_bcc_field(shown);
                    refresh(cx, window);
                }
            }
        }
        if let Some(window) = window {
            self.serve(cx, window);
        }
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, directory: &Path) {
        self.open_arguments(cx, arguments, directory);
    }

    fn changed(&mut self, cx: &mut Cx<Self>, window: WindowId) {
        self.serve(cx, window);
    }

    fn should_close(&mut self, cx: &mut Cx<Self>, window: WindowId) -> bool {
        if Some(window) != self.main {
            self.keep_draft(cx, window);
        }
        true
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        let Some(view) = self.parked.take() else {
            return;
        };
        match show_main(cx, view) {
            Ok(main) => {
                self.main = Some(main);
                self.serve(cx, main);
            }
            Err(error) => tracing::warn!("cannot open the viewer: {error}"),
        }
    }

    fn save_window(&self, cx: &Cx<Self>, window: WindowId) -> Option<Saved> {
        match cx.view(window)? {
            Pane::Main(view) => Saved::of(&view.place().key()),
            Pane::Compose(_) | Pane::Message(_) => None,
        }
    }

    fn restore_window(&mut self, cx: &mut Cx<Self>, saved: Saved) {
        if let Some(place) = saved.read::<String>().and_then(|key| Place::from_key(&key))
            && let Some(view) = self.parked.as_deref_mut()
        {
            view.choose_place(place);
        }
        self.reopen(cx);
    }

    fn window_closed(&mut self, _cx: &mut Cx<Self>, window: WindowId, view: Pane) {
        match view {
            Pane::Main(view) if self.main == Some(window) => {
                self.main = None;
                self.parked = Some(view);
            }
            Pane::Message(mut view) => view.finish(),
            _ => {}
        }
    }

    fn should_quit(&mut self, cx: &mut Cx<Self>) -> bool {
        self.finish(cx);
        true
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        Some(owner(Running(main_loop.clone())))
    }

    fn current(&self, cx: &Cx<Self>, kind: &str) -> Vec<String> {
        let selected = match self
            .main
            .filter(|_| kind == MESSAGE)
            .and_then(|main| cx.view(main))
        {
            Some(Pane::Main(view)) => view.selected(),
            _ => None,
        };
        let Some(id) = selected else {
            return Vec::new();
        };
        match Store::open(&self.store_path).and_then(|store| store.message_token(id)) {
            Ok(token) => token
                .map(|token| format!("{MESSAGE}:{token}"))
                .into_iter()
                .collect(),
            Err(error) => {
                tracing::warn!("cannot name the selected message: {error}");
                Vec::new()
            }
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        let mut sources = vec![self.changes.fd(), self.picker.fd(), self.notices.fd()];
        if let Some(view) = &self.parked {
            sources.extend(view.fds());
        }
        sources
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, index: usize) {
        if index == 0 {
            for change in self.changes.drain() {
                self.apply(cx, change);
            }
            return;
        }
        if index == 2 {
            for clicked in self.notices.clicked() {
                self.open_clicked(cx, clicked);
            }
            return;
        }
        if index > 2 {
            if let Some(view) = &mut self.parked {
                view.engine_ready();
            }
            return self.serve_main(cx);
        }
        for (token, picked) in self.picker.take() {
            self.attach(cx, token, picked);
        }
    }
}

fn main() -> ExitCode {
    bande_app::run::<Mail>(&INFO)
}

fn refusal(path: &Path, reason: Refusal) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match reason {
        Refusal::TooLarge => tr!(
            "{name} is larger than {limit} and was not attached.",
            name = name,
            limit = bande_fs::format_size(MAX_ATTACHMENT)
        ),
        Refusal::Folder => tr!("{name} is a folder and was not attached.", name = name),
        Refusal::Unreadable => tr!(
            "{name} could not be read and was not attached.",
            name = name
        ),
    }
}
