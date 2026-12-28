use std::io::BufRead;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, Ordering};

use camino::{Utf8Path, Utf8PathBuf};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use crate::error::{Error, Result};
use crate::output::FileId;
use crate::progress::ProgressReport;
use crate::{CompressOpts, DecompressOpts};

/// Returns `true` when an entry at `path` should be extracted, considering
/// both include and exclude filters.  When includes are non-empty, the path
/// must match at least one include pattern.  Excludes are always applied
/// afterward.
pub fn should_extract(path: &str, includes: &GlobSet, excludes: &GlobSet) -> bool {
    (includes.is_empty() || matches(includes, path)) && !matches(excludes, path)
}

/// Returns `true` when `opts` select the entry `name` for extraction, as far as
/// its name goes.  Takes note of the `opts.paths` it matches.
pub fn is_selected(name: &str, opts: &DecompressOpts<'_>) -> bool {
    let named = opts.paths.find(name);
    let included = named
        || matches(&opts.includes, name)
        || (opts.includes.is_empty() && opts.paths.is_empty());
    included && !matches(&opts.excludes, name)
}

/// Match an entry name against patterns from [`build_glob_set`].
pub fn matches(patterns: &GlobSet, name: &str) -> bool {
    !patterns.is_empty() && patterns.is_match(plain_name(name))
}

/// Strip what makes no difference to which file a name stands for: `./` at the
/// start, which some tools put on every entry, and the `/` that marks a
/// directory.
fn plain_name(name: &str) -> &str {
    let mut plain = name.trim_end_matches('/');
    while let Some(rest) = plain.strip_prefix("./") {
        plain = rest.trim_start_matches('/');
    }
    plain
}

/// Paths or patterns that the user named and expects to be in the archive.
#[derive(Default)]
pub struct NamedPaths {
    paths: Vec<String>,
    globs: GlobSet,
    /// Whether an entry has matched, for each of `paths`.  Atomic because
    /// extraction options are shared between threads.
    found: Vec<AtomicBool>,
}

