use std::collections::HashMap;
use std::io::{Cursor, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex, PoisonError};

use bande_address_book::store::{AccountKind, BookInfo, Found, LOCAL_ACCOUNT, Library, data_dir};
use bande_address_book::vcard::{Card, Contact as Details, Kind, Photo, display_name, parse_cards};
use bande_dav::{Pending, References};
use bande_intents::{
    Address, Describe, Effect, Limits, List, Name, Picture, Ref, Refs, Refusal, Store, Text, Undo,
    Wanted,
};
use bande_l10n::tr;
use jiff::civil::Date;

use super::DOMAIN;
use super::declared::{AddressBook, Contact, Group, PutBack, Restore, Trash};
use crate::groups::{address_text, book_groups, groups_of};
use crate::service::{KEEPER, Service};

/// The type of the contacts that are open in the window.
pub const CONTACT: &str = "contacts.contact";
const ACCOUNT: &str = "accounts.account";
const PHOTO: &str = "photo";
const REMEMBERED: usize = 20_000;
const MAX_PHOTO_PIXELS: u64 = 40_000_000;

/// Something to do with the address books, on whichever thread has them; `false` when it failed and
/// what it changed is to be read again.
pub type Work = Box<dyn FnOnce(&mut Library) -> bool + Send>;

/// A contact that is about to be changed, by the id of its book and its UID.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Held {
    pub book: String,
    pub uid: String,
}

/// The program that has the address books while it runs.
pub trait Program: Send + Sync + 'static {
    /// Does `work` on the program's address books.
    fn read(&self, work: Work) -> Result<(), Refusal>;

    /// Does `work` and shows what it changed at once; `Conflict` when one of `held` is being edited.
    fn change(&self, held: Vec<Held>, work: Work) -> Result<(), Refusal>;

    /// Opens `arguments` as a launch does.
    fn launch(&self, arguments: Vec<String>) -> Result<(), Refusal>;
}

/// The references of contacts and groups, which tell nothing about them.
pub struct Names {
    references: References,
    known: Mutex<HashMap<String, Held>>,
}

impl Names {
    pub fn open() -> std::io::Result<Self> {
        Ok(Self {
            references: References::of(&data_dir())?,
            known: Mutex::default(),
        })
    }

    pub(super) fn contact(&self, held: &Held) -> Ref<Contact> {
        let token = self.references.token(&held.book, &held.uid);
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        if known.len() >= REMEMBERED {
            known.clear();
        }
        known.insert(token.clone(), held.clone());
        Ref::new(&token)
    }

    pub(super) fn group(&self, book: &str, name: &str) -> Ref<Group> {
        Ref::new(&self.references.token(book, &format!("group\n{name}")))
    }

    /// The reference of a contact as text.
    pub fn reference(&self, held: &Held) -> String {
        self.contact(held).to_string()
    }

    /// The contact that `reference` names.
    pub fn held(&self, library: &Library, reference: &str) -> Option<Held> {
        let reference = Ref::<Contact>::parse(reference)?;
        let found = self.find(library, &reference)?;
        held_at(library, &found)
    }

    pub(super) fn find(&self, library: &Library, contact: &Ref<Contact>) -> Option<Found> {
        let known = self
            .known
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(contact.token())
            .cloned();
        match known {
            Some(held) => find_held(library, &held),
            None => people(library)
                .find(|(_, held, _)| self.contact(held) == *contact)
                .map(|(found, ..)| found),
        }
    }

    pub(super) fn find_group(
        &self,
        library: &Library,
        group: &Ref<Group>,
    ) -> Option<(usize, String)> {
        library
            .books
            .iter()
            .enumerate()
            .flat_map(|(index, _)| {
                book_groups(library, index)
                    .into_iter()
                    .map(move |name| (index, name))
            })
            .find(|(index, name)| self.group(&library.books[*index].info.id, name) == *group)
    }
}

/// The address books of this process, wherever they are.
pub struct Contacts {
    pub(super) program: Arc<dyn Program>,
    pub(super) names: Arc<Names>,
}

pub(super) fn no_contact() -> Refusal {
    Refusal::not_found(tr!("There is no such contact"))
}

pub(super) fn no_book() -> Refusal {
    Refusal::not_found(tr!("There is no such address book"))
}

pub(super) fn no_group() -> Refusal {
    Refusal::not_found(tr!("There is no such group"))
}

pub(super) fn conflict() -> Refusal {
    Refusal::conflict(tr!("The contact was changed by something else"))
}

pub(super) fn book_ref(info: &BookInfo) -> Ref<AddressBook> {
    Ref::new(&info.id)
}

