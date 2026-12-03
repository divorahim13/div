use divc_lexer::{lex, Token, TokenKind};
use divc_parser::parse;
use divc_span::Diagnostic;

#[derive(Debug)]
pub struct FormatOutput {
    pub formatted: String,
    pub changed: bool,
}

#[derive(Debug)]
pub struct FormatError {
    pub diagnostics: Vec<Diagnostic>,
}

/// Formats DIV source code into canonical style (4-space indentation, clean spacing,
/// zero lost comments, max 1 blank line, trailing newline).
///
/// Refuses to modify files with syntax errors and verifies that the formatted output
/// re-parses cleanly with 0 errors.
pub fn format_source(src: &str) -> Result<FormatOutput, FormatError> {
    let lexed = lex(src);
    let parsed = parse(src, &lexed.tokens);
    if !lexed.diagnostics.is_empty() || !parsed.diagnostics.is_empty() {
        let mut diagnostics = lexed.diagnostics;
        diagnostics.extend(parsed.diagnostics);
        return Err(FormatError { diagnostics });
    }

    let formatted = format_tokens(src, &lexed.tokens);

    // Safety invariant: formatted output MUST re-lex and re-parse with 0 errors!
    let relex = lex(&formatted);
    let reparse = parse(&formatted, &relex.tokens);
    if !relex.diagnostics.is_empty() || !reparse.diagnostics.is_empty() {
        let mut diagnostics = relex.diagnostics;
        diagnostics.extend(reparse.diagnostics);
        return Err(FormatError { diagnostics });
    }

    let changed = formatted != src;
    Ok(FormatOutput { formatted, changed })
}

#[derive(Debug, Clone)]
enum GapPiece {
    Newlines(usize),
    LineComment(String),
    BlockComment(String),
}

fn scan_gap(gap: &str) -> Vec<GapPiece> {
    let bytes = gap.as_bytes();
    let mut pieces = Vec::new();
    let mut i = 0;
    let mut nl_count = 0usize;

    let flush_nl = |nl: &mut usize, out: &mut Vec<GapPiece>| {
        if *nl > 0 {
            out.push(GapPiece::Newlines(*nl));
            *nl = 0;
        }
    };

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                nl_count += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                flush_nl(&mut nl_count, &mut pieces);
                let start = i;
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                let text = gap[start..i].trim_end().to_string();
                pieces.push(GapPiece::LineComment(text));
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                flush_nl(&mut nl_count, &mut pieces);
                let start = i;
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                pieces.push(GapPiece::BlockComment(gap[start..i].to_string()));
            }
            _ => {
                i += 1;
            }
        }
    }
    flush_nl(&mut nl_count, &mut pieces);
    pieces
}

