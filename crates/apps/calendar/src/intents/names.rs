use std::collections::HashMap;
use std::io;
use std::sync::{Mutex, PoisonError};

use bande_dav::{Pending, References};
use bande_intents::Ref;
use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use super::declared::Event;
use crate::ical::{CalendarObject, InstanceKey, Moment, Occurrence};
use crate::store::{BIRTHDAYS_CALENDAR, Library, data_dir};

const REMEMBERED: usize = 20_000;
const DAY: SignedDuration = SignedDuration::from_hours(48);
const DATE: &str = "%Y%m%d";
const FLOATING: &str = "%Y%m%dT%H%M%S";
const INSTANT: &str = "%Y%m%dT%H%M%SZ";

/// Where an event is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    pub calendar: usize,
    pub object: usize,
    pub key: Option<InstanceKey>,
}

/// The references of events, which tell nothing about them.
pub struct Names {
    references: References,
    known: Mutex<HashMap<String, (String, String)>>,
}

fn key_text(key: InstanceKey) -> String {
    match key {
        InstanceKey::Date(day) => day.strftime(DATE).to_string(),
        InstanceKey::Floating(at) => at.strftime(FLOATING).to_string(),
        InstanceKey::Instant(at) => at.strftime(INSTANT).to_string(),
    }
}

fn key_of(text: &str) -> Option<InstanceKey> {
    if !text.contains('T') {
        return Date::strptime(DATE, text).ok().map(InstanceKey::Date);
    }
    match text.strip_suffix('Z') {
        Some(wall) => {
            let wall = DateTime::strptime(FLOATING, wall).ok()?;
            let at = wall.to_zoned(TimeZone::UTC).ok()?.timestamp();
            Some(InstanceKey::Instant(at))
        }
        None => DateTime::strptime(FLOATING, text)
            .ok()
            .map(InstanceKey::Floating),
    }
}

fn around(
    object: &CalendarObject,
    start: Timestamp,
    end: Timestamp,
    local: &TimeZone,
) -> Vec<Occurrence> {
    object.occurrences(
        start.saturating_sub(DAY).unwrap_or(Timestamp::MIN),
        end.saturating_add(DAY).unwrap_or(Timestamp::MAX),
        local,
    )
}

fn parts(token: &str) -> (&str, Option<InstanceKey>) {
    match token.split_once('-') {
        Some((token, key)) => (token, key_of(key)),
        None => (token, None),
    }
}

/// The event of `object` at `key`, or its first.
pub fn occurrence(
    object: &CalendarObject,
    key: Option<InstanceKey>,
    local: &TimeZone,
) -> Option<Occurrence> {
    let Some(key) = key else {
        let first = object.master().or(object.events.first())?;
        let (start, end) = (first.start.timestamp(local), first.end.timestamp(local));
        return around(object, start, end, local).into_iter().next();
    };
    let moved = object
        .events
        .iter()
        .find(|event| event.recurrence_id.as_ref().unwrap_or(&event.start).key() == key);
    let (start, end) = match moved {
        Some(event) => (event.start.timestamp(local), event.end.timestamp(local)),
        None => {
            let at = match key {
                InstanceKey::Date(day) => Moment::Date(day).timestamp(local),
                InstanceKey::Floating(at) => Moment::Floating(at).timestamp(local),
                InstanceKey::Instant(at) => at,
            };
            (at, at)
        }
    };
    around(object, start, end, local)
        .into_iter()
        .find(|found| found.key == key)
}

impl Names {
    pub fn open() -> io::Result<Self> {
        Ok(Self {
            references: References::of(&data_dir())?,
            known: Mutex::default(),
        })
    }

    fn token(&self, calendar: &str, uid: &str) -> String {
        let token = self.references.token(calendar, uid);
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.len() >= REMEMBERED {
            known.clear();
        }
        known.insert(token.clone(), (calendar.to_owned(), uid.to_owned()));
        token
    }

    /// The reference of a whole event.
    pub fn whole(&self, calendar: &str, uid: &str) -> Ref<Event> {
        Ref::new(&self.token(calendar, uid))
    }

    /// The reference of one event of `object`.
    pub fn reference(
        &self,
        calendar: &str,
        object: &CalendarObject,
        found: &Occurrence,
    ) -> Ref<Event> {
        let token = self.token(calendar, object.uid());
        match found.recurring || object.events.len() > 1 {
            true => Ref::new(&format!("{token}-{}", key_text(found.key))),
            false => Ref::new(&token),
        }
    }

    /// The id of the calendar of the event that `reference` names, and the event.
    pub fn found(
        &self,
        library: &Library,
        reference: &str,
        local: &TimeZone,
    ) -> Option<(String, Occurrence)> {
        let place = self.place(library, &Ref::parse(reference)?)?;
        let object = library.object(place.calendar, place.object)?;
        let id = library.calendars[place.calendar].info.id.clone();
        Some((id, occurrence(object, place.key, local)?))
    }

    /// The reference of the event of `object` at `key`.
    pub fn reference_at(
        &self,
        calendar: &str,
        object: &CalendarObject,
        key: InstanceKey,
        local: &TimeZone,
    ) -> Option<String> {
        let found = occurrence(object, Some(key), local)?;
        Some(self.reference(calendar, object, &found).to_string())
    }

    /// Where the event is, if it is in a calendar other programs may know.
    pub fn place(&self, library: &Library, reference: &Ref<Event>) -> Option<Place> {
        let (token, key) = parts(reference.token());
        let known = self
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(token)
            .cloned();
        if let Some((calendar, uid)) = known {
            let calendar = library.calendar_index(&calendar)?;
            let object = library.calendars[calendar].find(&uid)?;
            return Some(Place {
                calendar,
                object,
                key,
            });
        }
        for (calendar, kept) in library.calendars.iter().enumerate() {
            if kept.info.id == BIRTHDAYS_CALENDAR {
                continue;
            }
            for (object, stored) in kept.objects.iter().enumerate() {
                let Some(parsed) = stored
                    .parsed
                    .as_ref()
                    .filter(|_| stored.pending != Some(Pending::Delete))
                else {
                    continue;
                };
                if self.token(&kept.info.id, parsed.uid()) == token {
                    return Some(Place {
                        calendar,
                        object,
                        key,
                    });
                }
            }
        }
        None
    }

    /// Whether `reference` names the event with `uid` that was in `calendar`.
    pub fn names(&self, reference: &Ref<Event>, calendar: &str, uid: &str) -> bool {
        self.references.token(calendar, uid) == parts(reference.token()).0
    }
}
