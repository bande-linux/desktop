use std::path::Path;
use std::time::{Duration, Instant};

use bande_intents::{
    Between, Describe, Done, Effect, Find, Found, Job, Level, Limits, Name, Perform, Plan, Ref,
    Refusal, Row, RowKind, Store, Text, Undo, Wanted,
};
use bande_l10n::tr;
use bande_xdg::{DesktopEntry, Locale, applications, current_desktops, data_dirs};
use jiff::Span;
use zbus::blocking::Connection;
use zbus::blocking::fdo::DBusProxy;
use zbus::names::BusName;

use crate::intents::{
    self, Open, Pause, Player, SetPosition, SetTrack, SetVolume, Start, State, TEXT_BYTES, Track,
};
use crate::mpris::{self, Command, PLAYER_PREFIX, Playback};

const DOMAIN: &str = "media";
const OWN_PLAYERS: [&str; 2] = ["org.bande.Player", "org.bande.Music"];
const PERCENT: f64 = 100.0;
const SETTLING: Duration = Duration::from_secs(1);
const SETTLING_STEP: Duration = Duration::from_millis(50);
const LEVEL: &str = "level";
const TRACK: &str = "track";

/// The players on the session bus.
pub struct Players {
    connection: Connection,
}

pub struct Playing {
    reference: Ref<Player>,
    unique: String,
    player: mpris::Player,
    app: Option<String>,
}

pub struct Order {
    unique: String,
    player: String,
    track: String,
    command: Command,
}

fn clip(text: &str) -> Text<TEXT_BYTES> {
    Text::from(&text[..text.floor_char_boundary(TEXT_BYTES)])
}

fn track_of(player: &mpris::Player) -> String {
    player.track.clone().unwrap_or_else(|| player.title.clone())
}

fn span(duration: Duration) -> Option<Span> {
    Span::try_from(duration).ok()
}

fn state(playback: Playback) -> State {
    match playback {
        Playback::Playing => State::Playing,
        Playback::Paused => State::Paused,
        Playback::Stopped => State::Stopped,
    }
}

fn percent(volume: f64) -> f64 {
    (volume * PERCENT).round()
}

fn level(volume: f64) -> Level {
    Between(percent(volume).clamp(0.0, PERCENT) as i64)
}

fn none_open() -> Refusal {
    Refusal::not_found(tr!("No player is open"))
}

fn not_open() -> Refusal {
    Refusal::not_found(tr!("That player is not open"))
}

fn cannot(player: String) -> Refusal {
    Refusal::unavailable(tr!("{player} cannot do that now", player = player))
}

fn installed_apps() -> Vec<DesktopEntry> {
    applications(
        &data_dirs(),
        Locale::from_env().as_ref(),
        &current_desktops(),
    )
}

fn reference_of(unique: &str) -> Ref<Player> {
    Ref::new(unique.trim_start_matches(':'))
}

fn unique_of(reference: &Ref<Player>) -> Option<String> {
    let (connection, serial) = reference.token().split_once('.')?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    (digits(connection) && digits(serial)).then(|| format!(":{}", reference.token()))
}

impl Playing {
    fn name(&self) -> String {
        Name::new(&self.player.identity).as_str().to_owned()
    }

    fn is_own(&self) -> bool {
        self.app
            .as_deref()
            .is_some_and(|app| OWN_PLAYERS.contains(&app))
    }

    fn effect(&self, limits: &Limits) -> Effect {
        match limits.agent().is_some() && !self.is_own() {
            true => Effect::Disrupt,
            false => Effect::Change,
        }
    }

    fn order(&self, command: Command) -> Order {
        Order {
            unique: self.unique.clone(),
            player: self.name(),
            track: track_of(&self.player),
            command,
        }
    }

    fn plan(&self, effect: Effect, summary: String, order: Order) -> Plan<Order> {
        Plan {
            effects: vec![effect],
            summary,
            rows: vec![Row::new(RowKind::Thing, tr!("Player"), self.name())],
            references: vec![self.reference.to_string()],
            prepared: order,
        }
    }

