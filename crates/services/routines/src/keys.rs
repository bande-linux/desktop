//! The keys: chords the person gave in Settings, heard through the GlobalShortcuts portal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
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
const APP: &str = "org.bande.Routines";
const AGAIN: Duration = Duration::from_secs(20);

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
            let mut session = None;
            loop {
                if session.is_none() {
                    match make_session(&connection) {
                        Ok(made) => {
                            if let Err(error) = hear(&connection, &kept, made.clone()) {
                                tracing::warn!("cannot hear the routines’ keys: {error}");
                            }
                            session = Some(made);
                        }
                        Err(error) => {
                            tracing::info!("the routines’ keys cannot bind yet: {error}");
                            let _ = waking.recv_timeout(AGAIN);
                            continue;
                        }
                    }
                }
                let failed = session
                    .as_ref()
                    .and_then(|session| bind(&connection, session, chorded(&kept)).err());
                let gone = failed.is_some();
                if let Some(error) = failed {
                    tracing::warn!("cannot bind the routines’ keys: {error}");
                    session = None;
                }
                if session.is_none() {
                    if gone {
                        let _ = waking.recv_timeout(AGAIN);
                    }
                    continue;
                }
                let _ = waking.recv();
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot follow the routines’ keys: {error}");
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

/// Makes one session with the portal, as `org.bande.Routines`.
fn make_session(connection: &Connection) -> Result<OwnedObjectPath, zbus::Error> {
    let answers = MessageIterator::for_match_rule(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(REQUEST)?
            .member("Response")?
            .build(),
        connection,
        None,
    )?;
    let options = HashMap::from([
        ("handle_token".to_owned(), Value::from("routines-keys")),
        ("session_token".to_owned(), Value::from("routines-keys")),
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
    for answer in answers.flatten() {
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
    let Some(text) = bande_xdg::global_shortcuts_file()
        .map(|file| std::fs::read_to_string(&file).map(|text| (file, text)))
        .and_then(Result::ok)
    else {
        return Vec::new();
    };
    read_global_shortcuts(&text.1)
        .into_iter()
        .filter(|shortcut| shortcut.app_id == APP)
        .filter(|shortcut| shortcut.trigger.is_some())
        .filter_map(|shortcut| {
            kept.one(&shortcut.id)
                .filter(|stored| !stored.trashed)
                .map(|stored| (shortcut.id, stored.name))
        })
        .collect()
}

/// Binds the chords the person already gave: the portal never asks, it only names them.
fn bind(
    connection: &Connection,
    session: &OwnedObjectPath,
    shortcuts: Vec<(String, String)>,
) -> Result<(), zbus::Error> {
    if shortcuts.is_empty() {
        return Ok(());
    }
    let wanted: Vec<(String, HashMap<String, Value<'static>>)> = shortcuts
        .into_iter()
        .map(|(id, name)| {
            (
                id,
                HashMap::from([("description".to_owned(), Value::from(name))]),
            )
        })
        .collect();
    let options = HashMap::<String, Value<'static>>::new();
    connection.call_method(
        Some(DESKTOP),
        DESKTOP_PATH,
        Some(SHORTCUTS),
        "BindShortcuts",
        &(session, wanted, "", options),
    )?;
    Ok(())
}

/// Listens for the activations of one session, and starts the routine each names.
fn hear(connection: &Connection, kept: &Arc<Kept>, session: OwnedObjectPath) -> zbus::Result<()> {
    let rule = MatchRule::builder()
        .msg_type(MessageType::Signal)
        .sender(DESKTOP)?
        .interface(SHORTCUTS)?
        .member("Activated")?
        .build();
    let heard = MessageIterator::for_match_rule(rule, connection, None)?;
    let connection = connection.clone();
    let kept = Arc::clone(kept);
    let started = std::thread::Builder::new()
        .name("routines-activated".to_owned())
        .spawn(move || {
            for message in heard.flatten() {
                answer(&message, &connection, &kept, &session);
            }
        });
    started
        .map(|_| ())
        .map_err(|error| zbus::Error::Failure(error.to_string()))
}

fn answer(message: &Message, connection: &Connection, kept: &Arc<Kept>, session: &OwnedObjectPath) {
    let Ok((heard, id, ..)) =
        message
            .body()
            .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
    else {
        return;
    };
    if &heard != session {
        return;
    }
    if let Err(error) = fire::starts(kept, connection, &id) {
        tracing::warn!("cannot run {id} by its key: {error}");
    }
}
