use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc;

use rayon::prelude::*;

use fmtkit_cache::{Fresh, Lookup};
use fmtkit_config::Config;
use fmtkit_core::{FileOutcome, Lang, Mode, is_test_file};
use fmtkit_discover::SourceFile;
use fmtkit_go::{GoError, Helper, Limits, Reply, Request, Steps, StreamReceiver, Ticket};

use crate::{Run, write};

/// An uncached Go lane that already started streaming discovered `.go` files
/// into `fmtkit-go-helper` while discovery walked the tree.
pub struct Streamed {
    helper: Helper,
    rx: StreamReceiver,
    files: Vec<SourceFile>,
}

/// Spawn `fmtkit-go-helper` and stream each `.go` file arriving on `incoming`
/// directly into it so formatting overlaps filesystem discovery.
pub fn stream_from_channel(config: &Config, mode: Mode, go_helper: Option<&Path>, incoming: &mpsc::Receiver<SourceFile>) -> Result<Streamed, GoError> {
    let helper = Helper::spawn(go_helper)?;
    let (mut sender, rx) = helper.start_stream()?;
    let base_steps = Steps {
        spacing: config.go.spacing,
        gofmt: config.go.gofmt,
        goimports: config.go.goimports,
        resolve_imports: config.go.resolve_imports,
        check_mode: mode == Mode::Check,
        read_from_disk: true,
        ..checks(config)
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut files = Vec::new();

    for file in incoming {
        if !seen.insert(file.rel.clone()) {
            continue;
        }

        let mut file_steps = base_steps;

        file_steps.complexity = !is_test_file(&file.abs);

        let req = Request { rel: file.rel.clone(), abs: file.abs.clone(), source: Vec::new(), steps: file_steps };

        files.push(file);
        sender.push(req)?;
    }

    let _ = sender.finish();

    Ok(Streamed { helper, rx, files })
}

/// Collect all replies from a [`Streamed`] uncached Go run and shut down the helper.
pub fn collect_streamed(run: &Run<'_>, streamed: Streamed) -> Result<Vec<FileOutcome>, GoError> {
    let Streamed { helper, rx, files } = streamed;
    let count = files.len();

    if count == 0 {
        helper.shutdown()?;

        return Ok(Vec::new());
    }

    let mut outcomes = Vec::with_capacity(count);

    for _ in 0..count {
        let (index, reply) = rx.recv()?;
        let file = &files[index];

        run.progress.tick();

        if reply.generated {
            continue;
        }

        let mut outcome = FileOutcome::new(&file.rel, Some(Lang::Go));

        if let Some(error) = reply.error {
            outcome.error = Some(error);
            outcomes.push(outcome);
            continue;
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

        outcomes.push(outcome);
    }

    helper.shutdown()?;

    Ok(outcomes)
}

enum Pending<'f> {
    Done(Option<FileOutcome>),
    Waiting { file: &'f SourceFile, fresh: Fresh, ticket: Ticket },
}

/// Look every Go file up in the cache and stream misses straight to the helper
/// as they are read, then collect the replies. When the cache is disabled
/// (`--no-cache`), the helper reads files directly from disk across its worker
/// pool in one batched submission — avoiding 25+ MB of pipe copies and
/// duplicate disk reads. When the cache is enabled, the helper is started
/// lazily on the first cache miss, so a warm run never starts or stops it.
pub fn process(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    eager_helper: Option<Result<Helper, GoError>>,
    files: &[SourceFile],
    pool: &rayon::ThreadPool,
) -> Result<Vec<FileOutcome>, GoError> {
    let check_mode = run.mode == Mode::Check;

    if !run.cache.is_enabled() {
        return process_uncached(run, go_helper, eager_helper, files, check_mode);
    }

    let helper_cell: OnceLock<Result<Helper, String>> = OnceLock::new();
    let spawn_err: OnceLock<GoError> = OnceLock::new();

    if let Some(Ok(helper)) = eager_helper {
        let _ = helper_cell.set(Ok(helper));
    }

    let pending: Result<Vec<Pending<'_>>, GoError> =
        pool.install(|| files.par_iter().map(|file| read_and_submit(run, go_helper, &helper_cell, &spawn_err, check_mode, file)).collect());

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
    }

    Ok(outcomes)
}

/// Fast path for `--no-cache`: batch-submit path-only requests so Go's worker
/// pool reads, checks generated markers, formats, and scores directly from disk.
fn process_uncached(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    eager_helper: Option<Result<Helper, GoError>>,
    files: &[SourceFile],
    check_mode: bool,
) -> Result<Vec<FileOutcome>, GoError> {
    if files.is_empty() {
        return Ok(Vec::new());
    }

    let helper = match eager_helper {
        Some(res) => res?,
        None => Helper::spawn(go_helper)?,
    };

    let base_steps = Steps {
        spacing: run.config.go.spacing,
        gofmt: run.config.go.gofmt,
        goimports: run.config.go.goimports,
        resolve_imports: run.config.go.resolve_imports,
        check_mode,
        read_from_disk: true,
        ..checks(run.config)
    };

    let requests: Vec<Request> = files
        .iter()
        .map(|file| {
            let mut file_steps = base_steps;

            file_steps.complexity = !is_test_file(&file.abs);

            Request { rel: file.rel.clone(), abs: file.abs.clone(), source: Vec::new(), steps: file_steps }
        })
        .collect();

    let count = requests.len();
    let rx = helper.submit_batch(requests)?;
    let mut outcomes = Vec::with_capacity(count);

    for _ in 0..count {
        let (index, reply) = rx.recv().unwrap_or_else(|_| (0, Err(GoError::Crashed("the helper client went away".into()))));
        let reply = reply?;
        let file = &files[index];

        run.progress.tick();

        if reply.generated {
            continue;
        }

        let mut outcome = FileOutcome::new(&file.rel, Some(Lang::Go));

        if let Some(error) = reply.error {
            outcome.error = Some(error);
            outcomes.push(outcome);
            continue;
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

        outcomes.push(outcome);
    }

    helper.shutdown()?;

    Ok(outcomes)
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

fn read_and_submit<'f>(
    run: &Run<'_>,
    go_helper: Option<&Path>,
    helper_cell: &OnceLock<Result<Helper, String>>,
    spawn_err: &OnceLock<GoError>,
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

    let helper = match helper_cell.get_or_init(|| match Helper::spawn(go_helper) {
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

    let mut steps = steps(run.config, &file.abs);

    steps.check_mode = check_mode;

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
