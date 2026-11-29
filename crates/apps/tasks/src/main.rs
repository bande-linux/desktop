use std::collections::HashSet;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use bande_app::{Cx, Info, Keys, Kind, MainLoop, Menus, Program, WindowId};
use bande_app_menu::{Entry, edit_submenu};
use bande_datetime::ClockChanges;
use bande_datetime::timedate::zone_changes;
use bande_dav::offer::Offer;
use bande_dav::{Error, Lock, Service, new_uid};
use bande_dav_sheet::problem;
use bande_inbox::{Inbox, Outbox};
use bande_intents::{Owner, Refusal};
use bande_l10n::{tr, trn};
use bande_tasks::alerts::{Notices, due_between, last_checked, save_checked};
use bande_tasks::intents::{Held, Names, TASK, Work, owner};
use bande_tasks::service::{KEEPER, start_worker, to_sync};
use bande_tasks::store::{Account, AccountKind, COLOURS, Library, ListInfo, Unsent, data_dir};
use bande_tasks::sync::{apply, list_sent, remote_lists, take_lists};
use bande_tasks::view::{
    ADD_ACCOUNT, ASKER, DELETE_LIST, DELETE_TASK, Done, FIND, MARK_DONE, MOVE_DOWN, MOVE_UP,
    NEW_LIST, NEW_SUBTASK, NEW_TASK, REFRESH, REMOVE_ACCOUNT, RENAME_LIST, Request, SHOW_COMPLETED,
    TasksView, WINDOW_SIZE,
};
use bande_tasks::worker::{Job, Reply, Worker};
use bande_toolkit::Appearance;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use zbus::blocking::Connection;

const APP_ID: &str = "org.bande.Tasks";
const CALENDAR_ID: &str = "org.bande.Calendar";
const SYNC_EVERY: Duration = Duration::from_secs(15 * 60);
const SHOW_MAIN: &str = "show-main";
const ALERT_HORIZON: SignedDuration = SignedDuration::from_hours(48);
const FIRED_MEMORY: SignedDuration = SignedDuration::from_hours(25);
const SAVE_CHECKED_EVERY: SignedDuration = SignedDuration::from_mins(10);

static INFO: Info = Info {
    id: APP_ID,
    package: env!("CARGO_PKG_NAME"),
    version: env!("CARGO_PKG_VERSION"),
    name: || tr!("Tasks"),
    keys: Keys::Standard,
    settings: None,
};

struct Tasks {
    main: Option<WindowId>,
    parked: Option<TasksView>,
    worker: Worker,
    replies: Inbox<Reply>,
    _lock: Lock,
    names: Option<Names>,
    online: Inbox<bool>,
    zone: Inbox<String>,
    notices: Notices,
    wake: ClockChanges,
    syncing: bool,
    again: bool,
    next_sync: Instant,
    alerts_checked: Timestamp,
    checked_saved: Timestamp,
    fired: HashSet<(Held, Timestamp)>,
}

fn follow_network(outbox: &Outbox<bool>) -> Result<(), bande_network::Error> {
    bande_network::follow_online(&Connection::system()?, |online| outbox.send(online))
}

fn follow_zone(outbox: &Outbox<String>) -> zbus::Result<()> {
    for zone in zone_changes(&Connection::system()?)? {
        if !outbox.send(zone) {
            break;
        }
    }
    Ok(())
}