impl NamedPaths {
    pub fn new(paths: Vec<String>) -> Result<Self> {
        Ok(Self {
            globs: build_glob_set(&paths)?,
            found: paths.iter().map(|_| AtomicBool::new(false)).collect(),
            paths,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Returns `true` when `name` matches one of the paths, and takes note of
    /// every one it matches.
    pub fn find(&self, name: &str) -> bool {
        if self.is_empty() {
            return false;
        }
        let matching = self.globs.matches(plain_name(name));
        for glob in &matching {
            if let Some(found) = self.found.get(glob / GLOBS_PER_PATTERN) {
                found.store(true, Ordering::Relaxed);
            }
        }
        !matching.is_empty()
    }

    /// Report the paths that no entry has matched.
    pub fn check(&self) -> Result<()> {
        let missing: Vec<String> = self
            .paths
            .iter()
            .zip(&self.found)
            .filter(|(_, found)| !found.load(Ordering::Relaxed))
            .map(|(path, _)| format!("`{path}`"))
            .collect();
        if missing.is_empty() {
            Ok(())
        } else {
            Err(Error::NoMatchingEntry(missing.join(", ")))
        }
    }
}

/// How many globs [`build_glob_set`] adds for each pattern.
const GLOBS_PER_PATTERN: usize = 2;

/// Build a [`GlobSet`] from glob patterns (used for both include and exclude
/// rules — semantics are identical, only the caller's interpretation differs).
///
/// Bare patterns (without `/`) are prefixed with `**/` so they match at any
/// directory depth (matching `tar --exclude` behaviour).  Each pattern also
/// generates a `<pattern>/**` variant so that matching a directory name also
/// matches everything inside it.
///
/// A trailing slash is ignored.  So is a leading `./`, except that such a
/// pattern matches only at the top, like others with a `/`.  `.` matches
/// everything.
///
/// The result has to be matched through [`matches`], which prepares names the
/// same way.
pub fn build_glob_set(patterns: &[String]) -> Result<GlobSet> {
    if patterns.is_empty() {
        return Ok(GlobSet::empty());
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let trimmed = match pattern.trim_end_matches('/') {
            "" => pattern,
            trimmed => trimmed,
        };
        let effective = match plain_name(trimmed) {
            "." => "**".to_owned(),
            plain if trimmed.contains('/') => plain.to_owned(),
            plain => format!("**/{plain}"),
        };
        let glob = GlobBuilder::new(&effective)
            .literal_separator(true)
            .build()
            .map_err(|e| Error::InvalidExcludePattern(e.to_string()))?;
        builder.add(glob);

        // Also match contents of matching directories.
        let dir_glob = GlobBuilder::new(&format!("{effective}/**"))
            .literal_separator(true)
            .build()
            .map_err(|e| Error::InvalidExcludePattern(e.to_string()))?;
        builder.add(dir_glob);
    }
    builder
        .build()
        .map_err(|e| Error::InvalidExcludePattern(e.to_string()))
}

/// Strip the first `n` path components from a UTF-8 path.
///
/// Returns [`None`] when the path has fewer components than `n`, or when
/// stripping leaves an empty remainder (e.g. `strip_components("dir/", 1)`).
pub fn strip_components(path: &Utf8Path, n: u32) -> Option<Utf8PathBuf> {
    if n == 0 {
        return Some(path.to_owned());
    }
    let mut components = path.components();
    for _ in 0..n {
        components.next()?;
    }
    let remaining = components.as_path();
    if remaining.as_str().is_empty() {
        None
    } else {
        Some(remaining.to_owned())
    }
}

// ── Path rewriting ─────────────────────────────────────────────────────────

/// Apply user-supplied path rewrites: substring renames first (in order),
/// then optional prefix.  Re-validates that the result has no `..` or
/// absolute components so a hostile rule can't escape the output dir.
///
/// Returns an empty `Utf8PathBuf` when the entry should be skipped (i.e. a
/// rename rule erased the entire path).  Callers should treat
/// `result.as_str().is_empty()` as "skip this entry".
pub fn apply_path_rewrites(
    path: Utf8PathBuf,
    renames: &[(String, String)],
    prefix: Option<&Utf8Path>,
) -> Result<Utf8PathBuf> {
    let mut s = path.into_string();
    for (old, new) in renames {
        s = s.replace(old.as_str(), new.as_str());
    }
    if s.is_empty() {
        // A rule renamed the whole path away — treat as "skip".
        return Ok(Utf8PathBuf::new());
    }
    let combined = if let Some(p) = prefix {
        let mut joined = p.to_owned();
        joined.push(&s);
        joined
    } else {
        Utf8PathBuf::from(s)
    };
    safe_entry_path(combined.as_str())?;
    Ok(with_forward_slashes(&combined))
}

/// Map an archive-relative path through the full rewrite chain an extracted
/// entry goes through: `--strip-components`, `--no-directory` flattening, then
/// rename rules and `--prefix`.
///
/// `None` means the path was stripped away or renamed to nothing, which callers
/// treat as "skip this entry".
pub fn resolve_entry_path(
    path: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<Option<Utf8PathBuf>> {
    let stripped = match strip_components(path, opts.strip_components) {
        Some(p) => p,
        None => return Ok(None),
    };

    let flattened = if opts.no_directory {
        match stripped.file_name() {
            Some(name) => Utf8PathBuf::from(name),
            None => return Ok(None),
        }
    } else {
        stripped
    };

    match apply_path_rewrites(flattened, &opts.renames, opts.prefix.as_deref())? {
        p if p.as_str().is_empty() => Ok(None),
        p => Ok(Some(normalize_rel_path(&p))),
    }
}

/// Collapse a relative path to its normal components: `./sub/.//f` → `sub/f`.
///
/// Archive entries and rename rules both produce noisy spellings (`./a`,
/// doubled separators from a rename that erased a component), and the noise
/// is not just cosmetic — deferred-directory ordering sorts by path string,
/// where `out/./a/b` and `out/a` disagree with the real hierarchy.  `..` and
/// root components never survive to this point (`safe_entry_path` rejects
/// them), so keeping only `Normal` components is lossless.  A path with no
/// normal components (the `.` root entry of an archive built from `.`) maps
/// to `.` — the output directory itself.
fn normalize_rel_path(p: &Utf8Path) -> Utf8PathBuf {
    let normalized: Utf8PathBuf = p
        .components()
        .filter(|c| matches!(c, camino::Utf8Component::Normal(_)))
        .collect();
    if normalized.as_str().is_empty() {
        Utf8PathBuf::from(".")
    } else {
        with_forward_slashes(&normalized)
    }
}

// ── VCS-aware walking ───────────────────────────────────────────────────────

/// Build an `ignore::Walk` iterator that respects `.gitignore` rules.
///
/// Inside a repository these are the rules git would use, including those from
/// directories between `dir` and the top of the repository.  Elsewhere only
/// `.gitignore` files in `dir` and below count: nothing says how far up to look,
/// and a home directory kept in git often ignores everything.
///
/// This is the single source of truth for VCS-aware walking configuration.
/// Used by tar compress, zip compress, 7z compress, and dry-run collection.
pub fn vcs_walker(dir: &Utf8Path, follow_symlinks: bool) -> ignore::Walk {
    vcs_walk_builder(dir, follow_symlinks).build()
}

fn vcs_walk_builder(dir: &Utf8Path, follow_symlinks: bool) -> ignore::WalkBuilder {
    let in_repository = is_in_repository(dir);
    let mut builder = ignore::WalkBuilder::new(dir.as_std_path());
    builder
        .standard_filters(false)
        .parents(in_repository)
        .require_git(in_repository)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .follow_links(follow_symlinks)
        .sort_by_file_name(|a, b| a.cmp(b));
    builder
}

/// Returns `true` when `dir` or a directory above it is the top of a repository.
fn is_in_repository(dir: &Utf8Path) -> bool {
    // The same markers the `ignore` crate looks for.
    dir.canonicalize_utf8().is_ok_and(|dir| {
        dir.ancestors()
            .any(|dir| dir.join(".git").exists() || dir.join(".jj").exists())
    })
}

// ── Shared directory walker ────────────────────────────────────────────────

/// An entry discovered during a directory walk.
pub struct WalkEntry {
    /// Path this entry will have inside the archive.
    pub archive_name: String,
    /// Absolute path on the filesystem.
    pub fs_path: Utf8PathBuf,
    /// Whether this entry is a directory.
    pub is_dir: bool,
}

/// Walk a directory tree and call `visit` for each entry, applying exclude
/// filters and honouring `follow_symlinks`.
///
/// A followed link to a directory that contains it is skipped with a warning,
/// and so is everything unreadable when `opts.ignore_failed_read` is set.
///
/// When `opts.exclude_vcs_ignores` is set the walk respects `.gitignore`
/// rules via the `ignore` crate.  Entries are yielded in sorted order for
/// deterministic archive output.
///
/// This is the single source of walking logic used by tar compress, zip
/// compress, 7z compress, and dry-run collection.
pub fn walk_dir<F>(
    dir: &Utf8Path,
    prefix: &str,
    opts: &CompressOpts<'_>,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(WalkEntry) -> Result<()>,
{
    let visit = &mut |entry: WalkEntry| {
        if !entry.is_dir && is_skipped_file(&entry.fs_path, opts) {
            return Ok(());
        }
        visit(entry)
    };
    if opts.exclude_vcs_ignores {
        walk_dir_vcs(dir, prefix, opts, visit)
    } else {
        // Yield the root directory entry, then recurse.
        visit(WalkEntry {
            archive_name: prefix.to_owned(),
            fs_path: dir.to_owned(),
            is_dir: true,
        })?;
        walk_dir_simple(dir, prefix, opts, &mut Vec::new(), visit)
    }
}

/// Returns `true` when `path` is one of the files in `opts.skip_files`.  A
/// symlink to one counts only when links are followed; otherwise it is stored
/// as a link.
fn is_skipped_file(path: &Utf8Path, opts: &CompressOpts<'_>) -> bool {
    if opts.skip_files.is_empty() {
        return false;
    }
    let is_link = fs_err::symlink_metadata(path).is_ok_and(|m| m.is_symlink());
    if is_link && !opts.follow_symlinks {
        return false;
    }
    FileId::of_path(path).is_some_and(|id| opts.skip_files.contains(&id))
}

/// Returns `false`, after a warning, when `path` cannot be read and
/// `opts.ignore_failed_read` says to go on without it.
fn is_usable(path: &Utf8Path, opts: &CompressOpts<'_>) -> bool {
    if !opts.ignore_failed_read {
        return true;
    }
    match try_reading(path, opts.follow_symlinks) {
        Ok(()) => true,
        Err(e) => {
            warn_unreadable(path, &e);
            false
        }
    }
}

fn warn_unreadable(path: &Utf8Path, error: &std::io::Error) {
    let path = crate::progress::escape_entry_name(path.as_str());
    warn(&format!("cannot read `{path}`: {error}"));
}

fn warn_cycle(link: &str) {
    let link = crate::progress::escape_entry_name(link);
    warn(&format!(
        "skipping `{link}`: it leads to a directory that contains it"
    ));
}

/// Standard directory walk (no VCS-ignore awareness).
///
/// `parents` are the directories above `dir` in this walk, which only matter
/// when links are followed.
fn walk_dir_simple<F>(
    dir: &Utf8Path,
    prefix: &str,
    opts: &CompressOpts<'_>,
    parents: &mut Vec<FileId>,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(WalkEntry) -> Result<()>,
{
    let depth = parents.len();
    if opts.follow_symlinks {
        parents.extend(FileId::of_path(dir));
    }

    let mut entries: Vec<_> = fs_err::read_dir(dir)?.collect::<std::result::Result<Vec<_>, _>>()?;
    // `DirEntry::file_name()` returns an owned `OsString`.  Plain `sort_by_key`
    // would recompute (and reallocate) the key on every comparison — ~N log N
    // allocations.  `sort_by_cached_key` allocates each key exactly once.
    entries.sort_by_cached_key(|e| e.file_name());

    for entry in entries {
        let entry_path = entry.path();
        let file_name = entry_path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::InvalidUtf8Path(entry_path.display().to_string()))?;
        let archive_name = format!("{prefix}/{file_name}");

        if matches(&opts.excludes, &archive_name) {
            continue;
        }

        let entry_str = entry_path
            .to_str()
            .ok_or_else(|| Error::InvalidUtf8Path(entry_path.display().to_string()))?;
        let utf8_path = Utf8Path::new(entry_str);

        if !is_usable(utf8_path, opts) {
            continue;
        }

        let is_dir = if opts.follow_symlinks {
            fs_err::metadata(utf8_path)?.is_dir()
        } else {
            entry.file_type()?.is_dir()
        };
        if is_dir
            && opts.follow_symlinks
            && FileId::of_path(utf8_path).is_some_and(|id| parents.contains(&id))
        {
            warn_cycle(utf8_path.as_str());
            continue;
        }

        visit(WalkEntry {
            archive_name: archive_name.clone(),
            fs_path: utf8_path.to_owned(),
            is_dir,
        })?;

        if is_dir {
            walk_dir_simple(utf8_path, &archive_name, opts, parents, visit)?;
        }
    }
    parents.truncate(depth);
    Ok(())
}

/// Walk a directory using the `ignore` crate to respect `.gitignore` rules.
fn walk_dir_vcs<F>(
    dir: &Utf8Path,
    prefix: &str,
    opts: &CompressOpts<'_>,
    visit: &mut F,
) -> Result<()>
where
    F: FnMut(WalkEntry) -> Result<()>,
{
    // Set after an unreadable directory, which the walker goes on to report
    // itself.
    let mut reported = false;
    for result in vcs_walker(dir, opts.follow_symlinks) {
        let already_reported = std::mem::take(&mut reported);
        let entry = match result {
            Ok(entry) => entry,
            Err(e) => {
                let message = e.to_string();
                if let Some(link) = cycle_link(&e) {
                    warn_cycle(&link);
                } else if !opts.ignore_failed_read {
                    return Err(std::io::Error::other(message).into());
                } else if !already_reported {
                    let message = crate::progress::escape_entry_name(&message);
                    warn(&format!("cannot read {message}"));
                }
                continue;
            }
        };
        let fs_path = entry.path();

        let relative = fs_path
            .strip_prefix(dir.as_std_path())
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        // Root directory entry.
        if relative.as_os_str().is_empty() {
            visit(WalkEntry {
                archive_name: prefix.to_owned(),
                fs_path: dir.to_owned(),
                is_dir: true,
            })?;
            continue;
        }

        let rel_str = relative
            .to_str()
            .ok_or_else(|| Error::InvalidUtf8Path(relative.display().to_string()))?;
        let archive_name = format!("{prefix}/{}", with_forward_slashes(Utf8Path::new(rel_str)));

        if matches(&opts.excludes, &archive_name) {
            continue;
        }

        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        let utf8_str = fs_path
            .to_str()
            .ok_or_else(|| Error::InvalidUtf8Path(fs_path.display().to_string()))?;
        if !is_usable(Utf8Path::new(utf8_str), opts) {
            reported = is_dir;
            continue;
        }

        visit(WalkEntry {
            archive_name,
            fs_path: Utf8PathBuf::from(utf8_str),
            is_dir,
        })?;
    }
    Ok(())
}

/// The link that a walk error reports as leading to a directory that contains
/// it.
fn cycle_link(error: &ignore::Error) -> Option<String> {
    match error {
        ignore::Error::Loop { child, .. } => Some(child.to_string_lossy().into_owned()),
        ignore::Error::WithDepth { err, .. } | ignore::Error::WithPath { err, .. } => {
            cycle_link(err)
        }
        _ => None,
    }
}

// ── Path safety ────────────────────────────────────────────────────────────

/// Validate that an archive entry path does not escape the output directory.
///
/// Rejects paths containing `..` components to prevent "zip-slip" style
/// path-traversal attacks (CVE-2018-1002200), and paths that start at a root or
/// name a drive, because joining those with the output directory drops it.  The
/// check is purely lexical — it does not touch the filesystem — so it works
/// before any directories are created.
pub fn safe_entry_path(name: &str) -> Result<()> {
    use camino::Utf8Component::{CurDir, Normal, Prefix};

    for component in Utf8Path::new(name).components() {
        let is_safe = match component {
            CurDir => true,
            // Windows sees no drive in `./C:/x`, until the `.` is dropped.
            Normal(part) => !matches!(Utf8Path::new(part).components().next(), Some(Prefix(_))),
            _ => false,
        };
        if !is_safe {
            return Err(Error::PathTraversal(name.to_owned()));
        }
    }
    Ok(())
}

/// Spell `path` the way archives do, with `/` between components.
pub fn with_forward_slashes(path: &Utf8Path) -> Utf8PathBuf {
    if std::path::MAIN_SEPARATOR == '/' {
        path.to_owned()
    } else {
        path.as_str()
            .replace(std::path::MAIN_SEPARATOR, "/")
            .into()
    }
}

/// Check, from the names alone, that the symlink `link` stays inside the output
/// directory when it points to `target`.
///
/// `link` is the link's own path relative to that directory.  This is what
/// `--dry-run` can tell without the files; extraction uses
/// [`check_symlink_on_disk`].
pub fn safe_link_target(link: &str, target: &str) -> Result<()> {
    let depth = Utf8Path::new(link).parent().map_or(0, |parent| {
        parent
            .components()
            .filter(|c| matches!(c, camino::Utf8Component::Normal(_)))
            .count()
    });
    match leading_parents(target) {
        Some(parents) if parents <= depth => Ok(()),
        _ => Err(Error::PathTraversal(format!("{link} -> {target}"))),
    }
}

/// Check that a symlink about to be created at `dest` stays inside `output`
/// when it points to `target`.
///
/// An entry extracted later is written *through* the link, so a link that leads
/// outside turns into a write outside.  Three rules keep every link inside, and
/// with it every path that passes through any number of them:
///
/// - `..` is counted from the directory that really holds the link.  With
///   `a/b/up -> ../..`, the parent of `a/b/up/x` is `output` itself.
/// - `..` may only come first.  What `q/r/../..` means depends on whether `q`
///   is a link, which a later entry can change.
/// - Absolute targets are rejected.
///
/// The parent directory of `dest` has to exist.
pub fn check_symlink_on_disk(output: &Utf8Path, dest: &Utf8Path, target: &str) -> Result<()> {
    let escapes = || {
        let link = dest.strip_prefix(output).unwrap_or(dest);
        Error::PathTraversal(format!("{link} -> {target}"))
    };
    let parents = leading_parents(target).ok_or_else(escapes)?;
    if parents == 0 {
        return Ok(());
    }

    let root = fs_err::canonicalize(non_empty(output))?;
    let holder = fs_err::canonicalize(non_empty(dest.parent().unwrap_or(output)))?;
    let depth = holder
        .strip_prefix(&root)
        .map_err(|_| escapes())?
        .components()
        .count();
    if parents > depth {
        return Err(escapes());
    }
    Ok(())
}

/// An empty relative path means the current directory, but the system calls
/// reject it.
fn non_empty(path: &Utf8Path) -> &Utf8Path {
    if path.as_str().is_empty() {
        Utf8Path::new(".")
    } else {
        path
    }
}

/// Count the `..` components at the start of a link target.  `None` when the
/// target is absolute or has a `..` further in.
fn leading_parents(target: &str) -> Option<usize> {
    let mut parents = 0;
    let mut named = false;
    for component in Utf8Path::new(target).components() {
        match component {
            camino::Utf8Component::CurDir => {}
            camino::Utf8Component::ParentDir if !named => parents += 1,
            camino::Utf8Component::Normal(_) => named = true,
            _ => return None,
        }
    }
    Some(parents)
}

// ── Symlink helper ──────────────────────────────────────────────────────────

/// Read file metadata, optionally following symlinks.
pub fn input_metadata(path: &Utf8Path, follow_symlinks: bool) -> Result<std::fs::Metadata> {
    if follow_symlinks {
        Ok(fs_err::metadata(path)?)
    } else {
        Ok(fs_err::symlink_metadata(path)?)
    }
}

/// Archive-name base for a top-level input.
///
/// `file_name` covers normal paths, and dot-only spellings (`.`, `./`) keep
/// their literal form — tar strips the dot components at encoding time and
/// zip stores them verbatim, both long-standing behaviour.  Inputs ending in
/// `..` resolve to the real directory's name instead: baking `..` into entry
/// names produces archives every extractor — rz's own `safe_entry_path`
/// included — rejects as traversal.
pub fn input_base_name(input: &Utf8Path) -> Result<String> {
    if let Some(name) = input.file_name() {
        return Ok(name.to_owned());
    }
    if !input
        .components()
        .any(|c| matches!(c, camino::Utf8Component::ParentDir))
    {
        return Ok(with_forward_slashes(input).into_string());
    }
    let canonical = input.canonicalize_utf8()?;
    match canonical.file_name() {
        Some(name) => Ok(name.to_owned()),
        None => Err(Error::Io(std::io::Error::other(format!(
            "cannot derive an entry name for `{input}`: it resolves to the filesystem root"
        )))),
    }
}

/// Warn-and-skip gate for filesystem objects zip and 7z cannot represent
/// (FIFOs, sockets, device nodes).  Opening one for reading can block
/// forever — a FIFO with no writer parks `open(2)` — so those walks skip
/// them the way Info-ZIP and 7-Zip do.  tar is unaffected: it stores them
/// as typed entries without reading any content.
pub fn skip_unarchivable_special(meta: &std::fs::Metadata, name: &str) -> bool {
    use std::io::Write;

    let ft = meta.file_type();
    if ft.is_file() || ft.is_dir() || ft.is_symlink() {
        return false;
    }
    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(
        stderr,
        "rz: warning: skipping `{}`: special files are not representable in this format",
        crate::progress::escape_entry_name(name),
    );
    true
}

/// Stat a top-level input path without `fs_err`'s wrapping.
///
/// `fs_err`'s default error message says "failed to query metadata of
/// symlink ..." regardless of file type, which is confusing when the path
/// is a regular file or directory.  For input validation we want a clean
/// `io::Error` so we can produce a single error variant
/// ([`Error::CannotReadInput`]) with predictable wording.
#[allow(clippy::disallowed_methods)]
fn stat_input_raw(path: &Utf8Path, follow_symlinks: bool) -> std::io::Result<std::fs::Metadata> {
    if follow_symlinks {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    }
}

/// Find out whether a file or directory can be read, without reading it.
///
/// Anything else is only looked up: opening a FIFO could block forever.
#[allow(clippy::disallowed_methods)] // see `stat_input_raw`
fn try_reading(path: &Utf8Path, follow_symlinks: bool) -> std::io::Result<()> {
    let meta = stat_input_raw(path, follow_symlinks)?;
    if meta.is_file() {
        std::fs::File::open(path)?;
    } else if meta.is_dir() {
        std::fs::read_dir(path)?;
    }
    Ok(())
}

// ── Input validation ────────────────────────────────────────────────────────

/// Pre-validate top-level compress inputs *before* the output file is
/// created.  This catches missing/unreadable paths up front, avoiding the
/// "empty 22-byte zip left on disk after first error" footgun.
///
/// Behaviour:
/// - Inputs whose `file_name()` matches an exclude pattern are silently
///   dropped.
/// - Inputs that fail to stat are reported as [`Error::CannotReadInput`],
///   aborting the whole operation before the output file is touched.  When
///   `opts.ignore_failed_read` is set, these and inputs that cannot be opened
///   are warned about and skipped instead.
/// - Inputs that are the output archive itself are warned about and skipped,
///   so that `rz compress * -o out.tar` can be repeated.
/// - An input given twice is kept once.  Different inputs that would be stored
///   under the same name are reported as [`Error::DuplicateInputName`], because
///   only one of them would survive extraction.  The contents of `.` count too:
///   they are stored without a directory in front.
/// - If no inputs survive validation, returns [`Error::NoReadableInputs`]
///   so we never write an empty archive.
///
/// Only the user-supplied top-level paths are validated here; [`walk_dir`]
/// deals with what is inside directories.
pub fn validate_inputs(
    inputs: &[Utf8PathBuf],
    opts: &CompressOpts<'_>,
) -> Result<Vec<Utf8PathBuf>> {
    use std::collections::btree_map::Entry;

    let mut valid = Vec::with_capacity(inputs.len());
    let mut names = std::collections::BTreeMap::new();
    for input in inputs {
        let name = input.file_name().unwrap_or(input.as_str());
        if matches(&opts.excludes, name) {
            continue;
        }
        let checked = if opts.ignore_failed_read {
            try_reading(input, opts.follow_symlinks)
        } else {
            stat_input_raw(input, opts.follow_symlinks).map(drop)
        };
        match checked {
            Ok(()) if is_skipped_file(input, opts) => {
                warn(&format!(
                    "skipping `{}`: it is the archive being written",
                    crate::progress::escape_entry_name(input.as_str()),
                ));
            }
            Ok(()) => {
                // Collecting the components makes `.` and `./` equal.
                let name: Utf8PathBuf = Utf8Path::new(&input_base_name(input)?)
                    .components()
                    .collect();
                match names.entry(name) {
                    Entry::Vacant(entry) => {
                        entry.insert(input);
                        valid.push(input.clone());
                    }
                    Entry::Occupied(entry) => {
                        if locate_input(entry.get())? != locate_input(input)? {
                            return Err(Error::DuplicateInputName {
                                name: entry.key().to_string(),
                                first: Utf8PathBuf::clone(entry.get()),
                                second: input.clone(),
                            });
                        }
                    }
                }
            }
            Err(source) if opts.ignore_failed_read => warn_unreadable(input, &source),
            Err(source) => {
                return Err(Error::CannotReadInput {
                    path: input.clone(),
                    source,
                });
            }
        }
    }
    if valid.is_empty() {
        return Err(Error::NoReadableInputs);
    }
    if let Some(dot) = names.remove(Utf8Path::new("."))
        && !names.is_empty()
        && !opts.no_recursion
    {
        let stored = top_level_names(dot, opts);
        for (name, input) in names {
            if !stored.contains(name.as_str()) {
                continue;
            }
            let inside = Utf8PathBuf::from(format!("./{name}"));
            if locate_input(&inside)? != locate_input(input)? {
                return Err(Error::DuplicateInputName {
                    name: name.into_string(),
                    first: inside,
                    second: input.clone(),
                });
            }
            valid.retain(|kept| kept != input);
        }
    }
    Ok(valid)
}

/// The names of what [`walk_dir`] finds directly in `dir` and the formats go on
/// to store.  Errors are left for the walk itself to report.
fn top_level_names(dir: &Utf8Path, opts: &CompressOpts<'_>) -> std::collections::HashSet<String> {
    let paths: Vec<_> = if opts.exclude_vcs_ignores {
        vcs_walk_builder(dir, opts.follow_symlinks)
            .max_depth(Some(1))
            .build()
            .flatten()
            .filter(|entry| entry.depth() == 1)
            .map(ignore::DirEntry::into_path)
            .collect()
    } else {
        fs_err::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect()
    };
    paths
        .iter()
        .filter_map(|path| {
            let path = Utf8Path::from_path(path)?;
            let name = path.file_name()?;
            let meta = stat_input_raw(path, opts.follow_symlinks).ok()?;
            let left_out = matches(&opts.excludes, name)
                || (!meta.is_dir()
                    && (is_skipped_file(path, opts)
                        || !passes_time_filter(
                            fs_mtime_secs(&meta),
                            opts.newer_than,
                            opts.older_than,
                        )))
                || (opts.ignore_failed_read && try_reading(path, opts.follow_symlinks).is_err());
            (!left_out).then(|| name.to_owned())
        })
        .collect()
}

/// Resolve the directory an input is in, but not the input itself: a symlink is
/// a different input from the file it points to.
fn locate_input(input: &Utf8Path) -> Result<Utf8PathBuf> {
    Ok(match (input.parent(), input.file_name()) {
        (Some(parent), Some(name)) => non_empty(parent).canonicalize_utf8()?.join(name),
        _ => input.canonicalize_utf8()?,
    })
}

// ── Stdout extraction ────────────────────────────────────────────────────────

/// Extract matching tar entries to a writer (typically stdout), skipping
/// directory entries.  Applies include/exclude filters and strip-components.
pub fn extract_tar_to_writer<R: std::io::Read, W: std::io::Write>(
    mut archive: tar::Archive<R>,
    writer: &mut W,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    for entry in archive.entries()? {
        let mut entry = entry?;
        let orig_path = entry.path()?;
        let orig_path = Utf8PathBuf::try_from(orig_path.into_owned())
            .map_err(|e| Error::InvalidUtf8Path(e.into_path_buf().display().to_string()))?;

        // Reject entries that attempt path traversal.
        safe_entry_path(orig_path.as_str())?;

        if !is_selected(orig_path.as_str(), opts) {
            continue;
        }

        // Time-window filter against the archive's recorded mtime.
        let entry_mtime = entry.header().mtime().unwrap_or(0) as i64;
        if !passes_time_filter(entry_mtime, opts.newer_than, opts.older_than) {
            continue;
        }

        // Skip directory entries — only files have content.
        if entry.header().entry_type().is_dir() {
            continue;
        }

        let stripped = match strip_components(&orig_path, opts.strip_components) {
            Some(p) => p,
            None => continue,
        };

        let after_no_dir = if opts.no_directory {
            match stripped.file_name() {
                Some(name) => Utf8PathBuf::from(name),
                None => continue,
            }
        } else {
            stripped
        };

        // Apply rename rules and optional prefix for consistent naming.
        let display_path =
            match apply_path_rewrites(after_no_dir, &opts.renames, opts.prefix.as_deref())? {
                p if p.as_str().is_empty() => continue,
                p => p,
            };

        opts.progress.set_entry(display_path.as_str());
        let written = std::io::copy(&mut entry, writer)?;
        opts.progress.inc(written);
    }
    finish_stream(archive)
}

// ── Tar helpers ──────────────────────────────────────────────────────────────

/// Read whatever follows the last entry of a tar archive.
///
/// Iteration stops at the zero blocks that end a tar, which leaves the
/// compressed stream around it unfinished.  The checksum that covers the data
/// comes after that point, and decoders verify it only when they get there.
fn finish_stream<R: std::io::Read>(archive: tar::Archive<R>) -> Result<()> {
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    Ok(())
}

/// Fully decompress every entry in a tar archive to [`io::sink`], verifying
/// data integrity beyond what header-only iteration (`list`) provides.
pub fn verify_tar_entries<R: std::io::Read>(
    mut archive: tar::Archive<R>,
    progress: &dyn ProgressReport,
) -> Result<()> {
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?;
        let path = Utf8PathBuf::try_from(path.into_owned())
            .map_err(|e| Error::InvalidUtf8Path(e.into_path_buf().display().to_string()))?;
        progress.set_entry(path.as_str());
        let written = std::io::copy(&mut entry, &mut std::io::sink())?;
        progress.inc(written);
    }
    finish_stream(archive)
}

/// Apply reproducibility overrides (mtime, uid, gid, mode) to a tar header.
fn apply_header_overrides(header: &mut tar::Header, opts: &CompressOpts<'_>) {
    if let Some(mtime) = opts.fixed_mtime {
        header.set_mtime(mtime);
    }
    if let Some(uid) = opts.fixed_uid {
        header.set_uid(uid);
    }
    if let Some(gid) = opts.fixed_gid {
        header.set_gid(gid);
    }
    if let Some(mode) = opts.fixed_mode {
        header.set_mode(mode);
    }
}

/// Returns `true` when any reproducibility overrides are active.
fn has_header_overrides(opts: &CompressOpts<'_>) -> bool {
    opts.fixed_mtime.is_some()
        || opts.fixed_uid.is_some()
        || opts.fixed_gid.is_some()
        || opts.fixed_mode.is_some()
}

/// Extract Unix permission mode from filesystem metadata.
/// On Unix, returns the actual mode bits. On other platforms, returns a
/// sensible default (0o755 for directories, 0o644 for files).
fn metadata_mode(meta: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        meta.permissions().mode()
    }
    #[cfg(not(unix))]
    {
        if meta.is_dir() { 0o755 } else { 0o644 }
    }
}

/// Append a single non-directory to a tar builder, applying header overrides if
/// set.
pub(crate) fn append_file_entry<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    fs_path: &Utf8Path,
    archive_name: &str,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let meta = input_metadata(fs_path, opts.follow_symlinks)?;
    let file_type = meta.file_type();
    if file_type.is_file() {
        return append_regular_file(builder, fs_path, archive_name, opts);
    }
    if !has_header_overrides(opts) {
        builder.append_path_with_name(fs_path, archive_name)?;
        return Ok(());
    }

    let mut header = header_with_overrides(&meta, opts);
    if file_type.is_symlink() {
        // `set_metadata_in_mode` already leaves the header as
        // `EntryType::symlink()` with size 0. Reading the target through
        // `File::open` here would follow the link and stream the target's
        // contents under this header instead of a link record, shifting
        // every entry appended afterward and corrupting the archive.
        //
        // Pass the target straight through as raw bytes rather than
        // validating UTF-8: `append_link` accepts any `AsRef<Path>` and
        // handles non-UTF-8 targets (plus GNU long-link) the same way the
        // no-override `append_path_with_name` path already does.
        let target = fs_err::read_link(fs_path)?;
        builder.append_link(&mut header, archive_name, target)?;
        return Ok(());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        if file_type.is_socket() {
            return Err(Error::Io(std::io::Error::other(format!(
                "{fs_path}: socket can not be archived"
            ))));
        }
        if file_type.is_char_device() || file_type.is_block_device() {
            // `Deterministic` mode's `fill_from` always zeroes
            // devmajor/devminor, so restore them from the raw rdev
            // the same way tar's own `append_special` does.
            let dev_id = meta.rdev();
            let dev_major = ((dev_id >> 32) & 0xffff_f000) | ((dev_id >> 8) & 0x0000_0fff);
            let dev_minor = ((dev_id >> 12) & 0xffff_ff00) | (dev_id & 0x0000_00ff);
            header.set_device_major(dev_major as u32)?;
            header.set_device_minor(dev_minor as u32)?;
        }
    }
    // Fifo/char/block device — no payload, entry type already set by
    // `set_metadata_in_mode`.
    builder.append_data(&mut header, archive_name, std::io::empty())?;
    Ok(())
}

/// Build a header from `meta` with the reproducibility overrides applied.
fn header_with_overrides(meta: &std::fs::Metadata, opts: &CompressOpts<'_>) -> tar::Header {
    let mut header = tar::Header::new_gnu();
    header.set_metadata_in_mode(meta, tar::HeaderMode::Deterministic);
    header.set_mode(metadata_mode(meta));
    // `Deterministic` stamps a constant mtime.
    header.set_mtime(u64::try_from(fs_mtime_secs(meta)).unwrap_or(0));
    apply_header_overrides(&mut header, opts);
    header
}

/// Append a regular file whose length may change while it is read.
fn append_regular_file<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    fs_path: &Utf8Path,
    archive_name: &str,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    let mut file = fs_err::File::open(fs_path)?;
    let meta = file.metadata()?;
    let size = meta.len();

    let mut header = if has_header_overrides(opts) {
        header_with_overrides(&meta, opts)
    } else if has_holes(file.file())? {
        // tar-rs writes these as GNU sparse entries.  It reads no more than
        // each data region it found, so growth is harmless, but a region that
        // comes up short leaves the entry shorter than its header says.
        builder.append_file(archive_name, file.file_mut())?;
        if file.metadata()?.len() < size {
            return Err(Error::Io(std::io::Error::other(format!(
                "{fs_path}: file shrank while being read"
            ))));
        }
        return Ok(());
    } else {
        let mut header = tar::Header::new_gnu();
        header.set_metadata(&meta);
        header
    };

    header.set_size(size);
    let mut data = ExactReader::new(&mut file, size);
    builder.append_data(&mut header, archive_name, &mut data)?;
    if let Some(problem) = data.length_mismatch()? {
        warn(&format!(
            "`{}` {problem}",
            crate::progress::escape_entry_name(fs_path.as_str())
        ));
    }
    Ok(())
}

/// Returns `true` when the file has a hole, and rewinds it.
#[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
fn has_holes(mut file: &std::fs::File) -> std::io::Result<bool> {
    use std::io::Seek;
    use std::os::fd::AsRawFd;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    use libc::lseek64 as lseek;
    #[cfg(target_os = "freebsd")]
    use libc::lseek;

    // SAFETY: the descriptor is open for as long as `file` is borrowed.
    let hole = unsafe { lseek(file.as_raw_fd(), 0, libc::SEEK_HOLE) };
    file.rewind()?;
    // The end of a file counts as a hole.  A negative result means that the
    // file is empty or that the filesystem cannot tell.
    Ok(u64::try_from(hole).is_ok_and(|hole| hole < file.metadata().map_or(0, |m| m.len())))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
fn has_holes(_file: &std::fs::File) -> std::io::Result<bool> {
    Ok(false)
}

/// Yields exactly `size` bytes: longer input is cut off and shorter input is
/// filled up with zeros, which is what GNU tar does.
struct ExactReader<R> {
    inner: R,
    remaining: u64,
    padded: u64,
}

impl<R: std::io::Read> ExactReader<R> {
    fn new(inner: R, size: u64) -> Self {
        Self {
            inner,
            remaining: size,
            padded: 0,
        }
    }

    /// Describe how the input differed from the promised size.  Only meaningful
    /// once everything has been read.
    fn length_mismatch(mut self) -> std::io::Result<Option<String>> {
        if self.padded > 0 {
            return Ok(Some(format!(
                "is {} bytes shorter than expected; filled up with zeros",
                self.padded
            )));
        }
        let more = read_prefix(&mut self.inner, 1)?;
        Ok((!more.is_empty())
            .then(|| "is longer than expected; only the first part was stored".to_owned()))
    }
}

impl<R: std::io::Read> std::io::Read for ExactReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let want = usize::try_from(self.remaining).map_or(buf.len(), |r| r.min(buf.len()));
        let buf = &mut buf[..want];
        if buf.is_empty() {
            return Ok(0);
        }
        let n = match self.inner.read(buf)? {
            0 => {
                buf.fill(0);
                self.padded += buf.len() as u64;
                buf.len()
            }
            n => n,
        };
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Print a warning to stderr.
pub fn warn(message: &str) {
    use std::io::Write;

    let mut stderr = std::io::stderr().lock();
    let _ = writeln!(stderr, "rz: warning: {message}");
}

/// Append a directory entry to a tar builder, applying header overrides if set.
fn append_dir_entry<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    fs_path: &Utf8Path,
    archive_name: &str,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    if has_header_overrides(opts) {
        let meta = input_metadata(fs_path, opts.follow_symlinks)?;
        let mut header = header_with_overrides(&meta, opts);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_size(0);
        header.set_cksum();
        builder.append_data(&mut header, archive_name, std::io::empty())?;
    } else {
        builder.append_dir(archive_name, fs_path)?;
    }
    Ok(())
}

/// Walk a directory tree and append entries to a tar builder, skipping paths
/// that match the exclude set.  Reports progress per file via `progress`.
///
/// Delegates to [`walk_dir`] for the actual directory traversal.
pub fn append_dir_filtered<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    dir: &Utf8Path,
    prefix: &str,
    opts: &CompressOpts<'_>,
) -> Result<()> {
    if opts.no_recursion {
        append_dir_entry(builder, dir, prefix, opts)?;
        return Ok(());
    }

    walk_dir(dir, prefix, opts, &mut |entry| {
        if entry.is_dir {
            append_dir_entry(builder, &entry.fs_path, &entry.archive_name, opts)?;
        } else {
            let meta = input_metadata(&entry.fs_path, opts.follow_symlinks)?;
            if !passes_time_filter(fs_mtime_secs(&meta), opts.newer_than, opts.older_than) {
                return Ok(());
            }
            append_file_entry(builder, &entry.fs_path, &entry.archive_name, opts)?;
            opts.progress.set_entry(&entry.archive_name);
            opts.progress.inc(meta.len());
        }
        Ok(())
    })
}

