//! Which files a run covers.
//!
//! Inside a git repository the default scope is the changed set: tracked files
//! modified in the worktree or the index against `HEAD`, plus untracked files
//! that are not ignored. `--all`, or naming paths, widens it to every tracked
//! and untracked, non-ignored file (under those paths). Outside git every file
//! under the root that `.gitignore` files and `[files] exclude` do not exclude
//! is in scope, changed or not.
//!
//! Whatever the source, `.git`, `node_modules`, and `vendor` directories are
//! never entered, symbolic links are never followed or listed, and `.d.ts`
//! family declaration files are left out.

mod filter;
mod generated;
mod git;
mod memory;
mod walk;
mod watch;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::{env, fs, io};

use fmtkit_core::{Lane, Lang};

pub use generated::is_generated;
pub use git::Repository;
pub use memory::{Memory, SETTLE};

use filter::Filter;

/// What the user asked to cover.
#[derive(Debug, Clone, Default)]
pub struct Scope {
    /// Cover every file, not only the changed set.
    pub all: bool,
    /// Lanes to keep; empty keeps both.
    pub lanes: Vec<Lane>,
    /// Cover these paths (files or directories), relative to `cwd` or
    /// absolute, changed or not. Empty covers the changed set, or the whole
    /// repository under `all`.
    pub paths: Vec<PathBuf>,
    /// The directory relative `paths` name entries of; the process's current
    /// directory when `None`.
    pub cwd: Option<PathBuf>,
}

/// One file in scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    /// Repository-relative, forward slashes.
    pub rel: String,
    pub abs: PathBuf,
    pub lang: Lang,
    /// Size hint in bytes from the git index when known (0 otherwise), used to
    /// schedule large files first without extra stat syscalls.
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct Discovery {
    /// Sorted by `rel`, deduplicated.
    pub files: Vec<SourceFile>,
    /// Scope paths that do not exist, as given.
    pub missing: Vec<String>,
    /// Directories holding a `go.mod` that the walk passed, root-relative with
    /// forward slashes (empty for the root), sorted. Filled only when every
    /// file is in scope (`all` without paths); excluded and ignored
    /// directories are not entered, so their modules are not listed.
    pub modules: Vec<String>,
    /// Whether the root is a git work tree.
    pub git: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoverError {
    #[error("git: {0}")]
    Git(String),
    #[error("walk {path}: {message}")]
    Walk { path: PathBuf, message: String },
    #[error("[files] exclude: {0}")]
    Pattern(String),
    /// A scope path that exists but lies outside the root.
    #[error("{} is outside the repository root {}", path.display(), root.display())]
    Outside { path: PathBuf, root: PathBuf },
}

/// Where `cwd` lies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// The repository root: the enclosing git work tree, else `cwd`.
    pub root: PathBuf,
    /// What every work tree of the repository shares: the common git
    /// directory (a linked worktree's `commondir`), canonical when it can be;
    /// `root` itself outside git. One `fmtkit serve` serves every work tree
    /// with the same `common`.
    pub common: PathBuf,
}

/// The repository root for `cwd`: the enclosing git work tree, else `cwd`.
///
/// The work tree is found by walking up from `cwd` (a linked worktree's root
/// is its own directory). A bare repository, or no repository at all, yields
/// `cwd`. A relative `cwd` yields a relative root.
pub fn find_root(cwd: &Path) -> PathBuf {
    locate(cwd).root
}

/// [`find_root`], with what the repository's work trees share.
pub fn locate(cwd: &Path) -> Location {
    let alone = || Location { root: cwd.to_path_buf(), common: cwd.to_path_buf() };

    let Ok((path, _trust)) = gix::discover::upwards(cwd) else {
        return alone();
    };

    let (git_dir, work_tree) = path.into_repository_and_work_tree_directories();
    let absolute = |path: PathBuf| if path.is_absolute() || cwd.is_relative() { path } else { cwd.join(path) };

    match work_tree {
        Some(work_tree) => Location { root: absolute(work_tree), common: common_dir(absolute(git_dir)) },
        None => alone(),
    }
}

