use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use bande_intents::{
    Describe, Domain, Done, Effect, Find, Found, Job, Limits, List, Manifests, Name, Perform, Plan,
    Ref, Refusal, Row, RowKind, Store, Text, Undo, Wanted, domain,
};
use bande_l10n::{tr, trn};
use bande_notify::{App, AppRule, Banners, Notices};
use bande_xdg::{Locale, applications, current_desktops, data_dirs, find_app, is_installed};

use crate::intents::{
    self, BODY_BYTES, Create, Delivery, Dismiss, FindRule, Notification, RestoreRule, Rule,
    SetRule, TITLE_BYTES,
};

const DOMAIN: &str = "notifications";
const PERSON: &str = "Bande";
const RULE: &str = "rule";

pub struct Delivered {
    notices: Notices,
    started: String,
    made_by: Mutex<BTreeMap<u32, String>>,
}

pub struct RuleChange {
    app: App,
    before: AppRule,
}

fn clip<const LIMIT: usize>(text: &str) -> Text<LIMIT> {
    Text::from(&text[..text.floor_char_boundary(LIMIT)])
}

fn delivery(rule: AppRule) -> Delivery {
    match (rule.allow, rule.banners, rule.in_center, rule.sound) {
        (false, ..) | (true, Banners::Off, false, false) => Delivery::Off,
        (true, Banners::Off, true, false) => Delivery::Quiet,
        (true, ..) => Delivery::On,
    }
}

fn applied(rule: AppRule, wanted: Delivery) -> AppRule {
    let allowed = AppRule {
        allow: true,
        ..rule
    };
    match wanted {
        Delivery::On if delivery(allowed) == Delivery::On => allowed,
        Delivery::On => AppRule::default(),
        Delivery::Quiet => AppRule {
            allow: true,
            banners: Banners::Off,
            in_center: true,
            sound: false,
        },
        Delivery::Off => AppRule {
            allow: false,
            ..rule
        },
    }
}

fn stored(rule: AppRule) -> String {
    format!(
        "{} {} {} {}",
        rule.allow,
        rule.banners.keyword(),
        rule.in_center,
        rule.sound
    )
}

fn parsed(text: &str) -> Option<AppRule> {
    let mut words = text.split(' ');
    let rule = AppRule {
        allow: words.next()?.parse().ok()?,
        banners: Banners::parse(words.next()?)?,
        in_center: words.next()?.parse().ok()?,
        sound: words.next()?.parse().ok()?,
    };
    words.next().is_none().then_some(rule)
}

fn delivery_label(delivery: Delivery) -> String {
    match delivery {
        Delivery::On => tr!("On"),
        Delivery::Quiet => tr!("Quiet"),
        Delivery::Off => tr!("Off"),
    }
}

fn no_app() -> Refusal {
    Refusal::not_found(tr!("There is no such app"))
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("That notification has gone"))
}

impl Delivered {
    pub fn new(notices: Notices) -> Self {
        Self {
            notices,
            started: format!("{:x}", jiff::Timestamp::now().as_nanosecond()),
            made_by: Mutex::default(),
        }
    }

    fn made_by(&self) -> MutexGuard<'_, BTreeMap<u32, String>> {
        self.made_by.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn installed(&self, app: &Ref<intents::App>) -> Result<App, Refusal> {
        let group = app.token();
        if Self::app_of(group).is_none() {
            return Err(no_app());
        }
        if let Some(known) = self
            .notices
            .apps()
            .into_iter()
            .find(|known| known.group == group)
        {
            return Ok(known);
        }
        let entries = applications(
            &data_dirs(),
            Locale::from_env().as_ref(),
            &current_desktops(),
        );
        Ok(App {
            group: group.to_owned(),
            name: find_app(&entries, group)
                .map_or_else(|| group.to_owned(), |entry| entry.name.clone()),
            rule: AppRule::default(),
        })
    }

    fn app_of(group: &str) -> Option<Ref<intents::App>> {
        let desktop_id = group
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
            && !group.starts_with('.');
        (desktop_id && is_installed(group)).then(|| Ref::new(group))
    }

    fn reference(&self, id: u32) -> Ref<Notification> {
        Ref::new(&format!("{}-{id:x}", self.started))
    }

