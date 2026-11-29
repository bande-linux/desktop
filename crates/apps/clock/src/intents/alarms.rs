use bande_clock::model::{self, DEFAULT_SOUND, Days, new_id};
use bande_clock::notice::Subject;
use bande_clock::ui::{alarm_time, day_text, repeat_text};
use bande_intents::{
    Describe, Done, Effect, Find, Found, Intent, Job, Limits, Name, Perform, Plan, Ref, Refusal,
    Row, RowKind, Text, Thing, Undo, Wanted, Words,
};
use bande_l10n::{text, tr};
use jiff::Timestamp;
use jiff::civil::{Date, Time};
use serde::{Deserialize, Serialize};

use super::{
    Clocks, LABEL, Labelled, State, changed, effect, formats, gone, id, known, may_add, plan,
    reference,
};

const TIME: &str = "time";
const DATE: &str = "date";
const ENABLED: &str = "enabled";
const REPEATS: &str = "repeats";
const TRASHED: &str = "trashed";
const GENTLE: &str = "low";
const LOUD: &str = "knock";

/// An alarm of Clock.
#[derive(Thing)]
#[thing(id = "clock.alarm", title = text!("Alarm"))]
pub struct Alarm {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub time: Option<Time>,
    #[thing(find)]
    pub date: Option<Date>,
    #[thing(find)]
    pub label: Option<Labelled>,
    #[thing(find)]
    pub enabled: Option<bool>,
    #[thing(find)]
    pub repeats: Option<Text<255>>,
    #[thing(find)]
    pub sound: Option<Sound>,
    #[thing(find)]
    pub ringing: Option<bool>,
    pub foreign: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Sound {
    Default,
    Gentle,
    Loud,
}

impl Sound {
    const ALL: [Self; 3] = [Self::Default, Self::Gentle, Self::Loud];

    fn keyword(self) -> &'static str {
        match self {
            Self::Default => DEFAULT_SOUND,
            Self::Gentle => GENTLE,
            Self::Loud => LOUD,
        }
    }
}

/// Find the alarms.
#[derive(Intent)]
#[intent(id = "clock.find_alarm", title = text!("Find Alarms"), effects = [Read, ReadForeign])]
pub struct FindAlarms {}

/// Make an alarm that rings once, at the next such time or on a date, or that repeats.
#[derive(Intent)]
#[intent(
    id = "clock.create_alarm",
    title = text!("New Alarm"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("alarm {time}"))]
)]
pub struct CreateAlarm {
    /// Hours and minutes.
    pub time: Time,
    /// The day it rings, for one that does not repeat.
    pub date: Option<Date>,
    pub label: Option<Labelled>,
    /// The days it repeats: "FREQ=DAILY" or "FREQ=WEEKLY;BYDAY=MO,TU".
    pub repeats: Option<Text<255>>,
    pub sound: Option<Sound>,
}

/// Change an alarm; what is absent stays as it is.
#[derive(Intent)]
#[intent(
    id = "clock.update_alarm",
    title = text!("Change Alarm"),
    effects = [Change, Disrupt],
    undo
)]
pub struct UpdateAlarm {
    pub alarm: Ref<Alarm>,
    /// Hours and minutes.
    pub time: Option<Time>,
    /// The day it rings; it then no longer repeats.
    pub date: Option<Date>,
    pub label: Option<Labelled>,
    pub enabled: Option<bool>,
    /// The days it repeats, such as "FREQ=WEEKLY;BYDAY=MO,TU"; empty when it rings once.
    pub repeats: Option<Text<255>>,
}

/// Remove an alarm so that it can be brought back.
#[derive(Intent)]
#[intent(
    id = "clock.trash_alarm",
    title = text!("Remove Alarm"),
    effects = [Change, Disrupt],
    undo
)]
pub struct TrashAlarm {
    pub alarm: Ref<Alarm>,
}

/// Bring back an alarm that was removed within a day.
#[derive(Intent)]
#[intent(
    id = "clock.restore_alarm",
    title = text!("Restore Alarm"),
    effects = [Change],
    undo
)]
pub struct RestoreAlarm {
    pub alarm: Ref<Alarm>,
}

