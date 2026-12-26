//! Writing an archive must not damage what is already at the output path, and
//! must not pick up its own output as input.

mod helpers;

use std::process::{Command, Output};

use camino::Utf8Path;
use globset::GlobSet;
use helpers::*;
use rz_archive::CompressOpts;
use rz_archive::cmd::Format;
use rz_archive::modify::{self, AppendMode};

fn harnesses() -> Vec<(FormatHarness, Format)> {
    vec![
        (TAR, Format::Tar),
        (TAR_GZ, Format::TarGz),
        (TAR_XZ, Format::TarXz),
        (TAR_ZST, Format::TarZst),
        #[cfg(feature = "bzip2")]
        (TAR_BZ2, Format::TarBz2),
        (ZIP, Format::Zip),
        (SEVEN_Z, Format::SevenZ),
    ]
}

/// The formats that `append`, `update` and `remove` support.
fn modifiable() -> Vec<(FormatHarness, Format)> {
    harnesses()
        .into_iter()
        .filter(|(_, f)| *f != Format::SevenZ)
        .collect()
}

fn names_in(dir: &Utf8Path) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for entry in fs_err::read_dir(dir)? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    names.sort();
    Ok(names)
}

fn listed(h: &FormatHarness, archive: &Utf8Path) -> Result<Vec<String>, rz_archive::error::Error> {
    let mut names: Vec<String> = (h.list)(archive)?
        .into_iter()
        .map(|e| e.path.as_str().trim_end_matches('/').to_owned())
        .collect();
    names.sort();
    Ok(names)
}

/// Run `rz` with a file size limit, so that an archive which includes itself
/// fails instead of filling the disk.
#[cfg(unix)]
fn rz_limited(dir: &Utf8Path, args: &[&str]) -> std::io::Result<Output> {
    Command::new("sh")
        .current_dir(dir)
        .args(["-c", "ulimit -f 20480; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_rz"))
        .args(args)
        .output()
}

#[cfg(unix)]
#[test]
fn compressing_the_directory_that_holds_the_output_leaves_the_output_out() -> TestResult {
    for (h, _) in harnesses() {
        let (_guard, tmp) = temp_utf8_dir()?;
        fs_err::write(tmp.join("a.txt"), vec![b'a'; 100_000])?;
        let out = format!("zz{}", h.ext);

        // The second run starts with the first run's archive in place.
        for run in 1..=2 {
            let res = rz_limited(&tmp, &["c", ".", "-o", &out])?;
            assert!(res.status.success(), "{} run {run}: {res:?}", h.ext);
            let names = listed(&h, &tmp.join(&out))?;
            assert!(
                !names.iter().any(|n| n.contains("zz") || n.contains("tmp")),
                "{} run {run}: {names:?}",
                h.ext
            );
            assert!(names.iter().any(|n| n.ends_with("a.txt")), "{names:?}");
        }
        assert_eq!(names_in(&tmp)?, ["a.txt".to_owned(), out]);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn appending_the_directory_that_holds_the_archive_leaves_the_archive_out() -> TestResult {
    for (h, _) in modifiable() {
        for command in ["append", "update"] {
            let (_guard, tmp) = temp_utf8_dir()?;
            fs_err::write(tmp.join("a.txt"), vec![b'a'; 100_000])?;
            let archive = format!("zz{}", h.ext);
            (h.compress)(
                &[tmp.join("a.txt")],
                &tmp.join(&archive),
                &default_compress_opts(None),
            )?;
            fs_err::write(tmp.join("b.txt"), b"new")?;

            let res = rz_limited(&tmp, &[command, &archive, "."])?;
            assert!(res.status.success(), "{command} {archive}: {res:?}");
            let names = listed(&h, &tmp.join(&archive))?;
            assert!(!names.iter().any(|n| n.contains("zz")), "{names:?}");
            assert!(names.iter().any(|n| n.ends_with("b.txt")), "{names:?}");
        }
    }
    Ok(())
}

/// `rz c * -o out.tar`, run a second time, names the old output as an input.
#[test]
fn output_named_as_an_input_is_skipped() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    let file = tmp.join("a.txt");
    fs_err::write(&file, b"a")?;
    let archive = tmp.join("out.tar");
    fs_err::write(&archive, b"previous")?;
    rz_archive::tar::compress(&[file, archive.clone()], &archive, &default_compress_opts(None))?;
    assert_eq!(listed(&TAR, &archive)?, ["a.txt"]);
    Ok(())
}

#[test]
fn output_that_is_the_only_input_is_left_alone() -> TestResult {
    for (h, _) in harnesses() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let file = tmp.join("precious.txt");
        fs_err::write(&file, b"precious")?;
        let res = (h.compress)(
            std::slice::from_ref(&file),
            &file,
            &default_compress_opts(None),
        );
        assert!(res.is_err(), "{}", h.ext);
        assert_eq!(fs_err::read(&file)?, b"precious", "{}", h.ext);
    }
    Ok(())
}

