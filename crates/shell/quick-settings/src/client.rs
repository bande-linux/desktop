use std::cell::Cell;
use std::os::fd::BorrowedFd;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use bande_l10n::tr;

use crate::{
    Anchor, Change, Changes, Choice, DarkStyle, HUD_DURATION, HUD_SIZE, Hud, PANEL_WIDTH, Status,
    chooser_menu, display_title, hud, panel, panel_items, place_beside, scene, slide_from, stepped,
};
use accesskit::TreeUpdate;
use bande_audio::{Audio, Level, Meter, meter_level};
use bande_bar::menus::{bluetooth_menu, wifi_menu};
use bande_bluetooth::{Bluetooth, adapter_in_kernel};
use bande_bus::logind::own_session;
use bande_bus::power_profiles::{BALANCED, POWER_SAVER, power_profiles};
use bande_config::{
    Appearance as Style, BUS_NAME as CONFIG_BUS, NightLightValue, OBJECT_PATH as CONFIG_PATH,
};
use bande_inbox::{Inbox, Outbox};
use bande_intents::{Client, Dict, Manifests, Reason, Refusal, text};
use bande_intents_media::mpris::{self, Command, Playback, Player, Players};
use bande_network::{NetworkManager, wifi_in_kernel};
use bande_network::{airplane_mode, set_airplane_mode};
use bande_notify::client::NotificationsProxy;
use bande_notify::client::{Request, notify};
use bande_status::Command as StatusCommand;
use bande_status::backlight::{KeyboardLight, SYSFS_LEDS};
use bande_status::brightness::{DisplayLevel, LevelRequest, follow_levels, level_requests};
use bande_status::devices::run_bluetooth;
use bande_status::session::full_name;
use bande_status::status::Reading;
use bande_status::status::{Bluetooth as BluetoothStatus, Wifi as WifiStatus};
use bande_toolkit::ui::{Animated, Event, Key, Menu, MenuItem, Pointer, Scroll, Spring, Ui};
use bande_toolkit::{
    App, BrightnessKey, Edges, Image, Item, KeyboardFocus, LayerKind, LayerOptions, MediaKey,
    MenuPlacement, Palette, Panel, Point, Radius, Rect, Role, Scene, Scheme, SessionEnd,
    TextSystem, VolumeKey, Window, WindowEvent, report,
};
use bande_xdg::{
    DesktopEntry, ICON_THEMES, applications, current_desktops, data_dirs, find_icon,
    path_from_file_uri, running_app, spawn_detached,
};
use zbus::blocking::Connection;
use zbus::proxy::CacheProperties;

const SETTINGS_APP: &str = "org.bande.Settings";
const SCREENSHOT: &str = "org.bande.Screenshot";
const SCREENSHOT_PATH: &str = "/org/bande/Screenshot";
const SESSION: &str = "session:";
const ARTWORK_PIXELS: u32 = 128;
const ARTWORKS_KEPT: usize = 16;
const METER_INTERVAL: Duration = Duration::from_millis(50);
const SLIDE: f32 = 8.0;

enum Mode {
    Hidden,
    Hud(Hud, Instant),
    Panel { ui: Box<Ui>, height: f32 },
}

pub struct QuickSettings {
    mode: Mode,
    shown: Animated,
    surface_shown: bool,
    reduce_motion: bool,
    palette: Palette,
    text: TextSystem,
    changes: Changes,
    pointer: Point,
    anchor: Option<Anchor>,
    audio: Option<Arc<Audio>>,
    system: Option<Connection>,
    session: Option<Connection>,
    lights: Vec<DisplayLevel>,
    light_updates: Inbox<Vec<DisplayLevel>>,
    light_requests: Option<Sender<LevelRequest>>,
    keyboard_light: Option<KeyboardLight>,
    players: Players,
    player_updates: Inbox<Vec<Player>>,
    player_commands: Option<Sender<(String, Command)>>,
    artwork: Option<(String, Option<Image>)>,
    artwork_requests: Option<Sender<(String, Player)>>,
    artworks: Inbox<(String, Option<Image>)>,
    routine_updates: Inbox<Vec<Choice>>,
    routines: Vec<Choice>,
    meter: Option<Meter>,
    input_level: Rc<Cell<f32>>,
    connected: Connected,
    answers: Inbox<Answer>,
    work: Option<Sender<Work>>,
    automatic_was: Option<bool>,
    by_keyboard: bool,
    can_sleep: bool,
    cannot_sleep: Inbox<()>,
}

#[derive(Debug, Clone, Default)]
struct Connected {
    wifi: Reading<bool>,
    wifi_system: bool,
    network: Option<String>,
    sign_in: bool,
    bluetooth: Reading<bool>,
    devices: Option<BluetoothStatus>,
    do_not_disturb: bool,
    night_light: Option<bool>,
    style: Option<Style>,
    power_mode: Option<String>,
    airplane_mode: Option<bool>,
    recording: Option<bool>,
}

fn config(session: &Connection) -> zbus::Result<zbus::blocking::Proxy<'static>> {
    zbus::blocking::proxy::Builder::new(session)
        .destination(CONFIG_BUS)?
        .path(CONFIG_PATH)?
        .interface(CONFIG_BUS)?
        .cache_properties(CacheProperties::No)
        .build()
}

fn read_night_light(session: &Connection) -> zbus::Result<NightLightValue> {
    config(session)?.get_property("NightLight")
}

fn set_night_light(session: &Connection, on: bool) -> zbus::Result<()> {
    let (_, schedule, from, to, warmth) = read_night_light(session)?;
    config(session)?.set_property("NightLight", (on, schedule, from, to, warmth))?;
    Ok(())
}

fn read_recording(session: &Connection) -> zbus::Result<bool> {
    zbus::blocking::proxy::Builder::<zbus::blocking::Proxy<'_>>::new(session)
        .destination(SCREENSHOT)?
        .path(SCREENSHOT_PATH)?
        .interface(SCREENSHOT)?
        .cache_properties(CacheProperties::No)
        .build()?
        .get_property("Recording")
}

fn read_style(session: &Connection) -> zbus::Result<Option<Style>> {
    let keyword: String = config(session)?.get_property("Appearance")?;
    Ok([Style::Dark, Style::Light, Style::Automatic]
        .into_iter()
        .find(|style| style.keyword() == keyword))
}

