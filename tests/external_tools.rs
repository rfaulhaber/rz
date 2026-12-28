//! Compares `rz` with the usual command-line tools, in both directions.
//!
//! Tests that read `rz` output with `rz` cannot notice a mistake that the
//! reader and the writer share.
//!
//! A test whose tool is not installed is skipped, unless `RZ_REQUIRE_TOOLS` is
//! set.  CI and the Nix build set it, so that nothing is skipped there.

#![cfg(unix)]

mod helpers;

use std::collections::BTreeMap;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, UNIX_EPOCH};

use camino::Utf8Path;
use helpers::*;

const PASSWORD: &str = "correct horse";

/// An even second, because zip's basic timestamps have two-second steps.
const MTIME: u64 = 1_600_000_000;

/// Symlinks in the test tree, as name and target.  The slices differ in what
/// the extracting tool accepts: recent 7-Zip refuses every target with a `..`,
/// `rz` refuses those that leave the output directory, and so does the `unzip`
/// that comes with macOS.
const LINKS: [(&str, &str); 4] = [
    ("link", "hello.txt"),
    ("sub/up", "../hello.txt"),
    ("absolute", "/etc/hostname"),
    ("sub/outside", "../../elsewhere"),
];
const LINKS_FOR_RZ: &[(&str, &str)] = LINKS.split_at(2).0;
const LINKS_FOR_UNZIP: &[(&str, &str)] = if cfg!(target_os = "macos") {
    LINKS_FOR_RZ
} else {
    &LINKS
};
const LINKS_FOR_7ZIP: &[(&str, &str)] = LINKS.split_at(1).0;

fn rz(dir: &Utf8Path) -> Command {
    command(env!("CARGO_BIN_EXE_rz"), dir)
}

fn command(program: &str, dir: &Utf8Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(dir).stdin(Stdio::null());
    // Without this, `tar` on macOS stores extended attributes as extra files.
    cmd.env("COPYFILE_DISABLE", "1");
    cmd
}

/// Whether every one of `tools` can be started.
fn have(tools: &[&str]) -> Result<bool, Box<dyn std::error::Error>> {
    for tool in tools {
        let started = Command::new(tool)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        match started {
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if std::env::var_os("RZ_REQUIRE_TOOLS").is_some() {
                    return Err(format!("`{tool}` is not installed").into());
                }
                writeln!(std::io::stderr(), "skipped: `{tool}` is not installed")?;
                return Ok(false);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(true)
}

fn run(cmd: &mut Command) -> Result<Output, Box<dyn std::error::Error>> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "{cmd:?} failed with {}\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        )
        .into());
    }
    Ok(out)
}

fn set_mtime(path: &Utf8Path, secs: u64) -> TestResult {
    let file = fs_err::OpenOptions::new().write(true).open(path)?;
    file.file()
        .set_modified(UNIX_EPOCH + Duration::from_secs(secs))?;
    Ok(())
}

/// Create `tree/` in `dir`: several modes, a file larger than one compression
/// block, an empty file, a name too long for a plain tar header, and `links`.
fn build_tree(dir: &Utf8Path, links: &[(&str, &str)]) -> TestResult {
    let tree = dir.join("tree");
    fs_err::create_dir_all(tree.join("sub/empty"))?;

    let mut state = 1u32;
    let large: Vec<u8> = (0..400_000)
        .map(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8 & 0x3f
        })
        .collect();
    let long_name = format!("sub/{}.txt", "n".repeat(150));
    let files: [(&str, &[u8], u32); 5] = [
        ("hello.txt", b"hello\n", 0o644),
        ("private.txt", b"private\n", 0o600),
        ("sub/run.sh", b"#!/bin/sh\n", 0o755),
        ("sub/empty.txt", b"", 0o644),
        (&long_name, &large, 0o644),
    ];
    for (name, content, mode) in files {
        let path = tree.join(name);
        fs_err::write(&path, content)?;
        fs_err::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        set_mtime(&path, MTIME)?;
    }

    for (name, target) in links {
        symlink(target, tree.join(name))?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Node {
    Dir,
    Link(String),
    File {
        content: Vec<u8>,
        mode: u32,
        mtime: Option<u64>,
    },
}

/// Everything below `root`.  `mtimes` is false for extractors that do not
/// restore modification times.
fn snapshot(
    root: &Utf8Path,
    mtimes: bool,
) -> Result<BTreeMap<String, Node>, Box<dyn std::error::Error>> {
    let mut nodes = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in dir.read_dir_utf8()? {
            let path = entry?.path().to_owned();
            let meta = fs_err::symlink_metadata(&path)?;
            let node = if meta.is_symlink() {
                Node::Link(path.read_link_utf8()?.into_string())
            } else if meta.is_dir() {
                pending.push(path.clone());
                Node::Dir
            } else {
                let mtime = match mtimes {
                    true => Some(meta.modified()?.duration_since(UNIX_EPOCH)?.as_secs()),
                    false => None,
                };
                Node::File {
                    content: fs_err::read(&path)?,
                    mode: meta.permissions().mode() & 0o777,
                    mtime,
                }
            };
            nodes.insert(path.strip_prefix(root)?.to_string(), node);
        }
    }
    Ok(nodes)
}

