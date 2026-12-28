use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;

use camino::{Utf8Path, Utf8PathBuf};
use rayon::iter::{IntoParallelIterator, ParallelIterator};
use zip::write::{FullFileOptions, SimpleFileOptions};
use zip::{AesMode, CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{Error, Result};
use crate::filter;
use crate::parallel::OrderedJobs;
use crate::progress::{ArchiveFile, ProgressReport};
use crate::{ArchiveInfo, CompressOpts, DecompressOpts, Entry};

// ── Compress ──────────────────────────────────────────────────────────────────

/// Files of this size and up are declared as large, which gives them 64-bit size
/// fields.  The declaration has to come before the data, and without it an
/// entry must stay below 4 GiB both before and after compression.  The margin
/// is for data that grows when it is compressed.
const LARGE_FILE_SIZE: u64 = zip::ZIP64_BYTES_THR - 16 * 1024 * 1024;

/// Apply source-file metadata from `meta` to a zip `FileOptions`: whether the
/// file is large, the Unix permission bits (notably the executable bit) on
/// Unix, and the modification time everywhere — the crate's default stamps the
/// moment of compression, which discards the source mtime entirely.
///
/// Not used for symlink entries: the `zip` crate sets their mode (`S_IFLNK`)
/// itself, and overriding it would break symlink round-tripping.
fn with_file_metadata<'k>(
    options: zip::write::FileOptions<'k, 'k, ()>,
    meta: &std::fs::Metadata,
) -> Result<FullFileOptions<'k, 'k>> {
    let options = with_mtime(options, meta)?.large_file(meta.len() >= LARGE_FILE_SIZE);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(options.unix_permissions(meta.permissions().mode()))
    }
    #[cfg(not(unix))]
    {
        Ok(options)
    }
}

/// Record the mtime from `meta` twice: as local time in the DOS field, which
/// every tool reads, and as UTC seconds in the extended timestamp field, which
/// is exact and has no time zone to guess.
fn with_mtime<'k>(
    options: zip::write::FileOptions<'k, 'k, ()>,
    meta: &std::fs::Metadata,
) -> Result<FullFileOptions<'k, 'k>> {
    let Ok(modified) = meta.modified() else {
        return Ok(options.into_full_options());
    };
    // A pre-epoch mtime makes duration_since fail; the DOS field clamps it
    // like any other pre-1980 value.
    let secs = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));

    let options = options.last_modified_time(epoch_to_dos(secs.unwrap_or(0)));
    // The field is a signed 32-bit number to most readers, so times after 2038
    // are left to the DOS field, which reaches 2107.
    match secs.and_then(|s| i32::try_from(s).ok()) {
        Some(secs) => Ok(options.with_extended_timestamp(Some(secs.unsigned_abs()), None, None)?),
        None => Ok(options.into_full_options()),
    }
}

/// Convert a unix time into a DOS timestamp in local time.
///
/// Timestamps outside the representable 1980–2107 range clamp to the nearest
/// bound (Info-ZIP behavior).  The crate default would be the wall clock at
/// write time: off by decades and different on every run.
fn epoch_to_dos(secs: i64) -> zip::DateTime {
    let first = zip::DateTime::default();
    let Some(local) = local_time(secs) else {
        return first;
    };
    if local.year() < 1980 {
        return first;
    }
    let dos = u16::try_from(local.year()).ok().and_then(|year| {
        zip::DateTime::from_date_and_time(
            year,
            local.month() as u8,
            local.day(),
            local.hour(),
            local.minute(),
            local.second(),
        )
        .ok()
    });
    dos.or_else(|| zip::DateTime::from_date_and_time(2107, 12, 31, 23, 59, 58).ok())
        .unwrap_or(first)
}

/// The local wall-clock time at `secs`.
///
/// The `time` crate only looks up the local offset in single-threaded
/// processes, and rz runs thread pools.
#[cfg(unix)]
fn local_time(secs: i64) -> Option<time::PrimitiveDateTime> {
    let clock = libc::time_t::try_from(secs).ok()?;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: both pointers are valid for the call, and localtime_r fills `tm`
    // whenever it returns non-null.
    let tm = unsafe {
        if libc::localtime_r(&clock, tm.as_mut_ptr()).is_null() {
            return None;
        }
        tm.assume_init()
    };
    let month = time::Month::try_from(u8::try_from(tm.tm_mon + 1).ok()?).ok()?;
    let date =
        time::Date::from_calendar_date(tm.tm_year + 1900, month, tm.tm_mday.try_into().ok()?)
            .ok()?;
    // A leap second has no DOS representation.
    let second = tm.tm_sec.min(59).try_into().ok()?;
    let time =
        time::Time::from_hms(tm.tm_hour.try_into().ok()?, tm.tm_min.try_into().ok()?, second)
            .ok()?;
    Some(time::PrimitiveDateTime::new(date, time))
}

