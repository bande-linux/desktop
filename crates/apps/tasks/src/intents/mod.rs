mod declared;
mod find;
mod perform;
mod store;

use std::sync::Arc;

use bande_intents::{Domain, Owner};
use bande_l10n::tr;

use declared::{
    Create, CreateList, Find, FindList, Get, Open, Priority, PutBack, RemoveList, Restore, SetDone,
    Task, Trash, Update, UpdateList,
};
pub use store::{Held, Names, Program, TASK, Work, list_name, named};

use crate::todo;
use store::Tasks;

const BUS: &str = "org.bande.Tasks";
const PROGRAM: &str = "/usr/bin/bande-tasks";
const DOMAIN: &str = "tasks";

fn todo_priority(priority: Priority) -> todo::Priority {
    match priority {
        Priority::None => todo::Priority::None,
        Priority::Low => todo::Priority::Low,
        Priority::Medium => todo::Priority::Medium,
        Priority::High => todo::Priority::High,
    }
}

fn priority_word(priority: todo::Priority) -> Priority {
    match priority {
        todo::Priority::None => Priority::None,
        todo::Priority::Low => Priority::Low,
        todo::Priority::Medium => Priority::Medium,
        todo::Priority::High => Priority::High,
    }
}

/// A priority as the window names it.
pub fn priority_title(priority: todo::Priority) -> String {
    match priority {
        todo::Priority::None => tr!("None"),
        todo::Priority::Low => tr!("Low"),
        todo::Priority::Medium => tr!("Medium"),
        todo::Priority::High => tr!("High"),
    }
}

/// The tasks domain, on the lists that `program` shows when it runs.
pub fn owner(program: impl Program) -> Owner {
    let program: Arc<dyn Program> = Arc::new(program);
    Owner::new(BUS, PROGRAM).with(
        Domain::new(move |_| Tasks::open(Arc::clone(&program)))
            .find::<Find>()
            .get::<Get, Task>()
            .find::<FindList>()
            .perform::<Create>()
            .perform::<Update>()
            .perform::<SetDone>()
            .perform::<Trash>()
            .perform::<Restore>()
            .perform::<Open>()
            .perform::<CreateList>()
            .perform::<UpdateList>()
            .private::<PutBack>()
            .private::<RemoveList>(),
    )
}
