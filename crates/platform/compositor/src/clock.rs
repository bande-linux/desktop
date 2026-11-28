use std::collections::VecDeque;
use std::io;
use std::time::Duration;

use crate::keepalive::LONGEST_DEVICE_WAIT;
use crate::pacing::{Commit, FramePacing};
use crate::progress::waits_for_a_device;
use crate::reveal::ShownFrame;
use crate::state::Compositor;

const SAFETY_MARGIN: Duration = Duration::from_millis(1);
const FLIP_TIMEOUT: Duration = Duration::from_secs(1);
const FAILED_FRAME_RETRY: Duration = Duration::from_millis(250);
const RESTART_DISPLAY_AFTER: Duration = Duration::from_secs(3);
const GIVE_UP_AFTER: Duration = Duration::from_secs(15);
const LONGEST_COUNTED_GAP: Duration = Duration::from_secs(5);
const MEASURED_GRACE: Duration = Duration::from_secs(1);
const JANK_WINDOW: Duration = Duration::from_secs(10);
const JANK_PERCENT: u64 = 5;
const LONG_FRAME: Duration = Duration::from_millis(250);
const JANK_REPORT_GAP: Duration = Duration::from_secs(60 * 60);

const REMEMBERED_RENDERS: usize = 16;
const TYPICAL_RENDER_WEIGHT: f64 = 0.1;
const TIMING_VARIABLE: &str = "BANDE_FRAME_TIMING";
const LEARNED_TIMING: &str = "learned";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vblank {
    pub sequence: u64,
    pub time: Duration,
}

pub struct FrameClock {
    timing: Timing,
}

enum Timing {
    Measured(Box<FramePacing>),
    Classic(ClassicClock),
}

struct ClassicClock {
    origin: Duration,
    refresh: Duration,
    deadline_to_done: VecDeque<Duration>,
    typical_render: Option<Duration>,
}

impl ClassicClock {
    fn vblank_after(&self, now: Duration) -> Vblank {
        let elapsed = now.saturating_sub(self.origin);
        let sequence = (elapsed.as_nanos() / self.refresh.as_nanos()) as u64 + 1;
        self.vblank(sequence)
    }

    fn vblank(&self, sequence: u64) -> Vblank {
        let nanos = self.refresh.as_nanos() * u128::from(sequence);
        Vblank {
            sequence,
            time: self.origin + Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX)),
        }
    }

    fn within_a_refresh(&self, time: Duration) -> Duration {
        time.min(self.refresh.saturating_sub(SAFETY_MARGIN))
    }

    fn predicted_render(&self) -> Duration {
        let slowest = self.deadline_to_done.iter().copied().max();
        self.within_a_refresh(slowest.unwrap_or_default())
    }

    fn deadline(&self, vblank: Vblank) -> Duration {
        vblank
            .time
            .saturating_sub(self.predicted_render() + SAFETY_MARGIN)
    }

    fn latest_start(&self, vblank: Vblank) -> Duration {
        vblank.time.saturating_sub(
            self.typical_render
                .unwrap_or_default()
                .min(self.predicted_render()),
        )
    }

    fn frame_for(&self, now: Duration) -> Vblank {
        let first = self.vblank_after(now);
        if now <= self.deadline(first) {
            first
        } else {
            self.vblank(first.sequence + 1)
        }
    }

    fn record_render(&mut self, deadline: Duration, started: Duration, done: Duration) {
        if self.deadline_to_done.len() == REMEMBERED_RENDERS {
            self.deadline_to_done.pop_front();
        }
        self.deadline_to_done
            .push_back(done.saturating_sub(deadline));
        let render = done.saturating_sub(started);
        self.typical_render = Some(self.typical_render.map_or(render, |typical| {
            let (typical, render) = (typical.as_secs_f64(), render.as_secs_f64());
            Duration::from_secs_f64(typical + (render - typical) * TYPICAL_RENDER_WEIGHT)
        }));
    }
}

