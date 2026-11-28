use std::time::Duration;

use accesskit::{Action, ActionRequest, Role};
use bande_l10n::tr;

use bande_graphics::{
    Color, ControlHover, DOUBLE_CLICK_INTERVAL, Palette, RESIZE_WALL_BAND, Rect, ResizeEdge, Scene,
    Scheme, TextAlign, TitleBar, WalledSides, WindowButtons, WindowControl, WindowControls,
    resize_zone, title_style, walled_resize_zone, window_controls_width,
};
use bande_render::{VulkanRenderer, VulkanTexture};
use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::Id;
use smithay::backend::renderer::{ContextId, ImportMem, Renderer, Texture};
use smithay::desktop::WindowSurfaceType;
use smithay::desktop::utils::under_from_surface_tree;
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Buffer as BufferCoords, Logical, Physical, Point, Rectangle, Transform};

use crate::access::Announcer;
use crate::access::{Entry, Group, entry_of, grouped};
use crate::cursor_set::Pointer;
use crate::grab::resize_pointer;
use crate::input::{BTN_LEFT, BTN_RIGHT};
use crate::label::Labels;
use crate::menu_button::menu_address;
use crate::scene::Piece;
use crate::shell::toplevel_names;
use crate::state::{Compositor, Placed, State};
use crate::window::Window;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Zone {
    Control(WindowControl),
    TitleBar,
    Resize(ResizeEdge),
}

