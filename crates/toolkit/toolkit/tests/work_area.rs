use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use bande_test_wayland::{Frames, headless};
use bande_toolkit::{Color, Role, Scene, Sizing, Window};

const DISPLAY: (i32, i32) = (640, 480);

fn blank(window: &Window) -> Scene {
    let (width, height) = window.size();
    Scene {
        width,
        height,
        background: Color::hex(0x202020),
        items: Vec::new(),
    }
}

#[test]
fn a_window_that_grows_to_fit_its_content_stays_within_a_small_display() {
    let mut server = headless(DISPLAY.0, DISPLAY.1);
    let (client_end, server_end) = UnixStream::pair().expect("socket pair");
    server.insert_client(server_end).expect("insert client");
    let (grown, news) = mpsc::channel();
    let (finish, finished) = mpsc::channel::<()>();
    let app = thread::spawn(move || {
        let mut window = Window::open_on(
            client_end,
            Role::toplevel("Video", "bande-work-area-test"),
            (240, 120),
        )
        .expect("window");
        window.draw(blank(&window)).expect("the first frame");
        window.wait_for_frame().expect("the first frame shown");
        window.resize_content((1120, 700), Sizing::Resizable);
        window.draw(blank(&window)).expect("the grown frame");
        window.wait_for_frame().expect("the grown frame shown");
        grown.send(()).expect("send");
        finished.recv().expect("the test's go-ahead to close");
    });
    let mut frames = Frames::start();
    frames.run_until(&mut server, || match news.try_recv() {
        Ok(()) => true,
        Err(mpsc::TryRecvError::Empty) => false,
        Err(mpsc::TryRecvError::Disconnected) => panic!("the window's thread stopped"),
    });
    let settle = Instant::now() + Duration::from_millis(300);
    frames.run_until(&mut server, || Instant::now() > settle);

    let geometry = server
        .windows()
        .iter()
        .find_map(|window| window.geometry())
        .expect("the window is shown");
    assert!(
        geometry.size.w > 240 && geometry.size.w <= DISPLAY.0 && geometry.size.h <= DISPLAY.1,
        "the window grew within the display: {geometry:?}"
    );
    finish.send(()).expect("close the window");
    app.join().expect("the window's thread");
}
