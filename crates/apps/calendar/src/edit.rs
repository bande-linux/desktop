use jiff::SignedDuration;
use jiff::civil::{Date, DateTime, Time, Weekday};
use jiff::tz::TimeZone;

use crate::ical::{
    Alarm, CalendarObject, DaySpec, Duration, Event, Frequency, InstanceKey, Moment, Occurrence,
    Rule, Trigger,
};
use crate::store::new_uid;

const SECOND: SignedDuration = SignedDuration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Occurrence,
    Series,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repeat {
    Never,
    Daily,
    Weekdays,
    Weekly,
    Biweekly,
    Monthly,
    Yearly,
    Custom,
}

impl Repeat {
    pub const CHOICES: [Self; 7] = [
        Self::Never,
        Self::Daily,
        Self::Weekdays,
        Self::Weekly,
        Self::Biweekly,
        Self::Monthly,
        Self::Yearly,
    ];

    pub fn of(rule: Option<&Rule>) -> Self {
        let Some(rule) = rule else {
            return Self::Never;
        };
        let plain = rule.by_month_day.is_empty()
            && rule.by_month.is_empty()
            && rule.by_set_pos.is_empty()
            && rule.by_year_day.is_empty()
            && rule.by_week_no.is_empty()
            && rule.by_hour.is_empty()
            && rule.by_minute.is_empty();
        let workdays: Vec<DaySpec> = [
            Weekday::Monday,
            Weekday::Tuesday,
            Weekday::Wednesday,
            Weekday::Thursday,
            Weekday::Friday,
        ]
        .into_iter()
        .map(|weekday| DaySpec {
            ordinal: None,
            weekday,
        })
        .collect();
        match (plain, rule.frequency, rule.interval, rule.by_day.as_slice()) {
            (false, ..) => Self::Custom,
            (true, Frequency::Daily, 1, []) => Self::Daily,
            (true, Frequency::Weekly, 1, days) if days == workdays.as_slice() => Self::Weekdays,
            (true, Frequency::Weekly, 1, [] | [_]) => Self::Weekly,
            (true, Frequency::Weekly, 2, [] | [_]) => Self::Biweekly,
            (true, Frequency::Monthly, 1, []) => Self::Monthly,
            (true, Frequency::Yearly, 1, []) => Self::Yearly,
            _ => Self::Custom,
        }
    }

