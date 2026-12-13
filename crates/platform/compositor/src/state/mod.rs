use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use smithay::backend::allocator::Buffer;
use smithay::backend::drm::DrmNode;
use smithay::backend::renderer::element::memory::MemoryRenderBufferRenderElement;
use smithay::backend::renderer::utils::with_renderer_surface_state;
use smithay::desktop::{PopupGrab, PopupManager};
use smithay::input::keyboard::XkbConfig;
use smithay::input::pointer::CursorImageStatus;
use smithay::render_elements;

use smithay::input::Seat;
use smithay::reexports::wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind;
use smithay::reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer;
use smithay::reexports::wayland_server::protocol::wl_shm::Format;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Display, DisplayHandle};
use smithay::utils::{Logical, Physical, Point, Rectangle, Serial, Size, Transform};
use smithay::wayland::compositor::{
    CompositorClientState, SurfaceAttributes,
    TraversalAction, with_surface_tree_downward,
};
use smithay::wayland::dmabuf::{
    DmabufFeedback, get_dmabuf,
};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::presentation::{
    PresentationFeedbackCachedState, Refresh,
};
use smithay::wayland::shell::wlr_layer::Layer;
use smithay::wayland::shm::with_buffer_contents;
use smithay::wayland::xdg_activation::XdgActivationToken;
use smithay::reexports::wayland_protocols::ext::background_effect::v1::server::ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1;
use bande_protocols::server::bande_app_control_v1::BandeAppControlV1;
use bande_protocols::server::bande_app_v1::BandeAppV1;
use bande_protocols::server::bande_shell_v1::BandeShellV1;
use bande_render::VulkanRenderer;

use crate::clock::Vblank;
use crate::cursor::{self, Cursor, CursorTheme};
use crate::cursor_set::Pointer;
use crate::element::SurfaceElement;
use crate::frame_callbacks::LatchedCallback;
use crate::lock::Lock;
use crate::motion::IconRect;
use crate::scene::{BlurElement, Closing, FillElement, PieceElement, ShadowElement, WindowElement};
use crate::screen::{OutputConfig, OutputSettings, Screen};
use crate::session::{LockScreen, SessionClient, SessionRole, Summoned};
use crate::tile::{Preview, SnapDrag};
use crate::window::Window;
use smithay::reexports::wayland_protocols::wp::text_input::zv3::server::zwp_text_input_v3::ZwpTextInputV3;

mod compose;
mod focus;
mod globals;
mod handlers;

pub(crate) use compose::Placed;
use globals::Globals;

pub const REFRESH: Duration = Duration::from_nanos(1_000_000_000 / 120);

pub struct ScanoutDevice {
    pub node: DrmNode,
    pub feedback: DmabufFeedback,
    pub planes: std::collections::HashMap<smithay::backend::allocator::Format, usize>,
}

pub(crate) struct ExclusiveLayer {
    pub(crate) surface: WlSurface,
    pub(crate) previous: Option<WlSurface>,
}

