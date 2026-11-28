use std::collections::{HashMap, HashSet};
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::Instant;

use bande_datetime::DateFormats;

use crate::{Request, Screen, Sender};
use bande_inbox::{Inbox, Outbox};
use bande_notify::client::NotificationsProxy;
use bande_notify::{BUS_NAME, Picture, Presentation};
use bande_toolkit::{
    App, Edges, Image, KeyboardFocus, LayerKind, LayerOptions, Panel, Radius, Rect, Role, Scene,
    TextSystem, Window, WindowEvent, report,
};
use bande_xdg::{
    DesktopEntry, ICON_THEMES, Locale, applications, current_desktops, data_dirs, find_app,
    find_icon, launch, notifying_app, notifying_app_name, path_from_file_uri, running_app,
};
use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;

const ICON_PIXELS: u32 = 64;
const MAX_CACHED_PICTURES: usize = 64;

enum Message {
    Presentation(Presentation),
    Focus { app: String, token: String },
}

enum Outgoing {
    Activate {
        id: u32,
        action: String,
        token: String,
        app: String,
    },
    Call(Request),
}

pub struct Notifications {
    screen: Screen,
    inbox: Inbox<Message>,
    outgoing: mpsc::Sender<Outgoing>,
    entries: Vec<DesktopEntry>,
    region: Option<Option<Vec<Rect>>>,
    keyboard: Option<bool>,
    hide_pending: bool,
    margins: (u32, u32),
    reshape_pending: bool,
    next_refresh: Option<Instant>,
}

fn image_named(name: &str, directories: &[PathBuf]) -> Option<Image> {
    let path = if name.starts_with('/') {
        Some(PathBuf::from(name))
    } else if name.starts_with("file:") {
        path_from_file_uri(name)
    } else {
        find_icon(name, ICON_PIXELS, &ICON_THEMES, directories)
    };
    path.and_then(|path| Image::load(&path, ICON_PIXELS))
}

fn installed_apps() -> Vec<DesktopEntry> {
    applications(
        &data_dirs(),
        Locale::from_env().as_ref(),
        &current_desktops(),
    )
}

fn sender_lookup(
    mut entries: Vec<DesktopEntry>,
) -> impl FnMut(&bande_notify::Notification, &str) -> Sender {
    let mut unknown: HashSet<String> = HashSet::new();
    let mut icons: HashMap<String, Option<Image>> = HashMap::new();
    let mut pictures: HashMap<u32, (Picture, Option<Image>)> = HashMap::new();
    let directories = data_dirs();
    move |notification, group| {
        let picture = notification.picture.as_ref().and_then(|picture| {
            if let Picture::File(name) = picture {
                if icons.len() >= MAX_CACHED_PICTURES && !icons.contains_key(name) {
                    icons.clear();
                }
                return icons
                    .entry(name.clone())
                    .or_insert_with(|| image_named(name, &directories))
                    .clone();
            }
            match pictures.get(&notification.id) {
                Some((known, image)) if known == picture => image.clone(),
                _ => {
                    let image = match picture {
                        Picture::Pixels {
                            width,
                            height,
                            rgba,
                        } => Image::from_rgba(*width, *height, rgba.clone()),
                        Picture::File(_) => None,
                    };
                    if pictures.len() >= MAX_CACHED_PICTURES {
                        pictures.clear();
                    }
                    pictures.insert(notification.id, (picture.clone(), image.clone()));
                    image
                }
            }
        });
        if notifying_app(&entries, group, &notification.app_name).is_none()
            && unknown.len() < MAX_CACHED_PICTURES
            && unknown.insert(group.to_owned())
        {
            entries = installed_apps();
        }
        let entry = notifying_app(&entries, group, &notification.app_name);
        let name = notifying_app_name(&entries, group, &notification.app_name);
        let icon = [
            entry.and_then(|entry| entry.icon.as_deref()),
            Some(notification.app_icon.as_str()).filter(|icon| !icon.is_empty()),
        ]
        .into_iter()
        .flatten()
        .find_map(|icon_name| {
            icons
                .entry(icon_name.to_owned())
                .or_insert_with(|| image_named(icon_name, &directories))
                .clone()
        });
        Sender {
            name,
            icon,
            picture,
        }
    }
}

