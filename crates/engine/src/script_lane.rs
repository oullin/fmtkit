use std::any::Any;
use std::fs::File;
use std::io::{self, Read as _};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use fmtkit_cache::Lookup;
use fmtkit_config::Config;
use fmtkit_core::{FileOutcome, Lang, Mode, is_declaration, is_test_file};
use fmtkit_discover::SourceFile;
use fmtkit_lint::Linter;

use crate::{Run, write};

/// What one script or host document became, before it is written.
struct Processed {
    output: String,
    applied: Vec<String>,
    outcome: FileOutcome,
}

/// Process one TypeScript, JavaScript, or host file. `None` leaves the file out
/// of the report (a generated file). A panic inside a parser or formatter
/// becomes this file's error, so one hostile input cannot abort the run.
pub fn process(run: &Run<'_>, file: &SourceFile) -> Option<FileOutcome> {
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| process_inner(run, file)))
        .unwrap_or_else(|payload| Some(FileOutcome::failed(&file.rel, Some(file.lang), internal_error(payload.as_ref()))));

    run.progress.tick();

    outcome
}

fn read_uncached(path: &Path, size_hint: u64) -> io::Result<Vec<u8>> {
    let hint = usize::try_from(size_hint).unwrap_or(0);

    if hint == 0 || hint > (16 << 20) {
        return std::fs::read(path);
    }

    let mut file = File::open(path)?;
    let cap = hint + 1;
    let mut buf = vec![0u8; cap];
    let mut total = 0;

    while total < cap {
        let n = file.read(&mut buf[total..])?;

        if n == 0 {
            buf.truncate(total);

            return Ok(buf);
        }

        total += n;
    }

    file.read_to_end(&mut buf)?;

    Ok(buf)
}

fn process_inner(run: &Run<'_>, file: &SourceFile) -> Option<FileOutcome> {
    let (bytes, fresh) = if run.cache.is_enabled() {
        let mut fresh = match run.cache.read(run.mode, &file.rel, &file.abs) {
            Ok(Lookup::Hit(outcome)) => return Some(outcome),
            Ok(Lookup::Miss(fresh)) => fresh,
            Err(e) => return Some(FileOutcome::failed(&file.rel, Some(file.lang), format!("read: {e}"))),
        };
        let bytes = std::mem::take(&mut fresh.bytes);

        (bytes, Some(fresh))
    } else {
        match read_uncached(&file.abs, file.size) {
            Ok(bytes) => (bytes, None),
            Err(e) => return Some(FileOutcome::failed(&file.rel, Some(file.lang), format!("read: {e}"))),
        }
    };

    let Ok(source) = String::from_utf8(bytes) else {
        return Some(FileOutcome::failed(&file.rel, Some(file.lang), "not valid UTF-8"));
    };

    if fmtkit_discover::is_generated(&source) {
        return None;
    }

    let score = file.lang.is_scorable() && !is_test_file(&file.abs) && !is_declaration(&file.abs);
    let linter = match run.linter.filter(|_| file.lang.is_lintable()) {
        Some(slot) => match slot.get() {
            Ok(linter) => Some(linter),
            Err(message) => return Some(FileOutcome::failed(&file.rel, Some(file.lang), message)),
        },
        None => None,
    };
    let processed = match transform(run.config, linter, run.mode, &file.rel, file.lang, &source, score) {
        Ok(processed) => processed,
        Err(message) => return Some(FileOutcome::failed(&file.rel, Some(file.lang), message)),
    };

    let mut outcome = processed.outcome;

    outcome.changed = processed.output != source;
    outcome.applied = processed.applied;

    // Check mode writes nothing, so even a file formatting would change has
    // its final outcome here.
    if !outcome.changed || run.mode == Mode::Check {
        if let Some(fresh) = fresh {
            run.cache.put_fresh(&fresh, &outcome);
        }

        return Some(outcome);
    }

    if let Err(e) = write::atomic(&file.abs, processed.output.as_bytes()) {
        outcome.error = Some(format!("write: {e}"));

        return Some(outcome);
    }

    // The rewritten file is clean: a later run over it can skip straight to this outcome.
    let clean = FileOutcome { applied: Vec::new(), changed: false, ..outcome.clone() };

    run.cache.put(run.cache.key(run.mode, &file.rel, processed.output.as_bytes()), &clean);

    Some(outcome)
}

