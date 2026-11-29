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
const ADAPTER: &str = "/org/bluez/hci0";
const HEADSET: &str = "/org/bluez/hci0/dev_00_11_22_33_44_55";
const MOUSE: &str = "/org/bluez/hci0/dev_66_77_88_99_AA_BB";

type Interfaces = HashMap<String, HashMap<String, OwnedValue>>;

#[derive(Clone, Default)]
struct Connected(Arc<AtomicBool>);

struct Objects(Connected);

struct Adapter;

struct Headset(Connected);

fn value(value: impl Into<Value<'static>>) -> OwnedValue {
    value.into().try_into().unwrap()
}

fn properties(entries: Vec<(&str, OwnedValue)>) -> HashMap<String, OwnedValue> {
    entries
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect()
}

fn device(address: &str, alias: &str, icon: &str, paired: bool, connected: bool) -> Interfaces {
    HashMap::from([(
        "org.bluez.Device1".to_owned(),
        properties(vec![
            ("Address", value(address.to_owned())),
            ("Alias", value(alias.to_owned())),
            ("Icon", value(icon.to_owned())),
            ("Paired", value(paired)),
            ("Connected", value(connected)),
        ]),
    )])
}

#[zbus::interface(name = "org.freedesktop.DBus.ObjectManager")]
impl Objects {
    fn get_managed_objects(&self) -> HashMap<OwnedObjectPath, Interfaces> {
        let path =
            |path: &'static str| OwnedObjectPath::from(ObjectPath::from_static_str(path).unwrap());
        HashMap::from([
            (
                path(ADAPTER),
                HashMap::from([(
                    "org.bluez.Adapter1".to_owned(),
                    properties(vec![("Powered", value(true))]),
                )]),
            ),
            (
                path(HEADSET),
                device(
                    "00:11:22:33:44:55",
                    "Headset",
                    "audio-headset",
                    true,
                    self.0.0.load(Ordering::Relaxed),
                ),
            ),
            (
                path(MOUSE),
                device("66:77:88:99:AA:BB", "Mouse", "input-mouse", false, false),
            ),
        ])
    }
}

#[zbus::interface(name = "org.bluez.Adapter1")]
impl Adapter {
    fn start_discovery(&self) {}

    fn stop_discovery(&self) {}
}

#[zbus::interface(name = "org.bluez.Device1")]
impl Headset {
    fn connect(&self) {
        self.0.0.store(true, Ordering::Relaxed);
    }

    fn disconnect(&self) {
        self.0.0.store(false, Ordering::Relaxed);
    }
}

fn serve(connection: &Connection) -> Connected {
    let connected = Connected::default();
    let objects = connection.object_server();
    objects.at("/", Objects(connected.clone())).unwrap();
    objects.at(ADAPTER, Adapter).unwrap();
    objects.at(HEADSET, Headset(connected.clone())).unwrap();
    connection.request_name("org.bluez").unwrap();
    connected
}

#[test]
fn the_owner_stands_what_every_owner_must_and_connects_only_a_paired_device() {
    let system = SessionBus::start().unwrap();
    // SAFETY: this binary's only test sets this before it starts a thread or a program that reads
    // the environment.
    unsafe { std::env::set_var("DBUS_SYSTEM_BUS_ADDRESS", system.address()) };
    let bluez = system.connect().unwrap();
    let connected = serve(&bluez);
    let owned = Owned::start(PROGRAM);
    let run = |words: &[&str]| {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
    };
    let sound = run(&["devices", "find", "--kind", "sound"]).unwrap();
    assert!(
        sound.contains("Headset") && !sound.contains("Mouse"),
        "{sound}"
    );
    let nearby = run(&["devices", "find", "--nearby", "yes"]).unwrap();
    assert!(
        nearby.contains("Headset") && nearby.contains("Mouse"),
        "{nearby}"
    );
    let client = owned.client();
    let reference = |name: &str| {
        let arguments = owned.arguments("devices.find", &[name]);
        let found = client
            .find(owned.name(), "devices.find", &arguments, "", 1)
            .unwrap();
        String::try_from(found.things[0]["reference"].clone()).unwrap()
    };
    let (mouse, headset) = (reference("mouse"), reference("headset"));
    let refused = client.prepare(
        owned.name(),
        "devices.connect",
        &owned.arguments("devices.connect", &[&mouse]),
    );
    assert!(refused.is_err(), "an unpaired device is not connected");
    drop(owned);

    stands(
        Path::new(PROGRAM),
        |_| {
            let connected = connected.clone();
            move || connected.0.load(Ordering::Relaxed).to_string()
        },
        &Change {
            find: "devices.find",
            intent: "devices.connect",
            words: &[headset.as_str()],
        },
    );
}
