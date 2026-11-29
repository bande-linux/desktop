use std::cell::Cell;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bande_l10n::{text, tr};
use bzip2::read::MultiBzDecoder;
use bzip2::write::BzEncoder;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use lzma_rust2::{XzOptions, XzReader, XzWriter};
use ruzstd::decoding::StreamingDecoder;
use sevenz_rust2::{ArchiveEntry, ArchiveReader, Password};
use tar::EntryType;
use zip::result::ZipError;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use super::spot::{Item, Spot, children};
use super::{Change, Failure, Halt, Place, Worker, claim, free_space, special};
use bande_xdg::rename_new;
use bande_xdg::sync_folder;

use crate::naming::keep_both_name;
use crate::partial::{Anchor, partial_path};
use crate::trash::remove_all;

mod sink;

use sink::{Budget, Sink, Unpacking, entry_path, origin};

const BUFFER: usize = 256 * 1024;
const ZIP_LIMIT: u64 = 0xFFFF_FFFF;
const LINK_LIMIT: u64 = 4096;
const XZ_PRESET: u32 = 6;
const SEVEN_ZIP_UNIX: u32 = 0x8000;
const MODE_TYPE: u32 = 0o170_000;
const MODE_LINK: u32 = 0o120_000;
const MODE_FILE: u32 = 0o100_000;
pub(crate) const EXECUTE: u32 = 0o111;
/// How much of a tar archive [`list_archive`] reads when it is not to read it all.
pub const MOST_SCANNED: u64 = 4 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    Tar,
    TarGzip,
    TarBzip2,
    TarXz,
    TarZstd,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
    SevenZip,
}

const SUFFIXES: [(&str, Format); 16] = [
    (".zip", Format::Zip),
    (".tar", Format::Tar),
    (".tar.gz", Format::TarGzip),
    (".tgz", Format::TarGzip),
    (".tar.bz2", Format::TarBzip2),
    (".tbz2", Format::TarBzip2),
    (".tbz", Format::TarBzip2),
    (".tar.xz", Format::TarXz),
    (".txz", Format::TarXz),
    (".tar.zst", Format::TarZstd),
    (".tzst", Format::TarZstd),
    (".gz", Format::Gzip),
    (".bz2", Format::Bzip2),
    (".xz", Format::Xz),
    (".zst", Format::Zstd),
    (".7z", Format::SevenZip),
];

impl Format {
    pub const CREATED: [Self; 4] = [Self::Zip, Self::TarGzip, Self::TarBzip2, Self::TarXz];

    pub fn of(path: &Path) -> Option<Self> {
        split_archive(path).map(|(format, _)| format)
    }

    pub fn suffix(self) -> &'static str {
        SUFFIXES
            .iter()
            .find(|(_, format)| *format == self)
            .map_or("", |(suffix, _)| suffix)
    }

    fn single(self) -> bool {
        matches!(self, Self::Gzip | Self::Bzip2 | Self::Xz | Self::Zstd)
    }

    /// Reads `reader` decompressed; zip, tar and 7z pass through as they are.
    pub fn decoder<'a>(self, reader: impl Read + 'a) -> io::Result<Box<dyn Read + 'a>> {
        Ok(match self {
            Self::TarGzip | Self::Gzip => Box::new(MultiGzDecoder::new(reader)),
            Self::TarBzip2 | Self::Bzip2 => Box::new(MultiBzDecoder::new(reader)),
            Self::TarXz | Self::Xz => Box::new(XzReader::new(reader, true)),
            Self::TarZstd | Self::Zstd => Box::new(
                StreamingDecoder::new(reader)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
            ),
            Self::Zip | Self::Tar | Self::SevenZip => Box::new(reader),
        })
    }
}

/// The format of the archive `path`, and its name without what says so.
pub fn split_archive(path: &Path) -> Option<(Format, String)> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let lower = name.to_lowercase();
    SUFFIXES
        .iter()
        .filter(|(suffix, _)| lower.len() > suffix.len() && lower.ends_with(suffix))
        .max_by_key(|(suffix, _)| suffix.len())
        .map(|(suffix, format)| (*format, name[..name.len() - suffix.len()].to_owned()))
}

