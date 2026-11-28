use std::sync::Arc;

use bande_datetime::{DateFormats, local_zone};
use bande_intents::{
    Address, Done, Effect, Job, Limits, Perform, Plan, Reason, Ref, Refusal, Row, RowKind, Undo,
    Url, Value,
};
use bande_l10n::tr;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{Span, SpanRelativeTo, Zoned};

use super::declared::{
    Calendar, Choice, Create, Event, Open, PutBack, Restore, SetAnswer, Trash, Update, Which,
};
use super::store::{
    Calendars, Held, Seen, TITLE, calendar_of, covers, effect, from_outside, held_at, kept_event,
    meaning, no_calendar, no_event, occurrence_of, place, seen, thing,
};
use super::{DOMAIN, Names, Place};
use crate::edit::{self, Changes, Scope};
use crate::ical::{Alarm, CalendarObject, Duration, Occurrence, Rule, Zones};
use crate::invite;
use crate::offer::DATE_ARGUMENT;
use crate::settings::CalendarSettings;
use crate::store::{CalendarInfo, Library, href_for};

const HOUR: i64 = 1;
const EVERYTHING: [&str; 10] = [
    TITLE,
    "starts",
    "ends",
    "all_day",
    "place",
    "notes",
    "url",
    "repeats",
    "alerts",
    "attendees",
];
const LONGEST_ALERT: i64 = 400 * 86_400;

fn conflict() -> Refusal {
    Refusal::conflict(tr!("The event was changed by something else"))
}

fn left_out_if_unchanged(job: &Job, refusal: Refusal) -> Refusal {
    match refusal.reason {
        Reason::Conflict => job.not_done().err().unwrap_or(refusal),
        _ => refusal,
    }
}

fn read_only(info: &CalendarInfo) -> Refusal {
    Refusal::failed(tr!(
        "The calendar “{calendar}” cannot be changed",
        calendar = info.name.clone()
    ))
}

/// The event that `data` is.
pub(super) fn parsed(data: &str) -> Result<CalendarObject, Refusal> {
    CalendarObject::parse(data)
        .ok()
        .and_then(|objects| objects.into_iter().next())
        .ok_or_else(|| Refusal::failed(tr!("The earlier event cannot be read")))
}

fn start_text(formats: &DateFormats, found: &Occurrence) -> String {
    match found.all_day {
        true => formats.long_date(&found.start),
        false => formats.date_time(&found.start, true),
    }
}

fn end_text(formats: &DateFormats, found: &Occurrence) -> String {
    match found.all_day {
        true => formats.long_date(&found.end.saturating_sub(Span::new().days(1))),
        false => formats.date_time(&found.end, true),
    }
}

/// The event's title as far as the caller may read it.
fn titled(library: &Library, seen: &Seen<'_>, limits: &Limits) -> String {
    let title = seen
        .object
        .events
        .get(seen.found.event)
        .map(|event| event.summary.trim())
        .unwrap_or_default();
    let readable = limits.allows(DOMAIN, Effect::ReadForeign)
        || !from_outside(library, seen.info, seen.object);
    match readable && !title.is_empty() {
        true => title.to_owned(),
        false => tr!("event"),
    }
}

fn rows(title: String, calendar: &CalendarInfo, found: &Occurrence) -> Vec<Row> {
    vec![
        Row::new(RowKind::Thing, tr!("Event"), title),
        Row::new(
            RowKind::Text,
            tr!("Starts"),
            start_text(&DateFormats::from_env(), found),
        ),
        Row::new(
            RowKind::Text,
            tr!("Ends"),
            end_text(&DateFormats::from_env(), found),
        ),
        Row::new(RowKind::Thing, tr!("Calendar"), calendar.name.clone()),
    ]
}

fn guests(object: &CalendarObject) -> Vec<String> {
    let mut addresses: Vec<String> = object
        .events
        .iter()
        .flat_map(invite::invitees)
        .map(|guest| guest.address)
        .collect();
    addresses.sort();
    addresses.dedup();
    addresses
}

fn guest_rows(object: &CalendarObject) -> Vec<Row> {
    guests(object)
        .into_iter()
        .map(|address| Row::new(RowKind::Address, tr!("Guest"), address))
        .collect()
}

fn removed_guest_rows(before: &CalendarObject, after: &CalendarObject) -> Vec<Row> {
    let stay = guests(after);
    guests(before)
        .into_iter()
        .filter(|address| !stay.contains(address))
        .map(|address| Row::new(RowKind::Address, tr!("No longer a guest"), address))
        .collect()
}

fn bare(address: &Address) -> String {
    match address.0.rsplit_once('<') {
        Some((_, rest)) => rest.trim_end_matches('>').to_owned(),
        None => address.0.clone(),
    }
}

fn alarms(alerts: &[Span]) -> Result<Vec<Alarm>, Refusal> {
    alerts
        .iter()
        .map(|span| {
            span.to_duration(SpanRelativeTo::days_are_24_hours())
                .ok()
                .map(|length| length.as_secs())
                .filter(|seconds| (0..=LONGEST_ALERT).contains(seconds))
                .map(|seconds| Alarm::before(Duration::from_seconds(-seconds)))
                .ok_or_else(|| Refusal::invalid("alerts", Span::kind().accepts()))
        })
        .collect()
}

