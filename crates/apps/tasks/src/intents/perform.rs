use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use bande_datetime::DateFormats;
use bande_dav::new_uid;
use bande_icalendar::{Duration, Moment, Rule, Zones};
use bande_intents::{
    DateOrDateTime, Done, Effect, Job, Limits, List, Perform, Plan, Reason, Ref, Refs, Refusal,
    RichText, Row, RowKind, Text, Undo, Unit, Url,
};
use bande_l10n::{tr, trn};
use bande_rich_text::markdown;
use jiff::{Span, SpanRelativeTo, SpanRound, Timestamp, Zoned};

use super::declared::{
    Create, CreateList, Open, Priority, PutBack, RemoveList, Restore, SetDone, Task, TaskList,
    Trash, Update, UpdateList,
};
use super::store::{
    Held, Names, Tasks, conflict, covers, effects, kept, list_name, list_of, list_thing, meaning,
    named, no_list, no_task, task_at, thing, unnamed,
};
use super::todo_priority;
use crate::store::{COLOURS, Found, LOCAL_ACCOUNT, Library, ListInfo};
use crate::todo::{TaskObject, Todo, alert_due};

pub(super) const EVERYTHING: [&str; 11] = [
    "title",
    "list",
    "parent",
    "due",
    "starts",
    "completed",
    "done",
    "priority",
    "notes",
    "url",
    "repeats",
];
const AT_ONCE: usize = 500;
const LISTED: usize = 20;
const LONGEST_ALERT: i64 = 4 * 7 * 24 * 60 * 60;

fn read_only(library: &Library, info: &ListInfo) -> Refusal {
    Refusal::failed(tr!(
        "The list “{list}” cannot be changed",
        list = list_name(library, info)
    ))
}

fn gone(library: &Library, info: &ListInfo) -> Refusal {
    Refusal::failed(tr!(
        "The list “{list}” is no longer on the server",
        list = list_name(library, info)
    ))
}

fn taking_tasks(library: &Library, index: usize) -> Result<usize, Refusal> {
    let info = &library.lists[index].info;
    match (info.read_only, info.gone) {
        (true, _) => Err(read_only(library, info)),
        (false, true) => Err(gone(library, info)),
        (false, false) => Ok(index),
    }
}

fn moment(value: DateOrDateTime) -> Moment {
    match value {
        DateOrDateTime::Date(day) => Moment::Date(day),
        DateOrDateTime::DateTime(at) => Moment::in_zone(at),
    }
}

fn rule(text: &str) -> Result<Option<Rule>, Refusal> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    Rule::parse(text, &Zones::default())
        .map(Some)
        .ok_or_else(|| Refusal::invalid("repeats", vec!["FREQ=WEEKLY;BYDAY=MO".to_owned()]))
}

fn alerts(spans: &[Span]) -> Result<Vec<Duration>, Refusal> {
    spans
        .iter()
        .map(|span| {
            span.to_duration(SpanRelativeTo::days_are_24_hours())
                .ok()
                .map(|length| length.as_secs())
                .filter(|seconds| (0..=LONGEST_ALERT).contains(seconds))
                .map(Duration::from_seconds)
                .ok_or_else(|| Refusal::invalid("alerts", vec!["PT15M".to_owned()]))
        })
        .collect()
}

/// What to write of a task; what is absent stays.
#[derive(Debug, Clone, Default)]
pub(super) struct Given {
    title: Option<String>,
    due: Option<Moment>,
    starts: Option<Moment>,
    priority: Option<Priority>,
    notes: Option<String>,
    repeats: Option<Option<Rule>>,
    alerts: Option<Vec<Duration>>,
    url: Option<String>,
}

struct Asked {
    title: Option<Text<255>>,
    due: Option<DateOrDateTime>,
    starts: Option<DateOrDateTime>,
    priority: Option<Priority>,
    notes: Option<RichText>,
    repeats: Option<Text<1024>>,
    alerts: Option<List<Span, 10>>,
    url: Option<Url>,
}

impl Given {
    fn of(asked: Asked) -> Result<Self, Refusal> {
        Ok(Self {
            title: asked.title.map(|title| title.0.trim().to_owned()),
            due: asked.due.map(moment),
            starts: asked.starts.map(moment),
            priority: asked.priority,
            notes: asked.notes.map(|notes| markdown::sanitise(&notes.0)),
            repeats: asked.repeats.map(|text| rule(&text.0)).transpose()?,
            alerts: asked.alerts.map(|it| alerts(&it.0)).transpose()?,
            url: asked.url.map(|url| url.0),
        })
    }

    /// Refuses alerts for a task that would have no day to count them from.
    fn has_a_day(&self, todo: Option<&Todo>) -> Result<(), Refusal> {
        let alerting = self
            .alerts
            .as_ref()
            .is_some_and(|alerts| !alerts.is_empty());
        let day = self.due.is_some()
            || self.starts.is_some()
            || todo.is_some_and(|todo| todo.due.is_some() || todo.start.is_some());
        match alerting && !day {
            true => Err(Refusal::invalid("due", vec![tr!("a day it is due")])),
            false => Ok(()),
        }
    }

