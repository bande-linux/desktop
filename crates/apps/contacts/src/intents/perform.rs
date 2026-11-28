use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use bande_address_book::store::{BookInfo, Found, LOCAL_ACCOUNT, Library};
use bande_address_book::vcard::{
    Address as Place, Birthday, Card, Contact as Details, Label, Labelled, display_name,
    name_parts, parse_cards,
};
use bande_dav::new_uid;
use bande_intents::{
    Address, Done, Effect, Job, Limits, List, Perform, Plan, Reason, Ref, Refs, Refusal, Row,
    RowKind, Text, Undo, Unit,
};
use bande_l10n::{tr, trn};
use jiff::civil::Date;

use super::declared::{AddressBook, Contact, Create, Group, Open, PutBack, Restore, Trash, Update};
use super::store::{
    Contacts, Held, Names, book_name, book_of, conflict, contact, covers, effects, find_held, kept,
    meaning, no_book, no_contact, no_group, thing,
};
use crate::groups::{address_text, categories, group_cards, groups_of, set_groups};

pub(super) const EVERYTHING: [&str; 11] = [
    "name",
    "nickname",
    "related",
    "emails",
    "phones",
    "addresses",
    "organisation",
    "job_title",
    "birthday",
    "note",
    "groups",
];
const AT_ONCE: usize = 500;
const LISTED: usize = 20;

/// The card that `data` is.
pub(super) fn parsed(data: &str) -> Result<Card, Refusal> {
    parse_cards(data)
        .cards
        .into_iter()
        .next()
        .ok_or_else(|| Refusal::failed(tr!("The earlier contact cannot be read")))
}

fn read_only(library: &Library, info: &BookInfo) -> Refusal {
    Refusal::failed(tr!(
        "The address book “{book}” cannot be changed",
        book = book_name(library, info)
    ))
}

fn named(card: &Card) -> String {
    match display_name(&card.details()) {
        name if name.is_empty() => tr!("No Name"),
        name => name,
    }
}

fn bare(address: &Address) -> String {
    match address.0.rsplit_once('<') {
        Some((_, rest)) => rest.trim_end_matches('>').to_owned(),
        None => address.0.clone(),
    }
}

fn labelled(before: &[Labelled], values: Vec<String>) -> Vec<Labelled> {
    values
        .into_iter()
        .map(|value| {
            before
                .iter()
                .find(|known| known.value == value)
                .cloned()
                .unwrap_or(Labelled {
                    label: Label::Other,
                    value,
                })
        })
        .collect()
}

fn places(before: &[Place], texts: Vec<String>) -> Vec<Place> {
    texts
        .into_iter()
        .map(|text| {
            before
                .iter()
                .find(|known| address_text(known) == text)
                .cloned()
                .unwrap_or(Place {
                    street: text,
                    ..Place::default()
                })
        })
        .collect()
}

fn birthday(day: Date) -> Birthday {
    Birthday {
        year: (day.year() != 0).then_some(day.year()),
        month: day.month(),
        day: day.day(),
    }
}

/// What to write of a contact; what is absent stays.
#[derive(Default)]
struct Given {
    name: Option<String>,
    nickname: Option<String>,
    related: Option<String>,
    emails: Option<Vec<String>>,
    phones: Option<Vec<String>>,
    addresses: Option<Vec<String>>,
    organisation: Option<String>,
    job_title: Option<String>,
    birthday: Option<Date>,
    note: Option<String>,
}

fn plain<const LIMIT: usize>(text: Option<Text<LIMIT>>) -> Option<String> {
    text.map(|text| text.0.trim().to_owned())
}

fn all<const LIMIT: usize, const MOST: usize>(texts: List<Text<LIMIT>, MOST>) -> Vec<String> {
    texts
        .0
        .into_iter()
        .map(|text| text.0.trim().to_owned())
        .filter(|text| !text.is_empty())
        .collect()
}

