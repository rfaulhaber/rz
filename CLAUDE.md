# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project

`rz` is a multi-format archive CLI tool written in Rust. It wraps archive formats (tar, tar.gz,
tar.zst, tar.xz, tar.bz2, zip, 7z) behind a unified interface with `compress`, `decompress`,
`list`, `test`, and `info` subcommands. Think `tar` and `zip/unzip` rolled into one binary with a
consistent UI. Supports stdin/stdout streaming (`-`) for tar-based formats.

## Commands

```sh
cargo build                    # build
cargo clippy                   # lint (strict — see below)
cargo nextest run              # test (nextest is in the dev shell)
cargo nextest run test_name    # run a single test
RZ_REQUIRE_TOOLS=1 cargo nextest run --test external_tools  # compare with unzip, 7z, ...; without the variable, missing tools are skipped
cargo run -- compress -h       # run with args
nix build                      # reproducible build via flake
nix develop                    # enter dev shell (rust toolchain + rust-analyzer + nextest)
```

## Architecture

Standard Cargo layout — source files live under `src/`. The package is named
`rz-archive` (library crate `rz_archive`, binary `rz-archive`).

- `src/main.rs` — binary entry point, parses CLI args, dispatches each subcommand
- `src/lib.rs` — library root, re-exports modules, defines `Entry` / `ArchiveInfo` / opts structs
- `src/cmd.rs` — CLI definition (clap derive): `Cli`, `Command` enum, `Format` enum

The `Format` enum defines supported archive formats: Zip, Tar, TarGz, TarZst, TarXz, TarBz2,
SevenZ. Compression algorithms (gzip, zstd, xz, bzip2) are used as layers inside tar pipelines,
not exposed as standalone formats.

Format is inferred from file extension or magic bytes (`infer` crate) when not explicitly specified.

Each format module exports public functions with uniform signatures:
`compress`, `compress_to_writer`, `decompress`, `decompress_from_reader`,
`decompress_to_writer`, `decompress_reader_to_writer`, `test`, `test_from_reader`,
`list`, `list_from_reader`, `info`, `info_from_reader`.
The `_to_writer` / `_from_reader` variants enable stdin/stdout streaming for tar-based
formats; zip and 7z require seekable I/O and reject `-`.

The read commands (`info`, `list`, `test`, `decompress`) accept stdin uniformly: INPUT is
optional — omit it or pass `-` to read a pipe — and the format is auto-detected from the
stream's magic bytes (`Format::from_magic_bytes`), with `--format` as an override. `main.rs`
centralises this in `resolve_stdin_source()`, which peeks a prefix (`filter::read_prefix`),
detects the format, then chains the prefix back onto the rest of stdin so the decoder sees
the whole archive. A terminal/empty stdin yields `Error::NoInput` instead of hanging.

- `src/filter.rs` — exclude/include patterns, path stripping, tar/zip extraction helpers,
  `is_selected()` predicate, `NamedPaths` (reports paths that matched nothing), `verify_tar_entries()`, `extract_tar_to_writer()`,
  `count_tar_entries()`, `CountingReader` (byte-tally adapter used by `info_from_reader`)
- `src/output.rs` — `create_archive()` / `OutputFile`: every archive written to a path goes to a
  temporary file beside it and is renamed into place, keeping the old file's mode; `FileId` keeps
  the walk from archiving its own output
- `src/tar_encoder.rs` — `TarEncoder` trait, which the `encoder()` function of each compressed tar module returns and both
  creating and rewriting archives use; `BlockWriter`, which compresses blocks in parallel (gzip and zstd)
- `src/parallel.rs` — `OrderedJobs`: runs jobs on the rayon pool with a limit on what is in memory, and returns the
  results in order. Archives must not depend on the number of threads
- `src/member_reader.rs` — `GzReader` / `BzReader`: multi-member gzip and bzip2 decoding
- `src/progress.rs` — `ProgressReport` trait, `BarProgress`, `NoProgress`, `VerboseReport` decorator,
  `ArchiveFile` (reports how much of an archive has been read; open archives with it to extract or test)

## Enforced Conventions (clippy + clippy.toml)

These are **deny**-level lints — the build will fail if violated:

- **No `std::path`**: use `camino::Utf8PathBuf` / `Utf8Path`
- **No `std::fs`**: use `fs_err` equivalents for all filesystem operations
- **No `unwrap()`, `expect()`, `panic!()`, `todo!()`, `unimplemented!()`**
- **No `dbg!()`, `println!()`, `eprintln!()`**

## Dependencies

Pure Rust implementations preferred. C-binding crates are behind optional features:

- `xz2` feature → `xz2` crate (C bindings to liblzma)
- `bzip2` feature → `bzip2` crate (C bindings to libbz2)
- `zstd` feature → `zstd` crate (C bindings to libzstd, only used to compress; `zip` links it in any case)

Default (pure Rust): `flate2` (gzip), `ruzstd` (zstd), `lzma-rust2` (xz)
Archive crates: `tar`, `zip`, `sevenz-rust2`

## Environment

NixOS host. Do not use `apt`, `brew`, or `npm -g`. Use `nix run nixpkgs#<pkg>` for ephemeral
tools or `nix shell nixpkgs#<pkg>` for a session.
