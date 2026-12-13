use bande_intents::{Between, Intent, List, Ref, Referent, Refs, Text};
use bande_l10n::text;

/// The most bytes of a document's earlier content in base64.
pub const EARLIER: usize = 700 << 20;

/// A folder or file.
pub struct File;

impl Referent for File {
    const TYPES: &'static [&'static str] = &["files.file"];
}

/// A document, which is a file.
pub struct Document;

impl Referent for Document {
    const TYPES: &'static [&'static str] = &["documents.document", "files.file"];
}

/// Make a new PDF of pages of PDF documents.
#[derive(Intent)]
#[intent(
    id = "documents.create_from_pages",
    title = text!("New PDF from Pages"),
    effects = [Change, Send],
    undo
)]
pub struct CreateFromPages {
    pub documents: Refs<Document>,
    /// In order: `3`, `2-5`, or `2:1-4` for pages of the second document; every page of every
    /// document when absent.
    pub pages: List<Text<32>, 1000>,
    /// Degrees clockwise, a multiple of 90: one for every page, or one for each item of `pages`.
    pub rotations: List<Between<-270, 270>, 1000>,
    /// Its file's name; `.pdf` is added when it has none.
    pub name: Text<255>,
    pub within: Ref<File>,
}

/// Fill in fields of a PDF form, keeping what was there as an earlier version inside the file.
#[derive(Intent)]
#[intent(
    id = "documents.update_form",
    title = text!("Fill In Form"),
    effects = [Change, Send, ReadForeign],
    undo
)]
pub struct UpdateForm {
    pub document: Ref<Document>,
    /// The fields' full names, as `documents.get` gives them.
    pub names: List<Text<512>, 500>,
    /// In the same order: text, an option, or `on` and `off` for a box.
    pub values: List<Text<4096>, 500>,
}

/// Show a document, at a page or where some text is.
#[derive(Intent)]
#[intent(id = "documents.open", title = text!("Open Document"), effects = [Show])]
pub struct Open {
    pub document: Ref<Document>,
    pub page: Option<Between<1, 100_000>>,
    pub text: Option<Text<256>>,
}

#[derive(Intent)]
#[intent(id = "documents.put_back", title = text!("Change Document"), effects = [Change, Send])]
pub struct PutBack {
    pub document: Ref<Document>,
    /// The earlier content, in base64.
    pub earlier: Text<EARLIER>,
}
