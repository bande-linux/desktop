#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use bande_compositor::{Compositor, OutputConfig, Snapshot};
use bande_search::{BUS_NAME, Found, OBJECT_PATH};
use bande_test_wayland::keys::{BTN_LEFT, KEY_A, KEY_BACKSPACE, KEY_LEFTMETA};
use bande_test_wayland::{Frames, TestClient, chord, headless};
use smithay::backend::input::{
    AbsolutePositionEvent, Device, DeviceCapability, Event, InputBackend, InputEvent,
    TouchDownEvent, TouchEvent, TouchFrameEvent, TouchSlot, TouchUpEvent, UnusedEvent,
};
use smithay::utils::{Logical, Point, Size};
use zbus::blocking::connection::Builder;

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 800;
const HEIGHTS: [i32; 2] = [HEIGHT, 900];
const SECOND: &str = "Second";
const PATIENCE: Duration = Duration::from_secs(40);
const HELD: Duration = Duration::from_millis(60);
const SETTLED: Duration = Duration::from_millis(700);
const STARTED: Duration = Duration::from_secs(3);
const ANSWERED: Duration = Duration::from_millis(1200);
const CARD: (i32, i32) = (WIDTH / 2 - 360, 176);
const LOGO: (i32, i32) = (40, 34);
const QUICK_SETTINGS: (i32, i32) = (28, -110);
const CLOCK: (i32, i32) = (40, -33);
const DESKTOP: (i32, i32) = (WIDTH - 100, -100);
const SEARCH_AREA: (i32, i32, i32, i32) = (CARD.0 + 20, CARD.1 + 14, 600, 30);
const PANEL_AREA: (i32, i32, i32, i32) = (90, -160, 110, 40);

type Press = fn(&mut Session, (i32, i32));
type Shown = ([bool; 2], [bool; 2]);

#[derive(Clone, Copy)]
enum Opens {
    Nothing,
    Search,
    Panel,
    PanelOnMain,
}

impl Opens {
    fn on(self, display: usize) -> Shown {
        let there = |at: usize| [at == 0, at == 1];
        let none = [false; 2];
        match self {
            Self::Nothing => (none, none),
            Self::Search => (there(display), none),
            Self::Panel => (none, there(display)),
            Self::PanelOnMain => (none, there(0)),
        }
    }
}

struct Index;

