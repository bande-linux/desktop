use bande_intents::{
    Describe, Done, Effect, Find, Found, Job, Limits, List, Name, Perform, Plan, Ref, Refusal, Row,
    RowKind, Store, Text, Undo, Wanted, Words,
};
use bande_l10n::tr;
use bande_network::{
    ConnectionState, Error, JoinOutcome, Network, NetworkManager, Profile, ProfileKind,
};
use sha2::{Digest, Sha256};

use crate::intents::{
    self, Connect, Connection, Disconnect, Kind, LISTED, Metered, Security, State,
};

const DOMAIN: &str = "network";
const STATE: &str = "state";
const NEARBY_TOKEN_BYTES: usize = 16;

/// NetworkManager on the system bus, reached anew for each call so that an idle owner holds nothing.
pub struct Connections;

/// A connection as it is now: saved, or a Wi-Fi network nearby that is not.
enum Seen {
    Saved(Profile),
    Nearby(Network),
}

pub struct Order {
    connection: Ref<Connection>,
    path: String,
    name: String,
    state: ConnectionState,
}

fn refusal(error: Error) -> Refusal {
    match error {
        Error::Bus(error) if bande_bus::is_unowned(&error) => {
            Refusal::unavailable(tr!("NetworkManager is not running"))
        }
        Error::Bus(error) => error.into(),
        other => Refusal::failed(other.to_string()),
    }
}

fn manager() -> Result<NetworkManager, Refusal> {
    Ok(NetworkManager::new(&bande_bus::system()?))
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("That connection is not there"))
}

