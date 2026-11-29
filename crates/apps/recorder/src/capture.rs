use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bande_l10n::tr;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde::{Deserialize, Serialize};

pub const RATE: u32 = 48_000;
const SAMPLE_BYTES: usize = size_of::<f32>();
const PULL: gst::ClockTime = gst::ClockTime::from_mseconds(100);
const FINISHING: gst::ClockTime = gst::ClockTime::from_seconds(30);
const SYNC_EVERY: Duration = Duration::from_secs(1);
const PAGE_DELAY: u64 = 250_000_000;
const OPUS_BITRATE: i32 = 96_000;
const QUEUED_BYTES: u64 = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Opus,
    Flac,
}

impl Format {
    pub const ALL: [Self; 2] = [Self::Opus, Self::Flac];

    pub fn extension(self) -> &'static str {
        match self {
            Self::Opus => "opus",
            Self::Flac => "flac",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Opus => "Opus",
            Self::Flac => "FLAC",
        }
    }

    fn elements(self) -> Result<Vec<gst::Element>, Error> {
        Ok(match self {
            Self::Opus => vec![
                build(element("opusenc")?.property("bitrate", OPUS_BITRATE))?,
                build(element("oggmux")?.property("max-page-delay", PAGE_DELAY))?,
            ],
            Self::Flac => vec![make("flacenc")?],
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    Missing(&'static str),
    Stream(String),
    Empty,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(package) => f.write_str(&tr!(
                "This needs the package {package}. Install it with Software.",
                package = *package
            )),
            Self::Stream(message) => f.write_str(message),
            Self::Empty => f.write_str(&tr!("There is no sound in that part")),
        }
    }
}

impl std::error::Error for Error {}

impl From<gst::glib::BoolError> for Error {
    fn from(error: gst::glib::BoolError) -> Self {
        Self::Stream(error.to_string())
    }
}

impl From<gst::glib::Error> for Error {
    fn from(error: gst::glib::Error) -> Self {
        Self::Stream(error.to_string())
    }
}

impl From<gst::StateChangeError> for Error {
    fn from(error: gst::StateChangeError) -> Self {
        Self::Stream(error.to_string())
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Stream(error.to_string())
    }
}

fn unwritten(flow: gst::FlowError) -> Error {
    Error::Stream(tr!(
        "The sound could not be written ({flow})",
        flow = format!("{flow:?}")
    ))
}

fn package(factory: &str) -> &'static str {
    match factory {
        "pipewiresrc" => "gstreamer1.0-pipewire",
        "flacenc" => "gstreamer1.0-plugins-good",
        "webrtcdsp" => "gstreamer1.0-plugins-bad",
        _ => "gstreamer1.0-plugins-base",
    }
}

fn element<'a>(factory: &'static str) -> Result<gst::element_factory::ElementBuilder<'a>, Error> {
    gst::init()?;
    match gst::ElementFactory::find(factory) {
        Some(_) => Ok(gst::ElementFactory::make(factory)),
        None => Err(Error::Missing(package(factory))),
    }
}

fn build(builder: gst::element_factory::ElementBuilder<'_>) -> Result<gst::Element, Error> {
    Ok(builder.build()?)
}

fn make(factory: &'static str) -> Result<gst::Element, Error> {
    build(element(factory)?)
}

pub fn can_suppress_noise() -> bool {
    element("webrtcdsp").is_ok()
}

fn raw(channels: Option<u32>) -> gst::Caps {
    let caps = gst::Caps::builder("audio/x-raw")
        .field("format", "F32LE")
        .field("layout", "interleaved")
        .field("rate", RATE as i32);
    match channels {
        Some(channels) => caps.field("channels", channels as i32).build(),
        None => caps.field("channels", gst::IntRange::new(1, 2)).build(),
    }
}

fn failure(pipeline: &gst::Pipeline) -> Option<Error> {
    let bus = pipeline.bus()?;
    let message = bus.pop_filtered(&[gst::MessageType::Error])?;
    match message.view() {
        gst::MessageView::Error(error) => Some(Error::Stream(error.error().to_string())),
        _ => None,
    }
}