#[zbus::interface(name = "org.bande.Search")]
impl Index {
    fn find(&self, text: String, _within: String, _limit: u32) -> Vec<Found> {
        let (wait, count) = match text.len() {
            1 => (40, 12),
            2 => (20, 5),
            3 => (400, 12),
            4 => (40, 0),
            _ => (0, 3),
        };
        std::thread::sleep(Duration::from_millis(wait));
        (0..count)
            .map(|number| Found {
                domain: String::new(),
                kind: "file".to_owned(),
                target: format!("/home/ada/Paper {}{number}.txt", text.len()),
                title: String::new(),
                detail: String::new(),
                score: 500,
            })
            .collect()
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct Finger;

#[derive(Debug)]
struct Touch(Point<f64, Logical>);

impl Device for Finger {
    fn id(&self) -> String {
        "finger".to_owned()
    }
    fn name(&self) -> String {
        self.id()
    }
    fn has_capability(&self, capability: DeviceCapability) -> bool {
        capability == DeviceCapability::Touch
    }
    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }
    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

impl Event<Finger> for Touch {
    fn time(&self) -> u64 {
        0
    }
    fn device(&self) -> Finger {
        Finger
    }
}

impl AbsolutePositionEvent<Finger> for Touch {
    fn x(&self) -> f64 {
        self.0.x
    }
    fn y(&self) -> f64 {
        self.0.y
    }
    fn x_transformed(&self, _: i32) -> f64 {
        self.0.x
    }
    fn y_transformed(&self, _: i32) -> f64 {
        self.0.y
    }
}

impl TouchEvent<Finger> for Touch {
    fn slot(&self) -> TouchSlot {
        Some(0).into()
    }
}

impl TouchDownEvent<Finger> for Touch {}
impl TouchUpEvent<Finger> for Touch {}
impl TouchFrameEvent<Finger> for Touch {}

impl InputBackend for Finger {
    type Device = Self;
    type KeyboardKeyEvent = UnusedEvent;
    type PointerAxisEvent = UnusedEvent;
    type PointerButtonEvent = UnusedEvent;
    type PointerMotionEvent = UnusedEvent;
    type PointerMotionAbsoluteEvent = UnusedEvent;
    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;
    type TouchDownEvent = Touch;
    type TouchUpEvent = Touch;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = Touch;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;
    type SwitchToggleEvent = UnusedEvent;
    type SpecialEvent = ();
}

struct Session {
    server: Compositor,
    frames: Frames,
    shell: Child,
}

impl Session {
    fn open() -> Self {
        let mut server = headless(WIDTH, HEIGHT);
        server.add_output(OutputConfig::virtual_display(
            SECOND,
            Size::from((WIDTH, HEIGHTS[1])),
        ));
        let shell = server
            .spawn_shell_client(Path::new(env!("CARGO_BIN_EXE_bande-shell")))
            .expect("bande-shell");
        let mut frames = Frames::start();
        frames.add_output(SECOND);
        let mut session = Self {
            server,
            frames,
            shell,
        };
        let bar = |shown: &Snapshot| (0..64).any(|x| pixel(shown, (8 + x, LOGO.1))[0] > 200);
        session.wait("the taskbar", bar);
        session.pass(STARTED);
        session
    }

    fn turn(&mut self) -> Option<Snapshot> {
        let rendered = self.frames.rendered();
        let now = self.frames.now();
        self.frames.draw_at(&mut self.server, now);
        std::thread::sleep(Duration::from_millis(1));
        (self.frames.rendered() != rendered).then(|| self.frames.snapshot(&self.server))
    }

    fn pass(&mut self, time: Duration) -> Vec<Snapshot> {
        let until = Instant::now() + time;
        let mut shown = Vec::new();
        while Instant::now() < until {
            shown.extend(self.turn());
        }
        shown
    }

    fn wait(&mut self, what: &str, mut done: impl FnMut(&Snapshot) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !self.turn().is_some_and(|shown| done(&shown)) {
            assert!(Instant::now() < deadline, "waited in vain for {what}");
        }
    }

    fn settled(&mut self) -> Snapshot {
        self.pass(SETTLED);
        self.frames.snapshot(&self.server)
    }

    fn click(&mut self, at: (i32, i32)) {
        self.hold(at, HELD);
    }

    fn click_at_once(&mut self, at: (i32, i32)) {
        self.hold(at, Duration::ZERO);
    }

    fn hold(&mut self, (x, y): (i32, i32), held: Duration) {
        self.server
            .move_pointer_to(Point::from((f64::from(x), f64::from(y))), 0);
        self.pass(HELD);
        self.server.press_button(BTN_LEFT, true, 0);
        self.pass(held);
        self.server.press_button(BTN_LEFT, false, 0);
    }

    fn tap(&mut self, (x, y): (i32, i32)) {
        let touch = || Touch(Point::from((f64::from(x), f64::from(y))));
        self.touch(InputEvent::TouchDown { event: touch() });
        self.pass(HELD);
        self.touch(InputEvent::TouchUp { event: touch() });
    }

    fn touch(&mut self, event: InputEvent<Finger>) {
        let frame = InputEvent::<Finger>::TouchFrame {
            event: Touch(Point::default()),
        };
        self.server.handle_input(event).expect("a touch");
        self.server.handle_input(frame).expect("a touch frame");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.shell.kill();
        let _ = self.shell.wait();
    }
}

fn pixel(shown: &Snapshot, (x, y): (i32, i32)) -> [u8; 4] {
    let at = ((y * shown.size.w + x) * 4) as usize;
    shown.rgba[at..at + 4].try_into().unwrap()
}

fn card(shown: &Snapshot) -> ([u8; 4], i32) {
    let at = |down: i32| pixel(shown, (CARD.0 + 4, CARD.1 + down));
    let background = at(30);
    let height = (30..HEIGHT - CARD.1)
        .take_while(|&down| (0..4).any(|near| at((down - near).max(30)) == background))
        .count();
    (background, height as i32)
}

#[test]
fn the_background_of_search_never_flickers_while_results_load() {
    let _index = Builder::session()
        .unwrap()
        .name(BUS_NAME)
        .unwrap()
        .serve_at(OBJECT_PATH, Index)
        .unwrap()
        .build()
        .unwrap();
    let mut session = Session::open();
    let empty = card(&session.settled());
    chord(&mut session.server, &[KEY_LEFTMETA]);
    session.wait("Search", |shown| card(shown).1 > empty.1 + 200);
    let mut before = card(&session.settled());
    let typed = [KEY_A; 6].into_iter().chain([KEY_BACKSPACE; 5]);
    let mut heights = vec![before.1];
    for (step, key) in typed.enumerate() {
        chord(&mut session.server, &[key]);
        let shown: Vec<_> = session.pass(ANSWERED).iter().map(card).collect();
        let after = *shown.last().expect("a frame for the character");
        let mut changes: Vec<i32> = [before].iter().chain(&shown).map(|card| card.1).collect();
        changes.dedup();
        assert!(
            changes.len() <= 2 && shown.iter().all(|card| card.0 == before.0),
            "key {step} changed the panel from {before:?} in steps: {shown:?}"
        );
        before = after;
        heights.push(after.1);
    }
    heights.dedup();
    assert!(heights.len() > 3, "the panel never resized: {heights:?}");
}

fn differs(empty: &Snapshot, shown: &Snapshot, (x, y, w, h): (i32, i32, i32, i32)) -> bool {
    let changed = (y..y + h)
        .flat_map(|y| (x..x + w).map(move |x| (x, y)))
        .filter(|&at| pixel(empty, at) != pixel(shown, at))
        .count();
    changed * 2 > (w * h) as usize
}

#[test]
fn a_click_on_what_opened_a_panel_closes_it() {
    let mut session = Session::open();
    let displays = [session.server.main_output(), SECOND.to_owned()];
    let picture = |session: &mut Session| {
        displays
            .each_ref()
            .map(|output| session.frames.snapshot_output(output))
    };
    session.pass(SETTLED);
    let empty = picture(&mut session);
    let found = |session: &mut Session, expected: Shown| {
        let deadline = Instant::now() + PATIENCE;
        loop {
            session.pass(SETTLED);
            let shown = picture(session);
            let open = |(x, y, w, h): (i32, i32, i32, i32)| {
                [0, 1].map(|display| {
                    let area = (x, on(display, y), w, h);
                    differs(&empty[display], &shown[display], area)
                })
            };
            let found = (open(SEARCH_AREA), open(PANEL_AREA));
            if found == expected || Instant::now() > deadline {
                return found;
            }
        }
    };
    let (nothing, search, panel, main_panel) = (
        Opens::Nothing,
        Opens::Search,
        Opens::Panel,
        Opens::PanelOnMain,
    );
    let steps = [
        ("the logo", LOGO, search),
        ("the logo again", LOGO, nothing),
        ("the logo", LOGO, search),
        ("Quick Settings while Search is open", QUICK_SETTINGS, panel),
        ("Quick Settings again", QUICK_SETTINGS, nothing),
        ("the clock", CLOCK, main_panel),
        ("the clock again", CLOCK, nothing),
        ("the clock", CLOCK, main_panel),
        ("the logo while Notifications are open", LOGO, search),
        ("the desktop", DESKTOP, nothing),
    ];
    let presses: [(&str, usize, Press); 4] = [
        ("a click", 0, Session::click),
        ("a press and release at once", 0, Session::click_at_once),
        ("a click on the second display", 1, Session::click),
        (
            "a tap while the pointer is on the second display",
            0,
            Session::tap,
        ),
    ];
    for (press, display, act) in presses {
        let left = WIDTH * display as i32;
        for (what, (x, y), opens) in steps {
            act(&mut session, (left + x, on(display, y)));
            let expected = opens.on(display);
            let found = found(&mut session, expected);
            assert_eq!(
                found, expected,
                "(Search, a panel) on each display after {press} on {what}"
            );
        }
    }
    session.click((WIDTH + DESKTOP.0, on(1, DESKTOP.1)));
    let _focused = TestClient::window(&mut session.server, "org.example.Focused");
    session.server.move_pointer_to(
        Point::from((f64::from(DESKTOP.0), f64::from(HEIGHT / 2))),
        0,
    );
    for opens in [search, nothing] {
        chord(&mut session.server, &[KEY_LEFTMETA]);
        let expected = opens.on(1);
        let found = found(&mut session, expected);
        assert_eq!(
            found, expected,
            "(Search, a panel) on each display after a tap of Super with the keyboard on the second display"
        );
    }
}

fn on(display: usize, y: i32) -> i32 {
    match y < 0 {
        true => HEIGHTS[display] + y,
        false => y,
    }
}
