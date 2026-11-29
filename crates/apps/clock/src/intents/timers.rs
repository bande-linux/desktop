use std::time::Duration;

use bande_clock::model::{self, DEFAULT_SOUND, TimerState, boot_now, new_id};
use bande_clock::notice::Subject;
use bande_clock::ui::length_name;
use bande_intents::{
    Describe, Done, Effect, Find, Found, Intent, Job, Limits, Name, Perform, Plan, Ref, Refusal,
    Row, RowKind, Thing, Undo, Wanted, Words,
};
use bande_l10n::{text, tr};
use jiff::{Span, Unit};

use super::{
    Clocks, LABEL, Labelled, State, changed, effect, gone, id, known, may_add, plan, reference,
    span,
};

const LONGEST: i64 = 24 * 3600 - 1;
const STATE: &str = "state";

/// A timer of Clock.
#[derive(Thing)]
#[thing(id = "clock.timer", title = text!("Timer"))]
pub struct Timer {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub length: Option<Span>,
    #[thing(find)]
    pub left: Option<Span>,
    #[thing(find)]
    pub state: Option<Going>,
    #[thing(find)]
    pub label: Option<Labelled>,
    pub foreign: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Going {
    Running,
    Paused,
    Done,
}

/// Find the timers.
#[derive(Intent)]
#[intent(id = "clock.find_timer", title = text!("Find Timers"), effects = [Read, ReadForeign])]
pub struct FindTimers {}

/// Start a new timer.
#[derive(Intent)]
#[intent(
    id = "clock.start_timer",
    title = text!("Start Timer"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("timer {length}"))]
)]
pub struct StartTimer {
    /// Less than a day.
    pub length: Span,
    pub label: Option<Labelled>,
}

/// Pause a running timer.
#[derive(Intent)]
#[intent(
    id = "clock.pause_timer",
    title = text!("Pause Timer"),
    effects = [Change, Disrupt],
    undo
)]
pub struct PauseTimer {
    pub timer: Ref<Timer>,
}

/// Go on with a paused timer, or start one again that is done.
#[derive(Intent)]
#[intent(
    id = "clock.resume_timer",
    title = text!("Resume Timer"),
    effects = [Change, Disrupt],
    undo
)]
pub struct ResumeTimer {
    pub timer: Ref<Timer>,
}

/// Stop a timer, and its sound when it is done.
#[derive(Intent)]
#[intent(
    id = "clock.stop_timer",
    title = text!("Stop Timer"),
    effects = [Change, Disrupt],
    undo
)]
pub struct StopTimer {
    pub timer: Ref<Timer>,
}

#[derive(Intent)]
#[intent(id = "clock.put_back_timer", title = text!("Resume Timer"), effects = [Change, Disrupt])]
pub struct PutBackTimer {
    pub timer: Ref<Timer>,
    pub left: i64,
    pub running: bool,
}

fn going(timer: &model::Timer) -> Going {
    match timer.state {
        TimerState::Idle => Going::Done,
        TimerState::Running { .. } => Going::Running,
        TimerState::Paused { .. } => Going::Paused,
    }
}

fn find<'a>(state: &'a State, timer: &Ref<Timer>) -> Result<&'a model::Timer, Refusal> {
    state.clock.timer(id(timer)?).ok_or_else(gone)
}

fn thing(timer: &model::Timer) -> Timer {
    Timer {
        reference: reference(timer.id),
        title: Name::new(&length_name(timer.length)),
        length: Some(span(timer.length)),
        left: Some(span(timer.left(boot_now()))),
        state: Some(going(timer)),
        label: Some(Labelled::clipped(&timer.label)),
        foreign: match timer.agent.is_some() && !timer.label.is_empty() {
            true => vec![LABEL],
            false => Vec::new(),
        },
    }
}

pub fn look(state: &State, timer: &Ref<Timer>) -> Result<String, Refusal> {
    Ok(match find(state, timer)?.state {
        TimerState::Idle => Going::Done.word().to_owned(),
        TimerState::Running { .. } => Going::Running.word().to_owned(),
        TimerState::Paused { left } => format!("{} {}", Going::Paused.word(), left.as_millis()),
    })
}

