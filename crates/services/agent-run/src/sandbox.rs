use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use bande_l10n::tr;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};

use crate::host::Host;
use crate::terminal::{self, Terminal};
use crate::{proxy, signals};

pub const HELPER: &str = "/usr/bin/bande-agent";
const BWRAP: &str = "/usr/bin/bwrap";
const SHELL: &str = "/bin/sh";
const BROKER_INSIDE: &str = "/run/bande-agent";
pub(crate) const PROXY_INSIDE: &str = "/run/bande-agent-proxy";
const SYSTEM: &str = "/usr";
const PATH_INSIDE: &str = "/usr/local/bin:/usr/bin:/bin";
const MERGED: [(&str, &str); 4] = [
    ("usr/bin", "/bin"),
    ("usr/sbin", "/sbin"),
    ("usr/lib", "/lib"),
    ("usr/lib64", "/lib64"),
];
const SEEN_FROM_ETC: [&str; 3] = ["/etc/ld.so.cache", "/etc/alternatives", "/etc/ssl/certs"];
const DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/random", "/dev/urandom"];
const TERMINAL_DEVICE: &str = "/dev/tty";
const STANDARD_STREAMS: [&str; 3] = ["stdin", "stdout", "stderr"];
const ZONES: &str = "/usr/share/zoneinfo/";
const LOCAL_TIME: &str = "/etc/localtime";
const KEPT: [&str; 4] = ["LANG", "LANGUAGE", "LC_ALL", "TZ"];
const KEPT_IN_A_TERMINAL: [&str; 2] = ["TERM", "COLORTERM"];
const NSSWITCH: &str = "passwd: files\ngroup: files\nhosts: files\n";
const KILLED: i32 = 128;

/// One run of an agent's command in a sandbox of its own: it sees `/usr`, a few files from
/// `/etc`, its program and helper, the folders it was given read-only, its private home and the
/// broker's socket, and reaches only its model's host.
pub struct Sandbox {
    pub helper: PathBuf,
    pub broker: PathBuf,
    pub command: String,
    pub host: Option<Host>,
    pub folders: Vec<PathBuf>,
    /// The agent's own home, kept between runs, seen where the person's home is.
    pub home: PathBuf,
    pub person_home: PathBuf,
    /// A private folder for this run's files, removed when it ends.
    pub run: PathBuf,
}

fn path_arg(path: &Path) -> OsString {
    path.as_os_str().to_owned()
}

fn bound(args: &mut Vec<OsString>, kind: &str, from: &Path, to: &Path) {
    args.extend([kind.into(), path_arg(from), path_arg(to)]);
}

fn unmade(error: std::io::Error) -> String {
    tr!(
        "The sandbox cannot be made: {error}",
        error = error.to_string()
    )
}

pub(crate) fn exit_code(status: ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| KILLED + signal))
        .unwrap_or(KILLED);
    u8::try_from(code).unwrap_or(u8::MAX)
}

impl Sandbox {
    fn program(&self) -> Option<PathBuf> {
        let first = self.command.split_whitespace().next()?;
        let unquoted = ['\'', '"']
            .into_iter()
            .find_map(|quote| first.strip_prefix(quote)?.strip_suffix(quote))
            .unwrap_or(first);
        bande_xdg::find_executable(unquoted)
    }

    /// The folders with what each really is, refused where a link now leads elsewhere.
    fn checked_folders(&self) -> Result<Vec<(PathBuf, PathBuf)>, String> {
        let home = fs::canonicalize(&self.person_home).map_err(unmade)?;
        self.folders
            .iter()
            .filter(|folder| match folder.is_dir() {
                true => true,
                false => {
                    tracing::warn!("{} is given to an agent but is not there", folder.display());
                    false
                }
            })
            .map(|folder| {
                let real = fs::canonicalize(folder).map_err(unmade)?;
                let below = folder
                    .strip_prefix(&self.person_home)
                    .ok()
                    .filter(|below| !below.as_os_str().is_empty());
                match below.is_some_and(|below| home.join(below) == real) {
                    true => Ok((real, folder.clone())),
                    false => Err(tr!(
                        "{folder} is no longer the folder the agent was given. Give it again in Settings.",
                        folder = folder.display().to_string()
                    )),
                }
            })
            .collect()
    }

