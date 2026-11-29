use std::time::{Duration, Instant};

use bande_protocols::server::bande_shell_v1::{self, BandeShellV1};
use smithay::desktop::{WindowSurfaceType, layer_map_for_output};
use smithay::reexports::wayland_server::WEnum;
use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
};
use smithay::utils::{Logical, Point, Rectangle, Serial};
use smithay::wayland::compositor::with_states;
use smithay::wayland::foreign_toplevel_list::{
    ForeignToplevelListHandler, ForeignToplevelListState,
};
use smithay::wayland::shell::xdg::XdgToplevelSurfaceData;
use smithay::wayland::text_input::TextInputSeat;

use crate::menu_button::{ACTIVE_MENUS_SINCE, menu_address};
use crate::session::SessionRole;
use crate::state::{ClientState, State, client_pid, is_mapped};

pub(crate) const OPEN_TERMINAL_SINCE: u32 = 5;
pub(crate) const SHELL_VERSION: u32 = 9;
const INSERT_PATIENCE: Duration = Duration::from_secs(1);
const QUICK_SETTINGS_NAMESPACE: &str = "quick-settings";
const NOTIFICATIONS_NAMESPACE: &str = "notifications";

fn panel_namespace(panel: bande_shell_v1::Panel) -> &'static str {
    match panel {
        bande_shell_v1::Panel::Notifications => NOTIFICATIONS_NAMESPACE,
        _ => QUICK_SETTINGS_NAMESPACE,
    }
}

#[derive(Clone)]
pub(crate) struct PanelAnchor {
    panel: bande_shell_v1::Panel,
    output: String,
    edge: bande_shell_v1::Edge,
    rect: Rectangle<i32, Logical>,
    zone: Point<i32, Logical>,
}

pub(crate) struct PendingInsert {
    text: String,
    requester: ClientId,
    until: Instant,
}

pub(crate) fn is_shell(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|state| plays_shell(state.role))
}

pub(crate) fn is_screenshot(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|state| state.role == Some(SessionRole::Screenshot))
}

fn plays_shell(role: Option<SessionRole>) -> bool {
    matches!(
        role,
        Some(SessionRole::Shell | SessionRole::LockScreen | SessionRole::Screenshot)
    )
}

pub(crate) fn is_shell_client(display: &DisplayHandle, id: &ClientId) -> bool {
    display
        .backend_handle()
        .get_client_data(id.clone())
        .ok()
        .and_then(|data| {
            data.downcast_ref::<ClientState>()
                .map(|state| plays_shell(state.role))
        })
        .unwrap_or(false)
}

pub(crate) fn toplevel_names(surface: &WlSurface) -> (String, String) {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|data| data.lock().ok())
            .map(|data| {
                (
                    data.title.clone().unwrap_or_default(),
                    data.app_id.clone().unwrap_or_default(),
                )
            })
            .unwrap_or_default()
    })
}

impl State {
    pub(crate) fn each_shell(&self, send: impl Fn(&BandeShellV1)) {
        self.shell_resources.iter().for_each(send);
    }

    pub(crate) fn asked_screen(&self) -> usize {
        self.focused()
            .map(|focused| self.screen_of_surface(&focused))
            .unwrap_or_else(|| self.pointer_screen())
    }

    pub(crate) fn show_launcher(&mut self, pressed: u32) {
        self.show_launcher_on(self.asked_screen(), pressed);
    }

    pub(crate) fn show_launcher_on(&mut self, screen: usize, pressed: u32) {
        self.carry_layers_to(screen, None);
        self.each_shell(|shell| shell.show_launcher(pressed));
    }

    pub(crate) fn open_terminal(&mut self) {
        self.each_shell(|shell| {
            if shell.version() >= OPEN_TERMINAL_SINCE {
                shell.open_terminal();
            }
        });
    }

    pub(crate) fn press_outside(&self, under: Option<&WlSurface>, serial: Serial) {
        let root = under.and_then(|surface| self.root_of(surface));
        for screen in &self.screens {
            let map = layer_map_for_output(&screen.output);
            for layer in map.layers() {
                let surface = layer.wl_surface();
                if root.as_ref() == Some(surface)
                    || !is_mapped(surface)
                    || !crate::effect::dismisses_on_press_outside(surface)
                {
                    continue;
                }
                for shell in &self.shell_resources {
                    if shell.client() == surface.client() {
                        shell.pressed_outside(surface, serial.into());
                    }
                }
            }
        }
    }

