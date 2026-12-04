//! Native Rust port of `go/helper/spacing/{gaps,literals,typeorder,spacing}.go`.
//!
//! Handles blank-line gaps, multi-line composite literal detection, and
//! type-order checks. Files carrying `//go:embed` directives or requiring
//! non-blank-line rewrites in format mode return `Err(())` so `fmtkit-go-helper`
//! runs the full Go rewriter.

use fmtkit_core::{Diagnostic, Severity};
use rustc_hash::FxHashMap;

use super::ast::{Arena, BlockStmt, Decl, DeclKind, ExprId, ExprKind, File, GenKind, Spec, StmtId, StmtKind};
use super::lexer::TokenKind;

#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SpacingResult {
    pub violations: Vec<Diagnostic>,
    pub changed: bool,
    pub pure_blank_lines: bool,
    pub preserves_gofmt: bool,
    pub gofmt_clean: bool,
    /// Present only in format mode when `changed` is true.
    pub formatted: Option<Vec<u8>>,
}

/// Run the spacing rule over `file`. Returns `Err(())` when the file should
/// fall back to `fmtkit-go-helper` (e.g. `//go:embed`, inline-comment
/// adjacency, adjacent declarations with type-order change, or format-mode
/// literal splits / type reorders).
pub(crate) fn analyze(rel: &str, src: &str, arena: &Arena, file: &File, check_mode: bool) -> Result<SpacingResult, ()> {
    if src.contains("go:embed") {
        return Err(());
    }

    let aliases = build_import_aliases(src, arena, file);
    let mut scanner =
        Scanner { rel, src, arena, aliases, insertions: Vec::new(), gap_violations: Vec::new(), lit_violations: Vec::new(), has_lit_edits: false };

    scanner.walk_file(file);
    scanner.analyze_decls(file);

    let type_violations = analyze_type_order(rel, arena, file);

    let mut violations = Vec::with_capacity(scanner.gap_violations.len() + scanner.lit_violations.len() + type_violations.len());
    violations.extend(scanner.gap_violations);
    violations.extend(scanner.lit_violations);
    violations.extend(type_violations.iter().cloned());

    scanner.insertions.sort_unstable();
    scanner.insertions.dedup();

    let has_insertions = !scanner.insertions.is_empty();
    let has_lit = scanner.has_lit_edits;
    let has_type = !type_violations.is_empty();

    if !has_insertions && !has_lit && !has_type {
        return Ok(SpacingResult { violations, changed: false, pure_blank_lines: false, preserves_gofmt: false, gofmt_clean: false, formatted: None });
    }

    let near_inline = has_insertions && insertions_near_inline_comments(src.as_bytes(), &scanner.insertions);
    let pure_blank = has_insertions && !has_lit && !has_type && !near_inline;

    if check_mode {
        if pure_blank {
            return Ok(SpacingResult { violations, changed: true, pure_blank_lines: true, preserves_gofmt: true, gofmt_clean: false, formatted: None });
        }

        if has_lit && !has_type {
            return Ok(SpacingResult { violations, changed: true, pure_blank_lines: false, preserves_gofmt: false, gofmt_clean: true, formatted: None });
        }

        if has_type && !has_lit && !near_inline && !decls_have_adjacent_lines(arena, file) {
            return Ok(SpacingResult { violations, changed: true, pure_blank_lines: false, preserves_gofmt: true, gofmt_clean: false, formatted: None });
        }

        // Complex spacing case (near inline comments, adjacent decls with type reorder, or lit+type): fallback.
        return Err(());
    }

    // Format mode: apply pure blank-line insertions directly; fall back for literal splits / type reorders.
    if pure_blank {
        let formatted = apply_blank_insertions(src.as_bytes(), &scanner.insertions);

        return Ok(SpacingResult { violations, changed: true, pure_blank_lines: true, preserves_gofmt: true, gofmt_clean: false, formatted: Some(formatted) });
    }

    Err(())
}

fn apply_blank_insertions(src: &[u8], offsets: &[usize]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() + offsets.len());
    let mut last = 0usize;

    for &off in offsets {
        out.extend_from_slice(&src[last..off]);
        out.push(b'\n');
        last = off;
    }

    out.extend_from_slice(&src[last..]);

    out
}

