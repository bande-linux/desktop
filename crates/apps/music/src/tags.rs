use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use bande_media::Channel;
use gstreamer as gst;
use gstreamer::MessageView;
use gstreamer::prelude::*;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::net::{RecvFlags, SendFlags};
use serde::{Deserialize, Serialize};

pub const READER_FLAG: &str = "--read-tags";
const PATIENCE: Duration = Duration::from_secs(15);
const PREROLL: Duration = Duration::from_secs(10);
const TEXT_LIMIT: usize = 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tags {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub length_ms: Option<u64>,
}

fn clipped(text: Option<&str>) -> Option<String> {
    let text = text?.trim();
    let text: String = text[..text.floor_char_boundary(TEXT_LIMIT)]
        .chars()
        .filter(|character| !character.is_control())
        .collect();
    (!text.is_empty()).then_some(text)
}

fn fill<T>(slot: &mut Option<T>, value: Option<T>) {
    if slot.is_none() {
        *slot = value;
    }
}

impl Tags {
    fn add(&mut self, list: &gst::TagList) {
        fill(
            &mut self.title,
            clipped(list.get::<gst::tags::Title>().as_ref().map(|tag| tag.get())),
        );
        fill(
            &mut self.artist,
            clipped(
                list.get::<gst::tags::Artist>()
                    .as_ref()
                    .map(|tag| tag.get()),
            ),
        );
        fill(
            &mut self.album,
            clipped(list.get::<gst::tags::Album>().as_ref().map(|tag| tag.get())),
        );
        fill(
            &mut self.album_artist,
            clipped(
                list.get::<gst::tags::AlbumArtist>()
                    .as_ref()
                    .map(|tag| tag.get()),
            ),
        );
        fill(
            &mut self.genre,
            clipped(list.get::<gst::tags::Genre>().as_ref().map(|tag| tag.get())),
        );
        fill(
            &mut self.track,
            list.get::<gst::tags::TrackNumber>().map(|tag| tag.get()),
        );
        fill(
            &mut self.disc,
            list.get::<gst::tags::AlbumVolumeNumber>()
                .map(|tag| tag.get()),
        );
    }
}

fn preroll(pipeline: &gst::Pipeline) -> Option<Tags> {
    pipeline.set_state(gst::State::Paused).ok()?;
    let bus = pipeline.bus()?;
    let mut tags = Tags::default();
    let until = Instant::now() + PREROLL;
    let wanted = [
        gst::MessageType::Tag,
        gst::MessageType::AsyncDone,
        gst::MessageType::Error,
    ];
    loop {
        let left = until.checked_duration_since(Instant::now())?;
        let wait = gst::ClockTime::from_nseconds(u64::try_from(left.as_nanos()).ok()?);
        let message = bus.timed_pop_filtered(wait, &wanted)?;
        match message.view() {
            MessageView::Tag(tag) => tags.add(&tag.tags()),
            MessageView::AsyncDone(_) => break,
            MessageView::Error(_) => return None,
            _ => {}
        }
    }
    while let Some(message) = bus.pop_filtered(&[gst::MessageType::Tag]) {
        if let MessageView::Tag(tag) = message.view() {
            tags.add(&tag.tags());
        }
    }
    tags.length_ms = pipeline
        .query_duration::<gst::ClockTime>()
        .map(gst::ClockTime::mseconds);
    Some(tags)
}

fn read(file: &OwnedFd) -> Option<Tags> {
    let source = gst::ElementFactory::make("fdsrc")
        .property("fd", file.as_raw_fd())
        .build()
        .ok()?;
    let decoder = gst::ElementFactory::make("decodebin").build().ok()?;
    let pipeline = gst::Pipeline::new();
    pipeline.add_many([&source, &decoder]).ok()?;
    source.link(&decoder).ok()?;
    let weak = pipeline.downgrade();
    decoder.connect_pad_added(move |_, pad| {
        let Some(pipeline) = weak.upgrade() else {
            return;
        };
        let Ok(sink) = gst::ElementFactory::make("fakesink")
            .property("sync", false)
            .build()
        else {
            return;
        };
        if pipeline.add(&sink).is_ok()
            && sink.sync_state_with_parent().is_ok()
            && let Some(input) = sink.static_pad("sink")
            && let Err(error) = pad.link(&input)
        {
            tracing::debug!("cannot take a stream: {error}");
        }
    });
    let tags = preroll(&pipeline);
    let _ = pipeline.set_state(gst::State::Null);
    tags
}

/// Serves `READER_FLAG`: reads the tags of each file sent on standard input, in this confined
/// process, and answers with them.
pub fn serve() -> ExitCode {
    bande_content::confine();
    if gst::init().is_err() {
        return ExitCode::FAILURE;
    }
    let Ok(socket) = io::stdin().as_fd().try_clone_to_owned() else {
        return ExitCode::FAILURE;
    };
    let channel = Channel::from_fd(socket);
    loop {
        match channel.receive::<u64>(RecvFlags::empty()) {
            Ok(Some((asked, files))) => {
                let tags = files.first().and_then(read);
                drop(files);
                if channel
                    .send(&(asked, tags), &[], SendFlags::empty())
                    .is_err()
                {
                    return ExitCode::FAILURE;
                }
            }
            Ok(None) => return ExitCode::SUCCESS,
            Err(_) => return ExitCode::FAILURE,
        }
    }
}

/// Reads tags in a confined process of its own, started when first needed and again after one
/// that failed.
#[derive(Default)]
pub struct Reader {
    worker: Option<(Child, Channel)>,
    asked: u64,
}

impl Reader {
    pub fn read(&mut self, file: File) -> Option<Tags> {
        match self.ask(file) {
            Ok(tags) => tags,
            Err(error) => {
                tracing::debug!("the tag reader gave up on a file: {error}");
                self.stop();
                None
            }
        }
    }

    fn ask(&mut self, file: File) -> io::Result<Option<Tags>> {
        self.asked += 1;
        let asked = self.asked;
        if self.worker.is_none() {
            let (ours, theirs) = Channel::pair()?;
            let child = Command::new(bande_content::worker_program())
                .arg(READER_FLAG)
                .stdin(Stdio::from(theirs.into_fd()))
                .stdout(Stdio::null())
                .spawn()?;
            self.worker = Some((child, ours));
        }
        let Some((_, channel)) = &self.worker else {
            return Err(io::ErrorKind::NotConnected.into());
        };
        channel.send(&asked, &[file.as_fd()], SendFlags::empty())?;
        drop(file);
        let until = Instant::now() + PATIENCE;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let timeout = Timespec::try_from(left).map_err(io::Error::other)?;
            let mut ready = [PollFd::new(channel, PollFlags::IN)];
            if poll(&mut ready, Some(&timeout))? == 0 {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match channel.receive::<(u64, Option<Tags>)>(RecvFlags::empty())? {
                Some(((answered, tags), _)) if answered == asked => return Ok(tags),
                Some(_) => {}
                None => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
    }

    fn stop(&mut self) {
        if let Some((mut child, channel)) = self.worker.take() {
            drop(channel);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}
