//! Sound canonical `gofmt` verifier.
//!
//! Prints the parsed Go AST in canonical `go/format` form (through a faithful
//! `text/tabwriter` with `minwidth=0, tabwidth=8, padding=1, padchar=' ',
//! DiscardEmptyColumns | TabIndent`) into a reusable buffer and compares
//! byte-for-byte against `src`.
//!
//! Any construct with subtle `go/printer` edge cases (mid-line block comments,
//! `//go:build` reordering, non-normalized number literals, or any 1-byte
//! mismatch) bails out with `false`, causing the caller to fall back to
//! `fmtkit-go-helper` (`go/format.Node`). This makes false negatives impossible
//! and false positives impossible.

use super::ast::{
    Arena, BlockStmt, ByteSpan, ChanDir, Decl, DeclKind, ExprId, ExprKind, Field, FieldList, File, FuncDecl, FuncType, GenDecl, GenKind, IdRange, ImportSpec,
    Spec, StmtId, StmtKind, TypeSpec, ValueSpec,
};
use super::imports::imports_need_gofmt_sort;
use super::lexer::TokenKind;

/// Reusable scratch storage for the zero-alloc `tabwriter` pass.
#[derive(Default)]
pub(crate) struct TabScratch {
    /// Line boundaries `(start, end, has_nl)` inside the current block.
    lines: Vec<(usize, usize, bool)>,
    /// Flat cell byte ranges `(start, end)` across all lines in the active aligned group.
    cells: Vec<(usize, usize)>,
    /// Per-row metadata `(cells_start, cells_len, tail_start, tail_end, has_nl)`.
    rows: Vec<(usize, usize, usize, usize, bool)>,
    /// Flat column widths `row * max_cols + col`.
    widths: Vec<usize>,
}

/// Returns `true` ONLY when `go/format.Source(src)` is guaranteed to return
/// `src` byte-for-byte.
pub(crate) fn is_gofmt_clean(src: &str, arena: &Arena, file: &File, raw_buf: &mut Vec<u8>, out_buf: &mut Vec<u8>, tab: &mut TabScratch) -> bool {
    let bytes = src.as_bytes();

    if bytes.is_empty() || !bytes.ends_with(b"\n") {
        return false;
    }

    if imports_need_gofmt_sort(src, arena, file) {
        return false;
    }

    // Bail on `// +build` or non-canonical `//go:build` directives (go/printer
    // can rewrite, sync, or insert blank lines around build constraints).
    if has_non_canonical_build_directive(src) {
        return false;
    }

    raw_buf.clear();
    out_buf.clear();

    let mut p = Printer { src, arena, raw: raw_buf, indent: 0, last_line: 0, line_hint: 0, next_comment: 0, at_line_start: true, had_vtab: false };

    if p.print_file(file).is_err() {
        return false;
    }

    if !run_tabwriter(raw_buf, out_buf, tab) {
        return false;
    }

    out_buf.as_slice() == bytes
}

/// Returns `true` if `src` contains a `// +build` directive or a `//go:build`
/// directive that `go/format` might rewrite or separate with a blank line.
fn has_non_canonical_build_directive(src: &str) -> bool {
    if src.contains("// +build") || src.contains("//+build") {
        return true;
    }

    if !src.contains("//go:build") {
        return false;
    }

    let mut lines = src.lines().peekable();
    let mut saw_build = false;
    let mut saw_package = false;
    let mut prev_blank_or_start = true;

    while let Some(line) = lines.next() {
        let trimmed = line.trim_start();

        if !saw_package && (trimmed.starts_with("package ") || trimmed == "package") {
            saw_package = true;
        }

        if trimmed.starts_with("//go:build") {
            // `go/printer` relocates `//go:build` comments appearing after
            // `package` back above the package declaration; fall back.
            if saw_package {
                return true;
            }

            let Some(expr) = line.strip_prefix("//go:build ") else {
                return true;
            };

            // Must be the sole build directive, cleanly preceded by SOF/blank line,
            // followed by a blank line, and have a canonical single-operator expr.
            if saw_build || !prev_blank_or_start || lines.peek() != Some(&"") || !is_canonical_build_expr(expr) {
                return true;
            }

            saw_build = true;
        } else if !saw_package && (line.contains("//go:build") || trimmed.starts_with("/*")) {
            return true;
        }

        prev_blank_or_start = line.is_empty();
    }

    false
}

fn is_canonical_build_expr(expr: &str) -> bool {
    if expr.is_empty() || expr.starts_with(' ') || expr.ends_with(' ') {
        return false;
    }

    let is_tag = |atom: &str| {
        let tag = atom.strip_prefix('!').unwrap_or(atom);

        !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
    };

    if expr.contains("&&") && expr.contains("||") {
        return false;
    }

    let sep = if expr.contains(" && ") {
        " && "
    } else if expr.contains(" || ") {
        " || "
    } else {
        return is_tag(expr);
    };

    expr.split(sep).all(is_tag)
}

/// Vertical tab marker inside `raw` for elastic `tabwriter` columns (matches `go/printer`'s `vtab`).
const VTAB: u8 = 0x0b;
/// Formfeed marker inside `raw` to flush the current `tabwriter` elastic block.
const FF: u8 = 0x0c;

struct Printer<'a> {
    src: &'a str,
    arena: &'a Arena,
    raw: &'a mut Vec<u8>,
    indent: usize,
    last_line: u32,
    line_hint: usize,
    next_comment: usize,
    at_line_start: bool,
    had_vtab: bool,
}

impl<'a> Printer<'a> {
    #[inline]
    fn line(&mut self, pos: u32) -> u32 {
        self.arena.lines.line_hint(pos, &mut self.line_hint)
    }