/// Compare `tree/` in the two directories, without printing file contents.
fn assert_same_tree(expected: &Utf8Path, actual: &Utf8Path, mtimes: bool) -> TestResult {
    let expected = snapshot(&expected.join("tree"), mtimes)?;
    let actual = snapshot(&actual.join("tree"), mtimes)?;
    let names = |nodes: &BTreeMap<String, Node>| nodes.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&expected), names(&actual));
    for (name, node) in &expected {
        assert!(
            actual.get(name) == Some(node),
            "`{name}` differs after extraction"
        );
    }
    Ok(())
}

/// The compressed tar formats, with the tool that handles each one.
fn compressed_tars() -> Vec<(&'static str, &'static str)> {
    let mut formats = vec![("tar.gz", "gzip"), ("tar.xz", "xz"), ("tar.zst", "zstd")];
    if cfg!(feature = "bzip2") {
        formats.push(("tar.bz2", "bzip2"));
    }
    formats
}

// ── Written by rz, read by another tool ──────────────────────────────────────

#[test]
fn tar_extracts_rz_archives() -> TestResult {
    for (ext, tool) in compressed_tars() {
        if !have(&["tar", tool])? {
            continue;
        }
        let (_guard, tmp) = temp_utf8_dir()?;
        build_tree(&tmp, &LINKS)?;
        let archive = format!("a.{ext}");
        run(rz(&tmp).args(["compress", "tree", "-o", &archive]))?;
        run(command(tool, &tmp).args(["-t", &archive]))?;

        // Decompressing separately needs no compression support in `tar`.
        let tar = run(command(tool, &tmp).args(["-dc", &archive]))?.stdout;
        fs_err::write(tmp.join("a.tar"), tar)?;
        let out = tmp.join("out");
        fs_err::create_dir(&out)?;
        run(command("tar", &out).args(["-xpf", "../a.tar"]))?;
        assert_same_tree(&tmp, &out, true)?;
    }
    Ok(())
}

#[test]
fn xz_finds_several_blocks_in_a_large_archive() -> TestResult {
    if !have(&["xz"])? {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let dir = Utf8Path::from_path(dir.path()).ok_or("temp dir is not UTF-8")?;
    fs_err::write(dir.join("large"), b"some text\n".repeat(300_000))?;
    // Level 0 has the smallest blocks.
    run(rz(dir).args(["compress", "large", "--level", "0", "-o", "a.tar.xz"]))?;

    let list = run(command("xz", dir).args(["--robot", "--list", "a.tar.xz"]))?;
    let list = String::from_utf8(list.stdout)?;
    let totals: Vec<&str> = list
        .lines()
        .find_map(|line| line.strip_prefix("totals\t"))
        .ok_or("xz printed no totals")?
        .split('\t')
        .collect();
    assert_eq!(totals[..2], ["1", "3"], "streams and blocks in:\n{list}");
    Ok(())
}

#[test]
fn unzip_extracts_rz_archives() -> TestResult {
    if !have(&["unzip"])? {
        return Ok(());
    }
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp, LINKS_FOR_UNZIP)?;
    run(rz(&tmp).args(["compress", "tree", "-o", "a.zip"]))?;
    run(command("unzip", &tmp).args(["-tq", "a.zip"]))?;
    run(command("unzip", &tmp).args(["-q", "a.zip", "-d", "out"]))?;
    assert_same_tree(&tmp, &tmp.join("out"), true)
}

#[test]
fn seven_zip_extracts_rz_archives() -> TestResult {
    if !have(&["7z"])? {
        return Ok(());
    }
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp, LINKS_FOR_7ZIP)?;
    run(rz(&tmp).args(["compress", "tree", "-o", "a.7z"]))?;
    run(command("7z", &tmp).args(["t", "a.7z"]))?;
    run(command("7z", &tmp).args(["x", "-oout", "a.7z"]))?;
    assert_same_tree(&tmp, &tmp.join("out"), true)
}

#[test]
fn seven_zip_decrypts_rz_archives() -> TestResult {
    if !have(&["7z"])? {
        return Ok(());
    }
    for ext in ["zip", "7z"] {
        let (_guard, tmp) = temp_utf8_dir()?;
        build_tree(&tmp, LINKS_FOR_7ZIP)?;
        let archive = format!("a.{ext}");
        run(rz(&tmp).args(["compress", "tree", "-o", &archive, "--password", PASSWORD]))?;

        let wrong = command("7z", &tmp)
            .args(["t", "-pwrong", &archive])
            .output()?;
        assert!(!wrong.status.success(), "{ext}: a wrong password worked");

        let password = format!("-p{PASSWORD}");
        run(command("7z", &tmp).args(["x", "-oout", &password, &archive]))?;
        assert_same_tree(&tmp, &tmp.join("out"), true)?;
    }
    Ok(())
}

// ── Written by another tool, read by rz ──────────────────────────────────────

