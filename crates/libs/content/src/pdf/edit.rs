use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use hayro::hayro_syntax::object::{
    Array, Dict, MaybeRef, Name, ObjRef, Object, ObjectIdentifier, Rect, String as PdfString,
};
use hayro::hayro_syntax::page::{Page, Rotation};
use hayro::hayro_syntax::reader::{Reader, ReaderExt};
use hayro::hayro_syntax::xref::XRef;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use serde::{Deserialize, Serialize};

use crate::decode::MAX_FILE_BYTES;
use crate::pdf::outline::text;
use crate::pdf::protocol::{Field, FieldKind, Signature};

const INHERITED: [&[u8]; 3] = [b"Resources", b"MediaBox", b"CropBox"];
const MAX_TREE_DEPTH: usize = 32;
const MAX_FIELDS: usize = 10_000;
const MAX_KIDS: usize = 65_536;
const MAX_NESTING: usize = 64;
const MAX_OPTIONS: usize = 4096;
const MAX_FIELD_TEXT: usize = 4096;
const MAX_FORM_TEXT: usize = 16 << 20;
/// The most pages one edit places, bounding its placement and output memory.
pub const MAX_PLACED: usize = 1_000_000;
const DEFAULT_FONT_SIZE: f32 = 12.0;
const LEADING: f32 = 1.15;
const PADDING: f32 = 2.0;
const MULTILINE: u32 = 1 << 12;
const RADIO: u32 = 1 << 15;
const PUSH_BUTTON: u32 = 1 << 16;
const COMBO: u32 = 1 << 17;
const EDIT: u32 = 1 << 18;
const NO_CHANGES: u8 = 1;
const OFF: &str = "Off";
const HEADER: &[u8] = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n";
const WIN_ANSI_HIGH: [char; 32] = [
    '€', '\0', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\0', 'Ž', '\0', '\0', '‘',
    '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\0', 'ž', 'Ÿ',
];

/// Pages `first` to `last` (to the end when none) of a source, in what is made, turned by
/// quarter turns clockwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pages {
    pub source: usize,
    pub first: usize,
    pub last: Option<usize>,
    pub turns: u8,
}

impl Pages {
    /// One page of a source.
    pub fn one(source: usize, page: usize, turns: u8) -> Self {
        Self {
            source,
            first: page,
            last: Some(page),
            turns,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Placed {
    source: usize,
    page: usize,
    turns: u8,
}

/// What an edit does: the pages, when they change, and form fields given values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub pages: Option<Vec<Pages>>,
    pub fields: Vec<(String, String)>,
}

/// Whether an edit appends to the first source or makes a new file of the pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Made {
    Update,
    New,
}

/// What an edit made, and whether it shows a signature as changed after signing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    pub bytes: Vec<u8>,
    pub pages: usize,
    pub breaks_signature: bool,
}

/// Why an edit was not made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refused {
    Unreadable(usize),
    Locked(usize),
    Encrypted,
    Damaged,
    NoPages,
    TooMany,
    TooLarge,
    NoPage { source: usize, page: usize },
    NoField(String),
    Value(String),
    Font(String),
}

/// Whether a PDF's trailer declares encryption. Files protected only with an owner password read
/// anyway; their pages are never taken, so their content and protection stay in them.
fn is_encrypted(bytes: &[u8]) -> bool {
    tail(bytes).is_some_and(|tail| {
        !matches!(
            tail.dict.get_raw::<Object<'_>>("Encrypt"),
            None | Some(MaybeRef::NotRef(Object::Null(_)))
        )
    })
}

/// Makes `change` to the PDF `sources`; an update appends to the first.
pub fn edit(sources: &[Arc<Vec<u8>>], change: &Change, made: Made) -> Result<Edited, Refused> {
    let most = sources
        .iter()
        .map(|source| source.len() as u64)
        .sum::<u64>()
        + MAX_FILE_BYTES;
    for (index, bytes) in sources.iter().enumerate() {
        if is_encrypted(bytes) {
            return Err(match index {
                0 => Refused::Encrypted,
                _ => Refused::Locked(index),
            });
        }
    }
    let pdfs = sources
        .iter()
        .enumerate()
        .map(|(index, bytes)| {
            Pdf::new(Arc::clone(bytes)).map_err(|error| match error {
                LoadPdfError::Decryption(_) => Refused::Locked(index),
                LoadPdfError::Invalid => Refused::Unreadable(index),
            })
        })
        .collect::<Result<Vec<Pdf>, Refused>>()?;
    let (first, bytes) = pdfs.first().zip(sources.first()).ok_or(Refused::NoPages)?;
    let placed = change
        .pages
        .as_deref()
        .map(|pages| placements(&pdfs, pages))
        .transpose()?;
    match made {
        Made::New => {
            let placed = placed.ok_or(Refused::NoPages)?;
            Ok(Edited {
                bytes: new_file(&pdfs, &placed, most)?,
                pages: placed.len(),
                breaks_signature: false,
            })
        }
        Made::Update => update(bytes, first, &pdfs, placed.as_deref(), &change.fields, most),
    }
}

fn placements(pdfs: &[Pdf], pages: &[Pages]) -> Result<Vec<Placed>, Refused> {
    let mut placed = Vec::new();
    for range in pages {
        let count = pdfs.get(range.source).map_or(0, |pdf| pdf.pages().len());
        let last = range.last.unwrap_or(count.saturating_sub(1));
        if range.first >= count || last >= count || last < range.first {
            return Err(Refused::NoPage {
                source: range.source,
                page: if range.first >= count || last < range.first {
                    range.first
                } else {
                    count
                },
            });
        }
        if placed.len() + (last - range.first + 1) > MAX_PLACED {
            return Err(Refused::TooMany);
        }
        placed.extend((range.first..=last).map(|page| Placed {
            source: range.source,
            page,
            turns: range.turns,
        }));
    }
    match placed.is_empty() {
        true => Err(Refused::NoPages),
        false => Ok(placed),
    }
}

/// The form fields of `pdf`, and its signatures.
pub fn form(pdf: &Pdf) -> (Vec<Field>, Vec<Signature>) {
    let Some(catalog) = catalog(pdf) else {
        return (Vec::new(), Vec::new());
    };
    let pages = page_numbers(pdf);
    let certifying = catalog
        .get::<Dict<'_>>("Perms")
        .and_then(|permissions| permissions.get_ref("DocMDP"));
    let certifies = certification(&catalog);
    let mut fields = Vec::new();
    let mut signatures = Vec::new();
    let mut left = MAX_FORM_TEXT;
    let mut left_out = false;
    for found in terminal_fields(pdf.xref(), &catalog) {
        match found.kind() {
            FieldKind::Signature => {
                let Some(signed) = found.value_object() else {
                    continue;
                };
                let (reference, signed) = match signed {
                    (reference, Object::Dict(signed)) => (reference, signed),
                    _ => continue,
                };
                let named = signed.get::<PdfString<'_>>("Name");
                let dated = signed.get::<PdfString<'_>>("M");
                left_out |= named
                    .as_ref()
                    .is_some_and(|name| name.as_bytes().len() > MAX_FIELD_TEXT)
                    || dated
                        .as_ref()
                        .is_some_and(|when| when.as_bytes().len() > MAX_FIELD_TEXT);
                let signer = named.and_then(|name| field_text(name.as_bytes()));
                let when = dated.and_then(|when| field_text(when.as_bytes()));
                let cost = found.name.len()
                    + signer.as_ref().map_or(0, String::len)
                    + when.as_ref().map_or(0, String::len);
                let Some(rest) = left.checked_sub(cost) else {
                    left_out = true;
                    continue;
                };
                left = rest;
                signatures.push(Signature {
                    field: found.name.clone(),
                    signer,
                    when,
                    certifies: certifies.filter(|_| reference.is_some() && reference == certifying),
                });
            }
            FieldKind::Button => {}
            kind => {
                let value = found.value();
                left_out |= value.is_none();
                let value = value.unwrap_or_default();
                let (options, beyond) = found.options();
                left_out |= beyond;
                let cost = found.name.len()
                    + value.len()
                    + options.iter().map(|option| option.len() + 1).sum::<usize>();
                let Some(rest) = left.checked_sub(cost) else {
                    left_out = true;
                    continue;
                };
                left = rest;
                fields.push(Field {
                    name: found.name.clone(),
                    kind,
                    value,
                    options,
                    page: found
                        .widgets
                        .iter()
                        .find_map(|(reference, _)| pages.get(&(*reference)?).copied()),
                });
            }
        }
    }
    if left_out {
        tracing::warn!("a form with more text than the reader takes was left partly unread");
    }
    (fields, signatures)
}

fn field_text(bytes: &[u8]) -> Option<String> {
    (bytes.len() <= MAX_FIELD_TEXT).then(|| text(bytes))
}

fn catalog(pdf: &Pdf) -> Option<Dict<'_>> {
    pdf.xref().get::<Dict<'_>>(pdf.xref().root_id())
}

fn page_numbers(pdf: &Pdf) -> HashMap<ObjRef, usize> {
    let mut numbers = HashMap::new();
    for (index, page) in pdf.pages().iter().enumerate() {
        if let Some(annotations) = page.raw().get::<Array<'_>>("Annots") {
            for annotation in annotations.raw_iter() {
                if let Some(reference) = annotation.as_obj_ref() {
                    numbers.entry(reference).or_insert(index);
                }
            }
        }
    }
    numbers
}

