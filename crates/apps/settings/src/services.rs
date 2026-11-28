use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bande_audio::{Audio, Direction, Level, Meter};
use bande_bluetooth::{
    Bluetooth, PairingPrompt, adapter_in_kernel, change_rules, register_agent, shown_change,
};
use bande_bus::Reading;
use bande_l10n::{text, tr};
use bande_network::{
    ConnectionChange, Enterprise, JoinOutcome, ManualIpv4, NetworkManager, Security, WifiLink,
    airplane_mode, follow_airplane_mode, set_airplane_mode, set_strength, strength_signal,
    wifi_in_kernel,
};
use bande_settings_panes::PaneId;
use zbus::blocking::{Connection, MessageIterator};
use zbus::{MatchRule, Message, message};

use crate::failure::pane_failed;
use crate::follow::Update;
use crate::follow::{Updates, spawn};
use crate::state::{Answer, BluetoothState, Joined, NetworkState, Question, SignIn, WifiState};

pub(crate) const SETTLE: Duration = Duration::from_millis(200);
const METER_INTERVAL: Duration = Duration::from_millis(50);
const ANSWER_WAIT: Duration = Duration::from_secs(60);
const NETWORK_MANAGER: &str = "/org/freedesktop/NetworkManager";
const NETWORK_MANAGER_SERVICE: &str = "org.freedesktop.NetworkManager";
const BUS: &str = "org.freedesktop.DBus";

