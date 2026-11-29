use std::io;

use bande_dav::{Keeper, Kept, Lock};

use crate::store::{AccountKind, Library, data_dir};
use crate::sync::{apply, list_sent, take_lists};
use crate::worker::{Job, Reply, SignedIn, Worker};

/// The lists of this process.
pub static KEEPER: Keeper<Service> = Keeper::new();

/// The lists and what syncs them, whoever of this process has them.
pub struct Service {
    pub library: Library,
    pub lock: Lock,
    pub worker: Option<Worker>,
    pub syncing: bool,
    pub again: bool,
}

/// The thread that talks to the servers, answering whoever has the lists.
pub fn start_worker() -> io::Result<Worker> {
    Worker::start(|reply| KEEPER.deliver(reply))
}

/// The lists of `library` that are on a server, with their accounts, for a sync; only those with
/// changes to send when `pending`.
pub fn to_sync(library: &Library, pending: bool) -> Job {
    let signed = |id: &str| {
        let account = library.account(id)?;
        let AccountKind::CalDav { user, home, .. } = &account.kind else {
            return None;
        };
        let at = SignedIn {
            account: account.id.clone(),
            user: user.clone(),
        };
        Some((at, home.clone()))
    };
    let homes = match pending {
        true => Vec::new(),
        false => library
            .accounts
            .iter()
            .filter_map(|account| signed(&account.id))
            .collect(),
    };
    let lists = library
        .lists
        .iter()
        .filter(|list| {
            list.info.url.is_some() && !list.info.gone && (!pending || list.has_pending())
        })
        .filter_map(|list| Some((signed(&list.info.account)?.0, list.for_sync())))
        .collect();
    Job::Sync { homes, lists }
}

impl Service {
    /// Sends the changes the servers do not have yet, when no program syncs.
    pub fn push(&mut self) {
        if self.syncing {
            self.again = true;
            return;
        }
        let job = to_sync(&self.library, true);
        if matches!(&job, Job::Sync { lists, .. } if lists.is_empty()) {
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
            worker.send(job);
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
            again: false,
        })
    }

    fn answered(&mut self, reply: Reply) {
        match reply {
            Reply::Synced { synced, .. } => {
                if let Some((name, status)) = synced.refused.first() {
                    tracing::warn!("the server did not accept {name} ({status})");
                }
                let applied = apply(&mut self.library, synced);
                self.again |= !applied.conflicts.is_empty();
            }
            Reply::Lists { account, lists } => {
                self.again |= take_lists(&mut self.library, &account, &lists);
            }
            Reply::ListSent {
                list,
                unsent,
                name,
                colour,
            } => list_sent(&mut self.library, &list, unsent, &name, &colour),
            Reply::Failed { account, error } => tracing::warn!("cannot sync {account}: {error}"),
            Reply::Finished => {
                self.syncing = false;
                if std::mem::take(&mut self.again) {
                    self.push();
                }
            }
            _ => {}
        }
    }
}