pub struct State {
    pub(crate) display_handle: DisplayHandle,
    pub(crate) globals: Globals,
    pub(crate) colour_management: crate::colour_management::ColourManagement,
    pub(crate) blockers: smithay::reexports::calloop::LoopHandle<'static, State>,
    pub(crate) in_flight: crate::drawing::InFlight,
    pub(crate) consent_file: PathBuf,
    pub(crate) consent_watch: Option<smithay::reexports::calloop::RegistrationToken>,
    pub(crate) login_window: bool,
    pub(crate) consenting: Vec<(Client, crate::trust::Access)>,
    pub(crate) secret_text_inputs: Vec<ZwpTextInputV3>,
    pub(crate) screens: Vec<Screen>,
    pub(crate) departed: Vec<crate::displays::Departed>,
    pub(crate) withheld: Vec<crate::screen::OutputConfig>,
    pub(crate) lid_closed: bool,
    pub(crate) outputs_refitted: bool,
    pub(crate) display_config: bande_config::Config,
    pub(crate) night_light: crate::night::NightLight,
    pub(crate) output_managers: Vec<crate::management::Manager>,
    pub(crate) output_serial: u32,
    pub(crate) announced_workspaces: (usize, usize),
    pub(crate) announced_full_screen: Vec<(String, bool)>,
    pub(crate) announced_displays: Vec<String>,
    pub(crate) panel_anchors: Vec<crate::shell::PanelAnchor>,
    scanout_node: Option<DrmNode>,
    pending_activation: Option<WlSurface>,
    pub(crate) windowless_app: Option<(Client, String)>,
    pub(crate) focused_behind_layer: Option<WlSurface>,
    pub(crate) acting_surfaces: Vec<(WlSurface, String)>,
    pub(crate) shell_resources: Vec<BandeShellV1>,
    pub(crate) capture_resources: Vec<bande_protocols::server::bande_capture_v1::BandeCaptureV1>,
    pub(crate) remote_input: Vec<(u64, crate::remote_input::RemoteInput)>,
    pub(crate) remote_keys: crate::remote_input::RemoteKeys,
    pub(crate) next_remote_input: u64,
    pub(crate) pending_insert: Option<crate::shell::PendingInsert>,
    pub(crate) app_resources: Vec<BandeAppV1>,
    pub(crate) kept_apps: Vec<(BandeAppV1, String)>,
    pub(crate) announced_windowless: Vec<(String, i32)>,
    pub(crate) app_control_resources: Vec<BandeAppControlV1>,
    pub(crate) exclusive_layer: Option<ExclusiveLayer>,
    pub(crate) questions: crate::approval::Questions,
    exclusive_candidates: Vec<(WlSurface, Layer)>,
    pub(crate) seat: Seat<State>,
    pub(crate) windows: Vec<Window>,
    pub(crate) popups: PopupManager,
    pub(crate) lock_screen_requested: bool,
    pub(crate) force_quit: crate::force_quit::ForceQuit,
    pub(crate) session_end_requested: Option<bande_protocols::server::bande_shell_v1::SessionEnd>,
    pub(crate) quitting: Vec<(BandeShellV1, Option<(String, u32)>)>,
    pub(crate) refused_tokens: Vec<XdgActivationToken>,
    pub(crate) drag: Option<crate::drag::Drag>,
    pub(crate) toplevel_drags: Vec<smithay::reexports::wayland_protocols::xdg::toplevel_drag::v1::server::xdg_toplevel_drag_v1::XdgToplevelDragV1>,
    pub(crate) slide_back: Option<crate::scene::SlideBack>,
    pub(crate) watchdog: crate::watchdog::Watchdog,
    pub(crate) desktop: crate::gesture::ShowDesktop,
    pub(crate) overview: crate::overview::Overview,
    pub(crate) switcher: crate::switcher::Switcher,
    pub(crate) assist: crate::assist::Assist,
    pub(crate) recall: crate::recall::Recall,
    pub(crate) layer_places: crate::layer_place::LayerPlaces,
    pub(crate) resume: crate::resume::Resume,
    pub(crate) reopen_file: Option<std::path::PathBuf>,
    pub(crate) running_apps: Option<crate::app::RunningApps>,
    pub(crate) apps_changed: bool,
    pub(crate) gesture_route: Option<crate::gesture::Route>,
    pub(crate) active_app: String,
    pub(crate) active_menus: String,
    pub(crate) active_output: String,
    pub(crate) idle: crate::idle::Idle,
    pub(crate) output_power: crate::output_power::OutputPower,
    pub(crate) session_reports: Option<std::sync::mpsc::Sender<crate::logind::SessionReport>>,
    pub(crate) lock: Option<Lock>,
    pub(crate) popup_grab: Option<PopupGrab<State>>,
    pub(crate) menu_relay: Option<crate::menu_button::MenuRelay>,
    pub(crate) relayed_menu_owner: Option<WlSurface>,
    pub(crate) held_window: Option<crate::grab::HeldWindow>,
    pub(crate) swallowed_button: Option<u32>,
    pub(crate) virtual_terminal: Option<i32>,
    pub(crate) log_out_requested: bool,
    pub(crate) desktop_shell: Option<Client>,
    pub(crate) minimize_sequence: u64,
    pub(crate) closing: Vec<Closing>,
    pub(crate) icon_rects: Vec<IconRect>,
    pub(crate) snap: Option<SnapDrag>,
    pub(crate) preview: Option<Preview>,
    pub(crate) reduce_motion: bool,
    pub(crate) zoom: crate::zoom::Zoom,
    pub(crate) assistive: crate::assistive::Assistive,
    pub(crate) materials: crate::material::Materials,
    pub(crate) keys: crate::access_keys::AccessKeys,
    pub(crate) keyboard_monitor: crate::keyboard_monitor::KeyboardMonitor,
    pub(crate) global_shortcuts: crate::global_shortcuts::GlobalShortcuts,
    pub(crate) touch: crate::touch::Touch,
    pub(crate) app_states: crate::app_states::AppStates,
    pub(crate) needs_redraw: bool,
    pub(crate) key_press_serial: Option<Serial>,
    pub(crate) reveal: crate::reveal::Reveal,
    pub(crate) awaited: Option<(crate::reveal::Awaited, std::time::Duration)>,
    pub(crate) pointer_location: Point<f64, Logical>,
    pub(crate) cursor_shown: bool,
    pub(crate) cursor_status: CursorImageStatus,
    pub(crate) cursor_owner: Option<ClientId>,
    pub(crate) cursor_theme: CursorTheme,
    cursor_arrow: Cursor,
    named_cursors: HashMap<Pointer, Option<Cursor>>,
    cursor_scale: f64,
    pub(crate) held_shortcut_keys: Vec<u32>,
    pub(crate) super_tap: bool,
    pub(crate) typed_at: Option<Instant>,
    pub(crate) input_devices: usize,
    pub(crate) input_sources: crate::keymap::InputSources,
    pub(crate) pointing: crate::pointing::Pointing,
    pub(crate) pending_captures: Vec<crate::capture::PendingCapture>,
    pub(crate) render_device: Option<u64>,
    pub(crate) decorations: crate::frame::Decorations,
    pub(crate) window_menus: crate::window_menu::WindowMenus,
    pub(crate) alerts: crate::alert::Alerts,
    pub(crate) labels: std::cell::RefCell<crate::label::Labels>,
}

