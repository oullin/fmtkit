//! Runs one fmtkit invocation: discovers the files in scope, processes every
//! file in parallel across the script and Go lanes, runs `go vet` alongside,
//! judges complexity against the allow list, and returns a sorted [`Report`].

mod complexity;
mod go_lane;
mod graph_lane;
mod io_read;
mod progress;
mod script_lane;
mod type_aware_lane;
mod write;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::SystemTime;

use rayon::prelude::*;

use fmtkit_cache::{Cache, Key};
use fmtkit_config::Config;
use fmtkit_core::{Diagnostic, FileOutcome, Lane, Lang, Mode, REPORT_SCHEMA, Report, RunResult, Severity, VetOutcome};
use fmtkit_discover::{Discovery, Memory, Repository, Scope, SourceFile};
use fmtkit_go::{GoError, Helper, Steps, VetMemo, VetTargets, locate_helper};
use fmtkit_lint::{LintError, Linter, TypeAwareError};

use io_read::{IoGate, ReadFile, RootDir};

pub use progress::Progress;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Discover(#[from] fmtkit_discover::DiscoverError),
    #[error(transparent)]
    Lint(#[from] LintError),
    #[error(transparent)]
    Go(#[from] GoError),
    #[error(transparent)]
    TypeAware(#[from] TypeAwareError),
    #[error(transparent)]
    Graph(#[from] fmtkit_lint::graph::GraphError),
    #[error("worker pool: {0}")]
    Pool(String),
    #[error("{path}: unsupported file type")]
    Unsupported { path: String },
    #[error("{path}: {message}")]
    File { path: String, message: String },
}

impl EngineError {
    /// Whether the failure is fmtkit's own (exit 3) rather than the user's input (exit 2).
    pub fn is_internal(&self) -> bool {
        match self {
            Self::Go(_) | Self::Pool(_) => true,
            Self::TypeAware(e) => !e.is_setup(),
            _ => false,
        }
    }
}

/// How to run.
#[derive(Debug, Clone)]
pub struct Options {
    pub root: PathBuf,
    pub mode: Mode,
    pub scope: Scope,
    pub jobs: usize,
    pub cache: bool,
    /// Overrides the helper lookup.
    pub go_helper: Option<PathBuf>,
}

/// Either a ready linter or one built on the first cache miss.
pub(crate) enum LinterSlot<'a> {
    Ready(&'a Linter),
    Lazy { config: &'a fmtkit_config::Lint, cell: Box<OnceLock<Result<Linter, LintError>>> },
}

impl LinterSlot<'_> {
    pub(crate) fn get(&self) -> Result<&Linter, String> {
        match self {
            Self::Ready(linter) => Ok(linter),
            Self::Lazy { config, cell } => cell.get_or_init(|| Linter::new(config)).as_ref().map_err(ToString::to_string),
        }
    }
}

/// Shared, read-only state for one run.
pub(crate) struct Run<'a> {
    pub config: &'a Config,
    pub mode: Mode,
    pub cache: &'a Cache,
    pub linter: Option<&'a LinterSlot<'a>>,
    pub progress: &'a Progress,
}

/// Run fmtkit over the files `options.scope` selects.
pub fn run(config: &Config, options: &Options, progress: &Progress) -> Result<Report, EngineError> {
    let mut session = Session::default();
    let report = session.run(config, options, progress);

    session.persist();

    report
}

/// What a process that runs fmtkit many times keeps between runs. For each
/// root it has run (every work tree of a repository is one): the outcome
/// cache, the directory memory, and the git repository; a run with another
/// configuration or cache setting starts the root's stores over. Across
/// roots: the linter for the last configuration and the worker pool.
#[derive(Default)]
pub struct Session {
    roots: Vec<Root>,
    /// The linter, with the hash of the configuration it was built for.
    linter: Option<([u8; 32], Linter)>,
    pool: Option<(usize, rayon::ThreadPool)>,
    /// Whether every root is watched (see [`Session::watch`]).
    watching: bool,
}

struct Root {
    stores: Stores,
    repository: Repository,
}

struct Stores {
    root: PathBuf,
    config_hash: [u8; 32],
    enabled: bool,
    cache: Cache,
    /// Directory listings are kept beside the outcomes, and only when they are.
    memory: Option<Memory>,
}

impl Session {
    /// Run fmtkit over the files `options.scope` selects.
    pub fn run(&mut self, config: &Config, options: &Options, progress: &Progress) -> Result<Report, EngineError> {
        let config_hash = config.hash();
        let selected = selected_lanes(&options.scope);
        let lints = selected.contains(&Lane::Ts);

        if self.linter.as_ref().is_some_and(|(built_for, _)| *built_for != config_hash) {
            self.linter = None;
        }

        let at = if let Some(at) = self.roots.iter().position(|root| root.stores.root == options.root) {
            let stores = &mut self.roots[at].stores;

            if (stores.config_hash, stores.enabled) != (config_hash, options.cache) {
                stores.persist();
                *stores = Stores::open(&options.root, config_hash, options.cache);
            }

            at
        } else {
            let mut repository = Repository::default();

            if self.watching {
                repository.watch();
            }

            self.roots.push(Root { stores: Stores::open(&options.root, config_hash, options.cache), repository });
            self.roots.len() - 1
        };

        let Root { stores, repository } = &mut self.roots[at];

        stores.cache.next_run();

        let now = SystemTime::now();

        if let Some(memory) = &mut stores.memory {
            memory.next_run(now);
        }

        repository.next_run(now);

        let jobs = options.jobs.max(1);
        let (_, pool) = match self.pool.take() {
            Some((threads, pool)) if threads == jobs => self.pool.insert((threads, pool)),
            _ => self.pool.insert((jobs, rayon::ThreadPoolBuilder::new().num_threads(jobs).build().map_err(|e| EngineError::Pool(e.to_string()))?)),
        };

        let Stores { cache, memory, .. } = &*stores;
        let graph = graph_lane::prepare(config, &options.scope, &selected)?;
        let can_stream = !options.cache
            && options.mode == Mode::Check
            && !fmtkit_lint::has_type_aware_config(&config.lint)
            && options.scope.all
            && options.scope.paths.is_empty();

        if can_stream {
            return run_uncached_streaming(config, config_hash, options, cache, repository, &mut self.linter, progress, pool, graph.as_ref());
        }

        let cache_warm = options.cache && cache.path().is_some_and(Path::exists);
        let can_defer_linter = cache_warm && config.lint.type_aware.is_none() && config.lint.rules.is_empty();
        let eager_linter = lints && self.linter.is_none() && !can_defer_linter && (!options.cache || options.scope.all || !options.scope.paths.is_empty());

        let (discovery, built) = discover_and_load(config, options, cache, memory.as_ref(), repository, eager_linter);
        let discovery = discovery?;
        let (go_files, mut script_files): (Vec<SourceFile>, Vec<SourceFile>) = discovery.files.iter().cloned().partition(|f| f.lang == Lang::Go);

        progress.start(discovery.files.len());

        let linter_slot = prepare_linter(config, config_hash, &mut self.linter, built, &script_files, can_defer_linter)?;

        let (mut scripts, go, vet, types, to_check) = if script_files.is_empty() && go_files.is_empty() {
            let vet = vet_for(config, options, cache, &discovery, &go_files, false);

            (Vec::new(), None, vet, None, Vec::new())
        } else {
            if (!options.cache || !cache_warm) && script_files.len() > jobs {
                script_files.sort_unstable_by_key(|file| std::cmp::Reverse(file.size));
            }

            run_lanes(config, options, cache, linter_slot.as_ref(), progress, &discovery, &go_files, &script_files, pool)?
        };

        if let Some(LinterSlot::Lazy { cell, .. }) = linter_slot
            && let Some(Ok(linter)) = cell.into_inner()
        {
            self.linter = Some((config_hash, linter));
        }

        if let Some(types) = types {
            type_aware_lane::merge(&mut scripts, &to_check, types?);
        }

        let go = go.transpose()?.unwrap_or_default();
        let lanes = selected_lanes(&options.scope);
        let whole = options.scope.all && options.scope.paths.is_empty() && lanes.contains(&Lane::Ts);
        let orphans = if whole { stale_exemptions(&options.root, &config.lint) } else { Vec::new() };
        let mut files: Vec<FileOutcome> = scripts.into_iter().chain(go).chain(orphans).collect();

        graph_lane::run(graph.as_ref(), &options.root, pool, &mut files);
        files.sort_unstable_by(|a, b| a.file.cmp(&b.file));

        let complexity = complexity::evaluate(&options.root, &config.complexity, &lanes, &discovery.files, &files);

        progress.finish();

        // A path the user named that does not exist fails the run, as it did in 0.x.
        let result = if discovery.missing.is_empty() { verdict(options.mode, &files, complexity.is_empty(), &vet) } else { RunResult::Fail };

        Ok(Report { schema: REPORT_SCHEMA, mode: options.mode, result, files, complexity, vet, missing: discovery.missing })
    }

    /// Watch every root between runs, the ones to come included, so each run
    /// looks only at what changed since the one before (see
    /// [`Repository::watch`]).
    pub fn watch(&mut self) {
        self.watching = true;

        for root in &mut self.roots {
            root.repository.watch();
        }
    }

    /// Why watching a root stopped, once per failure.
    pub fn watch_failure(&mut self) -> Option<String> {
        self.roots.iter_mut().find_map(|root| root.repository.watch_failure())
    }

    /// Forget the roots that are no longer directories (a work tree that was
    /// removed), after writing what their runs learned, and release their
    /// watches; the roots forgotten.
    pub fn forget_missing(&mut self) -> Vec<PathBuf> {
        let (gone, kept): (Vec<Root>, Vec<Root>) = self.roots.drain(..).partition(|root| !root.stores.root.is_dir());

        self.roots = kept;

        gone.into_iter()
            .map(|mut root| {
                root.stores.persist();
                root.stores.root
            })
            .collect()
    }

    /// Write what the runs since the last call learned.
    pub fn persist(&mut self) {
        for root in &mut self.roots {
            root.stores.persist();
        }
    }
}

impl Stores {
    fn open(root: &Path, config_hash: [u8; 32], enabled: bool) -> Self {
        let cache = Cache::open(root, config_hash, enabled);
        let memory = cache.path().map(|path| Memory::open(path.with_extension("dirs")));

        Self { root: root.to_path_buf(), config_hash, enabled, cache, memory }
    }

    /// A failed write only costs a later process its warm start.
    fn persist(&mut self) {
        let _ = self.cache.flush();

        if let Some(memory) = &mut self.memory {
            let _ = memory.save();
        }
    }
}

fn prepare_linter<'a>(
    config: &'a Config,
    config_hash: [u8; 32],
    slot: &'a mut Option<([u8; 32], Linter)>,
    built: Option<Result<Linter, LintError>>,
    script_files: &[SourceFile],
    can_defer_linter: bool,
) -> Result<Option<LinterSlot<'a>>, EngineError> {
    let failed = match built {
        Some(Ok(linter)) => {
            *slot = Some((config_hash, linter));

            None
        }
        Some(Err(e)) => Some(e),
        None => None,
    };

    let has_lintable = script_files.iter().any(|f| f.lang.is_lintable());

    if has_lintable && slot.is_none() && !can_defer_linter {
        *slot = Some((
            config_hash,
            match failed {
                Some(e) => return Err(e.into()),
                None => Linter::new(&config.lint)?,
            },
        ));
    }

    let linter_slot = if !has_lintable {
        None
    } else if let Some((_, linter)) = slot.as_ref() {
        Some(LinterSlot::Ready(linter))
    } else {
        Some(LinterSlot::Lazy { config: &config.lint, cell: Box::new(OnceLock::new()) })
    };

    Ok(linter_slot)
}

enum ReadyItem {
    Ok(SourceFile, Vec<u8>),
    Err(SourceFile, std::io::Error),
}

/// Streaming fast path for uncached whole-repository runs (`--all --no-cache`):
/// overlaps `.git/index` streaming, background untracked walk, eager linter
/// build, helper version verification, 4-slot macOS-friendly `openat` reads,
/// and 16-core native Go + TypeScript/host compute in one unified pipeline.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn run_uncached_streaming(
    config: &Config,
    config_hash: [u8; 32],
    options: &Options,
    cache: &Cache,
    repository: &mut Repository,
    session_linter: &mut Option<([u8; 32], Linter)>,
    progress: &Progress,
    pool: &rayon::ThreadPool,
    graph: Option<&fmtkit_lint::graph::Graph>,
) -> Result<Report, EngineError> {
    let lanes = selected_lanes(&options.scope);
    let go_selected = lanes.contains(&Lane::Go);
    let lints = lanes.contains(&Lane::Ts);
    let need_scope = !config.complexity.allow.is_empty();
    let check_mode = options.mode == Mode::Check;
    let go_base = go_lane::base_steps(config, check_mode);

    let linter_slot = if !lints {
        None
    } else if let Some((_, linter)) = session_linter.as_ref() {
        Some(LinterSlot::Ready(linter))
    } else {
        Some(LinterSlot::Lazy { config: &config.lint, cell: Box::new(OnceLock::new()) })
    };

    let located_helper = go_selected.then(|| locate_helper(options.go_helper.as_deref()));
    let helper_path: Option<&Path> = match &located_helper {
        Some(Ok(path)) => Some(path.as_path()),
        _ => options.go_helper.as_deref(),
    };

    let root_dir = RootDir::open(&options.root);
    let state = Run { config, mode: options.mode, cache, linter: linter_slot.as_ref(), progress };
    let had_go_file = AtomicBool::new(false);
    let saw_lintable = AtomicBool::new(false);

    let (work_tx, work_rx) = crossbeam_channel::unbounded::<(SourceFile, bool)>();
    let (fb_tx, fb_rx) = crossbeam_channel::unbounded::<(SourceFile, Vec<u8>, Steps)>();

    let no_gate = IoGate::new(1);

    progress.start(0);

    let (discovery, worker_out, fb_out, vet_out, has_go_files) = thread::scope(|s| {
        // Pre-warm linter in parallel with `.git/index` loading so it is ready
        // before the first script file arrives.
        let linter_prewarm = match &linter_slot {
            Some(slot @ LinterSlot::Lazy { .. }) => Some(s.spawn(move || {
                let _ = slot.get();
            })),
            _ => None,
        };

        let fallback_thread = go_selected.then(|| {
            let state_ref = &state;
            let had_go_ref = &had_go_file;

            s.spawn(move || go_lane::run_fallback_stream(state_ref, helper_path, fb_rx, had_go_ref))
        });

        let discovery_thread = s.spawn(|| {
            let saw_go = AtomicBool::new(false);
            let on_file = |file: SourceFile, verify_regular: bool| {
                if file.lang == Lang::Go {
                    saw_go.store(true, Ordering::Relaxed);
                }

                progress.add_total(1);
                let _ = work_tx.send((file, verify_regular));
            };

            let disc = fmtkit_discover::discover_stream(&options.root, &options.scope, &config.files, repository, &on_file);

            drop(work_tx);

            let has_go = saw_go.load(Ordering::Relaxed);
            let vet = match &disc {
                Ok(stream) if config.go.vet && go_selected => Some(vet_for(config, options, cache, &stream.discovery, &[], has_go)),
                _ => None,
            };

            (disc, vet, has_go)
        });

        let workers = pool.current_num_threads();
        let reader_count = if cfg!(target_os = "macos") { workers.clamp(1, 3) } else { workers.clamp(1, 8) };
        let queue_cap = (workers * 4).max(32);
        let (ready_tx, ready_rx) = crossbeam_channel::bounded::<ReadyItem>(queue_cap);
        let (buf_tx, buf_rx) = crossbeam_channel::bounded::<Vec<u8>>(queue_cap + reader_count);

        for _ in 0..queue_cap {
            let _ = buf_tx.try_send(Vec::with_capacity(16 << 10));
        }

        let mut reader_handles = Vec::with_capacity(reader_count);

        for _ in 0..reader_count {
            let work_rx = work_rx.clone();
            let ready_tx = ready_tx.clone();
            let buf_rx = buf_rx.clone();
            let buf_tx_r = buf_tx.clone();
            let root_ref = &root_dir;
            let gate_ref = &no_gate;

            reader_handles.push(s.spawn(move || {
                while let Ok((file, verify_regular)) = work_rx.recv() {
                    let mut buf = buf_rx.try_recv().unwrap_or_else(|_| Vec::with_capacity(16 << 10));

                    match root_ref.read_into(gate_ref, &file.rel, &file.abs, file.size, verify_regular, &mut buf) {
                        ReadFile::Ok => {
                            let _ = ready_tx.send(ReadyItem::Ok(file, buf));
                        }
                        ReadFile::Skip => {
                            progress.tick();
                            let _ = buf_tx_r.try_send(buf);
                        }
                        ReadFile::Err(e) => {
                            let _ = buf_tx_r.try_send(buf);
                            let _ = ready_tx.send(ReadyItem::Err(file, e));
                        }
                    }
                }
            }));
        }

        drop(ready_tx);

        let worker_out: Vec<(Vec<FileOutcome>, Vec<SourceFile>)> = pool.install(|| {
            (0..workers)
                .into_par_iter()
                .map(|_| {
                    let fb_tx = fb_tx.clone();
                    let buf_tx = buf_tx.clone();
                    let mut local_outcomes = Vec::new();
                    let mut local_scope = Vec::new();

                    while let Ok(item) = ready_rx.recv() {
                        let (file, read_buf) = match item {
                            ReadyItem::Ok(file, buf) => (file, buf),
                            ReadyItem::Err(file, e) => {
                                progress.tick();

                                if need_scope {
                                    local_scope.push(file.clone());
                                }

                                local_outcomes.push(FileOutcome::failed(&file.rel, Some(file.lang), format!("read: {e}")));

                                continue;
                            }
                        };

                        if need_scope {
                            local_scope.push(file.clone());
                        }

                        if file.lang == Lang::Go {
                            match go_lane::process_native_bytes(&state, go_base, &file, &read_buf) {
                                go_lane::NativeDispatch::Generated => {
                                    progress.tick();
                                }
                                go_lane::NativeDispatch::Done(outcome) => {
                                    had_go_file.store(true, Ordering::Relaxed);
                                    progress.tick();
                                    local_outcomes.push(outcome);
                                }
                                go_lane::NativeDispatch::Fallback(file_steps) => {
                                    had_go_file.store(true, Ordering::Relaxed);
                                    let _ = fb_tx.send((file, read_buf, file_steps));
                                    continue;
                                }
                            }
                        } else {
                            if file.lang.is_lintable() {
                                saw_lintable.store(true, Ordering::Relaxed);
                            }

                            if let Some(outcome) = script_lane::process_bytes(&state, &file, &read_buf) {
                                local_outcomes.push(outcome);
                            }
                        }

                        if read_buf.capacity() <= (4 << 20) {
                            let _ = buf_tx.try_send(read_buf);
                        }
                    }

                    (local_outcomes, local_scope)
                })
                .collect()
        });

        for handle in reader_handles {
            join(handle);
        }

        drop(fb_tx);

        if let Some(prewarm) = linter_prewarm {
            let _ = prewarm.join();
        }

        let (disc, vet, has_go) = join(discovery_thread);
        let fb = fallback_thread.map(join);

        (disc, worker_out, fb, vet, has_go)
    });

    let fmtkit_discover::StreamDiscovery { discovery, superseded } = discovery?;

    if let Some(LinterSlot::Lazy { cell, .. }) = linter_slot {
        match cell.into_inner() {
            Some(Ok(linter)) => {
                *session_linter = Some((config_hash, linter));
            }
            Some(Err(err)) if saw_lintable.load(Ordering::Relaxed) => return Err(err.into()),
            _ => {}
        }
    }

    if had_go_file.load(Ordering::Relaxed)
        && let Some(Err(err)) = located_helper
    {
        return Err(err.into());
    }

    let fb_outcomes = match fb_out {
        Some(Ok(out)) => out,
        Some(Err(err)) if had_go_file.load(Ordering::Relaxed) => return Err(err.into()),
        _ => Vec::new(),
    };

    let mut files = Vec::new();
    let mut scope_files = Vec::new();

    for (mut outcomes, mut scoped) in worker_out {
        files.append(&mut outcomes);
        scope_files.append(&mut scoped);
    }

    files.extend(fb_outcomes);

    if !superseded.is_empty() {
        let drop_set: std::collections::HashSet<&str> = superseded.iter().map(String::as_str).collect();

        files.retain(|outcome| !drop_set.contains(outcome.file.as_str()));
        scope_files.retain(|file| !drop_set.contains(file.rel.as_str()));
    }

    if lints {
        files.extend(stale_exemptions(&options.root, &config.lint));
    }

    graph_lane::run(graph, &options.root, pool, &mut files);
    files.sort_unstable_by(|a, b| a.file.cmp(&b.file));

    let vet = vet_out.unwrap_or_else(|| vet_for(config, options, cache, &discovery, &[], has_go_files));
    let complexity = complexity::evaluate(&options.root, &config.complexity, &lanes, &scope_files, &files);

    progress.finish();

    let result = if discovery.missing.is_empty() { verdict(options.mode, &files, complexity.is_empty(), &vet) } else { RunResult::Fail };

    Ok(Report { schema: REPORT_SCHEMA, mode: options.mode, result, files, complexity, vet, missing: discovery.missing })
}