impl Given {
    fn write(&self, details: &mut Details) {
        if let Some(name) = &self.name {
            details.name = name_parts(name);
            details.formatted.clone_from(name);
        }
        if let Some(related) = &self.related {
            details.related = related
                .split(',')
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .collect();
        }
        for (text, given) in [
            (&mut details.nickname, &self.nickname),
            (&mut details.organisation, &self.organisation),
            (&mut details.title, &self.job_title),
            (&mut details.note, &self.note),
        ] {
            if let Some(given) = given {
                text.clone_from(given);
            }
        }
        if let Some(emails) = &self.emails {
            details.emails = labelled(&details.emails, emails.clone());
        }
        if let Some(phones) = &self.phones {
            details.phones = labelled(&details.phones, phones.clone());
        }
        if let Some(addresses) = &self.addresses {
            details.addresses = places(&details.addresses, addresses.clone());
        }
        if let Some(day) = self.birthday {
            details.birthday = Some(birthday(day));
        }
    }

    fn rows(&self) -> Vec<Row> {
        let text = |label: String, text: &Option<String>| {
            text.clone()
                .map(|text| Row::new(RowKind::Text, label, text))
        };
        let mut rows: Vec<Row> = [
            text(tr!("Name"), &self.name),
            text(tr!("Nickname"), &self.nickname),
            text(tr!("Related people"), &self.related),
            text(tr!("Organization"), &self.organisation),
            text(tr!("Job title"), &self.job_title),
            text(
                tr!("Birthday"),
                &self.birthday.map(|day| match day.year() {
                    0 => day.strftime("%m-%d").to_string(),
                    _ => day.to_string(),
                }),
            ),
            text(tr!("Note"), &self.note),
        ]
        .into_iter()
        .flatten()
        .collect();
        for (label, kind, values) in [
            (tr!("Email"), RowKind::Address, &self.emails),
            (tr!("Phone"), RowKind::Text, &self.phones),
            (tr!("Address"), RowKind::Text, &self.addresses),
        ] {
            let values = values.iter().flatten();
            rows.extend(values.map(|value| Row::new(kind, label.clone(), value.clone())));
        }
        rows
    }
}

fn group_names(
    library: &Library,
    names: &Names,
    book: usize,
    groups: &[Ref<Group>],
) -> Result<Vec<String>, Refusal> {
    groups
        .iter()
        .map(|group| {
            names
                .find_group(library, group)
                .filter(|(found, _)| *found == book)
                .map(|(_, name)| name)
                .ok_or_else(no_group)
        })
        .collect()
}

fn group_held(library: &Library, book: usize) -> Vec<Held> {
    let id = &library.books[book].info.id;
    group_cards(library, book)
        .into_iter()
        .map(|(_, card)| Held {
            book: id.clone(),
            uid: card.uid().to_owned(),
        })
        .collect()
}

fn book_row(library: &Library, info: &BookInfo) -> Row {
    Row::new(
        RowKind::Thing,
        tr!("Address book"),
        book_name(library, info),
    )
}

fn group_rows(groups: &[String]) -> impl Iterator<Item = Row> + '_ {
    groups
        .iter()
        .map(|group| Row::new(RowKind::Thing, tr!("Group"), group.clone()))
}

fn shown(library: &Library, names: &Names, held: &Held) -> Result<Contact, Refusal> {
    let found = find_held(library, held).ok_or_else(no_contact)?;
    let card = library.card(&found).ok_or_else(no_contact)?;
    Ok(thing(library, names, found.book, card, &Default::default()))
}

/// Writes what is given of the contact and its groups.
fn write(
    library: &mut Library,
    held: &Held,
    given: &Given,
    groups: Option<&[String]>,
) -> Result<(), Refusal> {
    let found = find_held(library, held).ok_or_else(conflict)?;
    let card = library.card(&found).ok_or_else(conflict)?;
    let before = card.contact();
    let mut after = before.clone();
    given.write(&mut after);
    if let Some(groups) = groups {
        after.categories = categories(library, found.book, &before, groups);
    }
    library.hold();
    let done = match after == before {
        true => Some(found.card),
        false => library.edit(&found, &before, &after),
    };
    if done.is_some()
        && let Some(groups) = groups
    {
        set_groups(library, found.book, &held.uid, groups);
    }
    library.write_held();
    done.map(drop).ok_or_else(conflict)
}

