use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};

use bande_app_settings::{Stored as Settings, settings_folder};
use bande_datetime::DateFormats;
use bande_intents::{
    Access, Client, Describe, Dict, Done, Effect, Job, Limits, List, Manifests, Perform, Plan, Ref,
    Refs, Refusal, Row, RowKind, Text, Undo, Unit, Wanted, Written, give,
};
use bande_l10n::{tr, trn};
use jiff::tz::TimeZone;

use super::declared::{
    Archive, Colour, CreateDraft, CreateFiles, CreateForward, CreateReply, Draft, File, MarkBack,
    Message, Move, MoveBack, Open, OpenDraft, PutBackDraft, Restore, RestoreDraft, Trash,
    TrashDraft, Update, UpdateDraft,
};
use super::store::{COLOURS, Post, being_sent, changed_since, earlier, failed, people, plain};
use super::{SHOW_DRAFT, SHOW_MESSAGE};
use crate::compose::{
    MAX_ATTACHMENT, Original, Outgoing, attribution, forward, forward_heading, reply, signed,
};
use crate::drafts::{Drafts, Shelf};
use crate::imap::{Flag, Role};
use crate::message::{Address as Person, Attachment as Attached, Content};
use crate::settings::MailSettings;
use crate::store::{Account, AccountId, Mailbox as Stored, MessageId};

const BODY: [&str; 1] = ["body"];

fn settings() -> MailSettings {
    settings_folder()
        .as_deref()
        .map(MailSettings::load)
        .unwrap_or_default()
}

fn no_account() -> Refusal {
    Refusal::unavailable(tr!("Mail has no account to write from. Add one in Mail."))
}

fn sending_account(post: &Post, limits: &Limits) -> Result<Account, Refusal> {
    let mut accounts = post.accounts()?;
    if accounts.is_empty() {
        return Err(no_account());
    }
    let chosen = settings().send_from;
    accounts.sort_by_key(|account| !account.email.eq_ignore_ascii_case(chosen.trim()));
    for account in accounts {
        if post.covers_account(account.id, limits)? {
            return Ok(account);
        }
    }
    Err(Refusal::not_found(tr!("There is no account to write from")))
}

fn reachable(post: &Post, account: &Account, limits: &Limits) -> Result<(), Refusal> {
    match post.covers_account(account.id, limits)? {
        true => Ok(()),
        false => Err(Refusal::not_found(tr!("There is no account to write from"))),
    }
}

fn signs(post: &Post, account: AccountId) -> Result<bool, Refusal> {
    Ok(post.read(|store| store.identity(account))?.sign)
}

fn attached(post: &Post, limits: &Limits, files: &[Ref<File>]) -> Result<Vec<Attached>, Refusal> {
    if files.is_empty() {
        return Ok(Vec::new());
    }
    let client = Client::passing(&post.connection, limits)?;
    let references: Vec<String> = files.iter().map(|file| file.as_str().to_owned()).collect();
    let (opened, _) = client.open_files(&Manifests::installed(), &references, Access::Read)?;
    let mut attachments = Vec::new();
    for file in opened {
        let mut data = Vec::new();
        std::fs::File::from(file.file)
            .take(MAX_ATTACHMENT + 1)
            .read_to_end(&mut data)
            .map_err(failed)?;
        if u64::try_from(data.len()).unwrap_or(u64::MAX) > MAX_ATTACHMENT {
            return Err(Refusal::invalid(
                "attachments",
                vec![tr!(
                    "files of at most {size}",
                    size = bande_fs::format_size(MAX_ATTACHMENT)
                )],
            ));
        }
        attachments.push(Attached {
            name: file.name,
            mime: file.media_type,
            data,
        });
    }
    Ok(attachments)
}

fn draft_rows(outgoing: &Outgoing) -> Vec<Row> {
    let draft = &outgoing.draft;
    let mut rows: Vec<Row> = draft
        .to
        .iter()
        .chain(&draft.cc)
        .chain(&draft.bcc)
        .map(|person| Row::new(RowKind::Address, tr!("To"), person.email.clone()))
        .collect();
    rows.push(Row::new(
        RowKind::Text,
        tr!("Subject"),
        draft.subject.clone(),
    ));
    rows.extend(
        draft
            .attachments
            .iter()
            .map(|attachment| Row::new(RowKind::Text, tr!("Attachment"), attachment.name.clone())),
    );
    rows
}

fn draft_summary(outgoing: &Outgoing) -> String {
    match outgoing.draft.subject.trim() {
        "" => tr!("New message"),
        subject => tr!("New message “{subject}”", subject = subject.to_owned()),
    }
}

/// A new draft, frozen in Prepare and kept in Perform.
pub struct Making {
    outgoing: Outgoing,
    limits: Limits,
}

