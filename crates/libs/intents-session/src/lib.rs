mod awake;
mod intents;

pub use crate::awake::stay_awake;

use bande_intents::Domain;

use crate::intents::Sessions;

/// The domain `session`; [`stay_awake`] is what its service `bande-stay-awake` runs.
pub fn session() -> Domain<Sessions> {
    Domain::new(|connection| Ok(Sessions::new(connection.clone())))
        .get::<intents::Get, intents::Session>()
        .perform::<intents::Pause>()
        .perform::<intents::StartAwake>()
        .perform::<intents::StopAwake>()
}
