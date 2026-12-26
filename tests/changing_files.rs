//! A tar header holds the size of an entry and comes before its data, so an
//! entry has to end up exactly that long even when the file does not.

#![cfg(target_os = "linux")]

mod helpers;

use camino::{Utf8Path, Utf8PathBuf};
use globset::GlobSet;
use helpers::*;
use rz_archive::CompressOpts;
use rz_archive::cmd::Format;
use rz_archive::modify::{self, AppendMode};

/// Reports a size of 0 and holds more than that.
const LONGER_THAN_STAT: &str = "/proc/version";
/// Reports a size of 4096 and holds less than that.
const SHORTER_THAN_STAT: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

fn assert_readable(archive: &Utf8Path, last: &str) -> TestResult {
    let entries = rz_archive::tar::list(archive)?;
    let names: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert_eq!(names.last(), Some(&last), "{names:?}");
    Ok(())
}

fn opts_with_and_without_overrides() -> [CompressOpts<'static>; 2] {
    let plain = CompressOpts::new(None, GlobSet::empty());
    let fixed = CompressOpts {
        fixed_mtime: Some(1),
        ..plain.clone()
    };
    [plain, fixed]
}

#[test]
fn a_file_longer_than_its_reported_size_does_not_corrupt_the_archive() -> TestResult {
    for opts in opts_with_and_without_overrides() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let after = tmp.join("after.txt");
        fs_err::write(&after, b"after")?;
        let archive = tmp.join("a.tar");
        rz_archive::tar::compress(&[LONGER_THAN_STAT.into(), after], &archive, &opts)?;
        assert_readable(&archive, "after.txt")?;
    }
    Ok(())
}

#[test]
fn a_file_shorter_than_its_reported_size_is_padded() -> TestResult {
    let source = Utf8PathBuf::from(SHORTER_THAN_STAT);
    if !source.exists() {
        return Ok(());
    }
    let content = fs_err::read(&source)?;
    for opts in opts_with_and_without_overrides() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let after = tmp.join("after.txt");
        fs_err::write(&after, b"after")?;
        let archive = tmp.join("a.tar");
        rz_archive::tar::compress(&[source.clone(), after], &archive, &opts)?;
        assert_readable(&archive, "after.txt")?;

        let out = tmp.join("out");
        rz_archive::tar::decompress(&archive, &out, &default_decompress_opts())?;
        let mut expected = content.clone();
        expected.resize(4096, 0);
        assert_eq!(fs_err::read(out.join("enabled"))?, expected);
    }
    Ok(())
}

#[test]
fn update_keeps_the_archive_readable_too() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let before = tmp.join("before.txt");
    let after = tmp.join("after.txt");
    fs_err::write(&before, b"before")?;
    fs_err::write(&after, b"after")?;
    let archive = tmp.join("a.tar");
    let opts = CompressOpts::new(None, GlobSet::empty());
    rz_archive::tar::compress(&[before], &archive, &opts)?;
    modify::append(
        &archive,
        Format::Tar,
        &[LONGER_THAN_STAT.into(), after],
        AppendMode::Update,
        &opts,
    )?;
    assert_readable(&archive, "after.txt")
}

/// Holes are stored as a sparse entry, which must survive the size handling.
#[test]
fn sparse_files_stay_sparse() -> TestResult {
    use std::io::{Seek, SeekFrom, Write};

    let (_guard, tmp) = temp_utf8_dir()?;
    let source = tmp.join("sparse.bin");
    let mut file = fs_err::File::create(&source)?;
    file.write_all(b"start")?;
    file.seek(SeekFrom::Start(8 * 1024 * 1024))?;
    file.write_all(b"end")?;
    drop(file);

    let archive = tmp.join("a.tar");
    rz_archive::tar::compress(std::slice::from_ref(&source), &archive, &default_compress_opts(None))?;
    assert!(fs_err::metadata(&archive)?.len() < 1024 * 1024);
    let out = tmp.join("out");
    rz_archive::tar::decompress(&archive, &out, &default_decompress_opts())?;
    assert_eq!(fs_err::read(out.join("sparse.bin"))?, fs_err::read(&source)?);
    Ok(())
}