/// Whether the caller may reach the address book.
pub(super) fn covers(limits: &Limits, info: &BookInfo) -> bool {
    limits.covers(DOMAIN, book_ref(info).as_str())
        || limits.covers(DOMAIN, &format!("{ACCOUNT}:{}", info.account))
}

pub(super) fn book_of(
    library: &Library,
    book: &Ref<AddressBook>,
    limits: &Limits,
) -> Result<usize, Refusal> {
    library
        .book_index(book.token())
        .filter(|index| covers(limits, &library.books[*index].info))
        .ok_or_else(no_book)
}

pub(super) fn book_name(library: &Library, info: &BookInfo) -> String {
    if info.account == LOCAL_ACCOUNT {
        return tr!("On This Computer");
    }
    match (info.name.as_str(), library.account(&info.account)) {
        ("", Some(account)) if account.kind != AccountKind::Local => account.name.clone(),
        (name, _) => name.to_owned(),
    }
}

/// What writing in an address book causes.
pub(super) fn effects(info: &BookInfo, agent: bool) -> Vec<Effect> {
    let mut effects = vec![match info.shared {
        true => Effect::Send,
        false => Effect::Change,
    }];
    if agent {
        effects.push(Effect::Disrupt);
    }
    effects
}

fn held_at(library: &Library, found: &Found) -> Option<Held> {
    Some(Held {
        book: library.books.get(found.book)?.info.id.clone(),
        uid: library.card(found)?.uid().to_owned(),
    })
}

pub(super) fn find_held(library: &Library, held: &Held) -> Option<Found> {
    let book = library.book_index(&held.book)?;
    let card = library.books[book].find(&held.uid)?;
    let found = Found { book, card };
    library
        .card(&found)
        .is_some_and(|card| card.kind() != Kind::Group)
        .then_some(found)
}

/// Every contact, with the name of its address book and itself.
pub(super) fn people(library: &Library) -> impl Iterator<Item = (Found, Held, &Card)> {
    library
        .contacts()
        .into_iter()
        .filter(|(_, card)| card.kind() != Kind::Group)
        .filter_map(|(found, card)| Some((found.clone(), held_at(library, &found)?, card)))
}

pub(super) fn contact(
    library: &Library,
    names: &Names,
    reference: &Ref<Contact>,
    limits: &Limits,
) -> Result<Found, Refusal> {
    names
        .find(library, reference)
        .filter(|found| covers(limits, &library.books[found.book].info))
        .ok_or_else(no_contact)
}

/// A removed contact that is still kept.
pub(super) struct Kept {
    pub book: usize,
    pub held: Held,
    pub href: String,
    pub data: String,
    pub card: Card,
}

pub(super) fn kept(library: &Library, limits: &Limits) -> Vec<Kept> {
    library
        .trash
        .all()
        .into_iter()
        .filter_map(|removed| {
            let book = library.book_index(&removed.collection)?;
            let kept = &library.books[book];
            let info = &kept.info;
            let card = parse_cards(&removed.data).cards.into_iter().next()?;
            let is_gone = kept.find(card.uid()).is_none()
                && !kept.cards.iter().any(|stored| {
                    stored.href == removed.href && stored.pending != Some(Pending::Delete)
                });
            let restorable = !info.read_only && covers(limits, info) && !card.uid().is_empty();
            (restorable && is_gone).then(|| Kept {
                book,
                held: Held {
                    book: info.id.clone(),
                    uid: card.uid().to_owned(),
                },
                href: removed.href,
                data: removed.data,
                card,
            })
        })
        .collect()
}

fn line(text: &str) -> Option<Name> {
    let line = Name::new(text.trim());
    (!line.as_str().is_empty()).then_some(line)
}

fn png(photo: &Photo) -> Option<Picture> {
    converted(photo)
        .inspect_err(|error| tracing::warn!("cannot give the photo of a contact: {error}"))
        .ok()
        .flatten()
}