fn in_book(
    library: &Library,
    asked: Option<&Ref<AddressBook>>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    let index = match asked {
        Some(book) => book_of(library, book, limits)?,
        None => {
            let usable = |local: bool| {
                library.books.iter().position(|book| {
                    !book.info.read_only
                        && covers(limits, &book.info)
                        && (!local || book.info.account == LOCAL_ACCOUNT)
                })
            };
            usable(true).or_else(|| usable(false)).ok_or_else(no_book)?
        }
    };
    let info = &library.books[index].info;
    match info.read_only {
        true => Err(read_only(library, info)),
        false => Ok(index),
    }
}

/// A new contact and where it goes.
pub struct New {
    held: Held,
    given: Given,
    groups: Vec<String>,
}

impl Perform<Contacts> for Create {
    type Prepared = New;
    type Output = Contact;

    fn prepare(self, owner: &Contacts, limits: &Limits) -> Result<Plan<New>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        let given = Given {
            name: Some(self.name.0.trim().to_owned()),
            nickname: plain(self.nickname),
            related: plain(self.related),
            emails: Some(self.emails.0.iter().map(bare).collect()),
            phones: Some(all(self.phones)),
            addresses: Some(all(self.addresses)),
            organisation: plain(self.organisation),
            job_title: plain(self.job_title),
            birthday: self.birthday,
            note: plain(self.note),
        };
        owner.read(move |library| {
            let index = in_book(library, self.address_book.as_ref(), &limits)?;
            let groups = group_names(library, &names, index, &self.groups.0)?;
            let info = &library.books[index].info;
            let mut details = Details::default();
            given.write(&mut details);
            let name = display_name(&details);
            if name.is_empty() {
                return Err(Refusal::invalid("name", vec!["Anna Ek".to_owned()]));
            }
            let held = Held {
                book: info.id.clone(),
                uid: new_uid(),
            };
            let mut rows = given.rows();
            rows.extend(group_rows(&groups));
            rows.push(book_row(library, info));
            Ok(Plan {
                effects: effects(info, limits.agent().is_some()),
                summary: tr!("New contact: {name}", name = name),
                rows,
                references: vec![names.reference(&held)],
                prepared: New {
                    held,
                    given,
                    groups,
                },
            })
        })
    }

    fn perform(new: New, owner: &Contacts, job: &Job) -> Result<Done<Contact>, Refusal> {
        let (id, agent) = (new.held.book.clone(), job.agent().is_some());
        let (effects, mut held) = owner.read(move |library| {
            let index = library.book_index(&id).ok_or_else(no_book)?;
            let info = &library.books[index].info;
            Ok((effects(info, agent), group_held(library, index)))
        })?;
        job.still(&effects)?;
        let contact = owner.names.contact(&new.held);
        let undo = Undo::by(Trash {
            contacts: Refs(vec![contact.clone()]),
        })?
        .touching(&contact, &EVERYTHING);
        job.keep(undo.clone())?;
        held.push(new.held.clone());
        let names = Arc::clone(&owner.names);
        let made = owner.change(held, move |library| {
            let index = library.book_index(&new.held.book).ok_or_else(no_book)?;
            let mut details = Details::default();
            new.given.write(&mut details);
            details.categories = categories(library, index, &Details::default(), &new.groups);
            library.hold();
            let card = Card::new(&new.held.uid, &details);
            let put = library.put_card(index, card);
            if put.is_some() {
                set_groups(library, index, &new.held.uid, &new.groups);
            }
            library.write_held();
            put.ok_or_else(conflict)?;
            shown(library, &names, &new.held)
        })?;
        Ok(Done::undone_by(made, undo))
    }
}

