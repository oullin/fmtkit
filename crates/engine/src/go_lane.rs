use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{OnceLock, mpsc};
use std::thread;

use rayon::prelude::*;

use fmtkit_cache::{Fresh, Lookup};
use fmtkit_config::Config;
use fmtkit_core::{FileOutcome, Lang, Mode, is_test_file};
use fmtkit_discover::SourceFile;
use fmtkit_go::{GoError, Helper, Limits, NativeOutcome, Reply, Request, Steps, Ticket, locate_helper, try_process, verify_helper};

use crate::io_read::{IoGate, ReadFile, RootDir};
use crate::{Run, write};

enum Pending<'f> {
    Done(Option<FileOutcome>),
    Waiting { file: &'f SourceFile, fresh: Fresh, ticket: Ticket },
}

/// Result of attempting to process an already-read Go file natively.
pub(crate) enum NativeDispatch {
    Generated,
    Done(FileOutcome),
    Fallback(Steps),
}

pub(crate) fn base_steps(config: &Config, check_mode: bool) -> Steps {
    Steps {
        spacing: config.go.spacing,
        gofmt: config.go.gofmt,
        goimports: config.go.goimports,
        resolve_imports: config.go.resolve_imports,
        check_mode,
        read_from_disk: false,
        ..checks(config)
    }
}

pub(crate) fn process_native_bytes(run: &Run<'_>, base: Steps, file: &SourceFile, bytes: &[u8]) -> NativeDispatch {
    if std::str::from_utf8(bytes).is_ok_and(fmtkit_discover::is_generated) {
        return NativeDispatch::Generated;
    }

    let mut file_steps = base;

    file_steps.complexity = !is_test_file(&file.abs);

    match try_process(&file.rel, bytes, file_steps) {
        NativeOutcome::Done(reply) => NativeDispatch::Done(reply_to_outcome(run, file, reply)),
        NativeOutcome::Fallback => NativeDispatch::Fallback(file_steps),
    }
}

/// Consume streamed Go fallback files, spawning `fmtkit-go-helper` lazily on
/// the first fallback. If no file falls back and `had_go_file` is set, waits on
/// `verify` (started concurrently when Go files were first seen) or verifies
/// the helper banner directly.
pub(crate) fn run_fallback_stream(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    fb_rx: &crossbeam_channel::Receiver<(SourceFile, Vec<u8>, Steps)>,
    had_go_file: &AtomicBool,
    verify: Option<thread::ScopedJoinHandle<'_, Result<(), GoError>>>,
) -> Result<Vec<FileOutcome>, GoError> {
    let Ok(first) = fb_rx.recv() else {
        if let Some(handle) = verify {
            handle.join().unwrap_or_else(|_| Err(GoError::Crashed("helper verify panicked".into())))?;
        } else if had_go_file.load(Ordering::Relaxed) {
            verify_helper(go_helper)?;
        }

        return Ok(Vec::new());
    };

    let helper = Helper::spawn(go_helper)?;
    let (mut sender, rx) = helper.start_stream()?;
    let mut fb_files = Vec::new();

    let mut push_one = |(file, source, file_steps): (SourceFile, Vec<u8>, Steps)| -> Result<(), GoError> {
        let req = Request { rel: file.rel.clone(), abs: file.abs.clone(), source, steps: file_steps };

        fb_files.push(file);
        sender.push(req)?;

        Ok(())
    };

    push_one(first)?;

    for item in fb_rx {
        push_one(item)?;
    }

    let _ = sender.finish();

    let mut out = Vec::with_capacity(fb_files.len());

    for _ in 0..fb_files.len() {
        let (index, reply) = rx.recv()?;
        let file = &fb_files[index];

        run.progress.tick();

        if !reply.generated {
            out.push(reply_to_outcome(run, file, reply));
        }
    }

    helper.shutdown()?;

    if let Some(handle) = verify {
        handle.join().unwrap_or_else(|_| Err(GoError::Crashed("helper verify panicked".into())))?;
    }

    Ok(out)
}

