use std::collections::HashSet;

use bande_content_lines::{self as lines, Component, Property, escape, unescape};
use bande_icalendar::{Alarm, Duration, Moment, Rule, Trigger, Zones, vtimezone};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp, Zoned};

const PRODUCT: &str = "-//Bande//Tasks 0.1//EN";
const PRODUCT_PROPERTY: &str = "PRODID";
const ORDER: &str = "X-APPLE-SORT-ORDER";
const RELATED: &str = "RELATED-TO";
const KEPT_BESIDE: [&str; 2] = ["VTODO", "VTIMEZONE"];
const SECONDS_TO_2001: i64 = 978_307_200;
const PERCENT: &str = "PERCENT-COMPLETE";

const MANAGED: [&str; 14] = [
    "UID",
    "DTSTAMP",
    "LAST-MODIFIED",
    "CREATED",
    "SUMMARY",
    "DESCRIPTION",
    "URL",
    "DUE",
    "DTSTART",
    "DURATION",
    "COMPLETED",
    "STATUS",
    "PRIORITY",
    "RRULE",
];

/// How urgent a task is: RFC 5545's 1 to 4, 5, and 6 to 9, or 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Priority {
    #[default]
    None,
    Low,
    Medium,
    High,
}

impl Priority {
    fn parse(value: &str) -> Self {
        match value.trim().parse::<u8>() {
            Ok(1..=4) => Self::High,
            Ok(5) => Self::Medium,
            Ok(6..=9) => Self::Low,
            _ => Self::None,
        }
    }

    fn value(self) -> u8 {
        match self {
            Self::None => 0,
            Self::High => 1,
            Self::Medium => 5,
            Self::Low => 9,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Status {
    #[default]
    NeedsAction,
    InProcess,
    Completed,
    Cancelled,
}

impl Status {
    /// `None` when the value says nothing RFC 5545 allows a to-do to say.
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "NEEDS-ACTION" => Some(Self::NeedsAction),
            "IN-PROCESS" => Some(Self::InProcess),
            "COMPLETED" => Some(Self::Completed),
            "CANCELLED" => Some(Self::Cancelled),
            _ => None,
        }
    }

    fn word(self) -> &'static str {
        match self {
            Self::NeedsAction => "NEEDS-ACTION",
            Self::InProcess => "IN-PROCESS",
            Self::Completed => "COMPLETED",
            Self::Cancelled => "CANCELLED",
        }
    }
}

/// A time that its alerts, up to `before` it, can still reach: on the day a task is due, nine in
/// the morning, else the first full hour they can, else nine as the person chose a day they
/// cannot reach; for a task due on no day, nine today, else the first full hour they can.
pub fn alert_due(due: Option<&Moment>, before: &[Duration], now: &Zoned) -> Option<Moment> {
    let longest = before
        .iter()
        .map(Duration::total_seconds)
        .max()
        .unwrap_or(0)
        .max(0);
    let earliest = now.checked_add(Span::new().seconds(longest)).ok()?;
    let day = due.map_or(now.date(), Moment::date);
    let morning = day.at(9, 0, 0, 0).to_zoned(now.time_zone().clone()).ok()?;
    let next_hour = earliest
        .with()
        .minute(0)
        .second(0)
        .subsec_nanosecond(0)
        .build()
        .ok()?
        .checked_add(Span::new().hours(1))
        .ok()?;
    let at = match (morning > earliest, due.is_none() || next_hour.date() == day) {
        (true, _) | (false, false) => morning,
        (false, true) => next_hour,
    };
    Some(Moment::in_zone(at))
}

/// A to-do (`VTODO`, RFC 5545): what Tasks shows of it, and the component it came in, so that
/// what Tasks does not show goes back to the server as it was.
#[derive(Debug, Clone, PartialEq)]
pub struct Todo {
    pub uid: String,
    pub summary: String,
    pub description: String,
    pub url: String,
    pub due: Option<Moment>,
    pub start: Option<Moment>,
    pub completed: Option<Timestamp>,
    pub status: Status,
    pub priority: Priority,
    pub rule: Option<Rule>,
    pub alarms: Vec<Alarm>,
    /// The UID of the task it is part of (`RELATED-TO`, `RELTYPE=PARENT`).
    pub parent: Option<String>,
    /// Where the person put it among the others; lower first.
    pub order: Option<i64>,
    pub created: Option<Timestamp>,
    pub component: Component,
}

