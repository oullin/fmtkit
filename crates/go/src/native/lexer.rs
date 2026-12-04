//! Flat-arena Go lexer with automatic semicolon insertion and byte-offset line table.
//!
//! Matches `go/scanner` tokenization rules so downstream passes (`parser`,
//! `spacing`, `naming`, `lint`, `complexity`, `gofmt`) see identical token
//! boundaries, line numbers, and comment spans.

/// A single Go token with UTF-8 byte offsets in the source slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub start: u32,
    pub end: u32,
    /// True when this semicolon was automatically inserted at a newline or EOF.
    pub implicit: bool,
}

/// A Go comment (`//...` or `/*...*/`) with exact byte offsets in the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Comment {
    pub start: u32,
    pub end: u32,
    pub is_line: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenKind {
    // Literals & identifiers
    Ident,
    Int,
    Float,
    Imag,
    Char,
    String,

    // Keywords
    Break,
    Case,
    Chan,
    Const,
    Continue,
    Default,
    Defer,
    Else,
    Fallthrough,
    For,
    Func,
    Go,
    Goto,
    If,
    Import,
    Interface,
    Map,
    Package,
    Range,
    Return,
    Select,
    Struct,
    Switch,
    Type,
    Var,

    // Operators & delimiters
    Add,          // +
    Sub,          // -
    Mul,          // *
    Quo,          // /
    Rem,          // %
    And,          // &
    Or,           // |
    Xor,          // ^
    Shl,          // <<
    Shr,          // >>
    AndNot,       // &^
    AddAssign,    // +=
    SubAssign,    // -=
    MulAssign,    // *=
    QuoAssign,    // /=
    RemAssign,    // %=
    AndAssign,    // &=
    OrAssign,     // |=
    XorAssign,    // ^=
    ShlAssign,    // <<=
    ShrAssign,    // >>=
    AndNotAssign, // &^=
    LAnd,         // &&
    LOr,          // ||
    Arrow,        // <-
    Inc,          // ++
    Dec,          // --
    Eql,          // ==
    Lss,          // <
    Gtr,          // >
    Assign,       // =
    Not,          // !
    Neq,          // !=
    Leq,          // <=
    Geq,          // >=
    Define,       // :=
    Ellipsis,     // ...
    LParen,       // (
    LBrack,       // [
    LBrace,       // {
    Comma,        // ,
    Period,       // .
    RParen,       // )
    RBrack,       // ]
    RBrace,       // }
    Semicolon,    // ;
    Colon,        // :
    Tilde,        // ~

    Eof,
}

impl TokenKind {
    /// Precedence of binary operators (matches `go/token.Token.Precedence`).
    pub(crate) const fn precedence(self) -> u8 {
        match self {
            Self::LOr => 1,
            Self::LAnd => 2,
            Self::Eql | Self::Neq | Self::Lss | Self::Leq | Self::Gtr | Self::Geq => 3,
            Self::Add | Self::Sub | Self::Or | Self::Xor => 4,
            Self::Mul | Self::Quo | Self::Rem | Self::Shl | Self::Shr | Self::And | Self::AndNot => 5,
            _ => 0,
        }
    }

    pub(crate) const fn is_assign_op(self) -> bool {
        matches!(
            self,
            Self::Assign
                | Self::Define
                | Self::AddAssign
                | Self::SubAssign
                | Self::MulAssign
                | Self::QuoAssign
                | Self::RemAssign
                | Self::AndAssign
                | Self::OrAssign
                | Self::XorAssign
                | Self::ShlAssign
                | Self::ShrAssign
                | Self::AndNotAssign
        )
    }

