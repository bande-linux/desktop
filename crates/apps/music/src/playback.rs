use std::io;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bande_media::{Command, Event, MediaInfo, Opening, Playback, Player};
use bande_media_mpris::{NowPlaying, Remote};

use crate::library::Library;

/// One song in the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Queued {
    pub token: String,
    pub path: PathBuf,
}

pub fn queued(library: &Library, indices: &[usize]) -> Vec<Queued> {
    indices
        .iter()
        .filter_map(|index| library.tracks.get(*index))
        .map(|track| Queued {
            token: track.token.clone(),
            path: track.path.clone(),
        })
        .collect()
}

/// The queue and the media engine that plays it, without a window.
#[derive(Default)]
pub struct Playing {
    player: Option<Player>,
    queue: Vec<Queued>,
    at: usize,
    playback: Option<Playback>,
    info: MediaInfo,
    position_ms: u64,
    position_at: Option<Instant>,
    configured: bool,
    waiting: Option<Opening>,
    play_when_ready: bool,
}

impl Playing {
    pub fn queue(&self) -> &[Queued] {
        &self.queue
    }

    pub fn at(&self) -> usize {
        self.at
    }

    pub fn current(&self) -> Option<&Queued> {
        self.queue.get(self.at)
    }

    pub fn is_playing(&self) -> bool {
        self.playback == Some(Playback::Playing)
    }

    pub fn is_playing_or_starting(&self) -> bool {
        self.is_playing() || (self.play_when_ready && self.player.is_some())
    }