pub struct Compositor {
    display: Display<State>,
    pub(crate) fences: smithay::reexports::calloop::EventLoop<'static, State>,
    pub(crate) state: State,
    pub(crate) session_clients: Vec<SessionClient>,
    pub(crate) lock_screen: LockScreen,
    pub(crate) session_dialog: Summoned,
    pub(crate) approval_prompt: Summoned,
    pub(crate) socket_name: Option<OsString>,
}

impl Compositor {
    pub fn new(output_size: Size<i32, Physical>) -> io::Result<Self> {
        Self::with_output(OutputConfig::virtual_display("HEADLESS-1", output_size))
    }

    pub fn with_output(config: OutputConfig) -> io::Result<Self> {
        Self::on_device(config, None)
    }

    /// Tells clients what the display's planes can scan out, once the device is open.
    pub fn use_scanout_device(&mut self, scanout: ScanoutDevice) {
        let globals = &mut self.state.globals;
        globals
            .dmabuf_state
            .set_default_feedback(&globals.dmabuf_global, &scanout.feedback);
        globals.dmabuf_planes = scanout.planes;
        self.state.scanout_node = Some(scanout.node);
    }

    pub fn on_device(config: OutputConfig, scanout: Option<ScanoutDevice>) -> io::Result<Self> {
        let mode = config
            .preferred_mode()
            .ok_or_else(|| io::Error::other(format!("{} has no mode", config.name)))?;
        let settings = OutputSettings {
            mode,
            scale: 1.0,
            transform: Transform::Normal,
            position: Point::default(),
        };
        let display = Display::new().map_err(io::Error::other)?;
        let fences = smithay::reexports::calloop::EventLoop::try_new().map_err(io::Error::other)?;
        let handle = display.handle();
        let mut globals = Globals::new(&handle, scanout.as_ref());
        let mut seat = globals.seat_state.new_wl_seat(&handle, "seat0");
        seat.add_keyboard(XkbConfig::default(), 600, 25)
            .map_err(io::Error::other)?;
        seat.add_pointer();
        seat.add_touch();
        crate::idle::create_global(&handle);
        crate::output_power::create_global(&handle);
        crate::menu_button::create_globals(&handle);
        let center = settings.logical_size().to_f64().downscale(2.0);
        let screen = Screen::new(&handle, config, settings);
        handle.create_global::<State, BandeShellV1, ()>(crate::shell::SHELL_VERSION, ());
        handle.create_global::<State, BandeAppV1, ()>(11, ());
        crate::resume::create_global(&handle);
        handle.create_global::<State, BandeAppControlV1, ()>(1, ());
        handle.create_global::<State, smithay::reexports::wayland_protocols::xdg::toplevel_drag::v1::server::xdg_toplevel_drag_manager_v1::XdgToplevelDragManagerV1, ()>(1, ());
        handle.create_global::<State, ExtBackgroundEffectManagerV1, ()>(1, ());
        handle.create_global::<State, smithay::reexports::wayland_protocols_wlr::output_management::v1::server::zwlr_output_manager_v1::ZwlrOutputManagerV1, ()>(crate::management::MANAGER_VERSION, ());
        State::create_capture_globals(&handle);
        State::create_capture_shell_global(&handle);
        crate::approval::create_global(&handle);
        let mut state = State {
            display_handle: handle.clone(),
            globals,
            colour_management: Default::default(),
            blockers: fences.handle(),
            in_flight: crate::drawing::InFlight::default(),
            consent_file: crate::trust::default_consent_file(),
            consent_watch: None,
            login_window: false,
            consenting: Vec::new(),
            secret_text_inputs: Vec::new(),
            screens: vec![screen],
            departed: Vec::new(),
            withheld: Vec::new(),
            lid_closed: false,
            outputs_refitted: false,
            display_config: bande_config::Config::default(),
            night_light: crate::night::NightLight::default(),
            output_managers: Vec::new(),
            output_serial: 0,
            announced_workspaces: (1, 0),
            announced_full_screen: Vec::new(),
            announced_displays: Vec::new(),
            panel_anchors: Vec::new(),
            scanout_node: scanout.as_ref().map(|scanout| scanout.node),
            pending_activation: None,
            windowless_app: None,
            focused_behind_layer: None,
            acting_surfaces: Vec::new(),
            shell_resources: Vec::new(),
            capture_resources: Vec::new(),
            remote_input: Vec::new(),
            remote_keys: Default::default(),
            next_remote_input: 0,
            pending_insert: None,
            app_resources: Vec::new(),
            kept_apps: Vec::new(),
            announced_windowless: Vec::new(),
            app_control_resources: Vec::new(),
            exclusive_layer: None,
            questions: crate::approval::Questions::default(),
            exclusive_candidates: Vec::new(),
            seat,
            windows: Vec::new(),
            popups: PopupManager::default(),
            lock_screen_requested: false,
            force_quit: crate::force_quit::ForceQuit::default(),
            session_end_requested: None,
            quitting: Vec::new(),
            refused_tokens: Vec::new(),
            drag: None,
            toplevel_drags: Vec::new(),
            slide_back: None,
            watchdog: crate::watchdog::Watchdog::default(),
            desktop: crate::gesture::ShowDesktop::default(),
            overview: crate::overview::Overview::default(),
            switcher: crate::switcher::Switcher::default(),
            assist: crate::assist::Assist::default(),
            recall: crate::recall::Recall::default(),
            layer_places: crate::layer_place::LayerPlaces::default(),
            resume: crate::resume::Resume::default(),
            reopen_file: None,
            running_apps: None,
            apps_changed: false,
            gesture_route: None,
            active_app: String::new(),
            active_menus: String::new(),
            active_output: String::new(),
            idle: crate::idle::Idle::default(),
            output_power: crate::output_power::OutputPower::default(),
            session_reports: None,
            lock: None,
            popup_grab: None,
            menu_relay: None,
            relayed_menu_owner: None,
            held_window: None,
            swallowed_button: None,
            virtual_terminal: None,
            log_out_requested: false,
            desktop_shell: None,
            minimize_sequence: 0,
            closing: Vec::new(),
            icon_rects: Vec::new(),
            snap: None,
            preview: None,
            reduce_motion: false,
            zoom: crate::zoom::Zoom::default(),
            assistive: crate::assistive::Assistive::default(),
            materials: crate::material::Materials::default(),
            keys: crate::access_keys::AccessKeys::default(),
            keyboard_monitor: crate::keyboard_monitor::KeyboardMonitor::default(),
            global_shortcuts: crate::global_shortcuts::GlobalShortcuts::default(),
            touch: crate::touch::Touch::default(),
            app_states: crate::app_states::AppStates::default(),
            needs_redraw: false,
            key_press_serial: None,
            reveal: crate::reveal::Reveal::default(),
            awaited: None,
            pointer_location: (center.w, center.h).into(),
            cursor_shown: false,
            cursor_status: CursorImageStatus::default_named(),
            cursor_owner: None,
            cursor_theme: CursorTheme::builtin(),
            cursor_arrow: Cursor {
                buffer: cursor::arrow(),
                hotspot: Point::default(),
            },
            named_cursors: HashMap::new(),
            cursor_scale: 1.0,
            held_shortcut_keys: Vec::new(),
            super_tap: false,
            typed_at: None,
            input_devices: 0,
            input_sources: crate::keymap::InputSources::default(),
            pointing: crate::pointing::Pointing::default(),
            pending_captures: Vec::new(),
            render_device: None,
            decorations: crate::frame::Decorations::default(),
            window_menus: crate::window_menu::WindowMenus::default(),
            alerts: crate::alert::Alerts::default(),
            labels: std::cell::RefCell::default(),
        };
        let (catalog, arrivals) = smithay::reexports::calloop::channel::channel();
        fences
            .handle()
            .insert_source(arrivals, |event, _, state: &mut State| {
                if let smithay::reexports::calloop::channel::Event::Msg(loaded) = event {
                    state.receive_catalog(loaded);
                }
            })
            .map_err(|error| io::Error::other(error.error))?;
        state.switcher.load_with(catalog);
        let (actions, requests) = smithay::reexports::calloop::channel::channel();
        fences
            .handle()
            .insert_source(requests, |event, _, state: &mut State| {
                if let smithay::reexports::calloop::channel::Event::Msg((overlay, request)) = event
                {
                    state.access_action(overlay, request);
                }
            })
            .map_err(|error| io::Error::other(error.error))?;
        state.connect_access(&actions);
        state.watch_consents();
        Ok(Self {
            display,
            fences,
            state,
            session_clients: Vec::new(),
            lock_screen: LockScreen::new(),
            session_dialog: Summoned::new(std::path::Path::new(crate::session::SHELL)),
            approval_prompt: Summoned::new(std::path::Path::new(crate::approval::APPROVAL)),
            socket_name: None,
        })
    }

