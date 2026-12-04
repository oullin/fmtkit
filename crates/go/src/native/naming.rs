//! Native Rust port of `go/helper/naming/{naming,words}.go`:
//! `naming/max-name-words` and `naming/no-package-stutter`.

use fmtkit_core::{Diagnostic, Severity};
use rustc_hash::FxHashSet;

use super::ast::{Arena, BlockStmt, DeclKind, ExprId, ExprKind, FieldList, File, FuncDecl, FuncType, GenDecl, GenKind, Ident, Spec, StmtId, StmtKind};
use super::lexer::TokenKind;

const MAX_WORDS_RULE: &str = "naming/max-name-words";
const STUTTER_RULE: &str = "naming/no-package-stutter";

#[derive(Clone, Copy)]
pub(crate) struct NamingOptions {
    pub max_words: usize,
    pub max_local_words: usize,
    pub package_stutter: bool,
}

impl NamingOptions {
    pub(crate) const fn enabled(self) -> bool {
        self.max_words > 0 || self.package_stutter
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NameKind {
    Package,
    Method,
    Field,
    InterfaceMethod,
    Local,
}

struct Name<'a> {
    ident: Ident,
    kind: NameKind,
    owner: &'a str,
    function: bool,
    predicate: bool,
    variable: bool,
}

pub(crate) fn check_file(rel: &str, src: &str, arena: &Arena, file: &File, options: NamingOptions) -> Vec<Diagnostic> {
    if !options.enabled() {
        return Vec::new();
    }

    let pkg = file.package_name.text(src);
    let pkg_norm: String = pkg.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    let stutters = options.package_stutter && !pkg_norm.is_empty() && pkg != "main" && !pkg.ends_with("_test");

    let mut c = Checker { rel, src, arena, pkg, pkg_norm, stutters, options, findings: Vec::new(), seen: FxHashSet::default() };

    for decl in &arena.decls[file.decls.as_range()] {
        c.seen.clear();

        match decl.kind {
            DeclKind::Func(func) => c.func_decl(&func),
            DeclKind::Gen(gd) => c.gen_decl(&gd, false),
        }
    }

    c.findings
}

struct Checker<'a> {
    rel: &'a str,
    src: &'a str,
    arena: &'a Arena,
    pkg: &'a str,
    pkg_norm: String,
    stutters: bool,
    options: NamingOptions,
    findings: Vec<Diagnostic>,
    seen: FxHashSet<&'a str>,
}