    /// Whether a newline immediately after this token triggers automatic semicolon insertion.
    const fn inserts_semi(self) -> bool {
        matches!(
            self,
            Self::Ident
                | Self::Int
                | Self::Float
                | Self::Imag
                | Self::Char
                | Self::String
                | Self::Break
                | Self::Continue
                | Self::Fallthrough
                | Self::Return
                | Self::Inc
                | Self::Dec
                | Self::RParen
                | Self::RBrack
                | Self::RBrace
        )
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Break => "break",
            Self::Case => "case",
            Self::Chan => "chan",
            Self::Const => "const",
            Self::Continue => "continue",
            Self::Default => "default",
            Self::Defer => "defer",
            Self::Else => "else",
            Self::Fallthrough => "fallthrough",
            Self::For => "for",
            Self::Func => "func",
            Self::Go => "go",
            Self::Goto => "goto",
            Self::If => "if",
            Self::Import => "import",
            Self::Interface => "interface",
            Self::Map => "map",
            Self::Package => "package",
            Self::Range => "range",
            Self::Return => "return",
            Self::Select => "select",
            Self::Struct => "struct",
            Self::Switch => "switch",
            Self::Type => "type",
            Self::Var => "var",
            Self::Add => "+",
            Self::Sub => "-",
            Self::Mul => "*",
            Self::Quo => "/",
            Self::Rem => "%",
            Self::And => "&",
            Self::Or => "|",
            Self::Xor => "^",
            Self::Shl => "<<",
            Self::Shr => ">>",
            Self::AndNot => "&^",
            Self::AddAssign => "+=",
            Self::SubAssign => "-=",
            Self::MulAssign => "*=",
            Self::QuoAssign => "/=",
            Self::RemAssign => "%=",
            Self::AndAssign => "&=",
            Self::OrAssign => "|=",
            Self::XorAssign => "^=",
            Self::ShlAssign => "<<=",
            Self::ShrAssign => ">>=",
            Self::AndNotAssign => "&^=",
            Self::LAnd => "&&",
            Self::LOr => "||",
            Self::Arrow => "<-",
            Self::Inc => "++",
            Self::Dec => "--",
            Self::Eql => "==",
            Self::Lss => "<",
            Self::Gtr => ">",
            Self::Assign => "=",
            Self::Not => "!",
            Self::Neq => "!=",
            Self::Leq => "<=",
            Self::Geq => ">=",
            Self::Define => ":=",
            Self::Ellipsis => "...",
            Self::LParen => "(",
            Self::LBrack => "[",
            Self::LBrace => "{",
            Self::Comma => ",",
            Self::Period => ".",
            Self::RParen => ")",
            Self::RBrack => "]",
            Self::RBrace => "}",
            Self::Semicolon => ";",
            Self::Colon => ":",
            Self::Tilde => "~",
            Self::Ident | Self::Int | Self::Float | Self::Imag | Self::Char | Self::String | Self::Eof => "",
        }
    }
}

/// 1-based line and byte-column index matching `go/token.File`.
#[derive(Debug, Default)]
pub(crate) struct LineTable {
    /// Byte offset of the start of each line (`starts[0] == 0` is line 1).
    pub starts: Vec<u32>,
    pub src_len: u32,
    /// Maximum byte length of any single line (for instant `go/line-length` skip).
    pub max_line_bytes: u32,
}

impl LineTable {
    pub(crate) fn clear(&mut self) {
        self.starts.clear();
        self.src_len = 0;
        self.max_line_bytes = 0;
    }

    #[inline]
    pub(crate) fn push_newline(&mut self, nl_pos: usize) {
        let prev = self.starts.last().copied().unwrap_or(0);
        let nl = to_u32(nl_pos);
        let len = nl.saturating_sub(prev);

        if len > self.max_line_bytes {
            self.max_line_bytes = len;
        }

        self.starts.push(nl + 1);
    }

    #[inline]
    pub(crate) fn finish(&mut self, total_len: usize) {
        let total = to_u32(total_len);
        let prev = self.starts.last().copied().unwrap_or(0);
        let len = total.saturating_sub(prev);

        if len > self.max_line_bytes {
            self.max_line_bytes = len;
        }

        self.src_len = total;
    }

    /// 1-based line number of byte `offset`.
    #[inline]
    pub(crate) fn line(&self, offset: u32) -> u32 {
        let idx = self.starts.partition_point(|&start| start <= offset);

        u32::try_from(idx.max(1)).unwrap_or(u32::MAX)
    }

    /// 1-based line number of byte `offset`, accelerated with a caller-owned
    /// cursor hint `hint` (0-based line index) for monotonic traversals.
    #[inline]
    pub(crate) fn line_hint(&self, offset: u32, hint: &mut usize) -> u32 {
        let starts = &self.starts;
        let i = *hint;

        if i < starts.len() && starts[i] <= offset {
            if i + 1 >= starts.len() || offset < starts[i + 1] {
                return u32::try_from(i + 1).unwrap_or(u32::MAX);
            }

            if i + 2 >= starts.len() || offset < starts[i + 2] {
                *hint = i + 1;

                return u32::try_from(i + 2).unwrap_or(u32::MAX);
            }

            // Short forward scan up to 4 lines before binary search
            let limit = (i + 6).min(starts.len());
            let mut j = i + 2;

            while j < limit && starts[j] <= offset {
                j += 1;
            }

            if j < limit || j == starts.len() {
                *hint = j - 1;

                return u32::try_from(j).unwrap_or(u32::MAX);
            }
        }

        let idx = starts.partition_point(|&start| start <= offset);
        let line_idx = idx.saturating_sub(1);

        *hint = line_idx;

        u32::try_from(idx.max(1)).unwrap_or(u32::MAX)
    }