impl Zone {
    fn pointer(self, window: Option<&Window>) -> Pointer {
        match (self, window) {
            (Self::Resize(edge), Some(window)) => resize_pointer(window, protocol_edge(edge)),
            _ => CursorIcon::Default.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Look {
    title: String,
    width: i32,
    scale: u64,
    active: bool,
    scheme: Scheme,
    hovered: Option<WindowControl>,
    pressed: Option<WindowControl>,
    maximized: bool,
    maximizable: bool,
    alternate: bool,
    menu: Option<bool>,
    buttons: WindowButtons,
    offset: i32,
    height: i32,
    over_content: bool,
}

#[derive(Debug, Clone)]
struct Painted {
    look: Look,
    context: ContextId<VulkanTexture>,
    id: Id,
    texture: VulkanTexture,
}

#[derive(Debug, Default)]
pub(crate) struct Frame {
    pub(crate) hovered: Option<WindowControl>,
    pub(crate) pressed: Option<WindowControl>,
    pub(crate) menus_open: bool,
    painted: Option<Painted>,
}

#[derive(Default)]
pub(crate) struct Decorations {
    pub(crate) scheme: Scheme,
    pub(crate) buttons: WindowButtons,
    pointed: Option<(WlSurface, Zone)>,
    last_click: Option<(WlSurface, u32)>,
    pub(crate) announcer: Announcer,
    announced: Option<Announced>,
}

#[derive(Clone, PartialEq)]
struct Announced {
    surface: WlSurface,
    title: String,
    fixed: bool,
    menu: bool,
    buttons: WindowButtons,
}

fn control_label(control: WindowControl) -> String {
    match control {
        WindowControl::Close => tr!("Close"),
        WindowControl::Minimize => tr!("Minimize"),
        WindowControl::Maximize => tr!("Maximize"),
        WindowControl::Menu => tr!("Menus"),
    }
}

fn zone_at(window: &Window, location: Point<f64, Logical>, buttons: WindowButtons) -> Option<Zone> {
    let bar = window.title_bar_height();
    let over_content = window.controls_over_content_height();
    let height = bar.max(over_content);
    let rect = window.geometry()?;
    let point = local_point(rect, location);
    let frame = Rect::new(0.0, 0.0, rect.size.w as f32, rect.size.h as f32);
    let ours = height > 0 || frame.contains(point);
    if let Some(edge) = resize_band(window, frame, point).filter(|_| ours) {
        return Some(Zone::Resize(edge));
    }
    if height == 0 || !frame.contains(point) || point.y >= height as f32 {
        return None;
    }
    let menu = menu_address(window.surface()).is_some();
    match WindowControl::at(point, frame.width, height as f32, menu, buttons) {
        Some(control) => Some(Zone::Control(control)),
        None => (bar > 0).then_some(Zone::TitleBar),
    }
}

fn outer_band(window: &Window, location: Point<f64, Logical>) -> Option<Zone> {
    if window.title_bar_height() != 0 {
        return None;
    }
    let rect = window.geometry()?;
    let point = local_point(rect, location);
    let frame = Rect::new(0.0, 0.0, rect.size.w as f32, rect.size.h as f32);
    if frame.contains(point) {
        return None;
    }
    resize_band(window, frame, point).map(Zone::Resize)
}

fn resizable(window: &Window) -> bool {
    !window.has_state(xdg_toplevel::State::Fullscreen) && !window.fixed_size()
}

fn resize_band(window: &Window, frame: Rect, point: bande_graphics::Point) -> Option<ResizeEdge> {
    resizable(window)
        .then(|| resize_zone(frame, point))
        .flatten()
}

fn local_point(
    rect: Rectangle<i32, Logical>,
    location: Point<f64, Logical>,
) -> bande_graphics::Point {
    bande_graphics::Point::new(
        (location.x - f64::from(rect.loc.x)) as f32,
        (location.y - f64::from(rect.loc.y)) as f32,
    )
}

fn protocol_edge(edge: ResizeEdge) -> xdg_toplevel::ResizeEdge {
    match edge {
        ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
        ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
        ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
        ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
        ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
        ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
        ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
    }
}

pub(crate) enum Target {
    Surface(WlSurface, Point<f64, Logical>),
    Frame(WlSurface, Zone),
}

impl Target {
    pub(crate) fn surface(&self) -> Option<(WlSurface, Point<f64, Logical>)> {
        match self {
            Target::Surface(surface, at) => Some((surface.clone(), *at)),
            Target::Frame(..) => None,
        }
    }

    pub(crate) fn frame(&self) -> Option<(WlSurface, Zone)> {
        match self {
            Target::Frame(surface, zone) => Some((surface.clone(), *zone)),
            Target::Surface(..) => None,
        }
    }
}

fn surface_at(
    surface: &WlSurface,
    origin: Point<i32, Logical>,
    location: Point<f64, Logical>,
) -> Option<Target> {
    under_from_surface_tree(surface, location, origin, WindowSurfaceType::ALL)
        .map(|(surface, at)| Target::Surface(surface, at.to_f64()))
}

impl State {
    fn walled_band(&self, window: &Window, location: Point<f64, Logical>) -> Option<Zone> {
        if !resizable(window) {
            return None;
        }
        let rect = window.geometry()?;
        let usable = self.usable_area(self.screen_of(window));
        let no_room = |room: i32| (room as f32) < RESIZE_WALL_BAND;
        let walled = WalledSides {
            left: no_room(rect.loc.x - usable.loc.x),
            right: no_room(usable.loc.x + usable.size.w - rect.loc.x - rect.size.w),
            bottom: no_room(usable.loc.y + usable.size.h - rect.loc.y - rect.size.h),
        };
        let frame = Rect::new(0.0, 0.0, rect.size.w as f32, rect.size.h as f32);
        walled_resize_zone(frame, walled, local_point(rect, location)).map(Zone::Resize)
    }

    pub(crate) fn pointer_target(&self, location: Point<f64, Logical>) -> Option<Target> {
        let screen = self.screen_at(location)?;
        let dragged = self.dragged_window().map(|(surface, _)| surface);
        self.scene(false, screen)
            .into_iter()
            .find_map(|placed| match placed {
                Placed::Surface(surface, origin) => surface_at(&surface, origin, location),
                Placed::Window(_, window) if Some(window.surface()) == dragged.as_ref() => None,
                Placed::Window(_, window) => self
                    .walled_band(window, location)
                    .or_else(|| zone_at(window, location, self.decorations.buttons))
                    .map(|zone| Target::Frame(window.surface().clone(), zone))
                    .or_else(|| surface_at(window.surface(), window.surface_origin(), location))
                    .or_else(|| {
                        outer_band(window, location)
                            .map(|zone| Target::Frame(window.surface().clone(), zone))
                    }),
                Placed::Closing(_) | Placed::Overview(_) | Placed::Backdrop(_) => None,
            })
    }

    pub(crate) fn point_at_frame(
        &mut self,
        pointed: Option<(WlSurface, Zone)>,
        over_surface: bool,
    ) {
        for window in &mut self.windows {
            let over = match &pointed {
                Some((surface, Zone::Control(control))) if surface == window.surface() => {
                    Some(*control).filter(|control| {
                        *control != WindowControl::Maximize || !window.fixed_size()
                    })
                }
                _ => None,
            };
            if window.frame.hovered != over {
                window.frame.hovered = over;
                self.needs_redraw = true;
            }
        }
        let on_maximize = self
            .windows
            .iter()
            .find(|window| window.frame.hovered == Some(WindowControl::Maximize))
            .map(|window| window.surface().clone());
        self.rest_on_maximize(on_maximize);
        let previous = std::mem::replace(&mut self.decorations.pointed, pointed.clone());
        match pointed {
            Some(pointed) => {
                if previous != Some(pointed) {
                    self.reload_cursor();
                    self.needs_redraw = true;
                }
            }
            None if previous.is_some() && !over_surface => self.show_cursor(CursorIcon::Default),
            None => {}
        }
    }

    pub(crate) fn frame_cursor(&self) -> Option<Pointer> {
        let (surface, zone) = self.decorations.pointed.as_ref()?;
        let window = self.window_index(surface).map(|index| &self.windows[index]);
        Some(zone.pointer(window))
    }

    pub(crate) fn owned_cursor(&self) -> Option<Pointer> {
        self.drag_cursor()
            .map(Pointer::from)
            .or_else(|| self.held_cursor())
            .or_else(|| self.frame_cursor())
    }

    pub(crate) fn show_cursor(&mut self, icon: CursorIcon) {
        self.load_named_cursor(icon);
        self.cursor_status = CursorImageStatus::Named(icon);
        self.cursor_owner = None;
        self.needs_redraw = true;
    }

    pub(crate) fn press_frame(
        &mut self,
        (surface, zone): (WlSurface, Zone),
        button: u32,
        time: u32,
    ) -> bool {
        self.focus(Some(surface.clone()));
        if button != BTN_LEFT {
            self.swallowed_button = Some(button);
            if button == BTN_RIGHT && matches!(zone, Zone::Control(_) | Zone::TitleBar) {
                self.open_window_menu(&surface, self.pointer_location, false);
            }
            return true;
        }
        match zone {
            Zone::Control(WindowControl::Menu) => {
                if !self.show_menus_of(&surface) {
                    self.swallowed_button = Some(button);
                }
                true
            }
            Zone::Control(control) => {
                if let Some(index) = self.window_index(&surface) {
                    self.windows[index].frame.pressed = Some(control);
                    self.needs_redraw = true;
                }
                if control == WindowControl::Maximize
                    && self
                        .window_index(&surface)
                        .is_some_and(|index| !self.windows[index].fixed_size())
                {
                    self.press_maximize(&surface);
                }
                true
            }
            Zone::TitleBar => {
                let double = self
                    .decorations
                    .last_click
                    .take()
                    .is_some_and(|(clicked, at)| {
                        clicked == surface
                            && Duration::from_millis(u64::from(time.wrapping_sub(at)))
                                <= DOUBLE_CLICK_INTERVAL
                    });
                if double {
                    self.swallowed_button = Some(button);
                    self.toggle_maximize(&surface);
                    return true;
                }
                self.decorations.last_click = Some((surface.clone(), time));
                self.move_from_title_bar(&surface, button);
                false
            }
            Zone::Resize(edges) => {
                self.resize_from_frame(&surface, protocol_edge(edges), button);
                false
            }
        }
    }

    pub(crate) fn release_frame(&mut self, button: u32) -> bool {
        if button != BTN_LEFT {
            return false;
        }
        let Some(index) = self
            .windows
            .iter()
            .position(|window| window.frame.pressed.is_some())
        else {
            return false;
        };
        let control = self.windows[index].frame.pressed.take();
        self.needs_redraw = true;
        let surface = self.windows[index].surface().clone();
        let released_on = self
            .pointer_target(self.pointer_location)
            .and_then(|target| target.frame());
        if released_on.as_ref().map(|(on, zone)| (on, *zone))
            != control.map(|control| (&surface, Zone::Control(control)))
        {
            return true;
        }
        match control {
            Some(WindowControl::Close) => self.windows[index].toplevel.send_close(),
            Some(WindowControl::Minimize) => self.minimize(&surface),
            Some(WindowControl::Maximize) if self.windows[index].fixed_size() => {}
            Some(WindowControl::Maximize) if self.alternate_held() => self.fullscreen(&surface),
            Some(WindowControl::Maximize) => self.toggle_maximize(&surface),
            Some(WindowControl::Menu) | None => {}
        }
        true
    }

    pub(crate) fn toggle_maximize(&mut self, surface: &WlSurface) {
        let Some(index) = self.window_index(surface) else {
            return;
        };
        let (_, maximized) = self.windows[index].placed_states();
        if maximized {
            self.unmaximize(surface);
        } else {
            self.maximize(surface);
        }
    }

    pub(crate) fn has_compositor_controls(&self) -> bool {
        self.windows.iter().any(|window| {
            window.title_bar_height() > 0 || window.controls_over_content_height() > 0
        })
    }

    fn alternate_held(&self) -> bool {
        self.seat
            .get_keyboard()
            .is_some_and(|keyboard| keyboard.modifier_state().alt)
    }

    fn framed_focus(&self) -> Option<Announced> {
        let surface = self.focused_window()?;
        let window = &self.windows[self.window_index(&surface)?];
        if window.title_bar_height() == 0 && window.controls_over_content_height() == 0 {
            return None;
        }
        Some(Announced {
            title: toplevel_names(&surface).0,
            fixed: window.fixed_size(),
            menu: menu_address(&surface).is_some(),
            buttons: self.decorations.buttons,
            surface,
        })
    }

    fn announce_frame(&mut self) {
        let focus = self.framed_focus();
        if focus == self.decorations.announced {
            return;
        }
        self.decorations.announced.clone_from(&focus);
        let Some(focus) = focus else {
            self.decorations.announcer.withdraw();
            return;
        };
        let group = Group {
            role: Role::TitleBar,
            item_role: Role::Button,
            label: focus.title.clone(),
            clickable: true,
            entries: WindowControl::shown(focus.menu, focus.buttons)
                .map(|control| {
                    Entry::new(control_label(control))
                        .disabled(control == WindowControl::Maximize && focus.fixed)
                })
                .collect(),
        };
        self.decorations
            .announcer
            .publish(false, || grouped(&focus.title, &[group], None));
    }

    pub(crate) fn frame_action(&mut self, request: &ActionRequest) {
        let Some(focus) = self.decorations.announced.clone() else {
            return;
        };
        let control = entry_of(request.target_node)
            .filter(|(group, _)| *group == 0 && request.action == Action::Click)
            .and_then(|(_, index)| WindowControl::shown(focus.menu, focus.buttons).nth(index));
        let Some(index) = self.window_index(&focus.surface) else {
            return;
        };
        match control {
            Some(WindowControl::Close) => self.windows[index].toplevel.send_close(),
            Some(WindowControl::Minimize) => self.minimize(&focus.surface),
            Some(WindowControl::Maximize) if !focus.fixed => self.toggle_maximize(&focus.surface),
            Some(WindowControl::Menu) => {
                self.show_menus_of(&focus.surface);
            }
            Some(WindowControl::Maximize) | None => {}
        }
    }

    pub(crate) fn paint_title_bars(&mut self, renderer: &mut VulkanRenderer) {
        self.announce_frame();
        let key = self.focused_window();
        let alternate = self.alternate_held();
        let scales: Vec<f64> = self
            .windows
            .iter()
            .map(|window| self.screens[self.screen_of(window)].scale())
            .collect();
        let scheme = self.decorations.scheme;
        let buttons = self.decorations.buttons;
        let palette = Palette::for_scheme(scheme);
        let context = renderer.context_id();
        let labels = self.labels.get_mut();
        for (window, scale) in self.windows.iter_mut().zip(scales) {
            let bar = window.title_bar_height();
            let height = bar.max(window.controls_over_content_height());
            let Some(rect) = window.geometry().filter(|_| height > 0) else {
                window.frame.painted = None;
                continue;
            };
            let menu = menu_address(window.surface()).map(|_| window.frame.menus_open);
            let (title, width) = if bar > 0 {
                (toplevel_names(window.surface()).0, rect.size.w)
            } else {
                let well = window_controls_width(menu.is_some()).ceil() as i32;
                (String::new(), well.min(rect.size.w))
            };
            let offset = match buttons {
                WindowButtons::Right => rect.size.w - width,
                WindowButtons::Left => 0,
            };
            let look = Look {
                title,
                width,
                scale: scale.to_bits(),
                active: key.as_ref() == Some(window.surface()),
                scheme,
                hovered: window.frame.hovered,
                pressed: window.frame.pressed,
                maximized: window.has_state(xdg_toplevel::State::Maximized),
                maximizable: !window.fixed_size(),
                alternate,
                menu,
                buttons,
                offset,
                height,
                over_content: bar == 0,
            };
            if window
                .frame
                .painted
                .as_ref()
                .is_some_and(|painted| painted.look == look && painted.context == context)
            {
                continue;
            }
            match paint_title_bar(labels, &look, &palette, renderer) {
                Some(texture) => {
                    window.frame.painted = Some(Painted {
                        look,
                        context: context.clone(),
                        id: Id::new(),
                        texture,
                    });
                }
                None => window.frame.painted = None,
            }
        }
    }
}

impl Compositor {
    pub fn set_dark_appearance(&mut self, dark: bool) {
        self.state.decorations.scheme = if dark { Scheme::Dark } else { Scheme::Light };
        self.state.refresh_materials();
        self.state.needs_redraw = true;
    }

    pub fn set_window_buttons(&mut self, buttons: WindowButtons) {
        self.state.decorations.buttons = buttons;
        self.state.needs_redraw = true;
    }
}

fn paint_title_bar(
    labels: &mut Labels,
    look: &Look,
    palette: &Palette,
    renderer: &mut VulkanRenderer,
) -> Option<VulkanTexture> {
    let controls = WindowControls {
        width: look.width as f32,
        height: look.height as f32,
        palette,
        active: look.active,
        hover: ControlHover::only(look.hovered),
        pressed: look
            .pressed
            .filter(|pressed| look.hovered == Some(*pressed)),
        maximized: look.maximized,
        maximizable: look.maximizable,
        alternate: look.alternate && look.active,
        menu_open: look.menu,
        buttons: look.buttons,
    };
    let items = if look.over_content {
        controls.items()
    } else {
        let title = labels.text().paragraph(
            &look.title,
            title_style(palette, look.active),
            None,
            TextAlign::Start,
        );
        TitleBar { title, controls }.items()
    };
    let scene = Scene {
        width: look.width.unsigned_abs(),
        height: look.height.unsigned_abs(),
        background: Color::TRANSPARENT,
        items,
    };
    let (rgba, size) = labels.rasterise(&scene, f64::from_bits(look.scale))?;
    renderer
        .import_memory(&rgba, Fourcc::Abgr8888, size.into(), false)
        .inspect_err(|error| tracing::warn!("cannot upload a title bar: {error}"))
        .ok()
}

impl Window {
    pub(crate) fn title_bar_piece(&self, scale: f64) -> Option<Piece> {
        let painted = self.frame.painted.as_ref()?;
        let texture = (
            f64::from(painted.texture.width()),
            f64::from(painted.texture.height()),
        );
        let size = (
            bande_graphics::pixels(painted.look.width.unsigned_abs(), scale) as i32,
            bande_graphics::pixels(painted.look.height.unsigned_abs(), scale) as i32,
        );
        let offset: Point<i32, Logical> = (painted.look.offset, 0).into();
        let location: Point<i32, Physical> = (self.location + offset)
            .to_f64()
            .to_physical(scale)
            .to_i32_round();
        Some(Piece {
            id: painted.id.clone(),
            texture: painted.texture.clone(),
            src: Rectangle::<f64, BufferCoords>::from_size(texture.into()),
            transform: Transform::Normal,
            geometry: Rectangle::new(location, size.into()),
        })
    }
}