impl Checker<'_> {
    fn func_decl(&mut self, func: &FuncDecl) {
        let recv_fields = func.recv.map_or(&[][..], |r| self.arena.field_list(r.fields));
        let is_method = !recv_fields.is_empty();
        let predicate = self.returns_bool(&func.sig);
        let owner_owned: String;
        let owner: &str = if is_method {
            owner_owned = self.receiver_type(recv_fields[0].ty);

            for &id in self.arena.ident_list(recv_fields[0].names) {
                self.judge(Name { ident: id, kind: NameKind::Local, owner: "", function: false, predicate: false, variable: true });
            }

            &owner_owned
        } else {
            ""
        };

        if !dictated_func(func.name.text(self.src), is_method) {
            self.judge(Name {
                ident: func.name,
                kind: if is_method { NameKind::Method } else { NameKind::Package },
                owner,
                function: !is_method,
                predicate,
                variable: false,
            });
        }

        self.signature(&func.sig);

        if let Some(body) = func.body {
            self.walk_block(body, "");
        }
    }

    fn signature(&mut self, sig: &FuncType) {
        self.judge_field_list(sig.params);

        if let Some(results) = sig.results {
            self.judge_field_list(results);
        }
    }

    fn judge_field_list(&mut self, list: FieldList) {
        for field in self.arena.field_list(list.fields) {
            let pred = self.is_bool(field.ty);

            for &id in self.arena.ident_list(field.names) {
                self.judge(Name { ident: id, kind: NameKind::Local, owner: "", function: false, predicate: pred, variable: true });
            }
        }
    }

    fn gen_decl(&mut self, gd: &GenDecl, local: bool) {
        let scope = if local { NameKind::Local } else { NameKind::Package };

        for spec in self.arena.spec_list(gd.specs) {
            match spec {
                Spec::Value(v) => {
                    let names = self.arena.ident_list(v.names);
                    let values = self.arena.expr_list(v.values);
                    let variable = gd.kind == GenKind::Var;
                    let ty_bool = v.ty.is_some_and(|t| self.is_bool(t));

                    for (i, &ident) in names.iter().enumerate() {
                        let pred = ty_bool || values.get(i).is_some_and(|&val| self.bool_shaped(val));

                        self.judge(Name { ident, kind: scope, owner: "", function: false, predicate: pred, variable });
                    }

                    for &val in values {
                        self.walk_expr(val, "");
                    }
                }
                Spec::Type(t) => {
                    self.judge(Name { ident: t.name, kind: scope, owner: "", function: false, predicate: false, variable: false });
                    self.walk_expr(t.ty, t.name.text(self.src));
                }
                Spec::Import(_) => {}
            }
        }
    }

    fn walk_block(&mut self, block: BlockStmt, owner: &str) {
        for &stmt_id in self.arena.stmt_list(block.stmts) {
            self.walk_stmt(stmt_id, owner);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn walk_stmt(&mut self, stmt_id: StmtId, owner: &str) {
        match self.arena.stmt(stmt_id).kind {
            StmtKind::Empty | StmtKind::Branch { .. } => {}
            StmtKind::Decl(gd) => self.gen_decl(&gd, true),
            StmtKind::Labeled { stmt, .. } => self.walk_stmt(stmt, owner),
            StmtKind::Expr(e) | StmtKind::Go(e) | StmtKind::Defer(e) => self.walk_expr(e, owner),
            StmtKind::Send { chan, value, .. } => {
                self.walk_expr(chan, owner);
                self.walk_expr(value, owner);
            }
            StmtKind::IncDec { x, .. } => self.walk_expr(x, owner),
            StmtKind::Assign { lhs, tok, rhs, .. } => {
                let lhs_list = self.arena.expr_list(lhs);
                let rhs_list = self.arena.expr_list(rhs);

                if tok == TokenKind::Define {
                    for (i, &l) in lhs_list.iter().enumerate() {
                        if let ExprKind::Ident(ident) = self.arena.expr(l).kind {
                            let pred = lhs_list.len() == rhs_list.len() && self.bool_shaped(rhs_list[i]);

                            self.judge(Name { ident, kind: NameKind::Local, owner: "", function: false, predicate: pred, variable: true });
                        }
                    }
                }

                for &e in lhs_list {
                    self.walk_expr(e, owner);
                }
                for &e in rhs_list {
                    self.walk_expr(e, owner);
                }
            }
            StmtKind::Return { results } => {
                for &e in self.arena.expr_list(results) {
                    self.walk_expr(e, owner);
                }
            }
            StmtKind::Block(block) => self.walk_block(block, owner),
            StmtKind::If { init, cond, body, else_stmt } => {
                if let Some(i) = init {
                    self.walk_stmt(i, owner);
                }

                self.walk_expr(cond, owner);
                self.walk_block(body, owner);

                if let Some(e) = else_stmt {
                    self.walk_stmt(e, owner);
                }
            }
            StmtKind::Switch { init, tag, cases, .. } => {
                if let Some(i) = init {
                    self.walk_stmt(i, owner);
                }
                if let Some(t) = tag {
                    self.walk_expr(t, owner);
                }

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e, owner);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, owner);
                    }
                }
            }
            StmtKind::TypeSwitch { init, assign, cases, .. } => {
                if let Some(i) = init {
                    self.walk_stmt(i, owner);
                }

                self.walk_stmt(assign, owner);

                for clause in self.arena.case_list(cases) {
                    for &e in self.arena.expr_list(clause.list) {
                        self.walk_expr(e, owner);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, owner);
                    }
                }
            }
            StmtKind::Select { comms, .. } => {
                for clause in self.arena.comm_list(comms) {
                    if let Some(comm) = clause.comm {
                        self.walk_stmt(comm, owner);
                    }
                    for &s in self.arena.stmt_list(clause.body) {
                        self.walk_stmt(s, owner);
                    }
                }
            }
            StmtKind::For { init, cond, post, body } => {
                if let Some(i) = init {
                    self.walk_stmt(i, owner);
                }
                if let Some(c) = cond {
                    self.walk_expr(c, owner);
                }
                if let Some(p) = post {
                    self.walk_stmt(p, owner);
                }

                self.walk_block(body, owner);
            }
            StmtKind::Range { key, value, tok, x, body } => {
                if tok == Some(TokenKind::Define) {
                    for e in [key, value].into_iter().flatten() {
                        if let ExprKind::Ident(ident) = self.arena.expr(e).kind {
                            self.judge(Name { ident, kind: NameKind::Local, owner: "", function: false, predicate: false, variable: true });
                        }
                    }
                }

                if let Some(k) = key {
                    self.walk_expr(k, owner);
                }
                if let Some(v) = value {
                    self.walk_expr(v, owner);
                }

                self.walk_expr(x, owner);
                self.walk_block(body, owner);
            }
        }
    }

    fn walk_expr(&mut self, expr_id: ExprId, owner: &str) {
        match self.arena.expr(expr_id).kind {
            ExprKind::Ident(_) | ExprKind::BasicLit { .. } | ExprKind::FuncType(_) => {}
            ExprKind::FuncLit { sig, body } => {
                self.signature(&sig);
                self.walk_block(body, "");
            }
            ExprKind::StructType { fields, .. } => {
                for field in self.arena.field_list(fields.fields) {
                    let pred = self.is_bool(field.ty);

                    for &ident in self.arena.ident_list(field.names) {
                        self.judge(Name { ident, kind: NameKind::Field, owner, function: false, predicate: pred, variable: true });
                    }

                    self.walk_expr(field.ty, "");
                }
            }
            ExprKind::InterfaceType { methods, .. } => {
                for field in self.arena.field_list(methods.fields) {
                    let pred = matches!(self.arena.expr(field.ty).kind, ExprKind::FuncType(sig) if self.returns_bool(&sig));

                    for &ident in self.arena.ident_list(field.names) {
                        if !is_standard_method(ident.text(self.src)) {
                            self.judge(Name { ident, kind: NameKind::InterfaceMethod, owner, function: false, predicate: pred, variable: false });
                        }
                    }
                }
            }
            ExprKind::CompositeLit { ty, elts, .. } => {
                if let Some(t) = ty {
                    self.walk_expr(t, owner);
                }
                for &e in self.arena.expr_list(elts) {
                    self.walk_expr(e, owner);
                }
            }
            ExprKind::Paren { x } | ExprKind::Selector { x, .. } | ExprKind::Star { x } | ExprKind::Unary { x, .. } => {
                self.walk_expr(x, owner);
            }
            ExprKind::Index { x, index, .. } => {
                self.walk_expr(x, owner);
                self.walk_expr(index, owner);
            }
            ExprKind::IndexList { x, indices, .. } => {
                self.walk_expr(x, owner);
                for &i in self.arena.expr_list(indices) {
                    self.walk_expr(i, owner);
                }
            }
            ExprKind::Slice { x, low, high, max, .. } => {
                self.walk_expr(x, owner);
                if let Some(l) = low {
                    self.walk_expr(l, owner);
                }
                if let Some(h) = high {
                    self.walk_expr(h, owner);
                }
                if let Some(m) = max {
                    self.walk_expr(m, owner);
                }
            }
            ExprKind::TypeAssert { x, ty } => {
                self.walk_expr(x, owner);
                if let Some(t) = ty {
                    self.walk_expr(t, owner);
                }
            }
            ExprKind::Call { fun, args, .. } => {
                self.walk_expr(fun, owner);
                for &a in self.arena.expr_list(args) {
                    self.walk_expr(a, owner);
                }
            }
            ExprKind::Binary { x, y, .. } | ExprKind::KeyValue { key: x, value: y, .. } | ExprKind::MapType { key: x, value: y } => {
                self.walk_expr(x, owner);
                self.walk_expr(y, owner);
            }
            ExprKind::Ellipsis { elt } => {
                if let Some(e) = elt {
                    self.walk_expr(e, owner);
                }
            }
            ExprKind::ArrayType { len, elt } => {
                if let Some(l) = len {
                    self.walk_expr(l, owner);
                }

                self.walk_expr(elt, owner);
            }
            ExprKind::ChanType { value, .. } => self.walk_expr(value, owner),
        }
    }

    #[allow(clippy::needless_pass_by_value)]
    fn judge(&mut self, n: Name<'_>) {
        let text = n.ident.text(self.src);

        if text.is_empty() || text == "_" {
            return;
        }

        if n.kind == NameKind::Local && !self.seen.insert(text) {
            return;
        }

        if self.options.max_words > 0
            && let Some(message) = self.max_words(&n, text)
        {
            let (line, column) = self.arena.lines.line_col(n.ident.span.start);

            self.findings.push(Diagnostic { rule: MAX_WORDS_RULE.to_owned(), file: self.rel.to_owned(), line, column, message, severity: Severity::Error });
        }

        if self.stutters
            && n.kind == NameKind::Package
            && let Some(message) = self.stutter(text)
        {
            let (line, column) = self.arena.lines.line_col(n.ident.span.start);

            self.findings.push(Diagnostic { rule: STUTTER_RULE.to_owned(), file: self.rel.to_owned(), line, column, message, severity: Severity::Error });
        }
    }

    fn max_words(&self, n: &Name<'_>, ident: &str) -> Option<String> {
        let limit = if n.kind == NameKind::Local && self.options.max_local_words > 0 { self.options.max_local_words } else { self.options.max_words };

        if ascii_max_words_at_most(ident, limit) {
            return None;
        }

        let words = split_words(ident);
        let (counted, idiom) = discount(n, &words);

        if counted <= limit {
            return None;
        }

        let mut head = format!("{ident:?} has {counted} words, more than {limit}");

        if let Some(word) = idiom {
            use std::fmt::Write as _;

            let _ = write!(head, " (not counting {word:?})");
        }

        let tail = match n.kind {
            NameKind::Method => format!(
                "; let the receiver type carry the context: callers read ({owner}).{ident}, so drop what {owner} already says, or give the extra words a type of their own, as (*Archive).Limit instead of MaxArchiveBytes",
                owner = n.owner
            ),
            NameKind::Field if n.owner.is_empty() => {
                "; let the struct carry the context: drop what its type already says, or group related fields under a field of their own type".to_owned()
            }
            NameKind::Field => {
                format!("; let the struct carry the context: drop what {} already says, or group related fields under a field of their own type", n.owner)
            }
            NameKind::InterfaceMethod => format!("; let the interface carry the context: drop what {} already says", n.owner),
            NameKind::Local => {
                " for a local or parameter; it lives in a short scope, where the function, its receiver and its package already say the rest".to_owned()
            }
            NameKind::Package => format!(
                "; let the package name carry the context: drop what package {} already says, or move the name to a package or type named for it, as archive.Pack instead of release.PackDirectory",
                self.pkg
            ),
        };

        head.push_str(&tail);

        Some(head)
    }

    fn stutter(&self, ident: &str) -> Option<String> {
        let first = ident.chars().next()?;

        if !first.is_uppercase() {
            return None;
        }

        let pkg = &self.pkg_norm;

        if ident.len() <= pkg.len() || !ascii_starts_with_fold_byte(ident, pkg.as_bytes()[0]) {
            return None;
        }

        let words = split_words(ident);

        if words.len() < 2 {
            return None;
        }

        let mut joined = String::new();
        let mut end = 0usize;

        for word in &words[..words.len() - 1] {
            if let Some(off) = ident[end..].find(word.as_str()) {
                end += off + word.len();
            }

            for ch in word.chars() {
                for low in ch.to_lowercase() {
                    joined.push(low);
                }
            }

            if joined.len() > pkg.len() {
                break;
            }

            if joined == *pkg {
                let rest = ident[end..].trim_start_matches(|c: char| !c.is_alphanumeric());

                return Some(format!(
                    "{ident:?} starts with its package name: callers read {pkg_raw}.{ident}; name it {rest}, read as {pkg_raw}.{rest}",
                    pkg_raw = self.pkg
                ));
            }
        }

        None
    }

    fn receiver_type(&self, expr_id: ExprId) -> String {
        match self.arena.expr(expr_id).kind {
            ExprKind::Star { x } => format!("*{}", self.receiver_type(x)),
            ExprKind::Paren { x } | ExprKind::Index { x, .. } | ExprKind::IndexList { x, .. } => self.receiver_type(x),
            ExprKind::Ident(id) => id.text(self.src).to_owned(),
            _ => "T".to_owned(),
        }
    }

    fn returns_bool(&self, sig: &FuncType) -> bool {
        let Some(results) = sig.results else {
            return false;
        };
        let list = self.arena.field_list(results.fields);

        list.len() == 1 && list[0].names.len <= 1 && self.is_bool(list[0].ty)
    }

    fn is_bool(&self, expr_id: ExprId) -> bool {
        matches!(self.arena.expr(expr_id).kind, ExprKind::Ident(id) if id.text(self.src) == "bool")
    }

    fn bool_shaped(&self, expr_id: ExprId) -> bool {
        match self.arena.expr(expr_id).kind {
            ExprKind::Paren { x } => self.bool_shaped(x),
            ExprKind::Unary { op: TokenKind::Not, .. } => true,
            ExprKind::Binary { op, .. } => matches!(
                op,
                TokenKind::Eql | TokenKind::Neq | TokenKind::Lss | TokenKind::Gtr | TokenKind::Leq | TokenKind::Geq | TokenKind::LAnd | TokenKind::LOr
            ),
            ExprKind::Ident(id) => matches!(id.text(self.src), "true" | "false"),
            _ => false,
        }
    }
}