/// Append each input (file or directory) to a tar builder, respecting
/// excludes.  This is the shared input-iteration loop used by every
/// tar-based compress function.
pub fn append_inputs<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    inputs: &[Utf8PathBuf],
    opts: &CompressOpts<'_>,
) -> Result<()> {
    for input in inputs {
        let meta = input_metadata(input, opts.follow_symlinks)?;
        let name = input_base_name(input)?;
        if matches(&opts.excludes, &name) {
            continue;
        }
        if meta.is_dir() {
            append_dir_filtered(builder, input, &name, opts)?;
        } else {
            if !passes_time_filter(fs_mtime_secs(&meta), opts.newer_than, opts.older_than) {
                continue;
            }
            let size = meta.len();
            append_file_entry(builder, input, &name, opts)?;
            opts.progress.set_entry(&name);
            opts.progress.inc(size);
        }
    }
    Ok(())
}

/// Collect entry metadata from a tar archive into a `Vec<Entry>`.
/// Shared by every tar-based `list` function.
pub fn list_tar_entries<R: std::io::Read>(
    mut archive: tar::Archive<R>,
) -> Result<Vec<crate::Entry>> {
    let mut entries = Vec::new();
    for entry in archive.entries()? {
        let entry = entry?;
        let path = entry.path()?;
        let path = Utf8PathBuf::try_from(path.into_owned())
            .map_err(|e| Error::InvalidUtf8Path(e.into_path_buf().display().to_string()))?;
        let link_target = match entry.header().entry_type() {
            tar::EntryType::Symlink | tar::EntryType::Link => entry
                .link_name()?
                .map(|t| t.to_string_lossy().into_owned()),
            _ => None,
        };
        // Not the size in the header: a PAX record can override it, and for a
        // sparse file it leaves out the holes.
        let size = entry.size();
        let header = entry.header();
        entries.push(crate::Entry {
            path,
            size,
            mtime: header.mtime()?,
            mode: header.mode()?,
            is_dir: header.entry_type().is_dir(),
            link_target,
        });
    }
    finish_stream(archive)?;
    Ok(entries)
}

