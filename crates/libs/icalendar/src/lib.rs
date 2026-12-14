//! iCalendar (RFC 5545) values on top of its content lines: dates, date-times and durations,
//! time zones from `VTIMEZONE`, recurrence rules and their expansion, and alarms.

mod alarm;
mod rule;
mod tz;
mod value;

pub use alarm::{Alarm, Trigger};
pub use rule::{DaySpec, Frequency, MAX_PERIODS, Rule};
pub use tz::{Zones, vtimezone};
pub use value::{Duration, InstanceKey, Moment, moments};
