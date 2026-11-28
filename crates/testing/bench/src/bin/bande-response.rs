use std::error::Error;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use bande_compositor::{Compositor, FrameClock, FrameScheduler, Renderer};
use bande_config::{ConfigService, ConfigStore};
use bande_test_bus::SessionBus;
use bande_test_bus::atspi::{FakeRegistry, ObjectRef, accessible};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use smithay::utils::{Clock, Monotonic, Size};
use zbus::blocking::{Connection, MessageIterator};
use zbus::{MatchRule, message};

const OUTPUT: (i32, i32) = (2560, 1440);
const REFRESH: Duration = Duration::from_nanos(1_000_000_000 / 144);
const APP_ID: &str = "org.bande.Settings";
const OPEN_WITHIN: Duration = Duration::from_secs(30);
const SETTLE: Duration = Duration::from_millis(1500);
const WATCH: Duration = Duration::from_secs(3);
const STATE_POLL: Duration = Duration::from_millis(1);
const ACTION: &str = "org.a11y.atspi.Action";
const A11Y: &str = "org.a11y.atspi";
const USAGE: &str =
    "usage: bande-response [--repeats n] <bande-settings> <bande-spell> <pane> <label>...";

struct Options {
    repeats: usize,
    settings: String,
    spell: String,
    pane: String,
    labels: Vec<String>,
}

enum Ask {
    Act(String),
}

enum Seen {
    Acted(Instant),
    Missing,
    Refused(String),
    Toggled(Instant),
    Signal(Instant, String),
}

#[derive(Default)]
struct Timing {
    frame: Option<Duration>,
    settled: Option<Duration>,
    state: Option<Duration>,
    effect: Option<(Duration, String)>,
}

fn main() -> ExitCode {
    // SAFETY: main is still single-threaded here.
    let session = match unsafe { bande_test_bus::PrivateSession::enter() } {
        Ok(session) => session,
        Err(error) => {
            eprintln!("bande-response: cannot start a private session: {error}");
            return ExitCode::FAILURE;
        }
    };
    bande_log::init("bande-response");
    let Some(bus) = session.bus() else {
        eprintln!("bande-response: needs a private session");
        return ExitCode::FAILURE;
    };
    match options().and_then(|options| run(bus, &options)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("bande-response: {error}");
            ExitCode::FAILURE
        }
    }
}

fn options() -> Result<Options, Box<dyn Error>> {
    let mut repeats = 3;
    let mut positional = Vec::new();
    let mut args = bande_test_bus::PrivateSession::arguments();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--repeats" => repeats = args.next().ok_or(USAGE)?.parse()?,
            _ => positional.push(arg),
        }
    }
    let mut positional = positional.into_iter();
    let settings = positional.next().ok_or(USAGE)?;
    let spell = positional.next().ok_or(USAGE)?;
    let pane = positional.next().ok_or(USAGE)?;
    let labels: Vec<String> = positional.collect();
    if labels.is_empty() {
        return Err(USAGE.into());
    }
    Ok(Options {
        repeats,
        settings,
        spell,
        pane,
        labels,
    })
}

fn now() -> Duration {
    Duration::from(Clock::<Monotonic>::new().now())
}

fn millis(duration: Option<Duration>) -> String {
    duration.map_or_else(
        || "-".to_owned(),
        |duration| format!("{:.0}", duration.as_secs_f64() * 1000.0),
    )
}

fn median(mut values: Vec<Duration>) -> Option<Duration> {
    values.sort();
    values.get(values.len() / 2).copied()
}