fn converted(photo: &Photo) -> Result<Option<Picture>, Box<dyn std::error::Error>> {
    let dimensions = image::ImageReader::new(Cursor::new(&photo.bytes))
        .with_guessed_format()?
        .into_dimensions()?;
    if u64::from(dimensions.0) * u64::from(dimensions.1) > MAX_PHOTO_PIXELS {
        return Ok(None);
    }
    let picture = image::load_from_memory(&photo.bytes)?;
    let mut bytes = Cursor::new(Vec::new());
    picture.write_to(&mut bytes, image::ImageFormat::Png)?;
    let memory = rustix::fs::memfd_create(PHOTO, rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = std::fs::File::from(memory);
    file.write_all(bytes.get_ref())?;
    file.seek(SeekFrom::Start(0))?;
    Ok(Some(Picture(file.into())))
}

pub(super) fn thing(
    library: &Library,
    names: &Names,
    book: usize,
    card: &Card,
    wanted: &Wanted,
) -> Contact {
    let info = &library.books[book].info;
    let details = card.details();
    let held = Held {
        book: info.id.clone(),
        uid: card.uid().to_owned(),
    };
    let groups: Vec<Ref<Group>> = groups_of(library, book, &details, card.uid())
        .iter()
        .take(100)
        .map(|name| names.group(&info.id, name))
        .collect();
    let emails = details
        .emails
        .iter()
        .filter(|email| !email.value.contains(char::is_control) && email.value.contains('@'))
        .take(100)
        .map(|email| Address(email.value.clone()))
        .collect();
    let name = Name::new(&display_name(&details));
    Contact {
        reference: names.contact(&held),
        title: name.clone(),
        name: Some(name),
        nickname: line(&details.nickname),
        related: line(&details.related.join(", ")),
        emails: Some(List(emails)),
        phones: Some(List(
            details
                .phones
                .iter()
                .take(100)
                .map(|phone| phone.value.as_str().into())
                .collect(),
        )),
        addresses: Some(List(
            details
                .addresses
                .iter()
                .take(100)
                .map(|address| address_text(address).into())
                .collect(),
        )),
        organisation: line(&details.organisation),
        job_title: line(&details.title),
        birthday: details.birthday.and_then(|birthday| {
            Date::new(birthday.year.unwrap_or(0), birthday.month, birthday.day).ok()
        }),
        note: (!details.note.is_empty()).then(|| Text::from(details.note.as_str())),
        address_book: Some(book_ref(info)),
        groups: Some(List(groups)),
        photo: match wanted.has(PHOTO) {
            true => card.contact().photo.as_ref().and_then(png),
            false => None,
        },
    }
}

/// The contact as text that is the same as long as it means the same.
pub(super) fn meaning(library: &Library, book: usize, card: &Card) -> String {
    let details = card.contact();
    let groups = groups_of(library, book, &details, card.uid());
    let Details { photo, .. } = &details;
    let picture = photo.as_ref().map(|photo| photo.bytes.len());
    format!("{:?} {picture:?} {groups:?}", card.details())
}

impl Contacts {
    pub fn open(program: Arc<dyn Program>) -> Result<Self, Refusal> {
        let names = Names::open().map_err(|error| Refusal::unavailable(error.to_string()))?;
        Ok(Self {
            program,
            names: Arc::new(names),
        })
    }

    /// Reads the address books.
    pub(super) fn read<R: Send + 'static>(
        &self,
        work: impl FnOnce(&Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        with(|service| match service {
            Some(service) => work(&service.library),
            None => there(move |library| work(library), |work| self.program.read(work)),
        })
    }

    /// Changes contacts, of which none may be being edited.
    pub(super) fn change<R: Send + 'static>(
        &self,
        held: Vec<Held>,
        work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    ) -> Result<R, Refusal> {
        let saved = move |library: &mut Library| {
            library.take_unsaved();
            let done = work(library);
            match library.take_unsaved() {
                None => done,
                Some(error) => Err(Refusal::failed(error)),
            }
        };
        with(|service| {
            let Some(service) = service else {
                return there(saved, |work| self.program.change(held, work));
            };
            let done = saved(&mut service.library);
            match done.is_ok() {
                true => service.push(),
                false => service.library.read_again(),
            }
            done
        })
    }

    fn is_there(&self, contact: &Ref<Contact>) -> Result<bool, Refusal> {
        let (names, contact) = (Arc::clone(&self.names), contact.clone());
        self.read(move |library| Ok(names.find(library, &contact).is_some()))
    }

    fn those(&self, contacts: &Refs<Contact>, there: bool) -> Result<Vec<Ref<Contact>>, Refusal> {
        let mut found = Vec::new();
        for contact in &contacts.0 {
            if self.is_there(contact)? == there {
                found.push(contact.clone());
            }
        }
        Ok(found)
    }
}

fn with<R>(work: impl FnOnce(Option<&mut Service>) -> Result<R, Refusal>) -> Result<R, Refusal> {
    KEEPER
        .with(work)
        .map_err(|error| Refusal::unavailable(error.to_string()))?
}

fn there<R: Send + 'static>(
    work: impl FnOnce(&mut Library) -> Result<R, Refusal> + Send + 'static,
    program: impl FnOnce(Work) -> Result<(), Refusal>,
) -> Result<R, Refusal> {
    let (answer, answered) = std::sync::mpsc::channel();
    program(Box::new(move |library| {
        let done = work(library);
        let succeeded = done.is_ok();
        let _ = answer.send(done);
        succeeded
    }))?;
    answered
        .recv()
        .map_err(|_| Refusal::unavailable(tr!("Contacts is closing")))?
}