/// Without a way to look up the local offset, wall-clock times are UTC.
#[cfg(not(unix))]
fn local_time(secs: i64) -> Option<time::PrimitiveDateTime> {
    let utc = time::OffsetDateTime::from_unix_timestamp(secs).ok()?;
    Some(time::PrimitiveDateTime::new(utc.date(), utc.time()))
}

/// The unix time at which the local wall clock shows `local`.
#[cfg(unix)]
#[allow(clippy::useless_conversion)] // time_t is 32 bits wide on some targets
fn local_to_epoch(local: time::PrimitiveDateTime) -> Option<i64> {
    // SAFETY: every field of `tm` is an integer or a nullable pointer, for
    // which all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = local.year() - 1900;
    tm.tm_mon = i32::from(local.month() as u8) - 1;
    tm.tm_mday = i32::from(local.day());
    tm.tm_hour = i32::from(local.hour());
    tm.tm_min = i32::from(local.minute());
    tm.tm_sec = i32::from(local.second());
    // Let mktime decide whether daylight saving time was in effect.
    tm.tm_isdst = -1;
    // SAFETY: `tm` is initialized and exclusively borrowed.
    let secs = unsafe { libc::mktime(&mut tm) };
    // -1 is also a valid time, but no DOS timestamp is that old.
    (secs != -1).then_some(i64::from(secs))
}

#[cfg(not(unix))]
fn local_to_epoch(local: time::PrimitiveDateTime) -> Option<i64> {
    Some(local.assume_utc().unix_timestamp())
}

/// Translate a requested compression level into the method/level pair the
/// `zip` crate accepts.
///
/// Level 0 — what `--store` maps to — means "no compression", but the crate's
/// deflate range starts at 1 and its `Stored` method rejects *any* explicit
/// level, so the method and the level have to be chosen together.
fn compression_settings(level: Option<u32>) -> (CompressionMethod, Option<i64>) {
    match level {
        Some(0) => (CompressionMethod::Stored, None),
        other => (CompressionMethod::Deflated, other.map(i64::from)),
    }
}

/// A file, directory or symlink that is to be stored.
pub(crate) struct ZipItem {
    /// Name in the archive.  Directories have no slash at the end here.
    pub(crate) name: String,
    fs_path: Utf8PathBuf,
    meta: std::fs::Metadata,
}

impl ZipItem {
    /// `meta` comes from [`filter::input_metadata`], so it describes a symlink
    /// only if the link itself is to be stored.
    pub(crate) fn new(name: String, fs_path: Utf8PathBuf, meta: std::fs::Metadata) -> Self {
        Self {
            name,
            fs_path,
            meta,
        }
    }

    /// Add this item to `zip`.  Returns how much data it has, or `None` for a
    /// directory.
    fn write<W: io::Write + io::Seek>(
        &self,
        zip: &mut ZipWriter<W>,
        settings: &ItemSettings,
    ) -> Result<Option<u64>> {
        let mut options = SimpleFileOptions::default()
            .compression_method(settings.method)
            .compression_level(settings.level);
        if let Some(password) = &settings.password {
            options = options.with_aes_encryption(AesMode::Aes256, password.as_str());
        }

        if self.meta.is_symlink() {
            let target = fs_err::read_link(&self.fs_path)?;
            let target = target
                .to_str()
                .ok_or_else(|| Error::InvalidUtf8Path(target.display().to_string()))?;
            // The mode is left to the crate, which sets `S_IFLNK | 0o777`.
            // Windows tools may extract the entry as a text file.
            zip.add_symlink(&self.name, target, with_mtime(options, &self.meta)?)?;
            return Ok(Some(target.len() as u64));
        }

        let options = with_file_metadata(options, &self.meta)?;
        if self.meta.is_dir() {
            zip.add_directory(format!("{}/", self.name), options)?;
            return Ok(None);
        }
        zip.start_file(&self.name, options)?;
        let mut file = fs_err::File::open(&self.fs_path)?;
        Ok(Some(io::copy(&mut file, zip)?))
    }
}

struct ItemSettings {
    method: CompressionMethod,
    level: Option<i64>,
    password: Option<String>,
}

/// Small files are compressed together until they reach this size.
const BATCH_SIZE: u64 = 1024 * 1024;

/// What an item counts for in addition to its data, so that a batch does not
/// collect any number of empty files.
const ITEM_COST: u64 = 1024;

/// Larger files are compressed directly into the archive, one after the other,
/// so that their compressed data does not have to fit in memory.
const MAX_PARALLEL_FILE: u64 = 32 * 1024 * 1024;

/// How much input for each thread may be on its way.
const INPUT_PER_THREAD: u64 = 16 * 1024 * 1024;

