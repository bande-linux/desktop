use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{Duration as Elapsed, Instant};

use accesskit::TreeUpdate;
use bande_app::View;
use bande_datetime::DateFormats;
use bande_dav::{Discovered, Error, Service};
use bande_dav_sheet::{Asker, Setup};
use bande_icalendar::{Duration, Frequency, Moment, Rule};
use bande_l10n::tr;
use bande_toolkit::ui::{
    Alert, Cell, CheckState, Checkbox, Column, Context, Event, Form, FormLine, FreeLayout, Heading,
    Key, Label, Modifiers, PopUpButton, Row, ScrollView, SearchField, TEXT_FIELD_HEIGHT, Table,
    TextField, TextView, Ui, Widget, WidgetId,
};
use bande_toolkit::{
    Appearance, Color, Image, Point, Rect, Scene, TextSystem, Window, WindowEvent,
};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};

use crate::intents::{Held, list_name, named, priority_title};
use crate::store::{AccountKind, COLOURS, Found, LOCAL_ACCOUNT, Library, ListInfo, Unsent};
use crate::todo::{Priority, TaskObject, Todo, alert_due};
use crate::worker::{Job, SignedIn};

pub const NEW_TASK: &str = "new-task";
pub const NEW_SUBTASK: &str = "new-subtask";
pub const NEW_LIST: &str = "new-list";
pub const RENAME_LIST: &str = "rename-list";
pub const DELETE_LIST: &str = "delete-list";
pub const MARK_DONE: &str = "mark-done";
pub const DELETE_TASK: &str = "delete-task";
pub const MOVE_UP: &str = "move-up";
pub const MOVE_DOWN: &str = "move-down";
pub const UNDO: &str = "undo";
pub const FIND: &str = "find";
pub const SHOW_COMPLETED: &str = "show-completed";
pub const ADD_ACCOUNT: &str = "add-account";
pub const REMOVE_ACCOUNT: &str = "remove-account";
pub const REFRESH: &str = "refresh";

/// Tasks, which speaks CalDAV, to the account sheet.
pub const ASKER: Asker = Asker {
    app: || tr!("Tasks"),
    service: Service::CalDav,
};
/// What the account sheet ends with in Tasks.
pub type Done = bande_dav_sheet::Done<Discovered>;

