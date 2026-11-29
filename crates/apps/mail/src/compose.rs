use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::PathBuf;

use bande_datetime::DateFormats;
use bande_l10n::tr;
use bande_mail_core::mime::{encoded_words, quoted_printable, unique_token, wrapped_base64};
use jiff::Zoned;
use jiff::tz::TimeZone;
use mailparse::MailHeaderMap;

use crate::message::{Address, Attachment, Content, Envelope, parse_addresses};
use crate::store::MessageId;
use crate::ui::format::full_date;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Draft {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub subject: String,
    pub body: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub attachments: Vec<Attachment>,
    pub sign: bool,
    pub encrypt: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Original {
    pub id: MessageId,
    pub message_id: String,
}

impl Original {
    fn header(&self, name: &str) -> String {
        format!(
            "{name}: {} {}\r\n",
            self.id,
            sanitized_header_text(&self.message_id)
        )
    }

    fn parse(value: &str) -> Option<Self> {
        let value = value.trim();
        let (id, message_id) = value.split_once(' ').unwrap_or((value, ""));
        Some(Self {
            id: id.parse().ok()?,
            message_id: message_id.trim().to_owned(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outgoing {
    pub draft: Draft,
    pub answering: Option<Original>,
    pub replaces: Option<Original>,
    pub unsent: Option<PathBuf>,
    /// The agent that wrote or last changed it.
    pub by_agent: Option<String>,
}

const ANSWERING: &str = "X-Bande-Answering";
const BY_AGENT: &str = "X-Bande-By-Agent";
const REPLACES: &str = "X-Bande-Replaces";
const SECURITY: &str = "X-Bande-Security";
const SIGN: &str = "sign";
const ENCRYPT: &str = "encrypt";

impl Draft {
    pub fn recipients(&self) -> Vec<String> {
        let mut recipients = Vec::new();
        for address in self.to.iter().chain(&self.cc).chain(&self.bcc) {
            let email = address.email.trim().to_owned();
            if !email.is_empty() && !recipients.contains(&email) {
                recipients.push(email);
            }
        }
        recipients
    }
}

fn prefixed(prefix: &str, subject: &str) -> String {
    let trimmed = subject.trim();
    let already = trimmed
        .get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix));
    match already {
        true => trimmed.to_owned(),
        false => format!("{prefix} {trimmed}"),
    }
}

fn quoted(text: &str) -> String {
    text.replace("\r\n", "\n")
        .trim_end()
        .lines()
        .map(|line| match line.starts_with('>') {
            true => format!(">{line}"),
            false => format!("> {line}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn same_person(a: &Address, b: &Address) -> bool {
    a.email.eq_ignore_ascii_case(&b.email)
}

pub fn reply(original: &Content, me: &Address, all: bool, attribution: Option<&str>) -> Draft {
    let envelope = &original.envelope;
    let primary = match envelope.reply_to.is_empty() {
        true => envelope.from.clone(),
        false => envelope.reply_to.clone(),
    };
    let mut to = primary;
    let mut cc = Vec::new();
    if all {
        for address in &envelope.to {
            if !same_person(address, me) && !to.iter().any(|known| same_person(known, address)) {
                to.push(address.clone());
            }
        }
        for address in &envelope.cc {
            if !same_person(address, me) && !to.iter().any(|known| same_person(known, address)) {
                cc.push(address.clone());
            }
        }
    }
    if to.is_empty() {
        to = envelope.from.clone();
    }
    let mut references = envelope.references.clone();
    references.extend(envelope.message_id.clone());
    Draft {
        from: me.clone(),
        to,
        cc,
        subject: prefixed("Re:", &envelope.subject),
        body: attribution
            .map(|attribution| format!("\n\n{attribution}\n{}\n", quoted(&original.text())))
            .unwrap_or_default(),
        in_reply_to: envelope.message_id.clone(),
        references,
        encrypt: original.security.encrypted.is_some(),
        ..Draft::default()
    }
}

/// The line above a quoted message: when it was written, and by whom.
pub fn attribution(envelope: &Envelope, zone: &TimeZone, formats: &DateFormats) -> String {
    tr!(
        "On {date}, {name} wrote:",
        date = envelope
            .date
            .map(|date| full_date(date, zone, formats))
            .unwrap_or_default(),
        name = envelope.sender().shown().to_owned()
    )
}

/// The lines above a forwarded message.
pub fn forward_heading(envelope: &Envelope, zone: &TimeZone, formats: &DateFormats) -> String {
    let names = |addresses: &[Address]| {
        addresses
            .iter()
            .map(Address::full)
            .collect::<Vec<_>>()
            .join(", ")
    };
    tr!(
        "Begin forwarded message:\n\nFrom: {from}\nSubject: {subject}\nDate: {date}\nTo: {to}",
        from = names(&envelope.from),
        date = envelope
            .date
            .map(|date| full_date(date, zone, formats))
            .unwrap_or_default(),
        subject = envelope.subject.clone(),
        to = names(&envelope.to)
    )
}

pub fn forward(original: &Content, me: &Address, heading: &str) -> Draft {
    Draft {
        from: me.clone(),
        subject: prefixed("Fwd:", &original.envelope.subject),
        body: format!("\n\n{heading}\n\n{}\n", original.text().trim_end()),
        attachments: original.attachments.clone(),
        encrypt: original.security.encrypted.is_some(),
        ..Draft::default()
    }
}

pub fn signed(body: &str, signature: &str) -> String {
    match signature.trim_end() {
        "" => body.to_owned(),
        signature => format!("\n\n{signature}{body}"),
    }
}

const MAX_UNSENT: u64 = 256 << 20;
/// The largest file that can be attached.
pub const MAX_ATTACHMENT: u64 = 25 << 20;

pub fn unsent_folder() -> Option<PathBuf> {
    bande_xdg::data_home().map(|data| data.join("bande-mail/unsent"))
}

pub fn keep_unsent(outgoing: &Outgoing) -> io::Result<()> {
    let Some(path) = &outgoing.unsent else {
        return Ok(());
    };
    if let Some(folder) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(folder)?;
    }
    let staging = path.with_extension("eml.new");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&staging)?;
    let mut metadata = String::new();
    metadata.extend(
        outgoing
            .answering
            .as_ref()
            .map(|original| original.header(ANSWERING)),
    );
    metadata.extend(
        outgoing
            .replaces
            .as_ref()
            .map(|original| original.header(REPLACES)),
    );
    if let Some(agent) = &outgoing.by_agent {
        metadata.push_str(&format!(
            "{BY_AGENT}: {}\r\n",
            encoded_words(&sanitized_header_text(agent))
        ));
    }
    let draft = &outgoing.draft;
    let security = [(draft.sign, SIGN), (draft.encrypt, ENCRYPT)]
        .into_iter()
        .filter_map(|(on, word)| on.then_some(word))
        .collect::<Vec<_>>();
    if !security.is_empty() {
        metadata.push_str(&format!("{SECURITY}: {}\r\n", security.join(" ")));
    }
    file.write_all(metadata.as_bytes())?;
    file.write_all(&build_kept(&outgoing.draft, &Zoned::now()))?;
    file.sync_all()?;
    std::fs::rename(&staging, path)?;
    match path.parent() {
        Some(folder) => std::fs::File::open(folder)?.sync_all(),
        None => Ok(()),
    }
}

pub fn forget_unsent(outgoing: &Outgoing) {
    if let Some(path) = &outgoing.unsent
        && let Err(error) = std::fs::remove_file(path)
        && error.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!("cannot remove {}: {error}", path.display());
    }
}

fn recovered(raw: &[u8], unsent: PathBuf) -> Outgoing {
    let value = |name: &str| {
        mailparse::parse_headers(raw)
            .ok()
            .and_then(|(headers, _)| headers.get_first_value(name))
    };
    let original = |name: &str| value(name).and_then(|value| Original::parse(&value));
    let security = value(SECURITY).unwrap_or_default();
    let marked = |word: &str| security.split_whitespace().any(|known| known == word);
    let content = Content::parse(raw);
    let body = content.text().replace("\r\n", "\n");
    let envelope = content.envelope;
    Outgoing {
        draft: Draft {
            from: envelope.from.into_iter().next().unwrap_or_default(),
            to: envelope.to,
            cc: envelope.cc,
            bcc: envelope.bcc,
            subject: envelope.subject,
            body,
            in_reply_to: envelope.references.last().cloned(),
            references: envelope.references,
            attachments: content.attachments,
            sign: marked(SIGN),
            encrypt: marked(ENCRYPT),
        },
        answering: original(ANSWERING),
        replaces: original(REPLACES),
        unsent: Some(unsent),
        by_agent: value(BY_AGENT).map(|agent| agent.trim().to_owned()),
    }
}

/// The subject of a kept message, and the agent that wrote it, from the start of its file.
pub fn heading(head: &[u8]) -> (String, Option<String>) {
    let Ok((headers, _)) = mailparse::parse_headers(head) else {
        return (String::new(), None);
    };
    (
        headers.get_first_value("Subject").unwrap_or_default(),
        headers
            .get_first_value(BY_AGENT)
            .map(|agent| agent.trim().to_owned()),
    )
}

/// The unsent message kept at `path`.
pub fn read_unsent(path: PathBuf) -> io::Result<Outgoing> {
    if std::fs::metadata(&path)?.len() > MAX_UNSENT {
        return Err(io::Error::from(io::ErrorKind::FileTooLarge));
    }
    Ok(recovered(&std::fs::read(&path)?, path))
}

pub fn left_unsent() -> Vec<Outgoing> {
    let Some(entries) = unsent_folder().and_then(|folder| std::fs::read_dir(folder).ok()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "eml"))
        .filter_map(|path| {
            read_unsent(path.clone())
                .inspect_err(|error| tracing::warn!("cannot read {}: {error}", path.display()))
                .ok()
        })
        .collect()
}

fn decoded(text: &str) -> String {
    bande_xdg::percent_decode(&text.replace('+', "%2B"))
        .to_string_lossy()
        .into_owned()
}

pub fn from_mailto(url: &str) -> Option<Draft> {
    let rest = url
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("mailto:"))
        .map(|_| &url[7..])?;
    let (to, query) = rest.split_once('?').unwrap_or((rest, ""));
    let mut draft = Draft {
        to: parse_addresses(&decoded(to)),
        ..Draft::default()
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = decoded(value);
        match key.to_ascii_lowercase().as_str() {
            "to" => draft.to.extend(parse_addresses(&value)),
            "cc" => draft.cc.extend(parse_addresses(&value)),
            "subject" => draft.subject = value.split_whitespace().collect::<Vec<_>>().join(" "),
            "body" => draft.body = value.replace("\r\n", "\n"),
            "in-reply-to" => draft.in_reply_to = Some(value),
            _ => {}
        }
    }
    Some(draft)
}

fn header_address(address: &Address) -> String {
    let printable = |text: &str| -> String {
        text.chars()
            .filter(|character| !character.is_control())
            .collect()
    };
    let (name, email) = (printable(address.name.trim()), printable(&address.email));
    if name.is_empty() {
        return format!("<{email}>");
    }
    if !name.is_ascii() {
        return format!("{} <{email}>", encoded_words(&name));
    }
    Address { name, email }.full()
}

fn address_header(name: &str, addresses: &[Address]) -> Option<String> {
    (!addresses.is_empty()).then(|| {
        let joined = addresses
            .iter()
            .map(header_address)
            .collect::<Vec<_>>()
            .join(",\r\n ");
        format!("{name}: {joined}\r\n")
    })
}

fn sanitized_header_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn domain_of(address: &Address) -> &str {
    address
        .email
        .rsplit_once('@')
        .map_or("localhost", |(_, domain)| domain)
}

fn parameter(key: &str, value: &str) -> String {
    if value.is_ascii() {
        return format!("{key}=\"{}\"", value.replace(['"', '\\', '\r', '\n'], "_"));
    }
    let encoded = value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect::<String>();
    format!("{key}*=utf-8''{encoded}")
}

pub fn build_kept(draft: &Draft, now: &Zoned) -> Vec<u8> {
    let mut kept = address_header("Bcc", &draft.bcc)
        .unwrap_or_default()
        .into_bytes();
    kept.extend(build(draft, now));
    kept
}

pub fn build(draft: &Draft, now: &Zoned) -> Vec<u8> {
    let mut message = envelope_headers(draft, now);
    message.push_str(MIME_HEADERS);
    message.push_str(&entity(draft, "", ""));
    message.into_bytes()
}

pub const MIME_HEADERS: &str = "MIME-Version: 1.0\r\nUser-Agent: Bande Mail\r\n";

pub fn envelope_headers(draft: &Draft, now: &Zoned) -> String {
    let mut message = String::new();
    message.push_str(&format!(
        "Date: {}\r\n",
        now.strftime("%a, %d %b %Y %H:%M:%S %z")
    ));
    message.extend(address_header("From", std::slice::from_ref(&draft.from)));
    message.extend(address_header("To", &draft.to));
    message.extend(address_header("Cc", &draft.cc));
    message.push_str(&format!(
        "Subject: {}\r\n",
        encoded_words(&sanitized_header_text(&draft.subject))
    ));
    message.push_str(&format!(
        "Message-ID: <{}@{}>\r\n",
        unique_token(),
        domain_of(&draft.from)
    ));
    if let Some(parent) = &draft.in_reply_to {
        message.push_str(&format!(
            "In-Reply-To: {}\r\n",
            sanitized_header_text(parent)
        ));
    }
    if !draft.references.is_empty() {
        message.push_str(&format!(
            "References: {}\r\n",
            sanitized_header_text(&draft.references.join(" "))
        ));
    }
    message
}

pub fn boundary() -> String {
    format!("=_bande_{}", unique_token())
}

pub fn entity(draft: &Draft, hp: &str, headers: &str) -> String {
    let marker = match hp {
        "" => String::new(),
        hp => format!("; hp=\"{hp}\""),
    };
    let marker = marker.as_str();
    let text_part = |marker: &str, headers: &str| {
        format!(
            "Content-Type: text/plain; charset=utf-8{marker}\r\n{headers}Content-Transfer-Encoding: quoted-printable\r\n\r\n{}\r\n",
            quoted_printable(&draft.body)
        )
    };
    if draft.attachments.is_empty() {
        return text_part(marker, headers);
    }
    let boundary = boundary();
    let mut message =
        format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"{marker}\r\n{headers}\r\n");
    let text_part = text_part("", "");
    message.push_str(&format!("--{boundary}\r\n{text_part}"));
    for attachment in &draft.attachments {
        message.push_str(&format!(
            "--{boundary}\r\nContent-Type: {}; {}\r\nContent-Disposition: attachment; {}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n",
            attachment.mime,
            parameter("name", &attachment.name),
            parameter("filename", &attachment.name),
            wrapped_base64(&attachment.data),
        ));
    }
    message.push_str(&format!("--{boundary}--\r\n"));
    message
}