/// Compresses items in parallel and adds them to an archive in order.
///
/// The threads write small archives in memory, whose entries are then copied as
/// they are.  The result is the same as if one thread had written everything.
pub(crate) struct ZipPacker<'a, W: io::Write + io::Seek> {
    zip: ZipWriter<W>,
    settings: Arc<ItemSettings>,
    progress: &'a dyn ProgressReport,
    batch: Vec<ZipItem>,
    batch_cost: u64,
    jobs: OrderedJobs<Result<PackedBatch>>,
}

struct PackedBatch {
    archive: ZipArchive<io::Cursor<Vec<u8>>>,
    /// Names and sizes, for the progress report.
    written: Vec<(String, u64)>,
}

fn pack_batch(items: Vec<ZipItem>, settings: &ItemSettings) -> Result<PackedBatch> {
    let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
    let mut written = Vec::with_capacity(items.len());
    for item in items {
        if let Some(size) = item.write(&mut zip, settings)? {
            written.push((item.name, size));
        }
    }
    Ok(PackedBatch {
        archive: zip.finish_into_readable()?,
        written,
    })
}

impl<'a, W: io::Write + io::Seek> ZipPacker<'a, W> {
    pub(crate) fn new(zip: ZipWriter<W>, opts: &CompressOpts<'a>) -> Self {
        let (method, level) = compression_settings(opts.level);
        let threads = rayon::current_num_threads() as u64;
        Self {
            zip,
            settings: Arc::new(ItemSettings {
                method,
                level,
                password: opts.password.clone(),
            }),
            progress: opts.progress,
            batch: Vec::new(),
            batch_cost: 0,
            jobs: OrderedJobs::new(threads * INPUT_PER_THREAD),
        }
    }

    pub(crate) fn add(&mut self, item: ZipItem) -> Result<()> {
        let size = if item.meta.is_file() { item.meta.len() } else { 0 };
        // Without compression and encryption there is no work to share out.
        let only_copies =
            self.settings.method == CompressionMethod::Stored && self.settings.password.is_none();
        if only_copies || size > MAX_PARALLEL_FILE {
            self.start_batch()?;
            while self.write_next()? {}
            return self.write_directly(&item);
        }

        self.batch.push(item);
        self.batch_cost += size + ITEM_COST;
        if self.batch_cost >= BATCH_SIZE {
            self.start_batch()?;
        }
        Ok(())
    }

    /// Write everything that is still missing and return the archive, which is
    /// not finished.
    pub(crate) fn finish(mut self) -> Result<ZipWriter<W>> {
        if self.jobs.is_empty() {
            // Small archives are not worth starting the thread pool.
            for item in std::mem::take(&mut self.batch) {
                self.write_directly(&item)?;
            }
        } else {
            self.start_batch()?;
            while self.write_next()? {}
        }
        Ok(self.zip)
    }

    fn write_directly(&mut self, item: &ZipItem) -> Result<()> {
        if let Some(size) = item.write(&mut self.zip, &self.settings)? {
            self.progress.set_entry(&item.name);
            self.progress.inc(size);
        }
        Ok(())
    }

    fn start_batch(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let cost = std::mem::take(&mut self.batch_cost);
        while !self.jobs.has_room(cost) {
            self.write_next()?;
        }
        let items = std::mem::take(&mut self.batch);
        let settings = Arc::clone(&self.settings);
        self.jobs.start(cost, move || pack_batch(items, &settings));
        Ok(())
    }

    /// Add the entries of the oldest job.  Returns whether there was one.
    fn write_next(&mut self) -> Result<bool> {
        let Some(packed) = self.jobs.next()? else {
            return Ok(false);
        };
        let packed = packed?;
        self.zip.merge_archive(packed.archive)?;
        for (name, size) in packed.written {
            self.progress.set_entry(&name);
            self.progress.inc(size);
        }
        Ok(true)
    }
}

pub fn compress(inputs: &[Utf8PathBuf], output: &Utf8Path, opts: &CompressOpts<'_>) -> Result<()> {
    crate::output::create_archive(inputs, output, opts, write_archive)
}

fn write_archive(
    file: fs_err::File,
    inputs: &[Utf8PathBuf],
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let mut packer = ZipPacker::new(ZipWriter::new(io::BufWriter::new(file)), opts);

    for input in inputs {
        let meta = filter::input_metadata(input, opts.follow_symlinks)?;
        let name = filter::input_base_name(input)?;
        if meta.is_dir() && !opts.no_recursion {
            filter::walk_dir(input, &name, opts, &mut |entry| {
                let meta = filter::input_metadata(&entry.fs_path, opts.follow_symlinks)?;
                if filter::skip_unarchivable_special(&meta, &entry.archive_name) {
                    return Ok(());
                }
                packer.add(ZipItem::new(entry.archive_name, entry.fs_path, meta))
            })?;
        } else if !filter::skip_unarchivable_special(&meta, &name) {
            packer.add(ZipItem::new(name, input.clone(), meta))?;
        }
    }

    let zip = packer.finish()?;
    zip.finish()?.into_inner().map_err(|e| e.into_error())?;
    Ok(())
}

