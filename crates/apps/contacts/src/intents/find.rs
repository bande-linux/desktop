use std::sync::Arc;

use bande_address_book::vcard::{Card, Contact as Details, display_name, sort_key};
use bande_fs::natural_order;
use bande_intents::{Find, Found, IN_SET, Limits, Refusal};
use jiff::civil::Date;

use super::declared::{
    AddressBook, Contact, Find as FindContacts, FindAddressBook, FindGroup, Group,
};
use super::store::{Contacts, Held, book_name, book_of, book_ref, covers, kept, no_group, people};
use crate::groups::{address_text, book_groups, duplicates, groups_of};

fn words(text: Option<String>) -> Vec<String> {
    text.unwrap_or_default()
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn matches(words: &[String], texts: &[String]) -> bool {
    words
        .iter()
        .all(|word| texts.iter().any(|text| text.contains(word)))
}

fn texts(details: &Details) -> Vec<String> {
    [
        display_name(details),
        details.name.given.clone(),
        details.name.family.clone(),
        details.nickname.clone(),
        details.organisation.clone(),
    ]
    .into_iter()
    .chain(details.related.iter().cloned())
    .chain(details.emails.iter().map(|email| email.value.clone()))
    .chain(details.addresses.iter().map(address_text))
    .chain(details.phones.iter().flat_map(|phone| {
        let digits = phone.value.chars().filter(char::is_ascii_digit).collect();
        [phone.value.clone(), digits]
    }))
    .map(|text| text.to_lowercase())
    .collect()
}

fn in_year(day: Date) -> (i8, i8) {
    (day.month(), day.day())
}

impl FindContacts {
    fn has_birthday(&self, details: &Details) -> bool {
        let (after, before) = (
            self.birthday_after.map(in_year),
            self.birthday_before.map(in_year),
        );
        if after.is_none() && before.is_none() {
            return true;
        }
        let Some(birthday) = details.birthday else {
            return false;
        };
        let day = (birthday.month, birthday.day);
        match (after, before) {
            (Some(after), Some(before)) if after > before => day >= after || day < before,
            (after, before) => {
                after.is_none_or(|after| day >= after) && before.is_none_or(|before| day < before)
            }
        }
    }

    fn fits(&self, words: &[String], card: &Card) -> Option<String> {
        let details = card.details();
        (self.has_birthday(&details) && matches(words, &texts(&details)))
            .then(|| sort_key(&details))
    }
}

impl Find<Contacts> for FindContacts {
    type Thing = Contact;

    fn find(self, owner: &Contacts, limits: &Limits) -> Result<Found<Contact>, Refusal> {
        let words = words(self.text.as_ref().map(|text| text.0.clone()));
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            let book = match &self.address_book {
                Some(book) => Some(book_of(library, book, &limits)?),
                None => None,
            };
            let group = match &self.group {
                Some(group) => Some(
                    names
                        .find_group(library, group)
                        .filter(|(book, _)| covers(&limits, &library.books[*book].info))
                        .ok_or_else(no_group)?,
                ),
                None => None,
            };
            let is_twice = match self.duplicates {
                true => Some(duplicates(library).concat()),
                false => None,
            };
            let within = |index: usize| book.is_none_or(|book| book == index);
            let mut found: Vec<(String, Held)> = match self.trash {
                true => kept(library, &limits)
                    .into_iter()
                    .filter(|kept| within(kept.book) && group.is_none() && is_twice.is_none())
                    .filter_map(|kept| Some((self.fits(&words, &kept.card)?, kept.held)))
                    .collect(),
                false => people(library)
                    .filter(|(found, ..)| {
                        within(found.book) && covers(&limits, &library.books[found.book].info)
                    })
                    .filter(|(found, ..)| {
                        is_twice
                            .as_ref()
                            .is_none_or(|is_twice| is_twice.contains(found))
                    })
                    .filter(|(found, _, card)| {
                        group.as_ref().is_none_or(|(book, name)| {
                            *book == found.book
                                && groups_of(library, *book, &card.details(), card.uid())
                                    .contains(name)
                        })
                    })
                    .filter_map(|(_, held, card)| Some((self.fits(&words, card)?, held)))
                    .collect(),
            };
            found.sort_by(|a, b| natural_order(&a.0, &b.0));
            Ok(Found::new(
                found
                    .iter()
                    .take(IN_SET + 1)
                    .map(|(_, held)| names.contact(held))
                    .collect(),
            ))
        })
    }
}

impl Find<Contacts> for FindAddressBook {
    type Thing = AddressBook;

    fn find(self, owner: &Contacts, limits: &Limits) -> Result<Found<AddressBook>, Refusal> {
        let words = words(self.text.map(|text| text.0));
        let limits = limits.clone();
        owner.read(move |library| {
            Ok(Found::new(
                library
                    .books
                    .iter()
                    .map(|book| &book.info)
                    .filter(|info| covers(&limits, info))
                    .filter(|info| matches(&words, &[book_name(library, info).to_lowercase()]))
                    .map(book_ref)
                    .collect(),
            ))
        })
    }
}

impl Find<Contacts> for FindGroup {
    type Thing = Group;

    fn find(self, owner: &Contacts, limits: &Limits) -> Result<Found<Group>, Refusal> {
        let words = words(self.text.map(|text| text.0));
        let (names, limits) = (Arc::clone(&owner.names), limits.clone());
        owner.read(move |library| {
            Ok(Found::new(
                library
                    .books
                    .iter()
                    .enumerate()
                    .filter(|(_, book)| covers(&limits, &book.info))
                    .flat_map(|(index, book)| {
                        book_groups(library, index)
                            .into_iter()
                            .map(move |name| (&book.info, name))
                    })
                    .filter(|(_, name)| matches(&words, &[name.to_lowercase()]))
                    .map(|(info, name)| names.group(&info.id, &name))
                    .collect(),
            ))
        })
    }
}