    /// 1-based `(line, byte_column)` of byte `offset`, matching `go/token.File.Position`.
    pub(crate) fn line_col(&self, offset: u32) -> (u32, u32) {
        let idx = self.starts.partition_point(|&start| start <= offset);
        let line_idx = idx.saturating_sub(1);
        let start = self.starts.get(line_idx).copied().unwrap_or(0);
        let line = u32::try_from(line_idx + 1).unwrap_or(u32::MAX);
        let col = offset.saturating_sub(start).saturating_add(1);

        (line, col)
    }

    /// Byte offset where 1-based `line` starts, matching `spacing.fileContext.lineStartOffset`.
    pub(crate) fn line_start_offset(&self, line: u32) -> usize {
        if line <= 1 {
            return 0;
        }

        let idx = (line - 1) as usize;

        if idx >= self.starts.len() {
            return self.src_len as usize;
        }

        self.starts[idx] as usize
    }
}

/// Lex `src` into `tokens`, `comments`, and `lines` in a single pass. Returns
/// `Err(())` on any lexical error, CR, BOM, or `//line` / `/*line` directive
/// (so the caller falls back to `fmtkit-go-helper`).
pub(crate) fn lex(src: &str, tokens: &mut Vec<Token>, comments: &mut Vec<Comment>, lines: &mut LineTable) -> Result<(), ()> {
    let bytes = src.as_bytes();

    if bytes.len() > (u32::MAX as usize) - 16 {
        return Err(());
    }

    if bytes.starts_with(b"\xEF\xBB\xBF") {
        return Err(());
    }

    tokens.clear();
    comments.clear();
    lines.clear();
    lines.starts.push(0);

    let est_tokens = bytes.len() / 4 + 16;

    if tokens.capacity() < est_tokens {
        tokens.reserve(est_tokens - tokens.len());
    }

    let mut pos = 0usize;
    let mut insert_semi = false;

    while pos < bytes.len() {
        let b = bytes[pos];

        // Skip whitespace
        if b == b' ' || b == b'\t' {
            pos += 1;

            continue;
        }

        if b == b'\r' {
            return Err(());
        }

        if b == b'\n' {
            lines.push_newline(pos);

            if insert_semi {
                let off = to_u32(pos);

                tokens.push(Token { kind: TokenKind::Semicolon, start: off, end: off, implicit: true });
                insert_semi = false;
            }

            pos += 1;

            continue;
        }

        // Comments
        if b == b'/' && pos + 1 < bytes.len() {
            let next = bytes[pos + 1];

            if next == b'/' {
                let start = pos;

                pos += 2;

                while pos < bytes.len() && bytes[pos] != b'\n' {
                    if bytes[pos] == b'\r' {
                        return Err(());
                    }

                    pos += 1;
                }

                // Bail on //line directives (changes logical line numbers in go/token).
                if bytes[start..pos].starts_with(b"//line ") && (start == 0 || bytes[start - 1] == b'\n') {
                    return Err(());
                }

                comments.push(Comment { start: to_u32(start), end: to_u32(pos), is_line: true });

                continue;
            }

            if next == b'*' {
                let start = pos;
                let mut has_nl = false;

                pos += 2;

                let mut closed = false;

                while pos + 1 < bytes.len() {
                    let cb = bytes[pos];

                    if cb == b'\r' {
                        return Err(());
                    }

                    if cb == b'\n' {
                        lines.push_newline(pos);
                        has_nl = true;
                    } else if cb == b'*' && bytes[pos + 1] == b'/' {
                        pos += 2;
                        closed = true;

                        break;
                    }

                    pos += 1;
                }

                if !closed {
                    return Err(());
                }

                if bytes[start..pos].starts_with(b"/*line ") {
                    return Err(());
                }

                comments.push(Comment { start: to_u32(start), end: to_u32(pos), is_line: false });

                if has_nl && insert_semi {
                    let off = to_u32(pos);

                    tokens.push(Token { kind: TokenKind::Semicolon, start: off, end: off, implicit: true });
                    insert_semi = false;
                }

                continue;
            }
        }

        // Identifiers & keywords
        if is_ident_start(bytes, pos) {
            let start = pos;

            pos = scan_ident(src, pos);

            if pos == start {
                return Err(());
            }

            let kind = keyword(&src[start..pos]);

            tokens.push(Token { kind, start: to_u32(start), end: to_u32(pos), implicit: false });
            insert_semi = kind.inserts_semi();

            continue;
        }

        // Numbers (including `.5` float)
        if b.is_ascii_digit() || (b == b'.' && pos + 1 < bytes.len() && bytes[pos + 1].is_ascii_digit()) {
            let start = pos;
            let (kind, end) = scan_number(bytes, pos)?;

            pos = end;
            tokens.push(Token { kind, start: to_u32(start), end: to_u32(pos), implicit: false });
            insert_semi = true;

            continue;
        }

        // String & rune literals
        if b == b'"' {
            let start = pos;

            pos = scan_string(bytes, pos)?;
            tokens.push(Token { kind: TokenKind::String, start: to_u32(start), end: to_u32(pos), implicit: false });
            insert_semi = true;

            continue;
        }

        if b == b'`' {
            let start = pos;

            pos = scan_raw_string(bytes, pos, lines)?;
            tokens.push(Token { kind: TokenKind::String, start: to_u32(start), end: to_u32(pos), implicit: false });
            insert_semi = true;

            continue;
        }

        if b == b'\'' {
            let start = pos;

            pos = scan_rune(bytes, pos)?;
            tokens.push(Token { kind: TokenKind::Char, start: to_u32(start), end: to_u32(pos), implicit: false });
            insert_semi = true;

            continue;
        }

        // Operators & delimiters
        let start = pos;
        let (kind, end) = scan_punct(bytes, pos)?;

        pos = end;
        tokens.push(Token { kind, start: to_u32(start), end: to_u32(pos), implicit: false });
        insert_semi = kind.inserts_semi();
    }

    lines.finish(bytes.len());

    if insert_semi {
        let off = to_u32(bytes.len());

        tokens.push(Token { kind: TokenKind::Semicolon, start: off, end: off, implicit: true });
    }

    let off = to_u32(bytes.len());

    tokens.push(Token { kind: TokenKind::Eof, start: off, end: off, implicit: false });

    Ok(())
}

