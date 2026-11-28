use std::io;

use bande_address_book::store::{AccountKind, Library, data_dir};
use bande_address_book::sync::apply;
use bande_dav::{Keeper, Kept, Lock};

use crate::worker::{Job, Reply, Worker};

/// The address books of this process.
pub static KEEPER: Keeper<Service> = Keeper::new();

/// The address books and what syncs them, whoever of this process has them.
pub struct Service {
    pub library: Library,
    pub lock: Lock,
    pub worker: Option<Worker>,
    pub syncing: bool,
    pub again: bool,
}

/// The thread that talks to the servers, answering whoever has the address books.
pub fn start_worker() -> io::Result<Worker> {
    Worker::start(|reply| KEEPER.deliver(reply))
}

impl Service {
    /// Sends the changes the servers do not have yet, when no program syncs.
    pub fn push(&mut self) {
        crate::offer::offer_to_search(&self.library);
        if self.syncing {
            self.again = true;
            return;
        }
        let library = &self.library;
        let books: Vec<_> = library
            .books
            .iter()
            .filter(|book| book.cards.iter().any(|stored| stored.pending.is_some()))
            .filter_map(|book| {
                let account = library.account(&book.info.account)?;
                let AccountKind::CardDav { user, .. } = &account.kind else {
                    return None;
                };
                Some((account.id.clone(), user.clone(), book.for_sync()))
            })
            .collect();
        if books.is_empty() {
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
            worker.send(Job::Sync(books));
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
            Reply::Synced { outcome, .. } => {
                if let Some((name, status)) = outcome.refused.first() {
                    tracing::warn!("the server did not accept {name} ({status})");
                }
                let applied = apply(&mut self.library, outcome);
                self.again |= !applied.conflicts.is_empty();
            }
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
