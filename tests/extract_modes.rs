//! Zip and 7z extraction apply the modes an archive records the way the tar
//! formats do: limited to `0o777` and masked by the umask, or exactly under
//! `-P`.
#![cfg(unix)]

mod helpers;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output};

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

const FORMATS: [&str; 2] = ["zip", "7z"];

/// Run `rz` in `cwd` under umask 022.
fn rz(cwd: &Utf8Path, args: &[&str]) -> AnyResult<Output> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rz"));
    cmd.args(args).current_dir(cwd.as_std_path());
    // SAFETY: umask(2) is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::umask(0o022);
            Ok(())
        });
    }
    Ok(cmd.output()?)
}

fn rz_ok(cwd: &Utf8Path, args: &[&str]) -> TestResult {
    let out = rz(cwd, args)?;
    if !out.status.success() {
        return Err(format!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(())
}

fn chmod(path: &Utf8Path, mode: u32) -> TestResult {
    Ok(fs_err::set_permissions(
        path,
        std::fs::Permissions::from_mode(mode),
    )?)
}

fn mode_of(path: &Utf8Path) -> AnyResult<u32> {
    Ok(fs_err::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

/// Archive a tree of files and directories with distinctive modes as `a.zip`
/// and `a.7z`.
fn build_archives(tmp: &Utf8Path) -> TestResult {
    let tree = tmp.join("t");
    for dir in ["private", "read-only", "sticky"] {
        fs_err::create_dir_all(tree.join(dir))?;
        fs_err::write(tree.join(dir).join("child"), "child")?;
        chmod(&tree.join(dir).join("child"), 0o644)?;
    }
    for (name, mode) in [
        ("secret", 0o600),
        ("script", 0o755),
        ("open", 0o777),
        ("fixed", 0o444),
    ] {
        fs_err::write(tree.join(name), name)?;
        chmod(&tree.join(name), mode)?;
    }
    chmod(&tree.join("private"), 0o700)?;
    chmod(&tree.join("read-only"), 0o555)?;
    chmod(&tree.join("sticky"), 0o1777)?;
    for format in FORMATS {
        rz_ok(tmp, &["compress", "t", "-o", &format!("a.{format}")])?;
    }
    // Lets the temporary directory be deleted.
    chmod(&tree.join("read-only"), 0o755)
}

#[test]
fn recorded_modes_apply_with_the_umask() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp)?;
    for format in FORMATS {
        let out = tmp.join(format!("out-{format}"));
        rz_ok(&tmp, &["decompress", &format!("a.{format}"), "-o", out.as_str()])?;
        let read_only = mode_of(&out.join("t/read-only"))?;
        chmod(&out.join("t/read-only"), 0o755)?;
        assert_eq!(read_only, 0o555, "{format}: read-only directory");
        for (name, expected) in [
            ("secret", 0o600),
            ("script", 0o755),
            ("open", 0o755),
            ("fixed", 0o444),
            ("private", 0o700),
            ("sticky", 0o755),
        ] {
            assert_eq!(mode_of(&out.join("t").join(name))?, expected, "{format}: {name}");
        }
    }
    Ok(())
}

#[test]
fn preserve_permissions_restores_recorded_modes_exactly() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp)?;
    for format in FORMATS {
        let out = tmp.join(format!("out-{format}"));
        rz_ok(&tmp, &["decompress", &format!("a.{format}"), "-P", "-o", out.as_str()])?;
        chmod(&out.join("t/read-only"), 0o755)?;
        for (name, expected) in [("open", 0o777), ("secret", 0o600)] {
            assert_eq!(mode_of(&out.join("t").join(name))?, expected, "{format}: {name}");
        }
        // `rz` stores the bits above 0o777 in 7z archives only.
        if format == "7z" {
            assert_eq!(mode_of(&out.join("t/sticky"))?, 0o1777);
        }
    }
    Ok(())
}

#[test]
fn force_replaces_existing_files_and_their_modes() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp)?;
    for format in FORMATS {
        let archive = format!("a.{format}");
        let out = tmp.join(format!("out-{format}"));
        fs_err::create_dir_all(out.join("t"))?;
        for (name, mode) in [("fixed", 0o444), ("secret", 0o644)] {
            fs_err::write(out.join("t").join(name), "old")?;
            chmod(&out.join("t").join(name), mode)?;
        }
        rz_ok(
            &tmp,
            &["decompress", &archive, "-F", "-o", out.as_str(), "t/fixed", "t/secret"],
        )?;
        assert_eq!(fs_err::read_to_string(out.join("t/fixed"))?, "fixed", "{format}");
        assert_eq!(fs_err::read_to_string(out.join("t/secret"))?, "secret", "{format}");
        assert_eq!(mode_of(&out.join("t/secret"))?, 0o600, "{format}");
    }
    Ok(())
}

/// chmod follows symlinks, so a directory entry whose name is already taken by
/// a link must not change the directory the link points to.
#[test]
fn directory_modes_are_not_applied_through_a_symlink() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp)?;
    let elsewhere = tmp.join("elsewhere");
    fs_err::create_dir(&elsewhere)?;
    chmod(&elsewhere, 0o755)?;
    for format in FORMATS {
        let out = tmp.join(format!("out-{format}"));
        fs_err::create_dir_all(out.join("t"))?;
        std::os::unix::fs::symlink(&elsewhere, out.join("t/private"))?;
        rz_ok(
            &tmp,
            &["decompress", &format!("a.{format}"), "-F", "-P", "-o", out.as_str(), "t/private"],
        )?;
        assert_eq!(mode_of(&elsewhere)?, 0o755, "{format}");
    }
    Ok(())
}

#[test]
fn a_failed_extraction_still_restricts_private_directories() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp)?;
    for format in FORMATS {
        let out = tmp.join(format!("out-{format}"));
        fs_err::create_dir_all(out.join("t/private"))?;
        chmod(&out.join("t/private"), 0o755)?;
        // Any entry whose name is taken stops an extraction without --force.
        for name in ["fixed", "open", "script", "secret", "sticky"] {
            fs_err::write(out.join("t").join(name), "in the way")?;
        }
        let result = rz(&tmp, &["decompress", &format!("a.{format}"), "-o", out.as_str()])?;
        assert!(!result.status.success(), "{format}: extraction should fail");
        assert_eq!(mode_of(&out.join("t/private"))?, 0o700, "{format}");
        let _ = chmod(&out.join("t/read-only"), 0o755);
    }
    Ok(())
}

/// Some tools mark an entry as Unix but record only DOS attributes, leaving a
/// mode of 0 that must not become the file's mode.
#[test]
fn a_zip_entry_without_a_recorded_mode_gets_the_default() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    fs_err::write(tmp.join("f"), "content")?;
    rz_ok(&tmp, &["compress", "f", "-o", "a.zip"])?;

    let mut bytes = fs_err::read(tmp.join("a.zip"))?;
    let central = bytes
        .windows(4)
        .position(|w| w == b"PK\x01\x02")
        .ok_or("no central directory header")?;
    // External attributes: only the DOS "archive" bit.
    bytes[central + 38..central + 42].copy_from_slice(&0x20u32.to_le_bytes());
    fs_err::write(tmp.join("a.zip"), bytes)?;

    for extra in [&[][..], &["-P"][..]] {
        let out = tmp.join(format!("out{}", extra.len()));
        let mut args = vec!["decompress", "a.zip", "-o", out.as_str()];
        args.extend(extra);
        rz_ok(&tmp, &args)?;
        assert_eq!(mode_of(&out.join("f"))?, 0o644, "{extra:?}");
    }
    Ok(())
}
