//! Native Rust port of `go/helper/lint/{lint,nesting,length}.go`:
//! `go/max-depth`, `go/max-nested-funcs`, and `go/line-length`.

use fmtkit_core::{Diagnostic, Severity};

use super::ast::{Arena, BlockStmt, ByteSpan, DeclKind, ExprId, ExprKind, File, Spec, StmtId, StmtKind};
use super::lexer::TokenKind;
use crate::Limits;

const RULE_MAX_DEPTH: &str = "go/max-depth";
const RULE_MAX_NESTED_FUNCS: &str = "go/max-nested-funcs";
const RULE_LINE_LENGTH: &str = "go/line-length";
const DEFAULT_TAB_WIDTH: usize = 4;

pub(crate) fn check_file(rel: &str, src: &str, arena: &Arena, file: &File, limits: Limits) -> Vec<Diagnostic> {
    if limits.max_depth == 0 && limits.max_nested_funcs == 0 && limits.max_line_length == 0 {
        return Vec::new();
    }

    let tab_width = if limits.tab_width < 1 { DEFAULT_TAB_WIDTH } else { limits.tab_width as usize };
    let max_line = limits.max_line_length as usize;
    let has_long_line =
        max_line > 0 && (arena.lines.max_line_bytes as usize) * tab_width > max_line && has_long_line_scan(src.as_bytes(), arena, max_line, tab_width);

    if limits.max_depth == 0 && limits.max_nested_funcs == 0 && !has_long_line {
        return Vec::new();
    }

    let mut walker = NestingWalker {
        rel,
        arena,
        max_depth: limits.max_depth,
        max_nested_funcs: limits.max_nested_funcs,
        collect_strings: has_long_line,
        out: Vec::new(),
        strings: Vec::new(),
    };

    walker.walk_file(file);

    let mut out = walker.out;

    if has_long_line {
        check_line_length(rel, src, arena, file, max_line, tab_width, &walker.strings, &mut out);
    }

    out.sort_by_key(|d| (d.line, d.column));

    out
}

pub(crate) fn has_long_line_scan(src: &[u8], arena: &Arena, limit: usize, tab_width: usize) -> bool {
    if limit == 0 {
        return false;
    }

    let tw = tab_width.max(1);
    let min_bytes = limit / tw;
    let starts = &arena.lines.starts;

    for i in 0..starts.len() {
        let start = starts[i] as usize;
        let end = starts.get(i + 1).map_or(src.len(), |&next| (next as usize).saturating_sub(1));

        if end.saturating_sub(start) <= min_bytes {
            continue;
        }

        let line = &src[start..end];
        let tabs = line.iter().fold(0usize, |acc, &b| acc + usize::from(b == b'\t'));

        if line.len() + tabs * (tw - 1) > limit {
            return true;
        }
    }

    false
}

struct NestingWalker<'a> {
    rel: &'a str,
    arena: &'a Arena,
    max_depth: u32,
    max_nested_funcs: u32,
    collect_strings: bool,
    out: Vec<Diagnostic>,
    strings: Vec<ByteSpan>,
}

