use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use bande_xdg::wait_for_exit;
use serde::{Deserialize, Serialize};

use crate::decode::{
    Decoded, Failure, Frame, Kind, Level, MAX_FILE_BYTES, MAX_PIXELS, Pixels, Prepared, open,
};
use crate::facts::{Facts, PhotoFacts, photo_facts};
use crate::import::{DocumentFacts, Importer};
use crate::pdf::edit::{self, Change, Edited, Made, Refused};
use crate::pdf::protocol;
use crate::sandbox::{only_compute_and_start_threads_from_now_on, only_compute_from_now_on};
use crate::{confine, worker_program};

const PICTURE_FLAG: &str = "--picture-worker";
const EDIT_FLAG: &str = "--pdf-edit-worker";
const EDIT_TIME: Duration = Duration::from_secs(120);
/// The most PDF documents one edit reads.
pub const EDIT_SOURCES: usize = 64;
/// The most bytes one edit reads across its documents.
pub const EDIT_TOTAL: u64 = 2 << 30;
const EDIT_GROWTH: u64 = MAX_FILE_BYTES;
const FACTS_FLAG: &str = "--facts-worker";
const FACTS_TIME: Duration = Duration::from_secs(15);
const FACTS_INPUT: u64 = 256 << 20;
const FACTS_TEXT: usize = 4 << 20;
const FACTS_REPLY: u64 = 16 << 20;
const PHOTO: &str = "photo";
const MARKDOWN: &str = "markdown";
const PLAIN: &str = "plain";
const PHOTO_EXTENSIONS: [&str; 11] = [
    "jpg", "jpeg", "png", "tif", "tiff", "webp", "heic", "heif", "avif", "dng", "jxl",
];
const PICTURE_TIME: Duration = Duration::from_secs(20);
const PICTURE_BYTES: u64 = MAX_PIXELS * 6;
const HEAD_BYTES: u64 = 1024;

/// The exit status of a confined worker that lacks the decoder a file needs.
pub const MISSING_DECODER_EXIT: u8 = 69;

#[derive(Serialize, Deserialize)]
enum Reply {
    Still {
        width: u32,
        height: u32,
        levels: Vec<(u32, u32)>,
    },
    Animation {
        width: u32,
        height: u32,
        delays: Vec<u64>,
    },
    Failed(Failure),
}

/// Why a confined worker gave no output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerFailure {
    NotStarted,
    TimedOut,
    MissingDecoder,
    Failed,
}

/// Runs this program again with `arguments` as a confined worker that reads `stdin` and returns
/// what it wrote to standard output, up to `most` bytes, when it succeeds within `time`.
pub fn run_worker(
    arguments: &[&OsStr],
    stdin: Stdio,
    most: u64,
    time: Duration,
) -> Result<Vec<u8>, WorkerFailure> {
    let mut child = Command::new(worker_program())
        .args(arguments)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            tracing::warn!("cannot start a file reader: {error}");
            WorkerFailure::NotStarted
        })?;
    let stdout = child.stdout.take().ok_or(WorkerFailure::NotStarted)?;
    let reader = thread::Builder::new()
        .name("file reader".to_owned())
        .spawn(move || {
            let mut out = Vec::new();
            stdout.take(most).read_to_end(&mut out).map(|_| out)
        });
    let reader = match reader {
        Ok(reader) => reader,
        Err(error) => {
            tracing::warn!("cannot read a file reader: {error}");
            let _ = child.kill();
            let _ = child.wait();
            return Err(WorkerFailure::NotStarted);
        }
    };
    let exited = wait_for_exit(&mut child, Some(Instant::now() + time), None);
    let outcome = match exited {
        Ok(Some(status)) if status.success() => Ok(()),
        Ok(None) => {
            tracing::warn!("a file reader took too long");
            Err(WorkerFailure::TimedOut)
        }
        Ok(Some(status)) if status.code() == Some(MISSING_DECODER_EXIT.into()) => {
            Err(WorkerFailure::MissingDecoder)
        }
        Ok(Some(_)) => Err(WorkerFailure::Failed),
        Err(error) => {
            tracing::warn!("cannot wait for a file reader: {error}");
            Err(WorkerFailure::Failed)
        }
    };
    if outcome.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let out = match reader.join() {
        Ok(Ok(out)) => out,
        Ok(Err(error)) => {
            tracing::warn!("cannot read from a file reader: {error}");
            return Err(outcome.err().unwrap_or(WorkerFailure::Failed));
        }
        Err(_) => {
            tracing::warn!("the file reader thread stopped");
            return Err(outcome.err().unwrap_or(WorkerFailure::Failed));
        }
    };
    outcome.map(|()| out)
}

/// How the facts of a file are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reading {
    Photo,
    Document(Importer),
    Markdown,
    Plain,
}

