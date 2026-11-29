use jiff::tz::TimeZone;

use crate::ical::{CalendarObject, Event, InstanceKey, Moment, Property};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Accepted,
    Tentative,
    Declined,
    Pending,
}

impl Answer {
    pub const CHOICES: [Self; 3] = [Self::Accepted, Self::Tentative, Self::Declined];

    fn of(value: Option<&str>) -> Self {
        match value.map(str::to_ascii_uppercase).as_deref() {
            Some("ACCEPTED") => Self::Accepted,
            Some("TENTATIVE") => Self::Tentative,
            Some("DECLINED") => Self::Declined,
            _ => Self::Pending,
        }
    }

    fn value(self) -> &'static str {
        match self {
            Self::Accepted => "ACCEPTED",
            Self::Tentative => "TENTATIVE",
            Self::Declined => "DECLINED",
            Self::Pending => "NEEDS-ACTION",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserType {
    Individual,
    Group,
    Room,
    Resource,
    Unknown,
}

impl UserType {
    pub fn of(value: Option<&str>) -> Self {
        match value
            .map(|value| value.trim().to_ascii_uppercase())
            .as_deref()
        {
            None | Some("INDIVIDUAL") => Self::Individual,
            Some("GROUP") => Self::Group,
            Some("ROOM") => Self::Room,
            Some("RESOURCE") => Self::Resource,
            Some(_) => Self::Unknown,
        }
    }

    pub fn value(self) -> &'static str {
        match self {
            Self::Individual => "INDIVIDUAL",
            Self::Group => "GROUP",
            Self::Room => "ROOM",
            Self::Resource => "RESOURCE",
            Self::Unknown => "UNKNOWN",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invitee {
    pub address: String,
    pub name: String,
    pub answer: Answer,
    pub organizer: bool,
    pub kind: UserType,
    pub undelivered: bool,
    pub sent_by: Option<String>,
}

fn address(value: &str) -> &str {
    let value = value.trim();
    match value.get(..7) {
        Some(scheme) if scheme.eq_ignore_ascii_case("mailto:") => value.get(7..).unwrap_or(value),
        _ => value,
    }
}

fn same(property: &Property, me: &[String]) -> bool {
    let found = address(&property.value);
    me.iter()
        .any(|mine| found.eq_ignore_ascii_case(mine.trim()))
}

fn invitee(property: &Property, organizer: bool) -> Invitee {
    Invitee {
        address: address(&property.value).to_owned(),
        name: property
            .param("CN")
            .map(|name| name.trim_matches('"').to_owned())
            .unwrap_or_default(),
        answer: match organizer {
            true => Answer::Accepted,
            false => Answer::of(property.param("PARTSTAT")),
        },
        organizer,
        kind: UserType::of(property.param("CUTYPE")),
        undelivered: undelivered(property),
        sent_by: property
            .param("SENT-BY")
            .map(|sender| address(sender.trim_matches('"')).to_owned()),
    }
}

fn undelivered(property: &Property) -> bool {
    let failed = property.param("SCHEDULE-STATUS").is_some_and(|status| {
        status
            .trim_matches('"')
            .split(',')
            .any(|code| code.trim_start().starts_with(['3', '5']))
    });
    let elsewhere = property
        .param("SCHEDULE-AGENT")
        .is_some_and(|agent| !agent.eq_ignore_ascii_case("SERVER"));
    failed || elsewhere
}

pub fn set_user_types(event: &mut Event, kinds: &[(String, UserType)]) {
    for attendee in event
        .component
        .properties
        .iter_mut()
        .filter(|property| property.name.eq_ignore_ascii_case("ATTENDEE"))
    {
        let Some((_, kind)) = kinds
            .iter()
            .find(|(known, _)| address(&attendee.value).eq_ignore_ascii_case(known))
            .filter(|(_, kind)| *kind != UserType::Individual)
        else {
            continue;
        };
        attendee
            .params
            .retain(|(name, _)| !name.eq_ignore_ascii_case("CUTYPE"));
        attendee
            .params
            .push(("CUTYPE".to_owned(), kind.value().to_owned()));
    }
}

pub fn invitees(event: &Event) -> Vec<Invitee> {
    let organizer = event.component.property("ORGANIZER");
    organizer
        .map(|property| invitee(property, true))
        .into_iter()
        .chain(
            event
                .component
                .all("ATTENDEE")
                .filter(|attendee| {
                    organizer.is_none_or(|organizer| {
                        !address(&attendee.value).eq_ignore_ascii_case(address(&organizer.value))
                    })
                })
                .map(|attendee| invitee(attendee, false)),
        )
        .collect()
}

pub fn my_answer(event: &Event, me: &[String]) -> Option<Answer> {
    let organizer = event.component.property("ORGANIZER")?;
    if same(organizer, me) {
        return None;
    }
    event
        .component
        .all("ATTENDEE")
        .find(|attendee| same(attendee, me))
        .map(|attendee| Answer::of(attendee.param("PARTSTAT")))
}

fn set_answer(event: &mut Event, me: &[String], answer: Answer) {
    for attendee in event
        .component
        .properties
        .iter_mut()
        .filter(|property| property.name.eq_ignore_ascii_case("ATTENDEE") && same(property, me))
    {
        attendee.params.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("PARTSTAT") && !name.eq_ignore_ascii_case("RSVP")
        });
        attendee
            .params
            .push(("PARTSTAT".to_owned(), answer.value().to_owned()));
    }
}

pub fn answer(object: &CalendarObject, me: &[String], answer: Answer) -> CalendarObject {
    let mut object = object.clone();
    for event in &mut object.events {
        set_answer(event, me, answer);
    }
    object
}

pub fn parse_addresses(text: &str) -> Vec<String> {
    text.split([',', ';', ' ', '\n'])
        .map(|part| part.trim().trim_matches(['<', '>']))
        .filter(|part| {
            part.split_once('@')
                .is_some_and(|(user, host)| !user.is_empty() && host.contains('.'))
        })
        .map(str::to_owned)
        .collect()
}

pub fn invite(event: &mut Event, me: &[String], addresses: &[String]) {
    let Some(organizer) = me.first().filter(|_| !addresses.is_empty()) else {
        return;
    };
    let component = &mut event.component;
    if component.property("ORGANIZER").is_none() {
        component.push(Property::new("ORGANIZER", format!("mailto:{organizer}")));
        component.push(
            Property::new("ATTENDEE", format!("mailto:{organizer}"))
                .with_param("PARTSTAT", "ACCEPTED")
                .with_param("ROLE", "CHAIR"),
        );
    }
    for address in addresses {
        if component
            .all("ATTENDEE")
            .any(|attendee| same(attendee, std::slice::from_ref(address)))
        {
            continue;
        }
        component.push(
            Property::new("ATTENDEE", format!("mailto:{address}"))
                .with_param("PARTSTAT", "NEEDS-ACTION")
                .with_param("ROLE", "REQ-PARTICIPANT")
                .with_param("RSVP", "TRUE"),
        );
    }
}

/// Makes `addresses` the guests of an event, keeping what is known of those who stay.
pub fn set_guests(event: &mut Event, me: &[String], addresses: &[String]) {
    event.component.properties.retain(|property| {
        !property.name.eq_ignore_ascii_case("ATTENDEE")
            || !addresses.is_empty() && (same(property, addresses) || same(property, me))
    });
    if addresses.is_empty() {
        event
            .component
            .properties
            .retain(|property| !property.name.eq_ignore_ascii_case("ORGANIZER"));
    }
    invite(event, me, addresses);
}

/// Whether other people are part of an event.
pub fn has_guests(object: &CalendarObject) -> bool {
    object.events.iter().any(|event| {
        ["ORGANIZER", "ATTENDEE"]
            .iter()
            .any(|name| event.component.property(name).is_some())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Publish,
    Request,
    Reply,
    Cancel,
    Counter,
    DeclineCounter,
}

pub fn method(object: &CalendarObject) -> Method {
    match object
        .calendar
        .value("METHOD")
        .map(|method| method.trim().to_ascii_uppercase())
        .as_deref()
    {
        Some("REQUEST") => Method::Request,
        Some("REPLY") => Method::Reply,
        Some("CANCEL") => Method::Cancel,
        Some("COUNTER") => Method::Counter,
        Some("DECLINECOUNTER") => Method::DeclineCounter,
        _ => Method::Publish,
    }
}

pub fn without_method(mut object: CalendarObject) -> CalendarObject {
    object
        .calendar
        .properties
        .retain(|property| !property.name.eq_ignore_ascii_case("METHOD"));
    object
}

pub fn organizer(event: &Event) -> Option<Invitee> {
    event
        .component
        .property("ORGANIZER")
        .map(|property| invitee(property, true))
}

pub fn is_invited(event: &Event, me: &[String]) -> bool {
    event
        .component
        .all("ATTENDEE")
        .any(|attendee| same(attendee, me))
}

fn instance(event: &Event) -> Option<InstanceKey> {
    event.recurrence_id.as_ref().map(|moment| moment.key())
}

pub fn counterpart_of<'a>(object: &'a CalendarObject, event: &Event) -> Option<&'a Event> {
    counterpart(object, event).or_else(|| object.master())
}

fn counterpart<'a>(object: &'a CalendarObject, event: &Event) -> Option<&'a Event> {
    let key = instance(event);
    object.events.iter().find(|stored| instance(stored) == key)
}

