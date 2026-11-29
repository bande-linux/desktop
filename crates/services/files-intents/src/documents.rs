use std::path::Path;

use bande_content::{Reading, read_document};
use bande_intents::{
    Describe, Intent, Limits, List, Ref, Refusal, RichText, SHOWN_TEXT, Text, Thing, Wanted,
};
use bande_l10n::{text, tr};
use bande_rich_text::{Builder, ListMarker, ParagraphAttributes, TextAttributes, markdown};
use rustix::fs::OFlags;

use crate::look::shortened;
use crate::opening::opened;
use crate::reach::{Scope, no_file};
use crate::store::Files;

const DOMAIN: &str = "documents";
const READ: [&str; 6] = ["title", "text", "author", "outline", "pages", "words"];

/// A document, which is a file: text, Markdown, RTF, HTML, PDF, EPUB, OpenDocument or Office
/// Open XML.
#[derive(Thing)]
#[thing(id = "documents.document", title = text!("Document"), view_of = ["files.file"])]
pub struct Document {
    pub reference: Ref<Self>,
    /// The title it gives itself, else its file's name.
    #[thing(find, foreign)]
    pub title: Text<1024>,
    #[thing(foreign, content)]
    pub text: Option<Text<SHOWN_TEXT>>,
    #[thing(foreign)]
    pub author: Option<Text<1024>>,
    #[thing(foreign)]
    pub outline: Option<RichText>,
    pub pages: Option<i64>,
    pub words: Option<i64>,
}

/// Get the text of a document and what it says of itself.
#[derive(Intent)]
#[intent(id = "documents.get", title = text!("Get Document"), effects = [Read, ReadForeign])]
pub struct Get {
    pub document: Ref<Document>,
    pub properties: List<Text<64>, 8>,
}

fn outline(headings: &[(u8, String)]) -> RichText {
    let mut built = Builder::default();
    for (level, title) in headings {
        *built.paragraph() = ParagraphAttributes {
            list: Some(ListMarker::Bullet),
            level: *level,
            ..ParagraphAttributes::default()
        };
        built.text(title, &TextAttributes::default());
        built.line_break();
    }
    RichText(markdown::write_sanitised(&built.finish()))
}

impl Describe<Document> for Files {
    fn describe(
        &self,
        document: &Ref<Document>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<Document, Refusal> {
        let file = Ref::parse(document.as_str()).ok_or_else(no_file)?;
        let reached = self.reach(&file, &Scope::new(limits, DOMAIN))?;
        let name = reached.shown_name();
        let reading = Reading::document(Path::new(&name))
            .filter(|_| reached.at.metadata.is_file() && reached.trashed.is_none())
            .ok_or_else(|| Refusal::conflict(tr!("This is not a document")))?;
        let facts = match READ.iter().any(|property| wanted.has(property)) {
            true => {
                let file = opened(&reached.at, OFlags::NONBLOCK)?;
                let read = read_document(file, reading, SHOWN_TEXT + char::MAX_LEN_UTF8);
                Some(read.ok_or_else(|| Refusal::failed(tr!("The document cannot be read")))?)
            }
            false => None,
        };
        let title = facts.as_ref().and_then(|facts| facts.title.clone());
        let number = |count: u64| i64::try_from(count).unwrap_or(i64::MAX);
        let (mut text, mut author, mut headings, mut pages, mut words) =
            (None, None, None, None, None);
        if let Some(facts) = facts {
            text = Some(facts.text.into());
            author = facts.author.map(shortened);
            headings = (!facts.outline.is_empty()).then(|| outline(&facts.outline));
            pages = facts.pages.map(i64::from);
            words = Some(number(facts.words));
        }
        Ok(Document {
            reference: document.clone(),
            title: shortened(title.unwrap_or(name)),
            text,
            author,
            outline: headings,
            pages,
            words,
        })
    }
}
