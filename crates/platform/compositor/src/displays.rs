use bande_spring::Spring;
use smithay::desktop::{LayerSurface, layer_map_for_output};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_output::WlOutput;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Size};
use smithay::wayland::compositor::{TraversalAction, with_surface_tree_downward};
use smithay::wayland::fractional_scale::with_fractional_scale;
use smithay::wayland::shell::wlr_layer::KeyboardInteractivity;

use crate::logind::SessionReport;
use crate::motion::{Look, OPENING_SCALE};
use crate::screen::{OutputConfig, OutputSettings, Screen};
use crate::state::{Compositor, State, is_mapped, send_preferred_scale};

const MAIN_SCREEN_LAYERS: [&str; 4] = ["desktop", "notifications", "greeter", "screenshot"];

struct PlacedByCompositor;

fn follows_the_user(namespace: &str) -> bool {
    !MAIN_SCREEN_LAYERS.contains(&namespace)
}

fn passes(layer: &LayerSurface, opening: Option<&str>) -> bool {
    opening == Some(layer.namespace())
        && layer.cached_state().keyboard_interactivity == KeyboardInteractivity::None
}

pub(crate) struct Departed {
    identity: String,
    spaces: Vec<u64>,
    landed: u64,
    windows: Vec<Away>,
}

struct Away {
    surface: WlSurface,
    frame: Rectangle<i32, Logical>,
    restore: Option<Rectangle<i32, Logical>>,
    shown: bool,
}

fn center(rect: Rectangle<i32, Logical>) -> (f64, f64) {
    (
        f64::from(rect.loc.x) + f64::from(rect.size.w) / 2.0,
        f64::from(rect.loc.y) + f64::from(rect.size.h) / 2.0,
    )
}

pub(crate) fn carried(
    rect: Rectangle<i32, Logical>,
    from: Rectangle<i32, Logical>,
    to: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let size: Size<i32, Logical> = (
        rect.size.w.min(to.size.w).max(1),
        rect.size.h.min(to.size.h).max(1),
    )
        .into();
    let (cx, cy) = center(rect);
    let rx = (cx - f64::from(from.loc.x)) / f64::from(from.size.w.max(1));
    let ry = (cy - f64::from(from.loc.y)) / f64::from(from.size.h.max(1));
    let x = f64::from(to.loc.x) + rx * f64::from(to.size.w) - f64::from(size.w) / 2.0;
    let y = f64::from(to.loc.y) + ry * f64::from(to.size.h) - f64::from(size.h) / 2.0;
    let x = (x.round() as i32).clamp(to.loc.x, to.loc.x + to.size.w - size.w);
    let y = (y.round() as i32).clamp(to.loc.y, to.loc.y + to.size.h - size.h);
    Rectangle::new((x, y).into(), size)
}

impl State {
    pub(crate) fn screen_for_layer(&self, namespace: &str) -> usize {
        if follows_the_user(namespace) {
            self.pointer_screen()
        } else {
            0
        }
    }

    pub(crate) fn place_layer_without_output(&self, layer: &LayerSurface) {
        layer.user_data().insert_if_missing(|| PlacedByCompositor);
    }

    pub(crate) fn carry_layers_to(&mut self, to: usize, opening: Option<&str>) -> bool {
        let mut carried = false;
        for from in (0..self.screens.len()).filter(|from| *from != to) {
            let movable: Vec<LayerSurface> = layer_map_for_output(&self.screens[from].output)
                .layers()
                .filter(|layer| {
                    layer.user_data().get::<PlacedByCompositor>().is_some()
                        && follows_the_user(layer.namespace())
                        && (!is_mapped(layer.wl_surface()) || passes(layer, opening))
                })
                .cloned()
                .collect();
            for layer in movable {
                layer_map_for_output(&self.screens[from].output).unmap_layer(&layer);
                if layer_map_for_output(&self.screens[to].output)
                    .map_layer(&layer)
                    .is_err()
                {
                    layer.layer_surface().send_close();
                    continue;
                }
                send_preferred_scale(layer.wl_surface(), self.screens[to].scale());
                carried = true;
            }
        }
        if carried {
            self.needs_redraw = true;
            self.relay_panel_anchors();
        }
        carried
    }