impl Reading {
    /// How a file named `name` is read as a photo, when it is one.
    pub fn photo(name: &Path) -> Option<Self> {
        let extension = name.extension()?.to_str()?.to_ascii_lowercase();
        PHOTO_EXTENSIONS
            .contains(&extension.as_str())
            .then_some(Self::Photo)
    }

    /// How a file named `name` is read as a document, when it is one.
    pub fn document(name: &Path) -> Option<Self> {
        let extension = name.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "md" | "markdown" => Some(Self::Markdown),
            "txt" | "text" => Some(Self::Plain),
            other => Importer::for_extension(other).map(Self::Document),
        }
    }

    fn keyword(self) -> &'static str {
        match self {
            Self::Photo => PHOTO,
            Self::Document(importer) => importer.keyword(),
            Self::Markdown => MARKDOWN,
            Self::Plain => PLAIN,
        }
    }

    fn from_keyword(keyword: &str) -> Option<Self> {
        match keyword {
            PHOTO => Some(Self::Photo),
            MARKDOWN => Some(Self::Markdown),
            PLAIN => Some(Self::Plain),
            other => Importer::from_keyword(other).map(Self::Document),
        }
    }
}

#[derive(Serialize, Deserialize)]
enum FactsReply {
    Photo(PhotoFacts),
    Document(DocumentFacts),
}

