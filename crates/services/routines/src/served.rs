//! What the routines domain serves: the kept routines through the intents it declares.

use std::collections::HashMap;
use std::sync::Arc;

use zbus::blocking::Connection;

use bande_intents::{
    Client, Describe, Dict, Done, Effect, Find, Found, Job, Limits, List, Manifests, Name, Perform,
    Plan, Ref, Refusal, Row, RowKind, Store, Text, Undo, Wanted, token,
};
use bande_l10n::tr;

use crate::intents::{Create, PutBack, Restore, Routine, SetEnabled, Start, Trash, Update};
use crate::store::{Kept, KeptLimits, Stored};

/// The routines of `bande-routines`, served on one connection.
pub struct Routines {
    kept: Arc<Kept>,
    connection: Connection,
}

impl Routines {
    /// The domain over the routines the service keeps, which `run` opens once.
    pub fn domain() -> bande_intents::Domain<Self> {
        bande_intents::Domain::new(|connection: &Connection| {
            Ok(Self {
                kept: crate::opened()?,
                connection: connection.clone(),
            })
        })
        .find::<crate::intents::Find>()
        .get::<crate::intents::Get, Routine>()
        .perform::<Create>()
        .perform::<Update>()
        .perform::<SetEnabled>()
        .perform::<Trash>()
        .perform::<Restore>()
        .perform::<Start>()
        .private::<PutBack>()
    }

    fn served(&self, token: &str) -> Result<Stored, Refusal> {
        self.kept
            .one(token)
            .filter(|stored| !stored.trashed)
            .ok_or_else(|| Refusal::not_found(tr!("There is no routine by that name")))
    }

    /// Calls the other owners as the caller of `limits`.
    fn client(&self, limits: &Limits) -> Result<Client, Refusal> {
        Client::passing(&self.connection, limits)
    }
}

impl Describe<Routine> for Routines {
    fn describe(
        &self,
        routine: &Ref<Routine>,
        _wanted: &Wanted,
        _limits: &Limits,
    ) -> Result<Routine, Refusal> {
        Ok(formed(&self.served(routine.token())?))
    }
}

impl Find<Routines> for crate::intents::Find {
    type Thing = Routine;