/// Upper bound on a symlink target this crate is willing to read.
///
/// Linux caps symlink targets at PATH_MAX (4096) and every other platform is
/// stricter, so double that is generous for anything legitimate while keeping
/// a hostile entry from becoming an unbounded read.
pub(crate) const MAX_SYMLINK_TARGET: u64 = 8 * 1024;

/// Extract a zip symlink entry to `dest_path` inside `output`.
///
/// On Unix, creates a real symlink via `std::os::unix::fs::symlink`.  On other
/// platforms, falls back to writing the link target as a plain text file —
/// mirroring what typical Windows unzip tools do when they encounter a POSIX
/// symlink entry they can't materialise.
///
/// Rejects targets that lead outside `output` via
/// [`filter::check_symlink_on_disk`] — the same guard the tar path uses — so a
/// later entry cannot be written *through* a freshly-created symlink into
/// territory outside the output root (the classic symlink-based zip-slip).
///
/// Any path still present there is removed first, because
/// `symlink(2)` fails if the target already exists.  Presence is re-checked
/// here rather than trusted from the caller's earlier stat: the `--backup`
/// branch renames the original away in between, and acting on the stale
/// answer used to abort the extraction with NotFound.
fn extract_symlink_entry(
    entry: &mut zip::read::ZipFile<'_, ArchiveFile<'_>>,
    output: &Utf8Path,
    dest_path: &Utf8Path,
) -> Result<u64> {
    let out_path = &output.join(dest_path);
    // Never size this from `entry.size()`.  That is the central directory's
    // uncompressed_size, which the crate returns verbatim and never validates
    // against the actual content, so a ZIP64 entry can declare u64::MAX with
    // six bytes of payload behind it.  A failed `Vec::with_capacity` calls
    // `handle_alloc_error`, which aborts rather than unwinding — no amount of
    // panic-free discipline in this crate can catch that.
    let mut target_bytes = Vec::new();
    let read = io::copy(
        &mut io::Read::take(entry, MAX_SYMLINK_TARGET),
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

    filter::check_symlink_on_disk(output, out_path, target)?;

    if fs_err::symlink_metadata(out_path).is_ok() {
        fs_err::remove_file(out_path)?;
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, out_path)?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut f = fs_err::File::create(out_path)?;
        f.write_all(target_bytes.as_slice())?;
    }
    Ok(target_bytes.len() as u64)
}

// ── Decompress ────────────────────────────────────────────────────────────────

pub fn decompress(input: &Utf8Path, output: &Utf8Path, opts: &DecompressOpts<'_>) -> Result<()> {
    let mut archive = ZipArchive::new(fs_err::File::open(input)?)?;
    let shared_metadata = archive.metadata();
    let (groups, dirs) = plan_destinations(&mut archive, opts)?;
    drop(archive);

    let extracted = extract_groups(input, groups, shared_metadata, output, opts);
    let restored = filter::restore_dir_metadata(dirs, output, opts);
    extracted.and(restored)
}

fn extract_groups(
    input: &Utf8Path,
    groups: Vec<DestGroup>,
    shared_metadata: std::sync::Arc<zip::read::ZipArchiveMetadata>,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    // A *file* destined for `x` alongside any entry destined for `x/…`
    // cannot both succeed — either the parent create_dir_all or the file
    // create must fail.  The parallel plan puts the two paths in different
    // groups, so they race dir-vs-file creation and fail (or half-succeed)
    // nondeterministically.  Fall back to strict archive order so the
    // outcome — including which entry errors — matches a serial run every
    // time.
    if has_ancestor_conflict(&groups) {
        let file = ArchiveFile::open(input, opts.progress)?;
        let mut archive = ZipArchive::new(file)?;
        let mut jobs: Vec<(usize, Utf8PathBuf)> = groups
            .into_iter()
            .flat_map(|group| {
                let dest = group.dest;
                group.indices.into_iter().map(move |i| (i, dest.clone()))
            })
            .collect();
        jobs.sort_by_key(|(i, _)| *i);
        for (index, dest) in jobs {
            extract_entry(
                &mut archive,
                index,
                &dest,
                output,
                opts,
                opts.password.as_deref(),
            )?;
        }
        return Ok(());
    }

    let password = opts.password.clone();
    groups.into_par_iter().try_for_each_init(
        || -> Option<ZipArchive<ArchiveFile<'_>>> {
            let file = ArchiveFile::open(input, opts.progress).ok()?;
            // SAFETY: metadata was parsed from the same file.
            Some(unsafe { ZipArchive::unsafe_new_with_metadata(file, shared_metadata.clone()) })
        },
        |maybe_archive, group| -> Result<()> {
            let archive = maybe_archive
                .as_mut()
                .ok_or_else(|| Error::Io(io::Error::other("failed to open zip archive")))?;
            for index in group.indices {
                extract_entry(
                    archive,
                    index,
                    &group.dest,
                    output,
                    opts,
                    password.as_deref(),
                )?;
            }
            Ok(())
        },
    )
}

