mod declared;
mod find;
mod perform;
mod send;
mod server;
mod store;

use std::sync::Arc;

use bande_intents::{Domain, Owner};

use declared::{
    Archive, Attachment, CancelSend, CreateDraft, CreateFiles, CreateForward, CreateReply, Draft,
    Find, FindDraft, FindMailbox, FindThread, Get, GetDraft, MarkBack, Message, Move, MoveBack,
    Open, OpenDraft, PutBackDraft, Restore, RestoreDraft, Send, Trash, TrashDraft, Update,
    UpdateDraft,
};
pub use store::{MESSAGE, Program, put_back_held};

use store::Post;

const BUS: &str = "org.bande.Mail";
const PROGRAM: &str = "/usr/bin/bande-mail";
const DOMAIN: &str = "mail";

/// The argument that shows the draft whose token follows it.
pub const SHOW_DRAFT: &str = "--draft=";
/// The argument that shows the message whose token follows it, without loading anything.
pub const SHOW_MESSAGE: &str = "--message=";

/// The mail domain, over the offline store and the drafts of this computer, with `program` the
/// windows that show them.
pub fn owner(program: impl Program) -> Owner {
    let program: Arc<dyn Program> = Arc::new(program);
    Owner::new(BUS, PROGRAM).with(
        Domain::new(move |connection| Post::open(Arc::clone(&program), connection))
            .find::<Find>()
            .get::<Get, Message>()
            .find::<FindThread>()
            .find::<FindMailbox>()
            .find::<FindDraft>()
            .get::<GetDraft, Draft>()
            .thing::<Attachment>()
            .perform::<CreateDraft>()
            .perform::<UpdateDraft>()
            .perform::<TrashDraft>()
            .perform::<RestoreDraft>()
            .perform::<CreateReply>()
            .perform::<CreateForward>()
            .perform::<Archive>()
            .perform::<Move>()
            .perform::<Trash>()
            .perform::<Restore>()
            .perform::<Update>()
            .perform::<Open>()
            .perform::<OpenDraft>()
            .perform::<Send>()
            .perform::<CancelSend>()
            .perform::<CreateFiles>()
            .private::<PutBackDraft>()
            .private::<MoveBack>()
            .private::<MarkBack>()
            .files(),
    )
}