/// Count entries and sum uncompressed sizes in a tar archive.
/// Shared by every tar-based `info` function.
/// Read up to `max` bytes from `reader` into a fresh buffer, returning however
/// many were available (a short read or immediate EOF yields fewer).
///
/// Used to peek the leading bytes of a stream for magic-byte format detection
/// before chaining the prefix back onto the rest of the stream.
pub fn read_prefix<R: std::io::Read>(reader: &mut R, max: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; max];
    let mut filled = 0;
    while filled < max {
        let n = reader.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

/// A `Read` adapter that tallies every byte pulled through it into a shared
/// counter.  Wrap it around a *raw* (still-compressed) stream before handing
/// the stream to a decompressor: the counter then reflects the compressed
/// byte count — the stdin equivalent of `fs::metadata().len()`, which a pipe
/// can't answer.
///
/// The count lives behind an `Arc<AtomicU64>` so the caller keeps a handle to
/// it after the reader is swallowed by the decoder→`tar::Archive` ownership
/// chain (we can't reach back through `into_inner` uniformly across the
/// different decoder backends).
pub struct CountingReader<R> {
    inner: R,
    count: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl<R> CountingReader<R> {
    pub fn new(inner: R, count: std::sync::Arc<std::sync::atomic::AtomicU64>) -> Self {
        Self { inner, count }
    }
}

impl<R: std::io::Read> std::io::Read for CountingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.count
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

pub fn count_tar_entries<R: std::io::Read>(
    mut archive: tar::Archive<R>,
) -> Result<(usize, u64)> {
    let mut entry_count: usize = 0;
    let mut total_uncompressed: u64 = 0;
    for entry in archive.entries()? {
        let entry = entry?;
        // Saturating to guard against adversarial archives with absurd
        // header-declared sizes summing past u64::MAX.
        total_uncompressed = total_uncompressed.saturating_add(entry.size());
        entry_count = entry_count.saturating_add(1);
    }
    finish_stream(archive)?;
    Ok((entry_count, total_uncompressed))
}

/// The process umask, read once per process.
///
/// umask(2) can only be read by writing it, so set-and-restore.  The scratch
/// value is visible to other threads for a moment, so this must not be called
/// while another thread creates files.  Tar extraction is serial, and zip
/// extraction calls this only once its worker threads are done.
#[cfg(unix)]
fn process_umask() -> u32 {
    use std::sync::OnceLock;
    static UMASK: OnceLock<u32> = OnceLock::new();
    *UMASK.get_or_init(|| {
        // SAFETY: umask(2) only swaps a per-process value and cannot fail.
        let mask = unsafe { libc::umask(0) };
        unsafe { libc::umask(mask) };
        mask as u32
    })
}

/// The mode to give an extracted entry: exactly the recorded one under `-P`,
/// otherwise the permission bits masked by the umask.
#[cfg(unix)]
fn extracted_mode(recorded: u32, opts: &DecompressOpts<'_>) -> u32 {
    if opts.preserve_permissions {
        recorded & 0o7777
    } else {
        recorded & 0o777 & !process_umask()
    }
}

/// Create the file a zip or 7z entry extracts to, replacing any file or link
/// that has its name.
///
/// Opening with the recorded mode makes the kernel apply the umask, and keeps
/// the content from ever being readable by someone the finished file excludes.
/// An existing file is replaced rather than truncated because it may be
/// read-only, and because truncating would keep its old mode.
pub(crate) fn create_extracted_file(path: &Utf8Path, mode: Option<u32>) -> Result<fs_err::File> {
    if fs_err::symlink_metadata(path).is_ok_and(|m| !m.is_dir()) {
        fs_err::remove_file(path)?;
    }
    let mut options = fs_err::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if let Some(mode) = mode {
        use fs_err::os::unix::fs::OpenOptionsExt;
        options.mode(mode & 0o777);
    }
    #[cfg(not(unix))]
    let _ = mode;
    Ok(options.open(path)?)
}

/// Under `-P`, give a finished file its exact recorded mode, including the bits
/// that creating it could not set.
pub(crate) fn preserve_file_mode(
    file: &fs_err::File,
    mode: Option<u32>,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    #[cfg(unix)]
    if opts.preserve_permissions
        && let Some(mode) = mode
    {
        file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))?;
    }
    #[cfg(not(unix))]
    let _ = (file, mode, opts);
    Ok(())
}