pub fn can_extract(path: &Path) -> bool {
    Format::of(path).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contents {
    pub items: u64,
    pub bytes: u64,
}

pub fn archive_contents(path: &Path, most: u64) -> Option<Contents> {
    let format = Format::of(path)?;
    list_archive(File::open(path).ok()?, format, most, u64::MAX, |_, _, _| {})
}

/// Counts what is in the archive `file`, with `each` told the name and size of at most `most` items,
/// and whether the item is a folder or a file that cannot be run rather than a link or anything else.
/// Nothing is counted of a tar archive with `scanned` bytes or more before its last item read.
pub fn list_archive(
    file: File,
    format: Format,
    most: u64,
    scanned: u64,
    mut each: impl FnMut(&str, u64, bool),
) -> Option<Contents> {
    let plain = |mode: Option<u32>| {
        mode.is_none_or(|mode| mode & EXECUTE == 0 && matches!(mode & MODE_TYPE, 0 | MODE_FILE))
    };
    let file = BufReader::new(file);
    let mut contents = Contents { items: 0, bytes: 0 };
    match format {
        Format::Zip => {
            let mut zip = ZipArchive::new(file).ok()?;
            contents.items = zip.len() as u64;
            for index in 0..zip.len().min(most as usize) {
                let entry = zip.by_index_raw(index).ok()?;
                contents.bytes += entry.size();
                let kept = entry.is_dir() || (!entry.is_symlink() && plain(entry.unix_mode()));
                each(&entry.name().ok()?, entry.size(), kept);
            }
        }
        Format::SevenZip => {
            let reader = ArchiveReader::new(file, Password::empty()).ok()?;
            let files = &reader.archive().files;
            contents.items = files.len() as u64;
            contents.bytes = files.iter().map(|entry| entry.size).sum();
            for entry in files.iter().take(most as usize) {
                let mode = (entry.windows_attributes & SEVEN_ZIP_UNIX != 0)
                    .then_some(entry.windows_attributes >> 16);
                each(&entry.name, entry.size, entry.is_directory || plain(mode));
            }
        }
        format if format.single() => contents.items = 1,
        format => {
            let mut tar = tar::Archive::new(format.decoder(file).ok()?.take(scanned));
            for entry in tar.entries().ok()?.take(most as usize) {
                let entry = entry.ok()?;
                let size = entry.header().size().unwrap_or(0);
                contents.items += 1;
                contents.bytes += size;
                let kept = match entry.header().entry_type() {
                    EntryType::Directory => true,
                    EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                        plain(entry.header().mode().ok())
                    }
                    _ => false,
                };
                each(&entry.path().ok()?.to_string_lossy(), size, kept);
            }
            if tar.into_inner().limit() == 0 {
                return None;
            }
        }
    }
    Some(contents)
}

fn special_header(header: &mut tar::Header, metadata: &Metadata) -> Result<(), Stop> {
    let kind = metadata.file_type();
    let entry = if kind.is_fifo() {
        EntryType::Fifo
    } else if kind.is_char_device() {
        EntryType::Char
    } else if kind.is_block_device() {
        EntryType::Block
    } else {
        return Err(special().into());
    };
    header.set_entry_type(entry);
    header.set_size(0);
    header.set_device_major(rustix::fs::major(metadata.rdev()))?;
    header.set_device_minor(rustix::fs::minor(metadata.rdev()))?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    NeedsPassword,
    WrongPassword,
    Outside,
    Bomb,
    TooLarge,
    Unsupported,
}

impl Refusal {
    pub fn of(error: &io::Error) -> Option<Self> {
        error
            .get_ref()
            .and_then(|error| error.downcast_ref::<Self>())
            .copied()
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let id = match self {
            Self::NeedsPassword => text!("The archive is protected by a password."),
            Self::WrongPassword => text!("The password is incorrect."),
            Self::Outside => {
                text!("The archive tries to put an item outside the folder it expands into.")
            }
            Self::Bomb => text!(
                "The archive expands to more than a thousand times its size, as a decompression bomb does."
            ),
            Self::TooLarge => text!("There isn’t enough free space for the expanded items."),
            Self::Unsupported => {
                text!("The archive uses a compression method or feature that isn’t supported.")
            }
        };
        f.write_str(&id.tr())
    }
}

