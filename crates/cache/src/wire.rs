//! The on-disk shape of an outcome.
//!
//! `postcard` is not self-describing, so it cannot read back the core types,
//! whose serde attributes skip empty fields. These mirrors carry every field
//! unconditionally; the exhaustive conversions stop a new core field from
//! being dropped silently.
//!
//! Per-outcome findings intern their rule names in `rules` and omit `file` when
//! it equals `Outcome::file`; complexity scores omit `key` when it equals
//! `"{file}#{name}"`. This cuts large repository cache stores by ~2.5-3x.

use fmtkit_core::{ComplexityScore, Diagnostic, FileOutcome, Lang, Severity};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(crate) struct Outcome {
    file: String,
    lang: Option<Lang>,
    applied: Vec<String>,
    changed: bool,
    rules: Vec<String>,
    violations: Vec<CompactFinding>,
    lint: Vec<CompactFinding>,
    complexity: Vec<Score>,
    error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct CompactFinding {
    rule: u16,
    /// Empty when identical to `Outcome::file`.
    file: String,
    line: u32,
    column: u32,
    message: String,
    severity: Severity,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Finding {
    rule: String,
    file: String,
    line: u32,
    column: u32,
    message: String,
    severity: Severity,
}

#[derive(Serialize, Deserialize)]
struct Score {
    /// Empty when equal to `"{Outcome::file}#{name}"`.
    key: String,
    name: String,
    line: u32,
    cyclomatic: u32,
    cognitive: u32,
}

fn intern_rule(rules: &mut Vec<String>, rule: &str) -> u16 {
    if let Some(pos) = rules.iter().position(|existing| existing == rule) {
        return u16::try_from(pos).unwrap_or(u16::MAX);
    }

    let idx = rules.len();

    rules.push(rule.to_owned());

    u16::try_from(idx).unwrap_or(u16::MAX)
}

fn pack_finding(rules: &mut Vec<String>, owner_file: &str, diagnostic: &Diagnostic) -> CompactFinding {
    let Diagnostic { rule, file, line, column, message, severity } = diagnostic;
    let stored_file = if file == owner_file { String::new() } else { file.clone() };

    CompactFinding { rule: intern_rule(rules, rule), file: stored_file, line: *line, column: *column, message: message.clone(), severity: *severity }
}

fn unpack_finding(rules: &[String], owner_file: &str, finding: CompactFinding) -> Diagnostic {
    let CompactFinding { rule, file, line, column, message, severity } = finding;
    let rule = rules.get(usize::from(rule)).cloned().unwrap_or_default();
    let file = if file.is_empty() { owner_file.to_owned() } else { file };

    Diagnostic { rule, file, line, column, message, severity }
}

fn pack_score(owner_file: &str, score: &ComplexityScore) -> Score {
    let ComplexityScore { key, name, line, cyclomatic, cognitive } = score;
    let is_default_key = key.len() == owner_file.len() + 1 + name.len()
        && key.starts_with(owner_file)
        && key.as_bytes().get(owner_file.len()) == Some(&b'#')
        && key.ends_with(name.as_str());

    Score { key: if is_default_key { String::new() } else { key.clone() }, name: name.clone(), line: *line, cyclomatic: *cyclomatic, cognitive: *cognitive }
}

fn unpack_score(owner_file: &str, score: Score) -> ComplexityScore {
    let Score { key, name, line, cyclomatic, cognitive } = score;
    let key = if key.is_empty() {
        let mut built = String::with_capacity(owner_file.len() + 1 + name.len());

        built.push_str(owner_file);
        built.push('#');
        built.push_str(&name);
        built
    } else {
        key
    };

    ComplexityScore { key, name, line, cyclomatic, cognitive }
}

impl From<&FileOutcome> for Outcome {
    fn from(outcome: &FileOutcome) -> Self {
        let FileOutcome { file, lang, applied, changed, violations, lint, complexity, error } = outcome;
        let mut rules = Vec::new();
        let violations = violations.iter().map(|d| pack_finding(&mut rules, file, d)).collect();
        let lint = lint.iter().map(|d| pack_finding(&mut rules, file, d)).collect();
        let complexity = complexity.iter().map(|s| pack_score(file, s)).collect();

        Self { file: file.clone(), lang: *lang, applied: applied.clone(), changed: *changed, rules, violations, lint, complexity, error: error.clone() }
    }
}

impl From<Outcome> for FileOutcome {
    fn from(outcome: Outcome) -> Self {
        let Outcome { file, lang, applied, changed, rules, violations, lint, complexity, error } = outcome;
        let violations = violations.into_iter().map(|f| unpack_finding(&rules, &file, f)).collect();
        let lint = lint.into_iter().map(|f| unpack_finding(&rules, &file, f)).collect();
        let complexity = complexity.into_iter().map(|s| unpack_score(&file, s)).collect();

        Self { file, lang, applied, changed, violations, lint, complexity, error }
    }
}

impl From<&Diagnostic> for Finding {
    fn from(diagnostic: &Diagnostic) -> Self {
        let Diagnostic { rule, file, line, column, message, severity } = diagnostic;

        Self { rule: rule.clone(), file: file.clone(), line: *line, column: *column, message: message.clone(), severity: *severity }
    }
}

impl From<Finding> for Diagnostic {
    fn from(finding: Finding) -> Self {
        let Finding { rule, file, line, column, message, severity } = finding;

        Self { rule, file, line, column, message, severity }
    }
}