fn is_ident_start(bytes: &[u8], pos: usize) -> bool {
    let b = bytes[pos];

    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn scan_ident(src: &str, start: usize) -> usize {
    let bytes = src.as_bytes();
    let mut pos = start;

    while pos < bytes.len() {
        let b = bytes[pos];

        if b.is_ascii_alphanumeric() || b == b'_' {
            pos += 1;
        } else if b >= 0x80 {
            let Some(ch) = src[pos..].chars().next() else {
                break;
            };

            if ch.is_alphabetic() || ch.is_numeric() || ch == '_' {
                pos += ch.len_utf8();
            } else {
                break;
            }
        } else {
            break;
        }
    }

    pos
}

fn keyword(ident: &str) -> TokenKind {
    match ident {
        "break" => TokenKind::Break,
        "case" => TokenKind::Case,
        "chan" => TokenKind::Chan,
        "const" => TokenKind::Const,
        "continue" => TokenKind::Continue,
        "default" => TokenKind::Default,
        "defer" => TokenKind::Defer,
        "else" => TokenKind::Else,
        "fallthrough" => TokenKind::Fallthrough,
        "for" => TokenKind::For,
        "func" => TokenKind::Func,
        "go" => TokenKind::Go,
        "goto" => TokenKind::Goto,
        "if" => TokenKind::If,
        "import" => TokenKind::Import,
        "interface" => TokenKind::Interface,
        "map" => TokenKind::Map,
        "package" => TokenKind::Package,
        "range" => TokenKind::Range,
        "return" => TokenKind::Return,
        "select" => TokenKind::Select,
        "struct" => TokenKind::Struct,
        "switch" => TokenKind::Switch,
        "type" => TokenKind::Type,
        "var" => TokenKind::Var,
        _ => TokenKind::Ident,
    }
}

fn scan_number(bytes: &[u8], start: usize) -> Result<(TokenKind, usize), ()> {
    let mut pos = start;
    let mut kind = TokenKind::Int;
    let mut base = 10u8;

    if bytes[pos] == b'0' && pos + 1 < bytes.len() {
        match bytes[pos + 1] {
            b'x' | b'X' => {
                base = 16;
                pos += 2;
            }
            b'b' | b'B' => {
                base = 2;
                pos += 2;
            }
            b'o' | b'O' => {
                base = 8;
                pos += 2;
            }
            _ => {}
        }
    }

    let digits_start = pos;

    pos = scan_digits(bytes, pos, base);

    if base != 10 && pos == digits_start && !(base == 16 && pos < bytes.len() && bytes[pos] == b'.') {
        return Err(());
    }

    if pos < bytes.len() && bytes[pos] == b'.' && (base == 10 || base == 16) {
        kind = TokenKind::Float;
        pos += 1;
        let digits_start = pos;

        pos = scan_digits(bytes, pos, base);

        if base != 10 && pos == digits_start && !(base == 16 && pos < bytes.len() && bytes[pos] == b'.') {
            return Err(());
        }
    }

    if pos < bytes.len() {
        let b = bytes[pos];
        let is_exp = (base == 10 && (b == b'e' || b == b'E')) || (base == 16 && (b == b'p' || b == b'P'));

        if is_exp {
            kind = TokenKind::Float;
            pos += 1;

            if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
                pos += 1;
            }

            let exp_start = pos;

            pos = scan_digits(bytes, pos, 10);

            if pos == exp_start {
                return Err(());
            }
        }
    }

    if pos < bytes.len() && bytes[pos] == b'i' {
        kind = TokenKind::Imag;
        pos += 1;
    }

    // Reject trailing letters/invalid digits (e.g. `0b2` or `0x1g`) -> fall back to helper.
    if pos < bytes.len() && (bytes[pos].is_ascii_alphanumeric() || bytes[pos] == b'_') {
        return Err(());
    }

    Ok((kind, pos))
}

