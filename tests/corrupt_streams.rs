//! A tar ends at its zero blocks, before the compressed stream around it does.
//! Every reader has to carry on to the end of that stream, because the
//! checksums that expose a damaged archive are stored there.

mod helpers;

use camino::Utf8Path;
use globset::GlobSet;
use helpers::*;
use rz_archive::cmd::Format;
use rz_archive::modify::{self, AppendMode};
use rz_archive::progress::NoProgress;
use rz_archive::{CompressOpts, tar_gz, tar_xz, tar_zst};

type TestFn = fn(
    &Utf8Path,
    &dyn rz_archive::progress::ProgressReport,
) -> rz_archive::error::Result<()>;

struct Case {
    harness: FormatHarness,
    test: TestFn,
    format: Format,
    /// Distance from the end of the file to a byte that only the trailing
    /// integrity data covers.
    trailer_byte: usize,
}

fn cases() -> Vec<Case> {
    vec![
        Case {
            harness: TAR_GZ,
            test: tar_gz::test,
            format: Format::TarGz,
            // CRC32 of the uncompressed data.
            trailer_byte: 8,
        },
        Case {
            harness: TAR_XZ,
            test: tar_xz::test,
            format: Format::TarXz,
            // CRC32 of the stream footer.
            trailer_byte: 12,
        },
        Case {
            harness: TAR_ZST,
            test: tar_zst::test,
            format: Format::TarZst,
            // XXH64 content checksum.
            trailer_byte: 1,
        },
        #[cfg(feature = "bzip2")]
        Case {
            harness: TAR_BZ2,
            test: rz_archive::tar_bz2::test,
            format: Format::TarBz2,
            // Combined CRC, clear of the final byte's padding bits.
            trailer_byte: 2,
        },
    ]
}

fn flip_byte_from_end(path: &Utf8Path, distance: usize) -> std::io::Result<()> {
    let mut bytes = fs_err::read(path)?;
    let at = bytes.len() - distance;
    bytes[at] ^= 0xff;
    fs_err::write(path, bytes)
}

#[test]
fn intact_archives_pass() -> TestResult {
    for case in cases() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let archive = tmp.join(format!("a{}", case.harness.ext));
        (case.harness.compress)(&[tree], &archive, &default_compress_opts(None))?;
        (case.test)(&archive, &NoProgress)?;
    }
    Ok(())
}

#[test]
fn corrupt_trailer_is_reported_by_every_reader() -> TestResult {
    for case in cases() {
        let ext = case.harness.ext;
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let archive = tmp.join(format!("a{ext}"));
        (case.harness.compress)(&[tree], &archive, &default_compress_opts(None))?;
        flip_byte_from_end(&archive, case.trailer_byte)?;

        assert!((case.test)(&archive, &NoProgress).is_err(), "test {ext}");
        assert!((case.harness.list)(&archive).is_err(), "list {ext}");
        assert!((case.harness.info)(&archive).is_err(), "info {ext}");
        let out = tmp.join("out");
        fs_err::create_dir(&out)?;
        assert!(
            (case.harness.decompress)(&archive, &out, &default_decompress_opts()).is_err(),
            "decompress {ext}"
        );
    }
    Ok(())
}

#[test]
fn corrupt_trailer_is_reported_when_extracting_to_a_writer() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    build_file_tree(&tree)?;
    let archive = tmp.join("a.tar.gz");
    tar_gz::compress(&[tree], &archive, &default_compress_opts(None))?;
    flip_byte_from_end(&archive, 8)?;

    let mut sink = Vec::new();
    let res = tar_gz::decompress_to_writer(&archive, &mut sink, &default_decompress_opts());
    assert!(res.is_err());
    Ok(())
}

/// Rewriting a damaged archive would give the damage a fresh, valid checksum.
#[test]
fn modify_refuses_a_corrupt_archive_and_leaves_it_alone() -> TestResult {
    for case in cases() {
        let ext = case.harness.ext;
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let extra = tmp.join("extra.txt");
        fs_err::write(&extra, b"extra")?;
        let archive = tmp.join(format!("a{ext}"));
        (case.harness.compress)(&[tree], &archive, &default_compress_opts(None))?;
        flip_byte_from_end(&archive, case.trailer_byte)?;
        let before = fs_err::read(&archive)?;

        let opts = CompressOpts::new(None, GlobSet::empty());
        for mode in [AppendMode::Append, AppendMode::Update] {
            let res = modify::append(
                &archive,
                case.format,
                std::slice::from_ref(&extra),
                mode,
                &opts,
            );
            assert!(res.is_err(), "append/update {ext}");
        }
        let res = modify::remove(&archive, case.format, &["hello.txt".to_owned()], None);
        assert!(res.is_err(), "remove {ext}");
        assert_eq!(fs_err::read(&archive)?, before, "archive changed: {ext}");
    }
    Ok(())
}