/// A socket fails the tar formats and an unreadable file fails zip and 7z, both
/// only once the walk reaches them.
#[cfg(unix)]
#[test]
fn failed_compress_keeps_the_previous_archive() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    for (h, _) in harnesses() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        fs_err::create_dir(&tree)?;
        fs_err::write(tree.join("a.txt"), b"a")?;
        let _socket = std::os::unix::net::UnixListener::bind(tree.join("sock"))?;
        let locked = tree.join("locked");
        fs_err::write(&locked, b"locked")?;
        fs_err::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))?;
        if fs_err::read(&locked).is_ok() {
            // Root reads everything, so the zip and 7z cases cannot fail.
            return Ok(());
        }

        let outputs = tmp.join("outputs");
        fs_err::create_dir(&outputs)?;
        let archive = outputs.join(format!("a{}", h.ext));

        let res = (h.compress)(
            std::slice::from_ref(&tree),
            &archive,
            &default_compress_opts(None),
        );
        assert!(res.is_err(), "{}", h.ext);
        assert!(names_in(&outputs)?.is_empty(), "{}", h.ext);

        fs_err::write(&archive, b"previous")?;
        let res = (h.compress)(&[tree], &archive, &default_compress_opts(None));
        assert!(res.is_err(), "{}", h.ext);
        assert_eq!(fs_err::read(&archive)?, b"previous", "{}", h.ext);
        assert_eq!(names_in(&outputs)?.len(), 1, "{}", h.ext);
    }
    Ok(())
}

#[cfg(unix)]
fn mode_of(path: &Utf8Path) -> std::io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(fs_err::metadata(path)?.permissions().mode() & 0o7777)
}

#[cfg(unix)]
#[test]
fn rewriting_an_archive_keeps_its_mode() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    for (h, format) in modifiable() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let extra = tmp.join("extra.txt");
        fs_err::write(&extra, b"extra")?;
        let archive = tmp.join(format!("a{}", h.ext));
        let opts = CompressOpts::new(None, GlobSet::empty());
        let private = std::fs::Permissions::from_mode(0o600);

        (h.compress)(std::slice::from_ref(&tree), &archive, &opts)?;
        fs_err::set_permissions(&archive, private.clone())?;

        modify::append(
            &archive,
            format,
            std::slice::from_ref(&extra),
            AppendMode::Append,
            &opts,
        )?;
        assert_eq!(mode_of(&archive)?, 0o600, "append {}", h.ext);
        modify::remove(&archive, format, &["hello.txt".to_owned()], None)?;
        assert_eq!(mode_of(&archive)?, 0o600, "remove {}", h.ext);
        (h.compress)(&[tree], &archive, &opts)?;
        assert_eq!(mode_of(&archive)?, 0o600, "compress {}", h.ext);
    }
    Ok(())
}