fn plan(outgoing: Outgoing, limits: &Limits) -> Plan<Making> {
    Plan {
        effects: vec![Effect::Change],
        summary: draft_summary(&outgoing),
        rows: draft_rows(&outgoing),
        references: Vec::new(),
        prepared: Making {
            outgoing,
            limits: limits.clone(),
        },
    }
}

fn keep(making: Making, post: &Post, job: &Job) -> Result<Done<Draft>, Refusal> {
    let token = Drafts::new_token();
    let draft = Ref::<Draft>::new(&token);
    let undo = Undo::by(TrashDraft {
        draft: draft.clone(),
    })?
    .touching(&draft, &BODY);
    job.keep(undo.clone())?;
    let outgoing = Outgoing {
        by_agent: job.agent().map(str::to_owned),
        ..making.outgoing
    };
    post.drafts.write(&token, &outgoing).map_err(failed)?;
    Ok(Done::undone_by(
        post.describe(&draft, &Wanted::default(), &making.limits)?,
        undo,
    ))
}

fn with_body(body: Option<&bande_intents::RichText>, rest: &str, signature: &str) -> String {
    let written = body.map(plain).unwrap_or_default();
    format!("{}{}", written.trim_end(), signed(rest, signature))
}

impl Perform<Post> for CreateDraft {
    type Prepared = Making;
    type Output = Draft;

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Making>, Refusal> {
        let account = sending_account(post, limits)?;
        let mut draft = crate::compose::Draft {
            from: Person::from(&account),
            to: people(&self.to.0),
            cc: people(&self.cc.0),
            bcc: people(&self.bcc.0),
            subject: self.subject.map(|subject| subject.0).unwrap_or_default(),
            body: with_body(self.body.as_ref(), "", &account.signature),
            attachments: attached(post, limits, &self.attachments.0)?,
            sign: self.sign || signs(post, account.id)?,
            encrypt: self.encrypt,
            ..crate::compose::Draft::default()
        };
        draft.subject = draft.subject.replace(char::is_control, " ");
        let outgoing = Outgoing {
            draft,
            ..Outgoing::default()
        };
        Ok(plan(outgoing, limits))
    }

    fn perform(making: Making, post: &Post, job: &Job) -> Result<Done<Draft>, Refusal> {
        keep(making, post, job)
    }
}

fn original(
    post: &Post,
    message: &Ref<Message>,
    limits: &Limits,
) -> Result<(Content, Original, Account), Refusal> {
    let (summary, mailbox) = post.message(message, limits)?;
    let account = post
        .accounts()?
        .into_iter()
        .find(|account| account.id == mailbox.account)
        .ok_or_else(super::store::no_message)?;
    reachable(post, &account, limits)?;
    let content = Content::parse(&post.raw(&summary, &mailbox)?);
    let original = Original {
        id: summary.id,
        message_id: content.envelope.message_id.clone().unwrap_or_default(),
    };
    Ok((content, original, account))
}

impl Perform<Post> for CreateReply {
    type Prepared = Making;
    type Output = Draft;

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Making>, Refusal> {
        let (content, answering, account) = original(post, &self.message, limits)?;
        let quote = settings().quote.then(|| {
            attribution(
                &content.envelope,
                &TimeZone::system(),
                &DateFormats::from_env(),
            )
        });
        let mut draft = reply(
            &content,
            &Person::from(&account),
            self.to_all,
            quote.as_deref(),
        );
        draft.body = with_body(self.body.as_ref(), &draft.body, &account.signature);
        draft.cc.extend(people(&self.cc.0));
        draft.bcc.extend(people(&self.bcc.0));
        draft.attachments = attached(post, limits, &self.attachments.0)?;
        draft.sign = self.sign || signs(post, account.id)?;
        draft.encrypt |= self.encrypt;
        let outgoing = Outgoing {
            draft,
            answering: Some(answering),
            ..Outgoing::default()
        };
        Ok(plan(outgoing, limits))
    }

    fn perform(making: Making, post: &Post, job: &Job) -> Result<Done<Draft>, Refusal> {
        keep(making, post, job)
    }
}

impl Perform<Post> for CreateForward {
    type Prepared = Making;
    type Output = Draft;

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Making>, Refusal> {
        let (content, _, account) = original(post, &self.message, limits)?;
        let heading = forward_heading(
            &content.envelope,
            &TimeZone::system(),
            &DateFormats::from_env(),
        );
        let mut draft = forward(&content, &Person::from(&account), &heading);
        draft.body = with_body(self.body.as_ref(), &draft.body, &account.signature);
        draft.to = people(&self.to.0);
        draft.cc = people(&self.cc.0);
        draft.bcc = people(&self.bcc.0);
        draft
            .attachments
            .extend(attached(post, limits, &self.attachments.0)?);
        draft.sign = self.sign || signs(post, account.id)?;
        draft.encrypt |= self.encrypt;
        let outgoing = Outgoing {
            draft,
            ..Outgoing::default()
        };
        Ok(plan(outgoing, limits))
    }

