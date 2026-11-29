use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};
use std::path::Path;
use std::rc::Rc;

use zip::ZipArchive;

use crate::listing::is_hidden;
use crate::ops::{EXECUTE, Format, Item, MOST_SCANNED, Spot, children, list_archive};

const HEAD: u64 = 64 << 10;
const LARGEST_PART: u64 = 1 << 20;
const MOST_ARCHIVED: u64 = 10_000;
const MACROS: [&str; 5] = ["vbaproject", "vbadata", "basic/", "scripts/", "activex"];
const VERSION_CONTROL: [&str; 8] = [
    ".git",
    ".hg",
    ".svn",
    ".bzr",
    ".jj",
    "_darcs",
    "CVS",
    ".fslckout",
];
const READ_BY_TOOLS: [&str; 10] = [
    "agents.md",
    "claude.md",
    "cmakecache.txt",
    "cmakelists.txt",
    "conanfile.txt",
    "constraints.txt",
    "gemini.md",
    "meson_options.txt",
    "skill.md",
    "sources.txt",
];
const REQUIREMENTS: &str = "requirements";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Magic(&'static [(usize, &'static [u8])]),
    Text,
    OpenDocument,
    OfficeDocument,
    Archive(Format),
}

const JPEG: Form = Form::Magic(&[(0, b"\xff\xd8\xff")]);
const TIFF: Form = Form::Magic(&[(0, b"II*\0"), (0, b"MM\0*")]);
const RIFF: Form = Form::Magic(&[(0, b"RIFF")]);
const OGG: Form = Form::Magic(&[(0, b"OggS")]);
const ISO_MEDIA: Form = Form::Magic(&[(4, b"ftyp")]);
const MATROSKA: Form = Form::Magic(&[(0, b"\x1a\x45\xdf\xa3")]);

const FORMS: [(&str, Form); 41] = [
    ("png", Form::Magic(&[(0, b"\x89PNG\r\n\x1a\n")])),
    ("jpg", JPEG),
    ("jpeg", JPEG),
    ("gif", Form::Magic(&[(0, b"GIF87a"), (0, b"GIF89a")])),
    ("webp", RIFF),
    ("bmp", Form::Magic(&[(0, b"BM")])),
    ("tif", TIFF),
    ("tiff", TIFF),
    ("heic", ISO_MEDIA),
    ("heif", ISO_MEDIA),
    ("avif", ISO_MEDIA),
    (
        "mp3",
        Form::Magic(&[
            (0, b"ID3"),
            (0, b"\xff\xfb"),
            (0, b"\xff\xf3"),
            (0, b"\xff\xf2"),
        ]),
    ),
    ("aac", Form::Magic(&[(0, b"\xff\xf1"), (0, b"\xff\xf9")])),
    ("flac", Form::Magic(&[(0, b"fLaC")])),
    ("wav", RIFF),
    ("ogg", OGG),
    ("oga", OGG),
    ("opus", OGG),
    ("ogv", OGG),
    ("m4a", ISO_MEDIA),
    ("mp4", ISO_MEDIA),
    ("m4v", ISO_MEDIA),
    ("mov", ISO_MEDIA),
    ("mkv", MATROSKA),
    ("webm", MATROSKA),
    ("avi", RIFF),
    ("pdf", Form::Magic(&[(0, b"%PDF-")])),
    ("rtf", Form::Magic(&[(0, b"{\\rtf")])),
    ("odt", Form::OpenDocument),
    ("ods", Form::OpenDocument),
    ("odp", Form::OpenDocument),
    ("docx", Form::OfficeDocument),
    ("xlsx", Form::OfficeDocument),
    ("pptx", Form::OfficeDocument),
    ("csv", Form::Text),
    ("md", Form::Text),
    ("markdown", Form::Text),
    ("txt", Form::Text),
    ("zip", Form::Archive(Format::Zip)),
    ("tgz", Form::Archive(Format::TarGzip)),
    ("tar", Form::Archive(Format::Tar)),
];

fn form(name: &str) -> Option<Form> {
    let extension = Path::new(name).extension()?.to_str()?.to_lowercase();
    FORMS
        .iter()
        .find(|(known, _)| *known == extension)
        .map(|(_, form)| *form)
        .or_else(|| match Format::of(Path::new(name))? {
            format @ (Format::TarGzip | Format::TarBzip2 | Format::TarXz | Format::TarZstd) => {
                Some(Form::Archive(format))
            }
            _ => None,
        })
}

fn suits_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    let read_by_tools = READ_BY_TOOLS.contains(&lower.as_str())
        || (lower.starts_with(REQUIREMENTS) && lower.ends_with(".txt"));
    !is_hidden(name)
        && !name.contains(char::is_control)
        && !VERSION_CONTROL
            .iter()
            .any(|known| known.eq_ignore_ascii_case(name))
        && !read_by_tools
}

fn is_text(head: &[u8]) -> bool {
    let valid = match std::str::from_utf8(head) {
        Ok(_) => true,
        Err(error) => error.error_len().is_none(),
    };
    valid && !head.contains(&0) && !head.starts_with(b"#!")
}

