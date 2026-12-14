//! The routines as they are kept: one whole file, and the timers that tell them when to arrive.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use bande_icalendar::{Frequency, Moment, Rule, Zones};
use bande_intents::{Due, Refusal, Timers};
use bande_l10n::tr;

/// What a caller was allowed, kept with a routine an agent made; a person's own routine has none.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeptLimits {
    pub agent: Option<String>,
    pub domains: Option<BTreeMap<String, KeptGrant>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeptGrant {
    pub effects: Vec<String>,
    pub within: Option<Vec<String>>,
}

/// One routine as it is kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Stored {
    /// The token its reference names it by.
    pub token: String,
    pub name: String,
    pub enabled: bool,
    pub trashed: bool,
    /// Seconds since 1970 of its first fire, in the zone `zone`.
    pub at: Option<i64>,
    /// Where `at` is, such as "Europe/Stockholm".
    pub zone: Option<String>,
    /// An RFC 5545 rule for how it repeats after its first fire.
    pub every: Option<String>,
    /// Whether one missed run runs once, or is not run at all.
    pub missed: bool,
    pub tile: bool,
    /// The intents it runs, in order.
    pub steps: Vec<String>,
    /// One JSON object per step, holding its arguments.
    pub arguments: Vec<serde_json::Value>,
    /// Numbers, spelled "1", "2"…, of the steps that may run without the person there.
    pub unattended: Vec<String>,
    /// Seconds since 1970 of its last fire.
    pub last: Option<i64>,
    /// What an agent's routine keeps of what that agent was allowed.
    pub limits: Option<KeptLimits>,
    /// The agent that made it, so it stays off while that agent is stopped.
    pub agent: Option<String>,
}

impl Stored {
    /// Its reference.
    pub fn reference(&self) -> String {
        format!("routines.routine:{}", self.token)
    }

    /// The steps that may run without the person there, by number from one.
    pub fn unattended_steps(&self) -> Vec<usize> {
        self.unattended
            .iter()
            .filter_map(|number| number.parse::<usize>().ok())
            .filter(|at| *at >= 1 && *at <= self.steps.len())
            .collect()
    }

    /// When it next arrives while it is on: the first fire still to come, or the next of its rule.
    pub fn arrives(&self) -> Result<Option<Timestamp>, Refusal> {
        if !self.enabled || self.trashed {
            return Ok(None);
        }
        let Some(at) = self.at else {
            return Ok(None);
        };
        let at = Timestamp::from_second(at).map_err(|error| Refusal::failed(error.to_string()))?;
        let now = Timestamp::now();
        Ok(match &self.every {
            Some(every) if at <= now => self.repeat(at, every),
            Some(_) => Some(at),
            None => (at > now).then_some(at),
        })
    }

    /// The next time of `every` after now, counting from its first fire `at`.
    fn repeat(&self, at: Timestamp, every: &str) -> Option<Timestamp> {
        let zone = self.zone();
        let started = at.to_zoned(zone.clone());
        let rule = Rule::parse(every, &Zones::default()).or_else(|| {
            tracing::warn!("“{every}” cannot be read");
            None
        })?;
        let mut next = None;
        let now = Timestamp::now();
        rule.expand(
            &Moment::in_zone(started),
            &zone,
            jiff::civil::DateTime::MAX,
            skipped(&rule, at, now, &zone),
            |moment| {
                let when = moment.timestamp(&zone);
                if when > now {
                    next = Some(when);
                    return false;
                }
                true
            },
        );
        next
    }

    /// The zone its first fire is in, or this computer's.
    pub fn zone(&self) -> jiff::tz::TimeZone {
        self.zone
            .as_deref()
            .and_then(|zone| jiff::tz::TimeZone::get(zone).ok())
            .unwrap_or_else(bande_datetime::local_zone)
    }
}

/// Where the routines stand: one file of all of them, changed by writing it whole.
#[derive(Debug)]
pub struct Kept {
    path: PathBuf,
    all: Mutex<Vec<Stored>>,
    running: Mutex<HashSet<String>>,
    telling: Sender<()>,
    timers: OnceLock<Timers>,
}

