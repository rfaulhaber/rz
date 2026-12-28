//! The same input must give the same archive on every machine, however many
//! threads compress it.

mod helpers;

use std::process::Command;

use camino::Utf8Path;
use helpers::*;

/// Many small files and two large ones, with little repetition, so that every
/// format has several blocks or files to share out.
fn build_input(dir: &Utf8Path) -> TestResult {
    let mut state = 1u32;
    let mut text = |len: usize| {
        let mut text = String::new();
        while text.len() < len {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            text.push_str(&format!("line {} of {}\n", state >> 20, state >> 26));
        }
        text
    };
    let input = dir.join("input");
    for i in 0..300 {
        let sub = input.join(format!("sub{}", i / 50));
        fs_err::create_dir_all(sub.join("empty"))?;
        fs_err::write(sub.join(format!("{i}.txt")), text(i * 40))?;
    }
    fs_err::write(input.join("large"), text(3 << 20))?;
    fs_err::write(input.join("sub3/large"), text(2 << 20))?;
    Ok(())
}

fn compress(dir: &Utf8Path, ext: &str, threads: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let archive = format!("{threads}.{ext}");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rz"));
    cmd.args(["--threads", threads, "compress", "input", "-o", &archive])
        .current_dir(dir);
    if ext != "tar.zst" {
        cmd.args(["--level", "1"]);
    }
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    Ok(fs_err::read(dir.join(archive))?)
}

fn assert_independent_of_threads(ext: &str) -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_input(&tmp)?;
    assert!(
        compress(&tmp, ext, "1")? == compress(&tmp, ext, "4")?,
        "{ext} depends on the number of threads",
    );

    let out = Command::new(env!("CARGO_BIN_EXE_rz"))
        .args(["decompress", &format!("4.{ext}"), "-o", "out"])
        .current_dir(&tmp)
        .output()?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_trees_match(&tmp.join("input"), &tmp.join("out/input"))
}

#[test]
fn tar_gz() -> TestResult {
    assert_independent_of_threads("tar.gz")
}

#[test]
fn tar_zst() -> TestResult {
    assert_independent_of_threads("tar.zst")
}

#[test]
fn tar_xz() -> TestResult {
    assert_independent_of_threads("tar.xz")
}

#[test]
fn zip() -> TestResult {
    assert_independent_of_threads("zip")
}

#[test]
fn seven_z() -> TestResult {
    assert_independent_of_threads("7z")
}
