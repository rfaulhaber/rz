use std::cell::RefCell;
use std::io;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use sevenz_rust2::encoder_options::{AesEncoderOptions, Lzma2Options};
use sevenz_rust2::{
    ArchiveEntry, ArchiveReader, ArchiveWriter, EncoderConfiguration, EncoderMethod, Password,
    PreparedBlock, SourceReader, prepare_block,
};

use crate::error::{Error, Result};
use crate::parallel::{self, OrderedJobs};
use crate::progress::{ArchiveFile, ProgressReport};
use crate::{ArchiveInfo, CompressOpts, DecompressOpts, Entry, filter};

// ── Compress ──────────────────────────────────────────────────────────────────

pub fn compress(inputs: &[Utf8PathBuf], output: &Utf8Path, opts: &CompressOpts<'_>) -> Result<()> {
    crate::output::create_archive(inputs, output, opts, write_archive)
}

fn write_archive(
    file: fs_err::File,
    inputs: &[Utf8PathBuf],
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let writer = ArchiveWriter::new(file.into_parts().0)?;
    let mut packer = SevenZPacker::new(writer, opts);

    // `walk_dir` is the traversal and naming that tar and zip use.  The crate's
    // own `push_source_path` leaves out the name of the input directory and
    // knows nothing about symlinks.
    for input in inputs {
        let meta = filter::input_metadata(input, opts.follow_symlinks)?;
        let name = filter::input_base_name(input)?;
        if filter::matches(&opts.excludes, &name) {
            continue;
        }
        if meta.is_dir() && !opts.no_recursion {
            filter::walk_dir(input, &name, opts, &mut |entry| {
                let meta = filter::input_metadata(&entry.fs_path, opts.follow_symlinks)?;
                if filter::skip_unarchivable_special(&meta, &entry.archive_name) {
                    return Ok(());
                }
                packer.add(Item::new(&entry.archive_name, &entry.fs_path, &meta)?)
            })?;
        } else if !filter::skip_unarchivable_special(&meta, &name) {
            packer.add(Item::new(&name, input, &meta)?)?;
        }
    }
    packer.finish()
}

/// The methods of a block, outermost first: a reader has to decrypt before it can
/// decompress.
fn content_methods(
    compression: EncoderConfiguration,
    password: Option<&str>,
) -> Vec<EncoderConfiguration> {
    let encryption =
        password.map(|password| AesEncoderOptions::new(Password::from(password)).into());
    encryption.into_iter().chain([compression]).collect()
}

/// An entry together with where its data comes from.
struct Item {
    entry: ArchiveEntry,
    data: ItemData,
    size: u64,
}

/// Opens files only when they are read, because a block can have more of them
/// than a process may have open.
enum ItemData {
    Unopened(Utf8PathBuf),
    Open(fs_err::File),
    Bytes(io::Cursor<Vec<u8>>),
    End,
}

impl io::Read for ItemData {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Self::Unopened(path) = self {
            *self = Self::Open(fs_err::File::open(&*path)?);
        }
        let n = match self {
            Self::Open(file) => file.read(buf)?,
            Self::Bytes(bytes) => bytes.read(buf)?,
            Self::Unopened(_) | Self::End => 0,
        };
        if n == 0 && !buf.is_empty() {
            *self = Self::End;
        }
        Ok(n)
    }
}

impl Item {
    /// `meta` comes from [`filter::input_metadata`], so it describes a symlink
    /// only if the link itself is to be stored.
    fn new(name: &str, fs_path: &Utf8Path, meta: &std::fs::Metadata) -> Result<Self> {
        let (mut entry, data, size) = if meta.is_dir() {
            let entry = ArchiveEntry::from_path(fs_path.as_std_path(), name.to_owned());
            (entry, ItemData::End, 0)
        } else if meta.is_symlink() {
            let (entry, target) = symlink_entry(fs_path, name, meta)?;
            let size = target.len() as u64;
            (entry, ItemData::Bytes(io::Cursor::new(target)), size)
        } else {
            let mut entry = ArchiveEntry::from_path(fs_path.as_std_path(), name.to_owned());
            let mut data = ItemData::Unopened(fs_path.to_owned());
            if meta.len() == 0 {
                // Empty files belong to no block, but some special filesystems
                // report a size of 0 for files that do have contents.
                let content = fs_err::read(fs_path)?;
                entry.has_stream = !content.is_empty();
                data = ItemData::Bytes(io::Cursor::new(content));
            }
            (entry, data, meta.len())
        };
        // Reading a file changes its access time, so archives of the same files
        // would differ.
        entry.has_access_date = false;
        apply_unix_attributes(&mut entry, meta);
        Ok(Self { entry, data, size })
    }
}

