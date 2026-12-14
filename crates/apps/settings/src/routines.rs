//! The Routines pane: the person's intents that run by themselves, at a time or by a key.

use std::collections::HashMap;
use std::sync::mpsc::{self, Sender};

use bande_datetime::{DateFormats, local_zone};
use bande_intents::{Client, Dict, Effect, Manifests, Reason, Refusal, text};
use bande_keyboard::{
    GlobalShortcut, Trigger, assign, read_global_shortcuts, write_global_shortcuts,
};
use bande_l10n::tr;
use bande_settings_panes::PaneId;
use bande_toolkit::ui::{
    Axis, Button, PopUpButton, ShortcutField, Stack, TextField, Toggle, Widget,
};
use bande_toolkit::{Spacing, TextRole};
use serde_json::{Map, Value as Given, json};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

use crate::follow::{Update, Updates, spawn};
use crate::pages::{Widgets, boxed, muted_row};
use crate::view::{Anchor, Detail, Intent, SettingsView, intent};
use crate::widgets::{Card, HEADER_SYMBOL, Header, Row, Text, Tone};

const BUS: &str = "org.bande.Routines";
const APP: &str = "org.bande.Routines";
const PROPERTIES: [&str; 7] = ["name", "enabled", "missed", "tile", "steps", "at", "every"];
/// What a new routine may repeat by, as the RFC 5545 rules the intent names; the first runs once.
const REPEATS: [&str; 4] = ["", "FREQ=DAILY", "FREQ=WEEKLY", "FREQ=MONTHLY"];
const NEW_NAME: &str = "new-routine-name";
const ADD: &str = "add-routine";
const MOST: u32 = 100;

/// One routine as the pane shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Routine {
    pub token: String,
    pub name: String,
    pub enabled: bool,
    pub missed: bool,
    pub tile: bool,
    pub steps: Vec<String>,
    /// When it first fires, as it was given.
    pub at: Option<String>,
    pub every: Option<String>,
    pub key: Option<Trigger>,
}

/// One intent a new routine may run as its single step.
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub id: String,
    pub label: String,
    pub critical: bool,
    pub parameters: Vec<Asked>,
}

/// One value a new routine's step takes: `name` is what its intent calls it, `said` is what
/// the person sees, `must` says the step cannot go without it.
#[derive(Debug, Clone, PartialEq)]
pub struct Asked {
    pub must: bool,
    pub name: String,
    pub said: String,
    pub kind: bande_intents::Kind,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RoutinesState {
    /// Whether the routines service is installed on this computer.
    pub installed: bool,
    pub routines: Vec<Routine>,
    /// The intents a new routine may run as its one step.
    pub offered: Vec<Step>,
    /// What each intent is called, by its id, as its routine's page shows it.
    pub labels: HashMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RoutinesCommand {
    Refresh,
    Create(NewRoutine, Step),
    SetEnabled {
        token: String,
        enabled: bool,
    },
    Change(RoutineChange),
    Start(String),
    Trash(String),
    SetKey {
        token: String,
        name: String,
        key: Option<Trigger>,
        /// What routines are in the trash: their chords are given back while they are there.
        trashed: Vec<String>,
    },
}

/// What is typed into New Routine… before it is added.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewRoutine {
    pub name: String,
    pub at: String,
    pub every: usize,
    pub step: usize,
    pub values: Vec<String>,
    pub tile: bool,
    pub unattended: bool,
}

impl NewRoutine {
    pub fn step(&self, offered: &[Step]) -> Option<Step> {
        offered.get(self.step).cloned()
    }
}

/// One change asked on a routine's page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutineChange {
    /// The time it fires from then on, and how it repeats.
    Fire {
        token: String,
        at: String,
        every: Option<usize>,
    },
    Tile {
        token: String,
        on: bool,
    },
    Missed {
        token: String,
        on: bool,
    },
}

/// Whether a value for the parameter can be typed into the New Routine form as plain text.
fn plain(kind: &bande_intents::Kind) -> bool {
    !matches!(
        kind,
        bande_intents::Kind::Ref { .. }
            | bande_intents::Kind::List { .. }
            | bande_intents::Kind::Rows
            | bande_intents::Kind::RichText
            | bande_intents::Kind::Picture
            | bande_intents::Kind::Location
            | bande_intents::Kind::Address
    )
}

/// The intents a new routine may run: those that change something, whose values can all be typed.
fn offered(manifests: &Manifests) -> Vec<Step> {
    let mut offered = Vec::new();
    for manifest in manifests.iter() {
        for (id, definition) in &manifest.intents {
            if id.starts_with("routines.")
                || definition.only_reads()
                || !definition
                    .parameters
                    .iter()
                    .all(|parameter| plain(&parameter.kind))
            {
                continue;
            }
            offered.push(Step {
                id: id.to_owned(),
                label: manifest.label(&definition.title),
                critical: definition
                    .effects
                    .iter()
                    .any(|effect| matches!(effect, Effect::Critical)),
                parameters: definition
                    .parameters
                    .iter()
                    .map(|parameter| Asked {
                        must: parameter.required,
                        name: parameter.name.to_owned(),
                        said: match parameter.description.is_empty() {
                            true => parameter.name.to_owned(),
                            false => parameter.description.to_owned(),
                        },
                        kind: parameter.kind.clone(),
                    })
                    .collect(),
            });
        }
    }
    offered
}