    fn thing(&self, wanted: &Wanted) -> Player {
        let player = &self.player;
        let now = Instant::now();
        Player {
            reference: self.reference.clone(),
            title: clip(&player.title),
            name: Some(Name::new(&player.identity)),
            app: self.app.as_deref().map(Ref::new),
            state: Some(state(player.playback)),
            artist: (!player.artist.is_empty()).then(|| clip(&player.artist)),
            position: match wanted.has("position") {
                true => player.position_at(now).and_then(span),
                false => None,
            },
            length: player.length.and_then(span),
            level: player.volume.map(level),
        }
    }
}

impl Players {
    pub(crate) fn new(connection: Connection) -> Self {
        Self { connection }
    }

    fn app_of(&self, unique: &str, apps: &[DesktopEntry]) -> Option<String> {
        let name = BusName::try_from(unique).ok()?;
        let process = bande_bus::connected_process(&self.connection, name)
            .inspect_err(|error| tracing::debug!("cannot tell whose player {unique} is: {error}"))
            .ok()??;
        bande_xdg::find_app_for_process(apps, Path::new("/proc"), process.pid)
            .map(|entry| entry.app_id().to_owned())
    }

    fn owners(&self) -> Result<Vec<(String, String)>, Refusal> {
        let bus = DBusProxy::new(&self.connection)?;
        let mut owners: Vec<(String, String)> = Vec::new();
        for name in bus.list_names().map_err(zbus::Error::from)? {
            if !name.as_str().starts_with(PLAYER_PREFIX) {
                continue;
            }
            let owner = match bus.get_name_owner(BusName::from(name.clone())) {
                Ok(owner) => owner.to_string(),
                Err(error) => {
                    tracing::debug!("{name} has gone: {error}");
                    continue;
                }
            };
            if owners.iter().all(|(known, _)| *known != owner) {
                owners.push((owner, name.to_string()));
            }
        }
        Ok(owners)
    }

    fn owned_name(&self, unique: &str) -> Result<Option<String>, Refusal> {
        Ok(self
            .owners()?
            .into_iter()
            .find(|(owner, _)| owner == unique)
            .map(|(_, name)| name))
    }

    fn playing(&self, unique: String, name: &str, apps: &[DesktopEntry]) -> Option<Playing> {
        let player = mpris::fetch(&self.connection, name)?;
        Some(Playing {
            reference: reference_of(&unique),
            app: self.app_of(&unique, apps),
            unique,
            player,
        })
    }

    fn all(&self, limits: &Limits) -> Result<Vec<Playing>, Refusal> {
        let apps = installed_apps();
        Ok(self
            .owners()?
            .into_iter()
            .filter_map(|(unique, name)| self.playing(unique, &name, &apps))
            .filter(|playing| limits.covers(DOMAIN, playing.reference.as_str()))
            .collect())
    }

    fn found(&self, reference: &Ref<Player>, limits: &Limits) -> Result<Playing, Refusal> {
        let unique = unique_of(reference).ok_or_else(not_open)?;
        if !limits.covers(DOMAIN, reference.as_str()) {
            return Err(not_open());
        }
        let name = self.owned_name(&unique)?.ok_or_else(not_open)?;
        self.playing(unique, &name, &installed_apps())
            .ok_or_else(not_open)
    }

    fn chosen(&self, player: Option<&Ref<Player>>, limits: &Limits) -> Result<Playing, Refusal> {
        if let Some(reference) = player {
            return self.found(reference, limits);
        }
        let mut all = self.all(limits)?;
        let rank = |playing: &Playing| match playing.player.playback {
            Playback::Playing => 0,
            Playback::Paused => 1,
            Playback::Stopped => 2,
        };
        all.sort_by_key(rank);
        all.into_iter().next().ok_or_else(none_open)
    }

    fn now(&self, order: &Order) -> Result<mpris::Player, Refusal> {
        mpris::fetch(&self.connection, &order.unique).ok_or_else(not_open)
    }

