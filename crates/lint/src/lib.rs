//! Linting: oxc_linter with the bundled policy, plus fmtkit's native rules
//! (`@nkzw/*`, `perfectionist/*`, `no-only-tests/*`, `anti-slop/*`,
//! `observability/*`) run as one visitor over the same semantic model.
//! Type-aware rules, when one is on, run per project through `tsrs` (see
//! [`type_aware`]).

mod exempt;
mod oxc_bridge;
pub mod rules;
pub mod type_aware;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;

use ignore::gitignore::Gitignore;
use oxc_allocator::Allocator;
use oxc_linter::ConfigStore;
use oxc_span::SourceType;
use serde_json::{Map, Value};

use fmtkit_core::{Diagnostic, EditSet, Lang, LineIndex};

pub use oxc_bridge::{NKZW_TYPE_AWARE, POLICY, PROGRAM_RULE, SYNTAX_RULE, UNUSED_DIRECTIVE_RULE};
pub use type_aware::TypeAwareError;

/// How many fix-and-relint rounds `lint` runs before giving up on convergence.
const MAX_FIX_ROUNDS: usize = 10;

#[derive(Debug, thiserror::Error)]
pub enum LintError {
    #[error("lint.rules.{rule}: {message}")]
    Rule { rule: String, message: String },
    #[error("lint.ignore: {pattern}: {message}")]
    Ignore { pattern: String, message: String },
    #[error("lint.exempt: {rule}: {message}")]
    Exempt { rule: String, message: String },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Linted {
    /// The source with every safe fix applied, when `fix` was asked for and
    /// something changed.
    pub fixed: Option<String>,
    /// What remains after fixes, positioned against `fixed` (or the input).
    pub diagnostics: Vec<Diagnostic>,
}

/// What [`Linter::lint_types`] reports.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeAwareLint {
    /// The findings, sorted by file, then position.
    pub diagnostics: Vec<Diagnostic>,
    /// The file, line and column of each disable directive that names no rule
    /// and suppressed a tsrs finding. [`Linter::lint`] reports such a
    /// directive as unused when it suppressed nothing there, so that report is
    /// withdrawn.
    pub used_directives: Vec<(String, u32, u32)>,
}

/// A configured linter. Build once, share across threads.
pub struct Linter {
    check: oxc_linter::Linter,
    fix: oxc_linter::Linter,
    fix_rc: Map<String, Value>,
    fix_only: OnceLock<Option<oxc_linter::Linter>>,
    natives: oxc_bridge::Natives,
    ignore: Option<Gitignore>,
    /// Resolves the type-aware rules of each file, overrides applied; `None`
    /// when none is on.
    type_store: Option<ConfigStore>,
    /// The type-aware rules on for some file.
    type_aware: Vec<String>,
    /// `[lint] tsrs`.
    tsrs: Option<String>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}

    assert_send_sync::<Linter>();
};

impl Linter {
    pub fn new(config: &fmtkit_config::Lint) -> Result<Self, LintError> {
        let built = oxc_bridge::build(config)?;
        let (check, fix) = oxc_bridge::linters(built.store, built.unused_directives);
        let ignore = ignore_matcher(&config.ignore)?;

        Ok(Self {
            check,
            fix,
            fix_rc: built.fix_rc,
            fix_only: OnceLock::new(),
            natives: built.natives,
            ignore,
            type_store: built.type_store,
            type_aware: built.type_aware,
            tsrs: config.tsrs.clone(),
        })
    }

    fn fix_only_linter(&self) -> &oxc_linter::Linter {
        self.fix_only.get_or_init(|| oxc_bridge::fix_only_linter(&self.fix_rc)).as_ref().unwrap_or(&self.fix)
    }

    /// The type-aware rules that are on for some file, sorted. When there are
    /// any, [`Linter::lint_types`] needs `tsrs`.
    pub fn type_aware_rules(&self) -> &[String] {
        &self.type_aware
    }

    /// The `tsrs` that runs the type-aware rules for `root` (see
    /// [`type_aware::locate`]). Not finding one is an error that names the
    /// rules that need it and says how to install it.
    pub fn locate_tsrs(&self, root: &Path) -> Result<std::path::PathBuf, TypeAwareError> {
        type_aware::locate(root, self.tsrs.as_deref()).map_err(|error| match error {
            TypeAwareError::NotFound { .. } => TypeAwareError::NotFound { rules: self.type_aware.clone() },
            other => other,
        })
    }