    /// Gives alerts that count from a day (the due day, or the start of a task due on none) a
    /// time they can reach, as the window does.
    fn reach(&mut self, todo: Option<&Todo>) {
        let moved = self.due.is_some() || self.starts.is_some();
        let alerts = match &self.alerts {
            Some(alerts) => alerts.clone(),
            None if moved => todo.map(Todo::alerts_before).unwrap_or_default(),
            None => return,
        };
        if alerts.is_empty() {
            return;
        }
        let due = self
            .due
            .clone()
            .or_else(|| todo.and_then(|todo| todo.due.clone()));
        let starts = self
            .starts
            .clone()
            .or_else(|| todo.and_then(|todo| todo.start.clone()));
        let (from, counted) = match (due, starts) {
            (Some(due), _) => (due, &mut self.due),
            (None, Some(starts)) => (starts, &mut self.starts),
            (None, None) => return,
        };
        if !from.is_date() || (self.alerts.is_none() && counted.is_none()) {
            return;
        }
        let now = Zoned::now().with_time_zone(bande_datetime::local_zone());
        if let Some(reached) = alert_due(Some(&from), &alerts, &now) {
            *counted = Some(reached);
        }
    }

    fn write(&self, todo: &mut Todo) {
        if let Some(title) = &self.title {
            title.clone_into(&mut todo.summary);
        }
        let timed = |due: Option<&Moment>| due.is_some_and(|due| !due.is_date());
        let alert_when_due = self.alerts.is_none()
            && timed(self.due.as_ref())
            && !timed(todo.due.as_ref())
            && !todo.has_alerts();
        let from_due = todo.alerts_from_due();
        if let Some(due) = &self.due {
            todo.due = Some(due.clone());
        }
        if let Some(starts) = &self.starts {
            todo.start = Some(starts.clone());
        }
        if let Some(priority) = self.priority {
            todo.priority = todo_priority(priority);
        }
        if let Some(notes) = &self.notes {
            notes.clone_into(&mut todo.description);
        }
        if let Some(repeats) = &self.repeats {
            todo.rule.clone_from(repeats);
        }
        if let Some(url) = &self.url {
            url.clone_into(&mut todo.url);
        }
        match &self.alerts {
            Some(alerts) => todo.set_alerts(alerts),
            None if todo.alerts_from_due() != from_due => todo.anchor_alerts(),
            None => {}
        }
        if alert_when_due {
            todo.set_alerts(&[Duration::minutes(0)]);
        }
    }

    fn rows(&self) -> Vec<Row> {
        let (formats, local) = (DateFormats::from_env(), bande_datetime::local_zone());
        let shown = |moment: &Moment| {
            let at = moment.to_zoned(&local);
            match moment.is_date() {
                true => formats.date(&at, true),
                false => formats.date_time(&at, true),
            }
        };
        let alerts = |alerts: &Vec<Duration>| match alerts.is_empty() {
            true => tr!("None"),
            false => alerts
                .iter()
                .map(|before| {
                    let span = before.span();
                    let length = span
                        .round(
                            SpanRound::new()
                                .largest(jiff::Unit::Day)
                                .days_are_24_hours(),
                        )
                        .unwrap_or(span);
                    tr!("{length} before", length = length.to_string())
                })
                .collect::<Vec<_>>()
                .join(", "),
        };
        [
            (tr!("Title"), self.title.clone()),
            (tr!("Due"), self.due.as_ref().map(shown)),
            (tr!("Starts"), self.starts.as_ref().map(shown)),
            (
                tr!("Priority"),
                self.priority
                    .map(|it| super::priority_title(super::todo_priority(it))),
            ),
            (tr!("Notes"), self.notes.clone()),
            (
                tr!("Repeats"),
                self.repeats
                    .as_ref()
                    .map(|rule| rule.as_ref().map_or_else(|| tr!("Never"), Rule::to_text)),
            ),
            (tr!("Alerts"), self.alerts.as_ref().map(alerts)),
            (tr!("Link"), self.url.clone()),
        ]
        .into_iter()
        .filter_map(|(label, text)| Some(Row::new(RowKind::Text, label, text?)))
        .collect()
    }
}

fn list_row(library: &Library, info: &ListInfo) -> Row {
    Row::new(RowKind::Thing, tr!("List"), list_name(library, info))
}

fn shown(library: &Library, names: &Names, held: &Held) -> Result<Task, Refusal> {
    let found = library.find(&held.list, &held.uid).ok_or_else(no_task)?;
    let task = library.task(found).ok_or_else(no_task)?;
    Ok(thing(library, names, found.list, task))
}

fn writable(library: &Library, found: Found) -> Result<(), Refusal> {
    let info = &library.lists[found.list].info;
    match info.read_only || library.task(found).is_some_and(|task| task.read_only) {
        true => Err(read_only(library, info)),
        false => Ok(()),
    }
}

fn in_list(
    library: &Library,
    asked: Option<&Ref<TaskList>>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    let index = match asked {
        Some(list) => list_of(library, list, limits)?,
        None => {
            let usable = |local: bool| {
                library.lists.iter().position(|list| {
                    !list.info.read_only
                        && !list.info.gone
                        && covers(limits, &list.info)
                        && (!local || list.info.account == LOCAL_ACCOUNT)
                })
            };
            usable(true).or_else(|| usable(false)).ok_or_else(no_list)?
        }
    };
    taking_tasks(library, index)
}

