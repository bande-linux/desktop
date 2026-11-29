use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bande_protocols::server::bande_shell_v1::SessionEnd;
use rustix::io::{FdFlags, fcntl_setfd};
use rustix::process::{Pid, PidfdFlags, pidfd_open};
use smithay::reexports::calloop::generic::Generic;
use smithay::reexports::calloop::{Interest, Mode, PostAction};
use smithay::reexports::wayland_server::Client;

use crate::environment::{cursor_environment, desktop_environment};
use crate::logind::SessionReport;
use crate::state::{ClientState, Compositor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Approval,
    ClipboardDaemon,
    LockScreen,
    Shell,
    Screenshot,
}

pub const CLIPBOARD_DAEMON: &str = "/usr/bin/bande-clipboard";
pub const LOCK_SCREEN: &str = "/usr/bin/bande-lock";
pub const SCREENSHOT: &str = "/usr/bin/bande-screenshot";
pub const SHELL: &str = "/usr/bin/bande-shell";
pub const GREETER: &str = "/usr/bin/bande-greeter";
pub const REVIEW: &str = "/usr/bin/bande-review";
const CONFIRM_ARGUMENT: &str = "--confirm";
const CHANNEL_ARGUMENT: &str = "--channel";
const ASKER_ARGUMENT: &str = "--from";
const REOPEN_ARGUMENT: [&str; 1] = ["--reopen-after-crash"];

pub const SESSION_CLIENT_RESTART_THROTTLE: Duration = Duration::from_secs(10);
const LOCK_SCREEN_RELAUNCH_AFTER: Duration = Duration::from_secs(10);
const STABLE_AFTER: Duration = Duration::from_secs(60);
const CRASH_LOOP: u32 = 3;

#[derive(Clone)]
pub(crate) struct Helper {
    path: PathBuf,
    build: Option<Arc<File>>,
}

impl Helper {
    pub(crate) fn hold(path: &Path) -> Self {
        let build = File::open(path)
            .inspect_err(|error| tracing::warn!("cannot hold {}: {error}", path.display()))
            .ok()
            .map(Arc::new);
        Self {
            path: path.to_path_buf(),
            build,
        }
    }

    fn command(&self) -> Command {
        match &self.build {
            Some(build) => {
                let mut command = Command::new(format!("/proc/self/fd/{}", build.as_raw_fd()));
                command.arg0(&self.path);
                command
            }
            None => Command::new(&self.path),
        }
    }
}

pub(crate) struct SessionClient {
    helper: Helper,
    role: SessionRole,
    child: Option<Child>,
    started: Instant,
    last_restart: Option<Instant>,
    quick_exits: u32,
}

pub const OUTPUT_VARIABLE: &str = "BANDE_OUTPUT";

pub(crate) struct LockScreen {
    helper: Helper,
    child: Option<Child>,
    started: Option<Instant>,
}

pub(crate) struct Summoned {
    helper: Helper,
    running: Option<(Child, Client)>,
}

impl Summoned {
    pub(crate) fn new(executable: &Path) -> Self {
        Self {
            helper: Helper::hold(executable),
            running: None,
        }
    }
}

fn session_end_keyword(ending: SessionEnd) -> &'static str {
    match ending {
        SessionEnd::Restart => "restart",
        SessionEnd::ShutDown => "shut-down",
        _ => "log-out",
    }
}

impl LockScreen {
    pub(crate) fn new() -> Self {
        Self {
            helper: Helper::hold(Path::new(LOCK_SCREEN)),
            child: None,
            started: None,
        }
    }
}

#[derive(Debug, Default)]
pub struct SessionUpkeep {
    pub retry_in: Option<Duration>,
    pub failures: Vec<(PathBuf, io::Error)>,
}

impl Compositor {
    pub fn set_socket_name(&mut self, name: &OsStr) {
        self.socket_name = Some(name.to_owned());
    }

    pub fn insert_session_client(
        &mut self,
        stream: UnixStream,
        role: SessionRole,
    ) -> io::Result<Client> {
        let state = ClientState {
            role: Some(role),
            ..ClientState::default()
        };
        self.display_handle().insert_client(stream, Arc::new(state))
    }

