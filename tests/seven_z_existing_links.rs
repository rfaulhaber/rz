//! Symlinks that already exist where a 7z entry's name points must not stop
//! commands that never write there, nor an extraction that replaces them.

#![cfg(unix)]

use std::process::{Command, Output};

use camino::{Utf8Path, Utf8PathBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn run(dir: &Utf8Path, args: &[&str]) -> Result<Output, Box<dyn std::error::Error>> {
    let out = Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir.as_std_path())
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(out)
}

/// A directory with `a.7z`, holding `a.txt` and `link -> a.txt`, and with both
/// names taken by symlinks.
fn setup() -> Result<(tempfile::TempDir, Utf8PathBuf), Box<dyn std::error::Error>> {
    let guard = tempfile::tempdir()?;
    let tmp = Utf8PathBuf::try_from(guard.path().to_path_buf())?;
    let src = tmp.join("src");
    fs_err::create_dir(&src)?;
    fs_err::write(src.join("a.txt"), "archived")?;
    std::os::unix::fs::symlink("a.txt", src.join("link"))?;
    run(&src, &["compress", "a.txt", "link", "-o", "../a.7z"])?;
    fs_err::write(tmp.join("elsewhere"), "untouched")?;
    std::os::unix::fs::symlink("elsewhere", tmp.join("a.txt"))?;
    std::os::unix::fs::symlink("elsewhere", tmp.join("link"))?;
    Ok((guard, tmp))
}

#[test]
fn test_ignores_links_in_the_current_directory() -> TestResult {
    let (_guard, tmp) = setup()?;
    run(&tmp, &["test", "a.7z"])?;
    Ok(())
}

#[test]
fn extraction_to_stdout_ignores_links_in_the_current_directory() -> TestResult {
    let (_guard, tmp) = setup()?;
    let out = run(&tmp, &["decompress", "a.7z", "-O", "a.txt"])?;
    assert_eq!(out.stdout, b"archived");
    Ok(())
}

#[test]
fn force_replaces_links() -> TestResult {
    let (_guard, tmp) = setup()?;
    run(&tmp, &["decompress", "a.7z", "-o", ".", "-F"])?;
    assert!(!fs_err::symlink_metadata(tmp.join("a.txt"))?.is_symlink());
    assert_eq!(fs_err::read_to_string(tmp.join("a.txt"))?, "archived");
    assert_eq!(fs_err::read_link(tmp.join("link"))?.to_str(), Some("a.txt"));
    assert_eq!(fs_err::read_to_string(tmp.join("elsewhere"))?, "untouched");
    Ok(())
}
