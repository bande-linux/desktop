#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bande_compositor::Compositor;
use bande_intents::{
    Client, Describe, Dict, Domain, Done, Effect, Job, Limits, Name, Owner, Perform, Plan, Reason,
    Ref, Refusal, Row, RowKind, Store, Thing, Wanted,
};
use bande_l10n::text;
use bande_test_bus::SessionBus;
use bande_test_bus::atspi::{FakeRegistry, accessible, find_named};
use bande_test_wayland::keys::{KEY_SPACE, KEY_TAB};
use bande_test_wayland::{Frames, chord, headless};
use zbus::blocking::Connection;
use zbus::zvariant::{OwnedValue, Value};

const BUS: &str = "org.bande.Test.Disks";
const PROGRAM: &str = "/usr/bin/bande-test-disks";
const AUTHORITY: &str = "org.bande.Test.Authority";
const DISPLAY: &str = "wayland-approval";
const PATIENCE: Duration = Duration::from_secs(60);
const SIZE: usize = 64 * 1024;

#[derive(Thing)]
#[thing(id = "disks.disk", title = text!("Disk"))]
struct Disk {
    reference: Ref<Self>,
    title: Name,
}

#[derive(bande_intents::Intent)]
#[intent(id = "disks.erase", title = text!("Erase Disk"), effects = [Critical])]
struct Erase {
    disk: Ref<Disk>,
}

struct Disks {
    folder: PathBuf,
    authority: Connection,
}

type Identity = (u64, u64, u64);

fn identity(metadata: &fs::Metadata) -> Identity {
    (metadata.dev(), metadata.ino(), metadata.len())
}

impl Store for Disks {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        Ok(reference.to_owned())
    }
}

impl Describe<Disk> for Disks {
    fn describe(&self, disk: &Ref<Disk>, _: &Wanted, _: &Limits) -> Result<Disk, Refusal> {
        Ok(Disk {
            reference: disk.clone(),
            title: Name::new(disk.token()),
        })
    }
}

impl Perform<Disks> for Erase {
    type Prepared = (PathBuf, Identity);
    type Output = ();

    fn prepare(self, disks: &Disks, _: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let path = disks.folder.join(self.disk.token());
        let metadata = fs::metadata(&path).map_err(|_| Refusal::not_found("no such disk"))?;
        Ok(Plan {
            effects: vec![Effect::Critical],
            summary: format!("Erase “{}”", self.disk.token()),
            rows: vec![
                Row::new(RowKind::Thing, "Disk", self.disk.token()),
                Row::new(RowKind::Size, "Size", format!("{} bytes", metadata.len())),
                Row::new(RowKind::Loss, "Everything on it", "is erased"),
            ],
            references: vec![self.disk.to_string()],
            prepared: (path, identity(&metadata)),
        })
    }

    fn perform(
        (path, frozen): Self::Prepared,
        disks: &Disks,
        job: &Job,
    ) -> Result<Done<()>, Refusal> {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        let now = file
            .metadata()
            .map_err(|error| Refusal::failed(error.to_string()))?;
        if identity(&now) != frozen {
            return Err(Refusal::conflict("another disk is there now"));
        }
        disks
            .authority
            .call_method(
                Some(AUTHORITY),
                "/",
                Some(AUTHORITY),
                "Check",
                &(job.interactive(),),
            )
            .map_err(|_| Refusal::new(Reason::Declined, "the system said no"))?;
        file.set_len(0)
            .and_then(|()| file.set_len(SIZE as u64))
            .map_err(|error| Refusal::failed(error.to_string()))?;
        Ok(Done::new(()))
    }
}

struct Authority {
    asked: Arc<Mutex<Vec<bool>>>,
    verdicts: Mutex<Receiver<bool>>,
}

#[zbus::interface(name = "org.bande.Test.Authority")]
impl Authority {
    fn check(&self, interactive: bool) -> zbus::fdo::Result<()> {
        self.asked.lock().unwrap().push(interactive);
        match self.verdicts.lock().unwrap().recv() {
            Ok(true) => Ok(()),
            _ => Err(zbus::fdo::Error::AuthFailed("Not authorized".to_owned())),
        }
    }
}

