use bande_graphics::Palette;
use bande_l10n::tr;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::Rectangle;

use super::Frame;
use crate::motion::Look;
use crate::shell::toplevel_names;
use crate::state::State;
use crate::window::Window;

const MINIMIZED_SHARE: f64 = 0.3;
const MINIMIZED_GAP: f64 = 24.0;

pub(super) fn split_for_minimized(area: Frame, shown: bool, minimized: bool) -> (Frame, Frame) {
    if !shown || !minimized {
        return (area, area);
    }
    let below = area.size.h * MINIMIZED_SHARE;
    let above = (area.size.h - below - MINIMIZED_GAP).max(1.0);
    (
        Rectangle::new(area.loc, (area.size.w, above).into()),
        Rectangle::new(
            (area.loc.x, area.loc.y + above + MINIMIZED_GAP).into(),
            (area.size.w, below).into(),
        ),
    )
}

impl State {
    pub(crate) fn shown_minimized(&self, window: &Window) -> bool {
        window.is_minimized()
            && self.overview.app.is_some()
            && self.overview.slot(window.surface()).is_some()
    }

    pub(super) fn fade_minimized(&self, window: &Window, look: &mut Look, target: &mut Look) {
        if !window.is_minimized() {
            return;
        }
        target.alpha *= f64::from(Palette::DIMMED_ALPHA);
        if !self.reduce_motion {
            look.alpha = 0.0;
        }
    }

    pub(super) fn overview_label(&self, surface: &WlSurface) -> String {
        let (title, app_id) = toplevel_names(surface);
        let name = if title.is_empty() { app_id } else { title };
        let minimized = self
            .window_index(surface)
            .is_some_and(|index| self.windows[index].is_minimized());
        match minimized {
            true => tr!("{window} (minimized)", window = name),
            false => name,
        }
    }
}