    fn find(self, owner: &Routines, _limits: &Limits) -> Result<Found<Routine>, Refusal> {
        let wanted = self
            .text
            .as_ref()
            .map(|text| {
                text.0
                    .split_whitespace()
                    .map(|word| word.to_lowercase())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let references = owner
            .kept
            .all()
            .iter()
            .filter(|stored| !stored.trashed)
            .filter(|stored| {
                wanted
                    .iter()
                    .all(|word| stored.name.to_lowercase().contains(word.as_str()))
            })
            .filter(|stored| self.enabled.is_none_or(|enabled| stored.enabled == enabled))
            .map(|stored| Ref::new(&stored.token))
            .collect();
        Ok(Found::new(references))
    }
}

impl Store for Routines {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let stored = self
            .kept
            .one(token_of(reference))
            .ok_or_else(|| Refusal::not_found(tr!("There is no routine by that name")))?;
        let mut shown = serde_json::Map::new();
        for name in properties {
            let value = match name.as_str() {
                "name" => serde_json::json!(stored.name),
                "enabled" => serde_json::json!(stored.enabled),
                "missed" => serde_json::json!(stored.missed),
                "tile" => serde_json::json!(stored.tile),
                "steps" => serde_json::json!(stored.steps),
                "unattended" => serde_json::json!(stored.unattended),
                "at" => serde_json::json!(stored.at),
                "every" => serde_json::json!(stored.every),
                _ => serde_json::json!(()),
            };
            shown.insert(name.clone(), value);
        }
        serde_json::to_string(&shown).map_err(|error| Refusal::failed(error.to_string()))
    }

    fn recover(&self, _undo: Undo) -> Result<Option<Undo>, Refusal> {
        Ok(None)
    }
}

fn token_of(reference: &str) -> &str {
    reference.rsplit(':').next().unwrap_or_default()
}

/// The routine as the catalogue shows it.
fn formed(stored: &Stored) -> Routine {
    Routine {
        reference: Ref::new(&stored.token),
        title: Name::new(&stored.name),
        name: Some(Name::new(&stored.name)),
        trigger: trigger(stored),
        steps: Some(List(
            stored
                .steps
                .iter()
                .map(|step| Text::from(step.as_str()))
                .collect(),
        )),
        unattended: Some(List(
            stored
                .unattended
                .iter()
                .map(|number| Text::from(number.as_str()))
                .collect(),
        )),
        at: stored
            .at
            .and_then(|at| jiff::Timestamp::from_second(at).ok())
            .map(|at| at.to_zoned(stored.zone())),
        every: stored
            .every
            .as_ref()
            .map(|every| Text::clipped(every.as_str())),
        missed: Some(stored.missed),
        tile: Some(stored.tile),
        enabled: Some(stored.enabled),
        last: stored
            .last
            .and_then(|made| jiff::Timestamp::from_second(made).ok())
            .map(|made| made.to_zoned(stored.zone())),
        by_agent: Some(stored.agent.is_some()),
    }
}

/// When it fires, shown in its zone; nothing when it fires only by its key or tile.
fn trigger(stored: &Stored) -> Option<Text<255>> {
    let at = jiff::Timestamp::from_second(stored.at?).ok()?;
    let shown =
        bande_datetime::DateFormats::from_env().date_time(&at.to_zoned(stored.zone()), false);
    let shown = match stored.every.is_some() {
        true => tr!("Again, from {at}", at = shown),
        false => shown,
    };
    Some(Text::clipped(&shown))
}

/// The whole routine as one text, as a put-back takes it back. What this cannot hold can
/// neither be changed nor undone later, and is not made.
fn earlier(stored: &Stored) -> Result<Text<65536>, Refusal> {
    serde_json::to_string(stored)
        .map_err(|error| Refusal::failed(error.to_string()))
        .and_then(|text| {
            (text.len() <= 65536)
                .then(|| Text::from(text))
                .ok_or_else(|| Refusal::failed(tr!("The earlier routine cannot be kept")))
        })
}

/// What making or running a routine does: a row per step, the strongest effect in it — each
/// step's owner says, by preparing it with these values — and `disrupt` when an agent asked for
/// the change.
fn checked(
    owner: &Routines,
    limits: &Limits,
    kept: Option<&crate::store::KeptLimits>,
    manifests: &Manifests,
    runs: &[String],
    values: &[serde_json::Value],
) -> Result<(Vec<Row>, Vec<Effect>), Refusal> {
    if runs.is_empty() {
        return Err(Refusal::invalid("steps", vec![tr!("at least one intent")]));
    }
    let client = owner.client(limits)?;
    let kept_client = kept
        .filter(|_| limits.agent().is_none())
        .map(|kept| Client::new(&owner.connection).limited(crate::fire::limits_dict(Some(kept))));
    let held = || tr!("one JSON object per step");
    let mut effects = vec![Effect::Change];
    let mut rows = Vec::new();
    for (at, step) in runs.iter().enumerate() {
        let (manifest, definition) = manifests
            .intent(step)
            .ok_or_else(|| Refusal::not_found(tr!("Nothing can do “{step}”", step = step)))?;
        let Some(object) = values.get(at).and_then(|value| value.as_object()) else {
            return Err(Refusal::invalid("arguments", vec![held()]));
        };
        let arguments = definition.arguments_from_json(step, object)?;
        if let Some(kept_client) = &kept_client {
            kept_client.prepare(&manifest.bus, step, &arguments)?;
        }
        let planned = client.prepare(&manifest.bus, step, &arguments)?;
        for effect in &planned.effects {
            if !effects.contains(effect) {
                effects.push(*effect);
            }
        }
        rows.push(Row::new(
            RowKind::Text,
            tr!("Step {number}", number = at + 1),
            manifest.label(&definition.title),
        ));
    }
    if limits.agent().is_some() && !effects.contains(&Effect::Disrupt) {
        effects.push(Effect::Disrupt);
    }
    Ok((rows, effects))
}

impl Perform<Routines> for Create {
    type Prepared = (Stored, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let name = names(self.name)?;
        let manifests = Manifests::installed();
        let steps: Vec<String> = self.steps.0.iter().map(|step| step.0.clone()).collect();
        let arguments = objects(&self.arguments, steps.len())?;
        let unattended = numbered(&self.unattended, steps.len())?;
        let (rows, effects) = checked(owner, limits, None, &manifests, &steps, &arguments)?;
        let at = self.at.as_ref().map(|at| at.timestamp().as_second());
        let zone = self
            .at
            .as_ref()
            .and_then(|at| at.time_zone().iana_name().map(str::to_owned));
        let (at, zone) = at_zone(
            at,
            zone,
            self.every.as_ref().map(|every| every.0.as_str()),
            self.at.is_some(),
        )?;
        let stored = Stored {
            token: token()?,
            name,
            enabled: true,
            trashed: false,
            at,
            zone,
            every: self.every.map(|every| every.0),
            missed: self.missed.unwrap_or_default(),
            tile: self.tile.unwrap_or_default(),
            steps,
            arguments,
            unattended,
            last: None,
            limits: kept_limits(limits)?,
            agent: limits.agent().map(str::to_owned),
        };
        earlier(&stored)?;
        Ok(Plan {
            effects: effects.clone(),
            summary: tr!("New routine “{name}”", name = stored.name),
            rows,
            references: Vec::new(),
            prepared: (stored, effects),
        })
    }