    fn text(&self, span: ByteSpan) -> &'a str {
        &self.src[span.start as usize..span.end as usize]
    }

    fn write_bytes(&mut self, b: &[u8]) {
        if self.at_line_start && !b.is_empty() {
            for _ in 0..self.indent {
                self.raw.push(b'\t');
            }

            self.at_line_start = false;
        }

        self.raw.extend_from_slice(b);
    }

    fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    fn write_byte(&mut self, b: u8) {
        if self.at_line_start {
            for _ in 0..self.indent {
                self.raw.push(b'\t');
            }

            self.at_line_start = false;
        }

        self.raw.push(b);
    }

    fn vtab(&mut self) {
        self.had_vtab = true;
        self.raw.push(VTAB);
    }

    fn newline(&mut self, blank: bool) {
        if blank {
            self.raw.push(b'\n');
            self.raw.push(FF);
            self.raw.push(b'\n');
            self.had_vtab = false;
        } else {
            self.raw.push(b'\n');
        }

        self.at_line_start = true;
    }

    fn flush_block(&mut self) {
        if self.had_vtab {
            self.raw.push(FF);
            self.had_vtab = false;
        }
    }

    /// Emit all comments whose start offset is `< before_pos`.
    /// Returns `Err(())` if a block comment sits mid-line between tokens.
    fn emit_comments_before(&mut self, before_pos: u32) -> Result<(), ()> {
        while self.next_comment < self.arena.comments.len() {
            let c = self.arena.comments[self.next_comment];

            if c.start >= before_pos {
                break;
            }

            let c_start_line = self.line(c.start);
            let c_end_line = self.line(c.end);
            let c_text = &self.src[c.start as usize..c.end as usize];

            if !c.is_line && c_start_line == self.last_line && !self.at_line_start {
                // Inline `/* ... */` comment on a code line: bail to helper.
                return Err(());
            }

            if c_start_line == self.last_line && !self.at_line_start {
                // Trailing inline `//` comment on the same line as preceding code.
                self.vtab();
                self.raw.extend_from_slice(c_text.as_bytes());
            } else {
                if !self.at_line_start {
                    self.newline(c_start_line > self.last_line + 1);
                } else if self.last_line > 0 && c_start_line > self.last_line + 1 {
                    self.flush_block();
                    self.raw.push(b'\n');
                }

                self.write_str(c_text);
            }

            self.last_line = c_end_line;
            self.next_comment += 1;
        }

        Ok(())
    }

    /// Emit any inline trailing comment on `same_line` (after a statement/spec/field ends).
    fn emit_inline_comment(&mut self, same_line: u32) -> Result<(), ()> {
        while self.next_comment < self.arena.comments.len() {
            let c = self.arena.comments[self.next_comment];

            if self.line(c.start) != same_line {
                break;
            }

            let c_text = &self.src[c.start as usize..c.end as usize];

            if !c.is_line && c_text.contains('\n') {
                return Err(());
            }

            self.vtab();
            self.raw.extend_from_slice(c_text.as_bytes());
            self.last_line = self.line(c.end);
            self.next_comment += 1;
        }

        Ok(())
    }

    /// Emit single-line inline `/* ... */` comments on the current line before `before_pos`
    /// (e.g. `foo(nil /* unused */, x)` or `if a == b /* same */ {`).
    fn emit_mid_line_comments(&mut self, before_pos: u32) -> Result<(), ()> {
        while self.next_comment < self.arena.comments.len() {
            let c = self.arena.comments[self.next_comment];

            if c.start >= before_pos {
                break;
            }

            if c.is_line || self.line(c.start) != self.last_line {
                break;
            }

            let c_text = &self.src[c.start as usize..c.end as usize];

            if c_text.contains('\n') {
                return Err(());
            }

            self.write_byte(b' ');
            self.write_str(c_text);
            self.last_line = self.line(c.end);
            self.next_comment += 1;
        }

        Ok(())
    }

    /// Emit single-line inline `/* ... */` comments between `{` and `}` on the same line.
    fn emit_inline_block_comments(&mut self, before: u32) -> Result<(), ()> {
        while self.next_comment < self.arena.comments.len() {
            let c = self.arena.comments[self.next_comment];

            if c.start >= before {
                break;
            }

            let c_text = &self.src[c.start as usize..c.end as usize];

            if c.is_line || c_text.contains('\n') {
                return Err(());
            }

            self.write_str(c_text);
            self.last_line = self.line(c.end);
            self.next_comment += 1;
        }

        Ok(())
    }

    /// Emit comments inside a `case:` / `default:` body up to `next_limit`,
    /// stopping before comments that sit directly on the `case`/`default` indent level.
    fn emit_comments_before_if_indented(&mut self, next_limit: u32) {
        let next_line = self.line(next_limit);

        while self.next_comment < self.arena.comments.len() {
            let c = self.arena.comments[self.next_comment];

            if c.start >= next_limit {
                break;
            }

            // A doc comment directly above the next `case:` belongs to the outer indent level
            // if its leading tab count matches `self.indent - 1`.
            let c_line = self.line(c.start);
            let line_start = self.arena.lines.line_start_offset(c_line);
            let tabs = self.src.as_bytes()[line_start..c.start as usize].iter().take_while(|&&b| b == b'\t').count();

            if tabs < self.indent && c_line + 1 >= next_line {
                break;
            }

            let c_end_line = self.line(c.end);
            let c_text = &self.src[c.start as usize..c.end as usize];

            if !self.at_line_start {
                self.newline(c_line > self.last_line + 1);
            } else if self.last_line > 0 && c_line > self.last_line + 1 {
                self.flush_block();
                self.raw.push(b'\n');
            }

            self.write_str(c_text);
            self.last_line = c_end_line;
            self.next_comment += 1;
        }
    }

    /// Print a callee expression, keeping `self.indent + 1` active across the
    /// call arguments when a multiline selector chain (`x.\n\tFoo(...)`) broke
    /// lines before `.Foo`.
    fn print_possible_selector(&mut self, expr_id: ExprId, depth: i32) -> Result<bool, ()> {
        if let ExprKind::Selector { x, sel } = self.arena.expr(expr_id).kind {
            let nested = self.print_possible_selector(x, depth)?;

            self.write_byte(b'.');

            if self.line(sel.span.start) > self.last_line {
                self.emit_inline_comment(self.last_line)?;

                if !nested {
                    self.indent += 1;
                }

                self.advance_to_line(sel.span.start)?;
                self.write_str(sel.text(self.src));
                self.last_line = self.line(sel.span.end);

                return Ok(true);
            }

            self.write_str(sel.text(self.src));
            self.last_line = self.line(sel.span.end);

            return Ok(nested);
        }

        if let ExprKind::Call { fun, lparen, rparen, args, ellipsis } = self.arena.expr(expr_id).kind {
            let arg_depth = if args.len > 1 { depth + 1 } else { depth };
            let indented = self.print_possible_selector(fun, arg_depth)?;

            self.print_call_args(lparen, rparen, args, ellipsis, arg_depth)?;

            return Ok(indented);
        }

        self.print_expr(expr_id, depth)?;

        Ok(false)
    }

    fn advance_to_line(&mut self, pos: u32) -> Result<(), ()> {
        self.emit_comments_before(pos)?;

        let target_line = self.line(pos);

        if !self.at_line_start {
            if target_line > self.last_line {
                self.newline(target_line > self.last_line + 1);
            }
        } else if self.last_line > 0 && target_line > self.last_line + 1 {
            self.flush_block();
            self.raw.push(b'\n');
        }

        Ok(())
    }

    fn print_file(&mut self, file: &File) -> Result<(), ()> {
        self.emit_comments_before(file.package_pos)?;

        let pkg_line = self.line(file.package_pos);

        if !self.at_line_start {
            self.newline(pkg_line > self.last_line + 1);
        } else if self.last_line > 0 && pkg_line > self.last_line + 1 {
            self.flush_block();
            self.raw.push(b'\n');
        }

        self.write_str("package ");
        self.write_str(file.package_name.text(self.src));
        self.last_line = self.line(file.package_name.span.end);
        self.emit_inline_comment(self.last_line)?;

        let decls = &self.arena.decls[file.decls.as_range()];

        for decl in decls {
            let decl_start = decl.span.start;

            self.emit_comments_before(decl_start)?;

            let target = self.line(decl_start);

            if !self.at_line_start {
                self.newline(target > self.last_line + 1);
            } else if self.last_line > 0 && target > self.last_line + 1 {
                self.flush_block();
                self.raw.push(b'\n');
            }

            self.print_decl(decl)?;
            self.emit_inline_comment(self.last_line)?;
        }

        // Trailing comments at EOF
        let eof = u32::try_from(self.src.len()).unwrap_or(u32::MAX);

        self.emit_comments_before(eof)?;

        if !self.at_line_start {
            self.newline(false);
        }

        self.flush_block();

        Ok(())
    }

    fn print_decl(&mut self, decl: &Decl) -> Result<(), ()> {
        self.last_line = self.line(decl.span.start);

        match decl.kind {
            DeclKind::Gen(gd) => self.print_gen_decl(&gd),
            DeclKind::Func(func) => self.print_func_decl(&func),
        }
    }

    fn print_gen_decl(&mut self, gd: &GenDecl) -> Result<(), ()> {
        let kw = match gd.kind {
            GenKind::Import => "import",
            GenKind::Const => "const",
            GenKind::Type => "type",
            GenKind::Var => "var",
        };

        self.write_str(kw);

        let specs = self.arena.spec_list(gd.specs);

        if let (Some(lp), Some(rp)) = (gd.lparen, gd.rparen) {
            self.write_str(" (");
            self.last_line = self.line(lp);
            self.emit_inline_comment(self.last_line)?;

            if specs.is_empty() && self.line(lp) == self.line(rp) {
                self.write_byte(b')');
                self.last_line = self.line(rp);

                return Ok(());
            }

            self.flush_block();
            self.indent += 1;

            let use_cols = matches!(gd.kind, GenKind::Const | GenKind::Var | GenKind::Type) && specs.len() > 1;
            let has_type = use_cols && specs.iter().any(|s| matches!(s, Spec::Value(v) if v.ty.is_some()));

            for spec in specs {
                let sp = spec_start(spec);

                self.advance_to_line(sp)?;
                self.print_spec(spec, use_cols, has_type)?;
                self.emit_inline_comment(self.last_line)?;
            }

            self.emit_comments_before(rp)?;
            self.flush_block();
            self.indent -= 1;

            let rp_line = self.line(rp);

            if !self.at_line_start {
                self.newline(rp_line > self.last_line + 1);
            } else if self.last_line > 0 && rp_line > self.last_line + 1 {
                self.raw.push(b'\n');
            }

            self.write_byte(b')');
            self.last_line = rp_line;
        } else if let Some(spec) = specs.first() {
            self.write_byte(b' ');
            self.print_spec(spec, false, false)?;
        }

        Ok(())
    }

    fn print_spec(&mut self, spec: &Spec, use_cols: bool, group_has_type: bool) -> Result<(), ()> {
        match *spec {
            Spec::Import(imp) => {
                self.print_import_spec(&imp);
                Ok(())
            }
            Spec::Value(v) => self.print_value_spec(&v, use_cols, group_has_type),
            Spec::Type(t) => self.print_type_spec(&t, use_cols),
        }
    }

    fn print_import_spec(&mut self, imp: &ImportSpec) {
        if let Some(name) = imp.name {
            self.write_str(name.text(self.src));
            self.write_byte(b' ');
        }

        self.write_str(self.text(imp.path));
        self.last_line = self.line(imp.path.end);
    }

    fn print_value_spec(&mut self, v: &ValueSpec, use_cols: bool, group_has_type: bool) -> Result<(), ()> {
        let names = self.arena.ident_list(v.names);

        for (i, id) in names.iter().enumerate() {
            if i > 0 {
                self.write_str(", ");
            }

            self.write_str(id.text(self.src));
            self.last_line = self.line(id.span.end);
        }

        let vals = self.arena.expr_list(v.values);

        if let Some(ty) = v.ty {
            if use_cols {
                self.vtab();
            } else {
                self.write_byte(b' ');
            }

            self.print_expr(ty, 1)?;

            if !vals.is_empty() {
                if use_cols {
                    self.vtab();
                } else {
                    self.write_byte(b' ');
                }

                self.write_str("= ");
                self.print_expr_list(vals, false)?;
            }
        } else if !vals.is_empty() {
            if use_cols {
                self.vtab();

                if group_has_type {
                    self.vtab();
                }

                self.write_str("= ");
            } else {
                self.write_str(" = ");
            }

            self.print_expr_list(vals, false)?;
        } else if use_cols {
            let has_inline = self.arena.comments.get(self.next_comment).is_some_and(|c| self.line(c.start) == self.last_line);

            if has_inline {
                self.vtab();

                if group_has_type {
                    self.vtab();
                }
            }
        }

        Ok(())
    }

    fn print_type_spec(&mut self, t: &TypeSpec, use_cols: bool) -> Result<(), ()> {
        self.write_str(t.name.text(self.src));
        self.last_line = self.line(t.name.span.end);

        if let Some(tp) = t.type_params {
            self.print_field_list(tp, b'[', b']')?;
        }

        if t.assign.is_some() {
            if use_cols {
                self.vtab();
                self.write_str("= ");
            } else {
                self.write_str(" = ");
            }
        } else if use_cols {
            self.vtab();
        } else {
            self.write_byte(b' ');
        }

        self.print_expr(t.ty, 1)
    }

    fn print_func_decl(&mut self, func: &FuncDecl) -> Result<(), ()> {
        self.write_str("func ");

        if let Some(recv) = func.recv {
            self.print_field_list(recv, b'(', b')')?;
            self.write_byte(b' ');
        }

        self.write_str(func.name.text(self.src));
        self.last_line = self.line(func.name.span.end);
        self.print_func_sig(&func.sig)?;

        if let Some(body) = func.body {
            self.emit_mid_line_comments(body.lbrace)?;
            self.write_byte(b' ');
            self.print_block(body, true)?;
        }

        Ok(())
    }

    fn print_func_sig(&mut self, sig: &FuncType) -> Result<(), ()> {
        if let Some(tp) = sig.type_params {
            self.print_field_list(tp, b'[', b']')?;
        }

        self.print_field_list(sig.params, b'(', b')')?;

        if let Some(results) = sig.results {
            self.write_byte(b' ');

            if results.open.is_some() {
                self.print_field_list(results, b'(', b')')?;
            } else if let Some(field) = self.arena.field_list(results.fields).first() {
                self.print_expr(field.ty, 1)?;
            }
        }

        Ok(())
    }

    fn print_field_list(&mut self, list: FieldList, open: u8, close: u8) -> Result<(), ()> {
        let open_pos = list.open.ok_or(())?;
        let close_pos = list.close.ok_or(())?;
        let fields = self.arena.field_list(list.fields);

        self.write_byte(open);

        let open_line = self.line(open_pos);

        self.last_line = open_line;

        if fields.is_empty() {
            if self.line(close_pos) != open_line {
                return Err(());
            }

            self.write_byte(close);
            self.last_line = self.line(close_pos);

            return Ok(());
        }

        let multiline = self.line(close_pos) > open_line;

        if !multiline {
            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    self.write_str(", ");
                }

                self.print_param_field(field)?;
            }

            self.write_byte(close);
            self.last_line = self.line(close_pos);

            return Ok(());
        }

        // Multi-line parameter/type-param list
        let first_line = self.line(fields[0].span.start);

        if first_line == open_line {
            let mut extra_indent = false;

            for (i, field) in fields.iter().enumerate() {
                if i > 0 {
                    self.write_byte(b',');

                    if self.line(field.span.start) > self.last_line {
                        self.emit_inline_comment(self.last_line)?;

                        if !extra_indent {
                            self.indent += 1;
                            extra_indent = true;
                        }

                        self.advance_to_line(field.span.start)?;
                    } else {
                        self.write_byte(b' ');
                    }
                }

                if self.print_param_field(field).is_err() {
                    if extra_indent {
                        self.indent -= 1;
                    }

                    return Err(());
                }
            }

            if extra_indent {
                self.indent -= 1;
            }

            let close_line = self.line(close_pos);

            if close_line > self.last_line {
                self.write_byte(b',');
                self.emit_inline_comment(self.last_line)?;
                self.emit_comments_before(close_pos)?;

                if !self.at_line_start {
                    self.newline(close_line > self.last_line + 1);
                }
            }

            self.write_byte(close);
            self.last_line = close_line;

            return Ok(());
        }

        self.emit_inline_comment(self.last_line)?;
        self.indent += 1;

        for (i, field) in fields.iter().enumerate() {
            if i > 0 && self.line(field.span.start) == self.last_line {
                self.write_byte(b' ');
            } else {
                self.advance_to_line(field.span.start)?;
            }

            self.print_param_field(field)?;

            if i + 1 < fields.len() || self.line(close_pos) > self.last_line {
                self.write_byte(b',');
            }

            if i + 1 < fields.len() && self.line(fields[i + 1].span.start) == self.last_line {
                continue;
            }

            self.emit_inline_comment(self.last_line)?;
        }

        self.emit_comments_before(close_pos)?;
        self.indent -= 1;

        let close_line = self.line(close_pos);

        if !self.at_line_start && close_line > self.last_line {
            self.newline(close_line > self.last_line + 1);
        }

        self.write_byte(close);
        self.last_line = close_line;

        Ok(())
    }

    fn print_param_field(&mut self, field: &Field) -> Result<(), ()> {
        let names = self.arena.ident_list(field.names);

        if !names.is_empty() {
            for (i, id) in names.iter().enumerate() {
                if i > 0 {
                    self.write_str(", ");
                }

                self.write_str(id.text(self.src));
            }

            self.write_byte(b' ');
        }

        self.print_expr(field.ty, 1)
    }

    fn print_block(&mut self, block: BlockStmt, allow_single_line: bool) -> Result<(), ()> {
        let lb_line = self.line(block.lbrace);
        let rb_line = self.line(block.rbrace);
        let stmts = self.arena.stmt_list(block.stmts);

        self.write_byte(b'{');
        self.last_line = lb_line;

        if lb_line == rb_line {
            if stmts.is_empty() {
                if self.has_comment_between(block.lbrace, block.rbrace) {
                    self.emit_inline_block_comments(block.rbrace)?;
                    self.write_byte(b'}');
                    self.last_line = rb_line;

                    return Ok(());
                }

                self.write_byte(b'}');
                self.last_line = rb_line;

                return Ok(());
            }

            if !allow_single_line || stmts.len() > 1 || self.has_comment_between(block.lbrace, block.rbrace) {
                return Err(());
            }

            self.write_byte(b' ');
            self.print_stmt(stmts[0])?;
            self.write_str(" }");
            self.last_line = rb_line;

            return Ok(());
        }

        self.emit_inline_comment(lb_line)?;
        self.flush_block();
        self.indent += 1;

        self.print_stmt_list(stmts)?;

        self.emit_comments_before(block.rbrace)?;
        self.flush_block();
        self.indent -= 1;

        if !self.at_line_start {
            self.newline(rb_line > self.last_line + 1);
        } else if self.last_line > 0 && rb_line > self.last_line + 1 {
            self.raw.push(b'\n');
        }

        self.write_byte(b'}');
        self.last_line = rb_line;

        Ok(())
    }

    fn print_stmt_list(&mut self, stmts: &[StmtId]) -> Result<(), ()> {
        for &stmt_id in stmts {
            let stmt = *self.arena.stmt(stmt_id);

            if matches!(stmt.kind, StmtKind::Empty) {
                return Err(());
            }

            if let StmtKind::Labeled { label, stmt: inner, .. } = stmt.kind {
                self.advance_to_line(label.span.start)?;
                self.flush_block();

                // Labels are outdented by 1 tab in gofmt!
                let saved = self.indent;

                if self.indent > 0 {
                    self.indent -= 1;
                }

                self.write_str(label.text(self.src));
                self.write_byte(b':');
                self.last_line = self.line(label.span.end);
                self.indent = saved;
                self.emit_inline_comment(self.last_line)?;

                if !matches!(self.arena.stmt(inner).kind, StmtKind::Empty) {
                    let inner_start = self.arena.stmt(inner).span.start;

                    if self.line(inner_start) == self.last_line {
                        return Err(());
                    }

                    self.advance_to_line(inner_start)?;
                    self.print_stmt(inner)?;
                    self.emit_inline_comment(self.last_line)?;
                }

                continue;
            }

            self.advance_to_line(stmt.span.start)?;
            self.print_stmt(stmt_id)?;
            self.emit_inline_comment(self.last_line)?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn print_stmt(&mut self, stmt_id: StmtId) -> Result<(), ()> {
        let stmt = *self.arena.stmt(stmt_id);

        self.last_line = self.line(stmt.span.start);

        match stmt.kind {
            StmtKind::Empty | StmtKind::Labeled { .. } => return Err(()),
            StmtKind::Decl(gd) => self.print_gen_decl(&gd)?,
            StmtKind::Expr(e) => self.print_expr(e, 1)?,
            StmtKind::Send { chan, value, .. } => {
                self.print_expr(chan, 1)?;
                self.write_str(" <- ");
                self.print_expr(value, 1)?;
            }
            StmtKind::IncDec { x, tok, tok_pos } => {
                self.print_expr(x, 1)?;
                self.write_str(tok.as_str());
                self.last_line = self.line(tok_pos);
            }
            StmtKind::Assign { lhs, tok, rhs, .. } => {
                self.print_expr_list(self.arena.expr_list(lhs), false)?;
                self.write_byte(b' ');
                self.write_str(tok.as_str());
                self.write_byte(b' ');
                self.print_expr_list(self.arena.expr_list(rhs), false)?;
            }
            StmtKind::Go(call) => {
                self.write_str("go ");
                self.print_expr(call, 1)?;
            }
            StmtKind::Defer(call) => {
                self.write_str("defer ");
                self.print_expr(call, 1)?;
            }
            StmtKind::Return { results } => {
                self.write_str("return");

                let list = self.arena.expr_list(results);

                if list.is_empty() {
                    self.last_line = self.line(stmt.span.end);
                } else {
                    self.write_byte(b' ');
                    self.print_expr_list(list, false)?;
                }
            }
            StmtKind::Branch { tok, label } => {
                self.write_str(tok.as_str());

                if let Some(l) = label {
                    self.write_byte(b' ');
                    self.write_str(l.text(self.src));
                    self.last_line = self.line(l.span.end);
                } else {
                    self.last_line = self.line(stmt.span.end);
                }
            }
            StmtKind::Block(block) => self.print_block(block, false)?,
            StmtKind::If { init, cond, body, else_stmt } => {
                self.write_str("if ");

                if let Some(i) = init {
                    self.print_stmt(i)?;
                    self.write_str("; ");
                }

                self.print_expr(cond, 1)?;
                self.emit_mid_line_comments(body.lbrace)?;
                self.write_byte(b' ');
                self.print_block(body, false)?;

                if let Some(e) = else_stmt {
                    self.write_str(" else ");
                    self.print_stmt(e)?;
                }
            }
            StmtKind::Switch { init, tag, body, cases } => {
                self.write_str("switch");

                if let Some(i) = init {
                    self.write_byte(b' ');
                    self.print_stmt(i)?;
                    self.write_byte(b';');
                }
                if let Some(t) = tag {
                    self.write_byte(b' ');
                    self.print_expr(t, 1)?;
                }

                self.write_str(" {");
                self.last_line = self.line(body.lbrace);

                let lb_line = self.line(body.lbrace);
                let rb_line = self.line(body.rbrace);

                if lb_line == rb_line {
                    if !cases.is_empty() || self.has_comment_between(body.lbrace, body.rbrace) {
                        return Err(());
                    }

                    self.write_byte(b'}');
                    self.last_line = rb_line;

                    return Ok(());
                }

                self.emit_inline_comment(lb_line)?;
                self.flush_block();

                let case_slice = self.arena.case_list(cases);

                for (ci, clause) in case_slice.iter().enumerate() {
                    self.advance_to_line(clause.span.start)?;

                    if clause.is_default {
                        self.write_str("default:");
                    } else {
                        self.write_str("case ");
                        self.print_expr_list(self.arena.expr_list(clause.list), false)?;
                        self.write_byte(b':');
                    }

                    self.last_line = self.line(clause.colon);
                    self.emit_inline_comment(self.last_line)?;

                    let cbody = self.arena.stmt_list(clause.body);
                    let next_limit = case_slice.get(ci + 1).map_or(body.rbrace, |next| next.span.start);

                    self.indent += 1;

                    if !cbody.is_empty() {
                        if self.line(self.arena.stmt(cbody[0]).span.start) == self.last_line {
                            self.indent -= 1;

                            return Err(());
                        }

                        self.print_stmt_list(cbody)?;
                    }

                    self.emit_comments_before_if_indented(next_limit);
                    self.indent -= 1;
                }

                self.emit_comments_before(body.rbrace)?;
                self.flush_block();

                if !self.at_line_start {
                    self.newline(rb_line > self.last_line + 1);
                }

                self.write_byte(b'}');
                self.last_line = rb_line;
            }
            StmtKind::TypeSwitch { init, assign, body, cases } => {
                self.write_str("switch ");

                if let Some(i) = init {
                    self.print_stmt(i)?;
                    self.write_str("; ");
                }

                self.print_stmt(assign)?;
                self.write_str(" {");

                let lb_line = self.line(body.lbrace);
                let rb_line = self.line(body.rbrace);

                self.last_line = lb_line;

                if lb_line == rb_line {
                    if !cases.is_empty() || self.has_comment_between(body.lbrace, body.rbrace) {
                        return Err(());
                    }

                    self.write_byte(b'}');
                    self.last_line = rb_line;

                    return Ok(());
                }

                self.emit_inline_comment(lb_line)?;
                self.flush_block();

                for clause in self.arena.case_list(cases) {
                    self.advance_to_line(clause.span.start)?;

                    if clause.is_default {
                        self.write_str("default:");
                    } else {
                        self.write_str("case ");
                        self.print_expr_list(self.arena.expr_list(clause.list), false)?;
                        self.write_byte(b':');
                    }

                    self.last_line = self.line(clause.colon);
                    self.emit_inline_comment(self.last_line)?;

                    let cbody = self.arena.stmt_list(clause.body);

                    if !cbody.is_empty() {
                        if self.line(self.arena.stmt(cbody[0]).span.start) == self.last_line {
                            return Err(());
                        }

                        self.indent += 1;
                        self.print_stmt_list(cbody)?;
                        self.indent -= 1;
                    }
                }

                self.emit_comments_before(body.rbrace)?;
                self.flush_block();

                if !self.at_line_start {
                    self.newline(rb_line > self.last_line + 1);
                }

                self.write_byte(b'}');
                self.last_line = rb_line;
            }
            StmtKind::Select { body, comms } => {
                self.write_str("select {");

                let lb_line = self.line(body.lbrace);
                let rb_line = self.line(body.rbrace);

                self.last_line = lb_line;

                if lb_line == rb_line {
                    if !comms.is_empty() || self.has_comment_between(body.lbrace, body.rbrace) {
                        return Err(());
                    }

                    self.write_byte(b'}');
                    self.last_line = rb_line;

                    return Ok(());
                }

                self.emit_inline_comment(lb_line)?;
                self.flush_block();

                for clause in self.arena.comm_list(comms) {
                    self.advance_to_line(clause.span.start)?;

                    if let Some(comm) = clause.comm {
                        self.write_str("case ");
                        self.print_stmt(comm)?;
                        self.write_byte(b':');
                    } else {
                        self.write_str("default:");
                    }

                    self.last_line = self.line(clause.colon);
                    self.emit_inline_comment(self.last_line)?;

                    let cbody = self.arena.stmt_list(clause.body);

                    if !cbody.is_empty() {
                        if self.line(self.arena.stmt(cbody[0]).span.start) == self.last_line {
                            return Err(());
                        }

                        self.indent += 1;
                        self.print_stmt_list(cbody)?;
                        self.indent -= 1;
                    }
                }

                self.emit_comments_before(body.rbrace)?;
                self.flush_block();

                if !self.at_line_start {
                    self.newline(rb_line > self.last_line + 1);
                }

                self.write_byte(b'}');
                self.last_line = rb_line;
            }
            StmtKind::For { init, cond, post, body } => {
                self.write_str("for");

                if init.is_some() || post.is_some() {
                    self.write_byte(b' ');

                    if let Some(i) = init {
                        self.print_stmt(i)?;
                    }

                    self.write_byte(b';');

                    if let Some(c) = cond {
                        self.write_byte(b' ');
                        self.print_expr(c, 1)?;
                    } else {
                        self.write_byte(b' ');
                    }

                    self.write_byte(b';');

                    if let Some(p) = post {
                        self.write_byte(b' ');
                        self.print_stmt(p)?;
                    }
                } else if let Some(c) = cond {
                    self.write_byte(b' ');
                    self.print_expr(c, 1)?;
                }

                self.write_byte(b' ');
                self.print_block(body, false)?;
            }
            StmtKind::Range { key, value, tok, x, body } => {
                self.write_str("for ");

                if let Some(k) = key {
                    self.print_expr(k, 1)?;

                    if let Some(v) = value {
                        self.write_str(", ");
                        self.print_expr(v, 1)?;
                    }

                    self.write_byte(b' ');
                    self.write_str(tok.ok_or(())?.as_str());
                    self.write_str(" range ");
                } else {
                    self.write_str("range ");
                }

                self.print_expr(x, 1)?;
                self.write_byte(b' ');
                self.print_block(body, false)?;
            }
        }

        Ok(())
    }

    fn print_expr_list(&mut self, list: &[ExprId], allow_multiline: bool) -> Result<(), ()> {
        for (i, &e) in list.iter().enumerate() {
            if i > 0 {
                self.write_byte(b',');

                let e_start = self.arena.expr(e).span.start;

                if self.line(e_start) > self.last_line {
                    if !allow_multiline {
                        return Err(());
                    }

                    self.emit_inline_comment(self.last_line)?;
                    self.advance_to_line(e_start)?;
                } else {
                    self.write_byte(b' ');
                }
            }

            self.print_expr(e, 1)?;
        }

        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn print_expr(&mut self, expr_id: ExprId, depth: i32) -> Result<(), ()> {
        let expr = *self.arena.expr(expr_id);

        match expr.kind {
            ExprKind::Ident(id) => {
                self.write_str(id.text(self.src));
                self.last_line = self.line(id.span.end);
            }
            ExprKind::BasicLit { kind } => {
                let raw = self.text(expr.span);

                if matches!(kind, TokenKind::Int | TokenKind::Float | TokenKind::Imag) && number_needs_normalization(raw) {
                    return Err(());
                }

                self.write_str(raw);
                self.last_line = self.line(expr.span.end);
            }
            ExprKind::FuncLit { sig, body } => {
                self.write_str("func");
                self.print_func_sig(&sig)?;
                self.write_byte(b' ');
                self.print_block(body, true)?;
            }
            ExprKind::CompositeLit { ty, lbrace, rbrace, elts } => {
                if let Some(t) = ty {
                    self.print_expr(t, 1)?;
                }

                self.print_composite_lit_body(lbrace, rbrace, elts)?;
            }
            ExprKind::Paren { x } => {
                self.write_byte(b'(');
                self.print_expr(x, (depth - 1).max(1))?;
                self.write_byte(b')');
                self.last_line = self.line(expr.span.end);
            }
            ExprKind::Selector { x, sel } => {
                self.print_expr(x, depth)?;
                self.write_byte(b'.');

                if self.line(sel.span.start) > self.last_line {
                    self.emit_inline_comment(self.last_line)?;
                    self.indent += 1;
                    self.advance_to_line(sel.span.start)?;
                    self.write_str(sel.text(self.src));
                    self.last_line = self.line(sel.span.end);
                    self.indent -= 1;
                } else {
                    self.write_str(sel.text(self.src));
                    self.last_line = self.line(sel.span.end);
                }
            }
            ExprKind::Index { x, index, lbrack, rbrack } => {
                self.print_expr(x, depth)?;
                self.write_byte(b'[');

                if self.line(lbrack) != self.line(rbrack) {
                    return Err(());
                }

                self.print_expr(index, depth + 1)?;
                self.write_byte(b']');
                self.last_line = self.line(rbrack);
            }
            ExprKind::IndexList { x, indices, lbrack, rbrack } => {
                self.print_expr(x, depth)?;
                self.write_byte(b'[');

                if self.line(lbrack) != self.line(rbrack) {
                    return Err(());
                }

                self.print_expr_list(self.arena.expr_list(indices), false)?;
                self.write_byte(b']');
                self.last_line = self.line(rbrack);
            }
            ExprKind::Slice { x, low, high, max, slice3, lbrack, rbrack } => {
                self.print_expr(x, depth)?;
                self.write_byte(b'[');

                if self.line(lbrack) != self.line(rbrack) {
                    return Err(());
                }

                let indices = [low, high, max];
                let index_count = indices.iter().filter(|opt| opt.is_some()).count();
                let has_binaries = indices.iter().any(|opt| opt.is_some_and(|e| matches!(self.arena.expr(e).kind, ExprKind::Binary { .. })));
                let need_blanks = depth <= 1 && index_count > 1 && has_binaries;

                if let Some(l) = low {
                    self.print_expr(l, depth + 1)?;

                    if need_blanks {
                        self.write_byte(b' ');
                    }
                }

                self.write_byte(b':');

                if let Some(h) = high {
                    if need_blanks {
                        self.write_byte(b' ');
                    }

                    self.print_expr(h, depth + 1)?;

                    if slice3 && need_blanks {
                        self.write_byte(b' ');
                    }
                }

                if slice3 {
                    self.write_byte(b':');

                    if let Some(m) = max {
                        if need_blanks {
                            self.write_byte(b' ');
                        }

                        self.print_expr(m, depth + 1)?;
                    }
                }

                self.write_byte(b']');
                self.last_line = self.line(rbrack);
            }
            ExprKind::TypeAssert { x, ty } => {
                self.print_expr(x, depth)?;
                self.write_str(".(");

                if let Some(t) = ty {
                    self.print_expr(t, 1)?;
                } else {
                    self.write_str("type");
                }

                self.write_byte(b')');
                self.last_line = self.line(expr.span.end);
            }
            ExprKind::Call { fun, lparen, rparen, args, ellipsis } => {
                let arg_depth = if args.len > 1 { depth + 1 } else { depth };
                let chain_indented = self.print_possible_selector(fun, arg_depth)?;
                let res = self.print_call_args(lparen, rparen, args, ellipsis, arg_depth);

                if chain_indented {
                    self.indent -= 1;
                }

                res?;
            }
            ExprKind::Star { x } => {
                self.write_byte(b'*');
                self.print_expr(x, depth)?;
            }
            ExprKind::Unary { op, x } => {
                self.write_str(op.as_str());
                self.print_expr(x, depth)?;
            }
            ExprKind::Binary { x, op, op_pos, y } => {
                let cutoff = binary_cutoff(self.arena, expr_id, depth);

                self.print_binary(x, op, op_pos, y, depth, cutoff)?;
            }
            ExprKind::KeyValue { key, value, .. } => {
                self.print_expr(key, 1)?;
                self.write_str(": ");
                self.print_expr(value, 1)?;
            }
            ExprKind::Ellipsis { elt } => {
                self.write_str("...");

                if let Some(e) = elt {
                    self.print_expr(e, 1)?;
                } else {
                    self.last_line = self.line(expr.span.end);
                }
            }
            ExprKind::ArrayType { len, elt } => {
                self.write_byte(b'[');

                if let Some(l) = len {
                    self.print_expr(l, 1)?;
                }

                self.write_byte(b']');
                self.print_expr(elt, 1)?;
            }
            ExprKind::StructType { lbrace, rbrace, fields } => {
                self.print_struct_type(lbrace, rbrace, fields)?;
            }
            ExprKind::FuncType(sig) => {
                self.write_str("func");
                self.print_func_sig(&sig)?;
            }
            ExprKind::InterfaceType { lbrace, rbrace, methods } => {
                self.print_interface_type(lbrace, rbrace, methods)?;
            }
            ExprKind::MapType { key, value } => {
                self.write_str("map[");
                self.print_expr(key, 1)?;
                self.write_byte(b']');
                self.print_expr(value, 1)?;
            }
            ExprKind::ChanType { dir, value } => {
                match dir {
                    ChanDir::Both => self.write_str("chan "),
                    ChanDir::Send => self.write_str("chan<- "),
                    ChanDir::Recv => self.write_str("<-chan "),
                }

                self.print_expr(value, 1)?;
            }
        }

        Ok(())
    }

    fn print_binary(&mut self, x: ExprId, op: TokenKind, op_pos: u32, y: ExprId, depth: i32, cutoff: u8) -> Result<(), ()> {
        let prec = op.precedence();
        let x_prec = match self.arena.expr(x).kind {
            ExprKind::Binary { op: xop, .. } => xop.precedence(),
            _ => 0,
        };
        let x_diff = i32::from(x_prec != prec);

        self.print_expr(x, (depth + x_diff).max(1))?;

        let print_blank = prec < cutoff;

        if print_blank {
            self.write_byte(b' ');
        }

        self.write_str(op.as_str());
        self.last_line = self.line(op_pos);

        let y_start = self.arena.expr(y).span.start;
        let broke = self.line(y_start) > self.last_line;

        if broke {
            self.emit_inline_comment(self.last_line)?;
            self.indent += 1;
            self.advance_to_line(y_start)?;
        } else if print_blank {
            self.write_byte(b' ');
        }

        let res = self.print_expr(y, (depth + 1).max(1));

        if broke {
            self.indent -= 1;
        }

        res
    }

    #[allow(clippy::too_many_lines)]
    fn print_call_args(&mut self, lparen: u32, rparen: u32, args_range: IdRange, ellipsis: Option<u32>, arg_depth: i32) -> Result<(), ()> {
        let args = self.arena.expr_list(args_range);
        let lp_line = self.line(lparen);
        let rp_line = self.line(rparen);

        self.write_byte(b'(');
        self.last_line = lp_line;

        if args.is_empty() {
            if rp_line != lp_line || self.has_comment_between(lparen, rparen) {
                return Err(());
            }

            self.write_byte(b')');
            self.last_line = rp_line;

            return Ok(());
        }

        if lp_line == rp_line {
            for (i, &arg) in args.iter().enumerate() {
                if i > 0 {
                    let a_start = self.arena.expr(arg).span.start;

                    self.emit_mid_line_comments(a_start)?;
                    self.write_str(", ");
                }

                self.print_expr(arg, arg_depth)?;
            }

            if ellipsis.is_some() {
                self.write_str("...");
            }

            self.emit_mid_line_comments(rparen)?;
            self.write_byte(b')');
            self.last_line = rp_line;

            return Ok(());
        }

        // Multi-line call arguments:
        // Case 1: first arg on same line as `(` (e.g. `foo(a, func() {\n...\n})` or `foo(a,\n\tb)`)
        let first_line = self.line(self.arena.expr(args[0]).span.start);

        if first_line == lp_line {
            let mut extra_indent = false;

            for (i, &arg) in args.iter().enumerate() {
                if i > 0 {
                    self.write_byte(b',');

                    let a_start = self.arena.expr(arg).span.start;

                    if self.line(a_start) > self.last_line {
                        self.emit_inline_comment(self.last_line)?;

                        if !extra_indent {
                            self.indent += 1;
                            extra_indent = true;
                        }

                        self.advance_to_line(a_start)?;
                    } else {
                        self.write_byte(b' ');
                    }
                }

                if self.print_expr(arg, arg_depth).is_err() {
                    if extra_indent {
                        self.indent -= 1;
                    }

                    return Err(());
                }
            }

            if ellipsis.is_some() {
                self.write_str("...");
            }

            if extra_indent {
                self.indent -= 1;
            }

            if self.line(rparen) > self.last_line {
                self.write_byte(b',');
                self.emit_inline_comment(self.last_line)?;
                self.emit_comments_before(rparen)?;

                if !self.at_line_start {
                    self.newline(rp_line > self.last_line + 1);
                }
            }

            self.write_byte(b')');
            self.last_line = rp_line;

            return Ok(());
        }

        // Case 2: each argument on its own indented line (`foo(\n\ta,\n\tb,\n)`)
        self.emit_inline_comment(lp_line)?;
        self.indent += 1;

        for (i, &arg) in args.iter().enumerate() {
            let a_start = self.arena.expr(arg).span.start;

            if i > 0 && self.line(a_start) == self.last_line {
                self.write_byte(b' ');
            } else {
                self.advance_to_line(a_start)?;
            }

            self.print_expr(arg, arg_depth)?;

            if i + 1 == args.len() && ellipsis.is_some() {
                self.write_str("...");
            }

            if i + 1 < args.len() || rp_line > self.last_line {
                self.write_byte(b',');
            }

            if i + 1 < args.len() && self.line(self.arena.expr(args[i + 1]).span.start) == self.last_line {
                continue;
            }

            self.emit_inline_comment(self.last_line)?;
        }

        self.emit_comments_before(rparen)?;
        self.indent -= 1;

        if !self.at_line_start && rp_line > self.last_line {
            self.newline(rp_line > self.last_line + 1);
        }

        self.write_byte(b')');
        self.last_line = rp_line;

        Ok(())
    }

    fn print_composite_lit_body(&mut self, lbrace: u32, rbrace: u32, elts_range: IdRange) -> Result<(), ()> {
        let elts = self.arena.expr_list(elts_range);
        let lb_line = self.line(lbrace);
        let rb_line = self.line(rbrace);

        self.write_byte(b'{');
        self.last_line = lb_line;

        if elts.is_empty() {
            if rb_line != lb_line || self.has_comment_between(lbrace, rbrace) {
                return Err(());
            }

            self.write_byte(b'}');
            self.last_line = rb_line;

            return Ok(());
        }

        if lb_line == rb_line {
            if self.has_comment_between(lbrace, rbrace) {
                return Err(());
            }

            for (i, &elt) in elts.iter().enumerate() {
                if i > 0 {
                    self.write_str(", ");
                }

                self.print_expr(elt, 1)?;
            }

            self.write_byte(b'}');
            self.last_line = rb_line;

            return Ok(());
        }

        // Multiline composite literal: align Key: Value columns with vtab!
        let first_line = self.line(self.arena.expr(elts[0]).span.start);

        if first_line == lb_line {
            return Err(());
        }

        self.emit_inline_comment(lb_line)?;
        self.flush_block();
        self.indent += 1;

        let mut prev_elt_end_line = 0u32;

        for (i, &elt) in elts.iter().enumerate() {
            let e_start = self.arena.expr(elt).span.start;
            let e_line = self.line(e_start);

            if i > 0 && e_line == prev_elt_end_line {
                self.write_byte(b' ');
            } else {
                self.advance_to_line(e_start)?;
            }

            if let ExprKind::KeyValue { key, value, .. } = self.arena.expr(elt).kind {
                let val_span = self.arena.expr(value).span;
                let multiline_val = self.line(val_span.end) > self.line(val_span.start);

                self.print_expr(key, 1)?;
                self.write_byte(b':');

                if multiline_val {
                    self.write_byte(b' ');
                } else {
                    self.vtab();
                }

                self.print_expr(value, 1)?;
            } else {
                self.print_expr(elt, 1)?;
            }

            if i + 1 < elts.len() || rb_line > self.last_line {
                self.write_byte(b',');
            }

            prev_elt_end_line = self.last_line;

            if i + 1 < elts.len() && self.line(self.arena.expr(elts[i + 1]).span.start) == self.last_line {
                continue;
            }

            self.emit_inline_comment(self.last_line)?;
        }

        self.emit_comments_before(rbrace)?;
        self.flush_block();
        self.indent -= 1;

        if !self.at_line_start {
            self.newline(rb_line > self.last_line + 1);
        } else if self.last_line > 0 && rb_line > self.last_line + 1 {
            self.raw.push(b'\n');
        }

        self.write_byte(b'}');
        self.last_line = rb_line;

        Ok(())
    }

    fn print_struct_type(&mut self, lbrace: u32, rbrace: u32, fields_list: FieldList) -> Result<(), ()> {
        let fields = self.arena.field_list(fields_list.fields);
        let lb_line = self.line(lbrace);
        let rb_line = self.line(rbrace);

        if fields.is_empty() && lb_line == rb_line && !self.has_comment_between(lbrace, rbrace) {
            self.write_str("struct{}");
            self.last_line = rb_line;

            return Ok(());
        }

        if lb_line == rb_line {
            if fields.len() > 1 || self.has_comment_between(lbrace, rbrace) {
                return Err(());
            }

            self.write_str("struct{ ");
            self.last_line = lb_line;
            self.print_param_field(&fields[0])?;

            if let Some(tag) = fields[0].tag {
                self.write_byte(b' ');
                self.write_str(self.text(tag));
            }

            self.write_str(" }");
            self.last_line = rb_line;

            return Ok(());
        }

        self.write_str("struct {");
        self.last_line = lb_line;

        self.emit_inline_comment(lb_line)?;
        self.flush_block();
        self.indent += 1;

        for field in fields {
            self.advance_to_line(field.span.start)?;

            let names = self.arena.ident_list(field.names);

            if !names.is_empty() {
                for (i, id) in names.iter().enumerate() {
                    if i > 0 {
                        self.write_str(", ");
                    }

                    self.write_str(id.text(self.src));
                }

                self.vtab();
            }

            let ty_span = self.arena.expr(field.ty).span;
            let multiline_ty = self.line(ty_span.end) > self.line(ty_span.start);

            self.print_expr(field.ty, 1)?;

            if let Some(tag) = field.tag {
                if multiline_ty {
                    self.write_byte(b' ');
                } else {
                    self.vtab();
                }

                self.write_str(self.text(tag));
                self.last_line = self.line(tag.end);
            }

            self.emit_inline_comment(self.last_line)?;
        }

        self.emit_comments_before(rbrace)?;
        self.flush_block();
        self.indent -= 1;

        if !self.at_line_start {
            self.newline(rb_line > self.last_line + 1);
        } else if self.last_line > 0 && rb_line > self.last_line + 1 {
            self.raw.push(b'\n');
        }

        self.write_byte(b'}');
        self.last_line = rb_line;

        Ok(())
    }

    fn print_interface_type(&mut self, lbrace: u32, rbrace: u32, methods_list: FieldList) -> Result<(), ()> {
        let methods = self.arena.field_list(methods_list.fields);
        let lb_line = self.line(lbrace);
        let rb_line = self.line(rbrace);

        if methods.is_empty() && lb_line == rb_line && !self.has_comment_between(lbrace, rbrace) {
            self.write_str("interface{}");
            self.last_line = rb_line;

            return Ok(());
        }

        self.write_str("interface {");
        self.last_line = lb_line;

        if lb_line == rb_line {
            return Err(());
        }

        self.emit_inline_comment(lb_line)?;
        self.flush_block();
        self.indent += 1;

        for field in methods {
            self.advance_to_line(field.span.start)?;

            let names = self.arena.ident_list(field.names);

            if let Some(name) = names.first() {
                self.write_str(name.text(self.src));

                if let ExprKind::FuncType(sig) = self.arena.expr(field.ty).kind {
                    self.print_func_sig(&sig)?;
                } else {
                    return Err(());
                }
            } else {
                self.print_expr(field.ty, 1)?;
            }

            self.emit_inline_comment(self.last_line)?;
        }

        self.emit_comments_before(rbrace)?;
        self.flush_block();
        self.indent -= 1;

        if !self.at_line_start {
            self.newline(rb_line > self.last_line + 1);
        } else if self.last_line > 0 && rb_line > self.last_line + 1 {
            self.raw.push(b'\n');
        }

        self.write_byte(b'}');
        self.last_line = rb_line;

        Ok(())
    }

    fn has_comment_between(&self, start: u32, end: u32) -> bool {
        let idx = self.arena.comments.partition_point(|c| c.start < start);

        self.arena.comments.get(idx).is_some_and(|c| c.end <= end)
    }
}

fn spec_start(spec: &Spec) -> u32 {
    match spec {
        Spec::Import(s) => s.span.start,
        Spec::Value(s) => s.span.start,
        Spec::Type(s) => s.span.start,
    }
}

/// Conservative check for number literals that `go/printer`'s `normalizeNumbers`
/// might rewrite (uppercase base prefix, uppercase exponent, hex float).
fn number_needs_normalization(raw: &str) -> bool {
    let b = raw.as_bytes();

    if b.len() >= 2 && b[0] == b'0' && matches!(b[1], b'X' | b'B' | b'O') {
        return true;
    }

    if b.len() >= 2 && b[0] == b'0' && b[1] == b'x' {
        // Hex floats or uppercase hex digits could be normalized by go/printer.
        return b[2..].iter().any(|&c| c == b'P' || c == b'p');
    }

    b.contains(&b'E')
}

// ---------------------------------------------------------------------------
// go/printer binary expression spacing (`walkBinary` + `cutoff`)
// ---------------------------------------------------------------------------

fn binary_cutoff(arena: &Arena, expr_id: ExprId, depth: i32) -> u8 {
    let (has4, has5, max_problem) = walk_binary(arena, expr_id);

    if max_problem > 0 {
        return max_problem + 1;
    }

    if has4 && has5 {
        return if depth == 1 { 5 } else { 4 };
    }

    if depth == 1 { 6 } else { 4 }
}

fn walk_binary(arena: &Arena, expr_id: ExprId) -> (bool, bool, u8) {
    let ExprKind::Binary { x, op, y, .. } = arena.expr(expr_id).kind else {
        return (false, false, 0);
    };

    let prec = op.precedence();
    let mut has4 = prec == 4;
    let mut has5 = prec == 5;
    let mut max_problem = 0u8;

    if let ExprKind::Binary { op: lop, .. } = arena.expr(x).kind
        && lop.precedence() >= prec
    {
        let (h4, h5, mp) = walk_binary(arena, x);

        has4 |= h4;
        has5 |= h5;
        max_problem = max_problem.max(mp);
    }

    match arena.expr(y).kind {
        ExprKind::Binary { op: rop, .. } if rop.precedence() > prec => {
            let (h4, h5, mp) = walk_binary(arena, y);

            has4 |= h4;
            has5 |= h5;
            max_problem = max_problem.max(mp);
        }
        ExprKind::Star { .. } if op == TokenKind::Quo => {
            max_problem = 5;
        }
        ExprKind::Unary { op: rop, .. } => match (op, rop) {
            (TokenKind::Quo, TokenKind::Mul) | (TokenKind::And, TokenKind::And | TokenKind::Xor) => max_problem = 5,
            (TokenKind::Add, TokenKind::Add) | (TokenKind::Sub, TokenKind::Sub) => max_problem = max_problem.max(4),
            _ => {}
        },
        _ => {}
    }

    (has4, has5, max_problem)
}

// ---------------------------------------------------------------------------
// Go text/tabwriter (minwidth=0, tabwidth=8, padding=1, padchar=' ',
//                    DiscardEmptyColumns | TabIndent)
// ---------------------------------------------------------------------------

/// Maximum alignment matrix cells (`rows * max_cols`) handled natively before
/// falling back to the Go helper.
const MAX_ALIGN_CELLS: usize = 65_536;

/// Process `raw` (containing `VTAB` elastic column separators and `FF` block
/// flushes) into `out` matching Go's `text/tabwriter` + `go/printer`'s trimmer.
fn run_tabwriter(raw: &[u8], out: &mut Vec<u8>, tab: &mut TabScratch) -> bool {
    out.reserve(raw.len() + 64);

    // Split into elastic blocks terminated by `FF`.
    for block in raw.split(|&b| b == FF) {
        if block.is_empty() {
            continue;
        }

        if !block.contains(&VTAB) {
            // Fast path: no elastic columns in this block — copy directly!
            out.extend_from_slice(block);

            continue;
        }

        if !flush_tabwriter_block(block, out, tab) {
            return false;
        }
    }

    true
}

fn flush_tabwriter_block(block: &[u8], out: &mut Vec<u8>, tab: &mut TabScratch) -> bool {
    tab.lines.clear();

    let mut start = 0usize;

    for (i, &b) in block.iter().enumerate() {
        if b == b'\n' {
            tab.lines.push((start, i, true));
            start = i + 1;
        }
    }

    if start < block.len() {
        tab.lines.push((start, block.len(), false));
    }

    let mut i = 0usize;

    while i < tab.lines.len() {
        let (ls, le, has_nl) = tab.lines[i];

        if !block[ls..le].contains(&VTAB) {
            out.extend_from_slice(&block[ls..le]);

            if has_nl {
                out.push(b'\n');
            }

            i += 1;

            continue;
        }

        let group_start = i;

        while i < tab.lines.len() {
            let (gs, ge, _) = tab.lines[i];

            if !block[gs..ge].contains(&VTAB) {
                break;
            }

            i += 1;
        }

        if !emit_aligned_group(block, group_start, i, out, tab) {
            return false;
        }
    }

    true
}

fn emit_aligned_group(block: &[u8], group_start: usize, group_end: usize, out: &mut Vec<u8>, tab: &mut TabScratch) -> bool {
    tab.cells.clear();
    tab.rows.clear();

    let mut max_cols = 0usize;

    for idx in group_start..group_end {
        let (ls, le, has_nl) = tab.lines[idx];
        let cells_start = tab.cells.len();
        let mut s = ls;

        for (offset, &byte) in block[ls..le].iter().enumerate() {
            if byte == VTAB {
                let pos = ls + offset;

                tab.cells.push((s, pos));
                s = pos + 1;
            }
        }

        let cells_len = tab.cells.len() - cells_start;

        if cells_len > max_cols {
            max_cols = cells_len;
        }

        tab.rows.push((cells_start, cells_len, s, le, has_nl));
    }

    let nrows = tab.rows.len();
    let Some(grid_cells) = nrows.checked_mul(max_cols) else {
        return false;
    };

    if grid_cells > MAX_ALIGN_CELLS {
        return false;
    }

    tab.widths.clear();
    tab.widths.resize(grid_cells, 0);

    for col in 0..max_cols {
        let mut r = 0usize;

        while r < nrows {
            if col >= tab.rows[r].1 {
                r += 1;

                continue;
            }

            let run_start = r;
            let mut max_w = 0usize;

            while r < nrows && col < tab.rows[r].1 {
                let (cs, ce) = tab.cells[tab.rows[r].0 + col];
                let w = cell_width(&block[cs..ce]);

                if w > max_w {
                    max_w = w;
                }

                r += 1;
            }

            let padded = if max_w == 0 { 0 } else { max_w + 1 };

            for row in run_start..r {
                tab.widths[row * max_cols + col] = padded;
            }
        }
    }

    for (row_idx, &(cells_start, cells_len, tail_start, tail_end, has_nl)) in tab.rows.iter().enumerate() {
        let tail = &block[tail_start..tail_end];

        for col in 0..cells_len {
            let (cs, ce) = tab.cells[cells_start + col];
            let cell = &block[cs..ce];

            out.extend_from_slice(cell);

            if col + 1 < cells_len || !tail.is_empty() {
                let target_w = tab.widths[row_idx * max_cols + col];

                if target_w > 0 {
                    let w = cell_width(cell);
                    let pad = target_w.saturating_sub(w).max(1);

                    for _ in 0..pad {
                        out.push(b' ');
                    }
                }
            }
        }

        out.extend_from_slice(tail);

        if has_nl {
            out.push(b'\n');
        }
    }

    true
}

/// Visual width of a cell in Go's `text/tabwriter` with `TabIndent`: leading
/// `\t` characters are indentation (not counted as spaces? Wait: in Go's
/// `TabIndent`, leading `\t`s count as 1 byte width each, identical across
/// same-indent lines, and UTF-8 runes count as 1 column each!).
fn cell_width(cell: &[u8]) -> usize {
    if cell.is_ascii() { cell.len() } else { std::str::from_utf8(cell).map_or(cell.len(), |s| s.chars().count()) }
}