/// What Perform writes of a contact, and what must still be there then.
pub struct Edit {
    held: Held,
    meant: String,
    earlier: String,
    earlier_groups: Vec<String>,
    given: Given,
    groups: Option<Vec<String>>,
}

impl Perform<Contacts> for Update {
    type Prepared = Edit;
    type Output = Contact;

    fn prepare(self, owner: &Contacts, limits: &Limits) -> Result<Plan<Edit>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        let given = Given {
            name: plain(self.name),
            nickname: plain(self.nickname),
            related: plain(self.related),
            emails: self
                .emails
                .map(|emails| emails.0.iter().map(bare).collect()),
            phones: self.phones.map(all),
            addresses: self.addresses.map(all),
            organisation: plain(self.organisation),
            job_title: plain(self.job_title),
            birthday: self.birthday,
            note: plain(self.note),
        };
        owner.read(move |library| {
            let found = contact(library, &names, &self.contact, &limits)?;
            let book = &library.books[found.book];
            if book.info.read_only {
                return Err(read_only(library, &book.info));
            }
            let card = library.card(&found).ok_or_else(no_contact)?;
            let mut after = card.details();
            given.write(&mut after);
            if display_name(&after).is_empty() {
                return Err(Refusal::invalid("name", vec!["Anna Ek".to_owned()]));
            }
            let groups = match &self.groups {
                Some(groups) => Some(group_names(library, &names, found.book, &groups.0)?),
                None => None,
            };
            let name = named(card);
            let mut rows = vec![Row::new(RowKind::Thing, tr!("Contact"), name.clone())];
            rows.extend(given.rows());
            rows.extend(group_rows(groups.as_deref().unwrap_or_default()));
            rows.push(book_row(library, &book.info));
            Ok(Plan {
                effects: effects(&book.info, limits.agent().is_some()),
                summary: tr!("Change “{name}”", name = name),
                rows,
                references: vec![self.contact.to_string()],
                prepared: Edit {
                    held: Held {
                        book: book.info.id.clone(),
                        uid: card.uid().to_owned(),
                    },
                    meant: meaning(library, found.book, card),
                    earlier: book.cards[found.card].data.clone(),
                    earlier_groups: groups_of(library, found.book, &card.details(), card.uid()),
                    given,
                    groups,
                },
            })
        })
    }

    fn perform(edit: Edit, owner: &Contacts, job: &Job) -> Result<Done<Contact>, Refusal> {
        let agent = job.agent().is_some();
        let edit = Arc::new(edit);
        let now = Arc::clone(&edit);
        let (effects, mut held) = owner.read(move |library| {
            let found = now.found(library)?;
            let held = match now.groups {
                Some(_) => group_held(library, found.book),
                None => Vec::new(),
            };
            Ok((effects(&library.books[found.book].info, agent), held))
        })?;
        job.still(&effects)?;
        let contact = owner.names.contact(&edit.held);
        let undo = Undo::by(PutBack {
            contact: contact.clone(),
            earlier: edit.earlier.as_str().into(),
            groups: List(
                edit.earlier_groups
                    .iter()
                    .map(|group| group.as_str().into())
                    .collect(),
            ),
        })?
        .touching(&contact, &EVERYTHING);
        job.keep(undo.clone())?;
        held.push(edit.held.clone());
        let names = Arc::clone(&owner.names);
        let changed = owner
            .change(held, move |library| {
                edit.found(library)?;
                write(library, &edit.held, &edit.given, edit.groups.as_deref())?;
                shown(library, &names, &edit.held)
            })
            .map_err(|refusal| match refusal.reason {
                Reason::Conflict => job.not_done().err().unwrap_or(refusal),
                _ => refusal,
            })?;
        Ok(Done::undone_by(changed, undo))
    }
}

impl Edit {
    /// Where the contact is, if it still means the same.
    fn found(&self, library: &Library) -> Result<Found, Refusal> {
        let found = find_held(library, &self.held).ok_or_else(conflict)?;
        let card = library.card(&found).ok_or_else(conflict)?;
        match meaning(library, found.book, card) == self.meant {
            true => Ok(found),
            false => Err(conflict()),
        }
    }
}