impl Kept {
    /// Loads what was kept in `folder`, starts the timers that call `fires` when a routine's time
    /// arrives — an entry already due at the start waits for this opening to finish, so arming
    /// its next run cannot miss — and plans every routine whose time is still to come — one kept
    /// routine the timers cannot arm does not stop the others from running. `telling` hears of
    /// every change, so that what follows the routines hears of it.
    pub fn open(
        folder: &Path,
        telling: Sender<()>,
        fires: impl Fn(&Arc<Self>, &str, Timestamp) + Send + Sync + 'static,
    ) -> Result<Arc<Self>, Refusal> {
        let path = folder.join("routines.json");
        let read = match read(&path) {
            Ok(read) => read,
            Err(error) => {
                tracing::warn!("the kept routines cannot be read: {error}");
                set_aside(&path);
                Vec::new()
            }
        };
        let kept = Arc::new(Self {
            path,
            all: Mutex::new(read),
            running: Mutex::new(HashSet::new()),
            telling,
            timers: OnceLock::new(),
        });
        let opened = Arc::new((Mutex::new(false), Condvar::new()));
        let timers = Timers::open(folder, {
            let kept = Arc::clone(&kept);
            let opened = Arc::clone(&opened);
            let fires = fires;
            Arc::new(move |due: Due| {
                let (set, told) = &*opened;
                let mut set = set.lock().unwrap_or_else(PoisonError::into_inner);
                while !*set {
                    set = told.wait(set).unwrap_or_else(PoisonError::into_inner);
                }
                fires(&kept, &due.key, due.when);
            })
        })
        .map_err(|error| Refusal::failed(error.to_string()))?;
        kept.timers
            .set(timers)
            .map_err(|_| Refusal::failed(tr!("The routines’ timers could not be started")))?;
        let (set, told) = &*opened;
        *set.lock().unwrap_or_else(PoisonError::into_inner) = true;
        told.notify_all();
        let stored = kept.locked().clone();
        for one in stored {
            let armed = match one.arrives() {
                Ok(armed) => armed,
                Err(error) => {
                    tracing::warn!("“{}” cannot say when it next runs: {error}", one.name);
                    continue;
                }
            };
            if let Some(when) = armed
                && let Err(error) = kept.timers()?.add(when, &one.token)
            {
                tracing::warn!("cannot arm the next run of “{}”: {error}", one.name);
            }
        }
        Ok(kept)
    }

    /// The timers that tell the routines when to arrive, or why they cannot be.
    pub fn timers(&self) -> Result<&Timers, Refusal> {
        self.timers
            .get()
            .ok_or_else(|| Refusal::failed(tr!("The routines’ timers could not be started")))
    }

    fn locked(&self) -> MutexGuard<'_, Vec<Stored>> {
        self.all.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of every routine, the trashed ones last, each under its name, so their order holds
    /// however often they change.
    pub fn all(&self) -> Vec<Stored> {
        let mut all = self.locked().clone();
        all.sort_by(|before, after| {
            (before.trashed, before.name.as_str()).cmp(&(after.trashed, after.name.as_str()))
        });
        all
    }

    /// Takes the routine named `token` to run now: false while another run of it goes, so
    /// nothing of it runs twice together.
    pub fn takes(self: &Arc<Self>, token: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(token.to_owned())
    }

    /// The routine named `token` runs no more.
    pub fn ends(&self, token: &str) {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(token);
    }

    /// The one named `token`, kept or trashed.
    pub fn one(&self, token: &str) -> Option<Stored> {
        self.locked()
            .iter()
            .find(|stored| stored.token == token)
            .cloned()
    }

    /// Adds or moves the routine `stored` names: saved whole, with the fire of what it is now.
    pub fn keep(self: &Arc<Self>, stored: Stored) -> Result<(), Refusal> {
        let token = stored.token.clone();
        let (earlier, kept) = {
            let mut all = self.locked();
            let held = all.iter().find(|kept| kept.token == stored.token).cloned();
            let mut stored = stored.clone();
            if let Some(held) = &held {
                stored.last = held.last;
            }
            all.retain(|kept| kept.token != stored.token);
            all.push(stored.clone());
            (held, stored.clone())
        };
        self.saved(kept, earlier)?;
        self.arm(&token)
    }