fn format_tokens(src: &str, tokens: &[Token]) -> String {
    let mut out = String::with_capacity(src.len() + 64);
    let mut indent: usize = 0;
    let mut at_line_start = true;
    let mut prev_kind: Option<TokenKind> = None;
    let mut prev_was_unary_op = false;
    let mut prev_was_generic_close = false;
    let mut prev_was_generic_open = false;
    let mut generic_depth: usize = 0;
    let mut in_closure_params = false;
    let mut prev_was_closure_open = false;
    let mut prev_was_closure_close = false;
    let mut prev_end: usize = 0;

    // Precompute which `{` tokens have a newline inside their matching `{ ... }` block
    let multiline_braces = compute_multiline_braces(src, tokens);
    let mut brace_is_multiline: Vec<bool> = Vec::new();
    let mut paren_multiline: Vec<bool> = Vec::new();
    let multiline_parens = compute_multiline_parens(src, tokens);

    let real_len = tokens
        .iter()
        .position(|t| t.kind == TokenKind::Eof)
        .unwrap_or(tokens.len());

    for idx in 0..=real_len {
        let is_eof = idx == real_len;
        let tok = if is_eof {
            Token {
                kind: TokenKind::Eof,
                span: divc_span::Span::new(src.len(), src.len()),
            }
        } else {
            tokens[idx]
        };

        // --- 1. Emit whitespace / comments between previous token and current token ---
        let gap_slice = &src[prev_end..tok.span.start.min(src.len())];
        let pieces = scan_gap(gap_slice);

        // If current token is a closing delimiter on a new line, dedent BEFORE standalone comments?
        // Standard style: standalone comments before `}` stay at inner indent; `}` itself dedents!
        let has_newline_in_gap = pieces
            .iter()
            .any(|p| matches!(p, GapPiece::Newlines(_)));

        // Emit gap pieces (comments + newlines)
        for (p_idx, piece) in pieces.iter().enumerate() {
            match piece {
                GapPiece::Newlines(n) => {
                    if !out.is_empty() {
                        trim_trailing_spaces(&mut out);
                        let is_trailing_eof_nl = is_eof && p_idx + 1 == pieces.len();
                        let prev_was_open_brace = prev_kind == Some(TokenKind::LBrace) && p_idx == 0;
                        let next_is_close_brace =
                            matches!(tok.kind, TokenKind::RBrace | TokenKind::RParen)
                                && p_idx + 1 == pieces.len();
                        if is_trailing_eof_nl || prev_was_open_brace || next_is_close_brace {
                            out.push('\n');
                        } else if *n >= 2 {
                            out.push_str("\n\n");
                        } else {
                            out.push('\n');
                        }
                        at_line_start = true;
                    }
                }
                GapPiece::LineComment(comment) => {
                    if at_line_start {
                        push_indent(&mut out, indent);
                        out.push_str(comment);
                    } else {
                        out.push(' ');
                        out.push_str(comment);
                    }
                    at_line_start = false;
                }
                GapPiece::BlockComment(comment) => {
                    if at_line_start {
                        push_indent(&mut out, indent);
                        out.push_str(comment);
                    } else {
                        out.push(' ');
                        out.push_str(comment);
                    }
                    at_line_start = false;
                }
            }
        }

        if is_eof {
            break;
        }

        // --- 2. Handle indentation changes BEFORE emitting closing delimiters ---
        if tok.kind == TokenKind::RBrace {
            if let Some(was_multi) = brace_is_multiline.pop() {
                if was_multi {
                    indent = indent.saturating_sub(1);
                    if !at_line_start {
                        trim_trailing_spaces(&mut out);
                        out.push('\n');
                        at_line_start = true;
                    }
                }
            }
        } else if tok.kind == TokenKind::RParen {
            if let Some(was_multi) = paren_multiline.pop() {
                if was_multi {
                    indent = indent.saturating_sub(1);
                }
            }
        }

        // --- 3. Classify context-sensitive tokens (`<`, `>`, `-`, `|`) ---
        let is_gen_lt = tok.kind == TokenKind::Lt && is_generic_lt(src, tokens, idx, real_len);
        let is_gen_gt = tok.kind == TokenKind::Gt && generic_depth > 0;
        let next_kind = if idx + 1 < real_len {
            Some(tokens[idx + 1].kind)
        } else {
            None
        };
        let is_unary_minus = tok.kind == TokenKind::Minus
            && (is_unary_position(prev_kind)
                || (at_line_start && matches!(next_kind, Some(TokenKind::Int | TokenKind::Float))));
        let is_unary_bang = tok.kind == TokenKind::Bang;
        let is_closure_open = tok.kind == TokenKind::Pipe && !in_closure_params;
        let is_closure_close = tok.kind == TokenKind::Pipe && in_closure_params;

        // --- 4. Emit indentation OR canonical inline space ---
        if at_line_start {
            push_indent(&mut out, indent);
            at_line_start = false;
        } else if !has_newline_in_gap {
            let need_space = needs_space_between(
                prev_kind,
                tok.kind,
                prev_was_unary_op,
                prev_was_generic_open,
                prev_was_generic_close,
                prev_was_closure_open,
                prev_was_closure_close,
                is_gen_lt,
                is_gen_gt,
                is_closure_open,
                is_closure_close,
                generic_depth > 0,
            );
            if need_space && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
        } else if !out.ends_with('\n') && !out.ends_with(' ') {
            // Comment ended inline before a token on same line (e.g. `/* comment */ x`)
            out.push(' ');
        }

        // --- 5. Emit token text verbatim ---
        let text = &src[tok.span.start..tok.span.end];
        out.push_str(text);

        // --- 6. Update state AFTER emitting token ---
        if is_gen_lt {
            generic_depth += 1;
        } else if is_gen_gt {
            generic_depth = generic_depth.saturating_sub(1);
        }

        if is_closure_open {
            in_closure_params = true;
        } else if is_closure_close {
            in_closure_params = false;
        }

        if tok.kind == TokenKind::LBrace {
            let is_multi = multiline_braces.get(idx).copied().unwrap_or(false);
            brace_is_multiline.push(is_multi);
            if is_multi {
                indent += 1;
            }
        } else if tok.kind == TokenKind::LParen {
            let is_multi = multiline_parens.get(idx).copied().unwrap_or(false);
            paren_multiline.push(is_multi);
            if is_multi {
                indent += 1;
            }
        }

        prev_kind = Some(tok.kind);
        prev_was_unary_op = is_unary_minus || is_unary_bang;
        prev_was_generic_open = is_gen_lt;
        prev_was_generic_close = is_gen_gt;
        prev_was_closure_open = is_closure_open;
        prev_was_closure_close = is_closure_close;
        prev_end = tok.span.end;
    }

    trim_trailing_spaces(&mut out);
    while out.ends_with("\n\n") {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn push_indent(out: &mut String, level: usize) {
    for _ in 0..level {
        out.push_str("    ");
    }
}

fn trim_trailing_spaces(out: &mut String) {
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
}

fn compute_multiline_braces(src: &str, tokens: &[Token]) -> Vec<bool> {
    let mut flags = vec![false; tokens.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LBrace => stack.push(i),
            TokenKind::RBrace => {
                if let Some(open_idx) = stack.pop() {
                    let span_slice = &src[tokens[open_idx].span.start..tok.span.end];
                    if span_slice.contains('\n') {
                        flags[open_idx] = true;
                    }
                }
            }
            _ => {}
        }
    }
    flags
}

fn compute_multiline_parens(src: &str, tokens: &[Token]) -> Vec<bool> {
    let mut flags = vec![false; tokens.len()];
    let mut stack: Vec<usize> = Vec::new();
    for (i, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => stack.push(i),
            TokenKind::RParen => {
                if let Some(open_idx) = stack.pop() {
                    let span_slice = &src[tokens[open_idx].span.start..tok.span.end];
                    if span_slice.contains('\n') {
                        flags[open_idx] = true;
                    }
                }
            }
            _ => {}
        }
    }
    flags
}