/// A stream cut off exactly between two entries looks like an archive without
/// an end marker, which is legal for plain tar. The decoder's own error has to
/// win, or the rewrite drops everything past the cut.
#[test]
fn modify_refuses_a_truncated_gzip_stream() -> TestResult {
    use std::io::Write;

    let (_guard, tmp) = temp_utf8_dir()?;
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(512);
    header.set_mode(0o644);
    builder.append_data(&mut header, "first.txt", &[b'x'; 512][..])?;
    let full = builder.into_inner()?;

    // One header and one data block, flushed so that both decode, with neither
    // the final deflate block nor the gzip trailer.
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&full[..1024])?;
    enc.flush()?;
    let truncated = enc.get_ref().clone();

    let archive = tmp.join("a.tar.gz");
    fs_err::write(&archive, &truncated)?;
    let extra = tmp.join("extra.txt");
    fs_err::write(&extra, b"extra")?;

    let opts = CompressOpts::new(None, GlobSet::empty());
    let res = modify::append(&archive, Format::TarGz, &[extra], AppendMode::Append, &opts);
    assert!(res.is_err());
    assert_eq!(fs_err::read(&archive)?, truncated);
    Ok(())
}

/// Tape-style tools pad gzip files with zero blocks, and gzip(1) ignores them.
#[test]
fn zero_padding_after_gzip_is_accepted() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    build_file_tree(&tree)?;
    let archive = tmp.join("a.tar.gz");
    tar_gz::compress(&[tree], &archive, &default_compress_opts(None))?;
    let mut bytes = fs_err::read(&archive)?;
    bytes.resize(bytes.len() + 10_240, 0);
    fs_err::write(&archive, bytes)?;

    tar_gz::test(&archive, &NoProgress)?;
    assert!(!tar_gz::list(&archive)?.is_empty());
    Ok(())
}

/// Offset of every zstd frame in an archive written by rz, which emits one
/// frame per 1 MiB of tar.
fn zstd_frame_offsets(bytes: &[u8]) -> Vec<usize> {
    const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    (0..bytes.len().saturating_sub(3))
        .filter(|&i| bytes[i..i + 4] == MAGIC)
        .collect()
}

/// An archive of three highly compressible files that spans several frames.
fn multi_frame_archive(tmp: &Utf8Path) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let tree = tmp.join("tree");
    fs_err::create_dir(&tree)?;
    for name in ["a", "b", "c"] {
        fs_err::write(tree.join(name), vec![name.as_bytes()[0]; 1_500_000])?;
    }
    let archive = tmp.join("a.tar.zst");
    tar_zst::compress(&[tree], &archive, &default_compress_opts(None))?;
    let bytes = fs_err::read(&archive)?;
    assert!(zstd_frame_offsets(&bytes).len() >= 3);
    Ok(bytes)
}

/// When a frame boundary falls between two entries, nothing in the tar layer
/// notices that the rest is missing.
#[test]
fn corrupt_zstd_frame_header_does_not_end_the_archive() -> TestResult {
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};

    let (_guard, tmp) = temp_utf8_dir()?;
    let mut builder = tar::Builder::new(Vec::new());
    for name in ["first.txt", "second.txt"] {
        let mut header = tar::Header::new_gnu();
        header.set_size(512);
        header.set_mode(0o644);
        builder.append_data(&mut header, name, &[b'x'; 512][..])?;
    }
    let full = builder.into_inner()?;
    let mut bytes = compress_to_vec(&full[..1024], CompressionLevel::Fastest);
    let mut second = compress_to_vec(&full[1024..], CompressionLevel::Fastest);
    second[0] ^= 0xff;
    bytes.extend_from_slice(&second);

    let archive = tmp.join("a.tar.zst");
    fs_err::write(&archive, bytes)?;

    assert!(tar_zst::test(&archive, &NoProgress).is_err());
    assert!(tar_zst::list(&archive).is_err());
    Ok(())
}

#[test]
fn zstd_skippable_frames_are_skipped() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let bytes = multi_frame_archive(&tmp)?;
    let archive = tmp.join("a.tar.zst");
    let expected = tar_zst::list(&archive)?.len();

    let mut skippable = 0x184D_2A53u32.to_le_bytes().to_vec();
    skippable.extend_from_slice(&5u32.to_le_bytes());
    skippable.extend_from_slice(b"hello");

    let second = zstd_frame_offsets(&bytes)[1];
    for at in [0, second, bytes.len()] {
        let mut spliced = bytes[..at].to_vec();
        spliced.extend_from_slice(&skippable);
        spliced.extend_from_slice(&bytes[at..]);
        fs_err::write(&archive, spliced)?;
        tar_zst::test(&archive, &NoProgress)?;
        assert_eq!(tar_zst::list(&archive)?.len(), expected, "spliced at {at}");
    }
    Ok(())
}