    /// Run the type-aware rules over `files` (repository-relative) with one
    /// call of the `tsrs` at `tsrs`, from `root`, and judge what it reports as
    /// [`Linter::lint`] judges its findings. Files that are not scripts, that
    /// `[lint] ignore` skips, or that no type-aware rule applies to are left
    /// out, and with none left tsrs does not run. `overrides` give the text of
    /// files whose buffer differs from disk.
    ///
    /// The findings come sorted by file, then position. A program diagnostic
    /// (a tsconfig error) is reported as [`PROGRAM_RULE`] against the file it
    /// names, which may be outside `files`.
    pub fn lint_types(&self, root: &Path, tsrs: &Path, files: &[String], overrides: &[(String, String)]) -> Result<TypeAwareLint, TypeAwareError> {
        let Some(store) = &self.type_store else {
            return Ok(TypeAwareLint::default());
        };

        let mut groups: Vec<type_aware::Group> = Vec::new();
        let mut rule_sets: Vec<Vec<(type_aware::TsRule, fmtkit_core::Severity)>> = Vec::new();
        let mut linted: Vec<(&str, usize)> = Vec::new();

        for rel in files {
            let script = SourceType::from_path(rel).is_ok() && Lang::from_path(Path::new(rel)).is_some_and(Lang::is_script);

            if !script || self.ignores(rel) {
                continue;
            }

            let rules = oxc_bridge::type_aware_rules_for(store, rel);

            if rules.is_empty() {
                continue;
            }

            let at = rule_sets.iter().position(|set| *set == rules).unwrap_or_else(|| {
                groups.push(type_aware::Group { files: Vec::new(), rules: rules.iter().map(|(rule, _)| rule.clone()).collect() });
                rule_sets.push(rules);
                rule_sets.len() - 1
            });

            groups[at].files.push(rel.clone());
            linted.push((rel, at));
        }

        if groups.is_empty() {
            return Ok(TypeAwareLint::default());
        }

        let findings = type_aware::run(tsrs, &type_aware::Request { root, groups: &groups, overrides })?;
        let text =
            |rel: &str| overrides.iter().find(|(file, _)| file == rel).map(|(_, text)| text.clone()).or_else(|| std::fs::read_to_string(root.join(rel)).ok());
        let mut by_file: HashMap<String, Vec<type_aware::Finding>> = HashMap::new();

        for finding in findings {
            by_file.entry(finding.file.clone()).or_default().push(finding);
        }

        let mut diagnostics = Vec::new();
        let mut used_directives = Vec::new();

        for (rel, at) in &linted {
            let own = by_file.remove(*rel).unwrap_or_default();

            if own.is_empty() && self.natives.unused_directives.is_none() {
                continue;
            }

            let text = text(rel).unwrap_or_default();

            let (judged, used) = oxc_bridge::judge_type_aware(&self.natives, rel, &text, &own, &rule_sets[*at]);

            diagnostics.extend(judged);
            used_directives.extend(used.into_iter().map(|(line, column)| ((*rel).to_owned(), line, column)));
        }

        // Program diagnostics, and anything reported for a file that was not sent.
        for finding in by_file.into_values().flatten() {
            let (line, column) = text(&finding.file).map_or((0, 0), |text| LineIndex::new(&text).line_col(finding.start));
            let rule = finding.rule.as_ref().map_or_else(|| PROGRAM_RULE.to_owned(), |name| format!("typescript/{name}"));

            diagnostics.push(Diagnostic {
                rule,
                file: finding.file.clone(),
                line,
                column,
                message: finding.message.clone(),
                severity: fmtkit_core::Severity::Error,
            });
        }

        diagnostics.sort_by(|a, b| (&a.file, a.line, a.column, &a.rule, &a.message).cmp(&(&b.file, b.line, b.column, &b.rule, &b.message)));
        diagnostics.dedup();

        Ok(TypeAwareLint { diagnostics, used_directives })
    }

    /// Whether [`Linter::lint_types`] sends this file to tsrs: a script that
    /// `[lint] ignore` does not skip and that a type-aware rule applies to.
    fn type_checks(&self, rel: &str, lang: Lang) -> bool {
        self.type_store.as_ref().is_some_and(|store| {
            lang.is_script() && SourceType::from_path(rel).is_ok() && !self.ignores(rel) && !oxc_bridge::type_aware_rules_for(store, rel).is_empty()
        })
    }