fn nearby_token(ssid: &[u8]) -> String {
    Sha256::digest(ssid)[..NEARBY_TOKEN_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn nearby(manager: &NetworkManager) -> Result<Vec<Network>, Refusal> {
    match manager.networks() {
        Ok(networks) => Ok(networks
            .into_iter()
            .filter(|network| !network.known && !network.system)
            .collect()),
        Err(Error::NoWifiDevice) => Ok(Vec::new()),
        Err(error) => Err(refusal(error)),
    }
}

fn seen(manager: &NetworkManager, reference: &Ref<Connection>) -> Result<Seen, Refusal> {
    let token = reference.token();
    if let Some(profile) = manager.profile(token).map_err(refusal)? {
        return Ok(Seen::Saved(profile));
    }
    nearby(manager)?
        .into_iter()
        .find(|network| nearby_token(&network.ssid) == token)
        .map(Seen::Nearby)
        .ok_or_else(gone)
}

fn reach(reference: &Ref<Connection>, limits: &Limits) -> Result<(), Refusal> {
    match limits.covers(DOMAIN, reference.as_str()) {
        true => Ok(()),
        false => Err(gone()),
    }
}

fn kind(kind: ProfileKind) -> Kind {
    match kind {
        ProfileKind::Wifi => Kind::Wifi,
        ProfileKind::Ethernet => Kind::Ethernet,
        ProfileKind::Vpn => Kind::Vpn,
        ProfileKind::Hotspot => Kind::Hotspot,
    }
}

fn state(state: ConnectionState) -> State {
    match state {
        ConnectionState::Connected => State::Connected,
        ConnectionState::Connecting => State::Connecting,
        ConnectionState::Disconnected => State::Disconnected,
    }
}

fn security(security: Option<bande_network::Security>) -> Security {
    match security {
        None => Security::Unsecured,
        Some(bande_network::Security::Open) => Security::Open,
        Some(bande_network::Security::Personal { sae_only: false }) => Security::Wpa2,
        Some(bande_network::Security::Personal { sae_only: true }) => Security::Wpa3,
        Some(bande_network::Security::Enterprise) => Security::Enterprise,
        Some(bande_network::Security::Wep) => Security::Wep,
    }
}

fn texts(values: Vec<String>) -> List<Text<{ intents::ADDRESS_BYTES }>, LISTED> {
    List(
        values
            .iter()
            .take(LISTED)
            .map(|value| Text::clipped(value))
            .collect(),
    )
}

fn has_words(name: &str, words: &[String]) -> bool {
    let name = name.to_lowercase();
    words.iter().all(|word| name.contains(word.as_str()))
}

fn saved(
    manager: &NetworkManager,
    profile: &Profile,
    wanted: &Wanted,
) -> Result<Connection, Refusal> {
    let name = Name::new(&profile.name);
    let reached = match ["addresses", "router", "dns"]
        .iter()
        .any(|property| wanted.has(property))
    {
        true => Some(manager.reached(profile).map_err(refusal)?),
        false => None,
    };
    let sign_in_needed = match wanted.has("sign_in_needed") {
        true => Some(manager.needs_sign_in(profile).map_err(refusal)?),
        false => None,
    };
    let (addresses, router, dns) = match reached {
        Some(reached) => (
            Some(texts(reached.addresses)),
            reached.router.as_deref().map(Text::clipped),
            Some(texts(reached.dns)),
        ),
        None => (None, None, None),
    };
    Ok(Connection {
        reference: Ref::new(&profile.uuid),
        title: name.clone(),
        name: Some(name),
        kind: Some(kind(profile.kind)),
        state: Some(state(profile.state)),
        addresses,
        router,
        dns,
        metered: Some(match profile.metered {
            Some(true) => Metered::Yes,
            Some(false) => Metered::No,
            None => Metered::Unknown,
        }),
        sign_in_needed,
        known: Some(true),
        security: Some(security(profile.security)),
    })
}

fn unsaved(network: &Network) -> Connection {
    let name = Name::new(&network.name());
    Connection {
        reference: Ref::new(&nearby_token(&network.ssid)),
        title: name.clone(),
        name: Some(name),
        kind: Some(Kind::Wifi),
        state: Some(State::Disconnected),
        addresses: None,
        router: None,
        dns: None,
        metered: Some(Metered::Unknown),
        sign_in_needed: None,
        known: Some(false),
        security: Some(security(Some(network.security))),
    }
}

impl Store for Connections {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<Connection>::parse(reference).ok_or_else(gone)?;
        let now = match seen(&manager()?, &reference)? {
            Seen::Saved(profile) => state(profile.state),
            Seen::Nearby(_) => State::Disconnected,
        };
        let looks: Vec<&str> = properties
            .iter()
            .map(|property| match property.as_str() {
                STATE => now.word(),
                _ => "",
            })
            .collect();
        Ok(looks.join("\n"))
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let (reference, connected) =
            match (undo.arguments::<Disconnect>(), undo.arguments::<Connect>()) {
                (Some(disconnect), _) => (disconnect.connection, true),
                (_, Some(connect)) => (connect.connection, false),
                _ => return Ok(Some(undo)),
            };
        let now = match seen(&manager()?, &reference)? {
            Seen::Saved(profile) => profile.state,
            Seen::Nearby(_) => return Ok(None),
        };
        Ok(((now != ConnectionState::Disconnected) == connected).then_some(undo))
    }
}

impl Describe<Connection> for Connections {
    fn describe(
        &self,
        reference: &Ref<Connection>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Connection, Refusal> {
        reach(reference, limits)?;
        let manager = manager()?;
        match seen(&manager, reference)? {
            Seen::Saved(profile) => saved(&manager, &profile, wanted),
            Seen::Nearby(network) => Ok(unsaved(&network)),
        }
    }
}

impl Find<Connections> for intents::Find {
    type Thing = Connection;

    fn find(self, _owner: &Connections, limits: &Limits) -> Result<Found<Connection>, Refusal> {
        let manager = manager()?;
        let words: Vec<String> = self
            .text
            .map(|text| text.0.split_whitespace().map(str::to_lowercase).collect())
            .unwrap_or_default();
        let mut found: Vec<Ref<Connection>> = Vec::new();
        if self.known != Some(false) {
            let profiles = manager.profiles().map_err(refusal)?;
            found.extend(
                profiles
                    .iter()
                    .filter(|profile| self.kind.is_none_or(|wanted| kind(profile.kind) == wanted))
                    .filter(|profile| has_words(&profile.name, &words))
                    .map(|profile| Ref::new(&profile.uuid)),
            );
        }
        if self.known != Some(true) && self.kind.is_none_or(|wanted| wanted == Kind::Wifi) {
            found.extend(
                nearby(&manager)?
                    .iter()
                    .filter(|network| has_words(&network.name(), &words))
                    .map(|network| Ref::new(&nearby_token(&network.ssid))),
            );
        }
        found.retain(|reference| limits.covers(DOMAIN, reference.as_str()));
        Ok(Found::new(found))
    }
}

fn order(
    manager: &NetworkManager,
    connection: Ref<Connection>,
    limits: &Limits,
) -> Result<(Order, Profile), Refusal> {
    reach(&connection, limits)?;
    let profile = match seen(manager, &connection)? {
        Seen::Saved(profile) => profile,
        Seen::Nearby(_) => {
            return Err(Refusal::invalid(
                "connection",
                vec![tr!("a saved connection")],
            ));
        }
    };
    if profile.kind == ProfileKind::Hotspot {
        return Err(Refusal::invalid(
            "connection",
            vec![tr!("a Wi-Fi network, wired connection or VPN")],
        ));
    }
    let order = Order {
        connection,
        path: profile.path.clone(),
        name: profile.name.clone(),
        state: profile.state,
    };
    Ok((order, profile))
}

fn plan(summary: String, order: Order, mut rows: Vec<Row>) -> Plan<Order> {
    rows.insert(
        0,
        Row::new(RowKind::Thing, tr!("Connection"), order.name.clone()),
    );
    Plan {
        effects: vec![Effect::Disrupt],
        summary,
        rows,
        references: vec![order.connection.to_string()],
        prepared: order,
    }
}

fn now(manager: &NetworkManager, order: &Order) -> Result<ConnectionState, Refusal> {
    match seen(manager, &order.connection)? {
        Seen::Saved(profile) => Ok(profile.state),
        Seen::Nearby(_) => Err(gone()),
    }
}

fn unchanged(manager: &NetworkManager, order: &Order) -> Result<(), Refusal> {
    match now(manager, order)? == order.state {
        true => Ok(()),
        false => Err(Refusal::conflict(tr!("This was changed by something else"))),
    }
}

impl Perform<Connections> for Connect {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, _owner: &Connections, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let manager = manager()?;
        let (order, profile) = order(&manager, self.connection, limits)?;
        let mut rows = Vec::new();
        if profile.kind == ProfileKind::Wifi {
            let replaced = manager
                .profiles()
                .map_err(refusal)?
                .into_iter()
                .filter(|other| {
                    other.kind == ProfileKind::Wifi
                        && other.uuid != profile.uuid
                        && other.state != ConnectionState::Disconnected
                });
            rows.extend(
                replaced.map(|other| Row::new(RowKind::Loss, tr!("Disconnects"), other.name)),
            );
        }
        let summary = tr!("Connect to {connection}", connection = order.name.clone());
        Ok(plan(summary, order, rows))
    }

    fn perform(order: Order, _owner: &Connections, job: &Job) -> Result<Done<()>, Refusal> {
        let manager = manager()?;
        unchanged(&manager, &order)?;
        if order.state != ConnectionState::Disconnected {
            return Ok(Done::new(()));
        }
        let undo = Undo::by(Disconnect {
            connection: order.connection.clone(),
        })?
        .touching(&order.connection, &[STATE]);
        job.keep(undo.clone())?;
        let joined = manager
            .connect_and_wait(&order.path)
            .map_err(refusal)
            .and_then(|outcome| match outcome {
                JoinOutcome::Joined => Ok(()),
                failed => Err(Refusal::failed(tr!(
                    "Could not connect to {connection}: {reason}",
                    connection = order.name.clone(),
                    reason = failed.to_string()
                ))),
            });
        if let Err(refused) = joined {
            job.not_done()?;
            return Err(refused);
        }
        Ok(Done::undone_by((), undo))
    }
}

impl Perform<Connections> for Disconnect {
    type Prepared = Order;
    type Output = ();

    fn prepare(self, _owner: &Connections, limits: &Limits) -> Result<Plan<Order>, Refusal> {
        let manager = manager()?;
        let (order, profile) = order(&manager, self.connection, limits)?;
        let mut rows = Vec::new();
        if manager.is_primary(&profile).map_err(refusal)? {
            rows.push(Row::new(
                RowKind::Loss,
                tr!("Online"),
                tr!("This computer may go offline, and so may an agent that works over it"),
            ));
        }
        let summary = tr!("Disconnect {connection}", connection = order.name.clone());
        Ok(plan(summary, order, rows))
    }

    fn perform(order: Order, _owner: &Connections, job: &Job) -> Result<Done<()>, Refusal> {
        let manager = manager()?;
        unchanged(&manager, &order)?;
        if order.state == ConnectionState::Disconnected {
            return Ok(Done::new(()));
        }
        let undo = Undo::by(Connect {
            connection: order.connection.clone(),
        })?
        .touching(&order.connection, &[STATE]);
        job.keep(undo.clone())?;
        if let Err(error) = manager.disconnect(&order.path) {
            job.not_done()?;
            return Err(refusal(error));
        }
        Ok(Done::undone_by((), undo))
    }
}
