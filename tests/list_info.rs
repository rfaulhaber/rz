mod helpers;

use helpers::{SEVEN_Z, TAR, TAR_GZ, TAR_XZ, TAR_ZST, TestResult, ZIP};

// ── tar.gz ───────────────────────────────────────────────────────────────────

#[test]
fn tar_gz_list_contains_expected_entries() -> TestResult {
    TAR_GZ.list_contains_expected_entries()
}

#[test]
fn tar_gz_info_reports_correct_metadata() -> TestResult {
    TAR_GZ.info_reports_correct_metadata()
}

// ── tar (plain) ──────────────────────────────────────────────────────────────

#[test]
fn tar_list_contains_expected_entries() -> TestResult {
    TAR.list_contains_expected_entries()
}

#[test]
fn tar_info_reports_correct_metadata() -> TestResult {
    TAR.info_reports_correct_metadata()
}

// ── tar.zst ──────────────────────────────────────────────────────────────────

#[test]
fn tar_zst_list_contains_expected_entries() -> TestResult {
    TAR_ZST.list_contains_expected_entries()
}

#[test]
fn tar_zst_info_reports_correct_metadata() -> TestResult {
    TAR_ZST.info_reports_correct_metadata()
}

// ── tar.xz ──────────────────────────────────────────────────────────────────

#[test]
fn tar_xz_list_contains_expected_entries() -> TestResult {
    TAR_XZ.list_contains_expected_entries()
}

#[test]
fn tar_xz_info_reports_correct_metadata() -> TestResult {
    TAR_XZ.info_reports_correct_metadata()
}

// ── tar.bz2 (requires `bzip2` feature) ───────────────────────────────────────

#[cfg(feature = "bzip2")]
use helpers::TAR_BZ2;

#[test]
#[cfg(feature = "bzip2")]
fn tar_bz2_list_contains_expected_entries() -> TestResult {
    TAR_BZ2.list_contains_expected_entries()
}

#[test]
#[cfg(feature = "bzip2")]
fn tar_bz2_info_reports_correct_metadata() -> TestResult {
    TAR_BZ2.info_reports_correct_metadata()
}

// ── zip ──────────────────────────────────────────────────────────────────────

#[test]
fn zip_list_contains_expected_entries() -> TestResult {
    ZIP.list_contains_expected_entries()
}

#[test]
fn zip_info_reports_correct_metadata() -> TestResult {
    ZIP.info_reports_correct_metadata()
}

// ── 7z ───────────────────────────────────────────────────────────────────────

#[test]
fn seven_z_list_contains_expected_entries() -> TestResult {
    SEVEN_Z.list_contains_expected_entries()
}

#[test]
fn seven_z_info_reports_correct_metadata() -> TestResult {
    SEVEN_Z.info_reports_correct_metadata()
}

// ── through the binary ───────────────────────────────────────────────────────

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

/// A tar whose only entry has its size in a PAX record and 0 in the header, the
/// way sizes over 8 GiB are stored.
fn tar_with_pax_size(content: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut builder = tar::Builder::new(Vec::new());
    let size = content.len().to_string();
    builder.append_pax_extensions([("size", size.as_bytes())])?;
    let mut header = tar::Header::new_ustar();
    header.set_path("big")?;
    header.set_mode(0o644);
    header.set_mtime(1);
    header.set_size(0);
    header.set_cksum();
    let mut bytes = builder.into_inner()?;
    // Drop the end marker that `into_inner` wrote.
    bytes.truncate(bytes.len() - 1024);
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend_from_slice(content);
    bytes.resize(bytes.len().next_multiple_of(512) + 1024, 0);
    Ok(bytes)
}

#[test]
fn sizes_from_pax_records_are_reported() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs_err::write(tmp.path().join("a.tar"), tar_with_pax_size(&[b'x'; 700])?)?;

    let list: serde_json::Value = serde_json::from_str(&rz(&tmp, &["list", "--json", "a.tar"])?)?;
    assert_eq!(list[0]["size"], 700);
    let info: serde_json::Value = serde_json::from_str(&rz(&tmp, &["info", "--json", "a.tar"])?)?;
    assert_eq!(info["total_uncompressed"], 700);
    Ok(())
}
