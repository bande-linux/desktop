mod declared;
mod find;
mod perform;
mod store;

use std::sync::Arc;

use bande_intents::{Domain, Owner};

use declared::{
    Contact, Create, Find, FindAddressBook, FindGroup, Get, Open, PutBack, Restore, Trash, Update,
};
pub use store::{CONTACT, Held, Names, Program, Work};

use store::Contacts;

const BUS: &str = "org.bande.Contacts";
const PROGRAM: &str = "/usr/bin/bande-contacts";
const DOMAIN: &str = "contacts";

/// The contacts domain, on the address books that `program` shows when it runs.
pub fn owner(program: impl Program) -> Owner {
    let program: Arc<dyn Program> = Arc::new(program);
    Owner::new(BUS, PROGRAM).with(
        Domain::new(move |_| Contacts::open(Arc::clone(&program)))
            .find::<Find>()
            .get::<Get, Contact>()
            .find::<FindAddressBook>()
            .find::<FindGroup>()
            .perform::<Create>()
            .perform::<Update>()
            .perform::<Trash>()
            .perform::<Restore>()
            .perform::<Open>()
            .private::<PutBack>(),
    )
}
