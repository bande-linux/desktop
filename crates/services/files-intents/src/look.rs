use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use bande_fs::{Class, KindGroup, kind_of};
use bande_intents::{Describe, Limits, Ref, Refusal, Text, Url, Wanted};
use bande_search::{FILE_KEY, Usage};
use jiff::{Timestamp, Zoned, tz::TimeZone};
use rustix::fs::{OFlags, getxattr};
use sha2::{Digest, Sha256};

use crate::audience;
use crate::intents::{Access, File, Kind};
use crate::reach::{Held, Reached, Scope};
use crate::store::{DOMAIN, Files};

const ORIGIN: &str = "user.xdg.origin.url";
const LONGEST_ORIGIN: usize = 8 << 10;
const CHUNK: usize = 64 << 10;

/// `text` cut at a character to at most `LIMIT` bytes, for what a file says of itself.
pub fn shortened<const LIMIT: usize>(mut text: String) -> Text<LIMIT> {
    text.truncate(text.floor_char_boundary(LIMIT));
    Text(text)
}

pub fn zoned(time: SystemTime) -> Option<Zoned> {
    Some(Timestamp::try_from(time).ok()?.to_zoned(TimeZone::system()))
}

pub fn kind(metadata: &std::fs::Metadata, name: &str) -> Kind {
    if metadata.is_dir() {
        return Kind::Folder;
    }
    match kind_of(name) {
        KindGroup::Folders => Kind::Folder,
        KindGroup::Images => Kind::Picture,
        KindGroup::Music => Kind::Sound,
        KindGroup::Movies => Kind::Video,
        KindGroup::Documents | KindGroup::PdfDocuments => Kind::Document,
        KindGroup::Spreadsheets => Kind::Spreadsheet,
        KindGroup::Presentations => Kind::Presentation,
        KindGroup::Archives => Kind::Archive,
        KindGroup::Applications | KindGroup::DiskImages | KindGroup::Other => Kind::Other,
    }
}

/// When files were last opened, by the desktop's own record and the shared list of recent files.
pub fn last_used() -> HashMap<PathBuf, u64> {
    let listed = bande_search::recently_used_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .map(|xbel| bande_search::recently_used(&xbel))
        .unwrap_or_default();
    let usage = bande_search::usage_path().map(Usage::load);
    let opened = usage.iter().flat_map(|usage| usage.last_used(FILE_KEY));
    let mut used: HashMap<PathBuf, u64> = HashMap::new();
    for (path, at) in opened.chain(listed) {
        let latest = used.entry(path).or_insert(at);
        *latest = (*latest).max(at);
    }
    used
}

/// The time `seconds` after 1970.
pub fn at(seconds: u64) -> Option<Zoned> {
    let seconds = i64::try_from(seconds).ok()?;
    Some(
        Timestamp::from_second(seconds)
            .ok()?
            .to_zoned(TimeZone::system()),
    )
}

/// The digest of a file's content; nothing for what is not a file.
pub fn digest(path: &Path) -> std::io::Result<Option<String>> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = OFlags::NONBLOCK.bits();
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(i32::try_from(flags).unwrap_or(0))
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut digest = Sha256::new();
    let mut buffer = vec![0; CHUNK];
    loop {
        match file.read(&mut buffer)? {
            0 => break,
            read => digest.update(&buffer[..read]),
        }
    }
    Ok(Some(
        digest
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    ))
}

fn access(held: &Held) -> Access {
    let readable =
        |class| bande_fs::access(held.metadata.mode(), class) != bande_fs::Access::NoAccess;
    match (readable(Class::Others), readable(Class::Group)) {
        (true, _) => Access::Others,
        (false, true) if audience::is_shared_group(held.metadata.gid()) => Access::Group,
        _ => Access::Private,
    }
}

fn origin(held: &Held) -> Option<Url> {
    if held.metadata.is_symlink() {
        return None;
    }
    let mut value = vec![0; LONGEST_ORIGIN];
    let length = getxattr(held.itself(), ORIGIN, &mut value).ok()?;
    value.truncate(length);
    let url = zbus::zvariant::Str::from(String::from_utf8(value).ok()?);
    bande_intents::Value::decode(url.into())
}

impl Reached {
    /// Text that is the same while the content is: of a folder, what is in it.
    pub fn content(&self) -> Result<String, Refusal> {
        let metadata = &self.at.metadata;
        if !metadata.is_dir() {
            return Ok(self.at.identity().stamp(metadata));
        }
        let mut names: Vec<String> = std::fs::read_dir(self.at.itself())
            .and_then(|entries| {
                entries
                    .map(|entry| {
                        let entry = entry?;
                        let metadata = entry.metadata()?;
                        let name = bande_xdg::percent_encode(Path::new(&entry.file_name()));
                        Ok(format!(
                            "{name} {}",
                            crate::tokens::Identity::of(&metadata).stamp(&metadata)
                        ))
                    })
                    .collect::<std::io::Result<_>>()
            })
            .map_err(|error| Refusal::failed(error.to_string()))?;
        names.sort();
        Ok(names.join("\n"))
    }

    /// Its name as the caller may be told it.
    pub fn label(&self, limits: &Limits, domain: &str) -> String {
        match limits.allows(domain, bande_intents::Effect::ReadForeign) {
            true => self.shown_name(),
            false => self.file.to_string(),
        }
    }

    /// Where it is, as the caller may be told it.
    pub fn place(&self, limits: &Limits, domain: &str) -> String {
        match limits.allows(domain, bande_intents::Effect::ReadForeign) {
            true => self.at.path.to_string_lossy().into_owned(),
            false => self.file.to_string(),
        }
    }

    pub fn shown_name(&self) -> String {
        match &self.trashed {
            Some(item) => item.name(),
            None => self.at.shown_name(),
        }
    }
}

impl Files {
    pub fn file(&self, reached: &Reached, wanted: &Wanted) -> Result<File, Refusal> {
        let metadata = &reached.at.metadata;
        let name = reached.shown_name();
        let when = |wanted: bool, time: std::io::Result<SystemTime>| {
            wanted.then(|| time.ok().and_then(zoned)).flatten()
        };
        let used = wanted.has("used").then(|| {
            let seconds = last_used().get(&reached.at.path).copied()?;
            at(seconds)
        });
        let digest = match wanted.has("digest") && metadata.is_file() {
            true => digest(&reached.at.itself())
                .map_err(|error| Refusal::failed(error.to_string()))?
                .map(Text::from),
            false => None,
        };
        Ok(File {
            reference: reached.file.clone(),
            title: name.as_str().into(),
            name: wanted.has("name").then(|| name.as_str().into()),
            size: metadata
                .is_file()
                .then(|| i64::try_from(metadata.len()).unwrap_or(i64::MAX)),
            kind: wanted.has("kind").then(|| kind(metadata, &name)),
            modified: when(wanted.has("modified"), metadata.modified()),
            created: when(wanted.has("created"), metadata.created()),
            used: used.flatten(),
            access: wanted.has("access").then(|| access(&reached.at)),
            origin: match wanted.has("origin") {
                true => origin(&reached.at),
                false => None,
            },
            digest,
            trashed: Some(reached.trashed.is_some()),
        })
    }
}

impl Describe<File> for Files {
    fn describe(
        &self,
        file: &Ref<File>,
        wanted: &Wanted,
        limits: &Limits,
    ) -> Result<File, Refusal> {
        self.file(&self.reach(file, &Scope::new(limits, DOMAIN))?, wanted)
    }
}
