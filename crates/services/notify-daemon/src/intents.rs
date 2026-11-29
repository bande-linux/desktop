use bande_intents::{Intent, List, Name, Ref, Referent, Text, Thing, Words};
use bande_l10n::text;

pub const TITLE_BYTES: usize = 255;
pub const BODY_BYTES: usize = 4096;
const LISTED: usize = 1000;

/// An application, by its desktop file id.
pub struct App;

impl Referent for App {
    const TYPES: &'static [&'static str] = &["apps.app"];
}

/// A notification that is on screen or in the notification centre.
#[derive(Thing)]
#[thing(id = "notifications.notification", title = text!("Notification"))]
pub struct Notification {
    pub reference: Ref<Self>,
    #[thing(foreign)]
    pub title: Text<TITLE_BYTES>,
    #[thing(find)]
    pub app: Option<Ref<App>>,
    #[thing(foreign, content)]
    pub body: Option<Text<BODY_BYTES>>,
    #[thing(find)]
    pub made: Option<jiff::Zoned>,
}

/// How an application's notifications reach the person.
#[derive(Thing)]
#[thing(id = "notifications.rule", title = text!("Notification Rule"))]
pub struct Rule {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub app: Option<Ref<App>>,
    #[thing(find)]
    pub rule: Option<Delivery>,
}

/// Shown and heard; kept in the notification centre only; not at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Delivery {
    On,
    Quiet,
    Off,
}

/// Find notifications, by words of what they say or by their application.
#[derive(Intent)]
#[intent(id = "notifications.find", title = text!("Find Notifications"), effects = [Read, ReadForeign])]
pub struct Find {
    pub text: Option<Text<256>>,
    pub app: Option<Ref<App>>,
}

/// Find how applications may notify.
#[derive(Intent)]
#[intent(id = "notifications.find_rule", title = text!("Find Notification Rules"), effects = [Read])]
pub struct FindRule {
    pub app: Option<Ref<App>>,
}

/// Show a notification, without actions; an agent's is shown with its name.
#[derive(Intent)]
#[intent(id = "notifications.create", title = text!("Show Notification"), effects = [Show], undo)]
pub struct Create {
    pub title: Text<TITLE_BYTES>,
    pub body: Option<Text<BODY_BYTES>>,
}

/// Choose how an application may notify.
#[derive(Intent)]
#[intent(
    id = "notifications.set_rule",
    title = text!("Change Notification Rule"),
    effects = [Change, Disrupt],
    undo
)]
pub struct SetRule {
    pub app: Ref<App>,
    pub rule: Delivery,
}

#[derive(Intent)]
#[intent(
    id = "notifications.restore_rule",
    title = text!("Change Notification Rule"),
    effects = [Change, Disrupt]
)]
pub struct RestoreRule {
    pub app: Ref<App>,
    pub stored: Text<64>,
}

/// Close notifications, or all of an application's.
#[derive(Intent)]
#[intent(id = "notifications.dismiss", title = text!("Dismiss Notifications"), effects = [Change, Disrupt])]
pub struct Dismiss {
    pub notifications: List<Ref<Notification>, LISTED>,
    pub app: Option<Ref<App>>,
}