/// Silence a ringing alarm for a while.
#[derive(Intent)]
#[intent(
    id = "clock.snooze_alarm",
    title = text!("Snooze Alarm"),
    effects = [Change, Disrupt]
)]
pub struct SnoozeAlarm {
    pub alarm: Ref<Alarm>,
}

/// Silence a ringing alarm.
#[derive(Intent)]
#[intent(
    id = "clock.dismiss_alarm",
    title = text!("Stop Alarm"),
    effects = [Change, Disrupt]
)]
pub struct DismissAlarm {
    pub alarm: Ref<Alarm>,
}

#[derive(Intent)]
#[intent(
    id = "clock.put_back_alarm",
    title = text!("Change Alarm"),
    effects = [Change, Disrupt]
)]
pub struct PutBackAlarm {
    pub alarm: Ref<Alarm>,
    pub earlier: Text<4096>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum Field {
    Time(i8, i8),
    Date(Option<Date>),
    Days(Days),
    Label(String, bool),
    Enabled(bool),
    Snoozed(Option<Timestamp>),
}

impl Field {
    fn all(alarm: &model::Alarm) -> [Self; 6] {
        [
            Self::Time(alarm.hour, alarm.minute),
            Self::Date(alarm.date),
            Self::Days(alarm.days),
            Self::Label(alarm.label.clone(), alarm.label_by_agent),
            Self::Enabled(alarm.enabled),
            Self::Snoozed(alarm.snoozed),
        ]
    }

    fn property(&self) -> &'static str {
        match self {
            Self::Time(..) => TIME,
            Self::Date(_) => DATE,
            Self::Days(_) => REPEATS,
            Self::Label(..) => LABEL,
            Self::Enabled(_) | Self::Snoozed(_) => ENABLED,
        }
    }

    fn put(self, alarm: &mut model::Alarm) {
        match self {
            Self::Time(hour, minute) => (alarm.hour, alarm.minute) = (hour, minute),
            Self::Date(date) => alarm.date = date,
            Self::Days(days) => alarm.days = days,
            Self::Label(label, by_agent) => {
                (alarm.label, alarm.label_by_agent) = (label, by_agent);
            }
            Self::Enabled(on) => alarm.enabled = on,
            Self::Snoozed(until) => alarm.snoozed = until,
        }
    }
}

fn earlier(before: &model::Alarm, after: &model::Alarm) -> Vec<Field> {
    let after = Field::all(after);
    Field::all(before)
        .into_iter()
        .filter(|field| !after.contains(field))
        .collect()
}

fn find<'a>(state: &'a State, alarm: &Ref<Alarm>) -> Result<&'a model::Alarm, Refusal> {
    state.clock.alarm(id(alarm)?).ok_or_else(gone)
}

fn title(alarm: &model::Alarm) -> String {
    alarm_time(&formats(), alarm)
}

fn thing(state: &State, alarm: &model::Alarm) -> Alarm {
    Alarm {
        reference: reference(alarm.id),
        title: Name::new(&title(alarm)),
        time: Time::new(alarm.hour, alarm.minute, 0, 0).ok(),
        date: alarm.date,
        label: Some(Labelled::clipped(&alarm.label)),
        enabled: Some(alarm.enabled),
        repeats: alarm.days.rule().map(Text::from),
        sound: Sound::ALL
            .into_iter()
            .find(|sound| sound.keyword() == alarm.sound),
        ringing: Some(state.sounds(Subject::Alarm(alarm.id))),
        foreign: match alarm.label_by_agent {
            true => vec![LABEL],
            false => Vec::new(),
        },
    }
}

pub fn look(state: &State, alarm: &Ref<Alarm>, properties: &[String]) -> Result<String, Refusal> {
    let wanted = |name: &str| properties.iter().any(|property| property == name);
    let trashed = state.clock.trashed(id(alarm)?, Timestamp::now());
    let alarm = match trashed.filter(|_| wanted(TRASHED)) {
        Some(alarm) => alarm,
        None => find(state, alarm)?,
    };
    let fields: Vec<Field> = Field::all(alarm)
        .into_iter()
        .filter(|field| wanted(field.property()))
        .collect();
    written(&(trashed.is_some(), fields))
}