/// What a zip or 7z archive records about a directory.
pub(crate) struct DirMetadata {
    /// Destination relative to the output directory.
    pub(crate) dest: Utf8PathBuf,
    pub(crate) mode: Option<u32>,
    pub(crate) mtime: Option<u64>,
}

/// Apply recorded directory modes and mtimes once extraction is over: a
/// read-only directory would block its own contents, and writing them would
/// change its mtime.
///
/// Callers run this after a failed extraction too: a private directory may
/// already hold files, and it was created with the default mode.
pub(crate) fn restore_dir_metadata(
    mut dirs: Vec<DirMetadata>,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    // Children first, while their parents are still accessible.
    dirs.sort_by(|a, b| b.dest.cmp(&a.dest));
    for dir in dirs {
        let path = output.join(dir.dest);
        // The extraction may not have reached this directory, or its name may
        // belong to a symlink, which chmod would follow.
        if !fs_err::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        #[cfg(unix)]
        if let Some(mode) = dir.mode {
            let mode = extracted_mode(mode, opts);
            fs_err::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = (dir.mode, opts);
        // Best effort, as for files.
        if let Some(times) = dir.mtime.and_then(file_times) {
            let _ = fs_err::set_times(&path, times);
        }
    }
    Ok(())
}

/// Extract entries from a tar archive, honouring exclude patterns and
/// path-component stripping.  Reports progress per entry.
pub fn unpack_tar_filtered<R: std::io::Read>(
    mut archive: tar::Archive<R>,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    archive.set_preserve_permissions(opts.preserve_permissions);
    // Ownership restoration is tar-only and Unix + root only in practice;
    // the tar crate silently skips chown when the process lacks CAP_CHOWN,
    // matching GNU tar's non-root behaviour.
    archive.set_preserve_ownerships(opts.same_owner);

    let mut deferred_dirs: Vec<DeferredDir> = Vec::new();
    let walked = unpack_tar_entries(&mut archive, output, opts, &mut deferred_dirs);

    // Children before parents (reverse path order), so a directory that ends
    // up read-only is locked down only after everything inside it — and its
    // mtime is set after its children stop bumping it.
    //
    // The flush runs even when the walk failed: whatever was extracted before
    // the abort must still get its recorded modes, or a 0700 directory whose
    // secrets already landed on disk would be left at create_dir_all's
    // permissive default.  GNU tar flushes its delayed set_stat on failure
    // the same way.  One failing directory doesn't abandon the rest; the
    // walk's own error takes precedence over a flush error.
    deferred_dirs.sort_by(|a, b| b.dest.as_str().cmp(a.dest.as_str()));
    let mut flush_err: Option<Error> = None;
    for dir in &deferred_dirs {
        if let Err(e) = apply_deferred_dir(dir, opts)
            && flush_err.is_none()
        {
            flush_err = Some(e);
        }
    }
    walked?;
    match flush_err {
        Some(e) => Err(e),
        None => finish_stream(archive),
    }
}

fn unpack_tar_entries<R: std::io::Read>(
    archive: &mut tar::Archive<R>,
    output: &Utf8Path,
    opts: &DecompressOpts<'_>,
    deferred_dirs: &mut Vec<DeferredDir>,
) -> Result<()> {
    // Destinations already written by *this* run.  A later entry with the
    // same name replaces the earlier one silently — tar's last-wins rule —
    // rather than tripping the overwrite ladder, which exists to protect
    // files that predate the extraction.  Duplicate names are routine in
    // appended-to archives (including rz's own `append`/`update` output).
    let mut written: std::collections::HashSet<Utf8PathBuf> =
        std::collections::HashSet::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let orig_path = entry.path()?;
        let orig_path = Utf8PathBuf::try_from(orig_path.into_owned())
            .map_err(|e| Error::InvalidUtf8Path(e.into_path_buf().display().to_string()))?;

        // Reject entries that attempt path traversal.
        safe_entry_path(orig_path.as_str())?;

        // A hard link target names another entry, so it is held to the same
        // rules as an entry path.  Symlinks are checked once their destination
        // is known.
        let entry_type = entry.header().entry_type();
        if entry_type == tar::EntryType::Link
            && let Some(target) = entry.link_name()?
            && safe_entry_path(&target.to_string_lossy()).is_err()
        {
            return Err(Error::PathTraversal(format!(
                "{orig_path} -> {}",
                target.to_string_lossy()
            )));
        }

        // Include/exclude check against the original (pre-strip) path.
        if !is_selected(orig_path.as_str(), opts) {
            continue;
        }

        // Time-window filter against the archive's recorded mtime.
        let entry_mtime = entry.header().mtime().unwrap_or(0) as i64;
        if !passes_time_filter(entry_mtime, opts.newer_than, opts.older_than) {
            continue;
        }

        let is_dir = entry_type.is_dir();

        // --no-directory: skip directory entries, flatten file paths.
        if opts.no_directory && is_dir {
            continue;
        }

        let dest_path = match resolve_entry_path(&orig_path, opts)? {
            Some(p) => p,
            None => continue,
        };

        // The `.` root entry of an archive built from `.` is the output
        // directory itself; joining it verbatim yields `out/.`, whose
        // create_dir_all fails when `out` does not exist yet.
        let dest = if dest_path.as_str() == "." {
            output.to_owned()
        } else {
            output.join(&dest_path)
        };

        // Ensure parent directories exist.
        if let Some(parent) = dest.parent()
            && !parent.as_str().is_empty()
        {
            fs_err::create_dir_all(parent)?;
        }

        // Overwrite guard for non-directory entries.
        if !is_dir && !written.contains(&dest) && fs_err::symlink_metadata(&dest).is_ok() {
            if let Some(ref suffix) = opts.backup_suffix {
                let backup = Utf8PathBuf::from(format!("{dest}{suffix}"));
                fs_err::rename(&dest, &backup)?;
            } else if opts.keep_newer {
                let entry_mtime = entry.header().mtime().unwrap_or(0);
                if is_existing_newer(&dest, entry_mtime)? {
                    continue;
                }
            } else if opts.no_overwrite {
                continue;
            } else if !opts.force {
                return Err(Error::FileExists(dest));
            }
        }

        // GNU tar masks extracted modes with the process umask unless -p is
        // given; tar-rs's set_preserve_permissions(false) only truncates to
        // 0o777, which still yields world-writable files from a mode-0777
        // entry.  Entry::set_mask applies `mode & !mask` on top, for files
        // and directories alike.
        #[cfg(unix)]
        if !opts.preserve_permissions {
            entry.set_mask(process_umask());
        }

        opts.progress.set_entry(dest_path.as_str());
        let size = entry.size();
        if is_dir {
            // Create permissively now, record the header metadata for later:
            // tar-rs's Entry::unpack chmods a directory immediately (even
            // without -P), so a dr-xr-xr-x entry appearing before its own
            // children would block their extraction with EACCES.  tar-rs's
            // Archive::_unpack and GNU tar both defer directories the same
            // way.
            fs_err::create_dir_all(&dest)?;
            let header = entry.header();
            deferred_dirs.push(DeferredDir {
                dest,
                mode: header.mode().ok(),
                mtime: header.mtime().ok(),
                uid: header.uid().ok(),
                gid: header.gid().ok(),
            });
        } else if entry_type == tar::EntryType::Link {
            unpack_hard_link(&entry, output, &dest, &written, opts)?;
            written.insert(dest);
        } else {
            // Targets are arbitrary bytes, and a legitimate archive can hold
            // one that is not UTF-8.  A lossy conversion is enough for the
            // check: it cannot add or remove a `/` or `..`.
            if entry_type == tar::EntryType::Symlink
                && let Some(target) = entry.link_name()?
            {
                check_symlink_on_disk(output, &dest, &target.to_string_lossy())?;
            }
            entry.unpack(&dest)?;
            written.insert(dest);
        }
        opts.progress.inc(size);
    }
    Ok(())
}