/// One planned destination: the archive indices writing to it, and whether
/// any of them are non-directory / directory entries (both flags feed the
/// ancestor-conflict check).
struct DestGroup {
    dest: Utf8PathBuf,
    indices: Vec<usize>,
    has_file: bool,
    has_dir: bool,
}

/// Detect a destination that is a strict path ancestor of another destination
/// while receiving at least one non-directory entry.
///
/// Groups arrive sorted by `Utf8PathBuf`'s component-wise order, in which
/// every descendant of a path sorts directly after it (no sibling can sit
/// between `x` and `x/y`), so checking consecutive pairs finds an ancestor
/// pair iff one exists.  Directory-only ancestors (`d/` before `d/f`) are the
/// normal shape of every archive and stay on the parallel path.
///
/// A directory entry and a file entry colliding on one destination (`a/` and
/// `a` — the same path after trailing-slash canonicalization) are the
/// degenerate ancestor pair at zero distance: they share a group, so the
/// pair never shows up in a window and needs its own check.
fn has_ancestor_conflict(groups: &[DestGroup]) -> bool {
    if groups.iter().any(|g| g.has_file && g.has_dir) {
        return true;
    }
    groups.windows(2).any(|w| match w {
        [ancestor, descendant] => ancestor.has_file && descendant.dest.starts_with(&ancestor.dest),
        _ => false,
    })
}

/// Resolve every entry's destination up front and bucket the archive indices by
/// it, keeping each bucket in ascending index order.
///
/// Flattening (`--no-directory`), `--strip-components` and rename rules all
/// routinely collapse several entries onto one destination.  Handing a whole
/// bucket to a single worker is what keeps a destination owned by exactly one
/// thread, so the overwrite decision and the write that follows it stay
/// indivisible and the surviving file is the archive's last entry for that
/// path, exactly as in a serial run.
fn plan_destinations(
    archive: &mut ZipArchive<fs_err::File>,
    opts: &DecompressOpts<'_>,
) -> Result<(Vec<DestGroup>, Vec<filter::DirMetadata>)> {
    let mut groups: BTreeMap<Utf8PathBuf, (Vec<usize>, bool, bool)> = BTreeMap::new();
    // For the post-extraction restore pass.  Modes and mtimes come from the
    // central directory, so collecting them here is free.
    let mut dirs = Vec::new();
    for index in 0..archive.len() {
        // Raw access: names and directory-ness come from the central directory,
        // so planning costs no decompression and needs no password.
        let entry = archive.by_index_raw(index)?;
        let name = Utf8PathBuf::from(entry.name()?.into_owned());
        let is_dir = entry.is_dir();
        let mode = recorded_mode(&entry);
        let mtime = entry_mtime(&entry).recorded();
        drop(entry);

        if let Some(dest) = resolve_destination(&name, is_dir, opts)? {
            if is_dir {
                dirs.push(filter::DirMetadata {
                    dest: dest.clone(),
                    mode,
                    mtime,
                });
            }
            let group = groups.entry(dest).or_default();
            group.0.push(index);
            group.1 |= !is_dir;
            group.2 |= is_dir;
        }
    }
    let groups = groups
        .into_iter()
        .map(|(dest, (indices, has_file, has_dir))| DestGroup {
            dest,
            indices,
            has_file,
            has_dir,
        })
        .collect();
    Ok((groups, dirs))
}

/// Run one entry name through the filter and rewrite chain, yielding its
/// destination relative to the output root, or `None` when the entry is
/// filtered out.
fn resolve_destination(
    name: &Utf8Path,
    is_dir: bool,
    opts: &DecompressOpts<'_>,
) -> Result<Option<Utf8PathBuf>> {
    // Reject entries that attempt path traversal.
    filter::safe_entry_path(name.as_str())?;

    if !filter::is_selected(name.as_str(), opts) {
        return Ok(None);
    }

    if opts.no_directory && is_dir {
        return Ok(None);
    }

    let stripped = match filter::strip_components(name, opts.strip_components) {
        Some(p) => p,
        None => return Ok(None),
    };

    let dest_path = if opts.no_directory {
        match stripped.file_name() {
            Some(name) => Utf8PathBuf::from(name),
            None => return Ok(None),
        }
    } else {
        stripped
    };

    // Apply rename rules and optional prefix.
    match filter::apply_path_rewrites(dest_path, &opts.renames, opts.prefix.as_deref())? {
        p if p.as_str().is_empty() => Ok(None),
        p => Ok(canonicalize_dest(&p)),
    }
}