pub fn is_left(state: &State, undo: &Undo) -> bool {
    let is = |timer: &Ref<Timer>, as_left: &[Going]| {
        find(state, timer).is_ok_and(|timer| as_left.contains(&going(timer)))
    };
    if let Some(undo) = undo.arguments::<StopTimer>() {
        return is(&undo.timer, &[Going::Running, Going::Paused]);
    }
    if let Some(undo) = undo.arguments::<ResumeTimer>() {
        return is(&undo.timer, &[Going::Paused]);
    }
    if let Some(undo) = undo.arguments::<PauseTimer>() {
        return is(&undo.timer, &[Going::Running]);
    }
    undo.arguments::<PutBackTimer>()
        .is_some_and(|undo| is(&undo.timer, &[Going::Done]))
}

impl Find<Clocks> for FindTimers {
    type Thing = Timer;

    fn find(self, clocks: &Clocks, limits: &Limits) -> Result<Found<Timer>, Refusal> {
        let ids = clocks.with(|state| {
            let timers = state.clock.timers.iter();
            Ok(timers.map(|timer| timer.id).collect::<Vec<_>>())
        })?;
        let timers = ids.into_iter().map(reference);
        Ok(Found::new(
            timers
                .filter(|timer| known(timer, limits).is_ok())
                .collect(),
        ))
    }
}

impl Describe<Timer> for Clocks {
    fn describe(
        &self,
        timer: &Ref<Timer>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Timer, Refusal> {
        known(timer, limits)?;
        let timer = timer.clone();
        self.with(move |state| find(state, &timer).map(thing))
    }
}

fn length(span: &Span) -> Result<Duration, Refusal> {
    span.total(Unit::Second)
        .ok()
        .filter(|seconds| (1.0..=LONGEST as f64).contains(seconds))
        .map(Duration::from_secs_f64)
        .map(|length| Duration::from_secs(length.as_secs()))
        .ok_or_else(|| {
            Refusal::invalid("length", vec!["PT1S".to_owned(), "PT23H59M59S".to_owned()])
        })
}

pub struct New {
    length: Duration,
    label: String,
}

impl Perform<Clocks> for StartTimer {
    type Prepared = New;
    type Output = Timer;

    fn prepare(self, _clocks: &Clocks, limits: &Limits) -> Result<Plan<New>, Refusal> {
        may_add(limits)?;
        let length = length(&self.length)?;
        let label = self
            .label
            .map(|label| label.0.trim().to_owned())
            .unwrap_or_default();
        let shown = length_name(length);
        let mut rows = vec![Row::new(RowKind::Text, tr!("Length"), shown.clone())];
        if !label.is_empty() {
            rows.push(Row::new(RowKind::Text, tr!("Label"), label.clone()));
        }
        let summary = tr!("Timer: {length}", length = shown);
        Ok(plan(
            Effect::Change,
            summary,
            rows,
            None,
            New { length, label },
        ))
    }

    fn perform(new: New, clocks: &Clocks, job: &Job) -> Result<Done<Timer>, Refusal> {
        let timer = model::Timer {
            id: new_id(),
            agent: job.agent().map(str::to_owned),
            ..model::Timer::new(new.length, &new.label, DEFAULT_SOUND)
        };
        let made = reference(timer.id);
        let undo = Undo::by(StopTimer {
            timer: made.clone(),
        })?
        .touching(&made, &[STATE]);
        clocks.change(job, Some(undo), move |state| {
            let timer_id = timer.id;
            state.clock.start_timer(timer, boot_now());
            state.clock.timer(timer_id).map(thing).ok_or_else(gone)
        })
    }
}

pub struct Turn {
    timer: Ref<Timer>,
    from: Going,
}

fn prepare_turn(
    clocks: &Clocks,
    limits: &Limits,
    timer: Ref<Timer>,
    summary: impl FnOnce(String) -> String,
) -> Result<Plan<Turn>, Refusal> {
    known(&timer, limits)?;
    let wanted = timer.clone();
    let (found, ringing) = clocks.with(move |state| {
        let found = find(state, &wanted)?.clone();
        let ringing = state.sounds(Subject::Timer(found.id));
        Ok((found, ringing))
    })?;
    let from = going(&found);
    let agent = limits.agent();
    Ok(plan(
        effect(agent, found.agent.as_deref(), ringing),
        summary(length_name(found.length)),
        Vec::new(),
        Some(timer.as_str()),
        Turn {
            timer: timer.clone(),
            from,
        },
    ))
}

fn turn(
    clocks: &Clocks,
    job: &Job,
    turn: Turn,
    undo: Option<Undo>,
    work: impl FnOnce(&mut model::Timer, Duration) + Send + 'static,
) -> Result<Done<Timer>, Refusal> {
    let undo = undo.map(|undo| undo.touching(&turn.timer, &[STATE]));
    clocks.change(job, undo, move |state| {
        let timer_id = id(&turn.timer)?;
        let timers = &mut state.clock.timers;
        let timer = timers
            .iter_mut()
            .find(|timer| timer.id == timer_id)
            .ok_or_else(gone)?;
        if going(timer) != turn.from {
            return Err(changed());
        }
        if turn.from == Going::Done {
            state.silenced.push(Subject::Timer(timer_id));
        }
        work(timer, boot_now());
        Ok(thing(timer))
    })
}

impl Perform<Clocks> for PauseTimer {
    type Prepared = Turn;
    type Output = Timer;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Turn>, Refusal> {
        let plan = prepare_turn(clocks, limits, self.timer, |length| {
            tr!("Pause timer: {length}", length = length)
        })?;
        match plan.prepared.from {
            Going::Done => Err(Refusal::conflict(tr!("The timer is not running"))),
            _ => Ok(plan),
        }
    }