    pub fn start_session_client(&mut self, executable: &Path, role: SessionRole) -> io::Result<()> {
        let helper = Helper::hold(executable);
        let child = self.spawn_session_client(&helper, role)?;
        self.session_clients.push(SessionClient {
            helper,
            role,
            child: Some(child),
            started: Instant::now(),
            last_restart: None,
            quick_exits: 0,
        });
        Ok(())
    }

    pub fn spawn_shell_client(&mut self, executable: &Path) -> io::Result<Child> {
        self.spawn_session_client(&Helper::hold(executable), SessionRole::Shell)
    }

    pub fn set_session_dialog(&mut self, executable: &Path) {
        self.session_dialog = Summoned::new(executable);
    }

    pub fn set_approval_prompt(&mut self, executable: &Path) {
        self.approval_prompt = Summoned::new(executable);
    }

    pub fn set_lock_screen(&mut self, executable: &Path) {
        self.lock_screen.helper = Helper::hold(executable);
    }

    pub fn request_lock_screen(&mut self) {
        self.state.lock_screen_requested = !self.state.is_locked();
    }

    pub fn report_session(&mut self, states: std::sync::mpsc::Sender<SessionReport>) {
        self.state.session_reports = Some(states);
    }

    fn keep_summoned(
        &mut self,
        summoned: fn(&mut Compositor) -> &mut Summoned,
        arguments: Option<&[&str]>,
        upkeep: &mut SessionUpkeep,
    ) {
        let dialog = summoned(self);
        if let Some((child, _)) = dialog.running.as_mut()
            && !matches!(child.try_wait(), Ok(None))
        {
            dialog.running = None;
        }
        let Some(arguments) = arguments else {
            return;
        };
        if let Some((_, client)) = &summoned(self).running {
            let id = client.id();
            self.state.focus_client(id);
            return;
        }
        let helper = summoned(self).helper.clone();
        let mut command = helper.command();
        command.args(arguments);
        match self.spawn_session_command(command, &helper.path, SessionRole::Shell) {
            Ok(running) => summoned(self).running = Some(running),
            Err(error) => upkeep.failures.push((helper.path, error)),
        }
    }

    fn keep_approval_prompt(&mut self, upkeep: &mut SessionUpkeep) {
        let prompt = &mut self.approval_prompt;
        if let Some((child, _)) = prompt.running.as_mut()
            && !matches!(child.try_wait(), Ok(None))
        {
            prompt.running = None;
            self.state.questions.shown = None;
        }
        if self.state.questions.shown.is_none()
            && let Some((mut child, _)) = self.approval_prompt.running.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if self.approval_prompt.running.is_some() || self.state.questions.shown.is_some() {
            return;
        }
        let Some(asked) = self.state.questions.next() else {
            return;
        };
        let helper = self.approval_prompt.helper.clone();
        let mut command = helper.command();
        let channel = asked.channel.as_raw_fd();
        command
            .arg(CHANNEL_ARGUMENT)
            .arg(channel.to_string())
            .arg(ASKER_ARGUMENT)
            .arg(&asked.program);
        // SAFETY: the closure runs between fork and exec and only calls fcntl, which is
        // async-signal-safe and does not allocate; channel is asked.channel's fd, which stays open
        // until after spawn returns.
        unsafe {
            command.pre_exec(move || {
                fcntl_setfd(BorrowedFd::borrow_raw(channel), FdFlags::empty())
                    .map_err(io::Error::from)
            });
        }
        match self.spawn_session_command(command, &helper.path, SessionRole::Approval) {
            Ok(running) => {
                self.approval_prompt.running = Some(running);
                self.state.questions.show(asked);
            }
            Err(error) => upkeep.failures.push((helper.path, error)),
        }
    }

    /// Whether the client with this process id has left a ping unanswered.
    pub fn is_unresponsive(&self, pid: u32) -> bool {
        i32::try_from(pid).is_ok_and(|pid| self.state.watchdog.hung_since(pid).is_some())
    }