fn is_parent(property: &Property) -> bool {
    property.name == RELATED
        && property
            .param("RELTYPE")
            .is_none_or(|kind| kind.eq_ignore_ascii_case("PARENT"))
}

/// `start` in the form RFC 5545 asks of a start beside `due`: a day beside a day, a floating
/// time beside a floating time, and a time in a zone beside one in a zone.
fn beside(start: &Moment, due: &Moment, local: &TimeZone) -> Moment {
    match (due, start) {
        (Moment::Date(_), Moment::Date(_))
        | (Moment::Floating(_), Moment::Floating(_))
        | (Moment::Zoned { .. }, Moment::Zoned { .. }) => start.clone(),
        (Moment::Date(_), _) => Moment::Date(start.to_zoned(local).date()),
        (Moment::Floating(_), _) => Moment::Floating(start.to_zoned(local).datetime()),
        (Moment::Zoned { at, tzid }, _) => Moment::Zoned {
            at: start.to_zoned(local).with_time_zone(at.time_zone().clone()),
            tzid: tzid.clone(),
        },
    }
}

fn instant(property: Option<&Property>) -> Option<Timestamp> {
    Moment::parse(property?, &Zones::default()).map(|at| at.timestamp(&TimeZone::UTC))
}

impl Todo {
    pub fn new(uid: String, summary: &str) -> Self {
        Self {
            uid,
            summary: summary.to_owned(),
            description: String::new(),
            url: String::new(),
            due: None,
            start: None,
            completed: None,
            status: Status::NeedsAction,
            priority: Priority::None,
            rule: None,
            alarms: Vec::new(),
            parent: None,
            order: None,
            created: Some(Timestamp::now()),
            component: Component::new("VTODO"),
        }
    }

    fn parse(component: &Component, zones: &Zones) -> Option<Self> {
        let text = |name: &str| component.value(name).map(unescape).unwrap_or_default();
        let start = component
            .property("DTSTART")
            .and_then(|property| Moment::parse(property, zones));
        let due = component
            .property("DUE")
            .and_then(|property| Moment::parse(property, zones))
            .or_else(|| {
                let length = component.value("DURATION").and_then(Duration::parse)?;
                Some(start.as_ref()?.add(&length))
            });
        Some(Self {
            uid: component.value("UID")?.trim().to_owned(),
            summary: text("SUMMARY"),
            description: text("DESCRIPTION"),
            url: component.value("URL").unwrap_or_default().trim().to_owned(),
            rule: component
                .value("RRULE")
                .and_then(|rule| Rule::parse(rule, zones)),
            completed: instant(component.property("COMPLETED")),
            status: component.value("STATUS").and_then(Status::parse).unwrap_or(
                match component.property("COMPLETED") {
                    Some(_) => Status::Completed,
                    None => Status::NeedsAction,
                },
            ),
            priority: component
                .value("PRIORITY")
                .map(Priority::parse)
                .unwrap_or_default(),
            alarms: component
                .children("VALARM")
                .filter_map(Alarm::parse)
                .collect(),
            parent: component
                .properties
                .iter()
                .find(|property| is_parent(property))
                .map(|property| property.value.trim().to_owned())
                .filter(|parent| !parent.is_empty()),
            order: component
                .value(ORDER)
                .and_then(|order| order.trim().parse().ok()),
            created: instant(component.property("CREATED")),
            due,
            start,
            component: component.clone(),
        })
    }

    pub fn done(&self) -> bool {
        matches!(self.status, Status::Completed | Status::Cancelled)
    }

    pub fn set_done(&mut self, done: bool, at: Timestamp) {
        (self.status, self.completed) = match done {
            true => (Status::Completed, Some(at)),
            false => (Status::NeedsAction, None),
        };
    }