/// Look every Go file up in the cache and stream misses straight to the helper
/// as they are read, then collect the replies. When the cache is disabled
/// (`--no-cache`), every Go file is processed natively in Rust across Rayon
/// workers with bounded-concurrency `openat` reads, lazily streaming only
/// fallback files to `fmtkit-go-helper`. When the cache is enabled, the helper
/// is started lazily on the first fallback, so a warm run never starts or stops it.
pub fn process(
    run: &Run<'_>,
    root: &RootDir,
    gate: &IoGate,
    go_helper: Option<&Path>,
    eager_helper: Option<Result<Helper, GoError>>,
    files: &[SourceFile],
    pool: &rayon::ThreadPool,
) -> Result<Vec<FileOutcome>, GoError> {
    let check_mode = run.mode == Mode::Check;

    if !run.cache.is_enabled() {
        return process_uncached(run, root, gate, go_helper, eager_helper, files, check_mode, pool);
    }

    let helper_cell: OnceLock<Result<Helper, String>> = OnceLock::new();
    let located_cell: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    let spawn_err: OnceLock<GoError> = OnceLock::new();
    let had_miss = AtomicBool::new(false);
    let mut eager_err: Option<GoError> = None;

    match eager_helper {
        Some(Ok(helper)) => {
            let _ = helper_cell.set(Ok(helper));
        }
        Some(Err(err)) => {
            eager_err = Some(err);
        }
        None => {}
    }

    let pending: Result<Vec<Pending<'_>>, GoError> = pool.install(|| {
        files.par_iter().map(|file| read_and_submit(run, go_helper, &located_cell, &helper_cell, &spawn_err, &had_miss, check_mode, file)).collect()
    });

    let helper = helper_cell.into_inner().and_then(Result::ok);
    let pending = match pending {
        Ok(pending) => pending,
        Err(err) => {
            if let Some(err) = spawn_err.into_inner() {
                return Err(err);
            }

            return Err(err);
        }
    };

    let outcomes = collect(run, pending)?;

    if let Some(helper) = helper {
        helper.shutdown()?;
    } else if had_miss.load(Ordering::Relaxed) {
        if let Some(err) = eager_err {
            return Err(err);
        }

        let located = located_cell.get().and_then(|r| r.as_ref().ok()).map(PathBuf::as_path).or(go_helper);

        verify_helper(located)?;
    }

    Ok(outcomes)
}

/// Fast path for `--no-cache`: process every Go file natively in Rust across
/// the Rayon pool (LPT largest-first via an atomic work queue), while a
/// dedicated background feeder thread lazily spawns `fmtkit-go-helper` on the
/// first fallback and streams fallback requests concurrently without ever
/// blocking Rayon workers.
fn run_fallback_worker(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    eager_helper: Option<Result<Helper, GoError>>,
    files: &[SourceFile],
    fb_rx: &mpsc::Receiver<(usize, Vec<u8>, Steps)>,
    verify: Option<thread::ScopedJoinHandle<'_, Result<(), GoError>>>,
) -> Result<Vec<FileOutcome>, GoError> {
    let Ok(first) = fb_rx.recv() else {
        match eager_helper {
            Some(Ok(helper)) => helper.shutdown()?,
            Some(Err(err)) => return Err(err),
            None => {
                if let Some(handle) = verify {
                    handle.join().unwrap_or_else(|_| Err(GoError::Crashed("helper verify panicked".into())))?;
                } else {
                    verify_helper(go_helper)?;
                }
            }
        }

        return Ok(Vec::new());
    };

    let helper = match eager_helper {
        Some(res) => res?,
        None => Helper::spawn(go_helper)?,
    };
    let (mut sender, rx) = helper.start_stream()?;
    let mut fb_files = Vec::new();

    let mut push_one = |(idx, source, file_steps): (usize, Vec<u8>, Steps)| -> Result<(), GoError> {
        let file = &files[idx];

        fb_files.push(file);
        sender.push(Request { rel: file.rel.clone(), abs: file.abs.clone(), source, steps: file_steps })?;

        Ok(())
    };

    push_one(first)?;

    for item in fb_rx {
        push_one(item)?;
    }

    let _ = sender.finish();

    let mut out = Vec::with_capacity(fb_files.len());

    for _ in 0..fb_files.len() {
        let (index, reply) = rx.recv()?;
        let file = fb_files[index];

        run.progress.tick();

        if !reply.generated {
            out.push(reply_to_outcome(run, file, reply));
        }
    }

    helper.shutdown()?;

    if let Some(handle) = verify {
        handle.join().unwrap_or_else(|_| Err(GoError::Crashed("helper verify panicked".into())))?;
    }

    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn process_uncached(
    run: &Run<'_>,
    root: &RootDir,
    gate: &IoGate,
    go_helper: Option<&Path>,
    eager_helper: Option<Result<Helper, GoError>>,
    files: &[SourceFile],
    check_mode: bool,
    pool: &rayon::ThreadPool,
) -> Result<Vec<FileOutcome>, GoError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }

    let base = base_steps(run.config, check_mode);

    // Sort indices by size descending (zero-syscall LPT from git index) so
    // large files and any large fallbacks start at t=0.
    let mut order: Vec<usize> = (0..files.len()).collect();

    if files.len() > pool.current_num_threads() {
        order.sort_unstable_by_key(|&i| std::cmp::Reverse(files[i].size));
    }

    // Verify a helper binary is available for any fallback files without spawning it yet.
    let located = if eager_helper.is_none() { Some(locate_helper(go_helper)?) } else { None };
    let fallback_helper_path = located.as_deref().or(go_helper);

    let (fb_tx, fb_rx) = mpsc::channel::<(usize, Vec<u8>, Steps)>();
    let workers = pool.current_num_threads().min(files.len());
    let next = AtomicUsize::new(0);

    let (native_outcomes, fallback_outcomes) = thread::scope(|s| {
        let verify_handle = (eager_helper.is_none() && files.len() > 1).then(|| s.spawn(move || verify_helper(fallback_helper_path)));
        let fallback_thread = s.spawn(move || run_fallback_worker(run, fallback_helper_path, eager_helper, files, &fb_rx, verify_handle));

        let native: Vec<FileOutcome> = pool.install(|| {
            (0..workers)
                .into_par_iter()
                .flat_map_iter(|_| {
                    let tx = fb_tx.clone();
                    let mut local = Vec::new();
                    let mut read_buf = Vec::with_capacity(16 << 10);

                    loop {
                        let pos = next.fetch_add(1, Ordering::Relaxed);

                        if pos >= order.len() {
                            break;
                        }

                        let file_idx = order[pos];
                        let file = &files[file_idx];

                        match root.read_into(gate, &file.rel, &file.abs, file.size, false, &mut read_buf) {
                            ReadFile::Ok => {}
                            ReadFile::Skip => {
                                run.progress.tick();

                                continue;
                            }
                            ReadFile::Err(e) => {
                                run.progress.tick();
                                local.push(FileOutcome::failed(&file.rel, Some(Lang::Go), format!("read: {e}")));

                                continue;
                            }
                        }

                        match process_native_bytes(run, base, file, &read_buf) {
                            NativeDispatch::Generated => {
                                run.progress.tick();
                            }
                            NativeDispatch::Done(outcome) => {
                                run.progress.tick();
                                local.push(outcome);
                            }
                            NativeDispatch::Fallback(file_steps) => {
                                let _ = tx.send((file_idx, read_buf.clone(), file_steps));
                            }
                        }
                    }

                    local
                })
                .collect()
        });

        drop(fb_tx);

        let fb = fallback_thread.join().unwrap_or_else(|_| Err(GoError::Crashed("fallback worker panicked".into())));

        (native, fb)
    });

    let mut outcomes = native_outcomes;

    outcomes.extend(fallback_outcomes?);

    Ok(outcomes)
}