fn parent_uid(
    library: &Library,
    names: &Names,
    parent: Option<&Ref<Task>>,
    list: usize,
    child: Option<Found>,
    limits: &Limits,
) -> Result<Option<String>, Refusal> {
    let Some(parent) = parent else {
        return Ok(None);
    };
    let found = task_at(library, names, parent, limits)?;
    if found.list != list {
        return Err(Refusal::invalid(
            "parent",
            vec![tr!("a task in the same list")],
        ));
    }
    let beneath = child.is_some_and(|child| {
        child == found
            || library.task(child).is_some_and(|task| {
                library
                    .subtasks(child.list, &task.todo.uid)
                    .contains(&found)
            })
    });
    match beneath {
        true => Err(Refusal::invalid(
            "parent",
            vec![tr!("a task that is not part of it")],
        )),
        false => Ok(library.task(found).map(|task| task.todo.uid.clone())),
    }
}

/// A new task and where it goes.
pub struct New {
    held: Held,
    given: Given,
    parent: Option<String>,
}

impl Perform<Tasks> for Create {
    type Prepared = New;
    type Output = Task;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<New>, Refusal> {
        let mut given = Given::of(Asked {
            title: Some(self.title),
            due: self.due,
            starts: self.starts,
            priority: self.priority,
            notes: self.notes,
            repeats: self.repeats,
            alerts: self.alerts,
            url: self.url,
        })?;
        if given.title.as_deref().is_none_or(str::is_empty) {
            return Err(Refusal::invalid("title", vec![tr!("Milk")]));
        }
        given.has_a_day(None)?;
        given.reach(None);
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let index = match (&self.list, &self.parent) {
                (None, Some(parent)) => {
                    taking_tasks(library, task_at(library, &names, parent, &limits)?.list)?
                }
                (list, _) => in_list(library, list.as_ref(), &limits)?,
            };
            let parent = parent_uid(library, &names, self.parent.as_ref(), index, None, &limits)?;
            let info = &library.lists[index].info;
            let held = Held {
                list: info.id.clone(),
                uid: new_uid(),
            };
            let mut rows = given.rows();
            rows.push(list_row(library, info));
            Ok(Plan {
                effects: effects(info),
                summary: tr!(
                    "New task: {title}",
                    title = given.title.clone().unwrap_or_default()
                ),
                rows,
                references: vec![names.reference(&held)],
                prepared: New {
                    held,
                    given,
                    parent,
                },
            })
        })
    }

    fn perform(new: New, owner: &Tasks, job: &Job) -> Result<Done<Task>, Refusal> {
        let id = new.held.list.clone();
        let effects = owner.read(move |library| {
            let index = library.list_index(&id).ok_or_else(no_list)?;
            Ok(effects(&library.lists[index].info))
        })?;
        job.still(&effects)?;
        let task = owner.names.task(&new.held);
        let undo = Undo::by(Trash {
            tasks: Refs(vec![task.clone()]),
        })?
        .touching(&task, &EVERYTHING);
        job.keep(undo.clone())?;
        let names = Arc::clone(&owner.names);
        let made = owner.change(vec![new.held.clone()], move |library| {
            let index = library.list_index(&new.held.list).ok_or_else(no_list)?;
            let mut todo = Todo::new(new.held.uid.clone(), "");
            todo.parent = new.parent;
            new.given.write(&mut todo);
            library
                .put(index, TaskObject::new(todo))
                .ok_or_else(conflict)?;
            shown(library, &names, &new.held)
        })?;
        Ok(Done::undone_by(made, undo))
    }
}

/// What Perform writes of a task, and what must still be there then.
pub struct Edit {
    held: Held,
    meant: String,
    earlier: String,
    given: Given,
    parent: Option<String>,
    to: Option<String>,
    /// The tasks that are part of it, with their data before, which move with it.
    subtasks: Vec<Each>,
}

impl Edit {
    fn found(&self, library: &Library) -> Result<Found, Refusal> {
        let found = library
            .find(&self.held.list, &self.held.uid)
            .ok_or_else(conflict)?;
        match library.task(found).map(meaning) == Some(self.meant.clone()) {
            true => Ok(found),
            false => Err(conflict()),
        }
    }

    fn effects(&self, library: &Library) -> Result<Vec<Effect>, Refusal> {
        let lists = [Some(&self.held.list), self.to.as_ref()]
            .into_iter()
            .flatten()
            .map(|id| library.list_index(id).ok_or_else(no_list))
            .collect::<Result<BTreeSet<usize>, Refusal>>()?;
        Ok(strongest(library, lists.iter()))
    }
}

