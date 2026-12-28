//! Inputs are stored under their own file name, so two inputs from different
//! directories can end up with the same one.

mod helpers;

use std::process::{Command, Output};
use std::time::{Duration, UNIX_EPOCH};

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

fn rz(dir: &Utf8Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir)
        .args(args)
        .output()
}

fn build_tree(tmp: &Utf8Path) -> std::io::Result<()> {
    for dir in ["p", "q"] {
        fs_err::create_dir_all(tmp.join(dir).join("src"))?;
        fs_err::write(tmp.join(dir).join("main.rs"), dir)?;
        fs_err::write(tmp.join(dir).join("src/lib.rs"), dir)?;
    }
    Ok(())
}

fn assert_collision(output: &Output, first: &str, second: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "succeeded");
    assert!(
        stderr.contains(first) && stderr.contains(second) && stderr.contains("both"),
        "{stderr}"
    );
}

const ARCHIVES: [&str; 5] = ["x.tar", "x.tar.gz", "x.tar.zst", "x.zip", "x.7z"];

#[test]
fn compress_rejects_inputs_with_the_same_name() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ARCHIVES {
        for (first, second) in [("p/main.rs", "q/main.rs"), ("p/src", "q/src/")] {
            let output = rz(&tmp, &["c", first, second, "-o", archive])?;
            assert_collision(&output, first, second);
            assert!(!tmp.join(archive).exists());

            let output = rz(&tmp, &["c", first, second, "-o", archive, "-n"])?;
            assert_collision(&output, first, second);
        }
    }
    Ok(())
}

#[test]
fn append_rejects_inputs_with_the_same_name() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ["x.tar", "x.tar.gz", "x.zip"] {
        assert!(
            rz(&tmp, &["c", "p/src", "-o", archive])?.status.success(),
            "{archive}"
        );
        let before = fs_err::read(tmp.join(archive))?;
        for command in ["append", "update"] {
            let output = rz(&tmp, &[command, archive, "p/main.rs", "q/main.rs"])?;
            assert_collision(&output, "p/main.rs", "q/main.rs");
        }
        assert!(before == fs_err::read(tmp.join(archive))?);
    }
    Ok(())
}

#[test]
fn an_excluded_input_does_not_collide() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let output = rz(
        &tmp,
        &["c", "p/main.rs", "q/main.rs", "p/src", "-o", "x.tar", "--exclude", "main.rs"],
    )?;
    assert!(output.status.success());
    Ok(())
}

/// `rz c * main.rs` names one file twice.
#[test]
fn an_input_given_twice_is_stored_once() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ARCHIVES {
        let output = rz(
            &tmp,
            &["c", "p/main.rs", "./p/main.rs", "p/src", "q/../p/src/", "-o", archive],
        )?;
        assert!(
            output.status.success(),
            "{archive}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let list = rz(&tmp, &["list", archive])?;
        let list = String::from_utf8(list.stdout)?;
        for name in ["main.rs", "src/lib.rs"] {
            assert_eq!(list.lines().filter(|l| *l == name).count(), 1, "{list}");
        }
    }
    Ok(())
}

/// A symlink and the file it points to are different inputs.
#[cfg(unix)]
#[test]
fn a_symlink_does_not_count_as_its_target() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    fs_err::create_dir(tmp.join("links"))?;
    fs_err::os::unix::fs::symlink("../p/main.rs", tmp.join("links/main.rs"))?;
    let output = rz(&tmp, &["c", "p/main.rs", "links/main.rs", "-o", "x.tar"])?;
    assert_collision(&output, "p/main.rs", "links/main.rs");
    Ok(())
}

/// What is in `.` is stored without a directory in front, so it ends up beside
/// the other inputs.
#[test]
fn the_contents_of_the_current_directory_collide_with_other_inputs() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let dir = tmp.join("p");
    for archive in ARCHIVES {
        let archive = format!("../{archive}");
        for (inside, other) in [("./main.rs", "../q/main.rs"), ("./src", "../q/src")] {
            for inputs in [[".", other], [other, "./"]] {
                for dry_run in [&[][..], &["-n"]] {
                    let args = [&["c"], &inputs[..], &["-o", &archive], dry_run].concat();
                    assert_collision(&rz(&dir, &args)?, inside, other);
                    assert!(!dir.join(&archive).exists());
                }
            }
        }
    }
    Ok(())
}

#[test]
fn append_rejects_inputs_that_collide_with_the_current_directory() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let dir = tmp.join("p");
    fs_err::write(tmp.join("other"), "")?;
    for archive in ["../x.tar", "../x.tar.gz", "../x.zip"] {
        assert!(rz(&dir, &["c", "../other", "-o", archive])?.status.success());
        for command in ["append", "update"] {
            let output = rz(&dir, &[command, archive, ".", "../q/main.rs"])?;
            assert_collision(&output, "./main.rs", "../q/main.rs");
        }
    }
    Ok(())
}

/// `rz c . main.rs` names one file twice.
#[test]
fn an_input_inside_the_current_directory_is_stored_once() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let dir = tmp.join("p");
    for archive in ARCHIVES {
        let archive = format!("../{archive}");
        let output = rz(&dir, &["c", "main.rs", ".", "src/", "-o", &archive])?;
        assert!(output.status.success(), "{archive}");
        let list = String::from_utf8(rz(&dir, &["list", &archive])?.stdout)?;
        for name in ["main.rs", "src/lib.rs"] {
            let count = list
                .lines()
                .filter(|l| l.trim_start_matches("./") == name)
                .count();
            assert_eq!(count, 1, "{archive}: {list}");
        }
    }
    Ok(())
}

/// Only what is really stored from the current directory can collide.
#[test]
fn files_left_out_of_the_current_directory_do_not_collide() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let dir = tmp.join("p");
    fs_err::write(dir.join(".gitignore"), "main.rs\n")?;
    fs_err::write(tmp.join("q/only.rs"), "q")?;
    fs_err::OpenOptions::new()
        .write(true)
        .open(dir.join("main.rs"))?
        .file()
        .set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))?;

    for (input, options) in [
        ("../q/only.rs", &[][..]),
        ("../q/main.rs", &["--no-recursion"]),
        ("../q/main.rs", &["--exclude-vcs-ignores"]),
        ("main.rs", &["--exclude-vcs-ignores"]),
        ("../q/main.rs", &["--newer-than", "2020-01-01"]),
    ] {
        let args = [&["c", ".", input, "-n", "-o", "../x.tar"], options].concat();
        let output = rz(&dir, &args)?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let name = input.trim_start_matches("../q/");
        let stdout = String::from_utf8(output.stdout)?;
        assert_eq!(
            stdout.lines().filter(|l| l.ends_with(name)).count(),
            1,
            "{args:?}: {stdout}"
        );
    }
    Ok(())
}
