//! The format of an archive comes from its content, whatever its name is.

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn rz(dir: &tempfile::TempDir, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_rz"))
        .current_dir(dir.path())
        .args(args)
        .output()?;
    if !out.status.success() {
        return Err(format!("{args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(String::from_utf8(out.stdout)?)
}

#[test]
fn a_plain_tar_is_recognized_under_any_name() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs_err::write(tmp.path().join("f"), "x")?;
    rz(&tmp, &["compress", "f", "-f", "tar", "-o", "backup"])?;
    fs_err::copy(tmp.path().join("backup"), tmp.path().join("wrong.zip"))?;
    for name in ["backup", "wrong.zip"] {
        assert_eq!(rz(&tmp, &["list", name])?, "f\n", "{name}");
    }
    Ok(())
}