/// Compresses files in blocks, several at a time, and adds them to the archive in
/// order.
struct SevenZPacker<'a> {
    writer: ArchiveWriter<std::fs::File>,
    /// `None` if the files are only stored, each in a block of its own.
    solid: Option<SolidBlocks>,
    progress: &'a dyn ProgressReport,
}

struct SolidBlocks {
    methods: Arc<Vec<EncoderConfiguration>>,
    size: u64,
    next: Vec<Item>,
    next_size: u64,
    jobs: OrderedJobs<Result<PackedBlock>>,
}

struct PackedBlock {
    /// `None` if no entry has data.
    block: Option<PreparedBlock>,
    /// The entries, if there is no block that holds them.
    entries: Vec<ArchiveEntry>,
    /// Names and sizes, for the progress report.
    written: Vec<(String, u64)>,
}

fn pack_block(items: Vec<Item>, methods: Arc<Vec<EncoderConfiguration>>) -> Result<PackedBlock> {
    let written = items
        .iter()
        .filter(|item| !item.entry.is_directory)
        .map(|item| (item.entry.name.clone(), item.size))
        .collect();
    let (entries, readers): (Vec<_>, Vec<_>) = items
        .into_iter()
        .map(|item| (item.entry, SourceReader::new(item.data)))
        .unzip();

    if entries.iter().any(|entry| entry.has_stream) {
        let block = prepare_block(methods, entries, readers).map_err(|e| match e {
            // The message of the crate lists every file in the block, whereas
            // the error itself names the one that failed.
            sevenz_rust2::Error::Io(e, _) => Error::Io(e),
            e => e.into(),
        })?;
        Ok(PackedBlock {
            block: Some(block),
            entries: Vec::new(),
            written,
        })
    } else {
        Ok(PackedBlock {
            block: None,
            entries,
            written,
        })
    }
}

impl<'a> SevenZPacker<'a> {
    fn new(mut writer: ArchiveWriter<std::fs::File>, opts: &CompressOpts<'a>) -> Self {
        let password = opts.password.as_deref();
        let level = opts.level.unwrap_or(6);
        let solid = if level == 0 {
            let copy = EncoderConfiguration::new(EncoderMethod::COPY);
            writer.set_content_methods(content_methods(copy, password));
            None
        } else {
            let size = parallel::lzma_block_size(level).get();
            let threads = parallel::lzma_threads(level);
            // For the files that the writer compresses by itself.  A single
            // thread would not split them the way several do.
            let options = Lzma2Options::from_level_mt(level, threads.max(2), size);
            writer.set_content_methods(content_methods(options.into(), password));
            let options = Lzma2Options::from_level(level);
            Some(SolidBlocks {
                methods: Arc::new(content_methods(options.into(), password)),
                size,
                next: Vec::new(),
                next_size: 0,
                jobs: OrderedJobs::new(threads.into()),
            })
        };
        Self {
            writer,
            solid,
            progress: opts.progress,
        }
    }

    fn add(&mut self, item: Item) -> Result<()> {
        match &mut self.solid {
            Some(solid) if item.size <= solid.size => {
                solid.next_size += item.size;
                solid.next.push(item);
                if solid.next_size >= solid.size {
                    self.start_block()?;
                }
                Ok(())
            }
            // The compressed data of a large file might not fit in memory.  It
            // is written while the file is read, by several threads.
            _ => {
                self.start_block()?;
                while self.write_next()? {}
                self.write_directly(item)
            }
        }
    }

    fn finish(mut self) -> Result<()> {
        self.start_block()?;
        while self.write_next()? {}
        self.writer.finish()?;
        Ok(())
    }

    fn write_directly(&mut self, item: Item) -> Result<()> {
        let is_directory = item.entry.is_directory;
        let name = item.entry.name.clone();
        let data = item.entry.has_stream.then_some(item.data);
        self.writer.push_archive_entry(item.entry, data)?;
        if !is_directory {
            self.progress.set_entry(&name);
            self.progress.inc(item.size);
        }
        Ok(())
    }

    fn start_block(&mut self) -> Result<()> {
        while self.solid.as_ref().is_some_and(|solid| !solid.jobs.has_room(1)) {
            self.write_next()?;
        }
        if let Some(solid) = &mut self.solid
            && !solid.next.is_empty()
        {
            solid.next_size = 0;
            let items = std::mem::take(&mut solid.next);
            let methods = Arc::clone(&solid.methods);
            solid.jobs.start(1, move || pack_block(items, methods));
        }
        Ok(())
    }