impl Notifications {
    fn sync(&mut self, window: &mut Window) {
        let now = Instant::now();
        let visible = self.screen.visible(now) || self.screen.animating(now);
        if visible && !window.is_visible() {
            self.reshape(window, (0, 0));
            report("show the notifications", window.show());
            self.region = None;
            self.keyboard = None;
        }
        if window.is_visible() {
            self.follow_display(window);
            self.reshape(window, self.screen.surface_margins(now));
        }
        self.hide_pending = !visible && window.is_visible();
        let region = self.screen.input_region();
        if self.region.as_ref() != Some(&region) {
            window.set_input_region(region.as_deref());
            self.region = Some(region);
        }
        let keyboard = self.screen.wants_keyboard();
        if self.keyboard != Some(keyboard) {
            let focus = if keyboard {
                KeyboardFocus::Exclusive
            } else {
                KeyboardFocus::None
            };
            report("change keyboard focus", window.set_keyboard_focus(focus));
            self.keyboard = Some(keyboard);
        }
        self.next_refresh = self
            .screen
            .is_open()
            .then(|| self.screen.next_age_change(now))
            .flatten();
        window.request_redraw();
    }

    fn follow_display(&mut self, window: &Window) {
        let (width, height) = window.size();
        let (left, right) = self.margins;
        self.screen.set_size(width + left + right, height);
    }

    fn reshape(&mut self, window: &mut Window, margins: (u32, u32)) {
        self.reshape_pending = false;
        if margins == self.margins {
            return;
        }
        let side = |margin: u32| i32::try_from(margin).unwrap_or(i32::MAX);
        let (width, _) = window.size();
        let display = width + self.margins.0 + self.margins.1;
        window.set_layer_margins(0, side(margins.1), 0, side(margins.0));
        self.margins = margins;
        self.screen.set_margins(margins);
        if display.saturating_sub(margins.0 + margins.1) != width {
            report("fit the notifications", window.set_layer_size((0, 0)));
        }
        self.region = None;
        window.request_redraw();
    }

    fn carry_out(&mut self, window: &mut Window) {
        for request in self.screen.take_requests() {
            let outgoing = match request {
                Request::Activate { id, action, group } => {
                    let token = window.activation_token(&group).unwrap_or_default();
                    Outgoing::Activate {
                        id,
                        action,
                        token,
                        app: group,
                    }
                }
                request => Outgoing::Call(request),
            };
            let _ = self.outgoing.send(outgoing);
        }
        self.sync(window);
    }

    fn focus(&self, window: &mut Window, app: &str, token: &str) {
        if let Some(running) = running_app(&self.entries, &window.running_apps(), app) {
            report("bring the app forward", window.reopen_app(running));
            return;
        }
        if let Some(entry) = find_app(&self.entries, app) {
            let token = Some(token).filter(|token| !token.is_empty());
            if let Err(error) = launch(entry, token) {
                tracing::warn!("cannot open {}: {error}", entry.name);
            }
        }
    }
}

impl App for Notifications {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let now = Instant::now();
        self.follow_display(window);
        self.screen.settle(now);
        if !self.screen.visible(now) && !self.screen.animating(now) {
            self.hide_pending = true;
        } else if self.screen.surface_margins(now) != self.margins {
            self.reshape_pending = true;
        }
        let backdrop = self.screen.backdrop(now);
        if backdrop.is_some() {
            report(
                "round the notification corners",
                window.set_corner_radius(Radius::XL as u32),
            );
        }
        window.set_backdrop(backdrop);
        self.screen.scene(now)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) {
        let now = Instant::now();
        match event {
            WindowEvent::Input(input) => {
                if self.screen.handle(&input, now) {
                    window.request_redraw();
                }
                self.carry_out(window);
            }
            WindowEvent::AppearanceChanged(appearance) => {
                self.screen.set_appearance(appearance, now);
                window.request_redraw();
            }
            WindowEvent::TogglePanel(Panel::Notifications) => {
                self.screen.set_today(bande_datetime::now().date(), now);
                self.screen.toggle(now);
                self.carry_out(window);
            }
            WindowEvent::TogglePanel(Panel::QuickSettings) => {
                self.screen.make_way(now);
                self.carry_out(window);
            }
            WindowEvent::ShowLauncher { .. } | WindowEvent::OpenLauncher { .. }
                if self.screen.is_open() =>
            {
                self.screen.toggle(now);
                self.carry_out(window);
            }
            WindowEvent::FullScreen {
                output,
                full_screen,
            } => {
                self.screen.set_full_screen(&output, full_screen);
                self.carry_out(window);
            }
            WindowEvent::ActiveOutput(output) => {
                self.screen.set_active_output(&output);
                self.carry_out(window);
            }
            WindowEvent::PanelAnchor {
                panel: Panel::Notifications,
                edge,
                rect,
                ..
            } => {
                self.screen.set_anchor(edge, rect, now);
                window.request_redraw();
            }
            _ => {}
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![self.inbox.fd()]
    }

    fn source_ready(&mut self, window: &mut Window, _index: usize) {
        let now = Instant::now();
        for message in self.inbox.drain() {
            match message {
                Message::Presentation(presentation) => self.screen.present(presentation, now),
                Message::Focus { app, token } => self.focus(window, &app, &token),
            }
        }
        self.carry_out(window);
    }

    fn animating(&self) -> bool {
        self.screen.animating(Instant::now())
    }

    fn deadline(&self) -> Option<Instant> {
        if self.hide_pending || self.reshape_pending {
            return Some(Instant::now());
        }
        self.next_refresh
    }

    fn tick(&mut self, window: &mut Window, now: Instant) {
        if self.hide_pending && !self.screen.visible(now) && !self.screen.animating(now) {
            self.hide_pending = false;
            report("hide the notifications", window.hide());
            return;
        }
        self.hide_pending = false;
        if self.reshape_pending {
            self.sync(window);
        }
        if self.next_refresh.is_some_and(|refresh| refresh <= now) {
            self.screen.set_today(bande_datetime::now().date(), now);
            self.screen.rebuild(now);
            self.sync(window);
        }
    }
}

