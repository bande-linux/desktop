use zbus::zvariant::{ObjectPath, OwnedObjectPath};

use crate::connections::text;
use crate::enterprise::ENTERPRISE;
use crate::handover::ETHERNET;
use crate::hotspot::ACCESS_POINT_MODE;
use crate::proxy::{ActiveConnectionProxyBlocking, Ip6ConfigProxyBlocking, SettingsProxyBlocking};
use crate::wifi::{METERED, METERED_YES};
use crate::{
    ACTIVE_STATE_ACTIVATED, CONNECTION, CONNECTIVITY_PORTAL, ConnectionSettings, JoinOutcome,
    NetworkManager, ROOT, Result, Security, WIRELESS, WIRELESS_SECURITY, refused,
};

const ACTIVE_STATE_ACTIVATING: u32 = 1;
const VPN_TYPES: [&str; 2] = ["vpn", "wireguard"];
const INVALID_CONNECTION: &str = "org.freedesktop.NetworkManager.Settings.InvalidConnection";
const METERED_NO: i32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileKind {
    Wifi,
    Ethernet,
    Vpn,
    Hotspot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
}

/// A connection saved in NetworkManager.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub uuid: String,
    pub path: String,
    pub name: String,
    pub kind: ProfileKind,
    pub state: ConnectionState,
    pub ssid: Option<Vec<u8>>,
    /// `None` when NetworkManager decides by itself.
    pub metered: Option<bool>,
    /// `None` for a connection that has no security of its own, such as a VPN.
    pub security: Option<Security>,
    active: Option<OwnedObjectPath>,
}

struct Active {
    saved: OwnedObjectPath,
    path: OwnedObjectPath,
    state: u32,
}

/// The addresses a connection gave this computer, its router and its name servers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Reached {
    pub addresses: Vec<String>,
    pub router: Option<String>,
    pub dns: Vec<String>,
}

fn wifi_security(settings: &ConnectionSettings) -> Security {
    let key_management = settings
        .get(WIRELESS_SECURITY)
        .and_then(|security| text(security, "key-mgmt"));
    match key_management.as_deref() {
        None | Some("owe") => Security::Open,
        Some("none") => Security::Wep,
        Some("sae") => Security::Personal { sae_only: true },
        Some("wpa-psk") => Security::Personal { sae_only: false },
        Some(_) => Security::Enterprise,
    }
}

impl Profile {
    fn of(
        path: &OwnedObjectPath,
        settings: &ConnectionSettings,
        active: &[Active],
    ) -> Option<Self> {
        let connection = settings.get(CONNECTION)?;
        let wireless = settings.get(WIRELESS);
        let kind = match text(connection, "type")?.as_str() {
            WIRELESS => match wireless
                .and_then(|wireless| text(wireless, "mode"))
                .as_deref()
            {
                Some(ACCESS_POINT_MODE) => ProfileKind::Hotspot,
                _ => ProfileKind::Wifi,
            },
            ETHERNET => ProfileKind::Ethernet,
            kind if VPN_TYPES.contains(&kind) => ProfileKind::Vpn,
            _ => return None,
        };
        let security = match kind {
            ProfileKind::Wifi | ProfileKind::Hotspot => Some(wifi_security(settings)),
            ProfileKind::Ethernet => settings
                .contains_key(ENTERPRISE)
                .then_some(Security::Enterprise),
            ProfileKind::Vpn => None,
        };
        let in_state = |wanted: u32| {
            active
                .iter()
                .find(|active| active.saved == *path && active.state == wanted)
                .map(|active| active.path.clone())
        };
        let (active, state) = match (
            in_state(ACTIVE_STATE_ACTIVATED),
            in_state(ACTIVE_STATE_ACTIVATING),
        ) {
            (Some(active), _) => (Some(active), ConnectionState::Connected),
            (None, Some(active)) => (Some(active), ConnectionState::Connecting),
            (None, None) => (None, ConnectionState::Disconnected),
        };
        let metered = connection
            .get(METERED)
            .and_then(|value| i32::try_from(value).ok());
        Some(Self {
            uuid: text(connection, "uuid")?,
            path: path.to_string(),
            name: text(connection, "id").unwrap_or_default(),
            kind,
            state,
            ssid: wireless
                .and_then(|wireless| wireless.get("ssid"))
                .and_then(|ssid| Vec::<u8>::try_from(ssid.try_clone().ok()?).ok()),
            metered: match metered {
                Some(METERED_YES) => Some(true),
                Some(METERED_NO) => Some(false),
                _ => None,
            },
            security,
            active,
        })
    }
}