    pub(crate) fn screen_of_surface(&self, surface: &WlSurface) -> usize {
        let root = self.root_of(surface).unwrap_or_else(|| surface.clone());
        if let Some(index) = self.window_index(&root) {
            return self.screen_of(&self.windows[index]);
        }
        self.layer_screen(&root)
            .unwrap_or_else(|| self.pointer_screen())
    }

    pub(crate) fn screen_of_output(&self, output: &WlOutput) -> Option<usize> {
        self.screens
            .iter()
            .position(|screen| screen.output.owns(output))
    }

    pub(crate) fn sync_surface_outputs(&self) {
        for window in &self.windows {
            let home = self.screen_of(window);
            for (index, screen) in self.screens.iter().enumerate() {
                with_surface_tree_downward(
                    window.surface(),
                    (),
                    |_, _, ()| TraversalAction::DoChildren(()),
                    |surface, states, ()| {
                        if index == home {
                            screen.output.enter(surface);
                            with_fractional_scale(states, |fractional| {
                                fractional.set_preferred_scale(screen.scale());
                            });
                        } else {
                            screen.output.leave(surface);
                        }
                    },
                    |_, _, ()| true,
                );
            }
        }
        for screen in &self.screens {
            let map = layer_map_for_output(&screen.output);
            for layer in map.layers() {
                with_surface_tree_downward(
                    layer.wl_surface(),
                    (),
                    |_, _, ()| TraversalAction::DoChildren(()),
                    |_, states, ()| {
                        with_fractional_scale(states, |fractional| {
                            fractional.set_preferred_scale(screen.scale());
                        });
                    },
                    |_, _, ()| true,
                );
            }
        }
    }

    fn put_window(
        &mut self,
        index: usize,
        from: Rectangle<i32, Logical>,
        screen: usize,
        free: Option<Rectangle<i32, Logical>>,
    ) {
        let to = self.screen_rect(screen);
        let area = self.usable_area(screen);
        let maximized = self.placement_area(screen);
        let tiled = self.windows[index]
            .tile
            .map(|(tile, _)| (tile, self.tile_rect(screen, tile)));
        let window = &mut self.windows[index];
        window.motion = None;
        window.resize = None;
        if let Some(restore) = window.restore {
            window.restore = Some(carried(restore, from, area));
        }
        let placed = if window.has_state(xdg_toplevel::State::Fullscreen) {
            Some(to)
        } else if window.has_state(xdg_toplevel::State::Maximized) {
            Some(maximized)
        } else {
            window.tile = tiled;
            tiled.map(|(_, rect)| rect)
        };
        let Some(geometry) = window.geometry() else {
            return;
        };
        let target = placed
            .or(free.map(|free| carried(free, area, area)))
            .unwrap_or_else(|| carried(geometry, from, area));
        if target.size != geometry.size {
            window.request_size(Some(target.size));
            if let Some(serial) = window.configure() {
                window.pending_location = Some((serial, target.loc));
            }
        } else {
            window.pending_location = None;
        }
        window.location = target.loc;
        self.needs_redraw = true;
    }

    pub(crate) fn move_window_to_screen(
        &mut self,
        index: usize,
        screen: usize,
        workspace: Option<u64>,
    ) {
        let from_screen = self.screen_of(&self.windows[index]);
        if from_screen == screen {
            return;
        }
        let from = self.screen_rect(from_screen);
        let left = self.windows[index].workspace;
        let workspace = workspace.unwrap_or_else(|| self.screens[screen].workspaces.active_id());
        self.windows[index].workspace = workspace;
        self.put_window(index, from, screen, None);
        if self.present(&self.windows[index]) {
            let from = self.windows[index]
                .geometry()
                .map(|rect| Look::hidden(rect.to_f64()).scaled(OPENING_SCALE));
            self.animate_window(index, Spring::STANDARD, from);
        }
        self.window_left_workspace(left);
        self.sync_surface_outputs();
        self.announce_workspaces();
    }

    pub(crate) fn dragged_onto(&self, window: &crate::Window, screen: usize) -> bool {
        let dragged = self
            .snap
            .as_ref()
            .is_some_and(|drag| drag.surface() == window.surface());
        let output = self.screen_rect(screen);
        dragged && window.geometry().is_some_and(|rect| rect.overlaps(output))
    }

