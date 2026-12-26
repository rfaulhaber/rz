//! Which `.gitignore` files `--exclude-vcs-ignores` takes into account.

mod helpers;

use std::process::Command;

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

type Names = Result<Vec<String>, Box<dyn std::error::Error>>;

/// The files `rz compress --exclude-vcs-ignores <input>` would store.
fn stored(cwd: &Utf8Path, input: &str) -> Names {
    let output = Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(cwd)
        .args(["compress", "--dry-run", "--exclude-vcs-ignores", input])
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into());
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .filter(|l| !l.ends_with('/') && !l.contains(".git"))
        .map(str::to_owned)
        .collect())
}

fn write(path: &Utf8Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs_err::create_dir_all(parent)?;
    }
    fs_err::write(path, content)
}

/// `repo/sub/{a.txt,b.log,only.tmp}` with rules in both directories.
fn build_repo(root: &Utf8Path) -> std::io::Result<()> {
    fs_err::create_dir_all(root.join(".git"))?;
    write(&root.join(".gitignore"), "*.log\n/sub/only.tmp\n")?;
    for name in ["a.txt", "b.log", "only.tmp"] {
        write(&root.join("sub").join(name), "x")?;
    }
    Ok(())
}

#[test]
fn a_subdirectory_follows_the_rules_of_its_repository() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let repo = tmp.join("repo");
    build_repo(&repo)?;

    let absolute = repo.join("sub");
    assert_eq!(stored(&tmp, absolute.as_str())?, ["sub/a.txt"]);
    assert_eq!(stored(&tmp, "repo/sub")?, ["sub/a.txt"]);
    assert_eq!(stored(&repo, "./sub")?, ["sub/a.txt"]);
    assert_eq!(stored(&repo.join("sub"), ".")?, ["./a.txt"]);
    Ok(())
}

#[test]
fn rules_apply_outside_a_repository() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    write(&tmp.join("dir/.gitignore"), "*.log\n")?;
    write(&tmp.join("dir/a.txt"), "x")?;
    write(&tmp.join("dir/deep/b.log"), "x")?;
    assert_eq!(stored(&tmp, "dir")?, ["dir/a.txt"]);
    Ok(())
}

/// Git never looks above the top of a repository.  A home directory kept in git
/// often has a `.gitignore` that ignores everything.
#[test]
fn rules_above_the_repository_are_not_read() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_repo(&tmp.join("repo"))?;
    write(&tmp.join(".gitignore"), "*\n")?;
    assert_eq!(stored(&tmp, "repo/sub")?, ["sub/a.txt"]);
    assert_eq!(
        stored(&tmp, "repo")?,
        ["repo/sub/a.txt"],
        "the repository itself"
    );
    Ok(())
}

/// Without a repository nothing says where to stop, so only the input counts.
#[test]
fn rules_above_an_input_outside_a_repository_are_not_read() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    write(&tmp.join(".gitignore"), "*\n")?;
    write(&tmp.join("dir/a.txt"), "x")?;
    assert_eq!(stored(&tmp, "dir")?, ["dir/a.txt"]);
    Ok(())
}

#[test]
fn repositories_inside_a_plain_directory_keep_their_rules() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let repo = tmp.join("projects/repo");
    build_repo(&repo)?;
    write(&repo.join(".git/info/exclude"), "private.txt\n")?;
    write(&repo.join("private.txt"), "x")?;
    assert_eq!(stored(&tmp, "projects")?, ["projects/repo/sub/a.txt"]);
    Ok(())
}

/// Naming an ignored directory asks for its contents.
#[test]
fn an_ignored_directory_given_as_input_is_stored() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let repo = tmp.join("repo");
    build_repo(&repo)?;
    write(&repo.join(".gitignore"), "/target/\n")?;
    write(&repo.join("target/out.txt"), "x")?;
    assert_eq!(stored(&repo, "target")?, ["target/out.txt"]);
    Ok(())
}