impl NetworkManager {
    fn active_connections(&self) -> Result<Vec<Active>> {
        let mut active = Vec::new();
        for path in self.manager()?.active_connections()? {
            let proxy = ActiveConnectionProxyBlocking::builder(&self.bus)
                .path(path.clone())?
                .build()?;
            match (proxy.connection(), proxy.state()) {
                (Ok(saved), Ok(state)) => active.push(Active { saved, path, state }),
                (Err(error), _) | (_, Err(error)) => {
                    tracing::debug!("{path} ended while it was read: {error}");
                }
            }
        }
        Ok(active)
    }

    /// The Wi-Fi, wired, VPN and hotspot connections NetworkManager has saved, by name.
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        let active = self.active_connections()?;
        let mut profiles = Vec::new();
        for path in SettingsProxyBlocking::new(&self.bus)?.list_connections()? {
            let settings = match self.settings_connection(&path)?.get_settings() {
                Ok(settings) => settings,
                Err(error) => {
                    tracing::debug!("{path} went while it was read: {error}");
                    continue;
                }
            };
            profiles.extend(Profile::of(&path, &settings, &active));
        }
        profiles.sort_by_key(|profile| profile.name.to_lowercase());
        Ok(profiles)
    }

    /// The saved connection with this UUID, if there is one.
    pub fn profile(&self, uuid: &str) -> Result<Option<Profile>> {
        let path = match SettingsProxyBlocking::new(&self.bus)?.get_connection_by_uuid(uuid) {
            Ok(path) => path,
            Err(zbus::Error::MethodError(name, ..)) if name.as_str() == INVALID_CONNECTION => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let settings = self.settings_connection(&path)?.get_settings()?;
        Ok(Profile::of(&path, &settings, &self.active_connections()?))
    }

    pub fn vpns(&self) -> Result<Vec<Profile>> {
        let mut profiles = self.profiles()?;
        profiles.retain(|profile| profile.kind == ProfileKind::Vpn);
        Ok(profiles)
    }

    /// What a connection that is up gave this computer; nothing for one that is down.
    pub fn reached(&self, profile: &Profile) -> Result<Reached> {
        let Some(active) = &profile.active else {
            return Ok(Reached::default());
        };
        let active = ActiveConnectionProxyBlocking::builder(&self.bus)
            .path(active.clone())?
            .build()?;
        let ipv4 = self.addressing_at(active.ip4_config()?)?;
        let mut reached = Reached {
            addresses: ipv4.address.into_iter().collect(),
            router: ipv4.router,
            dns: ipv4.dns,
        };
        let config = active.ip6_config()?;
        if config.as_str() != ROOT {
            let ipv6 = Ip6ConfigProxyBlocking::builder(&self.bus)
                .path(config)?
                .build()?;
            reached
                .addresses
                .extend(ipv6.address_data()?.iter().filter_map(|entry| {
                    let prefix = u32::try_from(entry.get("prefix")?).ok()?;
                    Some(format!("{}/{prefix}", text(entry, "address")?))
                }));
            if reached.router.is_none() {
                reached.router = Some(ipv6.gateway()?).filter(|router| !router.is_empty());
            }
        }
        Ok(reached)
    }

    /// Whether this computer goes online through this connection.
    pub fn is_primary(&self, profile: &Profile) -> Result<bool> {
        let Some(active) = &profile.active else {
            return Ok(false);
        };
        Ok(self.manager()?.primary_connection()? == *active)
    }

    /// Whether this computer goes online through this connection, and its network wants a sign-in page first.
    pub fn needs_sign_in(&self, profile: &Profile) -> Result<bool> {
        Ok(self.is_primary(profile)? && self.manager()?.connectivity()? == CONNECTIVITY_PORTAL)
    }

    fn activate(&self, path: &str) -> Result<OwnedObjectPath> {
        let root = ObjectPath::from_static_str_unchecked(ROOT);
        self.manager()?
            .activate_connection(&ObjectPath::try_from(path)?, &root, &root)
            .map_err(refused)
    }

    /// Starts bringing up a saved connection, on a device NetworkManager chooses.
    pub fn connect(&self, path: &str) -> Result<()> {
        self.activate(path).map(drop)
    }

    /// Brings up a saved connection, and waits until it is up or has failed.
    pub fn connect_and_wait(&self, path: &str) -> Result<JoinOutcome> {
        let active = self.activate(path)?;
        self.wait_for_activation(&active)
    }

    pub fn disconnect(&self, path: &str) -> Result<()> {
        let connection = OwnedObjectPath::try_from(path.to_owned())?;
        let manager = self.manager()?;
        for active in self.active_connections()? {
            if active.saved == connection
                && matches!(
                    active.state,
                    ACTIVE_STATE_ACTIVATING | ACTIVE_STATE_ACTIVATED
                )
            {
                manager.deactivate_connection(&active.path.as_ref())?;
            }
        }
        Ok(())
    }
}