fn rule(text: &str) -> Result<Rule, Refusal> {
    Rule::parse(text, &Zones::default())
        .ok_or_else(|| Refusal::invalid("repeats", vec!["FREQ=WEEKLY;BYDAY=MO".to_owned()]))
}

fn link(text: String) -> Result<String, Refusal> {
    if text.is_empty() {
        return Ok(text);
    }
    Url::decode(zbus::zvariant::Str::from(text).into())
        .map(|url| url.0)
        .ok_or_else(|| Refusal::invalid("url", Url::kind().accepts()))
}

fn first_day(at: &Zoned) -> DateTime {
    at.date().to_datetime(Time::midnight())
}

fn day_after(at: &Zoned) -> DateTime {
    match at.time() == Time::midnight() {
        true => first_day(at),
        false => at
            .date()
            .tomorrow()
            .unwrap_or(at.date())
            .to_datetime(Time::midnight()),
    }
}

fn ends_after(start: DateTime, end: DateTime, all_day: bool) -> Result<(), Refusal> {
    match end > start || end == start && !all_day {
        true => Ok(()),
        false => Err(Refusal::invalid("ends", vec![tr!("after it starts")])),
    }
}

fn zone_of(at: &Zoned) -> TimeZone {
    match at.time_zone().iana_name() {
        Some(_) => at.time_zone().clone(),
        None => local_zone(),
    }
}

/// An event by the ids of its calendar and itself, and what it meant when it was prepared.
pub struct Known {
    held: Held,
    meant: String,
}

impl Known {
    fn of(info: &CalendarInfo, object: &CalendarObject) -> Self {
        Self {
            held: Held {
                calendar: info.id.clone(),
                uid: object.uid().to_owned(),
            },
            meant: meaning(object),
        }
    }

    /// Where it is, if it still means the same.
    fn place(&self, library: &Library) -> Result<Place, Refusal> {
        let calendar = library
            .calendar_index(&self.held.calendar)
            .ok_or_else(no_calendar)?;
        let object = library.calendars[calendar]
            .find(&self.held.uid)
            .ok_or_else(conflict)?;
        let unchanged = library
            .object(calendar, object)
            .is_some_and(|object| meaning(object) == self.meant);
        match unchanged {
            true => Ok(Place {
                calendar,
                object,
                key: None,
            }),
            false => Err(conflict()),
        }
    }

    fn effect(&self, library: &Library) -> Result<Effect, Refusal> {
        let place = self.place(library)?;
        let object = library
            .object(place.calendar, place.object)
            .ok_or_else(conflict)?;
        Ok(effect(&library.calendars[place.calendar].info, object))
    }

    fn reference(&self, names: &Names) -> Ref<Event> {
        names.whole(&self.held.calendar, &self.held.uid)
    }
}

/// What Perform writes, and what must still be there then.
pub struct Edit {
    known: Known,
    earlier: String,
    edited: CalendarObject,
    added: Option<CalendarObject>,
    to: Option<String>,
    shown: Ref<Event>,
}

/// An event that is about to be changed.
struct Subject {
    calendar: usize,
    object: CalendarObject,
    found: Occurrence,
    data: String,
}

fn subject(
    library: &Library,
    names: &Names,
    event: &Ref<Event>,
    limits: &Limits,
    local: &TimeZone,
) -> Result<Subject, Refusal> {
    let place = place(library, names, event, limits)?;
    let seen = seen(library, &place, local)?;
    if seen.info.read_only {
        return Err(read_only(seen.info));
    }
    Ok(Subject {
        calendar: place.calendar,
        data: library.calendars[place.calendar].objects[place.object]
            .data
            .clone(),
        object: seen.object.clone(),
        found: seen.found,
    })
}

impl Subject {
    fn info<'a>(&self, library: &'a Library) -> &'a CalendarInfo {
        &library.calendars[self.calendar].info
    }

    fn seen<'a>(&'a self, library: &'a Library) -> Seen<'a> {
        Seen {
            info: self.info(library),
            object: &self.object,
            found: self.found.clone(),
        }
    }

    fn settled(&self, library: &Library, mut edited: CalendarObject) -> CalendarObject {
        let me = library.me(self.calendar).unwrap_or_default();
        invite::settle_sequence(&self.object, &mut edited, &me);
        edited
    }

    fn edit(
        &self,
        library: &Library,
        edited: CalendarObject,
        added: Option<CalendarObject>,
        shown: Ref<Event>,
        limits: &Limits,
    ) -> Edit {
        let mark = |mut object: CalendarObject| {
            if limits.agent().is_some() {
                object.mark_from_outside();
            }
            object
        };
        Edit {
            known: Known::of(self.info(library), &self.object),
            earlier: self.data.clone(),
            edited: mark(self.settled(library, edited)),
            added: added.map(mark),
            to: None,
            shown,
        }
    }
}

