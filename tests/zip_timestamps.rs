//! Zip timestamps: the DOS field holds local time in two-second steps, the
//! extended timestamp field holds UTC seconds.

#![cfg(unix)]

use std::io::Write as _;
use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use zip::write::SimpleFileOptions;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// 2017-07-14 02:40:01 UTC.  Odd, so the DOS field cannot hold it.
const T: i64 = 1_500_000_001;

/// Five hours behind UTC, without daylight saving time.
const WEST: &str = "WST5";
/// Five hours ahead of UTC.
const EAST: &str = "EST-5";
/// US Eastern time, four hours behind UTC in July.
const DST: &str = "EST5EDT,M3.2.0,M11.1.0";

fn temp_dir() -> Result<(tempfile::TempDir, Utf8PathBuf), Box<dyn std::error::Error>> {
    let guard = tempfile::tempdir()?;
    let path = Utf8PathBuf::try_from(guard.path().to_path_buf())?;
    Ok((guard, path))
}

fn run(
    dir: &Utf8Path,
    tz: &str,
    args: &[&str],
) -> Result<std::process::Output, Box<dyn std::error::Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir.as_std_path())
        .env("TZ", tz)
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(out)
}

fn write_at(path: &Utf8Path, content: &str, secs: i64) -> TestResult {
    fs_err::write(path, content)?;
    let t = filetime::FileTime::from_unix_time(secs, 0);
    filetime::set_file_mtime(path.as_std_path(), t)?;
    Ok(())
}

fn listed_mtime(dir: &Utf8Path, tz: &str, archive: &str) -> Result<u64, Box<dyn std::error::Error>> {
    let out = run(dir, tz, &["list", "--json", archive])?;
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout)?;
    Ok(rows
        .first()
        .and_then(|r| r["mtime"].as_u64())
        .ok_or("no mtime")?)
}

/// The DOS field of the first entry as (day, hour, minute, second).
fn dos_time(archive: &Utf8Path) -> Result<(u8, u8, u8, u8), Box<dyn std::error::Error>> {
    let mut zip = zip::ZipArchive::new(fs_err::File::open(archive)?)?;
    let dt = zip.by_index(0)?.last_modified().ok_or("no DOS time")?;
    Ok((dt.day(), dt.hour(), dt.minute(), dt.second()))
}

/// A zip as written by a tool that stores only the DOS field.
fn dos_only_zip(path: &Utf8Path, hour: u8) -> TestResult {
    let mut zip = zip::ZipWriter::new(fs_err::File::create(path)?);
    let dt = zip::DateTime::from_date_and_time(2017, 7, 14, hour, 40, 0)?;
    zip.start_file("a.txt", SimpleFileOptions::default().last_modified_time(dt))?;
    zip.write_all(b"old")?;
    zip.finish()?;
    Ok(())
}

fn content(archive: &Utf8Path) -> Result<String, Box<dyn std::error::Error>> {
    let mut zip = zip::ZipArchive::new(fs_err::File::open(archive)?)?;
    Ok(std::io::read_to_string(zip.by_name("a.txt")?)?)
}

#[test]
fn mtimes_are_exact_and_independent_of_the_time_zone() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "x", T)?;
    run(&tmp, WEST, &["compress", "a.txt", "-o", "a.zip"])?;
    assert_eq!(listed_mtime(&tmp, WEST, "a.zip")?, T as u64);
    assert_eq!(listed_mtime(&tmp, EAST, "a.zip")?, T as u64);
    Ok(())
}

#[test]
fn symlink_mtimes_are_exact() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    std::os::unix::fs::symlink("target", tmp.join("link"))?;
    let t = filetime::FileTime::from_unix_time(T, 0);
    filetime::set_symlink_file_times(tmp.join("link").as_std_path(), t, t)?;
    run(&tmp, WEST, &["compress", "link", "-o", "a.zip"])?;
    assert_eq!(listed_mtime(&tmp, EAST, "a.zip")?, T as u64);
    Ok(())
}

#[test]
fn the_dos_field_holds_local_time() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "x", T)?;
    for (tz, expected) in [
        (WEST, (13, 21, 40, 0)),
        (EAST, (14, 7, 40, 0)),
        (DST, (13, 22, 40, 0)),
    ] {
        let archive = tmp.join(format!("{}.zip", expected.1));
        run(&tmp, tz, &["compress", "a.txt", "-o", archive.as_str()])?;
        assert_eq!(dos_time(&archive)?, expected, "TZ={tz}");
    }
    Ok(())
}

#[test]
fn a_lone_dos_field_is_read_as_local_time() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    dos_only_zip(&tmp.join("a.zip"), 12)?;
    let noon_utc = 1_500_036_000; // 2017-07-14 12:40:00 UTC
    assert_eq!(listed_mtime(&tmp, "UTC0", "a.zip")?, noon_utc);
    assert_eq!(listed_mtime(&tmp, WEST, "a.zip")?, noon_utc + 5 * 3600);
    assert_eq!(listed_mtime(&tmp, EAST, "a.zip")?, noon_utc - 5 * 3600);
    assert_eq!(listed_mtime(&tmp, DST, "a.zip")?, noon_utc + 4 * 3600);
    Ok(())
}

/// East of UTC, local time read as UTC lies in the future and hides the edit.
#[test]
fn update_sees_edits_to_files_from_another_tools_zip() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    dos_only_zip(&tmp.join("a.zip"), 7)?; // T, five hours ahead of UTC
    write_at(&tmp.join("a.txt"), "new", T + 3600)?;
    run(&tmp, EAST, &["update", "a.zip", "a.txt"])?;
    assert_eq!(content(&tmp.join("a.zip"))?, "new");
    Ok(())
}