/// Performs the intent `id` with the given values, which its definition takes or refuses.
fn perform(client: &Client, manifests: &Manifests, id: &str, values: &Given) -> Result<(), String> {
    client
        .perform_json(manifests, id, values)
        .map(drop)
        .map_err(|refusal| refusal.message)
}

fn reference(token: &str) -> String {
    format!("routines.routine:{token}")
}

/// The instant the person typed as a first fire, in their formats; an empty field is none,
/// and one that is not a date and time in their formats is refused.
fn fires(formats: &DateFormats, given: &str) -> Result<Option<String>, String> {
    let text = given.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let refused = || tr!("Enter it as 2027-01-01 09:00");
    let mut halves = text.split_whitespace();
    let (Some(date_text), Some(time_text)) = (halves.next(), halves.next()) else {
        return Err(refused());
    };
    let time = formats.parse_time(time_text).ok_or_else(refused)?;
    let date = formats
        .parse_date(date_text)
        .and_then(|date| date.to_zoned(local_zone()).ok())
        .ok_or_else(refused)?;
    date.with()
        .time(time)
        .build()
        .map(|at| Some(at.to_string()))
        .map_err(|_| refused())
}

/// The one JSON object that holds the chosen step's values.
fn step_values(values: &[String], parameters: &[Asked]) -> String {
    serde_json::to_string(
        &values
            .iter()
            .zip(parameters)
            .filter(|(given, _)| !given.trim().is_empty())
            .map(|(given, asked)| {
                (
                    asked.name.to_owned(),
                    asked
                        .kind
                        .word_to_json(given.trim())
                        .unwrap_or(Given::String(given.clone())),
                )
            })
            .collect::<Map<String, Given>>(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!("the step's values cannot be held: {error}");
        "{}".to_owned()
    })
}

/// The chord rows of this app whose routine is not among `ours`: their routines are in the
/// trash, so nothing of theirs is held.
pub(crate) fn trashed_chords(ours: &[String]) -> Vec<String> {
    bound()
        .into_iter()
        .filter(|shortcut| shortcut.app_id == APP && !ours.contains(&shortcut.id))
        .map(|shortcut| shortcut.id)
        .collect()
}

