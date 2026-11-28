mod archives;
mod audience;
mod change;
mod documents;
mod find;
mod intents;
mod locations;
mod look;
mod opening;
mod photos;
mod reach;
mod store;
mod tokens;
mod transfer;
mod trash;

use bande_intents::{Domain, Owner};

const BUS: &str = "org.bande.Intents.Files";
const PROGRAM: &str = "/usr/libexec/bande-files-intents";

/// The domains of the person's files, archives, photos and documents.
pub fn owner() -> Owner {
    Owner::new(BUS, PROGRAM).with(
        Domain::new(store::Files::open)
            .find::<intents::Find>()
            .find::<intents::FindLocation>()
            .get::<intents::Get, intents::File>()
            .perform::<intents::CreateFolder>()
            .perform::<intents::Move>()
            .perform::<intents::Copy>()
            .perform::<intents::Update>()
            .perform::<intents::Trash>()
            .perform::<intents::Restore>()
            .perform::<intents::Reveal>()
            .perform::<intents::Open>()
            .perform::<intents::ComputeUsage>()
            .perform::<intents::DeleteTrash>()
            .private::<intents::PutBack>()
            .get::<archives::Get, archives::Archive>()
            .perform::<archives::Create>()
            .perform::<archives::Extract>()
            .find::<photos::Find>()
            .get::<photos::Get, photos::Photo>()
            .get::<documents::Get, documents::Document>()
            .files(),
    )
}
