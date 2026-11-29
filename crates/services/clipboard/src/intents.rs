use bande_intents::{
    Domain, Done, Effect, Intent, Job, Limits, Owner, Perform, Plan, Ref, Referent, Refusal, Row,
    RowKind, Store, Text, Undo,
};
use bande_l10n::{text, tr, trn};
use bande_notify::Urgency;
use bande_notify::client::{NotificationsProxy, Request, notify};
use zbus::blocking::Connection;

use crate::bus::{BUS_NAME, ClipboardHistory, INTERFACE, OBJECT_PATH, lock, now, text_contents};
use crate::history::{Contents, text_of};

const PROGRAM: &str = "/usr/bin/bande-clipboard";
const TEXT_BYTES: usize = 1024 * 1024;
const SHOWN_CHARACTERS: usize = 80;
const PERSON_MOMENT: u64 = 60;
const HELD: &str = "held";

pub struct Item;

impl Referent for Item {
    const TYPES: &'static [&'static str] = &["clipboard.item"];
}

/// Copy text, as if the person had copied it.
#[derive(Intent)]
#[intent(id = "clipboard.set", title = text!("Copy"), effects = [Change, Disrupt, Send], undo)]
pub struct Set {
    pub text: Text<TEXT_BYTES>,
}

#[derive(Intent)]
#[intent(id = "clipboard.restore", title = text!("Copy"), effects = [Change, Disrupt, Send])]
pub struct Restore {
    pub item: Ref<Item>,
}

/// Forget what was copied, or what was copied longer ago than `older_than`.
#[derive(Intent)]
#[intent(id = "clipboard.delete", title = text!("Clear Clipboard History"), effects = [Disrupt])]
pub struct Delete {
    pub older_than: Option<jiff::Span>,
}

pub struct Clipboard {
    pasting: ClipboardHistory,
    connection: Connection,
}

pub struct Copy {
    contents: Contents,
    agent: Option<String>,
    item: Option<u64>,
}

fn item(id: u64) -> Ref<Item> {
    Ref::new(&format!("{id:x}"))
}

fn id_of(item: &Ref<Item>) -> Option<u64> {
    u64::from_str_radix(item.token(), 16).ok()
}

fn shown(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    match line.chars().count() > SHOWN_CHARACTERS || line.len() < text.trim_end().len() {
        true => format!(
            "{}…",
            line.chars().take(SHOWN_CHARACTERS).collect::<String>()
        ),
        false => line.to_owned(),
    }
}