impl Edit {
    fn effects(&self, library: &Library) -> Result<Vec<Effect>, Refusal> {
        let to = self.to.as_deref().unwrap_or(&self.known.held.calendar);
        let index = library.calendar_index(to).ok_or_else(no_calendar)?;
        let info = &library.calendars[index].info;
        let after = std::iter::once(&self.edited)
            .chain(&self.added)
            .map(|object| effect(info, object));
        Ok(vec![after.fold(self.known.effect(library)?, Effect::max)])
    }

    fn undo(&self, names: &Names) -> Result<Undo, Refusal> {
        let Held { calendar, uid } = &self.known.held;
        let event = self.known.reference(names);
        let added = match (&self.to, &self.added) {
            (Some(to), _) => Some(names.whole(to, uid)),
            (None, Some(added)) => Some(names.whole(calendar, added.uid())),
            (None, None) => None,
        };
        let mut undo = Undo::by(PutBack {
            event: event.clone(),
            calendar: Ref::<Calendar>::new(calendar),
            earlier: self.earlier.as_str().into(),
            added: added.clone(),
        })?
        .touching(&event, &EVERYTHING);
        if let Some(added) = &added {
            undo = undo.touching(added, &EVERYTHING);
        }
        Ok(undo)
    }

    fn perform(
        self,
        owner: &Calendars,
        job: &Job,
        result: impl FnOnce(&Library, &Names) -> Result<Event, Refusal> + Send + 'static,
    ) -> Result<Done<Event>, Refusal> {
        let edit = Arc::new(self);
        let now = Arc::clone(&edit);
        let effects = owner.read(move |library| now.effects(library))?;
        job.still(&effects)?;
        let undo = edit.undo(&owner.names)?;
        job.keep(undo.clone())?;
        let names = Arc::clone(&owner.names);
        let event = owner
            .change(edit.held(), move |library| {
                edit.write(library)?;
                result(library, &names)
            })
            .map_err(|refusal| left_out_if_unchanged(job, refusal))?;
        Ok(Done::undone_by(event, undo))
    }

    fn held(&self) -> Vec<Held> {
        let Held { calendar, uid } = &self.known.held;
        let moved = self.to.iter().map(|to| Held {
            calendar: to.clone(),
            uid: uid.clone(),
        });
        let added = self.added.iter().map(|added| Held {
            calendar: calendar.clone(),
            uid: added.uid().to_owned(),
        });
        std::iter::once(self.known.held.clone())
            .chain(moved)
            .chain(added)
            .collect()
    }

    fn write(&self, library: &mut Library) -> Result<(), Refusal> {
        let calendar = self.known.place(library)?.calendar;
        let info = &library.calendars[calendar].info;
        if info.read_only {
            return Err(read_only(info));
        }
        let to = match &self.to {
            Some(id) => {
                let to = library.calendar_index(id).ok_or_else(no_calendar)?;
                let info = &library.calendars[to].info;
                if info.read_only {
                    return Err(read_only(info));
                }
                if library.calendars[to].find(&self.known.held.uid).is_some() {
                    return Err(conflict());
                }
                Some(to)
            }
            None => None,
        };
        library.at_once(|library| {
            if let Some(added) = &self.added {
                library
                    .put_object(calendar, added.clone())
                    .ok_or_else(conflict)?;
            }
            library
                .put_object(to.unwrap_or(calendar), self.edited.clone())
                .ok_or_else(conflict)?;
            if to.is_some()
                && let Some(object) = library.calendars[calendar].find(&self.known.held.uid)
            {
                library.remove_object(calendar, object);
            }
            Ok(())
        })
    }
}

fn shown(
    event: Ref<Event>,
) -> impl FnOnce(&Library, &Names) -> Result<Event, Refusal> + Send + 'static {
    move |library, names| {
        let place = names.place(library, &event).ok_or_else(no_event)?;
        let seen = seen(library, &place, &local_zone())?;
        Ok(thing(library, names, &seen))
    }
}

/// A new event and where it goes.
pub struct New {
    calendar: String,
    object: CalendarObject,
}

impl Create {
    fn object(&self) -> Result<CalendarObject, Refusal> {
        let zone = zone_of(&self.starts);
        let (start, end) = match self.all_day {
            true => {
                let start = first_day(&self.starts);
                let end = match &self.ends {
                    Some(ends) => day_after(ends),
                    None => start
                        .date()
                        .tomorrow()
                        .unwrap_or(start.date())
                        .to_datetime(Time::midnight()),
                };
                (start, end)
            }
            false => {
                let starts = self.starts.with_time_zone(zone.clone());
                let ends = match &self.ends {
                    Some(ends) => ends.with_time_zone(zone.clone()),
                    None => starts.saturating_add(Span::new().hours(HOUR)),
                };
                if ends < starts {
                    return Err(Refusal::invalid("ends", vec![tr!("after it starts")]));
                }
                (starts.datetime(), ends.datetime())
            }
        };
        ends_after(start, end, self.all_day)?;
        let mut object = edit::new_event(start, end, self.all_day, self.title.0.trim(), &zone);
        let settings = CalendarSettings::current();
        let alert = match self.all_day {
            true => settings.all_day_alert,
            false => settings.timed_alert,
        };
        let event = object.events.first_mut().ok_or_else(no_event)?;
        event.alarms = match &self.alerts {
            Some(alerts) => alarms(&alerts.0)?,
            None => alert.alarms(&[]),
        };
        event.rule = self
            .repeats
            .as_ref()
            .map(|text| rule(&text.0))
            .transpose()?;
        for (text, given) in [
            (&mut event.location, &self.place.as_ref().map(|it| &it.0)),
            (&mut event.description, &self.notes.as_ref().map(|it| &it.0)),
            (&mut event.url, &self.url.as_ref().map(|it| &it.0)),
        ] {
            if let Some(given) = given {
                text.clone_from(given);
            }
        }
        Ok(object)
    }
}