impl std::error::Error for Refusal {}

impl From<Refusal> for io::Error {
    fn from(refusal: Refusal) -> Self {
        io::Error::new(io::ErrorKind::InvalidData, refusal)
    }
}

impl Failure {
    pub fn refusal(&self) -> Option<Refusal> {
        Refusal::of(&self.error)
    }
}

fn free_path(folder: &Path, name: &str, is_dir: bool) -> PathBuf {
    let path = folder.join(name);
    match path.symlink_metadata() {
        Ok(_) => keep_both_name(folder, name, is_dir),
        Err(_) => path,
    }
}

pub fn archive_path(sources: &[PathBuf], folder: &Path, format: Format) -> Option<PathBuf> {
    let name = match sources {
        [only] => only.file_name()?.to_string_lossy().into_owned(),
        _ => tr!("Archive"),
    };
    Some(free_path(
        folder,
        &format!("{name}{}", format.suffix()),
        false,
    ))
}

pub(super) enum Stop {
    Halt(Halt),
    Io(io::Error),
}

impl From<Halt> for Stop {
    fn from(halt: Halt) -> Self {
        Self::Halt(halt)
    }
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<Refusal> for Stop {
    fn from(refusal: Refusal) -> Self {
        Self::Io(refusal.into())
    }
}

impl From<ZipError> for Stop {
    fn from(error: ZipError) -> Self {
        match error {
            ZipError::InvalidPassword => Refusal::WrongPassword.into(),
            ZipError::UnsupportedArchive(ZipError::PASSWORD_REQUIRED) => {
                Refusal::NeedsPassword.into()
            }
            ZipError::UnsupportedArchive(_) | ZipError::CompressionMethodNotSupported(_) => {
                Refusal::Unsupported.into()
            }
            ZipError::Io(error) => Self::Io(error),
            error => Self::Io(io::Error::new(io::ErrorKind::InvalidData, error)),
        }
    }
}

impl From<sevenz_rust2::Error> for Stop {
    fn from(error: sevenz_rust2::Error) -> Self {
        match error {
            sevenz_rust2::Error::PasswordRequired => Refusal::NeedsPassword.into(),
            sevenz_rust2::Error::MaybeBadPassword(_) => Refusal::WrongPassword.into(),
            sevenz_rust2::Error::UnsupportedVersion { .. }
            | sevenz_rust2::Error::ExternalUnsupported
            | sevenz_rust2::Error::UnsupportedCompressionMethod(_)
            | sevenz_rust2::Error::Unsupported(_) => Refusal::Unsupported.into(),
            sevenz_rust2::Error::Io(error, _) | sevenz_rust2::Error::FileOpen(error, _) => {
                Self::Io(error)
            }
            error => Self::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                error.to_string(),
            )),
        }
    }
}

struct Counted<R> {
    inner: R,
    read: Rc<Cell<u64>>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.read.set(self.read.get() + read as u64);
        Ok(read)
    }
}

struct Watched<'a, R> {
    inner: R,
    worker: &'a mut Worker,
}

impl<R: Read> Read for Watched<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.worker.check().is_err() {
            return Err(io::Error::other("cancelled"));
        }
        let read = self.inner.read(buffer)?;
        self.worker.progress.bytes_done += read as u64;
        self.worker.report_progress(false);
        Ok(read)
    }
}

fn zip_time(time: SystemTime) -> DateTime {
    jiff::Timestamp::try_from(time)
        .ok()
        .map(|stamp| stamp.to_zoned(bande_datetime::local_zone()))
        .and_then(|local| {
            DateTime::from_date_and_time(
                u16::try_from(local.year()).ok()?,
                u8::try_from(local.month()).ok()?,
                u8::try_from(local.day()).ok()?,
                u8::try_from(local.hour()).ok()?,
                u8::try_from(local.minute()).ok()?,
                u8::try_from(local.second()).ok()?,
            )
            .ok()
        })
        .unwrap_or_default()
}

fn system_time(time: DateTime) -> Option<SystemTime> {
    let civil = jiff::civil::date(
        i16::try_from(time.year()).ok()?,
        i8::try_from(time.month()).ok()?,
        i8::try_from(time.day()).ok()?,
    )
    .at(
        i8::try_from(time.hour()).ok()?,
        i8::try_from(time.minute()).ok()?,
        i8::try_from(time.second()).ok()?,
        0,
    );
    let zoned = civil.to_zoned(bande_datetime::local_zone()).ok()?;
    Some(SystemTime::from(zoned.timestamp()))
}

