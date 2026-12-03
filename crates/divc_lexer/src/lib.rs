use divc_span::{Diagnostic, Span};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    // --- Keywords ---
    Fn,
    Let,
    Mut,
    In,
    Take,
    Pub,
    Struct,
    Soa,
    Enum,
    Region,
    Scope,
    Comptime,
    Import,
    Return,
    If,
    Else,
    While,
    For,
    True,
    False,
    Match,
    Break,
    Continue,
    Abi,
    Shared,
    Test,
    Bench,
    Unsafe,
    Interface,
    Impl,

    // --- Identifiers & Literals ---
    Ident,
    Int,
    Float,
    String,

    // --- Delimiters ---
    LParen,   // (
    RParen,   // )
    LBrace,   // {
    RBrace,   // }
    LBracket, // [
    RBracket, // ]

    // --- Punctuation ---
    Comma,    // ,
    Colon,    // :
    Semi,     // ;
    Dot,      // .
    DotDot,   // ..
    At,       // @
    Question, // ?
    Arrow,    // ->
    FatArrow, // =>

    // --- Operators ---
    Plus,      // +
    Minus,     // -
    Star,      // *
    Slash,     // /
    Percent,   // %
    Eq,        // =
    PlusEq,    // +=
    MinusEq,   // -=
    StarEq,    // *=
    SlashEq,   // /=
    EqEq,      // ==
    BangEq,    // !=
    Lt,        // <
    LtEq,      // <=
    Gt,        // >
    GtEq,      // >=
    AndAnd,    // &&
    OrOr,      // ||
    Pipe,      // |
    Bang,      // !

    // --- End of File ---
    Eof,
}

impl TokenKind {
    pub fn describe(self) -> &'static str {
        match self {
            TokenKind::Fn => "`fn`",
            TokenKind::Let => "`let`",
            TokenKind::Mut => "`mut`",
            TokenKind::In => "`in`",
            TokenKind::Take => "`take`",
            TokenKind::Pub => "`pub`",
            TokenKind::Struct => "`struct`",
            TokenKind::Soa => "`soa`",
            TokenKind::Enum => "`enum`",
            TokenKind::Region => "`region`",
            TokenKind::Scope => "`scope`",
            TokenKind::Comptime => "`comptime`",
            TokenKind::Import => "`import`",
            TokenKind::Return => "`return`",
            TokenKind::If => "`if`",
            TokenKind::Else => "`else`",
            TokenKind::While => "`while`",
            TokenKind::For => "`for`",
            TokenKind::True => "`true`",
            TokenKind::False => "`false`",
            TokenKind::Match => "`match`",
            TokenKind::Break => "`break`",
            TokenKind::Continue => "`continue`",
            TokenKind::Abi => "`abi`",
            TokenKind::Shared => "`shared`",
            TokenKind::Test => "`test`",
            TokenKind::Bench => "`bench`",
            TokenKind::Unsafe => "`unsafe`",
            TokenKind::Interface => "`interface`",
            TokenKind::Impl => "`impl`",
            TokenKind::Ident => "identifier",
            TokenKind::Int => "integer literal",
            TokenKind::Float => "float literal",
            TokenKind::String => "string literal",
            TokenKind::LParen => "`(`",
            TokenKind::RParen => "`)`",
            TokenKind::LBrace => "`{`",
            TokenKind::RBrace => "`}`",
            TokenKind::LBracket => "`[`",
            TokenKind::RBracket => "`]`",
            TokenKind::Comma => "`,`",
            TokenKind::Colon => "`:`",
            TokenKind::Semi => "`;`",
            TokenKind::Dot => "`.`",
            TokenKind::DotDot => "`..`",
            TokenKind::At => "`@`",
            TokenKind::Question => "`?`",
            TokenKind::Arrow => "`->`",
            TokenKind::FatArrow => "`=>`",
            TokenKind::Plus => "`+`",
            TokenKind::Minus => "`-`",
            TokenKind::Star => "`*`",
            TokenKind::Slash => "`/`",
            TokenKind::Percent => "`%`",
            TokenKind::Eq => "`=`",
            TokenKind::PlusEq => "`+=`",
            TokenKind::MinusEq => "`-=`",
            TokenKind::StarEq => "`*=`",
            TokenKind::SlashEq => "`/=`",
            TokenKind::EqEq => "`==`",
            TokenKind::BangEq => "`!=`",
            TokenKind::Lt => "`<`",
            TokenKind::LtEq => "`<=`",
            TokenKind::Gt => "`>`",
            TokenKind::GtEq => "`>=`",
            TokenKind::AndAnd => "`&&`",
            TokenKind::OrOr => "`||`",
            TokenKind::Pipe => "`|`",
            TokenKind::Bang => "`!`",
            TokenKind::Eof => "end of file",
        }
    }
}