fn discount<'a>(n: &Name<'_>, words: &'a [String]) -> (usize, Option<&'a str>) {
    if words.len() < 2 {
        return (words.len(), None);
    }

    let first = &words[0];
    let last = &words[words.len() - 1];

    if n.function && (first.eq_ignore_ascii_case("new") || first.eq_ignore_ascii_case("must")) {
        return (words.len() - 1, Some(first));
    }
    if n.predicate && (first.eq_ignore_ascii_case("is") || first.eq_ignore_ascii_case("has")) {
        return (words.len() - 1, Some(first));
    }
    if n.kind == NameKind::Package && n.variable && first.eq_ignore_ascii_case("err") {
        return (words.len() - 1, Some(first));
    }
    if n.kind == NameKind::Local && n.variable && last.eq_ignore_ascii_case("err") {
        return (words.len() - 1, Some(last));
    }

    (words.len(), None)
}

fn dictated_func(name: &str, is_method: bool) -> bool {
    if !is_method && matches!(name, "init" | "main") {
        return true;
    }

    if is_method && is_standard_method(name) {
        return true;
    }

    for prefix in ["Test", "Benchmark", "Fuzz", "Example"] {
        if let Some(rest) = name.strip_prefix(prefix)
            && rest.chars().next().is_none_or(|c| !c.is_lowercase())
        {
            return true;
        }
    }

    false
}

