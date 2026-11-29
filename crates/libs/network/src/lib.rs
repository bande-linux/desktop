mod connections;
mod enterprise;
mod handover;
mod hotspot;
pub mod ifupdown;
mod kernel;
mod nl80211;
mod profiles;
mod proxy;
mod radio;
mod wifi;

pub use connections::{
    Addressing, Ethernet, Ipv6, ManualIpv4, ManualIpv6, Outside, import_vpn, ipv4_settings,
    missing_vpn_plugin, parse_dns, parse_manual, parse_manual_ipv6, vpn_type_of,
};
use std::collections::HashMap;
use std::fmt;
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

use bande_l10n::{text, tr};
pub use enterprise::{Eap, Enterprise};
pub use hotspot::{Hotspot, valid_hotspot_password};
pub use nl80211::wifi_country;
pub use profiles::{ConnectionState, Profile, ProfileKind, Reached};
pub use radio::{airplane_mode, follow_airplane_mode, set_airplane_mode};
pub use wifi::{ConnectionChange, KnownNetwork, PrivateAddress, WifiLink};

use proxy::{
    AccessPointProxyBlocking, ActiveConnectionProxyBlocking, DeviceProxyBlocking,
    NetworkManagerProxyBlocking, SettingsConnectionProxyBlocking, SettingsProxyBlocking,
    WirelessProxyBlocking,
};
use zbus::blocking::{Connection, MessageIterator};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};
use zbus::{MatchRule, message};

const DEVICE_TYPE_ETHERNET: u32 = 1;
const DEVICE_TYPE_WIFI: u32 = 2;
const DEVICE_STATE_ACTIVATED: u32 = 100;
const AP_FLAGS_PRIVACY: u32 = 0x1;
const AP_SEC_KEY_MGMT_PSK: u32 = 0x100;
const AP_SEC_KEY_MGMT_802_1X: u32 = 0x200;
const AP_SEC_KEY_MGMT_SAE: u32 = 0x400;
const ACTIVE_STATE_ACTIVATED: u32 = 2;
const ACTIVE_STATE_DEACTIVATED: u32 = 4;
const ACTIVE_REASON_NO_SECRETS: u32 = 9;
const CONNECTIVITY_PORTAL: u32 = 2;
const SIGN_IN_PROBE: &str = "http://network-test.debian.org/nm";
const STATE_CONNECTED_GLOBAL: u32 = 70;
const ACTIVE_REASON_LOGIN_FAILED: u32 = 10;
const WIRELESS: &str = "802-11-wireless";
const WIRELESS_SECURITY: &str = "802-11-wireless-security";
const CONNECTION: &str = "connection";
const INTERFACE_NAME: &str = "interface-name";
const ACCESS_POINT: &str = "org.freedesktop.NetworkManager.AccessPoint";
const STRENGTH: &str = "Strength";
const LAST_SEEN: &str = "LastSeen";
const KERNEL_RADIOS: &str = "/sys/class/ieee80211";
const WEP_KEY: u32 = 1;
const WEP_PASSPHRASE: u32 = 2;
const ROOT: &str = "/";
const NETWORK_MANAGER_SERVICE: &str = "org.freedesktop.NetworkManager";
const SETTLE: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub enum Error {
    Bus(zbus::Error),
    NoWifiDevice,
    PasswordRequired,
    LoginRequired,
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&match self {
            Self::Bus(error) => tr!(
                "NetworkManager did not answer ({error})",
                error = error.to_string()
            ),
            Self::NoWifiDevice => tr!("this computer has no Wi-Fi device"),
            Self::PasswordRequired => tr!("the network needs a password"),
            Self::LoginRequired => {
                tr!("the network needs a user name and a password or certificate")
            }
            Self::Refused(reason) => reason.clone(),
        })
    }
}

impl std::error::Error for Error {}

impl From<zbus::Error> for Error {
    fn from(error: zbus::Error) -> Self {
        Self::Bus(error)
    }
}

impl From<zbus::zvariant::Error> for Error {
    fn from(error: zbus::zvariant::Error) -> Self {
        Self::Bus(error.into())
    }
}

