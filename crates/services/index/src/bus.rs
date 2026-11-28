use std::sync::mpsc::{Sender, channel};

use bande_search::{BUS_NAME, Found, OBJECT_PATH, Offer};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder;

use crate::service::Message;
use crate::store::PhotoQuery;

const PHOTOS_PATH: &str = "/org/bande/Search/Photos";

struct Search {
    messages: Sender<Message>,
}

#[zbus::interface(name = "org.bande.Search")]
impl Search {
    fn find(&self, text: String, within: String, limit: u32) -> Vec<Found> {
        let (reply, answer) = channel();
        let asked = Message::Find {
            text,
            within,
            limit: limit as usize,
            reply,
        };
        if self.messages.send(asked).is_err() {
            return Vec::new();
        }
        answer.recv().unwrap_or_default()
    }

    fn offer(&self, domain: String, items: Vec<Offer>, cursor: String) {
        let _ = self.messages.send(Message::Offer {
            domain,
            items,
            cursor,
        });
    }

    fn cursor(&self, domain: String) -> String {
        let (reply, answer) = channel();
        if self
            .messages
            .send(Message::Cursor { domain, reply })
            .is_err()
        {
            return String::new();
        }
        answer.recv().unwrap_or_default()
    }

    fn forget_all(&self, domain: String) {
        let _ = self.messages.send(Message::ForgetAll { domain });
    }

    fn forget(&self, domain: String, ids: Vec<String>) {
        let _ = self.messages.send(Message::Forget { domain, ids });
    }
}

struct Photos {
    messages: Sender<Message>,
}

#[zbus::interface(name = "org.bande.Search.Photos")]
impl Photos {
    /// The paths of at most `limit` photos below `within`, newest first, with when they were taken
    /// in seconds since 1970 or the least number when that is not known: taken between the two
    /// times of `taken` (seconds since 1970), with the words of `camera` and `lens` in theirs, and
    /// within the first place of `near` (latitude, longitude and metres) when it has one.
    fn find(
        &self,
        within: String,
        taken: (i64, i64),
        camera: String,
        lens: String,
        near: Vec<(f64, f64, f64)>,
        limit: u32,
    ) -> Vec<(String, i64)> {
        let (reply, answer) = channel();
        let asked = Message::FindPhotos {
            query: PhotoQuery {
                taken: taken.0..=taken.1,
                camera,
                lens,
                near: near.first().copied(),
            },
            within,
            limit: limit as usize,
            reply,
        };
        if self.messages.send(asked).is_err() {
            return Vec::new();
        }
        answer.recv().unwrap_or_default()
    }
}

pub fn start(messages: Sender<Message>) -> zbus::Result<Connection> {
    Builder::session()?
        .name(BUS_NAME)?
        .serve_at(
            OBJECT_PATH,
            Search {
                messages: messages.clone(),
            },
        )?
        .serve_at(PHOTOS_PATH, Photos { messages })?
        .build()
}
