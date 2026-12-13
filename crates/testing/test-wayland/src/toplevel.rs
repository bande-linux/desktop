use wayland_client::protocol::wl_shm::Format;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_popup::{self, XdgPopup};
use wayland_protocols::xdg::shell::client::xdg_positioner::{
    Anchor, ConstraintAdjustment, Gravity, XdgPositioner,
};
use wayland_protocols::xdg::shell::client::xdg_toplevel::{self, XdgToplevel};

use crate::{Compositor, Globals, RED, ShmImage, TestClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PopupRequest {
    pub parent: usize,
    pub anchor_rect: (i32, i32, i32, i32),
    pub size: (i32, i32),
    pub adjustment: ConstraintAdjustment,
    pub grab: bool,
    pub color: [u8; 4],
}

#[derive(Default)]
pub(crate) struct Toplevels {
    popups: Vec<(XdgPopup, bool)>,
    configured: (i32, i32),
}

impl TestClient {
    pub fn open_popup(&mut self, server: &mut Compositor, request: &PopupRequest) -> usize {
        let qh = self.queue.handle();
        let compositor = self.globals.compositor.as_ref().expect("wl_compositor");
        let wm_base = self.globals.wm_base.as_ref().expect("xdg_wm_base");
        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let positioner = wm_base.create_positioner(&qh, ());
        let (x, y, width, height) = request.anchor_rect;
        positioner.set_anchor_rect(x, y, width, height);
        positioner.set_size(request.size.0, request.size.1);
        positioner.set_anchor(Anchor::BottomRight);
        positioner.set_gravity(Gravity::BottomRight);
        positioner.set_constraint_adjustment(request.adjustment);
        let popup =
            xdg_surface.get_popup(Some(&self.windows[request.parent].1), &positioner, &qh, ());
        positioner.destroy();
        if request.grab {
            let input = &self.globals.input;
            popup.grab(
                input.seat.as_ref().expect("use_seat first"),
                input.button_serial,
            );
        }
        surface.commit();
        self.globals.toplevels.popups.push((popup, false));
        self.exchange(server);
        let (width, height) = request.size;
        let pixels = request
            .color
            .repeat(usize::try_from(width * height).expect("buffer size"));
        let buffer = self.shm_buffer(&ShmImage {
            width,
            height,
            stride: width * 4,
            format: Format::Argb8888,
            bytes: &pixels,
        });
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, width, height);
        surface.commit();
        self.exchange(server);
        self.globals.toplevels.popups.len() - 1
    }

    pub fn set_window_geometry(
        &mut self,
        server: &mut Compositor,
        index: usize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) {
        self.windows[index]
            .1
            .set_window_geometry(x, y, width, height);
        self.windows[index].0.commit();
        self.exchange(server);
    }

    pub fn maximize(&mut self, server: &mut Compositor, index: usize) {
        self.windows[index].2.set_maximized();
        self.exchange(server);
    }

    pub fn minimize(&mut self, server: &mut Compositor, index: usize) {
        self.windows[index].2.set_minimized();
        self.exchange(server);
    }

    pub fn configured_size(&self) -> (i32, i32) {
        self.globals.toplevels.configured
    }

    pub fn fill_configured_size(&mut self, server: &mut Compositor, index: usize) {
        self.exchange(server);
        let (width, height) = self.globals.toplevels.configured;
        let bytes = RED.repeat(usize::try_from(width * height).expect("buffer size"));
        let image = ShmImage {
            width,
            height,
            stride: width * 4,
            format: Format::Xrgb8888,
            bytes: &bytes,
        };
        self.commit_buffer(index, &image, (0, 0, width, height));
        self.exchange(server);
    }

    pub fn popup_dismissed(&self, index: usize) -> bool {
        self.globals.toplevels.popups[index].1
    }
}

impl Dispatch<XdgPopup, ()> for Globals {
    fn event(
        globals: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::PopupDone = event
            && let Some(known) = globals
                .toplevels
                .popups
                .iter_mut()
                .find(|(known, _)| known == popup)
        {
            known.1 = true;
        }
    }
}

delegate_noop!(Globals: ignore XdgPositioner);

impl Dispatch<XdgToplevel, ()> for Globals {
    fn event(
        globals: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            globals.toplevels.configured = (width, height);
        }
    }
}
