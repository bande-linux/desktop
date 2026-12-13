use std::io::Write;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use bande_intents::{
    Client, Definition, Dict, Effect, Follow, Kind, Manifest, Manifests, Prepared, Reason, Refusal,
    Returns, dict_to_json, domain,
};
use bande_l10n::tr;
use serde_json::{Map, Value as Json, json};
use sha2::{Digest, Sha256};

use crate::agents::{Agent, handle};
use crate::calls::{Answered, Call, RUNNING};
use crate::log::{self, Entry, Outcome};
use crate::sets::{Level, set_of};
use crate::{Broker, Caller, locked, now};

const PATIENCE: Duration = Duration::from_secs(15);
const EVERY_DOMAIN: Duration = Duration::from_secs(2);
const ANSWER: usize = 16_000;
const ERROR: usize = 1_000;
const CUT_SHORTEST: usize = 64;
const PAGE: u32 = 20;
const MOST_PAGE: u64 = 100;
const MOST_INTENTS: usize = 5;
const ASKED: [Effect; 3] = [Effect::Send, Effect::Disrupt, Effect::Critical];

/// A refusal, and the call that would do it where there is one.
struct Failure {
    refusal: Box<Refusal>,
    call: Option<Json>,
}

impl From<Refusal> for Failure {
    fn from(refusal: Refusal) -> Self {
        Self {
            refusal: Box::new(refusal),
            call: None,
        }
    }
}

type Answer = Result<Json, Failure>;

/// One request of one connection: what its answer and progress are written to, whether its caller
/// asked to be told of progress, and the call it began, so that one line on the connection can
/// stop the request's job.
pub struct Request {
    id: Arc<Json>,
    told: bool,
    writes: Arc<std::sync::Mutex<UnixStream>>,
    began: std::sync::Mutex<Vec<Arc<Call>>>,
}

impl Request {
    pub fn new(id: Json, told: bool, writes: &Arc<std::sync::Mutex<UnixStream>>) -> Self {
        Self {
            id: Arc::new(id),
            told,
            writes: Arc::clone(writes),
            began: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// Tells the caller how far the request's call has come, when it asked to be told.
    fn tell(&self, done: u64, total: u64) {
        if !self.told {
            return;
        }
        let mut line = json!({
            "id": *self.id,
            "progress": { "done": done, "total": total },
        })
        .to_string()
        .into_bytes();
        line.push(b'\n');
        if let Err(error) = locked(&self.writes).write_all(&line) {
            tracing::debug!("progress could not be told: {error}");
        }
    }

    /// Remembers the call the request began, so that it can be stopped.
    pub fn began(&self, call: Arc<Call>) {
        locked(&self.began).push(call);
    }

    /// Stops the jobs the request began, and nothing else's.
    pub fn stop(&self) {
        for call in std::mem::take(&mut *locked(&self.began)) {
            call.stop();
        }
    }
}

fn invalid(message: String) -> Failure {
    Refusal::new(Reason::InvalidArgument, message).into()
}

fn arguments_of(request: &Map<String, Json>) -> Result<Map<String, Json>, Failure> {
    match request.get("arguments") {
        None | Some(Json::Null) => Ok(Map::new()),
        Some(Json::Object(arguments)) => Ok(arguments.clone()),
        Some(_) => Err(invalid(tr!("“arguments” is an object"))),
    }
}

fn accept(arguments: &Map<String, Json>, names: &[&str]) -> Result<(), Failure> {
    match arguments
        .keys()
        .find(|name| !names.contains(&name.as_str()))
    {
        None => Ok(()),
        Some(name) => Err(Refusal::invalid(
            name,
            names.iter().map(|name| (*name).to_owned()).collect(),
        )
        .into()),
    }
}

fn text<'a>(arguments: &'a Map<String, Json>, name: &str) -> Result<Option<&'a str>, Failure> {
    match arguments.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text)),
        Some(_) => Err(Refusal::invalid(name, vec![tr!("text")]).into()),
    }
}

fn flag(arguments: &Map<String, Json>, name: &str) -> Result<bool, Failure> {
    match arguments.get(name) {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(on)) => Ok(*on),
        Some(_) => Err(Refusal::invalid(name, vec!["true".to_owned(), "false".to_owned()]).into()),
    }
}

fn texts(arguments: &Map<String, Json>, name: &str) -> Result<Vec<String>, Failure> {
    match arguments.get(name) {
        None | Some(Json::Null) => Ok(Vec::new()),
        Some(Json::String(one)) => Ok(vec![one.clone()]),
        Some(Json::Array(items)) => items
            .iter()
            .map(|item| item.as_str().map(str::to_owned))
            .collect::<Option<_>>()
            .ok_or_else(|| Refusal::invalid(name, vec![tr!("a list of text")]).into()),
        Some(_) => Err(Refusal::invalid(name, vec![tr!("a list of text")]).into()),
    }
}

/// An open object, which a client may also send as JSON text.
fn object(arguments: &Map<String, Json>, name: &str) -> Result<Map<String, Json>, Failure> {
    match arguments.get(name) {
        None | Some(Json::Null) => Ok(Map::new()),
        Some(Json::Object(object)) => Ok(object.clone()),
        Some(Json::String(written)) => match serde_json::from_str(written) {
            Ok(Json::Object(object)) => Ok(object),
            _ => Err(Refusal::invalid(name, vec![tr!("an object")]).into()),
        },
        Some(_) => Err(Refusal::invalid(name, vec![tr!("an object")]).into()),
    }
}