    pub fn insert_client(&mut self, stream: UnixStream) -> io::Result<Client> {
        let process = crate::force_quit::Process::of_peer(&stream);
        let state = ClientState {
            claimant: process
                .as_ref()
                .and_then(|process| crate::trust::verified_program(process.pid())),
            process: process.map(OnceLock::from).unwrap_or_default(),
            ..ClientState::default()
        };
        self.display.handle().insert_client(stream, Arc::new(state))
    }

    pub fn insert_program_client(
        &mut self,
        stream: UnixStream,
        program: PathBuf,
    ) -> io::Result<Client> {
        let process = crate::force_quit::Process::of_peer(&stream);
        let state = ClientState {
            claimant: Some(crate::trust::Claimant::Program(program)),
            process: process.map(OnceLock::from).unwrap_or_default(),
            ..ClientState::default()
        };
        self.display.handle().insert_client(stream, Arc::new(state))
    }

    pub fn set_intent_manifests(&mut self, folder: PathBuf) {
        self.state.questions = crate::approval::Questions::reading(folder);
    }

    pub fn set_consent_file(&mut self, path: PathBuf) {
        self.state.consent_file = path;
        self.state.watch_consents();
    }

    pub(crate) fn display_handle(&self) -> DisplayHandle {
        self.display.handle()
    }

