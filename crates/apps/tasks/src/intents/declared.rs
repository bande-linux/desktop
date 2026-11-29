use bande_intents::{
    DateOrDateTime, Intent, List, Name, Ref, Refs, RichText, Text, Thing, Url, Words,
};
use bande_l10n::text;
use jiff::{Span, Zoned};

/// The most bytes of a task as a list stores it.
pub const DATA: usize = 16 * 1024 * 1024;

/// A task.
#[derive(Thing)]
#[thing(id = "tasks.task", title = text!("Task"))]
pub struct Task {
    pub reference: Ref<Self>,
    pub foreign: Vec<&'static str>,
    pub title: Text<1024>,
    #[thing(find)]
    pub list: Option<Ref<TaskList>>,
    /// The task it is part of.
    pub parent: Option<Ref<Task>>,
    #[thing(find)]
    pub due: Option<DateOrDateTime>,
    pub starts: Option<DateOrDateTime>,
    pub completed: Option<Zoned>,
    #[thing(find)]
    pub done: Option<bool>,
    pub priority: Option<Priority>,
    #[thing(foreign, content)]
    pub notes: Option<RichText>,
    #[thing(foreign)]
    pub url: Option<Url>,
    pub repeats: Option<Text<1024>>,
    pub alerts: Option<List<Span, 10>>,
}

/// A list of tasks.
#[derive(Thing)]
#[thing(id = "tasks.list", title = text!("List"))]
pub struct TaskList {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub colour: Option<Text<32>>,
    #[thing(find)]
    pub shared: Option<bool>,
}

/// How urgent a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Priority {
    None,
    Low,
    Medium,
    High,
}

/// The order of what is found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Order {
    Due,
    Priority,
}

/// Find tasks.
#[derive(Intent)]
#[intent(id = "tasks.find", title = text!("Find Tasks"), effects = [Read, ReadForeign])]
pub struct Find {
    /// Words of their titles or notes.
    pub text: Option<Text<256>>,
    pub list: Option<Ref<TaskList>>,
    pub due_after: Option<Zoned>,
    pub due_before: Option<Zoned>,
    pub done: Option<bool>,
    pub priority: Option<Priority>,
    /// The soonest due, or the most urgent, first; soonest due when absent.
    pub order: Option<Order>,
    /// Those that were removed and can be brought back.
    pub trash: bool,
    /// The one selected in the window.
    pub current: bool,
}

/// Get properties of tasks.
#[derive(Intent)]
#[intent(id = "tasks.get", title = text!("Get Tasks"), effects = [Read, ReadForeign])]
pub struct Get {
    pub tasks: Refs<Task>,
    pub properties: List<Text<64>, 32>,
}

/// Find lists of tasks.
#[derive(Intent)]
#[intent(id = "tasks.find_list", title = text!("Find Lists"), effects = [Read])]
pub struct FindList {
    /// Words of their names; every list when absent.
    pub text: Option<Text<256>>,
}

/// Make a task.
#[derive(Intent)]
#[intent(
    id = "tasks.create",
    title = text!("Create Task"),
    effects = [Change, Send],
    undo,
    phrases = [phrase(text!("add task {title}"))]
)]
pub struct Create {
    pub title: Text<255>,
    /// The parent's list, or else the first on this computer, when absent.
    pub list: Option<Ref<TaskList>>,
    /// The task it is part of, in the same list.
    pub parent: Option<Ref<Task>>,
    pub due: Option<DateOrDateTime>,
    pub starts: Option<DateOrDateTime>,
    pub priority: Option<Priority>,
    pub notes: Option<RichText>,
    /// A recurrence rule, such as "FREQ=WEEKLY;BYDAY=MO".
    pub repeats: Option<Text<1024>>,
    /// How long before it is due.
    pub alerts: Option<List<Span, 10>>,
    pub url: Option<Url>,
}

/// Change a task.
#[derive(Intent)]
#[intent(
    id = "tasks.update",
    title = text!("Change Task"),
    effects = [Change, Send],
    undo
)]
pub struct Update {
    pub task: Ref<Task>,
    pub title: Option<Text<255>>,
    pub list: Option<Ref<TaskList>>,
    pub parent: Option<Ref<Task>>,
    pub due: Option<DateOrDateTime>,
    pub starts: Option<DateOrDateTime>,
    pub priority: Option<Priority>,
    pub notes: Option<RichText>,
    /// A recurrence rule, or nothing to not repeat.
    pub repeats: Option<Text<1024>>,
    pub alerts: Option<List<Span, 10>>,
    pub url: Option<Url>,
}

/// Mark tasks as done, or as not done; a repeating task moves to its next time.
#[derive(Intent)]
#[intent(
    id = "tasks.set_done",
    title = text!("Mark Tasks Done"),
    effects = [Change, Send],
    undo
)]
pub struct SetDone {
    pub tasks: Refs<Task>,
    pub done: bool,
}

/// Remove tasks, and those that are part of them.
#[derive(Intent)]
#[intent(
    id = "tasks.trash",
    title = text!("Remove Tasks"),
    effects = [Change, Send],
    undo
)]
pub struct Trash {
    pub tasks: Refs<Task>,
}

/// Bring removed tasks back.
#[derive(Intent)]
#[intent(
    id = "tasks.restore",
    title = text!("Bring Back Tasks"),
    effects = [Change, Send],
    undo
)]
pub struct Restore {
    pub tasks: Refs<Task>,
}

/// Show a task to the person.
#[derive(Intent)]
#[intent(id = "tasks.open", title = text!("Show in Tasks"), effects = [Show])]
pub struct Open {
    pub task: Ref<Task>,
}

/// Make a list on this computer.
#[derive(Intent)]
#[intent(
    id = "tasks.create_list",
    title = text!("Create List"),
    effects = [Change],
    undo
)]
pub struct CreateList {
    pub name: Text<255>,
}

/// Rename a list or give it another colour.
#[derive(Intent)]
#[intent(
    id = "tasks.update_list",
    title = text!("Change List"),
    effects = [Change, Send],
    undo
)]
pub struct UpdateList {
    pub list: Ref<TaskList>,
    pub name: Option<Text<255>>,
    /// Such as "#3a7bd5".
    pub colour: Option<Text<32>>,
}

#[derive(Intent)]
#[intent(id = "tasks.put_back", title = text!("Change Tasks"), effects = [Change, Send])]
pub struct PutBack {
    pub tasks: Refs<Task>,
    pub earlier: List<Text<DATA>, 10000>,
    /// The lists they were in, where a change moved them.
    pub lists: List<Ref<TaskList>, 10000>,
}

#[derive(Intent)]
#[intent(id = "tasks.remove_list", title = text!("Remove List"), effects = [Change])]
pub struct RemoveList {
    pub list: Ref<TaskList>,
}