fn verb(id: &str) -> &str {
    id.split_once('.')
        .map_or(id, |(_, rest)| rest.split('_').next().unwrap_or(rest))
}

fn returns_list(definition: &Definition, kind: &str) -> bool {
    matches!(&definition.returns, Some(Returns::List(of)) if of == kind)
}

fn takes(definition: &Definition, kind: &str) -> bool {
    fn names(of: &Kind, kind: &str) -> bool {
        match of {
            Kind::Ref { of } => of.iter().any(|it| it == kind),
            Kind::List { items, .. } => names(items, kind),
            _ => false,
        }
    }
    definition
        .parameters
        .iter()
        .any(|parameter| names(&parameter.kind, kind))
}

fn effect_words(effects: &[Effect]) -> Vec<String> {
    effects
        .iter()
        .map(|effect| effect.word().to_owned())
        .collect()
}

fn shown_thing(mut thing: Json) -> Json {
    let Some(properties) = thing.as_object_mut() else {
        return thing;
    };
    let names: Vec<String> = match properties.remove("foreign") {
        Some(Json::Array(names)) => names
            .iter()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    if names.is_empty() {
        return thing;
    }
    let mut foreign = Map::new();
    if let Some(source) = properties.get("reference") {
        foreign.insert("source".to_owned(), source.clone());
    }
    for name in names {
        if let Some(value) = properties.remove(&name) {
            foreign.insert(name, value);
        }
    }
    properties.insert("foreign".to_owned(), Json::Object(foreign));
    thing
}

fn shown_things(things: &[Dict]) -> Vec<Json> {
    things
        .iter()
        .map(|thing| shown_thing(dict_to_json(thing)))
        .collect()
}

fn cut_at(text: &str, most: usize) -> &str {
    let mut end = most.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Keeps an answer within what a model is given at once: things that do not fit are named in
/// `more`, and one thing too long by itself loses the end of its longest text.
fn fit(mut answer: Json) -> Json {
    let size = |answer: &Json| answer.to_string().len();
    if size(&answer) <= ANSWER {
        return answer;
    }
    let mut more = Vec::new();
    if let Some(Json::Array(things)) = answer.get_mut("things") {
        while things.len() > 1 {
            if let Some(Json::String(reference)) = things
                .pop()
                .and_then(|thing| thing.get("reference").cloned())
            {
                more.push(Json::String(reference));
            }
            let whole = Json::Array(things.clone()).to_string().len();
            if whole <= ANSWER / 2 {
                break;
            }
        }
    }
    if !more.is_empty() {
        more.reverse();
        if let Some(fields) = answer.as_object_mut() {
            fields.insert("more".to_owned(), json!({ "get": more }));
        }
    }
    if size(&answer) > ANSWER
        && let Some(fields) = answer.as_object_mut()
    {
        fields.remove("call");
    }
    while size(&answer) > ANSWER {
        let over = size(&answer) - ANSWER;
        let Some(longest) =
            longest_text(&mut answer).filter(|longest| longest.len() > CUT_SHORTEST)
        else {
            break;
        };
        let keep = longest.len().saturating_sub(over + 64);
        let cut = format!("{}…", cut_at(longest, keep));
        *longest = cut;
        if let Some(fields) = answer.as_object_mut() {
            fields.insert("cut".to_owned(), Json::Bool(true));
        }
    }
    answer
}

fn longest_text(value: &mut Json) -> Option<&mut String> {
    match value {
        Json::String(text) => Some(text),
        Json::Array(items) => items
            .iter_mut()
            .filter_map(longest_text)
            .max_by_key(|text| text.len()),
        Json::Object(fields) => fields
            .iter_mut()
            .filter(|(name, _)| {
                !matches!(
                    name.as_str(),
                    "reference" | "references" | "source" | "more" | "receipt" | "cursor" | "job"
                )
            })
            .filter_map(|(_, value)| longest_text(value))
            .max_by_key(|text| text.len()),
        _ => None,
    }
}

fn with_time(result: Json) -> Json {
    let now = jiff::Zoned::now();
    let mut answer = Map::new();
    answer.insert(
        "now".to_owned(),
        Json::String(now.strftime("%Y-%m-%dT%H:%M:%S%:z").to_string()),
    );
    answer.insert(
        "zone".to_owned(),
        Json::String(now.time_zone().iana_name().unwrap_or("UTC").to_owned()),
    );
    answer.insert(
        "language".to_owned(),
        Json::String(
            bande_l10n::preferred_languages()
                .into_iter()
                .next()
                .unwrap_or_else(|| "en".to_owned()),
        ),
    );
    match result {
        Json::Object(fields) => answer.extend(fields),
        other => {
            answer.insert("result".to_owned(), other);
        }
    }
    Json::Object(answer)
}

fn error_of(failure: Failure) -> Json {
    let refusal = *failure.refusal;
    let mut error = json!({
        "error": refusal.reason.word(),
        "message": cut_at(&refusal.message, ERROR / 2),
    });
    if let Some(fields) = error.as_object_mut() {
        if let Some(parameter) = refusal.parameter {
            fields.insert("parameter".to_owned(), Json::String(parameter));
        }
        if !refusal.accepts.is_empty() {
            fields.insert("accepts".to_owned(), json!(refusal.accepts));
        }
        if !refusal.candidates.is_empty() {
            fields.insert("candidates".to_owned(), json!(refusal.candidates));
        }
        if let Some(call) = failure.call {
            fields.insert("call".to_owned(), call);
        }
        while Json::Object(fields.clone()).to_string().len() > ERROR {
            let Some(Json::Array(accepts)) = fields.get_mut("accepts") else {
                fields.remove("candidates");
                fields.remove("call");
                break;
            };
            if accepts.pop().is_none() {
                fields.remove("accepts");
            }
        }
    }
    error
}

/// The answer to a line that was not one JSON object.
pub fn unsaid() -> Json {
    json!({ "id": Json::Null, "error": error_of(invalid(tr!(
        "Each line is one JSON object: {example}",
        example = r#"{"id", "tool", "arguments"}"#
    ))) })
}

/// The connection's answer to one request: `{id, answer}` or `{id, error}`, or `{id, progress}`
/// lines while its caller is told how far its call has come.
pub fn answer(
    broker: &Arc<Broker>,
    caller: &Caller,
    request: &Arc<Request>,
    message: &Json,
) -> Json {
    let Some(fields) = message.as_object() else {
        return unsaid();
    };
    let id = fields.get("id").cloned().unwrap_or(Json::Null);
    let answered = broker.busy(|| call(broker, caller, fields, request));
    match answered {
        Ok(result) => json!({ "id": id, "answer": fit(with_time(result)) }),
        Err(failure) => json!({ "id": id, "error": error_of(failure) }),
    }
}

fn call(
    broker: &Arc<Broker>,
    caller: &Caller,
    request: &Map<String, Json>,
    of: &Arc<Request>,
) -> Answer {
    let tool = request
        .get("tool")
        .and_then(Json::as_str)
        .ok_or_else(|| invalid(tr!("Name the “tool”")))?;
    let arguments = arguments_of(request)?;
    let size = message_size(request);
    let (agent, limits) = broker
        .limits(caller)
        .map_err(|message| Refusal::new(Reason::AccessDenied, message))?;
    let tools = Tools {
        broker,
        client: Client::new(&broker.session).limited(limits.clone()),
        limits,
        manifests: broker.manifests(),
        agent,
        size,
        request: of,
    };
    match tool {
        "find" => tools.find(&arguments),
        "get" => tools.get(&arguments),
        "intents" => tools.intents(&arguments),
        "run" => tools.run(&arguments, false),
        "ask" => tools.run(&arguments, true),
        "job" => tools.job(&arguments),
        "jobs" => tools.jobs(&arguments),
        "undo" => tools.undo(&arguments, false),
        direct => tools.direct(direct, &arguments),
    }
}

/// How many bytes the request came as, which counts towards the agent's numbers.
fn message_size(request: &Map<String, Json>) -> usize {
    Json::Object(request.clone()).to_string().len()
}

struct Tools<'a> {
    broker: &'a Arc<Broker>,
    client: Client,
    limits: Dict,
    manifests: Manifests,
    agent: Agent,
    size: usize,
    request: &'a Arc<Request>,
}

impl Tools<'_> {
    fn level(&self, of: &str) -> Level {
        set_of(of)
            .and_then(|set| self.agent.permission(set.id))
            .map_or(Level::Off, |permission| permission.level)
    }

    fn not_permitted(&self, of: &str) -> Failure {
        let set = set_of(of).map_or_else(|| of.to_owned(), |set| set.title.tr());
        let message = match self.level(of) {
            Level::Off => tr!(
                "{agent} may not use {permission}. Open Settings to give it the permission.",
                agent = self.agent.name.clone(),
                permission = set
            ),
            Level::Read => tr!(
                "{agent} may only read {permission}. Open Settings to let it change more.",
                agent = self.agent.name.clone(),
                permission = set
            ),
            Level::Change => tr!(
                "{agent} may not ask for this in {permission}. Open Settings to turn Ask on.",
                agent = self.agent.name.clone(),
                permission = set
            ),
        };
        Refusal::new(Reason::NotGranted, message).into()
    }

    fn permitted(&self, of: &str) -> Result<(), Failure> {
        match self.level(of) {
            Level::Off => Err(self.not_permitted(of)),
            Level::Read | Level::Change => Ok(()),
        }
    }

    fn refused(&self, of: &str, refusal: Refusal) -> Failure {
        match refusal.reason {
            Reason::NotGranted => self.not_permitted(of),
            _ => refusal.into(),
        }
    }

    fn definition(&self, id: &str) -> Result<(&Manifest, &Definition), Failure> {
        self.manifests.intent(id).ok_or_else(|| {
            let wanted = domain(id);
            let candidates = self
                .manifests
                .iter()
                .flat_map(|manifest| manifest.intents.keys())
                .filter(|other| domain(other) == wanted && self.level(wanted) != Level::Off)
                .cloned();
            Refusal::new(
                Reason::UnknownIntent,
                tr!(
                    "Nothing installed can do “{intent}”. Use intents to look.",
                    intent = id
                ),
            )
            .candidates(candidates)
            .into()
        })
    }

    fn reading(&self, kind: &str, wanted: &str) -> Result<(String, String, Definition), Failure> {
        let of = domain(kind);
        self.permitted(of)?;
        self.manifests
            .iter()
            .flat_map(|manifest| {
                manifest
                    .intents
                    .iter()
                    .map(move |(id, definition)| (manifest, id, definition))
            })
            .filter(|(_, id, definition)| {
                domain(id) == of
                    && verb(id) == wanted
                    && definition.only_reads()
                    && returns_list(definition, kind)
            })
            .min_by_key(|(_, id, _)| id.len())
            .map(|(manifest, id, definition)| {
                (manifest.bus.clone(), id.clone(), definition.clone())
            })
            .ok_or_else(|| {
                Refusal::new(
                    Reason::UnknownIntent,
                    tr!("Nothing installed can {verb} “{type}”.", verb = wanted, type = kind),
                )
                .into()
            })
    }

    fn acts_on(&self, kind: &str) -> Vec<String> {
        self.manifests
            .iter()
            .flat_map(|manifest| manifest.intents.iter())
            .filter(|(id, definition)| {
                !matches!(verb(id), "find" | "get")
                    && self.level(domain(id)) != Level::Off
                    && takes(definition, kind)
            })
            .map(|(id, _)| id.clone())
            .take(MOST_INTENTS)
            .collect()
    }

    fn find(&self, arguments: &Map<String, Json>) -> Answer {
        accept(
            arguments,
            &["type", "text", "within", "filters", "count", "cursor"],
        )?;
        let count = match arguments.get("count") {
            None | Some(Json::Null) => PAGE,
            Some(count) => count
                .as_u64()
                .filter(|count| (1..=MOST_PAGE).contains(count))
                .and_then(|count| u32::try_from(count).ok())
                .ok_or_else(|| {
                    Failure::from(Refusal::invalid("count", vec!["1 to 100".to_owned()]))
                })?,
        };
        let cursor = text(arguments, "cursor")?.unwrap_or_default();
        let Some(kind) = text(arguments, "type")? else {
            return self.find_everywhere(arguments);
        };
        let (bus, id, definition) = self.reading(kind, "find")?;
        let mut given = object(arguments, "filters")?;
        for name in ["text", "within"] {
            if let Some(value) = arguments.get(name).filter(|value| !value.is_null()) {
                given.insert(name.to_owned(), value.clone());
            }
        }
        let given = definition.arguments_from_json(&id, &given)?;
        let page = self
            .client
            .find(&bus, &id, &given, cursor, count)
            .map_err(|refusal| self.refused(domain(kind), refusal))?;
        let mut answer = json!({
            "type": kind,
            "things": shown_things(&page.things),
            "set": page.set,
            "acts": self.acts_on(kind),
        });
        if let Some(fields) = answer.as_object_mut() {
            if !page.cursor.is_empty() {
                fields.insert("cursor".to_owned(), Json::String(page.cursor));
            }
            if page.cut {
                fields.insert("cut".to_owned(), Json::Bool(true));
            }
        }
        Ok(answer)
    }

    fn find_everywhere(&self, arguments: &Map<String, Json>) -> Answer {
        if arguments.contains_key("filters") || arguments.contains_key("within") {
            return Err(invalid(tr!("Name a “type” to use filters or within")));
        }
        let words = text(arguments, "text")?.unwrap_or_default().to_owned();
        let (sender, receiver) = mpsc::channel();
        let mut asked = Vec::new();
        for manifest in self.manifests.iter() {
            for (id, definition) in &manifest.intents {
                let Some(Returns::List(kind)) = &definition.returns else {
                    continue;
                };
                let of = domain(id);
                if verb(id) != "find"
                    || id != &format!("{of}.find")
                    || !definition.only_reads()
                    || self.level(of) == Level::Off
                {
                    continue;
                }
                let mut given = Dict::new();
                if !words.is_empty()
                    && let Some(parameter) = definition.parameter("text")
                    && let Some(value) = parameter.kind.from_json(&Json::String(words.clone()))
                {
                    given.insert("text".to_owned(), value);
                } else if !words.is_empty() {
                    continue;
                }
                asked.push(of.to_owned());
                let client = Client::new(&self.broker.session).limited(self.limits.clone());
                let (sender, bus, id, kind, of) = (
                    sender.clone(),
                    manifest.bus.clone(),
                    id.clone(),
                    kind.clone(),
                    of.to_owned(),
                );
                std::thread::spawn(move || {
                    let found = client.find(&bus, &id, &given, "", 5);
                    if sender.send((of, kind, found)).is_err() {
                        tracing::debug!("a find answered after the others were given");
                    }
                });
            }
        }
        drop(sender);
        let until = std::time::Instant::now() + EVERY_DOMAIN;
        let mut found = Vec::new();
        let mut answered = Vec::new();
        while answered.len() < asked.len() {
            let rest = until.saturating_duration_since(std::time::Instant::now());
            let Ok((of, kind, page)) = receiver.recv_timeout(rest) else {
                break;
            };
            answered.push(of.clone());
            match page {
                Ok(page) if !page.things.is_empty() => found.push(json!({
                    "type": kind,
                    "things": shown_things(&page.things),
                    "acts": self.acts_on(&kind),
                })),
                Ok(_) => {}
                Err(refusal) => tracing::debug!("{of} found nothing for an agent: {refusal}"),
            }
        }
        let unanswered: Vec<&String> = asked.iter().filter(|of| !answered.contains(of)).collect();
        Ok(json!({ "found": found, "unanswered": unanswered }))
    }

    fn get(&self, arguments: &Map<String, Json>) -> Answer {
        accept(
            arguments,
            &["references", "properties", "intent", "arguments"],
        )?;
        let references = texts(arguments, "references")?;
        let properties = texts(arguments, "properties")?;
        let given = object(arguments, "arguments")?;
        let (bus, id, definition) = match text(arguments, "intent")? {
            Some(id) => {
                let (manifest, definition) = self.definition(id)?;
                self.permitted(domain(id))?;
                if !definition.only_reads() || verb(id) != "get" {
                    return Err(invalid(tr!("“{intent}” is not one that gets", intent = id)));
                }
                (manifest.bus.clone(), id.to_owned(), definition.clone())
            }
            None => {
                let kind = references
                    .first()
                    .and_then(|reference| reference.split_once(':'))
                    .map(|(kind, _)| kind)
                    .filter(|kind| *kind != "set")
                    .ok_or_else(|| invalid(tr!("Give “references”, or the “intent” for a set")))?;
                self.reading(kind, "get")?
            }
        };
        let given = definition.arguments_from_json(&id, &given)?;
        let things = self
            .client
            .get(&bus, &id, &references, &properties, &given)
            .map_err(|refusal| self.refused(domain(&id), refusal))?;
        Ok(json!({ "things": shown_things(&things) }))
    }

    fn described(&self, id: &str, manifest: &Manifest, definition: &Definition) -> Json {
        let parameters: Vec<Json> = definition
            .parameters
            .iter()
            .map(|parameter| {
                json!({
                    "name": parameter.name,
                    "required": parameter.required,
                    "accepts": parameter.kind.accepts(),
                    "description": parameter.description,
                })
            })
            .collect();
        let asked = definition
            .effects
            .iter()
            .any(|effect| ASKED.contains(effect));
        let tool = match asked {
            false => "run",
            true => "ask",
        };
        let arguments = json!({ "intent": id, "arguments": {} });
        json!({
            "id": id,
            "title": manifest.label(&definition.title),
            "description": definition.description,
            "effects": effect_words(&definition.effects),
            "undo": definition.undo,
            "parameters": parameters,
            "call": { "tool": tool, "arguments": arguments },
        })
    }

    fn permitted_intents(&self) -> impl Iterator<Item = (&Manifest, &String, &Definition)> {
        self.manifests
            .iter()
            .flat_map(|manifest| {
                manifest
                    .intents
                    .iter()
                    .map(move |(id, definition)| (manifest, id, definition))
            })
            .filter(|(_, id, _)| self.level(domain(id)) != Level::Off)
    }

    fn intents(&self, arguments: &Map<String, Json>) -> Answer {
        accept(arguments, &["words", "domain", "id"])?;
        if let Some(id) = text(arguments, "id")? {
            let (manifest, definition) = self.definition(id)?;
            self.permitted(domain(id))?;
            return Ok(json!({ "intents": [self.described(id, manifest, definition)] }));
        }
        if let Some(of) = text(arguments, "domain")? {
            self.permitted(of)?;
            let intents: Vec<Json> = self
                .permitted_intents()
                .filter(|(_, id, _)| domain(id) == of)
                .take(MOST_INTENTS)
                .map(|(manifest, id, definition)| self.described(id, manifest, definition))
                .collect();
            return Ok(json!({ "intents": intents }));
        }
        let Some(words) = text(arguments, "words")? else {
            let mut domains: Vec<Json> = Vec::new();
            let mut seen: Vec<&str> = Vec::new();
            for (_, id, _) in self.permitted_intents() {
                let of = domain(id);
                if !seen.contains(&of) {
                    seen.push(of);
                }
            }
            for of in seen {
                let ids: Vec<&String> = self
                    .permitted_intents()
                    .filter(|(_, id, _)| domain(id) == of)
                    .map(|(_, id, _)| id)
                    .collect();
                domains.push(json!({ "domain": of, "intents": ids }));
            }
            let folders: Vec<Json> = self
                .agent
                .permissions
                .iter()
                .filter(|permission| permission.level != Level::Off)
                .flat_map(|permission| permission.folders.iter())
                .map(|folder| {
                    json!({
                        "name": folder.path.file_name().map(|name| name.to_string_lossy()),
                        "reference": folder.reference,
                    })
                })
                .collect();
            return Ok(json!({ "domains": domains, "folders": folders }));
        };
        let words: Vec<String> = words
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut scored: Vec<(usize, Json)> = self
            .permitted_intents()
            .filter_map(|(manifest, id, definition)| {
                let said = format!(
                    "{} {} {} {}",
                    id.replace(['.', '_'], " "),
                    definition.title.en,
                    manifest.label(&definition.title),
                    definition.description
                )
                .to_lowercase();
                let score = words
                    .iter()
                    .filter(|word| said.contains(word.as_str()))
                    .count();
                (score > 0).then(|| (score, self.described(id, manifest, definition)))
            })
            .collect();
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        let intents: Vec<Json> = scored
            .into_iter()
            .take(MOST_INTENTS)
            .map(|(_, described)| described)
            .collect();
        Ok(json!({ "intents": intents }))
    }

    fn key(&self, what: &str, id: &str, arguments: &Map<String, Json>) -> String {
        let written = Json::Object(arguments.clone()).to_string();
        let digest = Sha256::digest(format!("{}\0{what}\0{id}\0{written}", self.agent.token));
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn run(&self, arguments: &Map<String, Json>, asks: bool) -> Answer {
        let names: &[&str] = match asks {
            true => &["intent", "arguments", "again", "receipt"],
            false => &["intent", "arguments", "again"],
        };
        accept(arguments, names)?;
        if asks && let Some(receipt) = text(arguments, "receipt")? {
            if arguments.contains_key("intent") {
                return Err(invalid(tr!("Give an “intent” or a “receipt”, not both")));
            }
            let mut undo = arguments.clone();
            undo.remove("arguments");
            undo.insert("receipt".to_owned(), Json::String(receipt.to_owned()));
            return self.undo(&undo, true);
        }
        let id = text(arguments, "intent")?.ok_or_else(|| invalid(tr!("Name the “intent”")))?;
        let given = object(arguments, "arguments")?;
        let again = flag(arguments, "again")?;
        self.intent(id, &given, again, asks, &|given| {
            json!({ "tool": "ask", "arguments": { "intent": id, "arguments": given, "again": again } })
        })
    }

    fn intent(
        &self,
        id: &str,
        given: &Map<String, Json>,
        again: bool,
        asks: bool,
        asking: &dyn Fn(&Map<String, Json>) -> Json,
    ) -> Answer {
        let (manifest, definition) = self.definition(id)?;
        let of = domain(id);
        self.permitted(of)?;
        if definition.only_reads() && matches!(verb(id), "find" | "get") {
            let mut reading = Map::new();
            return match verb(id) {
                "get" => {
                    let first = definition
                        .parameters
                        .first()
                        .map(|it| it.name.clone())
                        .unwrap_or_default();
                    let mut given = given.clone();
                    reading.insert(
                        "references".to_owned(),
                        given.remove(&first).unwrap_or(Json::Null),
                    );
                    if let Some(properties) = given.remove("properties") {
                        reading.insert("properties".to_owned(), properties);
                    }
                    reading.insert("intent".to_owned(), Json::String(id.to_owned()));
                    reading.insert("arguments".to_owned(), Json::Object(given));
                    self.get(&reading)
                }
                _ => {
                    let bus = manifest.bus.clone();
                    let dict = definition.arguments_from_json(id, given)?;
                    let page = self
                        .client
                        .find(&bus, id, &dict, "", PAGE)
                        .map_err(|refusal| self.refused(of, refusal))?;
                    Ok(
                        json!({ "things": shown_things(&page.things), "set": page.set, "cursor": page.cursor }),
                    )
                }
            };
        }
        let dict = definition.arguments_from_json(id, given)?;
        let references = referenced(definition, given);
        let bus = manifest.bus.clone();
        let key = self.key("intent", id, given);
        self.act(
            id,
            &key,
            again,
            asks,
            references,
            &|| asking(given),
            &|client| client.prepare(&bus, id, &dict),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn act(
        &self,
        id: &str,
        key: &str,
        again: bool,
        asks: bool,
        references: Vec<String>,
        asking: &dyn Fn() -> Json,
        prepare: &dyn Fn(&Client) -> Result<Prepared, Refusal>,
    ) -> Answer {
        let of = domain(id);
        if !again && let Some(answer) = self.repeated(key, asking)? {
            return Ok(answer);
        }
        if self.broker.calls.running_for(&self.agent.name) >= RUNNING {
            return Err(Refusal::new(
                Reason::Limited,
                tr!(
                    "{agent} already has 16 things running. Wait for one with job.",
                    agent = self.agent.name.clone()
                ),
            )
            .into());
        }
        let prepared = prepare(&self.client).map_err(|refusal| self.refused(of, refusal))?;
        let asked = prepared.effects.iter().any(|effect| ASKED.contains(effect));
        if asked && !asks {
            return Err(Failure {
                refusal: Box::new(Refusal::new(
                    Reason::NotGranted,
                    tr!(
                        "This has to be allowed by the person each time. Call ask instead, and wait while they are asked."
                    ),
                )),
                call: Some(asking()),
            });
        }
        self.count(&prepared)?;
        let handle = handle().map_err(Refusal::unavailable)?;
        let effects = effect_words(&prepared.effects);
        let mut entry = Entry {
            id: handle.clone(),
            agent: self.agent.name.clone(),
            made: now(),
            intent: id.to_owned(),
            summary: prepared.summary.clone(),
            effects: effects.clone(),
            references: references.clone(),
            plan: prepared.plan.clone(),
            key: key.to_owned(),
            asked,
            outcome: Outcome::Begun,
            receipt: String::new(),
            message: String::new(),
        };
        let folder = locked(&self.broker.agents).folder().to_path_buf();
        log::write(&folder, &self.agent.token, &entry).map_err(Refusal::unavailable)?;
        let call = Call::new(&self.agent.name, key, effects, asked, references);
        self.broker.calls.keep(&handle, &call);
        self.request.began(call.clone());
        self.broker.changed();
        let performer = Client::new(&self.broker.session).limited(self.limits.clone());
        let broker = Arc::clone(self.broker);
        let token = self.agent.token.clone();
        let summary = prepared.summary.clone();
        let running = Arc::clone(&call);
        let started = std::thread::Builder::new()
            .name("perform".to_owned())
            .spawn(move || {
                let performed = performer.perform_following(prepared, &|follow| match follow {
                    Follow::Started(job) => running.started(job),
                    Follow::Progressed { done, total } => running.progressed(done, total),
                });
                let answered: Answered = match performed {
                    Ok(performed) => {
                        entry.outcome = Outcome::Done;
                        entry.receipt = performed.receipt().unwrap_or_default().to_owned();
                        entry.references.extend(
                            performed
                                .things()
                                .iter()
                                .map(|thing| {
                                    bande_intents::client::text(thing, "reference").to_owned()
                                })
                                .filter(|reference| !reference.is_empty()),
                        );
                        let mut answer = performed.json();
                        if let Some(fields) = answer.as_object_mut() {
                            fields.insert("summary".to_owned(), Json::String(summary));
                            if let Some(Json::Array(things)) = fields.remove("things") {
                                fields.insert(
                                    "things".to_owned(),
                                    Json::Array(things.into_iter().map(shown_thing).collect()),
                                );
                            }
                            if performed.cancelled {
                                fields.insert("cancelled".to_owned(), Json::Bool(true));
                            }
                        }
                        Ok(answer)
                    }
                    Err(refusal) => {
                        entry.outcome = match refusal.reason {
                            Reason::Declined if denied(&refusal) => Outcome::Denied,
                            Reason::Declined => Outcome::Unanswered,
                            Reason::Interrupted => Outcome::Interrupted,
                            _ => Outcome::Failed,
                        };
                        entry.message = refusal.message.clone();
                        Err(refusal)
                    }
                };
                if let Err(error) = log::write(&folder, &token, &entry) {
                    tracing::warn!("the end of a plan is not logged: {error}");
                }
                if entry.outcome == Outcome::Denied {
                    broker.denied(&entry.agent, stopped(answered.as_ref().err()));
                }
                running.end(answered);
                broker.changed();
                broker.touch();
            });
        if let Err(error) = started {
            self.broker.calls.forget(&handle);
            return Err(Refusal::failed(error.to_string()).into());
        }
        self.waited(&handle, &call)
    }

    fn count(&self, prepared: &Prepared) -> Result<(), Failure> {
        let changes =
            u32::from(prepared.effects.iter().any(|effect| {
                !matches!(effect, Effect::Read | Effect::ReadForeign | Effect::Show)
            }));
        let size = u64::try_from(self.size).unwrap_or(u64::MAX);
        let mut agents = locked(&self.broker.agents);
        let agent = agents
            .get_mut(&self.agent.name)
            .map_err(Refusal::unavailable)?;
        agent
            .count(now(), changes, size)
            .map_err(|message| Refusal::new(Reason::Limited, message))?;
        agents.save().map_err(Refusal::unavailable)?;
        Ok(())
    }

    fn waited(&self, handle: &str, call: &Call) -> Answer {
        match call.wait(PATIENCE, &|done, total| self.request.tell(done, total)) {
            Some(Ok(answer)) => Ok(answer),
            Some(Err(refusal)) => Err(refusal.into()),
            None => Ok(pending(handle, call)),
        }
    }

    fn repeated(&self, key: &str, asking: &dyn Fn() -> Json) -> Result<Option<Json>, Failure> {
        let Some((handle, call)) = self.broker.calls.earlier(&self.agent.name, key) else {
            return Ok(None);
        };
        if !call.counts_again() {
            return Ok(None);
        }
        let mut again = asking();
        if let Some(arguments) = again.get_mut("arguments").and_then(Json::as_object_mut) {
            arguments.insert("again".to_owned(), Json::Bool(true));
        }
        if let Some(receipt) = call.receipt()
            && !self.still_kept(&receipt)
        {
            return Ok(None);
        }
        match call.wait(Duration::ZERO, &|_, _| {}) {
            None => {
                let mut answer = pending(&handle, &call);
                if let Some(fields) = answer.as_object_mut() {
                    fields.insert("repeated".to_owned(), Json::Bool(true));
                }
                Ok(Some(answer))
            }
            Some(Ok(mut answer)) => {
                if let Some(fields) = answer.as_object_mut() {
                    fields.insert("repeated".to_owned(), Json::Bool(true));
                    fields.insert("call".to_owned(), again);
                }
                Ok(Some(answer))
            }
            Some(Err(refusal)) if refusal.reason == Reason::Interrupted => Err(Failure {
                refusal: Box::new(Refusal {
                    candidates: call.references.clone(),
                    ..refusal
                }),
                call: Some(again),
            }),
            Some(Err(_)) => Ok(None),
        }
    }

    fn still_kept(&self, receipt: &str) -> bool {
        let Some(manifest) = self.manifests.serving(receipt) else {
            return false;
        };
        self.client
            .receipts(&manifest.bus, u32::MAX)
            .inspect_err(|refusal| {
                tracing::warn!("{} does not tell its receipts: {refusal}", manifest.bus);
            })
            .map(|receipts| receipts.iter().any(|kept| kept.receipt == receipt))
            .unwrap_or(true)
    }

    /// Waits for one job, or tells where it stands without waiting.
    fn job(&self, arguments: &Map<String, Json>) -> Answer {
        accept(arguments, &["job", "wait"])?;
        let handle = text(arguments, "job")?.ok_or_else(|| invalid(tr!("Name the “job”")))?;
        let call = self
            .broker
            .calls
            .get(&self.agent.name, handle)
            .ok_or_else(|| {
                Failure::from(Refusal::new(
                    Reason::Expired,
                    tr!("There is no such job any more"),
                ))
            })?;
        match arguments.get("wait") {
            Some(Json::Bool(false)) => match call.wait(Duration::ZERO, &|_, _| {}) {
                Some(Ok(answer)) => Ok(answer),
                Some(Err(refusal)) => Err(refusal.into()),
                None => Ok(pending(handle, &call)),
            },
            _ => self.waited(handle, &call),
        }
    }

    /// The agent's calls of the last hour, as tasks tell them: live and ended.
    fn jobs(&self, arguments: &Map<String, Json>) -> Answer {
        accept(arguments, &[])?;
        let jobs: Vec<Json> = self
            .broker
            .calls
            .list(&self.agent.name)
            .into_iter()
            .map(|(job, call)| json!({ "job": job, "state": call.state() }))
            .collect();
        Ok(json!({ "jobs": jobs }))
    }

    fn undo(&self, arguments: &Map<String, Json>, asks: bool) -> Answer {
        accept(arguments, &["receipt", "job", "again"])?;
        if let Some(handle) = text(arguments, "job")? {
            if arguments.contains_key("receipt") {
                return Err(invalid(tr!("Give a “receipt” or a “job”, not both")));
            }
            let call = self
                .broker
                .calls
                .get(&self.agent.name, handle)
                .ok_or_else(|| {
                    Failure::from(Refusal::new(
                        Reason::Expired,
                        tr!("There is no such job any more"),
                    ))
                })?;
            call.stop();
            return self.waited(handle, &call);
        }
        let receipt = text(arguments, "receipt")?
            .ok_or_else(|| invalid(tr!("Name the “receipt”")))?
            .to_owned();
        let of = domain(&receipt).to_owned();
        self.permitted(&of)?;
        let manifest = self
            .manifests
            .serving(&receipt)
            .ok_or_else(|| Failure::from(Refusal::not_found(tr!("There is nothing to undo"))))?;
        let bus = manifest.bus.clone();
        let mut keyed = Map::new();
        keyed.insert("receipt".to_owned(), Json::String(receipt.clone()));
        let key = self.key("undo", &receipt, &keyed);
        if let Some((_, call)) = self.broker.calls.earlier(&self.agent.name, &key)
            && let Some(Ok(answer)) = call.wait(Duration::ZERO, &|_, _| {})
        {
            return Ok(answer);
        }
        let undo_id = format!("{of}.undo");
        self.act(
            &undo_id,
            &key,
            flag(arguments, "again")?,
            asks,
            Vec::new(),
            &|| json!({ "tool": "ask", "arguments": { "receipt": receipt } }),
            &|client| client.prepare_undo(&bus, &receipt),
        )
    }

    /// The tool names of the permitted intents of the domain `tool` seems to name, or of every
    /// permitted domain when it does not.
    fn near(&self, tool: &str) -> Vec<String> {
        let wanted = tool.split('_').next().unwrap_or_default();
        self.permitted_intents()
            .filter(|(_, id, _)| wanted.is_empty() || domain(id) == wanted)
            .map(|(_, id, _)| id.replace('.', "_"))
            .take(MOST_INTENTS * 4)
            .collect()
    }

    fn direct(&self, tool: &str, arguments: &Map<String, Json>) -> Answer {
        let id = self
            .permitted_intents()
            .map(|(_, id, _)| id)
            .find(|id| id.replace('.', "_") == tool)
            .cloned()
            .ok_or_else(|| {
                Failure::from(
                    Refusal::new(
                        Reason::UnknownIntent,
                        tr!(
                            "There is no tool “{tool}”. Use find, get, intents, run, ask, job or undo.",
                            tool = tool
                        ),
                    )
                    .candidates(self.near(tool)),
                )
            })?;
        let mut given = arguments.clone();
        let again = flag(&given, "again")?;
        given.remove("again");
        self.intent(&id, &given, again, true, &|given| {
            let mut call = given.clone();
            call.insert("again".to_owned(), Json::Bool(again));
            json!({ "tool": tool, "arguments": call })
        })
    }
}

fn pending(handle: &str, call: &Call) -> Json {
    let (state, say) = match call.asked {
        true => ("waiting", tr!("I asked you on the screen; answer there.")),
        false => ("running", tr!("This is still being done.")),
    };
    let (done, total) = call.come();
    json!({ "state": state, "job": handle, "done": done, "total": total, "say": say })
}

fn referenced(definition: &Definition, given: &Map<String, Json>) -> Vec<String> {
    definition
        .parameters
        .iter()
        .filter(|parameter| parameter.kind.names_things())
        .filter_map(|parameter| given.get(&parameter.name))
        .flat_map(|value| match value {
            Json::String(one) => vec![one.clone()],
            Json::Array(items) => items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// Whether the person chose Deny or Stop This Agent, rather than leaving the question.
fn denied(refusal: &Refusal) -> bool {
    refusal.message == tr!("You chose Deny") || stopped(Some(refusal))
}

fn stopped(refusal: Option<&Refusal>) -> bool {
    refusal.is_some_and(|refusal| refusal.message == tr!("You stopped this agent"))
}
