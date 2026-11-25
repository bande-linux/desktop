use bande_intents::{Address, Intent, List, Name, Picture, Ref, Refs, Text, Thing};
use bande_l10n::text;
use jiff::civil::Date;

/// The most bytes of a contact as an address book stores it.
pub const DATA: usize = 16 * 1024 * 1024;

/// A person or an organisation.
#[derive(Thing)]
#[thing(id = "contacts.contact", title = text!("Contact"))]
pub struct Contact {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    pub nickname: Option<Name>,
    /// The people it is related to.
    pub related: Option<Name>,
    #[thing(find)]
    pub emails: Option<List<Address, 100>>,
    pub phones: Option<List<Text<255>, 100>>,
    pub addresses: Option<List<Text<1024>, 100>>,
    pub organisation: Option<Name>,
    pub job_title: Option<Name>,
    /// In the year 0000 when the year is not known.
    pub birthday: Option<Date>,
    #[thing(foreign, content)]
    pub note: Option<Text<65536>>,
    pub address_book: Option<Ref<AddressBook>>,
    pub groups: Option<List<Ref<Group>, 100>>,
    #[thing(content)]
    pub photo: Option<Picture>,
}

/// An address book.
#[derive(Thing)]
#[thing(id = "contacts.address_book", title = text!("Address Book"))]
pub struct AddressBook {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub shared: Option<bool>,
}

/// A group of contacts.
#[derive(Thing)]
#[thing(id = "contacts.group", title = text!("Group"))]
pub struct Group {
    pub reference: Ref<Self>,
    pub title: Name,
    #[thing(find)]
    pub name: Option<Name>,
    #[thing(find)]
    pub address_book: Option<Ref<AddressBook>>,
}

/// Find contacts by their names, nicknames, relations, organisations, addresses and numbers.
#[derive(Intent)]
#[intent(id = "contacts.find", title = text!("Find Contacts"), effects = [Read])]
pub struct Find {
    /// Words; every contact when absent.
    pub text: Option<Text<256>>,
    pub address_book: Option<Ref<AddressBook>>,
    pub group: Option<Ref<Group>>,
    /// A month and a day; the year does not matter.
    pub birthday_after: Option<Date>,
    /// A month and a day; the year does not matter.
    pub birthday_before: Option<Date>,
    /// Those that look like one person twice.
    pub duplicates: bool,
    /// Those that were removed and can be brought back.
    pub trash: bool,
    /// The one selected in the window.
    pub current: bool,
}

/// Get properties of contacts.
#[derive(Intent)]
#[intent(id = "contacts.get", title = text!("Get Contacts"), effects = [Read, ReadForeign])]
pub struct Get {
    pub contacts: Refs<Contact>,
    pub properties: List<Text<64>, 32>,
}

/// Find address books.
#[derive(Intent)]
#[intent(
    id = "contacts.find_address_book",
    title = text!("Find Address Books"),
    effects = [Read]
)]
pub struct FindAddressBook {
    /// Words of their names; every address book when absent.
    pub text: Option<Text<256>>,
}

/// Find groups of contacts.
#[derive(Intent)]
#[intent(id = "contacts.find_group", title = text!("Find Groups"), effects = [Read])]
pub struct FindGroup {
    /// Words of their names; every group when absent.
    pub text: Option<Text<256>>,
}

/// Make a contact.
#[derive(Intent)]
#[intent(
    id = "contacts.create",
    title = text!("Create Contact"),
    effects = [Change, Send, Disrupt],
    undo
)]
pub struct Create {
    pub name: Text<255>,
    pub nickname: Option<Text<255>>,
    /// The people it is related to, separated by commas.
    pub related: Option<Text<1024>>,
    pub emails: List<Address, 100>,
    pub phones: List<Text<255>, 100>,
    pub addresses: List<Text<1024>, 100>,
    pub organisation: Option<Text<255>>,
    pub job_title: Option<Text<255>>,
    /// In the year 0000 when the year is not known.
    pub birthday: Option<Date>,
    pub note: Option<Text<65536>>,
    pub groups: List<Ref<Group>, 100>,
    /// The one on this computer when absent.
    pub address_book: Option<Ref<AddressBook>>,
}

/// Change a contact.
#[derive(Intent)]
#[intent(
    id = "contacts.update",
    title = text!("Change Contact"),
    effects = [Change, Send, Disrupt],
    undo
)]
pub struct Update {
    pub contact: Ref<Contact>,
    pub name: Option<Text<255>>,
    pub nickname: Option<Text<255>>,
    /// The people it is related to, separated by commas.
    pub related: Option<Text<1024>>,
    pub emails: Option<List<Address, 100>>,
    pub phones: Option<List<Text<255>, 100>>,
    pub addresses: Option<List<Text<1024>, 100>>,
    pub organisation: Option<Text<255>>,
    pub job_title: Option<Text<255>>,
    /// In the year 0000 when the year is not known.
    pub birthday: Option<Date>,
    pub note: Option<Text<65536>>,
    pub groups: Option<List<Ref<Group>, 100>>,
}

/// Remove contacts.
#[derive(Intent)]
#[intent(
    id = "contacts.trash",
    title = text!("Remove Contacts"),
    effects = [Change, Send, Disrupt],
    undo
)]
pub struct Trash {
    pub contacts: Refs<Contact>,
}

/// Bring removed contacts back.
#[derive(Intent)]
#[intent(
    id = "contacts.restore",
    title = text!("Bring Back Contacts"),
    effects = [Change, Send, Disrupt],
    undo
)]
pub struct Restore {
    pub contacts: Refs<Contact>,
}

/// Show a contact to the person.
#[derive(Intent)]
#[intent(
    id = "contacts.open",
    title = text!("Show in Contacts"),
    effects = [Show],
    phrases = [phrase(text!("open {contact}"))]
)]
pub struct Open {
    pub contact: Ref<Contact>,
}

#[derive(Intent)]
#[intent(
    id = "contacts.put_back",
    title = text!("Change Contact"),
    effects = [Change, Send, Disrupt]
)]
pub struct PutBack {
    pub contact: Ref<Contact>,
    pub earlier: Text<DATA>,
    pub groups: List<Text<1024>, 1000>,
}
