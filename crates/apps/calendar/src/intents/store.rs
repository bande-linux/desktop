use std::sync::Arc;

use bande_intents::{
    Address, Describe, Effect, Limits, List, Name, Ref, Refusal, Store, Text, Undo, Url, Wanted,
};
use bande_l10n::tr;
use jiff::tz::TimeZone;
use jiff::{Span, ToSpan};

use super::DOMAIN;
use super::declared::{Answer, Calendar, Event, PutBack, Restore, Trash};
pub(super) use super::names::occurrence as occurrence_of;
use super::names::{Names, Place};
use crate::ical::{Alarm, CalendarObject, Occurrence, Trigger};
use crate::invite::{self, has_guests, invitees, my_answer};
use crate::service::{KEEPER, Service};
use crate::store::{AccountKind, BIRTHDAYS_CALENDAR, CalendarInfo, Library};

const ACCOUNT: &str = "accounts.account";
pub(super) const TITLE: &str = "title";

/// Something to do with the calendars, on whichever thread has them; `false` when it failed and
/// what it changed is to be read again.
pub type Work = Box<dyn FnOnce(&mut Library) -> bool + Send>;

/// An event that is about to be changed, by the ids of its calendar and itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    pub calendar: String,
    pub uid: String,
}

/// The program that has the calendars while it runs.
pub trait Program: Send + Sync + 'static {
    /// Does `work` on the program's calendars.
    fn read(&self, work: Work) -> Result<(), Refusal>;

    /// Does `work` and shows what it changed at once; `Conflict` when one of `held` is being edited.
    fn change(&self, held: Vec<Held>, work: Work) -> Result<(), Refusal>;

    /// Opens `arguments` as a launch does.
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal>;
}

/// The calendars of this process, wherever they are.
pub struct Calendars {
    pub(super) program: Arc<dyn Program>,
    pub(super) names: Arc<Names>,
}

/// One event and where it is.
pub(super) struct Seen<'a> {
    pub info: &'a CalendarInfo,
    pub object: &'a CalendarObject,
    pub found: Occurrence,
}

pub(super) fn no_event() -> Refusal {
    Refusal::not_found(tr!("There is no such event"))
}

pub(super) fn no_calendar() -> Refusal {
    Refusal::not_found(tr!("There is no such calendar"))
}

pub(super) fn calendar_ref(info: &CalendarInfo) -> Ref<Calendar> {
    Ref::new(&info.id)
}

/// Whether programs may know the calendar, and the caller may reach it.
pub(super) fn covers(limits: &Limits, info: &CalendarInfo) -> bool {
    info.id != BIRTHDAYS_CALENDAR
        && (limits.covers(DOMAIN, calendar_ref(info).as_str())
            || limits.covers(DOMAIN, &format!("{ACCOUNT}:{}", info.account)))
}

pub(super) fn calendar_of(
    library: &Library,
    reference: &Ref<Calendar>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    library
        .calendar_index(reference.token())
        .filter(|index| covers(limits, &library.calendars[*index].info))
        .ok_or_else(no_calendar)
}

pub(super) fn is_shared(info: &CalendarInfo) -> bool {
    info.shared || info.opened
}

/// What writing `object` in a calendar causes.
pub(super) fn effect(info: &CalendarInfo, object: &CalendarObject) -> Effect {
    match is_shared(info) || has_guests(object) {
        true => Effect::Send,
        false => Effect::Change,
    }
}

/// Whether someone else could have written an event.
pub(super) fn from_outside(
    library: &Library,
    info: &CalendarInfo,
    object: &CalendarObject,
) -> bool {
    let subscribed = library
        .account(&info.account)
        .is_some_and(|account| matches!(account.kind, AccountKind::Subscription { .. }));
    subscribed || is_shared(info) || has_guests(object) || !object.made_here()
}

pub(super) fn place(
    library: &Library,
    names: &Names,
    reference: &Ref<Event>,
    limits: &Limits,
) -> Result<Place, Refusal> {
    names
        .place(library, reference)
        .filter(|place| covers(limits, &library.calendars[place.calendar].info))
        .ok_or_else(no_event)
}