    pub(crate) fn relaunch_hung_lock_screen(&mut self, now: Duration) -> Option<Duration> {
        if !self.state.is_locked() {
            return None;
        }
        let child = self.lock_screen.child.as_mut()?;
        let pid = i32::try_from(child.id()).ok()?;
        let due = self.state.watchdog.hung_since(pid)? + LOCK_SCREEN_RELAUNCH_AFTER;
        if now < due {
            return Some(due);
        }
        tracing::warn!("the lock screen stopped responding; starting it again");
        if let Err(error) = child.kill() {
            tracing::warn!("cannot end the lock screen: {error}");
        }
        None
    }

    pub fn approval_prompt_pid(&self) -> Option<u32> {
        self.approval_prompt
            .running
            .as_ref()
            .map(|(child, _)| child.id())
    }

    pub fn is_asking(&self) -> bool {
        self.state.is_asking()
    }

    pub fn lock_screen_pid(&self) -> Option<u32> {
        self.lock_screen.child.as_ref().map(Child::id)
    }

    fn keep_lock_screen(&mut self, upkeep: &mut SessionUpkeep) {
        if let Some(child) = self.lock_screen.child.as_mut() {
            match child.try_wait() {
                Ok(None) => {
                    self.state.lock_screen_requested = false;
                    return;
                }
                Ok(Some(_)) => self.lock_screen.child = None,
                Err(error) => {
                    upkeep
                        .failures
                        .push((self.lock_screen.helper.path.clone(), error));
                    return;
                }
            }
        }
        let relock = self.state.lock_needs_locker();
        if !self.state.lock_screen_requested && !relock {
            return;
        }
        if relock
            && let Some(since) = self.lock_screen.started.map(|started| started.elapsed())
            && since < SESSION_CLIENT_RESTART_THROTTLE
        {
            let wait = SESSION_CLIENT_RESTART_THROTTLE - since;
            upkeep.retry_in = Some(upkeep.retry_in.map_or(wait, |retry| retry.min(wait)));
            return;
        }
        self.state.lock_screen_requested = false;
        self.lock_screen.started = Some(Instant::now());
        let helper = self.lock_screen.helper.clone();
        let mut command = helper.command();
        command.env(OUTPUT_VARIABLE, self.state.main_screen().name());
        match self
            .spawn_session_command(command, &helper.path, SessionRole::LockScreen)
            .map(|(child, _)| child)
        {
            Ok(child) => self.lock_screen.child = Some(child),
            Err(error) => upkeep.failures.push((helper.path, error)),
        }
    }

    pub fn keep_login_window_helpers(&mut self) {
        self.keep_screen_reader();
        self.state.announce_displays();
    }

