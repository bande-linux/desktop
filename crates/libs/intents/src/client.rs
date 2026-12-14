use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use futures_lite::{StreamExt, stream};
use serde_json::Value as Json;
use zbus::MatchRule;
use zbus::blocking::{Connection, MessageIterator};
use zbus::message::Type as MessageType;
use zbus::proxy::CacheProperties;
use zbus::zvariant::{Fd, OwnedFd, OwnedObjectPath};

use crate::files::MOST_OPENED;
use crate::job::{CANCELLED, DONE, FAILED};
use crate::{
    Access, Dict, Effect, Limits, Manifests, Opened, PATH, Reason, Refusal, Written, dict_to_json,
};

const AGAIN: u64 = 20;

const INTERFACE: &str = "org.bande.Intents";
const BUS: &str = "org.freedesktop.DBus";
const OWNER_CHANGED: &str = "NameOwnerChanged";

#[zbus::proxy(interface = "org.bande.Intents", default_path = "/org/bande/Intents")]
trait Intents {
    #[allow(clippy::type_complexity)]
    fn find(
        &self,
        intent: &str,
        arguments: &Dict,
        limits: &Dict,
        cursor: &str,
        count: u32,
    ) -> zbus::Result<(Vec<Dict>, String, String, bool, Vec<String>)>;

    fn get(
        &self,
        intent: &str,
        references: &[String],
        properties: &[String],
        arguments: &Dict,
        limits: &Dict,
    ) -> zbus::Result<(Vec<Dict>, Vec<String>)>;

    fn prepare(
        &self,
        intent: &str,
        arguments: &Dict,
        limits: &Dict,
    ) -> zbus::Result<(String, Dict)>;

    fn receipts(&self, limits: &Dict, count: u32) -> zbus::Result<Vec<Dict>>;

    fn prepare_undo(&self, receipt: &str, limits: &Dict) -> zbus::Result<(String, Dict)>;

    fn subscribe(&self, event: &str, limits: &Dict) -> zbus::Result<()>;
}

#[zbus::proxy(
    interface = "org.bande.Intents.Files",
    default_path = "/org/bande/Intents"
)]
trait Files {
    #[allow(clippy::type_complexity)]
    fn open(
        &self,
        references: &[String],
        access: &str,
        limits: &Dict,
    ) -> zbus::Result<(Vec<(OwnedFd, String, Dict)>, Vec<String>)>;

    fn register(
        &self,
        folder: Fd<'_>,
        files: &[(&str, &str, &str)],
        limits: &Dict,
    ) -> zbus::Result<Vec<String>>;
}

#[zbus::proxy(interface = "org.bande.Intents.Job")]
trait Job {
    #[zbus(property)]
    fn state(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn unit(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn done(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn total(&self) -> zbus::Result<u64>;
    #[zbus(property)]
    fn result(&self) -> zbus::Result<Dict>;
    #[zbus(property)]
    fn error(&self) -> zbus::Result<(String, Dict)>;
    fn cancel(&self) -> zbus::Result<()>;
}

/// Calls the owners of intents on one connection, to which the plans and sets belong.
pub struct Client {
    connection: Connection,
    limits: Dict,
}

/// What `find` gave: one page, and the set of everything that was found.
#[derive(Debug, Default)]
pub struct Page {
    pub things: Vec<Dict>,
    /// Gives the next page; empty after the last.
    pub cursor: String,
    pub set: String,
    /// More was found than a set holds.
    pub cut: bool,
}

/// A plan to perform once, within ten minutes, on the same connection.
#[derive(Debug)]
pub struct Prepared {
    pub plan: String,
    pub effects: Vec<Effect>,
    pub summary: String,
    /// What it will do, for a person.
    pub rows: Vec<Dict>,
    bus: String,
}

/// How a plan ended.
#[derive(Debug)]
pub struct Performed {
    /// Whether it was cancelled before its end.
    pub cancelled: bool,
    pub result: Dict,
}

/// The record of a performed plan that can be undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub receipt: String,
    pub intent: String,
    pub summary: String,
    pub references: Vec<String>,
    /// Seconds since 1970.
    pub made: i64,
    /// The agent it was done for, or empty.
    pub agent: String,
}

/// A plan's job at its owner, so that the caller can stop it while it runs.
#[derive(Clone)]
pub struct JobHandle {
    connection: Connection,
    owner: String,
    path: String,
}

impl JobHandle {
    /// Stops the job; what was done stays done and keeps its undo.
    pub fn cancel(&self) -> Result<(), Refusal> {
        let interrupt = |error: zbus::Error| Refusal::unavailable(error.to_string());
        let job = JobProxyBlocking::builder(&self.connection)
            .destination(self.owner.clone())
            .and_then(|builder| builder.path(self.path.clone()))
            .map_err(interrupt)?
            .cache_properties(CacheProperties::No)
            .build()
            .map_err(interrupt)?;
        job.cancel().map_err(interrupt)
    }
}

/// What happens to a plan's job while it performs.
pub enum Follow {
    /// The job it runs as, which can be stopped.
    Started(JobHandle),
    /// How far it has come.
    Progressed { done: u64, total: u64 },
}

/// The text `name` of `dict`, or nothing.
pub fn text<'a>(dict: &'a Dict, name: &str) -> &'a str {
    match dict.get(name).map(|value| &**value) {
        Some(zbus::zvariant::Value::Str(text)) => text.as_str(),
        _ => "",
    }
}