impl NestingWalker<'_> {
    fn walk_file(&mut self, file: &File) {
        for decl in &self.arena.decls[file.decls.as_range()] {
            match decl.kind {
                DeclKind::Func(func) => {
                    if let Some(body) = func.body {
                        self.walk_block(body, 0, 0);
                    }
                }
                DeclKind::Gen(gd) => {
                    for spec in self.arena.spec_list(gd.specs) {
                        match spec {
                            Spec::Import(imp) => {
                                if self.collect_strings {
                                    self.strings.push(imp.path);
                                }
                            }
                            Spec::Value(v) => {
                                if let Some(ty) = v.ty {
                                    self.walk_expr(ty, 0);
                                }
                                for &val in self.arena.expr_list(v.values) {
                                    self.walk_expr(val, 0);
                                }
                            }
                            Spec::Type(t) => {
                                self.walk_expr(t.ty, 0);
                            }
                        }
                    }
                }
            }
        }
    }

    fn walk_block(&mut self, block: BlockStmt, depth: u32, funcs: u32) {
        for &stmt_id in self.arena.stmt_list(block.stmts) {
            self.walk_stmt(stmt_id, depth, funcs);
        }
    }

    fn enter_depth(&mut self, pos: u32, depth: u32) -> u32 {
        let next = depth + 1;

        if self.max_depth > 0 && next > self.max_depth {
            let (line, column) = self.arena.lines.line_col(pos);

            self.out.push(Diagnostic {
                rule: RULE_MAX_DEPTH.to_owned(),
                file: self.rel.to_owned(),
                line,
                column,
                message: format!("Blocks are nested too deeply ({next}). Maximum allowed is {}.", self.max_depth),
                severity: Severity::Error,
            });
        }

        next
    }

    fn walk_if(&mut self, stmt_id: StmtId, depth: u32, funcs: u32) {
        let StmtKind::If { init, cond, body, else_stmt } = self.arena.stmt(stmt_id).kind else {
            return;
        };

        if let Some(i) = init {
            self.walk_stmt(i, depth, funcs);
        }

        self.walk_expr(cond, funcs);
        self.walk_block(body, depth, funcs);

        if let Some(e) = else_stmt {
            if matches!(self.arena.stmt(e).kind, StmtKind::If { .. }) {
                self.walk_if(e, depth, funcs);
            } else {
                self.walk_stmt(e, depth, funcs);
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn walk_stmt(&mut self, stmt_id: StmtId, depth: u32, funcs: u32) {
        let stmt = *self.arena.stmt(stmt_id);

        match stmt.kind {
            StmtKind::Empty | StmtKind::Branch { .. } => {}
            StmtKind::Decl(gd) => {
                for spec in self.arena.spec_list(gd.specs) {
                    match spec {
                        Spec::Value(v) => {
                            if let Some(ty) = v.ty {
                                self.walk_expr(ty, funcs);
                            }
                            for &val in self.arena.expr_list(v.values) {
                                self.walk_expr(val, funcs);
                            }
                        }
                        Spec::Type(t) => self.walk_expr(t.ty, funcs),
                        Spec::Import(_) => {}
                    }
                }
            }
            StmtKind::Labeled { stmt: inner, .. } => self.walk_stmt(inner, depth, funcs),
            StmtKind::Expr(e) | StmtKind::Go(e) | StmtKind::Defer(e) => self.walk_expr(e, funcs),
            StmtKind::Send { chan, value, .. } => {
                self.walk_expr(chan, funcs);
                self.walk_expr(value, funcs);
            }
            StmtKind::IncDec { x, .. } => self.walk_expr(x, funcs),
            StmtKind::Assign { lhs, rhs, .. } => {
                for &e in self.arena.expr_list(lhs) {
                    self.walk_expr(e, funcs);
                }
                for &e in self.arena.expr_list(rhs) {
                    self.walk_expr(e, funcs);
                }
            }
            StmtKind::Return { results } => {
                for &e in self.arena.expr_list(results) {
                    self.walk_expr(e, funcs);
                }
            }
            StmtKind::Block(block) => self.walk_block(block, depth, funcs),
            StmtKind::If { .. } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                self.walk_if(stmt_id, inner, funcs);
            }
            StmtKind::For { init, cond, post, body } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                if let Some(i) = init {
                    self.walk_stmt(i, inner, funcs);
                }
                if let Some(c) = cond {
                    self.walk_expr(c, funcs);
                }
                if let Some(p) = post {
                    self.walk_stmt(p, inner, funcs);
                }

                self.walk_block(body, inner, funcs);
            }
            StmtKind::Range { key, value, x, body, .. } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                if let Some(k) = key {
                    self.walk_expr(k, funcs);
                }
                if let Some(v) = value {
                    self.walk_expr(v, funcs);
                }

                self.walk_expr(x, funcs);
                self.walk_block(body, inner, funcs);
            }
            StmtKind::Switch { init, tag, cases, .. } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                if let Some(i) = init {
                    self.walk_stmt(i, inner, funcs);
                }
                if let Some(t) = tag {
                    self.walk_expr(t, funcs);
                }

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e, funcs);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, inner, funcs);
                    }
                }
            }
            StmtKind::TypeSwitch { init, assign, cases, .. } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                if let Some(i) = init {
                    self.walk_stmt(i, inner, funcs);
                }

                self.walk_stmt(assign, inner, funcs);

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e, funcs);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, inner, funcs);
                    }
                }
            }
            StmtKind::Select { comms, .. } => {
                let inner = self.enter_depth(stmt.span.start, depth);

                for clause in self.arena.comm_list(comms) {
                    if let Some(comm) = clause.comm {
                        self.walk_stmt(comm, inner, funcs);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, inner, funcs);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn walk_expr(&mut self, expr_id: ExprId, funcs: u32) {
        let expr = *self.arena.expr(expr_id);

        match expr.kind {
            ExprKind::Ident(_) | ExprKind::FuncType(_) => {}
            ExprKind::BasicLit { kind } => {
                if self.collect_strings && kind == TokenKind::String {
                    self.strings.push(expr.span);
                }
            }
            ExprKind::FuncLit { body, .. } => {
                self.walk_block(body, 0, funcs);
            }
            ExprKind::CompositeLit { ty, elts, .. } => {
                if let Some(t) = ty {
                    self.walk_expr(t, funcs);
                }
                for &e in self.arena.expr_list(elts) {
                    self.walk_expr(e, funcs);
                }
            }
            ExprKind::Paren { x } | ExprKind::Selector { x, .. } | ExprKind::Star { x } | ExprKind::Unary { x, .. } | ExprKind::ChanType { value: x, .. } => {
                self.walk_expr(x, funcs);
            }
            ExprKind::Index { x, index, .. } => {
                self.walk_expr(x, funcs);
                self.walk_expr(index, funcs);
            }
            ExprKind::IndexList { x, indices, .. } => {
                self.walk_expr(x, funcs);
                for &i in self.arena.expr_list(indices) {
                    self.walk_expr(i, funcs);
                }
            }
            ExprKind::Slice { x, low, high, max, .. } => {
                self.walk_expr(x, funcs);
                if let Some(l) = low {
                    self.walk_expr(l, funcs);
                }
                if let Some(h) = high {
                    self.walk_expr(h, funcs);
                }
                if let Some(m) = max {
                    self.walk_expr(m, funcs);
                }
            }
            ExprKind::TypeAssert { x, ty } => {
                self.walk_expr(x, funcs);
                if let Some(t) = ty {
                    self.walk_expr(t, funcs);
                }
            }
            ExprKind::Call { fun, args, .. } => {
                self.walk_expr(fun, funcs);

                for &arg in self.arena.expr_list(args) {
                    let unparen = self.arena.unparen(arg);

                    if matches!(self.arena.expr(unparen).kind, ExprKind::FuncLit { .. }) {
                        let next_funcs = funcs + 1;

                        if self.max_nested_funcs > 0 && next_funcs > self.max_nested_funcs {
                            let (line, column) = self.arena.lines.line_col(self.arena.expr(unparen).span.start);

                            self.out.push(Diagnostic {
                                rule: RULE_MAX_NESTED_FUNCS.to_owned(),
                                file: self.rel.to_owned(),
                                line,
                                column,
                                message: format!("Too many nested function literals ({next_funcs}). Maximum allowed is {}.", self.max_nested_funcs),
                                severity: Severity::Error,
                            });
                        }

                        self.walk_expr(arg, next_funcs);
                    } else {
                        self.walk_expr(arg, funcs);
                    }
                }
            }
            ExprKind::Binary { x, y, .. } | ExprKind::KeyValue { key: x, value: y, .. } | ExprKind::MapType { key: x, value: y } => {
                self.walk_expr(x, funcs);
                self.walk_expr(y, funcs);
            }
            ExprKind::Ellipsis { elt } => {
                if let Some(e) = elt {
                    self.walk_expr(e, funcs);
                }
            }
            ExprKind::ArrayType { len, elt } => {
                if let Some(l) = len {
                    self.walk_expr(l, funcs);
                }

                self.walk_expr(elt, funcs);
            }
            ExprKind::StructType { fields, .. } => {
                for field in self.arena.field_list(fields.fields) {
                    self.walk_expr(field.ty, funcs);
                    if self.collect_strings
                        && let Some(tag) = field.tag
                    {
                        self.strings.push(tag);
                    }
                }
            }
            ExprKind::InterfaceType { methods, .. } => {
                for m in self.arena.field_list(methods.fields) {
                    self.walk_expr(m.ty, funcs);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// go/line-length
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct SpanItem {
    start: usize,
    end: usize,
    comment: bool,
}

#[allow(clippy::too_many_arguments)]
fn check_line_length(rel: &str, src: &str, arena: &Arena, file: &File, limit: usize, tab_width: usize, strings: &[ByteSpan], out: &mut Vec<Diagnostic>) {
    let bytes = src.as_bytes();
    let imports: Vec<(usize, usize)> = arena.import_specs[file.imports.as_range()].iter().map(|s| (s.span.start as usize, s.span.end as usize)).collect();
    let mut spans: Option<Vec<SpanItem>> = None;

    let mut start = 0usize;
    let mut number = 1u32;

    while start <= bytes.len() {
        let end = bytes[start..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| start + i);
        let text = bytes[start..end].strip_suffix(b"\r").unwrap_or(&bytes[start..end]);

        if text.len() * tab_width > limit {
            let tabs = text.iter().fold(0usize, |acc, &b| acc + usize::from(b == b'\t'));

            if text.len() + tabs * (tab_width - 1) > limit {
                let (width, cut) = measure_line(text, tab_width, limit);

                if width > limit && !is_imported(&imports, start, text, cut) {
                    let all_spans = spans.get_or_insert_with(|| build_spans(arena, strings));

                    if !is_directive(all_spans, start, text) && !is_unbreakable(all_spans, start, text, cut) {
                        out.push(Diagnostic {
                            rule: RULE_LINE_LENGTH.to_owned(),
                            file: rel.to_owned(),
                            line: number,
                            column: u32::try_from(cut + 1).unwrap_or(u32::MAX),
                            message: format!("This line has a length of {width}. Maximum allowed is {limit}."),
                            severity: Severity::Error,
                        });
                    }
                }
            }
        }

        if end == bytes.len() {
            break;
        }

        start = end + 1;
        number += 1;
    }
}

fn build_spans(arena: &Arena, strings: &[ByteSpan]) -> Vec<SpanItem> {
    let mut out = Vec::with_capacity(strings.len() + arena.comments.len());

    for &s in strings {
        out.push(SpanItem { start: s.start as usize, end: s.end as usize, comment: false });
    }

    for &c in &arena.comments {
        out.push(SpanItem { start: c.start as usize, end: c.end as usize, comment: true });
    }

    out.sort_unstable_by_key(|s| s.start);

    out
}

fn span_at(spans: &[SpanItem], offset: usize) -> Option<SpanItem> {
    let idx = spans.partition_point(|s| s.end <= offset);

    spans.get(idx).copied().filter(|s| s.start <= offset)
}

fn measure_line(text: &[u8], tab_width: usize, limit: usize) -> (usize, usize) {
    let s = std::str::from_utf8(text).unwrap_or("");
    let mut width = 0usize;
    let mut cut = text.len();

    for (i, ch) in s.char_indices() {
        if ch == '\t' {
            width += tab_width - (width % tab_width);
        } else {
            width += 1;
        }

        if width > limit && cut == text.len() {
            cut = i;
        }
    }

    (width, cut)
}

fn is_imported(imports: &[(usize, usize)], at: usize, text: &[u8], cut: usize) -> bool {
    let offset = at + cut;

    for &(start, end) in imports {
        if start > offset || offset >= end {
            continue;
        }

        let after = end.saturating_sub(at).min(text.len());
        let rest = trim_left_bytes(&text[after..], b" \t;)");

        return rest.is_empty();
    }

    false
}

fn is_directive(spans: &[SpanItem], at: usize, text: &[u8]) -> bool {
    let Some(indent) = text.iter().position(|&b| b != b' ' && b != b'\t') else {
        return false;
    };

    if !text[indent..].starts_with(b"//go:") {
        return false;
    }

    span_at(spans, at + indent).is_some_and(|s| s.comment && s.start == at + indent)
}

fn is_unbreakable(spans: &[SpanItem], at: usize, text: &[u8], cut: usize) -> bool {
    if span_at(spans, at + cut).is_some_and(|s| !s.comment && s.end >= at + text.len()) {
        return true;
    }

    if trim_right_bytes(text, b" \t").len() <= cut {
        return false;
    }

    let trimmed = trim_right_bytes(text, b" \t)]},;");

    if trimmed.is_empty() {
        return false;
    }

    let last = trimmed.len() - 1;
    let mut first = cut;

    while first < text.len() && (text[first] == b' ' || text[first] == b'\t') {
        first += 1;
    }

    first = first.min(last);

    let head_idx = text.iter().position(|&b| b != b' ' && b != b'\t').unwrap_or(0);
    let head = span_at(spans, at + head_idx);
    let Some(tail) = span_at(spans, at + last) else {
        return false;
    };

    if tail.comment {
        return head.is_some_and(|h| h.comment) && is_url(text, first);
    }

    tail.start <= at + first
}

fn is_url(text: &[u8], first: usize) -> bool {
    let start = text[..first].iter().rposition(|&b| b == b' ' || b == b'\t').map_or(0, |i| i + 1);
    let rest = trim_right_bytes(&text[start..], b" \t");

    if rest.iter().any(|&b| b == b' ' || b == b'\t') {
        return false;
    }

    let Some(sep) = rest.windows(3).position(|w| w == b"://") else {
        return false;
    };

    if sep + 3 == rest.len() {
        return false;
    }

    let scheme = trim_left_bytes(&rest[..sep], b"([<{'\"`");

    !scheme.is_empty() && scheme[0].is_ascii_alphabetic() && scheme[1..].iter().all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
}

fn trim_left_bytes<'a>(mut s: &'a [u8], set: &[u8]) -> &'a [u8] {
    while let Some(&first) = s.first() {
        if set.contains(&first) {
            s = &s[1..];
        } else {
            break;
        }
    }

    s
}

fn trim_right_bytes<'a>(mut s: &'a [u8], set: &[u8]) -> &'a [u8] {
    while let Some(&last) = s.last() {
        if set.contains(&last) {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }

    s
}