#[test]
fn rz_extracts_tar_archives() -> TestResult {
    for (ext, tool) in compressed_tars() {
        if !have(&["tar", tool])? {
            continue;
        }
        let (_guard, tmp) = temp_utf8_dir()?;
        build_tree(&tmp, LINKS_FOR_RZ)?;
        run(command("tar", &tmp).args(["-cf", "a.tar", "tree"]))?;
        let packed = run(command(tool, &tmp).args(["-c", "a.tar"]))?.stdout;
        let archive = format!("a.{ext}");
        fs_err::write(tmp.join(&archive), packed)?;
        run(rz(&tmp).args(["test", &archive]))?;
        run(rz(&tmp).args(["decompress", &archive, "-o", "out"]))?;
        assert_same_tree(&tmp, &tmp.join("out"), true)?;
    }
    Ok(())
}

#[test]
fn rz_extracts_info_zip_archives() -> TestResult {
    if !have(&["zip"])? {
        return Ok(());
    }
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp, LINKS_FOR_RZ)?;
    run(command("zip", &tmp).args(["-qry", "a.zip", "tree"]))?;
    run(rz(&tmp).args(["test", "a.zip"]))?;
    run(rz(&tmp).args(["decompress", "a.zip", "-o", "out"]))?;
    assert_same_tree(&tmp, &tmp.join("out"), false)
}

#[test]
fn rz_extracts_seven_zip_archives() -> TestResult {
    if !have(&["7z"])? {
        return Ok(());
    }
    for password in [None, Some(PASSWORD)] {
        let (_guard, tmp) = temp_utf8_dir()?;
        build_tree(&tmp, LINKS_FOR_RZ)?;
        let mut pack = command("7z", &tmp);
        pack.args(["a", "-snl", "a.7z", "tree"]);
        let mut unpack = rz(&tmp);
        unpack.args(["decompress", "a.7z", "-o", "out"]);
        if let Some(password) = password {
            pack.arg(format!("-p{password}"));
            unpack.args(["--password", password]);
        }
        run(&mut pack)?;
        run(&mut unpack)?;
        assert_same_tree(&tmp, &tmp.join("out"), true)?;
    }
    Ok(())
}

// ── Agreement on damage and time zones ───────────────────────────────────────

/// Every damaged archive that the reference tool rejects must fail `rz test`.
#[test]
fn rz_rejects_damage_that_other_tools_reject() -> TestResult {
    for (ext, tool) in compressed_tars() {
        if !have(&[tool])? {
            continue;
        }
        let (_guard, tmp) = temp_utf8_dir()?;
        fs_err::write(tmp.join("f.txt"), "some text to damage\n".repeat(20))?;
        let archive = format!("a.{ext}");
        run(rz(&tmp).args(["compress", "f.txt", "-o", &archive]))?;
        let good = fs_err::read(tmp.join(&archive))?;

        // Every seventh byte reaches the header, the data and the trailer of
        // each format.  All of them would take too long in a debug build.
        let mut rejected = 0;
        for at in (0..good.len()).step_by(7) {
            let mut bad = good.clone();
            if let Some(byte) = bad.get_mut(at) {
                *byte ^= 0x10;
            }
            fs_err::write(tmp.join(&archive), bad)?;
            if command(tool, &tmp)
                .args(["-t", &archive])
                .output()?
                .status
                .success()
            {
                continue;
            }
            rejected += 1;
            let ours = rz(&tmp)
                .args(["test", &archive, "--format", &ext.replace('.', "-")])
                .output()?;
            assert!(
                !ours.status.success(),
                "{ext}: `rz test` accepts damage at byte {at} of {}, which `{tool} -t` rejects",
                good.len()
            );
        }
        assert!(
            rejected > 0,
            "{ext}: `{tool} -t` accepted every damaged file"
        );
    }
    Ok(())
}

/// Without extra fields a zip holds only local times, so `update` has to
/// convert them the way Info-ZIP does.  The zones are spelled out because a
/// zone name silently means UTC where no time zone database is installed.
#[test]
fn update_compares_times_with_info_zip_archives() -> TestResult {
    if !have(&["zip", "unzip"])? {
        return Ok(());
    }
    for (zone, mtime, expected) in [
        ("JST-9", MTIME + 3600, "new"),
        ("JST-9", MTIME - 3600, "old"),
        ("EST5", MTIME + 3600, "new"),
        ("EST5", MTIME - 3600, "old"),
    ] {
        let (_guard, tmp) = temp_utf8_dir()?;
        let file = tmp.join("f.txt");
        fs_err::write(&file, "old")?;
        set_mtime(&file, MTIME)?;
        run(command("zip", &tmp)
            .env("TZ", zone)
            .args(["-qX", "a.zip", "f.txt"]))?;

        fs_err::write(&file, "new")?;
        set_mtime(&file, mtime)?;
        run(rz(&tmp).env("TZ", zone).args(["update", "a.zip", "f.txt"]))?;
        let stored = run(command("unzip", &tmp).args(["-p", "a.zip", "f.txt"]))?.stdout;
        assert_eq!(
            String::from_utf8(stored)?,
            expected,
            "{zone}: file dated {mtime}, archived with {MTIME}"
        );
    }
    Ok(())
}