impl Store for Contacts {
    fn look(&self, reference: &str, _properties: &[String]) -> Result<String, Refusal> {
        let reference = Ref::<Contact>::parse(reference).ok_or_else(no_contact)?;
        let names = Arc::clone(&self.names);
        self.read(move |library| {
            let found = names.find(library, &reference).ok_or_else(no_contact)?;
            let card = library.card(&found).ok_or_else(no_contact)?;
            Ok(meaning(library, found.book, card))
        })
    }

    fn recover(&self, undo: Undo) -> Result<Option<Undo>, Refusal> {
        if let Some(trash) = undo.arguments::<Trash>() {
            let made = self.those(&trash.contacts, true)?;
            return remaining(undo, made, trash.contacts.0.len(), |contacts| Trash {
                contacts,
            });
        }
        if let Some(restore) = undo.arguments::<Restore>() {
            let removed = self.those(&restore.contacts, false)?;
            return remaining(undo, removed, restore.contacts.0.len(), |contacts| {
                Restore { contacts }
            });
        }
        let Some(earlier) = undo.arguments::<PutBack>() else {
            return Ok(None);
        };
        let names = Arc::clone(&self.names);
        let changed = self.read(move |library| {
            let found = names
                .find(library, &earlier.contact)
                .ok_or_else(no_contact)?;
            let card = library.card(&found).ok_or_else(no_contact)?;
            let before = super::perform::parsed(&earlier.earlier.0)?;
            let mut groups: Vec<String> = earlier.groups.0.into_iter().map(|it| it.0).collect();
            groups.sort();
            let mut now = groups_of(library, found.book, &card.details(), card.uid());
            now.sort();
            Ok(card.contact() != before.contact() || now != groups)
        })?;
        Ok(changed.then_some(undo))
    }
}

fn remaining<I: bande_intents::Intent>(
    undo: Undo,
    left: Vec<Ref<Contact>>,
    all: usize,
    intent: impl FnOnce(Refs<Contact>) -> I,
) -> Result<Option<Undo>, Refusal> {
    if left.is_empty() {
        return Ok(None);
    }
    if left.len() == all {
        return Ok(Some(undo));
    }
    let touched = left.clone();
    let undo = Undo::by(intent(Refs(left)))?;
    Ok(Some(touched.iter().fold(undo, |undo, contact| {
        undo.touching(contact, &super::perform::EVERYTHING)
    })))
}

impl Describe<Contact> for Contacts {
    fn describe(
        &self,
        reference: &Ref<Contact>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Contact, Refusal> {
        let (names, reference, limits) =
            (Arc::clone(&self.names), reference.clone(), limits.clone());
        let wanted = match wanted.has(PHOTO) {
            true => Wanted::of(&[PHOTO]),
            false => Wanted::default(),
        };
        self.read(
            move |library| match contact(library, &names, &reference, &limits) {
                Ok(found) => {
                    let card = library.card(&found).ok_or_else(no_contact)?;
                    Ok(thing(library, &names, found.book, card, &wanted))
                }
                Err(_) => {
                    let kept = kept(library, &limits)
                        .into_iter()
                        .find(|kept| names.contact(&kept.held) == reference)
                        .ok_or_else(no_contact)?;
                    Ok(thing(library, &names, kept.book, &kept.card, &wanted))
                }
            },
        )
    }
}

impl Describe<AddressBook> for Contacts {
    fn describe(
        &self,
        book: &Ref<AddressBook>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<AddressBook, Refusal> {
        let (book, limits) = (book.clone(), limits.clone());
        self.read(move |library| {
            let index = book_of(library, &book, &limits)?;
            let info = &library.books[index].info;
            let name = Name::new(&book_name(library, info));
            Ok(AddressBook {
                reference: book_ref(info),
                title: name.clone(),
                name: Some(name),
                shared: Some(info.shared),
            })
        })
    }
}

impl Describe<Group> for Contacts {
    fn describe(
        &self,
        group: &Ref<Group>,
        _wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Group, Refusal> {
        let (names, group, limits) = (Arc::clone(&self.names), group.clone(), limits.clone());
        self.read(move |library| {
            let (book, name) = names.find_group(library, &group).ok_or_else(no_group)?;
            let info = &library.books[book].info;
            if !covers(&limits, info) {
                return Err(no_group());
            }
            let name = Name::new(&name);
            Ok(Group {
                reference: group,
                title: name.clone(),
                name: Some(name),
                address_book: Some(book_ref(info)),
            })
        })
    }
}