/// Directory metadata held back until every entry is extracted.
struct DeferredDir {
    dest: Utf8PathBuf,
    mode: Option<u32>,
    mtime: Option<u64>,
    uid: Option<u64>,
    gid: Option<u64>,
}

/// Apply a deferred directory's ownership, mode, and mtime — the same
/// semantics `Entry::unpack` would have applied inline: chown only under
/// `--same-owner` (skipped without privilege, like tar-rs), the mode
/// truncated to 0o777 and masked by the umask unless `-P`, and the mtime
/// restored best-effort.  Ordering matters: chown first, since it clears
/// setuid/setgid bits that a `-P` chmod may then restore.
fn apply_deferred_dir(dir: &DeferredDir, opts: &DecompressOpts<'_>) -> Result<()> {
    // The path may no longer be the directory we created — a pre-existing
    // symlink the create_dir_all silently followed, or a hostile swap while
    // extraction ran.  chmod and utimes both follow symlinks, so applying
    // through one would rewrite something outside the output tree.
    match fs_err::symlink_metadata(&dir.dest) {
        Ok(m) if m.file_type().is_dir() => {}
        _ => return Ok(()),
    }
    #[cfg(unix)]
    {
        if opts.same_owner
            && let (Some(uid), Some(gid)) = (dir.uid, dir.gid)
        {
            match std::os::unix::fs::chown(&dir.dest, Some(uid as u32), Some(gid as u32)) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {}
                other => other?,
            }
        }
        if let Some(mode) = dir.mode {
            let mode = extracted_mode(mode, opts);
            fs_err::set_permissions(&dir.dest, std::fs::Permissions::from_mode(mode))?;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (dir.mode, dir.uid, dir.gid, opts);
    }
    if let Some(mtime) = dir.mtime {
        // Best-effort, like the file-side mtime restoration elsewhere: a
        // filesystem that refuses timestamps must not fail the extraction.
        if let Some(times) = file_times(mtime) {
            let _ = fs_err::set_times(&dir.dest, times);
        }
    }
    Ok(())
}