fn part(zip: &mut ZipArchive<BufReader<File>>, name: &str) -> Option<String> {
    let mut text = String::new();
    zip.by_name(name)
        .ok()?
        .take(LARGEST_PART)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn suits_package(file: File, form: Form) -> bool {
    let Ok(mut zip) = ZipArchive::new(BufReader::new(file)) else {
        return false;
    };
    let has_macros = zip.file_names().any(|name| {
        name.map_or(true, |name| {
            let lower = name.to_lowercase();
            MACROS
                .iter()
                .any(|known| lower.starts_with(known) || lower.contains(&format!("/{known}")))
        })
    });
    let described = match form {
        Form::OpenDocument => part(&mut zip, "mimetype")
            .is_some_and(|kind| kind.starts_with("application/vnd.oasis.opendocument.")),
        _ => part(&mut zip, "[Content_Types].xml")
            .is_some_and(|types| !types.to_lowercase().contains("macroenabled")),
    };
    described && !has_macros
}

fn suits_archive(file: File, format: Format) -> bool {
    let mut suits = true;
    let listed = list_archive(
        file,
        format,
        MOST_ARCHIVED,
        MOST_SCANNED,
        |name, _, kept| {
            let name = name.trim_start_matches("./");
            let is_folder = name.is_empty() || name.ends_with('/');
            let path = Path::new(name.trim_end_matches('/'));
            let names = path.components().all(|part| {
                matches!(part, std::path::Component::Normal(_))
                    && part.as_os_str().to_str().is_some_and(suits_name)
            });
            let known = path
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| {
                    form(name).is_some_and(|form| !matches!(form, Form::Archive(_)))
                });
            suits &= kept && names && (is_folder || known);
        },
    );
    suits && listed.is_some_and(|contents| contents.items < MOST_ARCHIVED)
}

fn suits_file(mut file: File, name: &str) -> io::Result<bool> {
    let Some(form) = form(name) else {
        return Ok(false);
    };
    let mut head = Vec::new();
    (&file).take(HEAD).read_to_end(&mut head)?;
    file.rewind()?;
    Ok(match form {
        Form::Magic(known) => known
            .iter()
            .any(|(at, magic)| head.get(*at..).is_some_and(|rest| rest.starts_with(magic))),
        Form::Text => is_text(&head),
        Form::OpenDocument | Form::OfficeDocument => suits_package(file, form),
        Form::Archive(format) => suits_archive(file, format),
    })
}

fn suits(spot: &Spot, name: &str) -> io::Result<bool> {
    if !suits_name(name) {
        return Ok(false);
    }
    let (metadata, item) = spot.open()?;
    match item {
        Item::Folder(folder) => suits_children(spot, &folder),
        Item::File(file) => {
            let runs = std::os::unix::fs::MetadataExt::mode(&metadata) & EXECUTE != 0;
            Ok(!runs && suits_file(file, name)?)
        }
        Item::Link(_) | Item::Special => Ok(false),
    }
}

fn suits_children(spot: &Spot, folder: &Rc<File>) -> io::Result<bool> {
    for child in children(folder)? {
        let Some(name) = child.to_str() else {
            return Ok(false);
        };
        if !suits(&spot.enter(folder, &child), name)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether an agent may make or change the item at `path` under the name `name`: pictures, sound,
/// video, documents without macros, plain text and archives of these, by extension and content, with
/// nothing hidden, run or read by a build tool, in the whole tree.
pub fn suits_tree(path: &Path, name: &str) -> io::Result<bool> {
    suits(&Spot::of(path)?, name)
}

/// Whether an agent may make or change something in `folder`: nothing under version control, and
/// nothing in or below the folders programs are found in.
pub fn suits_folder(folder: &Path) -> bool {
    let found_in = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&found_in)
        .filter(|program| program.is_absolute())
        .any(|program| {
            let program = std::fs::canonicalize(&program).unwrap_or(program);
            folder.starts_with(program)
        });
    !on_path
        && folder.ancestors().all(|ancestor| {
            VERSION_CONTROL
                .iter()
                .all(|known| ancestor.join(known).symlink_metadata().is_err())
        })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn what_could_run_does_not_suit_whatever_it_is_called() {
        let place = tempfile::tempdir().unwrap();
        let at = |name: &str, bytes: &[u8]| {
            let path = place.path().join(name);
            std::fs::write(&path, bytes).unwrap();
            suits_tree(&path, name).unwrap()
        };
        assert!(at("notes.txt", b"milk"));
        assert!(at("a.pdf", b"%PDF-1.7"));
        for (name, bytes) in [
            ("run.sh", b"echo".as_slice()),
            ("run.txt", b"#!/bin/sh"),
            ("picture.png", b"\x7fELF"),
            (".profile.txt", b"x"),
            ("CMakeLists.txt", b"x"),
            ("requirements-dev.txt", b"x"),
            ("CLAUDE.md", b"x"),
            ("sheet.docx", b"PK"),
        ] {
            assert!(!at(name, bytes), "{name}");
        }
        let zipped = |mode: u32| {
            let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let options = zip::write::SimpleFileOptions::default().unix_permissions(mode);
            zip.start_file("notes.txt", options).unwrap();
            std::io::Write::write_all(&mut zip, b"milk").unwrap();
            zip.finish().unwrap().into_inner()
        };
        let tarred = |mode: u32| {
            let mut tar = tar::Builder::new(Vec::new());
            let mut header = tar::Header::new_gnu();
            header.set_size(4);
            header.set_mode(mode);
            tar.append_data(&mut header, "notes.txt", b"milk".as_slice())
                .unwrap();
            tar.into_inner().unwrap()
        };
        for (kind, packed) in [
            ("zip", &zipped as &dyn Fn(u32) -> Vec<u8>),
            ("tar", &tarred),
        ] {
            assert!(at(&format!("plain.{kind}"), &packed(0o644)), "{kind}");
            assert!(!at(&format!("runs.{kind}"), &packed(0o755)), "{kind}");
        }
        std::fs::create_dir(place.path().join("folder")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", place.path().join("folder/a.txt")).unwrap();
        assert!(!suits_tree(&place.path().join("folder"), "folder").unwrap());
        std::fs::create_dir(place.path().join(".git")).unwrap();
        assert!(!suits_folder(&place.path().join("folder")));
    }
}
