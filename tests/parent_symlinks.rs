//! Symlinks whose target contains `..`: common in real trees, stored exactly as
//! written, and extracted only when they stay inside the output directory.

#![cfg(unix)]

mod helpers;

use std::process::Command;

use camino::{Utf8Path, Utf8PathBuf};
use globset::GlobSet;
use helpers::*;
use rz_archive::cmd::Format;
use rz_archive::modify::{self, AppendMode};
use rz_archive::{CompressOpts, DecompressOpts};

fn harnesses() -> [FormatHarness; 4] {
    [TAR, TAR_GZ, ZIP, SEVEN_Z]
}

/// `node_modules/.bin/cli -> ../pkg/cli.js`
fn build_npm_tree(root: &Utf8Path) -> std::io::Result<()> {
    fs_err::create_dir_all(root.join(".bin"))?;
    fs_err::create_dir_all(root.join("pkg"))?;
    fs_err::write(root.join("pkg/cli.js"), b"cli")?;
    std::os::unix::fs::symlink("../pkg/cli.js", root.join(".bin/cli"))
}

fn target_of(link: &Utf8Path) -> std::io::Result<String> {
    Ok(fs_err::read_link(link)?.to_string_lossy().into_owned())
}

#[test]
fn links_to_a_sibling_directory_survive_a_round_trip() -> TestResult {
    for h in harnesses() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("node_modules");
        build_npm_tree(&tree)?;
        let archive = tmp.join(format!("a{}", h.ext));
        (h.compress)(&[tree], &archive, &default_compress_opts(None))?;
        let out = tmp.join("out");
        fs_err::create_dir(&out)?;
        (h.decompress)(&archive, &out, &default_decompress_opts())
            .map_err(|e| format!("{}: {e}", h.ext))?;
        let link = out.join("node_modules/.bin/cli");
        assert_eq!(target_of(&link)?, "../pkg/cli.js", "{}", h.ext);
        assert_eq!(fs_err::read(&link)?, b"cli", "{}", h.ext);
    }
    Ok(())
}

#[test]
fn zip_stores_link_targets_as_written() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let targets = ["/etc/hostname", "../up", "./here", "a//b"];
    let mut links: Vec<Utf8PathBuf> = Vec::new();
    for (i, target) in targets.iter().enumerate() {
        let link = tmp.join(format!("link{i}"));
        std::os::unix::fs::symlink(target, &link)?;
        links.push(link);
    }
    let stored = |archive: &Utf8Path| -> Result<Vec<Option<String>>, rz_archive::error::Error> {
        let mut entries = rz_archive::zip::list(archive)?;
        entries.retain(|e| e.path.as_str().starts_with("link"));
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(entries.into_iter().map(|e| e.link_target).collect())
    };
    let expected: Vec<_> = targets.iter().map(|t| Some((*t).to_owned())).collect();

    let compressed = tmp.join("a.zip");
    rz_archive::zip::compress(&links, &compressed, &default_compress_opts(None))?;
    assert_eq!(stored(&compressed)?, expected);

    let seed = tmp.join("seed.txt");
    fs_err::write(&seed, b"seed")?;
    let appended = tmp.join("b.zip");
    let opts = CompressOpts::new(None, GlobSet::empty());
    rz_archive::zip::compress(&[seed], &appended, &opts)?;
    modify::append(&appended, Format::Zip, &links, AppendMode::Append, &opts)?;
    assert_eq!(stored(&appended)?, expected);
    Ok(())
}

#[test]
fn convert_keeps_links_to_a_sibling_directory() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_npm_tree(&tmp.join("node_modules"))?;
    for args in [
        &["c", "node_modules", "-o", "a.tar.gz"][..],
        &["convert", "a.tar.gz", "-o", "b.zip"][..],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_rz"))
            .current_dir(&tmp)
            .args(args)
            .output()?;
        assert!(out.status.success(), "{out:?}");
    }
    let entries = rz_archive::zip::list(&tmp.join("b.zip"))?;
    let link = entries.iter().find(|e| e.path.as_str().ends_with("cli"));
    assert_eq!(
        link.and_then(|e| e.link_target.as_deref()),
        Some("../pkg/cli.js")
    );
    Ok(())
}

/// Stripping moves a link closer to the root, which changes what it may reach.
#[test]
fn stripped_links_are_checked_where_they_end_up() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("node_modules");
    build_npm_tree(&tree)?;
    let archive = tmp.join("a.tar");
    rz_archive::tar::compress(&[tree], &archive, &default_compress_opts(None))?;

    let strip = |n| DecompressOpts::new(false, n, GlobSet::empty(), GlobSet::empty());
    let one = tmp.join("one");
    rz_archive::tar::decompress(&archive, &one, &strip(1))?;
    assert_eq!(fs_err::read(one.join(".bin/cli"))?, b"cli");
    assert!(rz_archive::tar::decompress(&archive, &tmp.join("two"), &strip(2)).is_err());
    Ok(())
}