    fn perform(making: Making, post: &Post, job: &Job) -> Result<Done<Draft>, Refusal> {
        keep(making, post, job)
    }
}

/// A draft to change: what it was in Prepare, and what it becomes.
pub struct Changing {
    draft: Ref<Draft>,
    kept: Vec<u8>,
    outgoing: Outgoing,
    limits: Limits,
}

fn changeable(
    post: &Post,
    draft: &Ref<Draft>,
    limits: &Limits,
) -> Result<(Outgoing, Vec<u8>), Refusal> {
    let (shelf, outgoing) = post.draft(draft, &[Shelf::Drafts, Shelf::Outbox], limits)?;
    if shelf == Shelf::Outbox {
        return Err(being_sent());
    }
    post.not_open(draft.token())?;
    let kept = post
        .drafts
        .bytes(draft.token(), Shelf::Drafts)
        .map_err(failed)?
        .ok_or_else(super::store::no_draft)?;
    Ok((outgoing, kept))
}

fn still(post: &Post, changing: &Changing) -> Result<(), Refusal> {
    let now = post
        .drafts
        .bytes(changing.draft.token(), Shelf::Drafts)
        .map_err(failed)?;
    if now.as_deref() != Some(changing.kept.as_slice()) {
        return Err(changed_since());
    }
    post.not_open(changing.draft.token())
}

impl Perform<Post> for UpdateDraft {
    type Prepared = Changing;
    type Output = Draft;

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Changing>, Refusal> {
        let (mut outgoing, kept) = changeable(post, &self.draft, limits)?;
        earlier(kept.clone())?;
        let draft = &mut outgoing.draft;
        let lists = [
            (self.to, &mut draft.to),
            (self.cc, &mut draft.cc),
            (self.bcc, &mut draft.bcc),
        ];
        for (given, list) in lists {
            if let Some(given) = given {
                *list = people(&given.0);
            }
        }
        if let Some(subject) = self.subject {
            draft.subject = subject.0.replace(char::is_control, " ");
        }
        if let Some(body) = &self.body {
            draft.body = plain(body);
        }
        if let Some(files) = &self.attachments {
            draft.attachments = attached(post, limits, &files.0)?;
        }
        draft.sign = self.sign.unwrap_or(draft.sign);
        draft.encrypt = self.encrypt.unwrap_or(draft.encrypt);
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Change a draft"),
            rows: draft_rows(&outgoing),
            references: vec![self.draft.to_string()],
            prepared: Changing {
                draft: self.draft,
                kept,
                outgoing,
                limits: limits.clone(),
            },
        })
    }

    fn perform(changing: Changing, post: &Post, job: &Job) -> Result<Done<Draft>, Refusal> {
        still(post, &changing)?;
        let undo = Undo::by(PutBackDraft {
            draft: changing.draft.clone(),
            earlier: earlier(changing.kept.clone())?,
        })?
        .touching(&changing.draft, &BODY);
        job.keep(undo.clone())?;
        let outgoing = Outgoing {
            by_agent: job
                .agent()
                .map(str::to_owned)
                .or(changing.outgoing.by_agent.clone()),
            ..changing.outgoing.clone()
        };
        post.drafts
            .write(changing.draft.token(), &outgoing)
            .map_err(failed)?;
        Ok(Done::undone_by(
            post.describe(&changing.draft, &Wanted::default(), &changing.limits)?,
            undo,
        ))
    }
}

impl Perform<Post> for PutBackDraft {
    type Prepared = (Ref<Draft>, Text<{ super::declared::EARLIER }>);
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Self::Prepared>, Refusal> {
        changeable(post, &self.draft, limits)?;
        Ok(Plan {
            effects: vec![Effect::Change],
            summary: tr!("Change a draft back"),
            rows: Vec::new(),
            references: vec![self.draft.to_string()],
            prepared: (self.draft, self.earlier),
        })
    }

    fn perform(
        (draft, earlier): Self::Prepared,
        post: &Post,
        _job: &Job,
    ) -> Result<Done<()>, Refusal> {
        let _outbox = super::send::outbox();
        if post.drafts.shelf_of(draft.token()) != Some(Shelf::Drafts) {
            return Err(changed_since());
        }
        post.not_open(draft.token())?;
        bande_xdg::replace_private_file(&post.drafts.path(draft.token(), Shelf::Drafts), earlier.0)
            .map_err(failed)?;
        Ok(Done::new(()))
    }
}