fn certification(catalog: &Dict<'_>) -> Option<u8> {
    let signature = catalog
        .get::<Dict<'_>>("Perms")?
        .get::<Dict<'_>>("DocMDP")?;
    let references = signature.get::<Array<'_>>("Reference")?;
    references.iter::<Dict<'_>>().find_map(|reference| {
        let method = reference.get::<Name<'_>>("TransformMethod")?;
        (method.as_ref() == b"DocMDP").then(|| {
            reference
                .get::<Dict<'_>>("TransformParams")
                .and_then(|parameters| parameters.get::<u8>("P"))
                .unwrap_or(2)
        })
    })
}

type Referenced<'a> = (Option<ObjRef>, Dict<'a>);

fn resolved<'a>(xref: &'a XRef, raw: MaybeRef<Object<'a>>) -> Option<Referenced<'a>> {
    match raw {
        MaybeRef::Ref(reference) => Some((Some(reference), xref.get(reference.into())?)),
        MaybeRef::NotRef(Object::Dict(dict)) => Some((None, dict)),
        MaybeRef::NotRef(_) => None,
    }
}

fn dicts_in<'a>(xref: &'a XRef, array: &Array<'a>) -> (Vec<Referenced<'a>>, bool) {
    let mut entries = Vec::new();
    for raw in array.raw_iter() {
        if entries.len() >= MAX_KIDS {
            return (entries, true);
        }
        if let Some(entry) = resolved(xref, raw) {
            entries.push(entry);
        }
    }
    (entries, false)
}

struct Found<'a> {
    name: String,
    chain: Vec<Dict<'a>>,
    reference: Option<ObjRef>,
    widgets: Vec<Referenced<'a>>,
}

impl<'a> Found<'a> {
    fn inherited(&self, key: &str) -> Option<Object<'a>> {
        self.chain
            .iter()
            .find_map(|dict| dict.get::<Object<'a>>(key))
    }

