//! A routine's fire: its steps run with what it kept of what it was allowed.

use std::sync::Arc;

use jiff::Timestamp;
use zbus::blocking::Connection;
use zbus::zvariant::OwnedValue;

use bande_intents::{Client, Dict, Effect, Manifests, Refusal};
use bande_l10n::tr;
use bande_notify::client::{Request, notify};

use crate::store::{Kept, KeptGrant, KeptLimits, Stored};

/// What counts as missed: one fire more than ten minutes late is one missed run.
const MISSED: i64 = 600;

const AGENTS: &str = "org.bande.Agents";
const AGENTS_PATH: &str = "/org/bande/Agents";

/// A key or a tile started it: the person is there, so its steps run with their allowance — one
/// run at a time.
pub fn starts(kept: &Arc<Kept>, connection: &Connection, token: &str) -> Result<(), Refusal> {
    let stored = kept
        .one(token)
        .filter(|stored| !stored.trashed && stored.enabled)
        .ok_or_else(|| Refusal::not_found(tr!("There is no routine by that name")))?;
    if !kept.takes(&stored.token) {
        return Err(Refusal::failed(tr!("It is already running")));
    }
    let run = (|| {
        held(
            &stored,
            &steps_client(&stored, connection),
            &Manifests::installed(),
        )?;
        run(
            &stored,
            &Client::new(connection),
            &Manifests::installed(),
            false,
        )
    })();
    kept.ends(&stored.token);
    run
}

/// Whether every step still holds, under what its maker was allowed to keep.
fn held(stored: &Stored, client: &Client, manifests: &Manifests) -> Result<(), Refusal> {
    for (at, step) in stored.steps.iter().enumerate() {
        let (manifest, definition) = manifests
            .intent(step)
            .ok_or_else(|| Refusal::failed(tr!("Nothing can do “{step}”", step = step)))?;
        let Some(object) = stored.arguments.get(at).and_then(|json| json.as_object()) else {
            return Err(Refusal::failed(tr!(
                "“{step}” was not given its values",
                step = manifest.label(&definition.title)
            )));
        };
        let arguments = definition.arguments_from_json(step, object)?;
        client.prepare(&manifest.bus, step, &arguments)?;
    }
    Ok(())
}

/// Its time arrived. The timer entry is already taken; the next run is armed before this runs,
/// and what an agent made stays off while that agent is stopped: it can keep nothing of what it
/// was allowed without it.
pub fn arrives(kept: &Arc<Kept>, connection: &Connection, token: &str, when: Timestamp) {
    let stored = match kept.one(token) {
        Some(stored) if stored.enabled && !stored.trashed => stored,
        _ => return,
    };
    if !kept.takes(token) {
        tracing::info!("“{}” omits its run: it still runs", stored.name);
        if let Err(error) = kept.armed(token) {
            tracing::warn!("cannot arm the next run of “{}”: {error}", stored.name);
        }
        return;
    }
    if let Some(agent) = &stored.agent
        && !agent_running(connection, agent)
    {
        tracing::info!("“{}” does not run: {agent} is stopped", stored.name);
        told(
            connection,
            &stored,
            tr!("It did not run: {agent} is stopped.", agent = agent),
        );
        if let Err(error) = kept.armed(token) {
            tracing::warn!("cannot arm the next run of “{}”: {error}", stored.name);
        }
        kept.ends(token);
        return;
    }
    let behind = Timestamp::now().as_second() - when.as_second();
    if behind > MISSED && !stored.missed {
        told(
            connection,
            &stored,
            tr!("It did not run: it is more than ten minutes late."),
        );
        if let Err(error) = kept.armed(token) {
            tracing::warn!("cannot arm the next run of “{}”: {error}", stored.name);
        }
        kept.ends(token);
        return;
    }
    if let Err(error) = kept.fired(token, Timestamp::now().as_second()) {
        tracing::warn!("cannot say this run happened: {error}");
        if let Err(error) = kept.armed(token) {
            tracing::warn!("cannot arm the next run of “{}”: {error}", stored.name);
        }
    }
    let run = run(
        &stored,
        &steps_client(&stored, connection),
        &Manifests::installed(),
        true,
    );
    kept.ends(token);
    if let Err(error) = run {
        tracing::warn!("cannot run “{}”: {}", stored.name, error.message);
        told(connection, &stored, error.message);
    }
}

/// The steps of `stored`, in order; a fire without the person only runs what the person chose.
pub fn run(
    stored: &Stored,
    client: &Client,
    manifests: &Manifests,
    unattended: bool,
) -> Result<(), Refusal> {
    let chosen = stored.unattended_steps();
    for (at, step) in stored.steps.iter().enumerate() {
        one(stored, client, manifests, at, step, &chosen, unattended)?;
    }
    Ok(())
}