    pub fn fd(&self) -> Option<BorrowedFd<'_>> {
        self.player.as_ref().map(Player::fd)
    }

    /// Plays `queue` from `at`, or only loads it when `play` is false.
    pub fn set_queue(&mut self, queue: Vec<Queued>, at: usize, play: bool) {
        self.queue = queue;
        self.at = at.min(self.queue.len().saturating_sub(1));
        match self.queue.is_empty() {
            true => self.stop(),
            false => self.load(play),
        }
    }

    pub fn append(&mut self, more: Vec<Queued>) {
        let was_empty = self.queue.is_empty();
        self.queue.extend(more);
        if was_empty && !self.queue.is_empty() {
            self.at = 0;
            self.load(false);
        }
    }

    fn stop(&mut self) {
        self.player = None;
        self.playback = None;
        self.info = MediaInfo::default();
        self.position_ms = 0;
        self.position_at = None;
        self.configured = false;
        self.waiting = None;
    }

    fn send(&self, command: Command) {
        if let Some(player) = &self.player {
            player.send(command);
        }
    }

    fn load(&mut self, play: bool) {
        let Some(path) = self.current().map(|queued| queued.path.clone()) else {
            return;
        };
        if self.player.is_none() {
            match Player::spawn() {
                Ok(player) => self.player = Some(player),
                Err(error) => return tracing::warn!("cannot start the media engine: {error}"),
            }
            self.configured = false;
        }
        self.info = MediaInfo::default();
        self.playback = Some(Playback::Opening);
        self.position_ms = 0;
        self.position_at = Some(Instant::now());
        self.play_when_ready = play;
        let opening = Opening {
            path,
            ..Opening::default()
        };
        match self.configured {
            true => self.send(Command::Open(opening)),
            false => self.waiting = Some(opening),
        }
    }

    pub fn play(&mut self) {
        match self.player {
            Some(_) if self.playback == Some(Playback::Ended) => self.load(true),
            Some(_) => self.send(Command::Play),
            None => self.load(true),
        }
    }

    pub fn pause(&mut self) {
        self.play_when_ready = false;
        self.position_ms = self.position().as_millis() as u64;
        self.position_at = Some(Instant::now());
        self.send(Command::Pause);
    }

    pub fn toggle(&mut self) {
        match self.is_playing() {
            true => self.pause(),
            false => self.play(),
        }
    }

    pub fn go(&mut self, forward: bool) {
        if self.queue.is_empty() {
            return;
        }
        let last = self.queue.len() - 1;
        self.at = match (forward, self.at) {
            (true, at) if at >= last => 0,
            (true, at) => at + 1,
            (false, 0) => last,
            (false, at) => at - 1,
        };
        let play = self.is_playing() || self.play_when_ready;
        self.load(play);
    }

    pub fn seek(&mut self, position: Duration) {
        self.position_ms = position.as_millis() as u64;
        self.position_at = Some(Instant::now());
        self.send(Command::Seek {
            position_ms: self.position_ms,
            exact: true,
        });
    }

    pub fn position(&self) -> Duration {
        let reported = Duration::from_millis(self.position_ms);
        let position = match (self.is_playing(), self.position_at) {
            (true, Some(at)) => reported + at.elapsed(),
            _ => reported,
        };
        match self.info.duration_ms {
            Some(length) => position.min(Duration::from_millis(length)),
            None => position,
        }
    }

    pub fn remote(&mut self, remote: Remote) {
        match remote {
            Remote::Toggle => self.toggle(),
            Remote::Play => self.play(),
            Remote::Pause => self.pause(),
            Remote::Next => self.go(true),
            Remote::Previous => self.go(false),
            Remote::Seek(offset) => {
                let now = self.position().as_micros() as i64;
                let wanted = now.saturating_add(offset).max(0) as u64;
                self.seek(Duration::from_micros(wanted));
            }
            Remote::SetPosition(position) => {
                self.seek(Duration::from_micros(position.max(0) as u64));
            }
            Remote::Raise | Remote::Quit => {}
        }
    }

    /// Takes what the engine said; whether anything shown changed.
    pub fn ready(&mut self) -> bool {
        let mut changed = false;
        loop {
            let Some(player) = &self.player else {
                return changed;
            };
            match player.receive() {
                Ok(Some((event, _))) => changed |= self.apply(event),
                Ok(None) => return changed,
                Err(error) => {
                    self.failed(&error);
                    return true;
                }
            }
        }
    }

    fn failed(&mut self, error: &io::Error) {
        tracing::warn!("the media engine stopped: {error}");
        self.player = None;
        self.playback = Some(Playback::Paused);
        self.configured = false;
        self.play_when_ready = false;
    }

    fn apply(&mut self, event: Event) -> bool {
        match event {
            Event::Ready => {
                self.send(Command::Configure { nv12_dmabuf: false });
                self.configured = true;
                if let Some(opening) = self.waiting.take() {
                    self.send(Command::Open(opening));
                }
                false
            }
            Event::Info(info) => {
                self.info = *info;
                true
            }
            Event::State(playback) => self.state(playback),
            Event::Position(position) => {
                self.position_ms = position;
                self.position_at = Some(Instant::now());
                false
            }
            Event::Failed { kind, detail } => {
                tracing::warn!("cannot play: {detail} ({kind:?})");
                let last = self.at + 1 >= self.queue.len();
                match last {
                    true => {
                        self.playback = Some(Playback::Ended);
                        self.play_when_ready = false;
                    }
                    false => self.go(true),
                }
                true
            }
            Event::Buffer(_)
            | Event::Frame(_)
            | Event::Forget(_)
            | Event::Subtitle { .. }
            | Event::Art { .. } => false,
        }
    }

    fn state(&mut self, playback: Playback) -> bool {
        let opened = self.playback == Some(Playback::Opening) && playback == Playback::Paused;
        let changed = self.playback != Some(playback);
        self.playback = Some(playback);
        self.position_at = Some(Instant::now());
        if opened && self.play_when_ready {
            self.send(Command::Play);
        }
        if playback == Playback::Playing {
            self.play_when_ready = false;
            self.send(Command::QueryPosition);
        }
        if playback == Playback::Ended {
            match self.at + 1 < self.queue.len() {
                true => {
                    self.at += 1;
                    self.load(true);
                }
                false => {
                    self.play_when_ready = false;
                    self.position_ms = self.info.duration_ms.unwrap_or(self.position_ms);
                }
            }
        }
        changed
    }

    pub fn now_playing(&self, library: &Library) -> NowPlaying {
        let track = self
            .current()
            .and_then(|queued| library.track(&queued.token))
            .and_then(|index| library.tracks.get(index));
        NowPlaying {
            playback: self.playback,
            title: track
                .map(|track| track.title())
                .or_else(|| self.info.title.clone()),
            artist: track
                .and_then(|track| track.tags.artist.clone())
                .or_else(|| self.info.artist.clone()),
            album: track
                .and_then(|track| track.tags.album.clone())
                .or_else(|| self.info.album.clone()),
            path: self.current().map(|queued| queued.path.clone()),
            duration_ms: self.info.duration_ms,
            position: self.position(),
            rate: 1.0,
            volume: 1.0,
            seekable: self.info.seekable,
            has_queue: self.queue.len() > 1,
        }
    }
}
