//! `--level` for tar.zst, which depends on the `zstd` feature.

mod helpers;

use std::process::{Command, Output};

use camino::Utf8Path;
use helpers::*;

/// Compress `input` with `threads` threads and return the output of `rz`.
fn compress(dir: &Utf8Path, archive: &str, threads: &str, args: &[&str]) -> std::io::Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_rz"))
        .args(["--threads", threads, "compress", "input", "-o", archive])
        .args(args)
        .current_dir(dir)
        .output()
}

/// Text in which repetitions are far apart, so that levels make a difference.
/// Longer than the part of the data that one zstd thread works on.
fn write_input(dir: &Utf8Path) -> std::io::Result<()> {
    let mut text = String::new();
    let mut state = 1u32;
    while text.len() < 10 * 1024 * 1024 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        text.push_str(&format!("line {} of {}\n", state >> 20, state >> 26));
    }
    fs_err::write(dir.join("input"), text)
}

#[test]
fn level_zero_stores() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    write_input(&tmp)?;
    let out = compress(&tmp, "a.tar.zst", "2", &["--level", "0"])?;
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stored = fs_err::metadata(tmp.join("a.tar.zst"))?.len();
    assert!(stored > fs_err::metadata(tmp.join("input"))?.len());
    Ok(())
}

#[cfg(not(feature = "zstd"))]
#[test]
fn other_levels_name_the_missing_feature() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    write_input(&tmp)?;
    let out = compress(&tmp, "a.tar.zst", "2", &["--level", "5"])?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("--features zstd"), "{stderr}");
    assert!(!tmp.join("a.tar.zst").exists());
    Ok(())
}

#[cfg(feature = "zstd")]
mod with_feature {
    use super::*;

    #[test]
    fn higher_levels_compress_better() -> TestResult {
        let (_guard, tmp) = temp_utf8_dir()?;
        write_input(&tmp)?;
        let mut sizes = Vec::new();
        for level in ["1", "9"] {
            let archive = format!("{level}.tar.zst");
            let out = compress(&tmp, &archive, "2", &["--level", level])?;
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            sizes.push(fs_err::metadata(tmp.join(&archive))?.len());

            let dest = tmp.join(level);
            rz_archive::tar_zst::decompress(&tmp.join(&archive), &dest, &default_decompress_opts())?;
            assert!(
                fs_err::read(dest.join("input"))? == fs_err::read(tmp.join("input"))?,
                "level {level} changed the data",
            );
        }
        assert!(sizes[1] < sizes[0], "level 9 is no smaller than level 1: {sizes:?}");
        Ok(())
    }

    #[test]
    fn levels_above_19_are_an_error() -> TestResult {
        let (_guard, tmp) = temp_utf8_dir()?;
        write_input(&tmp)?;
        let out = compress(&tmp, "a.tar.zst", "2", &["--level", "20"])?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("zstd compression level"), "{stderr}");
        assert!(!tmp.join("a.tar.zst").exists());
        Ok(())
    }

    #[test]
    fn damage_is_detected() -> TestResult {
        let (_guard, tmp) = temp_utf8_dir()?;
        write_input(&tmp)?;
        let archive = tmp.join("a.tar.zst");
        compress(&tmp, "a.tar.zst", "2", &[])?;
        // The last bytes are the checksum of the contents.
        let mut bytes = fs_err::read(&archive)?;
        if let Some(last) = bytes.last_mut() {
            *last ^= 1;
        }
        fs_err::write(&archive, bytes)?;
        let result = rz_archive::tar_zst::test(&archive, &rz_archive::progress::NoProgress);
        assert!(result.is_err(), "the archive has no checksum");
        Ok(())
    }
}