fn set_style(session: &Connection, style: Style) -> zbus::Result<()> {
    config(session)?.set_property("Appearance", style.keyword())?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum Switch {
    Wifi(bool),
    Bluetooth(bool),
    DoNotDisturb(bool),
    NightLight(bool),
    Style(Style),
    PowerSaver(bool),
    AirplaneMode(bool),
}

enum Work {
    Refresh,
    Switch(Switch),
    Bluetooth(StatusCommand),
    ChooseNetwork,
    Join(Vec<u8>),
}

enum Answer {
    Connected(Connected),
    Networks(Menu),
    SignIn,
    NeedsPassword,
}

struct Worker {
    network: Option<NetworkManager>,
    bluetooth: Option<Bluetooth>,
    session: Option<Connection>,
    system: Option<Connection>,
}

impl Worker {
    fn switch(&self, switch: Switch) {
        match switch {
            Switch::Wifi(on) => {
                if let Some(network) = &self.network {
                    bande_status::devices::switch_wifi(network, on);
                }
            }
            Switch::Bluetooth(on) => {
                if let Some(bluetooth) = &self.bluetooth {
                    report("switch Bluetooth", bluetooth.set_powered(on));
                }
            }
            Switch::DoNotDisturb(on) => {
                if let Some(session) = &self.session {
                    report(
                        "switch Do Not Disturb",
                        NotificationsProxy::new(session)
                            .and_then(|center| center.set_do_not_disturb(on)),
                    );
                }
            }
            Switch::NightLight(on) => {
                if let Some(session) = &self.session {
                    report("switch Night Light", set_night_light(session, on));
                }
            }
            Switch::Style(style) => {
                if let Some(session) = &self.session {
                    report("switch the dark style", set_style(session, style));
                }
            }
            Switch::PowerSaver(on) => {
                if let Some(system) = &self.system {
                    let profile = if on { POWER_SAVER } else { BALANCED };
                    report(
                        "switch the power mode",
                        power_profiles(system)
                            .and_then(|profiles| profiles.set_active_profile(profile)),
                    );
                }
            }
            Switch::AirplaneMode(on) => report("switch airplane mode", set_airplane_mode(on)),
        }
    }

    fn networks(&self) -> Option<Answer> {
        let network = self.network.as_ref()?;
        if matches!(network.sign_in_page(), Ok(Some(_))) {
            bande_status::captive::sign_in(network, None);
            return Some(Answer::SignIn);
        }
        report("look for Wi-Fi networks", network.scan());
        let networks = network.networks().unwrap_or_default();
        let outside = network
            .wifi_outside()
            .inspect_err(|error| tracing::debug!("cannot read the Wi-Fi device: {error}"))
            .ok()
            .flatten();
        if let Some(outside) = outside {
            return Some(Answer::Networks(wifi_menu(&WifiStatus {
                enabled: true,
                networks,
                sign_in: false,
                system: true,
                manageable: outside.hand_over,
            })));
        }
        let choices: Vec<_> = networks
            .into_iter()
            .map(|found| {
                (
                    found.name(),
                    StatusCommand::Join(found.ssid.clone()).action(),
                    found.current,
                )
            })
            .collect();
        Some(Answer::Networks(chooser_menu(&choices)))
    }

    fn join(&self, ssid: &[u8]) -> Option<Answer> {
        let network = self.network.as_ref()?;
        let found = network
            .networks()
            .unwrap_or_default()
            .into_iter()
            .find(|candidate| candidate.ssid == ssid)?;
        if found.security.needs_password() && !found.known {
            return Some(Answer::NeedsPassword);
        }
        bande_status::captive::join_network(network, &found);
        None
    }

    fn connected(&self) -> Connected {
        read_connected(
            self.network.as_ref(),
            self.bluetooth.as_ref(),
            self.session.as_ref(),
            self.system.as_ref(),
        )
    }
}

fn quietly<T>(what: &str, result: zbus::Result<T>) -> Option<T> {
    result
        .inspect_err(|error| tracing::debug!("cannot read {what}: {error}"))
        .ok()
}

fn read_connected(
    network: Option<&NetworkManager>,
    bluetooth: Option<&Bluetooth>,
    session: Option<&Connection>,
    system: Option<&Connection>,
) -> Connected {
    let wifi_system = network.is_some_and(|network| matches!(network.wifi_outside(), Ok(Some(_))));
    let wifi = network.map_or(Reading::Absent, |network| {
        let enabled = network.has_wifi().and_then(|has| {
            has.then(|| Ok(wifi_system || network.wifi_enabled()?))
                .transpose()
        });
        Reading::from_answer("NetworkManager", enabled, wifi_in_kernel)
    });
    Connected {
        wifi_system,
        network: network
            .filter(|_| wifi == Reading::Present(true))
            .and_then(|network| network.networks().ok())
            .and_then(|networks| networks.into_iter().find(|found| found.current))
            .map(|current| current.name()),
        sign_in: network.is_some_and(|network| matches!(network.sign_in_page(), Ok(Some(_)))),
        wifi,
        bluetooth: bluetooth.map_or(Reading::Absent, |bluetooth| {
            let powered = bluetooth
                .radio()
                .map(|radio| radio.map(|radio| radio.powered));
            Reading::from_answer("BlueZ", powered, adapter_in_kernel)
        }),
        devices: bluetooth.and_then(|bluetooth| {
            match bande_status::devices::bluetooth(bluetooth) {
                Reading::Present(devices) => Some(devices),
                _ => None,
            }
        }),
        do_not_disturb: session
            .and_then(|session| NotificationsProxy::new(session).ok())
            .and_then(|center| center.do_not_disturb().ok())
            .unwrap_or(false),
        night_light: session
            .and_then(|session| quietly("Night Light", read_night_light(session)))
            .map(|(on, ..)| on),
        style: session
            .and_then(|session| quietly("the style", read_style(session)))
            .flatten(),
        recording: session
            .and_then(|session| quietly("whether the screen is recorded", read_recording(session))),
        power_mode: system.and_then(|system| {
            quietly(
                "the power mode",
                power_profiles(system).and_then(|profiles| profiles.active_profile()),
            )
        }),
        airplane_mode: airplane_mode()
            .inspect_err(|error| tracing::debug!("cannot read the radios: {error}"))
            .ok()
            .flatten(),
    }
}

fn follow_connected(
    session: Option<&Connection>,
    system: Option<&Connection>,
    outbox: Outbox<Answer>,
) -> Option<Sender<Work>> {
    let (work, wanted) = mpsc::channel::<Work>();
    let (session, system) = (session.cloned(), system.cloned());
    let started = std::thread::Builder::new()
        .name("control-status".to_owned())
        .spawn(move || {
            let worker = Worker {
                network: system.as_ref().map(NetworkManager::new),
                bluetooth: system.as_ref().map(Bluetooth::new),
                session,
                system,
            };
            while let Ok(first) = wanted.recv() {
                let mut refresh = false;
                let mut answers = Vec::new();
                for asked in std::iter::once(first).chain(wanted.try_iter()) {
                    match asked {
                        Work::Refresh => refresh = true,
                        Work::Switch(switch) => {
                            worker.switch(switch);
                            refresh = true;
                        }
                        Work::Bluetooth(command) => {
                            if let Some(bluetooth) = &worker.bluetooth {
                                run_bluetooth(bluetooth, &command);
                            }
                            refresh = true;
                        }
                        Work::ChooseNetwork => answers.extend(worker.networks()),
                        Work::Join(ssid) => answers.extend(worker.join(&ssid)),
                    }
                }
                if refresh {
                    answers.push(Answer::Connected(worker.connected()));
                }
                if !answers.into_iter().all(|answer| outbox.send(answer)) {
                    break;
                }
            }
        });
    match started {
        Ok(_) => Some(work),
        Err(error) => {
            tracing::warn!("Quick Settings does not follow Wi-Fi and Bluetooth: {error}");
            None
        }
    }
}

fn audio_key(key: VolumeKey) -> Option<bande_audio::VolumeKey> {
    match key {
        VolumeKey::Mute => Some(bande_audio::VolumeKey::Mute),
        VolumeKey::Down => Some(bande_audio::VolumeKey::Down),
        VolumeKey::Up => Some(bande_audio::VolumeKey::Up),
        _ => None,
    }
}

fn media_command(key: MediaKey) -> Option<Command> {
    match key {
        MediaKey::PlayPause => Some(Command::PlayPause),
        MediaKey::Pause => Some(Command::Pause),
        MediaKey::Next => Some(Command::Next),
        MediaKey::Previous => Some(Command::Previous),
        _ => None,
    }
}

fn app_icon(desktop_entry: &str) -> Option<Image> {
    let directories = data_dirs();
    let file = format!("{desktop_entry}.desktop");
    let entry = directories.iter().find_map(|directory| {
        let path = directory.join("applications").join(&file);
        let text = std::fs::read_to_string(&path).ok()?;
        DesktopEntry::parse_handler(&file, &path, &text, None, &current_desktops())
    })?;
    let path = find_icon(
        entry.icon.as_deref()?,
        ARTWORK_PIXELS,
        &ICON_THEMES,
        &directories,
    )?;
    Image::load(&path, ARTWORK_PIXELS)
}

fn artwork(player: &Player) -> Option<Image> {
    player
        .art_url
        .as_deref()
        .and_then(path_from_file_uri)
        .and_then(|path| Image::load(&path, ARTWORK_PIXELS))
        .or_else(|| app_icon(player.desktop_entry.as_deref()?))
}

fn load_artworks(outbox: Outbox<(String, Option<Image>)>) -> Option<Sender<(String, Player)>> {
    let (requests, asked) = mpsc::channel::<(String, Player)>();
    let started = std::thread::Builder::new()
        .name("artwork".to_owned())
        .spawn(move || {
            let mut kept: Vec<(String, Option<Image>)> = Vec::new();
            while let Ok(first) = asked.recv() {
                let (key, player) = asked.try_iter().last().unwrap_or(first);
                let image = match kept.iter().position(|(known, _)| *known == key) {
                    Some(index) => kept.remove(index).1,
                    None => artwork(&player),
                };
                kept.push((key.clone(), image.clone()));
                if kept.len() > ARTWORKS_KEPT {
                    kept.remove(0);
                }
                if !outbox.send((key, image)) {
                    break;
                }
            }
        });
    match started {
        Ok(_) => Some(requests),
        Err(error) => {
            tracing::warn!("Quick Settings shows no artwork: {error}");
            None
        }
    }
}

/// Runs the routine a tile names, off the input thread, and says so when it refuses.
fn run_routine(session: &Connection, token: &str) {
    let refused = Client::new(session)
        .perform_json(
            &Manifests::installed(),
            "routines.start",
            &serde_json::json!({
                "routine": format!("routines.routine:{token}")
            }),
        )
        .map(drop)
        .map_err(|refused| refused.message);
    if let Err(what) = refused
        && let Err(error) = notify(
            session,
            &Request {
                app_name: "",
                replaces_id: 0,
                app_icon: "",
                summary: &tr!("The routine did not run"),
                body: &what,
                actions: &[],
                urgency: bande_notify::Urgency::Normal,
                sound: None,
                desktop_entry: Some("org.bande.Routines"),
            },
        )
    {
        tracing::warn!("cannot tell that a routine did not run: {error}");
    }
}

/// Follows the routines that ask for a tile, so Quick Settings runs them from one; when the
/// routines are not up yet, or go away and come back, this tries again quietly after the first
/// telling until the pane is gone.
fn watch_routines(connection: &Connection, outbox: &Outbox<Vec<Choice>>) {
    let client = Client::new(connection);
    let read = || {
        let first = tiled(&client);
        if let Err(refused) = &first
            && refused.reason == Reason::NotFound
        {
            return tiled(&client);
        }
        first
    };
    let mut told = false;
    let mut tell = |routines: Result<Vec<Choice>, Refusal>| match routines {
        Ok(routines) => {
            told = false;
            outbox.send(routines)
        }
        Err(refused) => {
            if !told {
                tracing::warn!("Quick Settings cannot read the tiled routines: {refused}");
                told = true;
            }
            true
        }
    };
    let mut quieted = false;
    loop {
        let heard = match client.subscribe("org.bande.Routines", "routines.changed") {
            Ok(heard) => {
                quieted = false;
                heard
            }
            Err(refused) => {
                if !quieted {
                    tracing::warn!("Quick Settings cannot hear the routines: {refused}");
                    quieted = true;
                }
                std::thread::sleep(std::time::Duration::from_secs(20));
                continue;
            }
        };
        if !tell(read()) {
            return;
        }
        while heard.next().is_some() {
            let mut missed = {
                let outcome = read();
                let missed = outcome.is_err();
                if !tell(outcome) {
                    return;
                }
                missed
            };
            while missed {
                std::thread::sleep(std::time::Duration::from_secs(20));
                let outcome = read();
                missed = outcome.is_err();
                if !tell(outcome) {
                    return;
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(20));
    }
}

/// The tiled routines of this moment; a routine that left between the listing and the reading
/// ends the first ask, so this is asked once again at the caller when it does.
fn tiled(client: &Client) -> Result<Vec<Choice>, Refusal> {
    let mut references: Vec<String> = Vec::new();
    let mut cursor = String::new();
    loop {
        let found = client.find(
            "org.bande.Routines",
            "routines.find",
            &Dict::new(),
            &cursor,
            100,
        )?;
        references.extend(found.things.iter().filter_map(|thing| {
            let reference = text(thing, "reference").to_owned();
            (!reference.is_empty()).then_some(reference)
        }));
        if found.cursor.is_empty() {
            break;
        }
        cursor = found.cursor;
    }
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let properties: Vec<String> = ["name", "tile", "enabled"]
        .iter()
        .map(|of| (*of).to_owned())
        .collect();
    let heard = client.get(
        "org.bande.Routines",
        "routines.get",
        &references,
        &properties,
        &Dict::new(),
    )?;
    Ok(references
        .into_iter()
        .zip(heard)
        .filter(|(_, record)| {
            matches!(
                record.get("tile").map(|value| &**value),
                Some(zbus::zvariant::Value::Bool(true))
            ) && matches!(
                record.get("enabled").map(|value| &**value),
                Some(zbus::zvariant::Value::Bool(true))
            )
        })
        .filter_map(|(reference, record)| {
            let title = text(&record, "name");
            (!title.is_empty()).then(|| Choice {
                key: reference.rsplit(':').next().unwrap_or_default().to_owned(),
                title: title.to_owned(),
            })
        })
        .collect())
}

fn artwork_key(player: &Player) -> String {
    format!(
        "{}\n{}",
        player.art_url.as_deref().unwrap_or_default(),
        player.desktop_entry.as_deref().unwrap_or_default()
    )
}

fn moved(event: &Event, offset: Point) -> Event {
    let shift = |position: Point| Point::new(position.x - offset.x, position.y - offset.y);
    let pointer = |pointer: &Pointer| Pointer {
        position: shift(pointer.position),
        ..*pointer
    };
    match event {
        Event::PointerDown(found) => Event::PointerDown(pointer(found)),
        Event::PointerMove(found) => Event::PointerMove(pointer(found)),
        Event::PointerUp(found) => Event::PointerUp(pointer(found)),
        Event::PointerEnter(found) => Event::PointerEnter(pointer(found)),
        Event::Scroll(scroll) => Event::Scroll(Scroll {
            position: shift(scroll.position),
            ..*scroll
        }),
        other => other.clone(),
    }
}

impl QuickSettings {
    fn set_light(&mut self, connector: String, level: f32) {
        if let Some(light) = self
            .lights
            .iter_mut()
            .find(|light| light.connector == connector)
        {
            light.level = level;
        }
        self.request_light(LevelRequest::Set(connector, level));
    }

    fn request_light(&self, request: LevelRequest) {
        if let Some(requests) = &self.light_requests {
            let _ = requests.send(request);
        }
    }

    fn status(&self) -> Status {
        let Connected {
            wifi,
            wifi_system,
            network,
            sign_in,
            bluetooth,
            do_not_disturb,
            night_light,
            style,
            power_mode,
            airplane_mode,
            recording,
            ..
        } = self.connected.clone();
        let dark_style = style.map(|style| DarkStyle {
            on: match style {
                Style::Dark => true,
                Style::Light => false,
                Style::Automatic => self.palette.scheme == Scheme::Dark,
            },
            automatic: style == Style::Automatic,
        });
        let snapshot = self.audio.as_deref().map(Audio::snapshot);
        let output = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.default_output());
        let outputs = snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .outputs
                    .iter()
                    .map(|output| Choice {
                        key: output.name.clone(),
                        title: output.description.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let player = self.players.current().cloned();
        let input = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.default_input());
        Status {
            wifi,
            wifi_system,
            network,
            sign_in,
            bluetooth,
            do_not_disturb,
            night_light,
            dark_style,
            power_mode,
            airplane_mode,
            recording,
            volume: output.map(|output| output.level.volume),
            outputs,
            output: output.map(|output| output.name.clone()),
            brightness: self.lights.clone(),
            keyboard_brightness: self.keyboard_light.as_ref().and_then(KeyboardLight::level),
            inputs: snapshot
                .as_ref()
                .map(|snapshot| {
                    snapshot
                        .inputs
                        .iter()
                        .map(|input| Choice {
                            key: input.name.clone(),
                            title: input.description.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            input: input.map(|input| input.name.clone()),
            input_muted: input.map(|input| input.level.muted),
            input_level: Rc::clone(&self.input_level),
            artwork: self
                .artwork
                .as_ref()
                .filter(|(key, _)| {
                    player
                        .as_ref()
                        .is_some_and(|player| artwork_key(player) == *key)
                })
                .and_then(|(_, image)| image.clone()),
            settings: bande_xdg::is_installed(SETTINGS_APP),
            players: self
                .players
                .all()
                .map(|player| Choice {
                    key: player.bus_name.clone(),
                    title: player.identity.clone(),
                })
                .collect(),
            player,
            person: Some(full_name()),
            routines: self.routines.clone(),
            icon_dirs: data_dirs(),
        }
    }

    fn panel_rect(&self, window: &Window, height: f32) -> Rect {
        let (width, surface_height) = window.size();
        place_beside(
            self.anchor,
            (width as f32, surface_height as f32),
            (PANEL_WIDTH, height),
        )
    }

    fn menu_point(&self, window: &Window) -> Point {
        let Mode::Panel { ui, height } = &self.mode else {
            return self.pointer;
        };
        match ui.focused_frame().filter(|_| self.by_keyboard) {
            Some(frame) => {
                let origin = self.panel_rect(window, *height);
                Point::new(origin.x + frame.x, origin.y + frame.y + frame.height)
            }
            None => self.pointer,
        }
    }

    fn show_menu(&self, window: &mut Window, menu: Menu) {
        let at = self.menu_point(window);
        report(
            "open the menu",
            window.show_menu(menu, MenuPlacement::AtPoint(at)),
        );
    }

    fn ask(&self, work: Work) {
        if let Some(sender) = &self.work {
            let _ = sender.send(work);
        }
    }

    fn answered(&mut self, window: &mut Window, answer: Answer) {
        match answer {
            Answer::Connected(connected) => self.connected = connected,
            Answer::Networks(menu) => {
                if matches!(self.mode, Mode::Panel { .. }) && !menu.items.is_empty() {
                    self.show_menu(window, menu);
                }
            }
            Answer::SignIn => {
                self.dismiss(window);
            }
            Answer::NeedsPassword => {
                self.launch(window, SETTINGS_APP, &["bande-settings", "wifi"]);
                self.dismiss(window);
            }
        }
    }

    fn toggle_style(&mut self, on: bool) {
        let explicit = match on {
            true => Style::Dark,
            false => Style::Light,
        };
        let style = match self.connected.style {
            Some(Style::Automatic) => {
                self.automatic_was = Some(self.palette.scheme == Scheme::Dark);
                explicit
            }
            _ if self.automatic_was == Some(on) => {
                self.automatic_was = None;
                Style::Automatic
            }
            _ => explicit,
        };
        self.ask(Work::Switch(Switch::Style(style)));
    }

    fn apply(&mut self, window: &mut Window, change: Change) {
        match change {
            Change::Wifi(on) => self.ask(Work::Switch(Switch::Wifi(on))),
            Change::Bluetooth(on) => self.ask(Work::Switch(Switch::Bluetooth(on))),
            Change::DoNotDisturb(on) => self.ask(Work::Switch(Switch::DoNotDisturb(on))),
            Change::NightLight(on) => self.ask(Work::Switch(Switch::NightLight(on))),
            Change::DarkStyle(on) => self.toggle_style(on),
            Change::PowerSaver(on) => self.ask(Work::Switch(Switch::PowerSaver(on))),
            Change::AirplaneMode(on) => self.ask(Work::Switch(Switch::AirplaneMode(on))),
            Change::ScreenRecording => {
                report(
                    "open the screen recording options",
                    window.show_capture_options(true),
                );
                self.dismiss(window);
            }
            Change::ChooseBluetoothDevice => {
                if let Some(devices) = &self.connected.devices {
                    self.show_menu(window, bluetooth_menu(devices));
                }
            }
            Change::Volume(volume) => {
                let Some(audio) = &self.audio else {
                    return;
                };
                if let Some(output) = audio.snapshot().default_output() {
                    let level = Level {
                        volume,
                        muted: false,
                    };
                    report("set the volume", audio.set_level(output, level));
                }
            }
            Change::VolumeReleased => self.volume_feedback(),
            Change::Brightness(connector, level) => self.set_light(connector, level),
            Change::KeyboardBrightness(level) => self.set_keyboard_light(level),
            Change::InputMuted(muted) => {
                if let Some(audio) = &self.audio
                    && let Some(input) = audio.snapshot().default_input()
                {
                    report("mute the microphone", audio.set_muted(input, muted));
                }
            }
            Change::Input(name) => {
                if let Some(audio) = &self.audio
                    && let Some(device) = audio.snapshot().device(&name).cloned()
                {
                    report("choose the input", audio.set_default(&device));
                }
                self.listen();
            }
            Change::ChooseNetwork => self.ask(Work::ChooseNetwork),
            Change::Output(name) => {
                if let Some(audio) = &self.audio
                    && let Some(device) = audio.snapshot().device(&name).cloned()
                {
                    report("choose the output", audio.set_default(&device));
                }
            }
            Change::Media(command) => self.command_player(command),
            Change::RaisePlayer => self.raise_player(window),
            Change::Lock => {
                if let Some(system) = &self.system {
                    report(
                        "lock the screen",
                        own_session(system).and_then(|session| session.lock()),
                    );
                }
                self.dismiss(window);
            }
            Change::Power => {
                let mut items = Vec::new();
                if self.can_sleep {
                    items.push(MenuItem::new(&tr!("Sleep"), &format!("{SESSION}sleep")));
                    items.push(MenuItem::separator());
                }
                items.extend([
                    MenuItem::new(&tr!("Restart…"), &format!("{SESSION}restart")),
                    MenuItem::new(&tr!("Shut Down…"), &format!("{SESSION}shut-down")),
                    MenuItem::separator(),
                    MenuItem::new(
                        &tr!("Log Out {user}…", user = full_name()),
                        &format!("{SESSION}log-out"),
                    ),
                ]);
                self.show_menu(window, Menu::new(items));
            }
            Change::Settings => {
                self.launch(window, SETTINGS_APP, &["bande-settings"]);
                self.dismiss(window);
            }
            Change::Routine(token) => {
                let session = self.session.clone();
                std::thread::spawn(move || match session {
                    Some(session) => run_routine(&session, &token),
                    None => tracing::warn!("cannot run {token}: there is no session bus"),
                });
            }
            Change::Player(bus_name) => {
                self.players.promote(&bus_name);
                self.load_artwork();
                self.rebuild();
            }
        }
    }

    fn run_bluetooth(&mut self, window: &mut Window, command: &StatusCommand) {
        match command {
            StatusCommand::Settings(pane) => {
                let command: Vec<&str> = ["bande-settings"]
                    .into_iter()
                    .chain(pane.as_deref())
                    .collect();
                self.launch(window, SETTINGS_APP, &command);
                self.dismiss(window);
            }
            command => self.ask(Work::Bluetooth(command.clone())),
        }
    }

    fn command_player(&self, command: Command) {
        if let (Some(player), Some(commands)) = (self.players.current(), &self.player_commands) {
            let _ = commands.send((player.bus_name.clone(), command));
        }
    }

    fn launch(&self, window: &mut Window, app_id: &str, command: &[&str]) {
        let token = window.activation_token(app_id).ok();
        let command: Vec<String> = command.iter().map(|part| (*part).to_owned()).collect();
        if let Err(error) = spawn_detached(app_id, &command, None, token.as_deref()) {
            tracing::warn!("cannot start {}: {error}", command.join(" "));
        }
    }

    fn end_session(&mut self, window: &mut Window, keyword: &str) {
        if keyword == "sleep" {
            if let Some(system) = &self.system {
                report("sleep", bande_status::devices::sleep(system));
            }
        } else {
            let ending = match keyword {
                "restart" => SessionEnd::Restart,
                "shut-down" => SessionEnd::ShutDown,
                _ => SessionEnd::LogOut,
            };
            if let Err(error) = window.confirm_session_end(ending) {
                tracing::warn!("cannot ask to end the session: {error}");
            }
        }
        self.dismiss(window);
    }

    fn raise_player(&mut self, window: &mut Window) {
        let Some(player) = self.players.current() else {
            return;
        };
        let entries = applications(&data_dirs(), None, &current_desktops());
        let windows = window.running_apps();
        let running = player
            .desktop_entry
            .as_deref()
            .and_then(|entry| running_app(&entries, &windows, entry))
            .map(str::to_owned);
        match running {
            Some(app_id) => report("bring the player forward", window.activate_app(&app_id)),
            None if player.can_raise => self.command_player(Command::Raise),
            None => return,
        }
        self.dismiss(window);
    }

    fn load_artwork(&mut self) {
        let Some(player) = self.players.current() else {
            self.artwork = None;
            return;
        };
        let key = artwork_key(player);
        if self
            .artwork
            .as_ref()
            .is_some_and(|(known, _)| *known == key)
        {
            return;
        }
        if let Some(requests) = &self.artwork_requests {
            let _ = requests.send((key, player.clone()));
        }
    }

    fn artwork_loaded(&mut self) -> bool {
        let current = self.players.current().map(artwork_key);
        let loaded = self
            .artworks
            .drain()
            .into_iter()
            .rfind(|(key, _)| Some(key) == current.as_ref());
        let changed = loaded.is_some();
        if changed {
            self.artwork = loaded;
        }
        changed
    }

    fn playing(&self) -> Option<&Player> {
        self.players
            .current()
            .filter(|player| player.playback == Playback::Playing && player.length.is_some())
    }

    fn fresh_panel(&self) -> (Ui, f32) {
        let (mut ui, height) = panel(
            &self.status(),
            self.palette,
            self.text.sharing_fonts(),
            &self.changes,
        );
        ui.context().reduce_motion = self.reduce_motion;
        (ui, height)
    }

    fn rebuild(&mut self) {
        if !matches!(self.mode, Mode::Panel { .. }) {
            return;
        }
        let (fresh, fresh_height) = self.fresh_panel();
        if let Mode::Panel { ui, height } = &mut self.mode {
            **ui = fresh;
            *height = fresh_height;
        }
    }

    fn reveal(&mut self, window: &mut Window, keyboard: bool) {
        report("show", window.show());
        self.surface_shown = true;
        if keyboard {
            window.set_input_region(None);
        } else {
            window.set_input_region(Some(&[]));
        }
        report(
            "change keyboard focus",
            window.set_keyboard_focus(if keyboard {
                KeyboardFocus::Exclusive
            } else {
                KeyboardFocus::None
            }),
        );
        self.shown
            .animate_at(Instant::now(), self.reduce_motion, 1.0, Spring::QUICK);
        window.request_redraw();
    }

    fn listen(&mut self) {
        self.input_level.set(0.0);
        self.meter = None;
        let Some(audio) = &self.audio else {
            return;
        };
        self.meter = audio.snapshot().default_input().and_then(|input| {
            audio
                .meter(input)
                .inspect_err(|error| tracing::warn!("no input level: {error}"))
                .ok()
        });
    }

    fn dismiss(&mut self, window: &mut Window) {
        self.meter = None;
        self.automatic_was = None;
        self.mode = Mode::Hidden;
        self.shown
            .animate_at(Instant::now(), self.reduce_motion, 0.0, Spring::QUICK);
        window.set_input_region(Some(&[]));
        report(
            "release the keyboard",
            window.set_keyboard_focus(KeyboardFocus::None),
        );
        window.request_redraw();
    }

    fn toggle_panel(&mut self, window: &mut Window) {
        if matches!(self.mode, Mode::Panel { .. }) {
            self.dismiss(window);
            return;
        }
        let (ui, height) = self.fresh_panel();
        self.mode = Mode::Panel {
            ui: Box::new(ui),
            height,
        };
        self.listen();
        self.ask(Work::Refresh);
        self.request_light(LevelRequest::Refresh);
        self.shown.jump_to(0.0);
        self.reveal(window, true);
    }

    fn volume_feedback(&self) {
        if let Some(session) = &self.session {
            bande_sound::play(session, bande_sound::Sound::VolumeChange.name());
        }
    }

    fn volume_key(&mut self, window: &mut Window, key: VolumeKey, fine: bool) {
        let (Some(audio), Some(key)) = (&self.audio, audio_key(key)) else {
            return;
        };
        match audio.press(key, fine) {
            Ok(level) => {
                if !level.muted {
                    self.volume_feedback();
                }
                self.show_hud(window, Hud::Volume(level));
            }
            Err(error) => tracing::warn!("cannot change the volume: {error}"),
        }
    }

    fn set_keyboard_light(&self, level: f32) {
        if let (Some(system), Some(light)) = (&self.system, &self.keyboard_light) {
            report(
                "set the keyboard brightness",
                light.set_level(system, level),
            );
        }
    }

    fn brightness_key(
        &mut self,
        window: &mut Window,
        key: BrightnessKey,
        fine: bool,
        output: &str,
    ) {
        let up = matches!(key, BrightnessKey::DisplayUp | BrightnessKey::KeyboardUp);
        let hud = match key {
            BrightnessKey::DisplayDown | BrightnessKey::DisplayUp => {
                if !self.lights.iter().any(|light| light.connector == output) {
                    self.request_light(LevelRequest::Refresh);
                }
                let Some(light) = self
                    .lights
                    .iter()
                    .find(|light| light.connector == output)
                    .or_else(|| self.lights.first())
                else {
                    return;
                };
                let level = stepped(light.level, up, fine);
                let title = display_title(light, &self.lights);
                self.set_light(light.connector.clone(), level);
                Hud::Display(title, level)
            }
            BrightnessKey::KeyboardDown | BrightnessKey::KeyboardUp => {
                let Some(level) = self.keyboard_light.as_ref().and_then(KeyboardLight::level)
                else {
                    return;
                };
                let level = stepped(level, up, fine);
                self.set_keyboard_light(level);
                Hud::Keyboard(level)
            }
            _ => return,
        };
        self.show_hud(window, hud);
    }

    fn show_hud(&mut self, window: &mut Window, hud: Hud) {
        if let Mode::Panel { .. } = self.mode {
            self.rebuild();
            window.request_redraw();
            return;
        }
        let fresh = matches!(self.mode, Mode::Hidden);
        self.mode = Mode::Hud(hud, Instant::now() + HUD_DURATION);
        if fresh {
            self.shown.jump_to(0.0);
        }
        self.reveal(window, false);
    }

    fn input(&mut self, window: &mut Window, input: &Event) {
        match input {
            Event::PointerMove(pointer) | Event::PointerDown(pointer) => {
                self.pointer = pointer.position;
                self.by_keyboard = false;
            }
            Event::Key { .. } => self.by_keyboard = true,
            _ => {}
        }
        let Mode::Panel { height, .. } = &self.mode else {
            return;
        };
        let rect = self.panel_rect(window, *height);
        match input {
            Event::Key {
                key: Key::Escape, ..
            } => {
                self.dismiss(window);
                return;
            }
            Event::PointerDown(pointer) if !rect.contains(pointer.position) => {
                self.dismiss(window);
                return;
            }
            _ => {}
        }
        if let Mode::Panel { ui, .. } = &mut self.mode
            && ui.handle(&moved(input, Point::new(rect.x, rect.y)))
        {
            window.request_redraw();
        }
        self.run_changes(window);
    }

    fn run_changes(&mut self, window: &mut Window) {
        if let Mode::Panel { ui, height } = &mut self.mode
            && let Some((menu, point)) = ui.take_menu_request()
        {
            let origin = place_beside(
                self.anchor,
                (window.size().0 as f32, window.size().1 as f32),
                (PANEL_WIDTH, *height),
            );
            report(
                "open the menu",
                window.show_menu(
                    menu,
                    MenuPlacement::AtPoint(Point::new(origin.x + point.x, origin.y + point.y)),
                ),
            );
        }
        let changes = std::mem::take(&mut *self.changes.borrow_mut());
        for change in changes {
            self.apply(window, change);
        }
    }
}

impl App for QuickSettings {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        let now = Instant::now();
        let (shown, _) = self.shown.value_at(now);
        let palette = self.palette;
        let mut backdrop = None;
        let items = match &mut self.mode {
            Mode::Panel {
                ui,
                height: panel_height,
            } => {
                let rect = place_beside(
                    self.anchor,
                    (width as f32, height as f32),
                    (PANEL_WIDTH, *panel_height),
                );
                backdrop = Some(rect);
                panel_items(ui, &palette, rect)
            }
            Mode::Hud(shown_hud, _) => {
                let placed = place_beside(self.anchor, (width as f32, height as f32), HUD_SIZE);
                vec![Item::Translate {
                    offset: Point::new(placed.x, placed.y),
                    items: hud(shown_hud, &palette, &mut self.text),
                }]
            }
            Mode::Hidden => Vec::new(),
        };
        let lift = slide_from(self.anchor, SLIDE * (1.0 - shown));
        let translucent = palette.panel.a != u8::MAX;
        window.set_backdrop(backdrop.filter(|_| translucent).map(|rect: Rect| {
            Rect::new(rect.x + lift.x, rect.y + lift.y, rect.width, rect.height)
        }));
        if translucent {
            report(
                "round the panel corners",
                window.set_corner_radius(Radius::XL as u32),
            );
            report(
                "fade the panel backdrop",
                window.set_backdrop_opacity(shown.clamp(0.0, 1.0)),
            );
        }
        scene(
            width,
            height,
            vec![Item::Opacity {
                alpha: shown.clamp(0.0, 1.0),
                items: vec![Item::Translate {
                    offset: lift,
                    items,
                }],
            }],
        )
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) {
        match event {
            WindowEvent::TogglePanel(Panel::QuickSettings) => self.toggle_panel(window),
            WindowEvent::TogglePanel(Panel::Notifications)
            | WindowEvent::ShowLauncher { .. }
            | WindowEvent::OpenLauncher { .. }
                if matches!(self.mode, Mode::Panel { .. }) =>
            {
                self.dismiss(window);
            }
            WindowEvent::Focus(false) if matches!(self.mode, Mode::Panel { .. }) => {
                self.dismiss(window);
            }
            WindowEvent::PanelAnchor {
                panel: Panel::QuickSettings,
                edge,
                rect,
                ..
            } => {
                self.anchor = Some(Anchor { edge, item: rect });
                window.request_redraw();
            }
            WindowEvent::VolumeKey { key, fine } => self.volume_key(window, key, fine),
            WindowEvent::BrightnessKey { key, fine, output } => {
                self.brightness_key(window, key, fine, &output);
            }
            WindowEvent::Input(input) => self.input(window, &input),
            WindowEvent::Accessibility(request) => {
                self.by_keyboard = true;
                if let Mode::Panel { ui, .. } = &mut self.mode
                    && ui.perform(&request)
                {
                    window.request_redraw();
                }
                self.run_changes(window);
            }
            WindowEvent::MenuAction(action) => {
                let command = StatusCommand::parse(&action);
                if let Some(StatusCommand::Join(ssid)) = &command {
                    self.ask(Work::Join(ssid.clone()));
                } else if let Some(keyword) = action.strip_prefix(SESSION) {
                    self.end_session(window, keyword);
                } else if let Some(command) = command.filter(|command| {
                    matches!(
                        command,
                        StatusCommand::SetBluetooth(_)
                            | StatusCommand::ToggleGadget(_)
                            | StatusCommand::ForgetGadget(_)
                            | StatusCommand::Settings(_)
                    )
                }) {
                    self.run_bluetooth(window, &command);
                } else if let Mode::Panel { ui, .. } = &mut self.mode {
                    ui.menu_action(&action);
                    self.run_changes(window);
                }
                self.rebuild();
                window.request_redraw();
            }
            WindowEvent::MediaKey(key) => {
                if let Some(command) = media_command(key) {
                    self.command_player(command);
                }
            }
            WindowEvent::AppearanceChanged(appearance) => {
                self.palette = appearance.palette();
                self.reduce_motion = appearance.reduce_motion;
                if let Mode::Panel { ui, .. } = &mut self.mode {
                    ui.set_appearance(appearance);
                }
            }
            _ => {}
        }
    }

    fn animating(&self) -> bool {
        let now = Instant::now();
        self.shown.value_at(now).1
            || matches!(&self.mode, Mode::Panel { ui, .. } if ui.is_animating())
    }

    fn deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        match self.mode {
            Mode::Hud(_, until) => Some(until),
            Mode::Hidden if self.surface_shown && !self.shown.value_at(now).1 => Some(now),
            Mode::Panel { .. } => {
                let clock = self.playing().and_then(|player| {
                    let position = player.position_at(now)?;
                    let to_next_second = Duration::from_secs(1)
                        .saturating_sub(Duration::from_nanos(u64::from(position.subsec_nanos())));
                    Some(now + to_next_second.div_f64(player.rate.max(0.1)))
                });
                let meter = self.meter.as_ref().map(|_| now + METER_INTERVAL);
                clock.into_iter().chain(meter).min()
            }
            Mode::Hidden => None,
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![
            self.player_updates.fd(),
            self.answers.fd(),
            self.artworks.fd(),
            self.light_updates.fd(),
            self.cannot_sleep.fd(),
            self.routine_updates.fd(),
        ]
    }

    fn source_ready(&mut self, window: &mut Window, index: usize) {
        if index == 4 {
            self.can_sleep &= self.cannot_sleep.drain().is_empty();
            return;
        }
        if index == 5 {
            self.routines = self.routine_updates.drain().pop().unwrap_or_default();
        } else if index == 3 {
            let Some(lights) = self.light_updates.drain().pop() else {
                return;
            };
            self.lights = lights;
            if matches!(&self.mode, Mode::Panel { ui, .. } if ui.pointer_captured()) {
                return;
            }
        } else if index == 2 {
            if !self.artwork_loaded() {
                return;
            }
        } else if index == 1 {
            let answers = self.answers.drain();
            if answers.is_empty() {
                return;
            }
            for answer in answers {
                self.answered(window, answer);
            }
        } else {
            let Some(latest) = self.player_updates.drain().pop() else {
                return;
            };
            self.players.update(latest);
            self.load_artwork();
        }
        if matches!(self.mode, Mode::Panel { .. }) {
            self.rebuild();
            window.request_redraw();
        }
    }

    fn tick(&mut self, window: &mut Window, now: Instant) {
        match self.mode {
            Mode::Panel { .. } => {
                if let Some(meter) = &self.meter {
                    let level = meter_level(meter.take_peak(), self.input_level.get());
                    self.input_level.set(level);
                }
                window.request_redraw();
            }
            Mode::Hud(_, until) if now >= until => self.dismiss(window),
            Mode::Hidden if self.surface_shown && !self.shown.value_at(now).1 => {
                self.surface_shown = false;
                report("hide", window.hide());
            }
            _ => {}
        }
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        match &self.mode {
            Mode::Panel { ui, .. } => Some(ui.accessibility()),
            _ => None,
        }
    }
}

pub fn role() -> Role {
    Role::Layer(LayerOptions {
        layer: LayerKind::Overlay,
        anchor: Edges::ALL,
        exclusive_zone: 0,
        keyboard: KeyboardFocus::None,
        namespace: "quick-settings".to_owned(),
    })
}

impl QuickSettings {
    pub fn new(
        window: &mut Window,
        text: TextSystem,
        session: Option<&Connection>,
        system: Option<&Connection>,
        audio: Option<Arc<Audio>>,
    ) -> std::io::Result<Self> {
        let player_updates = Inbox::new()?;
        let answers = Inbox::new()?;
        let light_updates = Inbox::new()?;
        let light_requests = session.and_then(|connection| {
            let outbox = light_updates.outbox();
            if let Err(error) = follow_levels(connection, move |levels| outbox.send(levels)) {
                tracing::warn!("cannot follow the brightness: {error}");
            }
            level_requests(connection, |error| {
                tracing::warn!("cannot set the brightness: {error}");
            })
            .inspect_err(|error| tracing::warn!("cannot set the brightness: {error}"))
            .ok()
        });
        let artworks = Inbox::new()?;
        let artwork_requests = load_artworks(artworks.outbox());
        let routine_updates = Inbox::new()?;
        if let Some(connection) = session {
            let (watching, outbox) = (connection.clone(), routine_updates.outbox());
            std::thread::spawn(move || watch_routines(&watching, &outbox));
        }
        let work = follow_connected(session, system, answers.outbox());
        let player_commands = session.map(|connection| {
            let (commands, received) = mpsc::channel();
            let (watching, outbox) = (connection.clone(), player_updates.outbox());
            std::thread::spawn(move || {
                if let Err(error) = mpris::watch(&watching, &outbox) {
                    tracing::warn!("cannot follow media players: {error}");
                }
            });
            let commanding = connection.clone();
            std::thread::spawn(move || mpris::run_commands(&commanding, &received));
            commands
        });
        window.set_input_region(Some(&[]));
        report("hide", window.hide());
        let appearance = window.appearance();
        let center = Self {
            mode: Mode::Hidden,
            shown: Animated::new(0.0),
            surface_shown: false,
            reduce_motion: appearance.reduce_motion,
            palette: appearance.palette(),
            text,
            changes: Changes::default(),
            pointer: Point::new(0.0, 0.0),
            anchor: None,
            audio,
            lights: Vec::new(),
            light_updates,
            can_sleep: true,
            cannot_sleep: bande_status::devices::hear_if_cannot_sleep()?,
            light_requests,
            keyboard_light: KeyboardLight::find(Path::new(SYSFS_LEDS)),
            system: system.cloned(),
            session: session.cloned(),
            players: Players::default(),
            player_updates,
            player_commands,
            artwork: None,
            artwork_requests,
            artworks,
            routine_updates,
            routines: Vec::new(),
            meter: None,
            input_level: Rc::default(),
            connected: Connected::default(),
            answers,
            work,
            automatic_was: None,
            by_keyboard: false,
        };
        center.ask(Work::Refresh);
        Ok(center)
    }
}
