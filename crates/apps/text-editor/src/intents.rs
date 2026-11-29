use bande_intents::{Intent, Ref, Referent, RichText, Text, Words};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Words)]
pub enum Format {
    Txt,
    Md,
    Rtf,
    Odt,
    Docx,
}

/// Write a new document in a folder.
#[derive(Intent)]
#[intent(id = "documents.create", title = text!("New Document"), effects = [Change, Send], undo)]
pub struct Create {
    /// Its file's name; the format's extension is added when it has none.
    pub name: Text<255>,
    pub within: Ref<File>,
    /// That of the name's extension, else Markdown.
    pub format: Option<Format>,
    /// A heading starts a section.
    pub body: Option<RichText>,
}

/// Add text at the end of a document.
#[derive(Intent)]
#[intent(id = "documents.append", title = text!("Add to Document"), effects = [Change, Send], undo)]
pub struct Append {
    pub document: Ref<Document>,
    pub body: RichText,
}

/// Replace every place a document has some text, keeping how it looks.
#[derive(Intent)]
#[intent(
    id = "documents.update",
    title = text!("Change Document"),
    effects = [Change, Send, ReadForeign],
    undo
)]
pub struct Update {
    pub document: Ref<Document>,
    /// One line, matched as it is written.
    pub find: Text<256>,
    /// One line.
    pub replace: Text<1024>,
}

#[derive(Intent)]
#[intent(id = "documents.put_back", title = text!("Change Document"), effects = [Change, Send])]
pub struct PutBack {
    pub document: Ref<Document>,
    /// The earlier content, in base64.
    pub earlier: Text<EARLIER>,
}
