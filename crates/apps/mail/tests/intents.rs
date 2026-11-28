#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use bande_mail::compose::{Draft, Outgoing};
use bande_mail::drafts::{Drafts, Shelf};
use bande_mail::imap::{Fetched, Folder, Role};
use bande_mail::message::Address;
use bande_mail::store::{Account, Query, Store};
use bande_mail_core::testing::local;
use bande_test_intents::{Change, Owned, stands};
use tempfile::TempDir;

const PLANS: &[u8] = b"From: Bo Ek <bo@fjord.example>\r\nTo: ann@bande.test\r\n\
Subject: Plans\r\nMessage-ID: <plans@fjord.example>\r\nDate: Mon, 23 Nov 2026 10:00:00 +0100\r\n\
Content-Type: text/plain; charset=utf-8\r\n\r\nSee you at noon.\r\n";

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        let home = Self(tempfile::tempdir().unwrap());
        fs::create_dir_all(home.data().join("bande-mail")).unwrap();
        let store = home.store();
        let mut account = Account {
            id: 0,
            name: "Ann".to_owned(),
            email: "ann@bande.test".to_owned(),
            user: "ann@bande.test".to_owned(),
            imap: local(1),
            smtp: local(1),
            signature: String::new(),
            enabled: true,
            description: String::new(),
        };
        account.id = store.add_account(&account).unwrap();
        home
    }

    fn data(&self) -> PathBuf {
        self.0.path().join("data")
    }

    fn store(&self) -> Store {
        Store::open(&self.data().join("bande-mail/mail.sqlite3")).unwrap()
    }

    fn drafts(&self) -> Drafts {
        Drafts::at(self.data().join("bande-mail/drafts")).unwrap()
    }

    fn with_plans(self) -> Self {
        let mut store = self.store();
        let account = store.accounts().unwrap()[0].id;
        let folder = |path: &str, role| Folder {
            path: path.to_owned(),
            name: path.to_owned(),
            delimiter: Some('/'),
            role: Some(role),
            selectable: true,
        };
        store
            .replace_mailboxes(
                account,
                &[folder("INBOX", Role::Inbox), folder("Trash", Role::Trash)],
            )
            .unwrap();
        let inbox = store
            .mailbox_with_role(account, Role::Inbox)
            .unwrap()
            .unwrap();
        store.set_mailbox_state(inbox.id, 7, Some(2)).unwrap();
        store
            .insert_headers(
                inbox.id,
                &[Fetched {
                    uid: 1,
                    flags: None,
                    size: Some(PLANS.len() as u64),
                    internal_date: None,
                    header: Some(PLANS.to_vec()),
                    body: None,
                }],
            )
            .unwrap();
        store.store_body(inbox.id, 1, PLANS).unwrap();
        self
    }

    fn program(&self) -> PathBuf {
        let home = self.0.path().display();
        let data = self.data();
        let script = self.0.path().join("mail");
        let program = env!("CARGO_BIN_EXE_bande-mail");
        let text = format!(
            "#!/bin/sh\nunset WAYLAND_DISPLAY\nexport XDG_DATA_HOME={} XDG_CONFIG_HOME={home}/config\n\
             [ $# -gt 0 ] || set -- --intents\nexec {program} \"$@\"\n",
            data.display()
        );
        fs::write(&script, text).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
        script
    }

    fn subjects(&self) -> Vec<String> {
        let drafts = self.drafts();
        [Shelf::Drafts, Shelf::Outbox]
            .into_iter()
            .flat_map(|shelf| drafts.list(shelf).unwrap())
            .map(|kept| kept.outgoing.draft.subject)
            .collect()
    }
}

fn bande(owned: &Owned, words: &[&str]) -> Result<String, String> {
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    bande_cli::run(&owned.manifests, || Ok(owned.connect()), &words)
}

fn references(found: &str) -> Vec<String> {
    let json: serde_json::Value = serde_json::from_str(found).expect("JSON");
    json.as_array()
        .expect("things")
        .iter()
        .map(|thing| thing["reference"].as_str().expect("a reference").to_owned())
        .collect()
}

fn find(owned: &Owned, words: &[&str]) -> Vec<String> {
    let words = [words, &["--json"]].concat();
    references(&bande(owned, &words).unwrap())
}

#[test]
fn a_message_is_read_marked_and_answered_while_no_window_is_open() {
    let home = Home::new().with_plans();
    let owned = Owned::start(home.program());
    let plans = find(&owned, &["mail", "find", "plans"]);
    assert_eq!(plans.len(), 1);
    let got = bande(
        &owned,
        &["mail", "get", &plans[0], "--properties", "body", "--json"],
    )
    .unwrap();
    assert!(got.contains("See you at noon"), "{got}");
    let unread = Query {
        unread: Some(true),
        ..Query::default()
    };
    bande(&owned, &["mail", "update", &plans[0], "--read", "on"]).unwrap();
    assert!(home.store().query(&unread, 10).unwrap().is_empty());
    bande(&owned, &["undo"]).unwrap();
    assert_eq!(home.store().query(&unread, 10).unwrap().len(), 1);

    bande(
        &owned,
        &["mail", "create-reply", &plans[0], "--body", "Noon is fine."],
    )
    .unwrap();
    let reply = find(&owned, &["mail", "find-draft"]).remove(0);
    let draft = bande(
        &owned,
        &[
            "mail",
            "get-draft",
            &reply,
            "--properties",
            "body",
            "--properties",
            "to",
            "--properties",
            "subject",
            "--json",
        ],
    )
    .unwrap();
    assert!(
        draft.contains("Noon is fine.") && draft.contains("> See you at noon."),
        "{draft}"
    );
    assert!(
        draft.contains("Re: Plans") && draft.contains("bo@fjord.example"),
        "{draft}"
    );
    let sent = bande(&owned, &["mail", "send", &reply]);
    assert!(sent.is_err(), "nothing is sent without Allow");
    assert_eq!(home.subjects(), ["Re: Plans"]);
    bande(&owned, &["undo"]).unwrap();
    assert!(home.subjects().is_empty());

    bande(&owned, &["mail", "trash", &plans[0]]).unwrap();
    assert!(find(&owned, &["mail", "find", "plans"]).is_empty());
}

#[test]
fn a_message_held_when_mail_ended_is_a_draft_again_and_is_not_sent() {
    let home = Home::new();
    let drafts = home.drafts();
    let token = Drafts::new_token();
    let outgoing = Outgoing {
        draft: Draft {
            from: Address {
                name: String::new(),
                email: "ann@bande.test".to_owned(),
            },
            to: vec![Address {
                name: String::new(),
                email: "bo@fjord.example".to_owned(),
            }],
            subject: "Held".to_owned(),
            ..Draft::default()
        },
        ..Outgoing::default()
    };
    drafts.write(&token, &outgoing).unwrap();
    drafts.shelve(&token, Shelf::Drafts, Shelf::Outbox).unwrap();
    drafts.mark_sending(&token, "<held@bande.test>").unwrap();
    let owned = Owned::start(home.program());
    let unsent = find(&owned, &["mail", "find-draft", "--scheduled", "off"]);
    assert_eq!(unsent, [format!("mail.draft:{token}")]);
    assert!(!drafts.is_sending(&token));
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home::new().with_plans();
    stands(
        &home.program(),
        |_| || home.subjects().len().to_string(),
        &Change {
            find: "mail.find_mailbox",
            intent: "mail.create_draft",
            words: &["bo@fjord.example"],
        },
    );
}