pub(super) fn held_at(library: &Library, names: &Names, reference: &Ref<Event>) -> Option<Held> {
    let place = names.place(library, reference)?;
    Some(Held {
        calendar: library.calendars[place.calendar].info.id.clone(),
        uid: library
            .object(place.calendar, place.object)?
            .uid()
            .to_owned(),
    })
}

pub(super) fn seen<'a>(
    library: &'a Library,
    place: &Place,
    local: &TimeZone,
) -> Result<Seen<'a>, Refusal> {
    let object = library
        .object(place.calendar, place.object)
        .ok_or_else(no_event)?;
    Ok(Seen {
        info: &library.calendars[place.calendar].info,
        object,
        found: occurrence_of(object, place.key, local).ok_or_else(no_event)?,
    })
}

/// What was removed and is still kept, with the place in the library it goes back to.
pub(super) struct Kept {
    pub calendar: usize,
    pub href: String,
    pub data: String,
    pub object: CalendarObject,
}

pub(super) fn kept(library: &Library, limits: &Limits) -> Vec<Kept> {
    library
        .trash
        .all()
        .into_iter()
        .filter_map(|removed| {
            let calendar = library.calendar_index(&removed.collection)?;
            let info = &library.calendars[calendar].info;
            let object = CalendarObject::parse(&removed.data)
                .ok()?
                .into_iter()
                .next()?;
            let gone = library.calendars[calendar].find(object.uid()).is_none();
            (covers(limits, info) && !info.read_only && gone).then_some(Kept {
                calendar,
                href: removed.href,
                data: removed.data,
                object,
            })
        })
        .collect()
}

pub(super) fn kept_event(
    library: &Library,
    names: &Names,
    reference: &Ref<Event>,
    limits: &Limits,
) -> Result<Kept, Refusal> {
    kept(library, limits)
        .into_iter()
        .find(|kept| {
            let id = &library.calendars[kept.calendar].info.id;
            names.names(reference, id, kept.object.uid())
        })
        .ok_or_else(no_event)
}

fn told(address: &str, name: &str) -> Option<Address> {
    let plain = |character: &char| !character.is_control() && !"<>\"".contains(*character);
    let name: String = name.chars().filter(plain).collect();
    let address: String = address.chars().filter(plain).collect();
    let shown = match name.trim() {
        "" => address.clone(),
        name => format!("{name} <{address}>"),
    };
    address.contains('@').then_some(Address(shown))
}

fn alert(alarm: &Alarm) -> Option<Span> {
    let Trigger::Relative {
        offset,
        from_end: false,
    } = alarm.trigger
    else {
        return None;
    };
    let seconds = -offset.total_seconds();
    (alarm.is_shown() && seconds >= 0).then(|| {
        (seconds / 86_400)
            .days()
            .hours(seconds % 86_400 / 3600)
            .minutes(seconds % 3600 / 60)
            .seconds(seconds % 60)
    })
}

fn answer_of(answer: invite::Answer) -> Answer {
    match answer {
        invite::Answer::Accepted => Answer::Accept,
        invite::Answer::Tentative => Answer::Tentative,
        invite::Answer::Declined => Answer::Decline,
        invite::Answer::Pending => Answer::Pending,
    }
}

/// What the person answered, when the event is an invitation.
pub(super) fn answered(
    library: &Library,
    info: &CalendarInfo,
    event: &crate::ical::Event,
) -> Option<Answer> {
    let me = library.me(library.calendar_index(&info.id)?)?;
    my_answer(event, &me).map(answer_of)
}