    fn private_files(&self) -> Result<(), String> {
        let user = std::env::var("USER").unwrap_or_else(|_| "agent".to_owned());
        let passwd = format!(
            "{user}:x:{uid}:{gid}:{user}:{home}:{SHELL}\n",
            uid = rustix::process::getuid().as_raw(),
            gid = rustix::process::getgid().as_raw(),
            home = self.person_home.display(),
        );
        let files = [
            ("passwd", passwd),
            ("nsswitch.conf", NSSWITCH.to_owned()),
            ("hosts", Host::hosts(self.host.as_ref())),
        ];
        for (name, contents) in files {
            fs::write(self.run.join(name), contents).map_err(unmade)?;
        }
        Ok(())
    }

    fn environment(&self, program: Option<&Path>, in_terminal: bool) -> Vec<OsString> {
        let mut path = OsString::new();
        if let Some(folder) = program
            .filter(|program| !program.starts_with(SYSTEM))
            .and_then(Path::parent)
        {
            path.push(folder);
            path.push(":");
        }
        path.push(PATH_INSIDE);
        let mut set: Vec<(OsString, OsString)> = vec![
            ("HOME".into(), path_arg(&self.person_home)),
            ("PATH".into(), path),
            ("SHELL".into(), SHELL.into()),
        ];
        if let Ok(user) = std::env::var("USER") {
            set.push(("USER".into(), user.clone().into()));
            set.push(("LOGNAME".into(), user.into()));
        }
        let mut kept: Vec<String> = KEPT.map(String::from).into();
        if in_terminal {
            kept.extend(KEPT_IN_A_TERMINAL.map(String::from));
        }
        kept.extend(
            std::env::vars_os()
                .filter_map(|(name, _)| name.into_string().ok())
                .filter(|name| name.starts_with("LC_") && !KEPT.contains(&name.as_str())),
        );
        for name in kept {
            if let Some(value) = std::env::var_os(&name) {
                set.push((name.into(), value));
            }
        }
        if std::env::var_os("TZ").is_none()
            && let Some(zone) = fs::read_link(LOCAL_TIME)
                .ok()
                .and_then(|zone| zone.strip_prefix(ZONES).ok().map(Path::to_path_buf))
        {
            set.push(("TZ".into(), path_arg(&zone)));
        }
        let mut args = vec!["--clearenv".into()];
        for (name, value) in set {
            args.extend(["--setenv".into(), name, value]);
        }
        args
    }

