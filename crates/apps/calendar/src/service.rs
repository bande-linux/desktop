use std::io;

use bande_dav::{Keeper, Kept, Lock};

use crate::store::{AccountKind, Library, data_dir};
use crate::sync::apply;
use crate::worker::{Job, Reply, Worker};

/// The calendars of this process.
pub static KEEPER: Keeper<Service> = Keeper::new();

/// The calendars and what syncs them, whoever of this process has them.
pub struct Service {
    pub library: Library,
    pub lock: Lock,
    pub worker: Option<Worker>,
    pub syncing: bool,
    pub sync_again: bool,
}

/// The thread that talks to the servers, answering whoever has the calendars.
pub fn start_worker() -> io::Result<Worker> {
    Worker::start(|reply| KEEPER.deliver(reply))
}

impl Service {
    /// Sends the changes the servers do not have yet, when no program syncs.
    pub fn push(&mut self) {
        if self.syncing {
            self.sync_again = true;
            return;
        }
        let library = &self.library;
        let calendars: Vec<_> = library
            .calendars
            .iter()
            .filter(|calendar| calendar.has_pending())
            .filter_map(|calendar| {
                let account = library.account(&calendar.info.account)?;
                matches!(account.kind, AccountKind::CalDav { .. }).then(|| {
                    (
                        account.kind.clone(),
                        account.id.clone(),
                        calendar.for_sync(),
                    )
                })
            })
            .collect();
        if calendars.is_empty() {
            return;
        }
        if self.worker.is_none() {
            match start_worker() {
                Ok(worker) => self.worker = Some(worker),
                Err(error) => tracing::warn!("cannot sync: {error}"),
            }
        }
        if let Some(worker) = &self.worker {
            self.syncing = true;
            worker.send(Job::Sync(calendars));
        }
    }
}

impl Kept for Service {
    type Reply = Reply;

    fn open() -> io::Result<Self> {
        let folder = data_dir();
        let lock = Lock::take(&folder)?;
        Ok(Self {
            library: Library::load(folder),
            lock,
            worker: None,
            syncing: false,
            sync_again: false,
        })
    }

    fn answered(&mut self, reply: Reply) {
        match reply {
            Reply::Synced(outcome) => {
                if let Some((title, status)) = outcome.refused.first() {
                    tracing::warn!("the server did not accept “{title}” ({status})");
                }
                let applied = apply(&mut self.library, outcome, false);
                self.sync_again |= !applied.conflicts.is_empty();
            }
            Reply::Finished => {
                self.syncing = false;
                if std::mem::take(&mut self.sync_again) {
                    self.push();
                }
            }
            Reply::Failed { calendar, error } => tracing::warn!("cannot sync {calendar}: {error}"),
            Reply::SignInFailed { account } => tracing::warn!("cannot sign in to {account}"),
            _ => {}
        }
    }
}