    fn id_of(&self, reference: &Ref<Notification>) -> Option<u32> {
        let (started, id) = reference.token().split_once('-')?;
        (started == self.started)
            .then(|| u32::from_str_radix(id, 16).ok())
            .flatten()
    }

    fn reads_domains_of(manifests: &Manifests, group: &str, limits: &Limits) -> bool {
        manifests
            .iter()
            .filter(|manifest| manifest.bus == group)
            .flat_map(|manifest| manifest.intents.keys())
            .any(|id| limits.allows(domain(id), Effect::Read))
    }

    fn shown(&self, limits: &Limits) -> Vec<(bande_notify::Notification, jiff::Timestamp)> {
        let manifests = limits.agent().map(|_| Manifests::installed());
        let made_by = self.made_by().clone();
        let visible = |notification: &bande_notify::Notification| {
            if !limits.covers(DOMAIN, self.reference(notification.id).as_str()) {
                return false;
            }
            let (Some(agent), Some(manifests)) = (limits.agent(), &manifests) else {
                return true;
            };
            made_by.get(&notification.id).map(String::as_str) == Some(agent)
                || Self::reads_domains_of(manifests, notification.group(), limits)
        };
        self.notices
            .notifications()
            .into_iter()
            .filter(|(notification, _)| visible(notification))
            .collect()
    }

    fn notification(
        &self,
        reference: &Ref<Notification>,
        limits: &Limits,
    ) -> Result<(bande_notify::Notification, jiff::Timestamp), Refusal> {
        let id = self.id_of(reference).ok_or_else(gone)?;
        self.shown(limits)
            .into_iter()
            .find(|(notification, _)| notification.id == id)
            .ok_or_else(gone)
    }

    fn rule_change(
        &self,
        app: &Ref<intents::App>,
        limits: &Limits,
        after: AppRule,
    ) -> Result<Plan<RuleChange>, Refusal> {
        if !limits.covers(DOMAIN, rule_reference(app).as_str()) {
            return Err(no_app());
        }
        let known = self.installed(app)?;
        let (from, to) = (delivery(known.rule), delivery(after));
        let effect = match limits.agent().is_some() && to != Delivery::On {
            true => Effect::Disrupt,
            false => Effect::Change,
        };
        let name = Name::new(&known.name).as_str().to_owned();
        Ok(Plan {
            effects: vec![effect],
            summary: tr!(
                "Notifications of {app}: {from} to {to}",
                app = name.clone(),
                from = delivery_label(from),
                to = delivery_label(to)
            ),
            rows: vec![
                Row::new(RowKind::Thing, tr!("App"), name),
                Row::new(RowKind::Text, tr!("From"), delivery_label(from)),
                Row::new(RowKind::Text, tr!("To"), delivery_label(to)),
            ],
            references: vec![rule_reference(app).to_string()],
            prepared: RuleChange {
                before: known.rule,
                app: App {
                    rule: after,
                    ..known
                },
            },
        })
    }

    fn unchanged(&self, change: &RuleChange) -> Result<(), Refusal> {
        let now = self
            .notices
            .apps()
            .into_iter()
            .find(|app| app.group == change.app.group)
            .map_or_else(AppRule::default, |app| app.rule);
        match now == change.before {
            true => Ok(()),
            false => Err(Refusal::conflict(tr!(
                "The notifications of {app} were changed by something else",
                app = change.app.name.clone()
            ))),
        }
    }
}

fn rule_reference(app: &Ref<intents::App>) -> Ref<Rule> {
    Ref::new(app.token())
}

impl Store for Delivered {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        if let Some(rule) = Ref::<Rule>::parse(reference) {
            return Ok(stored(self.installed(&Ref::new(rule.token()))?.rule));
        }
        let notification = Ref::<Notification>::parse(reference).ok_or_else(gone)?;
        self.notification(&notification, &Limits::default())
            .map(|_| String::new())
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(restore) = undo.arguments::<RestoreRule>() {
            let now = stored(self.installed(&restore.app)?.rule);
            return Ok((now != restore.stored.0).then_some(undo));
        }
        Ok(Some(undo))
    }
}