fn link_target(reader: &mut (impl Read + ?Sized)) -> io::Result<PathBuf> {
    let mut target = String::new();
    (&mut *reader)
        .take(LINK_LIMIT)
        .read_to_string(&mut target)?;
    Ok(PathBuf::from(target))
}

fn settle(staging: &Path, destination: &Path, stem: &str) -> io::Result<PathBuf> {
    let entries = fs::read_dir(staging)?.collect::<Result<Vec<_>, _>>()?;
    if let [only] = entries.as_slice() {
        let name = only.file_name().to_string_lossy().into_owned();
        let is_dir = only.file_type()?.is_dir();
        let (target, ()) = claim(
            || free_path(destination, &name, is_dir),
            |target| rename_new(&only.path(), target),
        )?;
        fs::remove_dir(staging)?;
        return Ok(target);
    }
    let (target, ()) = claim(
        || free_path(destination, stem, true),
        |target| rename_new(staging, target),
    )?;
    Ok(target)
}

impl Worker {
    fn pump(&mut self, from: &mut (impl Read + ?Sized), to: &mut impl Write) -> Result<(), Stop> {
        let mut buffer = vec![0; BUFFER];
        loop {
            self.check()?;
            let read = from.read(&mut buffer)?;
            if read == 0 {
                return Ok(());
            }
            to.write_all(&buffer[..read])?;
            self.progress.bytes_done += read as u64;
            self.report_progress(false);
        }
    }

    fn pump_counted(
        &mut self,
        from: &mut impl Read,
        to: &mut impl Write,
        read: &Rc<Cell<u64>>,
    ) -> Result<(), Stop> {
        let start = self.progress.bytes_done.saturating_sub(read.get());
        let mut buffer = vec![0; BUFFER];
        loop {
            self.check()?;
            let got = from.read(&mut buffer)?;
            if got == 0 {
                return Ok(());
            }
            to.write_all(&buffer[..got])?;
            self.progress.bytes_done = start + read.get();
            self.report_progress(false);
        }
    }

    pub(super) fn compress(&mut self, sources: &[PathBuf], archive: &Path) -> Result<(), Halt> {
        self.count(sources);
        let folder = archive.parent().unwrap_or(Path::new("/"));
        let staged = partial_path(folder);
        let created = File::create_new(&staged).and_then(|file| {
            let anchor = Anchor::file(&file)?;
            Ok((file, anchor))
        });
        let (file, anchor) = match created {
            Ok(created) => created,
            Err(error) => {
                self.fail(archive, error);
                return Ok(());
            }
        };
        let written = match Format::of(archive) {
            Some(Format::Zip) | None => self.write_zip(file, sources),
            Some(format) => self.write_tar(file, sources, format),
        };
        let written = written.and_then(|()| Ok(anchor.settle()?));
        if let Err(stop) = written {
            let _ = fs::remove_file(&staged);
            return match stop {
                Stop::Halt(halt) => Err(halt),
                Stop::Io(error) => {
                    self.fail(archive, error);
                    Ok(())
                }
            };
        }
        let name = archive.file_name().unwrap_or_default();
        self.land_whole(staged, anchor, archive, |_, _| {
            Ok(Some(Place::free(keep_both_name(folder, name, false))))
        })
    }

    fn each_source(
        &mut self,
        sources: &[PathBuf],
        mut add: impl FnMut(&mut Self, Item, String, &Metadata) -> Result<(), Stop>,
    ) -> Result<(), Stop> {
        for source in sources {
            let base = source.parent().unwrap_or(Path::new("/"));
            let mut pending = vec![Spot::of(source)?];
            while let Some(spot) = pending.pop() {
                self.check()?;
                let path = spot.path();
                let name = path
                    .strip_prefix(base)
                    .unwrap_or(path)
                    .to_string_lossy()
                    .into_owned();
                let (metadata, item) = spot.open()?;
                if let Item::Folder(folder) = &item {
                    pending.extend(
                        children(folder)?
                            .iter()
                            .rev()
                            .map(|child| spot.enter(folder, child)),
                    );
                }
                add(self, item, name, &metadata)?;
                self.step(path);
            }
        }
        Ok(())
    }