fn reply_to_outcome(run: &Run<'_>, file: &SourceFile, reply: Reply) -> FileOutcome {
    let mut outcome = FileOutcome::new(&file.rel, Some(Lang::Go));

    if let Some(error) = reply.error {
        outcome.error = Some(error);

        return outcome;
    }

    outcome.changed = reply.changed;
    outcome.applied = reply.applied;
    outcome.violations = reply.violations;
    outcome.complexity = reply.complexity;
    outcome.lint = reply.lint;

    if outcome.changed
        && run.mode == Mode::Format
        && let Err(e) = write::atomic(&file.abs, &reply.output)
    {
        outcome.error = Some(format!("write: {e}"));
    }

    outcome
}

/// Wait for each reply in turn.
fn collect(run: &Run<'_>, pending: Vec<Pending<'_>>) -> Result<Vec<FileOutcome>, GoError> {
    let mut outcomes = Vec::with_capacity(pending.len());

    for item in pending {
        let outcome = match item {
            Pending::Done(outcome) => outcome,
            Pending::Waiting { file, fresh, ticket } => Some(finish(run, file, &fresh, ticket.wait()?)),
        };

        run.progress.tick();
        outcomes.extend(outcome);
    }

    Ok(outcomes)
}

#[allow(clippy::too_many_arguments)]
fn read_and_submit<'f>(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    located_cell: &OnceLock<Result<PathBuf, String>>,
    helper_cell: &OnceLock<Result<Helper, String>>,
    spawn_err: &OnceLock<GoError>,
    had_miss: &AtomicBool,
    check_mode: bool,
    file: &'f SourceFile,
) -> Result<Pending<'f>, GoError> {
    let mut fresh = match run.cache.read(run.mode, &file.rel, &file.abs) {
        Ok(Lookup::Hit(outcome)) => return Ok(Pending::Done(Some(outcome))),
        Ok(Lookup::Miss(fresh)) => fresh,
        Err(e) => return Ok(Pending::Done(Some(FileOutcome::failed(&file.rel, Some(Lang::Go), format!("read: {e}"))))),
    };

    if std::str::from_utf8(&fresh.bytes).is_ok_and(fmtkit_discover::is_generated) {
        return Ok(Pending::Done(None));
    }

    had_miss.store(true, Ordering::Relaxed);

    let located_path = if helper_cell.get().is_none() {
        match located_cell.get_or_init(|| match locate_helper(go_helper) {
            Ok(path) => Ok(path),
            Err(err) => {
                let msg = err.to_string();
                let _ = spawn_err.set(err);

                Err(msg)
            }
        }) {
            Ok(path) => Some(path.as_path()),
            Err(msg) => return Err(GoError::Spawn(msg.clone())),
        }
    } else {
        None
    };

    let mut steps = steps(run.config, &file.abs);

    steps.check_mode = check_mode;

    if let NativeOutcome::Done(reply) = try_process(&file.rel, &fresh.bytes, steps) {
        return Ok(Pending::Done(Some(finish(run, file, &fresh, reply))));
    }

    let spawn_path = located_path.or(go_helper);
    let helper = match helper_cell.get_or_init(|| match Helper::spawn(spawn_path) {
        Ok(helper) => Ok(helper),
        Err(err) => {
            let msg = err.to_string();
            let _ = spawn_err.set(err);

            Err(msg)
        }
    }) {
        Ok(helper) => helper,
        Err(msg) => return Err(GoError::Spawn(msg.clone())),
    };

    let source = std::mem::take(&mut fresh.bytes);
    let ticket = helper.submit(Request { rel: file.rel.clone(), abs: file.abs.clone(), source, steps })?;

    Ok(Pending::Waiting { file, fresh, ticket })
}

