use std::borrow::Cow;
use std::io::{Cursor, Read};

use quick_xml::Reader;
use quick_xml::events::{BytesRef, BytesStart, Event};
use serde::{Deserialize, Serialize};
use zip::ZipArchive;

use crate::pdf::worker::{document_text, pdf_document};
use crate::{Block, html, markdown, rtf};

const MAX_PART_BYTES: u64 = 64 << 20;
const MAX_PARTS: usize = 4096;
const WORD_BREAKS: &[&[u8]] = &[
    b"p",
    b"h",
    b"h1",
    b"h2",
    b"h3",
    b"h4",
    b"h5",
    b"h6",
    b"br",
    b"tab",
    b"s",
    b"tr",
    b"td",
    b"th",
    b"tc",
    b"li",
    b"div",
    b"si",
    b"c",
    b"title",
    b"list-item",
    b"table-cell",
];

/// What is known of a document: its text, as much as was asked, and what it says of itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DocumentFacts {
    pub text: String,
    pub title: Option<String>,
    pub author: Option<String>,
    pub pages: Option<u32>,
    pub words: u64,
    /// Its headings, each with its level from 0.
    pub outline: Vec<(u8, String)>,
}

impl DocumentFacts {
    fn of_blocks(blocks: &[Block]) -> Self {
        Self {
            text: blocks_text(blocks),
            outline: blocks
                .iter()
                .filter_map(|block| match block {
                    Block::Heading(level, title) => Some((level.saturating_sub(1), title.clone())),
                    _ => None,
                })
                .collect(),
            ..Self::default()
        }
    }

    /// Reads plain text or Markdown.
    pub fn of_text(text: &str, is_markdown: bool) -> Self {
        let mut facts = match is_markdown {
            true => Self::of_blocks(&markdown(text)),
            false => Self {
                text: text.to_owned(),
                ..Self::default()
            },
        };
        facts.count_words();
        facts
    }

    fn count_words(&mut self) {
        self.words = self.text.split_whitespace().count() as u64;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Importer {
    Pdf,
    Rtf,
    Html,
    Word,
    Slides,
    Sheets,
    OpenDocument,
    Epub,
}

impl Importer {
    pub const ALL: [Self; 8] = [
        Self::Pdf,
        Self::Rtf,
        Self::Html,
        Self::Word,
        Self::Slides,
        Self::Sheets,
        Self::OpenDocument,
        Self::Epub,
    ];

    pub fn keyword(self) -> &'static str {
        match self {
            Self::Pdf => "pdf",
            Self::Rtf => "rtf",
            Self::Html => "html",
            Self::Word => "word",
            Self::Slides => "slides",
            Self::Sheets => "sheets",
            Self::OpenDocument => "opendocument",
            Self::Epub => "epub",
        }
    }

    pub fn from_keyword(keyword: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|importer| importer.keyword() == keyword)
    }

    pub fn for_extension(extension: &str) -> Option<Self> {
        match extension {
            "pdf" => Some(Self::Pdf),
            "rtf" => Some(Self::Rtf),
            "html" | "htm" | "xhtml" => Some(Self::Html),
            "docx" | "docm" | "dotx" => Some(Self::Word),
            "pptx" | "pptm" | "potx" => Some(Self::Slides),
            "xlsx" | "xlsm" | "xltx" => Some(Self::Sheets),
            "odt" | "ods" | "odp" | "ott" | "ots" | "otp" | "odg" => Some(Self::OpenDocument),
            "epub" => Some(Self::Epub),
            _ => None,
        }
    }

