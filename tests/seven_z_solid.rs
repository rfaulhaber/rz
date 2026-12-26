//! In a solid 7z archive several files share one compressed stream.

use std::process::Command;

use camino::Utf8PathBuf;
use sevenz_rust2::{ArchiveEntry, ArchiveWriter, SourceReader};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// Files that are not extracted still have to be read past.
#[test]
fn a_single_file_can_be_extracted_from_a_solid_block() -> TestResult {
    let guard = tempfile::tempdir()?;
    let archive = Utf8PathBuf::try_from(guard.path().join("solid.7z"))?;
    let names = ["first.txt", "second.txt", "third.txt"];

    let mut writer = ArchiveWriter::create(archive.as_std_path())?;
    writer.push_archive_entries(
        names.iter().map(|n| ArchiveEntry::new_file(n)).collect(),
        names
            .iter()
            .map(|n| SourceReader::new(n.as_bytes()))
            .collect(),
    )?;
    writer.finish()?;

    for name in names {
        let out = Command::new(env!("CARGO_BIN_EXE_rz"))
            .args(["decompress", archive.as_str(), "-O", name])
            .output()?;
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, name.as_bytes());
    }
    Ok(())
}
