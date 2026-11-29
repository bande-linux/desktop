use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};

use bande_dav::offer::{self, Offer};
use bande_dav::{Client, Credentials, Discovered, Error, RemoteCalendar, Service, Synced};
use bande_dav_sheet::Lookup;
use bande_discovery::Resolver;
use bande_keyring::Passwords;

use crate::store::{TaskList, Unsent};
use crate::sync::sync_list;

const KEYRING: &str = "org.bande.Tasks";

/// A sign-in at an account's server.
#[derive(Debug, Clone)]
pub struct SignedIn {
    pub account: String,
    pub user: String,
}

#[derive(Debug)]
pub enum Job {
    /// Syncs each list, after asking each account's home which lists it has.
    Sync {
        homes: Vec<(SignedIn, String)>,
        lists: Vec<(SignedIn, TaskList)>,
    },
    Look(Lookup),
    SetPassword {
        account: String,
        user: String,
        password: String,
    },
    Forget(String),
    Offer {
        service: Service,
        offer: Offer,
        password: String,
    },
    DeleteList {
        at: SignedIn,
        name: String,
        url: String,
    },
}

#[derive(Debug)]
pub enum Reply {
    Synced {
        account: String,
        synced: Synced,
    },
    Lists {
        account: String,
        lists: Vec<RemoteCalendar>,
    },
    Failed {
        account: String,
        error: Error,
    },
    Finished,
    Found {
        setup: u64,
        server: Option<String>,
    },
    Signed {
        setup: u64,
        result: Result<Discovered, Error>,
    },
    /// The server has what was [`Unsent`] of the list, under `name` and `colour`.
    ListSent {
        list: String,
        unsent: Unsent,
        name: String,
        colour: String,
    },
    DeleteFailed {
        name: String,
        error: Error,
    },
    OfferFailed(String),
}

type Deliver = Arc<dyn Fn(Reply) + Send + Sync>;

fn client(passwords: &mut Passwords, at: &SignedIn) -> Client {
    let credentials = passwords.get(&at.account).map(|password| Credentials {
        user: at.user.clone(),
        password,
    });
    Client::tasks(credentials.as_ref())
}

fn send_list(client: &Client, list: &TaskList) -> Result<(), Error> {
    let (info, url) = (&list.info, list.info.url.as_deref().unwrap_or_default());
    match info.unsent {
        Some(Unsent::Make) => client.make_calendar(url, &info.name, &info.colour),
        Some(Unsent::Rename) => client
            .rename(url, &info.name)
            .and_then(|()| client.set_color(url, &info.colour)),
        None => Ok(()),
    }
}

fn run(job: Job, passwords: &mut Passwords, reply: &dyn Fn(Reply)) {
    match job {
        Job::Sync { homes, lists } => {
            let mut listed = HashMap::new();
            for (at, home) in homes {
                match client(passwords, &at).calendars(&home) {
                    Ok(lists) => {
                        let urls: Vec<String> =
                            lists.iter().map(|found| found.url.clone()).collect();
                        listed.insert(at.account.clone(), urls);
                        reply(Reply::Lists {
                            account: at.account,
                            lists,
                        });
                    }
                    Err(error) => reply(Reply::Failed {
                        account: at.account,
                        error,
                    }),
                }
            }
            for (at, list) in lists {
                let info = &list.info;
                let gone = info.unsent != Some(Unsent::Make)
                    && listed
                        .get(&at.account)
                        .is_some_and(|urls| !urls.iter().any(|url| info.url.as_ref() == Some(url)));
                if gone {
                    continue;
                }
                let client = client(passwords, &at);
                if let Some(unsent) = list.info.unsent {
                    match send_list(&client, &list) {
                        Ok(()) => reply(Reply::ListSent {
                            list: list.info.id.clone(),
                            unsent,
                            name: list.info.name.clone(),
                            colour: list.info.colour.clone(),
                        }),
                        Err(error) => {
                            reply(Reply::Failed {
                                account: at.account.clone(),
                                error,
                            });
                            if unsent == Unsent::Make {
                                continue;
                            }
                        }
                    }
                }
                match sync_list(&client, &list) {
                    Ok(mut synced) => {
                        let error = synced.error.take();
                        reply(Reply::Synced {
                            account: at.account.clone(),
                            synced,
                        });
                        if let Some(error) = error {
                            reply(Reply::Failed {
                                account: at.account,
                                error,
                            });
                        }
                    }
                    Err(error) => reply(Reply::Failed {
                        account: at.account,
                        error,
                    }),
                }
            }
            reply(Reply::Finished);
        }
        Job::Look(Lookup::Find { setup, address }) => reply(Reply::Found {
            setup,
            server: Client::find(Service::CalDav, &address, &Resolver::system()),
        }),
        Job::Look(Lookup::SignIn {
            setup,
            server,
            credentials,
        }) => reply(Reply::Signed {
            setup,
            result: Client::tasks(Some(&credentials)).discover_calendars(&server),
        }),
        Job::SetPassword {
            account,
            user,
            password,
        } => passwords.set(&account, &format!("Tasks: {user}"), &password),
        Job::Forget(account) => passwords.forget(&account),
        Job::Offer {
            service,
            offer,
            password,
        } => {
            if let Err(error) = offer::make(service, &offer, &password) {
                reply(Reply::OfferFailed(error));
            }
        }
        Job::DeleteList { at, name, url } => {
            if let Err(error) = client(passwords, &at).delete(&url, None) {
                reply(Reply::DeleteFailed { name, error });
            }
        }
    }
}

pub struct Worker {
    jobs: Sender<Job>,
    deliver: Deliver,
}

impl Worker {
    /// Starts the thread that talks to the servers; `deliver` gets what it answers.
    pub fn start(deliver: impl Fn(Reply) + Send + Sync + 'static) -> std::io::Result<Self> {
        let (jobs, inbox) = channel::<Job>();
        let deliver: Deliver = Arc::new(deliver);
        let replies = Arc::clone(&deliver);
        std::thread::Builder::new()
            .name("sync".to_owned())
            .spawn(move || {
                let mut passwords = Passwords::new(KEYRING);
                for job in inbox {
                    run(job, &mut passwords, &*replies);
                }
            })?;
        Ok(Self { jobs, deliver })
    }

    /// Runs `job`: a lookup of the account sheet on a thread of its own, so a long sync never
    /// holds it up; everything else in order on the sync thread.
    pub fn send(&self, job: Job) {
        if matches!(job, Job::Look(_)) {
            let deliver = Arc::clone(&self.deliver);
            let spawned = std::thread::Builder::new()
                .name("account-setup".to_owned())
                .spawn(move || run(job, &mut Passwords::new(KEYRING), &*deliver));
            if let Err(error) = spawned {
                tracing::warn!("cannot look up the account: {error}");
            }
            return;
        }
        if self.jobs.send(job).is_err() {
            tracing::warn!("the sync thread stopped");
        }
    }
}