fn target(
    library: &Library,
    asked: Option<&Ref<Calendar>>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    let index = match asked {
        Some(calendar) => calendar_of(library, calendar, limits)?,
        None => library
            .default_calendar(&CalendarSettings::current().default_calendar, None)
            .filter(|index| covers(limits, &library.calendars[*index].info))
            .or_else(|| {
                library
                    .writable()
                    .find(|(_, calendar)| covers(limits, &calendar.info))
                    .map(|(index, _)| index)
            })
            .ok_or_else(no_calendar)?,
    };
    let info = &library.calendars[index].info;
    match info.read_only {
        true => Err(read_only(info)),
        false => Ok(index),
    }
}

fn organizer(library: &Library, calendar: usize) -> Result<Vec<String>, Refusal> {
    library.me(calendar).ok_or_else(|| {
        Refusal::failed(tr!(
            "People can be invited only to events in the calendar of an account"
        ))
    })
}

impl Perform<Calendars> for Create {
    type Prepared = New;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<New>, Refusal> {
        let mut object = self.object()?;
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let index = target(library, self.calendar.as_ref(), &limits)?;
            if !self.attendees.0.is_empty() {
                let me = organizer(library, index)?;
                let guests: Vec<String> = self.attendees.0.iter().map(bare).collect();
                if let Some(event) = object.events.first_mut() {
                    invite::set_guests(event, &me, &guests);
                }
            }
            if limits.agent().is_some() {
                object.mark_from_outside();
            }
            let info = &library.calendars[index].info;
            let found = occurrence_of(&object, None, &local_zone())
                .ok_or_else(|| Refusal::invalid("starts", Zoned::kind().accepts()))?;
            let title = self.title.0.trim().to_owned();
            let mut rows = rows(title.clone(), info, &found);
            for (label, text) in [
                (tr!("Place"), self.place.map(|it| it.0)),
                (tr!("Link"), self.url.map(|it| it.0)),
                (tr!("Repeats"), self.repeats.map(|it| it.0)),
                (tr!("Notes"), self.notes.map(|it| it.0)),
                (tr!("Alerts"), self.alerts.map(|it| alert_text(&it.0))),
            ] {
                rows.extend(text.map(|text| Row::new(RowKind::Text, label, text)));
            }
            rows.extend(guest_rows(&object));
            Ok(Plan {
                effects: vec![effect(info, &object)],
                summary: tr!(
                    "New event: {title}, {start}",
                    title = title,
                    start = start_text(&DateFormats::from_env(), &found)
                ),
                rows,
                references: vec![names.whole(&info.id, object.uid()).to_string()],
                prepared: New {
                    calendar: info.id.clone(),
                    object,
                },
            })
        })
    }

    fn perform(new: New, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        let (id, object) = (new.calendar.clone(), new.object.clone());
        let effects = owner.read(move |library| {
            let index = library.calendar_index(&id).ok_or_else(no_calendar)?;
            Ok(vec![effect(&library.calendars[index].info, &object)])
        })?;
        job.still(&effects)?;
        let event = owner.names.whole(&new.calendar, new.object.uid());
        let undo = Undo::by(Trash {
            event: event.clone(),
            span: Some(Which::All),
        })?
        .touching(&event, &EVERYTHING);
        job.keep(undo.clone())?;
        let held = Held {
            calendar: new.calendar.clone(),
            uid: new.object.uid().to_owned(),
        };
        let names = Arc::clone(&owner.names);
        let made = owner.change(vec![held], move |library| {
            let index = library
                .calendar_index(&new.calendar)
                .ok_or_else(no_calendar)?;
            library.put_object(index, new.object).ok_or_else(conflict)?;
            shown(event)(library, &names)
        })?;
        Ok(Done::undone_by(made, undo))
    }
}

