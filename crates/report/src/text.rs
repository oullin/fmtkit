use std::fmt::Write;

use fmtkit_core::{Mode, Report, RunResult, Severity};

use crate::findings::{self, Group, Item};
use crate::{Options, Summary, result_name};

const BOLD: &str = "1";
const RED: &str = "31";
const GREEN: &str = "32";
const YELLOW: &str = "33";
const MAGENTA: &str = "35";
const PATH: &str = "1;36";

/// The human report: a scope line, one block per path with something to say,
/// the vet status, missing paths, and a final `Result:` line.
pub(crate) fn render(report: &Report, options: Options) -> String {
    let summary = Summary::of(report);
    let check = report.mode == Mode::Check;
    let total_items = summary.violations + summary.lint + summary.complexity + summary.vet + summary.errors;
    let estimated = total_items.saturating_mul(96).saturating_add(summary.changed.saturating_mul(80)).saturating_add(256);
    let mut text = Text { out: String::with_capacity(estimated), color: options.color };

    if !options.quiet {
        if summary.files == 0 {
            text.line(YELLOW, "  No files in scope.");
        } else {
            let action = if check { "Checked" } else { "Formatted" };

            text.line(&format!("{BOLD};{GREEN}"), &format!("  {action} {} file(s).", summary.files));
        }

        text.blank();
    }

    for group in findings::groups(report) {
        let show_applied = check || !options.quiet;

        if group.items.is_empty() && group.error.is_none() && !show_applied {
            continue;
        }

        text.group(&group, check, show_applied);
    }

    if !options.quiet && text.vet(report) {
        text.blank();
    }

    for path in &report.missing {
        text.line(YELLOW, &format!("  ! path not found: {path}"));
    }

    if !report.missing.is_empty() {
        text.blank();
    }

    let tone = match report.result {
        RunResult::Pass | RunResult::Fixed => GREEN,
        RunResult::Fail => RED,
    };

    let counts = format!(
        "  Result: {}. {} file(s), {} changed, {} violation(s), {} lint, {} complexity, {} vet, {} error(s).",
        result_name(report.result),
        summary.files,
        summary.changed,
        summary.violations,
        summary.lint,
        summary.complexity,
        summary.vet,
        summary.errors,
    );

    text.line(&format!("{BOLD};{tone}"), &counts);
    text.out
}

struct Text {
    out: String,
    color: bool,
}

impl Text {
    /// Push `text` in `style`.
    fn paint(&mut self, style: &str, text: &str) {
        if self.color {
            let _ = write!(self.out, "\x1b[{style}m{text}\x1b[0m");
        } else {
            self.out.push_str(text);
        }
    }

    fn line(&mut self, style: &str, text: &str) {
        self.paint(style, text);
        self.out.push('\n');
    }

    fn blank(&mut self) {
        self.out.push('\n');
    }

    /// Push `message` and a newline, indenting its continuation lines under the first.
    fn message(&mut self, message: &str) {
        for (index, part) in message.split('\n').enumerate() {
            if index > 0 {
                self.out.push_str("\n      ");
            }

            self.out.push_str(part);
        }

        self.out.push('\n');
    }

    fn group(&mut self, group: &Group<'_>, check: bool, show_applied: bool) {
        let label = if group.file.is_empty() { "workspace" } else { group.file };

        if self.color {
            self.out.push_str("\x1b[");
            self.out.push_str(PATH);
            self.out.push_str("m  ");
            self.out.push_str(label);
            self.out.push_str("\x1b[0m\n");
        } else {
            self.out.push_str("  ");
            self.out.push_str(label);
            self.out.push('\n');
        }

        for item in &group.items {
            self.item(item);
        }

        if let Some(error) = group.error {
            if self.color {
                self.out.push_str("\x1b[");
                self.out.push_str(RED);
                self.out.push_str("m    ! ");
                self.message_inline(error);
                self.out.push_str("\x1b[0m\n");
            } else {
                self.out.push_str("    ! ");
                self.message(error);
            }
        }

        if let Some(applied) = group.applied.filter(|_| show_applied) {
            if self.color {
                self.out.push_str("\x1b[");
                self.out.push_str(GREEN);
                self.out.push('m');
            }

            self.out.push_str("    ✓ ");

            match (check, applied.is_empty()) {
                (true, true) => self.out.push_str("would reformat"),
                (false, true) => self.out.push_str("reformatted"),
                (true, false) => {
                    self.out.push_str("would apply ");
                    self.push_joined(applied);
                }
                (false, false) => {
                    self.out.push_str("applied ");
                    self.push_joined(applied);
                }
            }

            if self.color {
                self.out.push_str("\x1b[0m");
            }

            self.out.push('\n');
        }

        self.blank();
    }

    fn message_inline(&mut self, message: &str) {
        for (index, part) in message.split('\n').enumerate() {
            if index > 0 {
                self.out.push_str("\n      ");
            }

            self.out.push_str(part);
        }
    }

    fn push_joined(&mut self, items: &[String]) {
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.out.push_str(", ");
            }

            self.out.push_str(item);
        }
    }

    fn item(&mut self, item: &Item<'_>) {
        self.out.push_str("    ");

        if self.color {
            self.out.push_str("\x1b[");
            self.out.push_str(MAGENTA);
            self.out.push_str("m[");
            self.out.push_str(item.rule);
            self.out.push_str("]\x1b[0m ");
        } else {
            self.out.push('[');
            self.out.push_str(item.rule);
            self.out.push_str("] ");
        }

        match (item.line, item.column) {
            (0, _) => {}
            (line, 0) => {
                self.out.push_str("line ");
                push_u32(&mut self.out, line);
                self.out.push_str(": ");
            }
            (line, column) => {
                self.out.push_str("line ");
                push_u32(&mut self.out, line);
                self.out.push(':');
                push_u32(&mut self.out, column);
                self.out.push_str(": ");
            }
        }

        if item.severity == Severity::Warning {
            self.paint(YELLOW, "warning");
            self.out.push_str(": ");
        }

        self.message(item.message);
    }

    /// The vet status line, if vet has one to give; whether a line was written.
    fn vet(&mut self, report: &Report) -> bool {
        let vet = &report.vet;

        if let Some(reason) = &vet.skipped {
            self.line(YELLOW, &format!("  Skipped go vet: {reason}."));

            return true;
        }

        if vet.errors.is_empty() && !vet.targets.is_empty() {
            self.line(GREEN, &format!("  go vet passed on {} target(s).", vet.targets.len()));

            return true;
        }

        false
    }
}

fn push_u32(out: &mut String, mut n: u32) {
    let mut buf = [0u8; 10];
    let mut i = buf.len();

    loop {
        i -= 1;
        buf[i] = b'0' + u8::try_from(n % 10).unwrap_or(0);
        n /= 10;

        if n == 0 {
            break;
        }
    }

    if let Ok(s) = std::str::from_utf8(&buf[i..]) {
        out.push_str(s);
    }
}