fn run(bus: &SessionBus, options: &Options) -> Result<(), Box<dyn Error>> {
    let config_path = bande_xdg::config_home()
        .ok_or("no configuration folder")?
        .join("bande/config.kdl");
    let _config = ConfigService::start(
        &bus.connect()?,
        &config_path,
        Arc::new(ConfigStore::default()),
        |_| {},
    )?;
    let mut spell = Command::new(&options.spell)
        .stdout(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start {}: {error}", options.spell))?;
    let (seen_sender, seen) = mpsc::channel();
    watch_signals(bus, seen_sender.clone())?;
    let result = measure(bus, options, &seen_sender, &seen);
    let _ = spell.kill();
    let _ = spell.wait();
    result
}

fn measure(
    bus: &SessionBus,
    options: &Options,
    seen_sender: &Sender<Seen>,
    seen: &Receiver<Seen>,
) -> Result<(), Box<dyn Error>> {
    println!(
        "| Pane | Control | New frame ms | Last change ms | Accessible state ms | Effect ms | Effect |\n| :--- | :--- | ---: | ---: | ---: | ---: | :--- |"
    );
    let mut session = Session::start()?;
    let registry = FakeRegistry::start(bus)?;
    let mut settings = session.launch(bus, &options.settings, &options.pane)?;
    let result = (|| -> Result<(), Box<dyn Error>> {
        session.wait_for_window()?;
        let asks = screen_reader(bus, &registry, seen_sender.clone())?;
        for label in &options.labels {
            let mut timings = Vec::new();
            for _ in 0..options.repeats {
                timings.push(session.toggle(label, &asks, seen)?);
            }
            report(&options.pane, label, &timings);
        }
        Ok(())
    })();
    let _ = settings.kill();
    let _ = settings.wait();
    result
}

fn report(pane: &str, label: &str, timings: &[Option<Timing>]) {
    let found: Vec<&Timing> = timings.iter().flatten().collect();
    if found.is_empty() {
        println!("| {pane} | {label} | not found | | | | |");
        return;
    }
    let pick = |value: fn(&Timing) -> Option<Duration>| {
        let values: Vec<Duration> = found.iter().filter_map(|timing| value(timing)).collect();
        median(values)
    };
    let effect = found
        .iter()
        .find_map(|timing| timing.effect.as_ref().map(|(_, name)| name.clone()))
        .unwrap_or_default();
    println!(
        "| {pane} | {label} | {} | {} | {} | {} | {effect} |",
        millis(pick(|timing| timing.frame)),
        millis(pick(|timing| timing.settled)),
        millis(pick(|timing| timing.state)),
        millis(pick(|timing| timing.effect.as_ref().map(|(at, _)| *at))),
    );
}

fn watch_signals(bus: &SessionBus, seen: Sender<Seen>) -> Result<(), Box<dyn Error>> {
    let connection = bus.connect()?;
    let rule = MatchRule::builder().msg_type(message::Type::Signal).build();
    let messages = MessageIterator::for_match_rule(rule, &connection, None)?;
    thread::spawn(move || {
        let _connection = connection;
        for message in messages.flatten() {
            let header = message.header();
            let interface = header
                .interface()
                .map(ToString::to_string)
                .unwrap_or_default();
            if interface.starts_with(A11Y) || interface == "org.freedesktop.DBus" {
                continue;
            }
            let member = header.member().map(ToString::to_string).unwrap_or_default();
            let path = header.path().map(ToString::to_string).unwrap_or_default();
            if seen
                .send(Seen::Signal(Instant::now(), format!("{path} {member}")))
                .is_err()
            {
                return;
            }
        }
    });
    Ok(())
}

fn screen_reader(
    bus: &SessionBus,
    registry: &FakeRegistry,
    seen: Sender<Seen>,
) -> Result<Sender<Ask>, Box<dyn Error>> {
    let root = registry
        .embedded_root(OPEN_WITHIN)
        .ok_or("Settings did not embed its accessibility tree")?;
    let atspi = zbus::blocking::connection::Builder::address(bus.address())?
        .method_timeout(Duration::from_secs(5))
        .build()?;
    let (asks, received) = mpsc::channel();
    thread::spawn(move || {
        for Ask::Act(label) in received {
            let Some(control) = find_control(&atspi, &root, &label) else {
                if seen.send(Seen::Missing).is_err() {
                    return;
                }
                continue;
            };
            let before = state_of(&atspi, &control);
            let acted = Instant::now();
            let done = accessible(&atspi, &control, ACTION)
                .and_then(|action| action.call::<_, _, bool>("DoAction", &(0i32,)));
            if let Err(error) = done {
                if seen.send(Seen::Refused(error.to_string())).is_err() {
                    return;
                }
                continue;
            }
            if seen.send(Seen::Acted(acted)).is_err() {
                return;
            }
            while acted.elapsed() < WATCH {
                let Some(state) = find_control(&atspi, &root, &label)
                    .and_then(|control| state_of(&atspi, &control))
                else {
                    thread::sleep(STATE_POLL);
                    continue;
                };
                if Some(state) != before {
                    if seen.send(Seen::Toggled(Instant::now())).is_err() {
                        return;
                    }
                    break;
                }
                thread::sleep(STATE_POLL);
            }
        }
    });
    Ok(asks)
}

fn state_of(atspi: &Connection, control: &ObjectRef) -> Option<u32> {
    const FOCUSED: u32 = 1 << 12;
    let node = accessible(atspi, control, "org.a11y.atspi.Accessible").ok()?;
    let state: Vec<u32> = node.call("GetState", &()).ok()?;
    state.first().map(|low| low & !FOCUSED)
}

fn find_control(atspi: &Connection, object: &ObjectRef, label: &str) -> Option<ObjectRef> {
    let node = accessible(atspi, object, "org.a11y.atspi.Accessible").ok()?;
    if node.get_property::<String>("Name").ok()? == label {
        let interfaces: Vec<String> = node.call("GetInterfaces", &()).ok()?;
        if interfaces.iter().any(|interface| interface == ACTION) {
            return Some(object.clone());
        }
    }
    let children: Vec<ObjectRef> = node.call("GetChildren", &()).ok()?;
    children
        .iter()
        .find_map(|child| find_control(atspi, child, label))
}

struct Session {
    server: Compositor,
    renderer: Renderer,
    scheduler: FrameScheduler,
    readiness: [OwnedFd; 2],
}

impl Session {
    fn start() -> Result<Self, Box<dyn Error>> {
        let mut server = Compositor::new(Size::from(OUTPUT))?;
        let readiness = [server.poll_fd()?, server.fence_fd()?];
        let renderer = Renderer::new()?;
        let info = renderer.device_info();
        tracing::info!("rendering on {} ({})", info.name, info.driver);
        Ok(Self {
            server,
            renderer,
            scheduler: FrameScheduler::new(FrameClock::new(now(), REFRESH)),
            readiness,
        })
    }

    fn launch(
        &mut self,
        bus: &SessionBus,
        binary: &str,
        pane: &str,
    ) -> Result<Child, Box<dyn Error>> {
        let (client_end, server_end) = UnixStream::pair()?;
        self.server.insert_client(server_end)?;
        Command::new(binary)
            .arg(pane)
            .env("WAYLAND_SOCKET", "0")
            .env_remove("WAYLAND_DISPLAY")
            .env("AT_SPI_BUS_ADDRESS", bus.address())
            .stdin(Stdio::from(OwnedFd::from(client_end)))
            .stdout(Stdio::null())
            .spawn()
            .map_err(|error| format!("cannot start {binary}: {error}").into())
    }

    fn window(&self) -> Option<(usize, usize, usize, usize)> {
        let geometry = self
            .server
            .windows()
            .iter()
            .filter(|window| window.app_id() == APP_ID)
            .find_map(|window| window.geometry())?;
        let clamp = |value: i32, limit: i32| value.clamp(0, limit) as usize;
        Some((
            clamp(geometry.loc.x, OUTPUT.0),
            clamp(geometry.loc.y, OUTPUT.1),
            clamp(geometry.loc.x + geometry.size.w, OUTPUT.0),
            clamp(geometry.loc.y + geometry.size.h, OUTPUT.1),
        ))
    }

    fn wait_for_window(&mut self) -> Result<(), Box<dyn Error>> {
        let started = Instant::now();
        while self.window().is_none() {
            if started.elapsed() > OPEN_WITHIN {
                return Err("Settings did not show a window".into());
            }
            self.run_for(Duration::from_millis(5))?;
        }
        self.run_for(SETTLE)
    }

    fn picture(&mut self) -> Result<Vec<u8>, Box<dyn Error>> {
        let (left, top, right, bottom) = self.window().ok_or("the window closed")?;
        let snapshot = self.renderer.snapshot(&self.server)?;
        let stride = snapshot.size.w.max(0) as usize * 4;
        let mut picture = Vec::with_capacity((right - left) * (bottom - top) * 4);
        for row in top..bottom {
            let start = row * stride + left * 4;
            picture.extend_from_slice(
                snapshot
                    .rgba
                    .get(start..row * stride + right * 4)
                    .unwrap_or_default(),
            );
        }
        Ok(picture)
    }

    fn toggle(
        &mut self,
        label: &str,
        asks: &Sender<Ask>,
        seen: &Receiver<Seen>,
    ) -> Result<Option<Timing>, Box<dyn Error>> {
        self.run_for(SETTLE)?;
        while seen.try_recv().is_ok() {}
        let before = self.picture()?;
        asks.send(Ask::Act(label.to_owned()))?;
        let mut acted = None;
        let mut timing = Timing::default();
        let mut last = before.clone();
        let mut frames = self.renderer.frames();
        let started = Instant::now();
        loop {
            self.run_for(Duration::from_millis(1))?;
            for event in seen.try_iter() {
                match event {
                    Seen::Missing => return Ok(None),
                    Seen::Refused(error) => {
                        return Err(format!("cannot act on {label}: {error}").into());
                    }
                    Seen::Acted(at) => acted = Some(at),
                    Seen::Toggled(at) => timing.state = acted.map(|acted| at - acted),
                    Seen::Signal(at, name) => {
                        if let Some(acted) = acted
                            && at >= acted
                            && timing.effect.is_none()
                        {
                            timing.effect = Some((at - acted, name));
                        }
                    }
                }
            }
            if self.renderer.frames() != frames {
                frames = self.renderer.frames();
                let shown = Instant::now();
                let picture = self.picture()?;
                if let Some(acted) = acted
                    && picture != last
                {
                    timing.settled = Some(shown - acted);
                    timing.frame.get_or_insert(shown - acted);
                }
                last = picture;
            }
            match acted {
                Some(acted) if acted.elapsed() > WATCH => return Ok(Some(timing)),
                None if started.elapsed() > OPEN_WITHIN => {
                    return Err(format!("could not act on {label}").into());
                }
                _ => {}
            }
        }
    }

    fn run_for(&mut self, duration: Duration) -> Result<(), Box<dyn Error>> {
        let until = now() + duration;
        loop {
            self.server.dispatch()?;
            let frame = self
                .scheduler
                .poll(now, &mut self.server, &mut self.renderer)?;
            let current = now();
            if current >= until {
                return Ok(());
            }
            let wake_at = frame.wake_at.map_or(until, |wake_at| wake_at.min(until));
            let wait = wake_at.saturating_sub(current);
            let timeout = Timespec {
                tv_sec: i64::try_from(wait.as_secs())?,
                tv_nsec: i64::from(wait.subsec_nanos()),
            };
            let mut fds = self
                .readiness
                .iter()
                .map(|fd| PollFd::new(fd, PollFlags::IN))
                .collect::<Vec<_>>();
            match poll(&mut fds, Some(&timeout)) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
}