fn bound() -> Vec<GlobalShortcut> {
    match bande_xdg::global_shortcuts_file() {
        Some(file) => match std::fs::read_to_string(&file) {
            Ok(text) => read_global_shortcuts(&text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => {
                tracing::warn!("cannot read the global shortcuts: {error}");
                Vec::new()
            }
        },
        None => Vec::new(),
    }
}

/// Writes the chord that runs the routine, in the store the Keyboard pane shows. The chords of
/// routines in the trash do not hold anything back — they are only blanked for the asking and
/// given back whole, so putting a routine back restores its key whole.
fn set_key(
    token: &str,
    name: &str,
    key: Option<Trigger>,
    trashed: &[String],
) -> Result<(), String> {
    let Some(file) = bande_xdg::global_shortcuts_file() else {
        return Err(tr!("The key cannot be kept"));
    };
    bande_xdg::change_file(&file, |text| {
        let mut shortcuts = read_global_shortcuts(text);
        let mut in_trash: Vec<(usize, Option<Trigger>)> = Vec::new();
        for (at, shortcut) in shortcuts.iter_mut().enumerate() {
            if shortcut.app_id == APP && shortcut.id != token && trashed.contains(&shortcut.id) {
                in_trash.push((at, shortcut.trigger.take()));
            }
        }
        match shortcuts
            .iter_mut()
            .find(|shortcut| shortcut.app_id == APP && shortcut.id == token)
        {
            Some(shortcut) => shortcut.description = name.to_owned(),
            None => shortcuts.push(GlobalShortcut {
                app_id: APP.to_owned(),
                id: token.to_owned(),
                description: name.to_owned(),
                trigger: None,
            }),
        }
        let given = assign(&mut shortcuts, APP, token, key);
        for (at, chord) in in_trash {
            if given && chord == key {
                continue;
            }
            shortcuts[at].trigger = chord;
        }
        match given {
            true => Ok(write_global_shortcuts(&shortcuts)),
            false => Err(std::io::Error::other(tr!(
                "Another shortcut already holds those keys, or the chord cannot be given"
            ))),
        }
    })
    .map_err(|error| format!("{}: {error}", tr!("The key cannot be kept")))
}

fn carry_out(
    client: &Client,
    manifests: &Manifests,
    command: &RoutinesCommand,
) -> Result<(), String> {
    match command {
        RoutinesCommand::Refresh => Ok(()),
        RoutinesCommand::Create(form, step) => {
            let mut values = json!({
                "name": form.name.trim(),
                "missed": false,
                "tile": form.tile,
                "steps": [step.id],
                "arguments": [step_values(&form.values, &step.parameters)],
            });
            if let Some(at) = fires(&DateFormats::for_language(), &form.at)? {
                values["at"] = json!(at);
            }
            if let Some(rule) = REPEATS.get(form.every).filter(|rule| !rule.is_empty()) {
                values["every"] = json!(rule);
            }
            if form.unattended && !step.critical {
                values["unattended"] = json!(["1"]);
            }
            perform(client, manifests, "routines.create", &values)
        }
        RoutinesCommand::SetEnabled { token, enabled } => perform(
            client,
            manifests,
            "routines.set_enabled",
            &json!({ "routine": reference(token), "enabled": enabled }),
        ),
        RoutinesCommand::Change(change) => match change {
            RoutineChange::Fire { token, at, every } => {
                let mut values = json!({
                    "routine": reference(token),
                });
                if let Some(rule) = every.and_then(|every| REPEATS.get(every)) {
                    values["every"] = json!(rule);
                }
                if let Some(fires) = fires(&DateFormats::for_language(), at)? {
                    values["at"] = json!(fires);
                }
                perform(client, manifests, "routines.update", &values)
            }
            RoutineChange::Tile { token, on } => perform(
                client,
                manifests,
                "routines.update",
                &json!({ "routine": reference(token), "tile": on }),
            ),
            RoutineChange::Missed { token, on } => perform(
                client,
                manifests,
                "routines.update",
                &json!({ "routine": reference(token), "missed": on }),
            ),
        },
        RoutinesCommand::Start(token) => perform(
            client,
            manifests,
            "routines.start",
            &json!({ "routine": reference(token) }),
        ),
        RoutinesCommand::Trash(token) => perform(
            client,
            manifests,
            "routines.trash",
            &json!({ "routine": reference(token) }),
        ),
        RoutinesCommand::SetKey {
            token,
            name,
            key,
            trashed,
        } => set_key(token, name, *key, trashed),
    }
}

/// The moment `name` of `record`, as the property carries it — a time in its zone — as the
/// stamp the pane parses.
fn moment(record: &Dict, name: &str) -> Option<String> {
    let text = text(record, name);
    if text.is_empty() {
        return None;
    }
    let parsed = text
        .parse::<jiff::Zoned>()
        .map(|at| at.timestamp())
        .or_else(|_| text.parse::<jiff::Timestamp>())
        .ok()?;
    Some(parsed.to_string())
}

/// The text `name` of `record`, taken only when it is there and not empty.
fn owned(record: &Dict, name: &str) -> Option<String> {
    let text = text(record, name);
    (!text.is_empty()).then(|| text.to_owned())
}

fn each(record: &Dict, name: &str) -> Vec<String> {
    let Some(Value::Array(items)) = record.get(name).map(|value| &**value) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| <&str>::try_from(item).ok())
        .map(str::to_owned)
        .collect()
}

fn flag(record: &Dict, name: &str) -> bool {
    matches!(
        record.get(name).map(|value| &**value),
        Some(Value::Bool(true))
    )
}

/// What every installed intent is called, by its id.
fn labels(manifests: &Manifests) -> HashMap<String, String> {
    let mut labels = HashMap::new();
    for manifest in manifests.iter() {
        for (id, definition) in &manifest.intents {
            labels.insert(id.to_owned(), manifest.label(&definition.title));
        }
    }
    labels
}

fn read(client: &Client) -> Result<Vec<Routine>, Refusal> {
    let first = found(client);
    if let Err(refused) = &first
        && refused.reason == Reason::NotFound
    {
        return found(client);
    }
    first
}

/// One read: the most it can race is another program taking a routine away between the lists,
/// in which case this asks again once at the caller.
fn found(client: &Client) -> Result<Vec<Routine>, Refusal> {
    let mut references = Vec::new();
    let mut cursor = String::new();
    loop {
        let found = client.find(BUS, "routines.find", &Dict::new(), &cursor, MOST)?;
        references.extend(found.things.iter().filter_map(|thing| {
            let reference = text(thing, "reference").to_owned();
            (!reference.is_empty()).then_some(reference)
        }));
        if found.cursor.is_empty() {
            break;
        }
        cursor = found.cursor;
    }
    if references.is_empty() {
        return Ok(Vec::new());
    }
    let properties: Vec<String> = PROPERTIES.iter().map(|of| of.to_string()).collect();
    let records = client.get(BUS, "routines.get", &references, &properties, &Dict::new())?;
    let keyed = bound()
        .into_iter()
        .filter(|shortcut| shortcut.app_id == APP)
        .map(|shortcut| (shortcut.id, shortcut.trigger))
        .collect::<Vec<_>>();
    Ok(references
        .into_iter()
        .zip(records)
        .map(|(reference, record)| {
            let token = reference.rsplit(':').next().unwrap_or_default().to_owned();
            Routine {
                token: token.clone(),
                name: owned(&record, "name").unwrap_or_default(),
                enabled: flag(&record, "enabled"),
                missed: flag(&record, "missed"),
                tile: flag(&record, "tile"),
                steps: each(&record, "steps"),
                at: moment(&record, "at"),
                every: owned(&record, "every"),
                key: keyed
                    .iter()
                    .find(|(id, _)| *id == token)
                    .and_then(|(_, trigger)| *trigger),
            }
        })
        .collect())
}

