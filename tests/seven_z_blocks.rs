//! How files are grouped into the blocks of a 7z archive, each of which is
//! compressed as one stream.

mod helpers;

use camino::Utf8Path;
use helpers::*;
use rz_archive::seven_z;
use sevenz_rust2::{Archive, Password};

fn read_archive(path: &Utf8Path) -> Result<Archive, Box<dyn std::error::Error>> {
    let mut file = fs_err::File::open(path)?;
    Ok(Archive::read(&mut file, &Password::empty())?)
}

/// 100 files that hold the same 4 KB, which has no repetition in itself.
fn build_similar_files(tree: &Utf8Path) -> TestResult {
    let mut state = 1u32;
    let content: Vec<u8> = (0..4096)
        .map(|_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) as u8
        })
        .collect();
    fs_err::create_dir_all(tree)?;
    for i in 0..100 {
        fs_err::write(tree.join(format!("{i:02}")), &content)?;
    }
    Ok(())
}

#[test]
fn small_files_share_a_block() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    build_similar_files(&tree)?;
    let archive = tmp.join("a.7z");
    seven_z::compress(std::slice::from_ref(&tree), &archive, &default_compress_opts(None))?;

    assert_eq!(read_archive(&archive)?.blocks.len(), 1);
    let size = fs_err::metadata(&archive)?.len();
    assert!(size < 10_000, "similar files were not compressed together: {size}");

    let out = tmp.join("out");
    seven_z::decompress(&archive, &out, &default_decompress_opts())?;
    assert_trees_match(&tree, &out.join("tree"))
}

#[test]
fn stored_files_keep_blocks_of_their_own() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    build_similar_files(&tree)?;
    let archive = tmp.join("a.7z");
    seven_z::compress(&[tree], &archive, &default_compress_opts(Some(0)))?;
    assert_eq!(read_archive(&archive)?.blocks.len(), 100);
    Ok(())
}

/// Blocks end when they reach their size, and a file that is larger than that
/// has one of its own.
#[test]
fn blocks_are_limited_in_size() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    fs_err::create_dir(&tree)?;
    // The size of a block is 3 MiB at level 1.
    for (name, mib) in [("a", 2), ("b", 2), ("c", 1), ("d", 5), ("e", 1)] {
        fs_err::write(tree.join(name), vec![name.as_bytes()[0]; mib << 20])?;
    }
    let archive = tmp.join("a.7z");
    seven_z::compress(std::slice::from_ref(&tree), &archive, &default_compress_opts(Some(1)))?;

    let read = read_archive(&archive)?;
    let blocks: Vec<u64> = read.blocks.iter().map(|b| b.get_unpack_size() >> 20).collect();
    assert_eq!(blocks, [4, 1, 5, 1]);
    let names: Vec<&str> = read.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, ["tree", "tree/a", "tree/b", "tree/c", "tree/d", "tree/e"]);

    let out = tmp.join("out");
    seven_z::decompress(&archive, &out, &default_decompress_opts())?;
    assert_trees_match(&tree, &out.join("tree"))
}

#[test]
fn entries_without_data_need_no_block() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    fs_err::create_dir_all(tree.join("sub/empty"))?;
    fs_err::write(tree.join("sub/zero"), b"")?;
    let archive = tmp.join("a.7z");
    seven_z::compress(&[tree], &archive, &default_compress_opts(None))?;

    let read = read_archive(&archive)?;
    assert_eq!(read.blocks.len(), 0);
    let entries: Vec<(&str, bool)> =
        read.files.iter().map(|f| (f.name.as_str(), f.is_directory)).collect();
    assert_eq!(
        entries,
        [("tree", true), ("tree/sub", true), ("tree/sub/empty", true), ("tree/sub/zero", false)],
    );

    let out = tmp.join("out");
    seven_z::decompress(&archive, &out, &default_decompress_opts())?;
    assert!(out.join("tree/sub/empty").is_dir());
    assert_eq!(fs_err::read(out.join("tree/sub/zero"))?, b"");
    Ok(())
}

/// Reading a file changes its access time, so two archives of the same files
/// would differ.
#[test]
fn access_times_are_not_stored() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let tree = tmp.join("tree");
    build_file_tree(&tree)?;
    let archive = tmp.join("a.7z");
    seven_z::compress(&[tree], &archive, &default_compress_opts(None))?;
    for entry in read_archive(&archive)?.files {
        assert!(!entry.has_access_date, "{}", entry.name);
        assert!(entry.has_last_modified_date, "{}", entry.name);
    }
    Ok(())
}