impl Describe<Notification> for Delivered {
    fn describe(
        &self,
        thing: &Ref<Notification>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Notification, Refusal> {
        let (notification, made) = self.notification(thing, limits)?;
        let previews = !self.notices.hides_previews();
        Ok(Notification {
            reference: thing.clone(),
            title: clip::<TITLE_BYTES>(&notification.summary),
            app: Self::app_of(notification.group()),
            body: (wanted.has("body") && previews && !notification.body.is_empty())
                .then(|| clip::<BODY_BYTES>(&notification.body)),
            made: Some(made.to_zoned(jiff::tz::TimeZone::system())),
        })
    }
}

impl Describe<Rule> for Delivered {
    fn describe(
        &self,
        thing: &Ref<Rule>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Rule, Refusal> {
        let app = Ref::<intents::App>::new(thing.token());
        if !limits.covers(DOMAIN, thing.as_str()) {
            return Err(no_app());
        }
        let known = self.installed(&app)?;
        Ok(Rule {
            reference: thing.clone(),
            title: Name::new(&known.name),
            app: Some(app),
            rule: Some(delivery(known.rule)),
        })
    }
}

impl Find<Delivered> for intents::Find {
    type Thing = Notification;

    fn find(self, owner: &Delivered, limits: &Limits) -> Result<Found<Notification>, Refusal> {
        let group = match &self.app {
            Some(app) => Some(owner.installed(app)?.group),
            None => None,
        };
        let words: Vec<String> = self
            .text
            .as_ref()
            .map(|text| text.0.split_whitespace().map(str::to_lowercase).collect())
            .unwrap_or_default();
        let previews = !owner.notices.hides_previews();
        let mut shown = owner.shown(limits);
        shown.sort_by_key(|(_, made)| std::cmp::Reverse(*made));
        let references = shown
            .into_iter()
            .filter(|(notification, _)| {
                group
                    .as_deref()
                    .is_none_or(|group| notification.group() == group)
            })
            .filter(|(notification, _)| {
                let said = match previews {
                    true => format!("{} {}", notification.summary, notification.body),
                    false => notification.summary.clone(),
                }
                .to_lowercase();
                words.iter().all(|word| said.contains(word.as_str()))
            })
            .map(|(notification, _)| owner.reference(notification.id))
            .collect();
        Ok(Found {
            references,
            matched_foreign: !words.is_empty(),
        })
    }
}

impl Find<Delivered> for FindRule {
    type Thing = Rule;

    fn find(self, owner: &Delivered, limits: &Limits) -> Result<Found<Rule>, Refusal> {
        let apps: Vec<Ref<intents::App>> = match &self.app {
            Some(app) => vec![Ref::new(&owner.installed(app)?.group)],
            None => owner
                .notices
                .apps()
                .iter()
                .filter_map(|app| Delivered::app_of(&app.group))
                .collect(),
        };
        Ok(Found::new(
            apps.iter()
                .map(rule_reference)
                .filter(|rule| limits.covers(DOMAIN, rule.as_str()))
                .collect(),
        ))
    }
}

impl Perform<Delivered> for Create {
    type Prepared = (Self, Option<String>);
    type Output = ();

    fn prepare(self, _owner: &Delivered, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        let mut rows = vec![Row::new(RowKind::Text, tr!("Title"), self.title.0.clone())];
        if let Some(body) = &self.body {
            rows.push(Row::new(RowKind::Text, tr!("Text"), body.0.clone()));
        }
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!(
                "Show the notification “{title}”",
                title = self.title.0.clone()
            ),
            rows,
            references: Vec::new(),
            prepared: (self, limits.agent().map(str::to_owned)),
        })
    }

    fn perform(
        (create, agent): Self::Prepared,
        owner: &Delivered,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        let from = agent.clone().unwrap_or_else(|| PERSON.to_owned());
        let id = owner.notices.post(bande_notify::Notification {
            app_name: from.clone(),
            summary: create.title.0,
            body: create.body.map(|body| body.0).unwrap_or_default(),
            ..bande_notify::Notification::default()
        });
        let shown: Vec<u32> = owner
            .notices
            .notifications()
            .iter()
            .map(|(notification, _)| notification.id)
            .collect();
        if !shown.contains(&id) {
            return Err(Refusal::unavailable(tr!(
                "Notifications from {app} are turned off",
                app = from
            )));
        }
        if let Some(agent) = agent {
            let mut made_by = owner.made_by();
            made_by.retain(|id, _| shown.contains(id));
            made_by.insert(id, agent);
        }
        let undo = Undo::by(Dismiss {
            notifications: List(vec![owner.reference(id)]),
            app: None,
        })?;
        Ok(Done::undone_by((), undo))
    }
}