    /// Add the block of the oldest job.  Returns whether there was one.
    fn write_next(&mut self) -> Result<bool> {
        let Some(solid) = &mut self.solid else {
            return Ok(false);
        };
        let Some(packed) = solid.jobs.next()? else {
            return Ok(false);
        };
        let packed = packed?;
        if let Some(block) = packed.block {
            self.writer.push_prepared_block(block)?;
        }
        for entry in packed.entries {
            self.writer.push_archive_entry::<ItemData>(entry, None)?;
        }
        for (name, size) in packed.written {
            self.progress.set_entry(&name);
            self.progress.inc(size);
        }
        Ok(true)
    }
}

// ── p7zip Unix attribute encoding ────────────────────────────────────────────

/// 7-Zip's marker that the high 16 bits of the attributes word carry a Unix
/// `st_mode` (`FILE_ATTRIBUTE_UNIX_EXTENSION` in the p7zip source).
const ATTR_UNIX_EXTENSION: u32 = 0x8000;
#[cfg(unix)]
const ATTR_READONLY: u32 = 0x1;
#[cfg(unix)]
const ATTR_DIRECTORY: u32 = 0x10;
#[cfg(unix)]
const ATTR_ARCHIVE: u32 = 0x20;

/// Encode a Unix mode the way p7zip's `Get_WinAttribPosix_From_PosixMode`
/// does — DOS directory/archive flag (plus read-only when no write bit is
/// set), the extension marker, and the full `st_mode` (type bits included)
/// shifted into the high half — so 7-Zip itself restores modes from rz
/// archives and vice versa.
#[cfg(unix)]
fn unix_attributes(mode: u32) -> u32 {
    let mut low = if mode & 0xF000 == 0o040000 {
        ATTR_DIRECTORY
    } else {
        ATTR_ARCHIVE
    };
    if mode & 0o222 == 0 {
        low |= ATTR_READONLY;
    }
    low | ATTR_UNIX_EXTENSION | ((mode & 0xFFFF) << 16)
}

/// Stamp `meta`'s Unix mode onto the entry's attribute word.  A no-op on
/// non-Unix hosts, which keeps whatever `from_path` left (nothing).
fn apply_unix_attributes(entry: &mut ArchiveEntry, meta: &std::fs::Metadata) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        entry.windows_attributes = unix_attributes(meta.mode());
        entry.has_windows_attributes = true;
    }
    #[cfg(not(unix))]
    {
        let _ = (entry, meta);
    }
}

/// Decode the Unix mode from an entry's attribute word, when present.
fn entry_unix_mode(entry: &ArchiveEntry) -> Option<u32> {
    (entry.has_windows_attributes && entry.windows_attributes & ATTR_UNIX_EXTENSION != 0)
        .then_some((entry.windows_attributes >> 16) & 0xFFFF)
}

/// Store a symlink the way p7zip does: a regular-looking entry whose content
/// is the raw target path and whose attribute word carries `S_IFLNK` in the
/// mode bits.  Built by hand rather than via `from_path`, which follows the
/// link (and fails to stat a dangling one).
fn symlink_entry(
    fs_path: &Utf8Path,
    name: &str,
    meta: &std::fs::Metadata,
) -> Result<(ArchiveEntry, Vec<u8>)> {
    let target = fs_err::read_link(fs_path)?;
    let target = target
        .to_str()
        .ok_or_else(|| Error::InvalidUtf8Path(target.display().to_string()))?
        .to_owned();

    let mut entry = ArchiveEntry::new_file(name);
    if let Ok(modified) = meta.modified()
        && let Ok(date) = sevenz_rust2::NtTime::try_from(modified)
    {
        entry.last_modified_date = date;
        entry.has_last_modified_date = u64::from(date) > 0;
    }
    Ok((entry, target.into_bytes()))
}

// ── Decompress ────────────────────────────────────────────────────────────────

