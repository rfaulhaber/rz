use std::io::{self, BufReader, BufWriter, Write};

use camino::{Utf8Path, Utf8PathBuf};

use crate::error::Result;
use crate::filter;
use crate::output::create_archive;
use crate::parallel;
use crate::progress::ArchiveFile;
use crate::tar_encoder::{self, TarEncoder};
use crate::{ArchiveInfo, CompressOpts, DecompressOpts, Entry};

/// Validate the requested xz preset.
///
/// liblzma returns `LZMA_OPTIONS_ERROR` above preset 9, which the `xz2`
/// crate's `XzEncoder::new` unwraps into a panic; the pure-Rust backend
/// silently clamps instead.  Both are wrong answers to a bad flag, so reject
/// anything above 9 up front on either backend — matching `xz(1)`, whose
/// presets end at -9.
fn validate_level(level: u32) -> Result<u32> {
    if level > 9 {
        return Err(std::io::Error::other(format!(
            "xz compression level must be 0..=9 (got {level})"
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
///
/// Both libraries compress independent blocks in threads of their own.  The size
/// of the blocks depends on the level alone, so that the output does not change
/// with the number of threads.
pub(crate) fn encoder<'a, W: Write + 'a>(
    writer: W,
    level: Option<u32>,
) -> Result<Box<dyn TarEncoder<W> + 'a>> {
    let level = validate_level(level.unwrap_or(6))?;
    let block_size = parallel::lzma_block_size(level);
    let threads = parallel::lzma_threads(level);
    #[cfg(feature = "xz2")]
    let encoder = {
        let stream = xz2::stream::MtStreamBuilder::new()
            .preset(level)
            .check(xz2::stream::Check::Crc64)
            .block_size(block_size.get())
            .threads(threads)
            .encoder()
            .map_err(io::Error::from)?;
        xz2::write::XzEncoder::new_stream(writer, stream)
    };
    #[cfg(not(feature = "xz2"))]
    let encoder = {
        let mut options = lzma_rust2::XzOptions::with_preset(level);
        options.set_block_size(Some(block_size));
        lzma_rust2::XzWriterMt::new(writer, options, threads)?
    };
    Ok(Box::new(encoder))
}

#[cfg(feature = "xz2")]
impl<W: Write> TarEncoder<W> for xz2::write::XzEncoder<W> {
    fn finish(self: Box<Self>) -> io::Result<W> {
        (*self).finish()
    }
}

#[cfg(not(feature = "xz2"))]
impl<W: Write> TarEncoder<W> for lzma_rust2::XzWriterMt<W> {
    fn finish(self: Box<Self>) -> io::Result<W> {
        (*self).finish()
    }
}

// ── Decompress ────────────────────────────────────────────────────────────────

pub fn decompress(input: &Utf8Path, output: &Utf8Path, opts: &DecompressOpts<'_>) -> Result<()> {
    let archive = archive_from_reader(ArchiveFile::open(input, opts.progress)?);
    filter::unpack_tar_filtered(archive, output, opts)?;
    Ok(())
}

#[cfg(feature = "xz2")]
pub fn decompress_from_reader<R: std::io::Read>(
    reader: R,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let decoder = xz2::read::XzDecoder::new_multi_decoder(BufReader::new(reader));
    let archive = tar::Archive::new(decoder);
    filter::unpack_tar_filtered(archive, output, opts)?;
    Ok(())
}

#[cfg(not(feature = "xz2"))]
pub fn decompress_from_reader<R: std::io::Read>(
    reader: R,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let decoder = lzma_rust2::XzReader::new(BufReader::new(reader), true);
    let archive = tar::Archive::new(decoder);
    filter::unpack_tar_filtered(archive, output, opts)?;
    Ok(())
}

// ── Decompress to writer ─────────────────────────────────────────────────────

pub fn decompress_to_writer<W: std::io::Write>(
    input: &Utf8Path,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let archive = archive_from_reader(ArchiveFile::open(input, opts.progress)?);
    filter::extract_tar_to_writer(archive, writer, opts)
}

#[cfg(feature = "xz2")]
pub fn decompress_reader_to_writer<R: std::io::Read, W: std::io::Write>(
    reader: R,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let decoder = xz2::read::XzDecoder::new_multi_decoder(BufReader::new(reader));
    let archive = tar::Archive::new(decoder);
    filter::extract_tar_to_writer(archive, writer, opts)
}

#[cfg(not(feature = "xz2"))]
pub fn decompress_reader_to_writer<R: std::io::Read, W: std::io::Write>(
    reader: R,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let decoder = lzma_rust2::XzReader::new(BufReader::new(reader), true);
    let archive = tar::Archive::new(decoder);
    filter::extract_tar_to_writer(archive, writer, opts)
}

// ── Test ──────────────────────────────────────────────────────────────────────

pub fn test(input: &Utf8Path, progress: &dyn crate::progress::ProgressReport) -> Result<()> {
    let archive = archive_from_reader(ArchiveFile::open(input, progress)?);
    filter::verify_tar_entries(archive, progress)
}

// ── List ──────────────────────────────────────────────────────────────────────

pub fn list(input: &Utf8Path) -> Result<Vec<Entry>> {
    let archive = archive_from_reader(fs_err::File::open(input)?);
    filter::list_tar_entries(archive)
}

/// List entries from an arbitrary reader (e.g. stdin).
pub fn list_from_reader<R: std::io::Read>(reader: R) -> Result<Vec<Entry>> {
    let archive = archive_from_reader(reader);
    filter::list_tar_entries(archive)
}

/// Verify entries from an arbitrary reader (e.g. stdin).
pub fn test_from_reader<R: std::io::Read>(
    reader: R,
    progress: &dyn crate::progress::ProgressReport,
) -> Result<()> {
    let archive = archive_from_reader(reader);
    filter::verify_tar_entries(archive, progress)
}

// ── Info ──────────────────────────────────────────────────────────────────────

pub fn info(input: &Utf8Path) -> Result<ArchiveInfo> {
    let compressed_size = fs_err::metadata(input)?.len();

    let archive = archive_from_reader(fs_err::File::open(input)?);
    let (entry_count, total_uncompressed) = filter::count_tar_entries(archive)?;

    Ok(ArchiveInfo {
        format: "tar-xz",
        entry_count,
        total_uncompressed,
        compressed_size,
    })
}

/// Stream archive metadata from an arbitrary reader (e.g. stdin).
///
/// The reader is wrapped in a [`filter::CountingReader`] *before* the xz
/// decoder, so `compressed_size` reflects the raw compressed bytes consumed —
/// the stdin equivalent of stat'ing the file.
#[cfg(feature = "xz2")]
pub fn info_from_reader<R: std::io::Read>(reader: R) -> Result<ArchiveInfo> {
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counting = filter::CountingReader::new(reader, std::sync::Arc::clone(&counter));
    let decoder = xz2::read::XzDecoder::new_multi_decoder(BufReader::new(counting));
    let archive = tar::Archive::new(decoder);
    let (entry_count, total_uncompressed) = filter::count_tar_entries(archive)?;

    Ok(ArchiveInfo {
        format: "tar-xz",
        entry_count,
        total_uncompressed,
        compressed_size: counter.load(std::sync::atomic::Ordering::Relaxed),
    })
}

/// Stream archive metadata from an arbitrary reader (e.g. stdin).
///
/// The reader is wrapped in a [`filter::CountingReader`] *before* the xz
/// decoder, so `compressed_size` reflects the raw compressed bytes consumed —
/// the stdin equivalent of stat'ing the file.
#[cfg(not(feature = "xz2"))]
pub fn info_from_reader<R: std::io::Read>(reader: R) -> Result<ArchiveInfo> {
    let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let counting = filter::CountingReader::new(reader, std::sync::Arc::clone(&counter));
    let decoder = lzma_rust2::XzReader::new(BufReader::new(counting), true);
    let archive = tar::Archive::new(decoder);
    let (entry_count, total_uncompressed) = filter::count_tar_entries(archive)?;

    Ok(ArchiveInfo {
        format: "tar-xz",
        entry_count,
        total_uncompressed,
        compressed_size: counter.load(std::sync::atomic::Ordering::Relaxed),
    })
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Wrap a reader in a tar archive with streaming xz decompression.
#[cfg(feature = "xz2")]
fn archive_from_reader<R: std::io::Read>(
    reader: R,
) -> tar::Archive<xz2::read::XzDecoder<BufReader<R>>> {
    tar::Archive::new(xz2::read::XzDecoder::new_multi_decoder(BufReader::new(reader)))
}

#[cfg(not(feature = "xz2"))]
fn archive_from_reader<R: std::io::Read>(
    reader: R,
) -> tar::Archive<lzma_rust2::XzReader<BufReader<R>>> {
    tar::Archive::new(lzma_rust2::XzReader::new(BufReader::new(reader), true))
}
