use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
    Layer, ZwlrLayerShellV1,
};
pub use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor;
use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
    self, KeyboardInteractivity, ZwlrLayerSurfaceV1,
};

use crate::{Compositor, Globals, ShmImage, TestClient};

pub struct Bar {
    surface: WlSurface,
    bar: ZwlrLayerSurfaceV1,
}

impl TestClient {
    pub fn show_blurred_panel(&mut self, server: &mut Compositor, image: &ShmImage) {
        let qh = self.queue.handle();
        let shell: ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 1);
        let compositor = self.globals.compositor.as_ref().expect("wl_compositor");
        let surface = compositor.create_surface(&qh, ());
        let panel =
            shell.get_layer_surface(&surface, None, Layer::Top, "panel".to_owned(), &qh, ());
        panel.set_size(image.width.unsigned_abs(), image.height.unsigned_abs());
        panel.set_anchor(Anchor::Top);
        surface.commit();
        self.exchange(server);
        self.blur_surface(&surface, (image.width, image.height));
        self.attach(&surface, image, (0, 0, image.width, image.height));
        self.exchange(server);
    }

    pub fn show_bar(&mut self, server: &mut Compositor, anchor: Anchor, zone: i32) -> Bar {
        let qh = self.queue.handle();
        let shell: ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 1);
        let compositor = self.globals.compositor.as_ref().expect("wl_compositor");
        let surface = compositor.create_surface(&qh, ());
        let bar = shell.get_layer_surface(&surface, None, Layer::Top, "bar".to_owned(), &qh, ());
        bar.set_size(
            if anchor.contains(Anchor::Left | Anchor::Right) {
                0
            } else {
                1
            },
            if anchor.contains(Anchor::Top | Anchor::Bottom) {
                0
            } else {
                1
            },
        );
        bar.set_anchor(anchor);
        bar.set_exclusive_zone(zone);
        surface.commit();
        self.exchange(server);
        Bar { surface, bar }
    }

    pub fn show_overlay(&mut self, server: &mut Compositor, image: &ShmImage) -> WlSurface {
        let qh = self.queue.handle();
        let shell: ZwlrLayerShellV1 = self.bind("zwlr_layer_shell_v1", 4);
        let compositor = self.globals.compositor.as_ref().expect("wl_compositor");
        let surface = compositor.create_surface(&qh, ());
        let overlay = shell.get_layer_surface(
            &surface,
            None,
            Layer::Overlay,
            "overlay".to_owned(),
            &qh,
            (),
        );
        overlay.set_size(image.width.unsigned_abs(), image.height.unsigned_abs());
        overlay.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        surface.commit();
        self.exchange(server);
        self.attach(&surface, image, (0, 0, image.width, image.height));
        self.exchange(server);
        surface
    }

    pub fn has_keyboard_on(&self, surface: &WlSurface) -> bool {
        self.globals.input.keyboard_focus.as_ref() == Some(surface)
    }

    pub fn set_bar_zone(&mut self, server: &mut Compositor, bar: &Bar, zone: i32) {
        bar.bar.set_exclusive_zone(zone);
        bar.surface.commit();
        self.exchange(server);
    }

    pub fn make_full_screen(&mut self, server: &mut Compositor, index: usize) {
        self.windows[index].2.set_fullscreen(None);
        self.exchange(server);
    }

    pub fn leave_full_screen(&mut self, server: &mut Compositor, index: usize) {
        self.windows[index].2.unset_fullscreen();
        self.exchange(server);
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Globals {
    fn event(
        _: &mut Self,
        panel: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            panel.ack_configure(serial);
        }
    }
}

delegate_noop!(Globals: ZwlrLayerShellV1);
