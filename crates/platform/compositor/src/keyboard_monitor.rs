use std::process::Child;
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;
use zbus::message::Header;
use zbus::names::{OwnedUniqueName, UniqueName, WellKnownName};

use crate::state::{Compositor, State};

pub const KEYBOARD_MONITOR_NAME: &str = "org.freedesktop.a11y.Manager";
const PATH: &str = "/org/freedesktop/a11y/Manager";
const INTERFACE: &str = "org.freedesktop.a11y.KeyboardMonitor";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct KeyEvent {
    pub(crate) released: bool,
    pub(crate) state: u32,
    pub(crate) keysym: u32,
    pub(crate) unichar: u32,
    pub(crate) keycode: u16,
}

struct Listener {
    name: OwnedUniqueName,
    watching: bool,
    grabbing: bool,
    modifiers: Vec<u32>,
    keystrokes: Vec<(u32, u32)>,
}

#[derive(Default)]
struct Listeners {
    all: Vec<Listener>,
    reader: Option<u32>,
}

impl Listeners {
    fn of(&mut self, name: &UniqueName<'_>) -> &mut Listener {
        let index = match self.all.iter().position(|listener| listener.name == *name) {
            Some(index) => index,
            None => {
                self.all.push(Listener {
                    name: name.to_owned().into(),
                    watching: false,
                    grabbing: false,
                    modifiers: Vec::new(),
                    keystrokes: Vec::new(),
                });
                self.all.len() - 1
            }
        };
        &mut self.all[index]
    }

    fn forget(&mut self, name: &str) {
        self.all.retain(|listener| listener.name.as_str() != name);
    }

    fn listeners(&self) -> impl Iterator<Item = &Listener> {
        self.all.iter().filter(|listener| {
            listener.watching || listener.grabbing || !listener.modifiers.is_empty()
        })
    }

    fn listening(&self) -> bool {
        self.listeners().next().is_some()
    }

    fn grabbed(&self) -> bool {
        self.all.iter().any(|listener| listener.grabbing)
    }

    fn is_modifier(&self, keysym: u32) -> bool {
        self.all
            .iter()
            .any(|listener| listener.modifiers.contains(&keysym))
    }

    fn grabs(&self, keysym: u32, state: u32) -> bool {
        self.all.iter().any(|listener| {
            listener
                .keystrokes
                .iter()
                .any(|(grabbed, modifiers)| *grabbed == keysym && *modifiers == state)
        })
    }
}

fn lock(listeners: &Mutex<Listeners>) -> MutexGuard<'_, Listeners> {
    listeners.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Monitor {
    listeners: Arc<Mutex<Listeners>>,
}

pub const SCREEN_READER_NAME: &str = "org.gnome.Orca.KeyboardMonitor";

fn denied() -> zbus::fdo::Error {
    zbus::fdo::Error::AccessDenied("only the screen reader may monitor the keyboard".to_owned())
}

async fn screen_reader(
    connection: &zbus::Connection,
    header: &Header<'_>,
) -> zbus::fdo::Result<(OwnedUniqueName, u32)> {
    let sender = header.sender().ok_or_else(denied)?;
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let owner = bus
        .get_name_owner(WellKnownName::from_static_str_unchecked(SCREEN_READER_NAME).into())
        .await
        .map_err(|_| denied())?;
    let process = bus
        .get_connection_unix_process_id(sender.clone().into())
        .await
        .map_err(|_| denied())?;
    match owner.as_str() == sender.as_str() {
        true => Ok((owner, process)),
        false => Err(denied()),
    }
}

impl Monitor {
    fn change(
        &self,
        (reader, process): (OwnedUniqueName, u32),
        change: impl FnOnce(&mut Listener),
    ) -> zbus::fdo::Result<()> {
        let mut listeners = lock(&self.listeners);
        if listeners.reader != Some(process) {
            return Err(denied());
        }
        change(listeners.of(&reader));
        Ok(())
    }
}

#[zbus::interface(name = "org.freedesktop.a11y.KeyboardMonitor")]
impl Monitor {
    async fn grab_keyboard(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let reader = screen_reader(connection, &header).await?;
        self.change(reader, |listener| listener.grabbing = true)
    }

    async fn ungrab_keyboard(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let reader = screen_reader(connection, &header).await?;
        self.change(reader, |listener| listener.grabbing = false)
    }

    async fn watch_keyboard(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let reader = screen_reader(connection, &header).await?;
        self.change(reader, |listener| listener.watching = true)
    }

