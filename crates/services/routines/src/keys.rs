//! The keys: chords the person gave in Settings, heard through the GlobalShortcuts portal.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use std::time::Instant;

use bande_keyboard::{read_global_shortcuts, write_global_shortcuts};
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
const SAID: Duration = Duration::from_secs(5);

/// The session the portal last made and did not take back, as the activations name it.
type Current = Arc<Mutex<Option<OwnedObjectPath>>>;

/// What can wake the chords: the chords or routines changed, or the portal itself changed
/// hands.
enum Waking {
    Changed,
    Portal,
}

/// What the next wake is; a thing that cannot happen counts as no change.
/// What the next wake is; a moment that passes in silence counts as no change, and a thing
/// that cannot happen counts the same.
fn woke(waking: &Receiver<Waking>) -> Waking {
    match waking.recv_timeout(AGAIN) {
        Ok(waking) => waking,
        Err(_) => Waking::Changed,
    }
}

fn current(heard: &Current) -> MutexGuard<'_, Option<OwnedObjectPath>> {
    heard.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Follows the person's chords: binds the keyed routines through the portal whenever they or
/// their chords change — never for a save that changes nothing — and starts the routine an
/// activation names. The portal changing hands takes its sessions with it: the next wake makes
/// a fresh one and binds it however little the chords changed.
pub fn follow(connection: &Connection, kept: &Arc<Kept>, told: Receiver<()>) {
    let (wake, waking) = channel::<Waking>();
    let forwarded = wake.clone();
    let started = std::thread::Builder::new()
        .name("routines-keys".to_owned())
        .spawn(move || {
            while told.recv().is_ok() {
                if forwarded.send(Waking::Changed).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot follow the routines’ keys: {error}");
        return;
    }
    portal_rises(connection, wake.clone());
    let portal_answers = match answers(connection) {
        Ok(answers) => answers,
        Err(error) => {
            tracing::warn!("cannot hear the portal's answers: {error}");
            return;
        }
    };
    let connection = connection.clone();
    let kept = Arc::clone(kept);
    let started = std::thread::Builder::new()
        .name("routines-chords".to_owned())
        .spawn(move || {
            let mut said = false;
            let mut watched = watch_shortcuts(&wake, &mut said);
            let heard: Current = Arc::new(Mutex::new(None));
            if let Err(error) = hear(&connection, Arc::clone(&kept), Arc::clone(&heard)) {
                tracing::warn!("cannot hear the routines’ keys: {error}");
                return;
            }
            let mut session = None;
            let mut bound: Option<Vec<(String, String)>> = None;
            loop {
                if watched.is_none() {
                    watched = watch_shortcuts(&wake, &mut said);
                }
                let wanted = chorded(&kept);
                if wanted.is_empty() {
                    if let Some(old) = session.take() {
                        *current(&heard) = None;
                        bound = None;
                        close(&connection, Some(&old));
                    }
                    woke(&waking);
                    continue;
                }
                if session.is_none() {
                    match make_session(&connection, &portal_answers) {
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
                if bound.as_ref().is_some_and(|bound| *bound == wanted) {
                    if let Waking::Portal = woke(&waking) {
                        *current(&heard) = None;
                        session = None;
                        bound = None;
                    }
                    continue;
                }
                if let Err(error) = bind(&connection, &portal_answers, held, wanted.clone()) {
                    tracing::warn!("cannot bind the routines’ keys: {error}");
                    *current(&heard) = None;
                    bound = None;
                    close(&connection, session.take().as_ref());
                    let _ = waking.recv_timeout(AGAIN);
                    continue;
                }
                bound = Some(wanted);
                if let Waking::Portal = woke(&waking) {
                    *current(&heard) = None;
                    session = None;
                    bound = None;
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot follow the routines’ keys: {error}");
    }
}

/// Wakes the chords thread when the portal changes hands, so a portal that goes away binds
/// again when it comes back.
fn portal_rises(connection: &Connection, wake: Sender<Waking>) {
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
            for came in hands {
                let message = match came {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!("cannot hear the portal changing hands: {error}");
                        continue;
                    }
                };
                let Ok((_, before, after)) =
                    message.body().deserialize::<(String, String, String)>()
                else {
                    continue;
                };
                if after == before {
                    continue;
                }
                if wake.send(Waking::Portal).is_err() {
                    return;
                }
            }
        });
    if let Err(error) = started {
        tracing::warn!("cannot watch the portal: {error}");
    }
}

/// Watches the folder of the global shortcuts, so that a chord given in Settings binds at once;
/// one that cannot be had yet is said once and had at the next wake.
fn watch_shortcuts(wake: &Sender<Waking>, said: &mut bool) -> Option<FolderWatch> {
    let file = bande_xdg::global_shortcuts_file()?;
    let wake = wake.clone();
    let watching = {
        let given = file.clone();
        move |changed: Vec<PathBuf>| {
            if changed.contains(&given) {
                let _ = wake.send(Waking::Changed);
            }
        }
    };
    match FolderWatch::spawn(Changes::Saved, watching) {
        Ok(watch) => watch_folder(file, watch),
        Err(error) => {
            if !*said {
                tracing::warn!("cannot watch the global shortcuts: {error}");
                *said = true;
            }
            None
        }
    }
}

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

/// One answer the portal gave: the request it answers, and what it said.
struct Answer {
    request: OwnedObjectPath,
    code: u32,
    results: HashMap<String, OwnedValue>,
}

/// Listens once for every answer the portal gives, so the chords wait for their own and never
/// longer than a moment for a portal that says nothing.
/// The portal's answers, asked for before the call whose answer they carry.
fn answers(connection: &Connection) -> zbus::Result<Receiver<Answer>> {
    let heard = MessageIterator::for_match_rule(
        MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(DESKTOP)?
            .interface(REQUEST)?
            .member("Response")?
            .build(),
        connection,
        None,
    )?;
    let (telling, told) = channel();
    let started = std::thread::Builder::new()
        .name("routines-answers".to_owned())
        .spawn(move || {
            for came in heard {
                let message = match came {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!("cannot hear the portal's answers: {error}");
                        continue;
                    }
                };
                let (code, results): (u32, HashMap<String, OwnedValue>) =
                    match message.body().deserialize() {
                        Ok(answers) => answers,
                        Err(error) => {
                            tracing::warn!("cannot read one of the portal's answers: {error}");
                            continue;
                        }
                    };
                let Some(request) = message.header().path().map(|path| path.to_owned()) else {
                    continue;
                };
                if telling
                    .send(Answer {
                        request: request.into(),
                        code,
                        results,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    started
        .map(|_| told)
        .map_err(|error| zbus::Error::Failure(error.to_string()))
}

/// The portal's answer for one request, or none when a short time ends without it: a portal
/// that speaks never wedges the chords.
fn answer_for(told: &Receiver<Answer>, of: &ObjectPath) -> Result<Answer, zbus::Error> {
    let until = Instant::now() + SAID;
    loop {
        let left = until.saturating_duration_since(Instant::now());
        match told.recv_timeout(left) {
            Ok(answer) if answer.request.as_str() == of.as_str() => return Ok(answer),
            Ok(_) => continue,
            Err(RecvTimeoutError::Timeout) => {
                return Err(zbus::Error::Failure(
                    "the portal did not say in time".into(),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(zbus::Error::Failure("the portal's answers are gone".into()));
            }
        }
    }
}

fn once() -> Result<String, zbus::Error> {
    bande_intents::token().map_err(|refused| zbus::Error::Failure(refused.message))
}

/// Makes one session with the portal, as `org.bande.Routines`, under tokens nothing else can
/// answer for.
fn make_session(
    connection: &Connection,
    told: &Receiver<Answer>,
) -> Result<OwnedObjectPath, zbus::Error> {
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
    let Answer { code, results, .. } = answer_for(told, &given)?;
    match code {
        0 => results
            .get("session_handle")
            .and_then(|handle| handle.try_clone().ok())
            .and_then(|handle| OwnedObjectPath::try_from(handle).ok())
            .ok_or_else(|| zbus::Error::Failure("the portal gave no session".into())),
        _ => Err(zbus::Error::Failure(
            "the portal would not make a session".into(),
        )),
    }
}

/// The keyed routines: those that hold a chord, with their names.
/// Says the routine's current name in the shared chord store, so the Keyboard pane shows it
/// under the name it goes by; a name that lands without a chord row, or one the disk will not
/// have, is only said.
pub(crate) fn describe_shortcut(token: &str, name: &str) {
    let Some(file) = bande_xdg::global_shortcuts_file() else {
        tracing::warn!("cannot say “{name}” as the name of its chord: there is no store");
        return;
    };
    let said = bande_xdg::change_file(&file, |text| {
        let mut shortcuts = read_global_shortcuts(text);
        let Some(shortcut) = shortcuts
            .iter_mut()
            .find(|shortcut| shortcut.app_id == APP && shortcut.id == token)
        else {
            return Ok(text.to_owned());
        };
        if shortcut.description == name {
            return Ok(text.to_owned());
        }
        shortcut.description = name.to_owned();
        Ok(write_global_shortcuts(&shortcuts))
    });
    if let Err(error) = said {
        tracing::warn!("cannot say the chord’s new name: {error}");
    }
}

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
    told: &Receiver<Answer>,
    session: &OwnedObjectPath,
    shortcuts: Vec<(String, String)>,
) -> Result<(), zbus::Error> {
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
    match answer_for(told, &given)?.code {
        0 => Ok(()),
        _ => Err(zbus::Error::Failure(
            "the portal would not bind the chords".into(),
        )),
    }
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
            for came in told {
                let message = match came {
                    Ok(message) => message,
                    Err(error) => {
                        tracing::warn!("cannot hear a key pressed: {error}");
                        continue;
                    }
                };
                let Some(run) = wants(&message, &heard) else {
                    continue;
                };
                let (connection, kept) = (connection.clone(), kept.clone());
                let started = std::thread::Builder::new()
                    .name("routines-key".to_owned())
                    .spawn(move || answer(&connection, &kept, &run));
                if let Err(error) = started {
                    tracing::warn!("cannot run a routine by its key: {error}");
                }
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

/// The session and routine id `message` carries, taken only when they are the session the
/// portal last gave.
fn wants(message: &Message, heard: &Current) -> Option<(OwnedObjectPath, String)> {
    let Ok((session, id, ..)) =
        message
            .body()
            .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
    else {
        tracing::warn!("cannot read a pressed key: {message:?}");
        return None;
    };
    (current(heard).as_ref() == Some(&session)).then_some((session, id))
}

fn answer(connection: &Connection, kept: &Arc<Kept>, run: &(OwnedObjectPath, String)) {
    let (_, id) = run;
    match fire::starts(kept, connection, id) {
        Ok(()) => {}
        Err(refused) => match kept.one(id) {
            Some(stored) => fire::told(connection, &stored, refused.message),
            None => tracing::warn!("cannot run {id} by its key: {refused}"),
        },
    }
}
