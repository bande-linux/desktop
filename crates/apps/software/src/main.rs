use std::os::fd::BorrowedFd;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, View, WindowId};
use bande_app_menu::{Entry, edit_submenu};
use bande_intents::{Owner, Refusal};
use bande_l10n::{Text, text, tr};
use bande_notify::Urgency;
use bande_notify::client::{Request as Notification, notify};
use bande_packages::{Client, debian_arch};
use bande_software::{
    COMMAND_BACK, COMMAND_DISCOVER, COMMAND_FIND, COMMAND_INSTALLED, Finished, SETTINGS_ID,
    Software, WINDOW_SIZE, intents,
};
use bande_toolkit::{Appearance, Rect, Scene, SessionEnd, TextSystem, Window, WindowEvent};

const PROGRAM: &str = "/usr/bin/bande-software";

const INFO: Info = Info {
    id: "org.bande.Software",
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Software"),
    keys: Keys::Standard,
    settings: None,
};

struct Pane(Software);

fn open_website(window: &mut Window, url: String) {
    let token = window
        .activation_token(INFO.id)
        .map_err(|error| tracing::warn!("cannot get an activation token: {error}"))
        .ok();
    let spawned = std::thread::Builder::new()
        .name("software-website".to_owned())
        .spawn(move || {
            if let Err(error) = bande_xdg::open(&url, token.as_deref()) {
                tracing::warn!("cannot open {url}: {error}");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot open a website: {error}");
    }
}

impl View for Pane {
    fn scene(&mut self, window: &mut Window) -> Scene {
        View::scene(self.0.ui(), window)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        let handled = View::event(self.0.ui(), window, event);
        let pumped = self.0.pump();
        if let Some(url) = self.0.take_website() {
            open_website(window, url);
        }
        pumped || handled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.0.ui().set_appearance(appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.0.ui().set_window_active(active);
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.0.fds()
    }

    fn source_ready(&mut self, _window: &mut Window, _index: usize) -> bool {
        self.0.pump();
        self.0.take_finished();
        true
    }

    fn deadline(&self) -> Option<Instant> {
        self.0.deadline()
    }

    fn tick(&mut self, _window: &mut Window, _now: Instant) -> bool {
        true
    }

    fn animating(&self) -> bool {
        self.0.animating()
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.0.text_input_area()
    }

    fn accessibility(&self) -> Option<accesskit::TreeUpdate> {
        Some(self.0.accessibility())
    }
}

struct Store {
    main: Option<WindowId>,
    parked: Option<Pane>,
}

struct Running(MainLoop<Store>);

fn closing() -> Refusal {
    Refusal::unavailable(tr!("Software is closing"))
}

impl intents::Program for Running {
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal> {
        self.0.launch(arguments)
    }

    fn end_session(&self, ending: SessionEnd) -> Result<(), Refusal> {
        let asked = self
            .0
            .run(move |store: &mut Store, cx| {
                store.reopen(cx);
                let Some((window, _)) = store.main.and_then(|main| cx.window(main)) else {
                    return false;
                };
                if let Err(error) = window.ask_to_end_session(ending) {
                    tracing::warn!("cannot ask to end the session: {error}");
                    return false;
                }
                true
            })?
            .ok_or_else(closing)?;
        match asked {
            true => Ok(()),
            false => Err(Refusal::unavailable(tr!("The session could not be ended"))),
        }
    }
}

fn open_main(cx: &mut Cx<Store>, mut pane: Pane) -> Result<WindowId, bande_toolkit::WindowError> {
    cx.open(Kind::Main, &tr!("Software"), WINDOW_SIZE, |appearance| {
        pane.0.ui().set_appearance(appearance);
        pane
    })
}

impl Store {
    fn reload(&mut self, cx: &mut Cx<Self>) {
        if let Some(pane) = &mut self.parked {
            pane.0.reload();
        }
        if let Some((window, pane)) = self.main.and_then(|main| cx.window(main)) {
            pane.0.reload();
            window.request_redraw();
        }
    }
}

impl Program for Store {
    type View = Pane;

    fn start(_cx: &mut Cx<Self>, _arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let system = zbus::blocking::Connection::system()?;
        let software = Software::new(
            Client::new(&system),
            Client::new(&system),
            debian_arch(),
            Appearance::default().palette(),
            TextSystem::new(),
        )?;
        Ok(Self {
            main: None,
            parked: Some(Pane(software)),
        })
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        let Some(mut pane) = self.parked.take() else {
            return;
        };
        pane.0.reload();
        pane.0.set_settings_installed(cx.installed(SETTINGS_ID));
        match open_main(cx, pane) {
            Ok(main) => self.main = Some(main),
            Err(error) => tracing::warn!("cannot open Software: {error}"),
        }
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, _directory: &Path) {
        self.reopen(cx);
        if let Some((window, pane)) = self.main.and_then(|main| cx.window(main))
            && let Some(app) = arguments.first()
            && pane.0.show_app(app)
        {
            window.request_redraw();
        }
    }

    fn window_closed(&mut self, _cx: &mut Cx<Self>, window: WindowId, mut view: Pane) {
        if self.main == Some(window) {
            view.0.take_finished();
            self.main = None;
            self.parked = Some(view);
        }
    }

    fn installed_changed(&mut self, cx: &mut Cx<Self>) {
        let settings = cx.installed(SETTINGS_ID);
        if let Some((window, pane)) = self.main.and_then(|main| cx.window(main)) {
            pane.0.set_settings_installed(settings);
            window.request_redraw();
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        self.parked.iter().flat_map(|pane| pane.0.fds()).collect()
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, _index: usize) {
        let Some(pane) = &mut self.parked else {
            return;
        };
        pane.0.pump();
        let finished = pane.0.take_finished();
        let Some(session) = cx.session() else {
            return;
        };
        for done in finished {
            let summary = match &done {
                Finished::Installed(name) => {
                    tr!("{name} is installed", name = name.clone())
                }
                Finished::Failed(name) => {
                    tr!("{name} couldn’t be installed", name = name.clone())
                }
            };
            let request = Notification {
                app_name: &tr!("Software"),
                replaces_id: 0,
                app_icon: INFO.id,
                summary: &summary,
                body: "",
                actions: &[],
                urgency: Urgency::Normal,
                sound: None,
                desktop_entry: Some(INFO.id),
            };
            if let Err(error) = notify(session, &request) {
                tracing::warn!("cannot announce the installation: {error}");
            }
        }
    }

    fn menus(&self, _cx: &Cx<Self>) -> Menus {
        let item = |label: Text, action: &str, shortcut: &str| {
            Entry::item(&label.tr(), action).shortcut(shortcut)
        };
        Menus {
            menus: vec![
                edit_submenu(vec![item(text!("Find"), COMMAND_FIND, "Ctrl+F")]),
                Entry::submenu(
                    &tr!("View"),
                    vec![
                        item(text!("Back"), COMMAND_BACK, "Alt+Left"),
                        Entry::separator(),
                        item(text!("Discover"), COMMAND_DISCOVER, "Ctrl+1"),
                        item(
                            text!(context = "section", "Installed"),
                            COMMAND_INSTALLED,
                            "Ctrl+2",
                        ),
                    ],
                ),
            ],
            window: Vec::new(),
        }
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        let changed = {
            let main_loop = main_loop.clone();
            move || {
                if let Err(error) = main_loop.run(|store: &mut Self, cx| store.reload(cx)) {
                    tracing::warn!("cannot show the change in Software: {}", error.message);
                }
            }
        };
        let program = Running(main_loop.clone());
        Some(Owner::new(INFO.id, PROGRAM).with(intents::domain(program, changed)))
    }

    fn command(&mut self, cx: &mut Cx<Self>, _window: Option<WindowId>, command: &str) {
        if let Some((window, pane)) = self.main.and_then(|main| cx.window(main))
            && pane.0.command(command)
        {
            window.request_redraw();
        }
    }
}

fn main() -> ExitCode {
    bande_app::run::<Store>(&INFO)
}
