mod declared;
mod find;
mod names;
mod perform;
mod store;

use std::sync::Arc;

use bande_intents::{Domain, Owner};

use declared::{
    Create, Event, Find, FindCalendar, Get, Open, PutBack, Restore, SetAnswer, Trash, Update,
};
pub use names::{Names, Place};
pub use store::{Held, Program, Work};

use store::Calendars;

const BUS: &str = "org.bande.Calendar";
const PROGRAM: &str = "/usr/bin/bande-calendar";
const DOMAIN: &str = "calendar";
/// The type of the events that are open in the window.
pub const EVENT: &str = "calendar.event";

/// The calendar domain, on the calendars that `program` shows when it runs.
pub fn owner(program: impl Program) -> Owner {
    let program: Arc<dyn Program> = Arc::new(program);
    Owner::new(BUS, PROGRAM).with(
        Domain::new(move |_| Calendars::open(Arc::clone(&program)))
            .find::<Find>()
            .get::<Get, Event>()
            .find::<FindCalendar>()
            .perform::<Create>()
            .perform::<Update>()
            .perform::<Trash>()
            .perform::<Restore>()
            .perform::<SetAnswer>()
            .perform::<Open>()
            .private::<PutBack>(),
    )
}