fn written(value: &impl Serialize) -> Result<String, Refusal> {
    serde_json::to_string(value).map_err(|error| Refusal::failed(error.to_string()))
}

fn read(earlier: &Text<4096>) -> Result<Vec<Field>, Refusal> {
    serde_json::from_str(&earlier.0).map_err(|error| Refusal::failed(error.to_string()))
}

pub fn is_left(state: &State, undo: &Undo) -> bool {
    if let Some(undo) = undo.arguments::<TrashAlarm>() {
        return find(state, &undo.alarm).is_ok();
    }
    if let Some(undo) = undo.arguments::<RestoreAlarm>() {
        return id(&undo.alarm).is_ok_and(|id| state.clock.trashed(id, Timestamp::now()).is_some());
    }
    undo.arguments::<PutBackAlarm>().is_some_and(|undo| {
        find(state, &undo.alarm)
            .ok()
            .zip(
                read(&undo.earlier)
                    .inspect_err(|refusal| tracing::warn!("cannot read an alarm's undo: {refusal}"))
                    .ok(),
            )
            .is_some_and(|(alarm, earlier)| {
                let now = Field::all(alarm);
                earlier.iter().any(|field| !now.contains(field))
            })
    })
}

impl Find<Clocks> for FindAlarms {
    type Thing = Alarm;

    fn find(self, clocks: &Clocks, limits: &Limits) -> Result<Found<Alarm>, Refusal> {
        let ids = clocks.with(|state| {
            let alarms = state.clock.alarms.iter();
            Ok(alarms.map(|alarm| alarm.id).collect::<Vec<_>>())
        })?;
        let alarms = ids.into_iter().map(reference);
        Ok(Found::new(
            alarms
                .filter(|alarm| known(alarm, limits).is_ok())
                .collect(),
        ))
    }
}

impl Describe<Alarm> for Clocks {
    fn describe(
        &self,
        alarm: &Ref<Alarm>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Alarm, Refusal> {
        known(alarm, limits)?;
        let alarm = alarm.clone();
        self.with(move |state| Ok(thing(state, find(state, &alarm)?)))
    }
}

fn set_time(alarm: &mut model::Alarm, time: Time) -> Result<(), Refusal> {
    if time.second() != 0 || time.subsec_nanosecond() != 0 {
        return Err(Refusal::invalid(TIME, vec!["07:30".to_owned()]));
    }
    (alarm.hour, alarm.minute) = (time.hour(), time.minute());
    Ok(())
}

fn days(rule: &Text<255>) -> Result<Days, Refusal> {
    if rule.0.is_empty() {
        return Ok(Days::ONCE);
    }
    Days::from_rule(&rule.0).ok_or_else(|| {
        let accepted = ["FREQ=DAILY", "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR"];
        Refusal::invalid(REPEATS, accepted.map(str::to_owned).to_vec())
    })
}

fn no_days_with_date(both: bool, days: Days) -> Result<(), Refusal> {
    match both && days.repeats() {
        true => Err(Refusal::invalid(
            REPEATS,
            vec![tr!("nothing when there is a date")],
        )),
        false => Ok(()),
    }
}

fn check_date(state: &State, alarm: &model::Alarm) -> Result<(), Refusal> {
    match alarm.next_after(Timestamp::now(), &state.zone) {
        Some(_) => Ok(()),
        None => Err(Refusal::invalid(
            DATE,
            vec![tr!("a day when the time is still to come")],
        )),
    }
}

fn check_time(state: &State, alarm: &model::Alarm) -> Result<(), Refusal> {
    match alarm.next_after(Timestamp::now(), &state.zone) {
        Some(_) => Ok(()),
        None => Err(Refusal::invalid(
            TIME,
            vec![tr!("a time still to come on that day")],
        )),
    }
}

fn rows(alarm: &model::Alarm) -> Vec<Row> {
    let mut rows = vec![Row::new(RowKind::Text, tr!("Time"), title(alarm))];
    if let Some(date) = alarm.date {
        rows.push(Row::new(
            RowKind::Text,
            tr!("Date"),
            day_text(&formats(), date),
        ));
    }
    if alarm.days.repeats() {
        rows.push(Row::new(
            RowKind::Text,
            tr!("Repeats"),
            repeat_text(&formats(), alarm.days),
        ));
    }
    if !alarm.label.is_empty() {
        rows.push(Row::new(RowKind::Text, tr!("Label"), alarm.label.clone()));
    }
    let state = match alarm.enabled {
        true => tr!("On"),
        false => tr!("Off"),
    };
    rows.push(Row::new(RowKind::Text, tr!("Alarm"), state));
    rows
}

impl Perform<Clocks> for CreateAlarm {
    type Prepared = model::Alarm;
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<model::Alarm>, Refusal> {
        may_add(limits)?;
        let mut alarm = model::Alarm::new(0, 0, 0);
        set_time(&mut alarm, self.time)?;
        if let Some(rule) = &self.repeats {
            alarm.days = days(rule)?;
        }
        no_days_with_date(self.date.is_some(), alarm.days)?;
        alarm.date = self.date;
        if let Some(label) = self.label {
            alarm.label = label.0.trim().to_owned();
        }
        alarm.sound = self.sound.unwrap_or(Sound::Default).keyword().to_owned();
        alarm.agent = limits.agent().map(str::to_owned);
        alarm.label_by_agent = alarm.agent.is_some() && !alarm.label.is_empty();
        let checked = alarm.clone();
        clocks.with(move |state| check_date(state, &checked))?;
        Ok(plan(
            Effect::Change,
            tr!("New alarm: {time}", time = title(&alarm)),
            rows(&alarm),
            None,
            alarm,
        ))
    }