fn organizer_of(object: &CalendarObject) -> Option<&str> {
    object
        .events
        .iter()
        .find_map(|event| event.component.property("ORGANIZER"))
        .map(|property| address(&property.value))
}

pub fn organized_by(object: &CalendarObject, me: &[String]) -> bool {
    organizer_of(object).is_some_and(|organizer| {
        me.iter()
            .any(|mine| organizer.eq_ignore_ascii_case(mine.trim()))
    })
}

pub fn may_update(stored: &CalendarObject, incoming: &CalendarObject) -> bool {
    let same_organizer = match (organizer_of(stored), organizer_of(incoming)) {
        (Some(stored), Some(incoming)) => stored.eq_ignore_ascii_case(incoming),
        _ => false,
    };
    same_organizer
        && incoming.events.iter().all(|event| {
            counterpart(stored, event)
                .or_else(|| stored.master())
                .is_none_or(|stored| event.sequence >= stored.sequence)
        })
}

pub fn merge_update(stored: &CalendarObject, incoming: CalendarObject) -> CalendarObject {
    let alarms_for = |event: &Event| {
        counterpart(stored, event)
            .or_else(|| stored.master())
            .map(|stored| stored.alarms.clone())
    };
    if incoming.master().is_some() {
        let mut merged = incoming;
        for event in &mut merged.events {
            if let Some(alarms) = alarms_for(event) {
                event.alarms = alarms;
            }
        }
        return merged;
    }
    let mut merged = stored.clone();
    for mut event in incoming.events {
        if let Some(alarms) = alarms_for(&event) {
            event.alarms = alarms;
        }
        let key = instance(&event);
        match merged
            .events
            .iter_mut()
            .find(|stored| instance(stored) == key)
        {
            Some(slot) => *slot = event,
            None => merged.events.push(event),
        }
    }
    merged
}