pub fn decompress(input: &Utf8Path, output: &Utf8Path, opts: &DecompressOpts<'_>) -> Result<()> {
    if opts.strip_components > 0 {
        return Err(Error::StripComponentsUnsupported("7z".to_owned()));
    }
    // sevenz-rust2 entries do not expose reliable mtime metadata, so we
    // can't implement --keep-newer with real newness semantics; refuse
    // rather than silently degrading to "skip existing".
    if opts.keep_newer {
        return Err(Error::KeepNewerUnsupported("7z".to_owned()));
    }
    let file = ArchiveFile::open(input, opts.progress)?;
    let password = opts
        .password
        .as_deref()
        .map_or_else(Password::empty, Password::from);

    // sevenz-rust2's error type cannot carry one of ours, and forcing ours
    // through `io::Error` would relabel every failure as an I/O error, so the
    // real error is parked here and rethrown once the walk unwinds.
    let parked: RefCell<Option<Error>> = RefCell::new(None);

    fs_err::create_dir_all(output)?;
    let mut archive = ArchiveReader::new(file, password)?;
    // Collected before the walk because it visits directories last, so one that
    // fails would not get to them.
    let dirs = plan_dirs(archive.archive(), opts)?;
    // The crate's `decompress_*` helpers refuse any entry whose name leads to an
    // existing symlink, before the overwrite options get a say.  Names and
    // links are checked in `extract_entry` instead.
    let walked = archive.for_each_entries(|entry, reader| {
        match extract_entry(entry, reader, output, opts) {
            Ok(keep_walking) => Ok(keep_walking),
            Err(e) => {
                let msg = e.to_string();
                *parked.borrow_mut() = Some(e);
                Err(sevenz_rust2::Error::Io(
                    std::io::Error::other(msg),
                    entry.name.clone().into(),
                ))
            }
        }
    });

    let restored = crate::filter::restore_dir_metadata(dirs, output, opts);
    if let Some(e) = parked.into_inner() {
        return Err(e);
    }
    walked?;
    restored
}

/// Resolve where every directory entry goes, with the metadata it records.
fn plan_dirs(
    archive: &sevenz_rust2::Archive,
    opts: &DecompressOpts<'_>,
) -> Result<Vec<crate::filter::DirMetadata>> {
    let mut dirs = Vec::new();
    for entry in archive.files.iter().filter(|entry| entry.is_directory) {
        if let Some(dest) = resolve_destination(entry, opts)? {
            dirs.push(crate::filter::DirMetadata {
                dest,
                mode: entry_unix_mode(entry).filter(|mode| mode & 0xF000 == 0o040000),
                mtime: entry_mtime(entry),
            });
        }
    }
    Ok(dirs)
}

/// Run an entry's name through the filter and rewrite chain, yielding its
/// destination relative to the output directory, or `None` when the entry is
/// filtered out.
///
/// sevenz-rust2 passes entry names on exactly as the archive has them, so this
/// is where they are checked.
fn resolve_destination(
    entry: &ArchiveEntry,
    opts: &DecompressOpts<'_>,
) -> Result<Option<Utf8PathBuf>> {
    crate::filter::safe_entry_path(&entry.name)?;

    if !crate::filter::is_selected(&entry.name, opts) {
        return Ok(None);
    }

    let base_name = if opts.no_directory {
        match Utf8Path::new(&entry.name).file_name() {
            Some(name) if !entry.is_directory => Utf8PathBuf::from(name),
            _ => return Ok(None),
        }
    } else {
        Utf8PathBuf::from(&entry.name)
    };

    let dest = crate::filter::apply_path_rewrites(base_name, &opts.renames, opts.prefix.as_deref())?;
    Ok((!dest.as_str().is_empty()).then_some(dest))
}