fn shelve(
    post: &Post,
    draft: &Ref<Draft>,
    (from, to): (Shelf, Shelf),
    undo: Undo,
    job: &Job,
) -> Result<Done<()>, Refusal> {
    if from == Shelf::Drafts {
        post.not_open(draft.token())?;
    }
    job.keep(undo.clone())?;
    match post
        .drafts
        .shelve(draft.token(), from, to)
        .map_err(failed)?
    {
        true => Ok(Done::undone_by((), undo)),
        false => Err(changed_since()),
    }
}

fn shelf_plan(
    post: &Post,
    draft: Ref<Draft>,
    from: Shelf,
    summary: String,
    limits: &Limits,
) -> Result<Plan<Ref<Draft>>, Refusal> {
    let (shelf, _) = post.draft(
        &draft,
        &[Shelf::Drafts, Shelf::Outbox, Shelf::Trash],
        limits,
    )?;
    match shelf {
        Shelf::Outbox => return Err(being_sent()),
        shelf if shelf != from => return Err(super::store::no_draft()),
        _ => {}
    }
    if from == Shelf::Drafts {
        post.not_open(draft.token())?;
    }
    Ok(Plan {
        effects: vec![Effect::Change],
        summary,
        rows: Vec::new(),
        references: vec![draft.to_string()],
        prepared: draft,
    })
}

impl Perform<Post> for TrashDraft {
    type Prepared = Ref<Draft>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Ref<Draft>>, Refusal> {
        shelf_plan(
            post,
            self.draft,
            Shelf::Drafts,
            tr!("Delete a draft"),
            limits,
        )
    }

    fn perform(draft: Ref<Draft>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        let undo = Undo::by(RestoreDraft {
            draft: draft.clone(),
        })?;
        shelve(post, &draft, (Shelf::Drafts, Shelf::Trash), undo, job)
    }
}

impl Perform<Post> for RestoreDraft {
    type Prepared = Ref<Draft>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Ref<Draft>>, Refusal> {
        shelf_plan(
            post,
            self.draft,
            Shelf::Trash,
            tr!("Restore a draft"),
            limits,
        )
    }

    fn perform(draft: Ref<Draft>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        let undo = Undo::by(TrashDraft {
            draft: draft.clone(),
        })?
        .touching(&draft, &BODY);
        shelve(post, &draft, (Shelf::Trash, Shelf::Drafts), undo, job)
    }
}

/// A message to move, from where it was in Prepare to where it goes.
pub struct Moving {
    message: Ref<Message>,
    id: MessageId,
    from: Stored,
    to: Stored,
}

fn moving_plan(
    post: &Post,
    moving: Vec<Moving>,
    summary: String,
) -> Result<Plan<Vec<Moving>>, Refusal> {
    let mailboxes: Vec<_> = moving
        .iter()
        .flat_map(|moving| [moving.from.id, moving.to.id])
        .collect();
    let mut targets: Vec<String> = moving
        .iter()
        .map(|moving| super::store::shown_name(&moving.to))
        .collect();
    targets.sort();
    targets.dedup();
    let mut rows = vec![Row::new(
        RowKind::Count,
        tr!("Messages"),
        moving.len().to_string(),
    )];
    rows.extend(
        targets
            .into_iter()
            .map(|target| Row::new(RowKind::Text, tr!("To"), target)),
    );
    Ok(Plan {
        effects: post.effects(&mailboxes)?,
        summary,
        rows,
        references: moving
            .iter()
            .map(|moving| moving.message.to_string())
            .collect(),
        prepared: moving,
    })
}

fn moves(
    post: &Post,
    messages: &Refs<Message>,
    limits: &Limits,
    target: impl Fn(&Stored, MessageId, &Ref<Message>) -> Result<Stored, Refusal>,
) -> Result<Vec<Moving>, Refusal> {
    let mut moving = Vec::new();
    for message in &messages.0 {
        let (summary, from) = post.message(message, limits)?;
        let to = target(&from, summary.id, message)?;
        if to.account != from.account {
            return Err(Refusal::invalid(
                "mailbox",
                vec![tr!("a mailbox of the account the messages are in")],
            ));
        }
        if !post.covers_mailbox(&to, limits)? {
            return Err(super::store::no_mailbox());
        }
        moving.push(Moving {
            message: message.clone(),
            id: summary.id,
            from,
            to,
        });
    }
    Ok(moving)
}