/// `git_dir`, or the directory its `commondir` file names: a linked
/// worktree's private git directory points at the one it shares.
fn common_dir(git_dir: PathBuf) -> PathBuf {
    let common = match fs::read_to_string(git_dir.join("commondir")) {
        Ok(target) => git_dir.join(target.trim_end()),
        Err(_) => git_dir,
    };

    common.canonicalize().unwrap_or(common)
}

/// Resolve `scope` under `root` into the files to process.
///
/// `root` is a git work tree when it holds a `.git` entry; anything else is
/// walked as plain files.
pub fn discover(root: &Path, scope: &Scope, files: &fmtkit_config::Files) -> Result<Discovery, DiscoverError> {
    discover_with(root, scope, files, None, &mut Repository::default())
}

/// [`discover`], replaying the stored listings of directories that have not
/// changed since `memory` saw them. Listing is the larger part of finding the
/// changed set, and a run's scope and `[files] exclude` do not affect what
/// is stored. A git repository is opened through `repository`, which may
/// keep it open for later runs.
pub fn discover_with(
    root: &Path,
    scope: &Scope,
    files: &fmtkit_config::Files,
    memory: Option<&Memory>,
    repository: &mut Repository,
) -> Result<Discovery, DiscoverError> {
    discover_with_sink(root, scope, files, memory, repository, None)
}

/// Like [`discover_with`], invoking `on_file` as each file is discovered during
/// full-tree walks so callers can overlap downstream work with discovery.
pub fn discover_with_sink(
    root: &Path,
    scope: &Scope,
    files: &fmtkit_config::Files,
    memory: Option<&Memory>,
    repository: &mut Repository,
    on_file: Option<&(dyn Fn(&SourceFile) + Sync)>,
) -> Result<Discovery, DiscoverError> {
    let git = root.join(".git").exists();
    let (prefixes, missing) = resolve_paths(root, scope.cwd.as_deref(), &scope.paths)?;

    if prefixes.as_ref().is_some_and(Vec::is_empty) {
        return Ok(Discovery { files: Vec::new(), missing, modules: Vec::new(), git });
    }

    let filter = Arc::new(Filter::new(root, &files.exclude, &scope.lanes, prefixes)?);

    // A named path is covered whether or not it changed, as `check` did in 0.x.
    let every = scope.all || !scope.paths.is_empty();

    let Walked { mut files, mut modules } = match (git, every) {
        (true, false) => {
            let mut found = git::changed(repository, root, &filter, memory)?;

            found.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
            found.dedup_by(|a, b| a.rel == b.rel);

            if let Some(on_file) = on_file {
                for file in &found {
                    on_file(file);
                }
            }

            Walked { files: found, modules: Vec::new() }
        }
        (true, true) => git::all(repository, root, &filter, memory, on_file)?,
        (false, _) => walk::all(root, &filter, on_file)?,
    };

    files.sort_unstable_by(|a, b| a.rel.cmp(&b.rel));
    files.dedup_by(|a, b| a.rel == b.rel);

    if !scope.all || !scope.paths.is_empty() {
        modules.clear();
    }

    modules.sort_unstable();
    modules.dedup();

    Ok(Discovery { files, missing, modules, git })
}

/// Result of [`discover_stream`].
#[derive(Debug, Clone, Default)]
pub struct StreamDiscovery {
    pub discovery: Discovery,
    /// Tracked index paths superseded by a worktree file differing only in case
    /// under `core.ignoreCase = true`.
    pub superseded: Vec<String>,
}

