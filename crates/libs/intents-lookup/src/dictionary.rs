use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, MutexGuard, PoisonError};

use bande_dict::{Hit, Pack};
use bande_intents::{
    Describe, Done, Effect, Found, IN_SET, Intent, Job, Limits, Name, Perform, Plan, Ref, Refusal,
    Row, RowKind, Store, Text, Thing, Wanted,
};
use bande_l10n::{text, tr};
use zbus::blocking::Connection;
use zbus::zvariant::Value;

use crate::not_a_word;

const DOMAIN: &str = "dictionary";
const APP: &str = "org.bande.Lookup";
const APP_PATH: &str = "/org/bande/Lookup";
const FORM_OF: char = 'O';

/// What a dictionary says about a word.
#[derive(Thing)]
#[thing(id = "dictionary.entry", title = text!("Entry"))]
pub struct Entry {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub word: Option<Text<1024>>,
    #[thing(find)]
    pub text: Option<Text<65536>>,
    #[thing(find)]
    pub language: Option<Text<64>>,
    #[thing(find)]
    pub source: Option<Name>,
    pub foreign: Vec<&'static str>,
}

/// Find a word in the installed dictionaries that are turned on.
#[derive(Intent)]
#[intent(id = "dictionary.find", title = text!("Look Up"), effects = [Read, ReadForeign])]
pub struct Find {
    pub word: Text<256>,
    /// The word's language, such as "sv"; any when absent.
    pub language: Option<Text<64>>,
}

/// Show a word in Look Up.
#[derive(Intent)]
#[intent(
    id = "dictionary.open",
    title = text!("Look Up"),
    effects = [Show],
    phrases = [phrase(text!("define {word}"))]
)]
pub struct Open {
    pub word: Text<256>,
}

#[derive(Clone, Hash)]
struct Known {
    source: String,
    word: String,
    text: String,
    language: String,
    is_foreign: bool,
}

/// The dictionaries, and the entries that were found.
pub struct Dictionary {
    connection: Connection,
    known: Mutex<HashMap<String, Known>>,
}

impl Dictionary {
    pub(crate) fn new(connection: Connection) -> Self {
        Self {
            connection,
            known: Mutex::default(),
        }
    }

    fn known(&self) -> MutexGuard<'_, HashMap<String, Known>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep(&self, entries: Vec<Known>) -> Vec<Ref<Entry>> {
        let mut known = self.known();
        if known.len() + entries.len() > IN_SET {
            known.clear();
        }
        entries
            .into_iter()
            .map(|entry| {
                let mut hasher = DefaultHasher::new();
                entry.hash(&mut hasher);
                let token = format!("{:016x}", hasher.finish());
                let reference = Ref::new(&token);
                known.insert(token, entry);
                reference
            })
            .collect()
    }
}

impl Store for Dictionary {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        Err(Refusal::not_found(reference.to_owned()))
    }
}

fn described(entry: &bande_dict::Entry) -> String {
    let lines = entry.lines.iter().map(|line| match line.kind {
        FORM_OF => tr!("Form of {word}", word = line.text.as_str()),
        _ => line.text.clone(),
    });
    let part = (!entry.pos.is_empty()).then(|| entry.pos.clone());
    part.into_iter().chain(lines).collect::<Vec<_>>().join("\n")
}

fn entries(hit: Hit, is_foreign: bool) -> impl Iterator<Item = Known> {
    hit.entries.into_iter().map(move |entry| Known {
        source: hit.source.clone(),
        text: described(&entry),
        word: entry.word,
        language: hit.language.clone(),
        is_foreign,
    })
}

impl bande_intents::Find<Dictionary> for Find {
    type Thing = Entry;

    fn find(self, dictionary: &Dictionary, limits: &Limits) -> Result<Found<Entry>, Refusal> {
        if bande_dict::cleaned(&self.word.0).is_empty() {
            return Err(not_a_word());
        }
        let may_read_foreign = limits.allows(DOMAIN, Effect::ReadForeign);
        let (all, languages) = bande_dict::enabled();
        let readable: Vec<Pack> = all
            .into_iter()
            .filter(|source| source.online.is_none())
            .filter(|source| may_read_foreign || !source.is_added())
            .collect();
        let wanted = self.language.map(|language| language.0);
        let word_languages: Vec<String> = wanted.iter().cloned().chain(languages).collect();
        let hits = bande_dict::look_up(&readable, &self.word.0, &word_languages)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        let found: Vec<Known> = hits
            .into_iter()
            .filter(|hit| wanted.as_ref().is_none_or(|wanted| *wanted == hit.language))
            .flat_map(|hit| {
                let is_foreign = readable
                    .iter()
                    .any(|source| source.id == hit.id && source.is_added());
                entries(hit, is_foreign)
            })
            .collect();
        let matched_foreign = readable.iter().any(Pack::is_added);
        let references = dictionary.keep(found);
        Ok(Found {
            references: references
                .into_iter()
                .filter(|entry| limits.covers(DOMAIN, entry.as_str()))
                .collect(),
            matched_foreign,
        })
    }
}

impl Describe<Entry> for Dictionary {
    fn describe(
        &self,
        entry: &Ref<Entry>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Entry, Refusal> {
        let known = self
            .known()
            .get(entry.token())
            .filter(|_| limits.covers(DOMAIN, entry.as_str()))
            .cloned()
            .ok_or_else(|| Refusal::not_found(tr!("There is no such entry. Look it up again.")))?;
        Ok(Entry {
            reference: entry.clone(),
            title: Name::new(&known.word),
            word: Some(Text::clipped(&known.word)),
            text: Some(Text::clipped(&known.text)),
            language: Some(Text::clipped(&known.language)),
            source: Some(Name::new(&known.source)),
            foreign: match known.is_foreign {
                true => vec!["title", "word", "text"],
                false => Vec::new(),
            },
        })
    }
}

impl Perform<Dictionary> for Open {
    type Prepared = String;
    type Output = ();

    fn prepare(self, _owner: &Dictionary, _limits: &Limits) -> Result<Plan<String>, Refusal> {
        let word = bande_dict::cleaned(&self.word.0);
        if word.is_empty() {
            return Err(not_a_word());
        }
        refuse_online()?;
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Look up “{word}”", word = word.as_str()),
            rows: vec![Row::new(RowKind::Text, tr!("Word"), word.clone())],
            references: Vec::new(),
            prepared: word,
        })
    }

    fn perform(word: String, dictionary: &Dictionary, _job: &Job) -> Result<Done<()>, Refusal> {
        refuse_online()?;
        let data: HashMap<&str, Value<'_>> = HashMap::new();
        dictionary
            .connection
            .call_method(
                Some(APP),
                APP_PATH,
                Some("org.freedesktop.Application"),
                "Open",
                &(vec![word], data),
            )
            .map_err(|error| match bande_bus::is_unowned(&error) {
                true => Refusal::unavailable(tr!("Dictionary is not installed")),
                false => error.into(),
            })?;
        Ok(Done::new(()))
    }
}

fn refuse_online() -> Result<(), Refusal> {
    let (sources, _) = bande_dict::enabled();
    match sources.iter().any(|source| source.online.is_some()) {
        true => Err(Refusal::unavailable(tr!(
            "An online source is turned on, so the word would be sent to it. Look it up in Dictionary."
        ))),
        false => Ok(()),
    }
}