impl Perform<Delivered> for SetRule {
    type Prepared = RuleChange;
    type Output = ();

    fn prepare(self, owner: &Delivered, limits: &Limits) -> Result<Plan<RuleChange>, Refusal> {
        let known = owner.installed(&self.app)?;
        owner.rule_change(&self.app, limits, applied(known.rule, self.rule))
    }

    fn perform(change: RuleChange, owner: &Delivered, job: &Job) -> Result<Done<()>, Refusal> {
        owner.unchanged(&change)?;
        let app = Ref::<intents::App>::new(&change.app.group);
        let undo = Undo::by(RestoreRule {
            app: app.clone(),
            stored: Text::from(stored(change.before)),
        })?
        .touching(&rule_reference(&app), &[RULE]);
        job.keep(undo.clone())?;
        let changed = change.app.rule != change.before;
        owner.notices.set_rule(change.app);
        Ok(match changed {
            true => Done::undone_by((), undo),
            false => Done::new(()),
        })
    }
}

impl Perform<Delivered> for RestoreRule {
    type Prepared = RuleChange;
    type Output = ();

    fn prepare(self, owner: &Delivered, limits: &Limits) -> Result<Plan<RuleChange>, Refusal> {
        let rule = parsed(&self.stored.0).ok_or_else(|| Refusal::invalid("stored", Vec::new()))?;
        owner.rule_change(&self.app, limits, rule)
    }

    fn perform(change: RuleChange, owner: &Delivered, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.unchanged(&change)?;
        owner.notices.set_rule(change.app);
        Ok(Done::new(()))
    }
}

impl Perform<Delivered> for Dismiss {
    type Prepared = Vec<u32>;
    type Output = ();

    fn prepare(self, owner: &Delivered, limits: &Limits) -> Result<Plan<Vec<u32>>, Refusal> {
        let shown = owner.shown(limits);
        let mut ids = Vec::new();
        for reference in &self.notifications.0 {
            let id = owner.id_of(reference).ok_or_else(gone)?;
            if !shown.iter().any(|(notification, _)| notification.id == id) {
                return Err(gone());
            }
            ids.push(id);
        }
        if let Some(app) = &self.app {
            let group = owner.installed(app)?.group;
            ids.extend(
                shown
                    .iter()
                    .filter(|(notification, _)| notification.group() == group)
                    .map(|(notification, _)| notification.id),
            );
        }
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Err(Refusal::invalid(
                "notifications",
                vec!["notifications".to_owned(), "app".to_owned()],
            ));
        }
        let own = limits.agent().is_none_or(|agent| {
            let made_by = owner.made_by();
            ids.iter()
                .all(|id| made_by.get(id).map(String::as_str) == Some(agent))
        });
        Ok(Plan {
            effects: vec![match own {
                true => Effect::Change,
                false => Effect::Disrupt,
            }],
            summary: trn!(
                "Dismiss {count} notification",
                "Dismiss {count} notifications",
                count = ids.len()
            ),
            rows: vec![Row::new(
                RowKind::Count,
                tr!("Notifications"),
                ids.len().to_string(),
            )],
            references: ids
                .iter()
                .map(|id| owner.reference(*id).to_string())
                .collect(),
            prepared: ids,
        })
    }

    fn perform(ids: Vec<u32>, owner: &Delivered, _job: &Job) -> Result<Done<()>, Refusal> {
        for id in ids {
            owner.notices.dismiss(id)?;
            owner.made_by().remove(&id);
        }
        Ok(Done::new(()))
    }
}

pub fn notifications(notices: Arc<OnceLock<Notices>>) -> Domain<Delivered> {
    Domain::new(move |_connection| {
        notices
            .get()
            .cloned()
            .map(Delivered::new)
            .ok_or_else(|| Refusal::unavailable(tr!("The notifications are not served here")))
    })
    .find::<intents::Find>()
    .find::<FindRule>()
    .perform::<Create>()
    .perform::<SetRule>()
    .private::<RestoreRule>()
    .perform::<Dismiss>()
}