fn build_import_aliases<'a>(src: &'a str, arena: &Arena, file: &File) -> FxHashMap<&'a str, &'a str> {
    let mut aliases = FxHashMap::default();

    for spec in &arena.import_specs[file.imports.as_range()] {
        let raw = &src[spec.path.start as usize..spec.path.end as usize];
        let Some(path) = unquote_simple_import(raw) else {
            continue;
        };

        let Some(default_name) = stdlib_spacing_default(path) else {
            continue;
        };

        let name = spec.name.map_or(default_name, |id| id.text(src));

        if name == "_" || name == "." || name.trim().is_empty() {
            continue;
        }

        aliases.insert(name, path);
    }

    aliases
}

fn unquote_simple_import(raw: &str) -> Option<&str> {
    if raw.len() < 2 {
        return None;
    }

    let bytes = raw.as_bytes();

    if bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"' {
        let inner = &raw[1..raw.len() - 1];

        if inner.contains('\\') { None } else { Some(inner) }
    } else if bytes[0] == b'`' && bytes[bytes.len() - 1] == b'`' {
        Some(&raw[1..raw.len() - 1])
    } else {
        None
    }
}

fn stdlib_spacing_default(path: &str) -> Option<&'static str> {
    match path {
        "sort" => Some("sort"),
        "slices" => Some("slices"),
        "math/rand" | "math/rand/v2" => Some("rand"),
        _ => None,
    }
}

struct Scanner<'a> {
    rel: &'a str,
    src: &'a str,
    arena: &'a Arena,
    aliases: FxHashMap<&'a str, &'a str>,
    insertions: Vec<usize>,
    gap_violations: Vec<Diagnostic>,
    lit_violations: Vec<Diagnostic>,
    has_lit_edits: bool,
}

impl<'a> Scanner<'a> {
    fn walk_file(&mut self, file: &File) {
        for decl in &self.arena.decls[file.decls.as_range()] {
            match decl.kind {
                DeclKind::Func(func) => {
                    if let Some(body) = func.body {
                        self.walk_block(body);
                    }
                }
                DeclKind::Gen(gd) => {
                    for spec in self.arena.spec_list(gd.specs) {
                        match spec {
                            Spec::Value(v) => {
                                if let Some(ty) = v.ty {
                                    self.walk_expr(ty);
                                }
                                for &val in self.arena.expr_list(v.values) {
                                    self.walk_expr(val);
                                }
                            }
                            Spec::Type(t) => self.walk_expr(t.ty),
                            Spec::Import(_) => {}
                        }
                    }
                }
            }
        }
    }

    fn walk_block(&mut self, block: BlockStmt) {
        let list = self.arena.stmt_list(block.stmts);

        self.analyze_stmt_list(list);

        for &stmt_id in list {
            self.walk_stmt(stmt_id);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn walk_stmt(&mut self, stmt_id: StmtId) {
        match self.arena.stmt(stmt_id).kind {
            StmtKind::Empty | StmtKind::Branch { .. } => {}
            StmtKind::Decl(gd) => {
                for spec in self.arena.spec_list(gd.specs) {
                    match spec {
                        Spec::Value(v) => {
                            if let Some(ty) = v.ty {
                                self.walk_expr(ty);
                            }
                            for &val in self.arena.expr_list(v.values) {
                                self.walk_expr(val);
                            }
                        }
                        Spec::Type(t) => self.walk_expr(t.ty),
                        Spec::Import(_) => {}
                    }
                }
            }
            StmtKind::Labeled { stmt, .. } => self.walk_stmt(stmt),
            StmtKind::Expr(e) | StmtKind::Go(e) | StmtKind::Defer(e) => self.walk_expr(e),
            StmtKind::Send { chan, value, .. } => {
                self.walk_expr(chan);
                self.walk_expr(value);
            }
            StmtKind::IncDec { x, .. } => self.walk_expr(x),
            StmtKind::Assign { lhs, rhs, .. } => {
                for &e in self.arena.expr_list(lhs) {
                    self.walk_expr(e);
                }
                for &e in self.arena.expr_list(rhs) {
                    self.walk_expr(e);
                }
            }
            StmtKind::Return { results } => {
                for &e in self.arena.expr_list(results) {
                    self.walk_expr(e);
                }
            }
            StmtKind::Block(block) => self.walk_block(block),
            StmtKind::If { init, cond, body, else_stmt } => {
                if let Some(i) = init {
                    self.walk_stmt(i);
                }

                self.walk_expr(cond);
                self.walk_block(body);

                if let Some(e) = else_stmt {
                    self.walk_stmt(e);
                }
            }
            StmtKind::Switch { init, tag, cases, .. } => {
                if let Some(i) = init {
                    self.walk_stmt(i);
                }
                if let Some(t) = tag {
                    self.walk_expr(t);
                }

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e);
                    }

                    let body = self.arena.stmt_list(clause.body);

                    self.analyze_stmt_list(body);

                    for &s in body {
                        self.walk_stmt(s);
                    }
                }
            }
            StmtKind::TypeSwitch { init, assign, cases, .. } => {
                if let Some(i) = init {
                    self.walk_stmt(i);
                }

                self.walk_stmt(assign);

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e);
                    }