fn scan_digits(bytes: &[u8], mut pos: usize, base: u8) -> usize {
    while pos < bytes.len() {
        let b = bytes[pos];
        let ok = match base {
            2 => b == b'0' || b == b'1' || b == b'_',
            8 => (b'0'..=b'7').contains(&b) || b == b'_',
            16 => b.is_ascii_hexdigit() || b == b'_',
            _ => b.is_ascii_digit() || b == b'_',
        };

        if !ok {
            break;
        }

        pos += 1;
    }

    pos
}

fn scan_escape(bytes: &[u8], pos: usize, quote: u8) -> Result<usize, ()> {
    let Some(&esc) = bytes.get(pos + 1) else {
        return Err(());
    };

    match esc {
        b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' => Ok(pos + 2),
        b if b == quote => Ok(pos + 2),
        b'x' => scan_hex_digits(bytes, pos + 2, 2),
        b'u' => scan_hex_digits(bytes, pos + 2, 4),
        b'U' => scan_hex_digits(bytes, pos + 2, 8),
        b'0'..=b'7' => {
            if bytes.get(pos + 2).is_some_and(|b| (b'0'..=b'7').contains(b)) && bytes.get(pos + 3).is_some_and(|b| (b'0'..=b'7').contains(b)) {
                Ok(pos + 4)
            } else {
                Err(())
            }
        }
        _ => Err(()),
    }
}

fn scan_hex_digits(bytes: &[u8], pos: usize, count: usize) -> Result<usize, ()> {
    let end = pos.checked_add(count).ok_or(())?;

    if end > bytes.len() || !bytes[pos..end].iter().all(u8::is_ascii_hexdigit) {
        return Err(());
    }

    Ok(end)
}

fn scan_string(bytes: &[u8], start: usize) -> Result<usize, ()> {
    let mut pos = start + 1;

    while pos < bytes.len() {
        match bytes[pos] {
            b'"' => return Ok(pos + 1),
            b'\\' => {
                pos = scan_escape(bytes, pos, b'"')?;
            }
            b'\n' | b'\r' => return Err(()),
            _ => pos += 1,
        }
    }

    Err(())
}

fn scan_raw_string(bytes: &[u8], start: usize, lines: &mut LineTable) -> Result<usize, ()> {
    let mut pos = start + 1;

    while pos < bytes.len() {
        match bytes[pos] {
            b'`' => return Ok(pos + 1),
            b'\n' => {
                lines.push_newline(pos);
                pos += 1;
            }
            b'\r' => return Err(()),
            _ => pos += 1,
        }
    }

    Err(())
}

