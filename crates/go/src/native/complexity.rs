//! Native Rust port of `go/helper/complexity/golang.go`, `gocyclo`, and `gocognit`.

use fmtkit_core::ComplexityScore;

use super::ast::{Arena, BlockStmt, DeclKind, ExprId, ExprKind, FieldList, File, FuncDecl, StmtId, StmtKind};
use super::lexer::TokenKind;

/// Score every function declaration with a body in `file`.
pub(crate) fn score_file(rel: &str, src: &str, arena: &Arena, file: &File) -> Vec<ComplexityScore> {
    let mut out = Vec::new();

    for decl in &arena.decls[file.decls.as_range()] {
        let DeclKind::Func(func) = decl.kind else {
            continue;
        };

        let Some(body) = func.body else {
            continue;
        };

        let name = function_name(src, arena, &func);
        let line = arena.lines.line(func.func_pos);
        let cyclomatic = cyclomatic_func(arena, &func, body);
        let cognitive = cognitive_func(src, arena, &func, body);

        out.push(ComplexityScore { key: format!("{rel}#{name}"), name, line, cyclomatic, cognitive });
    }

    out
}

fn function_name(src: &str, arena: &Arena, func: &FuncDecl) -> String {
    let fn_name = func.name.text(src);

    let Some(recv) = func.recv else {
        return fn_name.to_owned();
    };

    let fields = arena.field_list(recv.fields);

    if fields.is_empty() {
        return fn_name.to_owned();
    }

    let recv_str = receiver_type(src, arena, fields[0].ty);

    if recv_str.is_empty() {
        return fn_name.to_owned();
    }

    format!("({recv_str}).{fn_name}")
}

fn receiver_type(src: &str, arena: &Arena, expr_id: ExprId) -> String {
    match arena.expr(expr_id).kind {
        ExprKind::Ident(id) => id.text(src).to_owned(),
        ExprKind::Star { x } => format!("*{}", receiver_type(src, arena, x)),
        ExprKind::Index { x, index, .. } => format!("{}[{}]", receiver_type(src, arena, x), receiver_type(src, arena, index)),
        ExprKind::IndexList { x, indices, .. } => {
            let base = receiver_type(src, arena, x);
            let args: Vec<String> = arena.expr_list(indices).iter().map(|&id| receiver_type(src, arena, id)).collect();

            format!("{base}[{}]", args.join(", "))
        }
        ExprKind::Paren { x } => format!("({})", receiver_type(src, arena, x)),
        _ => {
            let span = arena.expr(expr_id).span;

            src[span.start as usize..span.end as usize].to_owned()
        }
    }
}

// ---------------------------------------------------------------------------
// Cyclomatic complexity (matches github.com/fzipp/gocyclo)
// ---------------------------------------------------------------------------

fn cyclomatic_func(arena: &Arena, _func: &FuncDecl, body: BlockStmt) -> u32 {
    let mut count = 1u32;

    cyclo_block(arena, body, &mut count);

    count
}

fn cyclo_block(arena: &Arena, block: BlockStmt, count: &mut u32) {
    for &stmt_id in arena.stmt_list(block.stmts) {
        cyclo_stmt(arena, stmt_id, count);
    }
}

