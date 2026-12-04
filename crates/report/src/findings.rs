use std::collections::BTreeMap;

use fmtkit_core::{Diagnostic, Report, Severity};

/// Everything a report says about one path, in display order.
pub(crate) struct Group<'a> {
    /// Repository-relative path, or `""` for findings that belong to no file.
    pub file: &'a str,
    /// Violations, lint diagnostics, complexity findings, and vet errors,
    /// ordered by line and column; file-level findings (line 0) come first.
    pub items: Vec<Item<'a>>,
    /// Why the file could not be processed.
    pub error: Option<&'a str>,
    /// The steps that changed the file, when it changed.
    pub applied: Option<&'a [String]>,
}

pub(crate) struct Item<'a> {
    pub line: u32,
    pub column: u32,
    pub rule: &'a str,
    pub message: &'a str,
    pub severity: Severity,
}

impl<'a> From<&'a Diagnostic> for Item<'a> {
    fn from(diagnostic: &'a Diagnostic) -> Self {
        Self { line: diagnostic.line, column: diagnostic.column, rule: &diagnostic.rule, message: &diagnostic.message, severity: diagnostic.severity }
    }
}

/// Every path with something to say, sorted by path. Clean files are left out.
pub(crate) fn groups(report: &Report) -> Vec<Group<'_>> {
    if report.vet.errors.is_empty()
        && report.files.windows(2).all(|pair| pair[0].file < pair[1].file)
        && report.complexity.windows(2).all(|pair| pair[0].file <= pair[1].file)
    {
        return merge_sorted(report);
    }

    let mut groups: BTreeMap<&str, Group<'_>> = BTreeMap::new();

    for file in &report.files {
        if !file.changed && file.error.is_none() && file.violations.is_empty() && file.lint.is_empty() {
            continue;
        }

        let group = entry(&mut groups, &file.file);

        group.items.reserve(file.violations.len() + file.lint.len());
        group.items.extend(file.violations.iter().chain(&file.lint).map(Item::from));
        group.error = file.error.as_deref();
        group.applied = file.changed.then_some(file.applied.as_slice());
    }

    for finding in &report.complexity {
        let item = Item { line: finding.line, column: 0, rule: &finding.rule, message: &finding.message, severity: Severity::Error };

        entry(&mut groups, &finding.file).items.push(item);
    }

    for error in &report.vet.errors {
        entry(&mut groups, &error.file).items.push(Item::from(error));
    }

    let mut groups: Vec<_> = groups.into_values().collect();

    for group in &mut groups {
        group.items.sort_by_key(|item| (item.line, item.column));
    }

    groups
}

fn entry<'a, 'm>(groups: &'m mut BTreeMap<&'a str, Group<'a>>, file: &'a str) -> &'m mut Group<'a> {
    groups.entry(file).or_insert_with(|| Group { file, items: Vec::new(), error: None, applied: None })
}

/// Linear merge of already-sorted `report.files` and `report.complexity`
/// without allocating a `BTreeMap`.
fn merge_sorted(report: &Report) -> Vec<Group<'_>> {
    let mut out = Vec::with_capacity(report.files.len());
    let mut cx_idx = 0;
    let cx = &report.complexity;

    for file in &report.files {
        while cx_idx < cx.len() && cx[cx_idx].file.as_str() < file.file.as_str() {
            let path = cx[cx_idx].file.as_str();
            let mut items = Vec::new();

            while cx_idx < cx.len() && cx[cx_idx].file.as_str() == path {
                let finding = &cx[cx_idx];

                items.push(Item { line: finding.line, column: 0, rule: &finding.rule, message: &finding.message, severity: Severity::Error });
                cx_idx += 1;
            }

            items.sort_by_key(|item| (item.line, item.column));
            out.push(Group { file: path, items, error: None, applied: None });
        }

        let cx_start = cx_idx;

        while cx_idx < cx.len() && cx[cx_idx].file.as_str() == file.file.as_str() {
            cx_idx += 1;
        }

        let cx_slice = &cx[cx_start..cx_idx];

        if !file.changed && file.error.is_none() && file.violations.is_empty() && file.lint.is_empty() && cx_slice.is_empty() {
            continue;
        }

        let mut items = Vec::with_capacity(file.violations.len() + file.lint.len() + cx_slice.len());

        items.extend(file.violations.iter().chain(&file.lint).map(Item::from));
        items.extend(cx_slice.iter().map(|finding| Item {
            line: finding.line,
            column: 0,
            rule: &finding.rule,
            message: &finding.message,
            severity: Severity::Error,
        }));
        items.sort_by_key(|item| (item.line, item.column));

        out.push(Group { file: &file.file, items, error: file.error.as_deref(), applied: file.changed.then_some(file.applied.as_slice()) });
    }

    while cx_idx < cx.len() {
        let path = cx[cx_idx].file.as_str();
        let mut items = Vec::new();

        while cx_idx < cx.len() && cx[cx_idx].file.as_str() == path {
            let finding = &cx[cx_idx];

            items.push(Item { line: finding.line, column: 0, rule: &finding.rule, message: &finding.message, severity: Severity::Error });
            cx_idx += 1;
        }

        items.sort_by_key(|item| (item.line, item.column));
        out.push(Group { file: path, items, error: None, applied: None });
    }

    out
}

#[cfg(test)]
mod tests {
    use fmtkit_core::{ComplexityFinding, FileOutcome, Lang, Mode, REPORT_SCHEMA, Report, RunResult, VetOutcome};

    use super::groups;

    #[test]
    fn merge_sorted_handles_complexity_before_matching_and_after_files() {
        let cx = |file: &str, line: u32| ComplexityFinding {
            file: file.into(),
            rule: "complexity/cyclomatic".into(),
            line,
            key: format!("{file}#fn"),
            message: "too complex".into(),
        };
        let report = Report {
            schema: REPORT_SCHEMA,
            mode: Mode::Check,
            result: RunResult::Fail,
            files: vec![
                FileOutcome::new("b.ts", Some(Lang::Ts)),
                FileOutcome { changed: true, applied: vec!["oxfmt".into()], ..FileOutcome::new("c.ts", Some(Lang::Ts)) },
            ],
            complexity: vec![cx("a.ts", 0), cx("b.ts", 10), cx("z.ts", 0)],
            vet: VetOutcome::default(),
            missing: Vec::new(),
        };

        let merged = groups(&report);
        let paths: Vec<&str> = merged.iter().map(|g| g.file).collect();

        assert_eq!(paths, vec!["a.ts", "b.ts", "c.ts", "z.ts"]);
        assert_eq!(merged[1].items.len(), 1);
        assert_eq!(merged[1].items[0].line, 10);
    }
}