    fn write_zip(&mut self, file: File, sources: &[PathBuf]) -> Result<(), Stop> {
        let mut zip = ZipWriter::new(BufWriter::new(file));
        self.each_source(sources, |worker, item, name, metadata| {
            let options = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(metadata.mode() & 0o7777)
                .last_modified_time(
                    metadata
                        .modified()
                        .map_or_else(|_| DateTime::default(), zip_time),
                );
            match item {
                Item::Link(target) => {
                    zip.add_symlink(name, target.to_string_lossy(), options)?;
                }
                Item::Folder(_) => zip.add_directory(format!("{name}/"), options)?,
                Item::File(mut file) => {
                    zip.start_file(name, options.large_file(metadata.len() >= ZIP_LIMIT))?;
                    worker.pump(&mut file, &mut zip)?;
                }
                Item::Special => return Err(special().into()),
            }
            Ok(())
        })?;
        zip.finish()?.flush()?;
        Ok(())
    }

    fn write_tar(&mut self, file: File, sources: &[PathBuf], format: Format) -> Result<(), Stop> {
        let out = BufWriter::new(file);
        match format {
            Format::TarGzip => self
                .tar_into(GzEncoder::new(out, flate2::Compression::default()), sources)?
                .finish()?
                .flush()?,
            Format::TarBzip2 => self
                .tar_into(BzEncoder::new(out, bzip2::Compression::default()), sources)?
                .finish()?
                .flush()?,
            Format::TarXz => self
                .tar_into(
                    XzWriter::new(out, XzOptions::with_preset(XZ_PRESET))?,
                    sources,
                )?
                .finish()?
                .flush()?,
            _ => self.tar_into(out, sources)?.flush()?,
        }
        Ok(())
    }

    fn tar_into<W: Write>(&mut self, out: W, sources: &[PathBuf]) -> Result<W, Stop> {
        let mut tar = tar::Builder::new(out);
        tar.follow_symlinks(false);
        self.each_source(sources, |worker, item, name, metadata| {
            let mut header = tar::Header::new_gnu();
            header.set_metadata(metadata);
            let added = match item {
                Item::Link(target) => tar.append_link(&mut header, &name, target),
                Item::Folder(_) => tar.append_data(&mut header, &name, io::empty()),
                Item::File(inner) => tar.append_data(&mut header, &name, Watched { inner, worker }),
                Item::Special => {
                    special_header(&mut header, metadata)?;
                    tar.append_data(&mut header, &name, io::empty())
                }
            };
            if let Err(error) = added {
                worker.check()?;
                return Err(error.into());
            }
            Ok(())
        })?;
        Ok(tar.into_inner()?)
    }

    pub(super) fn extract(
        &mut self,
        archive: &Path,
        destination: &Path,
        password: Option<&str>,
    ) -> Result<(), Halt> {
        let Some((format, stem)) = split_archive(archive) else {
            self.fail(
                archive,
                io::Error::new(io::ErrorKind::InvalidInput, "the file is not an archive"),
            );
            return Ok(());
        };
        let staging = partial_path(destination);
        let anchor = fs::create_dir(&staging).and_then(|()| Anchor::folder(&staging));
        let anchor = match anchor {
            Ok(anchor) => anchor,
            Err(error) => {
                self.fail(archive, error);
                return Ok(());
            }
        };
        let unpacked = self.unpack(Unpacking::Whole, format, archive, &staging, &stem, password);
        let settled = match unpacked {
            Ok(()) => anchor
                .settle()
                .and_then(|()| settle(&staging, destination, &stem))
                .and_then(|path| sync_folder(destination).map(|()| path)),
            Err(Stop::Io(error)) => Err(error),
            Err(Stop::Halt(halt)) => {
                let _ = remove_all(&staging);
                return Err(halt);
            }
        };
        match settled {
            Ok(path) => self.outcome.changes.push(Change::Created(path)),
            Err(error) => {
                let _ = remove_all(&staging);
                self.fail(archive, error);
            }
        }
        Ok(())
    }