    /// Where it sorts among the others: where the person put it, else when it was made, as other
    /// clients count (seconds since 2001).
    pub fn sort_order(&self) -> i64 {
        self.order.unwrap_or_else(|| {
            self.created
                .map_or(0, |created| created.as_second() - SECONDS_TO_2001)
        })
    }

    /// How long before it is due each of its alerts is.
    pub fn alerts_before(&self) -> Vec<Duration> {
        self.alarms
            .iter()
            .filter(|alarm| alarm.is_shown())
            .filter_map(|alarm| match alarm.trigger {
                Trigger::Relative { offset, .. }
                    if offset.negative || offset.total_seconds() == 0 =>
                {
                    Some(Duration {
                        negative: false,
                        ..offset
                    })
                }
                _ => None,
            })
            .collect()
    }

    /// Whether it has alerts that tell the person here, of any kind.
    pub fn has_alerts(&self) -> bool {
        self.alarms.iter().any(Alarm::is_shown)
    }

    /// Alerts `before` it is due (or starts, when it has no due time).
    pub fn set_alerts(&mut self, before: &[Duration]) {
        self.alarms.retain(|alarm| !alarm.is_shown());
        self.alarms.extend(before.iter().map(|before| {
            Alarm::before(Duration {
                negative: before.total_seconds() != 0,
                ..*before
            })
        }));
        self.anchor_alerts();
    }

    /// Turns off its alerts that count from when it is due or starts.
    pub fn drop_alerts_from_due(&mut self) {
        self.alarms.retain(|alarm| {
            !(alarm.is_shown() && matches!(alarm.trigger, Trigger::Relative { .. }))
        });
    }

    /// Whether its alerts count from when it is due, as they do unless it only has a start.
    pub fn alerts_from_due(&self) -> bool {
        self.due.is_some() || self.start.is_none()
    }

    /// Counts its alerts from when it is due, or from its start when it has no due time.
    pub fn anchor_alerts(&mut self) {
        let from_end = self.alerts_from_due();
        for alarm in self.alarms.iter_mut().filter(|alarm| alarm.is_shown()) {
            if let Trigger::Relative { from_end: end, .. } = &mut alarm.trigger {
                *end = from_end;
            }
        }
    }

    /// When each of its alerts is due.
    pub fn alert_times(&self, local: &TimeZone) -> Vec<Timestamp> {
        let base = |from_end: bool| match from_end {
            true => self.due.as_ref().or(self.start.as_ref()),
            false => self.start.as_ref().or(self.due.as_ref()),
        };
        self.alarms
            .iter()
            .filter(|alarm| alarm.is_shown())
            .filter_map(|alarm| match &alarm.trigger {
                Trigger::Absolute(at) => Some(*at),
                Trigger::Relative { offset, from_end } => {
                    let at = base(*from_end)?.to_zoned(local);
                    at.checked_add(offset.span()).ok().map(|at| at.timestamp())
                }
            })
            .collect()
    }

    /// Moves a repeating task to its next time, for when the last was done; `false` when the
    /// rule has no more.
    pub fn advance(&mut self, local: &TimeZone) -> bool {
        let (Some(rule), Some(base)) = (self.rule.clone(), self.start.clone().or(self.due.clone()))
        else {
            return false;
        };
        let after = base.timestamp(local);
        let mut next = None;
        rule.expand(&base, local, DateTime::MAX, 0, |moment| {
            if moment.timestamp(local) > after {
                next = Some(moment.clone());
            }
            next.is_none()
        });
        let Some(next) = next else {
            return false;
        };
        let Ok(moved) = base.wall().until(next.wall()) else {
            return false;
        };
        let shift = |moment: &Moment| {
            moment
                .wall()
                .checked_add(moved)
                .map_or_else(|_| moment.clone(), |wall| moment.with_wall(wall))
        };
        self.due = self.due.as_ref().map(shift);
        self.start = self.start.as_ref().map(shift);
        if let Some(count) = self.rule.as_mut().and_then(|rule| rule.count.as_mut()) {
            *count = count.saturating_sub(1).max(1);
        }
        self.set_done(false, Timestamp::now());
        true
    }

