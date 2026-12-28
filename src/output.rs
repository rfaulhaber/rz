//! Creation of archive files.
//!
//! An archive is written to a temporary file beside its destination and renamed
//! into place once it is complete, so a failure leaves whatever was there
//! before untouched.

use camino::{Utf8Path, Utf8PathBuf};
use tempfile::NamedTempFile;

use crate::error::Result;
use crate::{CompressOpts, filter};

/// Identity of an existing file, independent of the path used to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileId {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(not(unix))]
    path: Utf8PathBuf,
}

impl FileId {
    /// Identify the file at `path`, following symlinks.  `None` when there is
    /// no such file or it cannot be inspected.
    pub fn of_path(path: &Utf8Path) -> Option<Self> {
        #[cfg(unix)]
        {
            fs_err::metadata(path).ok().as_ref().map(Self::of_metadata)
        }
        #[cfg(not(unix))]
        {
            let path = path.canonicalize_utf8().ok()?;
            Some(Self { path })
        }
    }

    /// Identify the file standard output is redirected to.  `None` when it is
    /// something other than a regular file.
    pub fn of_stdout() -> Option<Self> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;

            let fd = std::io::stdout().as_fd().try_clone_to_owned().ok()?;
            let meta = std::fs::File::from(fd).metadata().ok()?;
            meta.is_file().then(|| Self::of_metadata(&meta))
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    #[cfg(unix)]
    pub(crate) fn of_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }
}

/// An archive file being written.
pub(crate) struct OutputFile {
    target: Target,
    /// The path the user gave, for error messages.
    path: Utf8PathBuf,
}

enum Target {
    /// Renamed over `dest` on commit, deleted when dropped before that.
    Replace {
        tmp: NamedTempFile,
        dest: Utf8PathBuf,
    },
    /// Written where it is.  Devices and pipes have to be: renaming a file over
    /// `/dev/null` would replace the device.
    InPlace(std::fs::File),
}

impl OutputFile {
    pub(crate) fn create(path: &Utf8Path) -> Result<Self> {
        let existing = fs_err::metadata(path).ok();
        let is_symlink = fs_err::symlink_metadata(path).is_ok_and(|m| m.is_symlink());

        let in_place = match &existing {
            Some(meta) => !meta.is_file(),
            // A dangling symlink has nothing to preserve, and `File::create`
            // creates its target.
            None => is_symlink,
        };
        if in_place {
            return Ok(Self {
                target: Target::InPlace(fs_err::File::create(path)?.into_parts().0),
                path: path.to_owned(),
            });
        }

        // Rename over the file a symlink points to, not over the symlink.
        let dest = if is_symlink {
            path.canonicalize_utf8()?
        } else {
            path.to_owned()
        };
        let tmp = create_temporary(&dest, existing.as_ref()).map_err(|e| {
            std::io::Error::new(
                e.kind(),
                format!("cannot create a temporary file for `{path}`: {e}"),
            )
        })?;
        Ok(Self {
            target: Target::Replace { tmp, dest },
            path: path.to_owned(),
        })
    }

    /// A handle to write the archive through.
    pub(crate) fn writer(&self) -> Result<fs_err::File> {
        let file = self.file().try_clone()?;
        Ok(fs_err::File::from_parts(file, &self.path))
    }

    pub(crate) fn id(&self) -> Option<FileId> {
        match &self.target {
            Target::Replace { tmp, .. } => FileId::of_path(Utf8Path::from_path(tmp.path())?),
            Target::InPlace(_) => FileId::of_path(&self.path),
        }
    }

    /// Flush the finished archive to disk and move it into place.
    ///
    /// Readers of the archive being replaced have to be dropped before this,
    /// because Windows refuses to replace a file that is open.
    pub(crate) fn commit(self) -> Result<()> {
        // Pipes and devices reject fsync.
        if self.file().metadata()?.is_file() {
            self.file().sync_all()?;
        }
        if let Target::Replace { tmp, dest } = self.target {
            tmp.persist(&dest).map_err(|e| {
                std::io::Error::new(
                    e.error.kind(),
                    format!("cannot write `{}`: {}", self.path, e.error),
                )
            })?;
        }
        Ok(())
    }

    fn file(&self) -> &std::fs::File {
        match &self.target {
            Target::Replace { tmp, .. } => tmp.as_file(),
            Target::InPlace(file) => file,
        }
    }
}

/// Create a temporary file next to `dest` with the ownership and mode `dest`
/// should end up with.
fn create_temporary(
    dest: &Utf8Path,
    existing: Option<&std::fs::Metadata>,
) -> std::io::Result<NamedTempFile> {
    let dir = match dest.parent() {
        Some(parent) if !parent.as_str().is_empty() => parent,
        _ => Utf8Path::new("."),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(".rz-").suffix(".tmp");

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, fchown};

        let Some(meta) = existing else {
            // `tempfile` defaults to 0600.  The kernel applies the umask to
            // this, as it does for any new file.
            builder.permissions(std::fs::Permissions::from_mode(0o666));
            return builder.tempfile_in(dir);
        };
        let tmp = builder.tempfile_in(dir)?;
        // Only root can give a file away, so another user's archive ends up
        // owned by whoever rewrites it.  The mode comes second because chown
        // clears setuid and setgid.
        let _ = fchown(tmp.as_file(), Some(meta.uid()), Some(meta.gid()));
        tmp.as_file().set_permissions(meta.permissions())?;
        Ok(tmp)
    }
    #[cfg(not(unix))]
    {
        let _ = existing;
        builder.tempfile_in(dir)
    }
}

/// Validate `inputs`, let `write` produce an archive from them, and put it at
/// `output`.
///
/// `write` receives options that make the directory walk pass over the output,
/// both the file being written and the one it replaces.
pub(crate) fn create_archive<F>(
    inputs: &[Utf8PathBuf],
    output: &Utf8Path,
    opts: &CompressOpts<'_>,
    write: F,
) -> Result<()>
where
    F: FnOnce(fs_err::File, &[Utf8PathBuf], &CompressOpts<'_>) -> Result<()>,
{
    let mut opts = opts.clone();
    opts.skip_files.extend(FileId::of_path(output));
    let inputs = filter::validate_inputs(inputs, &opts)?;

    let out = OutputFile::create(output)?;
    opts.skip_files.extend(out.id());
    write(out.writer()?, &inputs, &opts)?;
    out.commit()
}