    fn perform(
        (stored, effects): (Stored, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        let undo = Undo::by(Trash {
            routine: Ref::new(&stored.token),
        })?
        .touching(
            &Ref::<Routine>::new(&stored.token),
            &["name", "enabled", "missed", "tile", "steps", "unattended"],
        );
        job.keep(undo.clone())?;
        owner.kept.keep(stored.clone())?;
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::undone_by(formed(&stored), undo))
    }
}

impl Perform<Routines> for Update {
    type Prepared = (Stored, Text<65536>, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let before = owner.served(self.routine.token())?;
        let name = match &self.name {
            Some(name) => names(name.clone())?,
            None => before.name.clone(),
        };
        let manifests = Manifests::installed();
        let steps = match &self.steps {
            Some(steps) => steps.0.iter().map(|step| step.0.clone()).collect(),
            None => before.steps.clone(),
        };
        let arguments = match &self.arguments {
            Some(arguments) => objects(arguments, steps.len())?,
            None => before.arguments.clone(),
        };
        let unattended = match &self.unattended {
            Some(unattended) => numbered(unattended, steps.len())?,
            None if self.steps.is_some() && !before.unattended.is_empty() => {
                return Err(Refusal::invalid(
                    "unattended",
                    vec![tr!("which steps run while no one is there")],
                ));
            }
            None => before.unattended.clone(),
        };
        let kept = kept_limits(limits)?.or(before.limits.clone());
        let (rows, effects) =
            checked(owner, limits, kept.as_ref(), &manifests, &steps, &arguments)?;
        let at = self
            .at
            .as_ref()
            .map(|at| at.timestamp().as_second())
            .or(before.at);
        let zone = match self.at.as_ref() {
            Some(at) => at.time_zone().iana_name().map(str::to_owned),
            None => before.zone.clone(),
        };
        let given = self.at.is_some();
        let every = match self.every {
            Some(every) if every.0.trim().is_empty() => None,
            Some(every) => Some(every.0),
            None => before.every.clone(),
        };
        let (at, zone) = at_zone(at, zone, every.as_deref(), given)?;
        let before_kept = earlier(&before)?;
        let stored = Stored {
            name,
            steps,
            arguments,
            unattended,
            at,
            zone,
            every,
            missed: self.missed.unwrap_or(before.missed),
            tile: self.tile.unwrap_or(before.tile),
            limits: kept,
            agent: limits.agent().map(str::to_owned).or(before.agent.clone()),
            ..before
        };
        earlier(&stored)?;
        Ok(Plan {
            effects: effects.clone(),
            summary: tr!("Change routine “{name}”", name = stored.name),
            rows,
            references: vec![stored.reference()],
            prepared: (stored, before_kept, effects),
        })
    }

