//! Recursive-descent Go 1.24 parser into [`Arena`].
//!
//! Returns `Err(())` on any syntax error, unsupported edge case, or excessive
//! nesting so the caller falls back to `fmtkit-go-helper` for exact Go error
//! reporting.

use super::ast::{
    Arena, BlockStmt, ByteSpan, CaseClause, ChanDir, CommClause, Decl, DeclKind, ExprId, ExprKind, Field, FieldList, File, FuncDecl, FuncType, GenDecl,
    GenKind, IdRange, Ident, ImportSpec, Spec, StmtId, StmtKind, TypeSpec, ValueSpec,
};
use super::lexer::{Token, TokenKind};

const MAX_DEPTH: u16 = 256;

/// Parse lexed tokens in `arena` into a [`File`].
pub(crate) fn parse_file(arena: &mut Arena) -> Result<File, ()> {
    let mut p = Parser { arena, pos: 0, expr_lev: 0, depth: 0 };

    p.file()
}

struct Parser<'a> {
    arena: &'a mut Arena,
    pos: usize,
    /// `< 0` inside control headers (`if`/`for`/`switch`), suppressing unparenthesized
    /// composite literals just as `go/parser` does.
    expr_lev: i32,
    depth: u16,
}

impl Parser<'_> {
    fn cur(&self) -> Token {
        self.arena.tokens[self.pos]
    }

    fn peek(&self, offset: usize) -> Token {
        self.arena.tokens.get(self.pos + offset).copied().unwrap_or_else(|| *self.arena.tokens.last().expect("eof token"))
    }

    fn kind(&self) -> TokenKind {
        self.cur().kind
    }

    fn prev_end(&self) -> u32 {
        if self.pos > 0 { self.arena.tokens[self.pos - 1].end } else { 0 }
    }

    fn bump(&mut self) -> Token {
        let tok = self.cur();

        if tok.kind != TokenKind::Eof {
            self.pos += 1;
        }

        tok
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token, ()> {
        if self.kind() == kind { Ok(self.bump()) } else { Err(()) }
    }

    fn expect_semi(&mut self) -> Result<(), ()> {
        match self.kind() {
            TokenKind::Semicolon => {
                self.bump();
                Ok(())
            }
            TokenKind::RParen | TokenKind::RBrace | TokenKind::Eof => Ok(()),
            _ => Err(()),
        }
    }

    fn enter(&mut self) -> Result<(), ()> {
        self.depth += 1;

        if self.depth > MAX_DEPTH { Err(()) } else { Ok(()) }
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn ident(&mut self) -> Result<Ident, ()> {
        let tok = self.expect(TokenKind::Ident)?;

        Ok(Ident { span: ByteSpan::new(tok.start, tok.end) })
    }

    /// Find the start byte of a doc comment group directly preceding `decl_start`,
    /// matching `go/parser`'s doc-comment attachment (no blank line between the
    /// last comment of the group and the declaration).
    fn doc_start_before(&self, decl_start: u32) -> Option<u32> {
        let idx = self.arena.comments.partition_point(|c| c.end <= decl_start);

        if idx == 0 {
            return None;
        }

        let decl_line = self.arena.lines.line(decl_start);
        let last = self.arena.comments[idx - 1];
        let last_end_line = self.arena.lines.line(last.end);

        if last_end_line + 1 < decl_line || last_end_line == decl_line {
            return None;
        }

        // Check that no real token sits between `last.end` and `decl_start`.
        let prev_tok_end = self.prev_real_token_end(decl_start);

        if prev_tok_end > last.start {
            return None;
        }

        let mut group_start = last.start;
        let mut cur_start_line = self.arena.lines.line(last.start);
        let mut i = idx - 1;

        while i > 0 {
            let prev = self.arena.comments[i - 1];

            if prev_tok_end > prev.start {
                break;
            }

            let prev_end_line = self.arena.lines.line(prev.end);

            if prev_end_line + 1 < cur_start_line {
                break;
            }

            group_start = prev.start;
            cur_start_line = self.arena.lines.line(prev.start);
            i -= 1;
        }

        Some(group_start)
    }

    fn prev_real_token_end(&self, before: u32) -> u32 {
        let mut i = self.pos;

        while i > 0 {
            i -= 1;

            let tok = self.arena.tokens[i];

            if !tok.implicit && tok.end <= before {
                return tok.end;
            }
        }

        0
    }

    /// Trailing inline comment on the same line immediately after `end`.
    fn line_comment_after(&self, end: u32) -> Option<ByteSpan> {
        let idx = self.arena.comments.partition_point(|c| c.start < end);
        let c = self.arena.comments.get(idx)?;

        if self.arena.lines.line(c.start) == self.arena.lines.line(end) { Some(ByteSpan::new(c.start, c.end)) } else { None }
    }

    fn file(&mut self) -> Result<File, ()> {
        let pkg = self.expect(TokenKind::Package)?;
        let package_name = self.ident()?;

        self.expect_semi()?;

        let mut decls = Vec::new();
        let imports_start = u32::try_from(self.arena.import_specs.len()).unwrap_or(u32::MAX);

        while self.kind() != TokenKind::Eof {
            while self.kind() == TokenKind::Semicolon {
                self.bump();
            }

            if self.kind() == TokenKind::Eof {
                break;
            }

            let decl = self.decl()?;

            decls.push(decl);
        }

        let decls_start = u32::try_from(self.arena.decls.len()).unwrap_or(u32::MAX);
        let decls_len = u32::try_from(decls.len()).unwrap_or(u32::MAX);

        self.arena.decls.extend(decls);

        let imports_len = u32::try_from(self.arena.import_specs.len()).unwrap_or(u32::MAX) - imports_start;

        Ok(File {
            package_pos: pkg.start,
            package_name,
            decls: IdRange { start: decls_start, len: decls_len },
            imports: IdRange { start: imports_start, len: imports_len },
        })
    }

    fn decl(&mut self) -> Result<Decl, ()> {
        let start = self.cur().start;
        let doc_start = self.doc_start_before(start);

        match self.kind() {
            TokenKind::Import => {
                let (gd, end) = self.gen_decl(GenKind::Import)?;

                Ok(Decl { span: ByteSpan::new(start, end), doc_start, kind: DeclKind::Gen(gd) })
            }
            TokenKind::Const => {
                let (gd, end) = self.gen_decl(GenKind::Const)?;

                Ok(Decl { span: ByteSpan::new(start, end), doc_start, kind: DeclKind::Gen(gd) })
            }
            TokenKind::Type => {
                let (gd, end) = self.gen_decl(GenKind::Type)?;

                Ok(Decl { span: ByteSpan::new(start, end), doc_start, kind: DeclKind::Gen(gd) })
            }
            TokenKind::Var => {
                let (gd, end) = self.gen_decl(GenKind::Var)?;

                Ok(Decl { span: ByteSpan::new(start, end), doc_start, kind: DeclKind::Gen(gd) })
            }
            TokenKind::Func => {
                let (func, end) = self.func_decl()?;

                Ok(Decl { span: ByteSpan::new(start, end), doc_start, kind: DeclKind::Func(func) })
            }
            _ => Err(()),
        }
    }

    fn gen_decl(&mut self, kind: GenKind) -> Result<(GenDecl, u32), ()> {
        let _tok = self.bump();
        let mut specs = Vec::new();
        let (lparen, rparen, end) = if self.kind() == TokenKind::LParen {
            let lp = self.bump().start;

            while self.kind() != TokenKind::RParen && self.kind() != TokenKind::Eof {
                if self.kind() == TokenKind::Semicolon {
                    self.bump();

                    continue;
                }

                specs.push(self.spec(kind)?);
                self.expect_semi()?;
            }

            let rp = self.expect(TokenKind::RParen)?;

            self.expect_semi()?;

            (Some(lp), Some(rp.start), rp.end)
        } else {
            let spec = self.spec(kind)?;
            let end = spec_end(&spec);

            specs.push(spec);
            self.expect_semi()?;

            (None, None, end)
        };

        let range = self.arena.push_specs(&specs);

        Ok((GenDecl { kind, lparen, rparen, specs: range }, end))
    }

    fn spec(&mut self, kind: GenKind) -> Result<Spec, ()> {
        match kind {
            GenKind::Import => {
                let start = self.cur().start;
                let name = match self.kind() {
                    TokenKind::Period => {
                        let t = self.bump();

                        Some(Ident { span: ByteSpan::new(t.start, t.end) })
                    }
                    TokenKind::Ident => Some(self.ident()?),
                    _ => None,
                };
                let path = self.expect(TokenKind::String)?;
                let comment = self.line_comment_after(path.end);
                let spec = ImportSpec { span: ByteSpan::new(start, path.end), name, path: ByteSpan::new(path.start, path.end), comment };

                self.arena.import_specs.push(spec);

                Ok(Spec::Import(spec))
            }
            GenKind::Type => {
                let name = self.ident()?;
                let mut type_params = None;
                let mut assign = None;

                if self.kind() == TokenKind::Assign {
                    assign = Some(self.bump().start);
                } else if self.kind() == TokenKind::LBrack && self.looks_like_type_params() {
                    type_params = Some(self.type_param_list()?);

                    if self.kind() == TokenKind::Assign {
                        assign = Some(self.bump().start);
                    }
                }

                let ty = self.parse_type()?;
                let end = self.arena.expr(ty).span.end;

                Ok(Spec::Type(TypeSpec { span: ByteSpan::new(name.span.start, end), name, type_params, assign, ty }))
            }
            GenKind::Const | GenKind::Var => {
                let start = self.cur().start;
                let names = self.ident_list()?;
                let mut ty = None;
                let mut values = IdRange::EMPTY;

                if self.kind() != TokenKind::Assign && self.kind() != TokenKind::Semicolon && self.kind() != TokenKind::RParen {
                    ty = Some(self.parse_type()?);
                }

                if self.kind() == TokenKind::Assign {
                    self.bump();
                    values = self.expr_list()?;
                }

                if kind == GenKind::Var && ty.is_none() && values.is_empty() {
                    return Err(());
                }

                let end = self.prev_end();

                Ok(Spec::Value(ValueSpec { span: ByteSpan::new(start, end), names, ty, values }))
            }
        }
    }

    /// Disambiguate `type T[P any] ...` (type parameters) vs `type T[N]int` (array type).
    fn looks_like_type_params(&self) -> bool {
        // Scan inside `[...]`: if it's `[Ident ...]` followed by `]` then look at what follows `]`.
        let mut depth = 0i32;
        let mut i = self.pos;

        while i < self.arena.tokens.len() {
            match self.arena.tokens[i].kind {
                TokenKind::LBrack => depth += 1,
                TokenKind::RBrack => {
                    depth -= 1;

                    if depth == 0 {
                        let next = self.arena.tokens.get(i + 1).map_or(TokenKind::Eof, |t| t.kind);
                        // In `type A [N]int`, `[` is followed by `int` (not a `type` decl's `=` or struct/etc.)
                        // Wait: in `type A [N]T`, the token right after `type A` is `[`, and inside `[N]` there's 1 expr,
                        // whereas `type A[T any] struct` has `T any` (2+ tokens or `,` or `~`) inside `[...]`,
                        // OR `type A[T C] = ...`!
                        // Specifically: in Go, `type A [N]E` has NO space rule, so check if inside `[...]`
                        // we have `Ident Constraint` (two non-operator items) or `,` or `~` or `|`, OR after `]` is `=`.
                        if next == TokenKind::Assign {
                            return true;
                        }

                        // Check first two tokens after `[`:
                        let t1 = self.arena.tokens.get(self.pos + 1).map_or(TokenKind::Eof, |t| t.kind);
                        let t2 = self.arena.tokens.get(self.pos + 2).map_or(TokenKind::Eof, |t| t.kind);

                        if t1 != TokenKind::Ident {
                            return false;
                        }

                        // `type A[T any]` -> t2 is Ident/Star/LBrack/Interface/Struct/Func/Map/Chan/Arrow/Tilde/Comma
                        return matches!(
                            t2,
                            TokenKind::Ident
                                | TokenKind::Comma
                                | TokenKind::Tilde
                                | TokenKind::Interface
                                | TokenKind::Struct
                                | TokenKind::Map
                                | TokenKind::Chan
                                | TokenKind::Func
                                | TokenKind::LBrack
                                | TokenKind::Arrow
                        ) || (t2 == TokenKind::Mul && {
                            // `[T *int]` vs `[a * b]int`: if token after `]` is not a valid array elem type?
                            // Actually `[T *int]` is generic only if followed by a type AND `type A[T *E]`
                            // In Go parser, `type T[P *C]` is parsed as generic if followed by `struct`/`interface`/etc.
                            // Fall back cleanly if ambiguous!
                            matches!(next, TokenKind::Struct | TokenKind::Interface | TokenKind::Func | TokenKind::Map | TokenKind::Chan)
                        });
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }

            i += 1;
        }

        false
    }

    fn func_decl(&mut self) -> Result<(FuncDecl, u32), ()> {
        let func_tok = self.expect(TokenKind::Func)?;
        let recv = if self.kind() == TokenKind::LParen { Some(self.field_list(TokenKind::LParen, TokenKind::RParen, true)?) } else { None };
        let name = self.ident()?;
        let sig = self.func_sig(recv.is_none())?;
        let body = if self.kind() == TokenKind::LBrace { Some(self.block_stmt()?) } else { None };
        let end = body.map_or_else(|| self.prev_end(), |b| b.rbrace + 1);

        self.expect_semi()?;

        Ok((FuncDecl { func_pos: func_tok.start, recv, name, sig, body }, end))
    }

    fn func_sig(&mut self, allow_type_params: bool) -> Result<FuncType, ()> {
        let type_params = if allow_type_params && self.kind() == TokenKind::LBrack { Some(self.type_param_list()?) } else { None };
        let params = self.field_list(TokenKind::LParen, TokenKind::RParen, true)?;
        let results = self.func_results()?;

        Ok(FuncType { type_params, params, results })
    }

    fn func_results(&mut self) -> Result<Option<FieldList>, ()> {
        if self.kind() == TokenKind::LParen {
            return Ok(Some(self.field_list(TokenKind::LParen, TokenKind::RParen, true)?));
        }

        if self.can_start_type() {
            let ty = self.parse_type()?;
            let span = self.arena.expr(ty).span;
            let fields = self.arena.push_fields(&[Field { span, names: IdRange::EMPTY, ty, tag: None }]);

            return Ok(Some(FieldList { open: None, close: None, fields }));
        }

        Ok(None)
    }

    fn type_param_list(&mut self) -> Result<FieldList, ()> {
        self.field_list(TokenKind::LBrack, TokenKind::RBrack, true)
    }

    /// Parse `(a, b T, c ...U)` or `[T any, U ~int | string]`.
    fn field_list(&mut self, open_k: TokenKind, close_k: TokenKind, allow_ellipsis: bool) -> Result<FieldList, ()> {
        let open = self.expect(open_k)?.start;
        let mut fields = Vec::new();

        if self.kind() != close_k {
            // Collect raw items (each is either a type expression or `name type`)
            let mut items: Vec<(Option<Ident>, Option<ExprId>, ByteSpan)> = Vec::new();
            let mut has_named = false;

            while self.kind() != close_k && self.kind() != TokenKind::Eof {
                let start = self.cur().start;
                let first = self.param_type_or_ident(allow_ellipsis)?;

                // Check if `first` is an Ident followed by a type (not `,` or `close_k`)
                if self.kind() != TokenKind::Comma && self.kind() != close_k {
                    let ExprKind::Ident(ident) = self.arena.expr(first).kind else {
                        return Err(());
                    };
                    let ty = self.param_type(allow_ellipsis)?;
                    let end = self.arena.expr(ty).span.end;

                    has_named = true;
                    items.push((Some(ident), Some(ty), ByteSpan::new(start, end)));
                } else {
                    let end = self.arena.expr(first).span.end;

                    items.push((None, Some(first), ByteSpan::new(start, end)));
                }

                if self.kind() == TokenKind::Comma {
                    self.bump();
                } else {
                    break;
                }
            }

            if has_named {
                // Group consecutive untyped idents with the following typed item (Go syntax: `a, b int`).
                let mut pending_names: Vec<Ident> = Vec::new();
                let mut group_start: Option<u32> = None;

                for (name, ty_or_expr, span) in items {
                    if let Some(id) = name {
                        let start = group_start.take().unwrap_or(span.start);

                        pending_names.push(id);

                        let names = self.arena.push_idents(&pending_names);

                        pending_names.clear();
                        fields.push(Field { span: ByteSpan::new(start, span.end), names, ty: ty_or_expr.ok_or(())?, tag: None });
                    } else {
                        let expr_id = ty_or_expr.ok_or(())?;

                        if let ExprKind::Ident(id) = self.arena.expr(expr_id).kind {
                            if group_start.is_none() {
                                group_start = Some(span.start);
                            }

                            pending_names.push(id);
                        } else {
                            return Err(());
                        }
                    }
                }

                if !pending_names.is_empty() {
                    return Err(());
                }
            } else {
                for (_, ty, span) in items {
                    fields.push(Field { span, names: IdRange::EMPTY, ty: ty.ok_or(())?, tag: None });
                }
            }
        }

        let close = self.expect(close_k)?.start;
        let range = self.arena.push_fields(&fields);

        Ok(FieldList { open: Some(open), close: Some(close), fields: range })
    }

    fn param_type_or_ident(&mut self, allow_ellipsis: bool) -> Result<ExprId, ()> {
        if allow_ellipsis && self.kind() == TokenKind::Ellipsis {
            let dot = self.bump();
            let elt = self.parse_type()?;
            let end = self.arena.expr(elt).span.end;

            return Ok(self.arena.alloc_expr(ByteSpan::new(dot.start, end), ExprKind::Ellipsis { elt: Some(elt) }));
        }

        self.parse_type_constraint()
    }

    fn param_type(&mut self, allow_ellipsis: bool) -> Result<ExprId, ()> {
        if allow_ellipsis && self.kind() == TokenKind::Ellipsis {
            let dot = self.bump();
            let elt = self.parse_type()?;
            let end = self.arena.expr(elt).span.end;

            return Ok(self.arena.alloc_expr(ByteSpan::new(dot.start, end), ExprKind::Ellipsis { elt: Some(elt) }));
        }

        self.parse_type_constraint()
    }

    /// Parses a type or a generic union constraint (`~int | ~string | T`).
    fn parse_type_constraint(&mut self) -> Result<ExprId, ()> {
        let mut lhs = self.parse_type_term()?;

        while self.kind() == TokenKind::Or {
            let op = self.bump();
            let rhs = self.parse_type_term()?;
            let span = ByteSpan::new(self.arena.expr(lhs).span.start, self.arena.expr(rhs).span.end);

            lhs = self.arena.alloc_expr(span, ExprKind::Binary { x: lhs, op: op.kind, op_pos: op.start, y: rhs });
        }

        Ok(lhs)
    }

    fn parse_type_term(&mut self) -> Result<ExprId, ()> {
        if self.kind() == TokenKind::Tilde {
            let t = self.bump();
            let x = self.parse_type()?;
            let span = ByteSpan::new(t.start, self.arena.expr(x).span.end);

            return Ok(self.arena.alloc_expr(span, ExprKind::Unary { op: TokenKind::Tilde, x }));
        }

        self.parse_type()
    }

    fn can_start_type(&self) -> bool {
        matches!(
            self.kind(),
            TokenKind::Ident
                | TokenKind::Mul
                | TokenKind::LBrack
                | TokenKind::Struct
                | TokenKind::Interface
                | TokenKind::Func
                | TokenKind::Map
                | TokenKind::Chan
                | TokenKind::Arrow
                | TokenKind::LParen
        )
    }

    fn parse_type(&mut self) -> Result<ExprId, ()> {
        self.enter()?;

        let res = self.parse_type_inner();

        self.leave();
        res
    }

    fn parse_type_inner(&mut self) -> Result<ExprId, ()> {
        match self.kind() {
            TokenKind::Ident => {
                let id = self.ident()?;
                let mut expr = self.arena.alloc_expr(id.span, ExprKind::Ident(id));

                if self.kind() == TokenKind::Period {
                    self.bump();

                    let sel = self.ident()?;
                    let span = ByteSpan::new(id.span.start, sel.span.end);

                    expr = self.arena.alloc_expr(span, ExprKind::Selector { x: expr, sel });
                }

                if self.kind() == TokenKind::LBrack && self.looks_like_type_instance() {
                    expr = self.parse_type_instance(expr)?;
                }

                Ok(expr)
            }
            TokenKind::LBrack => self.parse_array_or_slice_type(),
            TokenKind::Struct => self.parse_struct_type(),
            TokenKind::Mul => {
                let star = self.bump();
                let x = self.parse_type()?;
                let span = ByteSpan::new(star.start, self.arena.expr(x).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::Star { x }))
            }
            TokenKind::Func => {
                let func_tok = self.bump();
                let sig = self.func_sig(false)?;
                let end = self.prev_end();

                Ok(self.arena.alloc_expr(ByteSpan::new(func_tok.start, end), ExprKind::FuncType(sig)))
            }
            TokenKind::Interface => self.parse_interface_type(),
            TokenKind::Map => {
                let tok = self.bump();

                self.expect(TokenKind::LBrack)?;

                let key = self.parse_type()?;

                self.expect(TokenKind::RBrack)?;

                let value = self.parse_type()?;
                let span = ByteSpan::new(tok.start, self.arena.expr(value).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::MapType { key, value }))
            }
            TokenKind::Chan => {
                let tok = self.bump();
                let dir = if self.kind() == TokenKind::Arrow {
                    self.bump();
                    ChanDir::Send
                } else {
                    ChanDir::Both
                };
                let value = self.parse_type()?;
                let span = ByteSpan::new(tok.start, self.arena.expr(value).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::ChanType { dir, value }))
            }
            TokenKind::Arrow => {
                let tok = self.bump();

                self.expect(TokenKind::Chan)?;

                let value = self.parse_type()?;
                let span = ByteSpan::new(tok.start, self.arena.expr(value).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::ChanType { dir: ChanDir::Recv, value }))
            }
            TokenKind::LParen => {
                let lp = self.bump();
                let x = self.parse_type()?;
                let rp = self.expect(TokenKind::RParen)?;

                Ok(self.arena.alloc_expr(ByteSpan::new(lp.start, rp.end), ExprKind::Paren { x }))
            }
            _ => Err(()),
        }
    }

    fn looks_like_type_instance(&self) -> bool {
        // `x []T` is never a generic type instantiation; `x [N]T` has a type starting right after `]`.
        if self.peek(1).kind == TokenKind::RBrack {
            return false;
        }

        let mut depth = 0i32;
        let mut i = self.pos;

        while i < self.arena.tokens.len() {
            match self.arena.tokens[i].kind {
                TokenKind::LBrack => depth += 1,
                TokenKind::RBrack => {
                    depth -= 1;

                    if depth == 0 {
                        let next = self.arena.tokens.get(i + 1).map_or(TokenKind::Eof, |t| t.kind);

                        return !matches!(
                            next,
                            TokenKind::Ident
                                | TokenKind::Mul
                                | TokenKind::LBrack
                                | TokenKind::Struct
                                | TokenKind::Interface
                                | TokenKind::Func
                                | TokenKind::Map
                                | TokenKind::Chan
                                | TokenKind::Arrow
                        );
                    }
                }
                TokenKind::Eof => return false,
                _ => {}
            }

            i += 1;
        }

        false
    }

    fn parse_type_instance(&mut self, base: ExprId) -> Result<ExprId, ()> {
        let lb = self.expect(TokenKind::LBrack)?.start;
        let mut args = Vec::new();

        while self.kind() != TokenKind::RBrack && self.kind() != TokenKind::Eof {
            args.push(self.parse_type_constraint()?);

            if self.kind() == TokenKind::Comma {
                self.bump();
            } else {
                break;
            }
        }

        let rb = self.expect(TokenKind::RBrack)?;
        let span = ByteSpan::new(self.arena.expr(base).span.start, rb.end);

        if args.is_empty() {
            return Err(());
        }

        if args.len() == 1 {
            Ok(self.arena.alloc_expr(span, ExprKind::Index { x: base, index: args[0], lbrack: lb, rbrack: rb.start }))
        } else {
            let indices = self.arena.push_expr_list(&args);

            Ok(self.arena.alloc_expr(span, ExprKind::IndexList { x: base, indices, lbrack: lb, rbrack: rb.start }))
        }
    }

    fn parse_array_or_slice_type(&mut self) -> Result<ExprId, ()> {
        let lb = self.expect(TokenKind::LBrack)?;
        let len = if self.kind() == TokenKind::RBrack {
            None
        } else if self.kind() == TokenKind::Ellipsis {
            let dot = self.bump();

            Some(self.arena.alloc_expr(ByteSpan::new(dot.start, dot.end), ExprKind::Ellipsis { elt: None }))
        } else {
            let saved = self.expr_lev;

            self.expr_lev = 0;

            let e = self.expr();

            self.expr_lev = saved;
            Some(e?)
        };

        self.expect(TokenKind::RBrack)?;

        let elt = self.parse_type()?;
        let span = ByteSpan::new(lb.start, self.arena.expr(elt).span.end);

        Ok(self.arena.alloc_expr(span, ExprKind::ArrayType { len, elt }))
    }

    fn parse_struct_type(&mut self) -> Result<ExprId, ()> {
        let kw = self.expect(TokenKind::Struct)?;
        let lb = self.expect(TokenKind::LBrace)?;
        let mut fields = Vec::new();

        while self.kind() != TokenKind::RBrace && self.kind() != TokenKind::Eof {
            if self.kind() == TokenKind::Semicolon {
                self.bump();

                continue;
            }

            let start = self.cur().start;
            let (names, ty) = if self.kind() == TokenKind::Ident
                && matches!(
                    self.peek(1).kind,
                    TokenKind::Comma
                        | TokenKind::Ident
                        | TokenKind::Mul
                        | TokenKind::LBrack
                        | TokenKind::Struct
                        | TokenKind::Interface
                        | TokenKind::Func
                        | TokenKind::Map
                        | TokenKind::Chan
                        | TokenKind::Arrow
                        | TokenKind::LParen
                ) {
                let ids = self.ident_list()?;
                let ty = self.parse_type()?;

                (ids, ty)
            } else {
                // Embedded field (`T`, `*T`, `pkg.T`, `*pkg.T`, `T[X]`, `*T[X]`)
                (IdRange::EMPTY, self.parse_type()?)
            };
            let tag = if self.kind() == TokenKind::String {
                let t = self.bump();

                Some(ByteSpan::new(t.start, t.end))
            } else {
                None
            };
            let end = tag.map_or_else(|| self.arena.expr(ty).span.end, |t| t.end);

            fields.push(Field { span: ByteSpan::new(start, end), names, ty, tag });
            self.expect_semi()?;
        }

        let rb = self.expect(TokenKind::RBrace)?;
        let range = self.arena.push_fields(&fields);
        let fl = FieldList { open: Some(lb.start), close: Some(rb.start), fields: range };

        Ok(self.arena.alloc_expr(ByteSpan::new(kw.start, rb.end), ExprKind::StructType { lbrace: lb.start, rbrace: rb.start, fields: fl }))
    }

    fn parse_interface_type(&mut self) -> Result<ExprId, ()> {
        let kw = self.expect(TokenKind::Interface)?;
        let lb = self.expect(TokenKind::LBrace)?;
        let mut methods = Vec::new();

        while self.kind() != TokenKind::RBrace && self.kind() != TokenKind::Eof {
            if self.kind() == TokenKind::Semicolon {
                self.bump();

                continue;
            }

            let start = self.cur().start;

            if self.kind() == TokenKind::Ident && self.peek(1).kind == TokenKind::LParen {
                let name = self.ident()?;
                let sig = self.func_sig(false)?;
                let end = self.prev_end();
                let ty = self.arena.alloc_expr(ByteSpan::new(name.span.start, end), ExprKind::FuncType(sig));
                let names = self.arena.push_idents(&[name]);

                methods.push(Field { span: ByteSpan::new(start, end), names, ty, tag: None });
            } else {
                let ty = self.parse_type_constraint()?;
                let end = self.arena.expr(ty).span.end;

                methods.push(Field { span: ByteSpan::new(start, end), names: IdRange::EMPTY, ty, tag: None });
            }

            self.expect_semi()?;
        }

        let rb = self.expect(TokenKind::RBrace)?;
        let range = self.arena.push_fields(&methods);
        let fl = FieldList { open: Some(lb.start), close: Some(rb.start), fields: range };

        Ok(self.arena.alloc_expr(ByteSpan::new(kw.start, rb.end), ExprKind::InterfaceType { lbrace: lb.start, rbrace: rb.start, methods: fl }))
    }

    fn ident_list(&mut self) -> Result<IdRange, ()> {
        let mut ids = vec![self.ident()?];

        while self.kind() == TokenKind::Comma {
            self.bump();
            ids.push(self.ident()?);
        }

        Ok(self.arena.push_idents(&ids))
    }

    fn block_stmt(&mut self) -> Result<BlockStmt, ()> {
        let lb = self.expect(TokenKind::LBrace)?;
        let stmts = self.stmt_list_until(false)?;
        let rb = self.expect(TokenKind::RBrace)?;

        Ok(BlockStmt { lbrace: lb.start, rbrace: rb.start, stmts })
    }

    fn stmt_list_until(&mut self, stop_at_case: bool) -> Result<IdRange, ()> {
        let mut list = Vec::new();

        while !matches!(self.kind(), TokenKind::RBrace | TokenKind::Eof) {
            if stop_at_case && matches!(self.kind(), TokenKind::Case | TokenKind::Default) {
                break;
            }

            if self.kind() == TokenKind::Semicolon {
                self.bump();

                continue;
            }

            list.push(self.stmt()?);
        }

        Ok(self.arena.push_stmt_list(&list))
    }

    fn stmt(&mut self) -> Result<StmtId, ()> {
        self.enter()?;

        let res = self.stmt_inner();

        self.leave();
        res
    }

    fn stmt_inner(&mut self) -> Result<StmtId, ()> {
        let start = self.cur().start;

        match self.kind() {
            TokenKind::Const => {
                let (gd, end) = self.gen_decl(GenKind::Const)?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Decl(gd)))
            }
            TokenKind::Type => {
                let (gd, end) = self.gen_decl(GenKind::Type)?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Decl(gd)))
            }
            TokenKind::Var => {
                let (gd, end) = self.gen_decl(GenKind::Var)?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Decl(gd)))
            }
            TokenKind::LBrace => {
                let block = self.block_stmt()?;

                self.expect_semi()?;

                Ok(self.arena.alloc_stmt(block.span(), StmtKind::Block(block)))
            }
            TokenKind::If => self.if_stmt(),
            TokenKind::Switch => self.switch_stmt(),
            TokenKind::Select => self.select_stmt(),
            TokenKind::For => self.for_stmt(),
            TokenKind::Go => {
                self.bump();

                let call = self.expr()?;

                if !matches!(self.arena.expr(call).kind, ExprKind::Call { .. }) {
                    return Err(());
                }

                let end = self.arena.expr(call).span.end;

                self.expect_semi()?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Go(call)))
            }
            TokenKind::Defer => {
                self.bump();

                let call = self.expr()?;

                if !matches!(self.arena.expr(call).kind, ExprKind::Call { .. }) {
                    return Err(());
                }

                let end = self.arena.expr(call).span.end;

                self.expect_semi()?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Defer(call)))
            }
            TokenKind::Return => {
                let tok = self.bump();
                let results = if matches!(self.kind(), TokenKind::Semicolon | TokenKind::RBrace | TokenKind::Eof) { IdRange::EMPTY } else { self.expr_list()? };
                let end = if results.is_empty() { tok.end } else { self.prev_end() };

                self.expect_semi()?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Return { results }))
            }
            TokenKind::Break | TokenKind::Continue | TokenKind::Goto | TokenKind::Fallthrough => {
                let tok = self.bump();
                let label = if tok.kind != TokenKind::Fallthrough && self.kind() == TokenKind::Ident { Some(self.ident()?) } else { None };
                let end = label.map_or(tok.end, |l| l.span.end);

                self.expect_semi()?;

                Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Branch { tok: tok.kind, label }))
            }
            TokenKind::Semicolon => {
                let tok = self.bump();

                Ok(self.arena.alloc_stmt(ByteSpan::new(tok.start, tok.end), StmtKind::Empty))
            }
            _ => {
                let s = self.simple_stmt(true, false)?;

                if !matches!(self.arena.stmt(s).kind, StmtKind::Labeled { .. }) {
                    self.expect_semi()?;
                }

                Ok(s)
            }
        }
    }

    fn simple_stmt(&mut self, allow_label: bool, allow_range: bool) -> Result<StmtId, ()> {
        let start = self.cur().start;

        if allow_range && self.kind() == TokenKind::Range {
            let tok = self.bump();
            let x = self.expr()?;
            let end = self.arena.expr(x).span.end;

            return Ok(self.arena.alloc_stmt(
                ByteSpan::new(tok.start, end),
                StmtKind::Range { key: None, value: None, tok: None, x, body: BlockStmt { lbrace: 0, rbrace: 0, stmts: IdRange::EMPTY } },
            ));
        }

        let lhs = self.expr_list()?;
        let lhs_slice = self.arena.expr_list(lhs);

        if lhs_slice.len() == 1 {
            let single = lhs_slice[0];

            match self.kind() {
                TokenKind::Colon if allow_label => {
                    let colon = self.bump().start;
                    let ExprKind::Ident(label) = self.arena.expr(single).kind else {
                        return Err(());
                    };
                    let inner = if matches!(self.kind(), TokenKind::RBrace | TokenKind::Case | TokenKind::Default) {
                        self.arena.alloc_stmt(ByteSpan::new(colon + 1, colon + 1), StmtKind::Empty)
                    } else {
                        self.stmt()?
                    };
                    let end = self.arena.stmt(inner).span.end;

                    return Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Labeled { label, stmt: inner }));
                }
                TokenKind::Arrow => {
                    self.bump();
                    let value = self.expr()?;
                    let end = self.arena.expr(value).span.end;

                    return Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Send { chan: single, value }));
                }
                TokenKind::Inc | TokenKind::Dec => {
                    let tok = self.bump();

                    return Ok(self.arena.alloc_stmt(ByteSpan::new(start, tok.end), StmtKind::IncDec { x: single, tok: tok.kind, tok_pos: tok.start }));
                }
                _ => {}
            }
        }

        if self.kind().is_assign_op() {
            let tok = self.bump();

            if allow_range && self.kind() == TokenKind::Range {
                self.bump();

                let x = self.expr()?;
                let end = self.arena.expr(x).span.end;
                let list = self.arena.expr_list(lhs);

                if list.is_empty() || list.len() > 2 {
                    return Err(());
                }

                let key = Some(list[0]);
                let value = list.get(1).copied();

                return Ok(self.arena.alloc_stmt(
                    ByteSpan::new(start, end),
                    StmtKind::Range { key, value, tok: Some(tok.kind), x, body: BlockStmt { lbrace: 0, rbrace: 0, stmts: IdRange::EMPTY } },
                ));
            }

            let rhs = self.expr_list()?;
            let end = self.prev_end();

            return Ok(self.arena.alloc_stmt(ByteSpan::new(start, end), StmtKind::Assign { lhs, tok: tok.kind, rhs }));
        }

        if lhs_slice.len() != 1 {
            return Err(());
        }

        let single = lhs_slice[0];
        let span = self.arena.expr(single).span;

        Ok(self.arena.alloc_stmt(span, StmtKind::Expr(single)))
    }

    fn if_stmt(&mut self) -> Result<StmtId, ()> {
        self.enter()?;
        let res = self.if_stmt_inner();
        self.leave();

        res
    }

    fn if_stmt_inner(&mut self) -> Result<StmtId, ()> {
        let kw = self.expect(TokenKind::If)?;
        let saved = self.expr_lev;

        self.expr_lev = -1;

        let (init, cond) = self.if_header()?;

        self.expr_lev = saved;

        let body = self.block_stmt()?;
        let mut end = body.rbrace + 1;
        let else_stmt = if self.kind() == TokenKind::Else {
            self.bump();

            let s = if self.kind() == TokenKind::If {
                self.if_stmt()?
            } else {
                let blk = self.block_stmt()?;

                self.expect_semi()?;
                self.arena.alloc_stmt(blk.span(), StmtKind::Block(blk))
            };

            end = self.arena.stmt(s).span.end;
            Some(s)
        } else {
            self.expect_semi()?;
            None
        };

        Ok(self.arena.alloc_stmt(ByteSpan::new(kw.start, end), StmtKind::If { init, cond, body, else_stmt }))
    }

    fn if_header(&mut self) -> Result<(Option<StmtId>, ExprId), ()> {
        let first = self.simple_stmt(false, false)?;

        if self.kind() == TokenKind::Semicolon {
            self.bump();

            let cond = self.expr()?;

            Ok((Some(first), cond))
        } else if let StmtKind::Expr(cond) = self.arena.stmt(first).kind {
            Ok((None, cond))
        } else {
            Err(())
        }
    }

    fn switch_stmt(&mut self) -> Result<StmtId, ()> {
        let kw = self.expect(TokenKind::Switch)?;
        let saved = self.expr_lev;

        self.expr_lev = -1;

        let mut init = None;
        let mut tag_stmt = None;

        if self.kind() != TokenKind::LBrace {
            if self.kind() == TokenKind::Semicolon {
                self.bump();
            } else {
                let s = self.simple_stmt(false, false)?;

                if self.kind() == TokenKind::Semicolon {
                    self.bump();
                    init = Some(s);
                } else {
                    tag_stmt = Some(s);
                }
            }

            if tag_stmt.is_none() && self.kind() != TokenKind::LBrace {
                tag_stmt = Some(self.simple_stmt(false, false)?);
            }
        }

        self.expr_lev = saved;

        let is_type_switch = tag_stmt.is_some_and(|s| self.is_type_switch_guard(s));
        let lb = self.expect(TokenKind::LBrace)?;
        let mut cases = Vec::new();

        while self.kind() != TokenKind::RBrace && self.kind() != TokenKind::Eof {
            let c_start = self.cur().start;
            let (is_default, list) = if self.kind() == TokenKind::Case {
                self.bump();

                let exprs = if is_type_switch { self.type_case_list()? } else { self.expr_list()? };

                (false, exprs)
            } else if self.kind() == TokenKind::Default {
                self.bump();
                (true, IdRange::EMPTY)
            } else {
                return Err(());
            };
            let colon = self.expect(TokenKind::Colon)?.start;
            let body = self.stmt_list_until(true)?;
            let end = self.arena.stmt_list(body).last().map_or(colon + 1, |&s| self.arena.stmt(s).span.end);

            cases.push(CaseClause { span: ByteSpan::new(c_start, end), list, is_default, colon, body });
        }

        let rb = self.expect(TokenKind::RBrace)?;

        self.expect_semi()?;

        let cases_range = self.arena.push_cases(&cases);
        let body = BlockStmt { lbrace: lb.start, rbrace: rb.start, stmts: IdRange::EMPTY };

        if is_type_switch {
            Ok(self.arena.alloc_stmt(ByteSpan::new(kw.start, rb.end), StmtKind::TypeSwitch { init, assign: tag_stmt.ok_or(())?, body, cases: cases_range }))
        } else {
            let tag = match tag_stmt {
                None => None,
                Some(s) => match self.arena.stmt(s).kind {
                    StmtKind::Expr(e) => Some(e),
                    _ => return Err(()),
                },
            };

            Ok(self.arena.alloc_stmt(ByteSpan::new(kw.start, rb.end), StmtKind::Switch { init, tag, body, cases: cases_range }))
        }
    }

    fn type_case_list(&mut self) -> Result<IdRange, ()> {
        let mut items = Vec::new();

        loop {
            items.push(self.parse_type()?);

            if self.kind() == TokenKind::Comma {
                self.bump();
            } else {
                break;
            }
        }

        Ok(self.arena.push_expr_list(&items))
    }

    fn is_type_switch_guard(&self, stmt: StmtId) -> bool {
        match self.arena.stmt(stmt).kind {
            StmtKind::Expr(e) => matches!(self.arena.expr(e).kind, ExprKind::TypeAssert { ty: None, .. }),
            StmtKind::Assign { rhs, tok: TokenKind::Define, .. } => {
                let list = self.arena.expr_list(rhs);

                list.len() == 1 && matches!(self.arena.expr(list[0]).kind, ExprKind::TypeAssert { ty: None, .. })
            }
            _ => false,
        }
    }

    fn select_stmt(&mut self) -> Result<StmtId, ()> {
        let kw = self.expect(TokenKind::Select)?;
        let lb = self.expect(TokenKind::LBrace)?;
        let mut comms = Vec::new();

        while self.kind() != TokenKind::RBrace && self.kind() != TokenKind::Eof {
            let c_start = self.cur().start;
            let comm = if self.kind() == TokenKind::Case {
                self.bump();
                Some(self.simple_stmt(false, false)?)
            } else if self.kind() == TokenKind::Default {
                self.bump();
                None
            } else {
                return Err(());
            };
            let colon = self.expect(TokenKind::Colon)?.start;
            let body = self.stmt_list_until(true)?;
            let end = self.arena.stmt_list(body).last().map_or(colon + 1, |&s| self.arena.stmt(s).span.end);

            comms.push(CommClause { span: ByteSpan::new(c_start, end), comm, colon, body });
        }

        let rb = self.expect(TokenKind::RBrace)?;

        self.expect_semi()?;

        let comms_range = self.arena.push_comms(&comms);
        let body = BlockStmt { lbrace: lb.start, rbrace: rb.start, stmts: IdRange::EMPTY };

        Ok(self.arena.alloc_stmt(ByteSpan::new(kw.start, rb.end), StmtKind::Select { body, comms: comms_range }))
    }

    fn for_stmt(&mut self) -> Result<StmtId, ()> {
        type RangeParts = (Option<ExprId>, Option<ExprId>, Option<TokenKind>, ExprId);

        let kw = self.expect(TokenKind::For)?;
        let saved = self.expr_lev;

        self.expr_lev = -1;

        let mut init = None;
        let mut cond = None;
        let mut post = None;
        let mut range_parts: Option<RangeParts> = None;

        if self.kind() != TokenKind::LBrace {
            if self.kind() == TokenKind::Semicolon {
                // `for ; cond; post`
                self.bump();

                if self.kind() != TokenKind::Semicolon {
                    cond = Some(self.expr()?);
                }

                self.expect(TokenKind::Semicolon)?;

                if self.kind() != TokenKind::LBrace {
                    post = Some(self.simple_stmt(false, false)?);
                }
            } else {
                let first = self.simple_stmt(false, true)?;

                if let StmtKind::Range { key, value, tok, x, .. } = self.arena.stmt(first).kind {
                    range_parts = Some((key, value, tok, x));
                } else if self.kind() == TokenKind::Semicolon {
                    self.bump();
                    init = Some(first);

                    if self.kind() != TokenKind::Semicolon {
                        cond = Some(self.expr()?);
                    }

                    self.expect(TokenKind::Semicolon)?;

                    if self.kind() != TokenKind::LBrace {
                        post = Some(self.simple_stmt(false, false)?);
                    }
                } else if let StmtKind::Expr(e) = self.arena.stmt(first).kind {
                    cond = Some(e);
                } else {
                    return Err(());
                }
            }
        }

        self.expr_lev = saved;

        let body = self.block_stmt()?;

        self.expect_semi()?;

        let span = ByteSpan::new(kw.start, body.rbrace + 1);

        if let Some((key, value, tok, x)) = range_parts {
            Ok(self.arena.alloc_stmt(span, StmtKind::Range { key, value, tok, x, body }))
        } else {
            Ok(self.arena.alloc_stmt(span, StmtKind::For { init, cond, post, body }))
        }
    }

    fn expr_list(&mut self) -> Result<IdRange, ()> {
        let mut items = vec![self.expr()?];

        while self.kind() == TokenKind::Comma {
            self.bump();
            items.push(self.expr()?);
        }

        Ok(self.arena.push_expr_list(&items))
    }

    fn expr(&mut self) -> Result<ExprId, ()> {
        self.binary_expr(1)
    }

    fn binary_expr(&mut self, min_prec: u8) -> Result<ExprId, ()> {
        self.enter()?;

        let Ok(mut lhs) = self.unary_expr() else {
            self.leave();
            return Err(());
        };

        let mut chain_len = 0usize;

        loop {
            let prec = self.kind().precedence();

            if prec < min_prec {
                break;
            }

            chain_len += 1;

            if chain_len > usize::from(MAX_DEPTH) {
                self.leave();

                return Err(());
            }

            let op = self.bump();
            let Ok(rhs) = self.binary_expr(prec + 1) else {
                self.leave();
                return Err(());
            };
            let span = ByteSpan::new(self.arena.expr(lhs).span.start, self.arena.expr(rhs).span.end);

            lhs = self.arena.alloc_expr(span, ExprKind::Binary { x: lhs, op: op.kind, op_pos: op.start, y: rhs });
        }

        self.leave();

        Ok(lhs)
    }

    fn unary_expr(&mut self) -> Result<ExprId, ()> {
        self.enter()?;
        let res = self.unary_expr_inner();
        self.leave();

        res
    }

    fn unary_expr_inner(&mut self) -> Result<ExprId, ()> {
        match self.kind() {
            TokenKind::Add | TokenKind::Sub | TokenKind::Not | TokenKind::Xor | TokenKind::And | TokenKind::Tilde => {
                let op = self.bump();
                let x = self.unary_expr()?;
                let span = ByteSpan::new(op.start, self.arena.expr(x).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::Unary { op: op.kind, x }))
            }
            TokenKind::Mul => {
                let op = self.bump();
                let x = self.unary_expr()?;
                let span = ByteSpan::new(op.start, self.arena.expr(x).span.end);

                Ok(self.arena.alloc_expr(span, ExprKind::Star { x }))
            }
            TokenKind::Arrow => {
                let op = self.bump();

                if self.kind() == TokenKind::Chan {
                    // `<-chan T` type expression
                    self.bump();

                    let value = self.parse_type()?;
                    let span = ByteSpan::new(op.start, self.arena.expr(value).span.end);

                    Ok(self.arena.alloc_expr(span, ExprKind::ChanType { dir: ChanDir::Recv, value }))
                } else {
                    let x = self.unary_expr()?;
                    let span = ByteSpan::new(op.start, self.arena.expr(x).span.end);

                    Ok(self.arena.alloc_expr(span, ExprKind::Unary { op: TokenKind::Arrow, x }))
                }
            }
            _ => self.primary_expr(),
        }
    }

    fn primary_expr(&mut self) -> Result<ExprId, ()> {
        let mut x = self.operand()?;

        loop {
            match self.kind() {
                TokenKind::Period => {
                    self.bump();

                    if self.kind() == TokenKind::LParen {
                        self.bump();

                        let ty = if self.kind() == TokenKind::Type {
                            self.bump();
                            None
                        } else {
                            Some(self.parse_type()?)
                        };
                        let rp = self.expect(TokenKind::RParen)?;
                        let span = ByteSpan::new(self.arena.expr(x).span.start, rp.end);

                        x = self.arena.alloc_expr(span, ExprKind::TypeAssert { x, ty });
                    } else {
                        let sel = self.ident()?;
                        let span = ByteSpan::new(self.arena.expr(x).span.start, sel.span.end);

                        x = self.arena.alloc_expr(span, ExprKind::Selector { x, sel });
                    }
                }
                TokenKind::LBrack => {
                    x = self.index_or_slice(x)?;
                }
                TokenKind::LParen => {
                    x = self.call_expr(x)?;
                }
                TokenKind::LBrace if self.can_start_composite_lit(x) => {
                    x = self.composite_lit(Some(x))?;
                }
                _ => break,
            }
        }

        Ok(x)
    }

    fn can_start_composite_lit(&self, ty: ExprId) -> bool {
        match self.arena.expr(ty).kind {
            ExprKind::Ident(_) | ExprKind::Selector { .. } | ExprKind::Index { .. } | ExprKind::IndexList { .. } => self.expr_lev >= 0,
            ExprKind::ArrayType { .. } | ExprKind::StructType { .. } | ExprKind::MapType { .. } => true,
            _ => false,
        }
    }

    fn operand(&mut self) -> Result<ExprId, ()> {
        match self.kind() {
            TokenKind::Ident => {
                let id = self.ident()?;

                Ok(self.arena.alloc_expr(id.span, ExprKind::Ident(id)))
            }
            TokenKind::Int | TokenKind::Float | TokenKind::Imag | TokenKind::Char | TokenKind::String => {
                let tok = self.bump();

                Ok(self.arena.alloc_expr(ByteSpan::new(tok.start, tok.end), ExprKind::BasicLit { kind: tok.kind }))
            }
            TokenKind::LParen => {
                let lp = self.bump();
                let saved = self.expr_lev;

                self.expr_lev = self.expr_lev.max(0) + 1;

                let x = self.expr();

                self.expr_lev = saved;

                let x = x?;
                let rp = self.expect(TokenKind::RParen)?;

                Ok(self.arena.alloc_expr(ByteSpan::new(lp.start, rp.end), ExprKind::Paren { x }))
            }
            TokenKind::Func => {
                let kw = self.bump();
                let sig = self.func_sig(false)?;

                if self.kind() == TokenKind::LBrace {
                    let saved = self.expr_lev;

                    self.expr_lev = 0;

                    let body = self.block_stmt();

                    self.expr_lev = saved;

                    let body = body?;

                    Ok(self.arena.alloc_expr(ByteSpan::new(kw.start, body.rbrace + 1), ExprKind::FuncLit { sig, body }))
                } else {
                    let end = self.prev_end();

                    Ok(self.arena.alloc_expr(ByteSpan::new(kw.start, end), ExprKind::FuncType(sig)))
                }
            }
            TokenKind::LBrack | TokenKind::Struct | TokenKind::Map | TokenKind::Chan | TokenKind::Interface => self.parse_type(),
            _ => Err(()),
        }
    }

    fn index_or_slice(&mut self, x: ExprId) -> Result<ExprId, ()> {
        let lb = self.expect(TokenKind::LBrack)?;
        let saved = self.expr_lev;

        self.expr_lev = self.expr_lev.max(0) + 1;

        let res = self.index_or_slice_inner(x, lb.start);

        self.expr_lev = saved;
        res
    }

    fn index_or_slice_inner(&mut self, x: ExprId, lbrack: u32) -> Result<ExprId, ()> {
        let start = self.arena.expr(x).span.start;

        if self.kind() == TokenKind::Colon {
            return self.finish_slice(x, lbrack, None);
        }

        let first = self.expr()?;

        if self.kind() == TokenKind::Colon {
            return self.finish_slice(x, lbrack, Some(first));
        }

        if self.kind() == TokenKind::Comma {
            let mut indices = vec![first];

            while self.kind() == TokenKind::Comma {
                self.bump();

                if self.kind() == TokenKind::RBrack {
                    break;
                }

                indices.push(self.expr()?);
            }

            let rb = self.expect(TokenKind::RBrack)?;
            let range = self.arena.push_expr_list(&indices);

            return Ok(self.arena.alloc_expr(ByteSpan::new(start, rb.end), ExprKind::IndexList { x, indices: range, lbrack, rbrack: rb.start }));
        }

        let rb = self.expect(TokenKind::RBrack)?;

        Ok(self.arena.alloc_expr(ByteSpan::new(start, rb.end), ExprKind::Index { x, index: first, lbrack, rbrack: rb.start }))
    }

    fn finish_slice(&mut self, x: ExprId, lbrack: u32, low: Option<ExprId>) -> Result<ExprId, ()> {
        let start = self.arena.expr(x).span.start;

        self.expect(TokenKind::Colon)?;

        let high = if matches!(self.kind(), TokenKind::Colon | TokenKind::RBrack) { None } else { Some(self.expr()?) };
        let (slice3, max) = if self.kind() == TokenKind::Colon {
            self.bump();
            (true, Some(self.expr()?))
        } else {
            (false, None)
        };
        let rb = self.expect(TokenKind::RBrack)?;

        Ok(self.arena.alloc_expr(ByteSpan::new(start, rb.end), ExprKind::Slice { x, low, high, max, slice3, lbrack, rbrack: rb.start }))
    }

    fn call_expr(&mut self, fun: ExprId) -> Result<ExprId, ()> {
        let lp = self.expect(TokenKind::LParen)?;
        let saved = self.expr_lev;

        self.expr_lev = self.expr_lev.max(0) + 1;

        let mut args = Vec::new();
        let mut ellipsis = None;

        while self.kind() != TokenKind::RParen && self.kind() != TokenKind::Eof {
            let Ok(arg) = self.expr() else {
                self.expr_lev = saved;
                return Err(());
            };

            args.push(arg);

            if self.kind() == TokenKind::Ellipsis {
                ellipsis = Some(self.bump().start);

                if self.kind() == TokenKind::Comma {
                    self.bump();
                }

                break;
            }

            if self.kind() == TokenKind::Comma {
                self.bump();
            } else {
                break;
            }
        }

        self.expr_lev = saved;

        let rp = self.expect(TokenKind::RParen)?;
        let range = self.arena.push_expr_list(&args);
        let span = ByteSpan::new(self.arena.expr(fun).span.start, rp.end);

        Ok(self.arena.alloc_expr(span, ExprKind::Call { fun, lparen: lp.start, rparen: rp.start, args: range, ellipsis }))
    }

    fn composite_lit(&mut self, ty: Option<ExprId>) -> Result<ExprId, ()> {
        self.enter()?;
        let res = self.composite_lit_inner(ty);
        self.leave();

        res
    }

    fn composite_lit_inner(&mut self, ty: Option<ExprId>) -> Result<ExprId, ()> {
        let lb = self.expect(TokenKind::LBrace)?;
        let saved = self.expr_lev;

        self.expr_lev = self.expr_lev.max(0) + 1;

        let mut elts = Vec::new();

        while self.kind() != TokenKind::RBrace && self.kind() != TokenKind::Eof {
            let Ok(elt) = self.lit_element() else {
                self.expr_lev = saved;
                return Err(());
            };

            elts.push(elt);

            if self.kind() == TokenKind::Comma {
                self.bump();
            } else {
                break;
            }
        }

        self.expr_lev = saved;

        let rb = self.expect(TokenKind::RBrace)?;
        let range = self.arena.push_expr_list(&elts);
        let start = ty.map_or(lb.start, |t| self.arena.expr(t).span.start);

        Ok(self.arena.alloc_expr(ByteSpan::new(start, rb.end), ExprKind::CompositeLit { ty, lbrace: lb.start, rbrace: rb.start, elts: range }))
    }

    fn lit_element(&mut self) -> Result<ExprId, ()> {
        let key_or_val = if self.kind() == TokenKind::LBrace { self.composite_lit(None)? } else { self.expr()? };

        if self.kind() == TokenKind::Colon {
            self.bump();
            let value = if self.kind() == TokenKind::LBrace { self.composite_lit(None)? } else { self.expr()? };
            let span = ByteSpan::new(self.arena.expr(key_or_val).span.start, self.arena.expr(value).span.end);

            return Ok(self.arena.alloc_expr(span, ExprKind::KeyValue { key: key_or_val, value }));
        }

        Ok(key_or_val)
    }
}

fn spec_end(spec: &Spec) -> u32 {
    match spec {
        Spec::Import(s) => s.span.end,
        Spec::Value(s) => s.span.end,
        Spec::Type(s) => s.span.end,
    }
}