    fn value_object(&self) -> Option<(Option<ObjRef>, Object<'a>)> {
        let holder = self.chain.iter().find(|dict| dict.contains_key("V"))?;
        Some((holder.get_ref("V"), holder.get::<Object<'a>>("V")?))
    }

    fn flags(&self) -> u32 {
        match self.inherited("Ff") {
            Some(Object::Number(flags)) => flags.as_i64() as u32,
            _ => 0,
        }
    }

    fn kind(&self) -> FieldKind {
        let flags = self.flags();
        let kind = match self.inherited("FT") {
            Some(Object::Name(kind)) => kind.as_ref().to_vec(),
            _ => Vec::new(),
        };
        match kind.as_slice() {
            b"Tx" => FieldKind::Text {
                multiline: flags & MULTILINE != 0,
            },
            b"Btn" if flags & PUSH_BUTTON != 0 => FieldKind::Button,
            b"Btn" if flags & RADIO != 0 => FieldKind::Radio,
            b"Btn" => FieldKind::Check,
            b"Ch" => FieldKind::Choice {
                list: flags & COMBO == 0,
                edit: flags & COMBO != 0 && flags & EDIT != 0,
            },
            b"Sig" => FieldKind::Signature,
            _ => FieldKind::Button,
        }
    }

    fn value(&self) -> Option<String> {
        match self.value_object().map(|(_, value)| value) {
            Some(Object::String(value)) => field_text(value.as_bytes()),
            Some(Object::Name(value)) => field_text(value.as_ref()),
            Some(Object::Array(values)) => values
                .iter::<PdfString<'_>>()
                .take(MAX_OPTIONS)
                .map(|value| field_text(value.as_bytes()))
                .collect::<Option<Vec<_>>>()
                .map(|values| values.join("\n")),
            _ => Some(String::new()),
        }
    }

    fn states(&self) -> Vec<String> {
        let mut states: Vec<String> = Vec::new();
        for (_, widget) in &self.widgets {
            for state in on_states(widget) {
                if states.len() >= MAX_OPTIONS {
                    return states;
                }
                if !states.contains(&state) {
                    states.push(state);
                }
            }
        }
        states
    }

    fn choices(&self) -> (Vec<(Vec<u8>, String)>, bool) {
        let Some(Object::Array(options)) = self.inherited("Opt") else {
            return (Vec::new(), false);
        };
        let mut left_out = false;
        let choices = options
            .iter::<Object<'_>>()
            .take(MAX_OPTIONS)
            .filter_map(|option| {
                let read = match option {
                    Object::String(value) => {
                        field_text(value.as_bytes()).map(|shown| (value.as_bytes().to_vec(), shown))
                    }
                    Object::Array(pair) => {
                        let mut pair = pair.iter::<PdfString<'_>>();
                        let export = pair.next()?;
                        let shown = pair.next().unwrap_or_else(|| export.clone());
                        let shown = field_text(shown.as_bytes())?;
                        (export.as_bytes().len() <= MAX_FIELD_TEXT)
                            .then(|| (export.as_bytes().to_vec(), shown))
                    }
                    _ => None,
                };
                left_out |= read.is_none();
                read
            })
            .collect();
        (choices, left_out)
    }

    fn options(&self) -> (Vec<String>, bool) {
        match self.kind() {
            FieldKind::Check | FieldKind::Radio => (self.states(), false),
            FieldKind::Choice { .. } => {
                let (choices, left_out) = self.choices();
                (
                    choices.into_iter().map(|(_, shown)| shown).collect(),
                    left_out,
                )
            }
            _ => (Vec::new(), false),
        }
    }
}

fn on_states(widget: &Dict<'_>) -> Vec<String> {
    let Some(normal) = widget
        .get::<Dict<'_>>("AP")
        .and_then(|appearance| appearance.get::<Dict<'_>>("N"))
    else {
        return Vec::new();
    };
    normal
        .keys()
        .filter(|key| key.as_ref() != OFF.as_bytes())
        .filter_map(|key| field_text(key.as_ref()))
        .collect()
}

fn terminal_fields<'a>(xref: &'a XRef, catalog: &Dict<'a>) -> Vec<Found<'a>> {
    let mut found = Vec::new();
    let Some(fields) = catalog
        .get::<Dict<'a>>("AcroForm")
        .and_then(|form| form.get::<Array<'a>>("Fields"))
    else {
        return found;
    };
    let (roots, beyond) = dicts_in(xref, &fields);
    let mut seen = HashSet::new();
    let mut left_out = beyond;
    let mut left = MAX_FORM_TEXT;
    let mut stack: Vec<(Referenced<'a>, Vec<Dict<'a>>, String)> = roots
        .into_iter()
        .rev()
        .map(|field| (field, Vec::new(), String::new()))
        .collect();
    while let Some(((reference, dict), mut chain, prefix)) = stack.pop() {
        if found.len() >= MAX_FIELDS || chain.len() >= MAX_TREE_DEPTH {
            left_out = true;
            continue;
        }
        if let Some(reference) = reference
            && !seen.insert(reference)
        {
            continue;
        }
        let part = dict
            .get::<PdfString<'_>>("T")
            .and_then(|name| field_text(name.as_bytes()));
        if part.is_none() && dict.contains_key("T") {
            left_out = true;
        }
        let made = match (&part, prefix.is_empty()) {
            (Some(part), true) => part.len(),
            (Some(part), false) => prefix.len() + part.len() + 1,
            (None, _) => 0,
        };
        let Some(rest) = left.checked_sub(made) else {
            left_out = true;
            continue;
        };
        left = rest;
        let name = match (&part, prefix.is_empty()) {
            (Some(part), true) => part.clone(),
            (Some(part), false) => format!("{prefix}.{part}"),
            (None, _) => prefix,
        };
        chain.insert(0, dict.clone());
        let (kids, beyond) = dict
            .get::<Array<'a>>("Kids")
            .map(|kids| dicts_in(xref, &kids))
            .unwrap_or_default();
        left_out |= beyond;
        let (below, widgets): (Vec<_>, Vec<_>) =
            kids.into_iter().partition(|(_, kid)| kid.contains_key("T"));
        if below.is_empty() {
            let widgets = match widgets.is_empty() {
                true => vec![(reference, dict)],
                false => widgets,
            };
            if part.is_some() {
                found.push(Found {
                    name,
                    chain,
                    reference,
                    widgets,
                });
            }
            continue;
        }
        for kid in below.into_iter().rev() {
            if stack.len() >= MAX_KIDS {
                left_out = true;
                break;
            }
            let Some(rest) = left.checked_sub(name.len()) else {
                left_out = true;
                break;
            };
            left = rest;
            stack.push((kid, chain.clone(), name.clone()));
        }
    }
    if left_out {
        tracing::warn!(
            "a form larger than {MAX_FIELDS} fields, deeper than {MAX_TREE_DEPTH}, wider than {MAX_KIDS} entries in one array or with text of more than {MAX_FIELD_TEXT} bytes was left partly unread"
        );
    }
    found
}

trait Refs {
    fn map(&mut self, reference: ObjRef) -> Option<ObjRef>;
}

struct Same;

impl Refs for Same {
    fn map(&mut self, reference: ObjRef) -> Option<ObjRef> {
        Some(reference)
    }
}

fn put_reference(out: &mut Vec<u8>, reference: ObjRef) {
    out.extend_from_slice(
        format!("{} {} R", reference.obj_number, reference.gen_number).as_bytes(),
    );
}

fn put_raw(out: &mut Vec<u8>, raw: &MaybeRef<Object<'_>>, refs: &mut dyn Refs, depth: usize) {
    match raw {
        MaybeRef::Ref(reference) => match refs.map(*reference) {
            Some(mapped) => put_reference(out, mapped),
            None => out.extend_from_slice(b"null"),
        },
        MaybeRef::NotRef(object) => put(out, object, refs, depth),
    }
}

fn put_number(out: &mut Vec<u8>, value: f64) {
    let written = match value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
        true => format!("{}", value as i64),
        false if value.is_finite() => {
            let fixed = format!("{value:.6}");
            fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        false => "0".to_owned(),
    };
    out.extend_from_slice(written.as_bytes());
}

fn put_name(out: &mut Vec<u8>, name: &[u8]) {
    out.push(b'/');
    for &byte in name {
        let regular = (0x21..=0x7e).contains(&byte) && !b"#()<>[]{}/%".contains(&byte);
        match regular {
            true => out.push(byte),
            false => out.extend_from_slice(format!("#{byte:02X}").as_bytes()),
        }
    }
}

fn put_hex(out: &mut Vec<u8>, bytes: &[u8]) {
    out.push(b'<');
    for byte in bytes {
        out.extend_from_slice(format!("{byte:02X}").as_bytes());
    }
    out.push(b'>');
}

fn put(out: &mut Vec<u8>, object: &Object<'_>, refs: &mut dyn Refs, depth: usize) {
    if depth > MAX_NESTING {
        out.extend_from_slice(b"null");
        return;
    }
    match object {
        Object::Null(_) | Object::Stream(_) => out.extend_from_slice(b"null"),
        Object::Boolean(true) => out.extend_from_slice(b"true"),
        Object::Boolean(false) => out.extend_from_slice(b"false"),
        Object::Number(number) => put_number(out, number.as_f64()),
        Object::String(string) => put_hex(out, string.as_bytes()),
        Object::Name(name) => put_name(out, name.as_ref()),
        Object::Array(array) => {
            out.push(b'[');
            for (index, item) in array.raw_iter().enumerate() {
                if index > 0 {
                    out.push(b' ');
                }
                put_raw(out, &item, refs, depth + 1);
            }
            out.push(b']');
        }
        Object::Dict(dict) => put_dict(out, dict, &Rewrite::new(), refs, depth + 1),
    }
}

type Rewrite = BTreeMap<Vec<u8>, Option<Vec<u8>>>;

type SetKey<'a> = dyn FnMut(ObjRef, &[u8], Option<Vec<u8>>) + 'a;

fn put_dict(
    out: &mut Vec<u8>,
    dict: &Dict<'_>,
    rewrite: &Rewrite,
    refs: &mut dyn Refs,
    depth: usize,
) {
    out.extend_from_slice(b"<<");
    for (key, value) in dict.entries() {
        if rewrite.contains_key(key.as_ref()) {
            continue;
        }
        out.push(b' ');
        put_name(out, key.as_ref());
        out.push(b' ');
        put_raw(out, &value, refs, depth);
    }
    for (key, value) in rewrite {
        if let Some(value) = value {
            out.push(b' ');
            put_name(out, key);
            out.push(b' ');
            out.extend_from_slice(value);
        }
    }
    out.extend_from_slice(b" >>");
}

fn raw_bytes(raw: &MaybeRef<Object<'_>>, refs: &mut dyn Refs) -> Vec<u8> {
    let mut out = Vec::new();
    put_raw(&mut out, raw, refs, 0);
    out
}

fn reference_bytes(reference: ObjRef) -> Vec<u8> {
    let mut out = Vec::new();
    put_reference(&mut out, reference);
    out
}

fn name_bytes(name: &str) -> Vec<u8> {
    let mut out = Vec::new();
    put_name(&mut out, name.as_bytes());
    out
}

struct Writer {
    bytes: Vec<u8>,
    offsets: Vec<(ObjRef, usize)>,
    /// What bounds what this edit writes, so a hostile one stops before it grows past it.
    most: u64,
}

impl Writer {
    /// Whether the edit has already written more than it is allowed to.
    fn too_big(&self) -> bool {
        self.bytes.len() as u64 > self.most
    }
}

impl Writer {
    fn object(&mut self, reference: ObjRef, body: &[u8]) {
        self.offsets.push((reference, self.bytes.len()));
        self.bytes.extend_from_slice(
            format!("{} {} obj\n", reference.obj_number, reference.gen_number).as_bytes(),
        );
        self.bytes.extend_from_slice(body);
        self.bytes.extend_from_slice(b"\nendobj\n");
    }

    fn stream(&mut self, reference: ObjRef, dict: &[u8], data: &[u8]) {
        let mut body = dict.to_vec();
        body.extend_from_slice(b"\nstream\n");
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.object(reference, &body);
    }

    fn put_object(
        &mut self,
        reference: ObjRef,
        object: &Object<'_>,
        rewrite: &Rewrite,
        refs: &mut dyn Refs,
    ) {
        let mut dict = Vec::new();
        match object {
            Object::Stream(stream) => {
                let data = stream.raw_data();
                let mut rewrite = rewrite.clone();
                rewrite.insert(
                    b"Length".to_vec(),
                    Some(data.len().to_string().into_bytes()),
                );
                put_dict(&mut dict, stream.dict(), &rewrite, refs, 0);
                self.stream(reference, &dict, &data);
            }
            Object::Dict(source) => {
                put_dict(&mut dict, source, rewrite, refs, 0);
                self.object(reference, &dict);
            }
            object => {
                put(&mut dict, object, refs, 0);
                self.object(reference, &dict);
            }
        }
    }

    fn table(&mut self, trailer: &[u8], fresh: bool) {
        self.offsets
            .sort_by_key(|(reference, _)| reference.obj_number);
        let start = self.bytes.len();
        let mut table = b"xref\n".to_vec();
        if fresh {
            table.extend_from_slice(b"0 1\n0000000000 65535 f\r\n");
        }
        for (reference, offset) in &self.offsets {
            table.extend_from_slice(
                format!(
                    "{} 1\n{offset:010} {:05} n\r\n",
                    reference.obj_number, reference.gen_number
                )
                .as_bytes(),
            );
        }
        table.extend_from_slice(b"trailer\n");
        table.extend_from_slice(trailer);
        table.extend_from_slice(format!("\nstartxref\n{start}\n%%EOF\n").as_bytes());
        self.bytes.extend_from_slice(&table);
    }

    fn cross_reference_stream(
        &mut self,
        reference: ObjRef,
        trailer: &Rewrite,
        refs: &mut dyn Refs,
    ) {
        let start = self.bytes.len();
        self.offsets.push((reference, start));
        self.offsets
            .sort_by_key(|(reference, _)| reference.obj_number);
        let mut rows = Vec::new();
        let mut index = Vec::new();
        for (reference, offset) in &self.offsets {
            rows.push(1);
            rows.extend_from_slice(&(*offset as u64).to_be_bytes());
            rows.extend_from_slice(&(reference.gen_number as u16).to_be_bytes());
            index.extend_from_slice(format!("{} 1 ", reference.obj_number).as_bytes());
        }
        index.pop();
        let mut rewrite = trailer.clone();
        rewrite.insert(b"Type".to_vec(), Some(b"/XRef".to_vec()));
        rewrite.insert(b"W".to_vec(), Some(b"[1 8 2]".to_vec()));
        rewrite.insert(
            b"Index".to_vec(),
            Some([b"[".as_slice(), &index, b"]"].concat()),
        );
        rewrite.insert(
            b"Length".to_vec(),
            Some(rows.len().to_string().into_bytes()),
        );
        let mut dict = Vec::new();
        put_dict(&mut dict, &Dict::empty(), &rewrite, refs, 0);
        let mut body =
            format!("{} {} obj\n", reference.obj_number, reference.gen_number).into_bytes();
        body.extend_from_slice(&dict);
        body.extend_from_slice(b"\nstream\n");
        body.extend_from_slice(&rows);
        body.extend_from_slice(b"\nendstream\nendobj\n");
        body.extend_from_slice(format!("startxref\n{start}\n%%EOF\n").as_bytes());
        self.bytes.extend_from_slice(&body);
    }
}

struct Numbers<'x>(Cell<i64>, Option<&'x XRef>, HashSet<i32>);

impl Numbers<'_> {
    /// The next object number the source has none of, in any generation, until PDF object
    /// numbers run out.
    fn next(&self) -> Option<ObjRef> {
        loop {
            let number = self.0.get();
            self.0.set(number + 1);
            let Ok(number) = i32::try_from(number) else {
                return None;
            };
            let taken = self.2.contains(&number)
                || matches!(self.1, Some(xref)
                    if xref
                        .get::<Object<'_>>(ObjectIdentifier::new(number, 0))
                        .is_some());
            if !taken {
                return Some(ObjRef::new(number, 0));
            }
        }
    }
}

struct Copier<'a, 'n, 'x> {
    xref: &'a XRef,
    numbers: &'n Numbers<'x>,
    mapped: HashMap<ObjRef, Option<ObjRef>>,
    pages: HashMap<ObjRef, ObjRef>,
    queue: Vec<(ObjRef, ObjRef)>,
}

impl<'a, 'n, 'x> Copier<'a, 'n, 'x> {
    fn new(xref: &'a XRef, numbers: &'n Numbers<'x>) -> Self {
        Self {
            xref,
            numbers,
            mapped: HashMap::new(),
            pages: HashMap::new(),
            queue: Vec::new(),
        }
    }

    fn drain(&mut self, writer: &mut Writer) -> Result<(), Refused> {
        while let Some((old, new)) = self.queue.pop() {
            if let Some(object) = self.xref.get::<Object<'_>>(old.into()) {
                writer.put_object(new, &object, &Rewrite::new(), self);
            }
            if writer.too_big() {
                return Err(Refused::TooLarge);
            }
        }
        Ok(())
    }
}