impl Perform<Tasks> for Update {
    type Prepared = Edit;
    type Output = Task;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Edit>, Refusal> {
        let mut given = Given::of(Asked {
            title: self.title,
            due: self.due,
            starts: self.starts,
            priority: self.priority,
            notes: self.notes,
            repeats: self.repeats,
            alerts: self.alerts,
            url: self.url,
        })?;
        if given.title.as_deref().is_some_and(str::is_empty) {
            return Err(Refusal::invalid("title", vec![tr!("Milk")]));
        }
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let found = task_at(library, &names, &self.task, &limits)?;
            writable(library, found)?;
            let to = match &self.list {
                Some(list) if list_of(library, list, &limits)? != found.list => {
                    Some(in_list(library, Some(list), &limits)?)
                }
                _ => None,
            };
            let parent = parent_uid(
                library,
                &names,
                self.parent.as_ref(),
                to.unwrap_or(found.list),
                Some(found),
                &limits,
            )?;
            let task = library.task(found).ok_or_else(no_task)?;
            given.has_a_day(Some(&task.todo))?;
            given.reach(Some(&task.todo));
            let moving = match to {
                Some(_) => library.subtasks(found.list, &task.todo.uid),
                None => Vec::new(),
            };
            for at in &moving {
                writable(library, *at)?;
            }
            let info = &library.lists[found.list].info;
            let mut rows = vec![Row::new(RowKind::Thing, tr!("Task"), named(&task.todo))];
            rows.extend(given.rows());
            rows.push(list_row(
                library,
                &library.lists[to.unwrap_or(found.list)].info,
            ));
            let edit = Edit {
                held: Held {
                    list: info.id.clone(),
                    uid: task.todo.uid.clone(),
                },
                meant: meaning(task),
                earlier: library.lists[found.list].items[found.item].data.clone(),
                given,
                parent,
                subtasks: moving
                    .into_iter()
                    .filter_map(|at| each(library, at))
                    .collect(),
                to: to.map(|to| library.lists[to].info.id.clone()),
            };
            Ok(Plan {
                effects: edit.effects(library)?,
                summary: tr!("Change “{title}”", title = named(&task.todo)),
                rows,
                references: vec![self.task.to_string()],
                prepared: edit,
            })
        })
    }

    fn perform(edit: Edit, owner: &Tasks, job: &Job) -> Result<Done<Task>, Refusal> {
        let edit = Arc::new(edit);
        let now = Arc::clone(&edit);
        let effects = owner.read(move |library| {
            now.found(library)?;
            now.effects(library)
        })?;
        job.still(&effects)?;
        let after = Held {
            list: edit.to.clone().unwrap_or_else(|| edit.held.list.clone()),
            uid: edit.held.uid.clone(),
        };
        let task = owner.names.task(&after);
        let moved: Vec<Ref<Task>> = std::iter::once(task.clone())
            .chain(edit.subtasks.iter().map(|each| {
                owner.names.task(&Held {
                    list: after.list.clone(),
                    uid: each.held.uid.clone(),
                })
            }))
            .collect();
        let earlier =
            std::iter::once(&edit.earlier).chain(edit.subtasks.iter().map(|each| &each.earlier));
        let undo = Undo::by(PutBack {
            tasks: Refs(moved.clone()),
            earlier: List(earlier.map(|data| data.as_str().into()).collect()),
            lists: List(vec![Ref::new(&edit.held.list); moved.len()]),
        })?;
        let undo = moved
            .iter()
            .fold(undo, |undo, task| undo.touching(task, &EVERYTHING));
        job.keep(undo.clone())?;
        let names = Arc::clone(&owner.names);
        let held = std::iter::once(&edit.held)
            .chain(edit.subtasks.iter().map(|each| &each.held))
            .cloned()
            .collect();
        let changed = owner
            .change(held, move |library| {
                let mut found = edit.found(library)?;
                if let Some(to) = &edit.to {
                    let index = library.list_index(to).ok_or_else(no_list)?;
                    let parts: BTreeSet<String> = library
                        .subtasks(found.list, &edit.held.uid)
                        .into_iter()
                        .filter_map(|at| Some(library.task(at)?.todo.uid.clone()))
                        .collect();
                    let planned: BTreeSet<String> = edit
                        .subtasks
                        .iter()
                        .map(|each| each.held.uid.clone())
                        .collect();
                    if parts != planned {
                        return Err(conflict());
                    }
                    library.hold();
                    for each in &edit.subtasks {
                        let at = current(library, each)?;
                        library.move_task(at, index).ok_or_else(conflict)?;
                    }
                    let from = library.find(&edit.held.list, &edit.held.uid);
                    found = from
                        .and_then(|from| library.move_task(from, index))
                        .ok_or_else(conflict)?;
                    library.write_held();
                }
                let mut task = library.task(found).ok_or_else(conflict)?.clone();
                edit.given.write(&mut task.todo);
                if edit.parent.is_some() || edit.to.is_some() {
                    task.todo.parent.clone_from(&edit.parent);
                }
                library.put(found.list, task).ok_or_else(conflict)?;
                shown(library, &names, &after)
            })
            .map_err(|refusal| match refusal.reason {
                Reason::Conflict => job.not_done().err().unwrap_or(refusal),
                _ => refusal,
            })?;
        Ok(Done::undone_by(changed, undo))
    }
}

