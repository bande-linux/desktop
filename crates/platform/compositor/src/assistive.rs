use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

use bande_config::{
    Accessibility, BUS_NAME, OBJECT_PATH, SCREEN_READER, accessibility_source, carried,
};
use bande_graphics::{Material, Palette, backdrop_tone};
use bande_render::VulkanRenderer;
use bande_spring::{Animated, Spring};
use rustix::process::{Pid, Signal, kill_process};
use smithay::backend::renderer::element::Id;
use smithay::utils::Rectangle;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use crate::cursor::CursorTheme;
use crate::environment::export_cursor_environment;
use crate::motion::SETTLED_ALPHA;
use crate::scene::{Behind, FillElement, rounded, scrim};
use crate::state::{Compositor, OutputElement, State};

const FLASH_OPACITY: f64 = 0.45;

type Remembered = (&'static str, OwnedValue);

pub(crate) fn screen_reader_installed() -> bool {
    bande_xdg::find_executable(SCREEN_READER).is_some()
}

#[derive(Default)]
pub(crate) struct Assistive {
    pub(crate) settings: Accessibility,
    pub(crate) screen_reader: Option<Child>,
    pub(crate) session_bus: Option<Connection>,
    remembering: Option<Sender<Remembered>>,
    record: Option<PathBuf>,
    flash: Option<Flash>,
}

struct Flash {
    id: Id,
    opacity: Animated<Duration>,
    now: Duration,
}

fn remembering(connection: Connection, first: Remembered) -> Option<Sender<Remembered>> {
    let (sender, settings) = channel::<Remembered>();
    thread::spawn(move || {
        for (property, value) in settings {
            let set = connection.call_method(
                Some(BUS_NAME),
                OBJECT_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &(BUS_NAME, property, Value::from(value)),
            );
            if let Err(error) = set {
                tracing::debug!("cannot remember {property}: {error}");
            }
        }
    });
    sender.send(first).ok().map(|()| sender)
}

fn stop(mut child: Child) {
    if let Ok(pid) = i32::try_from(child.id())
        && let Some(pid) = Pid::from_raw(pid)
    {
        let _ = kill_process(pid, Signal::TERM);
    }
    thread::spawn(move || child.wait());
}

pub fn follow_alerts(
    connection: &Connection,
    mut alerted: impl FnMut() -> bool + Send + 'static,
) -> zbus::Result<()> {
    let sound = Proxy::new(
        connection,
        bande_sound::BUS_NAME,
        bande_sound::OBJECT_PATH,
        bande_sound::BUS_NAME,
    )?;
    let alerts = sound.receive_signal("AlertPlayed")?;
    thread::spawn(move || {
        for _ in alerts {
            if !alerted() {
                return;
            }
        }
    });
    Ok(())
}

impl State {
    pub(crate) fn remember_setting(&mut self, property: &'static str, value: Value<'_>) {
        if let Some(path) = &self.assistive.record {
            let source = accessibility_source(&self.assistive.settings);
            if let Err(error) = bande_xdg::replace_file(path, source) {
                tracing::warn!("cannot keep the login window's {property}: {error}");
            }
            return;
        }
        let Ok(value) = OwnedValue::try_from(value) else {
            return;
        };
        let assistive = &mut self.assistive;
        let unsent = match &assistive.remembering {
            Some(sender) => sender.send((property, value)).err().map(|error| error.0),
            None => Some((property, value)),
        };
        if let Some(remembered) = unsent {
            assistive.remembering = assistive
                .session_bus
                .clone()
                .and_then(|connection| remembering(connection, remembered));
        }
    }

    pub(crate) fn toggle_screen_reader(&mut self) {
        let on = !self.assistive.settings.screen_reader;
        self.assistive.settings.screen_reader = on;
        self.remember_setting("ScreenReader", Value::from(on));
    }

    pub(crate) fn apply_accessibility(&mut self, settings: Accessibility) {
        let before = std::mem::replace(&mut self.assistive.settings, settings);
        self.zoom.configure(settings.zoom, self.reduce_motion);
        if settings.cursor_size != self.cursor_theme.size {
            let theme = CursorTheme {
                size: settings.cursor_size,
            };
            if let Some(session) = self.assistive.session_bus.clone() {
                let exported = theme.clone();
                thread::spawn(move || {
                    if let Err(error) = export_cursor_environment(&session, &exported) {
                        tracing::warn!("cannot export the pointer size: {error}");
                    }
                });
            }
            self.use_cursor_theme(theme);
        }
        self.configure_access_keys(&settings);
        if before.reduce_transparency != settings.reduce_transparency {
            self.refresh_materials();
            self.needs_redraw = true;
        }
    }

    pub(crate) fn solid_behind(&self) -> Behind {
        let chassis = Palette::for_scheme(self.decorations.scheme).chassis;
        let [r, g, b] = [chassis.r, chassis.g, chassis.b].map(|channel| f32::from(channel) / 255.0);
        Behind::Fill([r, g, b, 1.0])
    }

    pub(crate) fn behind(&self, renderer: &VulkanRenderer, screen: usize, scale: f64) -> Behind {
        if self.assistive.settings.reduce_transparency {
            return self.solid_behind();
        }
        match self.material() {
            Material::Live if renderer.reduced_effects() => return self.solid_behind(),
            Material::Live => return Behind::Live(Some(backdrop_tone(self.decorations.scheme))),
            Material::Opaque => {
                return scrim(renderer, self.decorations.scheme)
                    .map_or(Behind::Live(None), Behind::Fill);
            }
            Material::Wallpaper => {}
        }
        let screen = &self.screens[screen];
        let Some(material) = self.material_texture(&screen.name()) else {
            return self.solid_behind();
        };
        let origin = screen.origin_in_pixels(scale);
        let size = screen.settings.transform.transform_size(screen.mode_size());
        Behind::Wallpaper {
            material,
            screen: Rectangle::new(origin.to_f64(), size.to_f64()),
        }
    }

    pub(crate) fn flash_screen(&mut self) {
        if !self.assistive.settings.flash_screen {
            return;
        }
        let id = self
            .assistive
            .flash
            .take()
            .map_or_else(Id::new, |flash| flash.id);
        self.assistive.flash = Some(Flash {
            id,
            opacity: Animated::new(FLASH_OPACITY),
            now: Duration::ZERO,
        });
        self.needs_redraw = true;
    }

    pub(crate) fn animate_flash(&mut self, time: Duration) {
        let Some(flash) = self.assistive.flash.as_mut() else {
            return;
        };
        flash.opacity.animate_at(time, false, 0.0, Spring::GENTLE);
        flash.now = time;
        if flash.opacity.is_at_rest(time, SETTLED_ALPHA) {
            self.assistive.flash = None;
        }
    }

    pub(crate) fn is_flashing(&self) -> bool {
        self.assistive.flash.is_some()
    }

    pub(crate) fn flash_elements(&self, screen: usize, scale: f64) -> Vec<OutputElement> {
        let Some(flash) = &self.assistive.flash else {
            return Vec::new();
        };
        let opacity = flash.opacity.state_at(flash.now).position.clamp(0.0, 1.0) as f32;
        let rect = self.screen_rect(screen);
        let area = rect.to_f64().to_physical(scale);
        vec![OutputElement::Fill(FillElement::new(
            flash.id.clone(),
            rounded(area, 0.0),
            [opacity, opacity, opacity, opacity],
        ))]
    }
}

impl Compositor {
    pub fn use_session_bus(&mut self, connection: Connection) {
        self.state.assistive.session_bus = Some(connection);
    }

    pub(crate) fn keep_screen_reader(&mut self) {
        let assistive = &mut self.state.assistive;
        if let Some(child) = assistive.screen_reader.as_mut()
            && !matches!(child.try_wait(), Ok(None))
        {
            assistive.screen_reader = None;
            self.state.keyboard_monitor.follow_screen_reader(None);
            if assistive.settings.screen_reader {
                self.state.toggle_screen_reader();
            }
            return;
        }
        let wanted = assistive.settings.screen_reader;
        match (wanted, assistive.screen_reader.take()) {
            (true, None) => {
                let mut command = Command::new(SCREEN_READER);
                command.arg("--replace").env("DISPLAY", "");
                if let Some(name) = &self.socket_name {
                    command.env("WAYLAND_DISPLAY", name);
                }
                match command.spawn() {
                    Ok(child) => {
                        self.state
                            .keyboard_monitor
                            .follow_screen_reader(Some(child.id()));
                        self.state.assistive.screen_reader = Some(child);
                    }
                    Err(error) => {
                        tracing::warn!("cannot start the screen reader: {error}");
                        self.state.toggle_screen_reader();
                    }
                }
            }
            (true, running) => self.state.assistive.screen_reader = running,
            (false, Some(child)) => {
                self.state.keyboard_monitor.follow_screen_reader(None);
                stop(child);
            }
            (false, None) => {}
        }
    }

    pub fn apply_accessibility(&mut self, settings: Accessibility) {
        self.state.apply_accessibility(settings);
    }

    pub fn record_accessibility_in(&mut self, path: PathBuf) {
        self.state.assistive.record = Some(path);
    }

    pub fn carry_accessibility(&mut self, words: &str) {
        let before = self.state.assistive.settings;
        let mut after = before;
        if let Err(error) = carried(words, &mut after) {
            tracing::warn!("the login window's settings are not carried: {error}");
        }
        if after == before {
            return;
        }
        self.state.apply_accessibility(after);
        let flags = [
            ("ScreenReader", after.screen_reader, before.screen_reader),
            (
                "IncreaseContrast",
                after.increase_contrast,
                before.increase_contrast,
            ),
            (
                "ReduceTransparency",
                after.reduce_transparency,
                before.reduce_transparency,
            ),
            ("ReduceMotion", after.reduce_motion, before.reduce_motion),
        ];
        for (property, on, was) in flags {
            if on && !was {
                self.state.remember_setting(property, Value::from(true));
            }
        }
        if after.text_size != before.text_size {
            self.state
                .remember_setting("TextSize", Value::from(after.text_size));
        }
    }

    pub fn flash_screen(&mut self) {
        self.state.flash_screen();
    }
}
