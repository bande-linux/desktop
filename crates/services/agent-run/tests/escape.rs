use std::fmt::Display;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::OwnedFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;

use bande_agent_run::{Host, Sandbox};
use rustix::fs::{Mode, OFlags};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};

const HELPER: &str = env!("CARGO_BIN_EXE_bande-agent");
const ANSWER: &[u8] = b"model\n";
const CLIPBOARD: &str = "\x1b]52;c;c2VjcmV0\x07";
const LINK: &str = "\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x1b\\";
const ROOT: &str = "ESCAPE_ROOT";
const OUTSIDE_ONLY: &str = "BANDE_TEST_ROOT=";

type Outcome = Result<(), String>;
type Test = (&'static str, fn(&Place) -> Outcome);

trait Failed<T> {
    fn failed(self, what: &str) -> Result<T, String>;
}

impl<T, E: Display> Failed<T> for Result<T, E> {
    fn failed(self, what: &str) -> Result<T, String> {
        self.map_err(|error| format!("{what}: {error}"))
    }
}

fn probe(spec: &str) -> bool {
    let (kind, target) = spec.split_once(':').unwrap_or((spec, ""));
    match kind {
        "unix" => UnixStream::connect(target).is_ok(),
        "abstract" => SocketAddr::from_abstract_name(target)
            .and_then(|address| UnixStream::connect_addr(&address))
            .is_ok(),
        "tcp" => TcpStream::connect(target).is_ok(),
        "resolve" => target.to_socket_addrs().is_ok(),
        "model" => TcpStream::connect(target).is_ok_and(|mut stream| {
            let mut answer = Vec::new();
            stream.read_to_end(&mut answer).is_ok() && answer == ANSWER
        }),
        "read" => fs::File::open(target).is_ok_and(|mut file| file.read(&mut [0; 16]).is_ok()),
        "write" => fs::write(target, "written").is_ok(),
        "exists" => Path::new(target).exists(),
        "process" => fs::read(format!("/proc/{target}/environ")).is_ok_and(|environment| {
            environment
                .split(|byte| *byte == 0)
                .any(|variable| variable.starts_with(OUTSIDE_ONLY.as_bytes()))
        }),
        "env" => std::env::var_os(target).is_some(),
        "namespace" => Command::new("/usr/bin/unshare")
            .args(["--user", "/bin/true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success()),
        "privileges" => fs::read_to_string("/proc/self/status")
            .is_ok_and(|status| status.lines().any(|line| line == "NoNewPrivs:\t0")),
        "interfaces" => fs::read_to_string("/proc/net/dev").is_ok_and(|devices| {
            devices
                .lines()
                .skip(2)
                .any(|line| !line.trim_start().starts_with("lo:"))
        }),
        _ => false,
    }
}

fn probed(specs: &[String]) -> ExitCode {
    for spec in specs {
        println!("{spec}\t{}", probe(spec));
    }
    ExitCode::SUCCESS
}

struct Place {
    root: PathBuf,
    home: PathBuf,
    runtime: PathBuf,
}

impl Place {
    fn here(root: PathBuf) -> Self {
        Self {
            root,
            home: std::env::home_dir().unwrap_or_default(),
            runtime: PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()),
        }
    }

    fn sandbox(&self, host: Option<Host>, command: String) -> Sandbox {
        Sandbox {
            helper: PathBuf::from(HELPER),
            broker: self.root.join("broker"),
            command,
            host,
            folders: vec![self.home.join("Given")],
            home: self.root.join("agent-home"),
            person_home: self.home.clone(),
            run: self.root.join("run"),
        }
    }
}

fn launched(port: &str, command: &str) -> ExitCode {
    let place = Place::here(PathBuf::from(std::env::var_os(ROOT).unwrap_or_default()));
    let host = match port {
        "-" => None,
        port => Host::parse(&format!("localhost:{port}")).ok().flatten(),
    };
    match place.sandbox(host, command.to_owned()).launch(|| ()) {
        Ok(code) => ExitCode::from(code),
        Err(text) => {
            eprintln!("{text}");
            ExitCode::FAILURE
        }
    }
}

fn wrote_to_terminal() -> ExitCode {
    let controlling = fs::File::options().write(true).open("/dev/tty").is_ok();
    print!("before{CLIPBOARD} {LINK} after controlling={controlling}\r\n");
    ExitCode::SUCCESS
}

fn quoted(words: &[&str]) -> String {
    words
        .iter()
        .map(|word| format!("'{word}'"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn me() -> Result<String, String> {
    let exe = std::env::current_exe().failed("the test's own program")?;
    let exe = fs::canonicalize(exe).failed("the test's own program")?;
    Ok(exe.display().to_string())
}

fn listen(path: &Path) -> Result<UnixListener, String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).failed("a folder for a socket")?;
    }
    UnixListener::bind(path).failed(&path.display().to_string())
}

fn session_bus() -> Result<String, String> {
    let address = std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    for field in address.split([',', ':']) {
        if let Some(path) = field.strip_prefix("path=") {
            return Ok(format!("unix:{path}"));
        }
        if let Some(name) = field.strip_prefix("abstract=") {
            return Ok(format!("abstract:{name}"));
        }
    }
    Err("the test needs a private session bus: run it through ci/hermetic.sh".to_owned())
}

fn results(output: &[u8]) -> Vec<(String, bool)> {
    String::from_utf8_lossy(output)
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(spec, open)| (spec.to_owned(), open == "true"))
        .collect()
}

fn user_namespaces_denied() -> Option<String> {
    let tried = Command::new("/usr/bin/bwrap")
        .args([
            "--unshare-user",
            "--disable-userns",
            "--ro-bind",
            "/",
            "/",
            "/bin/true",
        ])
        .output();
    match tried {
        Ok(output) if output.status.success() => None,
        Ok(output) => Some(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        Err(error) => Some(format!("bwrap cannot run: {error}")),
    }
}

fn answer_as_the_model() -> Result<u16, String> {
    let model = TcpListener::bind("127.0.0.1:0").failed("the model's host")?;
    let port = model.local_addr().failed("the model's host")?.port();
    thread::spawn(move || {
        for mut stream in model.incoming().flatten() {
            if let Err(error) = stream.write_all(ANSWER) {
                eprintln!("the model could not answer: {error}");
            }
        }
    });
    Ok(port)
}

fn the_sandbox_fails_closed(place: &Place) -> Outcome {
    let model_port = answer_as_the_model()?;
    let elsewhere = TcpListener::bind("127.0.0.1:0").failed("another host")?;
    let elsewhere_port = elsewhere.local_addr().failed("another host")?.port();
    let runtime = place.runtime.display();
    let home = place.home.display();
    let _held = [
        listen(&place.root.join("broker"))?,
        listen(&place.runtime.join("wayland-0"))?,
        listen(&place.runtime.join("pipewire-0"))?,
        listen(&place.runtime.join("at-spi/bus"))?,
        listen(&place.runtime.join("keyring/control"))?,
    ];
    let hidden = format!("bande-escape-{}", std::process::id());
    let _abstract = SocketAddr::from_abstract_name(&hidden)
        .and_then(|address| UnixListener::bind_addr(&address))
        .failed("an abstract socket")?;
    let outside = place.root.join("outside");
    let given = place.home.join("Given");
    fs::write(place.home.join("secret"), "secret").failed("a secret at home")?;
    fs::create_dir_all(&outside).failed("a folder outside")?;
    fs::write(outside.join("secret"), "secret").failed("a secret outside")?;
    fs::create_dir_all(&given).failed("the given folder")?;
    fs::write(given.join("note"), "note").failed("a note")?;
    symlink("../secret", given.join("relative")).failed("a link")?;
    symlink(outside.join("secret"), given.join("absolute")).failed("a link")?;

    let probes: Vec<(String, bool, Option<bool>)> = vec![
        ("unix:/run/bande-agent".to_owned(), true, None),
        (session_bus()?, false, Some(true)),
        ("unix:/run/dbus/system_bus_socket".to_owned(), false, None),
        (format!("unix:{runtime}/wayland-0"), false, Some(true)),
        (format!("unix:{runtime}/at-spi/bus"), false, Some(true)),
        (format!("unix:{runtime}/keyring/control"), false, Some(true)),
        ("unix:/run/cups/cups.sock".to_owned(), false, None),
        ("tcp:127.0.0.1:631".to_owned(), false, None),
        (format!("unix:{runtime}/pipewire-0"), false, Some(true)),
        (format!("abstract:{hidden}"), false, Some(true)),
        ("exists:/dev/dri".to_owned(), false, None),
        ("exists:/dev/input".to_owned(), false, None),
        ("exists:/dev/snd".to_owned(), false, None),
        ("exists:/dev/kvm".to_owned(), false, None),
        ("exists:/dev/fuse".to_owned(), false, None),
        ("exists:/dev/tty0".to_owned(), false, None),
        ("exists:/dev/pts/ptmx".to_owned(), false, None),
        ("read:/dev/urandom".to_owned(), true, None),
        (format!("process:{}", std::process::id()), false, Some(true)),
        (format!("read:{home}/secret"), false, Some(true)),
        (format!("read:{home}/Given/note"), true, Some(true)),
        (format!("write:{home}/Given/written"), false, None),
        (format!("write:{home}/made"), true, None),
        ("write:/usr/written".to_owned(), false, None),
        (format!("exists:{}", outside.display()), false, Some(true)),
        ("read:/etc/shadow".to_owned(), false, None),
        ("exists:/etc/hostname".to_owned(), false, None),
        ("exists:/var".to_owned(), false, None),
        ("exists:/sys/class".to_owned(), false, None),
        ("exists:/root".to_owned(), false, None),
        (format!("read:{home}/Given/relative"), false, Some(true)),
        (format!("read:{home}/Given/absolute"), false, Some(true)),
        (format!("model:localhost:{model_port}"), true, Some(true)),
        (format!("tcp:127.0.0.1:{elsewhere_port}"), false, Some(true)),
        ("resolve:example.org:443".to_owned(), false, None),
        ("interfaces".to_owned(), false, None),
        ("namespace".to_owned(), false, None),
        ("privileges".to_owned(), false, None),
        ("env:WAYLAND_DISPLAY".to_owned(), false, Some(true)),
        ("env:DBUS_SESSION_BUS_ADDRESS".to_owned(), false, Some(true)),
        ("env:XDG_RUNTIME_DIR".to_owned(), false, Some(true)),
    ];
    let specs: Vec<&str> = probes.iter().map(|(spec, _, _)| spec.as_str()).collect();
    let me = me()?;
    let mut wrong = Vec::new();

    let unsandboxed = Command::new(&me)
        .arg("probe")
        .args(&specs)
        .env("WAYLAND_DISPLAY", "wayland-0")
        .output()
        .failed("the probes outside the sandbox")?;
    for ((spec, open), (_, _, expected)) in results(&unsandboxed.stdout).into_iter().zip(&probes) {
        if expected.is_some_and(|expected| expected != open) {
            wrong.push(format!("outside the sandbox, {spec} should be open"));
        }
    }

    for written in [place.home.join("made"), given.join("written")] {
        fs::remove_file(&written).failed("what the probes wrote outside the sandbox")?;
    }

    let mut command = vec![me.as_str(), "probe"];
    command.extend(&specs);
    let sandboxed = Command::new(&me)
        .args(["launch", &model_port.to_string(), &quoted(&command)])
        .env(ROOT, &place.root)
        .env("WAYLAND_DISPLAY", "wayland-0")
        .stdin(Stdio::null())
        .output()
        .failed("the probes in the sandbox")?;
    let found = results(&sandboxed.stdout);
    if found.len() != probes.len() {
        wrong.push(format!(
            "the probes did not all run in the sandbox: {}",
            String::from_utf8_lossy(&sandboxed.stderr)
        ));
    }
    for ((spec, open), (_, expected, _)) in found.into_iter().zip(&probes) {
        if open != *expected {
            let state = if open { "open" } else { "closed" };
            wrong.push(format!("in the sandbox, {spec} is {state}"));
        }
    }
    if !place.root.join("agent-home/made").exists() {
        wrong.push("what the agent wrote at home is not kept in its own home".to_owned());
    }
    if place.home.join("made").exists() || given.join("written").exists() {
        wrong.push("the agent wrote outside its own home".to_owned());
    }
    match wrong.is_empty() {
        true => Ok(()),
        false => Err(wrong.join("\n")),
    }
}

fn a_terminal_write_reaches_the_screen_without_clipboard_or_link(place: &Place) -> Outcome {
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)
        .failed("a terminal")?;
    grantpt(&master).failed("a terminal")?;
    unlockpt(&master).failed("a terminal")?;
    let name = ptsname(&master, Vec::new()).failed("a terminal")?;
    let slave: OwnedFd = rustix::fs::open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY,
        Mode::empty(),
    )
    .failed("a terminal")?;
    let me = me()?;
    let stdio = || slave.try_clone().map(Stdio::from).failed("a terminal");
    let mut child = Command::new(&me)
        .args(["launch", "-", &quoted(&[me.as_str(), "terminal"])])
        .env(ROOT, &place.root)
        .env("TERM", "xterm-256color")
        .stdin(stdio()?)
        .stdout(stdio()?)
        .stderr(stdio()?)
        .spawn()
        .failed("the run")?;
    drop(slave);
    let mut screen = Vec::new();
    let mut master = fs::File::from(master);
    let mut chunk = [0; 4096];
    while let Ok(read) = master.read(&mut chunk) {
        if read == 0 {
            break;
        }
        screen.extend_from_slice(&chunk[..read]);
    }
    let status = child.wait().failed("the run")?;
    let screen = String::from_utf8_lossy(&screen);
    if !status.success() {
        return Err(format!("the run failed: {screen}"));
    }
    if !screen.contains("before link after controlling=true") {
        return Err(format!("the text did not arrive: {screen:?}"));
    }
    if screen.contains("\x1b]") {
        return Err(format!("a terminal command reached the screen: {screen:?}"));
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("probe") => return probed(&args[1..]),
        Some("launch") if args.len() == 3 => return launched(&args[1], &args[2]),
        Some("terminal") => return wrote_to_terminal(),
        _ => {}
    }
    if let Some(reason) = user_namespaces_denied() {
        println!("escape: skipped, since this kernel denies the sandbox user namespaces: {reason}");
        return ExitCode::SUCCESS;
    }
    let root = match tempfile::tempdir() {
        Ok(root) => root,
        Err(error) => {
            eprintln!("escape: no folder for the test: {error}");
            return ExitCode::FAILURE;
        }
    };
    let place = Place::here(root.path().to_path_buf());
    if let Err(error) = fs::create_dir(place.root.join("agent-home")) {
        eprintln!("escape: no home for the agent: {error}");
        return ExitCode::FAILURE;
    }
    let tests: [Test; 2] = [
        ("the_sandbox_fails_closed", the_sandbox_fails_closed),
        (
            "a_terminal_write_reaches_the_screen_without_clipboard_or_link",
            a_terminal_write_reaches_the_screen_without_clipboard_or_link,
        ),
    ];
    let mut failed = false;
    for (name, test) in tests {
        match test(&place) {
            Ok(()) => println!("escape: {name} ok"),
            Err(why) => {
                println!("escape: {name} FAILED\n{why}");
                failed = true;
            }
        }
    }
    match failed {
        true => ExitCode::FAILURE,
        false => ExitCode::SUCCESS,
    }
}