    pub(crate) fn screen_beside(&self, from: usize, direction: (i32, i32)) -> Option<usize> {
        let (cx, cy) = center(self.screen_rect(from));
        let (ux, uy) = (f64::from(direction.0), f64::from(direction.1));
        self.screens
            .iter()
            .enumerate()
            .filter(|(index, screen)| *index != from && screen.mirror.is_none())
            .filter_map(|(index, screen)| {
                let (x, y) = center(screen.rect());
                let (dx, dy) = (x - cx, y - cy);
                let along = dx * ux + dy * uy;
                let across = (dx * uy).abs() + (dy * ux).abs();
                (along > 0.0).then_some((index, along + 2.0 * across))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    }

    pub(crate) fn move_to_screen_beside(&mut self, surface: &WlSurface, direction: (i32, i32)) {
        let Some(index) = self.window_index(surface) else {
            return;
        };
        let index = self.root_index(index);
        if self.on_full_screen_space(&self.windows[index]) {
            return;
        }
        let from = self.screen_of(&self.windows[index]);
        if let Some(screen) = self.screen_beside(from, direction) {
            self.move_window_to_screen(index, screen, None);
            self.focus(Some(surface.clone()));
        }
    }

    pub(crate) fn move_to_screen(&mut self, surface: &WlSurface, screen: usize) {
        let Some(index) = self.window_index(surface) else {
            return;
        };
        let index = self.root_index(index);
        if self.screens[screen].mirror.is_none() && !self.on_full_screen_space(&self.windows[index])
        {
            self.move_window_to_screen(index, screen, None);
        }
    }

    pub(crate) fn move_to_next_screen(&mut self, surface: &WlSurface) {
        let Some(index) = self.window_index(surface) else {
            return;
        };
        let index = self.root_index(index);
        if self.screens.len() < 2 || self.on_full_screen_space(&self.windows[index]) {
            return;
        }
        let next = (self.screen_of(&self.windows[index]) + 1) % self.screens.len();
        self.move_window_to_screen(index, next, None);
        self.focus(Some(surface.clone()));
    }

    pub(crate) fn withholds(&self, name: &str) -> bool {
        self.lid_closed && bande_edid::is_internal_connector(name)
    }

    fn any_screen_shown(&self) -> bool {
        self.screens
            .iter()
            .any(|screen| !screen.parked && !self.withholds(&screen.name()))
    }

    fn add_arranged(&mut self, config: OutputConfig) {
        let Some(default) = config.default_settings() else {
            return;
        };
        let heads: Vec<OutputConfig> = self
            .screens
            .iter()
            .filter(|screen| !screen.parked)
            .map(|screen| screen.config.clone())
            .chain([config.clone()])
            .collect();
        let main = self.main_screen().name();
        let settings = crate::arrange::arrange(&heads, &main, &self.display_config)
            .into_iter()
            .find(|display| display.name == config.name)
            .map_or(default, |display| display.settings);
        self.add_screen(config, settings);
    }

    fn rebalance_withheld(&mut self) {
        let (returning, kept) = std::mem::take(&mut self.withheld)
            .into_iter()
            .partition(|config| !self.withholds(&config.name));
        self.withheld = kept;
        for config in returning {
            self.add_arranged(config);
        }
        if !self.any_screen_shown() {
            if self.screens.iter().all(|screen| screen.parked)
                && let Some(config) = self.withheld.pop()
            {
                self.add_arranged(config);
            }
            return;
        }
        while let Some(screen) = self
            .screens
            .iter()
            .position(|screen| !screen.parked && self.withholds(&screen.name()))
        {
            self.withheld.push(self.screens[screen].config.clone());
            self.remove_screen(screen);
        }
    }

    fn parked_screen(&self) -> Option<usize> {
        self.screens.iter().position(|screen| screen.parked)
    }

    fn add_screen(&mut self, config: OutputConfig, settings: OutputSettings) {
        let identity = config.identity();
        let parked = self.parked_screen();
        if let Some(screen) = parked.filter(|screen| {
            let known = &self.screens[*screen];
            known.name() == config.name && known.config.identity() == identity
        }) {
            self.screens[screen].parked = false;
            self.screens[screen].config = config;
            self.after_screens_changed();
            return;
        }
        if parked.is_none() && self.screen_named(&config.name).is_some() {
            return;
        }
        self.screens
            .push(Screen::new(&self.display_handle, config, settings));
        let screen = self.screens.len() - 1;
        self.bring_back(&self.identity_of(screen), screen);
        match parked {
            Some(parked) => self.remove_screen(parked),
            None => self.after_screens_changed(),
        }
    }

    fn bring_back(&mut self, identity: &str, screen: usize) {
        let Some(at) = self
            .departed
            .iter()
            .position(|departed| departed.identity == identity)
        else {
            return;
        };
        let departed = self.departed.remove(at);
        let fresh = self.screens[screen].workspaces.active_id();
        let returning: Vec<_> = departed
            .windows
            .iter()
            .filter_map(|away| {
                let index = self.window_index(&away.surface)?;
                let workspace = self.windows[index].workspace;
                let comes_back = if away.shown {
                    workspace == departed.landed
                } else {
                    departed.spaces.contains(&workspace)
                };
                comes_back.then(|| {
                    let from = self.screen_rect(self.screen_of(&self.windows[index]));
                    (index, from, away.frame, away.restore)
                })
            })
            .collect();
        let mut spaces = Vec::new();
        for holder in &mut self.screens {
            let held: Vec<u64> = holder
                .workspaces
                .ids()
                .into_iter()
                .filter(|id| departed.spaces.contains(id))
                .collect();
            if !held.is_empty() {
                spaces.extend(holder.workspaces.take(&held));
            }
        }
        self.screens[screen].workspaces.adopt(spaces);
        let origin = self.screen_rect(screen).loc;
        for (index, from, frame, restore) in returning {
            if !departed.spaces.contains(&self.windows[index].workspace) {
                self.windows[index].workspace = fresh;
            }
            self.put_window(
                index,
                from,
                screen,
                Some(Rectangle::new(origin + frame.loc, frame.size)),
            );
            self.windows[index].restore =
                restore.map(|restore| Rectangle::new(origin + restore.loc, restore.size));
        }
    }

    pub(crate) fn remove_screen(&mut self, screen: usize) {
        if self.screens.len() < 2 {
            self.screens[screen].parked = true;
            return;
        }
        let from = self.screen_rect(screen);
        let identity = self.identity_of(screen);
        let shown = self.screens[screen].workspaces.active_id();
        let spaces: Vec<u64> = self.screens[screen]
            .workspaces
            .ids()
            .into_iter()
            .filter(|id| *id != shown)
            .collect();
        let windows: Vec<Away> = self
            .windows
            .iter()
            .filter(|window| window.workspace == shown || spaces.contains(&window.workspace))
            .filter_map(|window| {
                let geometry = window.geometry()?;
                Some(Away {
                    surface: window.surface().clone(),
                    frame: Rectangle::new(geometry.loc - from.loc, geometry.size),
                    restore: window
                        .restore
                        .map(|restore| Rectangle::new(restore.loc - from.loc, restore.size)),
                    shown: window.workspace == shown,
                })
            })
            .collect();
        let removed = self.screens.remove(screen);
        let taken = removed.workspaces.clone().take(&spaces);
        self.screens[0].workspaces.adopt(taken);
        let landed = self.screens[0].workspaces.active_id();
        for layer in layer_map_for_output(&removed.output).layers() {
            layer.layer_surface().send_close();
        }
        let barriers = removed.retire(&self.display_handle);
        self.signal_barriers(barriers);
        self.stop_captures_of_lost_targets();
        for index in 0..self.windows.len() {
            let workspace = self.windows[index].workspace;
            if workspace == shown {
                self.windows[index].workspace = landed;
            }
            if workspace == shown || spaces.contains(&workspace) {
                self.put_window(index, from, 0, None);
            }
        }
        self.departed
            .retain(|departed| departed.identity != identity);
        self.departed.push(Departed {
            identity,
            spaces,
            landed,
            windows,
        });
        self.after_screens_changed();
    }

    pub(crate) fn configure_screen(&mut self, screen: usize, settings: OutputSettings) {
        if self.screens[screen].settings == settings {
            return;
        }
        let before = self.screen_rect(screen);
        let pointer_here = self.screen_at(self.pointer_location) == Some(screen);
        self.screens[screen].apply(settings);
        let after = self.screen_rect(screen);
        if pointer_here {
            let relative = self.pointer_location - before.loc.to_f64();
            self.pointer_location = after.loc.to_f64()
                + Point::from((
                    relative.x * f64::from(after.size.w) / f64::from(before.size.w.max(1)),
                    relative.y * f64::from(after.size.h) / f64::from(before.size.h.max(1)),
                ));
        }
        if before != after {
            for index in 0..self.windows.len() {
                if self.screen_of(&self.windows[index]) != screen {
                    continue;
                }
                if before.size == after.size {
                    self.shift_window(index, after.loc - before.loc);
                } else {
                    self.put_window(index, before, screen, None);
                }
            }
        }
        self.after_screens_changed();
    }

    fn shift_window(&mut self, index: usize, by: Point<i32, Logical>) {
        let window = &mut self.windows[index];
        window.location += by;
        window.motion = None;
        if let Some(restore) = &mut window.restore {
            restore.loc += by;
        }
        if let Some((_, rect)) = &mut window.tile {
            rect.loc += by;
        }
        if let Some((_, at)) = &mut window.pending_location {
            *at += by;
        }
        if let Some(resize) = &mut window.resize {
            resize.initial.loc += by;
        }
    }

    pub(crate) fn make_main(&mut self, screen: usize) {
        if screen == 0 || screen >= self.screens.len() {
            return;
        }
        let main = self.screens.remove(screen);
        self.screens.insert(0, main);
        self.after_screens_changed();
    }

    pub(crate) fn arrange_screens(&mut self) {
        let heads: Vec<OutputConfig> = self
            .screens
            .iter()
            .map(|screen| screen.config.clone())
            .collect();
        let main = self.main_screen().name();
        let arranged = crate::arrange::arrange(&heads, &main, &self.display_config);
        for display in &arranged {
            if let Some(screen) = self.screen_named(&display.name) {
                self.configure_screen(screen, display.settings);
                let screen = &mut self.screens[screen];
                screen.redraw |= screen.colour_profile != display.colour_profile
                    || screen.deep_colour != display.deep_colour
                    || screen.hdr != display.hdr;
                screen.colour_profile.clone_from(&display.colour_profile);
                screen.variable_refresh = display.variable_refresh;
                screen.deep_colour = display.deep_colour;
                screen.hdr = display.hdr;
            }
        }
        self.offer_colour_management();
        if let Some(main) = arranged
            .first()
            .and_then(|display| self.screen_named(&display.name))
        {
            self.make_main(main);
        }
        for display in &arranged {
            self.mirror_screen(&display.name, display.mirror.as_deref());
        }
    }

    fn mirror_screen(&mut self, name: &str, source: Option<&str>) {
        let Some(screen) = self.screen_named(name) else {
            return;
        };
        let source = source.and_then(|source| self.screen_named(source));
        let Some(source) = source else {
            if self.screens[screen].mirror.take().is_some() {
                self.after_screens_changed();
            }
            return;
        };
        let moved: Vec<usize> = (0..self.windows.len())
            .filter(|index| self.screen_of(&self.windows[*index]) == screen)
            .collect();
        let mirror = Some(self.screens[source].name());
        let remirrored = self.screens[screen].mirror != mirror;
        self.screens[screen].mirror = mirror;
        let mut changed = remirrored || !moved.is_empty();
        for index in moved {
            self.move_window_to_screen(index, source, None);
        }
        let shown = self.screen_rect(source);
        let current = self.screens[screen].settings;
        let frame = current.transform.transform_size(current.mode.size);
        let scale = (f64::from(frame.w) / f64::from(shown.size.w.max(1)))
            .min(f64::from(frame.h) / f64::from(shown.size.h.max(1)));
        let settings = OutputSettings {
            scale,
            position: shown.loc,
            ..current
        };
        if settings != current {
            self.screens[screen].apply(settings);
            changed = true;
        }
        if changed {
            self.after_screens_changed();
        }
    }

    fn after_screens_changed(&mut self) {
        self.end_switcher();
        self.dismiss_assist();
        self.drop_window_menu();
        self.close_force_quit();
        self.announce_outputs();
        self.pointer_location = self.nearest_on_screens(self.pointer_location);
        self.sync_surface_outputs();
        self.resize_lock_surfaces();
        self.reload_cursor();
        self.relayout_overview();
        self.needs_redraw = true;
        for screen in &mut self.screens {
            screen.redraw = true;
        }
        self.tidy_workspaces();
        self.refocus_pointer();
    }
}

impl Compositor {
    pub fn outputs(&self) -> Vec<String> {
        self.state.screens.iter().map(Screen::name).collect()
    }

    pub fn colour_profile(&self, output: &str) -> Option<&str> {
        self.state
            .screen_named(output)
            .and_then(|screen| self.state.screens[screen].colour_profile.as_deref())
    }

    pub fn deep_colour(&self, output: &str) -> bool {
        self.state
            .screen_named(output)
            .is_none_or(|screen| self.state.screens[screen].deep_colour)
    }

    pub fn wants_hdr(&self, output: &str) -> bool {
        self.state
            .screen_named(output)
            .is_some_and(|screen| self.state.screens[screen].hdr)
    }

    pub fn output_settings(&self, output: &str) -> Option<OutputSettings> {
        Some(self.state.screens[self.state.screen_named(output)?].settings)
    }

    pub fn add_output(&mut self, config: OutputConfig) {
        self.state.power_new_output(&config.name);
        if self.state.withholds(&config.name) && self.state.any_screen_shown() {
            self.state.withheld.push(config);
            return;
        }
        self.state.add_arranged(config);
        self.state.rebalance_withheld();
        self.state.arrange_screens();
    }

    pub fn remove_output(&mut self, output: &str) {
        let withheld = self.state.withheld.len();
        self.state.withheld.retain(|config| config.name != output);
        if self.state.withheld.len() == withheld
            && let Some(screen) = self.state.screen_named(output)
        {
            self.state.remove_screen(screen);
        }
        self.state.rebalance_withheld();
        self.state.arrange_screens();
    }

    pub fn lid_closed(&self) -> bool {
        self.state.lid_closed
    }

    pub fn set_lid_closed(&mut self, closed: bool) {
        if self.state.lid_closed == closed {
            return;
        }
        tracing::info!("the lid was {}", if closed { "closed" } else { "opened" });
        self.state.lid_closed = closed;
        match closed {
            true => self.state.report_to_session(SessionReport::LidClosed),
            false => self.state.note_activity(),
        }
        self.state.rebalance_withheld();
        self.state.arrange_screens();
        self.state.needs_redraw = true;
    }

    pub fn refit_output(&mut self, config: OutputConfig) {
        if let Some(withheld) = self
            .state
            .withheld
            .iter_mut()
            .find(|withheld| withheld.name == config.name)
        {
            *withheld = config;
            return;
        }
        if let Some(screen) = self.state.screen_named(&config.name) {
            self.state.screens[screen].config = config;
            self.state.arrange_screens();
            self.state.needs_redraw = true;
            self.state.outputs_refitted = true;
        }
    }

    pub fn take_outputs_refitted(&mut self) -> bool {
        std::mem::take(&mut self.state.outputs_refitted)
    }

    pub fn set_display_config(&mut self, config: bande_config::Config) {
        self.state.night_light.configure(config.night_light);
        let room = |bar: &bande_config::Bar| (bar.auto_hide, bar.window_gap());
        if room(&self.state.display_config.bar) != room(&config.bar) {
            for screen in &mut self.state.screens {
                screen.fitted_to = Rectangle::default();
            }
        }
        self.state.display_config = config;
        self.state.arrange_screens();
        self.state.fit_to_placement_areas();
    }

    pub fn configure_output(&mut self, output: &str, settings: OutputSettings) {
        if let Some(screen) = self.state.screen_named(output) {
            self.state.configure_screen(screen, settings);
        }
    }

    pub fn main_output(&self) -> String {
        self.state.main_screen().name()
    }
}