impl Perform<Contacts> for PutBack {
    type Prepared = Self;
    type Output = Contact;

    fn prepare(self, owner: &Contacts, limits: &Limits) -> Result<Plan<Self>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let found = contact(library, &names, &self.contact, &limits)?;
            let info = &library.books[found.book].info;
            if info.read_only {
                return Err(read_only(library, info));
            }
            let name = named(&parsed(&self.earlier.0)?);
            Ok(Plan {
                effects: effects(info, limits.agent().is_some()),
                summary: tr!("Change “{name}” back", name = name),
                rows: vec![
                    Row::new(RowKind::Thing, tr!("Contact"), name),
                    book_row(library, info),
                ],
                references: vec![self.contact.to_string()],
                prepared: self,
            })
        })
    }

    fn perform(change: Self, owner: &Contacts, job: &Job) -> Result<Done<Contact>, Refusal> {
        let agent = job.agent().is_some();
        let (names, asked) = (Arc::clone(&owner.names), change.contact.clone());
        let (effects, mut held, this) = owner.read(move |library| {
            let found = names.find(library, &asked).ok_or_else(conflict)?;
            let info = &library.books[found.book].info;
            let this = Held {
                book: info.id.clone(),
                uid: library.card(&found).ok_or_else(conflict)?.uid().to_owned(),
            };
            let held = group_held(library, found.book);
            Ok((effects(info, agent), held, this))
        })?;
        job.still(&effects)?;
        held.push(this.clone());
        let names = Arc::clone(&owner.names);
        let contact = owner.change(held, move |library| {
            let found = find_held(library, &this).ok_or_else(conflict)?;
            let href = library.books[found.book].cards[found.card].href.clone();
            let groups: Vec<String> = change.groups.0.into_iter().map(|it| it.0).collect();
            library.hold();
            let back = library.restore(found.book, &href, change.earlier.0);
            if back.is_some() {
                set_groups(library, found.book, &this.uid, &groups);
            }
            library.write_held();
            back.ok_or_else(conflict)?;
            shown(library, &names, &this)
        })?;
        Ok(Done::new(contact))
    }
}

fn each_once(contacts: &[Ref<Contact>]) -> impl Iterator<Item = &Ref<Contact>> {
    let mut seen = HashSet::new();
    contacts
        .iter()
        .filter(move |contact| seen.insert(contact.as_str()))
}

fn count_rows(names: &[String], count: usize) -> Vec<Row> {
    let mut rows: Vec<Row> = names
        .iter()
        .take(LISTED)
        .map(|name| Row::new(RowKind::Thing, tr!("Contact"), name.clone()))
        .collect();
    if count > LISTED {
        rows.push(Row::new(RowKind::Count, tr!("Contacts"), count.to_string()));
    }
    rows
}

fn strongest<'a>(
    library: &Library,
    books: impl Iterator<Item = &'a usize>,
    agent: bool,
) -> Vec<Effect> {
    let mut found: Vec<Effect> = books
        .flat_map(|book| effects(&library.books[*book].info, agent))
        .collect();
    found.sort();
    found.dedup();
    if found.contains(&Effect::Send) {
        found.retain(|effect| *effect != Effect::Change);
    }
    found
}

impl Perform<Contacts> for Trash {
    type Prepared = Vec<(Held, String)>;
    type Output = Vec<Contact>;

