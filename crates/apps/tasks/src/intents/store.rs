use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use bande_dav::{Pending, References};
use bande_icalendar::Moment;
use bande_intents::{
    DateOrDateTime, Describe, Effect, Limits, List, Name, Ref, Refusal, RichText, Store, Text,
    Undo, Url, Wanted,
};
use bande_l10n::tr;
use bande_rich_text::markdown;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};

use super::DOMAIN;
use super::declared::{PutBack, RemoveList, Restore, Task, TaskList, Trash};
use crate::service::{KEEPER, Service};
use crate::store::{Found, LOCAL_ACCOUNT, Library, ListInfo, data_dir};
use crate::todo::{TaskObject, Todo};

/// The type of the tasks the window shows.
pub const TASK: &str = "tasks.task";
const ACCOUNT: &str = "accounts.account";
const REMEMBERED: usize = 20_000;

/// Something to do with the lists, on whichever thread has them; `false` when it failed and what
/// it changed is to be read again.
pub type Work = Box<dyn FnOnce(&mut Library) -> bool + Send>;

/// A task, by the id of its list and its UID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Held {
    pub list: String,
    pub uid: String,
}

impl Held {
    pub fn of(library: &Library, found: Found) -> Option<Self> {
        Some(Self {
            list: library.lists.get(found.list)?.info.id.clone(),
            uid: library.task(found)?.todo.uid.clone(),
        })
    }
}

/// The program that has the lists while it runs.
pub trait Program: Send + Sync + 'static {
    /// Does `work` on the program's lists.
    fn read(&self, work: Work) -> Result<(), Refusal>;

    /// Does `work` and shows what it changed at once; `Conflict` when one of `held` is being
    /// edited.
    fn change(&self, held: Vec<Held>, work: Work) -> Result<(), Refusal>;

    /// Opens `arguments` as a launch does.
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal>;
}

/// The references of tasks, which tell nothing about them.
pub struct Names {
    references: References,
    known: Mutex<HashMap<String, Held>>,
}

impl Names {
    pub fn open() -> std::io::Result<Self> {
        Ok(Self {
            references: References::of(&data_dir())?,
            known: Mutex::default(),
        })
    }

    pub(super) fn task(&self, held: &Held) -> Ref<Task> {
        let token = self.references.token(&held.list, &held.uid);
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.len() >= REMEMBERED {
            known.clear();
        }
        known.insert(token.clone(), held.clone());
        Ref::new(&token)
    }

    /// The reference of a task as text.
    pub fn reference(&self, held: &Held) -> String {
        self.task(held).to_string()
    }

    /// The task that `reference` names.
    pub fn held(&self, library: &Library, reference: &str) -> Option<Held> {
        let reference = Ref::<Task>::parse(reference)?;
        Held::of(library, self.find(library, &reference)?)
    }

    pub(super) fn find(&self, library: &Library, task: &Ref<Task>) -> Option<Found> {
        let known = self
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(task.token())
            .cloned();
        match known {
            Some(held) => library.find(&held.list, &held.uid),
            None => library
                .tasks()
                .filter_map(|(found, _)| Some((found, Held::of(library, found)?)))
                .find(|(_, held)| self.task(held) == *task)
                .map(|(found, _)| found),
        }
    }
}

/// The lists of this process, wherever they are.
pub struct Tasks {
    pub(super) program: Arc<dyn Program>,
    pub(super) names: Arc<Names>,
}

pub(super) fn no_task() -> Refusal {
    Refusal::not_found(tr!("There is no such task"))
}

pub(super) fn no_list() -> Refusal {
    Refusal::not_found(tr!("There is no such list"))
}

pub(super) fn conflict() -> Refusal {
    Refusal::conflict(tr!("The task was changed by something else"))
}

pub(super) fn list_ref(info: &ListInfo) -> Ref<TaskList> {
    Ref::new(&info.id)
}

/// Whether the caller may reach the list.
pub(super) fn covers(limits: &Limits, info: &ListInfo) -> bool {
    limits.covers(DOMAIN, list_ref(info).as_str())
        || limits.covers(DOMAIN, &format!("{ACCOUNT}:{}", info.account))
}

pub(super) fn list_of(
    library: &Library,
    list: &Ref<TaskList>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    library
        .list_index(list.token())
        .filter(|index| covers(limits, &library.lists[*index].info))
        .ok_or_else(no_list)
}

/// The name of a list as the window shows it.
pub fn list_name(library: &Library, info: &ListInfo) -> String {
    match info.name.as_str() {
        "" => unnamed(library, info),
        name => name.to_owned(),
    }
}

/// What the window calls a list that has no name of its own.
pub(super) fn unnamed(library: &Library, info: &ListInfo) -> String {
    match library.account(&info.account) {
        _ if info.account == LOCAL_ACCOUNT => tr!("Tasks"),
        Some(account) => account.name.clone(),
        None => String::new(),
    }
}

