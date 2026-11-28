use std::sync::Arc;

use bande_datetime::local_zone;
use bande_dav::Pending;
use bande_intents::{Effect, Find, Found, Limits, Ref, Refusal};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

use super::declared::{Calendar, Event, Find as FindEvents, FindCalendar};
use super::store::{
    Calendars, Seen, answered, calendar_of, calendar_ref, covers, from_outside, kept, occurrence_of,
};
use super::{DOMAIN, Names};
use crate::ical::{CalendarObject, Occurrence};
use crate::store::{Library, Stored};

const MOST: usize = bande_intents::IN_SET + 1;
const TWO_YEARS: SignedDuration = SignedDuration::from_hours(24 * 366 * 2);

struct Search {
    words: Vec<String>,
    after: Option<Timestamp>,
    before: Option<Timestamp>,
    asked: FindEvents,
    foreign: bool,
    local: TimeZone,
}

fn words(text: Option<&str>) -> Vec<String> {
    text.unwrap_or_default()
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

impl Search {
    /// Whether the event fits, and whether text of someone else was needed to tell.
    fn fits(&self, library: &Library, seen: &Seen<'_>) -> Option<bool> {
        let event = seen.object.events.get(seen.found.event)?;
        if self.asked.answer.is_some() && answered(library, seen.info, event) != self.asked.answer {
            return None;
        }
        let outside = from_outside(library, seen.info, seen.object);
        let own = match outside {
            true => String::new(),
            false => event.summary.to_lowercase(),
        };
        if self.words.iter().all(|word| own.contains(word)) {
            return Some(false);
        }
        let guests = crate::invite::invitees(event);
        let mut texts = vec![
            event.summary.to_lowercase(),
            event.location.to_lowercase(),
            event.description.to_lowercase(),
        ];
        for guest in guests {
            texts.push(guest.name.to_lowercase());
            texts.push(guest.address.to_lowercase());
        }
        let matched = self
            .words
            .iter()
            .all(|word| texts.iter().any(|text| text.contains(word)));
        (self.foreign && matched).then_some(true)
    }

    fn in_window(&self, start: Timestamp) -> bool {
        self.after.is_none_or(|after| start >= after)
            && self.before.is_none_or(|before| start < before)
    }

    fn occurrences(&self, stored: &Stored) -> Vec<Occurrence> {
        let later = |at: Timestamp| at.saturating_add(TWO_YEARS).unwrap_or(Timestamp::MAX);
        let earlier = |at: Timestamp| at.saturating_sub(TWO_YEARS).unwrap_or(Timestamp::MIN);
        let (from, to) = match (self.after, self.before) {
            (Some(after), Some(before)) => (after, before),
            (Some(after), None) => (after, later(after)),
            (None, Some(before)) => (earlier(before), before),
            (None, None) => return self.next(stored).into_iter().collect(),
        };
        stored
            .occurrences(from, to, &self.local)
            .into_iter()
            .filter(|found| self.in_window(found.start.timestamp()))
            .collect()
    }

    fn next(&self, stored: &Stored) -> Option<Occurrence> {
        let object = stored.parsed.as_ref()?;
        let first = occurrence_of(object, None, &self.local)?;
        if !first.recurring {
            return Some(first);
        }
        let now = Timestamp::now();
        let around = object.occurrences(
            now.saturating_sub(TWO_YEARS).unwrap_or(now),
            now.saturating_add(TWO_YEARS).unwrap_or(now),
            &self.local,
        );
        let next = around
            .iter()
            .position(|found| found.end.timestamp() >= now)
            .or_else(|| around.len().checked_sub(1));
        next.and_then(|index| around.into_iter().nth(index))
            .or(Some(first))
    }
}

fn matching<'a>(
    search: &'a Search,
    library: &'a Library,
    limits: &'a Limits,
) -> impl Iterator<Item = (&'a crate::store::CalendarInfo, &'a Stored)> {
    let wanted = search.asked.calendar.as_ref().map(Ref::token);
    library
        .calendars
        .iter()
        .filter(move |calendar| {
            covers(limits, &calendar.info) && wanted.is_none_or(|wanted| wanted == calendar.info.id)
        })
        .flat_map(|calendar| {
            calendar
                .objects
                .iter()
                .map(|stored| (&calendar.info, stored))
        })
        .filter(|(_, stored)| stored.pending != Some(Pending::Delete))
}

fn found(
    search: &Search,
    library: &Library,
    names: &Names,
    limits: &Limits,
) -> Result<Found<Event>, Refusal> {
    if let Some(calendar) = &search.asked.calendar {
        calendar_of(library, calendar, limits)?;
    }
    let mut matched = Vec::new();
    let mut foreign = false;
    let mut take = |info, object: &CalendarObject, found: Occurrence| {
        let seen = Seen {
            info,
            object,
            found,
        };
        if let Some(needed) = search.fits(library, &seen) {
            foreign |= needed;
            matched.push((
                seen.found.start.timestamp(),
                names.reference(&info.id, object, &seen.found),
            ));
        }
    };
    if search.asked.trash {
        for kept in kept(library, limits) {
            let info = &library.calendars[kept.calendar].info;
            let wanted = search.asked.calendar.as_ref().map(Ref::token);
            let first = occurrence_of(&kept.object, None, &search.local)
                .filter(|found| search.in_window(found.start.timestamp()))
                .filter(|_| wanted.is_none_or(|wanted| wanted == info.id));
            if let Some(first) = first {
                take(info, &kept.object, first);
            }
        }
    } else {
        for (info, stored) in matching(search, library, limits) {
            if let Some(object) = &stored.parsed {
                for occurrence in search.occurrences(stored) {
                    take(info, object, occurrence);
                }
            }
        }
    }
    matched.sort_by_key(|(start, _)| *start);
    Ok(Found {
        references: matched
            .into_iter()
            .take(MOST)
            .map(|(_, reference)| reference)
            .collect(),
        matched_foreign: foreign,
    })
}

impl Find<Calendars> for FindEvents {
    type Thing = Event;

    fn find(self, owner: &Calendars, limits: &Limits) -> Result<Found<Event>, Refusal> {
        let search = Search {
            words: words(self.text.as_ref().map(|text| text.0.as_str())),
            after: self.starts_after.as_ref().map(jiff::Zoned::timestamp),
            before: self.starts_before.as_ref().map(jiff::Zoned::timestamp),
            foreign: limits.allows(DOMAIN, Effect::ReadForeign),
            local: local_zone(),
            asked: self,
        };
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| found(&search, library, &names, &limits))
    }
}

impl Find<Calendars> for FindCalendar {
    type Thing = Calendar;

    fn find(self, owner: &Calendars, limits: &Limits) -> Result<Found<Calendar>, Refusal> {
        let words = words(self.text.as_ref().map(|text| text.0.as_str()));
        let limits = limits.clone();
        owner.read(move |library| {
            let references = library
                .calendars
                .iter()
                .map(|calendar| &calendar.info)
                .filter(|info| covers(&limits, info))
                .filter(|info| {
                    let name = info.name.to_lowercase();
                    words.iter().all(|word| name.contains(word))
                })
                .map(calendar_ref)
                .collect();
            Ok(Found::new(references))
        })
    }
}