/// Rebuild a destination path from its `Normal` components only, dropping any
/// `CurDir` (`.`) components in the process.
///
/// `plan_destinations` uses the return value both as the write path and as
/// the `BTreeMap` grouping key, so this must be the canonical form: without
/// it, `./f.bin` and `f.bin` compare as different keys — even though
/// `output.join()` sends both to the same file — and the two groups can be
/// handed to different rayon workers, which then race to write the same
/// path.  `safe_entry_path` has already rejected `..` and absolute paths, so
/// only `CurDir` and `Normal` components can remain here. Rebuilding through
/// `push` (rather than keeping the original string) also drops any trailing
/// slash a directory entry's name carried, so `d/` and `d` collapse to the
/// identical path string rather than one of them still ending in `/` and
/// tripping `File::create` with "Is a directory".
fn canonicalize_dest(path: &Utf8Path) -> Option<Utf8PathBuf> {
    let mut out = Utf8PathBuf::new();
    for component in path.components() {
        if let camino::Utf8Component::Normal(part) = component {
            out.push(part);
        }
    }
    if out.as_str().is_empty() {
        None
    } else {
        Some(filter::with_forward_slashes(&out))
    }
}

/// Extract a single entry to the destination [`plan_destinations`] resolved for
/// it, applying the overwrite policy.
fn extract_entry(
    archive: &mut ZipArchive<ArchiveFile<'_>>,
    index: usize,
    dest_path: &Utf8Path,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
    password: Option<&str>,
) -> Result<()> {
    let mut entry = open_zip_entry(archive, index, password)?;
    let out_path = output.join(dest_path);

    if entry.is_dir() {
        fs_err::create_dir_all(&out_path)?;
        return Ok(());
    }

    if let Some(parent) = out_path.parent() {
        fs_err::create_dir_all(parent)?;
    }
    let existed = fs_err::symlink_metadata(&out_path).is_ok();
    if existed {
        if let Some(ref suffix) = opts.backup_suffix {
            let backup = Utf8PathBuf::from(format!("{out_path}{suffix}"));
            fs_err::rename(&out_path, &backup)?;
        } else if opts.keep_newer {
            if filter::is_existing_newer(&out_path, entry_mtime(&entry).secs)? {
                return Ok(());
            }
        } else if opts.no_overwrite {
            return Ok(());
        } else if !opts.force {
            return Err(Error::FileExists(out_path));
        }
    }

    // Best effort: a filesystem that refuses timestamps must not fail an
    // otherwise complete extraction.
    let times = entry_mtime(&entry).recorded().and_then(filter::file_times);
    if entry.is_symlink() {
        let written = extract_symlink_entry(&mut entry, output, dest_path)?;
        if let Some(times) = times {
            let _ = fs_err::set_times_nofollow(&out_path, times);
        }
        opts.progress.set_entry(dest_path.as_str());
        opts.progress.inc(written);
    } else {
        let mode = recorded_mode(&entry);
        let mut out_file = filter::create_extracted_file(&out_path, mode)?;
        let written = io::copy(&mut entry, &mut out_file)?;
        if let Some(times) = times {
            let _ = out_file.set_times(times);
        }
        filter::preserve_file_mode(&out_file, mode, opts)?;
        opts.progress.set_entry(dest_path.as_str());
        opts.progress.inc(written);
    }
    Ok(())
}

// ── Decompress to writer ─────────────────────────────────────────────────────

pub fn decompress_to_writer<W: std::io::Write>(
    input: &Utf8Path,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let file = ArchiveFile::open(input, opts.progress)?;
    let mut archive = ZipArchive::new(file)?;

    for i in 0..archive.len() {
        let mut entry = open_zip_entry(&mut archive, i, opts.password.as_deref())?;
        let name = Utf8PathBuf::from(entry.name()?.into_owned());

        // Reject entries that attempt path traversal.
        filter::safe_entry_path(name.as_str())?;

        if !filter::is_selected(name.as_str(), opts) {
            continue;
        }

        let stripped = match filter::strip_components(&name, opts.strip_components) {
            Some(p) => p,
            None => continue,
        };

        if entry.is_dir() {
            continue;
        }

        // Apply rename rules and optional prefix.
        let display_path =
            match filter::apply_path_rewrites(stripped, &opts.renames, opts.prefix.as_deref())? {
                p if p.as_str().is_empty() => continue,
                p => p,
            };

        opts.progress.set_entry(display_path.as_str());
        let written = io::copy(&mut entry, writer)?;
        opts.progress.inc(written);
    }
    Ok(())
}

// ── Test ──────────────────────────────────────────────────────────────────────

