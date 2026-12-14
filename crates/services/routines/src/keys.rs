//! The keys: chords the person gave in Settings, heard through the GlobalShortcuts portal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bande_keyboard::read_global_shortcuts;
use bande_watch::{Changes, FolderWatch};
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::{Message, Type as MessageType};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::fire;
use crate::store::Kept;

const DESKTOP: &str = "org.freedesktop.portal.Desktop";
const DESKTOP_PATH: &str = "/org/freedesktop/portal/desktop";
const SHORTCUTS: &str = "org.freedesktop.portal.GlobalShortcuts";
const REQUEST: &str = "org.freedesktop.portal.Request";
const BUS: &str = "org.freedesktop.DBus";
const APP: &str = "org.bande.Routines";
const AGAIN: Duration = Duration::from_secs(20);

/// The session the portal last made and did not take back, as the activations name it.
type Current = Arc<Mutex<Option<OwnedObjectPath>>>;

fn current(heard: &Current) -> MutexGuard<'_, Option<OwnedObjectPath>> {
    heard.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Follows the person's chords: binds the keyed routines through the portal, again whenever the
/// routines or their chords change, and starts the routine an activation names.
pub fn follow(connection: &Connection, kept: &Arc<Kept>, told: Receiver<()>) {
    let (wake, waking) = channel::<()>();
    let forwarded = wake.clone();
    let started = std::thread::Builder::new()
        .name("routines-keys".to_owned())
        .spawn(move || {
            while told.recv().is_ok() {
                if forwarded.send(()).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot follow the routines’ keys: {error}");
        return;
    }
    portal_rises(connection, wake.clone());
    let shortcuts = bande_xdg::global_shortcuts_file();
    let watched = match (
        shortcuts.clone(),
        FolderWatch::spawn(Changes::Saved, move |changed| {
            if let Some(file) = &shortcuts
                && changed.contains(file)
            {
                let _ = wake.send(());
            }
        }),
    ) {
        (Some(file), Ok(watch)) => watch_folder(file, watch),
        (_, Ok(_)) => None,
        (_, Err(error)) => {
            tracing::warn!("cannot watch the global shortcuts: {error}");
            None
        }
    };
    let connection = connection.clone();
    let kept = Arc::clone(kept);
    let started = std::thread::Builder::new()
        .name("routines-chords".to_owned())
        .spawn(move || {
            let _watch = watched;
            let heard: Current = Arc::new(Mutex::new(None));
            if let Err(error) = hear(&connection, Arc::clone(&kept), Arc::clone(&heard)) {
                tracing::warn!("cannot hear the routines’ keys: {error}");
                return;
            }
            let mut session = None;
            loop {
                if session.is_none() {
                    match make_session(&connection) {
                        Ok(made) => {
                            *current(&heard) = Some(made.clone());
                            session = Some(made);
                        }
                        Err(error) => {
                            tracing::info!("the routines’ keys cannot bind yet: {error}");
                            let _ = waking.recv_timeout(AGAIN);
                            continue;
                        }
                    }
                }
                let Some(held) = session.as_ref() else {
                    continue;
                };
                if let Err(error) = bind(&connection, held, chorded(&kept)) {
                    tracing::warn!("cannot bind the routines’ keys: {error}");
                    *current(&heard) = None;
                    close(&connection, session.take().as_ref());
                    let _ = waking.recv_timeout(AGAIN);
                    continue;
                }
                let _ = waking.recv();
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot follow the routines’ keys: {error}");
    }
}

/// Wakes the chords thread when the portal changes hands, so a portal that goes away binds
/// again when it comes back.
fn portal_rises(connection: &Connection, wake: Sender<()>) {
    let hands = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .interface(BUS)
        .and_then(|rule| rule.member("NameOwnerChanged"))
        .and_then(|rule| rule.add_arg(DESKTOP))
        .and_then(|rule| MessageIterator::for_match_rule(rule.build(), connection, None));
    let hands = match hands {
        Ok(hands) => hands,
        Err(error) => {
            tracing::warn!("cannot watch the portal: {error}");
            return;
        }
    };
    let started = std::thread::Builder::new()
        .name("routines-portal".to_owned())
        .spawn(move || {
            for message in hands.flatten() {
                let Ok((_, before, after)) =
                    message.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                if after == before {
                    continue;
                }
                if wake.send(()).is_err() {
                    return;
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot watch the portal: {error}");
    }
}

/// Watches the folder of the global shortcuts, so that a chord given in Settings binds at once.
fn watch_folder(file: PathBuf, watch: FolderWatch) -> Option<FolderWatch> {
    let Some(folder) = file.parent().map(PathBuf::from) else {
        return Some(watch);
    };
    let wound = std::fs::create_dir_all(&folder)
        .and_then(|()| watch.watch(&folder))
        .map(|()| watch);
    wound
        .map_err(|error| tracing::warn!("cannot watch the global shortcuts: {error}"))
        .ok()
}

/// The portal's answers, asked for before the call whose answer they carry.
fn answers(connection: &Connection) -> zbus::Result<MessageIterator> {
    MessageIterator::for_match_rule(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DESKTOP)?
            .interface(REQUEST)?
            .member("Response")?
            .build(),
        connection,
        None,
    )
}

fn once() -> Result<String, zbus::Error> {
    bande_intents::token().map_err(|refused| zbus::Error::Failure(refused.message))
}

/// Makes one session with the portal, as `org.bande.Routines`, under tokens nothing else can
/// answer for.
fn make_session(connection: &Connection) -> Result<OwnedObjectPath, zbus::Error> {
    let told = answers(connection)?;
    let once = once()?;
    let options = HashMap::from([
        (
            "handle_token".to_owned(),
            Value::from(format!("routines-keys-{once}")),
        ),
        (
            "session_token".to_owned(),
            Value::from(format!("routines-session-{once}")),
        ),
    ]);
    let given = connection.call_method(
        Some(DESKTOP),
        DESKTOP_PATH,
        Some(SHORTCUTS),
        "CreateSession",
        &(options),
    )?;
    let given = given.body();
    let given: ObjectPath = given.deserialize()?;
    for answer in told.flatten() {
        if answer.header().path() != Some(&given) {
            continue;
        }
        let (code, results): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize()?;
        if code != 0 {
            return Err(zbus::Error::Failure(
                "the portal would not make a session".into(),
            ));
        }
        let Some(handle) = results.get("session_handle") else {
            return Err(zbus::Error::Failure("the portal gave no session".into()));
        };
        return OwnedObjectPath::try_from(handle.try_clone()?)
            .map_err(|_| zbus::Error::Failure("the portal gave no session".into()));
    }
    Err(zbus::Error::Failure(
        "the portal would not say the session".into(),
    ))
}

/// The keyed routines: those that hold a chord, with their names.
fn chorded(kept: &Arc<Kept>) -> Vec<(String, String)> {
    let Some(text) = (match bande_xdg::global_shortcuts_file() {
        Some(file) => match std::fs::read_to_string(&file) {
            Ok(text) => Some((file, text)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                tracing::warn!("cannot read the global shortcuts: {error}");
                return Vec::new();
            }
        },
        None => None,
    }) else {
        return Vec::new();
    };
    read_global_shortcuts(&text.1)
        .into_iter()
        .filter(|shortcut| shortcut.app_id == APP)
        .filter(|shortcut| shortcut.trigger.is_some())
        .filter_map(|shortcut| {
            kept.one(&shortcut.id)
                .filter(|stored| !stored.trashed && stored.enabled)
                .map(|stored| (shortcut.id, stored.name))
        })
        .collect()
}

/// Binds the chords the person already gave: the portal never asks, it only names them — and
/// it says whether it took them, under tokens nothing else can answer for.
fn bind(
    connection: &Connection,
    session: &OwnedObjectPath,
    shortcuts: Vec<(String, String)>,
) -> Result<(), zbus::Error> {
    let told = answers(connection)?;
    let wanted: Vec<(String, HashMap<String, Value<'static>>)> = shortcuts
        .into_iter()
        .map(|(id, name)| {
            (
                id,
                HashMap::from([("description".to_owned(), Value::from(name))]),
            )
        })
        .collect();
    let options = HashMap::from([(
        "handle_token".to_owned(),
        Value::from(format!("routines-bind-{}", once()?)),
    )]);
    let given = connection.call_method(
        Some(DESKTOP),
        DESKTOP_PATH,
        Some(SHORTCUTS),
        "BindShortcuts",
        &(session, wanted, "", options),
    )?;
    let given = given.body();
    let given: ObjectPath = given.deserialize()?;
    for answer in told.flatten() {
        if answer.header().path() != Some(&given) {
            continue;
        }
        let (code, _): (u32, HashMap<String, OwnedValue>) = answer.body().deserialize()?;
        return match code {
            0 => Ok(()),
            _ => Err(zbus::Error::Failure(
                "the portal would not bind the chords".into(),
            )),
        };
    }
    Err(zbus::Error::Failure(
        "the portal would not say whether it bound the chords".into(),
    ))
}

/// Listens once for the activations of every session the portal gives this service, and starts
/// the routine the current session names — a session that could not bind is not it.
fn hear(connection: &Connection, kept: Arc<Kept>, heard: Current) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(DESKTOP)?
        .interface(SHORTCUTS)?
        .member("Activated")?
        .build();
    let told = MessageIterator::for_match_rule(rule, connection, None)?;
    let connection = connection.clone();
    let started = std::thread::Builder::new()
        .name("routines-activated".to_owned())
        .spawn(move || {
            for message in told.flatten() {
                answer(&message, &connection, &kept, &heard);
            }
        });
    started
        .map(|_| ())
        .map_err(|error| zbus::Error::Failure(error.to_string()))
}

/// Ends a session the portal gave but will not take chords on.
fn close(connection: &Connection, session: Option<&OwnedObjectPath>) {
    if let Some(session) = session
        && let Err(error) = connection.call_method(
            Some(DESKTOP),
            DESKTOP_PATH,
            Some(SHORTCUTS),
            "Close",
            &(session),
        )
    {
        tracing::warn!("cannot end a session that would not bind: {error}");
    }
}

fn answer(message: &Message, connection: &Connection, kept: &Arc<Kept>, heard: &Current) {
    let Ok((session, id, ..)) =
        message
            .body()
            .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
    else {
        return;
    };
    if current(heard).as_ref() != Some(&session) {
        return;
    }
    match fire::starts(kept, connection, &id) {
        Ok(()) => {}
        Err(refused) => match kept.one(&id) {
            Some(stored) => fire::told(connection, &stored, refused.message),
            None => tracing::warn!("cannot run {id} by its key: {refused}"),
        },
    }
}