fn finish(run: &Run<'_>, file: &SourceFile, fresh: &Fresh, reply: Reply) -> FileOutcome {
    let mut outcome = FileOutcome::new(&file.rel, Some(Lang::Go));

    if let Some(error) = reply.error {
        outcome.error = Some(error);

        return outcome;
    }

    outcome.changed = reply.changed;
    outcome.applied = reply.applied;
    outcome.violations = reply.violations;
    outcome.complexity = reply.complexity;
    outcome.lint = reply.lint;

    if !outcome.changed || run.mode == Mode::Check {
        run.cache.put_fresh(fresh, &outcome);

        return outcome;
    }

    if let Err(e) = write::atomic(&file.abs, &reply.output) {
        outcome.error = Some(format!("write: {e}"));

        return outcome;
    }

    // The written text is clean of spacing violations; naming findings
    // were judged on it and stay.
    let clean = FileOutcome { applied: Vec::new(), changed: false, violations: Vec::new(), ..outcome.clone() };

    run.cache.put(run.cache.key(run.mode, &file.rel, &reply.output), &clean);

    outcome
}

fn steps(config: &Config, abs: &Path) -> Steps {
    Steps {
        spacing: config.go.spacing,
        gofmt: config.go.gofmt,
        goimports: config.go.goimports,
        resolve_imports: config.go.resolve_imports,
        complexity: !is_test_file(abs),
        ..checks(config)
    }
}

/// Only the report-only checks `config` turns on: `naming/*` and the `go/*`
/// nesting and line-length limits. Test files get them too, as they do in
/// the script lane.
fn checks(config: &Config) -> Steps {
    let (max_words, max_local_words) = config.go.word_limits().unwrap_or_default();

    Steps { max_words, max_local_words, package_stutter: config.go.no_package_stutter, lint: limits(config), ..Steps::default() }
}

/// The `go/*` limits. A tab counts as the TypeScript printer's `tab_width`,
/// so both lanes measure a line alike.
fn limits(config: &Config) -> Limits {
    Limits {
        max_depth: config.go.max_depth,
        max_nested_funcs: config.go.max_nested_funcs,
        max_line_length: config.go.max_line_length,
        tab_width: config.ts.format.tab_width.into(),
    }
}

/// Format one Go source without touching disk. Only the text is wanted, so
/// nothing is scored, named or linted.
pub fn format_one(helper: &Helper, config: &Config, rel: &str, abs: &Path, source: Vec<u8>) -> Result<Reply, GoError> {
    let steps =
        Steps { complexity: false, max_words: 0, max_local_words: 0, package_stutter: false, lint: Limits::OFF, check_mode: false, ..steps(config, abs) };

    helper.submit(Request { rel: rel.to_owned(), abs: abs.to_path_buf(), source, steps })?.wait()
}