    fn to_component(&self, stamp: Timestamp) -> Component {
        let mut component = self.component.clone();
        let completed = self.completed.filter(|_| self.done());
        component.properties.retain(|property| {
            !MANAGED.contains(&property.name.as_str())
                && property.name != ORDER
                && !is_parent(property)
                && !(property.name == PERCENT
                    && (completed.is_some() || (!self.done() && property.value.trim() == "100")))
        });
        component.components.retain(|child| child.name != "VALARM");
        let mut managed = vec![
            Property::new("UID", self.uid.clone()),
            Moment::utc(stamp).property("DTSTAMP"),
            Moment::utc(stamp).property("LAST-MODIFIED"),
        ];
        if let Some(created) = self.created {
            managed.push(Moment::utc(created).property("CREATED"));
        }
        for (name, value) in [
            ("SUMMARY", &self.summary),
            ("DESCRIPTION", &self.description),
        ] {
            if !value.is_empty() {
                managed.push(Property::new(name, escape(value)));
            }
        }
        if !self.url.is_empty() {
            managed.push(Property::new("URL", self.url.clone()));
        }
        if let Some(start) = &self.start {
            let start = match &self.due {
                Some(due) => beside(start, due, &bande_datetime::local_zone()),
                None => start.clone(),
            };
            managed.push(start.property("DTSTART"));
        }
        if let Some(due) = &self.due {
            managed.push(due.property("DUE"));
        }
        managed.push(Property::new("STATUS", self.status.word()));
        if let Some(completed) = completed {
            managed.push(Moment::utc(completed).property("COMPLETED"));
            managed.push(Property::new(PERCENT, "100"));
        }
        if self.priority != Priority::None {
            managed.push(Property::new("PRIORITY", self.priority.value().to_string()));
        }
        if let Some(rule) = &self.rule {
            managed.push(Property::new("RRULE", rule.to_text()));
        }
        if let Some(parent) = &self.parent {
            managed.push(Property::new(RELATED, parent.clone()).with_param("RELTYPE", "PARENT"));
        }
        if let Some(order) = self.order {
            managed.push(Property::new(ORDER, order.to_string()));
        }
        managed.append(&mut component.properties);
        component.properties = managed;
        component.components.extend(
            self.alarms
                .iter()
                .map(|alarm| alarm.to_component(&self.summary)),
        );
        component
    }

    fn tzids(&self) -> Vec<(String, TimeZone, i16)> {
        [&self.start, &self.due]
            .into_iter()
            .flatten()
            .filter_map(|moment| match moment {
                Moment::Zoned {
                    at,
                    tzid: Some(tzid),
                } => Some((tzid.clone(), at.time_zone().clone(), at.year())),
                _ => None,
            })
            .collect()
    }
}

/// A resource with a to-do: the to-do Tasks shows, and the rest of its `VCALENDAR` as it came.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskObject {
    pub calendar: Component,
    pub todo: Todo,
    /// It also holds what Tasks does not show, such as an event, so Calendar writes it.
    pub read_only: bool,
}

/// Whether `data` holds a to-do, so that it is worth keeping here. Content-line names are
/// case-insensitive.
pub fn has_todo(data: &str) -> bool {
    data.to_ascii_uppercase().contains("BEGIN:VTODO")
}

impl TaskObject {
    pub fn new(todo: Todo) -> Self {
        let mut calendar = Component::new("VCALENDAR");
        calendar.push(Property::new("VERSION", "2.0"));
        calendar.push(Property::new(PRODUCT_PROPERTY, PRODUCT));
        Self {
            calendar,
            todo,
            read_only: false,
        }
    }