                    let body = self.arena.stmt_list(clause.body);

                    self.analyze_stmt_list(body);

                    for &s in body {
                        self.walk_stmt(s);
                    }
                }
            }
            StmtKind::Select { comms, .. } => {
                for clause in self.arena.comm_list(comms) {
                    if let Some(comm) = clause.comm {
                        self.walk_stmt(comm);
                    }

                    let body = self.arena.stmt_list(clause.body);

                    self.analyze_stmt_list(body);

                    for &s in body {
                        self.walk_stmt(s);
                    }
                }
            }
            StmtKind::For { init, cond, post, body } => {
                if let Some(i) = init {
                    self.walk_stmt(i);
                }
                if let Some(c) = cond {
                    self.walk_expr(c);
                }
                if let Some(p) = post {
                    self.walk_stmt(p);
                }

                self.walk_block(body);
            }
            StmtKind::Range { key, value, x, body, .. } => {
                if let Some(k) = key {
                    self.walk_expr(k);
                }
                if let Some(v) = value {
                    self.walk_expr(v);
                }

                self.walk_expr(x);
                self.walk_block(body);
            }
        }
    }

    fn walk_expr(&mut self, expr_id: ExprId) {
        match self.arena.expr(expr_id).kind {
            ExprKind::Ident(_) | ExprKind::BasicLit { .. } | ExprKind::FuncType(_) => {}
            ExprKind::FuncLit { body, .. } => self.walk_block(body),
            ExprKind::CompositeLit { ty, lbrace, rbrace, elts } => {
                self.visit_composite_lit(lbrace, rbrace, elts);

                if let Some(t) = ty {
                    self.walk_expr(t);
                }
                for &e in self.arena.expr_list(elts) {
                    self.walk_expr(e);
                }
            }
            ExprKind::Paren { x } | ExprKind::Selector { x, .. } | ExprKind::Star { x } | ExprKind::Unary { x, .. } => {
                self.walk_expr(x);
            }
            ExprKind::Index { x, index, .. } => {
                self.walk_expr(x);
                self.walk_expr(index);
            }
            ExprKind::IndexList { x, indices, .. } => {
                self.walk_expr(x);
                for &i in self.arena.expr_list(indices) {
                    self.walk_expr(i);
                }
            }
            ExprKind::Slice { x, low, high, max, .. } => {
                self.walk_expr(x);
                if let Some(l) = low {
                    self.walk_expr(l);
                }
                if let Some(h) = high {
                    self.walk_expr(h);
                }
                if let Some(m) = max {
                    self.walk_expr(m);
                }
            }
            ExprKind::TypeAssert { x, ty } => {
                self.walk_expr(x);
                if let Some(t) = ty {
                    self.walk_expr(t);
                }
            }
            ExprKind::Call { fun, args, .. } => {
                self.walk_expr(fun);
                for &a in self.arena.expr_list(args) {
                    self.walk_expr(a);
                }
            }
            ExprKind::Binary { x, y, .. } | ExprKind::KeyValue { key: x, value: y, .. } | ExprKind::MapType { key: x, value: y } => {
                self.walk_expr(x);
                self.walk_expr(y);
            }
            ExprKind::Ellipsis { elt } => {
                if let Some(e) = elt {
                    self.walk_expr(e);
                }
            }
            ExprKind::ArrayType { len, elt } => {
                if let Some(l) = len {
                    self.walk_expr(l);
                }

                self.walk_expr(elt);
            }
            ExprKind::StructType { fields, .. } => {
                for field in self.arena.field_list(fields.fields) {
                    self.walk_expr(field.ty);
                }
            }
            ExprKind::InterfaceType { methods, .. } => {
                for m in self.arena.field_list(methods.fields) {
                    self.walk_expr(m.ty);
                }
            }
            ExprKind::ChanType { value, .. } => self.walk_expr(value),
        }
    }

    fn visit_composite_lit(&mut self, lbrace: u32, rbrace: u32, elts_range: super::ast::IdRange) {
        let elts = self.arena.expr_list(elts_range);

        if elts.is_empty() {
            return;
        }

        let lb_line = self.arena.lines.line(lbrace);
        let rb_line = self.arena.lines.line(rbrace);

        if lb_line == rb_line {
            return;
        }

        let mut needs_split = false;

        if self.arena.lines.line(self.arena.expr(elts[0]).span.start) == lb_line {
            needs_split = true;
        }

        if !needs_split {
            for i in 1..elts.len() {
                if self.arena.lines.line(self.arena.expr(elts[i]).span.start) == self.arena.lines.line(self.arena.expr(elts[i - 1]).span.end) {
                    needs_split = true;

                    break;
                }
            }
        }

        if !needs_split && self.arena.lines.line(self.arena.expr(elts[elts.len() - 1]).span.end) == rb_line {
            needs_split = true;
        }

        if needs_split {
            self.has_lit_edits = true;
            self.lit_violations.push(Diagnostic {
                rule: "spacing".to_owned(),
                file: self.rel.to_owned(),
                line: lb_line,
                column: 0,
                message: "multi-line composite literal needs each item on its own line".to_owned(),
                severity: Severity::Error,
            });
        }
    }

    fn analyze_stmt_list(&mut self, list: &[StmtId]) {
        if list.len() < 2 {
            return;
        }

        for i in 0..list.len() - 1 {
            let current = list[i];
            let next = list[i + 1];
            let end_line = self.arena.lines.line(self.arena.stmt(current).span.end);
            let next_line = self.arena.lines.line(self.arena.stmt(next).span.start);

            if let Some(current_line) = self.setup_spacing_line(list, i, current, next) {
                self.gap_violations.push(Diagnostic {
                    rule: "spacing".to_owned(),
                    file: self.rel.to_owned(),
                    line: current_line,
                    column: 0,
                    message: "missing blank line before selector call setup".to_owned(),
                    severity: Severity::Error,
                });
                self.insertions.push(self.arena.lines.line_start_offset(current_line));
            }

            if end_line == next_line {
                continue;
            }

            if let Some(message) = self.statement_gap_rule(current, next)
                && next_line < end_line + 2
            {
                self.gap_violations.push(Diagnostic {
                    rule: "spacing".to_owned(),
                    file: self.rel.to_owned(),
                    line: next_line,
                    column: 0,
                    message,
                    severity: Severity::Error,
                });
                self.insertions.push(self.arena.lines.line_start_offset(next_line));
            }
        }
    }

    fn analyze_decls(&mut self, file: &File) {
        let decls = &self.arena.decls[file.decls.as_range()];

        if decls.len() < 2 {
            return;
        }

        for i in 0..decls.len() - 1 {
            let current = decls[i];
            let next = decls[i + 1];

            if !is_type_decl(&current) && !is_type_decl(&next) {
                continue;
            }

            let end_line = self.arena.lines.line(current.span.end);
            let next_line = self.arena.lines.line(next.span.start);

            if next_line >= end_line + 2 {
                continue;
            }

            self.gap_violations.push(Diagnostic {
                rule: "spacing".to_owned(),
                file: self.rel.to_owned(),
                line: next_line,
                column: 0,
                message: "missing blank line around type definition".to_owned(),
                severity: Severity::Error,
            });
            self.insertions.push(self.arena.lines.line_start_offset(next_line));
        }
    }

    fn setup_spacing_line(&self, list: &[StmtId], index: usize, current: StmtId, next: StmtId) -> Option<u32> {
        if index == 0 {
            return None;
        }

        let receiver_name = self.selector_receiver_name(next)?;
        let assigned_name = self.assigned_identifier(current)?;

        if assigned_name != receiver_name {
            return None;
        }

        let current_line = self.arena.lines.line(self.arena.stmt(current).span.start);
        let prev_end_line = self.arena.lines.line(self.arena.stmt(list[index - 1]).span.end);

        (current_line < prev_end_line + 2).then_some(current_line)
    }

    fn statement_gap_rule(&self, current: StmtId, next: StmtId) -> Option<String> {
        if let Some(label) = self.requires_leading_blank_line(next) {
            return Some(format!("missing blank line before {label}"));
        }

        if let Some(label) = self.requires_trailing_blank_line(current, next) {
            return Some(format!("missing blank line after {label}"));
        }

        None
    }

    fn requires_trailing_blank_line(&self, current: StmtId, next: StmtId) -> Option<String> {
        if self.is_subtest_call(current) {
            return Some("subtest".to_owned());
        }
        if self.is_testing_helper_call(current) {
            return Some("t.Helper call".to_owned());
        }
        if self.is_anonymous_func_assignment_stmt(current) {
            return Some("anonymous function assignment".to_owned());
        }
        if let Some(label) = self.stdlib_spaced_call_label(current) {
            return Some(label.to_owned());
        }

        match self.arena.stmt(current).kind {
            StmtKind::If { .. }
            | StmtKind::For { .. }
            | StmtKind::Range { .. }
            | StmtKind::Switch { .. }
            | StmtKind::TypeSwitch { .. }
            | StmtKind::Select { .. }
            | StmtKind::Defer(_)
            | StmtKind::Branch { .. } => Some(self.statement_label(current)),
            StmtKind::Decl(gd) => {
                if gd.kind == GenKind::Type {
                    return Some(self.statement_label(current));
                }
                if gd.kind == GenKind::Var && !self.is_short_assign(next) && !self.is_var_decl(next) {
                    return Some(self.statement_label(current));
                }

                None
            }
            _ => None,
        }
    }

    fn requires_leading_blank_line(&self, stmt: StmtId) -> Option<String> {
        if self.is_subtest_call(stmt) {
            return Some("subtest".to_owned());
        }
        if let Some(label) = self.route_registry_call_label(stmt) {
            return Some(label.to_owned());
        }
        if let Some(label) = self.stdlib_spaced_call_label(stmt) {
            return Some(label.to_owned());
        }

        match self.arena.stmt(stmt).kind {
            StmtKind::If { .. }
            | StmtKind::For { .. }
            | StmtKind::Range { .. }
            | StmtKind::Switch { .. }
            | StmtKind::TypeSwitch { .. }
            | StmtKind::Select { .. }
            | StmtKind::Defer(_)
            | StmtKind::Return { .. }
            | StmtKind::Branch { .. } => Some(self.statement_label(stmt)),
            StmtKind::Decl(gd) if matches!(gd.kind, GenKind::Type | GenKind::Var) => Some(self.statement_label(stmt)),
            _ => None,
        }
    }

    fn statement_label(&self, stmt: StmtId) -> String {
        if let Some(label) = self.stdlib_spaced_call_label(stmt) {
            return label.to_owned();
        }

        match self.arena.stmt(stmt).kind {
            StmtKind::If { .. } => "if statement".to_owned(),
            StmtKind::For { .. } => "for loop".to_owned(),
            StmtKind::Range { .. } => "range loop".to_owned(),
            StmtKind::Switch { .. } => "switch statement".to_owned(),
            StmtKind::TypeSwitch { .. } => "type switch".to_owned(),
            StmtKind::Select { .. } => "select statement".to_owned(),
            StmtKind::Defer(_) => "defer statement".to_owned(),
            StmtKind::Return { .. } => "return statement".to_owned(),
            StmtKind::Branch { tok, .. } => format!("{} statement", tok.as_str()),
            StmtKind::Decl(gd) => match gd.kind {
                GenKind::Type => "type definition".to_owned(),
                GenKind::Var => "var declaration".to_owned(),
                _ => "statement".to_owned(),
            },
            _ => "statement".to_owned(),
        }
    }

    fn selector_call(&self, stmt: StmtId) -> Option<(ExprId, super::ast::Ident, super::ast::IdRange)> {
        let StmtKind::Expr(e) = self.arena.stmt(stmt).kind else {
            return None;
        };
        let ExprKind::Call { fun, args, .. } = self.arena.expr(e).kind else {
            return None;
        };
        let ExprKind::Selector { x, sel } = self.arena.expr(fun).kind else {
            return None;
        };

        Some((x, sel, args))
    }

    fn route_registry_call_label(&self, stmt: StmtId) -> Option<&'static str> {
        let (x, sel, _) = self.selector_call(stmt)?;
        let ExprKind::Ident(recv) = self.arena.expr(x).kind else {
            return None;
        };

        if recv.text(self.src) == "routes" && matches!(sel.text(self.src), "Add" | "Group") { Some("routes call") } else { None }
    }

    fn is_subtest_call(&self, stmt: StmtId) -> bool {
        let Some((_, sel, args_range)) = self.selector_call(stmt) else {
            return false;
        };

        if sel.text(self.src) != "Run" {
            return false;
        }

        let args = self.arena.expr_list(args_range);

        args.len() == 2 && matches!(self.arena.expr(args[1]).kind, ExprKind::FuncLit { .. })
    }

    fn is_testing_helper_call(&self, stmt: StmtId) -> bool {
        let Some((x, sel, _)) = self.selector_call(stmt) else {
            return false;
        };

        sel.text(self.src) == "Helper" && matches!(self.arena.expr(x).kind, ExprKind::Ident(id) if id.text(self.src) == "t")
    }

    fn stdlib_spaced_call_label(&self, stmt: StmtId) -> Option<&'static str> {
        let (x, sel, _) = self.selector_call(stmt)?;
        let ExprKind::Ident(pkg) = self.arena.expr(x).kind else {
            return None;
        };

        self.selector_label(pkg.text(self.src), sel.text(self.src))
    }

    fn selector_receiver_name(&self, stmt: StmtId) -> Option<&'a str> {
        let (x, sel, _) = self.selector_call(stmt)?;
        let ExprKind::Ident(pkg) = self.arena.expr(x).kind else {
            return None;
        };
        let name = pkg.text(self.src);

        self.selector_label(name, sel.text(self.src)).map(|_| name)
    }

    fn selector_label(&self, receiver: &str, selector: &str) -> Option<&'static str> {
        if let Some(&path) = self.aliases.get(receiver) {
            return match path {
                "sort" => Some("sort call"),
                "slices" => selector.starts_with("Sort").then_some("sort call"),
                "math/rand" | "math/rand/v2" => Some("rand call"),
                _ => None,
            };
        }

        match receiver {
            "sort" => Some("sort call"),
            "slices" => selector.starts_with("Sort").then_some("sort call"),
            "rand" => Some("rand call"),
            _ => None,
        }
    }

    fn assigned_identifier(&self, stmt: StmtId) -> Option<&'a str> {
        match self.arena.stmt(stmt).kind {
            StmtKind::Assign { lhs, .. } => {
                let list = self.arena.expr_list(lhs);

                if list.len() != 1 {
                    return None;
                }

                match self.arena.expr(list[0]).kind {
                    ExprKind::Ident(id) => Some(id.text(self.src)),
                    _ => None,
                }
            }
            StmtKind::Decl(gd) if gd.kind == GenKind::Var => {
                let specs = self.arena.spec_list(gd.specs);

                if specs.len() != 1 {
                    return None;
                }

                let Spec::Value(v) = specs[0] else {
                    return None;
                };
                let names = self.arena.ident_list(v.names);

                (names.len() == 1).then(|| names[0].text(self.src))
            }
            _ => None,
        }
    }

    fn is_short_assign(&self, stmt: StmtId) -> bool {
        matches!(self.arena.stmt(stmt).kind, StmtKind::Assign { tok: TokenKind::Define, .. })
    }

    fn is_var_decl(&self, stmt: StmtId) -> bool {
        matches!(self.arena.stmt(stmt).kind, StmtKind::Decl(gd) if gd.kind == GenKind::Var)
    }

    fn is_anonymous_func_assignment_stmt(&self, stmt: StmtId) -> bool {
        match self.arena.stmt(stmt).kind {
            StmtKind::Assign { rhs, .. } => self.has_multiline_anon_func(self.arena.expr_list(rhs)),
            StmtKind::Decl(gd) if gd.kind == GenKind::Var => self.arena.spec_list(gd.specs).iter().any(|spec| match spec {
                Spec::Value(v) => self.has_multiline_anon_func(self.arena.expr_list(v.values)),
                _ => false,
            }),
            _ => false,
        }
    }

    fn has_multiline_anon_func(&self, exprs: &[ExprId]) -> bool {
        exprs.iter().any(|&id| {
            let e = self.arena.expr(id);
            let is_anon = match e.kind {
                ExprKind::FuncLit { .. } => true,
                ExprKind::Call { fun, .. } => matches!(self.arena.expr(fun).kind, ExprKind::FuncLit { .. }),
                _ => false,
            };

            is_anon && self.arena.lines.line(e.span.start) != self.arena.lines.line(e.span.end)
        })
    }
}

