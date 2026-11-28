#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use bande_address_book::store::{BookInfo, Library};
use bande_address_book::vcard::{Card, display_name, parse_cards};
use bande_contacts::intents::Held;
use bande_contacts::view::{ContactsView, EDIT_CONTACT};
use bande_test_intents::{Change, Owned, stands};
use bande_toolkit::Appearance;
use tempfile::TempDir;

const MOM: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:anna\r\nFN:Anna Ek\r\nN:Ek;Anna;;;\r\n\
NICKNAME:Mom\r\nEMAIL:anna@fjord.example\r\nCATEGORIES:Family\r\nNOTE:Likes tea\r\n\
X-KEPT:yes\r\nEND:VCARD\r\n";

struct Home(TempDir);

impl Home {
    fn new() -> Self {
        Self(tempfile::tempdir().expect("a folder"))
    }

    fn library(&self) -> Library {
        Library::load(self.0.path().join("bande-contacts"))
    }

    fn program(&self) -> PathBuf {
        let home = self.0.path().display();
        let script = self.0.path().join("contacts");
        let program = env!("CARGO_BIN_EXE_bande-contacts");
        let text = format!(
            "#!/bin/sh\nexport XDG_DATA_HOME={home} XDG_CONFIG_HOME={home}\n\
             [ $# -gt 0 ] || set -- --intents\nexec {program} \"$@\"\n"
        );
        fs::write(&script, text).expect("a script");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).expect("permissions");
        script
    }

    fn names(&self) -> Vec<String> {
        let library = self.library();
        let mut names: Vec<String> = library
            .contacts()
            .into_iter()
            .map(|(_, card)| display_name(&card.details()))
            .collect();
        names.sort();
        names
    }
}

fn mom() -> Card {
    parse_cards(MOM).cards.remove(0)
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

#[test]
fn mom_is_found_changed_removed_and_undone_while_no_window_is_open() {
    let home = Home::new();
    let mut library = home.library();
    library.put_card(0, mom());
    library.add_book(BookInfo {
        id: "work".into(),
        account: "local".into(),
        url: None,
        name: "Work".into(),
        read_only: false,
        ctag: None,
        sync_token: None,
        shared: true,
    });
    drop(library);
    let owned = Owned::start(home.program());
    let found = bande(&owned, &["contacts", "find", "mom"]).unwrap();
    assert!(found.contains("anna@fjord.example"), "{found}");
    let find = |words: &[&str]| {
        let words = [&["contacts", "find"], words, &["--json"]].concat();
        references(&bande(&owned, &words).unwrap())
    };
    let anna = find(&["mom"]).remove(0);
    bande(
        &owned,
        &["contacts", "update", &anna, "--nickname", "Mother"],
    )
    .unwrap();
    assert_eq!((find(&["mother"]).len(), find(&["mom"]).len()), (1, 0));
    bande(&owned, &["undo"]).unwrap();
    assert_eq!(find(&["mom"]), [anna.as_str()]);

    bande(&owned, &["contacts", "create", "Bo Ek"]).unwrap();
    let both = find(&["ek"]);
    assert_eq!(both.len(), 2);
    bande(&owned, &["contacts", "trash", &both[0], &both[0]]).unwrap();
    assert_eq!(home.names(), ["Bo Ek"]);
    bande(&owned, &["undo"]).unwrap();
    bande(&owned, &["contacts", "trash", &both[0], &both[1]]).unwrap();
    assert_eq!(home.names(), Vec::<String>::new());
    assert_eq!(find(&["mom", "--trash", "on"]), [anna.as_str()]);
    bande(&owned, &["undo"]).unwrap();
    assert_eq!(home.names(), ["Anna Ek", "Bo Ek"]);
    assert!(
        bande(&owned, &["contacts", "find-group", "family"])
            .unwrap()
            .contains("Family")
    );
    let kept = home.library();
    let card = kept
        .books
        .iter()
        .find_map(|book| book.cards[book.find("anna")?].shown());
    assert!(card.unwrap().to_vcf().contains("X-KEPT:yes"));

    let shared = bande(
        &owned,
        &["contacts", "create", "Secret", "--address-book", "work"],
    );
    assert!(shared.unwrap_err().contains("allowed"));
}

#[test]
fn the_owner_stands_what_every_owner_must() {
    let home = Home::new();
    stands(
        &home.program(),
        |_| || home.names().join(", "),
        &Change {
            find: "contacts.find_address_book",
            intent: "contacts.create",
            words: &["Bo Ek"],
        },
    );
}

#[test]
fn a_change_waits_for_the_contact_that_is_being_edited_and_shows_in_the_others() {
    let folder = tempfile::tempdir().expect("a folder");
    let mut library = Library::load(folder.path().to_path_buf());
    library.put_card(0, mom());
    let held = Held {
        book: library.books[0].info.id.clone(),
        uid: "anna".to_owned(),
    };
    let mut view = ContactsView::new(library, Appearance::default());
    let shows = |view: &mut ContactsView, text: &str| {
        view.ui().scene(980, 640);
        let nodes = view.ui().accessibility().nodes;
        nodes.iter().any(|(_, node)| {
            node.label().is_some_and(|label| label.contains(text))
                || node.value().is_some_and(|value| value.contains(text))
        })
    };
    let rename = |name: &'static str| {
        move |library: &mut Library| {
            let found = library.contacts()[0].0.clone();
            let before = library.card(&found).unwrap().contact();
            let mut after = before.clone();
            after.formatted = name.to_owned();
            library.edit(&found, &before, &after);
            true
        }
    };
    assert!(view.change_for_program(std::slice::from_ref(&held), rename("Anna Fjord")));
    assert!(shows(&mut view, "Anna Fjord"));
    view.select_held(&held);
    view.command(EDIT_CONTACT);
    assert!(!view.change_for_program(std::slice::from_ref(&held), rename("Someone")));
    view.finish_editing();
    assert!(shows(&mut view, "Anna Fjord"));
    view.command(bande_contacts::view::UNDO);
    view.command(bande_contacts::view::UNDO);
    assert!(
        shows(&mut view, "Anna Ek"),
        "a program’s change is undone in the window"
    );
}
