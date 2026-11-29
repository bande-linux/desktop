#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Child;
use std::time::{Duration, Instant};

use bande_compositor::{Compositor, Snapshot};
use bande_notify::client::{Request, notify};
use bande_notify::{NotificationServer, Urgency};
use bande_test_wayland::keys::KEY_LEFTMETA;
use bande_test_wayland::{Frames, chord, headless};
use zbus::blocking::Connection;

const WIDTH: i32 = 1280;
const HEIGHT: i32 = 800;
const KEY_N: u32 = 49;
const BAR: i32 = 120;
const SLACK: i32 = 100;
const PATIENCE: Duration = Duration::from_secs(40);
const STARTED: Duration = Duration::from_secs(3);
const SETTLED: Duration = Duration::from_millis(700);
const TOGGLED: Duration = Duration::from_millis(900);

struct Session {
    server: Compositor,
    frames: Frames,
    shell: Child,
}

impl Session {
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

    fn settled(&mut self) -> Snapshot {
        self.pass(SETTLED);
        self.frames.snapshot(&self.server)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.shell.kill();
        let _ = self.shell.wait();
    }
}

fn changed(before: &Snapshot, after: &Snapshot, (x, y): (i32, i32)) -> bool {
    let at = ((y * before.size.w + x) * 4) as usize;
    before.rgba[at..at + 4] != after.rgba[at..at + 4]
}

fn leftmost_change(before: &Snapshot, after: &Snapshot) -> Option<i32> {
    (0..WIDTH).find(|&x| (0..HEIGHT - BAR).any(|y| changed(before, after, (x, y))))
}

#[test]
fn banners_keep_their_place_while_notifications_open_and_close() {
    let config = bande_config::config_path().expect("a configuration folder");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "bar { edge \"bottom\" }\n").unwrap();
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
    };
    session.pass(STARTED);
    let empty = session.settled();
    let app = Connection::session().unwrap();
    let request = Request {
        app_name: "Mail",
        replaces_id: 0,
        app_icon: "",
        summary: "Your code is 123456",
        body: "",
        actions: &[],
        urgency: Urgency::Critical,
        sound: None,
        desktop_entry: None,
    };
    notify(&app, &request).expect("Notify");
    let deadline = Instant::now() + PATIENCE;
    while !session
        .turn()
        .is_some_and(|shown| leftmost_change(&empty, &shown).is_some())
    {
        assert!(Instant::now() < deadline, "no banner was shown");
    }
    let banner = session.settled();
    let column = leftmost_change(&empty, &banner).expect("the banner");
    for _ in 0..4 {
        chord(&mut session.server, &[KEY_LEFTMETA, KEY_N]);
        for shown in session.pass(TOGGLED) {
            let stray = leftmost_change(&empty, &shown).filter(|x| *x < column - SLACK);
            assert!(
                stray.is_none(),
                "a frame showed the banners at x = {stray:?}"
            );
        }
    }
}
