//! WebDAV for CalDAV (RFC 4791) and CardDAV (RFC 6352): HTTP with Basic and Digest sign-in
//! over TLS only, multistatus XML, discovery (RFC 6764), offline sync with `sync-collection`
//! (RFC 6578) or etags, and account offers between the apps that speak them: Calendar, Contacts
//! and Tasks.

mod carddav;
mod client;
mod http;
mod keeper;
pub mod offer;
mod store;
mod sync;
mod trash;
pub mod xml;

pub use carddav::{FoundAddressBooks, RemoteAddressBook};
pub use client::{
    Client, Component, Delta, Discovered, Precondition, RemoteCalendar, Resource, Service,
    candidates, mail_address,
};
pub use http::{Credentials, Error, Response, join, same_resource};
pub use keeper::{Keeper, Kept, Lock};
pub use store::{References, href_for, new_uid, read_or_set_aside};
pub use sync::{
    Applied, Cached, Conflict, KeptCopy, Local, Offline, Outcome, Pending, Refused, Sent, Synced,
    Upsert, merge, sync_collection, sync_named,
};
pub use trash::{Removed, Trash};