    fn perform(
        (stored, before_kept, effects): (Stored, Text<65536>, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        let undo = Undo::by(PutBack {
            routine: Ref::new(&stored.token),
            stored: before_kept,
        })?
        .touching(
            &Ref::<Routine>::new(&stored.token),
            &[
                "name",
                "enabled",
                "missed",
                "tile",
                "steps",
                "unattended",
                "at",
                "every",
            ],
        );
        job.keep(undo.clone())?;
        owner.kept.keep(stored.clone())?;
        crate::keys::describe_shortcut(&stored.token, &stored.name);
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::undone_by(formed(&stored), undo))
    }
}

/// The name of a routine: one line that is not empty.
fn names(text: Text<255>) -> Result<String, Refusal> {
    let name = text.0.trim().to_owned();
    if name.is_empty() {
        return Err(Refusal::invalid(
            "name",
            vec![tr!("one line that is not empty")],
        ));
    }
    Ok(name)
}

/// One JSON object of values per step.
fn objects(
    arguments: &List<Text<65536>, 10>,
    count: usize,
) -> Result<Vec<serde_json::Value>, Refusal> {
    let holds = || tr!("one JSON object per step");
    if arguments.0.len() != count {
        return Err(Refusal::invalid("arguments", vec![holds()]));
    }
    arguments
        .0
        .iter()
        .map(|whole| {
            serde_json::from_str::<serde_json::Value>(&whole.0)
                .ok()
                .filter(|json| json.is_object())
                .ok_or_else(|| Refusal::invalid("arguments", vec![holds()]))
        })
        .collect()
}

/// The numbers of the steps that may run without the person there, spelled from one.
fn numbered(unattended: &List<Text<8>, 10>, count: usize) -> Result<Vec<String>, Refusal> {
    let numbers = unattended
        .0
        .iter()
        .map(|number| number.0.trim().to_owned())
        .collect::<Vec<_>>();
    let wrong = || Refusal::invalid("unattended", vec![tr!("the number of a step, from 1")]);
    for number in &numbers {
        match number.parse::<usize>() {
            Ok(at) if (1..=count).contains(&at) => {}
            _ => return Err(wrong()),
        }
    }
    Ok(numbers)
}

/// The first fire and its zone; a rule needs a first fire. A first fire that is set and
/// already past never comes, so it is refused — unless it repeats, which reaches the times to
/// come from a past start — or was only kept: clearing its repeat takes it too, leaving the
/// routine to run from its key or tile.
fn at_zone(
    at: Option<i64>,
    zone: Option<String>,
    every: Option<&str>,
    given: bool,
) -> Result<(Option<i64>, Option<String>), Refusal> {
    if let Some(every) = every
        && bande_icalendar::Rule::parse(every, &bande_icalendar::Zones::default()).is_none()
    {
        return Err(Refusal::invalid("every", vec![tr!("an RFC 5545 rule")]));
    }
    match (at, every) {
        (Some(at), _) if given && every.is_none() && at < jiff::Timestamp::now().as_second() => {
            Err(Refusal::invalid("at", vec![tr!("a time still to come")]))
        }
        (Some(at), None) if !given && at < jiff::Timestamp::now().as_second() => Ok((None, None)),
        (Some(at), _) => Ok((Some(at), zone)),
        (None, Some(_)) => Err(Refusal::invalid(
            "at",
            vec![tr!("when it fires the first time")],
        )),
        (None, None) => Ok((None, None)),
    }
}

/// What a caller was allowed, kept with a routine an agent made or changed: its agent and the
/// domains it may use, with their effects and containers.
fn kept_limits(limits: &Limits) -> Result<Option<KeptLimits>, Refusal> {
    if limits.agent().is_none() {
        return Ok(None);
    }
    let mut kept = KeptLimits {
        agent: limits.agent().map(str::to_owned),
        ..KeptLimits::default()
    };
    let mut told = limits.encode()?;
    if let Some(domains) = told.remove("domains") {
        let domains = HashMap::<String, Dict>::try_from(domains)
            .map_err(|_| Refusal::failed(tr!("The permissions cannot be kept with the routine")))?;
        for (domain, grant) in domains {
            let kept_domain = domain.clone();
            let entry = kept
                .domains
                .get_or_insert_with(Default::default)
                .entry(domain)
                .or_default();
            let mut grant = grant;
            if let Some(effects) = grant.remove("effects") {
                entry.effects = Vec::<String>::try_from(effects).unwrap_or_else(|error| {
                    tracing::warn!("{kept_domain} keeps no effects: {error}");
                    Vec::new()
                });
            }
            if let Some(within) = grant.remove("within") {
                entry.within = Some(Vec::<String>::try_from(within).unwrap_or_else(|error| {
                    tracing::warn!("{kept_domain} keeps no within: {error}");
                    Vec::new()
                }));
            }
        }
    }
    Ok(Some(kept))
}

impl Perform<Routines> for SetEnabled {
    type Prepared = (Stored, bool, Text<65536>, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let before = owner.served(self.routine.token())?;
        let mut effects = vec![Effect::Change];
        let mut rows = Vec::new();
        if limits.agent().is_some() {
            effects.push(Effect::Disrupt);
        }
        if self.enabled {
            let manifests = Manifests::installed();
            let before_limits = before.limits.clone();
            let (held, planned) = checked(
                owner,
                limits,
                before_limits.as_ref(),
                &manifests,
                &before.steps,
                &before.arguments,
            )?;
            for effect in planned {
                if !effects.contains(&effect) {
                    effects.push(effect);
                }
            }
            rows = held;
        }
        Ok(Plan {
            effects: effects.clone(),
            summary: match self.enabled {
                true => tr!("Turn routine “{name}” on", name = before.name),
                false => tr!("Turn routine “{name}” off", name = before.name),
            },
            rows,
            references: vec![before.reference()],
            prepared: (before.clone(), self.enabled, earlier(&before)?, effects),
        })
    }

