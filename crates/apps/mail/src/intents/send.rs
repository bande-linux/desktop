use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use bande_intents::{Done, Effect, Job, Limits, Perform, Plan, Ref, Refusal, Row, RowKind, Undo};
use bande_l10n::tr;

use super::declared::{CancelSend, Draft, Send};
use super::store::{Post, being_sent, changed_since, failed, no_draft};
use crate::compose::{Outgoing, build};
use crate::drafts::Shelf;
use crate::imap::{Flag, Role};
use crate::smtp;
use crate::store::{Account, Store};
use crate::worker::{file_in, message_id, secured};

/// How long a draft is held before it is sent, while it can still be taken back.
pub const DELAY: jiff::SignedDuration = jiff::SignedDuration::from_secs(10);
const LOOKED_AT_EVERY: Duration = Duration::from_millis(100);

static OUTBOX: Mutex<()> = Mutex::new(());

pub(super) fn outbox() -> MutexGuard<'static, ()> {
    OUTBOX.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Sending {
    draft: Ref<Draft>,
    kept: Vec<u8>,
    outgoing: Outgoing,
    account: Account,
}

fn no_account() -> Refusal {
    Refusal::unavailable(tr!("No account of Mail sends from this address"))
}

fn rows(outgoing: &Outgoing, account: &Account) -> Vec<Row> {
    let draft = &outgoing.draft;
    let mut rows = vec![Row::new(
        RowKind::Address,
        tr!("From"),
        account.email.clone(),
    )];
    for (label, people) in [
        (tr!("To"), &draft.to),
        (tr!("Cc"), &draft.cc),
        (tr!("Bcc"), &draft.bcc),
    ] {
        rows.extend(
            people
                .iter()
                .map(|person| Row::new(RowKind::Address, label.clone(), person.email.clone())),
        );
    }
    rows.push(Row::new(
        RowKind::Text,
        tr!("Subject"),
        draft.subject.clone(),
    ));
    rows.push(Row::new(RowKind::Text, tr!("Message"), draft.body.clone()));
    rows.extend(draft.attachments.iter().map(|attachment| {
        Row::new(
            RowKind::Text,
            tr!("Attachment"),
            tr!(
                "{name}, {size}",
                name = attachment.name.clone(),
                size =
                    bande_fs::format_size(u64::try_from(attachment.data.len()).unwrap_or(u64::MAX))
            ),
        )
    }));
    rows
}

impl Perform<Post> for Send {
    type Prepared = Sending;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Sending>, Refusal> {
        if self.at.is_some() {
            return Err(Refusal::unavailable(tr!(
                "Mail cannot send at a later time yet"
            )));
        }
        let (shelf, outgoing) = post.draft(&self.draft, &[Shelf::Drafts, Shelf::Outbox], limits)?;
        if shelf == Shelf::Outbox {
            return Err(being_sent());
        }
        post.not_open(self.draft.token())?;
        let account = post.sender(&outgoing)?.ok_or_else(no_account)?;
        if outgoing.draft.recipients().is_empty() {
            return Err(Refusal::invalid(
                "draft",
                vec![tr!("a draft with a recipient")],
            ));
        }
        let kept = post
            .drafts
            .bytes(self.draft.token(), Shelf::Drafts)
            .map_err(failed)?
            .ok_or_else(no_draft)?;
        let to = outgoing
            .draft
            .to
            .iter()
            .chain(&outgoing.draft.cc)
            .chain(&outgoing.draft.bcc)
            .map(|person| person.email.clone())
            .collect::<Vec<_>>()
            .join(", ");
        let summary = match outgoing.draft.subject.trim() {
            "" => tr!("Send a message to {to}", to = to),
            subject => tr!(
                "Send “{subject}” to {to}",
                subject = subject.to_owned(),
                to = to
            ),
        };
        Ok(Plan {
            effects: vec![Effect::Send],
            summary,
            rows: rows(&outgoing, &account),
            references: vec![self.draft.to_string()],
            prepared: Sending {
                draft: self.draft,
                kept,
                outgoing,
                account,
            },
        })
    }