pub(super) fn list_thing(library: &Library, index: usize) -> TaskList {
    let info = &library.lists[index].info;
    let name = Name::new(&list_name(library, info));
    TaskList {
        reference: list_ref(info),
        title: name.clone(),
        name: Some(name),
        colour: Some(Text::from(info.colour.as_str())),
        shared: Some(info.shared),
    }
}

/// What writing in a list causes.
pub(super) fn effects(info: &ListInfo) -> Vec<Effect> {
    vec![match info.shared {
        true => Effect::Send,
        false => Effect::Change,
    }]
}

/// What a task is called in a sentence.
pub fn named(todo: &Todo) -> String {
    match todo.summary.trim() {
        "" => tr!("New Task"),
        title => title.to_owned(),
    }
}

pub(super) fn task_at(
    library: &Library,
    names: &Names,
    reference: &Ref<Task>,
    limits: &Limits,
) -> Result<Found, Refusal> {
    names
        .find(library, reference)
        .filter(|found| covers(limits, &library.lists[found.list].info))
        .ok_or_else(no_task)
}

/// A removed task that is still kept.
pub(super) struct Kept {
    pub list: usize,
    pub held: Held,
    pub href: String,
    pub data: String,
    pub task: TaskObject,
}

pub(super) fn kept(library: &Library, limits: &Limits) -> Vec<Kept> {
    library
        .trash
        .all()
        .into_iter()
        .filter_map(|removed| {
            let list = library.list_index(&removed.collection)?;
            let kept = &library.lists[list];
            let task = TaskObject::parse(&removed.data)?;
            let is_gone = kept.find(&task.todo.uid).is_none()
                && !kept.items.iter().any(|stored| {
                    stored.href == removed.href && stored.pending != Some(Pending::Delete)
                });
            let restorable = !kept.info.read_only && covers(limits, &kept.info);
            (restorable && is_gone).then(|| Kept {
                list,
                held: Held {
                    list: kept.info.id.clone(),
                    uid: task.todo.uid.clone(),
                },
                href: removed.href,
                data: removed.data,
                task,
            })
        })
        .collect()
}

/// A moment as intents write it: a day, or a time with its zone.
pub(super) fn moment_value(moment: &Moment, local: &TimeZone) -> DateOrDateTime {
    match moment {
        Moment::Date(day) => DateOrDateTime::Date(*day),
        other => DateOrDateTime::DateTime(other.to_zoned(local)),
    }
}

pub(super) fn thing(library: &Library, names: &Names, list: usize, task: &TaskObject) -> Task {
    let info = &library.lists[list].info;
    let todo = &task.todo;
    let local = bande_datetime::local_zone();
    let held = Held {
        list: info.id.clone(),
        uid: todo.uid.clone(),
    };
    let parent = todo
        .parent
        .as_deref()
        .and_then(|parent| library.find(&info.id, parent))
        .and_then(|found| Held::of(library, found))
        .map(|held| names.task(&held));
    let mut foreign = Vec::new();
    if info.shared {
        foreign.push("title");
    }
    Task {
        reference: names.task(&held),
        foreign,
        title: Text::from(named(todo)),
        list: Some(list_ref(info)),
        parent,
        due: todo.due.as_ref().map(|due| moment_value(due, &local)),
        starts: todo.start.as_ref().map(|start| moment_value(start, &local)),
        completed: todo.completed.map(|at| at.to_zoned(local.clone())),
        done: Some(todo.done()),
        priority: Some(super::priority_word(todo.priority)),
        notes: (!todo.description.is_empty())
            .then(|| RichText(markdown::sanitise(&todo.description))),
        url: Some(Url(todo.url.clone()))
            .filter(|url| url.0.starts_with("https://") || url.0.starts_with("http://")),
        repeats: todo.rule.as_ref().map(|rule| Text::from(rule.to_text())),
        alerts: Some(List(
            todo.alerts_before()
                .iter()
                .take(10)
                .map(|before| before.span())
                .collect::<Vec<Span>>(),
        )),
    }
}

/// The task as text that is the same as long as it means the same.
pub(super) fn meaning(task: &TaskObject) -> String {
    let mut todo = task.todo.clone();
    todo.component = bande_content_lines::Component::new("VTODO");
    let mut same = task.clone();
    same.todo = todo;
    same.to_ics(Timestamp::UNIX_EPOCH)
}

impl Tasks {
    pub fn open(program: Arc<dyn Program>) -> Result<Self, Refusal> {
        let names = Names::open().map_err(|error| Refusal::unavailable(error.to_string()))?;
        Ok(Self {
            program,
            names: Arc::new(names),
        })
    }

    /// Reads the lists.
    pub(super) fn read<R: Send + 'static>(
        &self,
        work: impl FnOnce(&Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        with(|service| match service {
            Some(service) => work(&service.library),
            None => there(move |library| work(library), |work| self.program.read(work)),
        })
    }

