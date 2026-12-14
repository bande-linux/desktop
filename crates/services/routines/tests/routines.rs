#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bande_intents::{Client, Dict, Owner, Refusal};
use bande_notes::owner::{Desk, Errand};
use bande_test_bus::SessionBus;
use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedValue, Value};

const ROUTINES: &str = env!("CARGO_BIN_EXE_bande-routines");
const NOTES: &str = "org.bande.Notes";
const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const REQUEST: &str = "org.freedesktop.portal.Request";
const STARTED: Duration = Duration::from_secs(90);

struct WithoutWindow;

impl Desk for WithoutWindow {
    fn with_window(&self, _: Errand) -> Result<bool, Refusal> {
        Ok(false)
    }

    fn show(&self, _: &str) -> Result<(), Refusal> {
        Ok(())
    }
}

struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The portal as a stub: makes one session and writes down what the service asked to bind.
#[derive(Default)]
struct Portal {
    bound: Mutex<Vec<String>>,
    made: AtomicUsize,
}

fn session_of(made: usize) -> ObjectPath<'static> {
    ObjectPath::try_from(format!(
        "/org/freedesktop/portal/desktop/session/test/{made}"
    ))
    .unwrap()
}

#[zbus::interface(name = "org.freedesktop.portal.GlobalShortcuts")]
impl Portal {
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<ObjectPath<'static>> {
        let made = self.made.fetch_add(1, Ordering::SeqCst);
        let handle = ObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/request/test/{made}"
        ))
        .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        let session = session_of(made);
        let mut results = HashMap::new();
        let handle_value = OwnedValue::try_from(Value::ObjectPath(session.clone()))
            .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        results.insert("session_handle".to_owned(), handle_value);
        connection
            .emit_signal(
                None::<&str>,
                handle.as_ref(),
                REQUEST,
                "Response",
                &(0u32, results),
            )
            .await
            .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        let _ = options;
        Ok(handle)
    }

    async fn bind_shortcuts(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        session: ObjectPath<'_>,
        shortcuts: Vec<(String, HashMap<String, OwnedValue>)>,
        parent_window: String,
        options: HashMap<String, OwnedValue>,
    ) -> zbus::fdo::Result<ObjectPath<'static>> {
        for (id, _) in shortcuts {
            self.bound.lock().unwrap().push(id);
        }
        let made = self.made.fetch_add(1, Ordering::SeqCst);
        let _ = (session, parent_window, options);
        let handle = ObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/request/test/{made}"
        ))
        .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        connection
            .emit_signal(
                None::<&str>,
                handle.as_ref(),
                REQUEST,
                "Response",
                &(0u32, HashMap::<String, OwnedValue>::new()),
            )
            .await
            .map_err(|error| zbus::fdo::Error::Failed(error.to_string()))?;
        Ok(handle)
    }

    #[zbus(property)]
    fn version(&self) -> u32 {
        1
    }
}

fn serve(bus: &SessionBus, owner: Owner, manifests: &Path) -> Connection {
    owner.write_manifest(manifests).unwrap();
    let connection = bus.connect().unwrap();
    let name = owner.bus();
    std::mem::forget(owner.serve(&connection).unwrap());
    connection.request_name(name).unwrap();
    connection
}

/// What the stub portal has been asked to bind.
fn bound(portal: &Connection) -> Vec<String> {
    portal
        .object_server()
        .interface::<_, Portal>("/org/freedesktop/portal/desktop")
        .unwrap()
        .get()
        .bound
        .lock()
        .unwrap()
        .clone()
}

