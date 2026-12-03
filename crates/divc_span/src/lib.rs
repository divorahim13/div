use std::fmt;

/// Byte range `[start, end)` inside a `SourceFile`.
/// `inst_id == 0` for original source spans; `inst_id > 0` for monomorphized generic instantiations
/// so `HashMap<Span, Type>` never collides while diagnostics still render exact original source lines!
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub inst_id: u32,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            inst_id: 0,
        }
    }

    pub const fn with_inst(self, inst_id: u32) -> Self {
        Self {
            start: self.start,
            end: self.end,
            inst_id,
        }
    }

    pub const fn merge(self, other: Span) -> Span {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Span {
            start,
            end,
            inst_id: self.inst_id,
        }
    }

    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn shift(self, offset: usize) -> Self {
        Self {
            start: self.start + offset,
            end: self.end + offset,
            inst_id: self.inst_id,
        }
    }
}

/// Holds a DIV source file and precomputed line offsets for O(log L) line/col lookup.
#[derive(Debug, Clone)]
pub struct SourceFile {
    pub name: String,
    pub src: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(name: impl Into<String>, src: impl Into<String>) -> Self {
        let src = src.into();
        let mut line_starts = vec![0];
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            name: name.into(),
            src,
            line_starts,
        }
    }

    /// Returns 1-indexed `(line, col)` for a byte offset.
    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let clamped = offset.min(self.src.len());
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col = self.src[line_start..clamped].chars().count() + 1;
        (line_idx + 1, col)
    }

    /// Returns the source text of a 1-indexed line (without trailing `\r`/`\n`).
    pub fn line_text(&self, line_num: usize) -> &str {
        if line_num == 0 || line_num > self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[line_num - 1];
        let end = if line_num < self.line_starts.len() {
            self.line_starts[line_num]
        } else {
            self.src.len()
        };
        self.src[start..end].trim_end_matches(&['\r', '\n'][..])
    }

    /// Zero-copy slice of the source code covered by `span`.
    pub fn slice(&self, span: Span) -> &str {
        let s = span.start.min(self.src.len());
        let e = span.end.min(self.src.len()).max(s);
        &self.src[s..e]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Severity::Error => write!(f, "error"),
            Severity::Warning => write!(f, "warning"),
        }
    }
}

/// Compiler diagnostic with exact source location and human-friendly hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub code: String,
    pub message: String,
    pub span: Span,
    pub hint: Option<String>,
}

impl Diagnostic {
    pub fn error(code: impl Into<String>, message: impl Into<String>, span: Span) -> Self {
        Self {
            severity: Severity::Error,
            code: code.into(),
            message: message.into(),
            span,
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Renders a clean, readable diagnostic pointing directly at the offending source line.
    pub fn render(&self, file: &SourceFile) -> String {
        let (line, col) = file.line_col(self.span.start);
        let line_str = file.line_text(line);
        let line_num_str = line.to_string();
        let pad = " ".repeat(line_num_str.len());

        let highlight_len = if self.span.end > self.span.start {
            let (end_line, end_col) = file.line_col(self.span.end);
            if end_line == line {
                end_col.saturating_sub(col).max(1)
            } else {
                line_str.chars().count().saturating_sub(col - 1).max(1)
            }
        } else {
            1
        };

        let spaces = " ".repeat(col.saturating_sub(1));
        let carets = "^".repeat(highlight_len);

        let mut out = String::new();
        out.push_str(&format!(
            "{}[{}]: {}\n",
            self.severity, self.code, self.message
        ));
        out.push_str(&format!(" {}--> {}:{}:{}\n", pad, file.name, line, col));
        out.push_str(&format!(" {} |\n", pad));
        out.push_str(&format!(" {} | {}\n", line_num_str, line_str));
        out.push_str(&format!(" {} | {}{}\n", pad, spaces, carets));
        if let Some(hint) = &self.hint {
            out.push_str(&format!(" {} = help: {}\n", pad, hint));
        }
        out
    }
}

/// A single registered file inside a multi-file `SourceMap` with its disjoint virtual byte base offset.
#[derive(Debug, Clone)]
pub struct MappedFile {
    pub file: SourceFile,
    pub base_offset: usize,
}

/// Multi-file virtual source map (same architecture as `rustc_span::SourceMap`).
///
/// Assigns every loaded `.div` file a disjoint byte range `[base_offset, base_offset + len + 1)`
/// so 8-byte `Span` values remain globally unique across all files (zero collisions in `TypedProgram.expr_types`)
/// and diagnostics always point to the exact offending file, line, and column!
#[derive(Debug, Clone, Default)]
pub struct SourceMap {
    files: Vec<MappedFile>,
    next_offset: usize,
}

impl SourceMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a `SourceFile` and returns its virtual `base_offset`.
    pub fn add_file(&mut self, file: SourceFile) -> usize {
        let base_offset = self.next_offset;
        // Reserve +1 sentinel byte so EOF spans of file N never collide with byte 0 of file N+1
        self.next_offset += file.src.len() + 1;
        self.files.push(MappedFile { file, base_offset });
        base_offset
    }

    pub fn files(&self) -> &[MappedFile] {
        &self.files
    }

    /// Resolves a global `Span` back to its owning `SourceFile` and local `Span`.
    pub fn lookup(&self, span: Span) -> Option<(&SourceFile, Span)> {
        if self.files.is_empty() {
            return None;
        }
        let idx = match self
            .files
            .binary_search_by_key(&span.start, |mf| mf.base_offset)
        {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let mf = self.files.get(idx)?;
        let local = Span::new(
            span.start.saturating_sub(mf.base_offset),
            span.end.saturating_sub(mf.base_offset),
        );
        Some((&mf.file, local))
    }

    /// Renders a diagnostic with global `Span` against the exact source file it came from.
    pub fn render(&self, diag: &Diagnostic) -> String {
        if let Some((file, local_span)) = self.lookup(diag.span) {
            let mut local_diag = diag.clone();
            local_diag.span = local_span;
            local_diag.render(file)
        } else {
            format!("{}[{}]: {}\n", diag.severity, diag.code, diag.message)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_and_render() {
        let file = SourceFile::new("test.div", "let x = 10\nlet y = \"oops\n");
        assert_eq!(file.line_col(0), (1, 1));
        assert_eq!(file.line_col(11), (2, 1));
        let diag = Diagnostic::error("E0001", "unterminated string literal", Span::new(19, 24))
            .with_hint("add a closing `\"` at the end of the string");
        let rendered = diag.render(&file);
        assert!(rendered.contains("test.div:2:9"));
        assert!(rendered.contains("^^^^^"));
        assert!(rendered.contains("help:"));
    }

    #[test]
    fn source_map_routes_diagnostics_to_correct_file() {
        let mut sm = SourceMap::new();
        let b0 = sm.add_file(SourceFile::new("main.div", "import math\nfn main() {}\n"));
        let b1 = sm.add_file(SourceFile::new("math.div", "pub fn bad() -> i64 {\n    return \"oops\"\n}\n"));
        assert_eq!(b0, 0);
        assert!(b1 > 0);
        let global_span = Span::new(33, 39).shift(b1);
        let diag = Diagnostic::error("E0210", "return type mismatch", global_span);
        let rendered = sm.render(&diag);
        assert!(rendered.contains("math.div:2:12"), "rendered:\n{}", rendered);
        assert!(rendered.contains("return \"oops\""), "rendered:\n{}", rendered);
    }
}
