use bande_intents::{Intent, Level, Name, Ref, Referent, Text, Thing, Words};
use bande_l10n::text;
use jiff::Span;

pub const TEXT_BYTES: usize = 255;

/// An application, by its desktop file id.
pub struct App;

impl Referent for App {
    const TYPES: &'static [&'static str] = &["apps.app"];
}

/// A player of sound or video that is open, of any application.
#[derive(Thing)]
#[thing(id = "media.player", title = text!("Player"))]
pub struct Player {
    pub reference: Ref<Self>,
    /// What it plays.
    #[thing(foreign)]
    pub title: Text<TEXT_BYTES>,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub app: Option<Ref<App>>,
    #[thing(find)]
    pub state: Option<State>,
    #[thing(foreign, find)]
    pub artist: Option<Text<TEXT_BYTES>>,
    pub position: Option<Span>,
    #[thing(find)]
    pub length: Option<Span>,
    #[thing(find)]
    pub level: Option<Level>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum State {
    Playing,
    Paused,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Track {
    Next,
    Previous,
}

/// Find the players that are open.
#[derive(Intent)]
#[intent(id = "media.find", title = text!("Find Players"), effects = [Read, ReadForeign])]
pub struct Find {}

/// Play; without a player, in the one that plays, else the first that is paused or stopped.
#[derive(Intent)]
#[intent(
    id = "media.start",
    title = text!("Play"),
    effects = [Change, Disrupt],
    undo,
    phrases = [phrase(text!("play"))]
)]
pub struct Start {
    pub player: Option<Ref<Player>>,
}

/// Pause; without a player, the one that plays.
#[derive(Intent)]
#[intent(
    id = "media.pause",
    title = text!("Pause"),
    effects = [Change],
    undo,
    phrases = [phrase(text!("pause"))]
)]
pub struct Pause {
    pub player: Option<Ref<Player>>,
}

/// Go to the next or the previous track.
#[derive(Intent)]
#[intent(
    id = "media.set_track",
    title = text!("Change Track"),
    effects = [Change, Disrupt],
    phrases = [
        phrase(text!("next track"), track = "next"),
        phrase(text!("previous track"), track = "previous")
    ]
)]
pub struct SetTrack {
    pub player: Option<Ref<Player>>,
    pub track: Track,
}

/// Set how loud a player plays.
#[derive(Intent)]
#[intent(id = "media.set_volume", title = text!("Change Player Volume"), effects = [Change, Disrupt], undo)]
pub struct SetVolume {
    pub player: Option<Ref<Player>>,
    pub level: Level,
}

/// Go to a place in what a player plays.
#[derive(Intent)]
#[intent(id = "media.set_position", title = text!("Go To"), effects = [Change, Disrupt], undo)]
pub struct SetPosition {
    pub player: Option<Ref<Player>>,
    pub position: Span,
}

/// Show a player's window to the person.
#[derive(Intent)]
#[intent(id = "media.open", title = text!("Show Player"), effects = [Show, Disrupt])]
pub struct Open {
    pub player: Ref<Player>,
}