    /// Whether `[lint] ignore` excludes this repository-relative path.
    pub fn ignores(&self, rel: &str) -> bool {
        self.ignore.as_ref().is_some_and(|matcher| exempt::matched(matcher, rel))
    }

    /// Lint one file. Vue files lint their `<script>` blocks.
    pub fn lint(&self, rel: &str, lang: Lang, source: &str, fix: bool) -> Linted {
        self.lint_for(rel, lang, source, fix, false)
    }

    /// Lint one file, optionally keeping the initial (pre-fix) diagnostics when
    /// `fix` and `report_original` are both set (used by check mode so it does
    /// not run a second full lint pass on the original source).
    pub fn lint_for(&self, rel: &str, lang: Lang, source: &str, fix: bool, report_original: bool) -> Linted {
        with_allocator(|allocator| {
            let type_checked = self.type_checks(rel, lang);

            if !fix {
                let pass = oxc_bridge::run(&self.check, &self.natives, allocator, rel, lang, source, false, type_checked, true);

                return Linted { fixed: None, diagnostics: sorted(pass.diagnostics) };
            }

            let mut pass = oxc_bridge::run(&self.fix, &self.natives, allocator, rel, lang, source, true, type_checked, true);

            if pass.syntax_error || pass.fixes.is_empty() {
                return Linted { fixed: None, diagnostics: sorted(pass.diagnostics) };
            }

            let initial = report_original.then(|| std::mem::take(&mut pass.diagnostics));
            let mut text = source.to_owned();
            let mut need_final_check = false;

            for round in 0..MAX_FIX_ROUNDS {
                if pass.syntax_error || pass.fixes.is_empty() {
                    break;
                }

                let can_narrow = self.natives.unused_directives.is_none() || can_narrow_after_fixes(&text, &pass.fixes);
                let Some(next) = apply_fixes(&text, pass.fixes) else { break };

                allocator.reset();

                let narrow = can_narrow && (report_original || round >= 1);
                let relinted = if narrow {
                    need_final_check = !report_original;
                    oxc_bridge::run(self.fix_only_linter(), &self.natives, allocator, rel, lang, &next, true, type_checked, false)
                } else {
                    oxc_bridge::run(&self.fix, &self.natives, allocator, rel, lang, &next, true, type_checked, true)
                };

                // A fix that breaks the parse is discarded along with the rest of its round.
                if relinted.syntax_error {
                    pass.fixes = Vec::new();
                    break;
                }

                text = next;
                pass = relinted;
            }

            let fixed = (text != source).then_some(text);
            let diagnostics = if let Some(initial) = initial {
                initial
            } else if need_final_check {
                allocator.reset();

                let final_text = fixed.as_deref().unwrap_or(source);

                oxc_bridge::run(&self.check, &self.natives, allocator, rel, lang, final_text, false, type_checked, true).diagnostics
            } else {
                pass.diagnostics
            };

            Linted { fixed, diagnostics: sorted(diagnostics) }
        })
    }
}

/// Maximum retained bump allocator capacity per worker thread (4 MiB).
const MAX_RETAINED_ALLOCATOR: usize = 4 << 20;

thread_local! {
    static LINT_ALLOCATOR: RefCell<Allocator> = RefCell::new(Allocator::default());
}

fn with_allocator<T>(f: impl FnOnce(&mut Allocator) -> T) -> T {
    LINT_ALLOCATOR.with(|cell| {
        let mut allocator = cell.borrow_mut();
        let result = f(&mut allocator);

        if allocator.capacity() > MAX_RETAINED_ALLOCATOR {
            *allocator = Allocator::default();
        } else {
            allocator.reset();
        }

        result
    })
}

struct FixNode {
    unit: oxc_bridge::FixUnit,
    /// Sorted `(copy_from, copy_to, piece_index)` for structured units.
    copy_ranges: Vec<(u32, u32, usize)>,
    /// Child node indices per `piece_index`, ordered by child `start`.
    piece_children: Vec<Vec<usize>>,
    /// Last accepted child end per `piece_index` to reject sibling overlaps.
    piece_last_end: Vec<Option<u32>>,
}