    /// Changes tasks, of which none may be being edited.
    pub(super) fn change<R: Send + 'static>(
        &self,
        held: Vec<Held>,
        work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        let saved = move |library: &mut Library| {
            library.take_unsaved();
            let done = work(library);
            match library.take_unsaved() {
                None => done,
                Some(error) => Err(Refusal::failed(error)),
            }
        };
        with(|service| {
            let Some(service) = service else {
                return there(saved, |work| self.program.change(held, work));
            };
            let done = saved(&mut service.library);
            match done.is_ok() {
                true => service.push(),
                false => service.library.read_again(),
            }
            done
        })
    }

    fn are_there(&self, tasks: &[Ref<Task>], there: bool) -> Result<Vec<Ref<Task>>, Refusal> {
        let (names, tasks) = (Arc::clone(&self.names), tasks.to_vec());
        self.read(move |library| {
            Ok(tasks
                .into_iter()
                .filter(|task| names.find(library, task).is_some() == there)
                .collect())
        })
    }
}

fn with<R>(work: impl FnOnce(Option<&mut Service>) -> Result<R, Refusal>) -> Result<R, Refusal> {
    KEEPER
        .with(work)
        .map_err(|error| Refusal::unavailable(error.to_string()))?
}

fn there<R: Send + 'static>(
    work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    program: impl FnOnce(Work) -> Result<(), Refusal>,
) -> Result<R, Refusal> {
    let (answer, answered) = std::sync::mpsc::channel();
    program(Box::new(move |library| {
        let done = work(library);
        let succeeded = done.is_ok();
        let _ = answer.send(done);
        succeeded
    }))?;
    answered
        .recv()
        .map_err(|_| Refusal::unavailable(tr!("Tasks is closing")))?
}

fn remaining<I: bande_intents::Intent>(
    undo: Undo,
    left: Vec<Ref<Task>>,
    all: usize,
    intent: impl FnOnce(bande_intents::Refs<Task>) -> I,
) -> Result<Option<Undo>, Refusal> {
    if left.is_empty() {
        return Ok(None);
    }
    if left.len() == all {
        return Ok(Some(undo));
    }
    let touched = left.clone();
    let undo = Undo::by(intent(bande_intents::Refs(left)))?;
    Ok(Some(touched.iter().fold(undo, |undo, task| {
        undo.touching(task, &super::perform::EVERYTHING)
    })))
}

impl Store for Tasks {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        if let Some(list) = Ref::<TaskList>::parse(reference) {
            return self.read(move |library| {
                let index = library.list_index(list.token()).ok_or_else(no_list)?;
                let info = &library.lists[index].info;
                Ok(format!("{}\n{}", info.name, info.colour))
            });
        }
        let reference = Ref::<Task>::parse(reference).ok_or_else(no_task)?;
        let names = Arc::clone(&self.names);
        self.read(move |library| {
            let found = names.find(library, &reference).ok_or_else(no_task)?;
            Ok(meaning(library.task(found).ok_or_else(no_task)?))
        })
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(trash) = undo.arguments::<Trash>() {
            let made = self.are_there(&trash.tasks.0, true)?;
            return remaining(undo, made, trash.tasks.0.len(), |tasks| Trash { tasks });
        }
        if let Some(restore) = undo.arguments::<Restore>() {
            let removed = self.are_there(&restore.tasks.0, false)?;
            return remaining(undo, removed, restore.tasks.0.len(), |tasks| Restore {
                tasks,
            });
        }
        if let Some(remove) = undo.arguments::<RemoveList>() {
            let id = remove.list.token().to_owned();
            let made = self.read(move |library| Ok(library.list_index(&id).is_some()))?;
            return Ok(made.then_some(undo));
        }
        let Some(earlier) = undo.arguments::<PutBack>() else {
            return Ok(Some(undo));
        };
        let names = Arc::clone(&self.names);
        let changed = self.read(move |library| {
            for (task, data) in earlier.tasks.0.iter().zip(&earlier.earlier.0) {
                let found = names.find(library, task).ok_or_else(no_task)?;
                let now = library.task(found).ok_or_else(no_task)?;
                let before = TaskObject::parse(&data.0).ok_or_else(conflict)?;
                if meaning(now) != meaning(&before) {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        Ok(changed.then_some(undo))
    }
}

impl Describe<Task> for Tasks {
    fn describe(
        &self,
        reference: &Ref<Task>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Task, Refusal> {
        let (names, reference, limits) =
            (Arc::clone(&self.names), reference.clone(), limits.clone());
        self.read(
            move |library| match task_at(library, &names, &reference, &limits) {
                Ok(found) => {
                    let task = library.task(found).ok_or_else(no_task)?;
                    Ok(thing(library, &names, found.list, task))
                }
                Err(_) => {
                    let kept = kept(library, &limits)
                        .into_iter()
                        .find(|kept| names.task(&kept.held) == reference)
                        .ok_or_else(no_task)?;
                    Ok(thing(library, &names, kept.list, &kept.task))
                }
            },
        )
    }
}

impl Describe<TaskList> for Tasks {
    fn describe(
        &self,
        list: &Ref<TaskList>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<TaskList, Refusal> {
        let (list, limits) = (list.clone(), limits.clone());
        self.read(move |library| Ok(list_thing(library, list_of(library, &list, &limits)?)))
    }
}