pub(super) fn thing(library: &Library, names: &Names, seen: &Seen<'_>) -> Event {
    let event = seen.object.events.get(seen.found.event);
    let text = |of: fn(&crate::ical::Event) -> &String| {
        event
            .map(of)
            .filter(|text| !text.is_empty())
            .map(String::as_str)
    };
    let rule = event
        .filter(|event| event.rule.is_some())
        .or_else(|| seen.object.master())
        .and_then(|event| event.rule.as_ref());
    let attendees: Vec<Address> = event
        .map(invitees)
        .unwrap_or_default()
        .iter()
        .filter_map(|invitee| told(&invitee.address, &invitee.name))
        .take(100)
        .collect();
    let alerts: Vec<Span> = event
        .map(|event| event.alarms.iter().filter_map(alert).take(10).collect())
        .unwrap_or_default();
    Event {
        reference: names.reference(&seen.info.id, seen.object, &seen.found),
        foreign: match from_outside(library, seen.info, seen.object) {
            true => vec![TITLE, "repeats"],
            false => Vec::new(),
        },
        title: event
            .map(|event| event.summary.as_str())
            .unwrap_or_default()
            .into(),
        starts: Some(seen.found.start.clone()),
        ends: Some(seen.found.end.clone()),
        all_day: Some(seen.found.all_day),
        calendar: Some(calendar_ref(seen.info)),
        place: text(|event| &event.location).map(Text::from),
        notes: text(|event| &event.description).map(Text::from),
        url: text(|event| &event.url).map(|url| Url(url.to_owned())),
        repeats: rule.map(|rule| rule.to_text().into()),
        alerts: Some(List(alerts)),
        attendees: (!attendees.is_empty()).then_some(List(attendees)),
        answer: event.and_then(|event| answered(library, seen.info, event)),
        shared: Some(is_shared(seen.info)),
    }
}

/// The event as text that is the same as long as it means the same.
pub(super) fn meaning(object: &CalendarObject) -> String {
    let mut events: Vec<String> = object
        .events
        .iter()
        .map(|event| {
            let keys = |moments: &[crate::ical::Moment]| {
                let mut keys: Vec<_> = moments.iter().map(crate::ical::Moment::key).collect();
                keys.sort();
                keys
            };
            let alarms: Vec<_> = event
                .alarms
                .iter()
                .map(|alarm| (&alarm.trigger, alarm.action.to_ascii_uppercase()))
                .collect();
            let guests: Vec<_> = invitees(event)
                .into_iter()
                .map(|guest| (guest.address.to_lowercase(), guest.answer, guest.organizer))
                .collect();
            format!(
                "{:?}",
                (
                    event.recurrence_id.as_ref().map(crate::ical::Moment::key),
                    (
                        &event.summary,
                        &event.location,
                        &event.description,
                        &event.url
                    ),
                    (event.start.key(), event.end.key()),
                    event.rule.as_ref().map(crate::ical::Rule::to_text),
                    keys(&event.exdates),
                    keys(&event.rdates),
                    alarms,
                    guests,
                )
            )
        })
        .collect();
    events.sort();
    events.join("\n")
}

impl Calendars {
    pub fn open(program: Arc<dyn Program>) -> Result<Self, Refusal> {
        let names = Names::open().map_err(|error| Refusal::unavailable(error.to_string()))?;
        Ok(Self {
            program,
            names: Arc::new(names),
        })
    }

    /// Reads the calendars.
    pub(super) fn read<R: Send + 'static>(
        &self,
        work: impl FnOnce(&Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        with(|service| match service {
            Some(service) => work(&service.library),
            None => there(move |library| work(library), |work| self.program.read(work)),
        })
    }

    /// Changes events, of which none may be being edited.
    pub(super) fn change<R: Send + 'static>(
        &self,
        held: Vec<Held>,
        work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        let saved = move |library: &mut Library| {
            library.take_unsaved();
            let done = work(library);
            match library.take_unsaved() {
                None => done,
                Some(error) => Err(Refusal::failed(error)),
            }
        };
        with(|service| {
            let Some(service) = service else {
                return there(saved, |work| self.program.change(held, work));
            };
            let done = saved(&mut service.library);
            match done.is_ok() {
                true => service.push(),
                false => service.library.read_again(),
            }
            done
        })
    }
}

fn with<R>(work: impl FnOnce(Option<&mut Service>) -> Result<R, Refusal>) -> Result<R, Refusal> {
    KEEPER
        .with(work)
        .map_err(|error| Refusal::unavailable(error.to_string()))?
}

