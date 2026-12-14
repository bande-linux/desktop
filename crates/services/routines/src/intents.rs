//! The intents of the routines domain: what it serves, as the catalogue lists it.

use bande_intents::{Intent, List, Name, Ref, Refs, Text, Thing};
use bande_l10n::text;
use jiff::Zoned;

/// A routine: fixed intents that run by themselves.
#[derive(Thing)]
#[thing(id = "routines.routine", title = text!("Routine"))]
pub struct Routine {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    /// When it fires, shown in its zone.
    pub trigger: Option<Text<255>>,
    /// The intents it runs, in order.
    pub steps: Option<List<Text<64>, 10>>,
    /// The numbers of the steps that may run without the person there.
    pub unattended: Option<List<Text<8>, 10>>,
    /// When it first fires, in its zone.
    pub at: Option<Zoned>,
    /// How it repeats after the first fire, as an RFC 5545 rule.
    pub every: Option<Text<255>>,
    /// Whether one missed run runs once, or is not run at all.
    pub missed: Option<bool>,
    /// Whether it is asked for as a Quick Settings tile.
    pub tile: Option<bool>,
    #[thing(find)]
    pub enabled: Option<bool>,
    /// When it last fired.
    pub last: Option<Zoned>,
    /// Whether an agent made it.
    pub by_agent: Option<bool>,
}

/// Find routines by words of their names, or by whether they are on.
#[derive(Intent)]
#[intent(id = "routines.find", title = text!("Find Routines"), effects = [Read])]
pub struct Find {
    /// Words that are all in the routine's name; every routine when absent.
    pub text: Option<Text<256>>,
    /// Only those that are on, or those that are off.
    pub enabled: Option<bool>,
}

/// Get the properties of routines.
#[derive(Intent)]
#[intent(id = "routines.get", title = text!("Get Routines"), effects = [Read])]
pub struct Get {
    pub routines: Refs<Routine>,
    pub properties: List<Text<64>, 32>,
}

/// Make a routine: intents in order, with fixed values, and one time or rule that fires them.
#[derive(Intent)]
#[intent(
    id = "routines.create",
    title = text!("New Routine"),
    effects = [Change, Disrupt, Send, Show, Critical],
    undo
)]
pub struct Create {
    /// Its name.
    pub name: Text<255>,
    /// The first time it fires; without one it fires only by its key or tile.
    pub at: Option<Zoned>,
    /// How it repeats after the first fire, as an RFC 5545 rule such as "FREQ=WEEKLY;BYDAY=FR".
    pub every: Option<Text<255>>,
    /// Whether one missed run runs once; absent: it is not run.
    pub missed: Option<bool>,
    /// Whether it is asked for as a Quick Settings tile.
    pub tile: Option<bool>,
    /// The intents it runs, in order, such as "notes.create".
    pub steps: List<Text<64>, 10>,
    /// One JSON object per step, holding its values for that step's parameters.
    pub arguments: List<Text<65536>, 10>,
    /// The numbers, spelled "1", "2"…, of the steps that may run without the person there.
    pub unattended: List<Text<8>, 10>,
}

/// Change a routine; what is absent stays as it is.
#[derive(Intent)]
#[intent(
    id = "routines.update",
    title = text!("Change Routine"),
    effects = [Change, Disrupt, Send, Show, Critical],
    undo
)]
pub struct Update {
    pub routine: Ref<Routine>,
    /// Its name.
    pub name: Option<Text<255>>,
    /// The next time it fires; kept as it is when absent.
    pub at: Option<Zoned>,
    /// How it repeats after the first fire, as an RFC 5545 rule; empty: it no longer repeats.
    pub every: Option<Text<255>>,
    /// Whether one missed run runs once.
    pub missed: Option<bool>,
    /// Whether it is asked for as a Quick Settings tile.
    pub tile: Option<bool>,
    /// The intents it runs, in order.
    pub steps: Option<List<Text<64>, 10>>,
    /// One JSON object per step, holding its values for that step's parameters.
    pub arguments: Option<List<Text<65536>, 10>>,
    /// The steps that may run without the person there, by number.
    pub unattended: Option<List<Text<8>, 10>>,
}

/// Take a routine away, keeping it to bring back.
#[derive(Intent)]
#[intent(id = "routines.trash", title = text!("Trash Routine"), effects = [Change], undo)]
pub struct Trash {
    pub routine: Ref<Routine>,
}

/// Bring a trashed routine back.
#[derive(Intent)]
#[intent(id = "routines.restore", title = text!("Restore Routine"), effects = [Change], undo)]
pub struct Restore {
    pub routine: Ref<Routine>,
}

/// Run a routine now.
#[derive(Intent)]
#[intent(
    id = "routines.start",
    title = text!("Run Routine"),
    effects = [Change, Disrupt, Send, Show, Critical]
)]
pub struct Start {
    pub routine: Ref<Routine>,
}

/// Turn a routine on or off.
#[derive(Intent)]
#[intent(
    id = "routines.set_enabled",
    title = text!("Turn Routine On or Off"),
    effects = [Change, Disrupt, Send, Show, Critical],
    undo
)]
pub struct SetEnabled {
    pub routine: Ref<Routine>,
    pub enabled: bool,
}

/// Put a routine back as it was; only an undo names this.
#[derive(Intent)]
#[intent(
    id = "routines.put_back",
    title = text!("Put Routine Back"),
    effects = [Change, Disrupt, Send, Show, Critical]
)]
pub struct PutBack {
    pub routine: Ref<Routine>,
    /// The whole routine as it was, as the undo was given it.
    pub stored: Text<65536>,
}