struct Scene {
    server: Compositor,
    frames: Frames,
    listener: UnixListener,
    started: Instant,
}

impl Scene {
    fn turn(&mut self) {
        while let Ok((stream, _)) = self.listener.accept() {
            self.server
                .insert_program_client(stream, PathBuf::from(PROGRAM))
                .unwrap();
        }
        self.server.keep_session_clients_running();
        self.server.watchdog_tick(self.started.elapsed());
        let mut first = true;
        self.frames
            .run_until(&mut self.server, || !std::mem::take(&mut first));
    }

    fn wait(&mut self, what: &str, mut done: impl FnMut(&Compositor) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !done(&self.server) {
            assert!(Instant::now() < deadline, "waited in vain: {what}");
            self.turn();
        }
    }

    fn pass(&mut self, time: Duration) {
        let until = Instant::now() + time;
        while Instant::now() < until {
            self.turn();
        }
    }

    fn asked(&mut self) {
        self.wait("the prompt asks", Compositor::is_asking);
        self.pass(Duration::from_millis(1500));
    }

    fn allow(&mut self) {
        chord(&mut self.server, &[KEY_TAB]);
        chord(&mut self.server, &[KEY_TAB]);
        chord(&mut self.server, &[KEY_SPACE]);
        self.pass(Duration::from_millis(500));
        assert!(
            self.server.is_asking(),
            "Allow typed in a hurry is no Allow"
        );
        self.pass(Duration::from_millis(1100));
        chord(&mut self.server, &[KEY_SPACE]);
    }
}

fn erase(disk: &str) -> JoinHandle<Result<(), Refusal>> {
    let arguments = Dict::from([(
        "disk".to_owned(),
        OwnedValue::try_from(Value::from(format!("disks.disk:{disk}"))).unwrap(),
    )]);
    thread::spawn(move || {
        let connection = Connection::session().unwrap();
        let client = Client::new(&connection);
        let prepared = client.prepare(BUS, "disks.erase", &arguments)?;
        client.perform(prepared).map(drop)
    })
}

fn ended(scene: &mut Scene, plan: JoinHandle<Result<(), Refusal>>) -> Result<(), Refusal> {
    scene.wait("the plan ends", |_| plan.is_finished());
    plan.join().unwrap()
}

fn untouched(folder: &Path, disk: &str) -> bool {
    fs::read(folder.join(disk)).unwrap() == vec![0xaa; SIZE]
}

fn press_through_accessibility(registry: &FakeRegistry, atspi: &Connection) {
    let deadline = Instant::now() + PATIENCE;
    let allow = loop {
        assert!(Instant::now() < deadline, "no Allow over AT-SPI");
        let Some(root) = registry.embedded_root(Duration::from_secs(1)) else {
            continue;
        };
        if let Some(allow) = find_named(atspi, &root, "Allow") {
            break allow;
        }
    };
    let action = accessible(atspi, &allow, "org.a11y.atspi.Action").unwrap();
    let _: zbus::Result<bool> = action.call("DoAction", &(0i32,));
    let component = accessible(atspi, &allow, "org.a11y.atspi.Component").unwrap();
    let _: zbus::Result<bool> = component.call("GrabFocus", &());
}