impl From<zbus::fdo::Error> for Error {
    fn from(error: zbus::fdo::Error) -> Self {
        Self::Bus(error.into())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

pub fn wifi_in_kernel() -> bool {
    std::fs::read_dir(KERNEL_RADIOS).is_ok_and(|mut radios| radios.next().is_some())
}

fn refused(error: zbus::Error) -> Error {
    match error {
        zbus::Error::MethodError(_, Some(reason), _) => Error::Refused(reason),
        other => Error::Bus(other),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Open,
    Personal { sae_only: bool },
    Enterprise,
    Wep,
}

impl Security {
    fn of(flags: u32, wpa_flags: u32, rsn_flags: u32) -> Self {
        let key_management = wpa_flags | rsn_flags;
        if key_management & AP_SEC_KEY_MGMT_802_1X != 0 {
            Self::Enterprise
        } else if key_management & (AP_SEC_KEY_MGMT_PSK | AP_SEC_KEY_MGMT_SAE) != 0 {
            Self::Personal {
                sae_only: key_management & AP_SEC_KEY_MGMT_PSK == 0,
            }
        } else if flags & AP_FLAGS_PRIVACY != 0 {
            Self::Wep
        } else {
            Self::Open
        }
    }

    pub fn needs_password(self) -> bool {
        self != Self::Open
    }

    pub fn label(self) -> String {
        match self {
            Self::Open => tr!("None"),
            Self::Personal { sae_only: false } => tr!("WPA2 Personal"),
            Self::Personal { sae_only: true } => tr!("WPA3 Personal"),
            Self::Enterprise => tr!("WPA Enterprise"),
            Self::Wep => tr!("WEP"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    pub ssid: Vec<u8>,
    pub strength: u8,
    pub security: Security,
    pub known: bool,
    pub current: bool,
    pub system: bool,
    access_point: OwnedObjectPath,
    access_points: Vec<(OwnedObjectPath, u8)>,
}

impl Network {
    pub fn name(&self) -> String {
        String::from_utf8_lossy(&self.ssid).into_owned()
    }
}

fn system_network(interface: &str) -> Option<Network> {
    let association = nl80211::association(interface)
        .inspect_err(|error| tracing::debug!("cannot read the Wi-Fi link of {interface}: {error}"))
        .ok()??;
    kernel::addressing(interface).address?;
    Some(Network {
        ssid: association.ssid,
        strength: association.strength,
        security: association.security,
        known: true,
        current: true,
        system: true,
        access_point: OwnedObjectPath::from(ObjectPath::from_static_str_unchecked(ROOT)),
        access_points: Vec::new(),
    })
}

fn sort_networks(networks: &mut [Network]) {
    networks.sort_by(|a, b| {
        b.current
            .cmp(&a.current)
            .then(b.known.cmp(&a.known))
            .then(b.strength.cmp(&a.strength))
            .then(a.ssid.cmp(&b.ssid))
    });
}

pub fn strength_signal(message: &zbus::Message) -> Option<Option<u8>> {
    if message
        .header()
        .member()
        .is_none_or(|member| member.as_str() != "PropertiesChanged")
    {
        return None;
    }
    let (interface, changed, invalidated): (String, HashMap<String, OwnedValue>, Vec<String>) =
        message.body().deserialize().ok()?;
    let quiet = interface == ACCESS_POINT
        && invalidated.is_empty()
        && changed
            .keys()
            .all(|name| name == STRENGTH || name == LAST_SEEN);
    quiet.then(|| {
        changed
            .get(STRENGTH)
            .and_then(|value| u8::try_from(value).ok())
    })
}

pub fn set_strength(networks: &mut [Network], access_point: &str, strength: u8) -> bool {
    let Some(network) = networks.iter_mut().find(|network| {
        network
            .access_points
            .iter()
            .any(|(path, _)| path.as_str() == access_point)
    }) else {
        return false;
    };
    for (path, known) in &mut network.access_points {
        if path.as_str() == access_point {
            *known = strength;
        }
    }
    let Some((strongest, strength)) = network
        .access_points
        .iter()
        .max_by_key(|(_, strength)| *strength)
        .cloned()
    else {
        return false;
    };
    network.access_point = strongest;
    if network.strength == strength {
        return false;
    }
    network.strength = strength;
    sort_networks(networks);
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinOutcome {
    Joined,
    WrongPassword,
    Failed { reason: u32 },
}

impl fmt::Display for JoinOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::Joined => text!("joined"),
            Self::WrongPassword => text!("the password is not correct"),
            Self::Failed { reason } => match *reason {
                2 => text!("the connection was turned off"),
                3 => text!("the Wi-Fi device disconnected"),
                4 | 7 | 8 => text!("a network service stopped or did not start"),
                5 => text!("the network gave no usable address"),
                6 => text!("the network did not answer in time"),
                11 => text!("the saved network was removed"),
                12 => text!("a connection it depends on failed"),
                13 | 14 => text!("the Wi-Fi device went away"),
                _ => text!("the connection failed"),
            },
        };
        f.write_str(&reason.tr())
    }
}

fn managed_interfaces(system: &Connection) -> Result<Option<(bool, Vec<String>)>> {
    let running = zbus::blocking::fdo::DBusProxy::new(system)?.name_has_owner(
        zbus::names::WellKnownName::from_static_str_unchecked(NETWORK_MANAGER_SERVICE).into(),
    )?;
    if !running {
        return Ok(None);
    }
    let manager = NetworkManagerProxyBlocking::new(system)?;
    let mut managed = Vec::new();
    for path in manager.get_devices()? {
        let device = DeviceProxyBlocking::builder(system).path(path)?.build()?;
        if device.state()? != connections::DEVICE_STATE_UNMANAGED {
            managed.push(device.interface()?);
        }
    }
    Ok(Some((manager.state()? == STATE_CONNECTED_GLOBAL, managed)))
}

fn online(system: &Connection) -> bool {
    let routed = kernel::routed_interfaces();
    match managed_interfaces(system) {
        Ok(Some((true, _))) => true,
        Ok(Some((false, managed))) => routed.iter().any(|routed| !managed.contains(routed)),
        Ok(None) => !routed.is_empty(),
        Err(error) => {
            tracing::debug!("cannot ask NetworkManager whether this computer is online: {error}");
            !routed.is_empty()
        }
    }
}

fn follow_network_manager(system: &Connection, changed: Sender<()>) -> Result<()> {
    let rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender(NETWORK_MANAGER_SERVICE)?
        .member("StateChanged")?
        .build();
    let owners = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .add_arg(NETWORK_MANAGER_SERVICE)?
        .build();
    let states = MessageIterator::for_match_rule(rule, system, None)?;
    let appearances = MessageIterator::for_match_rule(owners, system, None)?;
    let forward = changed.clone();
    std::thread::Builder::new()
        .name("network-owner".to_owned())
        .spawn(move || {
            for _ in appearances {
                if forward.send(()).is_err() {
                    break;
                }
            }
        })
        .map_err(|error| Error::Bus(zbus::Error::Failure(error.to_string())))?;
    for _ in states {
        if changed.send(()).is_err() {
            break;
        }
    }
    Ok(())
}

/// Calls `changed` with whether this computer is online, then again each time that changes, until `changed` returns false.
///
/// Online follows NetworkManager while it manages a device, and otherwise a working default route in the kernel; nothing is sent to the network to find out.
pub fn follow_online(system: &Connection, mut changed: impl FnMut(bool) -> bool) -> Result<()> {
    let (sender, changes) = mpsc::channel();
    let routes = sender.clone();
    std::thread::Builder::new()
        .name("network-routes".to_owned())
        .spawn(move || {
            if let Err(error) = kernel::follow_routes(routes) {
                tracing::warn!("cannot follow the kernel's routes: {error}");
            }
        })
        .map_err(|error| Error::Bus(zbus::Error::Failure(error.to_string())))?;
    let bus = system.clone();
    std::thread::Builder::new()
        .name("network-state".to_owned())
        .spawn(move || {
            if let Err(error) = follow_network_manager(&bus, sender) {
                tracing::debug!("cannot follow NetworkManager: {error}");
            }
        })
        .map_err(|error| Error::Bus(zbus::Error::Failure(error.to_string())))?;
    let mut now = online(system);
    if !changed(now) {
        return Ok(());
    }
    while changes.recv().is_ok() {
        std::thread::sleep(SETTLE);
        changes.try_iter().count();
        let then = std::mem::replace(&mut now, online(system));
        if now != then && !changed(now) {
            break;
        }
    }
    Ok(())
}

type NewConnection = HashMap<&'static str, HashMap<&'static str, Value<'static>>>;

fn wep_key_type(key: &str) -> u32 {
    let hex = key.chars().all(|c| c.is_ascii_hexdigit());
    match key.len() {
        5 | 13 => WEP_KEY,
        10 | 26 if hex => WEP_KEY,
        _ => WEP_PASSPHRASE,
    }
}

fn security_settings(
    security: Security,
    password: Option<&str>,
) -> Result<Option<HashMap<&'static str, Value<'static>>>> {
    let password = password.filter(|password| !password.is_empty());
    let key_management = match security {
        Security::Open => return Ok(None),
        Security::Enterprise => return Err(Error::LoginRequired),
        Security::Personal { sae_only: false } => "wpa-psk",
        Security::Personal { sae_only: true } => "sae",
        Security::Wep => "none",
    };
    let password = password.ok_or(Error::PasswordRequired)?.to_owned();
    let mut settings = HashMap::from([("key-mgmt", Value::from(key_management))]);
    if security == Security::Wep {
        settings.insert("auth-alg", Value::from("open"));
        settings.insert("wep-key-type", Value::from(wep_key_type(&password)));
        settings.insert("wep-key0", Value::from(password));
    } else {
        settings.insert("psk", Value::from(password));
    }
    Ok(Some(settings))
}

fn wireless_settings(ssid: &[u8], hidden: bool) -> NewConnection {
    let mut wireless = HashMap::from([("ssid", Value::from(ssid.to_vec()))]);
    if hidden {
        wireless.insert("hidden", Value::from(true));
    }
    HashMap::from([(WIRELESS, wireless)])
}

pub struct NetworkManager {
    bus: Connection,
}

type ConnectionSettings = HashMap<String, HashMap<String, OwnedValue>>;

impl NetworkManager {
    pub fn new(system: &Connection) -> Self {
        Self {
            bus: system.clone(),
        }
    }

    fn manager(&self) -> Result<NetworkManagerProxyBlocking<'_>> {
        Ok(NetworkManagerProxyBlocking::new(&self.bus)?)
    }

    /// Whether Wi-Fi is on, which it cannot be while a switch or key on the computer turns it off.
    pub fn wifi_enabled(&self) -> Result<bool> {
        let manager = self.manager()?;
        Ok(manager.wireless_enabled()? && manager.wireless_hardware_enabled()?)
    }

    /// Whether a switch or key on the computer turns Wi-Fi off.
    pub fn wifi_switched_off(&self) -> Result<bool> {
        Ok(!self.manager()?.wireless_hardware_enabled()?)
    }

    pub fn set_wifi_enabled(&self, enabled: bool) -> Result<()> {
        Ok(self.manager()?.set_wireless_enabled(enabled)?)
    }

    pub fn sign_in_page(&self) -> Result<Option<String>> {
        let manager = self.manager()?;
        if manager.connectivity()? != CONNECTIVITY_PORTAL {
            return Ok(None);
        }
        Ok(Some(manager.connectivity_check_uri()?).filter(|uri| !uri.is_empty()))
    }

    /// Whether NetworkManager checks each network for a sign-in page by itself.
    pub fn detects_sign_in_pages(&self) -> Result<bool> {
        let manager = self.manager()?;
        Ok(manager.connectivity_check_available()? && manager.connectivity_check_enabled()?)
    }

    /// A plain HTTP page to open when the person asks to sign in; a network with a sign-in page redirects it there.
    pub fn sign_in_probe(&self) -> Result<String> {
        let uri = self.manager()?.connectivity_check_uri()?;
        Ok(if uri.is_empty() {
            SIGN_IN_PROBE.to_owned()
        } else {
            uri
        })
    }

    fn devices_of_type(&self, device_type: u32) -> Result<Vec<OwnedObjectPath>> {
        let mut found = Vec::new();
        for path in self.manager()?.get_devices()? {
            let device = DeviceProxyBlocking::builder(&self.bus)
                .path(path.clone())?
                .build()?;
            if device.device_type()? == device_type {
                found.push(path);
            }
        }
        Ok(found)
    }

    fn wifi_device(&self) -> Result<OwnedObjectPath> {
        self.devices_of_type(DEVICE_TYPE_WIFI)?
            .into_iter()
            .next()
            .ok_or(Error::NoWifiDevice)
    }

    fn wireless(&self, path: &OwnedObjectPath) -> Result<WirelessProxyBlocking<'_>> {
        Ok(WirelessProxyBlocking::builder(&self.bus)
            .path(path.clone())?
            .build()?)
    }

    pub fn has_wifi(&self) -> Result<bool> {
        Ok(!self.devices_of_type(DEVICE_TYPE_WIFI)?.is_empty())
    }

    pub fn scan(&self) -> Result<()> {
        let device = self.wifi_device()?;
        if self.device(&device)?.state()? == connections::DEVICE_STATE_UNMANAGED {
            return Ok(());
        }
        Ok(self.wireless(&device)?.request_scan(HashMap::new())?)
    }

    fn saved_wifi(&self) -> Result<Vec<(Vec<u8>, OwnedObjectPath)>> {
        let mut saved = Vec::new();
        for path in SettingsProxyBlocking::new(&self.bus)?.list_connections()? {
            let settings = self.settings_connection(&path)?.get_settings()?;
            if let Some(ssid) = settings
                .get(WIRELESS)
                .and_then(|wireless| wireless.get("ssid"))
                .and_then(|ssid| Vec::<u8>::try_from(ssid.clone()).ok())
            {
                saved.push((ssid, path));
            }
        }
        Ok(saved)
    }

    fn settings_connection(
        &self,
        path: &OwnedObjectPath,
    ) -> Result<SettingsConnectionProxyBlocking<'_>> {
        Ok(SettingsConnectionProxyBlocking::builder(&self.bus)
            .path(path.clone())?
            .build()?)
    }

    /// The networks nearby, best first. While the Wi-Fi device is set up outside NetworkManager, only the network it is connected to, read from the kernel and marked `system`.
    pub fn networks(&self) -> Result<Vec<Network>> {
        let device = self.wifi_device()?;
        let proxy = self.device(&device)?;
        if proxy.state()? == connections::DEVICE_STATE_UNMANAGED {
            return Ok(system_network(&proxy.interface()?).into_iter().collect());
        }
        let wireless = self.wireless(&device)?;
        let active = wireless.active_access_point()?;
        let saved = self.saved_wifi()?;
        let mut networks: Vec<Network> = Vec::new();
        for path in wireless.get_all_access_points()? {
            let read = || -> zbus::Result<Option<Network>> {
                let point = AccessPointProxyBlocking::builder(&self.bus)
                    .path(path.clone())?
                    .build()?;
                let ssid = point.ssid()?;
                if ssid.is_empty() {
                    return Ok(None);
                }
                let strength = point.strength()?;
                Ok(Some(Network {
                    strength,
                    security: Security::of(point.flags()?, point.wpa_flags()?, point.rsn_flags()?),
                    known: saved.iter().any(|(saved, _)| *saved == ssid),
                    current: path == active,
                    system: false,
                    ssid,
                    access_point: path.clone(),
                    access_points: vec![(path.clone(), strength)],
                }))
            };
            let Ok(Some(network)) = read() else {
                continue;
            };
            match networks.iter_mut().find(|seen| seen.ssid == network.ssid) {
                Some(seen) => {
                    let current = seen.current || network.current;
                    let mut access_points = std::mem::take(&mut seen.access_points);
                    access_points.extend(network.access_points.iter().cloned());
                    if network.strength > seen.strength {
                        *seen = network;
                    }
                    seen.current = current;
                    seen.access_points = access_points;
                }
                None => networks.push(network),
            }
        }
        sort_networks(&mut networks);
        Ok(networks)
    }

    pub fn join(&self, network: &Network, password: Option<&str>) -> Result<JoinOutcome> {
        if network.system {
            return Ok(JoinOutcome::Joined);
        }
        let device = self.wifi_device()?;
        let manager = self.manager()?;
        let saved = self
            .saved_wifi()?
            .into_iter()
            .find(|(ssid, _)| *ssid == network.ssid)
            .map(|(_, path)| path);
        let Some(connection) = saved else {
            let mut settings = wireless_settings(&network.ssid, false);
            settings.extend(
                security_settings(network.security, password)?
                    .map(|security| (WIRELESS_SECURITY, security)),
            );
            return self.add_and_join(settings, &device, &network.access_point);
        };
        if let Some(password) = password.filter(|password| !password.is_empty()) {
            self.replace_password(&connection, password)?;
        }
        let activate = || {
            manager
                .activate_connection(&connection, &device, &network.access_point)
                .map_err(refused)
        };
        let active = match activate() {
            Err(error) => match self.release_stale_interface(&connection) {
                Ok(true) => activate()?,
                _ => return Err(error),
            },
            Ok(active) => active,
        };
        self.wait_for_activation(&active)
    }

    pub fn join_hidden(
        &self,
        ssid: &[u8],
        security: Security,
        password: Option<&str>,
    ) -> Result<JoinOutcome> {
        let mut settings = wireless_settings(ssid, true);
        settings.extend(
            security_settings(security, password)?.map(|security| (WIRELESS_SECURITY, security)),
        );
        let device = self.wifi_device()?;
        self.add_and_join(
            settings,
            &device,
            &ObjectPath::from_static_str_unchecked(ROOT),
        )
    }

    pub fn join_enterprise(
        &self,
        ssid: &[u8],
        hidden: bool,
        login: &Enterprise,
    ) -> Result<JoinOutcome> {
        if !login.is_complete() {
            return Err(Error::LoginRequired);
        }
        let mut settings = wireless_settings(ssid, hidden);
        settings.insert(
            WIRELESS_SECURITY,
            HashMap::from([("key-mgmt", Value::from("wpa-eap"))]),
        );
        settings.insert(
            enterprise::ENTERPRISE,
            login.settings().into_iter().collect(),
        );
        let device = self.wifi_device()?;
        self.add_and_join(
            settings,
            &device,
            &ObjectPath::from_static_str_unchecked(ROOT),
        )
    }

    fn add_and_join(
        &self,
        settings: NewConnection,
        device: &ObjectPath<'_>,
        specific_object: &ObjectPath<'_>,
    ) -> Result<JoinOutcome> {
        let (connection, active) = self
            .manager()?
            .add_and_activate_connection(settings, device, specific_object)
            .map_err(refused)?;
        let outcome = self.wait_for_activation(&active)?;
        if outcome != JoinOutcome::Joined {
            self.settings_connection(&connection)?.delete()?;
        }
        Ok(outcome)
    }

    pub fn forget(&self, ssid: &[u8]) -> Result<()> {
        for (saved, connection) in self.saved_wifi()? {
            if saved == ssid {
                self.settings_connection(&connection)?.delete()?;
            }
        }
        Ok(())
    }

    fn interfaces(&self) -> Result<Vec<String>> {
        let mut names = Vec::new();
        for path in self.manager()?.get_devices()? {
            names.push(
                DeviceProxyBlocking::builder(&self.bus)
                    .path(path)?
                    .build()?
                    .interface()?,
            );
        }
        Ok(names)
    }

    fn release_stale_interface(&self, connection: &OwnedObjectPath) -> Result<bool> {
        let proxy = self.settings_connection(connection)?;
        let mut settings: ConnectionSettings = proxy.get_settings()?;
        let Some(section) = settings.get_mut(CONNECTION) else {
            return Ok(false);
        };
        let bound = connections::text(section, INTERFACE_NAME).unwrap_or_default();
        if bound.is_empty() || self.interfaces()?.contains(&bound) {
            return Ok(false);
        }
        section.remove(INTERFACE_NAME);
        proxy.update(settings)?;
        Ok(true)
    }

    fn replace_password(&self, connection: &OwnedObjectPath, password: &str) -> Result<()> {
        let proxy = self.settings_connection(connection)?;
        let mut settings: ConnectionSettings = proxy.get_settings()?;
        let Some(security) = settings.get_mut(WIRELESS_SECURITY) else {
            return Ok(());
        };
        let key = match connections::text(security, "key-mgmt").as_deref() {
            Some("wpa-psk" | "sae") => "psk",
            Some("none") => "wep-key0",
            _ => return Ok(()),
        };
        security.insert(key.to_owned(), OwnedValue::try_from(Value::from(password))?);
        Ok(proxy.update(settings)?)
    }

    fn wait_for_activation(&self, path: &OwnedObjectPath) -> Result<JoinOutcome> {
        let active = ActiveConnectionProxyBlocking::builder(&self.bus)
            .path(path.clone())?
            .build()?;
        let changes = active.receive_activation_state_changed()?;
        let outcome = |state: u32, reason: u32| match state {
            ACTIVE_STATE_ACTIVATED => Some(JoinOutcome::Joined),
            ACTIVE_STATE_DEACTIVATED => Some(match reason {
                ACTIVE_REASON_NO_SECRETS | ACTIVE_REASON_LOGIN_FAILED => {
                    bande_log::fault::count("wifi-wrong-password");
                    JoinOutcome::WrongPassword
                }
                reason => JoinOutcome::Failed { reason },
            }),
            _ => None,
        };
        if let Some(done) = outcome(active.state()?, 0) {
            return Ok(done);
        }
        for change in changes {
            let args = change.args()?;
            if let Some(done) = outcome(args.state, args.reason) {
                return Ok(done);
            }
        }
        Err(Error::Bus(zbus::Error::Failure(
            "NetworkManager left the bus during activation".to_owned(),
        )))
    }
}
