# rz

A multi-format archive tool written in Rust. Compress, decompress, test, list,
and inspect tar, zip, and 7z archives through a single, consistent CLI — no
more remembering whether it's `tar xzf`, `unzip`, or `7z x`.

## Supported formats

| Format    | Extension(s)          | Compression      | Backend           |
|-----------|-----------------------|------------------|-------------------|
| tar       | `.tar`                | none             | `tar`             |
| tar+gzip  | `.tar.gz`, `.tgz`     | gzip             | `flate2`          |
| tar+zstd  | `.tar.zst`, `.tzst`   | Zstandard        | `ruzstd` / `zstd` |
| tar+xz    | `.tar.xz`, `.txz`     | LZMA2            | `lzma-rust2` / `xz2` |
| tar+bzip2 | `.tar.bz2`, `.tbz2`   | bzip2            | `bzip2` (opt-in)  |
| zip       | `.zip`                | Deflate          | `zip`             |
| 7z        | `.7z`                 | LZMA2            | `sevenz-rust2`    |

Format is auto-detected from the output extension (compress) or magic bytes
then extension (decompress/list/info). You can override with `--format`.

## Installation

### From source

```sh
cargo install --path .
```

### With optional C-backed codecs

By default, the tar formats use compression libraries written in Rust. Building still needs a C compiler, because the zip library includes the C zstd library. For faster xz, smaller tar.zst archives, and tar.bz2 support, enable the C libraries:

```sh
cargo install --path . --features xz2,bzip2,zstd
```

### Nix

```sh
nix build              # default
nix build .#with-xz2   # with C-backed xz
nix build .#with-xz2-bzip2-zstd
```

Or run directly:

```sh
nix run . -- compress mydir -o mydir.tar.gz
```

### Prebuilt binaries