fn linked(elements: &[gst::Element]) -> Result<gst::Pipeline, Error> {
    let pipeline = gst::Pipeline::new();
    pipeline.add_many(elements)?;
    gst::Element::link_many(elements)?;
    Ok(pipeline)
}

/// A file being written from samples at [`RATE`], interleaved.
pub struct Encoder {
    pipeline: gst::Pipeline,
    source: gst_app::AppSrc,
    channels: u32,
    frames: u64,
}

impl Encoder {
    pub fn create(path: &Path, format: Format, channels: u32) -> Result<Self, Error> {
        gst::init()?;
        let source = gst_app::AppSrc::builder()
            .caps(&raw(Some(channels)))
            .format(gst::Format::Time)
            .block(true)
            .max_bytes(QUEUED_BYTES)
            .build();
        let location = path.to_string_lossy();
        let sink = build(
            element("filesink")?
                .property("location", location.as_ref())
                .property_from_str("buffer-mode", "unbuffered")
                .property("sync", false)
                .property("async", false),
        )?;
        let mut elements = vec![source.clone().upcast(), make("audioconvert")?];
        elements.extend(format.elements()?);
        elements.push(sink);
        let pipeline = linked(&elements)?;
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self {
            pipeline,
            source,
            channels,
            frames: 0,
        })
    }

    fn at(&self, frames: u64) -> gst::ClockTime {
        gst::ClockTime::from_nseconds(frames * 1_000_000_000 / u64::from(RATE))
    }

    pub fn push(&mut self, samples: &[f32]) -> Result<(), Error> {
        let frames = (samples.len() / self.channels as usize) as u64;
        if frames == 0 {
            return Ok(());
        }
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut buffer = gst::Buffer::from_mut_slice(bytes);
        let pts = self.at(self.frames);
        let duration = self.at(self.frames + frames) - pts;
        let writable = buffer.make_mut();
        writable.set_pts(pts);
        writable.set_duration(duration);
        if let Some(error) = failure(&self.pipeline) {
            return Err(error);
        }
        self.source.push_buffer(buffer).map_err(unwritten)?;
        self.frames += frames;
        Ok(())
    }

    pub fn length(&self) -> Duration {
        Duration::from_nanos(self.at(self.frames).nseconds())
    }

    pub fn finish(self) -> Result<Duration, Error> {
        self.source.end_of_stream().map_err(unwritten)?;
        let ended = self.pipeline.bus().and_then(|bus| {
            bus.timed_pop_filtered(FINISHING, &[gst::MessageType::Eos, gst::MessageType::Error])
        });
        let outcome = match ended.as_ref().map(|message| message.view()) {
            Some(gst::MessageView::Eos(_)) => Ok(self.length()),
            Some(gst::MessageView::Error(error)) => Err(Error::Stream(error.error().to_string())),
            _ => Err(Error::Stream(tr!("The file could not be finished in time"))),
        };
        self.pipeline.set_state(gst::State::Null)?;
        outcome
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub struct Chunk {
    pub samples: Vec<f32>,
    pub channels: u32,
}

pub enum Read {
    Chunk(Chunk),
    Waiting,
    Ended,
}

/// Samples at [`RATE`] from a microphone or a file.
pub struct Reader {
    pipeline: gst::Pipeline,
    sink: gst_app::AppSink,
}

fn appsink(live: bool) -> gst_app::AppSink {
    gst_app::AppSink::builder()
        .caps(&raw(None))
        .sync(false)
        .max_buffers(if live { 0 } else { 8 })
        .build()
}

impl Reader {
    /// The microphone named `device` in PipeWire, or the default one.
    pub fn microphone(device: Option<&str>, noise: bool) -> Result<Self, Error> {
        let properties = gst::Structure::builder("properties")
            .field("media.role", "Production")
            .field("application.name", tr!("Recorder"))
            .field("application.icon-name", "org.bande.Recorder")
            .build();
        let mut source = element("pipewiresrc")?
            .property("stream-properties", properties)
            .property("client-name", tr!("Recorder"))
            .property_from_str("on-disconnect", "eos");
        if let Some(device) = device {
            source = source.property("target-object", device);
        }
        Self::live(build(source)?, noise)
    }

    /// Samples from any live `source`.
    pub fn live(source: gst::Element, noise: bool) -> Result<Self, Error> {
        gst::init()?;
        let sink = appsink(true);
        let mut elements = vec![source, make("audioconvert")?, make("audioresample")?];
        if noise {
            elements.push(build(
                element("webrtcdsp")?
                    .property("echo-cancel", false)
                    .property("gain-control", false)
                    .property("noise-suppression", true),
            )?);
            elements.push(make("audioconvert")?);
        }
        elements.push(sink.clone().upcast());
        let pipeline = linked(&elements)?;
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self { pipeline, sink })
    }

    pub fn file(path: &Path) -> Result<Self, Error> {
        let location = path.to_string_lossy();
        let source = build(element("filesrc")?.property("location", location.as_ref()))?;
        let decode = make("decodebin")?;
        let convert = make("audioconvert")?;
        let resample = make("audioresample")?;
        let sink = appsink(false);
        let pipeline = gst::Pipeline::new();
        pipeline.add_many([&source, &decode, &convert, &resample, sink.upcast_ref()])?;
        source.link(&decode)?;
        gst::Element::link_many([&convert, &resample, sink.upcast_ref()])?;
        let target = convert.static_pad("sink");
        decode.connect_pad_added(move |_, pad| {
            let sound = pad
                .current_caps()
                .and_then(|caps| caps.structure(0).map(|it| it.name().starts_with("audio/")));
            if let Some(target) = &target
                && sound == Some(true)
                && !target.is_linked()
                && let Err(error) = pad.link(target)
            {
                tracing::warn!("cannot decode the sound: {error}");
            }
        });
        pipeline.set_state(gst::State::Playing)?;
        Ok(Self { pipeline, sink })
    }

    pub fn read(&self) -> Result<Read, Error> {
        if let Some(error) = failure(&self.pipeline) {
            return Err(error);
        }
        let Some(sample) = self.sink.try_pull_sample(PULL) else {
            return Ok(match self.sink.is_eos() {
                true => Read::Ended,
                false => Read::Waiting,
            });
        };
        let channels = sample
            .caps()
            .and_then(|caps| caps.structure(0)?.get::<i32>("channels").ok())
            .and_then(|channels| u32::try_from(channels).ok())
            .filter(|channels| *channels > 0)
            .ok_or_else(|| Error::Stream(tr!("The sound has no channels")))?;
        let samples = match sample.buffer().map(gst::BufferRef::map_readable) {
            Some(Ok(map)) => map
                .as_slice()
                .as_chunks::<SAMPLE_BYTES>()
                .0
                .iter()
                .map(|bytes| f32::from_le_bytes(*bytes))
                .collect(),
            _ => Vec::new(),
        };
        Ok(Read::Chunk(Chunk { samples, channels }))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

fn frames_at(time: Duration) -> u64 {
    (time.as_nanos() * u128::from(RATE) / 1_000_000_000) as u64
}

/// How long the sound in the file at `path` is, by decoding all of it.
pub fn length_of(path: &Path) -> Result<Duration, Error> {
    let reader = Reader::file(path)?;
    let mut frames = 0u64;
    loop {
        match reader.read()? {
            Read::Chunk(chunk) => frames += (chunk.samples.len() / chunk.channels as usize) as u64,
            Read::Waiting => {}
            Read::Ended => break,
        }
    }
    Ok(Duration::from_nanos(
        frames * 1_000_000_000 / u64::from(RATE),
    ))
}

/// Writes the part of `from` between `begin` and `end` (or its end) to `to` in `format`.
pub fn export(
    from: &Path,
    to: &Path,
    format: Format,
    begin: Duration,
    end: Option<Duration>,
) -> Result<Duration, Error> {
    let reader = Reader::file(from)?;
    let (first, last) = (frames_at(begin), end.map_or(u64::MAX, frames_at));
    let mut encoder: Option<Encoder> = None;
    let mut at = 0u64;
    while at < last {
        let chunk = match reader.read()? {
            Read::Chunk(chunk) => chunk,
            Read::Waiting => continue,
            Read::Ended => break,
        };
        let channels = chunk.channels as usize;
        let frames = (chunk.samples.len() / channels) as u64;
        let (from_frame, to_frame) = (first.max(at), last.min(at + frames));
        if from_frame < to_frame {
            let start = (from_frame - at) as usize * channels;
            let stop = (to_frame - at) as usize * channels;
            let encoder = match &mut encoder {
                Some(encoder) => encoder,
                None => encoder.insert(Encoder::create(to, format, chunk.channels)?),
            };
            encoder.push(&chunk.samples[start..stop])?;
        }
        at += frames;
    }
    encoder.ok_or(Error::Empty)?.finish()
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    nanoseconds: AtomicU64,
    peak: AtomicU32,
}

/// Sound going from a [`Reader`] into a file, on a thread of its own, until it is finished, the
/// source ends or something fails.
pub struct Recording {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<Result<Duration, Error>>>,
    pub path: PathBuf,
}

fn record(
    reader: &Reader,
    path: &Path,
    format: Format,
    shared: &Shared,
) -> Result<Duration, Error> {
    let synced = File::open(path)?;
    let mut last_sync = Instant::now();
    let mut encoder: Option<Encoder> = None;
    while !shared.stop.load(Ordering::Acquire) {
        if last_sync.elapsed() >= SYNC_EVERY {
            if let Err(error) = synced.sync_data() {
                tracing::warn!("cannot write {} through: {error}", path.display());
            }
            last_sync = Instant::now();
        }
        let chunk = match reader.read()? {
            Read::Chunk(chunk) => chunk,
            Read::Waiting => continue,
            Read::Ended => break,
        };
        if shared.paused.load(Ordering::Acquire) {
            continue;
        }
        let loudest = chunk
            .samples
            .iter()
            .fold(0.0_f32, |loudest, sample| loudest.max(sample.abs()));
        shared.peak.fetch_max(loudest.to_bits(), Ordering::Relaxed);
        let encoder = match &mut encoder {
            Some(encoder) if encoder.channels == chunk.channels => encoder,
            Some(_) => return Err(Error::Stream(tr!("The microphone changed while recording"))),
            None => encoder.insert(Encoder::create(path, format, chunk.channels)?),
        };
        encoder.push(&chunk.samples)?;
        let length = u64::try_from(encoder.length().as_nanos()).unwrap_or(u64::MAX);
        shared.nanoseconds.store(length, Ordering::Release);
    }
    let length = match encoder {
        Some(encoder) => encoder.finish()?,
        None => Duration::ZERO,
    };
    synced.sync_data()?;
    Ok(length)
}

impl Recording {
    /// Starts recording `reader` to `path`, which exists already.
    pub fn start(reader: Reader, path: PathBuf, format: Format) -> Result<Self, Error> {
        let shared = Arc::new(Shared::default());
        let (into, target) = (Arc::clone(&shared), path.clone());
        let thread = std::thread::Builder::new()
            .name("recording".to_owned())
            .spawn(move || record(&reader, &target, format, &into))?;
        Ok(Self {
            shared,
            thread: Some(thread),
            path,
        })
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Release);
    }

    pub fn paused(&self) -> bool {
        self.shared.paused.load(Ordering::Acquire)
    }

    pub fn length(&self) -> Duration {
        Duration::from_nanos(self.shared.nanoseconds.load(Ordering::Acquire))
    }

    pub fn take_peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.swap(0, Ordering::Relaxed)).min(1.0)
    }

    /// Whether it ended by itself: its source is gone, or something failed.
    pub fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub fn finish(mut self) -> Result<Duration, Error> {
        self.shared.stop.store(true, Ordering::Release);
        match self.thread.take().map(JoinHandle::join) {
            Some(Ok(outcome)) => outcome,
            Some(Err(_)) | None => Err(Error::Stream(tr!("The recording stopped unexpectedly"))),
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
