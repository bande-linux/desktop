use std::sync::Arc;

use bande_intents::{Effect, Find, Found, IN_SET, Limits, Refusal};
use jiff::tz::TimeZone;

use super::declared::{Find as FindTasks, FindList, Order, Task, TaskList};
use super::store::{Held, Tasks, covers, kept, list_name, list_of, list_ref};
use super::todo_priority;
use crate::todo::{TaskObject, Todo};

fn words(text: Option<&str>) -> Vec<String> {
    text.unwrap_or_default()
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn matches(words: &[String], texts: &[String]) -> bool {
    words
        .iter()
        .all(|word| texts.iter().any(|text| text.contains(word)))
}

impl FindTasks {
    /// Whether the task fits, and whether text someone else chose was needed to tell; that text
    /// is only searched when `foreign` may be read.
    fn fits(
        &self,
        words: &[String],
        todo: &Todo,
        (shared, foreign): (bool, bool),
        local: &TimeZone,
    ) -> Option<bool> {
        if self.done.is_some_and(|done| done != todo.done())
            || self
                .priority
                .is_some_and(|priority| todo_priority(priority) != todo.priority)
        {
            return None;
        }
        let due = todo.due.as_ref().map(|due| due.timestamp(local));
        let after = self.due_after.as_ref().map(jiff::Zoned::timestamp);
        let before = self.due_before.as_ref().map(jiff::Zoned::timestamp);
        if (after.is_some() || before.is_some())
            && !due.is_some_and(|due| {
                after.is_none_or(|after| due >= after) && before.is_none_or(|before| due < before)
            })
        {
            return None;
        }
        let title = todo.summary.to_lowercase();
        let own = match shared {
            true => String::new(),
            false => title.clone(),
        };
        if matches(words, std::slice::from_ref(&own)) {
            return Some(false);
        }
        (foreign && matches(words, &[title, todo.description.to_lowercase()])).then_some(true)
    }
}

fn order_key(order: Order, todo: &Todo, local: &TimeZone) -> (i64, i64) {
    let due = todo
        .due
        .as_ref()
        .map_or(i64::MAX, |due| due.timestamp(local).as_second());
    match order {
        Order::Due => (due, todo.sort_order()),
        Order::Priority => (-(todo.priority as i64), due),
    }
}

impl Find<Tasks> for FindTasks {
    type Thing = Task;

    fn find(self, owner: &Tasks, limits: &Limits) -> Result<Found<Task>, Refusal> {
        let words = words(self.text.as_ref().map(|text| text.0.as_str()));
        let readable = limits.allows(super::DOMAIN, Effect::ReadForeign);
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let list = match &self.list {
                Some(list) => Some(list_of(library, list, &limits)?),
                None => None,
            };
            let local = bande_datetime::local_zone();
            let within = |index: usize| {
                list.is_none_or(|list| list == index) && covers(&limits, &library.lists[index].info)
            };
            let candidates: Vec<(usize, Held, TaskObject)> = match self.trash {
                true => kept(library, &limits)
                    .into_iter()
                    .map(|kept| (kept.list, kept.held, kept.task))
                    .collect(),
                false => library
                    .tasks()
                    .filter_map(|(found, task)| {
                        Some((found.list, Held::of(library, found)?, task.clone()))
                    })
                    .collect(),
            };
            let mut foreign = false;
            let mut found: Vec<((i64, i64), Held)> = candidates
                .into_iter()
                .filter(|(list, ..)| within(*list))
                .filter_map(|(list, held, task)| {
                    let shared = library.lists[list].info.shared;
                    foreign |= self.fits(&words, &task.todo, (shared, readable), &local)?;
                    let order = order_key(self.order.unwrap_or(Order::Due), &task.todo, &local);
                    Some((order, held))
                })
                .collect();
            found.sort_by_key(|(order, _)| *order);
            Ok(Found {
                references: found
                    .iter()
                    .take(IN_SET + 1)
                    .map(|(_, held)| names.task(held))
                    .collect(),
                matched_foreign: foreign,
            })
        })
    }
}

impl Find<Tasks> for FindList {
    type Thing = TaskList;

    fn find(self, owner: &Tasks, limits: &Limits) -> Result<Found<TaskList>, Refusal> {
        let words = words(self.text.as_ref().map(|text| text.0.as_str()));
        let limits = limits.clone();
        owner.read(move |library| {
            Ok(Found::new(
                library
                    .lists
                    .iter()
                    .map(|list| &list.info)
                    .filter(|info| covers(&limits, info))
                    .filter(|info| matches(&words, &[list_name(library, info).to_lowercase()]))
                    .map(list_ref)
                    .collect(),
            ))
        })
    }
}