impl Update {
    fn times(
        &self,
        found: &Occurrence,
        local: &TimeZone,
    ) -> Result<Option<(DateTime, DateTime, bool)>, Refusal> {
        let all_day = self.all_day.unwrap_or(found.all_day);
        if self.starts.is_none() && self.ends.is_none() && all_day == found.all_day {
            return Ok(None);
        }
        let wall = |at: &Zoned| match all_day {
            true => first_day(at),
            false => at.with_time_zone(local.clone()).datetime(),
        };
        let start = self
            .starts
            .as_ref()
            .map_or_else(|| wall(&found.start), wall);
        let end = match &self.ends {
            Some(ends) if all_day => day_after(ends),
            Some(ends) => wall(ends),
            None if all_day != found.all_day && all_day => {
                start.checked_add(Span::new().days(1)).unwrap_or(start)
            }
            None if all_day != found.all_day => {
                start.checked_add(Span::new().hours(HOUR)).unwrap_or(start)
            }
            None => {
                let length = found.start.datetime().duration_until(found.end.datetime());
                start.checked_add(length).unwrap_or(start)
            }
        };
        ends_after(start, end, all_day)?;
        Ok(Some((start, end, all_day)))
    }

    fn changes(&self, found: &Occurrence, local: &TimeZone) -> Result<Changes, Refusal> {
        Ok(Changes {
            title: self.title.as_ref().map(|it| it.0.trim().to_owned()),
            place: self.place.as_ref().map(|it| it.0.clone()),
            notes: self.notes.as_ref().map(|it| it.0.clone()),
            url: self.url.as_ref().map(|it| link(it.0.clone())).transpose()?,
            times: self.times(found, local)?,
            rule: match self.repeats.as_ref().map(|it| it.0.trim()) {
                None => None,
                Some("") => Some(None),
                Some(text) => Some(Some(rule(text)?)),
            },
            alarms: self
                .alerts
                .as_ref()
                .map(|alerts| alarms(&alerts.0))
                .transpose()?,
            guests: self
                .attendees
                .as_ref()
                .map(|guests| guests.0.iter().map(bare).collect()),
        })
    }

    fn edit(
        &self,
        subject: &Subject,
        library: &Library,
        names: &Names,
        limits: &Limits,
        local: &TimeZone,
    ) -> Result<Edit, Refusal> {
        let recurring = subject.found.recurring;
        let which = match recurring {
            true => self.span.unwrap_or(Which::This),
            false => Which::All,
        };
        let found = match which {
            Which::This => subject.found.clone(),
            Which::ThisAndFollowing | Which::All => {
                edit::regular(&subject.object, &subject.found, local)
            }
        };
        let changes = self.changes(&found, local)?;
        let to = match &self.calendar {
            Some(calendar) => Some(target(library, Some(calendar), limits)?)
                .filter(|calendar| *calendar != subject.calendar),
            None => None,
        };
        let home = to.unwrap_or(subject.calendar);
        let me = match changes.guests.as_deref() {
            Some([_, ..]) => organizer(library, home)?,
            _ => library.me(home).unwrap_or_default(),
        };
        let id = subject.info(library).id.as_str();
        if which == Which::This && changes.rule.is_some() {
            return Err(Refusal::invalid(
                "span",
                vec!["this-and-following".to_owned(), "all".to_owned()],
            ));
        }
        let change = |object: &CalendarObject, found: &Occurrence, scope| {
            edit::change(object, found, &changes, scope, &me, local)
        };
        let parts = match which {
            Which::ThisAndFollowing => edit::split(&subject.object, subject.found.key, local),
            Which::This | Which::All => None,
        };
        let scope = match which {
            Which::This => Scope::Occurrence,
            Which::ThisAndFollowing | Which::All => Scope::Series,
        };
        let mut made = match parts {
            Some((earlier, later)) => {
                let first =
                    occurrence_of(&later, Some(subject.found.key), local).ok_or_else(no_event)?;
                let is_changed = later
                    .events
                    .get(first.event)
                    .is_some_and(|event| event.recurrence_id.is_some());
                let mut later = change(&later, &first, Scope::Series);
                match (is_changed, changes.times) {
                    (false, _) => {}
                    (true, None) => later = change(&later, &first, Scope::Occurrence),
                    (true, Some(_)) => {
                        later.events.remove(first.event);
                    }
                }
                let shown = names.whole(id, later.uid());
                subject.edit(library, earlier, Some(later), shown, limits)
            }
            None => {
                let edited = change(&subject.object, &found, scope);
                let shown = match which {
                    Which::This => names.reference(id, &edited, &subject.found),
                    _ => names.whole(id, edited.uid()),
                };
                subject.edit(library, edited, None, shown, limits)
            }
        };
        if let Some(to) = to {
            if recurring && which != Which::All {
                return Err(Refusal::invalid("span", vec!["all".to_owned()]));
            }
            let to = &library.calendars[to];
            if to.find(subject.object.uid()).is_some() {
                return Err(Refusal::failed(tr!(
                    "The event is in that calendar already"
                )));
            }
            made.shown = names.whole(&to.info.id, subject.object.uid());
            made.to = Some(to.info.id.clone());
        }
        Ok(made)
    }