    async fn unwatch_keyboard(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let reader = screen_reader(connection, &header).await?;
        self.change(reader, |listener| listener.watching = false)
    }

    async fn set_key_grabs(
        &self,
        modifiers: Vec<u32>,
        keystrokes: Vec<(u32, u32)>,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> zbus::fdo::Result<()> {
        let reader = screen_reader(connection, &header).await?;
        self.change(reader, |listener| {
            listener.modifiers = modifiers;
            listener.keystrokes = keystrokes;
        })
    }
}

#[derive(Default)]
pub(crate) struct KeyboardMonitor {
    listeners: Arc<Mutex<Listeners>>,
    events: Option<Sender<KeyEvent>>,
    held_modifier: Option<u32>,
    consumed: Vec<u16>,
}

impl KeyboardMonitor {
    pub(crate) fn follow_screen_reader(&mut self, process: Option<u32>) {
        let mut listeners = lock(&self.listeners);
        if listeners.reader != process {
            listeners.reader = process;
            listeners.all.clear();
        }
    }

    pub(crate) fn consumes(&mut self, event: KeyEvent) -> bool {
        let listeners = lock(&self.listeners);
        if !listeners.listening() {
            self.held_modifier = None;
            self.consumed.clear();
            return false;
        }
        let consumed = if event.released {
            let index = self.consumed.iter().position(|code| *code == event.keycode);
            if self.held_modifier == Some(event.keysym) {
                self.held_modifier = None;
            }
            index.map(|index| self.consumed.remove(index)).is_some()
        } else if listeners.is_modifier(event.keysym) {
            self.held_modifier = Some(event.keysym);
            true
        } else {
            listeners.grabbed()
                || self.held_modifier.is_some()
                || listeners.grabs(event.keysym, event.state)
        };
        drop(listeners);
        if consumed && !event.released {
            self.consumed.push(event.keycode);
        }
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
        consumed
    }
}

pub fn serve_keyboard_monitor(connection: &Connection) -> zbus::Result<KeyboardMonitorHandle> {
    let listeners = Arc::new(Mutex::new(Listeners::default()));
    connection.object_server().at(
        PATH,
        Monitor {
            listeners: Arc::clone(&listeners),
        },
    )?;
    connection.request_name(KEYBOARD_MONITOR_NAME)?;
    let departures = DBusProxy::new(connection)?.receive_name_owner_changed()?;
    let forgetting = Arc::clone(&listeners);
    thread::spawn(move || {
        for change in departures {
            if let Ok(args) = change.args()
                && args.new_owner().is_none()
            {
                lock(&forgetting).forget(args.name().as_str());
            }
        }
    });
    let (events, received) = channel::<KeyEvent>();
    let emitting = connection.clone();
    let recipients = Arc::clone(&listeners);
    thread::spawn(move || {
        for event in received {
            let names: Vec<OwnedUniqueName> = lock(&recipients)
                .listeners()
                .map(|listener| listener.name.clone())
                .collect();
            for name in names {
                let emitted = emitting.emit_signal(
                    Some(&name),
                    PATH,
                    INTERFACE,
                    "KeyEvent",
                    &(
                        event.released,
                        event.state,
                        event.keysym,
                        event.unichar,
                        event.keycode,
                    ),
                );
                if let Err(error) = emitted {
                    tracing::debug!("cannot tell assistive technologies about a key: {error}");
                }
            }
        }
    });
    Ok(KeyboardMonitorHandle { listeners, events })
}

pub struct KeyboardMonitorHandle {
    listeners: Arc<Mutex<Listeners>>,
    events: Sender<KeyEvent>,
}

impl State {
    pub(crate) fn monitor_key(&mut self, event: KeyEvent) -> bool {
        self.keyboard_monitor.consumes(event)
    }
}

impl Compositor {
    pub fn monitor_keyboard(&mut self, handle: KeyboardMonitorHandle) {
        self.state.keyboard_monitor = KeyboardMonitor {
            listeners: handle.listeners,
            events: Some(handle.events),
            held_modifier: None,
            consumed: Vec::new(),
        };
        let reader = self.state.assistive.screen_reader.as_ref().map(Child::id);
        self.state.keyboard_monitor.follow_screen_reader(reader);
    }

    /// Trusts `process` as the session's screen reader, as if the compositor had started it.
    pub fn follow_screen_reader(&mut self, process: u32) {
        self.state
            .keyboard_monitor
            .follow_screen_reader(Some(process));
    }
}
