use bande_intents::{Intent, List, Name, Ref, Refs, Text, Thing, Words};
use bande_l10n::text;

pub const ADDRESS_BYTES: usize = 64;
pub const LISTED: usize = 32;

/// A connection NetworkManager has saved, or a Wi-Fi network nearby that it has not.
#[derive(Thing)]
#[thing(id = "network.connection", title = text!("Connection"))]
pub struct Connection {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub kind: Option<Kind>,
    #[thing(find)]
    pub state: Option<State>,
    /// This computer's own addresses on it, with their prefix length.
    pub addresses: Option<List<Text<ADDRESS_BYTES>, LISTED>>,
    pub router: Option<Text<ADDRESS_BYTES>>,
    pub dns: Option<List<Text<ADDRESS_BYTES>, LISTED>>,
    pub metered: Option<Metered>,
    /// Whether the network wants a page signed in to before it lets this computer online.
    pub sign_in_needed: Option<bool>,
    /// Whether it is saved, so that it can be connected to.
    #[thing(find)]
    pub known: Option<bool>,
    pub security: Option<Security>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Kind {
    Wifi,
    Ethernet,
    Vpn,
    Hotspot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum State {
    Connected,
    Connecting,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Metered {
    Yes,
    No,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Security {
    Open,
    Wpa2,
    Wpa3,
    Enterprise,
    Wep,
    #[word("none")]
    Unsecured,
}

/// Find connections by name, kind and whether they are saved.
#[derive(Intent)]
#[intent(id = "network.find", title = text!("Find Connections"), effects = [Read])]
pub struct Find {
    pub text: Option<Text<256>>,
    pub kind: Option<Kind>,
    pub known: Option<bool>,
}

/// Get properties of connections.
#[derive(Intent)]
#[intent(id = "network.get", title = text!("Get Connections"), effects = [Read])]
pub struct Get {
    pub connections: Refs<Connection>,
    pub properties: List<Text<64>, 32>,
}

/// Connect to a saved Wi-Fi network, wired connection or VPN, and wait until it is up.
#[derive(Intent)]
#[intent(
    id = "network.connect",
    title = text!("Connect"),
    effects = [Disrupt],
    undo,
    phrases = [phrase(text!("connect {connection}"))]
)]
pub struct Connect {
    pub connection: Ref<Connection>,
}

/// Disconnect a Wi-Fi network, wired connection or VPN.
#[derive(Intent)]
#[intent(
    id = "network.disconnect",
    title = text!("Disconnect"),
    effects = [Disrupt],
    undo,
    phrases = [phrase(text!("disconnect {connection}"))]
)]
pub struct Disconnect {
    pub connection: Ref<Connection>,
}