fn is_unary_position(prev: Option<TokenKind>) -> bool {
    match prev {
        None => true,
        Some(k) => matches!(
            k,
            TokenKind::LParen
                | TokenKind::LBracket
                | TokenKind::LBrace
                | TokenKind::Comma
                | TokenKind::Colon
                | TokenKind::Semi
                | TokenKind::Eq
                | TokenKind::PlusEq
                | TokenKind::MinusEq
                | TokenKind::StarEq
                | TokenKind::SlashEq
                | TokenKind::EqEq
                | TokenKind::BangEq
                | TokenKind::Lt
                | TokenKind::LtEq
                | TokenKind::Gt
                | TokenKind::GtEq
                | TokenKind::AndAnd
                | TokenKind::OrOr
                | TokenKind::Plus
                | TokenKind::Minus
                | TokenKind::Star
                | TokenKind::Slash
                | TokenKind::Percent
                | TokenKind::DotDot
                | TokenKind::Arrow
                | TokenKind::FatArrow
                | TokenKind::Return
                | TokenKind::If
                | TokenKind::While
                | TokenKind::In
                | TokenKind::Match
                | TokenKind::Pipe
                | TokenKind::Bang
        ),
    }
}

/// Detects whether `<` at `idx` opens a generic parameter/argument list (`Vec<i64>`, `Pair<A, B>`,
/// `fn swap<A, B>`, `impl<T> Box<T>`, `Maybe<i64>.Some(1)`) rather than less-than comparison (`a < b`).
fn is_generic_lt(src: &str, tokens: &[Token], idx: usize, real_len: usize) -> bool {
    if idx == 0 {
        return false;
    }
    let prev = tokens[idx - 1].kind;
    if !matches!(prev, TokenKind::Ident | TokenKind::Impl | TokenKind::Shared) {
        return false;
    }
    let mut depth = 0usize;
    let mut j = idx;
    while j < real_len {
        // Disallow newlines inside angle brackets for comparison safety (unless preceded by comma)
        if j > idx {
            let between = &src[tokens[j - 1].span.end..tokens[j].span.start];
            if between.contains('\n') && tokens[j - 1].kind != TokenKind::Comma {
                return false;
            }
        }
        match tokens[j].kind {
            TokenKind::Lt => depth += 1,
            TokenKind::Gt => {
                if depth == 0 {
                    return false;
                }
                depth -= 1;
                if depth == 0 {
                    if j + 1 >= real_len {
                        return true;
                    }
                    let next = tokens[j + 1].kind;
                    let nl_after = src[tokens[j].span.end..tokens[j + 1].span.start].contains('\n');
                    if nl_after {
                        return true;
                    }
                    return matches!(
                        next,
                        TokenKind::LParen
                            | TokenKind::RParen
                            | TokenKind::LBrace
                            | TokenKind::RBrace
                            | TokenKind::RBracket
                            | TokenKind::Comma
                            | TokenKind::Dot
                            | TokenKind::Semi
                            | TokenKind::Eq
                            | TokenKind::Arrow
                            | TokenKind::Gt
                            | TokenKind::For
                            | TokenKind::Ident
                    );
                }
            }
            TokenKind::Ident
            | TokenKind::Comma
            | TokenKind::Dot
            | TokenKind::Colon
            | TokenKind::At
            | TokenKind::LParen
            | TokenKind::RParen
            | TokenKind::Shared => {}
            _ => return false,
        }
        j += 1;
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn needs_space_between(
    prev: Option<TokenKind>,
    cur: TokenKind,
    prev_was_unary_op: bool,
    prev_was_generic_open: bool,
    prev_was_generic_close: bool,
    prev_was_closure_open: bool,
    prev_was_closure_close: bool,
    cur_is_gen_lt: bool,
    cur_is_gen_gt: bool,
    cur_is_closure_open: bool,
    cur_is_closure_close: bool,
    in_generics: bool,
) -> bool {
    let Some(p) = prev else {
        return false;
    };

    // Never insert space after unary `-`/`!`, `@`, `.`, `..`, `(`, `[`, generic `<`, or opening closure `|`
    if prev_was_unary_op
        || prev_was_generic_open
        || prev_was_closure_open
        || matches!(
            p,
            TokenKind::At
                | TokenKind::Dot
                | TokenKind::DotDot
                | TokenKind::LParen
                | TokenKind::LBracket
        )
    {
        return false;
    }

    // Never insert space before `,`, `;`, `:`, `.`, `..`, `?`, `)`, `]`, generic `<`, generic `>`, or closing closure `|`
    if cur_is_gen_lt
        || cur_is_gen_gt
        || cur_is_closure_close
        || matches!(
            cur,
            TokenKind::Comma
                | TokenKind::Semi
                | TokenKind::Colon
                | TokenKind::Dot
                | TokenKind::DotDot
                | TokenKind::Question
                | TokenKind::RParen
                | TokenKind::RBracket
        )
    {
        return false;
    }

    // Empty braces `{}` have no space inside
    if p == TokenKind::LBrace && cur == TokenKind::RBrace {
        return false;
    }

    // Single-line braces `{ x: 1 }` have 1 space after `{` and before `}`
    if p == TokenKind::LBrace || cur == TokenKind::RBrace {
        return true;
    }

    // After closing generic `>`: tight before `(`, `.`, `,`, etc., space before `{`, `=`, `->`, `for`, `Ident`
    if prev_was_generic_close {
        return matches!(
            cur,
            TokenKind::LBrace
                | TokenKind::Eq
                | TokenKind::Arrow
                | TokenKind::For
                | TokenKind::Ident
                | TokenKind::FatArrow
        );
    }

    // After closing closure `|x| expr` -> space before body
    if prev_was_closure_close {
        return true;
    }

    // Opening closure `|x|` after `scope` -> space; after `(` -> already handled above
    if cur_is_closure_open {
        return true;
    }

    // Macro-like `asm!("...")`: keep `!` tight after identifier
    if p == TokenKind::Ident && cur == TokenKind::Bang {
        return false;
    }

    // Function call `foo(...)`, macro `asm!(...)`, and attribute `@export(...)`: no space before `(`
    if cur == TokenKind::LParen {
        return !matches!(
            p,
            TokenKind::Ident
                | TokenKind::Bang
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::Question
        );
    }

    // Indexing `v[i]`: no space before `[`
    if cur == TokenKind::LBracket {
        return !matches!(
            p,
            TokenKind::Ident | TokenKind::RParen | TokenKind::RBracket
        );
    }

    // `||` zero-arg closure after `(` -> already false above; after `||` -> space before body
    if p == TokenKind::OrOr && !in_generics {
        return true;
    }

    // Default: single canonical space between tokens (keywords, identifiers, operators, `,`, `:`, `{`, etc.)
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_messy_code_with_comments_generics_and_unary_ops() {
        let messy = concat!(
            "// File header comment\n",
            "import utils.math\n\n\n\n",
            "struct   Pair<A,B>{\n",
            "first:A,\n",
            "  second :  B, // inline field comment\n",
            "}\n",
            "fn   calc<T:Scorable>(a:T,b:T)->f64{\n",
            "/* block /* nested */ comment */\n",
            "let mut x=-5\n",
            "let flag=!false\n",
            "if x<0&&flag{\n",
            "return a.score()+b.score()\n",
            "}\n",
            "let p=Pair<i64,f64>{first:1,second:2.5}\n",
            "let m=Maybe<i64>.Some(p.first)\n",
            "for i in 0..10{\n",
            "x+=i\n",
            "}\n",
            "return 0.0\n",
            "}\n",
        );

        let res = format_source(messy).expect("format failed");
        assert!(res.changed);

        // Verify key canonical forms
        assert!(res.formatted.contains("// File header comment\n"));
        assert!(res.formatted.contains("struct Pair<A, B> {\n"));
        assert!(res.formatted.contains("    first: A,\n"));
        assert!(res.formatted.contains("    second: B, // inline field comment\n"));
        assert!(res.formatted.contains("fn calc<T: Scorable>(a: T, b: T) -> f64 {\n"));
        assert!(res.formatted.contains("    /* block /* nested */ comment */\n"));
        assert!(res.formatted.contains("    let mut x = -5\n"));
        assert!(res.formatted.contains("    let flag = !false\n"));
        assert!(res.formatted.contains("    if x < 0 && flag {\n"));
        assert!(res.formatted.contains("        return a.score() + b.score()\n"));
        assert!(res.formatted.contains("    let p = Pair<i64, f64> { first: 1, second: 2.5 }\n"));
        assert!(res.formatted.contains("    let m = Maybe<i64>.Some(p.first)\n"));
        assert!(res.formatted.contains("    for i in 0..10 {\n"));
        assert!(res.formatted.contains("        x += i\n"));

        // Verify strict idempotency: format(format(x)) == format(x)
        let res2 = format_source(&res.formatted).expect("second format failed");
        assert!(!res2.changed, "formatter is not idempotent!\n--- FIRST ---\n{}\n--- SECOND ---\n{}", res.formatted, res2.formatted);
    }

    #[test]
    fn refuses_to_format_invalid_syntax() {
        let broken = "fn broken(x: &User) { let = ; }";
        let err = format_source(broken).unwrap_err();
        assert!(!err.diagnostics.is_empty());
    }

    #[test]
    fn formats_closures_regions_and_single_line_blocks() {
        let src = "fn f(){let x=region req{@req Node{val:10}}\nscope |s|{let t=s.spawn(|| work())}}\n";
        let res = format_source(src).unwrap();
        assert!(res.formatted.contains("region req { @req Node { val: 10 } }"), "got:\n{}", res.formatted);
        assert!(res.formatted.contains("scope |s| { let t = s.spawn(|| work()) }"), "got:\n{}", res.formatted);
        let res2 = format_source(&res.formatted).unwrap();
        assert!(!res2.changed);
    }

    #[test]
    fn corpus_all_valid_examples_format_idempotently_and_preserve_comments() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let examples_dir = manifest_dir.join("..").join("..").join("examples");
        let mut files = Vec::new();
        fn collect(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let p = entry.path();
                if p.is_dir() {
                    collect(&p, out);
                } else if p.extension().and_then(|e| e.to_str()) == Some("div") {
                    out.push(p);
                }
            }
        }
        collect(&examples_dir, &mut files);
        assert!(files.len() >= 14, "expected at least 14 example files, found {}", files.len());

        let mut valid_checked = 0usize;
        let mut intentional_syntax_rejected = 0usize;

        for path in &files {
            let src = std::fs::read_to_string(path).unwrap();
            let fname = path.file_name().unwrap().to_string_lossy();
            if fname == "04_error_demo.div" {
                assert!(
                    format_source(&src).is_err(),
                    "04_error_demo.div has syntax errors and must be rejected"
                );
                intentional_syntax_rejected += 1;
                continue;
            }
            let first = format_source(&src)
                .unwrap_or_else(|e| panic!("failed to format {}: {:?}", path.display(), e.diagnostics));
            let second = format_source(&first.formatted)
                .unwrap_or_else(|e| panic!("second format failed on {}: {:?}", path.display(), e.diagnostics));
            assert!(
                !second.changed,
                "NOT IDEMPOTENT on {}!\n--- FIRST ---\n{}\n--- SECOND ---\n{}",
                path.display(),
                first.formatted,
                second.formatted
            );
            // Verify zero `//` comments were dropped
            for line in src.lines() {
                if let Some(idx) = line.find("//") {
                    // Ignore `//` inside string literals (e.g. "http://...")
                    let before = &line[..idx];
                    if before.matches('"').count() % 2 == 0 {
                        let comment = line[idx..].trim_end();
                        assert!(
                            first.formatted.contains(comment),
                            "comment lost in {}: `{}`",
                            path.display(),
                            comment
                        );
                    }
                }
            }
            valid_checked += 1;
        }
        assert!(valid_checked >= 13);
        assert_eq!(intentional_syntax_rejected, 1);
    }

    #[test]
    fn formats_inline_asm_and_fixed_width_ints_idempotently() {
        let messy = "abi struct Pci{vendor:u16,device:u16,bar0:u32}\nfn k(){unsafe{asm ! (\"mfence\")}}\n";
        let first = format_source(messy).expect("format should succeed");
        assert!(
            first.formatted.contains("asm!(\"mfence\")"),
            "expected tight asm! formatting, got:\n{}",
            first.formatted
        );
        let second = format_source(&first.formatted).expect("reformat should succeed");
        assert!(!second.changed, "must be idempotent");
    }
}