/// Create a hard link entry, resolving its target inside the output directory.
///
/// `Entry::unpack` only resolves hard-link targets against an output root when
/// the entry came from `unpack_in`, which populates tar-rs's `target_base`.
/// Called directly it hands the raw target to `hard_link(2)`, which resolves it
/// against the *process working directory* — so `y -> x` links to whatever `x`
/// happens to be next to the caller, and writes through the link reach a file
/// outside the output tree entirely.  `safe_link_target` cannot catch that: a
/// bare relative name has no `..` and no leading `/`.
///
/// The target goes through the same rewrite chain as the entry path, so
/// `--strip-components` and `--rename` leave the link pointing at the archive's
/// own copy rather than at a path that no longer exists.
///
/// `written` holds the destinations this run has already extracted.
fn unpack_hard_link<R: std::io::Read>(
    entry: &tar::Entry<'_, R>,
    output: &Utf8Path,
    dest: &Utf8Path,
    written: &std::collections::HashSet<Utf8PathBuf>,
    opts: &DecompressOpts<'_>,
) -> Result<()> {
    let target = entry
        .link_name()?
        .ok_or_else(|| Error::Io(std::io::Error::other("hard link entry has no link name")))?;
    let target = Utf8PathBuf::try_from(target.into_owned())
        .map_err(|e| Error::InvalidUtf8Path(e.into_path_buf().display().to_string()))?;

    let resolved = resolve_entry_path(&target, opts)?.ok_or_else(|| {
        Error::Io(std::io::Error::other(format!(
            "hard link target `{target}` is removed by the active path rewrites"
        )))
    })?;

    let source = output.join(resolved);
    // `--no-directory` and rename rules can give the link its target's name.
    // The extracted target then already is what the link stands for.
    if source == dest {
        if written.contains(dest) {
            return Ok(());
        }
        return Err(Error::Io(std::io::Error::other(format!(
            "`{dest}` is a hard link to `{target}`, which was not extracted"
        ))));
    }
    // Linking to a symlink puts the same relative target in another directory.
    if fs_err::symlink_metadata(&source).is_ok_and(|m| m.is_symlink()) {
        let target = fs_err::read_link(&source)?;
        check_symlink_on_disk(output, dest, &target.to_string_lossy())?;
    }

    // hard_link(2) refuses an existing destination, and unlike the symlink
    // branch tar-rs never retries.  Reaching here with `dest` present means the
    // overwrite guard already cleared us to replace it.
    if fs_err::symlink_metadata(dest).is_ok() {
        fs_err::remove_file(dest)?;
    }
    fs_err::hard_link(source, dest)?;
    Ok(())
}

/// Decide whether an entry with the given mtime (unix seconds) falls within
/// the `[newer_than, older_than]` window supplied via CLI flags.
///
/// Both bounds are exclusive, matching GNU tar's `--newer` / `--newer-mtime`
/// semantics: `--newer-than 2024-01-01` excludes files modified exactly at
/// midnight on that date.  Negative mtimes (pre-epoch) are impossible from
/// filesystem metadata and tar headers, so the `as i64` cast is safe.
pub fn passes_time_filter(
    mtime_secs: i64,
    newer_than: Option<i64>,
    older_than: Option<i64>,
) -> bool {
    if let Some(after) = newer_than
        && mtime_secs <= after
    {
        return false;
    }
    if let Some(before) = older_than
        && mtime_secs >= before
    {
        return false;
    }
    true
}

/// Read filesystem mtime (unix seconds) from metadata, returning 0 if the
/// platform cannot produce a sensible value.
fn fs_mtime_secs(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Access and modification times both set to `mtime` (unix seconds), or `None`
/// when the platform cannot represent it.  Archive headers are untrusted, and
/// plain `SystemTime` addition panics on overflow.
pub fn file_times(mtime: u64) -> Option<std::fs::FileTimes> {
    let time = std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(mtime))?;
    Some(
        std::fs::FileTimes::new()
            .set_accessed(time)
            .set_modified(time),
    )
}

/// Returns `true` when the file at `path` has an mtime >= the given unix
/// timestamp, meaning the existing file is at least as new as the entry.
pub fn is_existing_newer(path: &Utf8Path, entry_mtime: u64) -> Result<bool> {
    let meta = match fs_err::metadata(path) {
        // The destination stat'd as present via symlink_metadata but is gone
        // through the following stat: a dangling symlink.  Nothing newer is
        // there to keep, so let extraction replace it.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let file_mtime = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok(file_mtime >= entry_mtime)
}

// ── Exclude-set building ────────────────────────────────────────────────────

/// Merge inline exclude patterns with patterns read from `--exclude-from`
/// files, then build a [`GlobSet`].
///
/// Used by Compress, Decompress, and List commands.
pub fn build_excludes(patterns: Vec<String>, pattern_files: &[Utf8PathBuf]) -> Result<GlobSet> {
    let mut all = patterns;
    for path in pattern_files {
        all.extend(read_patterns_from_file(path)?);
    }
    build_glob_set(&all)
}

// ── Pattern / path file readers ─────────────────────────────────────────────

/// Read the lines of a file, except for blank ones and those whose first
/// character after any whitespace is `#`.
fn read_lines_from_file(path: &Utf8Path) -> Result<Vec<String>> {
    let file = fs_err::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let mut lines = Vec::new();
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if !trimmed.is_empty() && !trimmed.starts_with('#') {
            lines.push(line);
        }
    }
    Ok(lines)
}