fn follow<E: std::fmt::Display>(
    what: &'static str,
    work: impl FnOnce() -> Result<(), E> + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name(what.to_owned())
        .spawn(move || {
            if let Err(error) = work() {
                tracing::debug!("cannot follow the {what}: {error}");
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("cannot follow the {what}: {error}");
    }
}

/// Whether a task waits to alert, so that Tasks keeps running when its window is closed.
fn alerts_ahead() -> bool {
    let library = Library::load(data_dir());
    let now = Timestamp::now();
    let zone = bande_datetime::local_zone();
    library.tasks().any(|(_, task)| {
        !task.todo.done() && task.todo.alert_times(&zone).iter().any(|at| *at > now)
    })
}

impl Tasks {
    fn view<'a>(&'a mut self, cx: &'a mut Cx<Self>) -> Option<&'a mut TasksView> {
        match self.main {
            Some(main) => cx.window(main).map(|(_, view)| view),
            None => self.parked.as_mut(),
        }
    }

    fn show(&mut self, cx: &mut Cx<Self>) {
        if let Some(main) = self.main {
            return cx.raise(main, None);
        }
        let Some(mut view) = self.parked.take() else {
            return;
        };
        view.calendar_installed = cx.installed(CALENDAR_ID);
        let opened = cx.open(Kind::Main, &tr!("Tasks"), WINDOW_SIZE, |appearance| {
            bande_app::View::set_appearance(&mut view, appearance);
            view
        });
        match opened {
            Ok(window) => self.main = Some(window),
            Err(error) => {
                tracing::warn!("cannot open a window: {error}");
                let library = Library::load(data_dir());
                self.parked = Some(TasksView::new(library, Appearance::default()));
            }
        }
    }

    /// Syncs every list with the servers, or sends only what they lack.
    fn sync(&mut self, cx: &mut Cx<Self>, pending: bool) {
        if !pending {
            self.next_sync = Instant::now() + SYNC_EVERY;
        }
        if self.syncing {
            self.again = true;
            return;
        }
        let Some(view) = self.view(cx) else {
            return;
        };
        if !pending {
            view.status.failed.clear();
        }
        let job = to_sync(&view.library, pending);
        if matches!(&job, Job::Sync { homes, lists } if homes.is_empty() && lists.is_empty()) {
            return;
        }
        self.syncing = true;
        self.worker.send(job);
    }

    fn done(&mut self, cx: &mut Cx<Self>, done: Done) {
        let (account, user, password) = match done {
            Done::Added {
                address,
                server,
                credentials,
                found,
                also,
            } => {
                let id = new_uid();
                if also.first() == Some(&true) {
                    self.worker.send(Job::Offer {
                        service: Service::CalDav,
                        offer: Offer {
                            id: id.clone(),
                            address: address.clone(),
                            server: server.clone(),
                            user: credentials.user.clone(),
                        },
                        password: credentials.password.clone(),
                    });
                }
                if let Some(view) = self.view(cx) {
                    let mut lists = remote_lists(&view.library, &id, &found.calendars);
                    if lists.is_empty() {
                        let mut made = ListInfo::local(&tr!("Tasks"), COLOURS[0]);
                        made.account.clone_from(&id);
                        made.url =
                            Some(format!("{}/{}/", found.home.trim_end_matches('/'), made.id));
                        made.unsent = Some(Unsent::Make);
                        lists.push(made);
                    }
                    let account = Account {
                        id: id.clone(),
                        name: address,
                        kind: AccountKind::CalDav {
                            server,
                            user: credentials.user.clone(),
                            home: found.home,
                        },
                    };
                    view.library.add_account(account, lists);
                    view.refresh();
                }
                (id, credentials.user, credentials.password)
            }
            Done::Updated {
                account,
                server,
                credentials,
                found,
            } => {
                if let Some(view) = self.view(cx) {
                    let lists = remote_lists(&view.library, &account, &found.calendars);
                    let kind = AccountKind::CalDav {
                        server,
                        user: credentials.user.clone(),
                        home: found.home,
                    };
                    view.library.update_account(&account, kind, lists);
                    view.refresh();
                }
                (account, credentials.user, credentials.password)
            }
            Done::Password {
                account,
                credentials,
            } => (account, credentials.user, credentials.password),
        };
        self.worker.send(Job::SetPassword {
            account,
            user,
            password,
        });
        self.sync(cx, false);
    }

    fn reply(&mut self, cx: &mut Cx<Self>, reply: Reply) {
        match reply {
            Reply::Synced { account, synced } => {
                let Some(view) = self.view(cx) else {
                    return;
                };
                for (title, status) in &synced.refused {
                    view.status.fail(
                        account.clone(),
                        tr!(
                            "The server did not accept “{title}” ({status}). Your change is kept on this computer and sent again at the next sync.",
                            title = title.clone(),
                            status = *status
                        ),
                    );
                }
                let applied = apply(&mut view.library, synced);
                view.refresh();
                if !applied.conflicts.is_empty() {
                    view.alert(
                        &trn!(
                            "A task changed on another device too",
                            "Tasks changed on another device too",
                            count = applied.conflicts.len()
                        ),
                        &tr!(
                            "{titles}: Tasks kept the version on the server and your change as a second task.",
                            titles = applied.conflicts.join(", ")
                        ),
                    );
                    self.again = true;
                }
            }
            Reply::Lists { account, lists } => {
                if let Some(view) = self.view(cx) {
                    let added = take_lists(&mut view.library, &account, &lists);
                    view.refresh();
                    self.again |= added;
                }
            }
            Reply::ListSent {
                list,
                unsent,
                name,
                colour,
            } => {
                if let Some(view) = self.view(cx) {
                    list_sent(&mut view.library, &list, unsent, &name, &colour);
                }
            }
            Reply::Failed { account, error } => {
                if let Some(view) = self.view(cx) {
                    if error == Error::Unauthorized {
                        view.ask_password(&account);
                    }
                    view.status.fail(account, problem(ASKER, &error));
                    view.refresh();
                }
            }
            Reply::Finished => {
                self.syncing = false;
                if std::mem::take(&mut self.again) {
                    self.sync(cx, false);
                }
            }
            Reply::Found { setup, server } => {
                if let Some(view) = self.view(cx) {
                    view.setup_found(setup, server);
                }
            }
            Reply::Signed { setup, result } => {
                let done = self
                    .view(cx)
                    .and_then(|view| view.setup_signed(setup, result));
                if let Some(done) = done {
                    self.done(cx, done);
                }
            }
            Reply::DeleteFailed { name, error } => {
                if let Some(view) = self.view(cx) {
                    view.alert(
                        &tr!("“{list}” could not be deleted on the server", list = name),
                        &problem(ASKER, &error),
                    );
                }
            }
            Reply::OfferFailed(error) => {
                if let Some(view) = self.view(cx) {
                    view.alert(&tr!("The account could not be offered to Calendar"), &error);
                }
            }
        }
    }

    /// Does what the window asked.
    fn serve(&mut self, cx: &mut Cx<Self>) {
        let Some(view) = self.view(cx) else {
            return;
        };
        view.follow();
        let done = view.take_done();
        let requests = view.take_requests();
        if let Some(done) = done {
            self.done(cx, done);
        }
        for request in requests {
            match request {
                Request::Run(job) => self.worker.send(job),
                Request::Sync => self.sync(cx, true),
            }
        }
        self.check_alerts(cx);
        if let Some(main) = self.main
            && let Some((window, _)) = cx.window(main)
        {
            window.request_redraw();
        }
        cx.refresh_menus();
    }

    /// Shows the alerts that are due and waits for the next.
    fn check_alerts(&mut self, cx: &mut Cx<Self>) {
        let now = Timestamp::now();
        let until = now
            .saturating_add(SignedDuration::from_secs(1))
            .unwrap_or(now);
        let horizon = now.saturating_add(ALERT_HORIZON).unwrap_or(now);
        let zone = bande_datetime::local_zone();
        let from = self.alerts_checked.min(now);
        let Some(view) = self.view(cx) else {
            return;
        };
        let due = due_between(&view.library, from, until, &zone);
        let next = due_between(&view.library, until, horizon, &zone)
            .first()
            .map_or(horizon, |due| due.at);
        let formats = view.formats.clone();
        let mut shown = false;
        for due in due {
            if self.fired.insert((due.held.clone(), due.at)) {
                self.notices.notify(due, &formats);
                shown = true;
            }
        }
        let forget = now.saturating_sub(FIRED_MEMORY).unwrap_or(now);
        self.fired.retain(|(_, at)| *at >= forget);
        self.alerts_checked = until;
        if shown || until.duration_since(self.checked_saved) >= SAVE_CHECKED_EVERY {
            save_checked(until);
            self.checked_saved = until;
        }
        if let Err(error) = self.wake.wake_at(Some(next.as_second())) {
            tracing::warn!("cannot wait for the next alert: {error}");
        }
    }

    fn open_arguments(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>) {
        self.show(cx);
        let Some(names) = self.names.as_ref() else {
            return;
        };
        let library = match self.main {
            Some(main) => cx.view(main).map(|view| &view.library),
            None => self.parked.as_ref().map(|view| &view.library),
        };
        let held = library.and_then(|library| {
            arguments
                .iter()
                .find_map(|argument| names.held(library, argument))
        });
        if let (Some(held), Some(view)) = (held, self.view(cx)) {
            view.select_held(&held);
        }
    }
}

struct Running(MainLoop<Tasks>);

fn closing() -> Refusal {
    Refusal::unavailable(tr!("Tasks is closing"))
}

impl bande_tasks::intents::Program for Running {
    fn read(&self, work: Work) -> Result<(), Refusal> {
        self.0
            .run(move |app, cx| {
                if let Some(view) = app.view(cx) {
                    work(&mut view.library);
                }
            })?
            .ok_or_else(closing)
    }

    fn change(&self, held: Vec<Held>, work: Work) -> Result<(), Refusal> {
        let changed = self
            .0
            .run(move |app, cx| {
                let changed = app
                    .view(cx)
                    .is_some_and(|view| view.change_for_program(&held, work));
                app.sync(cx, true);
                app.serve(cx);
                changed
            })?
            .ok_or_else(closing)?;
        match changed {
            true => Ok(()),
            false => Err(Refusal::conflict(tr!("The task is being edited"))),
        }
    }

    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal> {
        self.0.launch(arguments)
    }
}

impl Program for Tasks {
    type View = TasksView;

    fn start(cx: &mut Cx<Self>, arguments: Vec<String>) -> Result<Self, bande_app::Error> {
        let replies = Inbox::new()?;
        let online = Inbox::new()?;
        let network = online.outbox();
        follow("network", move || follow_network(&network));
        let zone = Inbox::new()?;
        let zones = zone.outbox();
        follow("time zone", move || follow_zone(&zones));
        let outbox = replies.outbox();
        let service = KEEPER.lend(move |reply| {
            outbox.send(reply);
        })?;
        let names = Names::open()
            .inspect_err(|error| tracing::warn!("cannot name tasks to programs: {error}"))
            .ok();
        let now = Timestamp::now();
        let mut tasks = Self {
            main: None,
            parked: Some(TasksView::new(service.library, Appearance::default())),
            worker: match service.worker {
                Some(worker) => worker,
                None => start_worker()?,
            },
            replies,
            _lock: service.lock,
            names,
            online,
            zone,
            notices: Notices::start()?,
            wake: ClockChanges::new()?,
            syncing: service.syncing,
            again: service.again,
            next_sync: Instant::now() + SYNC_EVERY,
            alerts_checked: last_checked(now),
            checked_saved: now,
            fired: HashSet::new(),
        };
        if !arguments.is_empty() {
            tasks.open_arguments(cx, arguments);
        }
        tasks.sync(cx, false);
        tasks.check_alerts(cx);
        Ok(tasks)
    }

    fn menus(&self, cx: &Cx<Self>) -> Menus {
        let view = match self.main {
            Some(main) => cx.view(main),
            None => self.parked.as_ref(),
        };
        let item = |title: String, command: &str| {
            Entry::item(&title, command).enabled(view.is_some_and(|view| view.can(command)))
        };
        let file = vec![
            item(tr!("New Task"), NEW_TASK).shortcut("Ctrl+N"),
            item(tr!("New Subtask"), NEW_SUBTASK).shortcut("Shift+Ctrl+N"),
            item(tr!("New List…"), NEW_LIST),
            Entry::separator(),
            item(tr!("Rename List…"), RENAME_LIST),
            item(tr!("Delete List…"), DELETE_LIST),
            Entry::separator(),
            item(tr!("Add Account…"), ADD_ACCOUNT),
            item(tr!("Remove Account…"), REMOVE_ACCOUNT),
        ];
        let edit = edit_submenu(vec![
            item(tr!("Mark as Done"), MARK_DONE).shortcut("Space"),
            item(tr!("Delete Task"), DELETE_TASK).shortcut("Delete"),
            item(tr!("Move Up"), MOVE_UP).shortcut("Ctrl+Up"),
            item(tr!("Move Down"), MOVE_DOWN).shortcut("Ctrl+Down"),
            Entry::separator(),
            item(tr!("Find"), FIND).shortcut("Ctrl+F"),
        ]);
        let completed = match view.is_some_and(TasksView::showing_completed) {
            true => tr!("Hide Completed"),
            false => tr!("Show Completed"),
        };
        let view_menu = vec![
            item(completed, SHOW_COMPLETED),
            item(tr!("Refresh"), REFRESH)
                .shortcut("Ctrl+R")
                .without_window(),
        ];
        Menus {
            menus: vec![
                Entry::submenu(&tr!("File"), file),
                edit,
                Entry::submenu(&tr!("View"), view_menu),
            ],
            window: vec![Entry::item(&tr!("Tasks"), SHOW_MAIN)],
        }
    }

    fn command(&mut self, cx: &mut Cx<Self>, _window: Option<WindowId>, command: &str) {
        match command {
            SHOW_MAIN => self.show(cx),
            REFRESH => self.sync(cx, false),
            command => {
                self.show(cx);
                if let Some(view) = self.view(cx) {
                    view.command(command);
                }
            }
        }
        self.serve(cx);
    }

    fn open(&mut self, cx: &mut Cx<Self>, arguments: Vec<String>, _directory: &Path) {
        self.open_arguments(cx, arguments);
    }

    fn reopen(&mut self, cx: &mut Cx<Self>) {
        self.show(cx);
    }

    fn should_close(&mut self, cx: &mut Cx<Self>, _window: WindowId) -> bool {
        if let Some(view) = self.view(cx) {
            view.finish_editing();
        }
        self.serve(cx);
        true
    }

    fn window_closed(&mut self, _cx: &mut Cx<Self>, window: WindowId, view: TasksView) {
        if self.main == Some(window) {
            self.main = None;
            self.parked = Some(view);
        }
    }

    fn changed(&mut self, cx: &mut Cx<Self>, _window: WindowId) {
        self.serve(cx);
    }

    fn installed_changed(&mut self, cx: &mut Cx<Self>) {
        let installed = cx.installed(CALENDAR_ID);
        if let Some(view) = self.view(cx) {
            view.calendar_installed = installed;
        }
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        vec![
            self.replies.fd(),
            self.online.fd(),
            self.notices.fd(),
            self.zone.fd(),
            self.wake.as_fd(),
        ]
    }

    fn source_ready(&mut self, cx: &mut Cx<Self>, index: usize) {
        match index {
            0 => {
                for reply in self.replies.drain() {
                    self.reply(cx, reply);
                }
            }
            1 => {
                if let Some(&online) = self.online.drain().last() {
                    if let Some(view) = self.view(cx) {
                        view.status.offline = !online;
                        view.refresh();
                    }
                    if online {
                        self.sync(cx, false);
                    }
                }
            }
            2 => {
                for held in self.notices.clicked() {
                    self.show(cx);
                    if let Some(view) = self.view(cx) {
                        view.select_held(&held);
                    }
                }
            }
            3 => {
                if let Some(name) = self.zone.drain().last()
                    && let Some(view) = self.view(cx)
                {
                    view.set_zone(TimeZone::get(name).unwrap_or_else(|error| {
                        tracing::warn!("cannot read the time zone {name}: {error}");
                        bande_datetime::local_zone()
                    }));
                }
            }
            _ => {
                if let Err(error) = self.wake.take() {
                    tracing::warn!("cannot read the alert timer: {error}");
                }
            }
        }
        self.serve(cx);
    }

    fn deadline(&self) -> Option<Instant> {
        Some(self.next_sync)
    }

    fn tick(&mut self, cx: &mut Cx<Self>, now: Instant) {
        if now >= self.next_sync {
            self.sync(cx, false);
        }
        self.serve(cx);
    }

    fn intents(main_loop: &MainLoop<Self>) -> Option<Owner> {
        Some(owner(Running(main_loop.clone())))
    }

    fn current(&self, cx: &Cx<Self>, kind: &str) -> Vec<String> {
        self.main
            .filter(|_| kind == TASK)
            .and_then(|main| cx.view(main))
            .and_then(TasksView::selected)
            .zip(self.names.as_ref())
            .map(|(held, names)| names.reference(&held))
            .into_iter()
            .collect()
    }

    fn runs_in_background() -> bool {
        alerts_ahead()
    }
}

fn main() -> ExitCode {
    bande_app::run::<Tasks>(&INFO)
}