fn is_standard_method(name: &str) -> bool {
    matches!(
        name,
        "GoString"
            | "ReadAt"
            | "WriteAt"
            | "ReadFrom"
            | "WriteTo"
            | "ReadByte"
            | "UnreadByte"
            | "WriteByte"
            | "ReadRune"
            | "UnreadRune"
            | "WriteString"
            | "MarshalText"
            | "UnmarshalText"
            | "AppendText"
            | "MarshalBinary"
            | "UnmarshalBinary"
            | "AppendBinary"
            | "MarshalJSON"
            | "UnmarshalJSON"
            | "MarshalXML"
            | "UnmarshalXML"
            | "MarshalXMLAttr"
            | "UnmarshalXMLAttr"
            | "GobEncode"
            | "GobDecode"
            | "ServeHTTP"
            | "RoundTrip"
            | "LogValue"
            | "WithAttrs"
            | "WithGroup"
    )
}

fn is_initialism(s: &str) -> bool {
    matches!(
        s,
        "ACL"
            | "API"
            | "ASCII"
            | "CPU"
            | "CSS"
            | "CSV"
            | "DNS"
            | "EOF"
            | "GUID"
            | "HTML"
            | "HTTP"
            | "HTTPS"
            | "ID"
            | "IP"
            | "JSON"
            | "JWT"
            | "LHS"
            | "QPS"
            | "RAM"
            | "RHS"
            | "RPC"
            | "SLA"
            | "SMTP"
            | "SQL"
            | "SSH"
            | "TCP"
            | "TLS"
            | "TTL"
            | "UDP"
            | "UI"
            | "UID"
            | "URI"
            | "URL"
            | "UTF8"
            | "UUID"
            | "VM"
            | "XML"
            | "XMPP"
            | "XSRF"
            | "XSS"
    )
}