pub const WINDOW_SIZE: (u32, u32) = (1040, 640);
const SIDEBAR_WIDTH: f32 = 200.0;
const COUNT_WIDTH: f32 = 36.0;
const DOT_PIXELS: u32 = 32;
const INSPECTOR_WIDTH: f32 = 340.0;
const MARGIN: f32 = 8.0;
const SETTLE: Elapsed = Elapsed::from_secs(1);
const MOST_UNDO: usize = 50;
const TODAY: &str = "today";
const SCHEDULED: &str = "scheduled";
const ALL: &str = "all";
const LIST: &str = "list:";
const ROW: &str = "task:";
const ALERTS: [Option<i64>; 7] = [
    None,
    Some(0),
    Some(5),
    Some(15),
    Some(30),
    Some(60),
    Some(1440),
];
const REPEATS: [Option<Frequency>; 5] = [
    None,
    Some(Frequency::Daily),
    Some(Frequency::Weekly),
    Some(Frequency::Monthly),
    Some(Frequency::Yearly),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum Shown {
    Today,
    Scheduled,
    All,
    List(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Field {
    Title,
    Due,
    Time,
    Link,
    Notes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    Alert,
    Repeat,
    Priority,
    List,
}

#[derive(Debug, Clone, PartialEq)]
enum Signal {
    Sidebar(String),
    Search(String),
    Selected(Vec<String>),
    Activate,
    Drag,
    Typed(Field),
    Chose(Choice, usize),
    Done(bool),
    Sheet(String),
}

/// What the window asks of the program.
#[derive(Debug)]
pub enum Request {
    Run(Job),
    Sync,
}

/// What the person's change replaced, to put back with Undo: each task as it was, or nothing
/// where there was none.
type Step = Vec<(String, String, Option<String>)>;

/// The inspector's fields, and the task they show.
#[derive(Default)]
struct Inspector {
    form: Option<WidgetId>,
    title: Option<WidgetId>,
    done: Option<WidgetId>,
    due: Option<WidgetId>,
    time: Option<WidgetId>,
    alert: Option<WidgetId>,
    repeat: Option<WidgetId>,
    priority: Option<WidgetId>,
    list: Option<WidgetId>,
    link: Option<WidgetId>,
    notes: Option<WidgetId>,
    problem: Option<WidgetId>,
    shows: Option<Held>,
    note: Option<String>,
    typed: HashSet<Field>,
}

/// What the inspector shows of a task: texts, and choices with the one chosen.
struct Values {
    title: String,
    done: bool,
    due: String,
    time: String,
    alert: (Vec<String>, usize),
    repeat: (Vec<String>, usize),
    priority: usize,
    lists: Vec<String>,
    list: usize,
    link: String,
    notes: String,
}

/// Whether the person's lists are reachable, and what went wrong with an account.
#[derive(Debug, Default)]
pub struct Status {
    pub offline: bool,
    pub failed: Vec<(String, String)>,
}

impl Status {
    /// Keeps what went wrong with `account`, once until the next full sync.
    pub fn fail(&mut self, account: String, problem: String) {
        let failure = (account, problem);
        if !self.failed.contains(&failure) {
            self.failed.push(failure);
        }
    }
}

pub struct TasksView {
    ui: Ui,
    host: WidgetId,
    sidebar: WidgetId,
    search: WidgetId,
    table: WidgetId,
    empty: WidgetId,
    signals: Rc<RefCell<Vec<Signal>>>,
    pub library: Library,
    pub status: Status,
    pub formats: DateFormats,
    zone: TimeZone,
    shown: Shown,
    query: String,
    rows: Vec<Held>,
    selected: Option<Held>,
    fresh: Option<Held>,
    show_completed: bool,
    inspector: Inspector,
    settle_at: Option<Instant>,
    history: Vec<Step>,
    reordering: bool,
    setup: Option<Setup>,
    sheet: Option<(&'static str, WidgetId)>,
    requests: Vec<Request>,
    seen: u64,
    danger: Color,
    pub calendar_installed: bool,
}

fn push(signals: &Rc<RefCell<Vec<Signal>>>, signal: Signal) {
    signals.borrow_mut().push(signal);
}

fn sender(signals: &Rc<RefCell<Vec<Signal>>>) -> impl Fn(Signal) + 'static {
    let signals = Rc::clone(signals);
    move |signal| push(&signals, signal)
}

fn boxed(widget: impl Widget + 'static) -> Box<dyn Widget> {
    Box::new(widget)
}

fn alert_title(minutes: Option<i64>) -> String {
    match minutes {
        None => tr!("None"),
        Some(0) => tr!("At the time it is due"),
        Some(1440) => tr!("1 day before"),
        Some(60) => tr!("1 hour before"),
        Some(minutes) => tr!("{minutes} minutes before", minutes = minutes),
    }
}

fn repeat_title(frequency: Option<Frequency>) -> String {
    match frequency {
        None => tr!("Never"),
        Some(Frequency::Daily) => tr!("Every Day"),
        Some(Frequency::Weekly) => tr!("Every Week"),
        Some(Frequency::Monthly) => tr!("Every Month"),
        Some(_) => tr!("Every Year"),
    }
}

fn simple(rule: &Rule) -> bool {
    rule.interval == 1 && *rule == Rule::new(rule.frequency)
}

fn hex_colour(text: &str) -> Option<Color> {
    let hex = text.trim().strip_prefix('#').filter(|hex| hex.len() == 6)?;
    let channel = |at: usize| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok();
    Some(Color {
        r: channel(0)?,
        g: channel(2)?,
        b: channel(4)?,
        a: 255,
    })
}

fn dot(colour: Color) -> Option<Image> {
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><circle cx="8" cy="8" r="4.5" fill="#{:02X}{:02X}{:02X}"/></svg>"##,
        colour.r, colour.g, colour.b
    );
    Image::from_svg(svg.as_bytes(), DOT_PIXELS, DOT_PIXELS)
}

fn shown_list_name(library: &Library, info: &ListInfo) -> String {
    match info.gone {
        true => tr!(
            "{list} — no longer on the server",
            list = list_name(library, info)
        ),
        false => list_name(library, info),
    }
}

fn priority_marks(priority: Priority) -> &'static str {
    match priority {
        Priority::High => "!!! ",
        Priority::Medium => "!! ",
        Priority::Low => "! ",
        Priority::None => "",
    }
}

const PRIORITIES: [Priority; 4] = [
    Priority::None,
    Priority::Low,
    Priority::Medium,
    Priority::High,
];

impl TasksView {
    pub fn new(library: Library, appearance: Appearance) -> Self {
        let signals = Rc::new(RefCell::new(Vec::new()));
        let mut host = FreeLayout::new();
        let host_id = Widget::id(&host);
        let (pick, search, select, activate, drag) = (
            sender(&signals),
            sender(&signals),
            sender(&signals),
            sender(&signals),
            sender(&signals),
        );
        let sidebar = host.insert(
            Table::new(vec![
                Column::new("", SIDEBAR_WIDTH - COUNT_WIDTH).flexible(),
                Column::new("", COUNT_WIDTH).numeric(),
            ])
            .without_header()
            .sidebar()
            .label(&tr!("Lists"))
            .on_selection(move |keys| {
                if let Some(key) = keys.first() {
                    pick(Signal::Sidebar(key.clone()));
                }
            }),
            Rect::default(),
        );
        let search = host.insert(
            SearchField::new(&tr!("Search"), "", move |text| {
                search(Signal::Search(text.to_owned()));
            }),
            Rect::default(),
        );
        let table = host.insert(
            Table::new(vec![
                Column::new(&tr!("Done"), 32.0).unsortable(),
                Column::new(&tr!("Title"), 200.0).flexible().unsortable(),
                Column::new(&tr!("Due"), 150.0).unsortable(),
                Column::new(&tr!("List"), 120.0).unsortable(),
            ])
            .without_header()
            .label(&tr!("Tasks"))
            .on_selection(move |keys| select(Signal::Selected(keys.to_vec())))
            .on_activate(move |_| activate(Signal::Activate))
            .on_drag(move |_, _| drag(Signal::Drag)),
            Rect::default(),
        );
        let empty = host.insert(Label::heading(""), Rect::default());
        let mut ui = Ui::new(
            Box::new(host),
            Context::new(TextSystem::new(), appearance.palette()),
        );
        ui.set_appearance(appearance);
        let shown = Shown::List(
            library
                .lists
                .first()
                .map(|list| list.info.id.clone())
                .unwrap_or_default(),
        );
        let mut view = Self {
            ui,
            host: host_id,
            sidebar,
            search,
            table,
            empty,
            signals,
            library,
            status: Status::default(),
            formats: DateFormats::from_env(),
            zone: bande_datetime::local_zone(),
            shown,
            query: String::new(),
            rows: Vec::new(),
            selected: None,
            fresh: None,
            show_completed: false,
            inspector: Inspector::default(),
            settle_at: None,
            history: Vec::new(),
            reordering: false,
            setup: None,
            sheet: None,
            requests: Vec::new(),
            seen: 0,
            danger: appearance.palette().danger,
            calendar_installed: false,
        };
        view.refresh();
        view.ui.set_focus(table);
        view
    }

    pub fn ui(&mut self) -> &mut Ui {
        &mut self.ui
    }

    /// Lays the window out at `width` by `height` and draws it.
    pub fn draw(&mut self, width: u32, height: u32) -> Scene {
        self.layout(width as f32, height as f32);
        self.ui.scene(width, height)
    }

    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// The task selected in the window.
    pub fn selected(&self) -> Option<Held> {
        self.selected.clone()
    }

    pub fn showing_completed(&self) -> bool {
        self.show_completed
    }

    /// Whether the command can run now.
    pub fn can(&self, command: &str) -> bool {
        let task = self.selected_task();
        let list = self.current_list();
        match command {
            MARK_DONE | DELETE_TASK => task.is_some_and(|(found, task)| self.writable(found, task)),
            NEW_SUBTASK => task.is_some_and(|(found, task)| {
                self.writable(found, task) && self.takes_tasks(found.list)
            }),
            MOVE_UP | MOVE_DOWN => {
                matches!(self.shown, Shown::List(_))
                    && task.is_some_and(|(found, task)| self.writable(found, task))
            }
            UNDO => !self.history.is_empty(),
            RENAME_LIST => list.is_some_and(|list| !self.library.lists[list].info.read_only),
            DELETE_LIST => list.is_some_and(|list| {
                let info = &self.library.lists[list].info;
                info.gone || (self.library.lists.len() > 1 && !info.read_only)
            }),
            REMOVE_ACCOUNT => {
                list.is_some_and(|list| self.library.lists[list].info.account != LOCAL_ACCOUNT)
            }
            _ => true,
        }
    }

    fn writable(&self, found: Found, task: &TaskObject) -> bool {
        !task.read_only && !self.library.lists[found.list].info.read_only
    }

    fn takes_tasks(&self, list: usize) -> bool {
        let info = &self.library.lists[list].info;
        !info.read_only && !info.gone
    }

    fn current_list(&self) -> Option<usize> {
        match &self.shown {
            Shown::List(id) => self.library.list_index(id),
            _ => None,
        }
    }

    fn selected_task(&self) -> Option<(Found, &TaskObject)> {
        let held = self.selected.as_ref()?;
        let found = self.library.find(&held.list, &held.uid)?;
        Some((found, self.library.task(found)?))
    }

    /// Whether the person is typing in the task `held`, so that a program may not change it now.
    pub fn is_editing(&self, held: &[Held]) -> bool {
        (self.settle_at.is_some() || !self.inspector.typed.is_empty())
            && self
                .inspector
                .shows
                .as_ref()
                .is_some_and(|shows| held.contains(shows))
    }

    /// Does a program's `work` on the lists and shows it, so that Undo no longer puts back what
    /// the program changed; `false` when one of `held` is being edited.
    pub fn change_for_program(
        &mut self,
        held: &[Held],
        work: impl FnOnce(&mut Library) -> bool,
    ) -> bool {
        if self.is_editing(held) {
            return false;
        }
        if !work(&mut self.library) {
            self.library.read_again();
        }
        self.history.retain(|step| {
            !step
                .iter()
                .any(|(list, uid, _)| held.iter().any(|it| it.list == *list && it.uid == *uid))
        });
        self.refresh();
        true
    }

    /// Keeps what is typed in the inspector now.
    pub fn finish_editing(&mut self) {
        self.apply_typed();
    }

    pub fn alert(&mut self, title: &str, message: &str) {
        if self.ui.has_sheet() {
            return;
        }
        self.ui
            .present_sheet(Alert::new(title, message, |_| {}).primary(&tr!("OK"), "ok"));
    }

    fn sync_soon(&mut self) {
        self.requests.push(Request::Sync);
    }

    fn day_bounds(&self, day: Date) -> (Timestamp, Timestamp) {
        let start = day
            .to_zoned(self.zone.clone())
            .map_or(Timestamp::MIN, |at| at.timestamp());
        let end = day
            .tomorrow()
            .ok()
            .and_then(|next| next.to_zoned(self.zone.clone()).ok())
            .map_or(Timestamp::MAX, |at| at.timestamp());
        (start, end)
    }

    fn due_text(&self, due: &Moment) -> String {
        let today = Zoned::now().with_time_zone(self.zone.clone()).date();
        let day = due.to_zoned(&self.zone).date();
        let date = match day {
            day if day == today => tr!("Today"),
            day if today.tomorrow().ok() == Some(day) => tr!("Tomorrow"),
            day if today.yesterday().ok() == Some(day) => tr!("Yesterday"),
            _ => self
                .formats
                .date(&due.to_zoned(&self.zone), day.year() != today.year()),
        };
        match due.is_date() {
            true => date,
            false => format!(
                "{date}, {}",
                self.formats.clock_time(&due.to_zoned(&self.zone))
            ),
        }
    }

    fn overdue(&self, todo: &Todo) -> bool {
        let Some(due) = &todo.due else {
            return false;
        };
        let now = Timestamp::now();
        match due.is_date() {
            true => self.day_bounds(due.date()).1 <= now,
            false => due.timestamp(&self.zone) < now,
        }
    }

    fn row(&self, found: Found, task: &TaskObject, with_list: bool) -> Row {
        let todo = &task.todo;
        let danger = self.danger;
        let mark = match todo.done() {
            true => "✓",
            false => "○",
        };
        let title = format!("{}{}", priority_marks(todo.priority), named(todo));
        let due = todo
            .due
            .as_ref()
            .map(|due| self.due_text(due))
            .unwrap_or_default();
        let mut due = Cell::new(due).muted();
        if !todo.done() && self.overdue(todo) {
            due = due.tinted(danger);
        }
        let list = match with_list {
            true => list_name(&self.library, &self.library.lists[found.list].info),
            false => String::new(),
        };
        let key = format!("{ROW}{}", self.rows.len());
        let mut row = Row::new(
            key,
            vec![
                Cell::new(mark),
                Cell::new(title).label(),
                due,
                Cell::new(list).muted(),
            ],
        );
        if todo.done() {
            row = row.dimmed();
        }
        row
    }

    fn open_in(&self, list: usize) -> Vec<(Found, &TaskObject)> {
        let mut tasks: Vec<(Found, &TaskObject)> = self
            .library
            .tasks()
            .filter(|(found, task)| {
                found.list == list && (self.show_completed || !task.todo.done())
            })
            .collect();
        tasks.sort_by_key(|(_, task)| (task.todo.done(), task.todo.sort_order()));
        tasks
    }

    /// The rows of `tasks`, each with the tasks that are part of it beneath.
    fn nested(&mut self, tasks: &[(Found, &TaskObject)], with_list: bool) -> Vec<Row> {
        let uids: HashSet<&str> = tasks
            .iter()
            .map(|(_, task)| task.todo.uid.as_str())
            .collect();
        let tops: Vec<(Found, TaskObject)> = tasks
            .iter()
            .filter(|(_, task)| {
                task.todo
                    .parent
                    .as_deref()
                    .is_none_or(|parent| !uids.contains(parent))
            })
            .map(|(found, task)| (*found, (*task).clone()))
            .collect();
        let all: Vec<(Found, TaskObject)> = tasks
            .iter()
            .map(|(found, task)| (*found, (*task).clone()))
            .collect();
        let mut seen = HashSet::new();
        let mut rows: Vec<Row> = tops
            .iter()
            .map(|(found, task)| self.with_children(*found, task, &all, with_list, &mut seen))
            .collect();
        for (found, task) in &all {
            if !seen.contains(&task.todo.uid) {
                rows.push(self.with_children(*found, task, &all, with_list, &mut seen));
            }
        }
        rows
    }

    fn with_children(
        &mut self,
        found: Found,
        task: &TaskObject,
        all: &[(Found, TaskObject)],
        with_list: bool,
        seen: &mut HashSet<String>,
    ) -> Row {
        seen.insert(task.todo.uid.clone());
        let row = self.row(found, task, with_list);
        if let Some(held) = Held::of(&self.library, found) {
            self.rows.push(held);
        }
        let mut children = Vec::new();
        for (at, child) in all {
            if child.todo.parent.as_deref() == Some(task.todo.uid.as_str())
                && !seen.contains(&child.todo.uid)
            {
                children.push(self.with_children(*at, child, all, with_list, seen));
            }
        }
        match children.is_empty() {
            true => row,
            false => row.children(children),
        }
    }

    fn refresh_sidebar(&mut self) {
        let accent = self.ui.context().palette.accent;
        let mut rows = vec![
            Row::new(TODAY, vec![Cell::new(tr!("Today"))]),
            Row::new(SCHEDULED, vec![Cell::new(tr!("Scheduled"))]),
            Row::new(ALL, vec![Cell::new(tr!("All"))]),
        ];
        let mut headings = Vec::new();
        for account in &self.library.accounts {
            let lists: Vec<&ListInfo> = self
                .library
                .lists
                .iter()
                .map(|list| &list.info)
                .filter(|info| info.account == account.id)
                .collect();
            if lists.is_empty() {
                continue;
            }
            let mut title = match account.kind {
                AccountKind::Local => tr!("On This Computer"),
                AccountKind::CalDav { .. } => account.name.clone(),
            };
            if let Some((_, failed)) = self.status.failed.iter().find(|(id, _)| *id == account.id) {
                title = tr!(
                    "{account} — {problem}",
                    account = title,
                    problem = failed.clone()
                );
            } else if self.status.offline && account.kind != AccountKind::Local {
                title = tr!("{account} — offline", account = title);
            }
            headings.push(Heading::new(rows.len(), title));
            for info in lists {
                let open = self
                    .library
                    .lists
                    .iter()
                    .find(|list| list.info.id == info.id)
                    .map_or(0, |list| {
                        list.items
                            .iter()
                            .filter_map(|it| it.shown())
                            .filter(|task| !task.todo.done())
                            .count()
                    });
                let colour = hex_colour(&info.colour).unwrap_or(accent);
                let name = shown_list_name(&self.library, info);
                rows.push(Row::new(
                    format!("{LIST}{}", info.id),
                    vec![
                        Cell::new(name).icon(dot(colour)).label(),
                        Cell::new(open.to_string()).muted(),
                    ],
                ));
            }
        }
        let selected = match &self.shown {
            Shown::Today => TODAY.to_owned(),
            Shown::Scheduled => SCHEDULED.to_owned(),
            Shown::All => ALL.to_owned(),
            Shown::List(id) => format!("{LIST}{id}"),
        };
        if let Some(sidebar) = self.ui.widget_as::<Table>(self.sidebar) {
            sidebar.set_rows(rows);
            sidebar.set_headings(headings);
            sidebar.select(&[selected]);
        }
    }

    fn refresh_list(&mut self) {
        self.rows.clear();
        let today = Zoned::now().with_time_zone(self.zone.clone()).date();
        let end_of_today = self.day_bounds(today).1;
        let words: Vec<String> = self
            .query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let library = &self.library;
        let mut headings = Vec::new();
        let rows: Vec<Row> = if !words.is_empty() {
            let mut found: Vec<(Found, &TaskObject)> = library
                .tasks()
                .filter(|(_, task)| {
                    let texts = [
                        task.todo.summary.to_lowercase(),
                        task.todo.description.to_lowercase(),
                    ];
                    words
                        .iter()
                        .all(|word| texts.iter().any(|text| text.contains(word)))
                })
                .collect();
            found.sort_by_key(|(found, task)| {
                (task.todo.done(), found.list, task.todo.sort_order())
            });
            let found: Vec<(Found, TaskObject)> = found
                .into_iter()
                .map(|(at, task)| (at, task.clone()))
                .collect();
            found
                .iter()
                .map(|(at, task)| {
                    let row = self.row(*at, task, true);
                    self.rows.extend(Held::of(&self.library, *at));
                    row
                })
                .collect()
        } else {
            match self.shown.clone() {
                Shown::List(id) => {
                    let index = library.list_index(&id).unwrap_or(0);
                    let tasks: Vec<(Found, TaskObject)> = self
                        .open_in(index)
                        .into_iter()
                        .map(|(at, task)| (at, task.clone()))
                        .collect();
                    let borrowed: Vec<(Found, &TaskObject)> =
                        tasks.iter().map(|(at, task)| (*at, task)).collect();
                    self.nested(&borrowed, false)
                }
                Shown::All => {
                    let mut rows = Vec::new();
                    for index in 0..self.library.lists.len() {
                        let tasks: Vec<(Found, TaskObject)> = self
                            .open_in(index)
                            .into_iter()
                            .map(|(at, task)| (at, task.clone()))
                            .collect();
                        if tasks.is_empty() {
                            continue;
                        }
                        let info = &self.library.lists[index].info;
                        let title = list_name(&self.library, info);
                        headings.push(Heading::new(self.rows.len(), title));
                        let borrowed: Vec<(Found, &TaskObject)> =
                            tasks.iter().map(|(at, task)| (*at, task)).collect();
                        rows.extend(self.nested(&borrowed, false));
                    }
                    rows
                }
                shown => {
                    let zone = self.zone.clone();
                    let mut due: Vec<(Timestamp, Found, TaskObject)> = library
                        .tasks()
                        .filter(|(_, task)| !task.todo.done())
                        .filter_map(|(at, task)| {
                            let when = task.todo.due.as_ref()?.timestamp(&zone);
                            let fits = shown == Shown::Scheduled || when < end_of_today;
                            fits.then(|| (when, at, task.clone()))
                        })
                        .collect();
                    due.sort_by_key(|(when, _, task)| (*when, task.todo.sort_order()));
                    let mut rows = Vec::new();
                    let mut last = None;
                    for (when, at, task) in &due {
                        let day =
                            Some(when.to_zoned(zone.clone()).date()).filter(|day| *day >= today);
                        if shown == Shown::Scheduled && (rows.is_empty() || last != day) {
                            let title = match day {
                                None => tr!("Overdue"),
                                Some(day) => self.due_text(&Moment::Date(day)),
                            };
                            headings.push(Heading::new(rows.len(), title));
                        }
                        last = day;
                        rows.push(self.row(*at, task, true));
                        self.rows.extend(Held::of(&self.library, *at));
                    }
                    rows
                }
            }
        };
        let empty = match (rows.is_empty(), words.is_empty(), &self.shown) {
            (false, ..) => String::new(),
            (true, false, _) => tr!("No tasks match “{search}”", search = self.query.clone()),
            (true, true, Shown::Today) => tr!("Nothing Due Today"),
            (true, true, Shown::Scheduled) => tr!("Nothing Scheduled"),
            (true, true, _) => tr!("No Tasks"),
        };
        let keys: Vec<String> = (0..self.rows.len())
            .map(|at| format!("{ROW}{at}"))
            .collect();
        let selected: Vec<String> = self
            .selected
            .as_ref()
            .and_then(|held| self.rows.iter().position(|row| row == held))
            .map(|at| format!("{ROW}{at}"))
            .into_iter()
            .collect();
        if let Some(table) = self.ui.widget_as::<Table>(self.table) {
            table.set_rows(rows);
            table.set_headings(headings);
            table.set_expanded_rows(keys);
            table.select(&selected);
        }
        if selected.is_empty() {
            self.selected = None;
        }
        if let Some(label) = self.ui.widget_as::<Label>(self.empty) {
            label.set_text(&empty);
        }
    }

    /// Shows the tasks in `zone`, the system's time zone now.
    pub fn set_zone(&mut self, zone: TimeZone) {
        self.zone = zone;
        self.refresh();
    }

    /// Shows the lists and the selected task again, after a change.
    pub fn refresh(&mut self) {
        self.seen = self.library.revision();
        if let Shown::List(id) = &self.shown
            && self.library.list_index(id).is_none()
        {
            self.shown = Shown::List(
                self.library
                    .lists
                    .first()
                    .map(|list| list.info.id.clone())
                    .unwrap_or_default(),
            );
        }
        self.refresh_sidebar();
        self.refresh_list();
        self.refresh_inspector();
    }

    /// Whether the lists changed since they were last shown.
    pub fn follow(&mut self) {
        if self.library.revision() != self.seen {
            self.refresh();
        }
    }

    fn refresh_inspector(&mut self) {
        let selected = self
            .selected_task()
            .map(|(found, task)| (found, task.clone()));
        let note = selected
            .as_ref()
            .and_then(|(found, task)| self.note(*found, task));
        if let Some((found, task)) = &selected
            && self.inspector.form.is_some()
            && self.inspector.shows == self.selected
            && (self.inspector.note == note
                || self.settle_at.is_some()
                || !self.inspector.typed.is_empty())
        {
            let values = self.values(*found, task);
            self.fill(&values);
            return;
        }
        let old = self.inspector.form.take();
        self.inspector = Inspector::default();
        let Some((found, task)) = selected else {
            if let Some(old) = old
                && let Some(host) = self.ui.widget_as::<FreeLayout>(self.host)
            {
                host.remove(old);
            }
            return;
        };
        let values = self.values(found, &task);
        let form = self.inspector_form(&values, note.as_deref());
        if let Some(host) = self.ui.widget_as::<FreeLayout>(self.host) {
            let id = match old {
                Some(old) => host.replace(old, form),
                None => Some(host.insert(form, Rect::default())),
            };
            self.inspector.form = id;
        }
        self.inspector.shows = Held::of(&self.library, found);
        self.inspector.note = note;
    }

    fn note(&self, found: Found, task: &TaskObject) -> Option<String> {
        let info = &self.library.lists[found.list].info;
        match (task.read_only, info.read_only) {
            (true, _) => Some(tr!(
                "This task belongs to an event, so it is changed in Calendar."
            )),
            (false, true) => Some(tr!(
                "The list “{list}” cannot be changed here.",
                list = list_name(&self.library, info)
            )),
            (false, false) if info.gone => Some(tr!(
                "The list “{list}” is no longer on the server. Choose another list for this task, or delete the list to discard its tasks.",
                list = list_name(&self.library, info)
            )),
            (false, false) => None,
        }
    }

    /// What the inspector shows of a task.
    fn values(&self, found: Found, task: &TaskObject) -> Values {
        let todo = &task.todo;
        let due = todo.due.as_ref().map(|due| due.to_zoned(&self.zone));
        let before = todo.alerts_before();
        let alert = match before.as_slice() {
            [] if !todo.has_alerts() => Some(0),
            [one] => ALERTS
                .iter()
                .position(|minutes| *minutes == Some(one.total_seconds() / 60)),
            _ => None,
        };
        let repeat = match &todo.rule {
            None => Some(0),
            Some(rule) if simple(rule) => REPEATS.iter().position(|it| *it == Some(rule.frequency)),
            Some(_) => None,
        };
        let with_custom = |mut choices: Vec<String>, at: Option<usize>| match at {
            Some(at) => (choices, at),
            None => {
                choices.push(tr!("Custom"));
                let at = choices.len() - 1;
                (choices, at)
            }
        };
        Values {
            title: todo.summary.clone(),
            done: todo.done(),
            due: due
                .as_ref()
                .map(|due| self.formats.numeric_date(due.date()))
                .unwrap_or_default(),
            time: due
                .as_ref()
                .filter(|_| todo.due.as_ref().is_some_and(|it| !it.is_date()))
                .map(|due| self.formats.clock_time(due))
                .unwrap_or_default(),
            alert: with_custom(ALERTS.iter().map(|it| alert_title(*it)).collect(), alert),
            repeat: with_custom(REPEATS.iter().map(|it| repeat_title(*it)).collect(), repeat),
            priority: PRIORITIES
                .iter()
                .position(|it| *it == todo.priority)
                .unwrap_or(0),
            lists: self
                .library
                .lists
                .iter()
                .map(|list| shown_list_name(&self.library, &list.info))
                .collect(),
            list: found.list,
            link: todo.url.clone(),
            notes: todo.description.clone(),
        }
    }

    /// Shows `values` in the inspector, but for what is being typed or has the focus.
    fn fill(&mut self, values: &Values) {
        let focus = self.ui.focus();
        let free = |id: Option<WidgetId>, field: Field| {
            id.filter(|id| Some(*id) != focus && !self.inspector.typed.contains(&field))
        };
        let texts = [
            (free(self.inspector.title, Field::Title), &values.title),
            (free(self.inspector.due, Field::Due), &values.due),
            (free(self.inspector.time, Field::Time), &values.time),
            (free(self.inspector.link, Field::Link), &values.link),
        ];
        for (id, text) in texts {
            if let Some(id) = id {
                self.ui.update_widget::<TextField>(id, |field, _| {
                    if field.text() != *text {
                        field.replace_text(text);
                    }
                });
            }
        }
        if let Some(id) = free(self.inspector.notes, Field::Notes) {
            self.ui.update_widget::<TextView>(id, |view, _| {
                if view.text() != values.notes {
                    view.set_text(&values.notes);
                }
            });
        }
        if let Some(id) = self.inspector.done {
            let state = match values.done {
                true => CheckState::On,
                false => CheckState::Off,
            };
            self.ui
                .update_widget::<Checkbox>(id, |checkbox, cx| checkbox.set_state(cx, state));
        }
        let priorities: Vec<String> = PRIORITIES.iter().map(|it| priority_title(*it)).collect();
        let popups = [
            (self.inspector.alert, &values.alert.0, values.alert.1),
            (self.inspector.repeat, &values.repeat.0, values.repeat.1),
            (self.inspector.priority, &priorities, values.priority),
            (self.inspector.list, &values.lists, values.list),
        ];
        for (id, choices, selected) in popups {
            if let Some(id) = id {
                self.ui.update_widget::<PopUpButton>(id, |popup, _| {
                    popup.set_choices(choices, selected);
                });
            }
        }
        self.signals
            .borrow_mut()
            .retain(|signal| !matches!(signal, Signal::Typed(_)));
    }

    fn inspector_form(&mut self, values: &Values, note: Option<&str>) -> ScrollView {
        let mut lines = Vec::new();
        let signals = Rc::clone(&self.signals);
        let field = |label: &str, placeholder: &str, text: &str, which: Field| {
            let send = sender(&signals);
            TextField::new(placeholder, text, move |_| send(Signal::Typed(which)))
                .named(label, None)
        };
        let title = field(&tr!("Title"), &tr!("New Task"), &values.title, Field::Title);
        self.inspector.title = Some(title.id());
        lines.push(FormLine::Wide(boxed(title)));
        let done = sender(&self.signals);
        let state = match values.done {
            true => CheckState::On,
            false => CheckState::Off,
        };
        let done = Checkbox::new(&tr!("Done"), state, move |on| done(Signal::Done(on)));
        self.inspector.done = Some(done.id());
        lines.push(FormLine::Wide(boxed(done)));
        if let Some(note) = note {
            lines.push(FormLine::Wide(boxed(Label::new(note).secondary())));
        }
        lines.push(FormLine::Heading(tr!("When")));
        let today = self
            .formats
            .numeric_date(Zoned::now().with_time_zone(self.zone.clone()).date());
        let due = field(&tr!("Due"), &today, &values.due, Field::Due);
        self.inspector.due = Some(due.id());
        lines.push(FormLine::Row(tr!("Due"), boxed(due)));
        let time = field(&tr!("Time"), &tr!("All day"), &values.time, Field::Time);
        self.inspector.time = Some(time.id());
        lines.push(FormLine::Row(tr!("Time"), boxed(time)));
        let problem = Label::new("").secondary();
        self.inspector.problem = Some(problem.id());
        lines.push(FormLine::Wide(boxed(problem)));
        let priorities: Vec<String> = PRIORITIES.iter().map(|it| priority_title(*it)).collect();
        let popups = [
            (tr!("Alert"), &values.alert.0, values.alert.1, Choice::Alert),
            (
                tr!("Repeats"),
                &values.repeat.0,
                values.repeat.1,
                Choice::Repeat,
            ),
            (
                tr!("Priority"),
                &priorities,
                values.priority,
                Choice::Priority,
            ),
            (tr!("List"), &values.lists, values.list, Choice::List),
        ];
        for (label, choices, selected, choice) in popups {
            if choice == Choice::Priority {
                lines.push(FormLine::Heading(tr!("Details")));
            }
            let chose = sender(&self.signals);
            let popup = PopUpButton::new(&label, choices, selected, move |at| {
                chose(Signal::Chose(choice, at));
            });
            let id = Some(popup.id());
            match choice {
                Choice::Alert => self.inspector.alert = id,
                Choice::Repeat => self.inspector.repeat = id,
                Choice::Priority => self.inspector.priority = id,
                Choice::List => self.inspector.list = id,
            }
            lines.push(FormLine::Row(label, boxed(popup)));
        }
        let link = field(&tr!("Link"), "https://", &values.link, Field::Link);
        self.inspector.link = Some(link.id());
        lines.push(FormLine::Row(tr!("Link"), boxed(link)));
        lines.push(FormLine::Heading(tr!("Notes")));
        let send = sender(&self.signals);
        let notes = TextView::new(&tr!("Notes"), &values.notes, move |_| {
            send(Signal::Typed(Field::Notes));
        })
        .named(&tr!("Notes"))
        .visible_lines(6);
        self.inspector.notes = Some(notes.id());
        lines.push(FormLine::Wide(boxed(notes)));
        ScrollView::new(Form::new(&tr!("Task"), lines))
    }

    fn text_of(&self, id: Option<WidgetId>) -> Option<String> {
        let id = id?;
        self.ui
            .widget_ref::<TextField>(id)
            .map(TextField::text)
            .or_else(|| self.ui.widget_ref::<TextView>(id).map(TextView::text))
    }

    fn set_problem(&mut self, problem: &str) {
        if let Some(label) = self
            .inspector
            .problem
            .and_then(|id| self.ui.widget_as::<Label>(id))
        {
            label.set_text(problem);
        }
    }

    /// The due moment typed, or why it cannot be read.
    fn typed_due(&self) -> Result<Option<Moment>, String> {
        let day = self.text_of(self.inspector.due).unwrap_or_default();
        let time = self.text_of(self.inspector.time).unwrap_or_default();
        if day.trim().is_empty() {
            return Ok(None);
        }
        let today = Zoned::now().with_time_zone(self.zone.clone()).date();
        let Some(day) = self.formats.parse_date(&day) else {
            return Err(tr!(
                "Enter the day it is due, such as {day}.",
                day = self.formats.numeric_date(today)
            ));
        };
        if time.trim().is_empty() {
            return Ok(Some(Moment::Date(day)));
        }
        let Some(time) = self.formats.parse_time(&time) else {
            return Err(tr!("Enter a time such as 14:30, or nothing for all day."));
        };
        day.to_datetime(time)
            .to_zoned(self.zone.clone())
            .map(|at| Some(Moment::in_zone(at)))
            .map_err(|error| error.to_string())
    }

    /// Writes what was typed in the inspector to the task it shows.
    fn apply_typed(&mut self) {
        self.settle_at = None;
        if self.inspector.typed.is_empty() {
            return;
        }
        let Some(held) = self.inspector.shows.clone() else {
            return;
        };
        let typed = std::mem::take(&mut self.inspector.typed);
        let has = |field: Field| typed.contains(&field);
        let title = self.text_of(self.inspector.title);
        let link = self.text_of(self.inspector.link);
        let notes = self.text_of(self.inspector.notes);
        let due = match has(Field::Due) || has(Field::Time) {
            true => match self.typed_due() {
                Ok(due) => Some(due),
                Err(problem) => {
                    self.set_problem(&problem);
                    None
                }
            },
            false => None,
        };
        if due.is_some() {
            self.set_problem("");
        }
        self.change(&held, |todo| {
            if has(Field::Title)
                && let Some(title) = &title
            {
                title.trim().clone_into(&mut todo.summary);
            }
            if has(Field::Link)
                && let Some(link) = &link
            {
                link.trim().clone_into(&mut todo.url);
            }
            if has(Field::Notes)
                && let Some(notes) = &notes
            {
                notes.clone_into(&mut todo.description);
            }
            if let Some(due) = &due {
                let timed = |due: &Option<Moment>| due.as_ref().is_some_and(|it| !it.is_date());
                let alert_when_due = !todo.has_alerts() && timed(due) && !timed(&todo.due);
                let untimed =
                    (timed(&todo.due) && !timed(due)) || (todo.due.is_some() && due.is_none());
                let from_due = todo.alerts_from_due();
                todo.due.clone_from(due);
                if alert_when_due {
                    todo.set_alerts(&[Duration::minutes(0)]);
                } else if untimed {
                    todo.drop_alerts_from_due();
                } else if todo.alerts_from_due() != from_due {
                    todo.anchor_alerts();
                }
            }
        });
        if due.is_none() && (has(Field::Due) || has(Field::Time)) {
            self.inspector.typed.insert(Field::Due);
        }
    }

    /// Changes the task `held` as the person asked, remembering it for Undo.
    fn change(&mut self, held: &Held, edit: impl FnOnce(&mut Todo)) -> bool {
        let Some(found) = self.library.find(&held.list, &held.uid) else {
            return false;
        };
        let Some(mut task) = self.library.task(found).cloned() else {
            return false;
        };
        let before = task.clone();
        edit(&mut task.todo);
        if task == before {
            return true;
        }
        if !self.writable(found, &task) {
            self.refuse_change(found.list);
            return false;
        }
        self.remember(vec![found]);
        let put = self.library.put(found.list, task).is_some();
        self.after_change(found.list);
        put
    }

    fn refuse_change(&mut self, list: usize) {
        let list = list_name(&self.library, &self.library.lists[list].info);
        self.alert(
            &tr!("The task cannot be changed"),
            &tr!("The list “{list}” cannot be changed here.", list = list),
        );
        self.refresh();
    }

    fn remember(&mut self, found: Vec<Found>) {
        let step: Step = found
            .iter()
            .filter_map(|at| {
                let list = self.library.lists.get(at.list)?;
                let stored = list.items.get(at.item)?;
                let uid = stored.shown()?.todo.uid.clone();
                Some((list.info.id.clone(), uid, Some(stored.data.clone())))
            })
            .collect();
        self.remember_step(step);
    }

    fn remember_step(&mut self, step: Step) {
        if step.is_empty() {
            return;
        }
        self.history.push(step);
        if self.history.len() > MOST_UNDO {
            self.history.remove(0);
        }
    }

    fn after_change(&mut self, list: usize) {
        if let Some(error) = self.library.take_unsaved() {
            self.alert(&tr!("The change could not be kept"), &error);
            self.library.read_again();
        }
        if self
            .library
            .lists
            .get(list)
            .is_some_and(|list| list.info.url.is_some() && !list.info.gone)
        {
            self.sync_soon();
        }
        self.refresh();
    }

    /// Puts back what the last change replaced.
    pub fn undo(&mut self) {
        self.apply_typed();
        let Some(step) = self.history.pop() else {
            return;
        };
        let earlier: Vec<(String, String)> = step
            .iter()
            .filter(|(_, _, data)| data.is_some())
            .map(|(list, uid, _)| (list.clone(), uid.clone()))
            .collect();
        self.library.hold();
        let mut lists = Vec::new();
        for (list, uid, data) in step.into_iter().rev() {
            let Some(index) = self.library.list_index(&list) else {
                continue;
            };
            lists.push(index);
            match (data, self.library.find(&list, &uid)) {
                (Some(data), Some(found)) => {
                    let href = self.library.lists[index].items[found.item].href.clone();
                    if self.library.restore(index, &href, data).is_none() {
                        tracing::warn!("cannot put the task back");
                    }
                }
                (Some(data), None) => {
                    let href = bande_dav::href_for(
                        self.library.lists[index].info.url.as_deref(),
                        &uid,
                        "ics",
                    );
                    let kept = self
                        .library
                        .trash
                        .all()
                        .into_iter()
                        .find(|removed| removed.collection == list && removed.data == data)
                        .map_or(href, |removed| removed.href);
                    if self.library.restore(index, &kept, data).is_none() {
                        tracing::warn!("cannot bring the task back");
                    } else if let Err(error) = self.library.trash.forget(&list, &kept) {
                        tracing::warn!("cannot forget what was brought back: {error}");
                    }
                }
                (None, Some(found)) => {
                    let home = earlier
                        .iter()
                        .find(|(home, it)| *it == uid && *home != list)
                        .map(|(home, _)| self.library.list_index(home));
                    match home {
                        Some(Some(home)) => {
                            if self.library.move_task(found, home).is_none() {
                                tracing::warn!("cannot move the task back");
                            }
                        }
                        Some(None) => {
                            tracing::warn!("cannot move the task back to a list that is gone");
                        }
                        None => {
                            if let Err(error) = self.library.trash(&[found]) {
                                tracing::warn!("cannot take the task back: {error}");
                            }
                        }
                    }
                }
                (None, None) => {}
            }
        }
        self.library.write_held();
        for list in lists {
            self.after_change(list);
        }
    }

    fn new_task(&mut self, parent: bool) {
        self.apply_typed();
        let under = match parent {
            true => self
                .selected_task()
                .map(|(found, task)| (found.list, task.todo.uid.clone())),
            false => None,
        };
        let takes_tasks = |list: &usize| self.takes_tasks(*list);
        let list = match &under {
            Some((list, _)) => Some(*list).filter(takes_tasks),
            None => self
                .current_list()
                .filter(takes_tasks)
                .or_else(|| {
                    self.selected_task()
                        .map(|(found, _)| found.list)
                        .filter(takes_tasks)
                })
                .or_else(|| (0..self.library.lists.len()).find(takes_tasks)),
        };
        let Some(list) = list else {
            return;
        };
        let mut todo = Todo::new(bande_dav::new_uid(), "");
        todo.parent = under.map(|(_, uid)| uid);
        let today = Zoned::now().with_time_zone(self.zone.clone()).date();
        if matches!(self.shown, Shown::Today | Shown::Scheduled) {
            todo.due = Some(Moment::Date(today));
        }
        let last = self
            .open_in(list)
            .iter()
            .map(|(_, task)| task.todo.sort_order())
            .max();
        todo.order = last.map(|last| last + 1);
        let held = Held {
            list: self.library.lists[list].info.id.clone(),
            uid: todo.uid.clone(),
        };
        self.remember_step(vec![(held.list.clone(), held.uid.clone(), None)]);
        if self.library.put(list, TaskObject::new(todo)).is_none() {
            return;
        }
        self.clear_search();
        if !matches!(self.shown, Shown::Today | Shown::Scheduled) {
            self.shown = Shown::List(held.list.clone());
        }
        self.selected = Some(held.clone());
        self.fresh = Some(held);
        self.after_change(list);
        if let Some(title) = self.inspector.title {
            self.ui.set_focus(title);
        }
    }

    /// Takes back a task that was made and left without a title; whether there was one.
    fn discard_fresh(&mut self) -> bool {
        let Some(fresh) = self.fresh.take() else {
            return false;
        };
        if self.selected.as_ref() == Some(&fresh) {
            self.fresh = Some(fresh);
            return false;
        }
        let empty = self.library.find(&fresh.list, &fresh.uid).filter(|found| {
            self.library.task(*found).is_some_and(|task| {
                task.todo.summary.trim().is_empty() && task.todo.description.is_empty()
            })
        });
        let Some(found) = empty else {
            return false;
        };
        if self.history.last().is_some_and(|step| {
            matches!(step.as_slice(), [(list, uid, None)] if *list == fresh.list && *uid == fresh.uid)
        }) {
            self.history.pop();
        }
        if let Err(error) = self.library.trash(&[found]) {
            tracing::warn!("cannot take back the empty task: {error}");
        }
        true
    }

    fn toggle_done(&mut self) {
        self.apply_typed();
        let Some((_, task)) = self.selected_task() else {
            return;
        };
        let done = !task.todo.done();
        let Some(held) = self.selected.clone() else {
            return;
        };
        let zone = self.zone.clone();
        self.change(&held, |todo| {
            if !(done && todo.advance(&zone)) {
                todo.set_done(done, Timestamp::now());
            }
        });
    }

    fn delete_task(&mut self) {
        self.apply_typed();
        let Some((found, task)) = self.selected_task() else {
            return;
        };
        if !self.writable(found, task) {
            return;
        }
        let uid = task.todo.uid.clone();
        let mut all = vec![found];
        all.extend(self.library.subtasks(found.list, &uid));
        if all.iter().any(|at| {
            self.library
                .task(*at)
                .is_some_and(|task| !self.writable(*at, task))
        }) {
            self.refuse_change(found.list);
            return;
        }
        self.remember(all.clone());
        let position = self
            .selected
            .as_ref()
            .and_then(|held| self.rows.iter().position(|row| row == held));
        if let Err(error) = self.library.trash(&all) {
            self.alert(&tr!("The task could not be removed"), &error.to_string());
            self.library.read_again();
        }
        self.selected = None;
        self.after_change(found.list);
        self.selected = position.and_then(|at| self.rows.get(at).or(self.rows.last()).cloned());
        self.refresh();
    }

    /// Puts the selected task `by` places further down its list, or up.
    fn move_by(&mut self, by: isize) {
        self.apply_typed();
        if !matches!(self.shown, Shown::List(_)) {
            return;
        }
        let Some((found, task)) = self.selected_task() else {
            return;
        };
        let parent = task.todo.parent.clone();
        let siblings: Vec<(Found, i64)> = self
            .open_in(found.list)
            .into_iter()
            .filter(|(_, task)| task.todo.parent == parent)
            .map(|(at, task)| (at, task.todo.sort_order()))
            .collect();
        let Some(at) = siblings.iter().position(|(it, _)| *it == found) else {
            return;
        };
        let to = at
            .saturating_add_signed(by)
            .min(siblings.len().saturating_sub(1));
        self.place(found, &siblings, at, to);
    }

    /// Gives the task at `from` among `siblings` the place `to`, numbering them again.
    fn place(&mut self, found: Found, siblings: &[(Found, i64)], from: usize, to: usize) {
        if from == to {
            return;
        }
        let mut order: Vec<Found> = siblings.iter().map(|(at, _)| *at).collect();
        let moved = order.remove(from);
        order.insert(to, moved);
        let changed: Vec<(Found, i64)> = order
            .iter()
            .enumerate()
            .map(|(place, at)| (*at, place as i64 + 1))
            .filter(|(at, place)| {
                siblings
                    .iter()
                    .find(|(it, _)| it == at)
                    .is_none_or(|(_, order)| order != place)
            })
            .collect();
        if changed.iter().any(|(at, _)| {
            self.library
                .task(*at)
                .is_none_or(|task| !self.writable(*at, task))
        }) {
            self.refuse_change(found.list);
            return;
        }
        self.remember(changed.iter().map(|(at, _)| *at).collect());
        self.library.hold();
        for (at, place) in changed {
            if let Some(mut task) = self.library.task(at).cloned() {
                task.todo.order = Some(place);
                if self.library.put(at.list, task).is_none() {
                    tracing::warn!("cannot keep where a task was put");
                }
            }
        }
        self.library.write_held();
        self.after_change(found.list);
    }

    /// Drops the dragged task at `point`, in the place of the task there.
    fn drop_at(&mut self, point: Point) {
        let Some(row) = self
            .ui
            .widget_ref::<Table>(self.table)
            .and_then(|table| table.row_at(point))
        else {
            return;
        };
        let (Some((found, task)), Some(target)) =
            (self.selected_task(), self.rows.get(row).cloned())
        else {
            return;
        };
        let Some(target) = self.library.find(&target.list, &target.uid) else {
            return;
        };
        if target.list != found.list || !matches!(self.shown, Shown::List(_)) {
            return;
        }
        let parent = task.todo.parent.clone();
        let siblings: Vec<(Found, i64)> = self
            .open_in(found.list)
            .into_iter()
            .filter(|(_, task)| task.todo.parent == parent)
            .map(|(at, task)| (at, task.todo.sort_order()))
            .collect();
        let from = siblings.iter().position(|(it, _)| *it == found);
        let to = siblings.iter().position(|(it, _)| *it == target);
        if let (Some(from), Some(to)) = (from, to) {
            self.place(found, &siblings, from, to);
        }
    }

    fn choose(&mut self, choice: Choice, at: usize) {
        self.apply_typed();
        let Some(held) = self.selected.clone() else {
            return;
        };
        match choice {
            Choice::Alert => {
                let Some(minutes) = ALERTS.get(at) else {
                    return;
                };
                let before: Vec<Duration> =
                    minutes.iter().map(|it| Duration::minutes(*it)).collect();
                let now = Zoned::now().with_time_zone(self.zone.clone());
                self.change(&held, |todo| {
                    let counted = match (&todo.due, &todo.start) {
                        (None, Some(_)) => &mut todo.start,
                        _ => &mut todo.due,
                    };
                    if !before.is_empty() && counted.as_ref().is_none_or(Moment::is_date) {
                        *counted = alert_due(counted.as_ref(), &before, &now).or(counted.take());
                    }
                    todo.set_alerts(&before);
                });
            }
            Choice::Repeat => {
                let Some(frequency) = REPEATS.get(at) else {
                    return;
                };
                let today = Moment::Date(Zoned::now().with_time_zone(self.zone.clone()).date());
                self.change(&held, |todo| {
                    todo.rule = frequency.map(Rule::new);
                    if todo.rule.is_some() && todo.due.is_none() && todo.start.is_none() {
                        todo.due = Some(today);
                    }
                });
            }
            Choice::Priority => {
                if let Some(priority) = PRIORITIES.get(at).copied() {
                    self.change(&held, |todo| todo.priority = priority);
                }
            }
            Choice::List => self.move_to(&held, at),
        }
    }

    fn move_to(&mut self, held: &Held, list: usize) {
        let Some(found) = self.library.find(&held.list, &held.uid) else {
            return;
        };
        let mut all = vec![found];
        all.extend(self.library.subtasks(found.list, &held.uid));
        if all.iter().any(|at| {
            self.library
                .task(*at)
                .is_some_and(|task| !self.writable(*at, task))
        }) {
            self.refuse_change(found.list);
            return;
        }
        if found.list == list
            || self
                .library
                .lists
                .get(list)
                .is_none_or(|it| it.info.read_only || it.info.gone)
        {
            self.refresh();
            return;
        }
        let to = self.library.lists[list].info.id.clone();
        let uids: Vec<String> = all
            .iter()
            .filter_map(|at| Some(self.library.task(*at)?.todo.uid.clone()))
            .collect();
        let mut step: Step = Vec::new();
        for (at, uid) in all.iter().zip(&uids) {
            let from = &self.library.lists[at.list];
            step.push((
                from.info.id.clone(),
                uid.clone(),
                Some(from.items[at.item].data.clone()),
            ));
            step.push((to.clone(), uid.clone(), None));
        }
        self.remember_step(step);
        self.library.hold();
        for uid in &uids {
            if let Some(at) = self.library.find(&held.list, uid)
                && self.library.move_task(at, list).is_none()
            {
                tracing::warn!("cannot move a task to another list");
            }
        }
        if let Some(mut task) = self
            .library
            .find(&to, &held.uid)
            .and_then(|at| self.library.task(at).cloned())
            .filter(|task| task.todo.parent.is_some())
        {
            task.todo.parent = None;
            if self.library.put(list, task).is_none() {
                tracing::warn!("cannot take the moved task out of its parent");
            }
        }
        self.library.write_held();
        self.selected = Some(Held {
            list: to,
            uid: held.uid.clone(),
        });
        self.after_change(found.list);
        self.after_change(list);
    }

    fn clear_search(&mut self) {
        if self.query.is_empty() {
            return;
        }
        self.query.clear();
        if let Some(search) = self.ui.widget_as::<SearchField>(self.search) {
            search.clear();
        }
    }

    fn show(&mut self, shown: Shown) {
        self.apply_typed();
        self.discard_fresh();
        self.clear_search();
        self.shown = shown;
        self.selected = None;
        self.refresh();
    }

    /// Shows the task `held` in its list, selected.
    pub fn select_held(&mut self, held: &Held) {
        if self.library.find(&held.list, &held.uid).is_none() {
            return;
        }
        self.apply_typed();
        self.clear_search();
        self.shown = Shown::List(held.list.clone());
        self.selected = Some(held.clone());
        self.refresh();
        self.ui.set_focus(self.table);
    }

    fn name_sheet(&mut self, kind: &'static str, title: &str, name: &str) {
        let send = sender(&self.signals);
        let field = TextField::new(&tr!("Name"), name, |_| {}).named(&tr!("Name"), None);
        let id = field.id();
        let alert = Alert::new(title, "", move |action| {
            send(Signal::Sheet(action.to_owned()))
        })
        .accessory(field)
        .cancel(&tr!("Cancel"), "cancel")
        .primary(&tr!("OK"), "ok");
        self.ui.present_sheet(alert);
        self.ui.set_focus(id);
        self.sheet = Some((kind, id));
    }

    pub fn command(&mut self, command: &str) {
        if self.ui.has_sheet() && command != REFRESH {
            return;
        }
        match command {
            NEW_TASK => self.new_task(false),
            NEW_SUBTASK => self.new_task(true),
            MARK_DONE => self.toggle_done(),
            DELETE_TASK => self.delete_task(),
            MOVE_UP => self.move_by(-1),
            MOVE_DOWN => self.move_by(1),
            UNDO => self.undo(),
            FIND => self.ui.set_focus(self.search),
            SHOW_COMPLETED => {
                self.show_completed = !self.show_completed;
                self.refresh();
            }
            NEW_LIST => self.name_sheet(NEW_LIST, &tr!("New List"), ""),
            RENAME_LIST => {
                if let Some(list) = self.current_list() {
                    let name = list_name(&self.library, &self.library.lists[list].info);
                    self.name_sheet(RENAME_LIST, &tr!("Rename List"), &name);
                }
            }
            DELETE_LIST => self.ask_delete_list(),
            REMOVE_ACCOUNT => self.ask_remove_account(),
            ADD_ACCOUNT => self.add_account(),
            REFRESH => self.sync_soon(),
            _ => {}
        }
    }

    fn ask_delete_list(&mut self) {
        let Some(list) = self.current_list() else {
            return;
        };
        let name = list_name(&self.library, &self.library.lists[list].info);
        let send = sender(&self.signals);
        let info = &self.library.lists[list].info;
        let message = match info.url.is_some() && !info.gone {
            true => tr!("The list and its tasks are removed from the server too."),
            false => tr!("The list and its tasks are removed from this computer."),
        };
        self.ui.present_sheet(
            Alert::new(
                &tr!("Delete “{list}”?", list = name),
                &message,
                move |action| {
                    send(Signal::Sheet(action.to_owned()));
                },
            )
            .cancel(&tr!("Cancel"), "cancel")
            .destructive(&tr!("Delete"), "delete-list"),
        );
    }

    fn ask_remove_account(&mut self) {
        let Some(list) = self.current_list() else {
            return;
        };
        let account = self.library.lists[list].info.account.clone();
        let Some(name) = self.library.account(&account).map(|it| it.name.clone()) else {
            return;
        };
        let send = sender(&self.signals);
        self.ui.present_sheet(
            Alert::new(
                &tr!("Remove “{account}”?", account = name),
                &tr!("Its lists are no longer shown here. They stay on the server."),
                move |action| send(Signal::Sheet(action.to_owned())),
            )
            .cancel(&tr!("Cancel"), "cancel")
            .destructive(&tr!("Remove"), "remove-account"),
        );
    }

    fn sheet_answered(&mut self, action: &str) {
        let sheet = self.sheet.take();
        let name = sheet
            .and_then(|(_, id)| self.ui.widget_ref::<TextField>(id))
            .map(|field| field.text().trim().to_owned());
        match (action, sheet.map(|(kind, _)| kind)) {
            ("ok", Some(NEW_LIST)) => {
                if let Some(name) = name.filter(|name| !name.is_empty()) {
                    self.new_list(&name);
                }
            }
            ("ok", Some(RENAME_LIST)) => {
                if let (Some(name), Some(list)) =
                    (name.filter(|it| !it.is_empty()), self.current_list())
                {
                    let colour = self.library.lists[list].info.colour.clone();
                    self.library.rename_list(list, &name, &colour);
                    self.after_change(list);
                }
            }
            ("delete-list", _) => self.delete_list(),
            ("remove-account", _) => {
                if let Some(list) = self.current_list() {
                    let account = self.library.lists[list].info.account.clone();
                    self.library.remove_account(&account);
                    self.requests.push(Request::Run(Job::Forget(account)));
                    self.history.clear();
                    self.refresh();
                }
            }
            _ => {}
        }
    }

    fn new_list(&mut self, name: &str) {
        let account = self
            .current_list()
            .map(|list| self.library.lists[list].info.account.clone())
            .unwrap_or_else(|| LOCAL_ACCOUNT.to_owned());
        let colour = COLOURS[self.library.lists.len() % COLOURS.len()];
        let mut info = ListInfo::local(name, colour);
        if let Some(AccountKind::CalDav { home, .. }) =
            self.library.account(&account).map(|it| it.kind.clone())
        {
            info.account = account;
            info.url = Some(format!("{}/{}/", home.trim_end_matches('/'), info.id));
            info.unsent = Some(Unsent::Make);
        }
        let id = info.id.clone();
        let index = self.library.add_list(info);
        self.shown = Shown::List(id);
        self.selected = None;
        self.after_change(index);
    }

    fn delete_list(&mut self) {
        let Some(list) = self.current_list() else {
            return;
        };
        let info = self.library.lists[list].info.clone();
        if let (Some(url), Some(account)) = (&info.url, self.library.account(&info.account))
            && info.unsent != Some(Unsent::Make)
            && !info.gone
            && let AccountKind::CalDav { user, .. } = &account.kind
        {
            let at = SignedIn {
                account: account.id.clone(),
                user: user.clone(),
            };
            self.requests.push(Request::Run(Job::DeleteList {
                at,
                name: list_name(&self.library, &info),
                url: url.clone(),
            }));
        }
        self.library.remove_list(list);
        self.history.clear();
        self.shown = Shown::Today;
        self.refresh();
    }

    /// Opens the account sheet.
    pub fn add_account(&mut self) {
        let mut also = Vec::new();
        if self.calendar_installed {
            also.push(tr!("Also use this account for Calendar"));
        }
        let mut setup = Setup::add(ASKER, also);
        setup.present(&mut self.ui, None);
        self.setup = Some(setup);
    }

    /// Asks for the password of an account whose server refused the saved one.
    pub fn ask_password(&mut self, account: &str) {
        if self.setup.is_some() || self.ui.has_sheet() {
            return;
        }
        let Some(found) = self.library.account(account).cloned() else {
            return;
        };
        let AccountKind::CalDav { server, user, .. } = &found.kind else {
            return;
        };
        let mut setup = Setup::password(ASKER, account, &found.name, user, server);
        setup.present(&mut self.ui, None);
        self.setup = Some(setup);
    }

    pub fn setup_found(&mut self, setup: u64, server: Option<String>) {
        if let Some(sheet) = self.setup.as_mut().filter(|sheet| sheet.id() == setup) {
            sheet.found(&mut self.ui, server);
        }
    }

    pub fn setup_signed(&mut self, setup: u64, result: Result<Discovered, Error>) -> Option<Done> {
        let sheet = self.setup.as_mut().filter(|sheet| sheet.id() == setup)?;
        let done = sheet.signed(&mut self.ui, result);
        if done.is_some() {
            self.setup = None;
        }
        done
    }

    /// Takes the account sheet's result when it finished on its own.
    pub fn take_done(&mut self) -> Option<Done> {
        let setup = self.setup.as_mut()?;
        let (lookup, done, finished) = setup.update(&mut self.ui);
        if let Some(lookup) = lookup {
            self.requests.push(Request::Run(Job::Look(lookup)));
        }
        if finished {
            self.setup = None;
        }
        done
    }

    fn take_signals(&mut self) -> bool {
        let signals = std::mem::take(&mut *self.signals.borrow_mut());
        let any = !signals.is_empty();
        for signal in signals {
            match signal {
                Signal::Sidebar(key) => {
                    let shown = match key.as_str() {
                        TODAY => Shown::Today,
                        SCHEDULED => Shown::Scheduled,
                        ALL => Shown::All,
                        key => match key.strip_prefix(LIST) {
                            Some(id) => Shown::List(id.to_owned()),
                            None => continue,
                        },
                    };
                    if shown != self.shown || !self.query.is_empty() {
                        self.show(shown);
                    }
                }
                Signal::Search(text) => {
                    self.apply_typed();
                    self.query = text;
                    self.refresh_list();
                    self.refresh_inspector();
                }
                Signal::Selected(keys) => {
                    let held = keys
                        .first()
                        .and_then(|key| key.strip_prefix(ROW)?.parse::<usize>().ok())
                        .and_then(|at| self.rows.get(at).cloned());
                    if held != self.selected {
                        self.apply_typed();
                        self.selected = held;
                        if self.discard_fresh() {
                            self.refresh();
                        }
                        self.refresh_inspector();
                    }
                }
                Signal::Activate => {
                    if let Some(title) = self.inspector.title {
                        self.ui.set_focus(title);
                    }
                }
                Signal::Drag => self.reordering = self.selected.is_some(),
                Signal::Typed(field) => {
                    self.inspector.typed.insert(field);
                    self.settle_at = Some(Instant::now() + SETTLE);
                }
                Signal::Chose(choice, at) => self.choose(choice, at),
                Signal::Done(on) => {
                    let done = self
                        .selected_task()
                        .is_some_and(|(_, task)| task.todo.done());
                    if on != done {
                        self.toggle_done();
                    }
                }
                Signal::Sheet(action) => self.sheet_answered(&action),
            }
        }
        any
    }

    fn task_cell_clicked(&mut self, point: Point) -> bool {
        let Some(table) = self.ui.widget_ref::<Table>(self.table) else {
            return false;
        };
        let Some(row) = table.row_at(point) else {
            return false;
        };
        if !table
            .cell_bounds(row, 0)
            .is_some_and(|cell| cell.contains(point))
        {
            return false;
        }
        let Some(held) = self.rows.get(row).cloned() else {
            return false;
        };
        self.apply_typed();
        self.selected = Some(held);
        self.toggle_done();
        true
    }

    fn key(&mut self, event: &Event) -> Option<bool> {
        if self.ui.has_sheet() {
            return None;
        }
        match event {
            Event::PointerDown(pointer) if self.task_cell_clicked(pointer.position) => {
                return Some(true);
            }
            Event::PointerUp(pointer) if std::mem::take(&mut self.reordering) => {
                self.drop_at(pointer.position);
                return Some(true);
            }
            Event::PointerMove(_) if self.reordering => return Some(true),
            _ => {}
        }
        let Event::Key { key, modifiers } = event else {
            return None;
        };
        let focus = self.ui.focus();
        let plain = *modifiers == Modifiers::default();
        let control = *modifiers
            == Modifiers {
                control: true,
                ..Modifiers::default()
            };
        let in_table = focus == Some(self.table);
        let in_inspector = focus.is_some_and(|focus| {
            [
                self.inspector.title,
                self.inspector.due,
                self.inspector.time,
                self.inspector.link,
                self.inspector.notes,
            ]
            .contains(&Some(focus))
        });
        match key {
            Key::Delete | Key::Backspace if plain && in_table => self.delete_task(),
            Key::Character('z')
                if control && !in_inspector && focus != Some(self.search) && self.can(UNDO) =>
            {
                self.undo();
            }
            Key::Up if control && in_table => self.move_by(-1),
            Key::Down if control && in_table => self.move_by(1),
            Key::Escape if plain && in_inspector => {
                self.apply_typed();
                self.ui.set_focus(self.table);
            }
            Key::Enter if plain && focus.is_some() && focus == self.inspector.title => {
                self.apply_typed();
                self.ui.set_focus(self.table);
            }
            _ => return None,
        }
        Some(true)
    }

    fn layout(&mut self, width: f32, height: f32) {
        let shown = self.inspector.form.is_some();
        let inspector = match shown {
            true => INSPECTOR_WIDTH.min((width - SIDEBAR_WIDTH) / 2.0).max(0.0),
            false => 0.0,
        };
        let list_x = SIDEBAR_WIDTH;
        let list_width = (width - SIDEBAR_WIDTH - inspector).max(0.0);
        let search_height = TEXT_FIELD_HEIGHT + 2.0 * MARGIN;
        let mut frames = vec![
            (self.sidebar, Rect::new(0.0, 0.0, SIDEBAR_WIDTH, height)),
            (
                self.search,
                Rect::new(
                    list_x + MARGIN,
                    MARGIN,
                    (list_width - 2.0 * MARGIN).max(0.0),
                    TEXT_FIELD_HEIGHT,
                ),
            ),
            (
                self.table,
                Rect::new(
                    list_x,
                    search_height,
                    list_width,
                    (height - search_height).max(0.0),
                ),
            ),
            (
                self.empty,
                Rect::new(
                    list_x + 2.0 * MARGIN,
                    search_height + 4.0 * MARGIN,
                    (list_width - 4.0 * MARGIN).max(0.0),
                    32.0,
                ),
            ),
        ];
        if let Some(form) = self.inspector.form {
            frames.push((form, Rect::new(list_x + list_width, 0.0, inspector, height)));
        }
        if let Some(host) = self.ui.widget_as::<FreeLayout>(self.host) {
            for (id, frame) in frames {
                host.set_frame(id, frame);
            }
        }
    }
}

impl View for TasksView {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        self.draw(width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) -> bool {
        if let WindowEvent::Input(input) = &event
            && let Some(handled) = self.key(input)
        {
            window.request_redraw();
            return handled;
        }
        let handled = window
            .drive(&mut self.ui, event)
            .inspect_err(|error| tracing::warn!("{error}"))
            .is_ok_and(|unhandled| unhandled.is_none());
        let signalled = self.take_signals();
        if signalled {
            window.request_redraw();
        }
        handled || signalled
    }

    fn set_appearance(&mut self, appearance: Appearance) {
        self.danger = appearance.palette().danger;
        self.ui.set_appearance(appearance);
        self.refresh();
    }

    fn set_active(&mut self, active: bool) {
        self.ui.set_window_active(active);
        if !active {
            self.apply_typed();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        [self.settle_at, self.ui.deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    fn tick(&mut self, _window: &mut Window, now: Instant) -> bool {
        if self.settle_at.is_some_and(|at| at <= now) {
            self.apply_typed();
        }
        true
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }

    fn text_input_area(&self) -> Option<Rect> {
        self.ui.text_input_area()
    }
}