pub fn test(
    input: &Utf8Path,
    password: Option<&str>,
    progress: &dyn crate::progress::ProgressReport,
) -> Result<()> {
    let (len, shared_metadata) = {
        let file = fs_err::File::open(input)?;
        let archive = ZipArchive::new(file)?;
        (archive.len(), archive.metadata())
    };

    let password = password.map(str::to_owned);
    (0..len).into_par_iter().try_for_each_init(
        || -> Option<ZipArchive<ArchiveFile<'_>>> {
            let file = ArchiveFile::open(input, progress).ok()?;
            // SAFETY: metadata was parsed from the same file.
            Some(unsafe { ZipArchive::unsafe_new_with_metadata(file, shared_metadata.clone()) })
        },
        |maybe_archive, i| -> Result<()> {
            let archive = maybe_archive
                .as_mut()
                .ok_or_else(|| Error::Io(io::Error::other("failed to open zip archive")))?;
            let mut entry = open_zip_entry(archive, i, password.as_deref())?;
            let name = entry.name()?.into_owned();
            progress.set_entry(&name);
            let written = io::copy(&mut entry, &mut io::sink())?;
            progress.inc(written);
            Ok(())
        },
    )?;
    Ok(())
}

// ── List ──────────────────────────────────────────────────────────────────────

pub fn list(input: &Utf8Path) -> Result<Vec<Entry>> {
    let file = fs_err::File::open(input)?;
    let mut archive = ZipArchive::new(file)?;
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        let read_target = entry.is_symlink() && !entry.encrypted();
        let mut listed = Entry {
            path: Utf8PathBuf::from(entry.name()?.into_owned()),
            size: entry.size(),
            mtime: entry_mtime(&entry).secs,
            mode: entry.unix_mode().unwrap_or(0),
            is_dir: entry.is_dir(),
            link_target: None,
        };
        drop(entry);
        // Symlink targets are the entry content; they're tiny, and dry-run
        // needs them for the same traversal check extraction applies.
        if read_target {
            use std::io::Read as _;
            let mut target = Vec::new();
            archive
                .by_index(i)?
                .take(MAX_SYMLINK_TARGET)
                .read_to_end(&mut target)?;
            listed.link_target = Some(String::from_utf8_lossy(&target).into_owned());
        }
        entries.push(listed);
    }
    Ok(entries)
}

// ── Info ──────────────────────────────────────────────────────────────────────

pub fn info(input: &Utf8Path) -> Result<ArchiveInfo> {
    let compressed_size = fs_err::metadata(input)?.len();

    let file = fs_err::File::open(input)?;
    let mut archive = ZipArchive::new(file)?;
    let entry_count = archive.len();

    // Fast path: decompressed_size() reads from the already-parsed central
    // directory with zero per-entry I/O.  Falls back to by_index_raw() only
    // when the archive uses data descriptors (uncommon).
    let total_uncompressed = match archive.decompressed_size() {
        Some(size) => u64::try_from(size).unwrap_or(u64::MAX),
        None => {
            // Saturating add — a corrupt or adversarial archive could claim
            // per-entry sizes that sum past u64::MAX; we report u64::MAX in
            // that case rather than panicking (debug) or wrapping (release).
            let mut total: u64 = 0;
            for i in 0..entry_count {
                let entry = archive.by_index_raw(i)?;
                total = total.saturating_add(entry.size());
            }
            total
        }
    };

    Ok(ArchiveInfo {
        format: "zip",
        entry_count,
        total_uncompressed,
        compressed_size,
    })
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Open a zip entry by index, decrypting with `password` when provided.
///
/// If no password is supplied but the entry IS encrypted, returns
/// `Error::PasswordRequired` rather than a cryptic `UnsupportedArchive` error.
fn open_zip_entry<'a, R: io::Read + io::Seek>(
    archive: &'a mut ZipArchive<R>,
    index: usize,
    password: Option<&str>,
) -> Result<zip::read::ZipFile<'a, R>> {
    if let Some(pwd) = password {
        Ok(archive.by_index_decrypt(index, pwd.as_bytes())?)
    } else {
        // Peek at the raw entry to check if it's encrypted before attempting
        // to open it without a password.
        let encrypted = archive.by_index_raw(index)?.encrypted();
        if encrypted {
            return Err(Error::PasswordRequired);
        }
        Ok(archive.by_index(index)?)
    }
}

/// The Unix mode a zip entry records.  Some tools mark an entry as Unix but
/// fill in only its DOS attributes, which reads as a mode of 0.
fn recorded_mode<R: io::Read>(entry: &zip::read::ZipFile<'_, R>) -> Option<u32> {
    entry.unix_mode().filter(|mode| *mode != 0)
}

/// The modification time stored for a zip entry.
pub(crate) struct EntryMtime {
    /// Unix time, 0 when the entry has no usable timestamp.
    pub(crate) secs: u64,
    /// False when it comes from the DOS field, which drops the odd second.
    pub(crate) exact: bool,
}

impl EntryMtime {
    /// The time to give the extracted file.
    fn recorded(&self) -> Option<u64> {
        (self.exact || self.secs != 0).then_some(self.secs)
    }
}