impl Perform<Tasks> for PutBack {
    type Prepared = Self;
    type Output = Vec<Task>;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Self>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let mut lists = BTreeSet::new();
            let mut titles = Vec::new();
            for (task, earlier) in self.tasks.0.iter().zip(&self.earlier.0) {
                let found = task_at(library, &names, task, &limits)?;
                writable(library, found)?;
                lists.insert(found.list);
                titles.push(named(
                    &TaskObject::parse(&earlier.0).ok_or_else(conflict)?.todo,
                ));
            }
            for list in &self.lists.0 {
                lists.insert(list_of(library, list, &limits)?);
            }
            Ok(Plan {
                effects: strongest(library, lists.iter()),
                summary: match titles.as_slice() {
                    [title] => tr!("Change “{title}” back", title = title.clone()),
                    _ => trn!(
                        "Change {count} task back",
                        "Change {count} tasks back",
                        count = titles.len()
                    ),
                },
                rows: count_rows(&titles),
                references: self.tasks.0.iter().map(Ref::to_string).collect(),
                prepared: self,
            })
        })
    }

    fn perform(back: Self, owner: &Tasks, job: &Job) -> Result<Done<Vec<Task>>, Refusal> {
        let names = Arc::clone(&owner.names);
        let tasks = back.tasks.0.clone();
        let held = owner.read(move |library| {
            tasks
                .iter()
                .map(|task| {
                    let found = names.find(library, task).ok_or_else(conflict)?;
                    Held::of(library, found).ok_or_else(conflict)
                })
                .collect::<Result<Vec<Held>, Refusal>>()
        })?;
        let lists = back.lists.0.clone();
        let effects = {
            let (held, lists) = (held.clone(), lists.clone());
            owner.read(move |library| {
                let at = held
                    .iter()
                    .map(|held| held.list.as_str())
                    .chain(lists.iter().map(|list| list.token()))
                    .filter_map(|id| library.list_index(id))
                    .collect::<BTreeSet<usize>>();
                Ok(strongest(library, at.iter()))
            })?
        };
        job.still(&effects)?;
        let names = Arc::clone(&owner.names);
        let changed = owner.change(held.clone(), move |library| {
            library.hold();
            let mut back_at = Vec::new();
            for (index, (held, earlier)) in held.iter().zip(back.earlier.0).enumerate() {
                let mut found = library.find(&held.list, &held.uid).ok_or_else(conflict)?;
                let home = lists
                    .get(index)
                    .and_then(|list| library.list_index(list.token()));
                if let Some(home) = home.filter(|home| *home != found.list) {
                    found = library.move_task(found, home).ok_or_else(conflict)?;
                }
                let href = library.lists[found.list].items[found.item].href.clone();
                library
                    .restore(found.list, &href, earlier.0)
                    .ok_or_else(conflict)?;
                back_at.push(Held::of(library, found).ok_or_else(conflict)?);
            }
            library.write_held();
            back_at
                .iter()
                .map(|held| shown(library, &names, held))
                .collect()
        })?;
        Ok(Done::new(changed))
    }
}

fn each_once(tasks: &[Ref<Task>]) -> impl Iterator<Item = &Ref<Task>> {
    let mut seen = HashSet::new();
    tasks.iter().filter(move |task| seen.insert(task.as_str()))
}

fn count_rows(titles: &[String]) -> Vec<Row> {
    let mut rows: Vec<Row> = titles
        .iter()
        .take(LISTED)
        .map(|title| Row::new(RowKind::Thing, tr!("Task"), title.clone()))
        .collect();
    if titles.len() > LISTED {
        rows.push(Row::new(
            RowKind::Count,
            tr!("Tasks"),
            titles.len().to_string(),
        ));
    }
    rows
}

fn strongest<'a>(library: &Library, lists: impl Iterator<Item = &'a usize>) -> Vec<Effect> {
    let mut found: Vec<Effect> = lists
        .flat_map(|list| effects(&library.lists[*list].info))
        .collect();
    found.sort();
    found.dedup();
    if found.contains(&Effect::Send) {
        found.retain(|effect| *effect != Effect::Change);
    }
    found
}

fn many_summary(titles: &[String], one: String, many: String) -> String {
    match titles {
        [_] => one,
        _ => many,
    }
}

/// The tasks a step changes: each, what it must still mean, and its data before.
#[derive(Debug, Clone)]
pub struct Each {
    held: Held,
    meant: String,
    earlier: String,
}

fn each(library: &Library, found: Found) -> Option<Each> {
    let task = library.task(found)?;
    Some(Each {
        held: Held::of(library, found)?,
        meant: meaning(task),
        earlier: library.lists[found.list].items[found.item].data.clone(),
    })
}

fn current(library: &Library, each: &Each) -> Result<Found, Refusal> {
    let found = library
        .find(&each.held.list, &each.held.uid)
        .ok_or_else(conflict)?;
    writable(library, found)?;
    match library.task(found).map(meaning) == Some(each.meant.clone()) {
        true => Ok(found),
        false => Err(conflict()),
    }
}