/// New archives get the mode any other new file would.
#[cfg(unix)]
#[test]
fn new_archives_follow_the_umask() -> TestResult {
    for (h, _) in harnesses() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let file = tmp.join("a.txt");
        fs_err::write(&file, b"a")?;
        let archive = tmp.join(format!("a{}", h.ext));
        (h.compress)(
            std::slice::from_ref(&file),
            &archive,
            &default_compress_opts(None),
        )?;
        assert_eq!(mode_of(&archive)?, mode_of(&file)?, "{}", h.ext);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_symlink_planted_at_the_old_temporary_name_is_not_followed() -> TestResult {
    for (h, format) in modifiable() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let archive = tmp.join(format!("a{}", h.ext));
        (h.compress)(&[tree], &archive, &default_compress_opts(None))?;
        let victim = tmp.join("victim");
        fs_err::write(&victim, b"victim")?;
        std::os::unix::fs::symlink(&victim, tmp.join(format!("a{}.tmp.rzappend", h.ext)))?;

        modify::remove(&archive, format, &["hello.txt".to_owned()], None)?;
        assert_eq!(fs_err::read(&victim)?, b"victim", "{}", h.ext);
        assert!(fs_err::symlink_metadata(&archive)?.is_file(), "{}", h.ext);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn writing_through_a_symlink_keeps_the_symlink() -> TestResult {
    for (h, format) in modifiable() {
        let (_guard, tmp) = temp_utf8_dir()?;
        let tree = tmp.join("tree");
        build_file_tree(&tree)?;
        let store = tmp.join("store");
        fs_err::create_dir(&store)?;
        let real = store.join(format!("real{}", h.ext));
        let link = tmp.join(format!("link{}", h.ext));
        (h.compress)(std::slice::from_ref(&tree), &real, &default_compress_opts(None))?;
        std::os::unix::fs::symlink(&real, &link)?;

        modify::remove(&link, format, &["hello.txt".to_owned()], None)?;
        assert!(fs_err::symlink_metadata(&link)?.is_symlink(), "{}", h.ext);
        assert!(!listed(&h, &real)?.iter().any(|n| n.ends_with("hello.txt")));

        (h.compress)(&[tree], &link, &default_compress_opts(None))?;
        assert!(fs_err::symlink_metadata(&link)?.is_symlink(), "{}", h.ext);
        assert!(listed(&h, &real)?.iter().any(|n| n.ends_with("hello.txt")));
    }
    Ok(())
}

/// A device or pipe has to be written to, not replaced by a regular file.
#[cfg(unix)]
#[test]
fn output_to_a_pipe_is_written_in_place() -> TestResult {
    use std::io::Read;
    use std::os::unix::fs::FileTypeExt;

    let (_guard, tmp) = temp_utf8_dir()?;
    let file = tmp.join("a.txt");
    fs_err::write(&file, b"a")?;
    let pipe = tmp.join("pipe.tar");
    assert!(Command::new("mkfifo").arg(&pipe).status()?.success());

    let reader = std::thread::spawn({
        let pipe = pipe.clone();
        move || -> std::io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            fs_err::File::open(pipe)?.read_to_end(&mut bytes)?;
            Ok(bytes)
        }
    });
    rz_archive::tar::compress(&[file], &pipe, &default_compress_opts(None))?;
    let bytes = reader.join().map_err(|_| "reader panicked")??;
    let entries = rz_archive::tar::list_from_reader(&bytes[..])?;
    assert_eq!(entries.len(), 1);
    assert!(fs_err::symlink_metadata(&pipe)?.file_type().is_fifo());
    Ok(())
}

#[cfg(unix)]
#[test]
fn dry_run_leaves_the_output_out() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    fs_err::write(tmp.join("a.txt"), b"a")?;
    fs_err::write(tmp.join("out.tar"), b"previous")?;
    let res = rz_limited(&tmp, &["c", "-n", ".", "-o", "out.tar"])?;
    let stdout = String::from_utf8(res.stdout)?;
    assert!(stdout.contains("a.txt"), "{stdout}");
    assert!(!stdout.contains("out.tar"), "{stdout}");
    Ok(())
}

/// `rz c . -o - > out.tar`: the shell creates the output inside the input.
#[cfg(unix)]
#[test]
fn redirected_stdout_is_left_out() -> TestResult {
    let (_guard, tmp) = temp_utf8_dir()?;
    fs_err::write(tmp.join("a.txt"), vec![b'a'; 100_000])?;
    let status = Command::new("sh")
        .current_dir(&tmp)
        .args(["-c", "ulimit -f 20480; exec \"$0\" c . -f tar -o - > out.tar"])
        .arg(env!("CARGO_BIN_EXE_rz"))
        .status()?;
    assert!(status.success());
    let names = listed(&TAR, &tmp.join("out.tar"))?;
    assert!(names.iter().any(|n| n.ends_with("a.txt")), "{names:?}");
    assert!(!names.iter().any(|n| n.contains("out.tar")), "{names:?}");
    Ok(())
}