    fn perform(
        mut alarm: model::Alarm,
        clocks: &Clocks,
        job: &Job,
    ) -> Result<Done<Alarm>, Refusal> {
        alarm.id = new_id();
        let made = reference(alarm.id);
        let undo = Undo::by(TrashAlarm {
            alarm: made.clone(),
        })?
        .touching(&made, &[TIME, DATE, REPEATS, LABEL, ENABLED]);
        clocks.change(job, Some(undo), move |state| {
            check_date(state, &alarm)?;
            let made = thing(state, &alarm);
            state.clock.add_alarm(alarm, Timestamp::now());
            Ok(made)
        })
    }
}

pub struct Known {
    alarm: model::Alarm,
    ringing: bool,
}

impl Known {
    fn find(
        clocks: &Clocks,
        limits: &Limits,
        reference: &Ref<Alarm>,
    ) -> Result<(Self, Effect), Refusal> {
        known(reference, limits)?;
        let reference = reference.clone();
        let known = clocks.with(move |state| {
            let alarm = find(state, &reference)?.clone();
            let ringing = state.sounds(Subject::Alarm(alarm.id));
            Ok(Self { alarm, ringing })
        })?;
        let effect = effect(limits.agent(), known.alarm.agent.as_deref(), known.ringing);
        Ok((known, effect))
    }

    fn reference(&self) -> Ref<Alarm> {
        reference(self.alarm.id)
    }

