use std::path::{Path, PathBuf};

use bande_intents::Refusal;
use bande_keyring::Keyring;
use bande_l10n::tr;

use crate::error::Error;
use crate::imap::Session;
use crate::net::Network;
use crate::store::{Account, AccountId, Mailbox, Store};
use crate::sync::{fetch_body, flush, sync_mailbox};

fn offline(account: &Account, error: &Error) -> Refusal {
    Refusal::unavailable(tr!(
        "{email} cannot be reached: {error}",
        email = account.email.clone(),
        error = error.to_string()
    ))
}

/// The password of an account, from the keyring.
pub(super) fn password(account: &Account) -> Result<String, Refusal> {
    let key = crate::keyring_key(&account.email, &account.imap.host);
    let password = Keyring::open(crate::KEYRING)
        .and_then(|keyring| keyring.password(&key))
        .map_err(|error| {
            Refusal::unavailable(tr!(
                "The password of {email} cannot be read: {error}",
                email = account.email.clone(),
                error = error.to_string()
            ))
        })?;
    password.ok_or_else(|| {
        Refusal::unavailable(tr!(
            "No password is saved for {email}",
            email = account.email.clone()
        ))
    })
}

/// Signs in to the account's own IMAP server.
pub(super) fn session(account: &Account) -> Result<Session, Refusal> {
    let password = password(account)?;
    let mut session = Session::connect(&account.imap, &Network::default())
        .map_err(|error| offline(account, &error))?;
    session
        .login(&account.user, &password)
        .map_err(|error| offline(account, &error))?;
    Ok(session)
}

/// Fetches the body of one message from its server into the store.
pub(super) fn fetch(
    account: &Account,
    store_path: &Path,
    mailbox: &Mailbox,
    uid: u32,
) -> Result<(), Refusal> {
    let store = Store::open(store_path).map_err(super::store::failed)?;
    let mut session = session(account)?;
    let fetched = fetch_body(&mut session, &store, mailbox, uid);
    session.logout();
    fetched.map_err(|error| offline(account, &error))?;
    Ok(())
}

fn push_one(store_path: &Path, account: AccountId) -> Result<(), Refusal> {
    let mut store = Store::open(store_path).map_err(super::store::failed)?;
    let Some(account) = store.account(account).map_err(super::store::failed)? else {
        return Ok(());
    };
    let mut session = session(&account)?;
    let pushed = flush(&mut session, &store, account.id).and_then(|flushed| {
        let targets = flushed.map(|flushed| flushed.targets).unwrap_or_default();
        for mailbox in store.mailboxes(account.id)? {
            if targets.contains(&mailbox.path) {
                sync_mailbox(&mut session, &mut store, &mailbox)?;
            }
        }
        Ok(())
    });
    session.logout();
    pushed.map_err(|error| offline(&account, &error))
}

/// Sends the changes of `accounts` to their servers, in the background, while no window does.
pub(super) fn push(store_path: PathBuf, accounts: Vec<AccountId>) {
    let spawned = std::thread::Builder::new()
        .name("mail-push".to_owned())
        .spawn(move || {
            for account in accounts {
                if let Err(refusal) = push_one(&store_path, account) {
                    tracing::warn!("the change waits for the server: {refusal}");
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!("the change waits for the server: {error}");
    }
}
