//! `--ignore-failed-read` applies to everything that is read, not only to the
//! paths on the command line.

#![cfg(unix)]

use std::os::unix::fs::{PermissionsExt, symlink};
use std::process::{Command, Output};

use camino::{Utf8Path, Utf8PathBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rz(dir: &Utf8Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir)
        .args(args)
        .output()
}

fn chmod(path: &Utf8Path, mode: u32) -> std::io::Result<()> {
    fs_err::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

fn names(output: &Output) -> Vec<String> {
    let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|name| name.trim_end_matches('/').to_owned())
        .collect();
    names.sort();
    names
}

/// A tree with one of each kind of obstacle.  Unlocks everything on drop, so
/// that it can be deleted.
struct Tree {
    path: Utf8PathBuf,
    _guard: tempfile::TempDir,
}

impl Tree {
    fn new() -> Result<Self, Box<dyn std::error::Error>> {
        let guard = tempfile::tempdir()?;
        let tree = Self {
            path: Utf8PathBuf::try_from(guard.path().to_path_buf())?,
            _guard: guard,
        };
        let d = tree.path.join("d");
        for dir in ["locked", "unsearchable/sub"] {
            fs_err::create_dir_all(d.join(dir))?;
        }
        for file in ["a", "secret", "z", "locked/f", "unsearchable/f"] {
            fs_err::write(d.join(file), "x")?;
        }
        symlink("nowhere", d.join("dangling"))?;
        chmod(&d.join("secret"), 0)?;
        chmod(&d.join("locked"), 0)?;
        // Its files can be listed, but not looked at.
        chmod(&d.join("unsearchable"), 0o444)?;
        Ok(tree)
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        for path in ["d/secret", "d/locked", "d/unsearchable"] {
            let _ = chmod(&self.path.join(path), 0o755);
        }
    }
}

#[test]
fn unreadable_files_in_directories_are_skipped() -> TestResult {
    let tree = Tree::new()?;
    let unreadable = ["d/locked", "d/secret", "d/unsearchable/f", "d/unsearchable/sub"];

    for follow in [false, true] {
        let mut expected = vec!["d", "d/a", "d/unsearchable", "d/z"];
        if !follow {
            // The link itself is readable.  What it leads to is not.
            expected.insert(2, "d/dangling");
        }
        for walk in ["", "--exclude-vcs-ignores"] {
            let mut flags = vec!["--ignore-failed-read"];
            flags.extend(follow.then_some("-H"));
            flags.extend((!walk.is_empty()).then_some(walk));
            for archive in ["a.tar", "a.tar.gz", "a.zip", "a.7z"] {
                let args = [&["compress", "d", "-o", archive], &flags[..]].concat();
                let out = rz(&tree.path, &args)?;
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(out.status.success(), "{args:?}: {stderr}");
                for path in unreadable {
                    let lines = stderr.lines().filter(|l| l.contains(&format!("{path}`")));
                    assert_eq!(lines.count(), 1, "{path}, {args:?}: {stderr}");
                }
                assert_eq!(names(&rz(&tree.path, &["list", archive])?), expected, "{args:?}");
                assert!(rz(&tree.path, &["test", archive])?.status.success(), "{args:?}");
            }
            let preview = [&["compress", "-n", "d"], &flags[..]].concat();
            assert_eq!(names(&rz(&tree.path, &preview)?), expected, "{preview:?}");
        }
    }
    Ok(())
}

#[test]
fn without_the_flag_an_unreadable_file_stops_the_command() -> TestResult {
    let tree = Tree::new()?;
    for archive in ["a.tar", "a.zip", "a.7z"] {
        let out = rz(&tree.path, &["compress", "d", "-o", archive])?;
        assert!(!out.status.success(), "{archive}");
        assert!(!tree.path.join(archive).exists(), "{archive}");
    }
    Ok(())
}

#[test]
fn unreadable_inputs_are_skipped() -> TestResult {
    let tree = Tree::new()?;
    let args = ["compress", "d/secret", "d/locked", "d/a", "-o", "a.tar"];
    let out = rz(&tree.path, &[&args[..], &["--ignore-failed-read"]].concat())?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(names(&rz(&tree.path, &["list", "a.tar"])?), ["a"]);
    Ok(())
}

#[test]
fn nothing_but_unreadable_inputs_is_an_error() -> TestResult {
    let tree = Tree::new()?;
    let out = rz(
        &tree.path,
        &["compress", "d/secret", "d/locked", "-o", "a.tar", "--ignore-failed-read"],
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("no readable inputs"), "{stderr}");
    assert!(!tree.path.join("a.tar").exists());
    Ok(())
}