    fn prepare(
        self,
        owner: &Contacts,
        limits: &Limits,
    ) -> Result<Plan<Vec<(Held, String)>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let mut books = BTreeSet::new();
            let mut labels = Vec::new();
            let mut held: Vec<(Held, String)> = Vec::new();
            for reference in each_once(&self.contacts.0) {
                let found = contact(library, &names, reference, &limits)?;
                let info = &library.books[found.book].info;
                if info.read_only {
                    return Err(read_only(library, info));
                }
                let card = library.card(&found).ok_or_else(no_contact)?;
                books.insert(found.book);
                labels.push(named(card));
                held.push((
                    Held {
                        book: info.id.clone(),
                        uid: card.uid().to_owned(),
                    },
                    meaning(library, found.book, card),
                ));
            }
            Ok(Plan {
                effects: strongest(library, books.iter(), limits.agent().is_some()),
                summary: match labels.as_slice() {
                    [name] => tr!("Remove “{name}”", name = name.clone()),
                    _ => trn!(
                        "Remove {count} contact",
                        "Remove {count} contacts",
                        count = labels.len()
                    ),
                },
                rows: count_rows(&labels, labels.len()),
                references: self.contacts.0.iter().map(Ref::to_string).collect(),
                prepared: held,
            })
        })
    }

    fn perform(
        held: Vec<(Held, String)>,
        owner: &Contacts,
        job: &Job,
    ) -> Result<Done<Vec<Contact>>, Refusal> {
        in_steps(
            &held,
            owner,
            job,
            |(held, _)| held,
            |contacts| Restore { contacts },
            remove,
        )
    }
}

fn remove(
    library: &mut Library,
    names: &Names,
    some: &[(Held, String)],
) -> Result<Vec<Contact>, Refusal> {
    let mut removed = Vec::new();
    let mut all = Vec::new();
    for (held, meant) in some {
        let found = find_held(library, held).ok_or_else(conflict)?;
        let info = &library.books[found.book].info;
        if info.read_only {
            return Err(read_only(library, info));
        }
        let card = library.card(&found).ok_or_else(conflict)?;
        if meaning(library, found.book, card) != *meant {
            return Err(conflict());
        }
        removed.push(thing(library, names, found.book, card, &Default::default()));
        all.push(found);
    }
    library
        .trash_cards(&all)
        .map_err(|error| Refusal::failed(error.to_string()))?;
    Ok(removed)
}

type Change<T> = fn(&mut Library, &Names, &[T]) -> Result<Vec<Contact>, Refusal>;

/// Changes many contacts, some at a time and, when one of those cannot be, one at a time.
fn in_steps<T, I>(
    things: &[T],
    owner: &Contacts,
    job: &Job,
    held: fn(&T) -> &Held,
    undo: fn(Refs<Contact>) -> I,
    change: Change<T>,
) -> Result<Done<Vec<Contact>>, Refusal>
where
    T: Clone + Send + 'static,
    I: bande_intents::Intent,
{
    job.expect(Unit::Things, things.len() as u64);
    let mut done = Vec::new();
    let step = |some: &[T]| -> Result<Vec<Contact>, Refusal> {
        let books: Vec<String> = some.iter().map(|thing| held(thing).book.clone()).collect();
        let agent = job.agent().is_some();
        let effects = owner.read(move |library| {
            let books = books
                .iter()
                .map(|book| library.book_index(book).ok_or_else(no_book))
                .collect::<Result<BTreeSet<usize>, Refusal>>()?;
            Ok(strongest(library, books.iter(), agent))
        })?;
        job.still(&effects)?;
        let references: Vec<Ref<Contact>> = some
            .iter()
            .map(|thing| owner.names.contact(held(thing)))
            .collect();
        let kept = references.iter().fold(
            Undo::by(undo(Refs(references.clone())))?,
            |undo, contact| undo.touching(contact, &EVERYTHING),
        );
        job.keep(kept)?;
        let (names, mine) = (Arc::clone(&owner.names), some.to_vec());
        let all = some.iter().map(|thing| held(thing).clone()).collect();
        owner
            .change(all, move |library| change(library, &names, &mine))
            .or_else(|refusal| job.not_done().and(Err(refusal)))
    };
    for some in things.chunks(AT_ONCE) {
        if job.cancelled() {
            break;
        }
        match step(some) {
            Ok(contacts) => {
                job.advance(some.len() as u64);
                done.extend(contacts);
            }
            Err(refusal) if things.len() == 1 => return Err(refusal),
            Err(_) => {
                for one in some {
                    if job.cancelled() {
                        break;
                    }
                    match step(std::slice::from_ref(one)) {
                        Ok(contacts) => {
                            job.advance(1);
                            done.extend(contacts);
                        }
                        Err(refusal) => {
                            job.failed(owner.names.contact(held(one)).as_str(), refusal);
                        }
                    }
                }
            }
        }
    }
    Ok(Done {
        output: done,
        undo: job.undo()?,
    })
}

