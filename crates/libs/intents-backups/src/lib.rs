mod intents;

use bande_intents::Domain;

use crate::intents::Backups;

/// The domain `backups`, in front of the backup service `org.bande.Backup` on the system bus.
pub fn backups() -> Domain<Backups> {
    Domain::new(|connection| Ok(Backups::new(connection)))
        .get::<intents::Get, intents::Backup>()
        .find::<intents::FindVersion>()
        .perform::<intents::Start>()
        .perform::<intents::Restore>()
        .perform::<intents::Stop>()
}
