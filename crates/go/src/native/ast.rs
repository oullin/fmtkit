//! Compact flat-arena AST for Go source files.
//!
//! All nodes live in contiguous `Vec`s inside [`Arena`], indexed by `u32` IDs
//! (`ExprId`, `StmtId`, `DeclId`, etc.) and half-open index ranges [`SpanRange`].
//! Reusing one `Arena` per Rayon worker eliminates per-node heap allocations.

use super::lexer::{Comment, LineTable, Token, TokenKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteSpan {
    pub start: u32,
    pub end: u32,
}

impl ByteSpan {
    pub(crate) const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }
}

/// Half-open slice `[start..end)` into an arena list buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct IdRange {
    pub start: u32,
    pub len: u32,
}

impl IdRange {
    pub(crate) const EMPTY: Self = Self { start: 0, len: 0 };

    pub(crate) const fn is_empty(self) -> bool {
        self.len == 0
    }

    pub(crate) const fn as_range(self) -> std::ops::Range<usize> {
        let s = self.start as usize;
        s..(s + self.len as usize)
    }
}

pub(crate) type ExprId = u32;
pub(crate) type StmtId = u32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ident {
    pub span: ByteSpan,
}

impl Ident {
    pub(crate) fn text(self, src: &str) -> &str {
        &src[self.span.start as usize..self.span.end as usize]
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct File {
    pub package_pos: u32,
    pub package_name: Ident,
    pub decls: IdRange,
    pub imports: IdRange, // indices into `arena.import_specs`
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Decl {
    pub span: ByteSpan,
    pub doc_start: Option<u32>,
    pub kind: DeclKind,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum DeclKind {
    Gen(GenDecl),
    Func(FuncDecl),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GenKind {
    Import,
    Const,
    Type,
    Var,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GenDecl {
    pub kind: GenKind,
    pub lparen: Option<u32>,
    pub rparen: Option<u32>,
    pub specs: IdRange, // into `arena.specs`
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Spec {
    Import(ImportSpec),
    Value(ValueSpec),
    Type(TypeSpec),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ImportSpec {
    pub span: ByteSpan,
    pub name: Option<Ident>,
    pub path: ByteSpan,
    /// Trailing inline comment on the same line, if any.
    pub comment: Option<ByteSpan>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ValueSpec {
    pub span: ByteSpan,
    pub names: IdRange, // into `arena.idents`
    pub ty: Option<ExprId>,
    pub values: IdRange, // into `arena.expr_lists`
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TypeSpec {
    pub span: ByteSpan,
    pub name: Ident,
    pub type_params: Option<FieldList>,
    pub assign: Option<u32>,
    pub ty: ExprId,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FuncDecl {
    pub func_pos: u32,
    pub recv: Option<FieldList>,
    pub name: Ident,
    pub sig: FuncType,
    pub body: Option<BlockStmt>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FuncType {
    pub type_params: Option<FieldList>,
    pub params: FieldList,
    pub results: Option<FieldList>,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FieldList {
    pub open: Option<u32>,
    pub close: Option<u32>,
    pub fields: IdRange, // into `arena.fields`
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Field {
    pub span: ByteSpan,
    pub names: IdRange, // into `arena.idents`
    pub ty: ExprId,
    pub tag: Option<ByteSpan>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct BlockStmt {
    pub lbrace: u32,
    pub rbrace: u32,
    pub stmts: IdRange, // into `arena.stmt_lists`
}

impl BlockStmt {
    pub(crate) const fn span(self) -> ByteSpan {
        ByteSpan::new(self.lbrace, self.rbrace + 1)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Stmt {
    pub span: ByteSpan,
    pub kind: StmtKind,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum StmtKind {
    Empty,
    Decl(GenDecl),
    Labeled {
        label: Ident,
        stmt: StmtId,
    },
    Expr(ExprId),
    Send {
        chan: ExprId,
        value: ExprId,
    },
    IncDec {
        x: ExprId,
        tok: TokenKind,
        tok_pos: u32,
    },
    Assign {
        lhs: IdRange, // expr_lists
        tok: TokenKind,
        rhs: IdRange, // expr_lists
    },
    Go(ExprId),
    Defer(ExprId),
    Return {
        results: IdRange, // expr_lists
    },
    Branch {
        tok: TokenKind,
        label: Option<Ident>,
    },
    Block(BlockStmt),
    If {
        init: Option<StmtId>,
        cond: ExprId,
        body: BlockStmt,
        else_stmt: Option<StmtId>,
    },
    Switch {
        init: Option<StmtId>,
        tag: Option<ExprId>,
        body: BlockStmt,
        cases: IdRange, // into `arena.cases`
    },
    TypeSwitch {
        init: Option<StmtId>,
        assign: StmtId,
        body: BlockStmt,
        cases: IdRange, // into `arena.cases`
    },
    Select {
        body: BlockStmt,
        comms: IdRange, // into `arena.comms`
    },
    For {
        init: Option<StmtId>,
        cond: Option<ExprId>,
        post: Option<StmtId>,
        body: BlockStmt,
    },
    Range {
        key: Option<ExprId>,
        value: Option<ExprId>,
        tok: Option<TokenKind>, // Assign or Define
        x: ExprId,
        body: BlockStmt,
    },
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CaseClause {
    pub span: ByteSpan,
    pub list: IdRange, // expr_lists; empty => `default:`
    pub is_default: bool,
    pub colon: u32,
    pub body: IdRange, // stmt_lists
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct CommClause {
    pub span: ByteSpan,
    pub comm: Option<StmtId>, // None => `default:`
    pub colon: u32,
    pub body: IdRange, // stmt_lists
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Expr {
    pub span: ByteSpan,
    pub kind: ExprKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChanDir {
    Both,
    Send,
    Recv,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ExprKind {
    Ident(Ident),
    BasicLit {
        kind: TokenKind,
    },
    FuncLit {
        sig: FuncType,
        body: BlockStmt,
    },
    CompositeLit {
        ty: Option<ExprId>,
        lbrace: u32,
        rbrace: u32,
        elts: IdRange, // expr_lists
    },
    Paren {
        x: ExprId,
    },
    Selector {
        x: ExprId,
        sel: Ident,
    },
    Index {
        x: ExprId,
        index: ExprId,
        lbrack: u32,
        rbrack: u32,
    },
    IndexList {
        x: ExprId,
        indices: IdRange, // expr_lists
        lbrack: u32,
        rbrack: u32,
    },
    Slice {
        x: ExprId,
        low: Option<ExprId>,
        high: Option<ExprId>,
        max: Option<ExprId>,
        slice3: bool,
        lbrack: u32,
        rbrack: u32,
    },
    TypeAssert {
        x: ExprId,
        ty: Option<ExprId>, // None => `.(type)`
    },
    Call {
        fun: ExprId,
        lparen: u32,
        rparen: u32,
        args: IdRange, // expr_lists
        ellipsis: Option<u32>,
    },
    Star {
        x: ExprId,
    },
    Unary {
        op: TokenKind,
        x: ExprId,
    },
    Binary {
        x: ExprId,
        op: TokenKind,
        op_pos: u32,
        y: ExprId,
    },
    KeyValue {
        key: ExprId,
        value: ExprId,
    },
    Ellipsis {
        elt: Option<ExprId>,
    },
    // Type expressions
    ArrayType {
        len: Option<ExprId>, // None => slice `[]T`; Ellipsis => `[...]T`
        elt: ExprId,
    },
    StructType {
        lbrace: u32,
        rbrace: u32,
        fields: FieldList,
    },
    FuncType(FuncType),
    InterfaceType {
        lbrace: u32,
        rbrace: u32,
        methods: FieldList,
    },
    MapType {
        key: ExprId,
        value: ExprId,
    },
    ChanType {
        dir: ChanDir,
        value: ExprId,
    },
}

/// Reusable per-worker flat arena holding tokens, comments, line table, and AST nodes.
#[derive(Default)]
pub(crate) struct Arena {
    pub tokens: Vec<Token>,
    pub comments: Vec<Comment>,
    pub lines: LineTable,

    pub decls: Vec<Decl>,
    pub specs: Vec<Spec>,
    pub import_specs: Vec<ImportSpec>,
    pub fields: Vec<Field>,
    pub idents: Vec<Ident>,
    pub stmts: Vec<Stmt>,
    pub stmt_lists: Vec<StmtId>,
    pub exprs: Vec<Expr>,
    pub expr_lists: Vec<ExprId>,
    pub cases: Vec<CaseClause>,
    pub comms: Vec<CommClause>,
}

impl Arena {
    pub(crate) fn clear(&mut self) {
        self.tokens.clear();
        self.comments.clear();
        self.lines.clear();
        self.decls.clear();
        self.specs.clear();
        self.import_specs.clear();
        self.fields.clear();
        self.idents.clear();
        self.stmts.clear();
        self.stmt_lists.clear();
        self.exprs.clear();
        self.expr_lists.clear();
        self.cases.clear();
        self.comms.clear();
    }

    pub(crate) fn alloc_expr(&mut self, span: ByteSpan, kind: ExprKind) -> ExprId {
        let id = u32::try_from(self.exprs.len()).unwrap_or(u32::MAX);

        self.exprs.push(Expr { span, kind });

        id
    }

    pub(crate) fn alloc_stmt(&mut self, span: ByteSpan, kind: StmtKind) -> StmtId {
        let id = u32::try_from(self.stmts.len()).unwrap_or(u32::MAX);

        self.stmts.push(Stmt { span, kind });

        id
    }

    pub(crate) fn push_expr_list(&mut self, items: &[ExprId]) -> IdRange {
        let start = u32::try_from(self.expr_lists.len()).unwrap_or(u32::MAX);

        self.expr_lists.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_stmt_list(&mut self, items: &[StmtId]) -> IdRange {
        let start = u32::try_from(self.stmt_lists.len()).unwrap_or(u32::MAX);

        self.stmt_lists.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_idents(&mut self, items: &[Ident]) -> IdRange {
        let start = u32::try_from(self.idents.len()).unwrap_or(u32::MAX);

        self.idents.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_fields(&mut self, items: &[Field]) -> IdRange {
        let start = u32::try_from(self.fields.len()).unwrap_or(u32::MAX);

        self.fields.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_specs(&mut self, items: &[Spec]) -> IdRange {
        let start = u32::try_from(self.specs.len()).unwrap_or(u32::MAX);

        self.specs.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_cases(&mut self, items: &[CaseClause]) -> IdRange {
        let start = u32::try_from(self.cases.len()).unwrap_or(u32::MAX);

        self.cases.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn push_comms(&mut self, items: &[CommClause]) -> IdRange {
        let start = u32::try_from(self.comms.len()).unwrap_or(u32::MAX);

        self.comms.extend_from_slice(items);

        IdRange { start, len: u32::try_from(items.len()).unwrap_or(u32::MAX) }
    }

    pub(crate) fn expr(&self, id: ExprId) -> &Expr {
        &self.exprs[id as usize]
    }

    pub(crate) fn stmt(&self, id: StmtId) -> &Stmt {
        &self.stmts[id as usize]
    }

    pub(crate) fn expr_list(&self, range: IdRange) -> &[ExprId] {
        &self.expr_lists[range.as_range()]
    }

    pub(crate) fn stmt_list(&self, range: IdRange) -> &[StmtId] {
        &self.stmt_lists[range.as_range()]
    }

    pub(crate) fn ident_list(&self, range: IdRange) -> &[Ident] {
        &self.idents[range.as_range()]
    }

    pub(crate) fn field_list(&self, range: IdRange) -> &[Field] {
        &self.fields[range.as_range()]
    }

    pub(crate) fn spec_list(&self, range: IdRange) -> &[Spec] {
        &self.specs[range.as_range()]
    }

    pub(crate) fn case_list(&self, range: IdRange) -> &[CaseClause] {
        &self.cases[range.as_range()]
    }

    pub(crate) fn comm_list(&self, range: IdRange) -> &[CommClause] {
        &self.comms[range.as_range()]
    }

    pub(crate) fn unparen(&self, mut id: ExprId) -> ExprId {
        while let ExprKind::Paren { x } = self.expr(id).kind {
            id = x;
        }

        id
    }
}