impl FixNode {
    fn new(unit: oxc_bridge::FixUnit) -> Self {
        if unit.pieces.is_empty() {
            return Self { unit, copy_ranges: Vec::new(), piece_children: Vec::new(), piece_last_end: Vec::new() };
        }

        let mut copy_ranges = Vec::new();

        for (idx, piece) in unit.pieces.iter().enumerate() {
            if let rules::FixPiece::Copy(from, to) = *piece {
                copy_ranges.push((from, to, idx));
            }
        }

        copy_ranges.sort_unstable_by_key(|&(from, to, _)| (from, to));

        let len = unit.pieces.len();

        Self { unit, copy_ranges, piece_children: vec![Vec::new(); len], piece_last_end: vec![None; len] }
    }
}

fn render_fix_range(text: &str, start: u32, end: u32, children: &[usize], arena: &[FixNode], out: &mut String) -> Option<()> {
    let mut cursor = start as usize;

    for &child_idx in children {
        let child = &arena[child_idx];
        let cs = child.unit.start as usize;

        out.push_str(text.get(cursor..cs)?);
        render_fix_node(text, child, arena, out)?;
        cursor = child.unit.end as usize;
    }

    out.push_str(text.get(cursor..end as usize)?);

    Some(())
}

fn render_fix_node(text: &str, node: &FixNode, arena: &[FixNode], out: &mut String) -> Option<()> {
    if node.unit.pieces.is_empty() {
        if node.unit.edits.len() == 1 {
            out.push_str(&node.unit.edits[0].text);

            return Some(());
        }

        let mut edits = node.unit.edits.clone();

        edits.sort_by_key(|e| (e.start, e.end));

        let mut cursor = node.unit.start as usize;

        for edit in &edits {
            let es = edit.start as usize;

            if es < cursor {
                return None;
            }

            out.push_str(text.get(cursor..es)?);
            out.push_str(&edit.text);
            cursor = edit.end as usize;
        }

        out.push_str(text.get(cursor..node.unit.end as usize)?);

        return Some(());
    }

    for (piece_idx, piece) in node.unit.pieces.iter().enumerate() {
        match piece {
            rules::FixPiece::Literal(lit) => out.push_str(lit),
            rules::FixPiece::Copy(from, to) => {
                render_fix_range(text, *from, *to, &node.piece_children[piece_idx], arena, out)?;
            }
        }
    }

    Some(())
}

/// Apply the fixes that do not overlap an earlier one, as ESLint and oxlint do,
/// composing nested fixes that sit inside structured `Copy(from, to)` slices
/// bottom-up so deeply nested objects/types/expressions settle in one pass.
fn apply_fixes(text: &str, mut fixes: Vec<oxc_bridge::FixUnit>) -> Option<String> {
    if fixes.is_empty() {
        return None;
    }

    if !fixes.iter().any(|u| !u.pieces.is_empty()) {
        fixes.sort_by_key(|unit| (unit.start, unit.end));

        let mut set = EditSet::new();
        let mut last_end: Option<u32> = None;

        for unit in fixes {
            if last_end.is_some_and(|end| unit.start <= end) {
                continue;
            }

            last_end = Some(unit.end);
            set.extend(unit.edits);
        }

        set.normalize(text);

        let next = set.apply(text).ok()?;

        return (next != text).then_some(next);
    }

    // Place enclosing (larger end) structured units before nested units at the same start.
    fixes.sort_by_key(|unit| (unit.start, std::cmp::Reverse(unit.end)));

    let mut arena: Vec<FixNode> = Vec::with_capacity(fixes.len());
    let mut top_level: Vec<usize> = Vec::new();
    let mut last_top_end: Option<u32> = None;
    let mut ancestors: Vec<usize> = Vec::new();

    for unit in fixes {
        while let Some(&anc_idx) = ancestors.last() {
            if arena[anc_idx].unit.end < unit.start {
                ancestors.pop();
            } else {
                break;
            }
        }

        if let Some(&anc_idx) = ancestors.last() {
            let anc = &arena[anc_idx];
            let strictly_smaller = !(unit.start == anc.unit.start && unit.end == anc.unit.end);
            let candidate = strictly_smaller
                .then(|| {
                    let pos = anc.copy_ranges.partition_point(|&(from, _, _)| from <= unit.start);

                    pos.checked_sub(1).map(|i| anc.copy_ranges[i])
                })
                .flatten()
                .filter(|&(from, to, _)| if unit.start == unit.end { from < unit.start && unit.end < to } else { from <= unit.start && unit.end <= to });

            if let Some((_, _, piece_idx)) = candidate {
                if arena[anc_idx].piece_last_end[piece_idx].is_some_and(|end| unit.start <= end) {
                    continue;
                }

                let unit_end = unit.end;
                let has_own_pieces = !unit.pieces.is_empty();
                let node_idx = arena.len();

                arena.push(FixNode::new(unit));
                arena[anc_idx].piece_children[piece_idx].push(node_idx);
                arena[anc_idx].piece_last_end[piece_idx] = Some(unit_end);

                if has_own_pieces {
                    ancestors.push(node_idx);
                }
            }

            continue;
        }

        if last_top_end.is_some_and(|end| unit.start <= end) {
            continue;
        }

        let unit_end = unit.end;
        let has_own_pieces = !unit.pieces.is_empty();
        let node_idx = arena.len();

        arena.push(FixNode::new(unit));
        top_level.push(node_idx);
        last_top_end = Some(unit_end);

        if has_own_pieces {
            ancestors.push(node_idx);
        }
    }

    let mut out = String::with_capacity(text.len());
    let text_len = u32::try_from(text.len()).ok()?;

    render_fix_range(text, 0, text_len, &top_level, &arena, &mut out)?;

    (out != text).then_some(out)
}