    pub(crate) fn open_launcher(&mut self, mode: bande_shell_v1::LauncherMode) {
        let mut text_field = false;
        self.seat
            .text_input()
            .with_active_text_input(|_, _| text_field = true);
        self.carry_layers_to(self.asked_screen(), None);
        self.each_shell(|shell| shell.open_launcher(mode, u32::from(text_field)));
    }

    pub(crate) fn insert_text(&mut self, text: String, requester: ClientId) {
        self.pending_insert = Some(PendingInsert {
            text,
            requester,
            until: Instant::now() + INSERT_PATIENCE,
        });
        self.deliver_pending_insert();
    }

    pub(crate) fn deliver_pending_insert(&mut self) {
        let Some(pending) = self.pending_insert.take() else {
            return;
        };
        if Instant::now() > pending.until {
            return;
        }
        if self.guards_input() {
            self.pending_insert = Some(pending);
            return;
        }
        let handle = self.seat.text_input();
        let mut inserted = false;
        handle.with_active_text_input(|text_input, surface| {
            if surface.client().map(|client| client.id()) != Some(pending.requester.clone()) {
                text_input.commit_string(Some(pending.text.clone()));
                inserted = true;
            }
        });
        if inserted {
            handle.done(false);
        } else {
            self.pending_insert = Some(pending);
        }
    }

    pub(crate) fn capture_screen(&mut self) {
        self.each_shell(|shell| shell.capture_screen());
    }

    pub(crate) fn capture_area(&mut self) {
        self.each_shell(|shell| shell.capture_area());
    }

    pub(crate) fn volume_key(&mut self, key: bande_shell_v1::VolumeKey, fine: bool) {
        self.each_shell(|shell| shell.volume_key(key, u32::from(fine)));
    }

    pub(crate) fn brightness_key(&mut self, key: bande_shell_v1::BrightnessKey, fine: bool) {
        let output = self.screens[self.pointer_screen()].name();
        self.each_shell(|shell| shell.brightness_key(key, u32::from(fine), output.clone()));
    }

    pub(crate) fn media_key(&mut self, key: bande_shell_v1::MediaKey) {
        self.each_shell(|shell| shell.media_key(key));
    }

    pub(crate) fn toggle_panel(&mut self, panel: bande_shell_v1::Panel) {
        self.toggle_panel_on(panel, self.asked_screen());
    }

    fn toggle_panel_on(&mut self, panel: bande_shell_v1::Panel, screen: usize) {
        if !self.carry_layers_to(screen, Some(panel_namespace(panel))) {
            self.relay_panel_anchors();
        }
        self.each_shell(|shell| shell.toggle_panel(panel));
    }

    fn panel_screen(&self, panel: bande_shell_v1::Panel) -> usize {
        let namespace = panel_namespace(panel);
        (0..self.screens.len())
            .find(|screen| {
                layer_map_for_output(&self.screens[*screen].output)
                    .layers()
                    .any(|layer| layer.namespace() == namespace)
            })
            .unwrap_or_else(|| self.screen_for_layer(namespace))
    }

    pub(crate) fn relay_panel_anchors(&self) {
        for anchor in self
            .panel_anchors
            .iter()
            .filter(|anchor| self.relays(anchor))
        {
            self.each_shell(|shell| send_panel_anchor(shell, anchor));
        }
    }

    fn relays(&self, anchor: &PanelAnchor) -> bool {
        anchor.output == self.screens[self.panel_screen(anchor.panel)].name()
    }

    fn screen_of_bar(&self, surface: &WlSurface) -> usize {
        self.layer_screen(surface)
            .unwrap_or_else(|| self.asked_screen())
    }

    fn set_panel_anchor(
        &mut self,
        surface: &WlSurface,
        panel: bande_shell_v1::Panel,
        edge: bande_shell_v1::Edge,
        rect: Rectangle<i32, Logical>,
    ) {
        let Some(screen) = self.layer_screen(surface) else {
            return;
        };
        let output = self.screens[screen].name();
        let zone = self.zone_origin(screen);
        let origin = {
            let map = layer_map_for_output(&self.screens[screen].output);
            let Some(geometry) = map
                .layer_for_surface(surface, WindowSurfaceType::TOPLEVEL)
                .and_then(|layer| map.layer_geometry(layer))
            else {
                return;
            };
            geometry.loc
        };
        let anchor = PanelAnchor {
            panel,
            output,
            edge,
            rect: Rectangle::new(origin + rect.loc, rect.size),
            zone,
        };
        self.panel_anchors
            .retain(|known| known.panel != panel || known.output != anchor.output);
        if self.relays(&anchor) {
            for shell in &self.shell_resources {
                send_panel_anchor(shell, &anchor);
            }
        }
        self.panel_anchors.push(anchor);
    }