fn shows_as_written(character: char) -> bool {
    !character.is_control()
        && !matches!(
            character,
            '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
}

fn one_line(text: &str) -> bool {
    !text.is_empty() && text.chars().all(shows_as_written)
}

impl Clipboard {
    fn shared(&self) -> Result<bool, Refusal> {
        match NotificationsProxy::new(&self.connection).and_then(|center| center.get_presentation())
        {
            Ok((_, _, _, screen_shared, _)) => Ok(screen_shared),
            Err(error) if bande_bus::is_unowned(&error) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn effects(&self, text: &str, agent: bool) -> Result<Vec<Effect>, Refusal> {
        let shared = self.shared()?;
        let history = lock(&self.pasting.history);
        let held = agent
            && (history.is_concealed()
                || history.copied_by_person_after(now().saturating_sub(PERSON_MOMENT)));
        Ok(match (shared, held || !one_line(text)) {
            (true, true) => vec![Effect::Send, Effect::Disrupt],
            (true, false) => vec![Effect::Send],
            (false, true) => vec![Effect::Disrupt],
            (false, false) => vec![Effect::Change],
        })
    }

    fn plan(&self, text: &str, copy: Copy) -> Result<Plan<Copy>, Refusal> {
        let effects = self.effects(text, copy.agent.is_some())?;
        Ok(match copy.item {
            Some(_) => Plan {
                effects,
                summary: tr!("Copy again what was copied before"),
                rows: Vec::new(),
                references: Vec::new(),
                prepared: copy,
            },
            None => Plan {
                effects,
                summary: tr!("Copy “{text}”", text = shown(text)),
                rows: vec![Row::new(RowKind::Text, tr!("Text"), text)],
                references: Vec::new(),
                prepared: copy,
            },
        })
    }

    fn still(&self, copy: &Copy, job: &Job) -> Result<(), Refusal> {
        let text = text_of(&copy.contents).unwrap_or_default();
        let found: Vec<Effect> = self
            .effects(&text, copy.agent.is_some())?
            .into_iter()
            .filter(|effect| *effect != Effect::Change)
            .collect();
        job.still(&found)
    }

    fn copy(&self, copy: Copy) -> Result<u64, Refusal> {
        let mut history = lock(&self.pasting.history);
        let contents = match copy.item {
            Some(id) => history.promote(id, now()).ok_or_else(gone)?,
            None => {
                if !history.record(copy.contents.clone(), now()) {
                    return Err(Refusal::failed(tr!("This cannot be copied")));
                }
                copy.contents
            }
        };
        history.set_by_intent();
        let copied = history.current().map(|entry| entry.id).ok_or_else(gone)?;
        drop(history);
        self.pasting
            .hand_over(contents)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        if let Err(error) =
            self.connection
                .emit_signal(None::<()>, OBJECT_PATH, INTERFACE, "Changed", &())
        {
            tracing::debug!("cannot announce a new copy: {error}");
        }
        if let Some(agent) = copy.agent {
            self.tell(&agent);
        }
        Ok(copied)
    }

    fn tell(&self, agent: &str) {
        let summary = tr!("{agent} copied to the clipboard", agent = agent);
        let told = notify(
            &self.connection,
            &Request {
                app_name: agent,
                replaces_id: 0,
                app_icon: "",
                summary: &summary,
                body: "",
                actions: &[],
                urgency: Urgency::Low,
                sound: None,
                desktop_entry: None,
            },
        );
        if let Err(error) = told {
            tracing::warn!("cannot tell that {agent} copied: {error}");
        }
    }
}

fn gone() -> Refusal {
    Refusal::not_found(tr!("That is no longer in the clipboard history"))
}

impl Store for Clipboard {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let id = Ref::<Item>::parse(reference)
            .as_ref()
            .and_then(id_of)
            .ok_or_else(gone)?;
        let history = lock(&self.pasting.history);
        let entry = history.get(id).ok_or_else(gone)?;
        let held = history.current().is_some_and(|current| current.id == id);
        Ok(format!("{} {held}", entry.copied))
    }

    fn recover(&self, _undo: Undo) -> Result<Option<Undo>, Refusal> {
        Ok(None)
    }
}

impl Perform<Clipboard> for Set {
    type Prepared = Copy;
    type Output = ();

    fn prepare(self, owner: &Clipboard, limits: &Limits) -> Result<Plan<Copy>, Refusal> {
        let copy = Copy {
            contents: text_contents(&self.text.0),
            agent: limits.agent().map(str::to_owned),
            item: None,
        };
        owner.plan(&self.text.0, copy)
    }

    fn perform(copy: Copy, owner: &Clipboard, job: &Job) -> Result<Done<()>, Refusal> {
        owner.still(&copy, job)?;
        let earlier = lock(&owner.pasting.history)
            .current()
            .filter(|entry| text_of(&entry.contents) != text_of(&copy.contents))
            .map(|entry| entry.id);
        let undo = earlier
            .map(|id| Undo::by(Restore { item: item(id) }))
            .transpose()?;
        if let Some(undo) = &undo {
            job.keep(undo.clone())?;
        }
        let copied = match owner.copy(copy) {
            Ok(copied) => copied,
            Err(refusal) => {
                if undo.is_some() {
                    job.not_done()?;
                }
                return Err(refusal);
            }
        };
        Ok(match undo {
            Some(undo) => Done::undone_by((), undo.touching(&item(copied), &[HELD])),
            None => Done::new(()),
        })
    }
}

impl Perform<Clipboard> for Restore {
    type Prepared = Copy;
    type Output = ();

    fn prepare(self, owner: &Clipboard, limits: &Limits) -> Result<Plan<Copy>, Refusal> {
        let id = id_of(&self.item).ok_or_else(gone)?;
        let contents = lock(&owner.pasting.history)
            .get(id)
            .map(|entry| entry.contents.clone())
            .ok_or_else(gone)?;
        let text = text_of(&contents).unwrap_or_default();
        let copy = Copy {
            contents,
            agent: limits.agent().map(str::to_owned),
            item: Some(id),
        };
        owner.plan(&text, copy)
    }

    fn perform(copy: Copy, owner: &Clipboard, job: &Job) -> Result<Done<()>, Refusal> {
        owner.still(&copy, job)?;
        owner.copy(copy)?;
        Ok(Done::new(()))
    }
}

impl Perform<Clipboard> for Delete {
    type Prepared = Vec<u64>;
    type Output = ();

    fn prepare(self, owner: &Clipboard, _limits: &Limits) -> Result<Plan<Vec<u64>>, Refusal> {
        let before = match self.older_than {
            Some(span) => Some(
                jiff::Zoned::now()
                    .checked_sub(span.abs())
                    .ok()
                    .and_then(|then| u64::try_from(then.timestamp().as_second()).ok())
                    .ok_or_else(|| Refusal::invalid("older_than", Vec::new()))?,
            ),
            None => None,
        };
        let doomed: Vec<u64> = lock(&owner.pasting.history)
            .entries()
            .iter()
            .filter(|entry| before.is_none_or(|before| entry.copied < before))
            .map(|entry| entry.id)
            .collect();
        if doomed.is_empty() {
            return Err(Refusal::not_found(tr!(
                "There is nothing in the clipboard history to forget"
            )));
        }
        let count = doomed.len();
        Ok(Plan {
            effects: vec![Effect::Disrupt],
            summary: trn!(
                "Forget {count} copied item",
                "Forget {count} copied items",
                count = count
            ),
            rows: vec![Row::new(RowKind::Count, tr!("Items"), count.to_string())],
            references: Vec::new(),
            prepared: doomed,
        })
    }

    fn perform(doomed: Vec<u64>, owner: &Clipboard, _job: &Job) -> Result<Done<()>, Refusal> {
        let mut history = lock(&owner.pasting.history);
        for id in doomed {
            history.remove(id);
        }
        Ok(Done::new(()))
    }
}

/// The domain `clipboard`, over what the daemon offers; without it the owner only declares.
pub fn intents(pasting: Option<ClipboardHistory>) -> Owner {
    Owner::new(BUS_NAME, PROGRAM).with(
        Domain::new(move |connection| {
            let pasting = pasting
                .as_ref()
                .ok_or_else(|| Refusal::unavailable(tr!("The clipboard is not served here")))?
                .try_clone()
                .map_err(|error| Refusal::failed(error.to_string()))?;
            Ok(Clipboard {
                pasting,
                connection: connection.clone(),
            })
        })
        .perform::<Set>()
        .private::<Restore>()
        .perform::<Delete>(),
    )
}