impl Perform<Tasks> for SetDone {
    type Prepared = (Vec<Each>, bool);
    type Output = Vec<Task>;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let mut lists = BTreeSet::new();
            let (mut titles, mut all) = (Vec::new(), Vec::new());
            for reference in each_once(&self.tasks.0) {
                let found = task_at(library, &names, reference, &limits)?;
                writable(library, found)?;
                let task = library.task(found).ok_or_else(no_task)?;
                lists.insert(found.list);
                titles.push(named(&task.todo));
                all.push(each(library, found).ok_or_else(no_task)?);
            }
            let summary = match self.done {
                true => many_summary(
                    &titles,
                    tr!("Mark “{title}” done", title = titles.concat()),
                    trn!(
                        "Mark {count} task done",
                        "Mark {count} tasks done",
                        count = titles.len()
                    ),
                ),
                false => many_summary(
                    &titles,
                    tr!("Mark “{title}” not done", title = titles.concat()),
                    trn!(
                        "Mark {count} task not done",
                        "Mark {count} tasks not done",
                        count = titles.len()
                    ),
                ),
            };
            Ok(Plan {
                effects: strongest(library, lists.iter()),
                summary,
                rows: count_rows(&titles),
                references: self.tasks.0.iter().map(Ref::to_string).collect(),
                prepared: (all, self.done),
            })
        })
    }

    fn perform(
        (all, done): Self::Prepared,
        owner: &Tasks,
        job: &Job,
    ) -> Result<Done<Vec<Task>>, Refusal> {
        in_steps(&all, owner, job, put_back, move |library, names, some| {
            let local = bande_datetime::local_zone();
            library.hold();
            let mut changed = Vec::new();
            for each in some {
                let found = current(library, each)?;
                let mut task = library.task(found).ok_or_else(conflict)?.clone();
                if !(done && task.todo.advance(&local)) {
                    task.todo.set_done(done, Timestamp::now());
                }
                library.put(found.list, task).ok_or_else(conflict)?;
                changed.push(each.held.clone());
            }
            library.write_held();
            changed
                .iter()
                .map(|held| shown(library, names, held))
                .collect()
        })
    }
}

fn put_back(some: &[Each], names: &Names) -> Result<Undo, Refusal> {
    let tasks: Vec<Ref<Task>> = some.iter().map(|each| names.task(&each.held)).collect();
    let undo = Undo::by(PutBack {
        tasks: Refs(tasks.clone()),
        earlier: List(
            some.iter()
                .map(|each| each.earlier.as_str().into())
                .collect(),
        ),
        lists: List(Vec::new()),
    })?;
    Ok(tasks
        .iter()
        .fold(undo, |undo, task| undo.touching(task, &EVERYTHING)))
}

type Step = fn(&mut Library, &Names, &[Each]) -> Result<Vec<Task>, Refusal>;

/// Changes many tasks, some at a time and, when one of those cannot be, one at a time.
fn in_steps(
    things: &[Each],
    owner: &Tasks,
    job: &Job,
    undo: fn(&[Each], &Names) -> Result<Undo, Refusal>,
    change: impl Fn(&mut Library, &Names, &[Each]) -> Result<Vec<Task>, Refusal>
    + Clone
    + Send
    + 'static,
) -> Result<Done<Vec<Task>>, Refusal> {
    job.expect(Unit::Things, things.len() as u64);
    let mut done = Vec::new();
    let step = |some: &[Each]| -> Result<Vec<Task>, Refusal> {
        let lists: Vec<String> = some.iter().map(|each| each.held.list.clone()).collect();
        let effects = owner.read(move |library| {
            let lists = lists
                .iter()
                .map(|list| library.list_index(list).ok_or_else(no_list))
                .collect::<Result<BTreeSet<usize>, Refusal>>()?;
            Ok(strongest(library, lists.iter()))
        })?;
        job.still(&effects)?;
        job.keep(undo(some, &owner.names)?)?;
        let (names, mine, change) = (Arc::clone(&owner.names), some.to_vec(), change.clone());
        let all = some.iter().map(|each| each.held.clone()).collect();
        owner
            .change(all, move |library| change(library, &names, &mine))
            .or_else(|refusal| job.not_done().and(Err(refusal)))
    };
    for some in things.chunks(AT_ONCE) {
        if job.cancelled() {
            break;
        }
        match step(some) {
            Ok(tasks) => {
                job.advance(some.len() as u64);
                done.extend(tasks);
            }
            Err(refusal) if things.len() == 1 => return Err(refusal),
            Err(_) => {
                for one in some {
                    if job.cancelled() {
                        break;
                    }
                    match step(std::slice::from_ref(one)) {
                        Ok(tasks) => {
                            job.advance(1);
                            done.extend(tasks);
                        }
                        Err(refusal) => job.failed(owner.names.task(&one.held).as_str(), refusal),
                    }
                }
            }
        }
    }
    Ok(Done {
        output: done,
        undo: job.undo()?,
    })
}

fn restore_undo(some: &[Each], names: &Names) -> Result<Undo, Refusal> {
    let tasks: Vec<Ref<Task>> = some.iter().map(|each| names.task(&each.held)).collect();
    let undo = Undo::by(Restore {
        tasks: Refs(tasks.clone()),
    })?;
    Ok(tasks
        .iter()
        .fold(undo, |undo, task| undo.touching(task, &EVERYTHING)))
}

fn trash_undo(some: &[Each], names: &Names) -> Result<Undo, Refusal> {
    let tasks: Vec<Ref<Task>> = some.iter().map(|each| names.task(&each.held)).collect();
    let undo = Undo::by(Trash {
        tasks: Refs(tasks.clone()),
    })?;
    Ok(tasks
        .iter()
        .fold(undo, |undo, task| undo.touching(task, &EVERYTHING)))
}

fn remove(library: &mut Library, names: &Names, some: &[Each]) -> Result<Vec<Task>, Refusal> {
    let mut removed = Vec::new();
    let mut all = Vec::new();
    for each in some {
        let found = current(library, each)?;
        let task = library.task(found).ok_or_else(conflict)?;
        removed.push(thing(library, names, found.list, task));
        all.push(found);
    }
    library
        .trash(&all)
        .map_err(|error| Refusal::failed(error.to_string()))?;
    Ok(removed)
}