    fn rows(&self) -> Vec<Row> {
        let formats = DateFormats::from_env();
        let time = |at: &Option<Zoned>| at.as_ref().map(|at| formats.date_time(at, true));
        [
            (tr!("New title"), self.title.as_ref().map(|it| it.0.clone())),
            (tr!("New start"), time(&self.starts)),
            (tr!("New end"), time(&self.ends)),
            (tr!("Place"), self.place.as_ref().map(|it| it.0.clone())),
            (tr!("Link"), self.url.as_ref().map(|it| it.0.clone())),
            (tr!("Repeats"), self.repeats.as_ref().map(|it| it.0.clone())),
            (tr!("Notes"), self.notes.as_ref().map(|it| it.0.clone())),
            (
                tr!("Alerts"),
                self.alerts.as_ref().map(|it| alert_text(&it.0)),
            ),
            (tr!("Whole days"), self.all_day.map(yes_no)),
        ]
        .into_iter()
        .filter_map(|(label, text)| Some(Row::new(RowKind::Text, label, text?)))
        .collect()
    }
}

fn alert_text(alerts: &[Span]) -> String {
    match alerts.is_empty() {
        true => tr!("None"),
        false => alerts
            .iter()
            .map(|span| tr!("{length} before", length = span.to_string()))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn yes_no(on: bool) -> String {
    match on {
        true => tr!("Yes"),
        false => tr!("No"),
    }
}

fn which_row(subject: &Subject, span: Option<Which>) -> Option<Row> {
    let text = match (subject.found.recurring, span.unwrap_or(Which::This)) {
        (false, _) => return None,
        (true, Which::This) => tr!("Only this event"),
        (true, Which::ThisAndFollowing) => tr!("This and all following events"),
        (true, Which::All) => tr!("All events of the series"),
    };
    Some(Row::new(RowKind::Text, tr!("Which"), text))
}

impl Perform<Calendars> for Update {
    type Prepared = Edit;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Edit>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let local = local_zone();
            let subject = subject(library, &names, &self.event, &limits, &local)?;
            let edit = self.edit(&subject, library, &names, &limits, &local)?;
            let seen = subject.seen(library);
            let title = titled(library, &seen, &limits);
            let mut rows = rows(title.clone(), seen.info, &seen.found);
            rows.extend(which_row(&subject, self.span));
            rows.extend(self.rows());
            if let Some(to) = &edit.to
                && let Some(index) = library.calendar_index(to)
            {
                let name = library.calendars[index].info.name.clone();
                rows.push(Row::new(RowKind::Thing, tr!("New calendar"), name));
            }
            let after = edit.added.as_ref().unwrap_or(&edit.edited);
            rows.extend(guest_rows(after));
            rows.extend(removed_guest_rows(&subject.object, after));
            Ok(Plan {
                effects: edit.effects(library)?,
                summary: tr!("Change “{title}”", title = title),
                rows,
                references: vec![self.event.to_string()],
                prepared: edit,
            })
        })
    }

    fn perform(edit: Edit, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        let event = edit.shown.clone();
        edit.perform(owner, job, shown(event))
    }
}

/// What Trash removes.
pub enum Removal {
    Whole(Known),
    Part(Box<Edit>),
}

impl Perform<Calendars> for Trash {
    type Prepared = Removal;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Removal>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let local = local_zone();
            let subject = subject(library, &names, &self.event, &limits, &local)?;
            let seen = subject.seen(library);
            let key = subject.found.key;
            let rest = match (subject.found.recurring, self.span.unwrap_or(Which::This)) {
                (true, Which::This) => {
                    edit::remove_occurrence(&subject.object, key, Scope::Occurrence)
                }
                (true, Which::ThisAndFollowing) => {
                    edit::split(&subject.object, key, &local).map(|(earlier, _)| earlier)
                }
                (true, Which::All) | (false, _) => None,
            };
            let title = titled(library, &seen, &limits);
            let mut rows = rows(title.clone(), seen.info, &seen.found);
            rows.extend(which_row(&subject, self.span));
            rows.extend(guest_rows(&subject.object));
            let rest = rest.filter(|rest| rest.first_key(&local).is_some());
            let removal = match rest {
                Some(rest) => {
                    let whole = names.whole(&seen.info.id, subject.object.uid());
                    Removal::Part(Box::new(subject.edit(library, rest, None, whole, &limits)))
                }
                None => Removal::Whole(Known::of(seen.info, &subject.object)),
            };
            Ok(Plan {
                effects: vec![effect(seen.info, &subject.object)],
                summary: tr!("Remove “{title}”", title = title),
                rows,
                references: vec![self.event.to_string()],
                prepared: removal,
            })
        })
    }

    fn perform(removal: Removal, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        match removal {
            Removal::Whole(known) => known.remove(owner, job),
            Removal::Part(edit) => {
                let event = edit.shown.clone();
                (*edit).perform(owner, job, shown(event))
            }
        }
    }
}