/// Whether the routines service can be started, or whether the bus cannot say yet.
fn installed(connection: &Connection) -> Option<bool> {
    let names = zbus::blocking::fdo::DBusProxy::new(connection)
        .and_then(|bus| bus.list_activatable_names().map_err(zbus::Error::from));
    names
        .map(|names| names.iter().any(|name| name.as_str() == BUS))
        .ok()
}

/// Follows the routines the service says changed, so the pane reads them again; whether this
/// holds says the service was not up yet, in which case `Refresh` comes again in a moment.
fn follow_changes(client: &Client, refresh: Sender<RoutinesCommand>) -> bool {
    match client.subscribe(BUS, "routines.changed") {
        Ok(heard) => {
            spawn("routines-changed", move || {
                while heard.next().is_some() {
                    if refresh.send(RoutinesCommand::Refresh).is_err() {
                        return;
                    }
                }
            });
            true
        }
        Err(error) => {
            tracing::warn!("cannot follow the routines' changes yet: {error}");
            let refresh = refresh.clone();
            spawn("routines-again", move || {
                std::thread::sleep(std::time::Duration::from_secs(20));
                let _ = refresh.send(RoutinesCommand::Refresh);
            });
            false
        }
    }
}

pub fn follow_routines(session: &Connection, updates: Updates) -> Sender<RoutinesCommand> {
    let (sender, receiver) = mpsc::channel();
    let session = session.clone();
    let worker = sender.clone();
    let _ = sender.send(RoutinesCommand::Refresh);
    spawn("routines", move || {
        let manifests = Manifests::installed();
        let mut client = None;
        let mut following = false;
        while let Ok(first) = receiver.recv() {
            if client.is_none() {
                match installed(&session) {
                    Some(false) => {
                        updates.send(Update::Routines(RoutinesState::default()));
                        for command in std::iter::once(first).chain(receiver.try_iter()) {
                            drop(command);
                        }
                        continue;
                    }
                    None => {
                        tracing::warn!("cannot say yet whether the routines service is there");
                        let again = worker.clone();
                        spawn("routines-there", move || {
                            std::thread::sleep(std::time::Duration::from_secs(20));
                            let _ = again.send(RoutinesCommand::Refresh);
                        });
                        for command in std::iter::once(first).chain(receiver.try_iter()) {
                            drop(command);
                        }
                        continue;
                    }
                    Some(true) => {}
                }
            }
            let client = client.get_or_insert_with(|| Client::new(&session));
            if !following {
                following = follow_changes(client, worker.clone());
            }
            for command in std::iter::once(first).chain(receiver.try_iter()) {
                if let Err(message) = carry_out(client, &manifests, &command) {
                    updates.send(Update::PaneFailed(PaneId::Routines, message));
                }
            }
            let state = match read(client) {
                Ok(routines) => RoutinesState {
                    installed: true,
                    routines,
                    offered: offered(&manifests),
                    labels: labels(&manifests),
                },
                Err(error) => {
                    updates.send(Update::PaneFailed(
                        PaneId::Routines,
                        crate::failure::sentence(
                            &zbus::Error::Failure(error.message),
                            bande_l10n::text!("Routines"),
                        ),
                    ));
                    continue;
                }
            };
            if !updates.send(Update::Routines(state)) {
                break;
            }
        }
    });
    sender
}

fn repeat(rule: Option<&str>) -> Option<String> {
    match rule {
        Some("FREQ=DAILY") => Some(tr!("every day")),
        Some("FREQ=WEEKLY") => Some(tr!("every week")),
        Some("FREQ=MONTHLY") => Some(tr!("every month")),
        other => other.map(str::to_owned),
    }
}

/// The popup place of the rule `every` among the choices the pane offers.
fn place_of(every: Option<&str>) -> usize {
    match every {
        None => 0,
        Some(every) => REPEATS
            .iter()
            .position(|rule| *rule == every)
            .unwrap_or_else(|| repeats(Some(every)).len() - 1),
    }
}

/// The repeats the pane offers for the rule the routine has: the four set ones, and, when its
/// rule is none of them, one that says only this: as it already does.
fn repeats(every: Option<&str>) -> Vec<String> {
    let mut labels = [
        tr!("One time"),
        tr!("Every day"),
        tr!("Every week"),
        tr!("Every month"),
    ]
    .to_vec();
    if every.is_some_and(|rule| REPEATS.iter().position(|kept| *kept == rule).is_none()) {
        labels.push(tr!("As it already does"));
    }
    labels
}