/// Overlap loading the outcome cache, directory memory, and linter with discovery.
fn discover_and_load(
    config: &Config,
    options: &Options,
    cache: &Cache,
    memory: Option<&Memory>,
    repository: &mut Repository,
    eager_linter: bool,
) -> (Result<Discovery, fmtkit_discover::DiscoverError>, Option<Result<Linter, LintError>>) {
    thread::scope(|s| {
        s.spawn(|| cache.load());

        let linter = eager_linter.then(|| s.spawn(|| Linter::new(&config.lint)));

        if let Some(memory) = memory {
            s.spawn(|| memory.load());
        }

        let discovery = fmtkit_discover::discover_with(&options.root, &options.scope, &config.files, memory, repository);

        (discovery, linter.map(join))
    })
}

/// Format `source` as if it were the file at `path`, returning the new text.
/// Nothing is read from or written to disk, and the cache is not used.
pub fn format_text(config: &Config, root: &Path, path: &Path, source: &str, go_helper: Option<&Path>) -> Result<String, EngineError> {
    let display = path.to_string_lossy().replace('\\', "/");
    let lang = Lang::from_path(path).ok_or_else(|| EngineError::Unsupported { path: display.clone() })?;
    let rel = path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/");
    let abs = if path.is_absolute() { path.to_path_buf() } else { root.join(path) };

    if lang == Lang::Go {
        let helper = Helper::spawn(go_helper)?;
        let reply = go_lane::format_one(&helper, config, &rel, &abs, source.as_bytes().to_vec())?;

        helper.shutdown()?;

        return match reply.error {
            Some(message) => Err(EngineError::File { path: display, message }),
            None => String::from_utf8(reply.output).map_err(|_| EngineError::File { path: display, message: "output is not UTF-8".into() }),
        };
    }

    let linter = if lang.is_lintable() { Some(Linter::new(&config.lint)?) } else { None };

    script_lane::format_text(config, linter.as_ref(), &rel, lang, source).map_err(|message| EngineError::File { path: display, message })
}