impl Known {
    fn remove(self, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        let known = Arc::new(self);
        let now = Arc::clone(&known);
        job.still(&[owner.read(move |library| now.effect(library))?])?;
        let event = known.reference(&owner.names);
        let undo = Undo::by(Restore {
            event: event.clone(),
        })?
        .touching(&event, &EVERYTHING);
        job.keep(undo.clone())?;
        let names = Arc::clone(&owner.names);
        let removed = owner
            .change(vec![known.held.clone()], move |library| {
                let place = known.place(library)?;
                let info = &library.calendars[place.calendar].info;
                if info.read_only {
                    return Err(read_only(info));
                }
                let removed = thing(library, &names, &seen(library, &place, &local_zone())?);
                library
                    .trash_object(place.calendar, place.object)
                    .map_err(|error| Refusal::failed(error.to_string()))?;
                Ok(removed)
            })
            .map_err(|refusal| left_out_if_unchanged(job, refusal))?;
        Ok(Done::undone_by(removed, undo))
    }
}

/// A removed event, as it was kept.
pub struct Back {
    event: Ref<Event>,
    calendar: String,
    data: String,
    uid: String,
}

impl Perform<Calendars> for Restore {
    type Prepared = Back;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Back>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let kept = kept_event(library, &names, &self.event, &limits)?;
            let seen = Seen {
                info: &library.calendars[kept.calendar].info,
                found: occurrence_of(&kept.object, None, &local_zone()).ok_or_else(no_event)?,
                object: &kept.object,
            };
            let title = titled(library, &seen, &limits);
            let mut rows = rows(title.clone(), seen.info, &seen.found);
            rows.extend(guest_rows(&kept.object));
            Ok(Plan {
                effects: vec![effect(seen.info, &kept.object)],
                summary: tr!("Bring back “{title}”", title = title),
                rows,
                references: vec![self.event.to_string()],
                prepared: Back {
                    event: names.whole(&seen.info.id, kept.object.uid()),
                    calendar: seen.info.id.clone(),
                    uid: kept.object.uid().to_owned(),
                    data: kept.data,
                },
            })
        })
    }

    fn perform(back: Back, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        let names = Arc::clone(&owner.names);
        let event = back.event.clone();
        let kept = move |library: &Library| {
            kept_event(library, &names, &event, &Limits::default()).map_err(|_| conflict())
        };
        let same = kept.clone();
        let effects = owner.read(move |library| {
            let kept = same(library)?;
            Ok(vec![effect(
                &library.calendars[kept.calendar].info,
                &kept.object,
            )])
        })?;
        job.still(&effects)?;
        let undo = Undo::by(Trash {
            event: back.event.clone(),
            span: Some(Which::All),
        })?
        .touching(&back.event, &EVERYTHING);
        job.keep(undo.clone())?;
        let held = Held {
            calendar: back.calendar,
            uid: back.uid,
        };
        let names = Arc::clone(&owner.names);
        let made = owner.change(vec![held], move |library| {
            let kept = kept(library)?;
            if kept.data != back.data {
                return Err(conflict());
            }
            let id = library.calendars[kept.calendar].info.id.clone();
            library
                .restore(kept.calendar, &kept.href, kept.data)
                .ok_or_else(conflict)?;
            if let Some(error) = library.take_unsaved() {
                return Err(Refusal::failed(error));
            }
            if let Err(error) = library.trash.forget(&id, &kept.href) {
                tracing::warn!("cannot forget what was brought back: {error}");
            }
            shown(back.event)(library, &names)
        })?;
        Ok(Done::undone_by(made, undo))
    }
}

impl Perform<Calendars> for PutBack {
    type Prepared = Self;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Self>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let effects = self.effects(library, &names, &limits)?;
            let object = parsed(&self.earlier.0)?;
            let index = calendar_of(library, &self.calendar, &limits)?;
            let seen = Seen {
                info: &library.calendars[index].info,
                found: occurrence_of(&object, None, &local_zone()).ok_or_else(no_event)?,
                object: &object,
            };
            let title = titled(library, &seen, &limits);
            let mut rows = rows(title.clone(), seen.info, &seen.found);
            rows.extend(guest_rows(&object));
            Ok(Plan {
                effects,
                summary: tr!("Change “{title}” back", title = title),
                rows,
                references: vec![self.event.to_string()],
                prepared: self,
            })
        })
    }

    fn perform(change: Self, owner: &Calendars, job: &Job) -> Result<Done<Event>, Refusal> {
        let change = Arc::new(change);
        let (names, asked) = (Arc::clone(&owner.names), Arc::clone(&change));
        let (effects, held) = owner.read(move |library| {
            let effects = asked.effects(library, &names, &Limits::default())?;
            let added = asked
                .added
                .as_ref()
                .and_then(|added| held_at(library, &names, added));
            let mut held = vec![Held {
                calendar: asked.calendar.token().to_owned(),
                uid: parsed(&asked.earlier.0)?.uid().to_owned(),
            }];
            held.extend(added);
            Ok((effects, held))
        })?;
        job.still(&effects)?;
        let names = Arc::clone(&owner.names);
        let event = owner.change(held, move |library| {
            change.write(library, &names)?;
            shown(change.event.clone())(library, &names)
        })?;
        Ok(Done::new(event))
    }
}