fn split_words(name: &str) -> Vec<String> {
    let runes: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut start: Option<usize> = None;

    for i in 0..runes.len() {
        let r = runes[i];

        if !r.is_alphabetic() && !r.is_numeric() {
            if let Some(s) = start.take() {
                words.push(runes[s..i].iter().collect());
            }

            continue;
        }

        let Some(s) = start else {
            start = Some(i);

            continue;
        };

        let prev = runes[i - 1];
        let lower_to_upper = (prev.is_lowercase() || prev.is_numeric()) && r.is_uppercase();
        let acronym_end = prev.is_uppercase() && r.is_uppercase() && i + 1 < runes.len() && runes[i + 1].is_lowercase() && !is_plural_initialism(&runes, s, i);

        if lower_to_upper || acronym_end {
            words.push(runes[s..i].iter().collect());
            start = Some(i);
        }
    }

    if let Some(s) = start {
        words.push(runes[s..].iter().collect());
    }

    words
}

fn is_plural_initialism(runes: &[char], start: usize, at: usize) -> bool {
    if runes[at + 1] != 's' {
        return false;
    }

    let word: String = runes[start..=at].iter().collect();

    if !is_initialism(&word) {
        return false;
    }

    at + 2 == runes.len() || !runes[at + 2].is_lowercase()
}

