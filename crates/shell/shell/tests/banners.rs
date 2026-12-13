#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::path::Path;
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bande_bus::portal_settings::APPEARANCE;
use bande_compositor::{Compositor, Snapshot};
use bande_notify::client::{Request, notify};
use bande_notify::{NotificationServer, Urgency};
use bande_test_wayland::keys::KEY_LEFTMETA;
use bande_test_wayland::{Frames, chord, headless};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;
use zbus::zvariant::OwnedValue;

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 800;
const KEY_N: u32 = 49;
const BAR: i32 = 120;
const SLACK: i32 = 100;
const CENTER_INSET: i32 = 100;
const WALLPAPER: [u8; 3] = [0x2a, 0x6f, 0x4e];
const REDUCE_MOTION: u32 = 1;
const SAMPLE: (i32, i32) = (WIDTH / 2, 8);
const PATIENCE: Duration = Duration::from_secs(120);

struct Portal(Arc<AtomicBool>);

#[zbus::interface(name = "org.freedesktop.portal.Settings")]
impl Portal {
    fn read_all(&self, _namespaces: Vec<String>) -> HashMap<String, HashMap<String, OwnedValue>> {
        self.0.store(true, Ordering::SeqCst);
        let motion = OwnedValue::from(REDUCE_MOTION);
        HashMap::from([(
            APPEARANCE.to_owned(),
            HashMap::from([("reduced-motion".to_owned(), motion)]),
        )])
    }
}

struct Session {
    server: Compositor,
    frames: Frames,
    shell: Child,
    deadline: Instant,
}

impl Session {
    fn draw(&mut self, what: &str) {
        assert!(Instant::now() < self.deadline, "waited in vain for {what}");
        let now = self.frames.now();
        self.frames.draw_at(&mut self.server, now);
        std::thread::sleep(Duration::from_millis(1));
    }

    fn next_frame(&mut self, what: &str) -> Snapshot {
        let rendered = self.frames.rendered();
        while self.frames.rendered() == rendered {
            self.draw(what);
        }
        self.frames.snapshot(&self.server)
    }

    fn until(&mut self, what: &str, mut done: impl FnMut(&Snapshot) -> bool) -> Snapshot {
        let mut shown = match self.frames.rendered() {
            0 => self.next_frame(what),
            _ => self.frames.snapshot(&self.server),
        };
        while !done(&shown) {
            let waiting = format!("{what}; {SAMPLE:?} shows {:?}", pixel(&shown, SAMPLE));
            shown = self.next_frame(&waiting);
        }
        shown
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

fn shows_wallpaper(shown: &Snapshot) -> bool {
    let [red, green, blue, _] = pixel(shown, SAMPLE);
    [red, green, blue]
        .iter()
        .zip(WALLPAPER)
        .all(|(shown, wanted)| shown.abs_diff(wanted) <= 8)
}

fn leftmost_change(before: &Snapshot, after: &Snapshot) -> Option<i32> {
    (0..WIDTH).find(|&x| (0..HEIGHT - BAR).any(|y| pixel(before, (x, y)) != pixel(after, (x, y))))
}

fn assert_in_column(empty: &Snapshot, shown: &Snapshot, column: i32) {
    let stray = leftmost_change(empty, shown).filter(|x| *x < column - SLACK);
    assert!(
        stray.is_none(),
        "a frame showed the banners at x = {stray:?}"
    );
}

fn write_config() {
    let config = bande_config::config_path().expect("a configuration folder");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "bar { edge \"bottom\" }\n").unwrap();
    let wallpapers = bande_xdg::data_home()
        .expect("a data folder")
        .join("bande/wallpapers");
    std::fs::create_dir_all(&wallpapers).unwrap();
    let [red, green, blue] = WALLPAPER;
    let plain = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"10\">\
         <rect width=\"16\" height=\"10\" fill=\"#{red:02x}{green:02x}{blue:02x}\"/></svg>"
    );
    for variant in ["light", "dark"] {
        let name = format!("{}-{variant}.svg", bande_wallpaper::DEFAULT_WALLPAPER);
        std::fs::write(wallpapers.join(name), &plain).unwrap();
    }
}

#[test]
fn banners_keep_their_place_while_notifications_open_and_close() {
    let home = tempfile::tempdir().expect("a temporary home");
    // SAFETY: this binary's only test sets these before it starts any connection or the
    // shell, so no other thread reads the environment yet.
    unsafe {
        std::env::set_var("XDG_CONFIG_HOME", home.path().join("config"));
        std::env::set_var("XDG_DATA_HOME", home.path().join("data"));
    }
    write_config();
    let asked = Arc::new(AtomicBool::new(false));
    let _portal = Builder::session()
        .unwrap()
        .name("org.freedesktop.portal.Desktop")
        .unwrap()
        .serve_at("/org/freedesktop/portal/desktop", Portal(asked.clone()))
        .unwrap()
        .build()
        .unwrap();
    let _server = NotificationServer::start(
        &Connection::session().unwrap(),
        &Connection::session().unwrap(),
    )
    .expect("notification server");
    let mut server = headless(WIDTH, HEIGHT);
    let shell = server
        .spawn_shell_client(Path::new(env!("CARGO_BIN_EXE_bande-shell")))
        .expect("bande-shell");
    let mut session = Session {
        server,
        frames: Frames::start(),
        shell,
        deadline: Instant::now() + PATIENCE,
    };
    session
        .frames
        .run_until(&mut session.server, || asked.load(Ordering::SeqCst));
    let empty = session.until("the wallpaper", shows_wallpaper);
    let app = Connection::session().unwrap();
    let mut column = None;
    let mut before = empty.clone();
    for summary in ["Your code is 123456", "Your code is 654321"] {
        let request = Request {
            app_name: "Mail",
            replaces_id: 0,
            app_icon: "",
            summary,
            body: "",
            actions: &[],
            urgency: Urgency::Critical,
            sound: None,
            desktop_entry: None,
        };
        notify(&app, &request).expect("Notify");
        let banner = session.until("a banner", |shown| {
            if let Some(column) = column {
                assert_in_column(&empty, shown, column);
            } else if let Some(stray) = leftmost_change(&before, shown) {
                assert!(
                    stray > WIDTH / 2 - SLACK,
                    "a frame showed a banner at x = {stray}"
                );
            }
            leftmost_change(&before, shown).is_some()
        });
        let column = *column.get_or_insert_with(|| {
            let first = leftmost_change(&empty, &banner).unwrap();
            assert!(first > WIDTH / 2, "the first banner showed at x = {first}");
            first
        });
        let center = (column + CENTER_INSET, CENTER_INSET);
        let placed = |shown: &Snapshot| {
            assert_in_column(&empty, shown, column);
            pixel(shown, center) != pixel(&empty, center)
        };
        chord(&mut session.server, &[KEY_LEFTMETA, KEY_N]);
        session.until("Notifications", placed);
        chord(&mut session.server, &[KEY_LEFTMETA, KEY_N]);
        before = session.until("the banners after Notifications", |shown| {
            !placed(shown) && leftmost_change(&empty, shown).is_some()
        });
    }
}
