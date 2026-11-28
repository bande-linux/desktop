use std::collections::HashMap;
use std::os::fd::BorrowedFd;

use bande_datetime::DateFormats;
use bande_inbox::{Inbox, Outbox};
use bande_l10n::tr;
use bande_notify::client::{self, Signal};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

use crate::intents::Held;
use crate::store::{Library, data_dir};

const APP_ID: &str = "org.bande.Tasks";
const NOTIFICATIONS: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const NO_TIMEOUT: i32 = -1;
const OPEN: &str = "default";
const MISSED_LIMIT: SignedDuration = SignedDuration::from_hours(24);
const CHECKED_FILE: &str = "alerts-checked";

/// An alert of a task that is due to be shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Due {
    pub held: Held,
    pub at: Timestamp,
    pub title: String,
    pub due: Option<jiff::Zoned>,
    pub all_day: bool,
}

/// The alerts of tasks not done yet that are due from `from` until before `to`, the first first.
pub fn due_between(
    library: &Library,
    from: Timestamp,
    to: Timestamp,
    local: &TimeZone,
) -> Vec<Due> {
    let mut due: Vec<Due> = library
        .tasks()
        .filter(|(_, task)| !task.todo.done())
        .flat_map(|(found, task)| {
            let held = Held::of(library, found);
            task.todo
                .alert_times(local)
                .into_iter()
                .filter(|at| *at >= from && *at < to)
                .filter_map(move |at| {
                    Some(Due {
                        held: held.clone()?,
                        at,
                        title: task.todo.summary.clone(),
                        due: task.todo.due.as_ref().map(|due| due.to_zoned(local)),
                        all_day: task.todo.due.as_ref().is_some_and(|due| due.is_date()),
                    })
                })
        })
        .collect();
    due.sort_by_key(|due| due.at);
    due
}

/// When alerts were last looked for, at most a day ago, so that those missed while Tasks did
/// not run are shown once.
pub fn last_checked(now: Timestamp) -> Timestamp {
    let earliest = now.saturating_sub(MISSED_LIMIT).unwrap_or(now);
    let path = data_dir().join(CHECKED_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => match text.trim().parse::<Timestamp>() {
            Ok(at) => at.clamp(earliest, now),
            Err(error) => {
                tracing::warn!("cannot read {}: {error}", path.display());
                now
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => now,
        Err(error) => {
            tracing::warn!("cannot read {}: {error}", path.display());
            now
        }
    }
}

pub fn save_checked(at: Timestamp) {
    let path = data_dir().join(CHECKED_FILE);
    if let Err(error) = bande_xdg::replace_file(&path, at.to_string().as_bytes()) {
        tracing::warn!("cannot write {}: {error}", path.display());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    Shown(u32, Held),
    Invoked(u32),
    Closed(u32),
}

/// The notifications of due tasks, and what the person does with them.
pub struct Notices {
    inbox: Inbox<Notice>,
    shown: HashMap<u32, Held>,
}

fn listen(outbox: &Outbox<Notice>) -> zbus::Result<()> {
    client::listen(&Connection::session()?, |signal| match signal {
        Signal::ActionInvoked(id, key) if key == OPEN => outbox.send(Notice::Invoked(id)),
        Signal::ActionInvoked(..) | Signal::ActivationToken(..) => true,
        Signal::Closed(id) => outbox.send(Notice::Closed(id)),
    })
}

fn show(title: &str, body: &str) -> zbus::Result<u32> {
    let hints: HashMap<&str, Value> = HashMap::from([
        ("desktop-entry", Value::from(APP_ID)),
        ("category", Value::from("x-tasks.due")),
    ]);
    Connection::session()?
        .call_method(
            Some(NOTIFICATIONS),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS),
            "Notify",
            &(
                tr!("Tasks"),
                0u32,
                APP_ID,
                title,
                body,
                &[OPEN, ""],
                hints,
                NO_TIMEOUT,
            ),
        )?
        .body()
        .deserialize::<u32>()
}

fn in_background(name: &str, work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(work)
    {
        tracing::warn!("cannot start the {name} thread: {error}");
    }
}

impl Notices {
    pub fn start() -> std::io::Result<Self> {
        let inbox = Inbox::new()?;
        let outbox = inbox.outbox();
        std::thread::Builder::new()
            .name("notices".to_owned())
            .spawn(move || {
                if let Err(error) = listen(&outbox) {
                    tracing::warn!("cannot follow alert notifications: {error}");
                }
            })?;
        Ok(Self {
            inbox,
            shown: HashMap::new(),
        })
    }

    pub fn notify(&self, due: Due, formats: &DateFormats) {
        let body = match (&due.due, due.all_day) {
            (Some(at), true) => tr!("Due {day}", day = formats.date(at, false)),
            (Some(at), false) => tr!("Due {time}", time = formats.clock(at)),
            (None, _) => String::new(),
        };
        let title = match due.title.trim() {
            "" => tr!("New Task"),
            title => title.to_owned(),
        };
        let outbox = self.inbox.outbox();
        in_background("alert", move || match show(&title, &body) {
            Ok(id) => {
                outbox.send(Notice::Shown(id, due.held));
            }
            Err(error) => tracing::warn!("cannot show an alert: {error}"),
        });
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.inbox.fd()
    }

    /// The tasks whose notification the person clicked.
    pub fn clicked(&mut self) -> Vec<Held> {
        let mut clicked = Vec::new();
        for notice in self.inbox.drain() {
            match notice {
                Notice::Shown(id, held) => {
                    self.shown.insert(id, held);
                }
                Notice::Invoked(id) => clicked.extend(self.shown.remove(&id)),
                Notice::Closed(id) => {
                    self.shown.remove(&id);
                }
            }
        }
        clicked
    }
}