type LaneOutputs =
    (Vec<FileOutcome>, Option<Result<Vec<FileOutcome>, GoError>>, VetOutcome, Option<Result<fmtkit_lint::TypeAwareLint, TypeAwareError>>, Vec<String>);

#[allow(clippy::too_many_arguments)]
fn run_lanes(
    config: &Config,
    options: &Options,
    cache: &Cache,
    linter_slot: Option<&LinterSlot<'_>>,
    progress: &Progress,
    discovery: &Discovery,
    go_files: &[SourceFile],
    script_files: &[SourceFile],
    pool: &rayon::ThreadPool,
) -> Result<LaneOutputs, EngineError> {
    let ready_linter = match linter_slot {
        Some(LinterSlot::Ready(linter)) => Some(*linter),
        _ => None,
    };
    let state = Run { config, mode: options.mode, cache, linter: linter_slot, progress };
    let to_check = type_aware_lane::files(ready_linter, script_files);

    // A run that needs tsrs and cannot find it stops before writing anything.
    let tsrs = match ready_linter.filter(|_| !to_check.is_empty()) {
        Some(linter) => Some((linter, linter.locate_tsrs(&options.root)?)),
        None => None,
    };

    // tsrs reads the files from disk: in check mode, which writes
    // nothing, it runs beside the other lanes; in format mode, after them.
    let beside = options.mode == Mode::Check;
    let type_aware = |(linter, tsrs): &(&Linter, PathBuf)| type_aware_lane::run(&options.root, linter, tsrs, &to_check);

    let root_dir = RootDir::open(&options.root);
    let io_gate = IoGate::new(pool.current_num_threads());

    let (scripts, go, vet, types) = thread::scope(|s| {
        let vet = s.spawn(|| vet_for(config, options, cache, discovery, go_files, !go_files.is_empty()));
        let go = (!go_files.is_empty()).then(|| s.spawn(|| go_lane::process(&state, &root_dir, &io_gate, options.go_helper.as_deref(), None, go_files, pool)));
        let types = tsrs.as_ref().filter(|_| beside).map(|tsrs| s.spawn(|| type_aware(tsrs)));
        let scripts: Vec<FileOutcome> = if script_files.is_empty() {
            Vec::new()
        } else {
            let next = AtomicUsize::new(0);
            let workers = pool.current_num_threads().min(script_files.len());

            pool.install(|| {
                (0..workers)
                    .into_par_iter()
                    .flat_map_iter(|_| {
                        let mut local = Vec::new();
                        let mut read_buf = Vec::with_capacity(16 << 10);

                        loop {
                            let idx = next.fetch_add(1, Ordering::Relaxed);

                            if idx >= script_files.len() {
                                break;
                            }

                            if let Some(outcome) = script_lane::process(&state, &root_dir, &io_gate, &script_files[idx], &mut read_buf) {
                                local.push(outcome);
                            }

                            if read_buf.capacity() > (4 << 20) {
                                read_buf = Vec::with_capacity(16 << 10);
                            }
                        }

                        local
                    })
                    .collect()
            })
        };

        (scripts, go.map(join), join(vet), types.map(join))
    });

    let types = types.or_else(|| tsrs.as_ref().map(type_aware));

    Ok((scripts, go, vet, types, to_check))
}