    fn zone_origin(&self, screen: usize) -> Point<i32, Logical> {
        self.usable_area(screen).loc - self.screen_rect(screen).loc
    }

    pub(crate) fn follow_panel_zones(&mut self) {
        for index in 0..self.panel_anchors.len() {
            let Some(screen) = self.screen_named(&self.panel_anchors[index].output) else {
                continue;
            };
            let zone = self.zone_origin(screen);
            if self.panel_anchors[index].zone == zone {
                continue;
            }
            self.panel_anchors[index].zone = zone;
            if !self.relays(&self.panel_anchors[index]) {
                continue;
            }
            for shell in &self.shell_resources {
                send_panel_anchor(shell, &self.panel_anchors[index]);
            }
        }
    }

    pub(crate) fn shown_displays(&self) -> Vec<String> {
        self.screens
            .iter()
            .filter(|screen| screen.mirror.is_none())
            .map(|screen| screen.name())
            .collect()
    }

    pub(crate) fn announce_displays(&mut self) {
        let displays = self.shown_displays();
        if displays == self.announced_displays {
            return;
        }
        let names = displays.join(",");
        self.each_shell(|shell| shell.displays(names.clone()));
        self.announced_displays = displays;
    }

    pub(crate) fn announce_full_screen(&mut self) {
        let states: Vec<(String, bool)> = self
            .screens
            .iter()
            .map(|screen| {
                let workspaces = &screen.workspaces;
                (
                    screen.name(),
                    workspaces.is_full_screen(workspaces.active_id()),
                )
            })
            .collect();
        for state in &states {
            if self.announced_full_screen.contains(state) {
                continue;
            }
            self.each_shell(|shell| shell.full_screen(state.0.clone(), u32::from(state.1)));
        }
        self.announced_full_screen = states;
    }

    pub(crate) fn announce_active_app(&mut self, key: Option<&WlSurface>) {
        let app_id = key
            .map(|surface| toplevel_names(surface).1)
            .or_else(|| {
                self.windowless_app
                    .as_ref()
                    .map(|(_, app_id)| app_id.clone())
            })
            .or_else(|| {
                self.focused()
                    .and_then(|focused| self.acting_app_of(&focused))
            })
            .unwrap_or_default();
        let output = key
            .and_then(|surface| self.window_index(surface))
            .map(|index| self.screens[self.screen_of(&self.windows[index])].name())
            .unwrap_or_default();
        if output != self.active_output {
            self.each_shell(|shell| shell.active_output(output.clone()));
            self.active_output = output;
        }
        let menus = key.and_then(menu_address).unwrap_or_default();
        let app_changed = app_id != self.active_app;
        if app_changed {
            self.each_shell(|shell| shell.active_app(app_id.clone()));
            self.active_app = app_id;
        }
        if app_changed || menus != self.active_menus {
            self.each_shell(|shell| {
                if shell.version() >= ACTIVE_MENUS_SINCE {
                    shell.active_menus(menus.clone());
                }
            });
            self.active_menus = menus;
        }
    }

    pub(crate) fn focus_client(&mut self, client: ClientId) {
        let app_id = self
            .windows
            .iter()
            .find(|window| {
                window
                    .toplevel
                    .wl_surface()
                    .client()
                    .map(|owner| owner.id())
                    == Some(client.clone())
            })
            .map(|window| toplevel_names(window.toplevel.wl_surface()).1);
        if let Some(app_id) = app_id {
            self.activate_app(&app_id);
        }
    }

    pub(crate) fn activate_app(&mut self, app_id: &str) {
        self.bring_app_forward(app_id, true);
    }

    pub(crate) fn bring_app_forward(&mut self, app_id: &str, restore_minimized: bool) {
        let restores = restore_minimized || self.kept_client(app_id).is_none();
        self.show_app(app_id);
        let (mut chosen, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.windows)
            .into_iter()
            .partition(|window| {
                window.size.is_some() && toplevel_names(window.toplevel.wl_surface()).1 == app_id
            });
        self.windows = rest;
        let restored = (restores && chosen.iter().all(|window| window.is_minimized()))
            .then(|| chosen.iter().max_by_key(|window| window.minimized))
            .flatten()
            .map(|latest| latest.toplevel.wl_surface().clone());
        if let Some(index) = restored
            .as_ref()
            .and_then(|surface| chosen.iter().position(|window| window.surface() == surface))
        {
            let window = chosen.remove(index);
            chosen.push(window);
        }
        self.windows.append(&mut chosen);
        if let Some(restored) = &restored {
            self.unminimize(restored);
        }
        let frontmost = self
            .windows
            .iter()
            .rev()
            .find(|window| {
                window.visible() && toplevel_names(window.toplevel.wl_surface()).1 == app_id
            })
            .map(|window| window.toplevel.wl_surface().clone());
        match frontmost {
            Some(frontmost) => {
                self.needs_redraw = true;
                if self.exclusive_layer.is_none() {
                    self.focus(Some(frontmost));
                }
            }
            None => {
                self.activate_windowless_app(app_id);
            }
        }
    }