    /// Writes the list and, when the disk will not have it, leaves the list as it was — unless
    /// another change replaced this one in the meantime, which then stands.
    fn saved(&self, stored: Stored, earlier: Option<Stored>) -> Result<(), Refusal> {
        if let Err(error) = self.save() {
            let mut all = self.locked();
            if let Some(held) = all
                .iter_mut()
                .find(|kept| kept.token == stored.token && **kept == stored)
            {
                match earlier {
                    Some(earlier) => *held = earlier,
                    None => {
                        all.retain(|kept| kept.token != stored.token);
                    }
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Arms the run the list now holds for `token`, read again for this with the list held, so
    /// a change that landed while an older one armed from its own snapshot is never unwritten
    /// by it; what was changed stays changed even when the timers cannot take it, and it fires
    /// when the timers can again.
    fn arm(&self, token: &str) -> Result<(), Refusal> {
        let timers = self.timers()?;
        let held = self.locked();
        let stored = held
            .iter()
            .find(|kept| kept.token == token)
            .cloned()
            .ok_or_else(|| Refusal::not_found(tr!("There is no routine by that name")))?;
        let arm = match stored.arrives()? {
            Some(when) => timers.add(when, &stored.token),
            None => timers.forget(&stored.token),
        };
        drop(held);
        if let Err(error) = arm {
            tracing::warn!("cannot arm the next run of “{}”: {error}", stored.name);
        }
        Ok(())
    }

    /// Arms the next run of the routine named `token` with nothing else changed, so what the
    /// person changed while it ran is kept.
    pub fn armed(self: &Arc<Self>, token: &str) -> Result<(), Refusal> {
        self.changed(token, Stored::clone)
    }

    /// Stamps when the routine named `token` ran — and only that — then arms its next run, so
    /// what the person changed while it ran is kept.
    pub fn fired(self: &Arc<Self>, token: &str, at: i64) -> Result<(), Refusal> {
        self.changed(token, |stored| {
            let mut touched = stored.clone();
            touched.last = Some(at);
            touched
        })
    }

    /// Applies `change` to the routine named `token` under the list's lock and arms its next
    /// run, overwriting nothing a fire held in its hands while other calls changed it.
    fn changed(
        self: &Arc<Self>,
        token: &str,
        change: impl Fn(&Stored) -> Stored,
    ) -> Result<(), Refusal> {
        let (earlier, touched) = {
            let mut all = self.locked();
            let Some(stored) = all.iter_mut().find(|stored| stored.token == token) else {
                return Err(Refusal::not_found(tr!("There is no routine by that name")));
            };
            let earlier = stored.clone();
            *stored = change(stored);
            (earlier, stored.clone())
        };
        self.saved(touched, Some(earlier))?;
        self.arm(token)
    }

    /// Writes the whole list and tells the change.
    fn save(&self) -> Result<(), Refusal> {
        let mut all = self.locked().clone();
        all.sort_by(|before, after| {
            (before.trashed, before.name.as_str()).cmp(&(after.trashed, after.name.as_str()))
        });
        let text = serde_json::to_string_pretty(&all)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        bande_xdg::replace_private_file(&self.path, text)
            .map_err(|error| Refusal::failed(error.to_string()))?;
        let _ = self.telling.send(());
        Ok(())
    }
}

/// The rule's periods to step over before `now`, from a first fire `at`, so a rule kept from
/// long back does not walk a moment for each one it passed. Months and years are counted on the
/// calendar, the shorter ones on their fixed lengths; the walk still begins two periods shy,
/// so no clock change leaps over the time to come. A rule that counts its occurrences counts
/// from its first fire, and walks from there.
fn skipped(rule: &Rule, at: Timestamp, now: Timestamp, zone: &jiff::tz::TimeZone) -> u32 {
    if rule.count.is_some() {
        return 0;
    }
    let started = at.to_zoned(zone.clone());
    let ended = now.to_zoned(zone.clone());
    let month = (i64::from(ended.year() - started.year()) * 12) + i64::from(ended.month())
        - i64::from(started.month());
    let past = match rule.frequency {
        Frequency::Secondly => now.as_second() - at.as_second(),
        Frequency::Minutely => (now.as_second() - at.as_second()) / 60,
        Frequency::Hourly => (now.as_second() - at.as_second()) / 3600,
        Frequency::Daily => (now.as_second() - at.as_second()) / 86_400,
        Frequency::Weekly => (now.as_second() - at.as_second()) / (7 * 86_400),
        Frequency::Monthly => month,
        Frequency::Yearly => i64::from(ended.year() - started.year()),
    } / i64::from(rule.interval.max(1));
    let past = past.max(0).saturating_sub(2);
    u32::try_from(past).unwrap_or(u32::MAX.saturating_sub(1))
}

/// Keeps the unreadable routines list under a name that says what it is, so the next save does
/// not bury what the person may still repair.
fn set_aside(path: &Path) {
    let mut aside = path.as_os_str().to_owned();
    aside.push(".unreadable");
    if let Err(error) = std::fs::rename(path, std::path::Path::new(&aside)) {
        tracing::warn!("cannot set the unreadable routines aside: {error}");
    }
}

fn read(path: &Path) -> Result<Vec<Stored>, Refusal> {
    let unreadable = |error: std::io::Error| {
        Refusal::failed(tr!("The routines cannot be read: {error}", error = error))
    };
    match std::fs::read_to_string(path) {
        Ok(text) if text.trim().is_empty() => Ok(Vec::new()),
        Ok(text) => serde_json::from_str(&text).map_err(|error| {
            Refusal::failed(tr!("The routines cannot be read: {error}", error = error))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(unreadable(error)),
    }
}