    fn perform(
        (before, enabled, earlier, effects): (Stored, bool, Text<65536>, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        let undo = Undo::by(PutBack {
            routine: Ref::new(&before.token),
            stored: earlier,
        })?
        .touching(
            &Ref::<Routine>::new(&before.token),
            &[
                "name",
                "enabled",
                "missed",
                "tile",
                "steps",
                "unattended",
                "at",
                "every",
            ],
        );
        job.keep(undo.clone())?;
        let stored = Stored { enabled, ..before };
        owner.kept.keep(stored.clone())?;
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::undone_by(formed(&stored), undo))
    }
}

impl Perform<Routines> for Trash {
    type Prepared = (Stored, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let before = owner.served(self.routine.token())?;
        let mut effects = vec![Effect::Change];
        if limits.agent().is_some() {
            effects.push(Effect::Disrupt);
        }
        Ok(Plan {
            effects: effects.clone(),
            summary: tr!("Trash routine “{name}”", name = before.name),
            rows: Vec::new(),
            references: vec![before.reference()],
            prepared: (before.clone(), effects),
        })
    }

    fn perform(
        (before, effects): (Stored, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        let undo = Undo::by(Restore {
            routine: Ref::new(&before.token),
        })?
        .touching(
            &Ref::<Routine>::new(&before.token),
            &["name", "enabled", "missed", "tile", "steps", "unattended"],
        );
        job.keep(undo.clone())?;
        let stored = Stored {
            trashed: true,
            ..before
        };
        owner.kept.keep(stored.clone())?;
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::undone_by(formed(&stored), undo))
    }
}

impl Perform<Routines> for Restore {
    type Prepared = (Stored, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let before = owner
            .kept
            .one(self.routine.token())
            .filter(|stored| stored.trashed)
            .ok_or_else(|| Refusal::not_found(tr!("There is no trashed routine by that name")))?;
        let mut effects = vec![Effect::Change];
        if limits.agent().is_some() {
            effects.push(Effect::Disrupt);
        }
        Ok(Plan {
            effects: effects.clone(),
            summary: tr!("Restore routine “{name}”", name = before.name),
            rows: Vec::new(),
            references: vec![before.reference()],
            prepared: (before.clone(), effects),
        })
    }

