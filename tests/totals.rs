//! `--totals` prints how many bytes went through, wherever they went.

use std::process::Command;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn totals_count_extracted_bytes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs_err::write(tmp.path().join("a"), vec![b'a'; 1000])?;
    fs_err::write(tmp.path().join("b"), vec![b'b'; 234])?;

    for archive in ["x.tar", "x.tar.gz", "x.tar.zst", "x.tar.xz", "x.zip", "x.7z"] {
        for to_stdout in [false, true] {
            let mut compress = Command::new(env!("CARGO_BIN_EXE_rz"));
            compress.current_dir(tmp.path());
            let out = compress.args(["compress", "a", "b", "-o", archive]).output()?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

            let mut decompress = Command::new(env!("CARGO_BIN_EXE_rz"));
            decompress
                .current_dir(tmp.path())
                .args(["decompress", archive, "--totals"])
                .arg(if to_stdout { "-O" } else { "--force" });
            let out = decompress.output()?;
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("Total bytes: 1234 bytes"),
                "{archive}, to_stdout {to_stdout}: {stderr}"
            );
        }
    }
    Ok(())
}