    pub fn keep_session_clients_running(&mut self) -> SessionUpkeep {
        let mut upkeep = SessionUpkeep::default();
        self.keep_lock_screen(&mut upkeep);
        let confirm = self
            .state
            .session_end_requested
            .take()
            .map(|ending| [CONFIRM_ARGUMENT, session_end_keyword(ending)]);
        let question = match std::mem::take(&mut self.state.resume.ask_after_crash) {
            true => Some(REOPEN_ARGUMENT.as_slice()),
            false => None,
        };
        self.keep_summoned(
            |compositor| &mut compositor.session_dialog,
            confirm
                .as_ref()
                .map(|arguments| arguments.as_slice())
                .or(question),
            &mut upkeep,
        );
        self.keep_approval_prompt(&mut upkeep);
        self.keep_screen_reader();
        self.state.announce_displays();
        for index in 0..self.session_clients.len() {
            let client = &mut self.session_clients[index];
            if let Some(child) = client.child.as_mut() {
                match child.try_wait() {
                    Ok(None) => {
                        let ran = client.started.elapsed();
                        if client.quick_exits > 0 {
                            if ran >= STABLE_AFTER {
                                client.quick_exits = 0;
                                let executable = client.helper.path.clone();
                                self.state.clear_alert(&executable);
                            } else {
                                let wait = STABLE_AFTER - ran;
                                upkeep.retry_in =
                                    Some(upkeep.retry_in.map_or(wait, |retry| retry.min(wait)));
                            }
                        }
                        continue;
                    }
                    Ok(Some(_)) => {
                        client.child = None;
                        client.quick_exits = match client.started.elapsed() < STABLE_AFTER {
                            true => client.quick_exits + 1,
                            false => 0,
                        };
                    }
                    Err(error) => {
                        upkeep.failures.push((client.helper.path.clone(), error));
                        continue;
                    }
                }
            }
            if let Some(since) = client.last_restart.map(|last| last.elapsed())
                && since < SESSION_CLIENT_RESTART_THROTTLE
            {
                let wait = SESSION_CLIENT_RESTART_THROTTLE - since;
                upkeep.retry_in = Some(upkeep.retry_in.map_or(wait, |retry| retry.min(wait)));
                continue;
            }
            client.last_restart = Some(Instant::now());
            let (helper, role) = (client.helper.clone(), client.role);
            match self.spawn_session_client(&helper, role) {
                Ok(child) => {
                    let client = &mut self.session_clients[index];
                    client.child = Some(child);
                    client.started = Instant::now();
                    let quick_exits = client.quick_exits;
                    if helper.path == Path::new(SHELL) && quick_exits >= CRASH_LOOP {
                        self.state.report_shell_crash_loop(&helper.path);
                        if quick_exits == CRASH_LOOP {
                            self.state.open_force_quit();
                        }
                    }
                }
                Err(error) => {
                    upkeep.failures.push((helper.path, error));
                    let wait = SESSION_CLIENT_RESTART_THROTTLE;
                    upkeep.retry_in = Some(upkeep.retry_in.map_or(wait, |retry| retry.min(wait)));
                }
            }
        }
        upkeep
    }

    fn spawn_session_client(&mut self, helper: &Helper, role: SessionRole) -> io::Result<Child> {
        let (child, client) = self.spawn_session_command(helper.command(), &helper.path, role)?;
        if helper.path == Path::new(SHELL) {
            self.state.desktop_shell = Some(client);
        }
        Ok(child)
    }

    fn spawn_session_command(
        &mut self,
        mut command: Command,
        executable: &Path,
        role: SessionRole,
    ) -> io::Result<(Child, Client)> {
        let (compositor_end, client_end) = UnixStream::pair()?;
        let client = self.insert_session_client(compositor_end, role)?;
        let client_end = OwnedFd::from(client_end);
        let inherited = client_end.as_raw_fd();
        command.env("WAYLAND_SOCKET", inherited.to_string());
        command.envs(desktop_environment());
        command.envs(cursor_environment(self.cursor_theme()));
        match (&self.socket_name, role) {
            (
                Some(name),
                SessionRole::Shell | SessionRole::LockScreen | SessionRole::Screenshot,
            ) => command.env("WAYLAND_DISPLAY", name),
            _ => command.env_remove("WAYLAND_DISPLAY"),
        };
        // SAFETY: the closure runs between fork and exec and only calls fcntl and
        // adopt_service_oom_score, which are async-signal-safe and do not allocate; inherited is
        // client_end's fd, which stays open until after spawn returns.
        unsafe {
            command.pre_exec(move || {
                bande_xdg::adopt_service_oom_score();
                fcntl_setfd(BorrowedFd::borrow_raw(inherited), FdFlags::empty())
                    .map_err(io::Error::from)
            });
        }
        let mut child = command.spawn()?;
        if let Err(error) = self.wake_when_exited(&child).and_then(|()| {
            let process = crate::force_quit::Process::of_child(&child)?;
            if let Some(state) = client.get_data::<ClientState>() {
                let _ = state.process.set(process);
            }
            Ok(())
        }) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        self.state.clear_alert(executable);
        Ok((child, client))
    }

    fn wake_when_exited(&self, child: &Child) -> io::Result<()> {
        let exited = pidfd_open(Pid::from_child(child), PidfdFlags::empty())?;
        self.state
            .blockers
            .insert_source(
                Generic::new(exited, Interest::READ, Mode::Level),
                |_, _, _| Ok(PostAction::Remove),
            )
            .map(drop)
            .map_err(|error| io::Error::other(error.error))
    }
}