    fn perform(
        (before, effects): (Stored, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        let undo = Undo::by(Trash {
            routine: Ref::new(&before.token),
        })?
        .touching(
            &Ref::<Routine>::new(&before.token),
            &["name", "enabled", "missed", "tile", "steps", "unattended"],
        );
        job.keep(undo.clone())?;
        let stored = Stored {
            trashed: false,
            ..before
        };
        owner.kept.keep(stored.clone())?;
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::undone_by(formed(&stored), undo))
    }
}

impl Perform<Routines> for Start {
    type Prepared = (Stored, Client);
    type Output = ();

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let stored = owner.served(self.routine.token())?;
        let manifests = Manifests::installed();
        let client = owner.client(limits)?;
        let (rows, effects) = checked(
            owner,
            limits,
            stored.limits.as_ref(),
            &manifests,
            &stored.steps,
            &stored.arguments,
        )?;
        Ok(Plan {
            effects,
            summary: tr!("Run routine “{name}”", name = stored.name),
            rows,
            references: vec![stored.reference()],
            prepared: (stored, client),
        })
    }

    fn perform(
        (stored, client): (Stored, Client),
        owner: &Routines,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        if !owner.kept.takes(&stored.token) {
            return Err(Refusal::failed(tr!("It is already running")));
        }
        let run = crate::fire::run(&stored, &client, &Manifests::installed(), false);
        owner.kept.ends(&stored.token);
        run?;
        Ok(Done::new(()))
    }
}

impl Perform<Routines> for PutBack {
    type Prepared = (Stored, Vec<Effect>);
    type Output = Routine;

    fn prepare(self, owner: &Routines, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let earlier = serde_json::from_str::<Stored>(&self.stored.0)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        if earlier.reference() != self.routine.as_str() {
            return Err(Refusal::not_found(tr!(
                "This is not the routine it said it was"
            )));
        }
        owner.served(self.routine.token())?;
        let manifests = Manifests::installed();
        let kept = earlier.limits.clone();
        let (rows, held) = checked(
            owner,
            limits,
            kept.as_ref(),
            &manifests,
            &earlier.steps,
            &earlier.arguments,
        )?;
        let mut effects = vec![Effect::Change];
        if limits.agent().is_some() {
            effects.push(Effect::Disrupt);
        }
        for effect in held {
            if !effects.contains(&effect) {
                effects.push(effect);
            }
        }
        Ok(Plan {
            effects: effects.clone(),
            summary: tr!("Put routine “{name}” back", name = earlier.name),
            rows,
            references: vec![earlier.reference()],
            prepared: (earlier, effects),
        })
    }

    fn perform(
        (stored, effects): (Stored, Vec<Effect>),
        owner: &Routines,
        job: &Job,
    ) -> Result<Done<Routine>, Refusal> {
        job.still(&effects)?;
        owner.kept.keep(stored.clone())?;
        crate::keys::describe_shortcut(&stored.token, &stored.name);
        job.raise("routines.changed", vec![stored.reference()]);
        Ok(Done::new(formed(&stored)))
    }
}
