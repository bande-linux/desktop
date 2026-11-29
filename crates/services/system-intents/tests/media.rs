#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use bande_test_intents::{Change, stands};
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

const PROGRAM: &str = env!("CARGO_BIN_EXE_bande-system-intents");
const PATH: &str = "/org/mpris/MediaPlayer2";

#[derive(Clone)]
struct Playback(Arc<Mutex<&'static str>>);

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    #[zbus(property)]
    fn identity(&self) -> String {
        "Radio".to_owned()
    }
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Playback {
    fn play(&self) {
        *self.0.lock().unwrap() = "Playing";
    }

    fn pause(&self) {
        *self.0.lock().unwrap() = "Paused";
    }

    #[zbus(property)]
    fn playback_status(&self) -> String {
        (*self.0.lock().unwrap()).to_owned()
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        HashMap::from([(
            "xesam:title".to_owned(),
            OwnedValue::try_from(zbus::zvariant::Value::from("News")).unwrap(),
        )])
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }
}

fn serve(connection: &Connection) -> Playback {
    let playback = Playback(Arc::new(Mutex::new("Paused")));
    let objects = connection.object_server();
    objects.at(PATH, Root).unwrap();
    objects.at(PATH, playback.clone()).unwrap();
    connection
        .request_name("org.mpris.MediaPlayer2.radio")
        .unwrap();
    playback
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    stands(
        Path::new(PROGRAM),
        |bus| {
            let connection = bus.connect().expect("a connection");
            let playback = serve(&connection);
            move || {
                let _held = &connection;
                (*playback.0.lock().unwrap()).to_owned()
            }
        },
        &Change {
            find: "media.find",
            intent: "media.start",
            words: &[],
        },
    );
}