    fn check(&self, state: &State) -> Result<(), Refusal> {
        let ringing = state.sounds(Subject::Alarm(self.alarm.id));
        match state.clock.alarm(self.alarm.id) == Some(&self.alarm) && ringing == self.ringing {
            true => Ok(()),
            false => Err(changed()),
        }
    }
}

type Change = (Known, model::Alarm);

fn change_plan(known: Known, effect: Effect, after: model::Alarm) -> Plan<Change> {
    let reference = known.reference();
    plan(
        effect,
        tr!("Change alarm: {time}", time = title(&after)),
        rows(&after),
        Some(reference.as_str()),
        (known, after),
    )
}

fn change(
    (known, after): Change,
    clocks: &Clocks,
    job: &Job,
    undone: bool,
) -> Result<Done<Alarm>, Refusal> {
    let earlier = earlier(&known.alarm, &after);
    let undo = match undone && !earlier.is_empty() {
        true => {
            let touched: Vec<&str> = earlier.iter().map(Field::property).collect();
            let reference = known.reference();
            let undo = Undo::by(PutBackAlarm {
                alarm: reference.clone(),
                earlier: written(&earlier)?.into(),
            })?;
            Some(undo.touching(&reference, &touched))
        }
        false => None,
    };
    clocks.change(job, undo, move |state| {
        known.check(state)?;
        let mut alarms = state.clock.alarms.iter_mut();
        if let Some(alarm) = alarms.find(|alarm| alarm.id == after.id) {
            *alarm = after.clone();
        }
        if !after.enabled && known.ringing {
            state.silenced.push(Subject::Alarm(after.id));
        }
        state.clock.checked = Some(Timestamp::now());
        Ok(thing(state, &after))
    })
}

impl UpdateAlarm {
    fn apply(self, state: &State, alarm: &mut model::Alarm, by_agent: bool) -> Result<(), Refusal> {
        let was_to_come = alarm.next_after(Timestamp::now(), &state.zone).is_some();
        let when = (alarm.hour, alarm.minute, alarm.date, alarm.days);
        if let Some(time) = self.time {
            set_time(alarm, time)?;
        }
        if let Some(rule) = &self.repeats {
            alarm.days = days(rule)?;
            if alarm.days.repeats() {
                alarm.date = None;
            }
        }
        if let Some(date) = self.date {
            no_days_with_date(self.repeats.is_some(), alarm.days)?;
            alarm.days = Days::ONCE;
            alarm.date = Some(date);
            check_date(state, alarm)?;
        } else if was_to_come && self.time.is_some() {
            check_time(state, alarm)?;
        } else if was_to_come {
            check_date(state, alarm)?;
        } else if when != (alarm.hour, alarm.minute, alarm.date, alarm.days)
            && alarm.next_after(Timestamp::now(), &state.zone).is_none()
        {
            alarm.date = None;
        }
        if when != (alarm.hour, alarm.minute, alarm.date, alarm.days) {
            alarm.snoozed = None;
        }
        if let Some(label) = self.label {
            alarm.label = label.0.trim().to_owned();
            alarm.label_by_agent = by_agent && !alarm.label.is_empty();
        }
        if let Some(on) = self.enabled {
            alarm.turn(on, Timestamp::now(), &state.zone);
        }
        Ok(())
    }
}

impl Perform<Clocks> for UpdateAlarm {
    type Prepared = Change;
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Change>, Refusal> {
        let (known, effect) = Known::find(clocks, limits, &self.alarm)?;
        let mut after = known.alarm.clone();
        let by_agent = limits.agent().is_some();
        let after = clocks.with(move |state| {
            self.apply(state, &mut after, by_agent)?;
            Ok(after)
        })?;
        Ok(change_plan(known, effect, after))
    }

    fn perform(prepared: Change, clocks: &Clocks, job: &Job) -> Result<Done<Alarm>, Refusal> {
        change(prepared, clocks, job, true)
    }
}

impl Perform<Clocks> for PutBackAlarm {
    type Prepared = Change;
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Change>, Refusal> {
        let (known, effect) = Known::find(clocks, limits, &self.alarm)?;
        let mut after = known.alarm.clone();
        for field in read(&self.earlier)? {
            field.put(&mut after);
        }
        after.drop_past_snooze(Timestamp::now());
        Ok(change_plan(known, effect, after))
    }

    fn perform(prepared: Change, clocks: &Clocks, job: &Job) -> Result<Done<Alarm>, Refusal> {
        change(prepared, clocks, job, false)
    }
}

impl Perform<Clocks> for TrashAlarm {
    type Prepared = Option<Known>;
    type Output = ();

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Option<Known>>, Refusal> {
        let trashed = trashed(clocks, limits, &self.alarm)?;
        let (known, effect, alarm) = match trashed {
            Some(alarm) => (None, Effect::Change, alarm),
            None => {
                let (known, effect) = Known::find(clocks, limits, &self.alarm)?;
                let alarm = known.alarm.clone();
                (Some(known), effect, alarm)
            }
        };
        Ok(plan(
            effect,
            tr!("Remove alarm: {time}", time = title(&alarm)),
            rows(&alarm),
            Some(self.alarm.as_str()),
            known,
        ))
    }

