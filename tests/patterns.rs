//! How the patterns given to `compress`, `decompress` and `remove` match entry
//! names, and what happens when a named path matches nothing.

mod helpers;

use std::process::{Command, Output};

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

fn rz(dir: &Utf8Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir)
        .args(args)
        .output()
}

fn rz_ok(dir: &Utf8Path, args: &[&str]) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let output = rz(dir, args)?;
    if !output.status.success() {
        return Err(format!("rz {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Assert that `rz` fails with a message that names `path`.
fn assert_no_match(dir: &Utf8Path, args: &[&str], path: &str) -> TestResult {
    let output = rz(dir, args)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "rz {args:?} succeeded");
    assert!(
        stderr.contains("no entry matches") && stderr.contains(path),
        "rz {args:?}: {stderr}"
    );
    Ok(())
}

/// `src/{keep.txt,target/out.o,deep/target/out.o}`
fn build_tree(tmp: &Utf8Path) -> std::io::Result<()> {
    for dir in ["src/target", "src/deep/target"] {
        fs_err::create_dir_all(tmp.join(dir))?;
        fs_err::write(tmp.join(dir).join("out.o"), b"object")?;
    }
    fs_err::write(tmp.join("src/keep.txt"), b"keep")
}

/// A tar whose names start with `./`, as `tar -cf x.tar .` writes them.
fn build_dot_tar(path: &Utf8Path) -> TestResult {
    let mut builder = tar::Builder::new(fs_err::File::create(path)?);
    for name in ["./f", "./sub/f", "./sub/g"] {
        let mut header = tar::Header::new_ustar();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(1);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append(&header, &b"x"[..])?;
    }
    builder.finish()?;
    Ok(())
}

const ARCHIVES: [&str; 5] = ["x.tar", "x.tar.gz", "x.tar.zst", "x.zip", "x.7z"];

#[test]
fn exclude_with_a_trailing_slash_matches_directories() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ARCHIVES {
        rz_ok(&tmp, &["c", "src", "-o", archive, "--exclude", "target/"])?;
        let names = rz_ok(&tmp, &["list", archive])?;
        assert!(names.iter().any(|n| n == "src/keep.txt"), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("target")), "{names:?}");
    }
    Ok(())
}

#[test]
fn exclude_matches_inside_the_current_directory() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    let src = tmp.join("src");
    for pattern in ["deep/target", "./deep/target", "deep/target/"] {
        let names = rz_ok(&src, &["c", ".", "-n", "--exclude", pattern])?;
        assert!(
            !names.iter().any(|n| n.contains("deep/target")),
            "{pattern}: {names:?}"
        );
        assert!(
            names.iter().any(|n| n == "./target/out.o"),
            "{pattern}: {names:?}"
        );
    }
    Ok(())
}

#[test]
fn decompress_accepts_a_directory_with_a_trailing_slash() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ARCHIVES {
        rz_ok(&tmp, &["c", "src", "-o", archive])?;
        let out = format!("out-{archive}");
        fs_err::create_dir(tmp.join(&out))?;
        rz_ok(&tmp, &["d", archive, "-o", &out, "src/deep/"])?;
        assert!(tmp.join(&out).join("src/deep/target/out.o").exists());
        assert!(!tmp.join(&out).join("src/keep.txt").exists());
    }
    Ok(())
}

#[test]
fn names_match_with_and_without_a_leading_dot() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_dot_tar(&tmp.join("dot.tar"))?;
    fs_err::create_dir(tmp.join("sub"))?;
    fs_err::write(tmp.join("sub/f"), b"x")?;
    rz_ok(&tmp, &["c", "sub", "-o", "plain.tar"])?;

    for archive in ["dot.tar", "plain.tar"] {
        for path in ["sub/f", "./sub/f"] {
            let names = rz_ok(&tmp, &["d", archive, "-n", path])?;
            assert_eq!(names, ["sub/f"], "{archive} {path}");
        }
    }
    Ok(())
}

/// `./f` is a path, so unlike a bare `f` it does not match at every depth.
#[test]
fn a_leading_dot_anchors_the_pattern() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_dot_tar(&tmp.join("dot.tar"))?;
    rz_ok(&tmp, &["rm", "dot.tar", "./f"])?;
    assert_eq!(rz_ok(&tmp, &["d", "dot.tar", "-n"])?, ["sub/f", "sub/g"]);
    Ok(())
}

#[test]
fn a_dot_selects_everything() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_dot_tar(&tmp.join("dot.tar"))?;
    for path in [".", "./"] {
        let names = rz_ok(&tmp, &["d", "dot.tar", "-n", path])?;
        assert_eq!(names, ["f", "sub/f", "sub/g"], "{path}");
    }
    Ok(())
}

#[test]
fn decompress_reports_a_path_that_is_not_in_the_archive() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ARCHIVES {
        rz_ok(&tmp, &["c", "src", "-o", archive])?;
        let out = format!("out-{archive}");
        fs_err::create_dir(tmp.join(&out))?;

        let paths = ["src/keep.txt", "missing.txt"];
        for mode in [&["-o", out.as_str()][..], &["-n"], &["-O"]] {
            let args = [&["d", archive][..], mode, &paths].concat();
            assert_no_match(&tmp, &args, "missing.txt")?;
        }
        // Everything that was found is still extracted.
        assert!(tmp.join(&out).join("src/keep.txt").exists(), "{archive}");
    }
    Ok(())
}

/// A path that is there but filtered out by another option was found.
#[test]
fn an_excluded_path_is_not_reported_as_missing() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    rz_ok(&tmp, &["c", "src", "-o", "x.tar"])?;
    let names = rz_ok(
        &tmp,
        &["d", "x.tar", "-n", "src/keep.txt", "--exclude", "*.txt"],
    )?;
    assert!(names.is_empty(), "{names:?}");
    Ok(())
}

/// `--include` is a filter, which may well match nothing.
#[test]
fn an_include_filter_may_match_nothing() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    rz_ok(&tmp, &["c", "src", "-o", "x.tar"])?;
    let names = rz_ok(&tmp, &["d", "x.tar", "-n", "--include", "*.rs"])?;
    assert!(names.is_empty(), "{names:?}");
    let names = rz_ok(
        &tmp,
        &["d", "x.tar", "-n", "--include", "*.txt", "src/target/out.o"],
    )?;
    assert_eq!(names, ["src/keep.txt", "src/target/out.o"]);
    Ok(())
}

#[test]
fn remove_leaves_the_archive_alone_when_a_pattern_matches_nothing() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_tree(&tmp)?;
    for archive in ["x.tar", "x.tar.gz", "x.zip"] {
        rz_ok(&tmp, &["c", "src", "-o", archive])?;
        let before = fs_err::read(tmp.join(archive))?;
        assert_no_match(
            &tmp,
            &["rm", archive, "src/keep.txt", "missing.txt"],
            "missing.txt",
        )?;
        assert!(
            before == fs_err::read(tmp.join(archive))?,
            "{archive} was changed"
        );
        rz_ok(&tmp, &["rm", archive, "src/deep/"])?;
        let names = rz_ok(&tmp, &["list", archive])?;
        assert!(!names.iter().any(|n| n.contains("deep")), "{names:?}");
        assert!(names.iter().any(|n| n == "src/keep.txt"), "{names:?}");
    }
    Ok(())
}