    pub fn dispatch(&mut self) -> io::Result<()> {
        self.clear_signalled_fences()?;
        self.apply_remote_input();
        self.display.dispatch_clients(&mut self.state)?;
        self.state.deliver_pending_insert();
        self.state.activate_next_app_if_the_windowless_one_quit();
        self.state.announce_windowless_apps();
        self.state.announce_apps_running();
        self.state.note_running_apps();
        self.state.note_window_sessions();
        self.state.note_app_states();
        self.state.popups.cleanup();
        self.state.end_orphaned_drag();
        self.state.keep_families_together();
        self.state.refocus_pointer();
        self.display.flush_clients()
    }

    pub fn poll_fd(&mut self) -> io::Result<OwnedFd> {
        self.display.backend().poll_fd().try_clone_to_owned()
    }

    pub fn take_redraw_on(&mut self, output: &str) -> bool {
        self.state
            .screen_named(output)
            .is_some_and(|screen| self.take_screen_redraw(screen))
    }

    fn take_screen_redraw(&mut self, screen: usize) -> bool {
        if std::mem::take(&mut self.state.needs_redraw) {
            for screen in &mut self.state.screens {
                screen.redraw = true;
            }
        }
        std::mem::take(&mut self.state.screens[screen].redraw)
    }

    pub fn latch_on(&mut self, output: &str) {
        self.state.note_window_sessions();
        if let Some(screen) = self.state.screen_named(output) {
            self.latch_screen(screen);
        }
    }

