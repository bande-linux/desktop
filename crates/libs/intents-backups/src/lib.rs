mod intents;

use bande_intents::Domain;

use crate::intents::Backups;

/// The domain `backups`, in front of the backup service `org.bande.Backup` on the system bus.
pub fn backups() -> Domain<Backups> {
    Domain::new(|_| Ok(Backups))
        .get::<intents::Get, intents::Backup>()
        .perform::<intents::Start>()
        .perform::<intents::Stop>()
}