    fn arguments(&self, in_terminal: bool) -> Result<Vec<OsString>, String> {
        let program = self.program();
        let folders = self.checked_folders()?;
        let mut args: Vec<OsString> = [
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--die-with-parent",
            "--new-session",
        ]
        .map(OsString::from)
        .into();
        if self.host.is_some() {
            args.extend(["--cap-add", "CAP_NET_BIND_SERVICE"].map(OsString::from));
        }
        args.extend(self.environment(program.as_deref(), in_terminal));
        let system = Path::new(SYSTEM);
        bound(&mut args, "--ro-bind", system, system);
        for (target, link) in MERGED {
            args.extend(["--symlink", target, link].map(OsString::from));
        }
        for seen in SEEN_FROM_ETC {
            bound(&mut args, "--ro-bind-try", Path::new(seen), Path::new(seen));
        }
        for name in ["passwd", "nsswitch.conf", "hosts"] {
            bound(
                &mut args,
                "--ro-bind",
                &self.run.join(name),
                &Path::new("/etc").join(name),
            );
        }
        args.extend(["--proc", "/proc", "--tmpfs", "/dev"].map(OsString::from));
        let devices = DEVICES
            .iter()
            .chain(in_terminal.then_some(&TERMINAL_DEVICE));
        for device in devices {
            bound(
                &mut args,
                "--dev-bind",
                Path::new(device),
                Path::new(device),
            );
        }
        args.extend(["--symlink", "/proc/self/fd", "/dev/fd"].map(OsString::from));
        for (index, stream) in STANDARD_STREAMS.iter().enumerate() {
            args.extend([
                "--symlink".into(),
                format!("/proc/self/fd/{index}").into(),
                format!("/dev/{stream}").into(),
            ]);
        }
        args.extend(["--tmpfs", "/tmp"].map(OsString::from));
        bound(
            &mut args,
            "--ro-bind",
            &self.broker,
            Path::new(BROKER_INSIDE),
        );
        if self.host.is_some() {
            bound(
                &mut args,
                "--ro-bind",
                &self.run.join("proxy"),
                Path::new(PROXY_INSIDE),
            );
        }
        bound(&mut args, "--bind", &self.home, &self.person_home);
        for (real, folder) in &folders {
            bound(&mut args, "--ro-bind", real, folder);
        }
        for file in [program.as_deref(), Some(self.helper.as_path())]
            .into_iter()
            .flatten()
        {
            let real = fs::canonicalize(file).map_err(unmade)?;
            let also = Some(file).filter(|file| file.is_absolute() && *file != real);
            for seen_at in std::iter::once(real.as_path()).chain(also) {
                if !seen_at.starts_with(SYSTEM) {
                    bound(&mut args, "--ro-bind", &real, seen_at);
                }
            }
        }
        args.extend([
            "--remount-ro".into(),
            "/".into(),
            "--chdir".into(),
            path_arg(&self.person_home),
            "--".into(),
            path_arg(&self.helper),
            "inside".into(),
            self.host
                .as_ref()
                .map_or_else(|| "-".to_owned(), |host| host.inside().to_string())
                .into(),
            OsStr::new(&self.command).to_owned(),
        ]);
        Ok(args)
    }

    /// Runs the command in the sandbox until it ends, and gives its exit code; `first` is called
    /// when it first connects to its model's host.
    pub fn launch(&self, first: impl FnOnce() + Send + 'static) -> Result<u8, String> {
        if !Path::new(BWRAP).exists() {
            return Err(tr!(
                "Agents need bubblewrap to run in a sandbox. Install the bubblewrap package."
            ));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.run)
            .map_err(unmade)?;
        let launched = self.launch_in_folder(first);
        if let Err(error) = fs::remove_dir_all(&self.run) {
            tracing::warn!("cannot remove {}: {error}", self.run.display());
        }
        launched
    }

    fn launch_in_folder(&self, first: impl FnOnce() + Send + 'static) -> Result<u8, String> {
        self.private_files()?;
        if let Some(host) = &self.host {
            let listener = UnixListener::bind(self.run.join("proxy")).map_err(unmade)?;
            proxy::serve(listener, host.clone(), first).map_err(unmade)?;
        }
        let terminal = Terminal::open().map_err(unmade)?;
        let mut command = Command::new(BWRAP);
        command.args(self.arguments(terminal.is_some())?);
        if let Some(terminal) = &terminal {
            command
                .stdin(terminal.stdio(0).map_err(unmade)?)
                .stdout(terminal.stdio(1).map_err(unmade)?)
                .stderr(terminal.stdio(2).map_err(unmade)?);
        }
        let mut child = command.spawn().map_err(unmade)?;
        drop(command);
        let relayed = terminal.map(Terminal::relay).transpose().map_err(unmade)?;
        let saved = relayed.as_ref().and_then(terminal::Relayed::saved);
        let run = self.run.clone();
        for signal in [SIGTERM, SIGHUP, SIGINT] {
            let (saved, run) = (saved.clone(), run.clone());
            signals::on(signal, move || {
                if let Some(saved) = &saved {
                    terminal::restore(saved);
                }
                if let Err(error) = fs::remove_dir_all(&run) {
                    tracing::debug!("the run's folder was already gone: {error}");
                }
                if let Err(error) = signal_hook::low_level::emulate_default_handler(signal) {
                    tracing::warn!("cannot end: {error}");
                }
            })
            .map_err(unmade)?;
        }
        let status = child.wait().map_err(unmade)?;
        if let Some(relayed) = relayed {
            relayed.finish();
        }
        Ok(exit_code(status))
    }
}