    fn perform(sending: Sending, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        let token = sending.draft.token().to_owned();
        {
            let _outbox = outbox();
            let now = post.drafts.bytes(&token, Shelf::Drafts).map_err(failed)?;
            if now.as_deref() != Some(sending.kept.as_slice()) {
                return Err(changed_since());
            }
            post.not_open(&token)?;
            job.keep(Undo::by(CancelSend {
                draft: sending.draft.clone(),
            })?)?;
            if !post
                .drafts
                .shelve(&token, Shelf::Drafts, Shelf::Outbox)
                .map_err(failed)?
            {
                return Err(changed_since());
            }
        }
        let until = Instant::now() + Duration::try_from(DELAY).unwrap_or_default();
        while Instant::now() < until {
            std::thread::sleep(LOOKED_AT_EVERY);
            let _outbox = outbox();
            if post.drafts.shelf_of(&token) != Some(Shelf::Outbox) {
                return Err(Refusal::conflict(tr!("Sending was cancelled")));
            }
            if job.cancelled() {
                post.drafts
                    .shelve(&token, Shelf::Outbox, Shelf::Drafts)
                    .map_err(failed)?;
                return Ok(Done::new(()));
            }
        }
        let raw = {
            let _outbox = outbox();
            if post.drafts.shelf_of(&token) != Some(Shelf::Outbox) {
                return Err(Refusal::conflict(tr!("Sending was cancelled")));
            }
            let raw = match built(post, &sending) {
                Ok(raw) => raw,
                Err(refusal) => return Err(back(post, &token, refusal)),
            };
            let marked = message_id(&raw)
                .ok_or_else(|| Refusal::failed(tr!("The message has no Message-ID")))
                .and_then(|id| post.drafts.mark_sending(&token, &id).map_err(failed));
            if let Err(refusal) = marked {
                return Err(back(post, &token, refusal));
            }
            raw
        };
        let draft = &sending.outgoing.draft;
        let password = super::server::password(&sending.account)
            .map_err(|refusal| back(post, &token, refusal))?;
        smtp::send(
            &sending.account.smtp,
            &crate::net::Network::default(),
            Some((&sending.account.user, &password)),
            &smtp::Envelope {
                from: &sending.account.email,
                recipients: &draft.recipients(),
                message: &raw,
            },
        )
        .map_err(|error| {
            back(
                post,
                &token,
                Refusal::failed(tr!(
                    "The message was not sent: {error}",
                    error = error.to_string()
                )),
            )
        })?;
        if let Err(error) = post.drafts.sent(&token) {
            tracing::warn!("sent, but cannot forget the held message: {error}");
        }
        file(post, &sending, &raw);
        Ok(Done::new(()))
    }
}

fn built(post: &Post, sending: &Sending) -> Result<Vec<u8>, Refusal> {
    let draft = &sending.outgoing.draft;
    match draft.sign || draft.encrypt {
        true => post
            .read(|store| secured(store, sending.account.id, draft))
            .map_err(|refusal| {
                Refusal::failed(tr!(
                    "The message cannot be signed or encrypted: {error}",
                    error = refusal.to_string()
                ))
            }),
        false => Ok(build(draft, &jiff::Zoned::now())),
    }
}

fn back(post: &Post, token: &str, refusal: Refusal) -> Refusal {
    let _outbox = outbox();
    if let Err(error) = post.drafts.shelve(token, Shelf::Outbox, Shelf::Drafts) {
        tracing::warn!("cannot put back the message that was not sent: {error}");
    }
    if let Err(error) = post.drafts.unmark(token) {
        tracing::warn!("cannot forget that the message was being sent: {error}");
    }
    refusal
}

fn file(post: &Post, sending: &Sending, raw: &[u8]) {
    let account = &sending.account;
    let filed = Store::open(&post.store_path)
        .map_err(failed)
        .and_then(|store| {
            if let Some(original) = &sending.outgoing.answering
                && store.message_id(original.id).map_err(failed)?.as_ref()
                    == Some(&original.message_id)
            {
                store
                    .set_flag(&[original.id], Flag::Answered, true)
                    .map_err(failed)?;
            }
            let sent = store
                .mailbox_with_role(account.id, Role::Sent)
                .map_err(failed)?;
            if let Some(sent) = sent {
                let mut session = super::server::session(account)?;
                let kept = file_in(&mut session, &sent, raw);
                session.logout();
                kept.map_err(failed)?;
            }
            Ok(())
        });
    if let Err(refusal) = filed {
        tracing::warn!("{}: sent, but cannot file it: {refusal}", account.email);
    }
    post.changed(vec![account.id]);
}

impl Perform<Post> for CancelSend {
    type Prepared = Ref<Draft>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Ref<Draft>>, Refusal> {
        post.draft(&self.draft, &[Shelf::Outbox], limits)?;
        if post.drafts.is_sending(self.draft.token()) {
            return Err(Refusal::conflict(tr!("The message is being sent already")));
        }
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Cancel sending a message"),
            rows: Vec::new(),
            references: vec![self.draft.to_string()],
            prepared: self.draft,
        })
    }

    fn perform(draft: Ref<Draft>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        let _outbox = outbox();
        if post.drafts.is_sending(draft.token()) {
            return Err(Refusal::conflict(tr!("The message is being sent already")));
        }
        if post.drafts.shelf_of(draft.token()) != Some(Shelf::Outbox) {
            return Err(Refusal::conflict(tr!(
                "The message is not waiting to be sent"
            )));
        }
        let undo = Undo::by(Send {
            draft: draft.clone(),
            at: None,
        })?;
        job.keep(undo.clone())?;
        post.drafts
            .shelve(draft.token(), Shelf::Outbox, Shelf::Drafts)
            .map_err(failed)?;
        Ok(Done::undone_by((), undo))
    }
}
