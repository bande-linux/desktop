use std::cell::{Cell, RefCell};
use std::io;
use std::os::fd::BorrowedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use accesskit::TreeUpdate;
use bande_app_menu::{AppMenu, KEY_ACTION, Standard, WINDOW_ACTION, shortcut_action};
use bande_l10n::tr;
use bande_toolkit::ui::{Alert, Context, Event, Key, Size, Ui, parse_shortcut, shortcut_pressed};
use bande_toolkit::{
    App, AppConnection, AppRequest, Appearance, Rect, Role, Scene, Surfaces, TextSystem, Window,
    WindowError, WindowEvent,
};
use bande_xdg::InstallWatch;
use rustix::event::{PollFd, PollFlags, Timespec, poll};

use crate::cx::Content;
use crate::instance::{self, Claim, Instance, Request};
use crate::intents::Intents;
use crate::menus::assemble;
use crate::resume::{ReopenPrompt, Resume};
use crate::{Cx, Error, Info, Program, Saved, WindowId};

#[derive(Debug, Clone, Copy)]
enum Source {
    Menu,
    Instance,
    Installs,
    Intents,
    Idle,
    Program(usize),
    View(WindowId, usize),
}

struct Runner<P: Program> {
    program: P,
    cx: Cx<P>,
    menu: Option<AppMenu>,
    instance: Option<Instance>,
    intents: Option<Intents<P>>,
    sources: RefCell<Vec<Source>>,
    leaves_when_idle: bool,
}

pub(crate) const BACKGROUND_FLAG: &str = "--background";
const NO_WINDOW_FLAG: &str = "--no-window";
const INTENTS_FLAG: &str = "--intents";

fn take_flag(arguments: &mut Vec<String>, flag: &str) -> bool {
    let given = arguments.len();
    arguments.retain(|argument| argument != flag);
    arguments.len() < given
}

pub(crate) fn run<P: Program>(
    info: &'static Info,
    mut arguments: Vec<String>,
    display: Option<UnixStream>,
) -> Result<(), Error> {
    let mut background = take_flag(&mut arguments, BACKGROUND_FLAG);
    if background && !P::runs_in_background() {
        return Ok(());
    }
    let windowless = take_flag(&mut arguments, NO_WINDOW_FLAG);
    let serves_only = take_flag(&mut arguments, INTENTS_FLAG);
    if !background && !windowless && !serves_only {
        TextSystem::preload();
    }
    let session = bande_bus::session()
        .inspect_err(|error| {
            tracing::warn!("no session bus, so no app menus and no single instance: {error}");
        })
        .ok();
    let mut intents = session.as_ref().and_then(|session| {
        Intents::<P>::serve(session)
            .inspect_err(|error| tracing::warn!("cannot serve intents: {error}"))
            .ok()
            .flatten()
    });
    if serves_only && intents.is_none() {
        return Ok(());
    }
    let claimed = session
        .as_ref()
        .map(|session| instance::claim(session, info.id))
        .transpose()
        .inspect_err(|error| tracing::warn!("cannot claim {}: {error}", info.id))
        .ok()
        .flatten();
    let mut instance = match (claimed, &session) {
        (Some(Claim::Running), Some(session)) if background => {
            let request = Request::opening(vec![BACKGROUND_FLAG.to_owned()]);
            return instance::forward(session, info.id, request);
        }
        (Some(Claim::Running), _) if background || windowless || serves_only => return Ok(()),
        (Some(Claim::Running), Some(session)) => {
            return instance::forward(session, info.id, Request::from_launch(arguments)?);
        }
        (Some(Claim::First(instance)), _) => Some(instance),
        _ => None,
    };
    let mut activation = None;
    if serves_only {
        let (Some(intents), Some(session), Some(instance)) =
            (&mut intents, &session, &mut instance)
        else {
            return Ok(());
        };
        let Some(request) = intents.wait_for_launch(session, info.id, instance)? else {
            return Ok(());
        };
        if let Some(directory) = request.directory
            && let Err(error) = std::env::set_current_dir(&directory)
        {
            tracing::warn!("cannot start in {}: {error}", directory.display());
        }
        arguments = request.arguments;
        activation = request.token;
        background = take_flag(&mut arguments, BACKGROUND_FLAG);
        if !background {
            TextSystem::preload();
        }
    }
    if let Some(intents) = &intents {
        intents.begin();
    }
    let link = match display {
        Some(display) => AppConnection::connect_on(display, info.id)?,
        None => AppConnection::connect(info.id)?,
    };
    let plain_launch = arguments.is_empty() && !background && !windowless;
    let mut resume = Resume::load(info.id);
    let mut link = link;
    resume.join(&mut link);
    if windowless {
        link.keep_running();
    }
    let mut cx = Cx::new(info, link, session, background, resume);
    cx.activation = activation;
    let mut program = match P::start(&mut cx, arguments) {
        Ok(program) => program,
        Err(error) => {
            if let (Some(instance), Some(session)) = (instance, cx.session()) {
                instance.release(session, info.id);
            }
            return match background {
                true => notify_start_failure(info, cx.session(), error),
                false => tell_start_failure(info, &cx.link, error),
            };
        }
    };
    let prompted = !background && !windowless && reopen_saved_windows(&mut program, &mut cx);
    if plain_launch && !prompted && !cx.resume.has_main_window() {
        program.reopen(&mut cx);
    }
    if let Some(token) = cx.activation.take()
        && let Some(window) = cx.views.last().map(|(id, _)| *id)
    {
        cx.raise(window, Some(token));
    }
    if cx.windows.is_empty() && !background && !windowless && !P::waits_for_activation() {
        cx.resume.discard(&mut cx.link);
        return Ok(());
    }
    let menu = cx.session().cloned().and_then(|session| {
        AppMenu::serve(
            session,
            assemble(
                info,
                program.menus(&cx),
                !cx.windows.is_empty(),
                cx.window_commands(),
            ),
        )
        .inspect_err(|error| tracing::warn!("{error}"))
        .ok()
    });
    cx.menus_changed = false;
    let mut runner = Runner {
        program,
        cx,
        menu,
        instance,
        intents,
        sources: RefCell::new(Vec::new()),
        leaves_when_idle: serves_only && background,
    };
    runner.run_errands();
    let ran = runner.run();
    if ran.is_err() {
        runner.cx.resume.finish_writing();
    }
    runner.finish_intents();
    ran
}