/// Whether follow-up fix rounds can use the narrowed `fix_only_linter` safely
/// without missing newly unused disable directives.
///
/// Returns `true` when `text` has no `eslint-disable`/`oxlint-disable` comments,
/// or when every disable directive is line-scoped (`-line` / `-next-line`) and
/// no applied fix overlaps any directive line or the line immediately after a
/// `-next-line` directive.
fn can_narrow_after_fixes(text: &str, fixes: &[oxc_bridge::FixUnit]) -> bool {
    if !text.contains("-disable") {
        return true;
    }

    let bytes = text.as_bytes();
    let mut pos = 0;

    while let Some(rel) = text[pos..].find("-disable") {
        let idx = pos + rel;

        pos = idx + "-disable".len();

        let is_directive = text[..idx].ends_with("eslint") || text[..idx].ends_with("oxlint");

        if !is_directive {
            continue;
        }

        let after = &text[pos..];
        let is_next_line = after.starts_with("-next-line");
        let is_same_line = !is_next_line && after.starts_with("-line");

        if !is_next_line && !is_same_line {
            // Block-scoped disable directive: conservatively run full linter.
            return false;
        }

        let line_start = text[..idx].rfind('\n').map_or(0, |p| p + 1);
        let line_end = text[pos..].find('\n').map_or(bytes.len(), |p| pos + p + 1);
        let cover_end = if is_next_line && line_end < bytes.len() { text[line_end..].find('\n').map_or(bytes.len(), |p| line_end + p + 1) } else { line_end };

        let start_u32 = u32::try_from(line_start).unwrap_or(u32::MAX);
        let end_u32 = u32::try_from(cover_end).unwrap_or(u32::MAX);

        if fixes.iter().any(|u| u.start < end_u32 && start_u32 < u.end) {
            return false;
        }
    }

    true
}

fn sorted(mut diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
    diagnostics.sort_by(|a, b| (a.line, a.column, &a.rule, &a.message).cmp(&(b.line, b.column, &b.rule, &b.message)));
    diagnostics.dedup();
    diagnostics
}

fn ignore_matcher(patterns: &[String]) -> Result<Option<Gitignore>, LintError> {
    if patterns.is_empty() {
        return Ok(None);
    }

    let matcher = exempt::matcher(patterns).map_err(|(pattern, message)| LintError::Ignore { pattern, message })?;

    Ok(Some(matcher))
}

#[cfg(test)]
mod tests {
    use fmtkit_config::Lint;
    use fmtkit_core::{Edit, Lang};

    use super::{Linter, apply_fixes, oxc_bridge::FixUnit, rules::FixPiece};

