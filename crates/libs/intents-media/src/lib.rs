mod intents;
pub mod mpris;
mod players;

use bande_intents::Domain;

use crate::players::Players;

/// The domain `media`: the players of every application, through MPRIS.
pub fn media() -> Domain<Players> {
    Domain::new(|connection| Ok(Players::new(connection.clone())))
        .find::<intents::Find>()
        .perform::<intents::Start>()
        .perform::<intents::Pause>()
        .perform::<intents::SetTrack>()
        .perform::<intents::SetVolume>()
        .perform::<intents::SetPosition>()
        .perform::<intents::Open>()
}