    pub(crate) fn publish_toplevel(&mut self, surface: &WlSurface) {
        let Some(index) = self
            .windows
            .iter()
            .position(|window| window.toplevel.wl_surface() == surface)
        else {
            return;
        };
        let (title, app_id) = toplevel_names(surface);
        let newly_listed = match &self.windows[index].foreign {
            Some(handle) => handle.app_id() != app_id,
            None => self.windows[index].size.is_some(),
        };
        if newly_listed {
            self.announce_app_process(surface, &app_id);
        }
        match &self.windows[index].foreign {
            Some(handle) if handle.title() != title || handle.app_id() != app_id => {
                handle.send_title(&title);
                handle.send_app_id(&app_id);
                handle.send_done();
            }
            Some(_) => {}
            None if self.windows[index].size.is_some()
                && !self.windows[index].panel
                && !self.windows[index].popover =>
            {
                let handle = self
                    .globals
                    .foreign_toplevel_state
                    .new_toplevel::<State>(title, app_id);
                self.windows[index].foreign = Some(handle);
                self.announce_workspaces();
            }
            None => {}
        }
    }

    fn app_process(&self, surface: &WlSurface) -> Option<i32> {
        client_pid(&surface.client()?)
    }

    fn announce_app_process(&self, surface: &WlSurface, app_id: &str) {
        if let Some(pid) = self.app_process(surface) {
            self.each_shell(|shell| shell.app_process(app_id.to_owned(), pid));
        }
    }

    fn announce_app_processes_to(&self, shell: &BandeShellV1) {
        for window in &self.windows {
            let surface = window.toplevel.wl_surface();
            if let (Some(handle), Some(pid)) = (&window.foreign, self.app_process(surface)) {
                shell.app_process(handle.app_id(), pid);
            }
        }
    }

    pub(crate) fn withdraw_toplevel(&mut self, surface: &WlSurface) {
        let handle = self
            .windows
            .iter_mut()
            .find(|window| window.toplevel.wl_surface() == surface)
            .and_then(|window| window.foreign.take());
        if let Some(handle) = handle {
            self.globals.foreign_toplevel_state.remove_toplevel(&handle);
        }
    }
}

impl State {
    pub(crate) fn announce_input_sources_to(&self, shell: &BandeShellV1) {
        let sources = &self.input_sources;
        shell.input_sources(sources.codes().join(","), sources.active() as u32);
    }

    pub(crate) fn announce_input_sources(&self) {
        for shell in &self.shell_resources {
            self.announce_input_sources_to(shell);
        }
    }
}

impl GlobalDispatch<BandeShellV1, ()> for State {
    fn bind(
        state: &mut Self,
        _display: &DisplayHandle,
        _client: &Client,
        resource: New<BandeShellV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shell = data_init.init(resource, ());
        shell.active_app(state.active_app.clone());
        if shell.version() >= ACTIVE_MENUS_SINCE {
            shell.active_menus(state.active_menus.clone());
        }
        shell.active_output(state.active_output.clone());
        state.announce_unresponsive(Some(&shell), None);
        state.send_workspaces(&shell);
        state.announce_input_sources_to(&shell);
        state.announce_app_processes_to(&shell);
        state.announce_windowless_apps_to(&shell);
        for anchor in state
            .panel_anchors
            .iter()
            .filter(|anchor| state.relays(anchor))
        {
            send_panel_anchor(&shell, anchor);
        }
        for (output, full_screen) in &state.announced_full_screen {
            shell.full_screen(output.clone(), u32::from(*full_screen));
        }
        shell.displays(state.shown_displays().join(","));
        state.shell_resources.push(shell);
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        is_shell(&client)
    }
}