fn with_role(post: &Post, account: AccountId, role: Role) -> Result<Stored, Refusal> {
    post.with_role(account, role)?.ok_or_else(|| {
        Refusal::conflict(match role {
            Role::Archive => tr!("The account has no Archive mailbox"),
            Role::Trash => tr!("The account has no Trash mailbox"),
            Role::Junk => tr!("The account has no Junk mailbox"),
            _ => tr!("The account has no Inbox"),
        })
    })
}

fn is_there(post: &Post, id: MessageId, mailbox: &Stored) -> Result<bool, Refusal> {
    Ok(post
        .read(|store| store.summary(id))?
        .is_some_and(|summary| summary.mailbox == mailbox.id))
}

fn move_all(
    post: &Post,
    moving: Vec<Moving>,
    job: &Job,
    undo: impl Fn(&Moving) -> Result<Undo, Refusal>,
) -> Result<Done<()>, Refusal> {
    job.expect(
        Unit::Things,
        u64::try_from(moving.len()).unwrap_or(u64::MAX),
    );
    let mut accounts = Vec::new();
    for moving in &moving {
        if job.cancelled() {
            break;
        }
        if !is_there(post, moving.id, &moving.from)? {
            job.failed(
                moving.message.as_str(),
                Refusal::conflict(tr!("The message was moved by something else")),
            );
            continue;
        }
        job.keep(undo(moving)?)?;
        accounts.extend(post.read(|store| store.move_messages(&[moving.id], &moving.to))?);
        job.advance(1);
    }
    post.changed(accounts);
    Ok(Done {
        output: (),
        undo: job.undo()?,
    })
}

fn move_back(post: &Post, moving: &Moving) -> Result<Undo, Refusal> {
    Undo::by(MoveBack {
        messages: Refs(vec![moving.message.clone()]),
        mailboxes: Refs(vec![post.mailbox_ref(moving.from.id)?]),
    })
}

impl Perform<Post> for Archive {
    type Prepared = Vec<Moving>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Moving>>, Refusal> {
        let moving = moves(post, &self.messages, limits, |from, _, _| {
            with_role(post, from.account, Role::Archive)
        })?;
        let summary = trn!(
            "Archive a message",
            "Archive {count} messages",
            count = moving.len()
        );
        moving_plan(post, moving, summary)
    }

    fn perform(moving: Vec<Moving>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        move_all(post, moving, job, |moving| move_back(post, moving))
    }
}

impl Perform<Post> for Move {
    type Prepared = Vec<Moving>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Moving>>, Refusal> {
        let target = post.mailbox(&self.mailbox, limits)?;
        if !target.selectable {
            return Err(Refusal::invalid(
                "mailbox",
                vec![tr!("a mailbox that holds messages")],
            ));
        }
        let moving = moves(post, &self.messages, limits, |_, _, _| Ok(target.clone()))?;
        let summary = trn!(
            "Move a message",
            "Move {count} messages",
            count = moving.len()
        );
        moving_plan(post, moving, summary)
    }

    fn perform(moving: Vec<Moving>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        move_all(post, moving, job, |moving| move_back(post, moving))
    }
}

impl Perform<Post> for Trash {
    type Prepared = Vec<Moving>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Moving>>, Refusal> {
        let moving = moves(post, &self.messages, limits, |from, _, _| {
            with_role(post, from.account, Role::Trash)
        })?;
        let summary = trn!(
            "Delete a message",
            "Delete {count} messages",
            count = moving.len()
        );
        moving_plan(post, moving, summary)
    }

    fn perform(moving: Vec<Moving>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        move_all(post, moving, job, |moving| move_back(post, moving))
    }
}

impl Perform<Post> for Restore {
    type Prepared = Vec<Moving>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Moving>>, Refusal> {
        let moving = moves(post, &self.messages, limits, |from, _, message| {
            if from.role != Some(Role::Trash) {
                return Err(Refusal::conflict(tr!("The message is not in the trash")));
            }
            let place = post.read(|store| store.message_place(message.token()))?;
            let earlier = match place.and_then(|place| place.earlier) {
                Some(path) => post.read(|store| store.mailbox_at(from.account, &path))?,
                None => None,
            };
            match earlier.filter(|earlier| earlier.role != Some(Role::Trash)) {
                Some(earlier) => Ok(earlier),
                None => with_role(post, from.account, Role::Inbox),
            }
        })?;
        let summary = trn!(
            "Restore a message",
            "Restore {count} messages",
            count = moving.len()
        );
        moving_plan(post, moving, summary)
    }

    fn perform(moving: Vec<Moving>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        move_all(post, moving, job, |moving| {
            Undo::by(Trash {
                messages: Refs(vec![moving.message.clone()]),
            })
        })
    }
}

