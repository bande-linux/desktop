#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use bande_compositor::Compositor;
use bande_test_wayland::keys::{BTN_LEFT, KEY_DOWN, KEY_ENTER};
use bande_test_wayland::{RED, ShmImage, TestClient, chord, headless, roundtrip};
use wayland_client::protocol::wl_shm::Format;

const APP: &str = "org.example.Notes";

fn index_of(server: &Compositor, width: i32) -> usize {
    server
        .windows()
        .iter()
        .position(|window| window.size().is_some_and(|size| size.w == width))
        .expect("the window")
}

#[test]
fn a_minimized_window_is_chosen_from_its_apps_windows_and_comes_back() {
    let mut server = headless(800, 600);
    let mut shell = TestClient::connect_as_shell(&mut server);
    let mut app = TestClient::window(&mut server, APP);
    let bytes = RED.repeat(120 * 90);
    app.show_window(
        &mut server,
        &ShmImage {
            width: 120,
            height: 90,
            stride: 480,
            format: Format::Xrgb8888,
            bytes: &bytes,
        },
    );
    app.set_app_id(&mut server, 1, APP);
    let shown = server.windows()[index_of(&server, 64)]
        .geometry()
        .expect("mapped");
    let middle = (
        f64::from(shown.loc.x + shown.size.w / 2),
        f64::from(shown.loc.y + shown.size.h / 2),
    );
    app.minimize(&mut server, 1);
    server.move_pointer_to(middle.into(), 0);
    server.press_button(BTN_LEFT, true, 0);
    server.press_button(BTN_LEFT, false, 0);
    roundtrip(&mut server, &mut [&mut app, &mut shell]);
    assert!(server.windows()[index_of(&server, 120)].is_minimized());
    assert!(app.keyboard_focus_on(0));

    shell.show_windows(&mut server, APP);
    chord(&mut server, &[KEY_DOWN]);
    chord(&mut server, &[KEY_ENTER]);
    roundtrip(&mut server, &mut [&mut app, &mut shell]);
    assert!(
        !server.windows()[index_of(&server, 120)].is_minimized(),
        "the minimized window was not offered"
    );
    assert!(app.keyboard_focus_on(1));
}