    pub(super) fn extract_as(
        &mut self,
        archive: &Path,
        format: Format,
        folder: &Path,
    ) -> Result<(), Halt> {
        let staging = partial_path(folder.parent().unwrap_or(Path::new("/")));
        let anchor = fs::create_dir(&staging).and_then(|()| Anchor::folder(&staging));
        let anchor = match anchor {
            Ok(anchor) => anchor,
            Err(error) => {
                self.fail(folder, error);
                return Ok(());
            }
        };
        let name = folder.file_name().map(OsStr::to_string_lossy);
        let unpacked = self
            .unpack(
                Unpacking::Plain,
                format,
                archive,
                &staging,
                &name.unwrap_or_default(),
                None,
            )
            .and_then(|()| Ok(anchor.settle()?));
        match unpacked {
            Ok(()) => self.land_whole(staging.clone(), anchor, folder, |worker, taken| {
                worker.resolve(&staging, taken)
            }),
            Err(stop) => {
                let _ = remove_all(&staging);
                match stop {
                    Stop::Halt(halt) => Err(halt),
                    Stop::Io(error) => {
                        self.fail(folder, error);
                        Ok(())
                    }
                }
            }
        }
    }

    fn unpack(
        &mut self,
        unpacking: Unpacking,
        format: Format,
        archive: &Path,
        into: &Path,
        stem: &str,
        password: Option<&str>,
    ) -> Result<(), Stop> {
        let file = File::open(archive)?;
        let metadata = file.metadata()?;
        let origin = match unpacking {
            Unpacking::Whole => None,
            Unpacking::Plain => origin(&file),
        };
        let budget = Budget::new(metadata.len(), free_space(into));
        let mut sink = Sink::open(into, budget, unpacking, origin)?;
        match format {
            Format::Zip => self.unzip(file, &mut sink, password)?,
            Format::SevenZip => self.un_seven_zip(file, &mut sink, password)?,
            single if single.single() => {
                self.unpack_single(file, single, &mut sink, stem, metadata.mode())?;
            }
            tar => self.untar(file, tar, &mut sink)?,
        }
        sink.finish()?;
        Ok(())
    }

    fn counted(&mut self, file: File) -> io::Result<Counted<BufReader<File>>> {
        self.progress.bytes_total += file.metadata()?.len();
        Ok(Counted {
            inner: BufReader::new(file),
            read: Rc::default(),
        })
    }

    fn unpack_single(
        &mut self,
        file: File,
        format: Format,
        sink: &mut Sink,
        stem: &str,
        mode: u32,
    ) -> Result<(), Stop> {
        let counted = self.counted(file)?;
        let read = counted.read.clone();
        let mut reader = format.decoder(counted)?;
        let path = entry_path(Path::new(stem))?.ok_or(Refusal::Outside)?;
        if sink.leaves_out(&path) {
            return Ok(());
        }
        let mut out = sink.file(&path)?;
        self.pump_counted(&mut reader, &mut sink.metered(&mut out), &read)?;
        sink.finish_file(&out, Some(mode), None)?;
        self.step(&path);
        Ok(())
    }