impl PutBack {
    fn effects(
        &self,
        library: &Library,
        names: &Names,
        limits: &Limits,
    ) -> Result<Vec<Effect>, Refusal> {
        let index = calendar_of(library, &self.calendar, limits)?;
        let info = &library.calendars[index].info;
        if info.read_only {
            return Err(read_only(info));
        }
        let mut strongest = effect(info, &parsed(&self.earlier.0)?);
        for event in std::iter::once(&self.event).chain(&self.added) {
            if let Some(place) = names.place(library, event)
                && let Some(object) = library.object(place.calendar, place.object)
            {
                let info = &library.calendars[place.calendar].info;
                strongest = strongest.max(effect(info, object));
            }
        }
        Ok(vec![strongest])
    }

    fn write(&self, library: &mut Library, names: &Names) -> Result<(), Refusal> {
        let earlier = parsed(&self.earlier.0)?;
        let index = library
            .calendar_index(self.calendar.token())
            .ok_or_else(no_calendar)?;
        let calendar = &library.calendars[index];
        let href = calendar
            .objects
            .iter()
            .find(|stored| {
                stored
                    .parsed
                    .as_ref()
                    .is_some_and(|object| object.uid() == earlier.uid())
            })
            .map_or_else(
                || href_for(&calendar.info, earlier.uid()),
                |stored| stored.href.clone(),
            );
        library.at_once(|library| {
            library
                .restore(index, &href, self.earlier.0.clone())
                .ok_or_else(conflict)?;
            let added = self.added.as_ref();
            if let Some(place) = added.and_then(|added| names.place(library, added)) {
                library.remove_object(place.calendar, place.object);
            }
            Ok(())
        })
    }
}

/// An answer and the invitation it is to.
pub struct Answered {
    known: Known,
    object: CalendarObject,
    shown: Ref<Event>,
}

impl Perform<Calendars> for SetAnswer {
    type Prepared = Answered;
    type Output = Event;

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Answered>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let subject = subject(library, &names, &self.event, &limits, &local_zone())?;
            let seen = subject.seen(library);
            let me = library.me(subject.calendar).unwrap_or_default();
            let invited = subject
                .object
                .events
                .iter()
                .any(|event| invite::my_answer(event, &me).is_some());
            if !invited {
                return Err(Refusal::failed(tr!("This event is not an invitation")));
            }
            let (answer, word) = match self.answer {
                Choice::Accept => (invite::Answer::Accepted, tr!("Accept")),
                Choice::Tentative => (invite::Answer::Tentative, tr!("Maybe")),
                Choice::Decline => (invite::Answer::Declined, tr!("Decline")),
            };
            let title = titled(library, &seen, &limits);
            let mut rows = rows(title.clone(), seen.info, &seen.found);
            rows.push(Row::new(RowKind::Text, tr!("Answer"), word.clone()));
            rows.extend(guest_rows(&subject.object));
            Ok(Plan {
                effects: vec![Effect::Send],
                summary: tr!("{answer}: {title}", answer = word, title = title),
                rows,
                references: vec![self.event.to_string()],
                prepared: Answered {
                    known: Known::of(seen.info, &subject.object),
                    object: invite::answer(&subject.object, &me, answer),
                    shown: self.event,
                },
            })
        })
    }

    fn perform(answered: Answered, owner: &Calendars, _job: &Job) -> Result<Done<Event>, Refusal> {
        let names = Arc::clone(&owner.names);
        let event = owner.change(vec![answered.known.held.clone()], move |library| {
            let place = answered.known.place(library)?;
            library
                .put_object(place.calendar, answered.object)
                .ok_or_else(conflict)?;
            shown(answered.shown)(library, &names)
        })?;
        Ok(Done::new(event))
    }
}

/// What to show.
pub enum Page {
    Event(Ref<Event>),
    Day(Date),
}

impl Perform<Calendars> for Open {
    type Prepared = Page;
    type Output = ();

    fn prepare(self, owner: &Calendars, limits: &Limits) -> Result<Plan<Page>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let (page, title, references) = match (self.event, self.date) {
                (Some(event), None) => {
                    let place = place(library, &names, &event, &limits)?;
                    let seen = seen(library, &place, &local_zone())?;
                    let references = vec![event.to_string()];
                    (
                        Page::Event(event),
                        titled(library, &seen, &limits),
                        references,
                    )
                }
                (None, Some(day)) => {
                    let formats = DateFormats::from_env();
                    let shown = day
                        .to_zoned(local_zone())
                        .map_or_else(|_| day.to_string(), |at| formats.long_date(&at));
                    (Page::Day(day), shown, Vec::new())
                }
                _ => {
                    return Err(Refusal::invalid(
                        "event",
                        vec!["event".to_owned(), "date".to_owned()],
                    ));
                }
            };
            Ok(Plan {
                effects: vec![Effect::Show],
                summary: tr!("Show {title} in Calendar", title = title.clone()),
                rows: vec![Row::new(RowKind::Text, tr!("Shows"), title)],
                references,
                prepared: page,
            })
        })
    }

    fn perform(page: Page, owner: &Calendars, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.program.launch(vec![match page {
            Page::Event(event) => event.to_string(),
            Page::Day(day) => format!("{DATE_ARGUMENT}{day}"),
        }])?;
        Ok(Done::new(()))
    }
}