impl FrameClock {
    pub fn new(origin: Duration, refresh: Duration) -> Self {
        if std::env::var_os(TIMING_VARIABLE).is_some_and(|value| value == LEARNED_TIMING) {
            Self::measured(origin, refresh)
        } else {
            Self::classic(origin, refresh)
        }
    }

    pub fn measured(origin: Duration, refresh: Duration) -> Self {
        Self {
            timing: Timing::Measured(Box::new(FramePacing::new(origin, refresh))),
        }
    }

    fn classic(origin: Duration, refresh: Duration) -> Self {
        Self {
            timing: Timing::Classic(ClassicClock {
                origin,
                refresh,
                deadline_to_done: VecDeque::with_capacity(REMEMBERED_RENDERS),
                typical_render: None,
            }),
        }
    }

    fn measured_timing(&self) -> bool {
        matches!(self.timing, Timing::Measured(_))
    }

    fn retimed(&self, origin: Duration, refresh: Duration) -> Self {
        match &self.timing {
            Timing::Measured(pacing) => Self {
                timing: Timing::Measured(Box::new(pacing.retimed(origin, refresh))),
            },
            Timing::Classic(_) => Self::classic(origin, refresh),
        }
    }

    pub fn refresh(&self) -> Duration {
        match &self.timing {
            Timing::Measured(pacing) => pacing.nominal(),
            Timing::Classic(classic) => classic.refresh,
        }
    }

    pub fn vblank_after(&self, now: Duration) -> Vblank {
        match &self.timing {
            Timing::Measured(pacing) => {
                let (sequence, time) = pacing.slot_after(now);
                Vblank { sequence, time }
            }
            Timing::Classic(classic) => classic.vblank_after(now),
        }
    }

    pub fn deadline(&self, vblank: Vblank) -> Duration {
        match &self.timing {
            Timing::Measured(pacing) => pacing.start_for(vblank.time),
            Timing::Classic(classic) => classic.deadline(vblank),
        }
    }

    fn latest_start(&self, vblank: Vblank) -> Duration {
        match &self.timing {
            Timing::Measured(pacing) => pacing.latest_start_for(vblank.time),
            Timing::Classic(classic) => classic.latest_start(vblank),
        }
    }

    pub fn frame_for(&self, now: Duration) -> Vblank {
        match &self.timing {
            Timing::Measured(pacing) => {
                let (sequence, time) = pacing.first_startable_slot(now);
                Vblank { sequence, time }
            }
            Timing::Classic(classic) => classic.frame_for(now),
        }
    }

    fn start_after(&self, vblank: Vblank) -> Option<Duration> {
        match &self.timing {
            Timing::Measured(pacing) => Some(pacing.start_for(pacing.slot(vblank.sequence + 1))),
            Timing::Classic(_) => None,
        }
    }

    fn woke_late(&mut self, by: Duration) {
        if let Timing::Measured(pacing) = &mut self.timing {
            pacing.prediction.record_wake(by);
        }
    }

    fn record_render(&mut self, deadline: Duration, started: Duration, done: Duration, drew: bool) {
        match &mut self.timing {
            Timing::Measured(pacing) => {
                if drew {
                    pacing
                        .prediction
                        .record_render(done.saturating_sub(started));
                }
            }
            Timing::Classic(classic) => classic.record_render(deadline, started, done),
        }
    }

