//! The Go lane: a client for the `fmtkit-go-helper` process and `go vet`.
//!
//! One helper serves a whole run. Requests are written as frames tagged with an
//! id and may be answered out of order; [`Helper::submit`] never waits for a
//! reply, and [`Ticket::wait`] blocks only the caller that needs it. The wire
//! format lives in [`proto`] and is specified in `go/helper/proto/PROTOCOL.md`.

mod client;
mod locate;
pub mod native;
pub mod proto;
mod vet;

use std::path::{Path, PathBuf};

use fmtkit_core::{ComplexityScore, Diagnostic, VetOutcome};

pub use client::{DEV_VERSION, Helper, StreamReceiver, StreamSender, Ticket, compatible, verify_helper};
pub use locate::{HELPER_NAME, helper as locate_helper, install_candidates};
pub use native::{NativeOutcome, try_process};
pub use vet::RULE as VET_RULE;

/// Names the helper executable, overriding the lookup beside `fmtkit`.
pub const HELPER_ENV: &str = "FMTKIT_GO_HELPER";

#[derive(Debug, thiserror::Error)]
pub enum GoError {
    #[error("go helper not found (looked for {0}); install fmtkit-go-helper beside fmtkit or set FMTKIT_GO_HELPER")]
    NotFound(PathBuf),
    #[error("go helper: {0}")]
    Spawn(String),
    #[error("go helper speaks protocol {found}, fmtkit {version} needs {expected}")]
    Version { found: String, expected: String, version: String },
    #[error("go helper died: {0}")]
    Crashed(String),
    #[error("go helper sent a malformed frame: {0}")]
    Protocol(String),
}

/// What the helper should do to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Steps {
    pub spacing: bool,
    pub gofmt: bool,
    pub goimports: bool,
    pub resolve_imports: bool,
    /// Score the final text.
    pub complexity: bool,
    /// `naming/max-name-words`' limit for package-level names, methods,
    /// fields and interface methods; 0 turns the check off.
    pub max_words: u32,
    /// Its limit for locals and parameters; 0 means `max_words`.
    pub max_local_words: u32,
    /// Report `naming/no-package-stutter`.
    pub package_stutter: bool,
    /// The `go/*` nesting and line-length checks; all off by default.
    pub lint: Limits,
    /// Check mode: omit output bytes and report complexity/lint against input on change.
    pub check_mode: bool,
    /// Read source bytes from `abs` directly on the helper's worker pool.
    pub read_from_disk: bool,
}

/// Limits for the report-only `go/*` checks. A zero limit turns its check off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Limits {
    /// `go/max-depth`: blocks nested inside one function.
    pub max_depth: u32,
    /// `go/max-nested-funcs`: function literals passed as call arguments, nested.
    pub max_nested_funcs: u32,
    /// `go/line-length`: columns per line.
    pub max_line_length: u32,
    /// Columns a tab advances to; 0 lets the helper count 4.
    pub tab_width: u32,
}

impl Limits {
    /// Every check off.
    pub const OFF: Self = Self { max_depth: 0, max_nested_funcs: 0, max_line_length: 0, tab_width: 0 };
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Repository-relative path; keys complexity scores and diagnostics.
    pub rel: String,
    /// Absolute path; goimports resolves the package from it.
    pub abs: PathBuf,
    pub source: Vec<u8>,
    pub steps: Steps,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    /// The formatted text; equal to the input when nothing changed.
    pub output: Vec<u8>,
    /// The steps that changed the text, in order: `spacing`, `gofmt`, `goimports`.
    pub applied: Vec<String>,
    /// Spacing rule findings against the input.
    pub violations: Vec<Diagnostic>,
    pub complexity: Vec<ComplexityScore>,
    /// `naming/*` and `go/*` findings against the final text, as errors.
    pub lint: Vec<Diagnostic>,
    /// The file could not be processed (a syntax error, usually).
    pub error: Option<String>,
    /// Whether formatting changed the input.
    pub changed: bool,
    /// Whether the file carries a generated marker (when `read_from_disk` is set).
    pub generated: bool,
}

/// Which packages `go vet` checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VetTargets {
    /// `./...` in each of these modules: repository-relative directories
    /// holding a `go.mod`, the root as the empty string.
    Modules(Vec<String>),
    /// The packages (directories) holding these repository-relative Go files.
    Files(Vec<String>),
}

/// Run `go vet` under `root`. Blocks; run it on its own thread.
///
/// Every module (a directory holding `go.mod`, outside `vendor`, `testdata`,
/// and `.`/`_` directories) is vetted from its own directory: with `./...`
/// for [`VetTargets::Modules`], or with just the packages holding the
/// listed files. Findings become [`VET_RULE`] diagnostics with
/// repository-relative paths. Vet is skipped, with the reason recorded, when
/// `go` is not on `PATH` or nothing in scope belongs to a module. With a
/// `memo`, a module whose inputs match a run that passed is not vetted again.
/// At most `jobs` build processes run at once across every module.
pub fn vet(root: &Path, targets: &VetTargets, memo: Option<&dyn VetMemo>, jobs: usize) -> VetOutcome {
    vet::run(root, targets, memo, jobs)
}

/// Remembers `go vet` outcomes by the digest of everything the run read, so an
/// identical run can be skipped.
pub trait VetMemo: Sync {
    /// Whether a run with these inputs passed before.
    fn passed(&self, key: &[u8; 32]) -> bool;

    /// Record that a run with these inputs passed.
    fn pass(&self, key: [u8; 32]);

    /// Cached diagnostics for a settled run with these inputs, if any.
    fn get(&self, key: &[u8; 32]) -> Option<Vec<Diagnostic>> {
        self.passed(key).then(Vec::new)
    }

    /// Record a settled run's deterministic diagnostics (empty for a clean pass).
    fn put(&self, key: [u8; 32], diagnostics: &[Diagnostic]) {
        if diagnostics.is_empty() {
            self.pass(key);
        }
    }
}