impl Perform<Tasks> for Trash {
    type Prepared = Vec<Each>;
    type Output = Vec<Task>;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Vec<Each>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let mut lists = BTreeSet::new();
            let mut titles = Vec::new();
            let mut all: Vec<Found> = Vec::new();
            for reference in each_once(&self.tasks.0) {
                let found = task_at(library, &names, reference, &limits)?;
                let uid = &library.task(found).ok_or_else(no_task)?.todo.uid;
                for at in std::iter::once(found).chain(library.subtasks(found.list, uid)) {
                    writable(library, at)?;
                    if !all.contains(&at) {
                        all.push(at);
                        lists.insert(at.list);
                        titles.push(named(&library.task(at).ok_or_else(no_task)?.todo));
                    }
                }
            }
            let summary = many_summary(
                &titles,
                tr!("Remove “{title}”", title = titles.concat()),
                trn!(
                    "Remove {count} task",
                    "Remove {count} tasks",
                    count = titles.len()
                ),
            );
            Ok(Plan {
                effects: strongest(library, lists.iter()),
                summary,
                rows: count_rows(&titles),
                references: self.tasks.0.iter().map(Ref::to_string).collect(),
                prepared: all
                    .into_iter()
                    .filter_map(|found| each(library, found))
                    .collect(),
            })
        })
    }

    fn perform(all: Vec<Each>, owner: &Tasks, job: &Job) -> Result<Done<Vec<Task>>, Refusal> {
        in_steps(&all, owner, job, restore_undo, remove as Step)
    }
}

fn bring_back(library: &mut Library, names: &Names, some: &[Each]) -> Result<Vec<Task>, Refusal> {
    let all = kept(library, &Limits::default());
    let back = some
        .iter()
        .map(|each| {
            all.iter()
                .find(|kept| kept.held == each.held && kept.data == each.earlier)
                .ok_or_else(conflict)
        })
        .collect::<Result<Vec<_>, Refusal>>()?;
    library.hold();
    let restored: Vec<bool> = back
        .iter()
        .map(|kept| {
            library
                .restore(kept.list, &kept.href, kept.data.clone())
                .is_some()
        })
        .collect();
    library.write_held();
    if let Some(error) = library.take_unsaved() {
        return Err(Refusal::failed(error));
    }
    for (kept, _) in back.iter().zip(restored).filter(|(_, back)| *back) {
        if let Err(error) = library.trash.forget(&kept.held.list, &kept.href) {
            tracing::warn!("cannot forget what was brought back: {error}");
        }
    }
    some.iter()
        .map(|each| shown(library, names, &each.held))
        .collect()
}

impl Perform<Tasks> for Restore {
    type Prepared = Vec<Each>;
    type Output = Vec<Task>;

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Vec<Each>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let all = kept(library, &limits);
            let mut lists = BTreeSet::new();
            let mut titles = Vec::new();
            let mut back = Vec::new();
            for reference in each_once(&self.tasks.0) {
                let found = all
                    .iter()
                    .find(|kept| names.task(&kept.held) == *reference)
                    .ok_or_else(no_task)?;
                lists.insert(found.list);
                titles.push(named(&found.task.todo));
                back.push(Each {
                    held: found.held.clone(),
                    meant: String::new(),
                    earlier: found.data.clone(),
                });
            }
            let summary = many_summary(
                &titles,
                tr!("Bring back “{title}”", title = titles.concat()),
                trn!(
                    "Bring back {count} task",
                    "Bring back {count} tasks",
                    count = titles.len()
                ),
            );
            Ok(Plan {
                effects: strongest(library, lists.iter()),
                summary,
                rows: count_rows(&titles),
                references: self.tasks.0.iter().map(Ref::to_string).collect(),
                prepared: back,
            })
        })
    }

    fn perform(back: Vec<Each>, owner: &Tasks, job: &Job) -> Result<Done<Vec<Task>>, Refusal> {
        in_steps(&back, owner, job, trash_undo, bring_back as Step)
    }
}

impl Perform<Tasks> for Open {
    type Prepared = Ref<Task>;
    type Output = ();

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<Ref<Task>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let found = task_at(library, &names, &self.task, &limits)?;
            let title = named(&library.task(found).ok_or_else(no_task)?.todo);
            Ok(Plan {
                effects: vec![Effect::Show],
                summary: tr!("Show “{title}” in Tasks", title = title.clone()),
                rows: vec![Row::new(RowKind::Thing, tr!("Task"), title)],
                references: vec![self.task.to_string()],
                prepared: self.task,
            })
        })
    }

    fn perform(task: Ref<Task>, owner: &Tasks, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.program.launch(vec![task.to_string()])?;
        Ok(Done::new(()))
    }
}

fn no_name() -> Refusal {
    Refusal::invalid("name", vec![tr!("Shopping")])
}

impl Perform<Tasks> for CreateList {
    type Prepared = (String, String);
    type Output = TaskList;