    /// Reads the document `bytes`, with at most about `limit` bytes of its text; nothing when it
    /// is not a document of this kind.
    pub fn facts(self, bytes: Vec<u8>, limit: usize) -> Option<DocumentFacts> {
        let mut facts = match self {
            Self::Pdf => pdf_document(bytes, limit)?,
            Self::Rtf => DocumentFacts::of_blocks(&rtf(&String::from_utf8_lossy(&bytes))),
            Self::Html => DocumentFacts::of_blocks(&html(&String::from_utf8_lossy(&bytes))),
            _ => {
                let (title, author) = described(&bytes)?;
                DocumentFacts {
                    title,
                    author,
                    text: parts_text(bytes, limit, |name| {
                        self.reads_part(name) && !is_description(name)
                    }),
                    ..DocumentFacts::default()
                }
            }
        };
        facts.count_words();
        Some(facts)
    }

    pub fn import(self, bytes: Vec<u8>, limit: usize) -> String {
        match self {
            Self::Pdf => document_text(bytes, limit),
            Self::Rtf => blocks_text(&rtf(&String::from_utf8_lossy(&bytes))),
            Self::Html => blocks_text(&html(&String::from_utf8_lossy(&bytes))),
            _ => parts_text(bytes, limit, |name| self.reads_part(name)),
        }
    }

    fn reads_part(self, name: &str) -> bool {
        match self {
            Self::Pdf | Self::Rtf | Self::Html => false,
            Self::Word => {
                name == "word/document.xml"
                    || name.starts_with("word/header")
                    || name.starts_with("word/footer")
                    || name == "word/footnotes.xml"
                    || name == "docProps/core.xml"
            }
            Self::Slides => {
                name.starts_with("ppt/slides/slide")
                    || name.starts_with("ppt/notesSlides/")
                    || name == "docProps/core.xml"
            }
            Self::Sheets => {
                name == "xl/sharedStrings.xml"
                    || name.starts_with("xl/worksheets/sheet")
                    || name == "docProps/core.xml"
            }
            Self::OpenDocument => name == "content.xml" || name == "meta.xml",
            Self::Epub => {
                name.ends_with(".xhtml") || name.ends_with(".html") || name.ends_with(".opf")
            }
        }
    }
}

fn is_description(name: &str) -> bool {
    name == "docProps/core.xml" || name == "meta.xml" || name.ends_with(".opf")
}

fn blocks_text(blocks: &[Block]) -> String {
    let mut text = String::new();
    for block in blocks {
        match block {
            Block::Heading(_, line)
            | Block::Paragraph(line)
            | Block::Bullet(line)
            | Block::Quote(line)
            | Block::Code(line)
            | Block::Plain(line) => {
                text.push_str(line);
                text.push('\n');
            }
            Block::Rule => {}
        }
    }
    text
}

fn described(bytes: &[u8]) -> Option<(Option<String>, Option<String>)> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).ok()?;
    let name = archive
        .file_names()
        .flatten()
        .find(|name| is_description(name));
    let Some(name) = name.map(Cow::into_owned) else {
        return Some((None, None));
    };
    let mut xml = Vec::new();
    let read = archive
        .by_name(&name)
        .and_then(|part| Ok(part.take(MAX_PART_BYTES).read_to_end(&mut xml)?));
    if read.is_err() {
        return Some((None, None));
    }
    let field = |wanted: &[&[u8]]| {
        let mut reader = Reader::from_reader(xml.as_slice());
        let mut inside = false;
        let mut words = String::new();
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_event_into(&mut buffer) {
                Ok(Event::Start(tag)) => inside = wanted.contains(&tag.local_name().as_ref()),
                Ok(Event::Text(text)) if inside => words.push_str(&text.decode().ok()?),
                Ok(Event::GeneralRef(reference)) if inside => {
                    push_reference(&reference, &mut words)
                }
                Ok(Event::End(_)) => {
                    let shown = words.trim();
                    if inside && !shown.is_empty() {
                        return Some(shown.to_owned());
                    }
                    words.clear();
                    inside = false;
                }
                Ok(Event::Eof) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    };
    Some((field(&[b"title"]), field(&[b"creator", b"initial-creator"])))
}