fn analyze_type_order(rel: &str, arena: &Arena, file: &File) -> Vec<Diagnostic> {
    let mut violations = Vec::new();
    let mut seen_non_type = false;

    for decl in &arena.decls[file.decls.as_range()] {
        if is_import_decl(decl) {
            continue;
        }

        if is_type_decl(decl) {
            if seen_non_type {
                violations.push(Diagnostic {
                    rule: "spacing".to_owned(),
                    file: rel.to_owned(),
                    line: arena.lines.line(decl.span.start),
                    column: 0,
                    message: "type definitions must appear at the beginning of the file".to_owned(),
                    severity: Severity::Error,
                });
            }

            continue;
        }

        seen_non_type = true;
    }

    violations
}

fn is_type_decl(decl: &Decl) -> bool {
    matches!(decl.kind, DeclKind::Gen(gd) if gd.kind == GenKind::Type)
}

fn is_import_decl(decl: &Decl) -> bool {
    matches!(decl.kind, DeclKind::Gen(gd) if gd.kind == GenKind::Import)
}

fn decls_have_adjacent_lines(arena: &Arena, file: &File) -> bool {
    let decls = &arena.decls[file.decls.as_range()];
    let mut imports_end = 0;

    while imports_end < decls.len() && is_import_decl(&decls[imports_end]) {
        imports_end += 1;
    }

    for i in (imports_end + 1)..decls.len() {
        let prev_end = arena.lines.line(decls[i - 1].span.end);
        let cur_pos = decls[i].doc_start.map_or(decls[i].span.start, |d| d.min(decls[i].span.start));

        if arena.lines.line(cur_pos) <= prev_end + 1 {
            return true;
        }
    }

    false
}

fn insertions_near_inline_comments(src: &[u8], insertions: &[usize]) -> bool {
    for &offset in insertions {
        if offset > src.len() {
            return true;
        }

        let mut prev_end = offset;

        if prev_end > 0 && src[prev_end - 1] == b'\n' {
            prev_end -= 1;
        }

        let prev_start = src[..prev_end].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);

        if !has_inline_comment(&src[prev_start..prev_end]) {
            continue;
        }

        let next_end = src[offset..].iter().position(|&b| b == b'\n').map_or(src.len(), |i| offset + i);

        if has_inline_comment(&src[offset..next_end]) {
            return true;
        }
    }

    false
}

fn has_inline_comment(line: &[u8]) -> bool {
    let trimmed = trim_ascii_whitespace(line);

    if trimmed.is_empty() || trimmed.starts_with(b"//") || trimmed.starts_with(b"/*") {
        return false;
    }

    trimmed.windows(2).any(|w| w == b"//" || w == b"/*")
}

fn trim_ascii_whitespace(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }

    s
}