impl Dispatch<BandeShellV1, ()> for State {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &BandeShellV1,
        request: bande_shell_v1::Request,
        _data: &(),
        _display: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            bande_shell_v1::Request::ActivateApp { app_id } => state.activate_app(&app_id),
            bande_shell_v1::Request::ReopenApp { app_id } => state.reopen_app(&app_id),
            bande_shell_v1::Request::InsertText { text } => {
                if let Some(client) = resource.client() {
                    state.insert_text(text, client.id());
                }
            }
            bande_shell_v1::Request::TogglePanel {
                panel: WEnum::Value(panel),
                surface,
            } => state.toggle_panel_on(panel, state.screen_of_bar(&surface)),
            bande_shell_v1::Request::ShowLauncher { serial, surface } => {
                state.show_launcher_on(state.screen_of_bar(&surface), serial);
            }
            bande_shell_v1::Request::SetIconRect {
                app_id,
                surface,
                x,
                y,
                width,
                height,
            } => state.set_icon_rect(
                app_id,
                surface,
                Rectangle::new((x, y).into(), (width, height).into()),
            ),
            bande_shell_v1::Request::HideApp { app_id } => state.hide_app(&app_id),
            bande_shell_v1::Request::ShowApp { app_id } => {
                state.show_app(&app_id);
                state.needs_redraw = true;
            }
            bande_shell_v1::Request::QuitApp { app_id } => state.quit_app_named(&app_id),
            bande_shell_v1::Request::ForceQuitApp { app_id } => state.force_quit_app(&app_id),
            bande_shell_v1::Request::ReopeningApp { app_id } => state.note_app_reopening(app_id),
            bande_shell_v1::Request::ShowForceQuit => state.open_force_quit(),
            bande_shell_v1::Request::ActivateWindow { identifier } => {
                state.activate_window(&identifier);
            }
            bande_shell_v1::Request::DismissOnPressOutside { surface } => {
                crate::effect::dismiss_on_press_outside(&surface);
            }
            bande_shell_v1::Request::MoveLayer {
                surface,
                seat,
                serial,
            } => state.request_layer_move(&surface, &seat, Serial::from(serial)),
            bande_shell_v1::Request::SetCornerRadius { surface, radius } => {
                crate::effect::set_corner_radius(&surface, radius);
                state.needs_redraw = true;
            }
            bande_shell_v1::Request::SetBackdropOpacity { surface, opacity } => {
                crate::effect::set_backdrop_opacity(&surface, opacity);
                state.needs_redraw = true;
            }
            bande_shell_v1::Request::ShowWindows { app_id } => {
                let app = Some(app_id).filter(|app_id| !app_id.is_empty());
                if let Some(app_id) = &app {
                    state.show_app(app_id);
                }
                state.toggle_overview(app);
            }
            bande_shell_v1::Request::SelectInputSource { index } => {
                state.select_input_source(index as usize);
            }
            bande_shell_v1::Request::SwitchWorkspace { index } => {
                let screen = state.pointer_screen();
                if (index as usize) < state.screens[screen].workspaces.count() {
                    state.switch_workspace(screen, index as usize);
                }
            }
            bande_shell_v1::Request::SetPanelAnchor {
                surface,
                panel: WEnum::Value(panel),
                edge: WEnum::Value(edge),
                x,
                y,
                width,
                height,
            } => state.set_panel_anchor(
                &surface,
                panel,
                edge,
                Rectangle::new((x, y).into(), (width, height).into()),
            ),
            bande_shell_v1::Request::ConfirmSessionEnd {
                ending: WEnum::Value(ending),
            } => state.confirm_session_end(ending),
            bande_shell_v1::Request::QuitAllApps => state.quit_all_apps(resource.clone()),
            bande_shell_v1::Request::ActForApp { surface, app_id } => {
                state.act_for_app(surface, app_id);
            }
            bande_shell_v1::Request::PassKey { keysym, modifiers } => {
                state.pass_key(resource.client(), keysym, modifiers);
            }
            bande_shell_v1::Request::ShowCaptureOptions { recording } => {
                state.show_capture_options(recording != 0);
            }
            bande_shell_v1::Request::Pong { .. } => state.shell_pong(resource.clone()),
            bande_shell_v1::Request::Destroy => {
                state.shell_resources.retain(|shell| shell != resource);
                state.quitting.retain(|(shell, _)| shell != resource);
            }
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &BandeShellV1, _data: &()) {
        state.shell_resources.retain(|shell| shell != resource);
        state.quitting.retain(|(shell, _)| shell != resource);
    }
}

fn send_panel_anchor(shell: &BandeShellV1, anchor: &PanelAnchor) {
    shell.panel_anchor(
        anchor.panel,
        anchor.output.clone(),
        anchor.edge,
        anchor.rect.loc.x - anchor.zone.x,
        anchor.rect.loc.y - anchor.zone.y,
        anchor.rect.size.w,
        anchor.rect.size.h,
    );
}

impl ForeignToplevelListHandler for State {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.globals.foreign_toplevel_state
    }
}

smithay::delegate_foreign_toplevel_list!(State);
