//! Commands that print to stdout must not report success when the output could
//! not be written.  `/dev/full` fails every write with ENOSPC.
#![cfg(target_os = "linux")]

mod helpers;

use std::io::Read;
use std::process::{Command, Stdio};

use camino::Utf8Path;
use helpers::{TestResult, temp_utf8_dir};

const COMMANDS: [&[&str]; 15] = [
    &["d", "x.tar", "-O"],
    &["d", "x.tar.gz", "-O"],
    &["d", "x.zip", "-O"],
    &["d", "x.7z", "-O"],
    &["d", "x.tar", "-n"],
    &["c", "file.txt", "-n"],
    &["list", "x.tar"],
    &["list", "x.tar", "-l"],
    &["list", "x.tar", "--json"],
    &["info", "x.tar"],
    &["info", "x.tar", "--json"],
    &["formats"],
    &["formats", "--json"],
    &["completions", "bash"],
    &["man"],
];

fn command(dir: &Utf8Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_rz"));
    command.current_dir(dir).args(args);
    command
}

fn build_archives(tmp: &Utf8Path, content: &[u8]) -> TestResult {
    fs_err::write(tmp.join("file.txt"), content)?;
    for archive in ["x.tar", "x.tar.gz", "x.zip", "x.7z"] {
        assert!(
            command(tmp, &["c", "file.txt", "-o", archive])
                .status()?
                .success()
        );
    }
    Ok(())
}

#[test]
fn a_full_disk_is_an_error() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    // Short and without a newline, so that it stays in stdout's own buffer.
    build_archives(&tmp, b"short")?;
    for args in COMMANDS {
        let full = fs_err::OpenOptions::new().write(true).open("/dev/full")?;
        let output = command(&tmp, args).stdout(full.into_file()).output()?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?} succeeded");
        assert!(
            stderr.contains("No space left on device") && !stderr.contains("panicked"),
            "{args:?}: {stderr}"
        );
    }
    Ok(())
}

/// `rz list x.tar | head -1` is not an error.
#[test]
fn a_closed_pipe_ends_quietly() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    build_archives(&tmp, &vec![b'x'; 1 << 20])?;
    for args in COMMANDS {
        let (reader, writer) = std::io::pipe()?;
        drop(reader);
        let mut child = command(&tmp, args)
            .stdout(writer)
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stderr = String::new();
        if let Some(pipe) = child.stderr.as_mut() {
            pipe.read_to_string(&mut stderr)?;
        }
        let status = child.wait()?;
        assert!(status.success(), "{args:?}: {status} {stderr}");
        assert!(stderr.is_empty(), "{args:?}: {stderr}");
    }
    Ok(())
}