/// Stream a whole-repository uncached discovery straight into `on_file` so
/// downstream readers and workers begin as soon as `.git/index` is loaded
/// instead of waiting for the full directory walk to complete.
///
/// `on_file` receives `(file, verify_regular)`: when `verify_regular` is true,
/// the file came directly from `.git/index` and the consumer must skip it if
/// it is missing, a symlink, or not a regular file on disk.
pub fn discover_stream(
    root: &Path,
    scope: &Scope,
    files: &fmtkit_config::Files,
    repository: &mut Repository,
    on_file: &(dyn Fn(SourceFile, bool) + Sync),
) -> Result<StreamDiscovery, DiscoverError> {
    let git = root.join(".git").exists();
    let (prefixes, missing) = resolve_paths(root, scope.cwd.as_deref(), &scope.paths)?;

    if prefixes.as_ref().is_some_and(Vec::is_empty) {
        return Ok(StreamDiscovery { discovery: Discovery { files: Vec::new(), missing, modules: Vec::new(), git }, superseded: Vec::new() });
    }

    if git && scope.all && scope.paths.is_empty() && prefixes.is_none() {
        let filter = Arc::new(Filter::new(root, &files.exclude, &scope.lanes, None)?);
        let (mut modules, superseded) = git::all_stream(repository, root, &filter, on_file)?;

        modules.sort_unstable();
        modules.dedup();

        return Ok(StreamDiscovery { discovery: Discovery { files: Vec::new(), missing, modules, git }, superseded });
    }

    let sink = |file: &SourceFile| on_file(file.clone(), false);
    let mut discovery = discover_with_sink(root, scope, files, None, repository, Some(&sink))?;

    discovery.files.clear();

    Ok(StreamDiscovery { discovery, superseded: Vec::new() })
}

/// What one walk found.
#[derive(Default)]
pub(crate) struct Walked {
    files: Vec<SourceFile>,
    modules: Vec<String>,
}

impl Walked {
    /// Record the file at `rel` if it is in scope, and its directory if it is a `go.mod`.
    fn see(&mut self, filter: &Filter, rel: &str) {
        match rel.rsplit_once('/') {
            Some((dir, "go.mod")) => self.modules.push(dir.to_owned()),
            None if rel == "go.mod" => self.modules.push(String::new()),
            _ => {}
        }

        if let Some(file) = filter.source_file(rel) {
            self.files.push(file);
        }
    }
}

/// Turn scope paths into root-relative prefixes. `None` covers the whole root;
/// `Some(empty)` means every given path was missing.
fn resolve_paths(root: &Path, cwd: Option<&Path>, paths: &[PathBuf]) -> Result<(Option<Vec<String>>, Vec<String>), DiscoverError> {
    if paths.is_empty() {
        return Ok((None, Vec::new()));
    }

    let cwd = match cwd {
        Some(cwd) => cwd.to_path_buf(),
        None => env::current_dir().map_err(|err| DiscoverError::Walk { path: PathBuf::from("."), message: err.to_string() })?,
    };
    let resolved_root = root.canonicalize().unwrap_or_else(|_| cwd.join(root));
    let mut prefixes = Vec::with_capacity(paths.len());
    let mut missing = Vec::new();
    let mut whole = false;

    for path in paths {
        let resolved = match cwd.join(path).canonicalize() {
            Ok(resolved) => resolved,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                missing.push(path.display().to_string());

                continue;
            }
            Err(err) => return Err(DiscoverError::Walk { path: path.clone(), message: err.to_string() }),
        };

        let Ok(rel) = resolved.strip_prefix(&resolved_root) else {
            return Err(DiscoverError::Outside { path: path.clone(), root: root.to_path_buf() });
        };

        let rel = to_slash(rel);

        whole |= rel.is_empty();
        prefixes.push(rel);
    }

    if whole {
        return Ok((None, missing));
    }

    prefixes.sort_unstable();
    prefixes.dedup();

    Ok((Some(prefixes), missing))
}

fn to_slash(path: &Path) -> String {
    let mut out = String::new();

    for component in path.components() {
        if !out.is_empty() {
            out.push('/');
        }

        out.push_str(&component.as_os_str().to_string_lossy());
    }

    out
}