struct StartFailure {
    ui: Ui,
    dismissed: Rc<Cell<bool>>,
}

impl App for StartFailure {
    fn scene(&mut self, window: &mut Window) -> Scene {
        let (width, height) = window.size();
        self.ui.scene(width, height)
    }

    fn event(&mut self, window: &mut Window, event: WindowEvent) {
        if let WindowEvent::Input(Event::Key {
            key: Key::Escape, ..
        }) = event
        {
            self.dismissed.set(true);
        }
        match window.drive(&mut self.ui, event) {
            Ok(_) => window.request_redraw(),
            Err(error) => tracing::warn!("{error}"),
        }
        if self.dismissed.get() {
            window.close();
        }
    }

    fn deadline(&self) -> Option<Instant> {
        self.ui.deadline()
    }

    fn tick(&mut self, window: &mut Window, _now: Instant) {
        window.request_redraw();
    }

    fn animating(&self) -> bool {
        self.ui.is_animating()
    }

    fn accessibility(&self) -> Option<TreeUpdate> {
        Some(self.ui.accessibility())
    }
}

fn notify_start_failure(
    info: &Info,
    session: Option<&zbus::blocking::Connection>,
    error: Error,
) -> Result<(), Error> {
    tracing::error!("{error}");
    let app = (info.name)();
    let Some(session) = session else {
        return Err(error);
    };
    let posted = bande_notify::client::notify(
        session,
        &bande_notify::client::Request {
            app_name: &app,
            replaces_id: 0,
            app_icon: info.id,
            summary: &tr!("{app} could not be opened", app = app.clone()),
            body: &error.to_string(),
            actions: &[],
            urgency: bande_notify::Urgency::Normal,
            sound: None,
            desktop_entry: Some(info.id),
        },
    );
    match posted {
        Ok(_) => Ok(()),
        Err(posted) => {
            tracing::warn!("cannot tell why the app could not start: {posted}");
            Err(error)
        }
    }
}

