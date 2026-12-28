use std::io::{BufReader, BufWriter, Write};

use camino::{Utf8Path, Utf8PathBuf};
use flate2::Compression;
use flate2::write::GzEncoder;

use crate::error::Result;
use crate::filter;
use crate::member_reader::GzReader;
use crate::output::create_archive;
use crate::progress::ArchiveFile;
use crate::tar_encoder::{self, BlockWriter, TarEncoder};
use crate::{ArchiveInfo, CompressOpts, DecompressOpts, Entry};

/// flate2's `Compression::new` asserts `level <= 9` — a bare `--level 10`
/// must come back as an error, not a panic and a stub archive.  Level 0 is
/// valid gzip (store).
fn validate_level(level: u32) -> Result<u32> {
    if level > 9 {
        return Err(std::io::Error::other(format!(
            "gzip compression level must be 0..=9 (got {level})"
        ))
        .into());
    }
    Ok(level)
}

// ── Compress ──────────────────────────────────────────────────────────────────

pub fn compress(inputs: &[Utf8PathBuf], output: &Utf8Path, opts: &CompressOpts<'_>) -> Result<()> {
    create_archive(inputs, output, opts, |file, inputs, opts| {
        write_archive(inputs, file, opts)
    })
}

pub fn compress_to_writer<W: std::io::Write>(
    inputs: &[Utf8PathBuf],
    writer: W,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let inputs = filter::validate_inputs(inputs, opts)?;
    write_archive(&inputs, writer, opts)
}

fn write_archive<W: std::io::Write>(
    inputs: &[Utf8PathBuf],
    writer: W,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let encoder = encoder(BufWriter::new(writer), opts.level)?;
    tar_encoder::write_archive(inputs, encoder, opts)
}

/// Compress the data written to it into `writer`, at level 6 by default.
pub(crate) fn encoder<'a, W: Write + 'a>(
    writer: W,
    level: Option<u32>,
) -> Result<Box<dyn TarEncoder<W> + 'a>> {
    let level = Compression::new(validate_level(level.unwrap_or(6))?);
    Ok(Box::new(BlockWriter::new(writer, move |block| {
        let mut member = GzEncoder::new(Vec::with_capacity(block.len()), level);
        member.write_all(block)?;
        member.finish()
    })))
}

// ── Decompress ────────────────────────────────────────────────────────────────

pub fn decompress(input: &Utf8Path, output: &Utf8Path, opts: &DecompressOpts<'_>) -> Result<()> {
    let file = ArchiveFile::open(input, opts.progress)?;
    let buf = BufReader::new(file);
    decompress_from_reader(buf, output, opts)
}

pub fn decompress_from_reader<R: std::io::Read>(
    reader: R,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let gz = GzReader::new(reader);
    let archive = tar::Archive::new(gz);
    filter::unpack_tar_filtered(archive, output, opts)?;
    Ok(())
}

// ── Decompress to writer ─────────────────────────────────────────────────────

pub fn decompress_to_writer<W: std::io::Write>(
    input: &Utf8Path,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let file = ArchiveFile::open(input, opts.progress)?;
    let buf = BufReader::new(file);
    decompress_reader_to_writer(buf, writer, opts)
}

pub fn decompress_reader_to_writer<R: std::io::Read, W: std::io::Write>(
    reader: R,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let gz = GzReader::new(reader);
    let archive = tar::Archive::new(gz);
    filter::extract_tar_to_writer(archive, writer, opts)
}

// ── Test ──────────────────────────────────────────────────────────────────────

pub fn test(input: &Utf8Path, progress: &dyn crate::progress::ProgressReport) -> Result<()> {
    let file = ArchiveFile::open(input, progress)?;
    let buf = BufReader::new(file);
    let gz = GzReader::new(buf);
    let archive = tar::Archive::new(gz);
    filter::verify_tar_entries(archive, progress)
}

// ── List ──────────────────────────────────────────────────────────────────────

pub fn list(input: &Utf8Path) -> Result<Vec<Entry>> {
    let file = fs_err::File::open(input)?;
    let buf = BufReader::new(file);
    let gz = GzReader::new(buf);
    let archive = tar::Archive::new(gz);
    filter::list_tar_entries(archive)
}

/// List entries from an arbitrary reader (e.g. stdin).
pub fn list_from_reader<R: std::io::Read>(reader: R) -> Result<Vec<Entry>> {
    let gz = GzReader::new(reader);
    let archive = tar::Archive::new(gz);
    filter::list_tar_entries(archive)
}

/// Verify entries from an arbitrary reader (e.g. stdin).
pub fn test_from_reader<R: std::io::Read>(
    reader: R,
    progress: &dyn crate::progress::ProgressReport,
) -> Result<()> {
    let gz = GzReader::new(reader);
    let archive = tar::Archive::new(gz);
    filter::verify_tar_entries(archive, progress)
}

// ── Info ──────────────────────────────────────────────────────────────────────

pub fn info(input: &Utf8Path) -> Result<ArchiveInfo> {
    let compressed_size = fs_err::metadata(input)?.len();

    let file = fs_err::File::open(input)?;
    let buf = BufReader::new(file);
    let gz = GzReader::new(buf);
    let archive = tar::Archive::new(gz);
    let (entry_count, total_uncompressed) = filter::count_tar_entries(archive)?;

    Ok(ArchiveInfo {
        format: "tar-gz",
        entry_count,
        total_uncompressed,
        compressed_size,
    })
}

/// Stream archive metadata from an arbitrary reader (e.g. stdin).
///
/// The reader is wrapped in a [`filter::CountingReader`] *before* the gzip
/// decoder, so `compressed_size` reflects the raw compressed bytes consumed —
/// the stdin equivalent of stat'ing the file.
pub fn info_from_reader<R: std::io::Read>(reader: R) -> Result<ArchiveInfo> {
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counting = filter::CountingReader::new(reader, std::sync::Arc::clone(&counter));
    let gz = GzReader::new(counting);
    let archive = tar::Archive::new(gz);
    let (entry_count, total_uncompressed) = filter::count_tar_entries(archive)?;

    Ok(ArchiveInfo {
        format: "tar-gz",
        entry_count,
        total_uncompressed,
        compressed_size: counter.load(std::sync::atomic::Ordering::Relaxed),
    })
}