impl Perform<Post> for MoveBack {
    type Prepared = Vec<Moving>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Moving>>, Refusal> {
        if self.messages.0.len() != self.mailboxes.0.len() {
            return Err(Refusal::invalid(
                "mailboxes",
                vec![tr!("one for each message")],
            ));
        }
        let mut targets = Vec::new();
        for mailbox in &self.mailboxes.0 {
            targets.push(post.mailbox(mailbox, limits)?);
        }
        let moving = moves(post, &self.messages, limits, |_, _, message| {
            let index = self
                .messages
                .0
                .iter()
                .position(|known| known == message)
                .unwrap_or_default();
            targets
                .get(index)
                .cloned()
                .ok_or_else(super::store::no_mailbox)
        })?;
        let summary = trn!(
            "Move a message back",
            "Move {count} messages back",
            count = moving.len()
        );
        moving_plan(post, moving, summary)
    }

    fn perform(moving: Vec<Moving>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        let mut accounts = Vec::new();
        for moving in &moving {
            if is_there(post, moving.id, &moving.from)? {
                accounts.extend(post.read(|store| store.move_messages(&[moving.id], &moving.to))?);
            } else {
                job.failed(
                    moving.message.as_str(),
                    Refusal::conflict(tr!("The message was moved by something else")),
                );
            }
        }
        post.changed(accounts);
        Ok(Done::new(()))
    }
}

/// The flags intents change, as the undo keeps them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flags {
    read: bool,
    flagged: bool,
    colour: u8,
}

impl Flags {
    fn text(self) -> Text<16> {
        Text(format!(
            "{} {} {}",
            u8::from(self.read),
            u8::from(self.flagged),
            self.colour
        ))
    }

    fn parse(text: &str) -> Option<Self> {
        let mut words = text.split(' ');
        let mut next = || words.next()?.parse::<u8>().ok();
        Some(Self {
            read: next()? == 1,
            flagged: next()? == 1,
            colour: next()?,
        })
    }

    fn of(summary: &crate::store::Summary) -> Self {
        Self {
            read: summary.flags.seen,
            flagged: summary.flags.flagged,
            colour: summary.flags.color,
        }
    }
}

/// A message to mark: how it was in Prepare, and how it becomes.
pub struct Marking {
    message: Ref<Message>,
    id: MessageId,
    mailbox: Stored,
    was: Flags,
    becomes: Flags,
    to: Option<Stored>,
}

fn set_flags(
    post: &Post,
    id: MessageId,
    was: Flags,
    becomes: Flags,
) -> Result<Vec<AccountId>, Refusal> {
    let mut accounts = Vec::new();
    if was.read != becomes.read {
        accounts.extend(post.read(|store| store.set_flag(&[id], Flag::Seen, becomes.read))?);
    }
    if was.flagged != becomes.flagged {
        accounts.extend(post.read(|store| store.set_flag(&[id], Flag::Flagged, becomes.flagged))?);
    }
    for (bit, flag) in Flag::COLORS.into_iter().enumerate() {
        let on = becomes.colour & (1 << bit) != 0;
        if (was.colour & (1 << bit) != 0) != on {
            accounts.extend(post.read(|store| store.set_flag(&[id], flag, on))?);
        }
    }
    Ok(accounts)
}

impl Perform<Post> for Update {
    type Prepared = Vec<Marking>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Marking>>, Refusal> {
        let mut marking = Vec::new();
        for message in &self.messages.0 {
            let (summary, mailbox) = post.message(message, limits)?;
            let was = Flags::of(&summary);
            let mut becomes = was;
            becomes.read = self.read.unwrap_or(was.read);
            becomes.flagged = self.flagged.unwrap_or(was.flagged);
            match self.colour {
                Some(Colour::None) => becomes.flagged = false,
                Some(colour) => {
                    becomes.flagged = true;
                    becomes.colour = COLOURS
                        .iter()
                        .position(|known| *known == colour)
                        .and_then(|index| u8::try_from(index).ok())
                        .unwrap_or_default();
                }
                None => {}
            }
            let in_junk = mailbox.role == Some(Role::Junk);
            let to = match self.junk {
                Some(true) if !in_junk => Some(with_role(post, mailbox.account, Role::Junk)?),
                Some(false) if in_junk => Some(with_role(post, mailbox.account, Role::Inbox)?),
                _ => None,
            };
            if let Some(to) = &to
                && !post.covers_mailbox(to, limits)?
            {
                return Err(super::store::no_mailbox());
            }
            marking.push(Marking {
                message: message.clone(),
                id: summary.id,
                mailbox,
                was,
                becomes,
                to,
            });
        }
        let mailboxes: Vec<_> = marking
            .iter()
            .flat_map(|marking| {
                std::iter::once(marking.mailbox.id).chain(marking.to.as_ref().map(|to| to.id))
            })
            .collect();
        Ok(Plan {
            effects: post.effects(&mailboxes)?,
            summary: trn!(
                "Mark a message",
                "Mark {count} messages",
                count = marking.len()
            ),
            rows: vec![Row::new(
                RowKind::Count,
                tr!("Messages"),
                marking.len().to_string(),
            )],
            references: marking
                .iter()
                .map(|marking| marking.message.to_string())
                .collect(),
            prepared: marking,
        })
    }