#[test]
fn update_leaves_unchanged_files_alone() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "x", T)?;
    run(&tmp, WEST, &["compress", "a.txt", "-o", "own.zip"])?;
    dos_only_zip(&tmp.join("other.zip"), 2)?;
    for (archive, tz) in [("own.zip", WEST), ("other.zip", "UTC0")] {
        let before = fs_err::read(tmp.join(archive))?;
        run(&tmp, tz, &["update", archive, "a.txt"])?;
        assert!(before == fs_err::read(tmp.join(archive))?, "{archive} was rewritten");
    }
    Ok(())
}

#[test]
fn update_sees_an_edit_one_second_later() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "old", T - 1)?;
    run(&tmp, WEST, &["compress", "a.txt", "-o", "a.zip"])?;
    write_at(&tmp.join("a.txt"), "new", T)?;
    run(&tmp, WEST, &["update", "a.zip", "a.txt"])?;
    assert_eq!(content(&tmp.join("a.zip"))?, "new");
    Ok(())
}

#[test]
fn rewriting_an_archive_keeps_exact_mtimes() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "x", T)?;
    write_at(&tmp.join("b.txt"), "x", T)?;
    run(&tmp, WEST, &["compress", "a.txt", "-o", "a.zip"])?;
    run(&tmp, WEST, &["append", "a.zip", "b.txt"])?;
    assert_eq!(listed_mtime(&tmp, EAST, "a.zip")?, T as u64);
    run(&tmp, WEST, &["remove", "a.zip", "b.txt"])?;
    assert_eq!(listed_mtime(&tmp, EAST, "a.zip")?, T as u64);
    Ok(())
}

/// The extended field is a signed 32-bit number to most readers.
#[test]
fn times_after_2038_are_left_to_the_dos_field() -> TestResult {
    const Y2050: i64 = 2_540_000_000;
    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("a.txt"), "x", Y2050)?;
    run(&tmp, WEST, &["compress", "a.txt", "-o", "a.zip"])?;
    assert_eq!(listed_mtime(&tmp, WEST, "a.zip")?, Y2050 as u64);
    let mut zip = zip::ZipArchive::new(fs_err::File::open(tmp.join("a.zip"))?)?;
    assert_eq!(zip.by_index(0)?.extra_data_fields().count(), 0);
    Ok(())
}

fn mtime(path: &Utf8Path) -> Result<i64, Box<dyn std::error::Error>> {
    let meta = fs_err::symlink_metadata(path)?;
    Ok(filetime::FileTime::from_last_modification_time(&meta).unix_seconds())
}

#[test]
fn extraction_restores_mtimes() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    fs_err::create_dir_all(tmp.join("d/sub"))?;
    write_at(&tmp.join("d/sub/f"), "x", T)?;
    std::os::unix::fs::symlink("sub/f", tmp.join("d/link"))?;
    let link_time = filetime::FileTime::from_unix_time(T + 10, 0);
    filetime::set_symlink_file_times(tmp.join("d/link"), link_time, link_time)?;
    for (dir, secs) in [("d/sub", T + 20), ("d", T + 30)] {
        filetime::set_file_mtime(tmp.join(dir), filetime::FileTime::from_unix_time(secs, 0))?;
    }
    run(&tmp, WEST, &["compress", "d", "-o", "a.zip"])?;

    run(&tmp, EAST, &["decompress", "a.zip", "-o", "out"])?;

    for (path, secs) in [("d/sub/f", T), ("d/link", T + 10), ("d/sub", T + 20), ("d", T + 30)] {
        assert_eq!(mtime(&tmp.join("out").join(path))?, secs, "{path}");
    }
    Ok(())
}

#[test]
fn extraction_restores_the_mtime_of_a_read_only_file() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let (_guard, tmp) = temp_dir()?;
    write_at(&tmp.join("f"), "x", T)?;
    fs_err::set_permissions(tmp.join("f"), std::fs::Permissions::from_mode(0o444))?;
    run(&tmp, WEST, &["compress", "f", "-o", "a.zip"])?;
    run(&tmp, WEST, &["decompress", "a.zip", "-o", "out"])?;
    assert_eq!(mtime(&tmp.join("out/f"))?, T);
    Ok(())
}

#[test]
fn extraction_reads_a_lone_dos_field_as_local_time() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    dos_only_zip(&tmp.join("a.zip"), 2)?;
    run(&tmp, WEST, &["decompress", "a.zip", "-o", "out"])?;
    // 02:40:00 five hours behind UTC.
    assert_eq!(mtime(&tmp.join("out/a.txt"))?, T - 1 + 5 * 3600);
    Ok(())
}

/// Without a usable time in the archive, "now" says more than 1970 would.
#[test]
fn extraction_leaves_the_mtime_alone_when_none_is_recorded() -> TestResult {
    let (_guard, tmp) = temp_dir()?;
    dos_only_zip(&tmp.join("a.zip"), 2)?;
    // Zero out the date in the local and central headers: month and day 0.
    let mut bytes = fs_err::read(tmp.join("a.zip"))?;
    for (signature, date_at) in [(b"PK\x03\x04", 12), (b"PK\x01\x02", 14)] {
        let start = bytes
            .windows(4)
            .position(|w| w == signature)
            .ok_or("no header")?;
        bytes[start + date_at..start + date_at + 2].fill(0);
    }
    fs_err::write(tmp.join("a.zip"), bytes)?;
    run(&tmp, WEST, &["decompress", "a.zip", "-o", "out"])?;
    assert!(mtime(&tmp.join("out/a.txt"))? > T);
    Ok(())
}