    fn flipped(&mut self, vblank: Vblank, commit: Option<Commit>) -> Vblank {
        match &mut self.timing {
            Timing::Measured(pacing) => {
                let (sequence, time) = pacing.flipped(vblank.time, commit);
                Vblank { sequence, time }
            }
            Timing::Classic(classic) => {
                classic.origin = vblank.time;
                vblank
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submission {
    AtVblank,
    Unchanged,
    AwaitingFlip,
    Paused,
    Retry,
}

pub trait FrameOutput {
    type Error: From<io::Error>;

    fn submit(
        &mut self,
        compositor: &mut Compositor,
        output: &str,
    ) -> Result<Submission, Self::Error>;

    fn set_color_temperature(&mut self, _kelvin: f64) {}

    fn retry_tint(&mut self) -> Option<Duration> {
        None
    }

    /// Whether displays went dark for it and have to be drawn again.
    fn switch_virtual_terminal(&mut self, _number: i32) -> bool {
        false
    }

    fn renew_failed_renderer(&mut self) -> Result<bool, Self::Error> {
        Ok(false)
    }

    fn renewal_wait(&self) -> Option<Duration> {
        None
    }

    fn refresh(&self, _output: &str) -> Option<Duration> {
        None
    }

    fn gpu_time(&self, _output: &str) -> Duration {
        Duration::ZERO
    }

    fn flip_missed(&mut self, _output: &str) {}

    fn frames_on_screen(&mut self) -> Vec<ShownFrame> {
        Vec::new()
    }

    fn restart_display(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryStep {
    Wait,
    RestartDisplay,
    GiveUp,
}

#[derive(Debug, Default)]
pub struct FrameRecovery {
    restarted: bool,
    excused: Duration,
    seen: Duration,
}

impl FrameRecovery {
    pub fn step(&mut self, stalled_for: Option<Duration>) -> RecoveryStep {
        self.step_unless(stalled_for, waits_for_a_device)
    }

    fn step_unless(
        &mut self,
        stalled_for: Option<Duration>,
        waits_for_a_device: impl FnOnce() -> bool,
    ) -> RecoveryStep {
        let Some(whole) = stalled_for else {
            *self = Self::default();
            return RecoveryStep::Wait;
        };
        let gap = whole.saturating_sub(std::mem::replace(&mut self.seen, whole));
        self.excused += gap.saturating_sub(LONGEST_COUNTED_GAP);
        let stalled_for = whole.saturating_sub(self.excused);
        let next = match self.restarted {
            true => GIVE_UP_AFTER,
            false => RESTART_DISPLAY_AFTER,
        };
        if stalled_for >= next && whole < LONGEST_DEVICE_WAIT && waits_for_a_device() {
            self.excused = whole;
            return RecoveryStep::Wait;
        }
        if stalled_for >= GIVE_UP_AFTER {
            RecoveryStep::GiveUp
        } else if stalled_for >= RESTART_DISPLAY_AFTER && !self.restarted {
            self.restarted = true;
            RecoveryStep::RestartDisplay
        } else {
            RecoveryStep::Wait
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Waiting(Vblank),
    Rendered(Vblank),
    Held,
    AwaitingFlip(Duration),
    Backoff(Duration),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Poll {
    pub wake_at: Option<Duration>,
    pub presented: Option<Vblank>,
}

#[derive(Default)]
struct Jank {
    since: Option<Duration>,
    next: Option<u64>,
    frames: u64,
    missed: u64,
    slowest_render: Duration,
    longest_gap: u64,
    reported_at: Option<Duration>,
}

struct Rendered {
    vblank: Vblank,
    started: Duration,
    done: Duration,
    refresh: Duration,
}

impl Jank {
    fn reset(&mut self, since: Option<Duration>) {
        *self = Self {
            since,
            reported_at: self.reported_at,
            ..Self::default()
        };
    }

    fn frame(&mut self, animating: bool, frame: &Rendered) -> Option<(&'static str, String)> {
        if !animating {
            self.reset(None);
            return None;
        }
        let since = *self.since.get_or_insert(frame.started);
        let render = frame.done.saturating_sub(frame.started);
        self.slowest_render = self.slowest_render.max(render);
        let late = u64::from(frame.done > frame.vblank.time);
        let skipped = self
            .next
            .map_or(0, |next| frame.vblank.sequence.saturating_sub(next));
        self.next = Some(frame.vblank.sequence + late + 1);
        self.frames += 1 + skipped + late;
        self.missed += skipped + late;
        self.longest_gap = self.longest_gap.max(1 + skipped + late);
        let long =
            frame.refresh * u32::try_from(1 + skipped + late).unwrap_or(u32::MAX) > LONG_FRAME;
        let window_over = frame.started.saturating_sub(since) >= JANK_WINDOW;
        let janky = long || (window_over && self.missed * 100 > self.frames * JANK_PERCENT);
        let due = self
            .reported_at
            .is_none_or(|at| frame.started.saturating_sub(at) >= JANK_REPORT_GAP);
        let report = (janky && due).then(|| {
            let cause = if self.slowest_render > frame.refresh {
                "compositor-render"
            } else {
                "compositor-schedule"
            };
            let detail = format!(
                r#"{{"frames":{},"missed_frames":{},"slowest_render_ms":{},"longest_frame_ms":{},"refresh_ms":{:.2}}}"#,
                self.frames,
                self.missed,
                self.slowest_render.as_millis(),
                (frame.refresh * u32::try_from(self.longest_gap).unwrap_or(u32::MAX)).as_millis(),
                frame.refresh.as_secs_f64() * 1000.0,
            );
            (cause, detail)
        });
        if report.is_some() {
            self.reported_at = Some(frame.started);
        }
        if janky || window_over {
            self.reset(Some(frame.started));
        }
        report
    }
}

pub struct FrameScheduler {
    clock: FrameClock,
    phase: Phase,
    wanted: bool,
    output: Option<String>,
    stalled_since: Option<Duration>,
    asleep_until: Option<Duration>,
    committed: Option<Commit>,
    waiting_since: Option<Duration>,
    jank: Jank,
}

impl FrameScheduler {
    pub fn new(clock: FrameClock) -> Self {
        Self {
            clock,
            phase: Phase::Idle,
            wanted: false,
            output: None,
            stalled_since: None,
            asleep_until: None,
            committed: None,
            waiting_since: None,
            jank: Jank::default(),
        }
    }

    pub fn for_output(clock: FrameClock, output: &str) -> Self {
        Self {
            output: Some(output.to_owned()),
            ..Self::new(clock)
        }
    }

    pub fn output(&self) -> Option<&str> {
        self.output.as_deref()
    }

    pub fn clock(&self) -> &FrameClock {
        &self.clock
    }

    pub fn stalled_since(&self) -> Option<Duration> {
        self.stalled_since
    }

    /// Whether frames have failed for longer than one that only raced with losing the display.
    pub fn keeps_failing(&self, now: Duration) -> bool {
        self.stalled_since
            .is_some_and(|since| now.saturating_sub(since) >= FAILED_FRAME_RETRY)
    }

    /// When to try again after [`Self::poll`] failed.
    pub fn retry_at(&self, now: Duration) -> Duration {
        match self.phase {
            Phase::Backoff(until) => until,
            _ => now + FAILED_FRAME_RETRY,
        }
    }

    pub fn poll<O: FrameOutput>(
        &mut self,
        clock: impl Fn() -> Duration,
        compositor: &mut Compositor,
        output: &mut O,
    ) -> Result<Poll, O::Error> {
        let mut poll = self.poll_frames(&clock, compositor, output)?;
        let name = self
            .output
            .clone()
            .unwrap_or_else(|| compositor.main_output());
        let callbacks = compositor.send_due_callbacks_on(&name, clock())?;
        poll.wake_at = poll.wake_at.into_iter().chain(callbacks).min();
        Ok(poll)
    }

    fn poll_frames<O: FrameOutput>(
        &mut self,
        clock: impl Fn() -> Duration,
        compositor: &mut Compositor,
        output: &mut O,
    ) -> Result<Poll, O::Error> {
        let mut now = clock();
        let name = self
            .output
            .clone()
            .unwrap_or_else(|| compositor.main_output());
        self.wanted |= compositor.take_redraw_on(&name);
        let mut presented = None;
        loop {
            match self.phase {
                Phase::Idle if !self.wanted => {
                    return Ok(Poll {
                        wake_at: None,
                        presented,
                    });
                }
                Phase::Idle => {
                    self.waiting_since.get_or_insert(now);
                    self.phase = Phase::Waiting(self.clock.frame_for(now));
                }
                Phase::Waiting(_) if self.starved(now) => {
                    tracing::warn!(
                        "no frame for {name} could start on measured timing; using classic timing"
                    );
                    self.clock = FrameClock::classic(now, self.clock.refresh());
                    self.phase = Phase::Waiting(self.clock.frame_for(now));
                }
                Phase::Waiting(vblank) if now > self.clock.latest_start(vblank) => {
                    if let Some(planned) = self.asleep_until.take() {
                        self.clock.woke_late(now.saturating_sub(planned));
                    }
                    self.phase = Phase::Waiting(self.clock.frame_for(now));
                }
                Phase::Waiting(vblank) if now < self.clock.deadline(vblank) => {
                    let wake_at = self.wake_for(vblank);
                    self.asleep_until = Some(wake_at);
                    return Ok(Poll {
                        wake_at: Some(wake_at),
                        presented,
                    });
                }
                Phase::Waiting(vblank) => {
                    let started = now;
                    self.waiting_since = None;
                    if let Some(planned) = self.asleep_until.take() {
                        self.clock.woke_late(started.saturating_sub(planned));
                    }
                    compositor.take_redraw_on(&name);
                    self.wanted = false;
                    compositor.animate_on(&name, vblank.time);
                    compositor.release_timed_commits_on(&name, vblank.time);
                    compositor.latch_on(&name);
                    let deadline = self.clock.deadline(vblank);
                    let submission = output.submit(compositor, &name).inspect_err(|_| {
                        compositor.release_wake_keys();
                        self.wanted = true;
                        self.stalled_since.get_or_insert(started);
                        self.phase = Phase::Backoff(started + FAILED_FRAME_RETRY);
                    })?;
                    now = clock();
                    let done = match submission {
                        Submission::Unchanged | Submission::Retry => now,
                        _ => now + output.gpu_time(&name),
                    };
                    let rendered = Rendered {
                        vblank,
                        started,
                        done,
                        refresh: self.clock.refresh(),
                    };
                    if let Some((cause, detail)) =
                        self.jank.frame(compositor.is_animating(), &rendered)
                    {
                        bande_log::fault::report_with("jank", cause, &detail);
                    }
                    self.clock.record_render(
                        deadline,
                        started,
                        done,
                        !matches!(submission, Submission::Unchanged | Submission::Retry),
                    );
                    self.committed = (submission == Submission::AwaitingFlip).then_some(Commit {
                        sequence: vblank.sequence,
                        at: now,
                    });
                    if matches!(submission, Submission::AwaitingFlip | Submission::AtVblank)
                        && let Some(next_start) = self.clock.start_after(vblank)
                    {
                        compositor.release_callbacks_on(&name, now, next_start);
                    }
                    if let Some(refresh) = output.refresh(&name)
                        && refresh != self.clock.refresh()
                    {
                        self.clock = self.clock.retimed(now, refresh);
                    }
                    let next_vblank = if now <= vblank.time {
                        vblank
                    } else {
                        self.clock.vblank_after(now)
                    };
                    self.phase = match submission {
                        Submission::AwaitingFlip => Phase::AwaitingFlip(now),
                        Submission::Paused => {
                            if compositor.output_powered(&name) {
                                compositor.release_wake_keys();
                            }
                            self.stalled_since = None;
                            Phase::Held
                        }
                        Submission::AtVblank => {
                            self.stalled_since = None;
                            Phase::Rendered(next_vblank)
                        }
                        Submission::Unchanged => Phase::Rendered(next_vblank),
                        Submission::Retry => {
                            self.wanted = true;
                            self.stalled_since.get_or_insert(started);
                            Phase::Rendered(next_vblank)
                        }
                    };
                }
                Phase::Held => {
                    return Ok(Poll {
                        wake_at: None,
                        presented,
                    });
                }
                Phase::AwaitingFlip(since) if now < since + FLIP_TIMEOUT => {
                    return Ok(Poll {
                        wake_at: Some(since + FLIP_TIMEOUT),
                        presented,
                    });
                }
                Phase::AwaitingFlip(since) => {
                    tracing::warn!("page flip on {name} timed out");
                    self.stalled_since.get_or_insert(since);
                    output.flip_missed(&name);
                    self.phase = Phase::Idle;
                    self.wanted = true;
                }
                Phase::Backoff(until) if now < until => {
                    return Ok(Poll {
                        wake_at: Some(until),
                        presented,
                    });
                }
                Phase::Backoff(_) => self.phase = Phase::Idle,
                Phase::Rendered(vblank) if now < vblank.time => {
                    return Ok(Poll {
                        wake_at: Some(vblank.time),
                        presented,
                    });
                }
                Phase::Rendered(vblank) => {
                    compositor.present_on(&name, vblank, false)?;
                    presented = Some(vblank);
                    self.wanted |= compositor.take_redraw_on(&name);
                    self.phase = Phase::Idle;
                }
            }
        }
    }

    fn wake_for(&self, vblank: Vblank) -> Duration {
        let deadline = self.clock.deadline(vblank);
        match self.waiting_since {
            Some(since) if self.clock.measured_timing() => deadline.min(since + MEASURED_GRACE),
            _ => deadline,
        }
    }

    fn starved(&self, now: Duration) -> bool {
        self.clock.measured_timing()
            && self
                .waiting_since
                .is_some_and(|since| now.saturating_sub(since) >= MEASURED_GRACE)
    }

    pub fn resume(&mut self) {
        self.phase = Phase::Idle;
        self.wanted = true;
        self.stalled_since = None;
        self.waiting_since = None;
    }

    pub fn restart(&mut self) {
        self.phase = Phase::Idle;
        self.wanted = true;
        self.waiting_since = None;
    }

    pub fn flipped(&mut self, vblank: Vblank, compositor: &mut Compositor) -> io::Result<()> {
        let name = self
            .output
            .clone()
            .unwrap_or_else(|| compositor.main_output());
        let vblank = self.clock.flipped(vblank, self.committed.take());
        compositor.present_on(&name, vblank, true)?;
        self.phase = Phase::Idle;
        self.stalled_since = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_format::{Buffers, Failure, OutputFormat, Shape, Sink, Wanted};

    struct Counted(u32);

    impl FrameOutput for Counted {
        type Error = io::Error;

        fn submit(&mut self, _: &mut Compositor, _: &str) -> io::Result<Submission> {
            self.0 += 1;
            Ok(Submission::AwaitingFlip)
        }
    }

    fn frames_after_late_wakes(clock: FrameClock, late: Duration) -> io::Result<u32> {
        let mut compositor = Compositor::new(smithay::utils::Size::from((640, 480)))?;
        let mut scheduler = FrameScheduler::new(clock);
        let mut output = Counted(0);
        let mut now = Duration::from_secs(1);
        for _ in 0..8 {
            let poll = scheduler.poll(|| now, &mut compositor, &mut output)?;
            if output.0 > 0 {
                break;
            }
            let Some(wake_at) = poll.wake_at else { break };
            now = wake_at.max(now) + late;
        }
        Ok(output.0)
    }

    #[test]
    fn the_first_frame_is_drawn_although_timers_wake_late() -> io::Result<()> {
        let refresh = Duration::from_secs_f64(1.0 / 74.99);
        for late in [Duration::from_micros(30), Duration::from_micros(900)] {
            for clock in [
                FrameClock::measured(Duration::from_secs(1), refresh),
                FrameClock::classic(Duration::from_secs(1), refresh),
            ] {
                assert_eq!(frames_after_late_wakes(clock, late)?, 1, "{late:?}");
            }
        }
        Ok(())
    }

    struct Failing {
        formats: OutputFormat<u8>,
        shape: Shape,
        converting: bool,
        failures: Vec<Failure>,
        shown: Vec<Shape>,
    }

    const MODE: (u8, u32) = (144, 575_030);
    const DEEP: Wanted = Wanted {
        deep: true,
        hdr: false,
    };

    impl FrameOutput for Failing {
        type Error = io::Error;

        fn submit(&mut self, _: &mut Compositor, _: &str) -> io::Result<Submission> {
            if self.formats.needs_choice(MODE.0, DEEP) {
                self.shape = self.formats.candidates(MODE, DEEP)[0];
                self.formats.chosen(MODE.0, DEEP);
            }
            let Some(failure) = self.failures.pop() else {
                self.shown.push(self.shape);
                return Ok(Submission::AwaitingFlip);
            };
            let step = self
                .formats
                .after(failure, (MODE.0, self.shape), self.converting);
            self.converting = false;
            step.submission()
                .ok_or_else(|| io::Error::other("nothing left to try"))
        }
    }

    #[test]
    fn a_display_that_changes_its_buffers_draws_again_without_anything_else_happening()
    -> io::Result<()> {
        let refresh = Duration::from_secs_f64(1.0 / 60.0);
        let plain = |buffers| Shape::plain(buffers)[0];
        let deep =
            OutputFormat::<u8>::new(Sink::of_depth(10), Buffers::Tiled).candidates(MODE, DEEP)[0];
        for (start, converting, failure, wanted) in [
            (deep, true, Failure::Buffers, deep),
            (deep, false, Failure::Refused, plain(Buffers::Tiled)),
            (
                plain(Buffers::Tiled),
                false,
                Failure::Buffers,
                plain(Buffers::Linear),
            ),
            (
                plain(Buffers::Linear),
                false,
                Failure::Buffers,
                plain(Buffers::Dumb),
            ),
        ] {
            let mut formats = OutputFormat::new(Sink::of_depth(10), Buffers::Tiled);
            while formats.candidates(MODE, DEEP)[0] != start {
                let shape = formats.candidates(MODE, DEEP)[0];
                formats.after(Failure::Buffers, (MODE.0, shape), false);
            }
            let mut output = Failing {
                formats,
                shape: start,
                converting,
                failures: match failure {
                    Failure::Refused => vec![failure; 2],
                    _ => vec![failure],
                },
                shown: Vec::new(),
            };
            let mut compositor = Compositor::new(smithay::utils::Size::from((640, 480)))?;
            let mut now = Duration::from_secs(1);
            let mut scheduler = FrameScheduler::new(FrameClock::measured(now, refresh));
            for _ in 0..16 {
                let poll = scheduler.poll(|| now, &mut compositor, &mut output)?;
                if !output.shown.is_empty() {
                    break;
                }
                assert!(
                    scheduler.stalled_since().is_some() || !output.failures.is_empty(),
                    "a display without a picture is not counted as stalled"
                );
                let Some(wake_at) = poll.wake_at else { break };
                now = wake_at.max(now);
            }
            assert_eq!(output.shown, [wanted], "after {start}");
        }
        Ok(())
    }

    #[test]
    fn unusable_flip_times_fall_back_to_classic_timing() -> io::Result<()> {
        let refresh = Duration::from_secs_f64(1.0 / 60.0);
        let mut clock = FrameClock::measured(Duration::from_secs(1), refresh);
        clock.flipped(
            Vblank {
                sequence: 0,
                time: Duration::from_secs(3600),
            },
            None,
        );
        assert_eq!(
            frames_after_late_wakes(clock, Duration::from_micros(30))?,
            1
        );
        Ok(())
    }

    #[test]
    fn renders_longer_than_a_refresh_aim_at_a_slot_they_can_still_start_for() {
        let refresh = Duration::from_secs_f64(1.0 / 74.99);
        for render in [5, 14, 30, 60] {
            let mut clock = FrameClock::measured(Duration::from_secs(1), refresh);
            clock.flipped(
                Vblank {
                    sequence: 0,
                    time: Duration::from_secs(1),
                },
                None,
            );
            clock.record_render(
                Duration::ZERO,
                Duration::ZERO,
                Duration::from_millis(render),
                true,
            );
            let now = Duration::from_millis(1_005);
            let frame = clock.frame_for(now);
            assert!(clock.latest_start(frame) >= now, "{render} ms");
            assert!(frame.time < now + refresh * 2 + Duration::from_millis(render));
        }
    }

    struct Refusing;

    impl FrameOutput for Refusing {
        type Error = io::Error;

        fn submit(&mut self, _: &mut Compositor, _: &str) -> io::Result<Submission> {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    #[test]
    fn a_failed_frame_waits_before_it_is_tried_again() -> io::Result<()> {
        let mut compositor = Compositor::new(smithay::utils::Size::from((640, 480)))?;
        let refresh = Duration::from_secs_f64(1.0 / 60.0);
        let mut scheduler =
            FrameScheduler::new(FrameClock::classic(Duration::from_secs(1), refresh));
        let mut now = Duration::from_secs(1);
        let mut failed_at = Vec::new();
        while failed_at.len() < 2 && now < Duration::from_secs(3) {
            now = match scheduler.poll(|| now, &mut compositor, &mut Refusing) {
                Ok(poll) => poll.wake_at.map_or(now + refresh, |wake| wake.max(now)),
                Err(_) => {
                    failed_at.push(now);
                    assert_eq!(scheduler.keeps_failing(now), failed_at.len() > 1);
                    scheduler.retry_at(now)
                }
            };
        }
        assert_eq!(failed_at.len(), 2);
        assert!(failed_at[1] - failed_at[0] >= FAILED_FRAME_RETRY);
        Ok(())
    }

    #[test]
    fn a_busy_disk_puts_off_giving_up_on_the_display_but_not_for_ever() {
        let mut recovery = FrameRecovery::default();
        let after = |seconds| Some(Duration::from_secs(seconds));
        for second in 0..150 {
            let expected = match second {
                120 => RecoveryStep::RestartDisplay,
                132.. => RecoveryStep::GiveUp,
                _ => RecoveryStep::Wait,
            };
            assert_eq!(
                recovery.step_unless(after(second), || true),
                expected,
                "at {second} s"
            );
            if expected == RecoveryStep::GiveUp {
                break;
            }
        }
        assert_eq!(recovery.step_unless(None, || true), RecoveryStep::Wait);
        for second in 0..=15 {
            let expected = match second {
                3 => RecoveryStep::RestartDisplay,
                15 => RecoveryStep::GiveUp,
                _ => RecoveryStep::Wait,
            };
            assert_eq!(
                recovery.step_unless(after(second), || false),
                expected,
                "at {second} s"
            );
        }
    }

    #[test]
    fn a_kept_event_loop_tries_the_display_again_before_giving_up() {
        let mut recovery = FrameRecovery::default();
        let mut step = |seconds| recovery.step_unless(Some(Duration::from_secs(seconds)), || false);
        assert_eq!(step(40), RecoveryStep::RestartDisplay);
        assert_eq!(step(80), RecoveryStep::Wait);
        assert_eq!(step(84), RecoveryStep::Wait);
        assert_eq!(step(85), RecoveryStep::GiveUp);
    }
}