/// Lint fixes, then the lane's formatter, then lint diagnostics: in format
/// mode what is left in the final text, in check mode every finding in the
/// text on disk, fixable ones included, since nothing gets fixed.
fn transform(config: &Config, linter: Option<&Linter>, mode: Mode, rel: &str, lang: Lang, source: &str, score: bool) -> Result<Processed, String> {
    let linter = linter.filter(|l| lang.is_lintable() && !l.ignores(rel));
    let mut applied = Vec::new();
    let mut outcome = FileOutcome::new(rel, Some(lang));
    let mut linted = linter.map(|l| l.lint_for(rel, lang, source, true, mode == Mode::Check));
    let fixed = linted.as_mut().and_then(|l| l.fixed.take());

    if fixed.is_some() {
        applied.push("lint".to_owned());
    }

    let input = fixed.as_deref().unwrap_or(source);
    let output = if lang.is_host() {
        let formatted = if mode == Mode::Check {
            fmtkit_hosts::format_host_for_check(rel, lang, input, &config.ts.format)
        } else {
            fmtkit_hosts::format_host(rel, lang, input, &config.ts.format)
        }
        .map_err(|e| e.to_string())?;

        applied.extend(formatted.applied.iter().map(|s| (*s).to_owned()));

        formatted.output
    } else if mode == Mode::Check {
        let formatted = fmtkit_ts::format_source_for_check(rel, lang, input, &config.ts.format, score && fixed.is_none()).map_err(|e| e.to_string())?;

        applied.extend(formatted.applied.iter().map(|s| (*s).to_owned()));

        // Check mode always reports complexity against the text on disk.
        outcome.complexity = if score && fixed.is_some() { fmtkit_ts::score(rel, lang, source).map_err(|e| e.to_string())? } else { formatted.complexity };

        formatted.output
    } else {
        let formatted = fmtkit_ts::format_source(rel, lang, input, &config.ts.format, score).map_err(|e| e.to_string())?;

        applied.extend(formatted.applied.iter().map(|s| (*s).to_owned()));
        outcome.complexity = formatted.complexity;

        formatted.output
    };

    if let (Some(linter), Some(linted)) = (linter, linted) {
        outcome.lint = if mode == Mode::Check || linted.diagnostics.is_empty() || output == input {
            linted.diagnostics
        } else {
            // The formatter moved what is left to report.
            linter.lint(rel, lang, &output, false).diagnostics
        };
    }

    Ok(Processed { output, applied, outcome })
}

/// [`transform`] for `--stdin-filepath`: the formatted text, or the reason it failed.
pub fn format_text(config: &Config, linter: Option<&Linter>, rel: &str, lang: Lang, source: &str) -> Result<String, String> {
    panic::catch_unwind(AssertUnwindSafe(|| transform(config, linter, Mode::Format, rel, lang, source, false).map(|p| p.output)))
        .unwrap_or_else(|payload| Err(internal_error(payload.as_ref())))
}

fn internal_error(payload: &(dyn Any + Send)) -> String {
    let message = payload.downcast_ref::<&str>().copied().or_else(|| payload.downcast_ref::<String>().map(String::as_str)).unwrap_or("unknown panic");

    format!("internal error, please report it: {message}")
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::read_uncached;

    #[test]
    fn read_uncached_handles_exact_small_and_zero_size_hints() {
        let dir = tempdir().expect("tempdir");
        let file = dir.path().join("sample.ts");
        let content = b"export const answer = 42;\n";

        std::fs::write(&file, content).expect("write");

        assert_eq!(read_uncached(&file, 0).expect("zero hint"), content);
        assert_eq!(read_uncached(&file, content.len() as u64).expect("exact hint"), content);
        assert_eq!(read_uncached(&file, 4).expect("short hint"), content);
        assert!(read_uncached(&dir.path().join("missing.ts"), 16).is_err());
    }
}
