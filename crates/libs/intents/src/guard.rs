use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bande_l10n::tr;
use bande_protocols::client::bande_approval_question_v1::BandeApprovalQuestionV1;
use bande_protocols::client::bande_approval_v1::BandeApprovalV1;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use sha2::{Digest, Sha256};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};

use crate::plan::{Job, locked};
use crate::{Effect, Reason, Refusal, Row};

const LOOKED_AT_EVERY: Duration = Duration::from_millis(250);
const FIRST_WAIT: Duration = Duration::from_secs(5);
const LONGEST_WAIT: Duration = Duration::from_secs(5 * 60);
const MOST_ANSWERED: usize = 128;

pub(crate) struct Question<'a> {
    pub(crate) agent: Option<&'a str>,
    pub(crate) foreign: bool,
    pub(crate) effects: &'a [Effect],
    pub(crate) summary: &'a str,
    pub(crate) rows: &'a [Row],
}

impl Question<'_> {
    pub(crate) fn is_asked(&self) -> bool {
        self.effects.iter().any(|effect| match effect {
            Effect::Read | Effect::ReadForeign | Effect::Show | Effect::Change => false,
            Effect::Disrupt => self.agent.is_some(),
            Effect::Send | Effect::Critical => true,
        })
    }

    fn line(&self) -> Result<Vec<u8>, Refusal> {
        let rows: Vec<serde_json::Value> = self
            .rows
            .iter()
            .map(|row| {
                serde_json::json!({
                    "label": row.label,
                    "kind": row.kind.word(),
                    "value": row.value,
                })
            })
            .collect();
        let effects: Vec<&str> = self.effects.iter().map(|effect| effect.word()).collect();
        let description = serde_json::json!({
            "agent": self.agent,
            "foreign": self.foreign,
            "summary": self.summary,
            "effects": effects,
            "rows": rows,
        });
        serde_json::to_vec(&description).map_err(|error| Refusal::failed(error.to_string()))
    }
}

#[derive(Default)]
struct Requested {
    denied: HashMap<String, (u32, Instant)>,
    open: HashSet<String>,
}

impl Requested {
    fn wait(&self, requester: &str) -> Duration {
        let Some((count, at)) = self.denied.get(requester) else {
            return Duration::ZERO;
        };
        let wait = FIRST_WAIT
            .saturating_mul(1 << count.saturating_sub(1).min(16))
            .min(LONGEST_WAIT);
        wait.saturating_sub(at.elapsed())
    }
}

#[derive(Default)]
pub(crate) struct Requesters(Mutex<Requested>);

impl Requesters {
    pub(crate) fn record(&self, requester: &str) {
        let mut requested = locked(&self.0);
        requested
            .denied
            .retain(|_, (_, at)| at.elapsed() < LONGEST_WAIT);
        let count = requested
            .denied
            .get(requester)
            .map_or(0, |(count, _)| *count);
        requested
            .denied
            .insert(requester.to_owned(), (count + 1, Instant::now()));
    }

    fn turn<'a>(&'a self, requester: &str, job: &Job) -> Result<Turn<'a>, Refusal> {
        loop {
            if job.cancelled() {
                return Err(cancelled());
            }
            let mut requested = locked(&self.0);
            if !requested.open.contains(requester) && requested.wait(requester).is_zero() {
                requested.open.insert(requester.to_owned());
                return Ok(Turn {
                    requesters: self,
                    requester: requester.to_owned(),
                });
            }
            drop(requested);
            std::thread::sleep(LOOKED_AT_EVERY);
        }
    }
}

struct Turn<'a> {
    requesters: &'a Requesters,
    requester: String,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        locked(&self.requesters.0).open.remove(&self.requester);
    }
}

pub(crate) struct Allowed<'a> {
    _turn: Turn<'a>,
}

struct Asked {
    connection: Connection,
    approval: BandeApprovalV1,
    question: BandeApprovalQuestionV1,
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.question.destroy();
        self.approval.destroy();
        if let Err(error) = self.connection.flush() {
            tracing::warn!("cannot withdraw the question: {error}");
        }
    }
}

struct Asking;

impl Dispatch<WlRegistry, GlobalListContents> for Asking {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Asking: ignore BandeApprovalV1);
delegate_noop!(Asking: ignore BandeApprovalQuestionV1);