#[test]
fn dry_run_agrees_with_extraction() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_npm_tree(&tmp.join("node_modules"))?;
    let rz = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_rz"))
            .current_dir(&tmp)
            .args(args)
            .output()
    };
    assert!(rz(&["c", "node_modules", "-o", "a.tar"])?.status.success());
    assert!(rz(&["d", "-n", "a.tar"])?.status.success());
    assert!(!rz(&["d", "-n", "--strip-components", "2", "a.tar"])?.status.success());
    Ok(())
}

// ── Escapes ──────────────────────────────────────────────────────────────────

enum Item {
    Symlink(&'static str, &'static str),
    HardLink(&'static str, &'static str),
}
use Item::{HardLink, Symlink};

/// Write `items` in order, exactly as given.
fn craft(h: &FormatHarness, path: &Utf8Path, items: &[Item]) -> TestResult {
    let file = fs_err::File::create(path)?;
    match h.format_name {
        "tar" => {
            let mut builder = tar::Builder::new(file);
            for item in items {
                let (kind, name, target) = match item {
                    Symlink(n, t) => (tar::EntryType::Symlink, n, t),
                    HardLink(n, t) => (tar::EntryType::Link, n, t),
                };
                let mut header = tar::Header::new_gnu();
                header.set_entry_type(kind);
                header.set_size(0);
                header.set_mode(0o777);
                builder.append_link(&mut header, name, target)?;
            }
            builder.finish()?;
        }
        "zip" => {
            let mut writer = zip::ZipWriter::new(file);
            for item in items {
                if let Symlink(name, target) = item {
                    let opts = zip::write::SimpleFileOptions::default();
                    writer.add_symlink(*name, *target, opts)?;
                }
            }
            writer.finish()?;
        }
        "7z" => {
            let mut writer = sevenz_rust2::ArchiveWriter::new(file.into_parts().0)?;
            for item in items {
                if let Symlink(name, target) = item {
                    let mut entry = sevenz_rust2::ArchiveEntry::new_file(name);
                    entry.has_windows_attributes = true;
                    entry.windows_attributes = 0x8000 | (0o120_777 << 16);
                    writer.push_archive_entry(entry, Some(target.as_bytes()))?;
                }
            }
            writer.finish()?;
        }
        other => return Err(format!("cannot craft {other}").into()),
    }
    Ok(())
}

fn assert_rejected(harnesses: &[FormatHarness], items: &[Item], last: &str) -> TestResult {
    for h in harnesses {
        let (_guard, tmp) = temp_utf8_dir()?;
        let archive = tmp.join(format!("evil{}", h.ext));
        craft(h, &archive, items)?;
        let out = tmp.join("nested/out");
        fs_err::create_dir_all(&out)?;
        let res = (h.decompress)(&archive, &out, &default_decompress_opts());
        assert!(
            matches!(res, Err(rz_archive::error::Error::PathTraversal(_))),
            "{}: {res:?}",
            h.ext
        );
        assert!(
            fs_err::symlink_metadata(out.join(last)).is_err(),
            "{}: {last} was created",
            h.ext
        );
    }
    Ok(())
}

#[test]
fn links_out_of_the_output_directory_are_rejected() -> TestResult {
    assert_rejected(&[TAR, ZIP, SEVEN_Z], &[Symlink("a/x", "../../v")], "a/x")
}

/// `a/b/up` leads to the output directory, so what looks three levels deep is
/// really at the top.
#[test]
fn links_created_through_another_link_are_checked_at_their_real_depth() -> TestResult {
    assert_rejected(
        &[TAR, ZIP, SEVEN_Z],
        &[Symlink("a/b/up", "../.."), Symlink("a/b/up/x", "../../v")],
        "x",
    )
}

/// `q/r/../..` is the output directory only while `q` is a real directory, and
/// a later entry decides that.
#[test]
fn parent_components_after_a_name_are_rejected() -> TestResult {
    assert_rejected(
        &[TAR, ZIP, SEVEN_Z],
        &[Symlink("x", "q/r/../../v"), Symlink("q", ".")],
        "x",
    )
}

/// A hard link to a symlink is the same symlink in another directory.
#[test]
fn hard_links_cannot_move_a_symlink_towards_the_root() -> TestResult {
    assert_rejected(
        &[TAR],
        &[Symlink("a/b/x", "../../v"), HardLink("x", "a/b/x")],
        "x",
    )
}