fn scan_rune(bytes: &[u8], start: usize) -> Result<usize, ()> {
    let pos = start + 1;
    let &first = bytes.get(pos).ok_or(())?;

    let next = match first {
        b'\'' | b'\n' | b'\r' => return Err(()),
        b'\\' => scan_escape(bytes, pos, b'\'')?,
        b if b < 0x80 => pos + 1,
        _ => {
            let s = std::str::from_utf8(&bytes[pos..]).map_err(|_| ())?;
            let ch = s.chars().next().ok_or(())?;

            pos + ch.len_utf8()
        }
    };

    if bytes.get(next) == Some(&b'\'') { Ok(next + 1) } else { Err(()) }
}

#[allow(clippy::too_many_lines)]
fn scan_punct(bytes: &[u8], pos: usize) -> Result<(TokenKind, usize), ()> {
    let b = bytes[pos];
    let b1 = bytes.get(pos + 1).copied().unwrap_or(0);
    let b2 = bytes.get(pos + 2).copied().unwrap_or(0);

    let (kind, len) = match b {
        b'+' => match b1 {
            b'+' => (TokenKind::Inc, 2),
            b'=' => (TokenKind::AddAssign, 2),
            _ => (TokenKind::Add, 1),
        },
        b'-' => match b1 {
            b'-' => (TokenKind::Dec, 2),
            b'=' => (TokenKind::SubAssign, 2),
            _ => (TokenKind::Sub, 1),
        },
        b'*' => {
            if b1 == b'=' {
                (TokenKind::MulAssign, 2)
            } else {
                (TokenKind::Mul, 1)
            }
        }
        b'/' => {
            if b1 == b'=' {
                (TokenKind::QuoAssign, 2)
            } else {
                (TokenKind::Quo, 1)
            }
        }
        b'%' => {
            if b1 == b'=' {
                (TokenKind::RemAssign, 2)
            } else {
                (TokenKind::Rem, 1)
            }
        }
        b'^' => {
            if b1 == b'=' {
                (TokenKind::XorAssign, 2)
            } else {
                (TokenKind::Xor, 1)
            }
        }
        b'<' => match b1 {
            b'-' => (TokenKind::Arrow, 2),
            b'=' => (TokenKind::Leq, 2),
            b'<' if b2 == b'=' => (TokenKind::ShlAssign, 3),
            b'<' => (TokenKind::Shl, 2),
            _ => (TokenKind::Lss, 1),
        },
        b'>' => match b1 {
            b'=' => (TokenKind::Geq, 2),
            b'>' if b2 == b'=' => (TokenKind::ShrAssign, 3),
            b'>' => (TokenKind::Shr, 2),
            _ => (TokenKind::Gtr, 1),
        },
        b'=' => {
            if b1 == b'=' {
                (TokenKind::Eql, 2)
            } else {
                (TokenKind::Assign, 1)
            }
        }
        b'!' => {
            if b1 == b'=' {
                (TokenKind::Neq, 2)
            } else {
                (TokenKind::Not, 1)
            }
        }
        b'&' => match b1 {
            b'&' => (TokenKind::LAnd, 2),
            b'=' => (TokenKind::AndAssign, 2),
            b'^' if b2 == b'=' => (TokenKind::AndNotAssign, 3),
            b'^' => (TokenKind::AndNot, 2),
            _ => (TokenKind::And, 1),
        },
        b'|' => match b1 {
            b'|' => (TokenKind::LOr, 2),
            b'=' => (TokenKind::OrAssign, 2),
            _ => (TokenKind::Or, 1),
        },
        b':' => {
            if b1 == b'=' {
                (TokenKind::Define, 2)
            } else {
                (TokenKind::Colon, 1)
            }
        }
        b'.' => {
            if b1 == b'.' && b2 == b'.' {
                (TokenKind::Ellipsis, 3)
            } else {
                (TokenKind::Period, 1)
            }
        }
        b'(' => (TokenKind::LParen, 1),
        b'[' => (TokenKind::LBrack, 1),
        b'{' => (TokenKind::LBrace, 1),
        b',' => (TokenKind::Comma, 1),
        b')' => (TokenKind::RParen, 1),
        b']' => (TokenKind::RBrack, 1),
        b'}' => (TokenKind::RBrace, 1),
        b';' => (TokenKind::Semicolon, 1),
        b'~' => (TokenKind::Tilde, 1),
        _ => return Err(()),
    };

    Ok((kind, pos + len))
}

#[inline]
fn to_u32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}
