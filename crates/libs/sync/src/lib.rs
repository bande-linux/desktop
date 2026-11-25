//! Keeps a folder on this computer and one on a server the same. Nothing is overwritten or deleted
//! that was not seen, in that version, by the last sync.

mod backend;
mod brake;
pub mod compare;
mod disk;
mod folder;
mod model;
mod names;
mod pair;
mod run;
mod server;
mod store;
mod watch;

pub use backend::{Backend, Capabilities, Condition, Meta};
pub use brake::Brake;
pub use disk::{Disk, Listed, Staged};
pub use folder::{Folder, FolderBackend, Refusal, refusal};
pub use model::{Digest, Fault, Here, OWN, Result, Stamp, There, Version};
pub use names::{label, left_out};
pub use pair::{Answer, Held, Keep, Look, Pair, Preview, Report, Settings, State, Stop, new_id};
pub use server::Turn;
pub use store::{Conflict, Event, Place, Store};
pub use watch::Watch;