#[allow(clippy::too_many_lines)]
fn cyclo_stmt(arena: &Arena, stmt_id: StmtId, count: &mut u32) {
    match arena.stmt(stmt_id).kind {
        StmtKind::Empty | StmtKind::Branch { .. } => {}
        StmtKind::Decl(gd) => {
            for spec in arena.spec_list(gd.specs) {
                if let super::ast::Spec::Value(v) = spec {
                    for &val in arena.expr_list(v.values) {
                        cyclo_expr(arena, val, count);
                    }
                }
            }
        }
        StmtKind::Labeled { stmt, .. } => cyclo_stmt(arena, stmt, count),
        StmtKind::Expr(e) | StmtKind::Go(e) | StmtKind::Defer(e) => cyclo_expr(arena, e, count),
        StmtKind::Send { chan, value, .. } => {
            cyclo_expr(arena, chan, count);
            cyclo_expr(arena, value, count);
        }
        StmtKind::IncDec { x, .. } => cyclo_expr(arena, x, count),
        StmtKind::Assign { lhs, rhs, .. } => {
            for &e in arena.expr_list(lhs) {
                cyclo_expr(arena, e, count);
            }
            for &e in arena.expr_list(rhs) {
                cyclo_expr(arena, e, count);
            }
        }
        StmtKind::Return { results } => {
            for &e in arena.expr_list(results) {
                cyclo_expr(arena, e, count);
            }
        }
        StmtKind::Block(block) => cyclo_block(arena, block, count),
        StmtKind::If { init, cond, body, else_stmt } => {
            *count += 1;

            if let Some(i) = init {
                cyclo_stmt(arena, i, count);
            }

            cyclo_expr(arena, cond, count);
            cyclo_block(arena, body, count);

            if let Some(e) = else_stmt {
                cyclo_stmt(arena, e, count);
            }
        }
        StmtKind::For { init, cond, post, body } => {
            *count += 1;

            if let Some(i) = init {
                cyclo_stmt(arena, i, count);
            }
            if let Some(c) = cond {
                cyclo_expr(arena, c, count);
            }
            if let Some(p) = post {
                cyclo_stmt(arena, p, count);
            }

            cyclo_block(arena, body, count);
        }
        StmtKind::Range { key, value, x, body, .. } => {
            *count += 1;

            if let Some(k) = key {
                cyclo_expr(arena, k, count);
            }
            if let Some(v) = value {
                cyclo_expr(arena, v, count);
            }

            cyclo_expr(arena, x, count);
            cyclo_block(arena, body, count);
        }
        StmtKind::Switch { init, tag, cases, .. } => {
            if let Some(i) = init {
                cyclo_stmt(arena, i, count);
            }
            if let Some(t) = tag {
                cyclo_expr(arena, t, count);
            }

            for clause in arena.case_list(cases) {
                if !clause.is_default {
                    *count += 1;

                    for &e in arena.expr_list(clause.list) {
                        cyclo_expr(arena, e, count);
                    }
                }

                for &s in arena.stmt_list(clause.body) {
                    cyclo_stmt(arena, s, count);
                }
            }
        }
        StmtKind::TypeSwitch { init, assign, cases, .. } => {
            if let Some(i) = init {
                cyclo_stmt(arena, i, count);
            }

            cyclo_stmt(arena, assign, count);

            for clause in arena.case_list(cases) {
                if !clause.is_default {
                    *count += 1;
                }

                for &s in arena.stmt_list(clause.body) {
                    cyclo_stmt(arena, s, count);
                }
            }
        }
        StmtKind::Select { comms, .. } => {
            for clause in arena.comm_list(comms) {
                if let Some(comm) = clause.comm {
                    *count += 1;
                    cyclo_stmt(arena, comm, count);
                }

                for &s in arena.stmt_list(clause.body) {
                    cyclo_stmt(arena, s, count);
                }
            }
        }
    }
}