fn is_structure(object: &Object<'_>) -> bool {
    let dict = match object {
        Object::Dict(dict) => dict,
        Object::Stream(stream) => stream.dict(),
        _ => return false,
    };
    dict.get::<Name<'_>>("Type")
        .is_some_and(|kind| matches!(kind.as_ref(), b"Page" | b"Pages" | b"Catalog"))
}

impl Refs for Copier<'_, '_, '_> {
    fn map(&mut self, reference: ObjRef) -> Option<ObjRef> {
        if let Some(page) = self.pages.get(&reference) {
            return Some(*page);
        }
        if let Some(mapped) = self.mapped.get(&reference) {
            return *mapped;
        }
        let mapped = self
            .xref
            .get::<Object<'_>>(reference.into())
            .filter(|object| !is_structure(object))
            .and_then(|_| self.numbers.next());
        if let Some(new) = mapped {
            self.queue.push((reference, new));
        }
        self.mapped.insert(reference, mapped);
        mapped
    }
}

fn degrees(rotation: Rotation) -> u32 {
    match rotation {
        Rotation::None => 0,
        Rotation::Horizontal => 90,
        Rotation::Flipped => 180,
        Rotation::FlippedHorizontal => 270,
    }
}

fn inherited_raw<'a>(
    page: &Dict<'a>,
    key: &[u8],
    stop: Option<ObjRef>,
) -> Option<MaybeRef<Object<'a>>> {
    let mut dict = page.clone();
    for _ in 0..MAX_TREE_DEPTH {
        if dict.contains_key(key) {
            return dict.get_raw::<Object<'a>>(key);
        }
        if stop.is_some() && dict.get_ref("Parent") == stop {
            return None;
        }
        dict = dict.get::<Dict<'a>>("Parent")?;
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Annotations {
    Kept,
    NotWidgets,
    Dropped,
}

fn page_rewrite(
    page: &Page<'_>,
    xref: &XRef,
    tree: ObjRef,
    stop: Option<ObjRef>,
    turns: u8,
    annotations: Annotations,
    refs: &mut dyn Refs,
) -> Rewrite {
    let dict = page.raw();
    let mut rewrite = Rewrite::new();
    rewrite.insert(b"Parent".to_vec(), Some(reference_bytes(tree)));
    for key in INHERITED {
        if !dict.contains_key(key)
            && let Some(raw) = inherited_raw(dict, key, stop)
        {
            rewrite.insert(key.to_vec(), Some(raw_bytes(&raw, refs)));
        }
    }
    if stop.is_none() {
        if !rewrite.contains_key(b"MediaBox".as_slice()) && !dict.contains_key("MediaBox") {
            let Rect { x0, y0, x1, y1 } = page.media_box();
            let mut written = b"[".to_vec();
            for (index, value) in [x0, y0, x1, y1].into_iter().enumerate() {
                if index > 0 {
                    written.push(b' ');
                }
                put_number(&mut written, value);
            }
            written.push(b']');
            rewrite.insert(b"MediaBox".to_vec(), Some(written));
        }
        if !rewrite.contains_key(b"Resources".as_slice()) && !dict.contains_key("Resources") {
            rewrite.insert(b"Resources".to_vec(), Some(b"<< >>".to_vec()));
        }
        rewrite.insert(b"StructParents".to_vec(), None);
        rewrite.insert(b"B".to_vec(), None);
    }
    let turned = (degrees(page.rotation()) + 90 * u32::from(turns % 4)) % 360;
    rewrite.insert(b"Rotate".to_vec(), Some(turned.to_string().into_bytes()));
    match annotations {
        Annotations::Kept => {}
        Annotations::Dropped => {
            rewrite.insert(b"Annots".to_vec(), None);
            rewrite.insert(b"StructParents".to_vec(), None);
        }
        Annotations::NotWidgets => {
            let kept = dict
                .get::<Array<'_>>("Annots")
                .map(|annotations| {
                    annotations
                        .raw_iter()
                        .filter_map(|raw| {
                            let annotation = match &raw {
                                MaybeRef::Ref(reference) => {
                                    xref.get::<Dict<'_>>((*reference).into())
                                }
                                MaybeRef::NotRef(Object::Dict(annotation)) => {
                                    Some(annotation.clone())
                                }
                                MaybeRef::NotRef(_) => None,
                            };
                            annotation
                                .is_some_and(|annotation| {
                                    annotation
                                        .get::<Name<'_>>("Subtype")
                                        .is_none_or(|kind| kind.as_ref() != b"Widget")
                                })
                                .then(|| raw_bytes(&raw, refs))
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let written = match kept.is_empty() {
                true => None,
                false => Some([b"[".as_slice(), &kept.join(b" ".as_slice()), b"]"].concat()),
            };
            rewrite.insert(b"Annots".to_vec(), written);
        }
    }
    rewrite
}

fn page_reference(page: &Page<'_>) -> Result<ObjRef, Refused> {
    page.raw()
        .obj_id()
        .map(ObjRef::from)
        .ok_or(Refused::Damaged)
}

fn new_file(pdfs: &[Pdf], placed: &[Placed], most: u64) -> Result<Vec<u8>, Refused> {
    let mut writer = Writer {
        bytes: HEADER.to_vec(),
        offsets: Vec::new(),
        most,
    };
    let numbers = Numbers(Cell::new(3), None, HashSet::new());
    let catalog = ObjRef::new(1, 0);
    let tree = ObjRef::new(2, 0);
    let kids = copy_pages(pdfs, placed, tree, &numbers, &mut writer)?;
    let mut pages = Rewrite::new();
    pages.insert(b"Type".to_vec(), Some(b"/Pages".to_vec()));
    pages.insert(b"Kids".to_vec(), Some(kids_bytes(&kids)));
    pages.insert(b"Count".to_vec(), Some(kids.len().to_string().into_bytes()));
    let mut body = Vec::new();
    put_dict(&mut body, &Dict::empty(), &pages, &mut Same, 0);
    writer.object(tree, &body);
    let mut body = Vec::new();
    let mut root = Rewrite::new();
    root.insert(b"Type".to_vec(), Some(b"/Catalog".to_vec()));
    root.insert(b"Pages".to_vec(), Some(reference_bytes(tree)));
    put_dict(&mut body, &Dict::empty(), &root, &mut Same, 0);
    writer.object(catalog, &body);
    let mut trailer = Rewrite::new();
    trailer.insert(
        b"Size".to_vec(),
        Some(numbers.0.get().to_string().into_bytes()),
    );
    trailer.insert(b"Root".to_vec(), Some(reference_bytes(catalog)));
    let mut written = Vec::new();
    put_dict(&mut written, &Dict::empty(), &trailer, &mut Same, 0);
    writer.table(&written, true);
    if writer.too_big() {
        return Err(Refused::TooLarge);
    }
    Ok(writer.bytes)
}

fn kids_bytes(kids: &[ObjRef]) -> Vec<u8> {
    let mut out = b"[".to_vec();
    for (index, kid) in kids.iter().enumerate() {
        if index > 0 {
            out.push(b' ');
        }
        put_reference(&mut out, *kid);
    }
    out.push(b']');
    out
}

fn copy_pages(
    pdfs: &[Pdf],
    placed: &[Placed],
    tree: ObjRef,
    numbers: &Numbers<'_>,
    writer: &mut Writer,
) -> Result<Vec<ObjRef>, Refused> {
    let mut copiers: Vec<Copier<'_, '_, '_>> = pdfs
        .iter()
        .map(|pdf| Copier::new(pdf.xref(), numbers))
        .collect();
    let mut kids = Vec::new();
    let mut seen = HashSet::new();
    let mut writes = Vec::new();
    for placement in placed {
        let pages = pdfs[placement.source].pages();
        let page = pages.get(placement.page).ok_or(Refused::NoPage {
            source: placement.source,
            page: placement.page,
        })?;
        let original = page_reference(page)?;
        let target = numbers.next().ok_or(Refused::Damaged)?;
        let first = seen.insert((placement.source, original));
        if first {
            copiers[placement.source].pages.insert(original, target);
        }
        kids.push(target);
        writes.push((*placement, target, first));
    }
    for (placement, target, first) in writes {
        let pdf = &pdfs[placement.source];
        let pages = pdf.pages();
        let Some(page) = pages.get(placement.page) else {
            continue;
        };
        let copier = &mut copiers[placement.source];
        let annotations = match first {
            true => Annotations::NotWidgets,
            false => Annotations::Dropped,
        };
        let rewrite = page_rewrite(
            page,
            pdf.xref(),
            tree,
            None,
            placement.turns,
            annotations,
            copier,
        );
        let mut body = Vec::new();
        put_dict(&mut body, page.raw(), &rewrite, copier, 0);
        writer.object(target, &body);
        if writer.too_big() {
            return Err(Refused::TooLarge);
        }
    }
    for copier in &mut copiers {
        copier.drain(writer)?;
    }
    Ok(kids)
}

struct Tail<'a> {
    start: usize,
    dict: Dict<'a>,
    stream: bool,
}

/// Every number whose "N G obj" header appears in `bytes`, whatever generation it names, so an
/// update allocates none of them; headers inside streams only make it skip numbers.
fn object_numbers(bytes: &[u8]) -> HashSet<i32> {
    let mut numbers = HashSet::new();
    for (at, window) in bytes.windows(4).enumerate() {
        if window != b"obj\n" && window != b"obj\r" {
            continue;
        }
        let mut after = at;
        while after > 0 && bytes[after - 1].is_ascii_whitespace() {
            after -= 1;
        }
        let mut generation = after;
        while generation > 0 && bytes[generation - 1].is_ascii_digit() {
            generation -= 1;
        }
        if generation == after {
            continue;
        }
        let mut between = generation;
        while between > 0 && bytes[between - 1].is_ascii_whitespace() {
            between -= 1;
        }
        if between == generation {
            continue;
        }
        let mut before = between;
        while before > 0 && bytes[before - 1].is_ascii_digit() {
            before -= 1;
        }
        if before == between {
            continue;
        }
        let number = std::str::from_utf8(&bytes[before..between])
            .ok()
            .and_then(|number| number.parse::<i32>().ok());
        if let Some(number) = number {
            numbers.insert(number);
        }
    }
    numbers
}

fn tail(bytes: &[u8]) -> Option<Tail<'_>> {
    let at = bytes
        .windows(b"startxref".len())
        .rposition(|window| window == b"startxref")?;
    let mut reader = Reader::new(bytes.get(at + b"startxref".len()..)?);
    reader.skip_white_spaces_and_comments();
    let start = usize::try_from(reader.read_without_context::<i64>()?).ok()?;
    let section = bytes.get(start..at)?;
    let mut reader = Reader::new(section);
    reader.skip_white_spaces_and_comments();
    if reader.forward_tag(b"xref").is_some() {
        reader.skip_white_spaces();
        while let Some(_from) = reader.read_without_context::<u32>() {
            reader.skip_white_spaces();
            let count = reader.read_without_context::<u32>()?;
            reader.skip_white_spaces();
            let end = (count as usize)
                .checked_mul(20)
                .and_then(|length| reader.offset().checked_add(length))?;
            reader.jump(end);
        }
        reader.skip_white_spaces();
        reader.forward_tag(b"trailer")?;
        reader.skip_white_spaces();
        let dict = reader.read_without_context::<Dict<'_>>()?;
        return Some(Tail {
            start,
            dict,
            stream: false,
        });
    }
    reader.read_without_context::<ObjectIdentifier>()?;
    reader.skip_white_spaces_and_comments();
    let dict = reader.read_without_context::<Dict<'_>>()?;
    let kind = dict.get::<Name<'_>>("Type")?;
    (kind.as_ref() == b"XRef").then_some(Tail {
        start,
        dict,
        stream: true,
    })
}

fn update(
    bytes: &[u8],
    pdf: &Pdf,
    pdfs: &[Pdf],
    placed: Option<&[Placed]>,
    fields: &[(String, String)],
    most: u64,
) -> Result<Edited, Refused> {
    let tail = tail(bytes).ok_or(Refused::Damaged)?;
    let size = tail.dict.get::<i32>("Size").ok_or(Refused::Damaged)?;
    if matches!(
        tail.dict.get_raw::<Object<'_>>("Root"),
        None | Some(MaybeRef::NotRef(Object::Null(_)))
    ) {
        return Err(Refused::Damaged);
    }
    let catalog = catalog(pdf).ok_or(Refused::Damaged)?;
    let (_, signatures) = form(pdf);
    let count = pdf.pages().len();
    let identity: Vec<Placed> = (0..count)
        .map(|page| Placed {
            source: 0,
            page,
            turns: 0,
        })
        .collect();
    let pages = placed.filter(|pages| *pages != identity.as_slice());
    if pages.is_none() && fields.is_empty() {
        return Ok(Edited {
            bytes: bytes.to_vec(),
            pages: count,
            breaks_signature: false,
        });
    }
    let mut writer = Writer {
        bytes: bytes.to_vec(),
        offsets: Vec::new(),
        most,
    };
    if !matches!(writer.bytes.last(), Some(b'\n' | b'\r')) {
        writer.bytes.push(b'\n');
    }
    let numbers = Numbers(
        Cell::new(i64::from(size).max(1)),
        Some(pdf.xref()),
        object_numbers(bytes),
    );
    let mut rewrites: HashMap<ObjRef, Rewrite> = HashMap::new();
    let mut breaks_signature = false;
    let mut placed_count = count;
    if let Some(pages) = pages {
        breaks_signature = !signatures.is_empty();
        placed_count = pages.len();
        let tree = catalog.get_ref("Pages").ok_or(Refused::Damaged)?;
        let kids = place_pages(pdf, pdfs, pages, tree, &numbers, &mut writer, &mut rewrites)?;
        let tree_rewrite = rewrites.entry(tree).or_default();
        tree_rewrite.insert(b"Kids".to_vec(), Some(kids_bytes(&kids)));
        tree_rewrite.insert(b"Count".to_vec(), Some(kids.len().to_string().into_bytes()));
        tree_rewrite.insert(b"Parent".to_vec(), None);
    }
    if !fields.is_empty() {
        let certified = certification(&catalog);
        breaks_signature |=
            !signatures.is_empty() && certified.is_none_or(|allowed| allowed == NO_CHANGES);
        fill(pdf, &catalog, fields, &numbers, &mut writer, &mut rewrites)?;
    }
    let mut changed: Vec<_> = rewrites.iter().collect();
    changed.sort_by_key(|(reference, _)| (reference.obj_number, reference.gen_number));
    for (reference, rewrite) in changed {
        let object = pdf
            .xref()
            .get::<Object<'_>>((*reference).into())
            .ok_or(Refused::Damaged)?;
        writer.put_object(*reference, &object, rewrite, &mut Same);
        if writer.too_big() {
            return Err(Refused::TooLarge);
        }
    }
    let mut trailer = Rewrite::new();
    for key in ["Root", "Info"] {
        if let Some(raw) = tail.dict.get_raw::<Object<'_>>(key) {
            trailer.insert(key.as_bytes().to_vec(), Some(raw_bytes(&raw, &mut Same)));
        }
    }
    if let Some(ids) = tail.dict.get::<Array<'_>>("ID")
        && let Some(first) = ids.iter::<PdfString<'_>>().next()
    {
        let mut written = b"[".to_vec();
        put_hex(&mut written, first.as_bytes());
        written.push(b' ');
        put_hex(&mut written, &fingerprint(&writer.bytes[bytes.len()..]));
        written.push(b']');
        trailer.insert(b"ID".to_vec(), Some(written));
    }
    trailer.insert(b"Prev".to_vec(), Some(tail.start.to_string().into_bytes()));
    match tail.stream {
        true => {
            let own = numbers.next().ok_or(Refused::Damaged)?;
            trailer.insert(
                b"Size".to_vec(),
                Some(numbers.0.get().to_string().into_bytes()),
            );
            writer.cross_reference_stream(own, &trailer, &mut Same);
        }
        false => {
            trailer.insert(
                b"Size".to_vec(),
                Some(numbers.0.get().to_string().into_bytes()),
            );
            let mut written = Vec::new();
            put_dict(&mut written, &Dict::empty(), &trailer, &mut Same, 0);
            writer.table(&written, false);
        }
    }
    if writer.too_big() {
        return Err(Refused::TooLarge);
    }
    Ok(Edited {
        bytes: writer.bytes,
        pages: placed_count,
        breaks_signature,
    })
}

fn fingerprint(bytes: &[u8]) -> Vec<u8> {
    let mut halves = [0xcbf2_9ce4_8422_2325_u64, 0x8422_2325_cbf2_9ce4_u64];
    for byte in bytes {
        for half in &mut halves {
            *half ^= u64::from(*byte);
            *half = half.wrapping_mul(0x0100_0000_01b3);
        }
    }
    halves.iter().flat_map(|half| half.to_be_bytes()).collect()
}

fn place_pages(
    pdf: &Pdf,
    pdfs: &[Pdf],
    placed: &[Placed],
    tree: ObjRef,
    numbers: &Numbers<'_>,
    writer: &mut Writer,
    rewrites: &mut HashMap<ObjRef, Rewrite>,
) -> Result<Vec<ObjRef>, Refused> {
    let own = pdf.pages();
    let mut seen = HashSet::new();
    let mut kids = Vec::new();
    let mut others = Vec::new();
    for placement in placed {
        if placement.source != 0 {
            kids.push(None);
            others.push(*placement);
            continue;
        }
        let page = own.get(placement.page).ok_or(Refused::NoPage {
            source: 0,
            page: placement.page,
        })?;
        let reference = page_reference(page)?;
        let first = seen.insert(reference);
        let parent = page.raw().get_ref("Parent");
        if first && placement.turns % 4 == 0 && parent == Some(tree) {
            kids.push(Some(reference));
            continue;
        }
        let annotations = match first {
            true => Annotations::Kept,
            false => Annotations::Dropped,
        };
        let rewrite = page_rewrite(
            page,
            pdf.xref(),
            tree,
            Some(tree),
            placement.turns,
            annotations,
            &mut Same,
        );
        match first {
            true => {
                rewrites.insert(reference, rewrite);
                kids.push(Some(reference));
            }
            false => {
                let target = numbers.next().ok_or(Refused::Damaged)?;
                let mut body = Vec::new();
                put_dict(&mut body, page.raw(), &rewrite, &mut Same, 0);
                writer.object(target, &body);
                if writer.too_big() {
                    return Err(Refused::TooLarge);
                }
                kids.push(Some(target));
            }
        }
    }
    let mut copied = copy_pages(pdfs, &others, tree, numbers, writer)?.into_iter();
    Ok(kids
        .into_iter()
        .filter_map(|kid| kid.or_else(|| copied.next()))
        .collect())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Encoding {
    WinAnsi,
    Ascii,
}

impl Encoding {
    fn encode(self, line: &str) -> Option<Vec<u8>> {
        line.chars()
            .map(|character| {
                let code = u32::from(character);
                match (self, code) {
                    (_, 0x09 | 0x0d | 0x20..=0x7e) => Some(code as u8),
                    (Self::WinAnsi, 0xa0..=0xff) => Some(code as u8),
                    (Self::WinAnsi, _) => WIN_ANSI_HIGH
                        .iter()
                        .position(|high| *high == character && character != '\0')
                        .map(|index| 0x80 + index as u8),
                    (Self::Ascii, _) => None,
                }
            })
            .collect()
    }
}

fn font_encoding(font: &Dict<'_>) -> Option<Encoding> {
    let subtype = font.get::<Name<'_>>("Subtype")?;
    if !matches!(subtype.as_ref(), b"Type1" | b"TrueType" | b"MMType1") {
        return None;
    }
    let win_ansi = match font.get::<Object<'_>>("Encoding") {
        Some(Object::Name(name)) => name.as_ref() == b"WinAnsiEncoding",
        Some(Object::Dict(encoding)) => {
            encoding
                .get::<Name<'_>>("BaseEncoding")
                .is_some_and(|base| base.as_ref() == b"WinAnsiEncoding")
                && !encoding.contains_key("Differences")
        }
        _ => false,
    };
    Some(match win_ansi {
        true => Encoding::WinAnsi,
        false => Encoding::Ascii,
    })
}

fn text_string(value: &str) -> Vec<u8> {
    let plain = value
        .chars()
        .all(|character| matches!(character, ' '..='~' | '\n' | '\r' | '\t'));
    let bytes = match plain {
        true => value.as_bytes().to_vec(),
        false => [0xfe, 0xff]
            .into_iter()
            .chain(value.encode_utf16().flat_map(u16::to_be_bytes))
            .collect(),
    };
    let mut out = Vec::new();
    put_hex(&mut out, &bytes);
    out
}

struct Look<'a> {
    form: Dict<'a>,
}

impl<'a> Look<'a> {
    fn appearance(
        &self,
        found: &Found<'a>,
        widget: &Dict<'a>,
        lines: &[String],
        selected: Option<usize>,
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let rect = widget.get::<Rect>("Rect")?;
        let width = (rect.x1 - rect.x0).abs() as f32;
        let height = (rect.y1 - rect.y0).abs() as f32;
        let appearance = widget
            .get::<PdfString<'_>>("DA")
            .or_else(|| match found.inherited("DA") {
                Some(Object::String(appearance)) => Some(appearance),
                _ => None,
            })
            .or_else(|| self.form.get::<PdfString<'_>>("DA"))?;
        let appearance = std::str::from_utf8(appearance.as_bytes()).ok()?;
        let mut tokens: Vec<String> = appearance.split_whitespace().map(str::to_owned).collect();
        let at = tokens.iter().position(|token| token == "Tf")?;
        let font = tokens
            .get(at.checked_sub(2)?)?
            .strip_prefix('/')?
            .to_owned();
        let size: f32 = tokens.get(at - 1)?.parse().ok()?;
        let fonts = self.form.get::<Dict<'a>>("DR")?.get::<Dict<'a>>("Font")?;
        let encoding = font_encoding(&fonts.get::<Dict<'a>>(font.as_str())?)?;
        let encoded: Vec<Vec<u8>> = lines
            .iter()
            .map(|line| encoding.encode(line))
            .collect::<Option<_>>()?;
        let single = lines.len() <= 1 && selected.is_none();
        let size = match size > 0.0 && size.is_finite() {
            true => size,
            false if single => DEFAULT_FONT_SIZE
                .min((height - 2.0 * PADDING) * 0.75)
                .max(1.0),
            false => DEFAULT_FONT_SIZE,
        };
        tokens[at - 1] = format!("{size}");
        let leading = size * LEADING;
        let top = match single {
            true => (height - size) / 2.0 + 0.22 * size,
            false => height - PADDING - size,
        };
        if !(width.is_finite() && height.is_finite() && leading.is_finite() && top.is_finite()) {
            return None;
        }
        let mut content = format!(
            "/Tx BMC\nq\n{PADDING} {PADDING} {} {} re W n\n",
            (width - 2.0 * PADDING).max(0.0),
            (height - 2.0 * PADDING).max(0.0)
        )
        .into_bytes();
        if let Some(selected) = selected {
            let y = top - selected as f32 * leading - 0.25 * size;
            content.extend_from_slice(
                format!(
                    "0.6 0.75 0.95 rg 1 {y} {} {leading} re f\n",
                    (width - 2.0).max(0.0)
                )
                .as_bytes(),
            );
        }
        content.extend_from_slice(
            format!(
                "BT\n{}\n{} {top} Td\n{leading} TL\n",
                tokens.join(" "),
                PADDING * 2.0
            )
            .as_bytes(),
        );
        for (index, line) in encoded.iter().enumerate() {
            if index > 0 {
                content.extend_from_slice(b"T* ");
            }
            put_hex(&mut content, line);
            content.extend_from_slice(b" Tj\n");
        }
        content.extend_from_slice(b"ET\nQ\nEMC");
        let font_raw = fonts.get_raw::<Object<'_>>(font.as_str())?;
        let mut resources = b"<< /Font << ".to_vec();
        put_name(&mut resources, font.as_bytes());
        resources.push(b' ');
        resources.extend_from_slice(&raw_bytes(&font_raw, &mut Same));
        resources.extend_from_slice(b" >> >>");
        let mut dict = Rewrite::new();
        dict.insert(b"Type".to_vec(), Some(b"/XObject".to_vec()));
        dict.insert(b"Subtype".to_vec(), Some(b"/Form".to_vec()));
        let mut bbox = b"[0 0 ".to_vec();
        put_number(&mut bbox, f64::from(width));
        bbox.push(b' ');
        put_number(&mut bbox, f64::from(height));
        bbox.push(b']');
        dict.insert(b"BBox".to_vec(), Some(bbox));
        dict.insert(b"Resources".to_vec(), Some(resources));
        dict.insert(
            b"Length".to_vec(),
            Some(content.len().to_string().into_bytes()),
        );
        let mut written = Vec::new();
        put_dict(&mut written, &Dict::empty(), &dict, &mut Same, 0);
        Some((written, content))
    }
}

fn wants_on(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "on" | "yes" | "true" | "1" | "checked" => Some(true),
        "off" | "no" | "false" | "0" | "" | "unchecked" => Some(false),
        _ => None,
    }
}

fn fill(
    pdf: &Pdf,
    catalog: &Dict<'_>,
    values: &[(String, String)],
    numbers: &Numbers<'_>,
    writer: &mut Writer,
    rewrites: &mut HashMap<ObjRef, Rewrite>,
) -> Result<(), Refused> {
    let fields = terminal_fields(pdf.xref(), catalog);
    let look = Look {
        form: catalog
            .get::<Dict<'_>>("AcroForm")
            .unwrap_or_else(Dict::empty),
    };
    for (name, value) in values {
        let found = fields
            .iter()
            .find(|found| found.name == *name)
            .ok_or_else(|| Refused::NoField(name.clone()))?;
        let invalid = || Refused::Value(name.clone());
        let holder = found.reference.ok_or(Refused::Damaged)?;
        let mut set = |reference: ObjRef, key: &[u8], value: Option<Vec<u8>>| {
            rewrites
                .entry(reference)
                .or_default()
                .insert(key.to_vec(), value);
        };
        let mut appear = |lines: Vec<String>, selected: Option<usize>, set: &mut SetKey<'_>| {
            for (reference, widget) in &found.widgets {
                let reference = reference.ok_or(Refused::Damaged)?;
                let (dict, content) = look
                    .appearance(found, widget, &lines, selected)
                    .ok_or_else(|| Refused::Font(name.clone()))?;
                let stream = numbers.next().ok_or(Refused::Damaged)?;
                writer.stream(stream, &dict, &content);
                if writer.too_big() {
                    return Err(Refused::TooLarge);
                }
                set(
                    reference,
                    b"AP",
                    Some([b"<< /N ".as_slice(), &reference_bytes(stream), b" >>"].concat()),
                );
            }
            Ok::<(), Refused>(())
        };
        match found.kind() {
            FieldKind::Text { multiline } => {
                let value = value.replace("\r\n", "\n");
                if !multiline && value.contains('\n') {
                    return Err(invalid());
                }
                set(holder, b"V", Some(text_string(&value)));
                appear(
                    value.split('\n').map(str::to_owned).collect(),
                    None,
                    &mut set,
                )?;
            }
            FieldKind::Choice { list, edit } => {
                let (choices, _) = found.choices();
                let chosen = choices.iter().position(|(export, shown)| {
                    shown == value || export.as_slice() == value.as_bytes()
                });
                let (export, shown) = match (chosen, edit) {
                    (Some(index), _) => (choices[index].0.clone(), choices[index].1.clone()),
                    (None, true) if !value.contains('\n') => {
                        (value.as_bytes().to_vec(), value.clone())
                    }
                    _ => return Err(invalid()),
                };
                let mut written = Vec::new();
                put_hex(&mut written, &export);
                set(holder, b"V", Some(written));
                set(holder, b"I", None);
                match list {
                    true => appear(
                        choices.into_iter().map(|(_, shown)| shown).collect(),
                        chosen,
                        &mut set,
                    )?,
                    false => appear(vec![shown], None, &mut set)?,
                }
            }
            FieldKind::Check | FieldKind::Radio => {
                let states = found.states();
                let state = match states.iter().find(|state| *state == value) {
                    Some(state) => state.clone(),
                    None => match (found.kind(), wants_on(value)) {
                        (_, Some(false)) => OFF.to_owned(),
                        (FieldKind::Check, Some(true)) => {
                            states.first().ok_or_else(invalid)?.clone()
                        }
                        _ => return Err(invalid()),
                    },
                };
                set(holder, b"V", Some(name_bytes(&state)));
                for (reference, widget) in &found.widgets {
                    let reference = reference.ok_or(Refused::Damaged)?;
                    let shown = match on_states(widget).contains(&state) {
                        true => state.as_str(),
                        false => OFF,
                    };
                    set(reference, b"AS", Some(name_bytes(shown)));
                }
            }
            FieldKind::Signature | FieldKind::Button => return Err(invalid()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use crate::pdf::worker::document_text;

    fn file(objects: &[String]) -> Vec<u8> {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        let start = bytes.len();
        bytes.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f\r\n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            bytes.extend_from_slice(format!("{offset:010} 00000 n\r\n").as_bytes());
        }
        bytes.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{start}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        bytes
    }

    fn page(parent: u32, contents: u32) -> String {
        format!("<< /Type /Page /Parent {parent} 0 R /Contents {contents} 0 R >>")
    }

    fn words(text: &str) -> String {
        let content = format!("BT /F 12 Tf 72 700 Td ({text}) Tj ET");
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    }

    fn pages(texts: &[&str]) -> Vec<u8> {
        let font = "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_owned();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            String::new(),
            font,
            "<< /Type /Pages /Parent 2 0 R /Kids [] /Count 0 /Rotate 90 >>".to_owned(),
        ];
        let mut kids = Vec::new();
        let mut nested = Vec::new();
        for (index, text) in texts.iter().enumerate() {
            let number = objects.len() as u32 + 1;
            let parent = match index == texts.len() - 1 && index > 0 {
                true => 4,
                false => 2,
            };
            objects.push(page(parent, number + 1));
            objects.push(words(text));
            match parent {
                4 => nested.push(number),
                _ => kids.push(number),
            }
        }
        let list = |numbers: &[u32]| {
            numbers
                .iter()
                .map(|number| format!("{number} 0 R"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        objects[3] = format!(
            "<< /Type /Pages /Parent 2 0 R /Kids [{}] /Count {} /Rotate 90 >>",
            list(&nested),
            nested.len()
        );
        if !nested.is_empty() {
            kids.push(4);
        }
        objects[1] = format!(
            "<< /Type /Pages /Kids [{}] /Count {} /MediaBox [0 0 612 792] /Resources << /Font << /F 3 0 R >> >> >>",
            list(&kids),
            texts.len()
        );
        file(&objects)
    }

    fn form_file() -> Vec<u8> {
        file(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 6 0 R >> >> >> >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /Annots [4 0 R 5 0 R] /Resources << >> >>".to_owned(),
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /Rect [72 700 272 720] /P 3 0 R >>".to_owned(),
            "<< /Type /Annot /Subtype /Widget /FT /Btn /T (agree) /Rect [72 650 86 664] /P 3 0 R /V /Off /AS /Off /AP << /N << /Yes 7 0 R /Off 8 0 R >> >> >>".to_owned(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
            "<< /Type /XObject /Subtype /Form /BBox [0 0 14 14] /Length 0 >>\nstream\n\nendstream".to_owned(),
            "<< /Type /XObject /Subtype /Form /BBox [0 0 14 14] /Length 0 >>\nstream\n\nendstream".to_owned(),
        ])
    }

    fn words_of(bytes: Vec<u8>) -> String {
        document_text(bytes, 1 << 20)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join("")
    }

    fn run(sources: &[&[u8]], change: &Change, made: Made) -> Result<Edited, Refused> {
        let sources: Vec<Arc<Vec<u8>>> = sources
            .iter()
            .map(|bytes| Arc::new(bytes.to_vec()))
            .collect();
        edit(&sources, change, made)
    }

    #[test]
    fn pages_and_forms_change_by_appending_and_readers_see_the_change() {
        let first = pages(&["one", "two", "three"]);
        let second = pages(&["four", "five"]);
        let change = Change {
            pages: Some(vec![
                Pages::one(0, 2, 0),
                Pages::one(1, 1, 1),
                Pages::one(0, 0, 1),
                Pages::one(0, 0, 0),
            ]),
            fields: Vec::new(),
        };
        let updated = run(&[&first, &second], &change, Made::Update).unwrap();
        assert!(
            updated.bytes.starts_with(&first),
            "an update keeps the earlier file"
        );
        assert_eq!(words_of(updated.bytes.clone()), "threefiveoneone");
        let pdf = Pdf::new(Arc::new(updated.bytes.clone())).unwrap();
        let turned: Vec<u32> = pdf
            .pages()
            .iter()
            .map(|page| degrees(page.rotation()))
            .collect();
        assert_eq!(turned, [90, 180, 90, 0]);

        let again = Change {
            pages: Some(vec![Pages {
                source: 0,
                first: 1,
                last: None,
                turns: 3,
            }]),
            fields: Vec::new(),
        };
        let twice = run(&[&updated.bytes], &again, Made::Update).unwrap();
        assert_eq!(words_of(twice.bytes.clone()), "fiveoneone");
        let made = run(
            &[&twice.bytes, &first],
            &Change {
                pages: Some(vec![Pages::one(1, 1, 0), Pages::one(0, 0, 0)]),
                fields: Vec::new(),
            },
            Made::New,
        )
        .unwrap();
        assert!(!made.bytes.windows(5).any(|window| window == b"three"));
        assert_eq!(words_of(made.bytes), "twofive");

        let form = form_file();
        let filled = Change {
            pages: None,
            fields: vec![
                ("name".to_owned(), "Åsa (née Berg)".to_owned()),
                ("agree".to_owned(), "on".to_owned()),
            ],
        };
        let updated = run(&[&form], &filled, Made::Update).unwrap();
        assert!(updated.bytes.starts_with(&form));
        let pdf = Pdf::new(Arc::new(updated.bytes.clone())).unwrap();
        let (fields, signatures) = super::form(&pdf);
        let values: Vec<(&str, &str)> = fields
            .iter()
            .map(|field| (field.name.as_str(), field.value.as_str()))
            .collect();
        assert_eq!(values, [("name", "Åsa (née Berg)"), ("agree", "Yes")]);
        assert!(signatures.is_empty());
        assert!(document_text(updated.bytes, 1 << 20).contains("Åsa (née Berg)"));
        let refused = |field: &str, value: &str| {
            let change = Change {
                pages: None,
                fields: vec![(field.to_owned(), value.to_owned())],
            };
            run(&[&form], &change, Made::Update).unwrap_err()
        };
        assert_eq!(
            refused("nobody", "x"),
            Refused::NoField("nobody".to_owned())
        );
        assert_eq!(
            refused("agree", "maybe"),
            Refused::Value("agree".to_owned())
        );
        assert_eq!(refused("name", "名前"), Refused::Font("name".to_owned()));
        let tabbed = run(
            &[&form],
            &Change {
                pages: None,
                fields: vec![("name".to_owned(), "a\tb".to_owned())],
            },
            Made::Update,
        )
        .unwrap();
        let pdf = Pdf::new(Arc::new(tabbed.bytes)).unwrap();
        let (fields, _) = super::form(&pdf);
        assert_eq!(fields[0].value, "a b");
    }

    #[test]
    fn copies_of_pages_are_stopped_before_they_grow_past_the_bound() {
        let bytes = pages(&["one", "two"]);
        let one = Pdf::new(Arc::new(bytes.clone())).unwrap();
        let two = Pdf::new(Arc::new(bytes.clone())).unwrap();
        let same = |turns| Placed {
            source: 0,
            page: 0,
            turns,
        };
        assert_eq!(
            new_file(&[one], &[same(0), same(0)], 40),
            Err(Refused::TooLarge)
        );
        let pdfs = [two];
        let placed = vec![same(1), same(0)];
        assert_eq!(
            update(&bytes, &pdfs[0], &pdfs, Some(&placed), &[], 40),
            Err(Refused::TooLarge)
        );
    }

    #[test]
    fn a_page_reached_only_through_its_contents_stops_the_copies_that_grow_past_the_bound() {
        let padded = "x".repeat(4096);
        let content = format!("BT ({padded}) Tj ET");
        let bytes = file(&[
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] /Resources << >> >>"
                .to_owned(),
            "<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_owned(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ]);
        let pdf = Pdf::new(Arc::new(bytes)).unwrap();
        assert_eq!(
            new_file(
                &[pdf],
                &[Placed {
                    source: 0,
                    page: 0,
                    turns: 0
                }],
                4096
            ),
            Err(Refused::TooLarge)
        );
    }

    #[test]
    fn a_form_whose_names_take_more_than_the_reader_takes_is_left_partly_unread() {
        let long = "a".repeat(MAX_FIELD_TEXT);
        let kids = (5..5004)
            .map(|number| format!("{number} 0 R"))
            .collect::<Vec<_>>();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R] >> >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 10 10] >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R >>".to_owned(),
            "<< /T (name) /FT /Tx >>".to_owned(),
            format!("<< /T ({long}) /Kids [{}] /FT /Tx >>", kids.join(" ")),
        ];
        objects.extend(std::iter::repeat_n("<< /T () /FT /Tx >>".to_owned(), 4999));
        let pdf = Pdf::new(Arc::new(file(&objects))).unwrap();
        let (fields, _) = form(&pdf);
        assert!(
            fields.iter().any(|field| field.name == "name"),
            "the budget stopped the whole form"
        );
        assert!(
            fields.len() < 5000,
            "no bound stopped {} fields sharing a long name",
            fields.len()
        );
    }

    #[test]
    fn hostile_files_are_refused_without_reaching_anything() {
        let keep = Change {
            pages: Some(vec![Pages::one(0, 0, 0)]),
            fields: Vec::new(),
        };
        assert_eq!(
            run(&[b"%PDF-1.7 nothing"], &keep, Made::New),
            Err(Refused::Unreadable(0))
        );
        let mut moved = pages(&["one", "two"]);
        let at = moved
            .windows(9)
            .rposition(|window| window == b"startxref")
            .unwrap();
        moved.truncate(at);
        moved.extend_from_slice(b"startxref\n9\n%%EOF\n");
        let turn = Change {
            pages: Some(vec![Pages::one(0, 1, 1), Pages::one(0, 0, 0)]),
            fields: Vec::new(),
        };
        assert_eq!(run(&[&moved], &turn, Made::Update), Err(Refused::Damaged));
        assert_eq!(
            words_of(run(&[&moved], &turn, Made::New).unwrap().bytes),
            "twoone"
        );
        let looped = file(&[
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /Resources 4 0 R /MediaBox [0 0 10 10] >>".to_owned(),
            "<< /Self 4 0 R /Deep [[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[1]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]] >>".to_owned(),
        ]);
        let made = run(
            &[&looped, &looped],
            &Change {
                pages: Some(vec![Pages::one(0, 0, 0), Pages::one(1, 0, 2)]),
                fields: Vec::new(),
            },
            Made::New,
        )
        .unwrap();
        assert_eq!(Pdf::new(Arc::new(made.bytes)).unwrap().pages().len(), 2);
        assert_eq!(
            run(
                &[&looped],
                &Change {
                    pages: Some(vec![Pages::one(0, 3, 0)]),
                    fields: Vec::new()
                },
                Made::New
            ),
            Err(Refused::NoPage { source: 0, page: 3 })
        );
        assert_eq!(
            run(
                &[&moved],
                &Change {
                    pages: Some(vec![Pages {
                        source: 0,
                        first: 0,
                        last: Some(3),
                        turns: 0
                    }]),
                    fields: Vec::new()
                },
                Made::New
            ),
            Err(Refused::NoPage { source: 0, page: 2 })
        );
    }

    #[test]
    fn an_update_skips_object_numbers_a_sparse_xref_keeps_above_its_size() {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
            "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>",
        ];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        offsets.push(bytes.len());
        bytes.extend_from_slice(
            b"7 0 obj\n<< /Length 9 >>\nstream\nBT () Tj ET\nendstream\nendobj\n",
        );
        let start = bytes.len();
        bytes.extend_from_slice(b"xref\n0 1\n0000000000 65535 f\r\n");
        bytes.extend_from_slice(b"1 3\n");
        for offset in &offsets[..3] {
            bytes.extend_from_slice(format!("{offset:010} 00000 n\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"7 1\n");
        bytes.extend_from_slice(format!("{:010} 00000 n\r\n", offsets[3]).as_bytes());
        bytes.extend_from_slice(b"trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n");
        bytes.extend_from_slice(format!("{start}\n%%EOF\n").as_bytes());
        let placed = (1..=3).map(|turns| Pages::one(0, 0, turns)).collect();
        let edited = run(
            &[&bytes],
            &Change {
                pages: Some(placed),
                fields: Vec::new(),
            },
            Made::Update,
        )
        .unwrap();
        let appended = &edited.bytes[bytes.len()..];
        assert!(
            !appended.windows(8).any(|window| window == b"7 0 obj\n"),
            "a new object shadowed the kept object 7: {:?}",
            String::from_utf8_lossy(appended)
        );
        assert_eq!(Pdf::new(Arc::new(edited.bytes)).unwrap().pages().len(), 3);
    }

    #[test]
    fn an_update_skips_object_numbers_taken_in_other_generations() {
        let mut bytes = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 100 100] >>",
            "<< /Type /Page /Parent 2 0 R /Contents 7 1 R >>",
        ];
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            bytes.extend_from_slice(format!("{} 0 obj\n{object}\nendobj\n", index + 1).as_bytes());
        }
        offsets.push(bytes.len());
        bytes.extend_from_slice(
            b"7 1 obj\n<< /Length 9 >>\nstream\nBT () Tj ET\nendstream\nendobj\n",
        );
        let start = bytes.len();
        bytes.extend_from_slice(b"xref\n0 1\n0000000000 65535 f\r\n");
        bytes.extend_from_slice(b"1 3\n");
        for offset in &offsets[..3] {
            bytes.extend_from_slice(format!("{offset:010} 00000 n\r\n").as_bytes());
        }
        bytes.extend_from_slice(b"7 1\n");
        bytes.extend_from_slice(format!("{:010} 00001 n\r\n", offsets[3]).as_bytes());
        bytes.extend_from_slice(b"trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n");
        bytes.extend_from_slice(format!("{start}\n%%EOF\n").as_bytes());
        let placed = (1..=3).map(|turns| Pages::one(0, 0, turns)).collect();
        let edited = run(
            &[&bytes],
            &Change {
                pages: Some(placed),
                fields: Vec::new(),
            },
            Made::Update,
        )
        .unwrap();
        let appended = &edited.bytes[bytes.len()..];
        assert!(
            !appended.windows(8).any(|window| window == b"7 0 obj\n"),
            "a new object shadowed object 7 in another generation: {:?}",
            String::from_utf8_lossy(appended)
        );
        assert_eq!(Pdf::new(Arc::new(edited.bytes)).unwrap().pages().len(), 3);
    }

    #[test]
    fn an_update_refuses_a_trailer_without_a_root() {
        let mut rootless = pages(&["one"]);
        let at = rootless
            .windows(b"/Root".len())
            .rposition(|window| window == b"/Root")
            .unwrap();
        rootless.splice(at..at + b"/Root".len(), *b"/Joot");
        let turn = Change {
            pages: Some(vec![Pages::one(0, 0, 1)]),
            fields: Vec::new(),
        };
        assert_eq!(
            run(&[&rootless], &turn, Made::Update),
            Err(Refused::Damaged)
        );
        assert_eq!(
            run(&[&rootless], &turn, Made::New).unwrap().pages,
            1,
            "the same pages are still taken into a new document"
        );
    }

    #[test]
    fn an_update_numbers_new_objects_above_every_existing_one() {
        let mut lying = pages(&["one", "two"]);
        let size = lying
            .windows(b"/Size 9".len())
            .rposition(|window| window == b"/Size 9")
            .unwrap();
        lying.splice(size..size + b"/Size 9".len(), *b"/Size 2");
        let twice = Change {
            pages: Some(vec![Pages::one(0, 1, 0), Pages::one(0, 1, 0)]),
            fields: Vec::new(),
        };
        let edited = run(&[&lying], &twice, Made::Update).unwrap();
        assert_eq!(words_of(edited.bytes), "twotwo");
    }

    #[test]
    fn a_teaser_trailer_in_the_xref_section_does_not_win_the_update() {
        let mut teaser = pages(&["one", "two"]);
        let at = teaser
            .windows(b"trailer".len())
            .rposition(|window| window == b"trailer")
            .unwrap();
        teaser.splice(at..at, *b"%trailer << /Size 999999 /Root 9 0 R >>\n");
        let turn = Change {
            pages: Some(vec![Pages::one(0, 1, 1), Pages::one(0, 0, 0)]),
            fields: Vec::new(),
        };
        assert!(
            matches!(
                run(&[&teaser], &turn, Made::Update),
                Err(Refused::Damaged | Refused::Unreadable(0))
            ),
            "an unread trailer was still used"
        );
    }

    #[test]
    fn a_form_leaves_out_text_larger_than_the_reader_takes() {
        let flag = "x".repeat(MAX_FIELD_TEXT + 1);
        let bytes = file(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R 5 0 R] /DA (/Helv 0 Tf 0 g) /DR << /Font << /Helv 6 0 R >> >> >> >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R /Annots [4 0 R 5 0 R] /Resources << >> >>".to_owned(),
            "<< /Type /Annot /Subtype /Widget /FT /Tx /T (name) /Rect [72 700 272 720] /P 3 0 R >>".to_owned(),
            format!("<< /Type /Annot /Subtype /Widget /FT /Tx /T ({flag}) /Rect [72 650 272 670] /P 3 0 R >>"),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_owned(),
        ]);
        let pdf = Pdf::new(Arc::new(bytes)).unwrap();
        let (fields, _) = form(&pdf);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].name, "name");
    }

    #[test]
    fn a_form_leaves_out_a_value_larger_than_the_reader_takes() {
        let long = "x".repeat(MAX_FIELD_TEXT + 1);
        let bytes = file(&[
            "<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [4 0 R] >> >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 10 10] >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R >>".to_owned(),
            format!("<< /T (name) /FT /Tx /V ({long}) >>"),
        ]);
        let pdf = Pdf::new(Arc::new(bytes)).unwrap();
        let (fields, _) = form(&pdf);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].value, "");
    }

    #[test]
    fn a_form_wider_in_one_array_than_the_reader_takes_is_left_partly_unread() {
        let filler = format!("{} 0 R ", 4).repeat(MAX_KIDS + 1);
        let bytes = file(&[
            format!("<< /Type /Catalog /Pages 2 0 R /AcroForm << /Fields [{filler} 5 0 R] >> >>"),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 10 10] >>".to_owned(),
            "<< /Type /Page /Parent 2 0 R >>".to_owned(),
            "<< /FT /Tx >>".to_owned(),
            "<< /T (real) /FT /Tx >>".to_owned(),
        ]);
        let pdf = Pdf::new(Arc::new(bytes)).unwrap();
        let (fields, _) = form(&pdf);
        assert!(
            !fields.iter().any(|field| field.name == "real"),
            "a wide form was read whole"
        );
    }
}