fn tell_start_failure(info: &Info, link: &AppConnection, error: Error) -> Result<(), Error> {
    let app = (info.name)();
    let title = tr!("{app} could not be opened", app = app);
    let dismissed = Rc::new(Cell::new(false));
    let answered = Rc::clone(&dismissed);
    let alert = Alert::new(&title, &error.to_string(), move |_| answered.set(true))
        .primary(&tr!("OK"), "ok");
    let mut ui = Ui::new(
        Box::new(alert),
        Context::new(TextSystem::new(), Appearance::default().palette()),
    );
    let fitted = ui.measure(Size::new(f32::INFINITY, f32::INFINITY));
    let size = (fitted.width.ceil() as u32, fitted.height.ceil() as u32);
    let shown = link
        .open(Role::dialog(&title, info.id), size)
        .and_then(|mut window| {
            ui.set_appearance(window.appearance());
            bande_toolkit::run(&mut window, &mut StartFailure { ui, dismissed })
        });
    match shown {
        Ok(()) => {
            tracing::error!("{error}");
            Ok(())
        }
        Err(shown) => {
            tracing::warn!("cannot show why the app could not open: {shown}");
            Err(error)
        }
    }
}

fn reopen_saved_windows<P: Program>(program: &mut P, cx: &mut Cx<P>) -> bool {
    if cx.resume.died_while_reopening() {
        match ReopenPrompt::open(cx) {
            Ok(()) => return true,
            Err(error) => tracing::warn!("cannot ask about reopening the windows: {error}"),
        }
        cx.resume.forget_saved(&cx.link);
        return false;
    }
    restore_saved_windows(program, cx);
    false
}

fn restore_saved_windows<P: Program>(program: &mut P, cx: &mut Cx<P>) {
    for window in cx.resume.begin_reopening() {
        let name = window.name.clone();
        cx.resume.opening = Some(name.clone());
        match window.state {
            Some(state) => program.restore_window(cx, Saved(state)),
            None => cx.open_settings(),
        }
        if cx.resume.opening.take().is_some() {
            cx.link.leave_session(&name);
        }
    }
    program.windows_restored(cx);
}