fn there<R: Send + 'static>(
    work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    program: impl FnOnce(Work) -> Result<(), Refusal>,
) -> Result<R, Refusal> {
    let (answer, answered) = std::sync::mpsc::channel();
    program(Box::new(move |library| {
        let done = work(library);
        let succeeded = done.is_ok();
        let _ = answer.send(done);
        succeeded
    }))?;
    answered
        .recv()
        .map_err(|_| Refusal::unavailable(tr!("Calendar is closing")))?
}

impl Store for Calendars {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<Event>::parse(reference).ok_or_else(no_event)?;
        let names = Arc::clone(&self.names);
        self.read(move |library| {
            let place = names.place(library, &reference).ok_or_else(no_event)?;
            library
                .object(place.calendar, place.object)
                .map(meaning)
                .ok_or_else(no_event)
        })
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(trash) = undo.arguments::<Trash>() {
            return Ok(self.is_there(&trash.event)?.then_some(undo));
        }
        if let Some(restore) = undo.arguments::<Restore>() {
            return Ok((!self.is_there(&restore.event)?).then_some(undo));
        }
        match undo.arguments::<PutBack>() {
            Some(earlier) => Ok(self.take_back(earlier)?.then_some(undo)),
            None => Ok(None),
        }
    }
}

impl Calendars {
    fn is_there(&self, event: &Ref<Event>) -> Result<bool, Refusal> {
        let (names, event) = (Arc::clone(&self.names), event.clone());
        self.read(move |library| Ok(names.place(library, &event).is_some()))
    }

    /// Takes back a change of which only the first half was made, and tells whether it was made.
    fn take_back(&self, change: PutBack) -> Result<bool, Refusal> {
        let (names, added) = (Arc::clone(&self.names), change.added.clone());
        let held = self.read(move |library| {
            Ok(added
                .and_then(|added| held_at(library, &names, &added))
                .into_iter()
                .collect())
        })?;
        let names = Arc::clone(&self.names);
        self.change(held, move |library| {
            let earlier = super::perform::parsed(&change.earlier.0)?;
            let kept = names.place(library, &change.event).filter(|place| {
                library.calendars[place.calendar].info.id == change.calendar.token()
                    && library
                        .object(place.calendar, place.object)
                        .is_some_and(|object| meaning(object) == meaning(&earlier))
            });
            if kept.is_none() {
                return Ok(true);
            }
            let added = change.added.as_ref();
            if let Some(place) = added.and_then(|added| names.place(library, added)) {
                library.remove_object(place.calendar, place.object);
            }
            Ok(false)
        })
    }
}

impl Describe<Event> for Calendars {
    fn describe(
        &self,
        event: &Ref<Event>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Event, Refusal> {
        let (names, event, limits) = (Arc::clone(&self.names), event.clone(), limits.clone());
        self.read(move |library| {
            let local = bande_datetime::local_zone();
            match place(library, &names, &event, &limits) {
                Ok(place) => Ok(thing(library, &names, &seen(library, &place, &local)?)),
                Err(_) => {
                    let kept = kept_event(library, &names, &event, &limits)?;
                    Ok(thing(
                        library,
                        &names,
                        &Seen {
                            info: &library.calendars[kept.calendar].info,
                            found: occurrence_of(&kept.object, None, &local)
                                .ok_or_else(no_event)?,
                            object: &kept.object,
                        },
                    ))
                }
            }
        })
    }
}

impl Describe<Calendar> for Calendars {
    fn describe(
        &self,
        calendar: &Ref<Calendar>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Calendar, Refusal> {
        let (calendar, limits) = (calendar.clone(), limits.clone());
        self.read(move |library| {
            let index = calendar_of(library, &calendar, &limits)?;
            let info = &library.calendars[index].info;
            let name = Name::new(&info.name);
            Ok(Calendar {
                reference: calendar_ref(info),
                title: name.clone(),
                name: Some(name),
                colour: Some(info.color.as_str().into()),
                shown: Some(info.visible),
                read_only: Some(info.read_only),
                shared: Some(is_shared(info)),
            })
        })
    }
}