fn taken<T: TryFrom<zbus::zvariant::OwnedValue> + Default>(dict: &mut Dict, name: &str) -> T {
    dict.remove(name)
        .and_then(|value| value.try_into().ok())
        .unwrap_or_default()
}

fn effects(words: &[String]) -> Vec<Effect> {
    words
        .iter()
        .filter_map(|word| Effect::from_word(word))
        .collect()
}

impl Performed {
    /// The receipt that undoes it, if there is one.
    pub fn receipt(&self) -> Option<&str> {
        Some(text(&self.result, "receipt")).filter(|receipt| !receipt.is_empty())
    }

    /// The things it made, changed or found.
    pub fn things(&self) -> Vec<Dict> {
        self.result
            .get("things")
            .and_then(|things| things.try_clone().ok()?.try_into().ok())
            .unwrap_or_default()
    }

    pub(crate) fn failed(&self) -> Vec<(String, Refusal)> {
        let failed: Vec<Dict> = self
            .result
            .get("failed")
            .and_then(|failed| failed.try_clone().ok()?.try_into().ok())
            .unwrap_or_default();
        failed
            .into_iter()
            .map(|mut entry| {
                let reference = taken(&mut entry, "reference");
                let word: String = taken(&mut entry, "error");
                let message = taken(&mut entry, "message");
                (reference, Refusal::from_parts(&word, message, entry))
            })
            .collect()
    }

    /// The result as JSON.
    pub fn json(&self) -> Json {
        dict_to_json(&self.result)
    }
}

impl Client {
    pub fn new(connection: &Connection) -> Self {
        Self {
            connection: connection.clone(),
            limits: Dict::new(),
        }
    }

    /// Passes these limits with every call.
    pub fn limited(mut self, limits: Dict) -> Self {
        self.limits = limits;
        self
    }

    /// Calls other owners for a caller with these limits.
    pub fn passing(connection: &Connection, limits: &Limits) -> Result<Self, Refusal> {
        Ok(Self::new(connection).limited(limits.encode()?))
    }