    fn untar(&mut self, file: File, format: Format, sink: &mut Sink) -> Result<(), Stop> {
        let counted = self.counted(file)?;
        let read = counted.read.clone();
        let mut tar = tar::Archive::new(format.decoder(counted)?);
        for entry in tar.entries()? {
            self.check()?;
            let mut entry = entry?;
            let Some(path) = entry_path(&entry.path()?)?.filter(|path| !sink.leaves_out(path))
            else {
                continue;
            };
            let header = entry.header();
            let mode = header.mode().ok();
            let modified = header
                .mtime()
                .ok()
                .map(|seconds| UNIX_EPOCH + Duration::from_secs(seconds));
            match header.entry_type() {
                EntryType::Directory => sink.folder(&path, mode)?,
                EntryType::Symlink => {
                    let target = entry.link_name()?.ok_or(Refusal::Outside)?;
                    sink.symlink(&path, &target)?;
                }
                EntryType::Link => {
                    let target = entry.link_name()?.ok_or(Refusal::Outside)?;
                    let target = entry_path(&target)?.ok_or(Refusal::Outside)?;
                    if sink.leaves_out(&target) {
                        continue;
                    }
                    sink.hard_link(&path, &target)?;
                }
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                    let mut out = sink.file(&path)?;
                    self.pump_counted(&mut entry, &mut sink.metered(&mut out), &read)?;
                    sink.finish_file(&out, mode, modified)?;
                }
                _ => continue,
            }
            self.step(&path);
        }
        Ok(())
    }

    fn unzip(&mut self, file: File, sink: &mut Sink, password: Option<&str>) -> Result<(), Stop> {
        let mut zip = ZipArchive::new(BufReader::new(file))?;
        let declared = zip
            .decompressed_size()
            .map_or(u64::MAX, |size| u64::try_from(size).unwrap_or(u64::MAX));
        sink.budget().admits(declared)?;
        self.progress.bytes_total += declared;
        self.progress.items_total += zip.len() as u64;
        let encrypted = (0..zip.len())
            .any(|index| zip.by_index_raw(index).is_ok_and(|entry| entry.encrypted()));
        if encrypted && password.is_none() {
            return Err(Refusal::NeedsPassword.into());
        }
        for index in 0..zip.len() {
            self.check()?;
            let mut entry = match password {
                Some(password) => zip.by_index_decrypt(index, password.as_bytes())?,
                None => zip.by_index(index)?,
            };
            let path = entry_path(Path::new(&*entry.name()?))?;
            let Some(path) = path.filter(|path| !sink.leaves_out(path)) else {
                continue;
            };
            if entry.is_dir() {
                sink.folder(&path, entry.unix_mode())?;
            } else if entry.is_symlink() {
                let target = link_target(&mut entry)?;
                sink.symlink(&path, &target)?;
            } else {
                let mut out = sink.file(&path)?;
                match self.pump(&mut entry, &mut sink.metered(&mut out)) {
                    Err(Stop::Io(error)) if entry.encrypted() && Refusal::of(&error).is_none() => {
                        return Err(Refusal::WrongPassword.into());
                    }
                    poured => poured?,
                }
                sink.finish_file(
                    &out,
                    entry.unix_mode(),
                    entry.last_modified().and_then(system_time),
                )?;
            }
            self.step(&path);
        }
        Ok(())
    }

    fn un_seven_zip(
        &mut self,
        file: File,
        sink: &mut Sink,
        password: Option<&str>,
    ) -> Result<(), Stop> {
        let password = password.map_or_else(Password::empty, Password::new);
        let mut reader = ArchiveReader::new(BufReader::new(file), password)?;
        let files = &reader.archive().files;
        let declared = files.iter().map(|entry| entry.size).sum();
        sink.budget().admits(declared)?;
        self.progress.bytes_total += declared;
        self.progress.items_total += files.len() as u64;
        let mut stopped = None;
        reader.for_each_entries(
            |entry, data| match self.seven_zip_entry(entry, data, sink) {
                Ok(()) => Ok(true),
                Err(stop) => {
                    stopped = Some(stop);
                    Ok(false)
                }
            },
        )?;
        stopped.map_or(Ok(()), Err)
    }

    fn seven_zip_entry(
        &mut self,
        entry: &ArchiveEntry,
        data: &mut dyn Read,
        sink: &mut Sink,
    ) -> Result<(), Stop> {
        self.check()?;
        if entry.is_anti_item {
            return Ok(());
        }
        let path = entry_path(Path::new(&entry.name))?;
        let Some(path) = path.filter(|path| !sink.leaves_out(path)) else {
            return Ok(());
        };
        let mode = (entry.windows_attributes & SEVEN_ZIP_UNIX != 0)
            .then_some(entry.windows_attributes >> 16);
        if entry.is_directory {
            sink.folder(&path, mode)?;
        } else if mode.is_some_and(|mode| mode & MODE_TYPE == MODE_LINK) {
            sink.symlink(&path, &link_target(data)?)?;
        } else {
            let mut out = sink.file(&path)?;
            self.pump(data, &mut sink.metered(&mut out))?;
            let modified = entry
                .has_last_modified_date
                .then(|| SystemTime::from(entry.last_modified_date));
            sink.finish_file(&out, mode, modified)?;
        }
        self.step(&path);
        Ok(())
    }
}