    pub fn present_on(&mut self, output: &str, vblank: Vblank, flipped: bool) -> io::Result<()> {
        self.state.tell_preferences();
        match self.state.screen_named(output) {
            Some(screen) => self.present_screen(screen, vblank, flipped),
            None => Ok(()),
        }
    }

    fn latch_screen(&mut self, screen: usize) {
        self.state.latch_lock(screen);
        let roots = self.state.latch_roots(screen);
        let hidden = self.state.hidden_barriers(screen, &roots);
        let latched = &mut self.state.screens[screen];
        latched.latched_barriers.extend(hidden);
        for root in roots {
            with_surface_tree_downward(
                &root,
                (),
                |_, _, _| TraversalAction::DoChildren(()),
                |surface, states, _| {
                    latched.latched_feedback.append(
                        &mut states
                            .cached_state
                            .get::<PresentationFeedbackCachedState>()
                            .current()
                            .callbacks,
                    );
                    let callbacks = std::mem::take(
                        &mut states
                            .cached_state
                            .get::<SurfaceAttributes>()
                            .current()
                            .frame_callbacks,
                    );
                    latched.latched_frame_callbacks.extend(
                        callbacks
                            .into_iter()
                            .map(|callback| LatchedCallback::of(callback, surface, states)),
                    );
                    latched
                        .latched_releases
                        .extend(crate::release::take_replaced(states));
                    latched
                        .latched_barriers
                        .extend(crate::timing::take_barrier(surface, states));
                },
                |_, _, _| true,
            );
        }
    }
}

impl State {
    pub(crate) fn latch_roots(&self, screen: usize) -> Vec<WlSurface> {
        let state = self;
        let unmapped = state
            .windows
            .iter()
            .filter(|window| state.screen_of(window) == screen)
            .filter(|window| {
                window.size.is_none() || (state.overview.is_shown() && window.visible())
            })
            .map(|window| window.surface().clone());
        let cursor = match &state.cursor_status {
            CursorImageStatus::Surface(surface) => Some(surface.clone()),
            _ => None,
        };
        let drag_icon = state.drag_icon();
        let pointed = (state.pointer_screen() == screen)
            .then_some(cursor.into_iter().chain(drag_icon))
            .into_iter()
            .flatten();
        state
            .stack(screen)
            .into_iter()
            .map(|(surface, _)| surface)
            .chain(unmapped)
            .chain(pointed)
            .collect()
    }
}

impl Compositor {
    fn present_screen(&mut self, screen: usize, vblank: Vblank, flipped: bool) -> io::Result<()> {
        let presented = &mut self.state.screens[screen];
        let refresh = presented.refresh();
        let kind = if flipped {
            Kind::Vsync | Kind::HwCompletion
        } else {
            Kind::Vsync
        };
        let refresh = match presented.refresh_varies {
            true => Refresh::variable(refresh),
            false => Refresh::fixed(refresh),
        };
        for feedback in presented.latched_feedback.drain(..) {
            feedback.presented(
                &presented.output,
                vblank.time,
                refresh,
                vblank.sequence,
                kind,
            );
        }
        presented.latched_releases.clear();
        let millis = (vblank.time.as_millis() % (1 << 32)) as u32;
        for callback in presented.latched_frame_callbacks.drain(..) {
            callback.send(millis);
        }
        let barriers = std::mem::take(&mut presented.latched_barriers);
        self.state.signal_barriers(barriers);
        self.state.confirm_lock(screen);
        self.state.lit_up();
        self.display.flush_clients()
    }

    pub fn flush_clients(&mut self) -> io::Result<()> {
        self.display.flush_clients()
    }

    pub fn set_output_scale(&mut self, scale: f64) {
        let name = self.state.main_screen().name();
        let settings = OutputSettings {
            scale,
            ..self.state.main_screen().settings
        };
        self.configure_output(&name, settings);
    }

    pub fn unresponsive_clients(&self) -> usize {
        self.state.watchdog.unresponsive()
    }

    pub fn windows(&self) -> &[Window] {
        &self.state.windows
    }

