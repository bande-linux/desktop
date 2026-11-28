mod alarms;
mod cities;
mod timers;

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bande_app::MainLoop;
use bande_clock::model::{Clock, state_file};
use bande_clock::notice::Subject;
use bande_datetime::DateFormats;
use bande_intents::{
    Domain, Done, Effect, Job, Limits, Owner, Plan, Reason, Ref, Referent, Refusal, Row, RowKind,
    Store, Text, Undo,
};
use bande_l10n::tr;
use jiff::Span;
use jiff::tz::TimeZone;

use crate::{ClockApp, INFO};

const DOMAIN: &str = "clock";
const PROGRAM: &str = "/usr/bin/bande-clock";
const LABEL: &str = "label";

static PROGRAM_LOADED: Mutex<bool> = Mutex::new(false);

const LABEL_LIMIT: usize = 255;

type Labelled = Text<LABEL_LIMIT>;

fn labelled(label: &str) -> Labelled {
    Text::from(&label[..label.floor_char_boundary(LABEL_LIMIT)])
}

fn program_loaded() -> MutexGuard<'static, bool> {
    PROGRAM_LOADED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

pub fn load_for_program(file: &Path) -> std::io::Result<Clock> {
    let mut loaded = program_loaded();
    *loaded = true;
    Clock::read(file)
}

pub fn unreadable(error: &str) -> Refusal {
    Refusal::unavailable(tr!("Clock's alarms cannot be read: {error}", error = error))
}

pub fn unsaved(error: &std::io::Error) -> Refusal {
    Refusal::failed(tr!(
        "Clock could not be saved: {error}",
        error = error.to_string()
    ))
}

pub struct State {
    pub clock: Clock,
    pub zone: TimeZone,
    pub sounding: Vec<Subject>,
    pub silenced: Vec<Subject>,
}

impl State {
    fn sounds(&self, subject: Subject) -> bool {
        self.sounding.contains(&subject)
    }
}

pub struct Clocks {
    main_loop: MainLoop<ClockApp>,
}

impl Clocks {
    fn open(main_loop: &MainLoop<ClockApp>) -> Result<Self, Refusal> {
        let clocks = Self {
            main_loop: main_loop.clone(),
        };
        clocks.with(|_| Ok(()))?;
        Ok(clocks)
    }

    fn with<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut State) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Refusal> {
        let loaded = program_loaded();
        if !*loaded {
            return self.on_file(work);
        }
        drop(loaded);
        let answer = self
            .main_loop
            .run(move |program, cx| program.edit(cx, work))?;
        match answer {
            Some(answer) => answer,
            None => Err(Refusal::unavailable(tr!(
                "Clock is quitting. Try again in a moment."
            ))),
        }
    }

    fn change<T: Send + 'static>(
        &self,
        job: &Job,
        undo: Option<Undo>,
        work: impl FnOnce(&mut State) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<Done<T>, Refusal> {
        let Some(undo) = undo else {
            return self.with(work).map(Done::new);
        };
        job.keep(undo.clone())?;
        match self.with(work) {
            Ok(output) => Ok(Done::undone_by(output, undo)),
            Err(refusal) => {
                job.not_done()?;
                Err(refusal)
            }
        }
    }

    fn on_file<T>(
        &self,
        work: impl FnOnce(&mut State) -> Result<T, Refusal>,
    ) -> Result<T, Refusal> {
        let file = state_file();
        let before = Clock::read(&file).map_err(|error| unreadable(&error.to_string()))?;
        let mut state = State {
            clock: before.clone(),
            zone: bande_datetime::local_zone(),
            sounding: Vec::new(),
            silenced: Vec::new(),
        };
        let given = work(&mut state)?;
        if state.clock != before {
            state.clock.save(&file).map_err(|error| unsaved(&error))?;
        }
        if state.clock.keeps_running()
            && let Err(refusal) = self.main_loop.run_in_background()
        {
            tracing::warn!("cannot wait for alarms and timers: {refusal}");
        }
        Ok(given)
    }
}

fn reference<T: Referent>(id: u64) -> Ref<T> {
    Ref::new(&format!("{id:016x}"))
}

fn id<T>(reference: &Ref<T>) -> Result<u64, Refusal> {
    u64::from_str_radix(reference.token(), 16).map_err(|_| gone())
}

fn known<T>(reference: &Ref<T>, limits: &Limits) -> Result<u64, Refusal> {
    match limits.covers(DOMAIN, reference.as_str()) {
        true => id(reference),
        false => Err(gone()),
    }
}

fn may_add(limits: &Limits) -> Result<(), Refusal> {
    match limits.within(DOMAIN) {
        None => Ok(()),
        Some(_) => Err(Refusal::new(
            Reason::NotGranted,
            tr!("Nothing new may be made here"),
        )),
    }
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("There is no such alarm, timer or city"))
}

fn changed() -> Refusal {
    Refusal::conflict(tr!("This was changed by something else"))
}

fn effect(agent: Option<&str>, maker: Option<&str>, alerts: bool) -> Effect {
    match agent.is_some() && alerts && agent != maker {
        true => Effect::Disrupt,
        false => Effect::Change,
    }
}

fn plan<P>(
    effect: Effect,
    summary: String,
    rows: Vec<Row>,
    reference: Option<&str>,
    prepared: P,
) -> Plan<P> {
    Plan {
        effects: vec![effect],
        rows: match rows.is_empty() {
            true => vec![Row::new(RowKind::Thing, tr!("Clock"), summary.clone())],
            false => rows,
        },
        summary,
        references: reference.map(str::to_owned).into_iter().collect(),
        prepared,
    }
}

fn span(length: Duration) -> Span {
    let seconds = i64::try_from(length.as_secs()).unwrap_or(i64::MAX);
    Span::new()
        .try_seconds(seconds)
        .unwrap_or_else(|_| Span::new())
}

fn formats() -> DateFormats {
    DateFormats::from_env()
}

impl Store for Clocks {
    fn look(&self, reference: &str, properties: &[String]) -> Result<String, Refusal> {
        let properties = properties.to_vec();
        if let Some(alarm) = Ref::<alarms::Alarm>::parse(reference) {
            return self.with(move |state| alarms::look(state, &alarm, &properties));
        }
        if let Some(timer) = Ref::<timers::Timer>::parse(reference) {
            return self.with(move |state| timers::look(state, &timer));
        }
        Err(gone())
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        let asked = undo.clone();
        let left = self.with(move |state| {
            Ok(alarms::is_left(state, &asked) || timers::is_left(state, &asked))
        })?;
        Ok(left.then_some(undo))
    }
}

pub fn owner(main_loop: &MainLoop<ClockApp>) -> Owner {
    let main_loop = main_loop.clone();
    Owner::new(INFO.id, PROGRAM).with(
        Domain::new(move |_| Clocks::open(&main_loop))
            .find::<alarms::FindAlarms>()
            .perform::<alarms::CreateAlarm>()
            .perform::<alarms::UpdateAlarm>()
            .perform::<alarms::TrashAlarm>()
            .perform::<alarms::RestoreAlarm>()
            .perform::<alarms::SnoozeAlarm>()
            .perform::<alarms::DismissAlarm>()
            .private::<alarms::PutBackAlarm>()
            .find::<timers::FindTimers>()
            .perform::<timers::StartTimer>()
            .perform::<timers::PauseTimer>()
            .perform::<timers::ResumeTimer>()
            .perform::<timers::StopTimer>()
            .private::<timers::PutBackTimer>()
            .find::<cities::FindCities>()
            .perform::<cities::ComputeTime>(),
    )
}