fn wait_for(connection: &Connection, name: &str) {
    let bus = zbus::blocking::fdo::DBusProxy::new(connection).unwrap();
    let until = Instant::now() + STARTED;
    while !bus.name_has_owner(name.try_into().unwrap()).unwrap() {
        assert!(Instant::now() < until, "{name} starts");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn argument<T: Into<Value<'static>>>(dict: &mut Dict, name: &str, value: T) {
    dict.insert(name.to_owned(), OwnedValue::try_from(value.into()).unwrap());
}

/// The `text` a `find` gives as one string.
fn recorded(client: &Client, bus: &str, intent: &str, text: &str) -> Vec<String> {
    let mut arguments = Dict::new();
    argument(&mut arguments, "text", text.to_owned());
    let found = client.find(bus, intent, &arguments, "", 10).unwrap();
    found
        .things
        .iter()
        .map(|thing| {
            <&str>::try_from(&*thing["title"])
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// Polls until `ask` holds, or says it does not.
fn until(what: &str, ask: impl Fn() -> bool) {
    let end = Instant::now() + STARTED;
    while !ask() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(ask(), "{what}");
}

fn token_of(performed: &bande_intents::Performed) -> String {
    let things = performed.things();
    let reference = <&str>::try_from(&*things[0]["reference"]).unwrap();
    reference.rsplit(':').next().unwrap().to_owned()
}

fn made(client: &Client, name: &str, title: &str, at: Option<String>) -> String {
    let mut arguments = Dict::new();
    argument(&mut arguments, "name", name.to_owned());
    if let Some(at) = at {
        argument(&mut arguments, "at", at);
    }
    argument(&mut arguments, "steps", vec!["notes.create".to_owned()]);
    argument(
        &mut arguments,
        "arguments",
        vec![format!("{{\"title\":\"{title}\"}}")],
    );
    let planned = client
        .prepare("org.bande.Routines", "routines.create", &arguments)
        .unwrap();
    token_of(&client.perform(planned).unwrap())
}

#[test]
fn a_routine_makes_a_note_when_its_second_arrives_and_runs_when_its_key_is_pressed() {
    let home = tempfile::tempdir().unwrap();
    let at = |path: &str| home.path().join(path);
    for folder in [
        "data",
        "state",
        "cache",
        "config",
        "manifests",
        "state/bande",
    ] {
        fs::create_dir_all(at(folder)).unwrap();
    }
    // SAFETY: this is the only test in this program and nothing else runs yet, so no other
    // thread reads the environment while it is set.
    unsafe {
        std::env::set_var("HOME", home.path());
        std::env::set_var("XDG_DATA_HOME", at("data"));
        std::env::set_var("XDG_STATE_HOME", at("state"));
        std::env::set_var("XDG_CACHE_HOME", at("cache"));
        std::env::set_var("XDG_CONFIG_HOME", at("config"));
    }
    let bus = SessionBus::start().unwrap();
    let notes = Owner::new(NOTES, "/usr/bin/bande-notes")
        .with(bande_notes::owner::domain(Arc::new(WithoutWindow)));
    let _notes = serve(&bus, notes, &at("manifests"));
    let person = bus.connect().unwrap();
    let client = Client::new(&person);

    let portal = bus.connect().unwrap();
    portal
        .object_server()
        .at(
            ObjectPath::from_static_str_unchecked("/org/freedesktop/portal/desktop"),
            Portal {
                bound: Mutex::new(Vec::new()),
                made: AtomicUsize::new(0),
            },
        )
        .unwrap();
    portal.request_name(DESKTOP).unwrap();

    let _service = Ended(
        Command::new(ROUTINES)
            .env("DBUS_SESSION_BUS_ADDRESS", bus.address())
            .env("BANDE_INTENTS", at("manifests"))
            .spawn()
            .unwrap(),
    );
    wait_for(&portal, "org.bande.Routines");

    let second_later = jiff::Timestamp::now()
        .checked_add(jiff::SignedDuration::from_secs(2))
        .unwrap();
    let fires = second_later
        .to_zoned(jiff::tz::TimeZone::system())
        .to_string();
    made(&client, "New note on time", "By its second", Some(fires));
    until("the routine made a note when its second arrived", || {
        recorded(&client, NOTES, "notes.find", "By its second").len() == 1
    });

    let token = made(&client, "New note by the key", "By its key", None);
    fs::write(
        at("state/bande/global-shortcuts"),
        format!("org.bande.Routines\t{token}\tLOGO+B\tNew note by the key\n"),
    )
    .unwrap();
    until("the service bound the key's routine", || {
        bound(&portal).iter().any(|bound| bound == &token)
    });
    let session = ObjectPath::try_from("/org/freedesktop/portal/desktop/session/test/0").unwrap();
    portal
        .emit_signal(
            None::<&str>,
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.GlobalShortcuts",
            "Activated",
            &(
                session,
                token.as_str(),
                0u64,
                HashMap::<String, OwnedValue>::new(),
            ),
        )
        .unwrap();
    until("the routine made a note when its key was pressed", || {
        recorded(&client, NOTES, "notes.find", "By its key").len() == 1
    });
}