pub fn take_reply(
    object: &CalendarObject,
    reply: &CalendarObject,
    me: &[String],
) -> Option<(CalendarObject, Invitee)> {
    if !organized_by(object, me) {
        return None;
    }
    let replier = sole_attendee(reply)?;
    let mut updated = object.clone();
    let mut taken = false;
    for answered in &reply.events {
        let Some(attendee) = answered
            .component
            .all("ATTENDEE")
            .next()
            .map(|attendee| invitee(attendee, false))
        else {
            continue;
        };
        let key = instance(answered);
        for event in updated.events.iter_mut().filter(|event| {
            (key.is_none() || instance(event) == key)
                && is_invited(event, std::slice::from_ref(&attendee.address))
        }) {
            set_answer(
                event,
                std::slice::from_ref(&attendee.address),
                attendee.answer,
            );
            taken = true;
        }
    }
    taken.then_some((updated, replier))
}

fn rescheduled(before: &Event, after: &Event) -> bool {
    before.start != after.start
        || before.end != after.end
        || before.rule != after.rule
        || before.exdates != after.exdates
        || before.rdates != after.rdates
}

pub fn settle_sequence(original: &CalendarObject, edited: &mut CalendarObject, me: &[String]) {
    let attending = organizer_of(original).is_some() && !organized_by(original, me);
    let master = original.master().map_or(0, |master| master.sequence);
    for event in &mut edited.events {
        match counterpart(original, event) {
            Some(before) if attending || !rescheduled(before, event) => {
                event.sequence = before.sequence
            }
            None if attending => event.sequence = master,
            _ => {}
        }
    }
}

fn sole_attendee(message: &CalendarObject) -> Option<Invitee> {
    let mut attendees = message
        .events
        .iter()
        .flat_map(|event| event.component.all("ATTENDEE"));
    let first = invitee(attendees.next()?, false);
    attendees
        .all(|other| address(&other.value).eq_ignore_ascii_case(&first.address))
        .then_some(first)
}

fn moved_to(stored: &Moment, proposed: &Moment, local: &TimeZone) -> Moment {
    match (stored, proposed) {
        (Moment::Date(_), _) | (_, Moment::Date(_)) => proposed.clone(),
        _ => stored.with_wall(proposed.to_zoned(&stored.zone(local)).datetime()),
    }
}

pub fn take_counter(
    object: &CalendarObject,
    counter: &CalendarObject,
    me: &[String],
    local: &TimeZone,
) -> Option<(CalendarObject, Invitee)> {
    let proposer = sole_attendee(counter)?;
    let invited = object
        .events
        .iter()
        .any(|event| is_invited(event, std::slice::from_ref(&proposer.address)));
    if !organized_by(object, me) || !invited {
        return None;
    }
    let mut updated = object.clone();
    for proposed in &counter.events {
        let slot = match counterpart(&updated, proposed) {
            Some(_) => updated
                .events
                .iter_mut()
                .find(|event| instance(event) == instance(proposed))?,
            None => {
                let exception =
                    crate::edit::exception_of(updated.master()?, proposed.recurrence_id.clone()?);
                updated.events.push(exception);
                updated.events.last_mut()?
            }
        };
        slot.start = moved_to(&slot.start, &proposed.start, local);
        slot.end = moved_to(&slot.end, &proposed.end, local);
        slot.sequence += 1;
    }
    Some((updated, proposer))
}

pub fn declined_counter(object: &CalendarObject, decline: &CalendarObject) -> bool {
    match (organizer_of(object), organizer_of(decline)) {
        (Some(stored), Some(sender)) => stored.eq_ignore_ascii_case(sender),
        _ => false,
    }
}