    pub fn use_cursor_theme(&mut self, theme: CursorTheme) {
        self.state.use_cursor_theme(theme);
    }

    pub fn cursor_theme(&self) -> &CursorTheme {
        &self.state.cursor_theme
    }

    pub fn usable_area(&self) -> Rectangle<i32, Logical> {
        self.state.usable_area(0)
    }
}

#[derive(Default)]
pub(crate) struct ClientState {
    pub(crate) compositor_state: CompositorClientState,
    pub(crate) role: Option<SessionRole>,
    pub(crate) claimant: Option<crate::trust::Claimant>,
    pub(crate) sandboxed: bool,
    pub(crate) departed: AtomicBool,
    pub(crate) process: OnceLock<crate::force_quit::Process>,
}

pub(crate) fn client_pid(client: &Client) -> Option<i32> {
    client
        .get_data::<ClientState>()?
        .process
        .get()
        .map(crate::force_quit::Process::pid)
}

impl ClientData for ClientState {
    fn initialized(&self, _client_id: ClientId) {}
    fn disconnected(&self, _client_id: ClientId, _reason: DisconnectReason) {
        self.departed.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn mapped_size(surface: &WlSurface) -> Option<Size<i32, Logical>> {
    with_renderer_surface_state(surface, |state| {
        let buffer = state.buffer()?;
        buffer_size(buffer)?;
        state.surface_size()
    })
    .flatten()
}

pub(crate) fn send_preferred_scale(surface: &WlSurface, scale: f64) {
    with_surface_tree_downward(
        surface,
        (),
        |_, _, ()| TraversalAction::DoChildren(()),
        |_, states, ()| {
            with_fractional_scale(states, |fractional| fractional.set_preferred_scale(scale));
        },
        |_, _, ()| true,
    );
}

fn buffer_size(buffer: &WlBuffer) -> Option<Size<i32, Physical>> {
    if smithay::wayland::single_pixel_buffer::get_single_pixel_buffer(buffer).is_ok() {
        return Some(Size::from((1, 1)));
    }
    match get_dmabuf(buffer) {
        Ok(dmabuf) => Some(Size::from((dmabuf.size().w, dmabuf.size().h))),
        Err(_) => shm_size(buffer),
    }
}

fn shm_size(buffer: &WlBuffer) -> Option<Size<i32, Physical>> {
    let data = with_buffer_contents(buffer, |_, _, data| data).ok()?;
    matches!(data.format, Format::Argb8888 | Format::Xrgb8888)
        .then(|| Size::from((data.width, data.height)))
}

impl State {
    pub(crate) fn load_named_cursor(&mut self, pointer: impl Into<Pointer>) {
        let pointer = pointer.into();
        let scale = self.screens[self.pointer_screen()].scale();
        if scale != self.cursor_scale {
            self.cursor_scale = scale;
            self.named_cursors.clear();
        }
        let theme = &self.cursor_theme;
        self.named_cursors
            .entry(pointer)
            .or_insert_with(|| theme.draw(pointer, scale));
    }

    pub(crate) fn reload_cursor(&mut self) {
        if let CursorImageStatus::Named(icon) = self.cursor_status {
            self.load_named_cursor(icon);
        }
        if let Some(pointer) = self.owned_cursor() {
            self.load_named_cursor(pointer);
        }
    }

    pub(crate) fn use_cursor_theme(&mut self, theme: CursorTheme) {
        self.cursor_theme = theme;
        self.named_cursors.clear();
        self.reload_cursor();
        self.needs_redraw = true;
    }
}

pub(crate) fn centered(
    area: Rectangle<i32, Logical>,
    window: Size<i32, Logical>,
) -> Point<i32, Logical> {
    (
        area.loc.x + ((area.size.w - window.w) / 2).max(0),
        area.loc.y + ((area.size.h - window.h) / 2).max(0),
    )
        .into()
}

render_elements! {
    pub OutputElement<=VulkanRenderer>;
    Surface=SurfaceElement,
    Window=WindowElement<SurfaceElement>,
    Shadow=ShadowElement,
    Closing=WindowElement<PieceElement>,
    Fill=FillElement,
    Blur=BlurElement,
    Memory=MemoryRenderBufferRenderElement<VulkanRenderer>,
}

pub(crate) fn is_mapped(surface: &WlSurface) -> bool {
    with_renderer_surface_state(surface, |state| state.buffer().is_some()).unwrap_or(false)
}