impl SettingsView {
    fn routine_detail(&self, routine: &Routine) -> String {
        let formats = self.date_formats();
        let mut parts: Vec<String> = (!routine.enabled)
            .then(|| tr!("Off"))
            .into_iter()
            .chain(
                routine
                    .at
                    .as_deref()
                    .and_then(|at| {
                        let parsed = at.parse::<jiff::Timestamp>().ok();
                        if parsed.is_none() {
                            tracing::warn!("cannot show when “{name}” fires", name = routine.name);
                        }
                        parsed
                    })
                    .map(|at| formats.date_time(&at.to_zoned(local_zone()), true))
                    .map(|when| match repeat(routine.every.as_deref()) {
                        Some(each) => tr!("{each} from {when}", each = each, when = when),
                        None => tr!("at {when}", when = when),
                    }),
            )
            .chain(routine.key.map(|key| tr!("key {keys}", keys = key.keys())))
            .chain(routine.tile.then(|| tr!("tile")))
            .collect();
        if parts.is_empty() {
            parts.push(tr!("Runs from its page"));
        }
        parts.join(" · ")
    }

    pub(crate) fn take_routines(&mut self, state: RoutinesState) {
        let known = self
            .routines
            .as_ref()
            .map(|known| known.routines.clone())
            .unwrap_or_default();
        if let Some(wanted) = self.routine_wanted.clone()
            && state.routines.iter().any(|fresh| {
                fresh.name == wanted && !known.iter().any(|kept| kept.token == fresh.token)
            })
        {
            self.routine_wanted = None;
            self.new_routine = None;
        }
        if let Some(Detail::Routine(token)) = &self.detail
            && !state.routines.iter().any(|routine| &routine.token == token)
        {
            self.detail = None;
        }
        if let Some(Detail::Routine(token)) = &self.detail
            && self.routine_repeat == self.routine_repeat_kept
            && let Some(open) = state
                .routines
                .iter()
                .find(|routine| &routine.token == token)
        {
            self.routine_repeat_kept = place_of(open.every.as_deref());
            self.routine_repeat = self.routine_repeat_kept;
        }
        self.routines = Some(state);
    }

    pub(crate) fn ask_new_routine(&mut self, asking: bool) {
        self.new_routine = asking.then(|| self.sized(NewRoutine::default()));
        self.focus_next = Some(Anchor::Item(if asking { NEW_NAME } else { ADD }.to_owned()));
    }

    /// One form whose typed values are held for the step it offers, from the first step on.
    fn sized(&self, form: NewRoutine) -> NewRoutine {
        let step = self
            .routines
            .as_ref()
            .and_then(|state| form.step(&state.offered));
        let mut form = form;
        if let Some(step) = step {
            form.values = vec![String::new(); step.parameters.len()];
        }
        form
    }

    pub(crate) fn new_routine_field(&mut self, intent: Intent) -> bool {
        let Some(form) = self.new_routine.as_mut() else {
            return false;
        };
        if let Some(state) = self.routines.as_ref()
            && let Intent::NewRoutineStep(at) = &intent
            && let Some(step) = form.step(&state.offered)
            && *at != form.step
        {
            form.values = vec![String::new(); step.parameters.len()];
            form.step = *at;
            return true;
        }
        match intent {
            Intent::NewRoutineName(name) => form.name = name,
            Intent::NewRoutineAt(at) => form.at = at,
            Intent::NewRoutineEvery(every) => form.every = every,
            Intent::NewRoutineValue { at, text } => {
                if let Some(given) = form.values.get_mut(at) {
                    *given = text;
                }
            }
            Intent::NewRoutineTile(on) => form.tile = on,
            Intent::NewRoutineUnattended(on) => form.unattended = on,
            _ => return false,
        }
        true
    }

    pub(crate) fn add_routine(&mut self) {
        let Some(form) = self.new_routine.clone() else {
            return;
        };
        let Some(step) = self
            .routines
            .as_ref()
            .and_then(|state| form.step(&state.offered))
        else {
            tracing::warn!("the step the form offered went away");
            return;
        };
        self.clear_failure();
        self.routine_wanted = Some(form.name.trim().to_owned());
        self.commands
            .push(crate::follow::Command::Routines(RoutinesCommand::Create(
                form, step,
            )));
    }

    pub(crate) fn open_routine(&mut self, token: String) {
        self.clear_failure();
        self.forgetting = None;
        let known = self
            .routines
            .as_ref()
            .and_then(|routines| {
                routines
                    .routines
                    .iter()
                    .find(|routine| routine.token == token)
            })
            .cloned();
        let Some(known) = known else {
            return;
        };
        self.routine_when = String::new();
        self.routine_repeat = place_of(known.every.as_deref());
        self.routine_repeat_kept = self.routine_repeat;
        self.detail = Some(Detail::Routine(token));
        self.focus_next = Some(Anchor::Back);
        *self.scroll.borrow_mut() = Default::default();
    }

    pub(crate) fn routine_command(&mut self, command: RoutinesCommand) {
        self.clear_failure();
        self.commands
            .push(crate::follow::Command::Routines(command));
    }

