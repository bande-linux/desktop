mod connections;
mod intents;

use bande_intents::Domain;

use crate::connections::Connections;

/// The domain `network`: the connections NetworkManager has saved, and the Wi-Fi networks nearby.
pub fn network() -> Domain<Connections> {
    Domain::new(|_| Ok(Connections))
        .find::<intents::Find>()
        .get::<intents::Get, intents::Connection>()
        .perform::<intents::Connect>()
        .perform::<intents::Disconnect>()
}
