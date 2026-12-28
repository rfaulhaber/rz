//! Joining a directory with a path that starts at a root or names a drive gives
//! that path and drops the directory, so entries with such names would be
//! written outside of the output directory.

mod helpers;

use std::io::Write;
use std::process::Command;

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

#[cfg(not(windows))]
const NAMES: &[&str] = &["/rz-escape", "//rz-escape"];
#[cfg(windows)]
const NAMES: &[&str] = &[
    "/rz-escape",
    "//rz-escape",
    "\\rz-escape",
    "C:rz-escape",
    "C:/rz-escape",
    "./C:/rz-escape",
    "./C:rz-escape",
    "//server/share/rz-escape",
];

/// A tar entry with a name, or link target, that `tar::Builder` would refuse.
fn append_raw(
    builder: &mut tar::Builder<fs_err::File>,
    name: &str,
    link_target: Option<&str>,
) -> TestResult {
    let mut header = tar::Header::new_ustar();
    let old = header.as_old_mut();
    for (byte, field) in name.bytes().zip(old.name.iter_mut()) {
        *field = byte;
    }
    for (byte, field) in link_target
        .unwrap_or_default()
        .bytes()
        .zip(old.linkname.iter_mut())
    {
        *field = byte;
    }
    header.set_entry_type(match link_target {
        Some(_) => tar::EntryType::Link,
        None => tar::EntryType::Regular,
    });
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_size(0);
    header.set_cksum();
    builder.append(&header, std::io::empty())?;
    Ok(())
}

fn assert_rejected(dir: &Utf8Path, archive: &str, name: &str) -> TestResult {
    for args in [&["-o", "out"][..], &["-n"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_rz"))
            .current_dir(dir)
            .args(["decompress", archive])
            .args(args)
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{archive}: `{name}` was accepted");
        assert!(stderr.contains("traversal"), "{archive} `{name}`: {stderr}");
    }
    Ok(())
}

#[test]
fn entries_with_rooted_names_are_rejected() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    fs_err::create_dir(tmp.join("out"))?;
    for name in NAMES {
        let mut tar = tar::Builder::new(fs_err::File::create(tmp.join("a.tar"))?);
        append_raw(&mut tar, name, None)?;
        tar.finish()?;
        drop(tar);
        assert_rejected(&tmp, "a.tar", name)?;

        let mut zip = zip::ZipWriter::new(fs_err::File::create(tmp.join("a.zip"))?);
        zip.start_file(*name, zip::write::SimpleFileOptions::default())?;
        zip.write_all(b"x")?;
        zip.finish()?;
        assert_rejected(&tmp, "a.zip", name)?;

        let mut seven_z = sevenz_rust2::ArchiveWriter::create(tmp.join("a.7z").as_std_path())?;
        let entry = sevenz_rust2::ArchiveEntry::new_file(name);
        seven_z.push_archive_entry(entry, Some(&b"x"[..]))?;
        seven_z.finish()?;
        assert_rejected(&tmp, "a.7z", name)?;
    }
    Ok(())
}

#[test]
fn hard_links_to_rooted_names_are_rejected() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    fs_err::create_dir(tmp.join("out"))?;
    for name in NAMES {
        let mut tar = tar::Builder::new(fs_err::File::create(tmp.join("a.tar"))?);
        append_raw(&mut tar, "link", Some(name))?;
        tar.finish()?;
        drop(tar);

        let output = Command::new(env!("CARGO_BIN_EXE_rz"))
            .current_dir(&tmp)
            .args(["decompress", "a.tar", "-o", "out"])
            .output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "`{name}` was accepted");
        assert!(stderr.contains("traversal"), "`{name}`: {stderr}");
    }
    Ok(())
}