    pub(crate) fn routine_rows(&mut self) -> Widgets {
        let Some(state) = self.routines.clone() else {
            return vec![muted_row(&tr!("Looking for your routines…"))];
        };
        if !state.installed {
            return vec![muted_row(&tr!("Routines need the bande-routines package"))];
        }
        let mut rows = Vec::new();
        for routine in &state.routines {
            let mut open = intent(&self.intents, Intent::OpenRoutine);
            let token = routine.token.clone();
            let detail = self.routine_detail(routine);
            let row = Row::new(
                Text::new(&routine.name, Tone::Primary),
                Some(boxed(bande_toolkit::ui::Label::new("›"))),
            )
            .detail(Text::new(&detail, Tone::Muted).caption())
            .on_activate(move || open(token.clone()));
            rows.push(self.item_row(format!("routine:{}", routine.token), row));
        }
        match self.new_routine.clone() {
            Some(form) => rows.extend(self.new_routine_rows(&form)),
            None => {
                let mut ask = intent(&self.intents, |()| Intent::AskNewRoutine(true));
                let button = Button::new(&tr!("Add Routine…"), move || ask(()));
                self.anchors
                    .push((Anchor::Item(ADD.to_owned()), button.id()));
                let line = match state.routines.is_empty() {
                    true => tr!(
                        "A routine runs an intent by itself: at a time, by a key, or from its tile."
                    ),
                    false => tr!("Another intent that runs by itself"),
                };
                rows.push(boxed(Row::new(
                    Text::new(&line, Tone::Primary),
                    Some(boxed(button)),
                )));
            }
        }
        rows
    }

