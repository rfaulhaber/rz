use std::io;

use camino::Utf8PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Io(#[from] io::Error),

    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    #[error("cannot infer format from path: {0}")]
    CannotInferFormat(Utf8PathBuf),

    #[error("cannot infer output path; specify --output")]
    CannotInferOutput,

    #[error("path is not valid UTF-8: {0}")]
    InvalidUtf8Path(String),

    #[error("7z: {0}")]
    SevenZ(#[source] sevenz_rust2::Error),

    #[error("zip: {0}")]
    Zip(#[from] zip::result::ZipError),

    #[error("invalid exclude pattern: {0}")]
    InvalidExcludePattern(String),

    #[error("no entry matches {0}")]
    NoMatchingEntry(String),

    #[error("file already exists: {0} (use --force to overwrite)")]
    FileExists(Utf8PathBuf),

    #[error("--strip-components is not supported for {0} format")]
    StripComponentsUnsupported(String),

    #[error(
        "--keep-newer is not supported for {0} format (entries lack reliable \
         mtime metadata); use --no-overwrite if you want to skip existing files"
    )]
    KeepNewerUnsupported(String),

    #[error(
        "{flag} is not supported for {format} format \
         (supported on tar-family formats: tar, tar-gz, tar-zst, tar-xz, tar-bz2)"
    )]
    ReproducibilityFlagUnsupported { flag: &'static str, format: String },

    #[error("{0} format does not support reading from stdin (requires seekable input)")]
    StdinNotSupported(String),

    #[error("{0} format does not support writing to stdout (requires seekable output)")]
    StdoutNotSupported(String),

    #[error("cannot infer format from stdin; specify --format")]
    CannotInferFormatStdin,

    #[error("no input provided; pass an archive path or pipe an archive into stdin")]
    NoInput,

    #[error(
        "--one-top-level needs a filename to derive the directory from; not supported with stdin input"
    )]
    OneTopLevelStdin,

    #[error("path traversal detected in archive entry: {0}")]
    PathTraversal(String),

    #[error("symlink target for `{path}` exceeds {max} bytes; refusing to read it")]
    SymlinkTargetTooLong { path: Utf8PathBuf, max: u64 },

    #[error(
        "zstd: the pure-Rust encoder only accepts --level 0 (store, no \
         compression); omit --level to use the default fast-compression mode"
    )]
    ZstdLevelUnsupported,

    #[error(
        "{operation} is not supported for {format} format \
         (supported on tar-family and zip)"
    )]
    ModifyUnsupported {
        operation: &'static str,
        format: String,
    },

    #[error("cannot read input `{path}`: {source}")]
    CannotReadInput {
        path: Utf8PathBuf,
        #[source]
        source: io::Error,
    },

    #[error(
        "`{first}` and `{second}` would both be stored as `{name}`; compress them \
         separately, or archive a directory that contains both"
    )]
    DuplicateInputName {
        name: String,
        first: Utf8PathBuf,
        second: Utf8PathBuf,
    },

    #[error(
        "no readable inputs (all paths were missing, unreadable, or excluded); \
         refusing to write an empty archive"
    )]
    NoReadableInputs,

    #[error("convert: input and output resolve to the same path: {0}")]
    ConvertSamePath(Utf8PathBuf),

    #[error("convert: cannot delete the extracted files in `{path}`: {source}")]
    ConvertLeftovers {
        path: Utf8PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("convert: cannot infer output format; specify --to or --output with an extension")]
    ConvertCannotInferOutputFormat,

    #[error("encryption is not supported for {0} format (only zip and 7z)")]
    EncryptionUnsupported(String),

    #[error("archive is encrypted; provide --password-stdin, --password-file, or --password")]
    PasswordRequired,

    #[error(
        "`{0}` has encrypted entries, and the new files would be stored unencrypted; \
         extract it and compress everything again with a password"
    )]
    AppendToEncrypted(Utf8PathBuf),

    #[error("password is empty")]
    EmptyPassword,

    #[error("{format} support is not compiled into this build (rebuild with --features {feature})")]
    FormatFeatureDisabled {
        format: String,
        feature: &'static str,
    },
}

impl From<sevenz_rust2::Error> for Error {
    fn from(e: sevenz_rust2::Error) -> Self {
        match e {
            sevenz_rust2::Error::PasswordRequired => Self::PasswordRequired,
            e => Self::SevenZ(e),
        }
    }
}