fn vet_for(config: &Config, options: &Options, cache: &Cache, discovery: &Discovery, go_files: &[SourceFile], has_go_files: bool) -> VetOutcome {
    if !config.go.vet {
        return VetOutcome { skipped: Some("disabled by [go] vet".into()), ..VetOutcome::default() };
    }

    if !selected_lanes(&options.scope).contains(&Lane::Go) {
        return VetOutcome { skipped: Some("the Go lane is not selected".into()), ..VetOutcome::default() };
    }

    let every_module = options.scope.all && options.scope.paths.is_empty();

    if !has_go_files && go_files.is_empty() && !(every_module && discovery.git) {
        return VetOutcome { skipped: Some("no Go files in scope".into()), ..VetOutcome::default() };
    }

    let targets =
        if every_module { VetTargets::Modules(discovery.modules.clone()) } else { VetTargets::Files(go_files.iter().map(|f| f.rel.clone()).collect()) };

    let memo = cache.is_enabled().then_some(Marks(cache));

    fmtkit_go::vet(&options.root, &targets, memo.as_ref().map(|memo| memo as &dyn VetMemo), options.jobs.max(1))
}

/// Vet outcomes kept in the cache.
struct Marks<'a>(&'a Cache);

impl VetMemo for Marks<'_> {
    fn passed(&self, key: &[u8; 32]) -> bool {
        self.0.marked(&Key(*key))
    }

    fn pass(&self, key: [u8; 32]) {
        self.0.mark(Key(key));
    }

    fn get(&self, key: &[u8; 32]) -> Option<Vec<Diagnostic>> {
        self.0.get_vet(&Key(*key)).or_else(|| self.0.marked(&Key(*key)).then(Vec::new))
    }

    fn put(&self, key: [u8; 32], diagnostics: &[Diagnostic]) {
        self.0.put_vet(Key(key), diagnostics);
    }
}