    fn send(&self, order: &Order, undo: Option<Undo>, job: &Job) -> Result<Done<()>, Refusal> {
        if self.owned_name(&order.unique)?.is_none() {
            return Err(not_open());
        }
        if let Some(undo) = &undo {
            job.keep(undo.clone())?;
        }
        if let Err(error) = mpris::send(&self.connection, &order.unique, &order.command) {
            if undo.is_some() {
                job.not_done()?;
            }
            return Err(error.into());
        }
        Ok(match undo {
            Some(undo) => Done::undone_by((), undo),
            None => Done::new(()),
        })
    }
}

impl Store for Players {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<Player>::parse(reference).ok_or_else(not_open)?;
        let player = self.found(&reference, &Limits::default())?.player;
        let looks: Vec<String> = properties
            .iter()
            .map(|property| match property.as_str() {
                LEVEL => player
                    .volume
                    .map_or_else(String::new, |volume| percent(volume).to_string()),
                TRACK => track_of(&player),
                _ => String::new(),
            })
            .collect();
        Ok(looks.join("\n"))
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let (reference, before) = match (undo.arguments::<Pause>(), undo.arguments::<Start>()) {
            (Some(pause), _) => (pause.player, Playback::Playing),
            (_, Some(start)) => (start.player, Playback::Paused),
            _ => return Ok(Some(undo)),
        };
        let Some(reference) = reference else {
            return Ok(None);
        };
        let now = self.found(&reference, &Limits::default())?.player.playback;
        Ok((now == before).then_some(undo))
    }
}

impl Describe<Player> for Players {
    fn describe(
        &self,
        thing: &Ref<Player>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Player, Refusal> {
        Ok(self.found(thing, limits)?.thing(wanted))
    }
}

impl Find<Players> for intents::Find {
    type Thing = Player;

    fn find(self, owner: &Players, limits: &Limits) -> Result<Found<Player>, Refusal> {
        Ok(Found::new(
            owner
                .all(limits)?
                .into_iter()
                .map(|playing| playing.reference)
                .collect(),
        ))
    }
}

impl Perform<Players> for Start {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.chosen(self.player.as_ref(), limits)?;
        if !playing.player.can_play {
            return Err(cannot(playing.name()));
        }
        let summary = tr!("Play in {player}", player = playing.name());
        let order = playing.order(Command::Play);
        Ok(playing.plan(playing.effect(limits), summary, order))
    }

    fn perform(order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        let undo = (owner.now(&order)?.playback != Playback::Playing)
            .then(|| {
                Undo::by(Pause {
                    player: Some(reference_of(&order.unique)),
                })
            })
            .transpose()?;
        owner.send(&order, undo, job)
    }
}

impl Perform<Players> for Pause {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.chosen(self.player.as_ref(), limits)?;
        if self.player.is_none() && playing.player.playback != Playback::Playing {
            return Err(Refusal::not_found(tr!("Nothing is playing")));
        }
        if !playing.player.can_pause {
            return Err(cannot(playing.name()));
        }
        let summary = tr!("Pause {player}", player = playing.name());
        let order = playing.order(Command::Pause);
        Ok(playing.plan(Effect::Change, summary, order))
    }

    fn perform(order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        let undo = (owner.now(&order)?.playback == Playback::Playing)
            .then(|| {
                Undo::by(Start {
                    player: Some(reference_of(&order.unique)),
                })
            })
            .transpose()?;
        owner.send(&order, undo, job)
    }
}

impl Perform<Players> for SetTrack {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.chosen(self.player.as_ref(), limits)?;
        let player = playing.name();
        let (able, command, summary) = match self.track {
            Track::Next => (
                playing.player.can_go_next,
                Command::Next,
                tr!("Next track in {player}", player = player),
            ),
            Track::Previous => (
                playing.player.can_go_previous,
                Command::Previous,
                tr!("Previous track in {player}", player = player),
            ),
        };
        if !able {
            return Err(cannot(playing.name()));
        }
        let order = playing.order(command);
        Ok(playing.plan(playing.effect(limits), summary, order))
    }

    fn perform(order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        owner.send(&order, None, job)
    }
}