Download from the [releases page](https://github.com/rfaulhaber/rz/releases).
Binaries are provided for Linux (x86_64, aarch64), macOS (x86_64, aarch64),
and Windows (x86_64).

## Usage

### Compress

```sh
# Compress a directory (format inferred from extension)
rz compress mydir -o mydir.tar.gz

# Compress multiple inputs
rz compress src/ Cargo.toml -o project.zip

# Explicit format, custom compression level
rz compress mydir -o archive -f tar-gz -l 9

# Exclude patterns (glob, repeatable)
rz compress mydir -o mydir.tar.gz --exclude '*.log' --exclude node_modules

# Read exclude patterns from a file (one per line)
rz compress mydir -o mydir.tar.gz --exclude-from .archiveignore

# Read input file list from a file (one path per line)
rz compress -T filelist.txt -o bundle.tar.gz

# Exclude version-control directories and backup files
rz compress mydir -o mydir.tar.gz --exclude-vcs --exclude-backups

# Respect .gitignore rules
rz compress mydir -o mydir.tar.gz --exclude-vcs-ignores

# By default, symlinks are stored as symlinks.
# Use -H / --follow-symlinks to archive the target's content instead.
rz compress mydir -o mydir.tar.gz -H

# Do not recurse into directories
rz compress mydir -o mydir.tar.gz --no-recursion

# Dry run: show what would be compressed without creating an archive
rz compress mydir -o mydir.tar.gz -n

# Print total bytes processed at the end
rz compress mydir -o mydir.tar.gz --totals

# Compress to stdout (tar-based formats; requires --format)
rz compress mydir -o - -f tar-gz | ssh host 'rz d'

# Short alias
rz c mydir -o mydir.tar.zst
```

### Decompress

```sh
# Extract to current directory
rz decompress mydir.tar.gz

# Extract to a specific directory
rz decompress mydir.tar.gz -o /tmp/out

# Strip the top-level directory wrapper
rz decompress mydir.tar.gz --strip-components 1

# Exclude files during extraction
rz decompress mydir.zip --exclude '*.test.js'

# Read exclude patterns from a file (one per line)
rz decompress mydir.tar.gz --exclude-from .archiveignore

# Extract only matching files (--include glob or positional paths)
rz decompress project.tar.gz --include '*.rs'
rz decompress release.tar.gz src/main.rs src/deep/

# Extract a file to stdout
rz decompress release.tar.gz -O config.toml

# Read archive from stdin (tar-based formats; the format is detected)
cat mydir.tar.gz | rz decompress -o /tmp/out

# Overwrite existing files
rz decompress mydir.tar.gz -F

# Skip existing files silently instead of erroring
rz decompress mydir.tar.gz --no-overwrite

# Only extract entries newer than existing files on disk
rz decompress mydir.tar.gz -u

# Flatten directory structure (extract all files into output dir)
rz decompress mydir.tar.gz -j

# Backup existing files instead of overwriting (appends .bak)
rz decompress mydir.tar.gz --backup
rz decompress mydir.tar.gz --suffix .orig

# Restore permissions exactly as recorded (by default the umask applies)
rz decompress mydir.tar.gz -P

# Dry run: show what would be extracted without writing to disk
rz decompress mydir.tar.gz -n

# Print total bytes processed at the end
rz decompress mydir.tar.gz --totals

# Rewrite entry paths: replace all occurrences of OLD with NEW (repeatable)
rz decompress project.tar.gz --rename src/=lib/
rz decompress project.tar.gz --rename src/=lib/ --rename tests/=spec/

# Prepend a prefix to every extracted entry path
rz decompress backup.tar.gz --prefix restore/2024

# Combine rename and prefix
rz decompress project.tar.gz --rename src/=lib/ --prefix v2

# Short alias
rz d mydir.tar.gz
```

A path that matches nothing in the archive is an error, although everything else is still extracted. `--include` is a filter and may match nothing.

A pattern without a `/`, such as `target`, matches at any depth, and one with a `/` starts at the top of the archive. This also applies to `--exclude`. A trailing slash makes no difference: `target/` is the same as `target`.

### Convert

```sh
# Convert to a different format (output path explicit)
rz convert archive.tar.gz -o archive.tar.zst

# Derive output path from input stem + --to format
# (foo.tar.gz + --to tar-zst → foo.tar.zst alongside the input)
rz convert foo.tar.gz --to tar-zst

# Cross-family conversion (zip ↔ tar, zip ↔ 7z, etc.)
rz convert archive.zip -o archive.tar.xz

# Override the compression level of the output archive
rz convert archive.tar.gz --to tar-xz --level 9

# Overwrite existing output
rz convert archive.tar.gz -o archive.tar.zst -F

# Short alias
rz cv archive.tar.gz --to tar-zst
```

### List

```sh
# List archive contents
rz list mydir.tar.gz

# Detailed output (permissions, sizes)
rz list mydir.zip -l

# Filter listing
rz list mydir.tar.gz --exclude '*.log'

# Read exclude patterns from a file
rz list mydir.tar.gz --exclude-from .archiveignore

# Sort entries
rz list mydir.tar.gz --sort name
rz list mydir.tar.gz --sort size
rz list mydir.tar.gz --sort date

# Human-readable sizes
rz list mydir.tar.gz -l --human-readable

# Short alias
rz ls mydir.tar.gz
```

### Test

```sh
# Verify archive integrity (fully decompress without writing to disk)
rz test mydir.tar.gz
# ok

# Short alias
rz t mydir.tar.gz
```

### Info

```sh
# Show archive metadata
rz info mydir.tar.gz
# Format:       tar.gz
# Entries:      42
# Compressed:   1048576 bytes
# Uncompressed: 3145728 bytes

# Human-readable sizes
rz info mydir.tar.gz --human-readable
```

### Global options

| Flag               | Description                              |
|--------------------|------------------------------------------|
| `-p`, `--progress`   | Show a progress bar                                               |
| `-v`, `--verbose`    | Print each entry name to stderr                                   |
| `-q`, `--quiet`      | Suppress all non-error output                                     |
| `--threads N`        | Worker threads for parallel operations (0 = auto-detect)          |
| `-V`, `--version`    | Print version                                                     |
| `-h`, `--help`       | Print help                                                        |

## Encryption

ZIP and 7z archives support AES-256 encryption.  Three mutually exclusive
password sources are available on `compress`, `decompress`, `list`, `test` and
`info`:

| Flag | Description |
|------|-------------|
| `--password-stdin` | Read password from stdin — **recommended** (not visible in process list or shell history) |
| `--password-file PATH` | Read first line of a file, without its line ending; spaces are kept |
| `--password STRING` | Inline password — **UNSAFE** (visible via `ps` and recorded in shell history) |

```sh
# Compress with password (recommended — reads from stdin)
echo "mypassword" | rz compress secret.txt -o secret.zip --password-stdin

# Decompress
echo "mypassword" | rz decompress secret.zip --password-stdin

# 7z also supported
echo "mypassword" | rz compress secret.txt -o secret.7z --password-stdin
echo "mypassword" | rz decompress secret.7z -o ./out --password-stdin
```

`append` and `update` refuse a ZIP archive that has encrypted entries, because they would store the new files unencrypted.

Tar-based formats (`tar`, `tar.gz`, `tar.zst`, `tar.xz`, `tar.bz2`) do not
support encryption — `rz` will reject the password flags up front with a clear
error message.

## Feature flags

| Feature  | Effect                                             |
|----------|----------------------------------------------------|
| `xz2`   | Use C-backed liblzma for xz (typically faster)     |
| `bzip2` | Enable tar.bz2 support via C-backed libbz2         |
| `zstd`  | Write tar.zst with the C zstd library, which compresses much better and has levels 1 to 19 (default 3) |

Without these features, xz uses the pure-Rust `lzma-rust2` crate, zstd uses the pure-Rust `ruzstd` crate, and bzip2 is unavailable. The `zstd` feature adds no dependency, because the zip library already includes the C zstd library.

## Known limitations

- **tar.zst compression level**: Without the `zstd` feature there is a single compression level, roughly zstd level 1, which is used when `--level` is omitted. `--level 0` stores the data uncompressed, and any other level is an error.
- **Memory used by tar.xz and 7z**: Each thread needs about 140 MB at the default level and more at higher ones. `rz` uses fewer threads when they would need more than 2 GiB together, and `--threads N` lowers the number further.
- **7z format**: Does not support `--strip-components`. Files are compressed together in blocks of 24 MB at the default level, so extracting a single file means decompressing the block up to that file.
- **Stdin/stdout streaming**: Only tar-based formats support `-` for
  stdin/stdout. ZIP and 7z require seekable I/O and will error.
- **Symlinks**: Symlinks are stored as links by default; pass `-H` / `--follow-symlinks` to archive the target's content instead. A link that leads back to a directory containing it is then skipped with a warning. On Unix, extraction recreates them, but rejects any link whose target is absolute or outside the output directory. On other platforms, links in zip and 7z archives are extracted as text files containing the target path.

## License

[GPL-3.0-only](LICENSE)
