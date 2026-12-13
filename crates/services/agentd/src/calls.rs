use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bande_intents::{JobHandle, Reason, Refusal};
use serde_json::{Value as Json, json};

use crate::agents::Agents;
use crate::locked;
use crate::log::{self, Outcome};

/// How long an outcome is kept, so that a repeated call neither asks nor acts twice.
const KEPT: Duration = Duration::from_secs(60 * 60);
const KEPT_SECONDS: i64 = 60 * 60;
/// The most of one agent's plans that run or wait at once.
pub const RUNNING: usize = 16;

pub type Answered = Result<Json, Refusal>;

/// A performed or performing call, named to its agent by an unguessable handle.
pub struct Call {
    pub agent: String,
    pub key: String,
    pub effects: Vec<String>,
    pub references: Vec<String>,
    pub asked: bool,
    made: Instant,
    ended: Mutex<Option<Answered>>,
    job: Mutex<Option<JobHandle>>,
    stopping: AtomicBool,
    come: Mutex<(u64, u64)>,
    done: Condvar,
}

impl Call {
    pub fn new(
        agent: &str,
        key: &str,
        effects: Vec<String>,
        asked: bool,
        references: Vec<String>,
    ) -> Arc<Self> {
        Self::made_at(Instant::now(), agent, key, effects, asked, references)
    }

    fn made_at(
        made: Instant,
        agent: &str,
        key: &str,
        effects: Vec<String>,
        asked: bool,
        references: Vec<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            agent: agent.to_owned(),
            key: key.to_owned(),
            effects,
            references,
            asked,
            made,
            ended: Mutex::new(None),
            job: Mutex::new(None),
            stopping: AtomicBool::new(false),
            come: Mutex::new((0, 0)),
            done: Condvar::new(),
        })
    }

    pub fn end(&self, answered: Answered) {
        *locked(&self.ended) = Some(answered);
        self.done.notify_all();
    }

    /// The plan's job, which can be stopped while it runs; a stop that came before it was
    /// named stops it now.
    pub fn started(&self, job: JobHandle) {
        let mut held = locked(&self.job);
        *held = Some(job);
        if self.stopping.load(Ordering::Acquire)
            && let Some(job) = held.as_ref()
            && let Err(refusal) = job.cancel()
        {
            tracing::warn!("a job could not be stopped: {refusal}");
        }
    }

    /// How far the plan has come.
    pub fn progressed(&self, done: u64, total: u64) {
        *locked(&self.come) = (done, total);
        self.done.notify_all();
    }

    pub fn come(&self) -> (u64, u64) {
        *locked(&self.come)
    }

    /// Stops the plan's job: one that comes before the job is named stops it as soon as it is.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(job) = locked(&self.job).as_ref()
            && let Err(refusal) = job.cancel()
        {
            tracing::warn!("a job could not be stopped: {refusal}");
        }
    }

    /// The outcome, if it comes within `patience`; `tell` is told how far the plan has come
    /// while it waits.
    pub fn wait(&self, patience: Duration, tell: &dyn Fn(u64, u64)) -> Option<Answered> {
        let until = Instant::now() + patience;
        let mut told = (u64::MAX, u64::MAX);
        let mut ended = locked(&self.ended);
        loop {
            if let Some(answered) = ended.as_ref() {
                return Some(answered.clone());
            }
            let come = self.come();
            if come != told {
                told = come;
                tell(come.0, come.1);
            }
            let rest = until.saturating_duration_since(Instant::now());
            if rest.is_zero() {
                return None;
            }
            ended = self
                .done
                .wait_timeout(ended, rest)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner().0);
        }
    }

    pub fn has_ended(&self) -> bool {
        locked(&self.ended).is_some()
    }

    /// The outcome, when the call has one.
    pub fn outcome(&self) -> Option<Answered> {
        locked(&self.ended).clone()
    }

    /// Whether a second identical call is the same one: it changed something, or may have.
    pub fn counts_again(&self) -> bool {
        self.effects
            .iter()
            .any(|effect| !matches!(effect.as_str(), "read" | "read_foreign" | "show"))
    }

    /// The state of the call as a task tells it: live, or how it ended.
    pub fn state(&self) -> &'static str {
        match self.outcome() {
            None if self.asked => "waiting",
            None => "running",
            Some(Ok(answer)) => match answer.get("cancelled").and_then(Json::as_bool) {
                Some(true) => "cancelled",
                _ => "completed",
            },
            Some(Err(_)) => "failed",
        }
    }

    pub fn receipt(&self) -> Option<String> {
        match locked(&self.ended).as_ref() {
            Some(Ok(answer)) => answer
                .get("receipt")
                .and_then(Json::as_str)
                .filter(|receipt| !receipt.is_empty())
                .map(str::to_owned),
            _ => None,
        }
    }
}