fn parts_text(bytes: Vec<u8>, limit: usize, wanted: impl Fn(&str) -> bool) -> String {
    let Ok(mut archive) = ZipArchive::new(Cursor::new(bytes)) else {
        return String::new();
    };
    let mut names: Vec<String> = archive
        .file_names()
        .flatten()
        .filter(|name| wanted(name))
        .take(MAX_PARTS)
        .map(Cow::into_owned)
        .collect();
    names.sort_by(|first, second| reading_order(first).cmp(&reading_order(second)));
    let mut text = String::new();
    for name in names {
        if text.len() >= limit {
            break;
        }
        let Ok(part) = archive.by_name(&name) else {
            continue;
        };
        let mut xml = Vec::new();
        if part.take(MAX_PART_BYTES).read_to_end(&mut xml).is_ok() {
            xml_text(&xml, limit, &mut text);
            text.push('\n');
        }
    }
    text
}

fn reading_order(name: &str) -> (&str, u64, &str) {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let prefix = stem.trim_end_matches(|character: char| character.is_ascii_digit());
    (prefix, stem[prefix.len()..].parse().unwrap_or(0), name)
}

fn is_shared_string(cell: &BytesStart<'_>) -> bool {
    matches!(cell.try_get_attribute("t"), Ok(Some(kind)) if &*kind.value == b"s")
}

fn xml_text(xml: &[u8], limit: usize, text: &mut String) {
    let mut reader = Reader::from_reader(xml);
    reader.config_mut().check_end_names = false;
    let mut skipping = 0usize;
    let mut shared_cell = false;
    let mut buffer = Vec::new();
    while text.len() < limit {
        buffer.clear();
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Text(words)) if skipping == 0 => {
                if let Ok(words) = words.decode() {
                    text.push_str(&words);
                }
            }
            Ok(Event::CData(words)) if skipping == 0 => {
                text.push_str(&String::from_utf8_lossy(&words));
            }
            Ok(Event::GeneralRef(reference)) if skipping == 0 => push_reference(&reference, text),
            Ok(Event::Start(tag)) => match tag.local_name().as_ref() {
                b"script" | b"style" => skipping += 1,
                b"c" => shared_cell = is_shared_string(&tag),
                b"v" if shared_cell => skipping += 1,
                _ => {}
            },
            Ok(Event::End(tag)) => match tag.local_name().as_ref() {
                b"script" | b"style" => skipping = skipping.saturating_sub(1),
                b"v" if shared_cell => skipping = skipping.saturating_sub(1),
                name => {
                    shared_cell &= name != b"c";
                    if WORD_BREAKS.contains(&name) {
                        text.push(' ');
                    }
                }
            },
            Ok(Event::Empty(tag)) => {
                if WORD_BREAKS.contains(&tag.local_name().as_ref()) {
                    text.push(' ');
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

fn push_reference(reference: &BytesRef<'_>, text: &mut String) {
    match reference.resolve_char_ref() {
        Ok(Some(character)) => text.push(character),
        _ => match &**reference {
            b"amp" => text.push('&'),
            b"lt" => text.push('<'),
            b"gt" => text.push('>'),
            b"quot" => text.push('"'),
            b"apos" => text.push('\''),
            _ => text.push(' '),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_split_across_runs_stay_whole_and_paragraphs_stay_apart() {
        let mut text = String::new();
        xml_text(
            b"<w:p><w:r><w:t>Quar</w:t></w:r><w:r><w:t>terly</w:t></w:r></w:p><w:p><w:t>a &amp; b</w:t></w:p>",
            1000,
            &mut text,
        );
        assert_eq!(text, "Quarterly a & b ");
    }

    #[test]
    fn a_cell_gives_its_value_but_not_the_number_of_its_shared_string() {
        let mut text = String::new();
        xml_text(
            b"<row><c r=\"A1\" t=\"s\"><v>0</v></c><c r=\"B1\"><v>42</v></c></row>",
            1000,
            &mut text,
        );
        assert_eq!(text, " 42 ");
    }
}