/// Zero-copy token: text is recovered directly from the source via `span`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

pub struct LexOutput {
    pub tokens: Vec<Token>,
    pub diagnostics: Vec<Diagnostic>,
}

/// High-speed zero-copy lexer for DIV source code.
pub fn lex(src: &str) -> LexOutput {
    let mut lexer = Lexer {
        src,
        bytes: src.as_bytes(),
        pos: 0,
        diagnostics: Vec::new(),
    };
    let tokens = lexer.lex_all();
    LexOutput {
        tokens,
        diagnostics: lexer.diagnostics,
    }
}

struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Lexer<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_next(&self) -> Option<u8> {
        self.bytes.get(self.pos + 1).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn lex_all(&mut self) -> Vec<Token> {
        let mut tokens = Vec::with_capacity(self.bytes.len() / 4);

        // Skip optional UTF-8 BOM (common on Windows PowerShell / Notepad files)
        if self.bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.pos = 3;
        }

        loop {
            self.skip_whitespace_and_comments();
            let start = self.pos;

            let Some(b) = self.advance() else {
                tokens.push(Token {
                    kind: TokenKind::Eof,
                    span: Span::new(start, start),
                });
                break;
            };

            let kind = match b {
                b'(' => TokenKind::LParen,
                b')' => TokenKind::RParen,
                b'{' => TokenKind::LBrace,
                b'}' => TokenKind::RBrace,
                b'[' => TokenKind::LBracket,
                b']' => TokenKind::RBracket,
                b',' => TokenKind::Comma,
                b':' => TokenKind::Colon,
                b';' => TokenKind::Semi,
                b'@' => TokenKind::At,
                b'?' => TokenKind::Question,
                b'%' => TokenKind::Percent,

                b'.' => {
                    if self.peek() == Some(b'.') {
                        self.pos += 1;
                        TokenKind::DotDot
                    } else {
                        TokenKind::Dot
                    }
                }
                b'+' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::PlusEq
                    } else {
                        TokenKind::Plus
                    }
                }
                b'-' => match self.peek() {
                    Some(b'>') => {
                        self.pos += 1;
                        TokenKind::Arrow
                    }
                    Some(b'=') => {
                        self.pos += 1;
                        TokenKind::MinusEq
                    }
                    _ => TokenKind::Minus,
                },
                b'*' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::StarEq
                    } else {
                        TokenKind::Star
                    }
                }
                b'/' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::SlashEq
                    } else {
                        TokenKind::Slash
                    }
                }
                b'=' => match self.peek() {
                    Some(b'=') => {
                        self.pos += 1;
                        TokenKind::EqEq
                    }
                    Some(b'>') => {
                        self.pos += 1;
                        TokenKind::FatArrow
                    }
                    _ => TokenKind::Eq,
                },
                b'!' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::BangEq
                    } else {
                        TokenKind::Bang
                    }
                }
                b'<' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::LtEq
                    } else {
                        TokenKind::Lt
                    }
                }
                b'>' => {
                    if self.peek() == Some(b'=') {
                        self.pos += 1;
                        TokenKind::GtEq
                    } else {
                        TokenKind::Gt
                    }
                }
                b'&' => {
                    if self.peek() == Some(b'&') {
                        self.pos += 1;
                        TokenKind::AndAnd
                    } else {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0002",
                                "unexpected single `&`",
                                Span::new(start, self.pos),
                            )
                            .with_hint(
                                "use `&&` for logical AND; DIV does not use `&` for borrowing (borrows are implicit via `in`/`mut`)",
                            ),
                        );
                        continue;
                    }
                }
                b'|' => {
                    if self.peek() == Some(b'|') {
                        self.pos += 1;
                        TokenKind::OrOr
                    } else {
                        TokenKind::Pipe
                    }
                }
                b'"' => {
                    self.lex_string(start);
                    TokenKind::String
                }
                b'0'..=b'9' => self.lex_number(),
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => self.lex_ident_or_keyword(start),
                _ => {
                    // Advance past full UTF-8 character if multibyte
                    while self.pos < self.bytes.len() && !self.src.is_char_boundary(self.pos) {
                        self.pos += 1;
                    }
                    let bad = &self.src[start..self.pos];
                    self.diagnostics.push(Diagnostic::error(
                        "E0001",
                        format!("unexpected character `{}`", bad),
                        Span::new(start, self.pos),
                    ));
                    continue;
                }
            };

            tokens.push(Token {
                kind,
                span: Span::new(start, self.pos),
            });
        }

        tokens
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            // Skip ASCII whitespace
            while let Some(b) = self.peek() {
                if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                    self.pos += 1;
                } else {
                    break;
                }
            }

            // Line comment `// ...`
            if self.peek() == Some(b'/') && self.peek_next() == Some(b'/') {
                self.pos += 2;
                while let Some(b) = self.peek() {
                    if b == b'\n' {
                        break;
                    }
                    self.pos += 1;
                }
                continue;
            }

            // Nested block comment `/* ... /* ... */ ... */`
            if self.peek() == Some(b'/') && self.peek_next() == Some(b'*') {
                let start = self.pos;
                self.pos += 2;
                let mut depth = 1usize;
                while depth > 0 {
                    match (self.peek(), self.peek_next()) {
                        (Some(b'/'), Some(b'*')) => {
                            self.pos += 2;
                            depth += 1;
                        }
                        (Some(b'*'), Some(b'/')) => {
                            self.pos += 2;
                            depth -= 1;
                        }
                        (Some(_), _) => {
                            self.pos += 1;
                        }
                        (None, _) => {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0003",
                                    "unterminated block comment",
                                    Span::new(start, self.pos),
                                )
                                .with_hint("close the block comment with `*/`"),
                            );
                            return;
                        }
                    }
                }
                continue;
            }

            break;
        }
    }

    fn lex_string(&mut self, start: usize) {
        while let Some(b) = self.peek() {
            match b {
                b'\\' => {
                    self.pos += 1;
                    if self.peek().is_some() {
                        self.pos += 1;
                    }
                }
                b'"' => {
                    self.pos += 1;
                    return;
                }
                b'\n' => {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0004",
                            "unterminated string literal",
                            Span::new(start, self.pos),
                        )
                        .with_hint("add a closing `\"` before the end of the line"),
                    );
                    return;
                }
                _ => {
                    self.pos += 1;
                }
            }
        }
        self.diagnostics.push(
            Diagnostic::error(
                "E0004",
                "unterminated string literal",
                Span::new(start, self.pos),
            )
            .with_hint("add a closing `\"` at the end of the string"),
        );
    }

    fn lex_number(&mut self) -> TokenKind {
        // Support hexadecimal (`0xB8000`, `0xCAFE_BABE`) and binary (`0b1010_0101`) integer literals!
        if self.pos > 0 && self.bytes[self.pos - 1] == b'0' {
            if matches!(self.peek(), Some(b'x' | b'X')) {
                self.pos += 1;
                while let Some(b) = self.peek() {
                    if b.is_ascii_hexdigit() || b == b'_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                return TokenKind::Int;
            }
            if matches!(self.peek(), Some(b'b' | b'B')) {
                self.pos += 1;
                while let Some(b) = self.peek() {
                    if b == b'0' || b == b'1' || b == b'_' {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                return TokenKind::Int;
            }
        }

        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }

        // Float if `.` is followed by a digit (so `0..10` stays Int + DotDot + Int!)
        if self.peek() == Some(b'.') && self.peek_next().is_some_and(|n| n.is_ascii_digit()) {
            self.pos += 1; // consume '.'
            while let Some(b) = self.peek() {
                if b.is_ascii_digit() || b == b'_' {
                    self.pos += 1;
                } else {
                    break;
                }
            }
            TokenKind::Float
        } else {
            TokenKind::Int
        }
    }

    fn lex_ident_or_keyword(&mut self, start: usize) -> TokenKind {
        while let Some(b) = self.peek() {
            if b.is_ascii_alphanumeric() || b == b'_' {
                self.pos += 1;
            } else {
                break;
            }
        }
        match &self.src[start..self.pos] {
            "fn" => TokenKind::Fn,
            "let" => TokenKind::Let,
            "mut" => TokenKind::Mut,
            "in" => TokenKind::In,
            "take" => TokenKind::Take,
            "pub" => TokenKind::Pub,
            "struct" => TokenKind::Struct,
            "soa" => TokenKind::Soa,
            "enum" => TokenKind::Enum,
            "region" => TokenKind::Region,
            "scope" => TokenKind::Scope,
            "comptime" => TokenKind::Comptime,
            "import" => TokenKind::Import,
            "return" => TokenKind::Return,
            "if" => TokenKind::If,
            "else" => TokenKind::Else,
            "while" => TokenKind::While,
            "for" => TokenKind::For,
            "true" => TokenKind::True,
            "false" => TokenKind::False,
            "match" => TokenKind::Match,
            "break" => TokenKind::Break,
            "continue" => TokenKind::Continue,
            "abi" => TokenKind::Abi,
            "shared" => TokenKind::Shared,
            "test" => TokenKind::Test,
            "bench" => TokenKind::Bench,
            "unsafe" => TokenKind::Unsafe,
            "interface" => TokenKind::Interface,
            "impl" => TokenKind::Impl,
            _ => TokenKind::Ident,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lex_div_signature_syntax() {
        let code = r#"
            @export(python)
            pub fn process(mut x: Slice<f64>, take buf: Buffer) -> Result<f64, Error> {
                region req {
                    let n = @req Node { val: 1_000, rate: 3.14 }
                    return n.rate?
                }
            }
        "#;
        let out = lex(code);
        assert!(out.diagnostics.is_empty(), "diagnostics: {:?}", out.diagnostics);

        let kinds: Vec<TokenKind> = out.tokens.iter().map(|t| t.kind).collect();
        assert_eq!(kinds[0], TokenKind::At);
        assert_eq!(kinds[1], TokenKind::Ident); // export
        assert!(kinds.contains(&TokenKind::Take));
        assert!(kinds.contains(&TokenKind::Region));
        assert!(kinds.contains(&TokenKind::Int));
        assert!(kinds.contains(&TokenKind::Float));
        assert!(kinds.contains(&TokenKind::Question));
        assert_eq!(*kinds.last().unwrap(), TokenKind::Eof);
    }

    #[test]
    fn lex_nested_comments_and_ranges() {
        let code = "/* outer /* inner */ still comment */ 0..10";
        let out = lex(code);
        assert!(out.diagnostics.is_empty());
        let kinds: Vec<TokenKind> = out.tokens.iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![TokenKind::Int, TokenKind::DotDot, TokenKind::Int, TokenKind::Eof]
        );
    }

    #[test]
    fn lex_helpful_error_for_rust_borrow_ampersand() {
        let code = "fn foo(x: &User) {}";
        let out = lex(code);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0002");
        assert!(out.diagnostics[0].hint.as_ref().unwrap().contains("in`/`mut"));
    }

    #[test]
    fn lex_handles_windows_utf8_bom() {
        let code = "\u{FEFF}// header\nfn main() { return }\n";
        let out = lex(code);
        assert!(out.diagnostics.is_empty(), "diagnostics: {:?}", out.diagnostics);
        assert_eq!(out.tokens[0].kind, TokenKind::Fn);
    }
}