/// The calls of the last hour.
#[derive(Default)]
pub struct Calls(Mutex<HashMap<String, Arc<Call>>>);

impl Calls {
    /// The outcomes of the last hour as the logs keep them, so that one that may not have arrived
    /// before the broker ended is still known.
    pub fn from_logs(agents: &Agents) -> Self {
        let calls = Self::default();
        let now = crate::now();
        for agent in &agents.list {
            for entry in log::read(agents.folder(), &agent.token).into_iter().rev() {
                if entry.made < now - KEPT_SECONDS || entry.key.is_empty() {
                    continue;
                }
                let age = Duration::from_secs(u64::try_from(now - entry.made).unwrap_or(0));
                let call = Call::made_at(
                    Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
                    &agent.name,
                    &entry.key,
                    entry.effects.clone(),
                    entry.asked,
                    entry.references.clone(),
                );
                let answered = match entry.outcome {
                    Outcome::Begun | Outcome::Interrupted => Err(Refusal::new(
                        Reason::Interrupted,
                        bande_l10n::tr!(
                            "This was being done when it ended, and may be done in part or whole. Look at what it names; repeat it with again only if it is not there."
                        ),
                    )),
                    Outcome::Done => Ok(json!({
                        "summary": entry.summary,
                        "receipt": entry.receipt,
                        "references": entry.references,
                    })),
                    Outcome::Failed | Outcome::Denied | Outcome::Unanswered => continue,
                };
                call.end(answered);
                locked(&calls.0).insert(entry.id.clone(), call);
            }
        }
        calls
    }

    fn forget_old(calls: &mut HashMap<String, Arc<Call>>) {
        calls.retain(|_, call| !call.has_ended() || call.made.elapsed() < KEPT);
    }

    pub fn keep(&self, handle: &str, call: &Arc<Call>) {
        let mut calls = locked(&self.0);
        Self::forget_old(&mut calls);
        calls.insert(handle.to_owned(), Arc::clone(call));
    }

    pub fn get(&self, agent: &str, handle: &str) -> Option<Arc<Call>> {
        locked(&self.0)
            .get(handle)
            .filter(|call| call.agent == agent)
            .cloned()
    }

    /// The newest earlier call of `agent` with `key`.
    pub fn earlier(&self, agent: &str, key: &str) -> Option<(String, Arc<Call>)> {
        let mut calls = locked(&self.0);
        Self::forget_old(&mut calls);
        calls
            .iter()
            .filter(|(_, call)| call.agent == agent && call.key == key)
            .max_by_key(|(_, call)| call.made)
            .map(|(handle, call)| (handle.clone(), Arc::clone(call)))
    }

    /// The calls of `agent` of the last hour, live and ended, the newest first.
    pub fn list(&self, agent: &str) -> Vec<(String, Arc<Call>)> {
        let mut calls = locked(&self.0);
        Self::forget_old(&mut calls);
        let mut list: Vec<_> = calls
            .iter()
            .filter(|(_, call)| call.agent == agent)
            .map(|(handle, call)| (handle.clone(), Arc::clone(call)))
            .collect();
        list.sort_by_key(|(_, call)| std::cmp::Reverse(call.made));
        list
    }

    pub fn forget(&self, handle: &str) {
        locked(&self.0).remove(handle);
    }

    pub fn running_for(&self, agent: &str) -> usize {
        locked(&self.0)
            .values()
            .filter(|call| call.agent == agent && !call.has_ended())
            .count()
    }

    pub fn running(&self) -> usize {
        locked(&self.0)
            .values()
            .filter(|call| !call.has_ended())
            .count()
    }
}