    fn prepare(self, _owner: &Tasks, limits: &Limits) -> Result<Plan<(String, String)>, Refusal> {
        let name = self.name.0.trim().to_owned();
        if name.is_empty() {
            return Err(no_name());
        }
        if !limits.covers(super::DOMAIN, &format!("accounts.account:{LOCAL_ACCOUNT}")) {
            return Err(no_list());
        }
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("New list: {name}", name = name.clone()),
            rows: vec![Row::new(RowKind::Text, tr!("Name"), name.clone())],
            references: Vec::new(),
            prepared: (new_uid(), name),
        })
    }

    fn perform(
        (id, name): (String, String),
        owner: &Tasks,
        job: &Job,
    ) -> Result<Done<TaskList>, Refusal> {
        let list: Ref<TaskList> = Ref::new(&id);
        let undo = Undo::by(RemoveList { list: list.clone() })?.touching(&list, &["name"]);
        job.keep(undo.clone())?;
        let made = owner.change(Vec::new(), move |library| {
            let colour = COLOURS[library.lists.len() % COLOURS.len()];
            let info = ListInfo {
                id,
                ..ListInfo::local(&name, colour)
            };
            let index = library.add_list(info);
            Ok(list_thing(library, index))
        })?;
        Ok(Done::undone_by(made, undo))
    }
}

impl Perform<Tasks> for RemoveList {
    type Prepared = String;
    type Output = ();

    fn prepare(self, owner: &Tasks, limits: &Limits) -> Result<Plan<String>, Refusal> {
        let limits = limits.clone();
        owner.read(move |library| {
            let index = list_of(library, &self.list, &limits)?;
            let list = &library.lists[index];
            if list.info.account != LOCAL_ACCOUNT
                || list.items.iter().any(|it| it.shown().is_some())
            {
                return Err(Refusal::conflict(tr!("The list is not empty")));
            }
            Ok(Plan {
                effects: vec![Effect::Change],
                summary: tr!(
                    "Remove the list “{list}”",
                    list = list_name(library, &list.info)
                ),
                rows: vec![list_row(library, &list.info)],
                references: vec![self.list.to_string()],
                prepared: list.info.id.clone(),
            })
        })
    }

    fn perform(id: String, owner: &Tasks, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.change(Vec::new(), move |library| {
            let index = library.list_index(&id).ok_or_else(no_list)?;
            match library.lists[index]
                .items
                .iter()
                .any(|it| it.shown().is_some())
            {
                true => Err(Refusal::conflict(tr!("The list is not empty"))),
                false => {
                    library.remove_list(index);
                    Ok(())
                }
            }
        })?;
        Ok(Done::new(()))
    }
}

impl Perform<Tasks> for UpdateList {
    type Prepared = (String, String, String);
    type Output = TaskList;

    fn prepare(
        self,
        owner: &Tasks,
        limits: &Limits,
    ) -> Result<Plan<(String, String, String)>, Refusal> {
        let limits = limits.clone();
        owner.read(move |library| {
            let index = list_of(library, &self.list, &limits)?;
            let info = &library.lists[index].info;
            if info.read_only {
                return Err(read_only(library, info));
            }
            let name = match self.name.map(|name| name.0.trim().to_owned()) {
                Some(name) if name.is_empty() => return Err(no_name()),
                Some(name) => name,
                None => list_name(library, info),
            };
            let colour = match self.colour.map(|colour| colour.0.trim().to_owned()) {
                Some(colour) if is_colour(&colour) => colour,
                Some(_) => return Err(Refusal::invalid("colour", vec!["#3a7bd5".to_owned()])),
                None => info.colour.clone(),
            };
            let stored = match name == unnamed(library, info) {
                true => String::new(),
                false => name.clone(),
            };
            Ok(Plan {
                effects: effects(info),
                summary: tr!("Change the list “{list}”", list = list_name(library, info)),
                rows: vec![
                    list_row(library, info),
                    Row::new(RowKind::Text, tr!("Name"), name),
                    Row::new(RowKind::Text, tr!("Color"), colour.clone()),
                ],
                references: vec![self.list.to_string()],
                prepared: (info.id.clone(), stored, colour),
            })
        })
    }

    fn perform(
        (id, name, colour): (String, String, String),
        owner: &Tasks,
        job: &Job,
    ) -> Result<Done<TaskList>, Refusal> {
        let before = id.clone();
        let (effects, earlier_name, earlier_colour) = owner.read(move |library| {
            let index = library.list_index(&before).ok_or_else(no_list)?;
            let info = &library.lists[index].info;
            let name = list_name(library, info);
            Ok((effects(info), name, info.colour.clone()))
        })?;
        job.still(&effects)?;
        let list: Ref<TaskList> = Ref::new(&id);
        let undo = Undo::by(UpdateList {
            list: list.clone(),
            name: Some(earlier_name.into()),
            colour: Some(earlier_colour.into()),
        })?
        .touching(&list, &["name", "colour"]);
        job.keep(undo.clone())?;
        let changed = owner.change(Vec::new(), move |library| {
            let index = library.list_index(&id).ok_or_else(no_list)?;
            library.rename_list(index, &name, &colour);
            Ok(list_thing(library, index))
        })?;
        Ok(Done::undone_by(changed, undo))
    }
}

fn is_colour(colour: &str) -> bool {
    colour.len() == 7
        && colour.starts_with('#')
        && colour[1..].chars().all(|digit| digit.is_ascii_hexdigit())
}