    pub fn rule(self, existing: Option<&Rule>) -> Option<Rule> {
        let weekly = |interval| Rule {
            interval,
            ..Rule::new(Frequency::Weekly)
        };
        match self {
            Self::Never => None,
            Self::Custom => existing.cloned(),
            Self::Daily => Some(Rule::new(Frequency::Daily)),
            Self::Weekdays => Some(Rule {
                by_day: [
                    Weekday::Monday,
                    Weekday::Tuesday,
                    Weekday::Wednesday,
                    Weekday::Thursday,
                    Weekday::Friday,
                ]
                .into_iter()
                .map(|weekday| DaySpec {
                    ordinal: None,
                    weekday,
                })
                .collect(),
                ..weekly(1)
            }),
            Self::Weekly => Some(weekly(1)),
            Self::Biweekly => Some(weekly(2)),
            Self::Monthly => Some(Rule::new(Frequency::Monthly)),
            Self::Yearly => Some(Rule::new(Frequency::Yearly)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndRepeat {
    Never,
    After(u32),
    On(Date),
}

impl EndRepeat {
    pub fn of(rule: Option<&Rule>, start: &Moment, local: &TimeZone) -> Self {
        match rule.map(|rule| (rule.count, &rule.until)) {
            Some((Some(count), _)) => Self::After(count),
            Some((None, Some(Moment::Date(day)))) => Self::On(*day),
            Some((None, Some(until))) => {
                Self::On(until.timestamp(local).to_zoned(start.zone(local)).date())
            }
            _ => Self::Never,
        }
    }

    fn apply(self, rule: &mut Rule, start: &Moment, local: &TimeZone) {
        rule.count = None;
        rule.until = None;
        let last = |day: Date| day.to_datetime(Time::constant(23, 59, 59, 0));
        match self {
            Self::Never => {}
            Self::After(count) => rule.count = Some(count.max(1)),
            Self::On(day) => {
                rule.until = match start {
                    Moment::Date(_) => Some(Moment::Date(day)),
                    Moment::Floating(_) => Some(Moment::Floating(last(day))),
                    Moment::Zoned { .. } => last(day)
                        .to_zoned(start.zone(local))
                        .ok()
                        .map(|at| Moment::utc(at.timestamp())),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    None,
    Minutes(i64),
    DayAt { days_before: i64, hour: i64 },
    Custom,
}

impl Alert {
    pub const TIMED: [Self; 9] = [
        Self::None,
        Self::Minutes(0),
        Self::Minutes(5),
        Self::Minutes(10),
        Self::Minutes(15),
        Self::Minutes(30),
        Self::Minutes(60),
        Self::Minutes(120),
        Self::Minutes(1440),
    ];

    pub const ALL_DAY: [Self; 4] = [
        Self::None,
        Self::DayAt {
            days_before: 0,
            hour: 9,
        },
        Self::DayAt {
            days_before: 1,
            hour: 9,
        },
        Self::DayAt {
            days_before: 7,
            hour: 9,
        },
    ];

    pub fn of(alarms: &[Alarm], all_day: bool) -> Self {
        let mut shown = alarms.iter().filter(|alarm| alarm.is_shown());
        let Some(first) = shown.next() else {
            return Self::None;
        };
        let Trigger::Relative {
            offset,
            from_end: false,
        } = first.trigger
        else {
            return Self::Custom;
        };
        let seconds = offset.total_seconds();
        let found = match all_day {
            true => {
                let days_before =
                    (-seconds).div_euclid(86_400) + i64::from((-seconds).rem_euclid(86_400) != 0);
                let hour = (seconds + days_before * 86_400) / 3600;
                Self::DayAt { days_before, hour }
            }
            false => Self::Minutes(-seconds / 60),
        };
        match (shown.next(), seconds % 60 == 0) {
            (None, true) => found,
            _ => Self::Custom,
        }
    }

    pub fn alarms(self, existing: &[Alarm]) -> Vec<Alarm> {
        match self {
            Self::None => Vec::new(),
            Self::Custom => existing.to_vec(),
            Self::Minutes(minutes) => vec![Alarm::before(Duration::minutes(-minutes))],
            Self::DayAt { days_before, hour } => {
                vec![Alarm::before(Duration::from_seconds(
                    -days_before * 86_400 + hour * 3600,
                ))]
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Details {
    pub summary: String,
    pub location: String,
    pub notes: String,
    pub all_day: bool,
    pub start: DateTime,
    pub end: DateTime,
    pub repeat: Repeat,
    pub custom: Option<Rule>,
    pub end_repeat: EndRepeat,
    pub alert: Alert,
    pub invitees: Vec<String>,
    pub user_types: Vec<(String, crate::invite::UserType)>,
    pub time_zone: Option<String>,
}

pub fn zone_name(moment: &Moment) -> Option<String> {
    match moment {
        Moment::Zoned {
            tzid: Some(tzid), ..
        } => Some(tzid.clone()),
        Moment::Zoned { tzid: None, .. } => Some("UTC".to_owned()),
        _ => None,
    }
}

fn in_zone(at: jiff::Zoned, name: &str) -> Moment {
    match name {
        "UTC" => Moment::utc(at.timestamp()),
        _ => Moment::Zoned {
            at,
            tzid: Some(name.to_owned()),
        },
    }
}

fn keep_wall(moment: &Moment, zone: &TimeZone, name: &str) -> Moment {
    let wall = match moment {
        Moment::Date(_) => return moment.clone(),
        Moment::Floating(wall) => *wall,
        Moment::Zoned { at, .. } => at.datetime(),
    };
    zone.to_ambiguous_zoned(wall)
        .compatible()
        .map_or_else(|_| moment.clone(), |at| in_zone(at, name))
}

fn keep_instant(moment: &Moment, zone: &TimeZone, name: &str) -> Moment {
    match moment {
        Moment::Zoned { at, .. } => in_zone(at.with_time_zone(zone.clone()), name),
        other => keep_wall(other, zone, name),
    }
}

fn rezone(
    object: &mut CalendarObject,
    target: usize,
    name: &str,
    zone: &TimeZone,
    local: &TimeZone,
) {
    if let Some(event) = object
        .events
        .get_mut(target)
        .filter(|event| event.recurrence_id.is_some())
    {
        event.start = keep_instant(&event.start, zone, name);
        event.end = keep_instant(&event.end, zone, name);
        return;
    }
    for (index, event) in object.events.iter_mut().enumerate() {
        let old = event.start.zone(local);
        let edge = match index == target {
            true => keep_instant,
            false => keep_wall,
        };
        event.start = edge(&event.start, zone, name);
        event.end = edge(&event.end, zone, name);
        for moment in event
            .exdates
            .iter_mut()
            .chain(event.rdates.iter_mut())
            .chain(event.recurrence_id.iter_mut())
        {
            *moment = keep_wall(moment, zone, name);
        }
        if let Some(rule) = event.rule.as_mut()
            && let Some(wall) = match &rule.until {
                Some(Moment::Zoned { at, .. }) => Some(at.with_time_zone(old.clone()).datetime()),
                Some(Moment::Floating(wall)) => Some(*wall),
                _ => None,
            }
        {
            rule.until = zone
                .to_ambiguous_zoned(wall)
                .compatible()
                .ok()
                .map(|at| Moment::utc(at.timestamp()));
        }
    }
}

pub fn moment_of(key: InstanceKey, like: &Moment) -> Moment {
    match (key, like) {
        (InstanceKey::Date(day), _) => Moment::Date(day),
        (InstanceKey::Floating(at), _) => Moment::Floating(at),
        (InstanceKey::Instant(at), Moment::Zoned { at: zoned, tzid }) => Moment::Zoned {
            at: at.to_zoned(zoned.time_zone().clone()),
            tzid: tzid.clone(),
        },
        (InstanceKey::Instant(at), _) => Moment::utc(at),
    }
}

pub fn local_moment(wall: DateTime, all_day: bool, local: &TimeZone) -> Moment {
    match all_day {
        true => Moment::Date(wall.date()),
        false => local
            .to_ambiguous_zoned(wall)
            .compatible()
            .map(Moment::in_zone)
            .unwrap_or(Moment::Floating(wall)),
    }
}

pub fn new_event(
    start: DateTime,
    end: DateTime,
    all_day: bool,
    summary: &str,
    local: &TimeZone,
) -> CalendarObject {
    let end = match all_day {
        true => end
            .date()
            .max(start.date().tomorrow().unwrap_or(start.date()))
            .to_datetime(jiff::civil::Time::midnight()),
        false => end.max(start),
    };
    CalendarObject::new(Event::new(
        new_uid(),
        summary,
        local_moment(start, all_day, local),
        local_moment(end, all_day, local),
    ))
}

fn follow_weekday(rule: &mut Rule, from: Date, to: Date) {
    if rule.frequency == Frequency::Weekly
        && let [only] = rule.by_day.as_mut_slice()
        && only.weekday == from.weekday()
    {
        only.weekday = to.weekday();
    }
}

fn place(moment: &Moment, wall: DateTime, all_day: bool, local: &TimeZone) -> Moment {
    match (moment, all_day) {
        (Moment::Date(_), true) | (Moment::Floating(_), false) => moment.with_wall(wall),
        (Moment::Zoned { .. }, false) => {
            let zoned = local.to_ambiguous_zoned(wall).compatible();
            match zoned {
                Ok(zoned) => Moment::Zoned {
                    at: zoned.with_time_zone(moment.zone(local)),
                    tzid: match moment {
                        Moment::Zoned { tzid, .. } => tzid.clone(),
                        _ => None,
                    },
                },
                Err(_) => moment.clone(),
            }
        }
        _ => local_moment(wall, all_day, local),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn reschedule(
    object: &CalendarObject,
    event_index: usize,
    key: InstanceKey,
    start: DateTime,
    end: DateTime,
    all_day: bool,
    scope: Scope,
    local: &TimeZone,
) -> CalendarObject {
    let mut object = object.clone();
    let Some(event) = object.events.get(event_index).cloned() else {
        return object;
    };
    let recurring = object
        .master()
        .is_some_and(|master| master.rule.is_some() || !master.rdates.is_empty());
    let editing_override = event.recurrence_id.is_some();
    if recurring && scope == Scope::Occurrence && !editing_override {
        let mut exception = exception_of(&event, moment_of(key, &event.start));
        exception.start = place(&event.start, start, all_day, local);
        exception.end = place(&event.end, end, all_day, local);
        exception.sequence += 1;
        object.events.push(exception);
        return object;
    }
    if recurring && scope == Scope::Series && !editing_override {
        let Some(master_index) = object
            .events
            .iter()
            .position(|event| event.recurrence_id.is_none())
        else {
            return object;
        };
        let occurrence = moment_of(key, &object.events[master_index].start)
            .to_zoned(local)
            .datetime();
        let master = &mut object.events[master_index];
        let shift = |moment: &Moment, wall: DateTime| -> DateTime {
            let delta = occurrence.duration_until(wall);
            moment
                .to_zoned(local)
                .datetime()
                .checked_add(delta)
                .unwrap_or(wall)
        };
        let new_start = shift(&master.start, start);
        let length = start.duration_until(end);
        let new_end = new_start.checked_add(length).unwrap_or(new_start);
        if let Some(rule) = &mut master.rule {
            follow_weekday(rule, occurrence.date(), start.date());
        }
        master.start = place(&master.start, new_start, all_day, local);
        master.end = place(&master.end, new_end, all_day, local);
        master.sequence += 1;
        return object;
    }
    if let Some(event) = object.events.get_mut(event_index) {
        event.start = place(&event.start, start, all_day, local);
        event.end = place(&event.end, end, all_day, local);
        event.sequence += 1;
    }
    object
}

pub fn exception_of(master: &Event, recurrence_id: Moment) -> Event {
    let mut exception = master.clone();
    exception
        .component
        .properties
        .retain(|property| !["RRULE", "EXDATE", "RDATE"].contains(&property.name.as_str()));
    exception.rule = None;
    exception.exdates.clear();
    exception.rdates.clear();
    exception.recurrence_id = Some(recurrence_id);
    exception
}

pub fn remove_occurrence(
    object: &CalendarObject,
    key: InstanceKey,
    scope: Scope,
) -> Option<CalendarObject> {
    let recurring = object
        .master()
        .is_some_and(|master| master.rule.is_some() || !master.rdates.is_empty());
    if !recurring || scope == Scope::Series {
        return None;
    }
    let mut object = object.clone();
    object
        .events
        .retain(|event| event.recurrence_id.as_ref().map(Moment::key) != Some(key));
    let master = object.master_mut()?;
    let excluded = moment_of(key, &master.start);
    master.exdates.push(excluded);
    master.sequence += 1;
    Some(object)
}

pub fn apply_details(
    object: &CalendarObject,
    event_index: usize,
    key: InstanceKey,
    details: &Details,
    scope: Scope,
    local: &TimeZone,
) -> CalendarObject {
    let shown = object.events.get(event_index).map(|event| &event.start);
    let current = shown.and_then(zone_name);
    let shown_zone = shown.map_or_else(|| local.clone(), |start| start.zone(local));
    let (edit_zone, moved) = match (details.time_zone.as_deref(), current) {
        (Some(name), Some(current)) if name == current => (shown_zone, None),
        (Some(name), _) if !details.all_day => match TimeZone::get(name) {
            Ok(zone) => (zone.clone(), Some((name.to_owned(), zone))),
            Err(_) => (shown_zone, None),
        },
        (Some(_), _) => (shown_zone, None),
        (None, _) => (local.clone(), None),
    };
    let mut object = reschedule(
        object,
        event_index,
        key,
        details.start,
        details.end,
        details.all_day,
        scope,
        &edit_zone,
    );
    let editing_override = object
        .events
        .get(event_index)
        .is_some_and(|event| event.recurrence_id.is_some());
    let target = match editing_override
        || scope == Scope::Occurrence && object.master().is_some_and(|master| master.rule.is_some())
    {
        true => object
            .events
            .iter()
            .position(|event| event.recurrence_id.as_ref().map(Moment::key) == Some(key))
            .unwrap_or(event_index),
        false => object
            .events
            .iter()
            .position(|event| event.recurrence_id.is_none())
            .unwrap_or(event_index),
    };
    if let Some(event) = object.events.get_mut(target) {
        event.summary = details.summary.trim().to_owned();
        event.location = details.location.trim().to_owned();
        event.description = details.notes.clone();
        event.alarms = details.alert.alarms(&event.alarms);
        if event.recurrence_id.is_none() {
            event.rule = match (details.repeat, &details.custom) {
                (Repeat::Custom, Some(rule)) => Some(rule.clone()),
                (repeat, _) => repeat.rule(event.rule.as_ref()),
            };
            let start = event.start.clone();
            if let Some(rule) = event.rule.as_mut() {
                details.end_repeat.apply(rule, &start, local);
            }
        }
    }
    if let Some((name, zone)) = moved {
        rezone(&mut object, target, &name, &zone, local);
    }
    object
}

/// Divides a series in what is before the occurrence at `key` and what begins with it, under a UID
/// of its own; `None` when nothing is before it.
pub fn split(
    object: &CalendarObject,
    key: InstanceKey,
    local: &TimeZone,
) -> Option<(CalendarObject, CalendarObject)> {
    let master = object.master()?;
    let at = moment_of(key, &master.start);
    let instant = at.timestamp(local);
    if instant <= master.start.timestamp(local) {
        return None;
    }
    let is_before = |moment: &Moment| moment.timestamp(local) < instant;
    let (mut earlier, mut later) = (object.clone(), object.clone());
    let mut before = 0;
    if let Some(rule) = &master.rule {
        let latest = at.to_zoned(&master.start.zone(local)).datetime();
        rule.expand(&master.start, local, latest, 0, |moment| {
            let counts = is_before(moment);
            before += u32::from(counts);
            counts
        });
    }
    earlier
        .events
        .retain(|event| event.recurrence_id.as_ref().is_none_or(is_before));
    let first = earlier.master_mut()?;
    first.exdates.retain(is_before);
    first.rdates.retain(is_before);
    if let Some(rule) = &mut first.rule {
        rule.count = None;
        rule.until = Some(match &at {
            Moment::Date(day) => Moment::Date(day.yesterday().ok()?),
            Moment::Floating(wall) => Moment::Floating(wall.checked_sub(SECOND).ok()?),
            Moment::Zoned { .. } => Moment::utc(instant.checked_sub(SECOND).ok()?),
        });
    }
    earlier.first_key(local)?;
    later.events.retain(|event| {
        event
            .recurrence_id
            .as_ref()
            .is_none_or(|moment| !is_before(moment))
    });
    later.set_uid(&new_uid());
    let second = later.master_mut()?;
    let length = second.length(local);
    second.end = at.add(&length);
    second.start = at;
    second.sequence = 0;
    second.exdates.retain(|moment| !is_before(moment));
    second.rdates.retain(|moment| !is_before(moment));
    if let Some(count) = second.rule.as_mut().and_then(|rule| rule.count.as_mut()) {
        *count = count.saturating_sub(before).max(1);
    }
    Some((earlier, later))
}

/// What to change of an event; what is absent stays.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Changes {
    pub title: Option<String>,
    pub place: Option<String>,
    pub notes: Option<String>,
    pub url: Option<String>,
    /// Start and end, and whether they are whole days.
    pub times: Option<(DateTime, DateTime, bool)>,
    pub rule: Option<Option<Rule>>,
    pub alarms: Option<Vec<Alarm>>,
    pub guests: Option<Vec<String>>,
}

impl Changes {
    fn apply(&self, event: &mut Event, me: &[String]) {
        for (text, new) in [
            (&mut event.summary, &self.title),
            (&mut event.location, &self.place),
            (&mut event.description, &self.notes),
            (&mut event.url, &self.url),
        ] {
            if let Some(new) = new {
                text.clone_from(new);
            }
        }
        if let Some(alarms) = &self.alarms {
            event.alarms.retain(|alarm| !alarm.is_shown());
            event.alarms.extend(alarms.iter().cloned());
        }
        if let Some(guests) = &self.guests {
            crate::invite::set_guests(event, me, guests);
        }
        if let Some(rule) = &self.rule
            && event.recurrence_id.is_none()
        {
            event.rule.clone_from(rule);
        }
    }
}

/// The occurrence `found` as its series has it, without what was changed of only that one.
pub fn regular(object: &CalendarObject, found: &Occurrence, local: &TimeZone) -> Occurrence {
    let master = object
        .events
        .iter()
        .position(|event| event.recurrence_id.is_none());
    let Some(index) = master.filter(|index| *index != found.event) else {
        return found.clone();
    };
    let event = &object.events[index];
    let start = moment_of(found.key, &event.start);
    let end = start.add(&event.length(local));
    Occurrence {
        event: index,
        start: start.to_zoned(local),
        end: end.to_zoned(local),
        all_day: start.is_date(),
        ..found.clone()
    }
}

/// Makes `changes` to the occurrence `found`, or to its whole series.
pub fn change(
    object: &CalendarObject,
    found: &Occurrence,
    changes: &Changes,
    scope: Scope,
    me: &[String],
    local: &TimeZone,
) -> CalendarObject {
    let master = object
        .events
        .iter()
        .position(|event| event.recurrence_id.is_none());
    let index = match scope {
        Scope::Series => master.unwrap_or(found.event),
        Scope::Occurrence => found.event,
    };
    let excepted = scope == Scope::Occurrence && found.recurring && Some(index) == master;
    let mut object = match (changes.times, excepted) {
        (None, false) => object.clone(),
        (times, _) => {
            let (start, end, all_day) =
                times.unwrap_or((found.start.datetime(), found.end.datetime(), found.all_day));
            reschedule(object, index, found.key, start, end, all_day, scope, local)
        }
    };
    let target = match excepted {
        true => object.events.len().checked_sub(1),
        false => Some(index),
    };
    if let Some(event) = target.and_then(|target| object.events.get_mut(target)) {
        changes.apply(event, me);
    }
    object
}

pub fn shifted(
    from: DateTime,
    to: DateTime,
    start: DateTime,
    end: DateTime,
) -> (DateTime, DateTime) {
    let delta = from.duration_until(to);
    (
        start.checked_add(delta).unwrap_or(start),
        end.checked_add(delta).unwrap_or(end),
    )
}