    fn perform(marking: Vec<Marking>, post: &Post, job: &Job) -> Result<Done<()>, Refusal> {
        job.expect(
            Unit::Things,
            u64::try_from(marking.len()).unwrap_or(u64::MAX),
        );
        let mut accounts = Vec::new();
        for marking in &marking {
            if job.cancelled() {
                break;
            }
            let now = post.read(|store| store.summary(marking.id))?;
            let unchanged = now.as_ref().is_some_and(|summary| {
                summary.mailbox == marking.mailbox.id && Flags::of(summary) == marking.was
            });
            if !unchanged {
                job.failed(
                    marking.message.as_str(),
                    Refusal::conflict(tr!("The message was changed by something else")),
                );
                continue;
            }
            job.keep(Undo::by(MarkBack {
                messages: Refs(vec![marking.message.clone()]),
                flags: List(vec![marking.was.text()]),
                mailboxes: Refs(vec![post.mailbox_ref(marking.mailbox.id)?]),
            })?)?;
            accounts.extend(set_flags(post, marking.id, marking.was, marking.becomes)?);
            if let Some(to) = &marking.to {
                accounts.extend(post.read(|store| store.move_messages(&[marking.id], to))?);
            }
            job.advance(1);
        }
        post.changed(accounts);
        Ok(Done {
            output: (),
            undo: job.undo()?,
        })
    }
}

impl Perform<Post> for MarkBack {
    type Prepared = Vec<Marking>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Vec<Marking>>, Refusal> {
        let lengths = [self.flags.0.len(), self.mailboxes.0.len()];
        if lengths
            .iter()
            .any(|length| *length != self.messages.0.len())
        {
            return Err(Refusal::invalid("flags", vec![tr!("one for each message")]));
        }
        let mut marking = Vec::new();
        for ((message, flags), mailbox) in self
            .messages
            .0
            .iter()
            .zip(&self.flags.0)
            .zip(&self.mailboxes.0)
        {
            let (summary, now) = post.message(message, limits)?;
            let becomes = Flags::parse(&flags.0)
                .ok_or_else(|| Refusal::invalid("flags", vec![tr!("read, flagged and colour")]))?;
            let earlier = post.mailbox(mailbox, limits)?;
            marking.push(Marking {
                message: message.clone(),
                id: summary.id,
                to: (earlier.id != now.id).then_some(earlier),
                mailbox: now,
                was: Flags::of(&summary),
                becomes,
            });
        }
        let mailboxes: Vec<_> = marking
            .iter()
            .flat_map(|marking| {
                std::iter::once(marking.mailbox.id).chain(marking.to.as_ref().map(|to| to.id))
            })
            .collect();
        Ok(Plan {
            effects: post.effects(&mailboxes)?,
            summary: tr!("Mark messages as they were"),
            rows: Vec::new(),
            references: marking
                .iter()
                .map(|marking| marking.message.to_string())
                .collect(),
            prepared: marking,
        })
    }

    fn perform(marking: Vec<Marking>, post: &Post, _job: &Job) -> Result<Done<()>, Refusal> {
        let mut accounts = Vec::new();
        for marking in &marking {
            accounts.extend(set_flags(post, marking.id, marking.was, marking.becomes)?);
            if let Some(to) = &marking.to {
                accounts.extend(post.read(|store| store.move_messages(&[marking.id], to))?);
            }
        }
        post.changed(accounts);
        Ok(Done::new(()))
    }
}

impl Perform<Post> for Open {
    type Prepared = Ref<Message>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Ref<Message>>, Refusal> {
        post.message(&self.message, limits)?;
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Show a message"),
            rows: Vec::new(),
            references: vec![self.message.to_string()],
            prepared: self.message,
        })
    }

    fn perform(message: Ref<Message>, post: &Post, _job: &Job) -> Result<Done<()>, Refusal> {
        post.program
            .launch(vec![format!("{SHOW_MESSAGE}{}", message.token())])?;
        Ok(Done::new(()))
    }
}

impl Perform<Post> for OpenDraft {
    type Prepared = Ref<Draft>;
    type Output = ();

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Ref<Draft>>, Refusal> {
        let (shelf, _) = post.draft(&self.draft, &[Shelf::Drafts, Shelf::Outbox], limits)?;
        if shelf == Shelf::Outbox {
            return Err(being_sent());
        }
        Ok(Plan {
            effects: vec![Effect::Show],
            summary: tr!("Show a draft"),
            rows: Vec::new(),
            references: vec![self.draft.to_string()],
            prepared: self.draft,
        })
    }