    #[test]
    fn composes_deeply_nested_object_sorts_and_inner_fixes_cleanly() {
        let linter = Linter::new(&Lint::default()).expect("default linter");
        let source =
            "export const cfg = {\n  z: {\n    d: { y: 1, x: 2 },\n    a: function () {\n      var n = 1;\n      return n;\n    },\n  },\n  a: 1,\n};\n";
        let linted = linter.lint("cfg.ts", Lang::Ts, source, true);
        let fixed = linted.fixed.expect("expected autofixes");

        assert!(fixed.contains("a: 1,"), "{fixed}");
        assert!(fixed.find("a: 1").unwrap() < fixed.find("z:").unwrap(), "{fixed}");
        assert!(fixed.find("x: 2").unwrap() < fixed.find("y: 1").unwrap(), "{fixed}");
        assert!(!fixed.contains("var n"), "{fixed}");
    }

    #[test]
    fn apply_fixes_handles_empty_flat_overlaps_and_nested_multi_edit_units() {
        assert_eq!(apply_fixes("abc", Vec::new()), None);

        // Flat units with an overlapping second unit: first wins.
        let flat = vec![
            FixUnit { start: 0, end: 2, edits: vec![Edit::new(0, 2, "XY")], pieces: Vec::new() },
            FixUnit { start: 1, end: 3, edits: vec![Edit::new(1, 3, "ZZ")], pieces: Vec::new() },
        ];

        assert_eq!(apply_fixes("abc", flat).as_deref(), Some("XYc"));

        // Structured outer reorder containing:
        // - a multi-edit inner unit inside a Copy slice,
        // - an overlapping sibling inside the same Copy slice (ignored),
        // - an overlapping top-level unit after the outer unit (ignored).
        let text = "b: foo(1), a: 2";
        // Outer swaps `b: foo(1)` (0..9) and `a: 2` (11..15) with literal `, `.
        let outer =
            FixUnit { start: 0, end: 15, edits: Vec::new(), pieces: vec![FixPiece::Copy(11, 15), FixPiece::Literal(", ".to_owned()), FixPiece::Copy(0, 9)] };
        // Multi-edit inner unit rewrites `foo` -> `bar` and `1` -> `9` inside `b: foo(1)`.
        let inner_multi = FixUnit { start: 3, end: 8, edits: vec![Edit::new(3, 6, "bar"), Edit::new(7, 8, "9")], pieces: Vec::new() };
        let inner_overlap = FixUnit { start: 6, end: 9, edits: vec![Edit::new(6, 9, "(0)")], pieces: Vec::new() };
        let top_overlap = FixUnit { start: 15, end: 15, edits: vec![Edit::new(15, 15, "!")], pieces: Vec::new() };

        assert_eq!(apply_fixes(text, vec![outer, inner_multi, inner_overlap, top_overlap]).as_deref(), Some("a: 2, b: bar(9)"));

        // Multi-edit unit with internally overlapping edits is rejected cleanly.
        let bad_outer = FixUnit { start: 0, end: 5, edits: Vec::new(), pieces: vec![FixPiece::Copy(0, 5)] };
        let bad_inner = FixUnit { start: 1, end: 4, edits: vec![Edit::new(1, 3, "x"), Edit::new(2, 4, "y")], pieces: Vec::new() };

        assert_eq!(apply_fixes("hello", vec![bad_outer, bad_inner]), None);
    }

    #[test]
    fn can_narrow_after_fixes_respects_disable_directives() {
        use super::can_narrow_after_fixes;

        let unit = |start, end| FixUnit { start, end, edits: Vec::new(), pieces: Vec::new() };

        assert!(can_narrow_after_fixes("const x = 1;\n", &[unit(0, 5)]));
        assert!(can_narrow_after_fixes("const cls = 'is-disabled';\n", &[unit(0, 5)]));

        let next_line = "// eslint-disable-next-line no-console\nconsole.log(1);\nvar x = 2;\n";
        let var_pos = u32::try_from(next_line.find("var").unwrap()).unwrap();

        assert!(can_narrow_after_fixes(next_line, &[unit(var_pos, var_pos + 3)]));
        assert!(!can_narrow_after_fixes(next_line, &[unit(40, 47)]));

        let same_line = "console.log(1); // oxlint-disable-line no-console\nvar x = 2;\n";

        assert!(can_narrow_after_fixes(same_line, &[unit(50, 53)]));
        assert!(!can_narrow_after_fixes(same_line, &[unit(0, 7)]));
        assert!(!can_narrow_after_fixes("/* eslint-disable */\nvar x = 1;\n", &[unit(21, 24)]));
    }
}