    fn new_routine_rows(&mut self, form: &NewRoutine) -> Widgets {
        let Some(state) = self.routines.clone() else {
            return Vec::new();
        };
        let offered = state.offered;
        let mut rows = Vec::new();
        let mut name = intent(&self.intents, Intent::NewRoutineName);
        let field = TextField::new(&tr!("Name"), &form.name, move |text| name(text.to_owned()))
            .without_text_checking();
        self.anchors
            .push((Anchor::Item(NEW_NAME.to_owned()), field.id()));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Name"), Tone::Primary),
            Some(boxed(field)),
        )));
        let mut at = intent(&self.intents, Intent::NewRoutineAt);
        let field = TextField::new(&tr!("First fires"), &form.at, move |text| {
            at(text.to_owned())
        })
        .without_text_checking();
        self.anchors
            .push((Anchor::Item("new-routine-at".to_owned()), field.id()));
        rows.push(boxed(
            Row::new(
                Text::new(&tr!("First fires"), Tone::Primary),
                Some(boxed(field)),
            )
            .detail(
                Text::new(
                    &tr!(
                        "Such as 2027-01-01 09:00. Without a time it runs only by its key or tile."
                    ),
                    Tone::Muted,
                )
                .caption(),
            ),
        ));
        let labels = repeats(None);
        let every = intent(&self.intents, Intent::NewRoutineEvery);
        let chosen = PopUpButton::new(
            &tr!("Repeats"),
            &labels,
            form.every.min(labels.len() - 1),
            every,
        );
        self.anchors
            .push((Anchor::Item("new-routine-every".to_owned()), chosen.id()));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Repeats"), Tone::Primary),
            Some(boxed(chosen)),
        )));
        if offered.is_empty() {
            rows.push(muted_row(&tr!(
                "Nothing installed can run by itself in a routine yet"
            )));
        } else {
            let labels: Vec<String> = offered
                .iter()
                .map(|step| {
                    tr!(
                        "{label} ({id})",
                        label = step.label.clone(),
                        id = step.id.clone()
                    )
                })
                .collect();
            let step = intent(&self.intents, Intent::NewRoutineStep);
            let chosen = PopUpButton::new(
                &tr!("What it does"),
                &labels,
                form.step.min(labels.len() - 1),
                step,
            );
            self.anchors
                .push((Anchor::Item("new-routine-step".to_owned()), chosen.id()));
            rows.push(boxed(Row::new(
                Text::new(&tr!("What it does"), Tone::Primary),
                Some(boxed(chosen)),
            )));
            if let Some(step) = form.step(&offered) {
                for (at, asked) in step.parameters.iter().enumerate() {
                    let mut value = intent(&self.intents, move |text: String| {
                        Intent::NewRoutineValue { at, text }
                    });
                    let typed = form.values.get(at).cloned().unwrap_or_default();
                    let shown = match asked.must {
                        true => tr!("{name} (must be given)", name = asked.said),
                        false => asked.said.clone(),
                    };
                    let field = TextField::new(&shown, &typed, move |text| value(text.to_owned()))
                        .without_text_checking();
                    self.anchors
                        .push((Anchor::Item(format!("new-routine-value:{at}")), field.id()));
                    rows.push(boxed(Row::new(
                        Text::new(&shown, Tone::Primary),
                        Some(boxed(field)),
                    )));
                }
            }
        }
        let tile = intent(&self.intents, Intent::NewRoutineTile);
        let shown = Toggle::new(&tr!("Show a tile in Quick Settings"), form.tile, tile);
        self.anchors
            .push((Anchor::Item("new-routine-tile".to_owned()), shown.id()));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Show a tile in Quick Settings"), Tone::Primary),
            Some(boxed(shown)),
        )));
        if form.step(&offered).is_some_and(|step| step.critical) {
            rows.push(boxed(Row::new(
                Text::new(
                    &tr!("This step never runs while no one is there"),
                    Tone::Muted,
                )
                .caption(),
                None,
            )));
        } else {
            let unattended = intent(&self.intents, Intent::NewRoutineUnattended);
            let shown = Toggle::new(
                &tr!("Run the step while no one is there"),
                form.unattended,
                unattended,
            );
            self.anchors.push((
                Anchor::Item("new-routine-unattended".to_owned()),
                shown.id(),
            ));
            rows.push(boxed(Row::new(
                Text::new(&tr!("Run the step while no one is there"), Tone::Primary),
                Some(boxed(shown)),
            )));
        }
        let mut cancel = intent(&self.intents, |()| Intent::AskNewRoutine(false));
        let mut add = intent(&self.intents, |()| Intent::AddRoutine);
        let buttons = Stack::new(
            Axis::Horizontal,
            Spacing::S as f32,
            0.0,
            vec![
                boxed(Button::new(&tr!("Cancel"), move || cancel(())).cancel()),
                {
                    let mut make = Button::new(&tr!("Add"), move || add(())).primary();
                    make.set_enabled(!offered.is_empty());
                    boxed(make)
                },
            ],
        );
        rows.push(boxed(Row::new(
            Text::new(
                &tr!("The values are checked when the routine is added."),
                Tone::Muted,
            )
            .caption(),
            Some(boxed(buttons)),
        )));
        rows
    }

    pub(crate) fn routine_page(&mut self) -> Option<Widgets> {
        let Some(Detail::Routine(token)) = self.detail.clone() else {
            return None;
        };
        let routine = self
            .routines
            .as_ref()?
            .routines
            .iter()
            .find(|routine| routine.token == token)?
            .clone();
        let mut page: Widgets = self.back_button(PaneId::Routines).into_iter().collect();
        let ink = self.ui().context().palette.ink;
        let symbol = self.symbol(PaneId::Routines.symbol(), HEADER_SYMBOL, ink);
        let detail = self.routine_detail(&routine);
        page.push(boxed(Header::new(
            symbol,
            Text::new(&routine.name, Tone::Primary).role(TextRole::Title),
            &detail,
            None,
        )));
        let titled = self
            .routines
            .as_ref()
            .map(|state| state.labels.clone())
            .unwrap_or_default();
        let mut rows = Vec::new();
        let (token2, enabled) = (routine.token.clone(), routine.enabled);
        let set_enabled = intent(&self.intents, move |on: bool| {
            Intent::Routine(RoutinesCommand::SetEnabled {
                token: token2.clone(),
                enabled: on,
            })
        });
        let shown = Toggle::new(&tr!("On"), enabled, set_enabled);
        self.anchors.push((
            Anchor::Item(format!("routine-on:{}", routine.token)),
            shown.id(),
        ));
        rows.push(boxed(Row::new(
            Text::new(&tr!("On"), Tone::Primary),
            Some(boxed(shown)),
        )));
        let mut at = intent(&self.intents, Intent::RoutineWhen);
        let when = self.routine_when.clone();
        let field = TextField::new(&tr!("Fires"), &when, move |text| at(text.to_owned()))
            .without_text_checking();
        self.anchors.push((
            Anchor::Item(format!("routine-when:{}", routine.token)),
            field.id(),
        ));
        rows.push(boxed(
            Row::new(Text::new(&tr!("Fires"), Tone::Primary), Some(boxed(field))).detail(
                Text::new(
                    &tr!("A time such as 2027-01-01 09:00, with how it repeats; empty keeps it as it is."),
                    Tone::Muted,
                )
                .caption(),
            ),
        ));
        let labels = repeats(routine.every.as_deref());
        let every = intent(&self.intents, Intent::RoutineRepeat);
        let shown = PopUpButton::new(
            &tr!("Repeats"),
            &labels,
            self.routine_repeat.min(labels.len() - 1),
            every,
        );
        self.anchors.push((
            Anchor::Item(format!("routine-every:{}", routine.token)),
            shown.id(),
        ));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Repeats"), Tone::Primary),
            Some(boxed(shown)),
        )));
        let every = (self.routine_repeat != self.routine_repeat_kept)
            .then_some(self.routine_repeat.min(labels.len() - 1));
        let change = RoutineChange::Fire {
            token: routine.token.clone(),
            at: self.routine_when.clone(),
            every,
        };
        let mut apply = intent(&self.intents, move |(): ()| {
            Intent::Routine(RoutinesCommand::Change(change.clone()))
        });
        let mut change_when = Button::new(&tr!("Change When"), move || apply(()));
        change_when.set_enabled(!self.routine_when.trim().is_empty() || every.is_some());
        rows.push(boxed(Row::new(
            Text::new(&tr!("The moment it next fires"), Tone::Muted).caption(),
            Some(boxed(change_when)),
        )));
        page.push(boxed(Card::new(rows)));
        let mut rows = Vec::new();
        let (token2, missed) = (routine.token.clone(), routine.missed);
        let mut change = intent(&self.intents, move |on: bool| {
            Intent::Routine(RoutinesCommand::Change(RoutineChange::Missed {
                token: token2.clone(),
                on,
            }))
        });
        let shown = Toggle::new(&tr!("Run once even when it is late"), missed, move |on| {
            change(on)
        });
        self.anchors.push((
            Anchor::Item(format!("routine-missed:{}", routine.token)),
            shown.id(),
        ));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Run once even when it is late"), Tone::Primary),
            Some(boxed(shown)),
        )));
        let (token2, tile) = (routine.token.clone(), routine.tile);
        let mut tile_intent = intent(&self.intents, move |on: bool| {
            Intent::Routine(RoutinesCommand::Change(RoutineChange::Tile {
                token: token2.clone(),
                on,
            }))
        });
        let shown = Toggle::new(&tr!("Show a tile in Quick Settings"), tile, move |on| {
            tile_intent(on)
        });
        self.anchors.push((
            Anchor::Item(format!("routine-tile:{}", routine.token)),
            shown.id(),
        ));
        rows.push(boxed(Row::new(
            Text::new(&tr!("Show a tile in Quick Settings"), Tone::Primary),
            Some(boxed(shown)),
        )));
        page.push(boxed(Card::new(rows)));
        let mut rows = Vec::new();
        let (token2, name) = (routine.token.clone(), routine.name.clone());
        let (routine_token_only, name_for_off) = (routine.token.clone(), routine.name.clone());
        let ours: Vec<String> = self
            .routines
            .as_ref()
            .map(|state| {
                state
                    .routines
                    .iter()
                    .map(|routine| routine.token.clone())
                    .collect()
            })
            .unwrap_or_default();
        let trashed = trashed_chords(&ours);
        let taken: Vec<Trigger> = bound()
            .into_iter()
            .filter(|shortcut| !(shortcut.app_id == APP && shortcut.id == routine.token))
            .filter(|shortcut| !(shortcut.app_id == APP && trashed.contains(&shortcut.id)))
            .filter_map(|shortcut| shortcut.trigger)
            .collect();
        let keys = routine.key.map(Trigger::keys);
        let mut keyed = intent(&self.intents, move |key: Trigger| Intent::KeyOfRoutine {
            token: token2.clone(),
            name: name.clone(),
            key: Some(key),
        });
        let field =
            ShortcutField::new(
                &tr!("Key"),
                keys.as_deref(),
                move |chord| match Trigger::parse(chord)
                    .filter(|trigger| trigger.assignable() && !taken.contains(trigger))
                {
                    Some(trigger) => {
                        keyed(trigger);
                        true
                    }
                    None => false,
                },
            );
        self.anchors.push((
            Anchor::Item(format!("routine-key:{}", routine.token)),
            field.id(),
        ));
        let mut controls: Widgets = Vec::new();
        if routine.key.is_some() {
            let mut turn_off = intent(&self.intents, move |(): ()| Intent::KeyOfRoutine {
                token: routine_token_only.clone(),
                name: name_for_off.clone(),
                key: None,
            });
            controls.push(boxed(Button::new(&tr!("Turn Off"), move || turn_off(()))));
        }
        rows.push(boxed(Row::new(
            Text::new(&tr!("Key"), Tone::Primary),
            Some(boxed(Stack::new(
                Axis::Horizontal,
                Spacing::S as f32,
                0.0,
                std::iter::once(boxed(field)).chain(controls).collect(),
            ))),
        )));
        page.push(boxed(Card::new(rows)));
        let mut rows = Vec::new();
        let token2 = routine.token.clone();
        let mut run = intent(&self.intents, move |()| {
            Intent::Routine(RoutinesCommand::Start(token2.clone()))
        });
        let button = Button::new(&tr!("Run Now"), move || run(())).primary();
        self.anchors.push((
            Anchor::Item(format!("routine-run:{}", routine.token)),
            button.id(),
        ));
        let mut controls = vec![boxed(button)];
        let target = crate::forget::Forget::Routine(routine.token.clone());
        if self.forgetting.as_ref() == Some(&target) {
            rows.push(self.confirm_row(
                &tr!("Remove “{name}”?", name = routine.name.clone()),
                &tr!("It is kept for a while in Activity, where you can bring it back."),
                &tr!("Remove"),
            ));
        } else {
            let mut ask = intent(&self.intents, move |()| {
                Intent::AskForget(Some(target.clone()))
            });
            controls.push(boxed(
                Button::new(&tr!("Remove…"), move || ask(())).destructive(),
            ));
            rows.push(boxed(Row::new(
                Text::new(&tr!("The steps it runs, in order"), Tone::Muted),
                Some(boxed(Stack::new(
                    Axis::Horizontal,
                    Spacing::S as f32,
                    0.0,
                    controls,
                ))),
            )));
        }
        for (at, step) in routine.steps.iter().enumerate() {
            let label = titled.get(step).cloned().unwrap_or_else(|| step.clone());
            rows.push(self.item_row(
                format!("routine-step-{at}:{}", routine.token),
                Row::new(
                    Text::new(
                        &tr!("Step {number}: {label}", number = at + 1, label = label),
                        Tone::Primary,
                    ),
                    None,
                ),
            ));
        }
        page.push(boxed(Card::new(rows)));
        Some(page)
    }
}