    fn perform(prepared: Turn, clocks: &Clocks, job: &Job) -> Result<Done<Timer>, Refusal> {
        let undo = match prepared.from {
            Going::Running => Some(Undo::by(ResumeTimer {
                timer: prepared.timer.clone(),
            })?),
            _ => None,
        };
        turn(clocks, job, prepared, undo, |timer, boot| timer.pause(boot))
    }
}

impl Perform<Clocks> for ResumeTimer {
    type Prepared = Turn;
    type Output = Timer;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Turn>, Refusal> {
        prepare_turn(clocks, limits, self.timer, |length| {
            tr!("Resume timer: {length}", length = length)
        })
    }

    fn perform(prepared: Turn, clocks: &Clocks, job: &Job) -> Result<Done<Timer>, Refusal> {
        let timer = prepared.timer.clone();
        let undo = match prepared.from {
            Going::Running => None,
            Going::Paused => Some(Undo::by(PauseTimer { timer })?),
            Going::Done => Some(Undo::by(StopTimer { timer })?),
        };
        turn(clocks, job, prepared, undo, |timer, boot| timer.start(boot))
    }
}

impl Perform<Clocks> for StopTimer {
    type Prepared = Turn;
    type Output = Timer;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Turn>, Refusal> {
        prepare_turn(clocks, limits, self.timer, |length| {
            tr!("Stop timer: {length}", length = length)
        })
    }

    fn perform(prepared: Turn, clocks: &Clocks, job: &Job) -> Result<Done<Timer>, Refusal> {
        let timer = prepared.timer.clone();
        let left = clocks.with(move |state| Ok(find(state, &timer)?.left(boot_now())))?;
        let undo = match prepared.from {
            Going::Done => None,
            from => Some(Undo::by(PutBackTimer {
                timer: prepared.timer.clone(),
                left: i64::try_from(left.as_millis()).unwrap_or(i64::MAX),
                running: from == Going::Running,
            })?),
        };
        turn(clocks, job, prepared, undo, |timer, _| {
            timer.state = TimerState::Idle;
        })
    }
}

impl Perform<Clocks> for PutBackTimer {
    type Prepared = (Turn, Duration, bool);
    type Output = Timer;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let left = Duration::from_millis(u64::try_from(self.left).map_err(|_| changed())?);
        let running = self.running;
        let turned = prepare_turn(clocks, limits, self.timer, |_| {
            tr!("Resume timer: {length}", length = length_name(left))
        })?;
        Ok(Plan {
            effects: turned.effects,
            summary: turned.summary,
            rows: turned.rows,
            references: turned.references,
            prepared: (turned.prepared, left, running),
        })
    }

    fn perform(
        (prepared, left, running): Self::Prepared,
        clocks: &Clocks,
        job: &Job,
    ) -> Result<Done<Timer>, Refusal> {
        if prepared.from != Going::Done {
            let timer = prepared.timer.clone();
            let timer = clocks.with(move |state| find(state, &timer).map(thing))?;
            return Ok(Done::new(timer));
        }
        turn(clocks, job, prepared, None, move |timer, boot| {
            timer.state = TimerState::Paused { left };
            if running {
                timer.start(boot);
            }
        })
    }
}