    fn owner(&self, bus: &str) -> Result<IntentsProxyBlocking<'static>, Refusal> {
        Ok(IntentsProxyBlocking::builder(&self.connection)
            .destination(bus.to_owned())
            .and_then(|builder| builder.path(PATH))?
            .cache_properties(CacheProperties::No)
            .build()?)
    }

    /// One page of what the `find` intent of the owner on `bus` finds; an empty cursor starts.
    pub fn find(
        &self,
        bus: &str,
        intent: &str,
        arguments: &Dict,
        cursor: &str,
        count: u32,
    ) -> Result<Page, Refusal> {
        let (things, cursor, set, cut, _) =
            self.owner(bus)?
                .find(intent, arguments, &self.limits, cursor, count)?;
        Ok(Page {
            things,
            cursor,
            set,
            cut,
        })
    }

    pub fn get(
        &self,
        bus: &str,
        intent: &str,
        references: &[String],
        properties: &[String],
        arguments: &Dict,
    ) -> Result<Vec<Dict>, Refusal> {
        let (things, _) =
            self.owner(bus)?
                .get(intent, references, properties, arguments, &self.limits)?;
        Ok(things)
    }

    fn files(
        &self,
        manifests: &Manifests,
        kind: &str,
    ) -> Result<FilesProxyBlocking<'static>, Refusal> {
        let manifest = manifests
            .thing(kind)
            .ok_or_else(|| Refusal::unavailable(bande_l10n::tr!("Files can’t be opened now")))?;
        Ok(FilesProxyBlocking::builder(&self.connection)
            .destination(manifest.bus.clone())?
            .cache_properties(CacheProperties::No)
            .build()?)
    }

    /// Opens things of one type, such as files or attachments, through their owner, and gives the
    /// effects that has.
    pub fn open_files(
        &self,
        manifests: &Manifests,
        references: &[String],
        access: Access,
    ) -> Result<(Vec<Opened>, Vec<Effect>), Refusal> {
        let Some(kind) = references.first().and_then(|it| it.split(':').next()) else {
            return Ok((Vec::new(), Vec::new()));
        };
        let owner = self.files(manifests, kind)?;
        let mut opened = Vec::new();
        let mut caused = Vec::new();
        for some in references.chunks(MOST_OPENED) {
            let (files, words) = owner.open(some, access.word(), &self.limits)?;
            opened.extend(
                files
                    .into_iter()
                    .map(|(file, reference, mut about)| Opened {
                        file: file.into(),
                        reference,
                        name: taken(&mut about, "name"),
                        media_type: taken(&mut about, "media_type"),
                        size: taken(&mut about, "size"),
                    }),
            );
            caused.extend(effects(&words));
        }
        caused.sort();
        caused.dedup();
        Ok((opened, caused))
    }

    /// Has the files owner check and name what was written in `folder`, and gives the references.
    pub fn register_files(
        &self,
        manifests: &Manifests,
        folder: BorrowedFd<'_>,
        written: &[Written],
    ) -> Result<Vec<String>, Refusal> {
        let files: Vec<(&str, &str, &str)> = written
            .iter()
            .map(|file| {
                (
                    file.temporary.as_str(),
                    file.name.as_str(),
                    file.replaces.as_deref().unwrap_or_default(),
                )
            })
            .collect();
        Ok(self
            .files(manifests, "files.file")?
            .register(folder.into(), &files, &self.limits)?)
    }

    /// Puts what `content` holds in place of the file `reference`, which `open_files` gave, and
    /// gives its reference.
    pub fn replace_file(
        &self,
        manifests: &Manifests,
        content: BorrowedFd<'_>,
        reference: &str,
    ) -> Result<String, Refusal> {
        self.files(manifests, "files.file")?
            .register(content.into(), &[("", "", reference)], &self.limits)?
            .pop()
            .ok_or_else(|| Refusal::failed(bande_l10n::tr!("The file was not replaced")))
    }

    pub fn prepare(&self, bus: &str, intent: &str, arguments: &Dict) -> Result<Prepared, Refusal> {
        let (plan, description) = self.owner(bus)?.prepare(intent, arguments, &self.limits)?;
        Ok(Self::prepared(bus, plan, description))
    }

    /// Performs `id` from its owner, with the values in `json`, typed by its definition, the
    /// same way the owner decodes them.
    pub fn perform_json(
        &self,
        manifests: &Manifests,
        id: &str,
        json: &Json,
    ) -> Result<Performed, Refusal> {
        let Some((manifest, definition)) = manifests.intent(id) else {
            return Err(Refusal::unavailable(bande_l10n::tr!(
                "Nothing can do “{id}”",
                id = id.to_owned()
            )));
        };
        let Some(wanted) = json.as_object() else {
            return Err(Refusal::invalid("arguments", Vec::new()));
        };
        let mut arguments = Dict::new();
        for (name, value) in wanted {
            let Some(parameter) = definition.parameter(name) else {
                return Err(crate::definition::unknown(id, name, definition.names()));
            };
            let Some(given) = parameter.kind.from_json(value) else {
                return Err(Refusal::invalid(name, parameter.kind.accepts()));
            };
            arguments.insert(name.to_owned(), given);
        }
        let planned = self.prepare(&manifest.bus, id, &arguments)?;
        self.perform(planned)
    }

    /// Prepares what takes back the change of `receipt`.
    pub fn prepare_undo(&self, bus: &str, receipt: &str) -> Result<Prepared, Refusal> {
        let (plan, description) = self.owner(bus)?.prepare_undo(receipt, &self.limits)?;
        Ok(Self::prepared(bus, plan, description))
    }

    fn prepared(bus: &str, plan: String, mut description: Dict) -> Prepared {
        let words: Vec<String> = taken(&mut description, "effects");
        Prepared {
            plan,
            effects: effects(&words),
            summary: taken(&mut description, "summary"),
            rows: taken(&mut description, "rows"),
            bus: bus.to_owned(),
        }
    }

    /// Performs a plan and waits for its end.
    pub fn perform(&self, prepared: Prepared) -> Result<Performed, Refusal> {
        self.perform_following(prepared, &|_| {})
    }

    /// Performs a plan and waits for its end, telling `following` of the job it runs as, so that
    /// the caller can stop it, and of how far it has come.
    pub fn perform_following(
        &self,
        prepared: Prepared,
        following: &(dyn Fn(Follow) + Send + Sync),
    ) -> Result<Performed, Refusal> {
        let reply = self
            .owner(&prepared.bus)?
            .inner()
            .call_method("Perform", &(&prepared.plan,))?;
        let (job, state, result): (OwnedObjectPath, String, Dict) = reply.body().deserialize()?;
        let header = reply.header();
        let performer = header
            .sender()
            .map_or(prepared.bus.as_str(), |sender| sender.as_str());
        match job.as_str() {
            "/" => Ok(Performed {
                cancelled: state == CANCELLED,
                result,
            }),
            _ => {
                following(Follow::Started(JobHandle {
                    connection: self.connection.clone(),
                    owner: performer.to_owned(),
                    path: job.to_string(),
                }));
                zbus::block_on(self.wait(performer, &job, following))
            }
        }
    }

    async fn wait(
        &self,
        performer: &str,
        path: &OwnedObjectPath,
        following: &(dyn Fn(Follow) + Send + Sync),
    ) -> Result<Performed, Refusal> {
        let job = JobProxy::builder(self.connection.inner())
            .destination(performer.to_owned())?
            .path(path.clone())?
            .cache_properties(CacheProperties::No)
            .build()
            .await?;
        let changes = zbus::fdo::PropertiesProxy::builder(self.connection.inner())
            .destination(performer.to_owned())?
            .path(path.clone())?
            .build()
            .await?
            .receive_properties_changed()
            .await?
            .map(|_| true);
        let owners = job
            .inner()
            .receive_owner_changed()
            .await?
            .map(|owner| owner.is_some());
        let mut events = stream::or(changes, owners);
        loop {
            let progressed = |done: Option<u64>, total: Option<u64>| {
                following(Follow::Progressed {
                    done: done.unwrap_or(0),
                    total: total.unwrap_or(0),
                });
            };
            progressed(job.done().await.ok(), job.total().await.ok());
            let state = job.state().await.map_err(|_| Refusal::interrupted())?;
            match state.as_str() {
                DONE | CANCELLED => {
                    return Ok(Performed {
                        cancelled: state == CANCELLED,
                        result: job.result().await?,
                    });
                }
                FAILED => {
                    let (message, mut details) = job.error().await?;
                    let word: String = taken(&mut details, "error");
                    return Err(Refusal::from_parts(&word, message, details));
                }
                _ => {}
            }
            if events.next().await != Some(true) {
                return Err(Refusal::interrupted());
            }
        }
    }

    /// What can be undone in the domains of the owner on `bus`, the newest first.
    pub fn receipts(&self, bus: &str, count: u32) -> Result<Vec<Receipt>, Refusal> {
        Ok(self
            .owner(bus)?
            .receipts(&self.limits, count)?
            .into_iter()
            .map(|mut receipt| Receipt {
                receipt: taken(&mut receipt, "receipt"),
                intent: taken(&mut receipt, "intent"),
                summary: taken(&mut receipt, "summary"),
                references: taken(&mut receipt, "references"),
                made: taken(&mut receipt, "made"),
                agent: taken(&mut receipt, "agent"),
            })
            .collect())
    }

    /// Undoes `receipt`, with the owner that keeps it found in `manifests`.
    pub fn undo(&self, manifests: &Manifests, receipt: &str) -> Result<String, Refusal> {
        let mut refused: Option<Refusal> = None;
        for owner in manifests.performing(receipt) {
            match self.prepare_undo(&owner.bus, receipt) {
                Ok(prepared) => {
                    let summary = prepared.summary.clone();
                    self.perform(prepared)?;
                    return Ok(summary);
                }
                Err(refusal) => {
                    tracing::debug!("{} does not undo {receipt}: {refusal}", owner.bus);
                    if refused
                        .as_ref()
                        .is_none_or(|kept| kept.reason == Reason::Expired)
                    {
                        refused = Some(refusal);
                    }
                }
            }
        }
        Err(refused
            .unwrap_or_else(|| Refusal::not_found(bande_l10n::tr!("There is nothing to undo"))))
    }

    /// What can be undone in every domain, the newest first; owners that do not answer are left
    /// out and logged.
    pub fn all_receipts(&self, manifests: &Manifests) -> Vec<Receipt> {
        let mut all: Vec<Receipt> = manifests
            .iter()
            .filter(|manifest| manifest.intents.values().any(|intent| intent.undo))
            .filter_map(|manifest| {
                self.receipts(&manifest.bus, u32::MAX)
                    .inspect_err(|refusal| {
                        tracing::warn!("{} does not tell its receipts: {refusal}", manifest.bus);
                    })
                    .ok()
            })
            .flatten()
            .collect();
        all.sort_by_key(|receipt| std::cmp::Reverse(receipt.made));
        all
    }

    /// Subscribes to `event` on the owner at `bus`, within the limits of every call of this
    /// client; the owner is told again whenever it changes hands and until it takes the
    /// telling, heard as [`Heard::MaybeMissed`] each time, so no gap in between is ever
    /// taken for heard events.
    pub fn subscribe(&self, bus: &str, event: &str) -> Result<Subscribed, Refusal> {
        let (telling, hearing) = std::sync::mpsc::channel();
        let alive = Arc::new(());
        let raised = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .sender(bus)?
            .interface(INTERFACE)?
            .member("Event")?
            .path(PATH)?
            .build();
        let again = MatchRule::builder()
            .msg_type(MessageType::Signal)
            .interface(BUS)?
            .member(OWNER_CHANGED)?
            .add_arg(bus)?
            .build();
        let heard = MessageIterator::for_match_rule(raised, &self.connection, None)?;
        let hands = MessageIterator::for_match_rule(again, &self.connection, None)?;
        self.owner(bus)?.subscribe(event, &self.limits)?;
        let wanted = event.to_owned();
        let (telling_events, telling_raised, held_alive, wanted_again) = (
            telling.clone(),
            telling.clone(),
            Arc::downgrade(&alive),
            wanted.clone(),
        );
        std::thread::Builder::new()
            .name("events".to_owned())
            .spawn(move || {
                for came in heard {
                    let message = match came {
                        Ok(message) => message,
                        Err(error) => {
                            tracing::warn!("cannot hear a raised event: {error}");
                            continue;
                        }
                    };
                    if held_alive.upgrade().is_none() {
                        return;
                    }
                    let Ok((event, references)) =
                        message.body().deserialize::<(String, Vec<String>)>()
                    else {
                        tracing::warn!("cannot read a raised event: {message:?}");
                        continue;
                    };
                    if event != wanted {
                        continue;
                    }
                    if telling_events
                        .send(Heard::Happened { event, references })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|error| Refusal::failed(error.to_string()))?;
        let (again_owner, bus, wanted) = (self.owner(bus)?, bus.to_owned(), wanted_again);
        let (limits, gone_alive) = (self.limits.clone(), Arc::downgrade(&alive));
        std::thread::Builder::new()
            .name("owner change".to_owned())
            .spawn(move || {
                for came in hands {
                    if gone_alive.upgrade().is_none() {
                        return;
                    }
                    let message = match came {
                        Ok(message) => message,
                        Err(error) => {
                            tracing::warn!("cannot hear an owner change: {error}");
                            continue;
                        }
                    };
                    let Ok((_, before, after)) =
                        message.body().deserialize::<(String, String, String)>()
                    else {
                        continue;
                    };
                    if after == before {
                        continue;
                    };
                    if telling_raised.send(Heard::MaybeMissed).is_err() {
                        break;
                    }
                    let mut again = 1;
                    loop {
                        match again_owner.subscribe(&wanted, &limits) {
                            Ok(()) => break,
                            Err(error) => {
                                tracing::warn!("{bus} does not hear {wanted} again: {error}");
                                if telling_raised.send(Heard::MaybeMissed).is_err() {
                                    return;
                                }
                                std::thread::sleep(std::time::Duration::from_secs(again));
                                again = (again * 2).min(AGAIN);
                            }
                        }
                    }
                }
            })
            .map_err(|error| Refusal::failed(error.to_string()))?;
        Ok(Subscribed { hearing, alive })
    }
}

/// What a subscriber hears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// An event that happened, naming the things it did.
    Happened {
        event: String,
        references: Vec<String>,
    },
    /// The owner changed hands; what happened in between may not have been heard.
    MaybeMissed,
}

/// A subscription held by one client, which hears events until it is dropped.
pub struct Subscribed {
    hearing: Receiver<Heard>,
    /// Only held: while it is, the threads listening for this subscription live.
    #[allow(dead_code)]
    alive: Arc<()>,
}

impl Subscribed {
    /// The next thing heard; `None` when the connection is gone.
    pub fn next(&self) -> Option<Heard> {
        self.hearing.recv().ok()
    }
}
