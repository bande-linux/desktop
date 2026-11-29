use std::collections::HashMap;

use bande_intents::{Find as Finds, Found, IN_SET, Limits, Reason, Ref, Refusal, Text};

use super::DOMAIN;

use super::declared::{Draft, Find, FindDraft, FindMailbox, FindThread, Mailbox, Message, Thread};
use super::store::{Post, shown_name};
use crate::drafts::Shelf;
use crate::store::Query;

fn text(text: Option<Text<256>>) -> String {
    text.map(|text| text.0).unwrap_or_default()
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_lowercase).collect()
}

fn has_words(text: &str, words: &[String]) -> bool {
    let text = text.to_lowercase();
    words.iter().all(|word| text.contains(word.as_str()))
}

impl Finds<Post> for Find {
    type Thing = Message;

    fn find(self, post: &Post, limits: &Limits) -> Result<Found<Message>, Refusal> {
        let mailbox = match &self.mailbox {
            Some(mailbox) => Some(post.mailbox(mailbox, limits)?.id),
            None => None,
        };
        let only = match self.current {
            true => match post.selected()? {
                Some(selected) => Some(selected),
                None => return Ok(Found::new(Vec::new())),
            },
            false => None,
        };
        let query = Query {
            only,
            text: text(self.text),
            from: text(self.from),
            to: text(self.to),
            mailbox,
            after: self.after.map(|after| after.timestamp().as_second()),
            before: self.before.map(|before| before.timestamp().as_second()),
            unread: self.unread,
            flagged: self.flagged,
            answered: self.answered,
            with_attachments: self.with_attachments,
            larger_than: self.larger_than,
        };
        let matched_foreign = [&query.text, &query.from, &query.to]
            .iter()
            .any(|text| !text.trim().is_empty());
        let limit = match limits.within(DOMAIN) {
            None => IN_SET + 1,
            Some(_) => usize::MAX,
        };
        let found = post.read(|store| store.query(&query, limit))?;
        let mut reached = Vec::new();
        let mut covered = HashMap::new();
        for summary in found {
            if reached.len() > IN_SET {
                break;
            }
            let covers = match covered.get(&summary.mailbox) {
                Some(covers) => *covers,
                None => {
                    let covers = match post.read(|store| store.mailbox(summary.mailbox))? {
                        Some(mailbox) => post.covers_mailbox(&mailbox, limits)?,
                        None => false,
                    };
                    covered.insert(summary.mailbox, covers);
                    covers
                }
            };
            if covers {
                reached.push(summary.id);
            }
        }
        let references = post
            .read(|store| store.message_tokens(&reached))?
            .into_iter()
            .flatten()
            .map(|token| Ref::new(&token))
            .collect();
        Ok(Found {
            references,
            matched_foreign,
        })
    }
}

impl Finds<Post> for FindThread {
    type Thing = Thread;

    fn find(self, post: &Post, limits: &Limits) -> Result<Found<Thread>, Refusal> {
        if let Some(message) = &self.message {
            let (summary, _) = post.message(message, limits)?;
            let references = match &summary.thread {
                Some(thread) => {
                    let token = post.read(|store| store.thread_token(summary.account, thread))?;
                    vec![Ref::new(&token)]
                }
                None => Vec::new(),
            };
            return Ok(Found::new(references));
        }
        let text = text(self.text);
        let threads = post.read(|store| store.threads(&text, IN_SET + 1))?;
        let mut references = Vec::new();
        for (account, thread) in threads {
            let token = post.read(|store| store.thread_token(account, &thread))?;
            let reference = Ref::<Thread>::new(&token);
            match post.thread(&reference, limits) {
                Ok(_) => references.push(reference),
                Err(refusal) if refusal.reason == Reason::NotFound => {}
                Err(refusal) => return Err(refusal),
            }
        }
        Ok(Found {
            references,
            matched_foreign: !text.trim().is_empty(),
        })
    }
}

impl Finds<Post> for FindMailbox {
    type Thing = Mailbox;

    fn find(self, post: &Post, limits: &Limits) -> Result<Found<Mailbox>, Refusal> {
        let words = words(&text(self.text));
        let mut references = Vec::new();
        for account in post.accounts()? {
            for mailbox in post.read(|store| store.mailboxes(account.id))? {
                if mailbox.selectable
                    && has_words(&shown_name(&mailbox), &words)
                    && post.covers_mailbox(&mailbox, limits)?
                {
                    references.push(post.mailbox_ref(mailbox.id)?);
                }
            }
        }
        Ok(Found::new(references))
    }
}

impl Finds<Post> for FindDraft {
    type Thing = Draft;

    fn find(self, post: &Post, limits: &Limits) -> Result<Found<Draft>, Refusal> {
        let (words, to) = (words(&text(self.text)), words(&text(self.to)));
        let shelves = match self.scheduled {
            None => vec![Shelf::Drafts, Shelf::Outbox],
            Some(true) => vec![Shelf::Outbox],
            Some(false) => vec![Shelf::Drafts],
        };
        let mut references = Vec::new();
        for shelf in shelves {
            for kept in post.drafts.list(shelf).map_err(super::store::failed)? {
                let draft = &kept.outgoing.draft;
                let recipients = draft
                    .to
                    .iter()
                    .chain(&draft.cc)
                    .chain(&draft.bcc)
                    .map(|person| person.full())
                    .collect::<Vec<_>>()
                    .join(" ");
                let text = format!("{}\n{}", draft.subject, draft.body);
                if has_words(&text, &words)
                    && has_words(&recipients, &to)
                    && post.covers_draft(&kept.outgoing, limits)?
                {
                    references.push(Ref::new(&kept.token));
                }
            }
        }
        Ok(Found {
            references,
            matched_foreign: !(words.is_empty() && to.is_empty()),
        })
    }
}