/// One step of `stored`. Without the person there, what would send, disturb or act
/// critically never runs on its own; what an agent made cannot send or disturb at all in that
/// moment, whatever it was allowed to choose, while the person's own runs what they chose.
fn one(
    stored: &Stored,
    client: &Client,
    manifests: &Manifests,
    at: usize,
    step: &str,
    chosen: &[usize],
    unattended: bool,
) -> Result<(), Refusal> {
    let (manifest, definition) = manifests
        .intent(step)
        .ok_or_else(|| Refusal::failed(tr!("Nothing can do “{step}”", step = step)))?;
    let Some(object) = stored.arguments.get(at).and_then(|json| json.as_object()) else {
        return Err(Refusal::failed(tr!(
            "“{step}” was not given its values",
            step = manifest.label(&definition.title)
        )));
    };
    let arguments = definition.arguments_from_json(step, object)?;
    let planned = client.prepare(&manifest.bus, step, &arguments)?;
    if unattended {
        let theirs = stored.agent.is_some();
        let gated = planned.effects.contains(&Effect::Critical)
            || planned
                .effects
                .iter()
                .any(|effect| matches!(effect, Effect::Send | Effect::Disrupt))
                && (theirs || !chosen.contains(&(at + 1)));
        if gated {
            return Err(Refusal::failed(tr!(
                "“{step}” waits for the person to be there",
                step = manifest.label(&definition.title)
            )));
        }
    }
    client.perform(planned)?;
    Ok(())
}

/// What the routine kept of what its maker was allowed, spent on its steps; nothing for the
/// person's own, which is simply allowed.
fn steps_client(stored: &Stored, connection: &Connection) -> Client {
    Client::new(connection).limited(limits_dict(stored.limits.as_ref()))
}

pub(crate) fn told(connection: &Connection, stored: &Stored, body: String) {
    let shown = notify(
        connection,
        &Request {
            app_name: "",
            replaces_id: 0,
            app_icon: "",
            summary: &stored.name,
            body: &body,
            actions: &[],
            urgency: bande_notify::Urgency::Normal,
            sound: None,
            desktop_entry: Some("org.bande.Routines"),
        },
    );
    if let Err(error) = shown {
        tracing::warn!("cannot tell that a routine waits: {error}");
    }
}

/// Whether the agent `name` is running and connected, as `org.bande.Agents` says.
fn agent_running(connection: &Connection, name: &str) -> bool {
    let told = connection
        .call_method(Some(AGENTS), AGENTS_PATH, Some(AGENTS), "agents", &())
        .and_then(|answer| answer.body().deserialize::<String>());
    let agents = match told {
        Ok(agents) => serde_json::from_str::<serde_json::Value>(&agents),
        Err(error) => {
            tracing::warn!("cannot ask about the agents: {error}");
            return false;
        }
    };
    let agents = match agents {
        Ok(agents) => agents,
        Err(error) => {
            tracing::warn!("cannot read the agents’ answer: {error}");
            return false;
        }
    };
    let Some(agents) = agents.as_array().cloned() else {
        return false;
    };
    agents
        .iter()
        .filter_map(|agent| agent.as_object())
        .find(|agent| agent.get("name").and_then(|name| name.as_str()) == Some(name))
        .is_some_and(|agent| {
            !agent
                .get("stopped")
                .and_then(|stopped| stopped.as_bool())
                .unwrap_or_default()
                && agent
                    .get("connected")
                    .and_then(|connected| connected.as_bool())
                    .unwrap_or_default()
        })
}

/// The limits kept with a routine, as a caller passes them.
pub fn limits_dict(limits: Option<&KeptLimits>) -> Dict {
    let mut dict = Dict::new();
    let Some(limits) = limits else {
        return dict;
    };
    if let Some(agent) = &limits.agent {
        put(&mut dict, "agent", agent.clone());
    }
    if let Some(domains) = &limits.domains {
        let mut grants = Dict::new();
        for (domain, grant) in domains {
            let grant = OwnedValue::try_from(zbus::zvariant::Value::from(grant_dict(grant)));
            match grant {
                Ok(grant) => {
                    grants.insert(domain.clone(), grant);
                }
                Err(error) => {
                    tracing::warn!("cannot keep what {domain} was allowed for this run: {error}");
                    continue;
                }
            }
        }
        put(&mut dict, "domains", grants);
    }
    dict
}

fn grant_dict(grant: &KeptGrant) -> Dict {
    let mut dict = Dict::new();
    put(&mut dict, "effects", grant.effects.clone());
    if let Some(within) = &grant.within {
        put(&mut dict, "within", within.clone());
    }
    dict
}

#[allow(clippy::mutable_key_type)]
fn put(dict: &mut Dict, name: &str, value: impl Into<zbus::zvariant::Value<'static>>) {
    match OwnedValue::try_from(value.into()) {
        Ok(value) => {
            dict.insert(name.to_owned(), value);
        }
        Err(error) => tracing::warn!("cannot say what {name} was allowed: {error}"),
    }
}