#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    Volume(Direction, f32),
    Balance(f32),
    Mute(Direction, bool),
    Default(Direction, String),
    Profile(u32, i32),
    App(String, f32),
    Feedback,
    Listen(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum NetworkCommand {
    Power(bool),
    Scan,
    Join(bande_network::Network, Option<String>),
    JoinHidden(Vec<u8>, Security, Option<String>),
    JoinEnterprise(Vec<u8>, bool, Box<Enterprise>),
    Forget(Vec<u8>),
    ChangeConnection(PaneId, String, ConnectionChange),
    SignIn,
    ConfigureEthernet(String, Option<ManualIpv4>),
    SecureEthernet(String, Option<Box<Enterprise>>),
    StartHotspot(String, Option<String>),
    StopHotspot,
    Airplane(bool),
    ConnectVpn(String),
    DisconnectVpn(String),
    RemoveVpn(String),
    Watch(bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum BluetoothCommand {
    Power(bool),
    Discover(bool),
    StayDiscoverable,
    Connect(bande_bluetooth::Device),
    Disconnect(bande_bluetooth::Device),
    Pair(bande_bluetooth::Device),
    Forget(bande_bluetooth::Device),
}

fn report<E: std::fmt::Display>(
    updates: &Updates,
    pane: PaneId,
    what: bande_l10n::Text,
    result: Result<(), E>,
) -> bool {
    match result {
        Ok(()) => true,
        Err(error) => {
            updates.send(pane_failed(pane, what, error));
            false
        }
    }
}

fn same_kind(a: &AudioCommand, b: &AudioCommand) -> bool {
    match (a, b) {
        (AudioCommand::Volume(a, _), AudioCommand::Volume(b, _)) => a == b,
        (AudioCommand::App(a, _), AudioCommand::App(b, _)) => a == b,
        (AudioCommand::Balance(_), AudioCommand::Balance(_)) => true,
        _ => false,
    }
}

fn audio_device(audio: &Audio, direction: Direction) -> Option<bande_audio::Device> {
    let snapshot = audio.snapshot();
    match direction {
        Direction::Output => snapshot.default_output().cloned(),
        Direction::Input => snapshot.default_input().cloned(),
    }
}

fn run_audio(audio: &Audio, command: AudioCommand) -> Result<(), bande_audio::Error> {
    let device = |direction| audio_device(audio, direction).ok_or(bande_audio::Error::NoSuchDevice);
    match command {
        AudioCommand::Volume(direction, volume) => audio.set_level(
            &device(direction)?,
            Level {
                volume,
                muted: false,
            },
        ),
        AudioCommand::Balance(balance) => audio.set_balance(&device(Direction::Output)?, balance),
        AudioCommand::Mute(direction, muted) => audio.set_muted(&device(direction)?, muted),
        AudioCommand::Default(_, name) => {
            let snapshot = audio.snapshot();
            let device = snapshot
                .device(&name)
                .ok_or(bande_audio::Error::NoSuchDevice)?;
            audio.set_default(device)
        }
        AudioCommand::Profile(card, index) => {
            let snapshot = audio.snapshot();
            let card = snapshot
                .cards
                .iter()
                .find(|known| known.id == card)
                .ok_or(bande_audio::Error::NoSuchDevice)?;
            let profile = card
                .profiles
                .iter()
                .find(|profile| profile.index == index)
                .ok_or(bande_audio::Error::NoSuchDevice)?;
            audio.set_profile(card, profile)
        }
        AudioCommand::App(name, volume) => {
            let snapshot = audio.snapshot();
            let app = snapshot
                .apps
                .iter()
                .find(|app| app.name == name)
                .ok_or(bande_audio::Error::NoSuchDevice)?;
            audio.set_app_level(
                app,
                Level {
                    volume,
                    muted: false,
                },
            )
        }
        AudioCommand::Feedback | AudioCommand::Listen(_) => Ok(()),
    }
}

struct Listening {
    connection: u64,
    input: String,
    meter: Meter,
}

fn listen(audio: &Audio, listening: Option<Listening>) -> Option<Listening> {
    let snapshot = audio.snapshot();
    let input = snapshot.default_input()?;
    let current = |listening: &Listening| {
        listening.connection == snapshot.connection && listening.input == input.name
    };
    if let Some(listening) = listening.filter(current) {
        return Some(listening);
    }
    let meter = audio
        .meter(input)
        .inspect_err(|error| tracing::warn!("no input level: {error}"))
        .ok()?;
    Some(Listening {
        connection: snapshot.connection,
        input: input.name.clone(),
        meter,
    })
}

pub fn follow_audio(session: &Connection, updates: Updates) -> Sender<AudioCommand> {
    let (sender, receiver) = mpsc::channel::<AudioCommand>();
    let session = session.clone();
    spawn("audio", move || {
        let audio = match Audio::start() {
            Ok(audio) => Arc::new(audio),
            Err(error) => {
                tracing::warn!("no sound settings: {error}");
                return;
            }
        };
        let watched = Arc::clone(&audio);
        let feed = updates.clone();
        spawn("audio-follow", move || {
            let mut generation = None;
            loop {
                let snapshot = watched.changed_since(generation);
                generation = Some(snapshot.generation);
                if !feed.send(Update::Audio(Some(snapshot))) {
                    break;
                }
            }
        });
        let mut wanted = false;
        let mut listening: Option<Listening> = None;
        loop {
            let first = if wanted {
                match receiver.recv_timeout(METER_INTERVAL) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match receiver.recv() {
                    Ok(command) => Some(command),
                    Err(_) => break,
                }
            };
            let mut commands: Vec<AudioCommand> = first.into_iter().collect();
            for command in receiver.try_iter() {
                commands.retain(|queued| !same_kind(queued, &command));
                commands.push(command);
            }
            for command in commands {
                match command {
                    AudioCommand::Listen(on) => wanted = on,
                    AudioCommand::Feedback => {
                        bande_sound::play(&session, bande_sound::Sound::VolumeChange.name());
                    }
                    _ => {}
                }
                report(
                    &updates,
                    PaneId::Sound,
                    text!("Couldn’t change the sound settings."),
                    run_audio(&audio, command),
                );
            }
            listening = if wanted {
                listen(&audio, listening.take())
            } else {
                None
            };
            if let Some(listening) = &listening
                && !updates.send(Update::InputLevel(listening.meter.take_peak()))
            {
                break;
            }
        }
    });
    sender
}

pub(crate) fn signals<T: Send + 'static>(
    bus: &Connection,
    rule: MatchRule<'static>,
    changed: Sender<T>,
    classify: impl Fn(&Message) -> Option<T> + Send + 'static,
    wanted: impl Fn() -> bool + Send + 'static,
) {
    let bus = bus.clone();
    spawn("signals", move || {
        let iterator = match MessageIterator::for_match_rule(rule, &bus, None) {
            Ok(iterator) => iterator,
            Err(error) => {
                tracing::warn!("cannot subscribe to signals: {error}");
                return;
            }
        };
        for message in iterator.flatten() {
            if !wanted() {
                break;
            }
            if let Some(change) = classify(&message)
                && changed.send(change).is_err()
            {
                break;
            }
        }
    });
}

pub(crate) fn follow_state(
    name: &str,
    updates: Updates,
    changed: Receiver<()>,
    read: impl Fn() -> Vec<Update> + Send + 'static,
) {
    spawn(name, move || {
        let publish = || read().into_iter().all(|update| updates.send(update));
        if !publish() {
            return;
        }
        while changed.recv().is_ok() {
            std::thread::sleep(SETTLE);
            changed.try_iter().count();
            if !publish() {
                break;
            }
        }
    });
}

fn sign_in(network: &NetworkManager, enabled: bool, networks: &[bande_network::Network]) -> SignIn {
    if !enabled {
        SignIn::Unneeded
    } else if matches!(network.sign_in_page(), Ok(Some(_))) {
        SignIn::Required
    } else if networks
        .iter()
        .any(|found| found.current && found.security == Security::Open)
        && matches!(network.detects_sign_in_pages(), Ok(false))
    {
        SignIn::Offered
    } else {
        SignIn::Unneeded
    }
}

fn wifi_state(network: &NetworkManager) -> bande_network::Result<Option<WifiState>> {
    if !network.has_wifi()? {
        return Ok(None);
    }
    let outside = network.wifi_outside()?;
    let enabled = outside.is_some() || network.wifi_enabled()?;
    let (networks, link) = if enabled {
        let networks = match network.networks() {
            Err(bande_network::Error::NoWifiDevice) => return Ok(None),
            networks => networks?,
        };
        let link = match outside {
            None => network.wifi_link().unwrap_or_default(),
            Some(_) => WifiLink::default(),
        };
        (networks, link)
    } else {
        (Vec::new(), WifiLink::default())
    };
    let sign_in = sign_in(network, enabled, &networks);
    Ok(Some(WifiState {
        enabled,
        networks,
        known: network.known_networks()?,
        link,
        sign_in,
        outside,
        hotspot: network
            .hotspot()
            .inspect_err(|error| tracing::warn!("cannot read the hotspot: {error}"))
            .ok()
            .flatten(),
    }))
}

fn read_wifi(network: &NetworkManager) -> Reading<WifiState> {
    Reading::from_answer("NetworkManager", wifi_state(network), wifi_in_kernel)
}

enum NetworkChange {
    Read,
    Strength(String, u8),
}

fn network_change(message: &Message) -> Option<NetworkChange> {
    match strength_signal(message) {
        None => Some(NetworkChange::Read),
        Some(strength) => Some(NetworkChange::Strength(
            message.header().path()?.to_string(),
            strength?,
        )),
    }
}

fn follow_wifi(reader: NetworkManager, updates: Updates, changes: Receiver<NetworkChange>) {
    spawn("network", move || {
        let mut wifi = read_wifi(&reader);
        let publish = |wifi: &Reading<WifiState>| {
            updates.send(Update::Wifi(wifi.clone()))
                && updates.send(Update::Network(read_network(&reader)))
        };
        if !publish(&wifi) {
            return;
        }
        while let Ok(first) = changes.recv() {
            std::thread::sleep(SETTLE);
            let batch: Vec<NetworkChange> =
                std::iter::once(first).chain(changes.try_iter()).collect();
            if batch
                .iter()
                .any(|change| matches!(change, NetworkChange::Read))
            {
                wifi = read_wifi(&reader);
                if !publish(&wifi) {
                    break;
                }
                continue;
            }
            let mut moved = false;
            if let Some(state) = wifi.present_mut() {
                for change in batch {
                    if let NetworkChange::Strength(access_point, strength) = change {
                        moved |= set_strength(&mut state.networks, &access_point, strength);
                    }
                }
            }
            if moved && !updates.send(Update::Wifi(wifi.clone())) {
                break;
            }
        }
    });
}

fn read_network(network: &NetworkManager) -> NetworkState {
    NetworkState {
        ethernets: network
            .ethernets()
            .inspect_err(|error| tracing::warn!("cannot read the wired devices: {error}"))
            .unwrap_or_default(),
        vpns: network
            .vpns()
            .inspect_err(|error| tracing::warn!("cannot read the VPNs: {error}"))
            .unwrap_or_default(),
    }
}

fn rule<T>(build: impl FnOnce() -> zbus::Result<T>) -> Option<T> {
    build()
        .inspect_err(|error| tracing::warn!("invalid match rule: {error}"))
        .ok()
}

pub fn follow_network(system: &Connection, updates: Updates) -> Sender<NetworkCommand> {
    let (changed, changes) = mpsc::channel();
    if let Some(rule) = rule(|| {
        Ok(MatchRule::builder()
            .msg_type(message::Type::Signal)
            .path(NETWORK_MANAGER)?
            .build())
    }) {
        signals(system, rule, changed.clone(), network_change, || true);
    }
    if let Some(rule) = rule(|| {
        Ok(MatchRule::builder()
            .msg_type(message::Type::Signal)
            .sender(BUS)?
            .interface(BUS)?
            .member("NameOwnerChanged")?
            .add_arg(NETWORK_MANAGER_SERVICE)?
            .build())
    }) {
        signals(system, rule, changed.clone(), network_change, || true);
    }
    follow_wifi(NetworkManager::new(system), updates.clone(), changes);
    let radios = updates.clone();
    spawn("airplane", move || {
        if let Err(error) = follow_airplane_mode(|on| radios.send(Update::Airplane(on))) {
            tracing::warn!("cannot follow the radios: {error}");
        }
    });
    let (sender, receiver) = mpsc::channel();
    let network = NetworkManager::new(system);
    let bus = system.clone();
    spawn("network-worker", move || {
        let watching = Arc::new(AtomicU64::new(0));
        for command in receiver {
            let done = match command {
                NetworkCommand::Watch(on) => {
                    let generation = watching.fetch_add(1, Ordering::Relaxed) + 1;
                    let every_change = rule(|| {
                        Ok(MatchRule::builder()
                            .msg_type(message::Type::Signal)
                            .path_namespace(NETWORK_MANAGER)?
                            .build())
                    });
                    if on && let Some(every_change) = every_change {
                        let current = Arc::clone(&watching);
                        signals(
                            &bus,
                            every_change,
                            changed.clone(),
                            network_change,
                            move || current.load(Ordering::Relaxed) == generation,
                        );
                        let _ = changed.send(NetworkChange::Read);
                    }
                    true
                }
                NetworkCommand::Power(true)
                    if network.wifi_switched_off().unwrap_or_else(|error| {
                        tracing::warn!("cannot tell whether a switch turns Wi-Fi off: {error}");
                        false
                    }) =>
                {
                    report(
                        &updates,
                        PaneId::Wifi,
                        text!("Couldn’t turn Wi-Fi on or off."),
                        network.set_wifi_enabled(true),
                    );
                    updates.send(Update::PaneFailed(
                        PaneId::Wifi,
                        tr!("Wi-Fi is turned off by a switch or key on this computer."),
                    ));
                    false
                }
                NetworkCommand::Power(on) => report(
                    &updates,
                    PaneId::Wifi,
                    text!("Couldn’t turn Wi-Fi on or off."),
                    network.set_wifi_enabled(on),
                ),
                NetworkCommand::ConfigureEthernet(interface, manual) => report(
                    &updates,
                    PaneId::Network,
                    text!("Couldn’t change the network settings."),
                    network.configure_ethernet(&interface, manual.as_ref()),
                ),
                NetworkCommand::SecureEthernet(interface, login) => report(
                    &updates,
                    PaneId::Network,
                    text!("Couldn’t change how this connection signs in."),
                    network.secure_ethernet(&interface, login.as_deref()),
                ),
                NetworkCommand::StartHotspot(name, password) => {
                    let started = network.start_hotspot(&name, password.as_deref());
                    let failed = match started {
                        Ok(JoinOutcome::Joined) => None,
                        Ok(outcome) => Some(outcome.to_string()),
                        Err(error) => Some(error.to_string()),
                    };
                    report(
                        &updates,
                        PaneId::Wifi,
                        text!("Couldn’t turn the hotspot on."),
                        failed.map_or(Ok(()), Err),
                    )
                }
                NetworkCommand::StopHotspot => report(
                    &updates,
                    PaneId::Wifi,
                    text!("Couldn’t turn the hotspot off."),
                    network.stop_hotspot(),
                ),
                NetworkCommand::Airplane(on) => {
                    let done = report(
                        &updates,
                        PaneId::Network,
                        text!("Couldn’t turn airplane mode on or off."),
                        set_airplane_mode(on),
                    );
                    if !done {
                        match airplane_mode() {
                            Ok(on) => {
                                updates.send(Update::Airplane(on));
                            }
                            Err(error) => tracing::warn!("cannot read airplane mode: {error}"),
                        }
                    }
                    done
                }
                NetworkCommand::ConnectVpn(path) => report(
                    &updates,
                    PaneId::Network,
                    text!("Couldn’t connect to the VPN."),
                    network.connect_vpn(&path),
                ),
                NetworkCommand::RemoveVpn(path) => report(
                    &updates,
                    PaneId::Network,
                    text!("Couldn’t remove the VPN."),
                    network.remove_vpn(&path),
                ),
                NetworkCommand::DisconnectVpn(path) => report(
                    &updates,
                    PaneId::Network,
                    text!("Couldn’t disconnect from the VPN."),
                    network.disconnect_vpn(&path),
                ),
                NetworkCommand::Forget(ssid) => report(
                    &updates,
                    PaneId::Wifi,
                    text!("Couldn’t forget this network."),
                    network.forget(&ssid),
                ),
                NetworkCommand::SignIn => {
                    bande_status::captive::sign_in(&network, None);
                    true
                }
                NetworkCommand::ChangeConnection(pane, path, change) => report(
                    &updates,
                    pane,
                    text!("Couldn’t change the network settings."),
                    network.change_connection(&path, &change),
                ),
                NetworkCommand::Scan => {
                    if let Err(error) = network.scan() {
                        tracing::debug!("scan not started: {error}");
                    }
                    let _ = changed.send(NetworkChange::Read);
                    true
                }
                NetworkCommand::Join(target, password) => {
                    let outcome = joined(network.join(&target, password.as_deref()));
                    updates.send(Update::Joined(target.ssid.clone(), outcome))
                }
                NetworkCommand::JoinHidden(ssid, security, password) => {
                    let outcome = joined(network.join_hidden(&ssid, security, password.as_deref()));
                    updates.send(Update::Joined(ssid, outcome))
                }
                NetworkCommand::JoinEnterprise(ssid, hidden, login) => {
                    let outcome = joined(network.join_enterprise(&ssid, hidden, &login));
                    updates.send(Update::Joined(ssid, outcome))
                }
            };
            if !done {
                let _ = changed.send(NetworkChange::Read);
            }
        }
    });
    sender
}

fn joined(result: bande_network::Result<JoinOutcome>) -> Joined {
    match result {
        Ok(JoinOutcome::Joined) => Joined::Joined,
        Ok(JoinOutcome::WrongPassword) | Err(bande_network::Error::PasswordRequired) => {
            Joined::WrongPassword
        }
        Ok(failed @ JoinOutcome::Failed { .. }) => Joined::Failed(failed.to_string()),
        Err(error) => Joined::Failed(error.to_string()),
    }
}

fn read_bluetooth(bluetooth: &Bluetooth) -> Reading<BluetoothState> {
    Reading::from_answer("BlueZ", bluetooth.radio(), adapter_in_kernel)
}

struct Prompt {
    updates: Updates,
    answers: Mutex<Receiver<Answer>>,
}

impl Prompt {
    fn ask(&self, question: Question) -> Option<Answer> {
        let answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        answers.try_iter().count();
        self.updates.send(Update::Pairing(Some(question)));
        let answer = answers.recv_timeout(ANSWER_WAIT).ok();
        self.updates.send(Update::Pairing(None));
        answer
    }
}

impl PairingPrompt for Prompt {
    fn confirm_passkey(&self, device: &str, passkey: u32) -> bool {
        self.ask(Question::Confirm {
            device: device.to_owned(),
            code: format!("{passkey:06}"),
        }) == Some(Answer::Accept)
    }

    fn show_code(&self, device: &str, code: &str) {
        self.updates.send(Update::Pairing(Some(Question::Show {
            device: device.to_owned(),
            code: code.to_owned(),
        })));
    }

    fn ask_pin_code(&self, device: &str) -> Option<String> {
        match self.ask(Question::Pin {
            device: device.to_owned(),
        })? {
            Answer::Pin(pin) => Some(pin),
            Answer::Accept | Answer::Decline => None,
        }
    }

    fn authorize(&self, device: &str) -> bool {
        self.ask(Question::Authorize {
            device: device.to_owned(),
        }) == Some(Answer::Accept)
    }

    fn dismiss(&self) {
        self.updates.send(Update::Pairing(None));
    }
}

pub fn follow_bluetooth(
    system: &Connection,
    updates: Updates,
) -> (Sender<BluetoothCommand>, Sender<Answer>) {
    let (changed, changes) = mpsc::channel();
    let (adapters, properties): (Vec<MatchRule<'static>>, Vec<MatchRule<'static>>) =
        rule(change_rules)
            .unwrap_or_default()
            .into_iter()
            .partition(|rule| rule.interface().is_some());
    for rule in adapters {
        signals(system, rule, changed.clone(), |_| Some(()), || true);
    }
    let reader = Bluetooth::new(system);
    follow_state("bluetooth", updates.clone(), changes, move || {
        vec![Update::Bluetooth(read_bluetooth(&reader))]
    });
    let (answer, answers) = mpsc::channel();
    let prompt = Arc::new(Prompt {
        updates: updates.clone(),
        answers: Mutex::new(answers),
    });
    if let Err(error) = register_agent(system, prompt) {
        tracing::warn!("cannot pair from Settings: {error}");
    }
    let (sender, receiver) = mpsc::channel();
    let bluetooth = Bluetooth::new(&crate::follow::waiting_system(system));
    let bus = system.clone();
    spawn("bluetooth-worker", move || {
        let shown = Arc::new(AtomicU64::new(0));
        for command in receiver {
            let (what, result) = match command {
                BluetoothCommand::Power(on) => (
                    text!("Couldn’t turn Bluetooth on or off."),
                    bluetooth.set_powered(on),
                ),
                BluetoothCommand::Discover(on) => {
                    let generation = shown.fetch_add(1, Ordering::Relaxed) + 1;
                    if on {
                        for rule in &properties {
                            let current = Arc::clone(&shown);
                            signals(
                                &bus,
                                rule.clone(),
                                changed.clone(),
                                |message| shown_change(message).then_some(()),
                                move || current.load(Ordering::Relaxed) == generation,
                            );
                        }
                        let _ = changed.send(());
                    }
                    if let Err(error) = bluetooth.set_discovering(on) {
                        tracing::warn!("discovery not changed: {error}");
                    }
                    continue;
                }
                BluetoothCommand::StayDiscoverable => {
                    if let Err(error) = bluetooth.stay_discoverable() {
                        tracing::warn!("this computer cannot be found by nearby devices: {error}");
                    }
                    continue;
                }
                BluetoothCommand::Connect(device) => (
                    text!("Couldn’t connect to this device."),
                    bluetooth.connect(&device),
                ),
                BluetoothCommand::Disconnect(device) => (
                    text!("Couldn’t disconnect this device."),
                    bluetooth.disconnect(&device),
                ),
                BluetoothCommand::Forget(device) => (
                    text!("Couldn’t forget this device."),
                    bluetooth.forget(&device),
                ),
                BluetoothCommand::Pair(device) => {
                    let result = bluetooth.pair(&device);
                    updates.send(Update::Pairing(None));
                    (text!("Couldn’t pair with this device."), result)
                }
            };
            report(&updates, PaneId::Bluetooth, what, result);
        }
    });
    (sender, answer)
}
