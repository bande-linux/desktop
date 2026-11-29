mod cx;
mod drop;
mod files;
mod instance;
mod intents;
mod menus;
mod portal;
mod print;
mod resume;
mod runner;
mod tabs;

use std::ffi::OsString;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use accesskit::TreeUpdate;
use bande_app_menu::Entry;
use bande_toolkit::ui::Ui;
use bande_toolkit::{Appearance, Rect, Scene, Window, WindowEvent};
use bande_xdg::file_uri;

pub use bande_pdf::{Block, Orientation, Page, PageItem, PageSetup, Paper, flow};
pub use cx::{Cx, WindowId};
pub use drop::{Dropping, FileDrop, local_files};
pub use files::show_in_files;
pub use intents::MainLoop;
pub use portal::{
    Filter, choose_file, choose_files, choose_folder, choose_save_file, parent_window,
};
pub use print::{
    Document, Layout, can_print, file_document, image_document, print, rich_document, text_document,
};
pub use resume::Saved;
pub use tabs::{Detached, TabCarry, TabDrop, TabDropTarget, TabHost, move_tab};

pub type Error = Box<dyn std::error::Error>;

const VERSION_FLAG: &str = "--version";
const FINISH_WRITES: Duration = Duration::from_secs(3);

pub struct Info {
    pub id: &'static str,
    pub package: &'static str,
    pub version: &'static str,
    pub name: fn() -> String,
    pub keys: Keys,
    pub settings: Option<Settings>,
}

