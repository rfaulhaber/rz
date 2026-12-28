//! What the format modules report to a progress bar: how much of the archive
//! file they have read, and how much data came out of it.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use camino::{Utf8Path, Utf8PathBuf};
use globset::GlobSet;
use rz_archive::error::Result as RzResult;
use rz_archive::progress::ProgressReport;
use rz_archive::{CompressOpts, DecompressOpts, seven_z, tar, tar_gz, tar_xz, tar_zst, zip};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct Recorder {
    read: AtomicU64,
    processed: AtomicU64,
}

impl ProgressReport for Recorder {
    fn set_length(&self, _len: u64) {}
    fn inc(&self, n: u64) {
        self.processed.fetch_add(n, Relaxed);
    }
    fn inc_read(&self, n: u64) {
        self.read.fetch_add(n, Relaxed);
    }
    fn position(&self) -> u64 {
        self.processed.load(Relaxed)
    }
    fn set_entry(&self, _name: &str) {}
    fn finish(&self) {}
}

/// Data that shrinks to about a tenth: noise followed by zeros.
fn payload() -> Vec<u8> {
    let mut state = 1u32;
    let mut data: Vec<u8> = (0..200_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 24) as u8
        })
        .collect();
    data.resize(2_000_000, 0);
    data
}

type Compress = fn(&[Utf8PathBuf], &Utf8Path, &CompressOpts<'_>) -> RzResult<()>;
type Extract = fn(&Utf8Path, &Utf8Path, &DecompressOpts<'_>) -> RzResult<()>;
type ToWriter = fn(&Utf8Path, &mut std::io::Sink, &DecompressOpts<'_>) -> RzResult<()>;
type Verify = fn(&Utf8Path, &dyn ProgressReport) -> RzResult<()>;

#[test]
fn archive_bytes_and_extracted_bytes_are_reported_separately() -> TestResult {
    let guard = tempfile::tempdir()?;
    let tmp = Utf8PathBuf::try_from(guard.path().to_path_buf())?;
    let input = tmp.join("f");
    let payload = payload();
    fs_err::write(&input, &payload)?;

    let formats: &[(&str, Compress, Extract, ToWriter, Verify)] = &[
        ("tar", tar::compress, tar::decompress, tar::decompress_to_writer, tar::test),
        ("tar.gz", tar_gz::compress, tar_gz::decompress, tar_gz::decompress_to_writer, tar_gz::test),
        ("tar.zst", tar_zst::compress, tar_zst::decompress, tar_zst::decompress_to_writer, tar_zst::test),
        ("tar.xz", tar_xz::compress, tar_xz::decompress, tar_xz::decompress_to_writer, tar_xz::test),
        #[cfg(feature = "bzip2")]
        (
            "tar.bz2",
            rz_archive::tar_bz2::compress,
            rz_archive::tar_bz2::decompress,
            rz_archive::tar_bz2::decompress_to_writer,
            rz_archive::tar_bz2::test,
        ),
        ("zip", zip::compress, zip::decompress, zip::decompress_to_writer, |a, p| zip::test(a, None, p)),
        ("7z", seven_z::compress, seven_z::decompress, seven_z::decompress_to_writer, |a, p| {
            seven_z::test(a, None, p)
        }),
    ];
    for (name, compress, extract, to_writer, verify) in formats {
        let archive = tmp.join(format!("a.{name}"));
        compress(
            std::slice::from_ref(&input),
            &archive,
            &CompressOpts::new(None, GlobSet::empty()),
        )?;
        let size = fs_err::metadata(&archive)?.len();
        let out = tmp.join(format!("out.{name}"));
        fs_err::create_dir(&out)?;

        for operation in ["extract", "to_writer", "test"] {
            let recorder = Recorder::default();
            let opts = DecompressOpts {
                progress: &recorder,
                ..DecompressOpts::new(false, 0, GlobSet::empty(), GlobSet::empty())
            };
            match operation {
                "extract" => extract(&archive, &out, &opts)?,
                "to_writer" => to_writer(&archive, &mut std::io::sink(), &opts)?,
                _ => verify(&archive, &recorder)?,
            }
            assert_eq!(recorder.position(), payload.len() as u64, "{name}, {operation}");
            // Zip and 7z headers may be read twice or not at all.
            let read = recorder.read.load(Relaxed);
            assert!(
                read.abs_diff(size) < size / 50,
                "{name}, {operation}: read {read} of {size}"
            );
        }
    }
    Ok(())
}