fn release_freed_memory() {
    // SAFETY: malloc_trim only returns free heap pages to the kernel; it has no preconditions.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn timeout(deadline: Instant) -> Timespec {
    let wait = deadline.saturating_duration_since(Instant::now());
    Timespec {
        tv_sec: i64::try_from(wait.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(wait.subsec_nanos()),
    }
}

impl<P: Program> Runner<P> {
    fn run(&mut self) -> Result<(), Error> {
        loop {
            if !self.cx.windows.is_empty() {
                bande_toolkit::run_surfaces(self)?;
            }
            self.reap_closed();
            if self.cx.quitting && !self.cx.resume.session_ending && self.program.keeps_running() {
                self.run_in_background();
            }
            let served = P::waits_for_activation()
                && self.cx.has_opened_a_window()
                && self.cx.windows.is_empty()
                && !self.cx.link.is_kept();
            if self.cx.quitting || served || !self.cx.link.keeps_running() {
                self.leave();
                return Ok(());
            }
            if self.cx.windows.is_empty() {
                release_freed_memory();
            }
            while self.cx.windows.is_empty() && !self.cx.quitting {
                self.wait_without_windows()?;
            }
        }
    }

    fn run_errands(&mut self) {
        let launches = match &mut self.intents {
            Some(intents) => intents.run_errands(&mut self.program, &mut self.cx),
            None => Vec::new(),
        };
        for request in launches {
            self.activated(request);
        }
        self.watch_idle();
    }

    fn watch_idle(&self) {
        if let Some(intents) = &self.intents
            && self.leaves_when_idle
            && !self.cx.has_opened_a_window()
        {
            intents.watch_idle();
        }
    }

    fn leave_if_idle(&mut self) {
        let Some(intents) = &mut self.intents else {
            return;
        };
        let Some(connected) = intents.take_idle_on_bus() else {
            return;
        };
        if !self.leaves_when_idle
            || self.cx.has_opened_a_window()
            || self.program.deadline().is_some()
            || self.program.keeps_running()
        {
            return;
        }
        if connected && intents.is_busy() {
            return intents.watch_idle();
        }
        let Some(session) = self.cx.session().cloned() else {
            return self.cx.quit();
        };
        let id = self.cx.info.id;
        let called = connected
            && intents.let_go(&session, id).unwrap_or_else(|error| {
                tracing::warn!("cannot let a new start of {id} take its calls: {error}");
                false
            });
        let launches = self
            .instance
            .as_mut()
            .map(Instance::take_requests)
            .unwrap_or_default();
        if !called && launches.is_empty() {
            return self.cx.quit();
        }
        if let Err(error) = session.request_name(id) {
            tracing::warn!("cannot take {id} back: {error}");
        }
        for request in launches {
            self.activated(request);
        }
        self.run_errands();
    }

    fn run_in_background(&mut self) {
        let shown: Vec<WindowId> = self.cx.views.iter().map(|(window, _)| *window).collect();
        self.cx.quitting = false;
        for window in shown {
            self.cx.close(window);
        }
        self.reap_closed();
        self.cx.link.run_in_background();
    }

    fn reap_closed(&mut self) {
        let leaving = self.cx.quitting;
        for (window, view) in self.cx.remove_closed() {
            self.program.window_closed(&mut self.cx, window, view);
            if !leaving {
                self.cx.resume.window_closed(&self.cx.link, window);
            }
        }
    }

    fn leave(&mut self) {
        let in_session = !self.leaves_when_idle || self.cx.has_opened_a_window();
        if in_session && (self.cx.resume.session_ending || bande_xdg::own_code_replaced()) {
            self.save_windows();
            self.cx.resume.finish_writing();
        } else if in_session {
            self.cx.resume.discard(&mut self.cx.link);
        }
        if let Err(error) = self.cx.link.flush() {
            tracing::warn!("cannot say goodbye to the compositor: {error}");
        }
    }

    fn finish_intents(&mut self) {
        let Some(mut intents) = self.intents.take() else {
            return;
        };
        if !intents.is_working() {
            return;
        }
        if let (Some(instance), Some(session)) = (self.instance.take(), self.cx.session()) {
            instance.release(session, self.cx.info.id);
        }
        let shown: Vec<WindowId> = self.cx.views.iter().map(|(window, _)| *window).collect();
        for window in shown {
            self.cx.close(window);
        }
        self.reap_closed();
        if let Err(error) = self.cx.link.flush() {
            tracing::debug!("cannot close the windows: {error}");
        }
        intents.finish(self.cx.resume.session_ending);
    }

    fn save_windows(&mut self) {
        let mut windows = Vec::new();
        for ((window, content), shown) in self.cx.views.iter().zip(&self.cx.windows) {
            if shown.is_closed() {
                continue;
            }
            let state = match content {
                Content::App(_) => match self.program.save_window(&self.cx, *window) {
                    Some(saved) => Some(saved.0),
                    None => continue,
                },
                Content::Settings(_) => None,
                Content::Prompt(_) => continue,
            };
            windows.push((*window, state));
        }
        self.cx.resume.write(windows);
    }

    fn answer_prompt(&mut self) {
        let Some(answer) = self.cx.resume.take_answer() else {
            return;
        };
        let prompts: Vec<WindowId> = self
            .cx
            .views
            .iter()
            .filter(|(_, content)| matches!(content, Content::Prompt(_)))
            .map(|(window, _)| *window)
            .collect();
        match answer {
            true => restore_saved_windows(&mut self.program, &mut self.cx),
            false => self.cx.resume.forget_saved(&self.cx.link),
        }
        if !self.cx.resume.has_main_window() {
            self.program.reopen(&mut self.cx);
        }
        for window in prompts {
            self.cx.close(window);
        }
    }

    fn wait_without_windows(&mut self) -> Result<(), WindowError> {
        self.publish_menus();
        self.cx.link.flush()?;
        let deadline = Surfaces::deadline(self);
        let (link_ready, ready) = {
            let link = self.cx.link.fd();
            let sources = Surfaces::sources(self);
            let mut fds = Vec::with_capacity(1 + sources.len());
            fds.push(PollFd::new(&link, PollFlags::IN));
            for fd in &sources {
                fds.push(PollFd::new(fd, PollFlags::IN | PollFlags::PRI));
            }
            match poll(&mut fds, deadline.map(timeout).as_ref()) {
                Ok(_) | Err(rustix::io::Errno::INTR) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            let ready: Vec<usize> = (0..sources.len())
                .filter(|at| !fds[1 + at].revents().is_empty())
                .collect();
            (!fds[0].revents().is_empty(), ready)
        };
        if link_ready {
            let requests = self.cx.link.read()?;
            self.serve_requests(requests);
        }
        for index in ready {
            Surfaces::source_ready(self, index);
        }
        let now = Instant::now();
        if deadline.is_some_and(|deadline| deadline <= now) {
            Surfaces::tick(self, now);
        }
        Ok(())
    }

    fn serve_requests(&mut self, requests: Vec<AppRequest>) {
        let mut session_ending = false;
        for request in requests {
            match request {
                AppRequest::Reopen(token) => self.activated(Request {
                    arguments: Vec::new(),
                    directory: None,
                    token: Some(token),
                }),
                AppRequest::Key(input) => self.key_without_window(&input),
                AppRequest::SessionEnding => session_ending = true,
                AppRequest::Quit => {
                    self.cx.resume.session_ending = std::mem::take(&mut session_ending);
                    self.quit();
                }
            }
        }
        self.publish_menus();
    }

    fn publish_menus(&mut self) {
        if !std::mem::take(&mut self.cx.menus_changed) {
            return;
        }
        let Some(menu) = &self.menu else {
            return;
        };
        let windowed = !self.cx.windows.is_empty();
        let entries = assemble(
            self.cx.info,
            self.program.menus(&self.cx),
            windowed,
            self.cx.window_commands(),
        );
        if let Err(error) = menu.update(entries) {
            tracing::warn!("cannot update the menus: {error}");
        }
    }

    fn is_settings(&self, window: WindowId) -> bool {
        self.cx
            .index(window)
            .is_some_and(|index| !matches!(self.cx.views[index].1, Content::App(_)))
    }

    fn close(&mut self, window: WindowId) {
        if self.is_settings(window) || self.program.should_close(&mut self.cx, window) {
            self.cx.close(window);
        }
    }

    fn press(&mut self, window: WindowId, shortcut: &str) {
        let (Some(index), Some((key, modifiers))) =
            (self.cx.index(window), parse_shortcut(shortcut))
        else {
            return;
        };
        self.deliver(
            index,
            window,
            WindowEvent::Input(Event::Key { key, modifiers }),
        );
    }

    fn quit(&mut self) {
        if self.program.should_quit(&mut self.cx) {
            self.cx.quit();
        }
    }

    fn perform(&mut self, window: Option<WindowId>, action: &str) {
        self.cx.resume.touch();
        if let Some(shortcut) = action.strip_prefix(KEY_ACTION) {
            if let Some(window) = window {
                self.press(window, shortcut);
            }
            return;
        }
        if let Some(command) = action.strip_prefix(WINDOW_ACTION) {
            let shown = window.and_then(|window| self.cx.index(window));
            if let Some(index) = shown
                && let Err(error) = self.cx.windows[index].window_command(command)
            {
                tracing::warn!("cannot {command}: {error}");
            }
            self.cx.menus_changed = true;
            return;
        }
        let Some(standard) = Standard::parse(action) else {
            self.program.command(&mut self.cx, window, action);
            self.cx.menus_changed = true;
            return;
        };
        let full_screen = window.and_then(|window| self.cx.full_screen(window));
        let shown = window
            .and_then(|window| self.cx.index(window))
            .map(|index| &mut self.cx.windows[index]);
        let result = match (standard, shown) {
            (Standard::Hide, Some(window)) => window.minimize(),
            (Standard::FullScreen, Some(window)) => match full_screen {
                Some(_) => window.toggle_full_screen(),
                None => Ok(()),
            },
            (Standard::Quit, _) => {
                self.cx.resume.session_ending = false;
                self.quit();
                Ok(())
            }
            (Standard::CloseWindow, Some(_)) => {
                if let Some(window) = window
                    && (self.is_settings(window) || !self.program.close_tab(&mut self.cx, window))
                {
                    self.close(window);
                }
                Ok(())
            }
            (Standard::Settings, _) => {
                self.cx.open_settings();
                Ok(())
            }
            (_, None) => Ok(()),
        };
        if let Err(error) = result {
            tracing::warn!("cannot {action}: {error}");
        }
    }

    fn deliver(&mut self, index: usize, window: WindowId, event: WindowEvent) -> bool {
        let handled = self.cx.views[index]
            .1
            .view()
            .event(&mut self.cx.windows[index], event);
        if handled {
            self.cx.windows[index].request_redraw();
            self.changed(index, window);
        }
        self.answer_prompt();
        handled
    }

    fn changed(&mut self, index: usize, window: WindowId) {
        if matches!(self.cx.views[index].1, Content::App(_)) {
            self.program.changed(&mut self.cx, window);
            self.cx.resume.touch();
        }
    }

    fn key(&mut self, index: usize, window: WindowId, input: Event) {
        let settings = self.cx.info.settings.is_some();
        let keys = self.cx.views[index]
            .1
            .view_ref()
            .keys()
            .unwrap_or(self.cx.info.keys);
        if let Some(standard) = keys.standard(&input, settings) {
            return self.perform(Some(window), standard.action());
        }
        if self.deliver(index, window, WindowEvent::Input(input.clone())) {
            return;
        }
        self.menu_shortcut(Some(window), &input);
    }

    fn key_without_window(&mut self, input: &Event) {
        let settings = self.cx.info.settings.is_some();
        match self.cx.info.keys.standard(input, settings) {
            Some(standard) => self.perform(None, standard.action()),
            None => self.menu_shortcut(None, input),
        }
    }

    fn menu_shortcut(&mut self, window: Option<WindowId>, input: &Event) {
        let windowed = !self.cx.windows.is_empty();
        let menus = assemble(
            self.cx.info,
            self.program.menus(&self.cx),
            windowed,
            self.cx.window_commands(),
        );
        if let Some(action) = shortcut_action(&menus, &|shortcut| shortcut_pressed(input, shortcut))
        {
            self.perform(window, &action);
        }
    }

    fn activated(&mut self, request: Request) {
        if request.arguments == [BACKGROUND_FLAG] {
            return;
        }
        self.cx.resume.touch();
        self.cx.activation = request.token;
        self.cx.raised = false;
        let newest = self.cx.views.last().map(|(id, _)| *id);
        if !request.arguments.is_empty() {
            let directory = request.directory.as_deref().unwrap_or(Path::new("/"));
            self.program
                .open(&mut self.cx, request.arguments.clone(), directory);
        } else if self.cx.windows.is_empty() {
            self.program.reopen(&mut self.cx);
        }
        let opened = self
            .cx
            .views
            .last()
            .map(|(id, _)| *id)
            .filter(|id| Some(*id) != newest);
        if !self.cx.raised
            && let Some(window) = opened.or_else(|| self.cx.focused())
        {
            self.cx.raise(window, None);
        }
        self.cx.activation = None;
    }

    fn focus(&mut self, index: usize, window: WindowId, focused: bool) {
        if focused {
            self.cx.focused = Some(window);
            self.cx.menus_changed = true;
            crate::portal::remember_focused_window(self.cx.windows[index].exported_handle());
        }
        self.cx.views[index].1.view().set_active(focused);
        self.cx.windows[index].request_redraw();
    }
}

impl<P: Program> Surfaces for Runner<P> {
    fn windows(&self) -> &[Window] {
        &self.cx.windows
    }

    fn windows_mut(&mut self) -> &mut [Window] {
        &mut self.cx.windows
    }

    fn scene(&mut self, index: usize) -> Scene {
        self.cx.views[index]
            .1
            .view()
            .scene(&mut self.cx.windows[index])
    }

    fn event(&mut self, index: usize, event: WindowEvent) {
        if self.cx.windows[index].is_closed() {
            return;
        }
        let window = self.cx.views[index].0;
        match event {
            WindowEvent::CloseRequested => self.close(window),
            WindowEvent::QuitRequested => self.quit(),
            WindowEvent::Focus(focused) => self.focus(index, window, focused),
            WindowEvent::ToplevelChanged(_) => {
                self.cx.menus_changed = true;
                self.deliver(index, window, event);
            }
            WindowEvent::AppearanceChanged(appearance) => {
                self.cx.views[index].1.view().set_appearance(appearance);
                self.cx.windows[index].request_redraw();
            }
            WindowEvent::Input(input @ Event::Key { .. }) => self.key(index, window, input),
            WindowEvent::MenuAction(action) => match Standard::parse(&action) {
                Some(_) => self.perform(Some(window), &action),
                None => {
                    if !self.deliver(index, window, WindowEvent::MenuAction(action.clone())) {
                        self.perform(Some(window), &action);
                    }
                }
            },
            event => {
                self.deliver(index, window, event);
            }
        }
        self.publish_menus();
    }

    fn sources(&self) -> Vec<BorrowedFd<'_>> {
        let mut fds = Vec::new();
        let mut sources = Vec::new();
        if let Some(menu) = &self.menu {
            fds.push(menu.fd());
            sources.push(Source::Menu);
        }
        if let Some(instance) = &self.instance {
            fds.push(instance.fd());
            sources.push(Source::Instance);
        }
        if let Some(intents) = &self.intents {
            fds.push(intents.fd());
            sources.push(Source::Intents);
            fds.push(intents.idle_fd());
            sources.push(Source::Idle);
        }
        if let Some(Some(installs)) = self.cx.installs.get() {
            fds.push(installs.fd());
            sources.push(Source::Installs);
        }
        for (index, fd) in self.program.sources().into_iter().enumerate() {
            fds.push(fd);
            sources.push(Source::Program(index));
        }
        for ((window, content), shown) in self.cx.views.iter().zip(&self.cx.windows) {
            if shown.is_closed() {
                continue;
            }
            for (index, fd) in content.view_ref().sources().into_iter().enumerate() {
                fds.push(fd);
                sources.push(Source::View(*window, index));
            }
        }
        *self.sources.borrow_mut() = sources;
        fds
    }

    fn source_ready(&mut self, index: usize) {
        let source = self.sources.borrow().get(index).copied();
        match source {
            Some(Source::Menu) => {
                let actions = self
                    .menu
                    .as_mut()
                    .map(AppMenu::take_actions)
                    .unwrap_or_default();
                for action in actions {
                    self.perform(self.cx.focused(), &action);
                }
            }
            Some(Source::Instance) => {
                let requests = self
                    .instance
                    .as_mut()
                    .map(Instance::take_requests)
                    .unwrap_or_default();
                for request in requests {
                    self.activated(request);
                }
            }
            Some(Source::Intents) => self.run_errands(),
            Some(Source::Idle) => self.leave_if_idle(),
            Some(Source::Installs) => {
                if self
                    .cx
                    .installs
                    .get_mut()
                    .and_then(Option::as_mut)
                    .is_some_and(InstallWatch::take_changed)
                {
                    self.cx.menus_changed = true;
                    self.program.installed_changed(&mut self.cx);
                }
            }
            Some(Source::Program(index)) => {
                self.program.source_ready(&mut self.cx, index);
                self.cx.resume.touch();
                self.watch_idle();
            }
            Some(Source::View(window, source)) => {
                if let Some(index) = self.cx.index(window)
                    && self.cx.views[index]
                        .1
                        .view()
                        .source_ready(&mut self.cx.windows[index], source)
                {
                    self.cx.windows[index].request_redraw();
                    self.changed(index, window);
                }
            }
            None => {}
        }
        self.publish_menus();
    }

    fn deadline(&self) -> Option<Instant> {
        self.cx
            .views
            .iter()
            .zip(&self.cx.windows)
            .filter(|(_, window)| !window.is_closed())
            .filter_map(|((_, content), _)| content.view_ref().deadline())
            .chain(self.program.deadline())
            .chain(self.cx.resume.deadline())
            .min()
    }

    fn tick(&mut self, now: Instant) {
        if self.cx.resume.save_due(now) {
            self.save_windows();
        }
        self.cx.resume.reopened_safely(now);
        if self
            .program
            .deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.program.tick(&mut self.cx, now);
            self.watch_idle();
        }
        let due: Vec<WindowId> = self
            .cx
            .views
            .iter()
            .filter(|(_, content)| {
                content
                    .view_ref()
                    .deadline()
                    .is_some_and(|deadline| deadline <= now)
            })
            .map(|(window, _)| *window)
            .collect();
        for window in due {
            if let Some(index) = self.cx.index(window)
                && self.cx.views[index]
                    .1
                    .view()
                    .tick(&mut self.cx.windows[index], now)
            {
                self.cx.windows[index].request_redraw();
                self.changed(index, window);
            }
        }
        self.publish_menus();
    }

    fn animating(&self, index: usize) -> bool {
        self.cx.views[index].1.view_ref().animating()
    }

    fn accessibility(&self, index: usize) -> Option<TreeUpdate> {
        self.cx.views[index].1.view_ref().accessibility()
    }

    fn text_input_area(&self, index: usize) -> Option<Rect> {
        self.cx.views[index].1.view_ref().text_input_area()
    }

    fn closed(&mut self) -> bool {
        match self.cx.link.take_requests() {
            Ok(requests) => self.serve_requests(requests),
            Err(error) => tracing::warn!("cannot read the app's requests: {error}"),
        }
        self.reap_closed();
        self.publish_menus();
        self.cx.quitting || self.cx.windows.is_empty()
    }
}