/// The rule a stale `[[lint.exempt]]` path is reported under.
const STALE_EXEMPTION_RULE: &str = "lint/exempt";

/// One error per exact exemption path (a pattern with no glob) that names
/// nothing in the repository, so the list only shrinks. Glob patterns are not
/// judged.
fn stale_exemptions(root: &Path, lint: &fmtkit_config::Lint) -> Vec<FileOutcome> {
    let mut stale: std::collections::BTreeMap<&str, Vec<Diagnostic>> = std::collections::BTreeMap::new();

    for entry in &lint.exempt {
        for path in entry.exact_paths().filter(|path| !path.is_empty() && !root.join(path).exists()) {
            stale.entry(path).or_default().push(Diagnostic {
                rule: STALE_EXEMPTION_RULE.to_owned(),
                file: path.to_owned(),
                line: 0,
                column: 0,
                message: format!("exempt entry for {:?} names a path that does not exist", entry.rule),
                severity: Severity::Error,
            });
        }
    }

    stale.into_iter().map(|(path, lint)| FileOutcome { lint, ..FileOutcome::new(path, Lang::from_path(Path::new(path))) }).collect()
}

/// Join a scoped thread, re-raising its panic here.
fn join<T>(handle: thread::ScopedJoinHandle<'_, T>) -> T {
    handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

fn selected_lanes(scope: &Scope) -> Vec<Lane> {
    if scope.lanes.is_empty() { vec![Lane::Ts, Lane::Go] } else { scope.lanes.clone() }
}

/// Lint warnings are reported but never fail a run, as oxlint's own exit code
/// treats them; only `error` rules do.
fn verdict(mode: Mode, files: &[FileOutcome], complexity_clean: bool, vet: &VetOutcome) -> RunResult {
    let unresolved =
        files.iter().any(|f| f.error.is_some() || f.lint.iter().any(|d| d.severity == Severity::Error) || (mode == Mode::Check && !f.violations.is_empty()));

    if unresolved || !complexity_clean || !vet.errors.is_empty() {
        return RunResult::Fail;
    }

    match (mode, files.iter().any(|f| f.changed)) {
        (Mode::Check, true) => RunResult::Fail,
        (Mode::Format, true) => RunResult::Fixed,
        _ => RunResult::Pass,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changed() -> FileOutcome {
        FileOutcome { changed: true, ..FileOutcome::new("a.ts", Some(Lang::Ts)) }
    }

    #[test]
    fn verdicts() {
        let vet = VetOutcome::default();
        let violation = Diagnostic { rule: "spacing".into(), file: "a.go".into(), line: 1, column: 0, message: "m".into(), severity: Severity::Error };
        let violating = FileOutcome { violations: vec![violation], ..changed() };

        assert_eq!(verdict(Mode::Format, &[], true, &vet), RunResult::Pass);
        assert_eq!(verdict(Mode::Format, &[changed()], true, &vet), RunResult::Fixed);
        assert_eq!(verdict(Mode::Check, &[changed()], true, &vet), RunResult::Fail);
        assert_eq!(verdict(Mode::Format, std::slice::from_ref(&violating), true, &vet), RunResult::Fixed);
        assert_eq!(verdict(Mode::Check, &[violating], true, &vet), RunResult::Fail);
        assert_eq!(verdict(Mode::Format, &[], false, &vet), RunResult::Fail);
    }

    #[test]
    fn only_lint_errors_fail_a_run() {
        let vet = VetOutcome::default();
        let lint = |severity| FileOutcome {
            lint: vec![Diagnostic { rule: "eslint/eqeqeq".into(), file: "a.ts".into(), line: 1, column: 1, message: "m".into(), severity }],
            ..FileOutcome::new("a.ts", Some(Lang::Ts))
        };

        assert_eq!(verdict(Mode::Check, &[lint(Severity::Warning)], true, &vet), RunResult::Pass);
        assert_eq!(verdict(Mode::Check, &[lint(Severity::Error)], true, &vet), RunResult::Fail);
        assert_eq!(verdict(Mode::Format, &[lint(Severity::Error)], true, &vet), RunResult::Fail);
    }

    #[test]
    fn uncached_streaming_and_explicit_paths_cover_native_fallback_and_scripts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        let status = std::process::Command::new("git").args(["init", "-q"]).current_dir(root).status().expect("git init");
        assert!(status.success());

        std::fs::write(root.join("clean.go"), "package demo\n\nfunc ok() int {\n\treturn 1\n}\n").unwrap();
        std::fs::write(root.join("dirty.go"), "package demo\n\nfunc bad() {x:=1}\n").unwrap();
        std::fs::write(root.join("gen.go"), "// Code generated by tool. DO NOT EDIT.\n\npackage demo\n\nvar x=1\n").unwrap();
        std::fs::write(root.join("gone.go"), "package demo\n").unwrap();
        std::fs::write(root.join("app.ts"), "export const answer = 42;\n").unwrap();

        for args in [
            &["-c", "user.name=t", "-c", "user.email=t@e", "-c", "commit.gpgsign=false", "add", "-A"][..],
            &["-c", "user.name=t", "-c", "user.email=t@e", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"][..],
        ] {
            assert!(std::process::Command::new("git").args(args).current_dir(root).status().unwrap().success());
        }

        // Delete a tracked file in the worktree to exercise ReadFile::Skip.
        std::fs::remove_file(root.join("gone.go")).unwrap();

        let mut config = Config::default();

        config.go.vet = false;
        config.complexity.allow.push(fmtkit_config::AllowEntry { key: "clean.go#ok".into(), reason: "test".into() });

        let go_helper = std::env::var_os("FMTKIT_GO_HELPER").map(PathBuf::from);
        let mut session = Session::default();
        let progress = Progress::default();

        // 1. Streaming `--all --no-cache` path (native Go + fallback Go + generated Go + skipped Go + TS).
        let stream_opts = Options {
            root: root.to_path_buf(),
            mode: Mode::Check,
            scope: Scope { all: true, ..Scope::default() },
            jobs: 4,
            cache: false,
            go_helper: go_helper.clone(),
        };
        let report = session.run(&config, &stream_opts, &progress).expect("streaming run");
        let names: Vec<&str> = report.files.iter().map(|f| f.file.as_str()).collect();

        assert_eq!(names, vec!["app.ts", "clean.go", "dirty.go"]);
        assert!(report.files.iter().any(|f| f.file == "dirty.go" && f.changed));

        // 2. Streaming with 0 Go fallbacks (clean Go only) exercises verify_helper path.
        let clean_only_dir = tempfile::tempdir().expect("tempdir2");

        std::fs::write(clean_only_dir.path().join("ok.go"), "package demo\n\nfunc ok() int {\n\treturn 1\n}\n").unwrap();

        let clean_opts = Options {
            root: clean_only_dir.path().to_path_buf(),
            mode: Mode::Check,
            scope: Scope { all: true, ..Scope::default() },
            jobs: 2,
            cache: false,
            go_helper: go_helper.clone(),
        };
        let clean_report = session.run(&config, &clean_opts, &progress).expect("clean streaming run");

        assert_eq!(clean_report.files.len(), 1);
        assert!(!clean_report.files[0].changed);

        // 3. Explicit paths `--no-cache` exercises non-streaming `process_uncached` + `run_fallback_worker` + `script_lane::process`.
        let path_opts = Options {
            root: root.to_path_buf(),
            mode: Mode::Check,
            scope: Scope {
                all: false,
                paths: vec![PathBuf::from("clean.go"), PathBuf::from("dirty.go"), PathBuf::from("app.ts")],
                cwd: Some(root.to_path_buf()),
                ..Scope::default()
            },
            jobs: 4,
            cache: false,
            go_helper,
        };
        let path_report = session.run(&config, &path_opts, &progress).expect("explicit path run");
        let path_names: Vec<&str> = path_report.files.iter().map(|f| f.file.as_str()).collect();

        assert_eq!(path_names, vec!["app.ts", "clean.go", "dirty.go"]);

        // 4. Case-only rename under `core.ignoreCase = true` reports the worktree spelling without duplicating the index spelling.
        assert!(std::process::Command::new("git").args(["config", "core.ignoreCase", "true"]).current_dir(root).status().unwrap().success());
        std::fs::rename(root.join("app.ts"), root.join("App.ts")).unwrap();

        let renamed_report = session.run(&config, &stream_opts, &progress).expect("case-only rename streaming run");
        let renamed_names: Vec<&str> = renamed_report.files.iter().map(|f| f.file.as_str()).collect();

        assert_eq!(renamed_names, vec!["App.ts", "clean.go", "dirty.go"]);
    }
}
