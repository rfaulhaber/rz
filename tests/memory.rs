//! Compressing must not need memory in proportion to the size of the input.

#![cfg(target_os = "linux")]

mod helpers;

use std::io::Write;
use std::process::{Command, Stdio};

use camino::Utf8Path;
use helpers::*;

const INPUT_SIZE: u64 = 96 * 1024 * 1024;

/// Above what two threads need, and below the size of the input.
const PEAK_LIMIT: u64 = 80 * 1024 * 1024;

/// Run `rz` with two threads and return its peak memory use in bytes.
#[allow(clippy::zombie_processes)] // reaped by wait4
fn peak_memory(dir: &Utf8Path, args: &[&str]) -> Result<u64, Box<dyn std::error::Error>> {
    let child = Command::new(env!("CARGO_BIN_EXE_rz"))
        .args(["--threads", "2"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;

    let mut status = 0;
    // SAFETY: every field of `rusage` is an integer, for which zero is valid.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let pid = libc::pid_t::try_from(child.id())?;
    // SAFETY: both pointers are valid for the call, and nothing else waits for
    // this child.
    let waited = unsafe { libc::wait4(pid, &mut status, 0, &mut usage) };
    if waited != pid {
        return Err(std::io::Error::last_os_error().into());
    }
    if status != 0 {
        return Err(format!("rz {args:?} failed with wait status {status}").into());
    }
    Ok(u64::try_from(usage.ru_maxrss)? * 1024)
}

/// A directory with a large and a small file.  The large one is not sparse,
/// because tar leaves out holes.
fn large_input() -> Result<tempfile::TempDir, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
    // Written piece by piece, because a child process starts out with the peak
    // memory of its parent.
    let mut large = fs_err::File::create(root.join("large"))?;
    let piece = b"The quick brown fox jumps over the lazy dog.\n".repeat(20_000);
    let mut written = 0;
    while written < INPUT_SIZE {
        large.write_all(&piece)?;
        written += piece.len() as u64;
    }
    fs_err::write(root.join("small"), "small")?;
    Ok(dir)
}

fn assert_compress_is_bounded(ext: &str, args: &[&str]) -> TestResult {
    let dir = large_input()?;
    let root = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
    let archive = format!("a.{ext}");
    let peak = peak_memory(root, &[&["compress", "large", "-o", &archive], args].concat())?;
    assert!(peak < PEAK_LIMIT, "{ext}: peak of {peak} bytes");
    Ok(())
}

fn assert_append_is_bounded(ext: &str) -> TestResult {
    let dir = large_input()?;
    let root = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
    let archive = format!("a.{ext}");
    peak_memory(root, &["compress", "large", "-o", &archive])?;
    let peak = peak_memory(root, &["append", &archive, "small"])?;
    assert!(peak < PEAK_LIMIT, "{ext}: peak of {peak} bytes");
    Ok(())
}

#[test]
fn compress_tar_gz() -> TestResult {
    assert_compress_is_bounded("tar.gz", &[])
}

#[test]
fn compress_tar_zst() -> TestResult {
    assert_compress_is_bounded("tar.zst", &[])
}

#[test]
fn compress_zip() -> TestResult {
    assert_compress_is_bounded("zip", &[])
}

/// The default level needs more than the limit for its match finder alone.
#[test]
fn compress_tar_xz() -> TestResult {
    assert_compress_is_bounded("tar.xz", &["--level", "1"])
}

#[test]
fn compress_seven_z() -> TestResult {
    assert_compress_is_bounded("7z", &["--level", "1"])
}

#[test]
fn append_tar_gz() -> TestResult {
    assert_append_is_bounded("tar.gz")
}

#[test]
fn append_tar_zst() -> TestResult {
    assert_append_is_bounded("tar.zst")
}