    /// The first to-do of `text` that is no changed instance of a series.
    pub fn parse(text: &str) -> Option<Self> {
        let roots = lines::parse(text)
            .inspect_err(|error| tracing::warn!("cannot read a task: {error}"))
            .ok()?;
        let root = roots.into_iter().find(|root| root.name == "VCALENDAR")?;
        let zones = Zones::from_calendar(&root);
        let at = root
            .components
            .iter()
            .position(|child| child.name == "VTODO" && child.property("RECURRENCE-ID").is_none())
            .or_else(|| {
                root.components
                    .iter()
                    .position(|child| child.name == "VTODO")
            })?;
        let todo = Todo::parse(&root.components[at], &zones)?;
        let mut calendar = root;
        calendar.components.remove(at);
        let read_only = calendar
            .components
            .iter()
            .any(|child| !KEPT_BESIDE.contains(&child.name.as_str()));
        Some(Self {
            calendar,
            todo,
            read_only,
        })
    }

    pub fn to_ics(&self, stamp: Timestamp) -> String {
        let mut calendar = self.calendar.clone();
        let present: HashSet<String> = calendar
            .children("VTIMEZONE")
            .filter_map(|zone| zone.value("TZID").map(|tzid| tzid.trim().to_owned()))
            .collect();
        let mut added = HashSet::new();
        for (tzid, zone, year) in self.todo.tzids() {
            if !present.contains(&tzid) && added.insert(tzid.clone()) {
                calendar.components.push(vtimezone(&zone, &tzid, year));
            }
        }
        calendar.components.push(self.todo.to_component(stamp));
        calendar.to_text()
    }

    /// The same to-do as one of its own with `uid`, beside the one it was copied from; its changed
    /// instances take the UID too, as a resource holds one.
    pub fn copied(&self, uid: &str) -> Self {
        let mut copy = self.clone();
        uid.clone_into(&mut copy.todo.uid);
        for property in copy
            .calendar
            .components
            .iter_mut()
            .filter(|child| child.name == "VTODO")
            .flat_map(|child| child.properties.iter_mut())
            .filter(|property| property.name == "UID")
        {
            uid.clone_into(&mut property.value);
        }
        copy
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;
    use jiff::tz::{TimeZone, offset};

    use super::{Moment, TaskObject, beside};

    #[test]
    fn a_start_beside_a_due_takes_its_form_and_keeps_the_local_day() -> Result<(), jiff::Error> {
        let local = TimeZone::fixed(offset(2));
        let day = Moment::Date(date(2026, 12, 4));
        let late = Moment::utc("2026-12-04T23:30Z".parse()?);
        assert_eq!(
            beside(&late, &Moment::Date(date(2026, 12, 6)), &local),
            Moment::Date(date(2026, 12, 5))
        );
        assert_eq!(
            beside(
                &day,
                &Moment::Floating(date(2026, 12, 6).at(10, 0, 0, 0)),
                &local
            ),
            Moment::Floating(date(2026, 12, 4).at(0, 0, 0, 0))
        );
        assert_eq!(
            beside(&day, &Moment::utc("2026-12-06T10:00Z".parse()?), &local),
            Moment::utc("2026-12-03T22:00Z".parse()?)
        );
        let elsewhere = TimeZone::fixed(offset(-5));
        let due = Moment::Zoned {
            at: date(2026, 12, 6)
                .at(10, 0, 0, 0)
                .to_zoned(elsewhere.clone())?,
            tzid: Some("America/New_York".to_owned()),
        };
        let floating = Moment::Floating(date(2026, 12, 4).at(9, 0, 0, 0));
        assert_eq!(
            beside(&floating, &due, &local),
            Moment::Zoned {
                at: date(2026, 12, 4).at(2, 0, 0, 0).to_zoned(elsewhere)?,
                tzid: Some("America/New_York".to_owned()),
            }
        );
        assert_eq!(beside(&late, &due, &local), late);
        Ok(())
    }

    #[test]
    fn a_task_completed_by_another_client_under_an_unknown_status_word_stays_done() {
        let task = TaskObject::parse(
            "BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             BEGIN:VTODO\r\n\
             UID:0d17f5c4\r\n\
             SUMMARY:Book the hall\r\n\
             STATUS:PAID\r\n\
             PERCENT-COMPLETE:100\r\n\
             COMPLETED:20261208T180000Z\r\n\
             END:VTODO\r\n\
             END:VCALENDAR\r\n",
        );
        let task = task.expect("a to-do is read");
        assert!(task.todo.done());
    }
}