fn serve_facts(reading: Reading, kept: usize) -> ExitCode {
    confine();
    let mut bytes = Vec::new();
    if io::stdin()
        .lock()
        .take(FACTS_INPUT)
        .read_to_end(&mut bytes)
        .is_err()
        || !only_compute_from_now_on()
    {
        return ExitCode::FAILURE;
    }
    let read = match reading {
        Reading::Photo => FactsReply::Photo(photo_facts(&bytes)),
        Reading::Document(importer) => match importer.facts(bytes, FACTS_TEXT) {
            Some(facts) => FactsReply::Document(facts),
            None => return ExitCode::FAILURE,
        },
        Reading::Markdown | Reading::Plain => {
            let text = String::from_utf8_lossy(&bytes);
            FactsReply::Document(DocumentFacts::of_text(&text, reading == Reading::Markdown))
        }
    };
    let read = match read {
        FactsReply::Document(mut facts) => {
            let texts = [&mut facts.text]
                .into_iter()
                .chain(&mut facts.title)
                .chain(&mut facts.author)
                .chain(facts.outline.iter_mut().map(|(_, title)| title));
            for text in texts {
                text.retain(|character| character != '\0');
            }
            facts.title = facts.title.filter(|title| !title.trim().is_empty());
            facts.author = facts.author.filter(|author| !author.trim().is_empty());
            facts.text.truncate(facts.text.floor_char_boundary(kept));
            FactsReply::Document(facts)
        }
        photo => photo,
    };
    match serde_json::to_writer(io::stdout().lock(), &read) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn read_confined(file: File, reading: Reading, kept: usize) -> Option<FactsReply> {
    let kept = kept.to_string();
    let arguments = [
        OsStr::new(FACTS_FLAG),
        OsStr::new(reading.keyword()),
        OsStr::new(&kept),
    ];
    let out = run_worker(&arguments, Stdio::from(file), FACTS_REPLY, FACTS_TIME)
        .inspect_err(|failure| tracing::debug!("a file reader gave no facts: {failure:?}"))
        .ok()?;
    serde_json::from_slice(&out)
        .inspect_err(|error| tracing::warn!("a file reader answered nonsense: {error}"))
        .ok()
}

/// Reads what a camera wrote in the photo `file`, in a confined worker.
pub fn read_photo(file: File) -> Option<PhotoFacts> {
    match read_confined(file, Reading::Photo, 0)? {
        FactsReply::Photo(facts) => Some(facts),
        FactsReply::Document(_) => None,
    }
}

/// Reads the document `file` as `reading` says, with at most `kept` bytes of its text, in a
/// confined worker.
pub fn read_document(file: File, reading: Reading, kept: usize) -> Option<DocumentFacts> {
    match read_confined(file, reading, kept)? {
        FactsReply::Document(facts) => Some(facts),
        FactsReply::Photo(_) => None,
    }
}

/// Serves the confined readers of this crate. Returns nothing for other arguments.
pub fn serve_worker(arguments: &[String]) -> Option<ExitCode> {
    match arguments {
        [flag, keyword, kept] if flag == FACTS_FLAG => {
            let reading = Reading::from_keyword(keyword);
            Some(match (reading, kept.parse()) {
                (Some(reading), Ok(kept)) => serve_facts(reading, kept),
                _ => ExitCode::FAILURE,
            })
        }
        [flag] if flag == EDIT_FLAG => Some(serve_edit()),
        [flag, path] if flag == protocol::WORKER_FLAG => {
            Some(crate::pdf::worker::run(Path::new(path)))
        }
        [flag, longest, path] if flag == PICTURE_FLAG => {
            confine();
            let Ok(longest) = longest.parse() else {
                return Some(ExitCode::FAILURE);
            };
            Some(serve_picture(Path::new(path), longest))
        }
        _ => None,
    }
}

fn decode_alone(path: &Path) -> Result<Decoded, Failure> {
    let (kind, bytes) = open(path)?;
    let prepared = Prepared::new(&bytes, kind)?;
    if !only_compute_and_start_threads_from_now_on() {
        tracing::warn!("cannot confine a picture reader");
        return Err(Failure::Unreadable);
    }
    let mut decoded = prepared.decode(&bytes)?;
    decoded.facts.kind = Some(kind);
    Ok(decoded)
}

fn serve_picture(path: &Path, longest: u32) -> ExitCode {
    let (reply, payload) = match decode_alone(path) {
        Ok(Decoded {
            width,
            height,
            pixels: Pixels::Still(levels),
            ..
        }) => {
            let shown: Vec<Level> = levels
                .into_iter()
                .skip_while(|level| level.width.max(level.height) > longest)
                .collect();
            let reply = Reply::Still {
                width,
                height,
                levels: shown
                    .iter()
                    .map(|level| (level.width, level.height))
                    .collect(),
            };
            (
                reply,
                shown
                    .iter()
                    .map(|level| level.rgba.as_slice())
                    .collect::<Vec<_>>()
                    .concat(),
            )
        }
        Ok(Decoded {
            width,
            height,
            pixels: Pixels::Animation(frames),
            ..
        }) => {
            let reply = Reply::Animation {
                width,
                height,
                delays: frames
                    .iter()
                    .map(|frame| frame.delay.as_millis() as u64)
                    .collect(),
            };
            (
                reply,
                frames
                    .iter()
                    .map(|frame| frame.rgba.as_slice())
                    .collect::<Vec<_>>()
                    .concat(),
            )
        }
        Err(failure) => (Reply::Failed(failure), Vec::new()),
    };
    match protocol::write(&mut io::stdout().lock(), &reply, &payload) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn kind_of(path: &Path) -> Result<Kind, Failure> {
    let mut head = Vec::new();
    File::open(path)
        .and_then(|file| file.take(HEAD_BYTES).read_to_end(&mut head))
        .map_err(|_| Failure::Unreadable)?;
    match Kind::of(&head, path) {
        Some(Kind::Pdf) | None => Err(Failure::NotSupported),
        Some(kind) => Ok(kind),
    }
}

fn rgba_bytes(width: u32, height: u32) -> usize {
    width as usize * height as usize * 4
}

fn split(payload: &[u8], sizes: impl Iterator<Item = usize>) -> Option<Vec<Arc<Vec<u8>>>> {
    let mut rest = payload;
    let mut parts = Vec::new();
    for size in sizes {
        let (part, after) = rest.split_at_checked(size)?;
        parts.push(Arc::new(part.to_vec()));
        rest = after;
    }
    rest.is_empty().then_some(parts)
}

/// Decodes the image at `path` in a confined worker, keeping only the levels whose longest side
/// is at most `longest` pixels.
pub fn decode_confined(path: &Path, longest: u32) -> Result<Decoded, Failure> {
    let kind = kind_of(path)?;
    let longest = longest.to_string();
    let arguments = [
        OsStr::new(PICTURE_FLAG),
        OsStr::new(&longest),
        path.as_os_str(),
    ];
    let out =
        run_worker(&arguments, Stdio::null(), PICTURE_BYTES, PICTURE_TIME).map_err(|failure| {
            match failure {
                WorkerFailure::NotStarted => Failure::Unreadable,
                WorkerFailure::TimedOut => Failure::TimedOut,
                WorkerFailure::MissingDecoder => Failure::MissingDecoder,
                WorkerFailure::Failed => Failure::Damaged,
            }
        })?;
    let mut input = out.as_slice();
    let reply: Reply = protocol::read(&mut input)
        .ok()
        .flatten()
        .ok_or(Failure::Damaged)?;
    let (width, height, pixels) = match reply {
        Reply::Failed(failure) => return Err(failure),
        Reply::Still {
            width,
            height,
            levels,
        } => {
            let parts = split(input, levels.iter().map(|&(w, h)| rgba_bytes(w, h)))
                .ok_or(Failure::Damaged)?;
            let levels: Vec<Level> = levels
                .into_iter()
                .zip(parts)
                .map(|((width, height), rgba)| Level {
                    width,
                    height,
                    rgba,
                })
                .collect();
            if levels.is_empty() {
                return Err(Failure::Damaged);
            }
            (width, height, Pixels::Still(levels))
        }
        Reply::Animation {
            width,
            height,
            delays,
        } => {
            let frame = rgba_bytes(width, height);
            let parts = split(input, delays.iter().map(|_| frame)).ok_or(Failure::Damaged)?;
            let frames: Vec<Frame> = delays
                .into_iter()
                .zip(parts)
                .map(|(delay, rgba)| Frame {
                    rgba,
                    delay: Duration::from_millis(delay),
                })
                .collect();
            if frames.is_empty() {
                return Err(Failure::Damaged);
            }
            (width, height, Pixels::Animation(frames))
        }
    };
    Ok(Decoded {
        width,
        height,
        pixels,
        facts: Facts {
            kind: Some(kind),
            ..Facts::default()
        },
    })
}

#[derive(Serialize, Deserialize)]
struct EditAsk {
    change: Change,
    made: Made,
    sizes: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
enum EditReply {
    Edited {
        pages: usize,
        breaks_signature: bool,
    },
    Refused(Refused),
}

/// Why a PDF was not edited.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditFailure {
    Refused(Refused),
    Worker(WorkerFailure),
}

fn serve_edit() -> ExitCode {
    confine();
    let mut input = io::BufReader::new(io::stdin().lock());
    let Ok(Some(ask)) = protocol::read::<EditAsk>(&mut input) else {
        return ExitCode::FAILURE;
    };
    if ask.sizes.len() > EDIT_SOURCES
        || ask.sizes.iter().any(|size| *size > MAX_FILE_BYTES)
        || ask.sizes.iter().sum::<u64>() > EDIT_TOTAL
    {
        return ExitCode::FAILURE;
    }
    let mut sources = Vec::new();
    for size in &ask.sizes {
        let mut bytes = vec![0; *size as usize];
        if input.read_exact(&mut bytes).is_err() {
            return ExitCode::FAILURE;
        }
        sources.push(Arc::new(bytes));
    }
    drop(input);
    if !only_compute_from_now_on() {
        return ExitCode::FAILURE;
    }
    let (reply, payload) = match edit::edit(&sources, &ask.change, ask.made) {
        Ok(edited) => (
            EditReply::Edited {
                pages: edited.pages,
                breaks_signature: edited.breaks_signature,
            },
            edited.bytes,
        ),
        Err(refused) => (EditReply::Refused(refused), Vec::new()),
    };
    let total: u64 = sources.iter().map(|source| source.len() as u64).sum();
    let mut line = Vec::new();
    if protocol::write(&mut line, &reply, &[]).is_err()
        || total + EDIT_GROWTH < line.len() as u64 + payload.len() as u64
    {
        return ExitCode::FAILURE;
    }
    let mut out = io::stdout().lock();
    if io::Write::write_all(&mut out, &line).is_err()
        || io::Write::write_all(&mut out, &payload).is_err()
    {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Makes `change` to the PDF `sources` in a confined worker; an update appends to the first.
pub fn edit_confined(
    sources: &[&[u8]],
    change: &Change,
    made: Made,
) -> Result<Edited, EditFailure> {
    let worker = EditFailure::Worker;
    let ask = EditAsk {
        change: change.clone(),
        made,
        sizes: sources.iter().map(|source| source.len() as u64).collect(),
    };
    let (reader, mut writer) = io::pipe().map_err(|error| {
        tracing::warn!("cannot reach a PDF editor: {error}");
        worker(WorkerFailure::NotStarted)
    })?;
    let total: u64 = ask.sizes.iter().sum();
    let mut framed = Vec::new();
    protocol::write(&mut framed, &ask, &[]).map_err(|_| worker(WorkerFailure::Failed))?;
    let out = thread::scope(|scope| {
        scope.spawn(move || {
            let written = io::Write::write_all(&mut writer, &framed).and_then(|()| {
                sources
                    .iter()
                    .try_for_each(|source| io::Write::write_all(&mut writer, source))
            });
            if let Err(error) = written {
                tracing::debug!("a PDF editor stopped reading: {error}");
            }
        });
        run_worker(
            &[OsStr::new(EDIT_FLAG)],
            Stdio::from(reader),
            total + EDIT_GROWTH,
            EDIT_TIME,
        )
    });
    let mut out = out.map_err(worker)?;
    let mut input = out.as_slice();
    let reply: EditReply = protocol::read(&mut input)
        .ok()
        .flatten()
        .ok_or(worker(WorkerFailure::Failed))?;
    let read = out.len() - input.len();
    out.drain(..read);
    match reply {
        EditReply::Refused(refused) => Err(EditFailure::Refused(refused)),
        EditReply::Edited {
            pages,
            breaks_signature,
        } => Ok(Edited {
            bytes: out,
            pages,
            breaks_signature,
        }),
    }
}
