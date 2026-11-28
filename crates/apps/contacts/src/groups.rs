use std::collections::{BTreeSet, HashMap};

use bande_address_book::store::{Found, Library};
use bande_address_book::vcard::{Address, Card, Contact, Kind, display_name};
use bande_fs::natural_order;

pub fn address_text(address: &Address) -> String {
    let city = [address.code.trim(), address.locality.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    [
        address.street.trim(),
        city.as_str(),
        address.region.trim(),
        address.country.trim(),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

pub fn href_of(library: &Library, book: usize, card: usize) -> Option<String> {
    Some(library.books.get(book)?.cards.get(card)?.href.clone())
}

fn normalised(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// The groups of the contact with `uid` in `book`: the group cards that list it, and its
/// `CATEGORIES`.
pub fn groups_of(library: &Library, book: usize, contact: &Contact, uid: &str) -> Vec<String> {
    let mut groups: BTreeSet<String> = contact.categories.iter().cloned().collect();
    if let Some(book) = library.books.get(book) {
        for card in book.cards.iter().filter_map(|stored| stored.shown()) {
            if card.kind() == Kind::Group && card.members().iter().any(|member| member == uid) {
                groups.insert(display_name(&card.details()));
            }
        }
    }
    in_order(groups)
}

fn in_order(names: BTreeSet<String>) -> Vec<String> {
    let mut names: Vec<String> = names.into_iter().filter(|name| !name.is_empty()).collect();
    names.sort_by(|a, b| natural_order(a, b));
    names
}

/// The names of the group cards in `book`, and the `CATEGORIES` of its contacts.
pub fn named_groups(library: &Library, book: usize) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut cards = BTreeSet::new();
    let mut categories = BTreeSet::new();
    if let Some(book) = library.books.get(book) {
        for card in book.cards.iter().filter_map(|stored| stored.shown()) {
            match card.kind() {
                Kind::Group => {
                    cards.insert(display_name(&card.details()));
                }
                _ => categories.extend(card.details().categories),
            }
        }
    }
    (cards, categories)
}

pub fn book_groups(library: &Library, book: usize) -> Vec<String> {
    let (cards, categories) = named_groups(library, book);
    in_order(cards.union(&categories).cloned().collect())
}

pub fn group_cards(library: &Library, book: usize) -> Vec<(usize, Card)> {
    library.books[book]
        .cards
        .iter()
        .enumerate()
        .filter_map(|(index, stored)| {
            stored
                .shown()
                .filter(|card| card.kind() == Kind::Group)
                .map(|card| (index, card.clone()))
        })
        .collect()
}

/// Puts the contact with `uid` in exactly `groups` when the book keeps group cards; gives the
/// addresses of the cards it changed, and what they were.
pub fn set_groups(
    library: &mut Library,
    book: usize,
    uid: &str,
    groups: &[String],
) -> Vec<(String, Option<String>)> {
    let mut changed = Vec::new();
    if !library.books[book].uses_group_cards() {
        return changed;
    }
    let names = book_groups(library, book);
    for (index, mut card) in group_cards(library, book) {
        let name = display_name(&card.details());
        let mut members = card.members();
        let wanted = groups.contains(&name);
        let has = members.iter().any(|member| member == uid);
        if wanted == has {
            continue;
        }
        match wanted {
            true => members.push(uid.to_owned()),
            false => members.retain(|member| member != uid),
        }
        card.set_members(&members);
        let stored = &library.books[book].cards[index];
        changed.push((stored.href.clone(), Some(stored.data.clone())));
        library.put_card(book, card);
    }
    for group in groups.iter().filter(|group| !names.contains(group)) {
        let mut card = Card::new_group(&bande_dav::new_uid(), group);
        card.set_members(&[uid.to_owned()]);
        if let Some(index) = library.put_card(book, card)
            && let Some(href) = href_of(library, book, index)
        {
            changed.push((href, None));
        }
    }
    changed
}

/// What a contact keeps in `CATEGORIES` when it is in `groups`: not those that are group cards.
pub fn categories(
    library: &Library,
    book: usize,
    before: &Contact,
    groups: &[String],
) -> Vec<String> {
    let mut categories = groups.to_vec();
    if library.books[book].uses_group_cards() {
        let (cards, named) = named_groups(library, book);
        categories.retain(|group| {
            before.categories.contains(group) || (named.contains(group) && !cards.contains(group))
        });
    }
    categories
}

/// The contacts of each writable book that look like one person: the same name, or an
/// address in common.
pub fn duplicates(library: &Library) -> Vec<Vec<Found>> {
    let mut sets: Vec<Vec<Found>> = Vec::new();
    for book in 0..library.books.len() {
        if library.books[book].info.read_only {
            continue;
        }
        let people: Vec<(Found, Contact)> = library
            .contacts()
            .into_iter()
            .filter(|(found, card)| found.book == book && card.kind() == Kind::Individual)
            .map(|(found, card)| (found, card.details()))
            .collect();
        let mut parent: Vec<usize> = (0..people.len()).collect();
        fn root(parent: &mut [usize], mut at: usize) -> usize {
            while parent[at] != at {
                parent[at] = parent[parent[at]];
                at = parent[at];
            }
            at
        }
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (index, (_, contact)) in people.iter().enumerate() {
            let name = normalised(&display_name(contact));
            let keys = std::iter::once(format!("name:{name}"))
                .filter(|_| !name.is_empty())
                .chain(
                    contact
                        .emails
                        .iter()
                        .map(|email| format!("email:{}", email.value.to_lowercase())),
                );
            for key in keys {
                match seen.get(&key) {
                    Some(&other) => {
                        let (a, b) = (root(&mut parent, index), root(&mut parent, other));
                        parent[a] = b;
                    }
                    None => {
                        seen.insert(key, index);
                    }
                }
            }
        }
        let mut groups: HashMap<usize, Vec<Found>> = HashMap::new();
        for (index, (found, _)) in people.iter().enumerate() {
            groups
                .entry(root(&mut parent, index))
                .or_default()
                .push(found.clone());
        }
        sets.extend(groups.into_values().filter(|set| set.len() > 1));
    }
    sets
}