fn ascii_max_words_at_most(s: &str, limit: usize) -> bool {
    let bytes = s.as_bytes();

    if bytes.is_empty() {
        return true;
    }

    let mut words = 0usize;
    let mut in_word = false;

    for i in 0..bytes.len() {
        let b = bytes[i];

        if b >= 0x80 {
            return false;
        }

        let kind = ascii_char_kind(b);

        if kind == 0 {
            in_word = false;

            continue;
        }

        if in_word {
            let prev = ascii_char_kind(bytes[i - 1]);
            let lower_to_upper = (prev == 1 || prev == 3) && kind == 2;
            let acronym_end = prev == 2 && kind == 2 && i + 1 < bytes.len() && ascii_char_kind(bytes[i + 1]) == 1;

            if lower_to_upper || acronym_end {
                words += 1;
            }
        } else {
            words += 1;
            in_word = true;
        }

        if words > limit {
            return false;
        }
    }

    true
}

const fn ascii_char_kind(b: u8) -> u8 {
    if b.is_ascii_lowercase() {
        1
    } else if b.is_ascii_uppercase() {
        2
    } else if b.is_ascii_digit() {
        3
    } else {
        0
    }
}

fn ascii_starts_with_fold_byte(ident: &str, lower: u8) -> bool {
    for &b in ident.as_bytes() {
        if b >= 0x80 {
            return true;
        }

        if b.is_ascii_alphanumeric() {
            return b.to_ascii_lowercase() == lower;
        }
    }

    false
}