    fn perform(known: Option<Known>, clocks: &Clocks, job: &Job) -> Result<Done<()>, Refusal> {
        let Some(known) = known else {
            return Ok(Done::new(()));
        };
        let alarm = known.reference();
        let undo = Undo::by(RestoreAlarm {
            alarm: alarm.clone(),
        })?
        .touching(&alarm, &[TRASHED]);
        clocks.change(job, Some(undo), move |state| {
            known.check(state)?;
            state.clock.trash(known.alarm.id, Timestamp::now());
            state.silenced.push(Subject::Alarm(known.alarm.id));
            Ok(())
        })
    }
}

fn trashed(
    clocks: &Clocks,
    limits: &Limits,
    alarm: &Ref<Alarm>,
) -> Result<Option<model::Alarm>, Refusal> {
    let id = known(alarm, limits)?;
    clocks.with(move |state| Ok(state.clock.trashed(id, Timestamp::now()).cloned()))
}

impl Perform<Clocks> for RestoreAlarm {
    type Prepared = (u64, bool);
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<(u64, bool)>, Refusal> {
        let trashed = trashed(clocks, limits, &self.alarm)?;
        let is_trashed = trashed.is_some();
        let alarm = match trashed {
            Some(alarm) => alarm,
            None => Known::find(clocks, limits, &self.alarm)?.0.alarm,
        };
        Ok(plan(
            Effect::Change,
            tr!("Restore alarm: {time}", time = title(&alarm)),
            rows(&alarm),
            Some(self.alarm.as_str()),
            (alarm.id, is_trashed),
        ))
    }

    fn perform(
        (id, is_trashed): (u64, bool),
        clocks: &Clocks,
        job: &Job,
    ) -> Result<Done<Alarm>, Refusal> {
        let alarm = reference(id);
        let undo = match is_trashed {
            true => Some(
                Undo::by(TrashAlarm {
                    alarm: alarm.clone(),
                })?
                .touching(&alarm, &[TRASHED]),
            ),
            false => None,
        };
        clocks.change(job, undo, move |state| {
            if state.clock.trashed(id, Timestamp::now()).is_some() != is_trashed {
                return Err(changed());
            }
            state.clock.restore(id, Timestamp::now());
            Ok(thing(state, find(state, &alarm)?))
        })
    }
}

fn prepare_ringing(
    clocks: &Clocks,
    limits: &Limits,
    alarm: &Ref<Alarm>,
    summary: impl FnOnce(String) -> String,
) -> Result<Plan<Known>, Refusal> {
    let (known, effect) = Known::find(clocks, limits, alarm)?;
    if !known.ringing {
        return Err(Refusal::conflict(tr!("The alarm is not ringing")));
    }
    let summary = summary(title(&known.alarm));
    let rows = rows(&known.alarm);
    Ok(plan(effect, summary, rows, Some(alarm.as_str()), known))
}

impl Perform<Clocks> for SnoozeAlarm {
    type Prepared = Known;
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Known>, Refusal> {
        let plan = prepare_ringing(clocks, limits, &self.alarm, |time| {
            tr!("Snooze alarm: {time}", time = time)
        })?;
        match plan.prepared.alarm.snooze {
            true => Ok(plan),
            false => Err(Refusal::conflict(tr!("The alarm does not snooze"))),
        }
    }

    fn perform(known: Known, clocks: &Clocks, job: &Job) -> Result<Done<Alarm>, Refusal> {
        clocks.change(job, None, move |state| {
            known.check(state)?;
            state.clock.snooze(known.alarm.id, Timestamp::now());
            silence(state, known.alarm.id)
        })
    }
}

impl Perform<Clocks> for DismissAlarm {
    type Prepared = Known;
    type Output = Alarm;

    fn prepare(self, clocks: &Clocks, limits: &Limits) -> Result<Plan<Known>, Refusal> {
        prepare_ringing(clocks, limits, &self.alarm, |time| {
            tr!("Stop alarm: {time}", time = time)
        })
    }

    fn perform(known: Known, clocks: &Clocks, job: &Job) -> Result<Done<Alarm>, Refusal> {
        clocks.change(job, None, move |state| {
            known.check(state)?;
            silence(state, known.alarm.id)
        })
    }
}

fn silence(state: &mut State, id: u64) -> Result<Alarm, Refusal> {
    let subject = Subject::Alarm(id);
    state.sounding.retain(|sounding| *sounding != subject);
    state.silenced.push(subject);
    Ok(thing(state, find(state, &reference(id))?))
}
