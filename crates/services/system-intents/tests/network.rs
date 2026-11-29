#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bande_test_bus::SessionBus;
use bande_test_intents::{Change, Owned, stands};
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");
const SERVICE: &str = "org.freedesktop.NetworkManager";
const MANAGER: &str = "/org/freedesktop/NetworkManager";
const SETTINGS: &str = "/org/freedesktop/NetworkManager/Settings";
const OFFICE: &str = "/org/freedesktop/NetworkManager/Settings/1";
const ACTIVE: &str = "/org/freedesktop/NetworkManager/ActiveConnection/1";
const DEVICE: &str = "/org/freedesktop/NetworkManager/Devices/1";
const CAFE: &str = "/org/freedesktop/NetworkManager/AccessPoint/1";
const UUID: &str = "5f3a1c2e-8d4b-4e6f-9a7c-0b1d2e3f4a5b";
const ROOT: &str = "/";

#[derive(Clone, Default)]
struct Up(Arc<AtomicBool>);

struct Manager(Up);

struct Settings;

struct Office;

struct Active;

struct Device;

struct Wireless;

struct AccessPoint;

#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.NetworkManager.Settings")]
enum SettingsError {
    #[zbus(error)]
    ZBus(zbus::Error),
    InvalidConnection(String),
}

fn path(path: &'static str) -> OwnedObjectPath {
    ObjectPath::from_static_str(path).unwrap().into()
}

fn value(value: impl Into<Value<'static>>) -> OwnedValue {
    value.into().try_into().unwrap()
}

#[zbus::interface(name = "org.freedesktop.NetworkManager")]
impl Manager {
    fn get_devices(&self) -> Vec<OwnedObjectPath> {
        vec![path(DEVICE)]
    }

    fn activate_connection(
        &self,
        connection: OwnedObjectPath,
        _device: OwnedObjectPath,
        _specific_object: OwnedObjectPath,
    ) -> OwnedObjectPath {
        assert_eq!(connection.as_str(), OFFICE);
        self.0.0.store(true, Ordering::Relaxed);
        path(ACTIVE)
    }

    fn deactivate_connection(&self, active: OwnedObjectPath) {
        assert_eq!(active.as_str(), ACTIVE);
        self.0.0.store(false, Ordering::Relaxed);
    }

    #[zbus(property)]
    fn active_connections(&self) -> Vec<OwnedObjectPath> {
        match self.0.0.load(Ordering::Relaxed) {
            true => vec![path(ACTIVE)],
            false => Vec::new(),
        }
    }

    #[zbus(property)]
    fn primary_connection(&self) -> OwnedObjectPath {
        match self.0.0.load(Ordering::Relaxed) {
            true => path(ACTIVE),
            false => path(ROOT),
        }
    }

    #[zbus(property)]
    fn connectivity(&self) -> u32 {
        4
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings")]
impl Settings {
    fn list_connections(&self) -> Vec<OwnedObjectPath> {
        vec![path(OFFICE)]
    }

    fn get_connection_by_uuid(&self, uuid: &str) -> Result<OwnedObjectPath, SettingsError> {
        match uuid == UUID {
            true => Ok(path(OFFICE)),
            false => Err(SettingsError::InvalidConnection(uuid.to_owned())),
        }
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Settings.Connection")]
impl Office {
    fn get_settings(&self) -> HashMap<String, HashMap<String, OwnedValue>> {
        let section = |entries: Vec<(&str, OwnedValue)>| {
            entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect()
        };
        HashMap::from([
            (
                "connection".to_owned(),
                section(vec![
                    ("id", value("Office")),
                    ("uuid", value(UUID)),
                    ("type", value("802-11-wireless")),
                ]),
            ),
            (
                "802-11-wireless".to_owned(),
                section(vec![("ssid", value(b"Office".to_vec()))]),
            ),
            (
                "802-11-wireless-security".to_owned(),
                section(vec![("key-mgmt", value("sae"))]),
            ),
        ])
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Connection.Active")]
impl Active {
    #[zbus(property)]
    fn connection(&self) -> OwnedObjectPath {
        path(OFFICE)
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        2
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device")]
impl Device {
    #[zbus(property)]
    fn device_type(&self) -> u32 {
        2
    }

    #[zbus(property)]
    fn state(&self) -> u32 {
        30
    }

    #[zbus(property)]
    fn interface(&self) -> String {
        "wlan0".to_owned()
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.Device.Wireless")]
impl Wireless {
    fn get_all_access_points(&self) -> Vec<OwnedObjectPath> {
        vec![path(CAFE)]
    }

    #[zbus(property)]
    fn active_access_point(&self) -> OwnedObjectPath {
        path(ROOT)
    }
}

#[zbus::interface(name = "org.freedesktop.NetworkManager.AccessPoint")]
impl AccessPoint {
    #[zbus(property)]
    fn ssid(&self) -> Vec<u8> {
        "Café".as_bytes().to_vec()
    }

    #[zbus(property)]
    fn strength(&self) -> u8 {
        70
    }

    #[zbus(property)]
    fn flags(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn wpa_flags(&self) -> u32 {
        0
    }

    #[zbus(property)]
    fn rsn_flags(&self) -> u32 {
        0
    }
}

fn serve(connection: &Connection) -> Up {
    let up = Up::default();
    let objects = connection.object_server();
    objects.at(MANAGER, Manager(up.clone())).unwrap();
    objects.at(SETTINGS, Settings).unwrap();
    objects.at(OFFICE, Office).unwrap();
    objects.at(ACTIVE, Active).unwrap();
    objects.at(DEVICE, Device).unwrap();
    objects.at(DEVICE, Wireless).unwrap();
    objects.at(CAFE, AccessPoint).unwrap();
    connection.request_name(SERVICE).unwrap();
    up
}

#[test]
fn the_owner_stands_what_every_owner_must_and_tells_saved_from_nearby() {
    let system = SessionBus::start().unwrap();
    // SAFETY: this binary's only test sets this before it starts a thread or a program that reads
    // the environment.
    unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", system.address()) };
    let network_manager = system.connect().unwrap();
    let up = serve(&network_manager);
    let owned = Owned::start(PROGRAM);
    let find = |known: &str| {
        let words = ["network", "find", "--known", known].map(str::to_owned);
        bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words).unwrap()
    };
    let (saved, nearby) = (find("yes"), find("no"));
    assert!(
        saved.contains("Office") && !saved.contains("Café"),
        "{saved}"
    );
    assert!(
        nearby.contains("Café") && !nearby.contains("Office"),
        "{nearby}"
    );
    drop(owned);

    let reference = format!("network.connection:{UUID}");
    stands(
        Path::new(PROGRAM),
        |_| {
            let up = up.clone();
            move || up.0.load(Ordering::Relaxed).to_string()
        },
        &Change {
            find: "network.find",
            intent: "network.connect",
            words: &[&reference],
        },
    );
}