fn cyclo_expr(arena: &Arena, expr_id: ExprId, count: &mut u32) {
    match arena.expr(expr_id).kind {
        ExprKind::Ident(_)
        | ExprKind::BasicLit { .. }
        | ExprKind::FuncType(_)
        | ExprKind::StructType { .. }
        | ExprKind::InterfaceType { .. }
        | ExprKind::MapType { .. }
        | ExprKind::ChanType { .. } => {}
        ExprKind::FuncLit { body, .. } => cyclo_block(arena, body, count),
        ExprKind::CompositeLit { ty, elts, .. } => {
            if let Some(t) = ty {
                cyclo_expr(arena, t, count);
            }
            for &e in arena.expr_list(elts) {
                cyclo_expr(arena, e, count);
            }
        }
        ExprKind::Paren { x } | ExprKind::Selector { x, .. } | ExprKind::Star { x } | ExprKind::Unary { x, .. } => {
            cyclo_expr(arena, x, count);
        }
        ExprKind::Index { x, index, .. } => {
            cyclo_expr(arena, x, count);
            cyclo_expr(arena, index, count);
        }
        ExprKind::IndexList { x, indices, .. } => {
            cyclo_expr(arena, x, count);
            for &i in arena.expr_list(indices) {
                cyclo_expr(arena, i, count);
            }
        }
        ExprKind::Slice { x, low, high, max, .. } => {
            cyclo_expr(arena, x, count);
            if let Some(l) = low {
                cyclo_expr(arena, l, count);
            }
            if let Some(h) = high {
                cyclo_expr(arena, h, count);
            }
            if let Some(m) = max {
                cyclo_expr(arena, m, count);
            }
        }
        ExprKind::TypeAssert { x, .. } => cyclo_expr(arena, x, count),
        ExprKind::Call { fun, args, .. } => {
            cyclo_expr(arena, fun, count);
            for &a in arena.expr_list(args) {
                cyclo_expr(arena, a, count);
            }
        }
        ExprKind::Binary { x, op, y, .. } => {
            if matches!(op, TokenKind::LAnd | TokenKind::LOr) {
                *count += 1;
            }

            cyclo_expr(arena, x, count);
            cyclo_expr(arena, y, count);
        }
        ExprKind::KeyValue { key, value, .. } => {
            cyclo_expr(arena, key, count);
            cyclo_expr(arena, value, count);
        }
        ExprKind::Ellipsis { elt } => {
            if let Some(e) = elt {
                cyclo_expr(arena, e, count);
            }
        }
        ExprKind::ArrayType { len, elt } => {
            if let Some(l) = len {
                cyclo_expr(arena, l, count);
            }

            cyclo_expr(arena, elt, count);
        }
    }
}

// ---------------------------------------------------------------------------
// Cognitive complexity (matches github.com/uudashr/gocognit)
// ---------------------------------------------------------------------------

struct Cognit<'a> {
    src: &'a str,
    arena: &'a Arena,
    func_name: &'a str,
    recv_names: Option<FieldList>,
    is_method: bool,
    complexity: u32,
    nesting: u32,
    recursive: bool,
}

fn cognitive_func(src: &str, arena: &Arena, func: &FuncDecl, body: BlockStmt) -> u32 {
    let mut c = Cognit {
        src,
        arena,
        func_name: func.name.text(src),
        recv_names: func.recv,
        is_method: func.recv.is_some(),
        complexity: 0,
        nesting: 0,
        recursive: false,
    };

    c.block(body);

    if c.recursive {
        c.complexity += 1;
    }

    c.complexity
}

