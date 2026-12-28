//! `--follow-symlinks` on links that lead back to a directory being archived.

#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::process::{Command, Output};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rz(dir: &tempfile::TempDir, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir.path())
        .args(args)
        .output()
}

fn names(output: &Output) -> Vec<String> {
    let mut names: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|name| name.trim_end_matches('/').to_owned())
        .collect();
    names.sort();
    names
}

/// `d/sub/up` leads to `d` and `d/sub/self` to `d/sub`.  `d/twin` also leads to
/// `d/sub`, but from outside it, so it is no cycle.
fn cyclic_tree(dir: &tempfile::TempDir) -> std::io::Result<()> {
    let root = dir.path();
    fs_err::create_dir_all(root.join("d/sub"))?;
    fs_err::write(root.join("d/sub/f"), "x")?;
    symlink("..", root.join("d/sub/up"))?;
    symlink(".", root.join("d/sub/self"))?;
    symlink("sub", root.join("d/twin"))
}

#[test]
fn links_that_close_a_cycle_are_skipped() -> TestResult {
    let tmp = tempfile::tempdir()?;
    cyclic_tree(&tmp)?;
    let expected = ["d", "d/sub", "d/sub/f", "d/twin", "d/twin/f"];

    for walk in [&[][..], &["--exclude-vcs-ignores"]] {
        for archive in ["a.tar", "a.zip", "a.7z"] {
            let args = [&["compress", "-H", "d", "-o", archive], walk].concat();
            let out = rz(&tmp, &args)?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(out.status.success(), "{args:?}: {stderr}");
            for link in ["d/sub/up", "d/sub/self", "d/twin/up", "d/twin/self"] {
                let lines = stderr.lines().filter(|l| l.contains(&format!("`{link}`")));
                assert_eq!(lines.count(), 1, "{link}, {args:?}: {stderr}");
            }
            assert_eq!(names(&rz(&tmp, &["list", archive])?), expected, "{args:?}");
        }
        let preview = [&["compress", "-H", "-n", "d"], walk].concat();
        assert_eq!(names(&rz(&tmp, &preview)?), expected, "{preview:?}");
    }
    Ok(())
}

#[test]
fn append_skips_links_that_close_a_cycle() -> TestResult {
    let tmp = tempfile::tempdir()?;
    cyclic_tree(&tmp)?;
    fs_err::write(tmp.path().join("first"), "x")?;
    for archive in ["a.tar", "a.zip"] {
        rz(&tmp, &["compress", "first", "-o", archive])?;
        let out = rz(&tmp, &["append", "-H", archive, "d"])?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let listed = names(&rz(&tmp, &["list", archive])?);
        assert!(listed.contains(&"d/twin/f".to_owned()), "{archive}: {listed:?}");
        assert!(!listed.contains(&"d/sub/up".to_owned()), "{archive}: {listed:?}");
    }
    Ok(())
}