impl Perform<Players> for SetVolume {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.chosen(self.player.as_ref(), limits)?;
        let Some(volume) = playing.player.volume.filter(|_| playing.player.can_control) else {
            return Err(cannot(playing.name()));
        };
        let summary = tr!(
            "Volume of {player}: {from} % to {to} %",
            player = playing.name(),
            from = percent(volume) as i64,
            to = self.level.0
        );
        let order = playing.order(Command::Volume(self.level.0 as f64 / PERCENT));
        Ok(playing.plan(playing.effect(limits), summary, order))
    }

    fn perform(order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        let &Command::Volume(wanted) = &order.command else {
            return Err(cannot(order.player.clone()));
        };
        let reference = reference_of(&order.unique);
        let undo = owner
            .now(&order)?
            .volume
            .filter(|volume| percent(*volume) <= PERCENT && level(*volume) != level(wanted))
            .map(|volume| {
                Undo::by(SetVolume {
                    player: Some(reference.clone()),
                    level: level(volume),
                })
                .map(|undo| undo.touching(&reference, &[LEVEL]))
            })
            .transpose()?;
        let done = owner.send(&order, undo, job)?;
        let until = Instant::now() + SETTLING;
        while Instant::now() < until {
            match owner.now(&order) {
                Ok(player) if player.volume.map(level) == Some(level(wanted)) => break,
                Ok(_) => std::thread::sleep(SETTLING_STEP),
                Err(refusal) => {
                    tracing::debug!("{} went while taking the level: {refusal}", order.player);
                    break;
                }
            }
        }
        Ok(done)
    }
}

impl Perform<Players> for SetPosition {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.chosen(self.player.as_ref(), limits)?;
        let from = playing.player.position_at(Instant::now());
        let (true, Some(from)) = (playing.player.can_seek, from) else {
            return Err(cannot(playing.name()));
        };
        let position = Duration::try_from(self.position)
            .ok()
            .filter(|position| {
                playing
                    .player
                    .length
                    .is_none_or(|length| *position <= length)
            })
            .ok_or_else(|| Refusal::invalid("position", Vec::new()))?;
        let summary = tr!(
            "Go to {position} in {player}",
            position = mpris::clock(position),
            player = playing.name()
        );
        let command = Command::SetPosition {
            track: playing.player.track.clone(),
            position,
            from,
        };
        let order = playing.order(command);
        Ok(playing.plan(playing.effect(limits), summary, order))
    }

    fn perform(mut order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        let player = owner.now(&order)?;
        if track_of(&player) != order.track {
            return Err(Refusal::conflict(tr!(
                "{player} has gone on to another track",
                player = order.player.clone()
            )));
        }
        let Command::SetPosition { from, .. } = &mut order.command else {
            return owner.send(&order, None, job);
        };
        *from = player
            .position_at(Instant::now())
            .ok_or_else(|| cannot(order.player.clone()))?;
        let reference = reference_of(&order.unique);
        let undo = span(*from)
            .map(|earlier| {
                Undo::by(SetPosition {
                    player: Some(reference.clone()),
                    position: earlier,
                })
                .map(|undo| undo.touching(&reference, &[TRACK]))
            })
            .transpose()?;
        owner.send(&order, undo, job)
    }
}

impl Perform<Players> for Open {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, owner: &Players, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let playing = owner.found(&self.player, limits)?;
        if !playing.player.can_raise {
            return Err(cannot(playing.name()));
        }
        let effect = match playing.effect(limits) {
            Effect::Change => Effect::Show,
            other => other,
        };
        let summary = tr!("Show {player}", player = playing.name());
        let order = playing.order(Command::Raise);
        Ok(playing.plan(effect, summary, order))
    }

    fn perform(order: Order, owner: &Players, job: &Job) -> Result<Done<()>, Refusal> {
        owner.send(&order, None, job)
    }
}