impl Cognit<'_> {
    fn inc(&mut self) {
        self.complexity += 1;
    }

    fn nest_inc(&mut self) {
        self.complexity += self.nesting + 1;
    }

    fn block(&mut self, block: BlockStmt) {
        for &stmt_id in self.arena.stmt_list(block.stmts) {
            self.stmt(stmt_id, false);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn stmt(&mut self, stmt_id: StmtId, is_else_if: bool) {
        match self.arena.stmt(stmt_id).kind {
            StmtKind::Empty => {}
            StmtKind::Decl(gd) => {
                for spec in self.arena.spec_list(gd.specs) {
                    if let super::ast::Spec::Value(v) = spec {
                        for &val in self.arena.expr_list(v.values) {
                            self.expr(val, false);
                        }
                    }
                }
            }
            StmtKind::Labeled { stmt, .. } => self.stmt(stmt, false),
            StmtKind::Expr(e) | StmtKind::Go(e) | StmtKind::Defer(e) => self.expr(e, false),
            StmtKind::Send { chan, value, .. } => {
                self.expr(chan, false);
                self.expr(value, false);
            }
            StmtKind::IncDec { x, .. } => self.expr(x, false),
            StmtKind::Assign { lhs, rhs, .. } => {
                for &e in self.arena.expr_list(lhs) {
                    self.expr(e, false);
                }
                for &e in self.arena.expr_list(rhs) {
                    self.expr(e, false);
                }
            }
            StmtKind::Return { results } => {
                for &e in self.arena.expr_list(results) {
                    self.expr(e, false);
                }
            }
            StmtKind::Branch { label, .. } => {
                if label.is_some() {
                    self.inc();
                }
            }
            StmtKind::Block(block) => self.block(block),
            StmtKind::If { init, cond, body, else_stmt } => {
                if is_else_if {
                    self.inc();
                } else {
                    self.nest_inc();
                }

                if let Some(i) = init {
                    self.stmt(i, false);
                }

                self.expr(cond, false);

                self.nesting += 1;
                self.block(body);
                self.nesting -= 1;

                if let Some(e) = else_stmt {
                    match self.arena.stmt(e).kind {
                        StmtKind::Block(else_blk) => {
                            self.inc();
                            self.nesting += 1;
                            self.block(else_blk);
                            self.nesting -= 1;
                        }
                        StmtKind::If { .. } => {
                            self.stmt(e, true);
                        }
                        _ => self.stmt(e, false),
                    }
                }
            }
            StmtKind::Switch { init, tag, cases, .. } => {
                self.nest_inc();

                if let Some(i) = init {
                    self.stmt(i, false);
                }
                if let Some(t) = tag {
                    self.expr(t, false);
                }

                self.nesting += 1;

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.expr(e, false);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.stmt(s, false);
                    }
                }

                self.nesting -= 1;
            }
            StmtKind::TypeSwitch { init, assign, cases, .. } => {
                self.nest_inc();

                if let Some(i) = init {
                    self.stmt(i, false);
                }

                self.stmt(assign, false);

                self.nesting += 1;

                for clause in self.arena.case_list(cases) {
                    for &s in self.arena.stmt_list(clause.body) {
                        self.stmt(s, false);
                    }
                }

                self.nesting -= 1;
            }
            StmtKind::Select { comms, .. } => {
                self.nest_inc();
                self.nesting += 1;

                for clause in self.arena.comm_list(comms) {
                    if let Some(comm) = clause.comm {
                        self.stmt(comm, false);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.stmt(s, false);
                    }
                }

                self.nesting -= 1;
            }
            StmtKind::For { init, cond, post, body } => {
                self.nest_inc();

                if let Some(i) = init {
                    self.stmt(i, false);
                }
                if let Some(c) = cond {
                    self.expr(c, false);
                }
                if let Some(p) = post {
                    self.stmt(p, false);
                }

                self.nesting += 1;
                self.block(body);
                self.nesting -= 1;
            }
            StmtKind::Range { key, value, x, body, .. } => {
                self.nest_inc();

                if let Some(k) = key {
                    self.expr(k, false);
                }
                if let Some(v) = value {
                    self.expr(v, false);
                }

                self.expr(x, false);

                self.nesting += 1;
                self.block(body);
                self.nesting -= 1;
            }
        }
    }

    fn expr(&mut self, expr_id: ExprId, in_logical_chain: bool) {
        match self.arena.expr(expr_id).kind {
            ExprKind::Ident(_)
            | ExprKind::BasicLit { .. }
            | ExprKind::FuncType(_)
            | ExprKind::StructType { .. }
            | ExprKind::InterfaceType { .. }
            | ExprKind::MapType { .. }
            | ExprKind::ChanType { .. } => {}
            ExprKind::FuncLit { body, .. } => {
                self.nesting += 1;
                self.block(body);
                self.nesting -= 1;
            }
            ExprKind::CompositeLit { ty, elts, .. } => {
                if let Some(t) = ty {
                    self.expr(t, false);
                }
                for &e in self.arena.expr_list(elts) {
                    self.expr(e, false);
                }
            }
            ExprKind::Paren { x } => self.expr(x, in_logical_chain),
            ExprKind::Selector { x, .. } | ExprKind::Star { x } | ExprKind::Unary { x, .. } | ExprKind::TypeAssert { x, .. } => {
                self.expr(x, false);
            }
            ExprKind::Index { x, index, .. } => {
                self.expr(x, false);
                self.expr(index, false);
            }
            ExprKind::IndexList { x, indices, .. } => {
                self.expr(x, false);
                for &i in self.arena.expr_list(indices) {
                    self.expr(i, false);
                }
            }
            ExprKind::Slice { x, low, high, max, .. } => {
                self.expr(x, false);
                if let Some(l) = low {
                    self.expr(l, false);
                }
                if let Some(h) = high {
                    self.expr(h, false);
                }
                if let Some(m) = max {
                    self.expr(m, false);
                }
            }
            ExprKind::Call { fun, args, .. } => {
                if !self.recursive && self.is_direct_recursive_call(fun) {
                    self.recursive = true;
                }

                self.expr(fun, false);

                for &a in self.arena.expr_list(args) {
                    self.expr(a, false);
                }
            }
            ExprKind::Binary { x, op, y, .. } => {
                if matches!(op, TokenKind::LAnd | TokenKind::LOr) && !in_logical_chain {
                    let mut last: Option<TokenKind> = None;

                    self.score_logical_chain(expr_id, &mut last);
                }

                // Still visit subexpressions with `in_logical_chain = true` for logical/paren descendants
                // (so nested binary ops don't double-count, while non-logical subexprs like calls/func-lits are still visited).
                let child_in_chain = matches!(op, TokenKind::LAnd | TokenKind::LOr) || in_logical_chain;

                self.expr(x, child_in_chain);
                self.expr(y, child_in_chain);
            }
            ExprKind::KeyValue { key, value, .. } => {
                self.expr(key, false);
                self.expr(value, false);
            }
            ExprKind::Ellipsis { elt } => {
                if let Some(e) = elt {
                    self.expr(e, false);
                }
            }
            ExprKind::ArrayType { len, elt } => {
                if let Some(l) = len {
                    self.expr(l, false);
                }

                self.expr(elt, false);
            }
        }
    }

    /// Mirrors `gocognit.collectBinaryOps` (in-order traversal through `ParenExpr` and `BinaryExpr`).
    fn score_logical_chain(&mut self, expr_id: ExprId, last: &mut Option<TokenKind>) {
        match self.arena.expr(expr_id).kind {
            ExprKind::Paren { x } => self.score_logical_chain(x, last),
            ExprKind::Binary { x, op, y, .. } => {
                self.score_logical_chain(x, last);

                if matches!(op, TokenKind::LAnd | TokenKind::LOr) && *last != Some(op) {
                    self.inc();
                    *last = Some(op);
                }

                self.score_logical_chain(y, last);
            }
            _ => {}
        }
    }

    fn is_direct_recursive_call(&self, mut fun: ExprId) -> bool {
        loop {
            match self.arena.expr(fun).kind {
                ExprKind::Paren { x } | ExprKind::Index { x, .. } | ExprKind::IndexList { x, .. } => fun = x,
                ExprKind::Ident(id) => return !self.is_method && id.text(self.src) == self.func_name,
                ExprKind::Selector { x, sel } => {
                    if !self.is_method || sel.text(self.src) != self.func_name {
                        return false;
                    }

                    let ExprKind::Ident(recv_id) = self.arena.expr(x).kind else {
                        return false;
                    };

                    return self.has_receiver_name(recv_id.text(self.src));
                }
                _ => return false,
            }
        }
    }

    fn has_receiver_name(&self, name: &str) -> bool {
        let Some(recv) = self.recv_names else {
            return false;
        };

        for field in self.arena.field_list(recv.fields) {
            for id in self.arena.ident_list(field.names) {
                if id.text(self.src) == name {
                    return true;
                }
            }
        }

        false
    }
}
