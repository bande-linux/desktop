use std::path::Path;

use jiff::Timestamp;

use crate::model::{OWN, join, name, parent};
use bande_l10n::tr;

const LONGEST: usize = 255;

/// Names that are nobody's document: they stay where they are.
pub fn left_out(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    name == OWN
        || bande_fs::is_partial(name)
        || [".part", ".partial", ".crdownload", ".filepart"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
        || lower.starts_with(".~lock.") && lower.ends_with('#')
        || name.starts_with("~$")
        || name.starts_with(".#")
        || name.starts_with(".nfs")
        || name.starts_with(".fuse_hidden")
        || name.starts_with(".goutputstream-")
        || is_swap(&lower)
        || is_trash(name)
}

fn is_trash(name: &str) -> bool {
    name.strip_prefix(".Trash").is_some_and(|rest| {
        rest.is_empty()
            || rest.strip_prefix('-').is_some_and(|user| {
                !user.is_empty() && user.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

fn is_swap(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    lower.starts_with('.')
        && bytes.len() > 5
        && lower.is_char_boundary(bytes.len() - 4)
        && lower[bytes.len() - 4..].starts_with(".sw")
        && bytes[bytes.len() - 1].is_ascii_lowercase()
}

pub fn companion_of(name: &str) -> Option<&str> {
    ["-wal", "-journal", "-shm"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|base| !base.is_empty())
}

pub const DATABASE: &[u8; 16] = b"SQLite format 3\0";

/// Who made a conflict copy and when, as its name says it.
pub fn label(computer: &str, at: i64) -> String {
    let Ok(time) = Timestamp::from_nanosecond(i128::from(at)) else {
        return tr!("from {computer}", computer = computer.to_owned());
    };
    let time = time.to_zoned(jiff::tz::TimeZone::system());
    let formats = bande_datetime::DateFormats::from_env();
    tr!(
        "from {computer}, {date} {time}",
        computer = computer.to_owned(),
        date = formats.date(&time, false),
        time = formats.clock(&time)
    )
}

fn cut(text: &str, most: usize) -> &str {
    let mut end = most.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

pub fn conflict_path(path: &str, label: &str, number: u32) -> String {
    let file = Path::new(name(path));
    let extension = file
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .filter(|extension| extension.len() <= 32);
    let stem = match &extension {
        Some(_) => file.file_stem().unwrap_or_default(),
        None => file.as_os_str(),
    };
    let stem = stem.to_string_lossy();
    let extension = extension.unwrap_or_default();
    let label = label
        .chars()
        .map(|character| match character {
            '/' | '\\' => '-',
            ':' => '.',
            '"' | '*' | '<' | '>' | '?' | '|' => ' ',
            character if character.is_control() => ' ',
            character => character,
        })
        .collect::<String>();
    let label = cut(&label, 100);
    let suffix = if number < 2 {
        format!(" ({label}){extension}")
    } else {
        format!(" ({label}) {number}{extension}")
    };
    let stem = cut(&stem, LONGEST.saturating_sub(suffix.len()));
    join(parent(path), &format!("{stem}{suffix}"))
}

pub fn kept_name(computer: &str, at: i64, number: i64, path: &str) -> String {
    let start = format!("{computer}-{}-{number}-", at / crate::model::SECOND);
    let rest = cut(name(path), LONGEST.saturating_sub(start.len()));
    format!("{start}{rest}")
}

pub fn kept_since(kept: &str, computer: &str) -> Option<i64> {
    let rest = kept.strip_prefix(computer)?.strip_prefix('-')?;
    let (at, _) = rest.split_once('-')?;
    at.parse::<i64>().ok()?.checked_mul(crate::model::SECOND)
}