/// Resolve one 7z entry against the output root and write it out.
///
/// The returned bool tells sevenz-rust2 the entry is fully handled; a skipped
/// entry still counts as handled, so this is always `true`.
fn extract_entry(
    entry: &sevenz_rust2::ArchiveEntry,
    reader: &mut dyn std::io::Read,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<bool> {
    let Some(dest_path) = resolve_destination(entry, opts)? else {
        return skip_entry(reader);
    };
    let out_path = output.join(&dest_path);

    if entry.is_directory {
        fs_err::create_dir_all(&out_path)?;
        return Ok(true);
    }

    if let Some(parent) = out_path.parent() {
        fs_err::create_dir_all(parent)?;
    }

    let existed = fs_err::symlink_metadata(&out_path).is_ok();
    if existed {
        if let Some(suffix) = &opts.backup_suffix {
            let backup = Utf8PathBuf::from(format!("{out_path}{suffix}"));
            fs_err::rename(&out_path, &backup)?;
        } else if opts.no_overwrite {
            return skip_entry(reader);
        } else if !opts.force {
            return Err(Error::FileExists(out_path));
        }
    }

    // Symlink entries carry S_IFLNK in the attribute word and the target
    // path as their content (p7zip's convention).
    if let Some(mode) = entry_unix_mode(entry)
        && mode & 0xF000 == 0o120000
    {
        return extract_symlink_entry(reader, output, &dest_path, opts);
    }

    // Only S_IFREG modes count: an attribute word forged as exactly 0x8000
    // (unix marker, no type bits) decodes to mode 0, and applying it would
    // leave the extracted file at 0o000.
    let mode = entry_unix_mode(entry).filter(|mode| mode & 0xF000 == 0o100000);
    let mut out_file = crate::filter::create_extracted_file(&out_path, mode)?;
    let written = std::io::copy(reader, &mut out_file)?;
    restore_mtime(&out_file, entry);
    crate::filter::preserve_file_mode(&out_file, mode, opts)?;
    opts.progress.set_entry(dest_path.as_str());
    opts.progress.inc(written);
    Ok(true)
}

/// Upper bound on a symlink target this crate is willing to read — same
/// rationale as the zip path: PATH_MAX is 4096, so anything past 8 KiB is a
/// hostile entry, not a link.
const MAX_SYMLINK_TARGET: u64 = 8 * 1024;

/// Recreate a 7z symlink entry (content = target path) as a real symlink,
/// with the same target validation the tar and zip paths apply.  Whether a file
/// is in the way is checked again before removal — the backup branch may have
/// renamed the original away since the caller's stat.
fn extract_symlink_entry(
    reader: &mut dyn std::io::Read,
    output: &Utf8Path,
    dest_path: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<bool> {
    let out_path = &output.join(dest_path);
    let mut target_bytes = Vec::new();
    let read = std::io::copy(
        &mut std::io::Read::take(&mut *reader, MAX_SYMLINK_TARGET),
        &mut target_bytes,
    )?;
    if read >= MAX_SYMLINK_TARGET {
        return Err(Error::SymlinkTargetTooLong {
            path: dest_path.to_owned(),
            max: MAX_SYMLINK_TARGET,
        });
    }
    let target = std::str::from_utf8(&target_bytes)
        .map_err(|_| Error::InvalidUtf8Path(dest_path.to_string()))?;

    crate::filter::check_symlink_on_disk(output, out_path, target)?;

    if fs_err::symlink_metadata(out_path).is_ok() {
        fs_err::remove_file(out_path)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, out_path)?;
    #[cfg(not(unix))]
    fs_err::write(out_path, &target_bytes)?;

    opts.progress.set_entry(dest_path.as_str());
    opts.progress.inc(target_bytes.len() as u64);
    Ok(true)
}

/// Consume an entry's payload without writing it anywhere.
///
/// Entry readers are bounded views over one shared solid-block stream, so an
/// entry that is filtered out still has to be read to its end: leaving bytes
/// behind makes every following entry in the block decode from a misaligned
/// offset and fail its CRC check.
fn skip_entry(reader: &mut dyn std::io::Read) -> Result<bool> {
    std::io::copy(reader, &mut std::io::sink())?;
    Ok(true)
}

/// The modification time an entry records, in unix seconds.
fn entry_mtime(entry: &ArchiveEntry) -> Option<u64> {
    if !entry.has_last_modified_date {
        return None;
    }
    let time: std::time::SystemTime = entry.last_modified_date.into();
    let since_epoch = time.duration_since(std::time::UNIX_EPOCH);
    Some(since_epoch.map_or(0, |d| d.as_secs()))
}

/// Best-effort mtime restoration, matching what sevenz-rust2's default
/// extractor does.  A filesystem that refuses the timestamp must not fail an
/// otherwise-complete extraction.
fn restore_mtime(file: &fs_err::File, entry: &sevenz_rust2::ArchiveEntry) {
    if !entry.has_last_modified_date {
        return;
    }
    let times = std::fs::FileTimes::new().set_modified(entry.last_modified_date.into());
    let _ = file.file().set_times(times);
}

// ── Decompress to writer ─────────────────────────────────────────────────────

pub fn decompress_to_writer<W: std::io::Write>(
    input: &Utf8Path,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    if opts.strip_components > 0 {
        return Err(Error::StripComponentsUnsupported("7z".to_owned()));
    }
    let file = ArchiveFile::open(input, opts.progress)?;
    let password = opts
        .password
        .as_deref()
        .map(Password::from)
        .unwrap_or_else(Password::empty);
    ArchiveReader::new(file, password)?.for_each_entries(|entry, reader| {
        // Reject entries that attempt path traversal.
        crate::filter::safe_entry_path(&entry.name).map_err(|e| {
            sevenz_rust2::Error::Io(
                std::io::Error::other(e.to_string()),
                entry.name.clone().into(),
            )
        })?;

        if !crate::filter::is_selected(&entry.name, opts) || entry.is_directory {
            return Ok(true);
        }
        if opts.no_directory {
            let display_name = Utf8Path::new(&entry.name)
                .file_name()
                .unwrap_or(&entry.name);
            opts.progress.set_entry(display_name);
        } else {
            opts.progress.set_entry(&entry.name);
        }
        let written = std::io::copy(reader, writer)
            .map_err(|e| sevenz_rust2::Error::Io(e, "decompress to writer".into()))?;
        opts.progress.inc(written);
        Ok(true)
    })?;
    Ok(())
}

// ── Test ──────────────────────────────────────────────────────────────────────

pub fn test(
    input: &Utf8Path,
    password: Option<&str>,
    progress: &dyn crate::progress::ProgressReport,
) -> Result<()> {
    let file = ArchiveFile::open(input, progress)?;
    let pwd = password.map_or_else(Password::empty, Password::from);
    ArchiveReader::new(file, pwd)?.for_each_entries(|entry, reader| {
        progress.set_entry(&entry.name);
        let written = std::io::copy(reader, &mut std::io::sink())
            .map_err(|e| sevenz_rust2::Error::Io(e, "test: reading entry".into()))?;
        progress.inc(written);
        Ok(true)
    })?;
    Ok(())
}

// ── List ──────────────────────────────────────────────────────────────────────

/// Read an archive's headers, which are often encrypted along with the contents.
fn open_archive(input: &Utf8Path, password: Option<&str>) -> Result<sevenz_rust2::Archive> {
    let password = password.map_or_else(Password::empty, Password::from);
    let mut file = fs_err::File::open(input)?;
    Ok(sevenz_rust2::Archive::read(&mut file, &password)?)
}

pub fn list(input: &Utf8Path, password: Option<&str>) -> Result<Vec<Entry>> {
    let archive = open_archive(input, password)?;
    let mut entries = Vec::new();
    for file in &archive.files {
        let path = Utf8PathBuf::from(&file.name);
        entries.push(Entry {
            path,
            size: file.size,
            mtime: entry_mtime(file).unwrap_or(0),
            // Full st_mode from the p7zip unix extension, matching what the
            // zip module reports from its external attributes.
            mode: entry_unix_mode(file).unwrap_or(0),
            is_dir: file.is_directory,
            // A 7z symlink's target is its entry content inside the solid
            // stream; listing must not decode data blocks, so it stays
            // unknown here and gets validated at extraction time instead.
            link_target: None,
        });
    }
    Ok(entries)
}

// ── Info ──────────────────────────────────────────────────────────────────────

pub fn info(input: &Utf8Path, password: Option<&str>) -> Result<ArchiveInfo> {
    let compressed_size = fs_err::metadata(input)?.len();
    let archive = open_archive(input, password)?;

    Ok(ArchiveInfo {
        format: "7z",
        entry_count: archive.files.len(),
        // Saturating fold — `Iterator::sum` on u64 panics on overflow in
        // debug and wraps in release; either is a bad outcome for a
        // potentially adversarial archive.
        total_uncompressed: archive
            .files
            .iter()
            .fold(0u64, |acc, f| acc.saturating_add(f.size)),
        compressed_size,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sevenz_rust2::encoder_options::Lzma2Options;
    use sevenz_rust2::{ArchiveEntry, EncoderConfiguration};

    use super::{Item, ItemData, pack_block};

    #[test]
    fn an_unreadable_file_is_named_without_the_rest_of_its_block() {
        let item = |name: &str, data| Item {
            entry: ArchiveEntry::new_file(name),
            data,
            size: 1,
        };
        let items = vec![
            item("fine", ItemData::Bytes(std::io::Cursor::new(vec![1]))),
            item("gone", ItemData::Unopened("/nonexistent/gone".into())),
        ];
        let methods: Vec<EncoderConfiguration> = vec![Lzma2Options::from_level(1).into()];
        let message = match pack_block(items, Arc::new(methods)) {
            Ok(_) => "no error".to_owned(),
            Err(e) => e.to_string(),
        };
        assert!(message.contains("/nonexistent/gone"), "{message}");
        assert!(!message.contains("fine"), "{message}");
    }
}