impl Perform<Contacts> for Restore {
    type Prepared = Vec<(Held, String)>;
    type Output = Vec<Contact>;

    fn prepare(
        self,
        owner: &Contacts,
        limits: &Limits,
    ) -> Result<Plan<Vec<(Held, String)>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let all = kept(library, &limits);
            let mut books = BTreeSet::new();
            let mut labels = Vec::new();
            let mut held = Vec::new();
            for reference in each_once(&self.contacts.0) {
                let found = all
                    .iter()
                    .find(|kept| names.contact(&kept.held) == *reference)
                    .ok_or_else(no_contact)?;
                books.insert(found.book);
                labels.push(named(&found.card));
                held.push((found.held.clone(), found.data.clone()));
            }
            Ok(Plan {
                effects: strongest(library, books.iter(), limits.agent().is_some()),
                summary: match labels.as_slice() {
                    [name] => tr!("Bring back “{name}”", name = name.clone()),
                    _ => trn!(
                        "Bring back {count} contact",
                        "Bring back {count} contacts",
                        count = labels.len()
                    ),
                },
                rows: count_rows(&labels, labels.len()),
                references: self.contacts.0.iter().map(Ref::to_string).collect(),
                prepared: held,
            })
        })
    }

    fn perform(
        held: Vec<(Held, String)>,
        owner: &Contacts,
        job: &Job,
    ) -> Result<Done<Vec<Contact>>, Refusal> {
        in_steps(
            &held,
            owner,
            job,
            |(held, _)| held,
            |contacts| Trash { contacts },
            bring_back,
        )
    }
}

fn bring_back(
    library: &mut Library,
    names: &Names,
    some: &[(Held, String)],
) -> Result<Vec<Contact>, Refusal> {
    let all = kept(library, &Limits::default());
    let mut back = Vec::new();
    for (held, data) in some {
        let found = all
            .iter()
            .find(|kept| kept.held == *held && kept.data == *data)
            .ok_or_else(conflict)?;
        back.push(found);
    }
    library.hold();
    let restored: Vec<bool> = back
        .iter()
        .map(|kept| {
            library
                .restore(kept.book, &kept.href, kept.data.clone())
                .is_some()
        })
        .collect();
    library.write_held();
    if let Some(error) = library.take_unsaved() {
        return Err(Refusal::failed(error));
    }
    for kept in back
        .iter()
        .zip(restored)
        .filter_map(|(kept, back)| back.then_some(kept))
    {
        if let Err(error) = library.trash.forget(&kept.held.book, &kept.href) {
            tracing::warn!("cannot forget what was brought back: {error}");
        }
    }
    some.iter()
        .map(|(held, _)| shown(library, names, held))
        .collect()
}

impl Perform<Contacts> for Open {
    type Prepared = Ref<Contact>;
    type Output = ();

    fn prepare(self, owner: &Contacts, limits: &Limits) -> Result<Plan<Ref<Contact>>, Refusal> {
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let found = contact(library, &names, &self.contact, &limits)?;
            let name = named(library.card(&found).ok_or_else(no_contact)?);
            Ok(Plan {
                effects: vec![Effect::Show],
                summary: tr!("Show {name} in Contacts", name = name.clone()),
                rows: vec![Row::new(RowKind::Thing, tr!("Contact"), name)],
                references: vec![self.contact.to_string()],
                prepared: self.contact,
            })
        })
    }

    fn perform(contact: Ref<Contact>, owner: &Contacts, _job: &Job) -> Result<Done<()>, Refusal> {
        owner.program.launch(vec![contact.to_string()])?;
        Ok(Done::new(()))
    }
}