pub struct Settings {
    pub title: fn() -> String,
    pub size: (u32, u32),
    pub view: fn(Appearance) -> Box<dyn View>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keys {
    Standard,
    Shifted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Main,
    Secondary(&'static str),
    Dialog(&'static str),
    Utility(&'static str),
    Panel(&'static str),
    Popover(&'static str),
}

impl Kind {
    pub fn tag(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Secondary(tag)
            | Self::Dialog(tag)
            | Self::Utility(tag)
            | Self::Panel(tag)
            | Self::Popover(tag) => tag,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Menus {
    pub menus: Vec<Entry>,
    pub window: Vec<Entry>,
}

pub trait View {
    fn scene(&mut self, window: &mut Window) -> Scene;

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool;

    fn set_appearance(&mut self, appearance: Appearance);

    fn set_active(&mut self, _active: bool) {}

    fn keys(&self) -> Option<Keys> {
        None
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        Vec::new()
    }

    fn source_ready(&mut self, _window: &mut Window, _index: usize) -> bool {
        false
    }

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn tick(&mut self, _window: &mut Window, _now: Instant) -> bool {
        false
    }

    fn animating(&self) -> bool;

    fn accessibility(&self) -> Option<TreeUpdate> {
        None
    }

    fn text_input_area(&self) -> Option<Rect> {
        None
    }
}

impl View for Ui {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        Ui::scene(self, width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        window
            .drive(self, event)
            .inspect_err(|error| tracing::warn!("{error}"))
            .is_ok_and(|unhandled| unhandled.is_none())
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        Ui::set_appearance(self, appearance);
    }

    fn set_active(&mut self, active: bool) {
        self.set_window_active(active);
    }

    fn animating(&self) -> bool {
        self.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(Ui::accessibility(self))
    }

    fn text_input_area(&self) -> Option<Rect> {
        Ui::text_input_area(self)
    }
}

pub trait Program: Sized + 'static {
    type View: View;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, Error>;

    fn menus(&self, _cx: &Cx<Self>) -> Menus {
        Menus::default()
    }

    fn command(&mut self, _cx: &mut Cx<Self>, _window: Option<WindowId>, _command: &str) {}

    fn open(&mut self, _cx: &mut Cx<Self>, _arguments: Vec<String>, _directory: &Path) {}

    fn reopen(&mut self, cx: &mut Cx<Self>);

    fn save_window(&self, cx: &Cx<Self>, window: WindowId) -> Option<Saved> {
        (cx.kind(window) == Some(Kind::Main)).then(Saved::empty)
    }

    fn restore_window(&mut self, cx: &mut Cx<Self>, _saved: Saved) {
        self.reopen(cx);
    }

    fn windows_restored(&mut self, _cx: &mut Cx<Self>) {}

    fn window_closed(&mut self, _cx: &mut Cx<Self>, _window: WindowId, _view: Self::View) {}

    fn changed(&mut self, _cx: &mut Cx<Self>, _window: WindowId) {}

    fn close_tab(&mut self, _cx: &mut Cx<Self>, _window: WindowId) -> bool {
        false
    }

    fn should_close(&mut self, _cx: &mut Cx<Self>, _window: WindowId) -> bool {
        true
    }

    fn should_quit(&mut self, cx: &mut Cx<Self>) -> bool {
        let windows: Vec<WindowId> = cx.windows().collect();
        windows
            .into_iter()
            .all(|window| self.should_close(cx, window))
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        Vec::new()
    }

    fn source_ready(&mut self, _cx: &mut Cx<Self>, _index: usize) {}

    fn deadline(&self) -> Option<Instant> {
        None
    }

    fn tick(&mut self, _cx: &mut Cx<Self>, _now: Instant) {}

    fn installed_changed(&mut self, _cx: &mut Cx<Self>) {}

    fn waits_for_activation() -> bool {
        false
    }

    fn runs_in_background() -> bool {
        false
    }

    /// Whether the running program still has something to do in the background, from what it
    /// holds rather than what it last saved.
    fn keeps_running(&self) -> bool {
        Self::runs_in_background()
    }

    /// The intents it serves on its app id: `Owner::new(INFO.id, "/usr/bin/<package>")` with its
    /// domains. They are served from the program's start, also when `--intents` started it without
    /// a window and [`Program::start`] has not run; `main_loop` reaches the program once it has.
    fn intents(_main_loop: &MainLoop<Self>) -> Option<bande_intents::Owner> {
        None
    }

    /// The references of the thing type `kind` that its last focused window has selected or open.
    fn current(&self, _cx: &Cx<Self>, _kind: &str) -> Vec<String> {
        Vec::new()
    }
}

fn argument_text(argument: OsString) -> String {
    argument.into_string().unwrap_or_else(|path| {
        let path = Path::new(&path);
        file_uri(&std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()))
    })
}

fn write_intents<P: Program>(folder: &Path) -> ExitCode {
    let written = intents::Intents::<P>::new().and_then(|intents| match intents.owner() {
        Some(owner) => Ok(owner.write_manifest(folder)?),
        None => Err(std::io::Error::other("it serves no intents").into()),
    });
    match written {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("cannot write the intents: {error}");
            ExitCode::FAILURE
        }
    }
}

pub fn run<P: Program>(info: &'static Info) -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let terminate = bande_xdg::finish_writes_on_terminate(FINISH_WRITES);
    if arguments == [VERSION_FLAG] {
        println!("{} {}", info.package, info.version);
        return ExitCode::SUCCESS;
    }
    bande_log::init(info.package);
    if let Err(error) = terminate {
        tracing::warn!("changes still being saved are lost if the session ends: {error}");
    }
    if let [flag, folder] = arguments.as_slice()
        && flag == bande_intents::WRITE_INTENTS
    {
        return write_intents::<P>(Path::new(folder));
    }
    let arguments = arguments.into_iter().map(argument_text).collect();
    let ran = runner::run::<P>(info, arguments, None);
    bande_xdg::finish_writes(FINISH_WRITES);
    match ran {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!("{error}");
            ExitCode::FAILURE
        }
    }
}

pub fn run_on<P: Program>(
    info: &'static Info,
    arguments: Vec<String>,
    display: UnixStream,
) -> Result<(), Error> {
    runner::run::<P>(info, arguments, Some(display))
}
