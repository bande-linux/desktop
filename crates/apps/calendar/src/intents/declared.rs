use bande_intents::{Address, Intent, List, Name, Ref, Refs, Text, Thing, Url, Words};
use bande_l10n::text;
use jiff::civil::Date;
use jiff::{Span, Zoned};

/// The most bytes of an event as a calendar stores it.
pub const DATA: usize = 16 * 1024 * 1024;

/// An event, or one of those of a series.
#[derive(Thing)]
#[thing(id = "calendar.event", title = text!("Event"))]
pub struct Event {
    pub reference: Ref<Self>,
    pub foreign: Vec<&'static str>,
    pub title: Text<1024>,
    #[thing(find)]
    pub starts: Option<Zoned>,
    #[thing(find)]
    pub ends: Option<Zoned>,
    pub all_day: Option<bool>,
    #[thing(find)]
    pub calendar: Option<Ref<Calendar>>,
    #[thing(foreign)]
    pub place: Option<Text<1024>>,
    #[thing(foreign, content)]
    pub notes: Option<Text<65536>>,
    #[thing(foreign)]
    pub url: Option<Url>,
    pub repeats: Option<Text<1024>>,
    pub alerts: Option<List<Span, 10>>,
    #[thing(foreign)]
    pub attendees: Option<List<Address, 100>>,
    pub answer: Option<Answer>,
    pub shared: Option<bool>,
}

/// A calendar.
#[derive(Thing)]
#[thing(id = "calendar.calendar", title = text!("Calendar"))]
pub struct Calendar {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub colour: Option<Text<32>>,
    #[thing(find)]
    pub shown: Option<bool>,
    #[thing(find)]
    pub read_only: Option<bool>,
    #[thing(find)]
    pub shared: Option<bool>,
}

/// What the person answered to an invitation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Answer {
    Accept,
    Tentative,
    Decline,
    Pending,
}

/// What the person can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Choice {
    Accept,
    Tentative,
    Decline,
}

/// Which events of a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Which {
    This,
    ThisAndFollowing,
    All,
}

/// Find events. Without times each is given once, a series as its next event; with them, every
/// event that starts in between, of two years when only one is given.
#[derive(Intent)]
#[intent(
    id = "calendar.find",
    title = text!("Find Events"),
    effects = [Read, ReadForeign]
)]
pub struct Find {
    /// Words of their titles, places, notes or guests.
    pub text: Option<Text<256>>,
    pub starts_after: Option<Zoned>,
    pub starts_before: Option<Zoned>,
    pub calendar: Option<Ref<Calendar>>,
    /// Invitations with this answer.
    pub answer: Option<Answer>,
    /// Those that were removed and can be brought back.
    pub trash: bool,
    /// Those selected in the window.
    pub current: bool,
}

/// Get properties of events.
#[derive(Intent)]
#[intent(id = "calendar.get", title = text!("Get Events"), effects = [Read, ReadForeign])]
pub struct Get {
    pub events: Refs<Event>,
    pub properties: List<Text<64>, 32>,
}

/// Find calendars.
#[derive(Intent)]
#[intent(id = "calendar.find_calendar", title = text!("Find Calendars"), effects = [Read])]
pub struct FindCalendar {
    /// Words of their names; every calendar when absent.
    pub text: Option<Text<256>>,
}

/// Make an event.
#[derive(Intent)]
#[intent(
    id = "calendar.create",
    title = text!("Create Event"),
    effects = [Change, Send],
    undo
)]
pub struct Create {
    pub title: Text<255>,
    pub starts: Zoned,
    /// An hour after it starts, or that day, when absent.
    pub ends: Option<Zoned>,
    /// Whole days; `ends` is then the day after the last.
    pub all_day: bool,
    /// The one chosen in Settings when absent.
    pub calendar: Option<Ref<Calendar>>,
    pub place: Option<Text<1024>>,
    pub url: Option<Url>,
    pub notes: Option<Text<65536>>,
    /// A recurrence rule, such as "FREQ=WEEKLY;BYDAY=MO".
    pub repeats: Option<Text<1024>>,
    /// How long before it starts; as chosen in Settings when absent.
    pub alerts: Option<List<Span, 10>>,
    /// The people to invite.
    pub attendees: List<Address, 100>,
}

/// Change an event.
#[derive(Intent)]
#[intent(
    id = "calendar.update",
    title = text!("Change Event"),
    effects = [Change, Send],
    undo
)]
pub struct Update {
    pub event: Ref<Event>,
    /// Which events of a series; only this one when absent.
    pub span: Option<Which>,
    pub title: Option<Text<255>>,
    pub starts: Option<Zoned>,
    /// Moves with the start when absent.
    pub ends: Option<Zoned>,
    /// Whole days; `ends` is then the day after the last.
    pub all_day: Option<bool>,
    pub calendar: Option<Ref<Calendar>>,
    pub place: Option<Text<1024>>,
    pub url: Option<Text<8192>>,
    pub notes: Option<Text<65536>>,
    /// A recurrence rule, or nothing to not repeat.
    pub repeats: Option<Text<1024>>,
    pub alerts: Option<List<Span, 10>>,
    /// Everyone who is invited.
    pub attendees: Option<List<Address, 100>>,
}

/// Remove an event.
#[derive(Intent)]
#[intent(
    id = "calendar.trash",
    title = text!("Remove Event"),
    effects = [Change, Send],
    undo
)]
pub struct Trash {
    pub event: Ref<Event>,
    /// Which events of a series; only this one when absent.
    pub span: Option<Which>,
}

/// Bring a removed event back.
#[derive(Intent)]
#[intent(
    id = "calendar.restore",
    title = text!("Bring Back Event"),
    effects = [Change, Send],
    undo
)]
pub struct Restore {
    pub event: Ref<Event>,
}

/// Answer an invitation.
#[derive(Intent)]
#[intent(id = "calendar.set_answer", title = text!("Answer Invitation"), effects = [Send])]
pub struct SetAnswer {
    pub event: Ref<Event>,
    pub answer: Choice,
}

/// Show an event or a day to the person.
#[derive(Intent)]
#[intent(
    id = "calendar.open",
    title = text!("Show in Calendar"),
    effects = [Show],
    phrases = [phrase(text!("show event {event}"))]
)]
pub struct Open {
    pub event: Option<Ref<Event>>,
    pub date: Option<Date>,
}

#[derive(Intent)]
#[intent(id = "calendar.put_back", title = text!("Change Event"), effects = [Change, Send])]
pub struct PutBack {
    pub event: Ref<Event>,
    pub calendar: Ref<Calendar>,
    pub earlier: Text<DATA>,
    pub added: Option<Ref<Event>>,
}