fn no_session() -> Refusal {
    Refusal::unavailable(tr!(
        "This has to be allowed, and no session of yours can show the question"
    ))
}

fn declined(message: String) -> Refusal {
    Refusal::new(Reason::Declined, message)
}

fn cancelled() -> Refusal {
    declined(tr!("This was cancelled before it was allowed"))
}

fn session() -> Option<Connection> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    let path = match display.is_absolute() {
        true => display,
        false => PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join(display),
    };
    let stream = UnixStream::connect(&path)
        .inspect_err(|error| tracing::warn!("cannot reach {}: {error}", path.display()))
        .ok()?;
    Connection::from_socket(stream)
        .inspect_err(|error| tracing::warn!("cannot speak Wayland: {error}"))
        .ok()
}

fn ask(channel: &UnixStream) -> Result<Asked, Refusal> {
    let connection = session().ok_or_else(no_session)?;
    let (globals, mut queue) = registry_queue_init::<Asking>(&connection).map_err(|error| {
        tracing::warn!("cannot list what the compositor offers: {error}");
        no_session()
    })?;
    let handle = queue.handle();
    let approval: BandeApprovalV1 = globals.bind(&handle, 1..=1, ()).map_err(|_| no_session())?;
    let question = approval.ask(channel.as_fd(), &handle, ());
    queue.roundtrip(&mut Asking).map_err(|error| {
        tracing::warn!("the compositor did not take the question: {error}");
        no_session()
    })?;
    Ok(Asked {
        connection,
        approval,
        question,
    })
}

fn converse(job: &Job, ours: &mut UnixStream, line: &[u8]) -> Result<Vec<u8>, Refusal> {
    let broken = |error: io::Error| declined(tr!("The question closed: {error}", error = error));
    ours.set_nonblocking(true).map_err(broken)?;
    let timeout =
        Timespec::try_from(LOOKED_AT_EVERY).map_err(|error| Refusal::failed(error.to_string()))?;
    let mut written = 0;
    let mut answer = Vec::new();
    loop {
        if job.cancelled() {
            return Err(cancelled());
        }
        let wanted = match written < line.len() {
            true => PollFlags::IN | PollFlags::OUT,
            false => PollFlags::IN,
        };
        let mut fds = [PollFd::new(&*ours, wanted)];
        poll(&mut fds, Some(&timeout)).map_err(|error| broken(error.into()))?;
        let ready = fds[0].revents();
        if ready.contains(PollFlags::OUT) && written < line.len() {
            match ours.write(&line[written..]) {
                Ok(count) => written += count,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(broken(error)),
            }
        }
        if ready.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            let mut buffer = [0u8; MOST_ANSWERED];
            match ours.read(&mut buffer) {
                Ok(0) => return Ok(answer),
                Ok(count) => answer.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(broken(error)),
            }
            if answer.contains(&b'\n') || answer.len() > MOST_ANSWERED {
                return Ok(answer);
            }
        }
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn allow<'a>(
    question: &Question<'_>,
    requester: &str,
    requesters: &'a Requesters,
    job: &Job,
) -> Result<Option<Allowed<'a>>, Refusal> {
    if !question.is_asked() {
        return Ok(None);
    }
    let turn = requesters.turn(requester, job)?;
    let line = question.line()?;
    let (mut ours, theirs) =
        UnixStream::pair().map_err(|error| Refusal::failed(error.to_string()))?;
    let asked = ask(&theirs)?;
    drop(theirs);
    let mut sent = line.clone();
    sent.push(b'\n');
    let expected = format!("allow {}", hex(&Sha256::digest(&line)));
    let answered = converse(job, &mut ours, &sent);
    drop(asked);
    let refusal = match answered {
        Ok(answer) => match String::from_utf8_lossy(&answer).trim_end_matches('\n') {
            allow if allow == expected => return Ok(Some(Allowed { _turn: turn })),
            "deny" => declined(tr!("You chose Deny")),
            "stop" => declined(tr!("You stopped this agent")),
            "" => declined(tr!("The question closed without an answer")),
            _ => declined(tr!("The answer was not about what was asked")),
        },
        Err(refusal) => refusal,
    };
    requesters.record(requester);
    Err(refusal)
}