    fn perform(draft: Ref<Draft>, post: &Post, _job: &Job) -> Result<Done<()>, Refusal> {
        post.program
            .launch(vec![format!("{SHOW_DRAFT}{}", draft.token())])?;
        Ok(Done::new(()))
    }
}

/// Attachments to save, and the folder they are saved in.
pub struct Saving {
    attachments: Vec<Attached>,
    folder: OwnedFd,
    limits: Limits,
}

fn plain_name(name: &str, index: usize) -> String {
    let name = name
        .trim()
        .replace(['/', '\0'], "_")
        .replace(char::is_control, " ");
    match name.trim_start_matches('.') {
        "" => tr!("Attachment {number}", number = index + 1),
        name => name.to_owned(),
    }
}

fn write_attachments(saving: &Saving, written: &mut Vec<Written>) -> Result<(), Refusal> {
    for (index, attachment) in saving.attachments.iter().enumerate() {
        let temporary = format!(".bande-mail-{}", Drafts::new_token());
        let file = rustix::fs::openat(
            saving.folder.as_fd(),
            temporary.as_str(),
            rustix::fs::OFlags::CREATE
                | rustix::fs::OFlags::EXCL
                | rustix::fs::OFlags::WRONLY
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NOFOLLOW,
            rustix::fs::Mode::from_raw_mode(0o600),
        )
        .map_err(failed)?;
        written.push(Written {
            temporary,
            name: plain_name(&attachment.name, index),
            replaces: None,
        });
        std::fs::File::from(file)
            .write_all(&attachment.data)
            .map_err(failed)?;
    }
    Ok(())
}

impl Perform<Post> for CreateFiles {
    type Prepared = Saving;
    type Output = Vec<Ref<File>>;

    fn prepare(self, post: &Post, limits: &Limits) -> Result<Plan<Saving>, Refusal> {
        let mut attachments = Vec::new();
        for attachment in &self.attachments.0 {
            attachments.push(post.attachment(attachment, limits)?.0);
        }
        let client = Client::passing(&post.connection, limits)?;
        let (mut opened, effects) = client.open_files(
            &Manifests::installed(),
            &[self.within.as_str().to_owned()],
            Access::Folder,
        )?;
        let folder = opened
            .pop()
            .ok_or_else(|| Refusal::not_found(tr!("There is no such folder")))?;
        let effect = match effects.contains(&Effect::Send) {
            true => Effect::Send,
            false => Effect::Change,
        };
        let mut rows = vec![Row::new(
            RowKind::Thing,
            tr!("Folder"),
            self.within.to_string(),
        )];
        rows.extend(attachments.iter().enumerate().map(|(index, attachment)| {
            Row::new(
                RowKind::Text,
                tr!("Saved As"),
                plain_name(&attachment.name, index),
            )
        }));
        Ok(Plan {
            effects: vec![effect],
            summary: trn!(
                "Save an attachment",
                "Save {count} attachments",
                count = attachments.len()
            ),
            rows,
            references: vec![self.within.to_string()],
            prepared: Saving {
                attachments,
                folder: folder.file,
                limits: limits.clone(),
            },
        })
    }

    fn perform(saving: Saving, post: &Post, _job: &Job) -> Result<Done<Vec<Ref<File>>>, Refusal> {
        let mut written = Vec::new();
        let registered = write_attachments(&saving, &mut written).and_then(|()| {
            Client::passing(&post.connection, &saving.limits)?.register_files(
                &Manifests::installed(),
                saving.folder.as_fd(),
                &written,
            )
        });
        let references = match registered {
            Ok(references) => references,
            Err(refusal) => {
                for file in &written {
                    if let Err(error) = rustix::fs::unlinkat(
                        saving.folder.as_fd(),
                        file.temporary.as_str(),
                        rustix::fs::AtFlags::empty(),
                    ) {
                        tracing::warn!("cannot remove {}: {error}", file.temporary);
                    }
                }
                return Err(refusal);
            }
        };
        let files: Vec<Ref<File>> = references
            .iter()
            .map(|reference| {
                Ref::new(
                    reference
                        .split_once(':')
                        .map_or(reference.as_str(), |(_, token)| token),
                )
            })
            .collect();
        let mut arguments = Dict::new();
        give(&mut arguments, "files", Refs(files.clone()))?;
        Ok(Done::undone_by(
            files,
            Undo::elsewhere("files.trash", &arguments),
        ))
    }
}