/// Read an entry's mtime from the extended timestamp field, or else from the
/// DOS field as local time.
pub(crate) fn entry_mtime<R: io::Read>(entry: &zip::read::ZipFile<'_, R>) -> EntryMtime {
    let extended = entry.extra_data_fields().find_map(|field| match field {
        zip::ExtraField::ExtendedTimestamp(stamp) => stamp.mod_time(),
        _ => None,
    });
    // Larger values are negative numbers to the tools that wrote them, or
    // times after 2038; the DOS field tells which.
    if let Some(secs) = extended.filter(|secs| i32::try_from(*secs).is_ok()) {
        return EntryMtime {
            secs: secs.into(),
            exact: true,
        };
    }
    EntryMtime {
        secs: entry.last_modified().and_then(dos_to_epoch).unwrap_or(0),
        exact: false,
    }
}

/// Convert a DOS timestamp in local time to a unix time.  `None` for an
/// invalid date.
fn dos_to_epoch(dt: zip::DateTime) -> Option<u64> {
    let month = time::Month::try_from(dt.month()).ok()?;
    let date = time::Date::from_calendar_date(dt.year().into(), month, dt.day()).ok()?;
    let time = time::Time::from_hms(dt.hour(), dt.minute(), dt.second()).ok()?;
    local_to_epoch(time::PrimitiveDateTime::new(date, time))?
        .try_into()
        .ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Write;

    /// A file is declared as large before its data is written, so the size has
    /// to come from its metadata.  The sparse files here take up no space.
    #[test]
    fn declares_files_over_4_gib_as_large() -> std::result::Result<(), Box<dyn std::error::Error>> {
        const GIB: u64 = 1 << 30;
        let dir = tempfile::tempdir()?;
        for (size, large) in [(GIB, false), (4 * GIB - 1, true), (5 * GIB, true)] {
            let path = dir.path().join("file");
            let file = fs_err::File::create(&path)?;
            file.set_len(size)?;

            let mut zip = ZipWriter::new(io::Cursor::new(Vec::new()));
            let options = with_file_metadata(SimpleFileOptions::default(), &file.metadata()?)?;
            zip.start_file("file", options)?;
            zip.write_all(b"x")?;
            let bytes = zip.finish()?.into_inner();

            // The local header holds a zip64 extra field only for large files.
            let zip64_field = [0x01, 0x00, 0x10, 0x00];
            assert_eq!(
                bytes.windows(4).any(|w| w == zip64_field),
                large,
                "size {size}"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod packer_tests {
    use std::io::Cursor;

    use camino::Utf8Path;
    use globset::GlobSet;
    use zip::ZipWriter;

    use super::{BATCH_SIZE, ItemSettings, ZipItem, ZipPacker, compression_settings};
    use crate::{CompressOpts, filter};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Directories, empty and small files, and one larger than a batch.
    fn write_files(root: &Utf8Path) -> TestResult {
        for i in 0..200usize {
            let dir = root.join(format!("d{}", i / 20));
            fs_err::create_dir_all(&dir)?;
            let len = match i {
                77 => usize::try_from(BATCH_SIZE)? * 2,
                _ => i * 173,
            };
            let content: Vec<u8> = (0..len).map(|b| (b * i / 7 % 251) as u8).collect();
            fs_err::write(dir.join(format!("f{i}")), content)?;
        }
        Ok(())
    }

    fn items(root: &Utf8Path) -> crate::error::Result<Vec<ZipItem>> {
        let mut items = Vec::new();
        let opts = CompressOpts::new(None, GlobSet::empty());
        filter::walk_dir(root, "root", &opts, &mut |entry| {
            let meta = filter::input_metadata(&entry.fs_path, false)?;
            items.push(ZipItem::new(entry.archive_name, entry.fs_path, meta));
            Ok(())
        })?;
        Ok(items)
    }

    #[test]
    fn packing_in_parallel_gives_the_same_bytes_as_one_thread() -> TestResult {
        let dir = tempfile::tempdir()?;
        let root = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
        write_files(root)?;

        let mut serial = ZipWriter::new(Cursor::new(Vec::new()));
        let (method, level) = compression_settings(None);
        let settings = ItemSettings {
            method,
            level,
            password: None,
        };
        for item in items(root)? {
            item.write(&mut serial, &settings)?;
        }

        let opts = CompressOpts::new(None, GlobSet::empty());
        let mut packer = ZipPacker::new(ZipWriter::new(Cursor::new(Vec::new())), &opts);
        for item in items(root)? {
            packer.add(item)?;
        }
        assert!(!packer.jobs.is_empty(), "nothing ran in parallel");

        let serial = serial.finish()?.into_inner();
        assert!(packer.finish()?.finish()?.into_inner() == serial);
        Ok(())
    }
}