#[test]
fn one_allow_erases_a_disk_and_nothing_else_can_give_it() {
    let bus = SessionBus::start().expect("private bus");
    let runtime = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    // SAFETY: this binary's only test sets these before it starts any thread, the owner or the
    // prompt, so nothing reads the environment yet.
    unsafe {
        std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus.address());
        std::env::set_var("AT_SPI_BUS_ADDRESS", bus.address());
        std::env::set_var("XDG_RUNTIME_DIR", runtime.path());
        std::env::set_var("XDG_STATE_HOME", state.path());
        std::env::set_var("WAYLAND_DISPLAY", DISPLAY);
    }
    let registry = FakeRegistry::start(&bus).expect("AT-SPI registry");
    let atspi = bus.connect().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let (verdict, verdicts): (Sender<bool>, _) = mpsc::channel();
    let _authority = zbus::blocking::connection::Builder::address(bus.address())
        .unwrap()
        .name(AUTHORITY)
        .unwrap()
        .serve_at(
            "/",
            Authority {
                asked: Arc::clone(&asked),
                verdicts: Mutex::new(verdicts),
            },
        )
        .unwrap()
        .build()
        .unwrap();

    let disks = tempfile::tempdir().unwrap();
    for disk in ["a", "b", "c", "d", "e"] {
        fs::write(disks.path().join(disk), vec![0xaa; SIZE]).unwrap();
    }
    let folder = disks.path().to_path_buf();
    let manifests = tempfile::tempdir().unwrap();
    let owner = Owner::new(BUS, PROGRAM).with(
        Domain::new(move |_| {
            Ok(Disks {
                folder: folder.clone(),
                authority: Connection::session()
                    .map_err(|error| Refusal::failed(error.to_string()))?,
            })
        })
        .thing::<Disk>()
        .perform::<Erase>(),
    );
    owner.write_manifest(manifests.path()).unwrap();
    let serving = Connection::session().unwrap();
    let served = owner.serve(&serving).unwrap();
    serving.request_name(BUS).unwrap();

    let mut server = headless(900, 700);
    server.set_approval_prompt(Path::new(env!("CARGO_BIN_EXE_bande-approval")));
    server.set_intent_manifests(manifests.path().to_path_buf());
    let listener = UnixListener::bind(runtime.path().join(DISPLAY)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut scene = Scene {
        server,
        frames: Frames::start(),
        listener,
        started: Instant::now(),
    };

    let plan = erase("a");
    scene.asked();
    let pressing = thread::spawn(move || {
        press_through_accessibility(&registry, &atspi);
        registry
    });
    while !pressing.is_finished() {
        scene.turn();
    }
    let _registry = pressing.join().unwrap();
    chord(&mut scene.server, &[KEY_SPACE]);
    scene.pass(Duration::from_millis(500));
    assert!(
        scene.server.is_asking(),
        "no accessibility client can press Allow"
    );
    assert!(untouched(disks.path(), "a"));
    verdict.send(true).unwrap();
    scene.allow();
    ended(&mut scene, plan).expect("one Allow erases the disk");
    assert!(!untouched(disks.path(), "a"));
    assert_eq!(
        *asked.lock().unwrap(),
        [true],
        "the system may ask its own question"
    );

    let plan = erase("b");
    scene.asked();
    fs::rename(disks.path().join("c"), disks.path().join("b")).unwrap();
    scene.allow();
    let swapped = ended(&mut scene, plan).unwrap_err();
    assert_eq!(swapped.reason, Reason::Conflict);
    assert!(untouched(disks.path(), "b"));

    let first = erase("d");
    let second = erase("e");
    scene.asked();
    scene.allow();
    scene.wait("the system asks", |_| asked.lock().unwrap().len() == 2);
    scene.pass(Duration::from_secs(2));
    assert!(
        !scene.server.is_asking(),
        "a second critical plan waits while the system asks about the first"
    );
    verdict.send(false).unwrap();
    scene.asked();
    let prompt = scene.server.approval_prompt_pid().expect("a prompt");
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(prompt).unwrap()).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    let mut endings: Vec<String> = [ended(&mut scene, first), ended(&mut scene, second)]
        .into_iter()
        .map(|ending| {
            let refusal = ending.unwrap_err();
            assert_eq!(refusal.reason, Reason::Declined);
            refusal.message
        })
        .collect();
    endings.sort();
    assert_eq!(
        endings,
        [
            "The question closed without an answer",
            "the system said no"
        ],
        "a No at the system and a prompt killed while it waits both end the plan undone"
    );
    assert!(untouched(disks.path(), "d") && untouched(disks.path(), "e"));
    drop(scene);
    served.finish();
}