fn follow(connection: &Connection, outbox: &Outbox<Message>) -> zbus::Result<()> {
    let center = NotificationsProxy::new(connection)?;
    let changes = center.receive_presentation_changed()?;
    outbox.send(Message::Presentation(Presentation::from_wire(
        center.get_presentation()?,
    )));
    for change in changes {
        if let Ok(arguments) = change.args() {
            outbox.send(Message::Presentation(Presentation::from_wire(
                arguments.presentation,
            )));
        }
    }
    Ok(())
}

fn follow_while_present(connection: &Connection, outbox: &Outbox<Message>) -> zbus::Result<()> {
    let mut owners =
        DBusProxy::new(connection)?.receive_name_owner_changed_with_args(&[(0, BUS_NAME)])?;
    while let Err(error) = follow(connection, outbox) {
        tracing::warn!("cannot follow the notifications until their daemon appears: {error}");
        let appeared = owners.any(|change| {
            change
                .args()
                .is_ok_and(|arguments| arguments.new_owner().is_some())
        });
        if !appeared {
            return Ok(());
        }
    }
    Ok(())
}

fn serve(connection: &Connection, outgoing: &Receiver<Outgoing>, outbox: &Outbox<Message>) {
    let center = match NotificationsProxy::new(connection) {
        Ok(center) => center,
        Err(error) => {
            tracing::warn!("cannot reach the notification daemon: {error}");
            return;
        }
    };
    for request in outgoing {
        let result = match request {
            Outgoing::Activate {
                id,
                action,
                token,
                app,
            } => center.activate(id, &action, &token).map(|invoked| {
                if !invoked {
                    outbox.send(Message::Focus { app, token });
                }
            }),
            Outgoing::Call(Request::Dismiss(id)) => center.dismiss(id),
            Outgoing::Call(Request::HideBanner(id)) => center.hide_banner(id),
            Outgoing::Call(Request::Clear(group)) => center.clear(&group),
            Outgoing::Call(Request::ClearAll) => center.clear_all(),
            Outgoing::Call(Request::HoldBanners(held)) => center.hold_banners(held),
            Outgoing::Call(Request::QuietForFullScreen(quiet)) => {
                center.quiet_for_full_screen(quiet)
            }
            Outgoing::Call(Request::Activate { .. }) => Ok(()),
        };
        report("reach the notification daemon", result);
    }
}

pub fn role() -> Role {
    Role::Layer(LayerOptions {
        layer: LayerKind::Top,
        anchor: Edges::ALL,
        exclusive_zone: 0,
        keyboard: KeyboardFocus::None,
        namespace: "notifications".to_owned(),
    })
}

impl Notifications {
    pub fn new(
        window: &mut Window,
        text: TextSystem,
        session: Option<&Connection>,
    ) -> std::io::Result<Self> {
        let entries = installed_apps();
        let inbox = Inbox::new()?;
        let (outgoing, requests) = mpsc::channel();
        if let Some(connection) = session {
            let following = (connection.clone(), inbox.outbox());
            thread::spawn(move || {
                if let Err(error) = follow_while_present(&following.0, &following.1) {
                    tracing::warn!("cannot follow the notifications: {error}");
                }
            });
            let serving = (connection.clone(), inbox.outbox());
            thread::spawn(move || serve(&serving.0, &requests, &serving.1));
        }
        report("hide the notifications", window.hide());
        let appearance = window.appearance();
        let mut screen = Screen::new(
            appearance.palette(),
            text,
            Box::new(sender_lookup(entries.clone())),
            DateFormats::from_env(),
        );
        screen.set_appearance(appearance, Instant::now());
        Ok(Self {
            screen,
            inbox,
            outgoing,
            entries,
            region: None,
            keyboard: None,
            hide_pending: false,
            margins: (0, 0),
            reshape_pending: false,
            next_refresh: None,
        })
    }
}