/// Read glob patterns from a file, one per line, ignoring whitespace around
/// them.  Blank lines and lines starting with `#` are skipped.
pub fn read_patterns_from_file(path: &Utf8Path) -> Result<Vec<String>> {
    Ok(read_lines_from_file(path)?
        .into_iter()
        .map(|line| line.trim().to_owned())
        .collect())
}

/// Read file paths from a file, one per line.  Whitespace is part of the path.
/// Blank lines and lines starting with `#` are skipped; `./#name` stands for a
/// file with such a name.
pub fn read_paths_from_file(path: &Utf8Path) -> Result<Vec<Utf8PathBuf>> {
    Ok(read_lines_from_file(path)?
        .into_iter()
        .map(Utf8PathBuf::from)
        .collect())
}

// ── Dry-run helpers ─────────────────────────────────────────────────────────

/// Collect all file paths that would be added to an archive from the given
/// inputs, honouring exclude patterns.  Used by `--dry-run` on compress, so it
/// rejects the same inputs a real run does.
///
/// Delegates to [`walk_dir`] for directory traversal.
pub fn collect_compress_paths(
    inputs: &[Utf8PathBuf],
    opts: &CompressOpts<'_>,
) -> Result<Vec<String>> {
    let mut paths = Vec::new();
    for input in &validate_inputs(inputs, opts)? {
        let meta = input_metadata(input, opts.follow_symlinks)?;
        let name = input_base_name(input)?;
        if matches(&opts.excludes, &name) {
            continue;
        }
        if meta.is_dir() {
            if opts.no_recursion {
                paths.push(format!("{name}/"));
            } else {
                walk_dir(input, &name, opts, &mut |entry| {
                    if entry.is_dir {
                        paths.push(format!("{}/", entry.archive_name));
                    } else {
                        let entry_meta = input_metadata(&entry.fs_path, opts.follow_symlinks)?;
                        if !passes_time_filter(
                            fs_mtime_secs(&entry_meta),
                            opts.newer_than,
                            opts.older_than,
                        ) {
                            return Ok(());
                        }
                        paths.push(entry.archive_name);
                    }
                    Ok(())
                })?;
            }
        } else if passes_time_filter(fs_mtime_secs(&meta), opts.newer_than, opts.older_than) {
            paths.push(name);
        }
    }
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use camino::Utf8Path;

    use super::*;

    // ── file_times ───────────────────────────────────────────────────────

    #[test]
    fn file_times_rejects_mtime_beyond_system_time() {
        assert!(file_times(u64::MAX).is_none());
        assert!(file_times(0).is_some());
        assert!(file_times(1_700_000_000).is_some());
    }

    // ── strip_components ─────────────────────────────────────────────────

    #[test]
    fn strip_zero_is_identity() {
        let p = Utf8Path::new("a/b/c");
        assert_eq!(strip_components(p, 0), Some(p.to_owned()));
    }

    #[test]
    fn strip_one() {
        assert_eq!(
            strip_components(Utf8Path::new("project/src/main.rs"), 1),
            Some(Utf8PathBuf::from("src/main.rs")),
        );
    }

    #[test]
    fn strip_all_returns_none() {
        assert_eq!(strip_components(Utf8Path::new("a/b"), 2), None);
    }

    #[test]
    fn strip_more_than_depth_returns_none() {
        assert_eq!(strip_components(Utf8Path::new("a"), 2), None);
    }

    #[test]
    fn strip_dir_entry_with_trailing_slash() {
        // "a/b/" → strip 1 → "b/" which camino normalises to "b"
        assert_eq!(
            strip_components(Utf8Path::new("a/b/"), 1),
            Some(Utf8PathBuf::from("b")),
        );
    }

    #[test]
    fn strip_dot_prefix() {
        // "./dir/file" → strip 1 → "dir/file"
        assert_eq!(
            strip_components(Utf8Path::new("./dir/file"), 1),
            Some(Utf8PathBuf::from("dir/file")),
        );
    }

    // ── build_glob_set ────────────────────────────────────────────────

    #[test]
    fn empty_patterns_never_match() {
        let set = build_glob_set(&[]).ok();
        assert!(set.is_some());
        let set = set.map(|s| s.is_match("anything"));
        assert_eq!(set, Some(false));
    }

    #[test]
    fn star_pattern_matches_at_any_depth() {
        let set = build_glob_set(&["*.log".to_owned()]).ok();
        assert!(set.is_some());
        let set = set.as_ref().map(|s| s.is_match("foo.log"));
        assert_eq!(set, Some(true));
        let set2 = build_glob_set(&["*.log".to_owned()]).ok();
        let set2 = set2.as_ref().map(|s| s.is_match("dir/foo.log"));
        assert_eq!(set2, Some(true));
    }

    #[test]
    fn directory_name_excludes_children() {
        let set = build_glob_set(&["node_modules".to_owned()]).ok();
        assert!(set.is_some());
        let s = set.as_ref();
        assert_eq!(s.map(|s| s.is_match("node_modules")), Some(true));
        assert_eq!(
            s.map(|s| s.is_match("node_modules/package.json")),
            Some(true),
        );
        assert_eq!(s.map(|s| s.is_match("src/node_modules/foo")), Some(true),);
        assert_eq!(s.map(|s| s.is_match("src/other")), Some(false));
    }

    // ── safe_entry_path ──────────────────────────────────────────────────

    #[test]
    fn safe_entry_path_accepts_plain_relative() {
        assert!(safe_entry_path("a/b/c.txt").is_ok());
        assert!(safe_entry_path("file").is_ok());
        assert!(safe_entry_path("deep/nested/dir/x.log").is_ok());
    }

    #[test]
    fn safe_entry_path_rejects_absolute() {
        assert!(safe_entry_path("/etc/passwd").is_err());
    }

    #[test]
    fn safe_entry_path_rejects_parent_traversal() {
        assert!(safe_entry_path("../etc/passwd").is_err());
        assert!(safe_entry_path("a/../b").is_err());
        assert!(safe_entry_path("a/b/..").is_err());
    }

    #[test]
    fn safe_entry_path_accepts_current_dir_prefix() {
        // "./foo" is harmless and sometimes appears in legitimate archives.
        assert!(safe_entry_path("./foo").is_ok());
    }

    // ── safe_link_target ─────────────────────────────────────────────────

    #[test]
    fn safe_link_target_accepts_relative_intra_archive() {
        assert!(safe_link_target("bin/sh", "busybox").is_ok());
        assert!(safe_link_target("a/link", "b/target").is_ok());
    }

    #[test]
    fn safe_link_target_rejects_absolute() {
        assert!(safe_link_target("link", "/etc/passwd").is_err());
    }

    #[test]
    fn safe_link_target_rejects_parent_traversal() {
        assert!(safe_link_target("link", "../etc/passwd").is_err());
        assert!(safe_link_target("a/link", "../../etc").is_err());
        assert!(safe_link_target("a/b/link", "c/../../x").is_err());
        assert!(safe_link_target("./link", "../x").is_err());
    }

    #[test]
    fn safe_link_target_accepts_parents_inside_the_root() {
        assert!(safe_link_target(".bin/cli", "../pkg/cli.js").is_ok());
        assert!(safe_link_target("a/b/link", "../../c").is_ok());
        assert!(safe_link_target("a/link", "./../b").is_ok());
    }

    // ── should_extract ───────────────────────────────────────────────────

    #[test]
    fn should_extract_excludes_take_precedence_over_includes() {
        // Include *.txt but exclude secret.txt — exclude wins.
        let includes = build_glob_set(&["*.txt".to_owned()]).unwrap_or(GlobSet::empty());
        let excludes = build_glob_set(&["secret.txt".to_owned()]).unwrap_or(GlobSet::empty());
        assert!(should_extract("notes.txt", &includes, &excludes));
        assert!(!should_extract("secret.txt", &includes, &excludes));
    }

    #[test]
    fn should_extract_empty_includes_means_include_all() {
        // When no includes are specified, everything not excluded matches.
        let includes = GlobSet::empty();
        let excludes = build_glob_set(&["*.log".to_owned()]).unwrap_or(GlobSet::empty());
        assert!(should_extract("any.txt", &includes, &excludes));
        assert!(!should_extract("debug.log", &includes, &excludes));
    }

    #[test]
    fn should_extract_non_matching_include_filters_out() {
        let includes = build_glob_set(&["*.txt".to_owned()]).unwrap_or(GlobSet::empty());
        let excludes = GlobSet::empty();
        assert!(!should_extract("something.bin", &includes, &excludes));
    }
}
