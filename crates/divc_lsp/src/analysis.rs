use crate::json::Json;
use crate::protocol::{path_to_uri, uri_to_path};
use divc_modules::load_program_with_overrides;
use divc_parser::ast::*;
use divc_sema::{
    check,
    types::{Type, TypedProgram},
};
use divc_span::{Diagnostic, Severity, SourceFile, SourceMap, Span};
use divc_vra::verify;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;

/// Cached analysis snapshot of one open DIV file (recomputed in ~1-3 ms per keystroke!).
pub struct DocSnapshot {
    pub uri: String,
    pub path: PathBuf,
    pub source_file: SourceFile,
    pub source_map: SourceMap,
    pub raw_program: Program,
    pub lowered_program: Program,
    pub typed: TypedProgram,
    pub root_imports: HashMap<String, String>,
    pub diagnostics: Vec<Diagnostic>,
}

/// Multi-file live document workspace managed by `div lsp`.
#[derive(Default)]
pub struct WorkspaceState {
    /// Live unsaved editor buffers: canonical/raw path -> full document text.
    open_buffers: HashMap<PathBuf, String>,
    /// URI -> latest analyzed compiler snapshot.
    snapshots: HashMap<String, DocSnapshot>,
}

impl WorkspaceState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_or_update(&mut self, uri: &str, text: String) -> Vec<Json> {
        let path = uri_to_path(uri);
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        self.open_buffers.insert(canonical.clone(), text.clone());
        self.open_buffers.insert(path.clone(), text.clone());

        let loaded = load_program_with_overrides(&path, &self.open_buffers);
        let mut all_diags = loaded.diagnostics;

        let checked = check(&loaded.program);
        all_diags.extend(checked.diagnostics);

        // Only run VRA if syntax/type checking didn't leave broken shapes, or always run for full feedback!
        let vra = verify(&checked.program, &checked.typed);
        all_diags.extend(vra.diagnostics);

        let source_file = SourceFile::new(path.display().to_string(), text);

        // Build LSP diagnostics belonging to the currently edited root file (byte range [0..=src.len()])
        let root_len = source_file.src.len();
        let lsp_diags: Vec<Json> = all_diags
            .iter()
            .filter(|d| d.span.start <= root_len)
            .map(|d| diagnostic_to_lsp(d, &source_file))
            .collect();

        let snap = DocSnapshot {
            uri: uri.to_string(),
            path,
            source_file,
            source_map: loaded.source_map,
            raw_program: loaded.program,
            lowered_program: checked.program,
            typed: checked.typed,
            root_imports: loaded.root_imports,
            diagnostics: all_diags,
        };
        self.snapshots.insert(uri.to_string(), snap);
        lsp_diags
    }

    pub fn close_doc(&mut self, uri: &str) {
        if let Some(snap) = self.snapshots.remove(uri) {
            let canonical = fs::canonicalize(&snap.path).unwrap_or_else(|_| snap.path.clone());
            self.open_buffers.remove(&canonical);
            self.open_buffers.remove(&snap.path);
        }
    }

    // ========================================================================
    // 1. Hover (`textDocument/hover`)
    // ========================================================================

    pub fn hover(&self, uri: &str, line: usize, character: usize) -> Json {
        let Some(snap) = self.snapshots.get(uri) else {
            return Json::Null;
        };
        let Some(offset) = line_col_to_offset(&snap.source_file.src, line, character) else {
            return Json::Null;
        };

        // 1. Check word under cursor (and optional `alias.word` qualifier)
        let (qual, word, word_span) = word_with_qualifier(&snap.source_file.src, offset);

        // 1a. Keyword quick docs
        if qual.is_none() {
            if let Some(doc) = keyword_hover_doc(&word) {
                return make_hover(doc, word_span, &snap.source_file);
            }
        }

        // 1b. Qualified imported item (`math.manhattan` or `math.Point`)
        if let Some(alias) = &qual {
            if let Some(prefix) = snap.root_imports.get(alias) {
                let full_key = format!("{}{}", prefix, word);
                if let Some(md) = self.describe_symbol(snap, &full_key, Some(&format!("{alias}.{word}"))) {
                    return make_hover(&md, word_span, &snap.source_file);
                }
            }
        }

        // 1c. Local symbol declaration (`fn`, `struct`, `enum`, `interface`)
        if !word.is_empty() {
            if let Some(md) = self.describe_symbol(snap, &word, None) {
                return make_hover(&md, word_span, &snap.source_file);
            }
        }

        // 1d. Tightest typed expression span covering cursor offset (from `divc_sema`)!
        let root_len = snap.source_file.src.len();
        let mut best: Option<(Span, &Type)> = None;
        for (sp, ty) in &snap.typed.expr_types {
            if sp.inst_id == 0
                && sp.start <= offset
                && offset <= sp.end
                && sp.end <= root_len
                && !ty.is_error()
            {
                let better = match best {
                    None => true,
                    Some((prev, _)) => sp.len() <= prev.len(),
                };
                if better {
                    best = Some((*sp, ty));
                }
            }
        }
        if let Some((sp, ty)) = best {
            let md = if !word.is_empty() {
                format!("```div\n{}: {}\n```", word, ty)
            } else {
                format!("```div\n{}\n```", ty)
            };
            return make_hover(&md, sp, &snap.source_file);
        }

        Json::Null
    }

    fn describe_symbol(
        &self,
        snap: &DocSnapshot,
        key: &str,
        display_override: Option<&str>,
    ) -> Option<String> {
        let shown = display_override.unwrap_or(key);
        if let Some(sig) = snap.typed.functions.get(key) {
            let vis = if sig.is_pub { "pub " } else { "" };
            let params: Vec<String> = sig
                .params
                .iter()
                .map(|p| {
                    let m = match p.mode {
                        ParamMode::In => "",
                        ParamMode::Mut => "mut ",
                        ParamMode::Take => "take ",
                    };
                    format!("{}{}: {}", m, p.name, p.ty)
                })
                .collect();
            let ret = if sig.ret == Type::Void {
                String::new()
            } else {
                format!(" -> {}", sig.ret)
            };
            return Some(format!(
                "```div\n{}fn {}({}){}\n```",
                vis,
                shown,
                params.join(", "),
                ret
            ));
        }

        if let Some(sinfo) = snap.typed.structs.get(key) {
            let layout = match sinfo.layout {
                StructLayout::Default => "",
                StructLayout::Soa => "soa ",
                StructLayout::Abi => "abi ",
            };
            let fields: Vec<String> = sinfo
                .fields
                .iter()
                .map(|(fnm, fty)| format!("    {}: {},", fnm, fty))
                .collect();
            return Some(format!(
                "```div\n{}struct {} {{\n{}\n}}\n```",
                layout,
                shown,
                fields.join("\n")
            ));
        }

        if let Some(einfo) = snap.typed.enums.get(key) {
            let variants: Vec<String> = einfo
                .variants
                .iter()
                .map(|v| {
                    if v.fields.is_empty() {
                        format!("    {},", v.name)
                    } else {
                        let fs: Vec<String> = v.fields.iter().map(|t| t.to_string()).collect();
                        format!("    {}({}),", v.name, fs.join(", "))
                    }
                })
                .collect();
            return Some(format!(
                "```div\nenum {} {{\n{}\n}}\n```",
                shown,
                variants.join("\n")
            ));
        }

        // Check generic templates & interfaces in raw_program
        for item in &snap.raw_program.items {
            match item {
                Item::Interface(iface) if iface.name.name == key => {
                    let ms: Vec<String> = iface
                        .methods
                        .iter()
                        .map(|m| format!("    fn {}(...)", m.name.name))
                        .collect();
                    return Some(format!(
                        "```div\ninterface {} {{\n{}\n}}\n```",
                        shown,
                        ms.join("\n")
                    ));
                }
                Item::Struct(s) if s.name.name == key && !s.type_params.is_empty() => {
                    let tps: Vec<&str> = s.type_params.iter().map(|t| t.name.name.as_str()).collect();
                    return Some(format!("```div\nstruct {}<{}> {{ ... }}\n```", shown, tps.join(", ")));
                }
                Item::Enum(e) if e.name.name == key && !e.type_params.is_empty() => {
                    let tps: Vec<&str> = e.type_params.iter().map(|t| t.name.name.as_str()).collect();
                    return Some(format!("```div\nenum {}<{}> {{ ... }}\n```", shown, tps.join(", ")));
                }
                Item::Function(f) if f.name.name == key && !f.type_params.is_empty() => {
                    let tps: Vec<String> = f
                        .type_params
                        .iter()
                        .map(|t| match &t.bound {
                            Some(b) => format!("{}: {}", t.name.name, b.name),
                            None => t.name.name.clone(),
                        })
                        .collect();
                    return Some(format!(
                        "```div\nfn {}<{}>(...) // generic template\n```",
                        shown,
                        tps.join(", ")
                    ));
                }
                _ => {}
            }
        }
        None
    }

    // ========================================================================
    // 2. Go-to-Definition (`textDocument/definition`)
    // ========================================================================

    pub fn goto_definition(&self, uri: &str, line: usize, character: usize) -> Json {
        let Some(snap) = self.snapshots.get(uri) else {
            return Json::Null;
        };
        let Some(offset) = line_col_to_offset(&snap.source_file.src, line, character) else {
            return Json::Null;
        };

        let (qual, word, _) = word_with_qualifier(&snap.source_file.src, offset);
        if word.is_empty() {
            return Json::Null;
        }

        // 1. Cross-file imported item: `alias.item` (e.g. `math.manhattan` -> `utils/math.div`!)
        if let Some(alias) = &qual {
            if let Some(prefix) = snap.root_imports.get(alias) {
                let target_key = format!("{}{}", prefix, word);
                if let Some(loc) = self.find_global_def_location(snap, &target_key) {
                    return loc;
                }
            }
            // Method call `obj.method`: look up `<Type>__<word>` in lowered program!
            for item in &snap.lowered_program.items {
                if let Item::Function(f) = item {
                    if f.name.name.ends_with(&format!("__{}", word)) {
                        return span_to_lsp_location(f.name.span, snap);
                    }
                }
            }
        }

        // 2. Local variable / parameter inside enclosing function or test block
        if qual.is_none() {
            if let Some(local_span) = find_local_def_span(&snap.raw_program, offset, &word) {
                return span_to_lsp_location(local_span, snap);
            }
        }

        // 3. Top-level function, struct, enum, or interface in current file
        if let Some(loc) = self.find_global_def_location(snap, &word) {
            return loc;
        }

        Json::Null
    }

    fn find_global_def_location(&self, snap: &DocSnapshot, key: &str) -> Option<Json> {
        for item in &snap.raw_program.items {
            match item {
                Item::Function(f) if f.name.name == key => {
                    return Some(span_to_lsp_location(f.name.span, snap));
                }
                Item::Struct(s) if s.name.name == key => {
                    return Some(span_to_lsp_location(s.name.span, snap));
                }
                Item::Enum(e) if e.name.name == key => {
                    return Some(span_to_lsp_location(e.name.span, snap));
                }
                Item::Interface(i) if i.name.name == key => {
                    return Some(span_to_lsp_location(i.name.span, snap));
                }
                _ => {}
            }
        }
        None
    }

    // ========================================================================
    // 3. Smart Autocomplete (`textDocument/completion`)
    // ========================================================================

    pub fn completion(&self, uri: &str, line: usize, character: usize) -> Json {
        let Some(snap) = self.snapshots.get(uri) else {
            return Json::Array(Vec::new());
        };
        let Some(offset) = line_col_to_offset(&snap.source_file.src, line, character) else {
            return Json::Array(Vec::new());
        };

        let mut items: Vec<Json> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        // Detect member dot completion: `<ident>.<partial>`
        if let Some(lhs_ident) = dot_completion_receiver(&snap.source_file.src, offset) {
            // Case A: Imported module alias (`math.`)
            if let Some(prefix) = snap.root_imports.get(&lhs_ident) {
                for (name, sig) in &snap.typed.functions {
                    if sig.is_pub {
                        if let Some(short) = name.strip_prefix(prefix) {
                            if seen.insert(short.to_string()) {
                                items.push(completion_item(
                                    short,
                                    3, // Function
                                    &format!("pub fn -> {}", sig.ret),
                                ));
                            }
                        }
                    }
                }
                for (name, sinfo) in &snap.typed.structs {
                    if let Some(short) = name.strip_prefix(prefix) {
                        if seen.insert(short.to_string()) {
                            items.push(completion_item(
                                short,
                                22, // Struct
                                &format!("struct ({} fields)", sinfo.fields.len()),
                            ));
                        }
                    }
                }
                for (name, einfo) in &snap.typed.enums {
                    if let Some(short) = name.strip_prefix(prefix) {
                        if seen.insert(short.to_string()) {
                            items.push(completion_item(
                                short,
                                13, // Enum
                                &format!("enum ({} variants)", einfo.variants.len()),
                            ));
                        }
                    }
                }
                return Json::Array(items);
            }

            // Case B: Enum variant completion (`Shape.` or `Maybe.`)
            if let Some(einfo) = snap.typed.enums.get(&lhs_ident) {
                for v in &einfo.variants {
                    items.push(completion_item(&v.name, 20, &format!("variant of {}", lhs_ident)));
                }
                return Json::Array(items);
            }
            for item in &snap.raw_program.items {
                if let Item::Enum(e) = item {
                    if e.name.name == lhs_ident {
                        for v in &e.variants {
                            items.push(completion_item(
                                &v.name.name,
                                20,
                                &format!("variant of {}", lhs_ident),
                            ));
                        }
                        return Json::Array(items);
                    }
                }
            }

            // Case C: Built-in static constructors (`String.`, `Vec.`, `HashMap.`, `Table.`)
            match lhs_ident.as_str() {
                "String" => {
                    items.push(completion_item("new", 2, "String.new() -> String"));
                    items.push(completion_item("from", 2, "String.from(s: str) -> String"));
                    return Json::Array(items);
                }
                "Vec" => {
                    items.push(completion_item("new", 2, "Vec.new() -> Vec<T>"));
                    return Json::Array(items);
                }
                "HashMap" => {
                    items.push(completion_item("new", 2, "HashMap.new() -> HashMap<K, V>"));
                    return Json::Array(items);
                }
                "Table" => {
                    items.push(completion_item("new", 2, "Table.new(cap: i64) -> Table<T>"));
                    return Json::Array(items);
                }
                "fs" => {
                    items.push(completion_item("read_to_string", 3, "fs.read_to_string(path) -> Result<String, i64>"));
                    items.push(completion_item("write_string", 3, "fs.write_string(path, data) -> Result<i64, i64>"));
                    items.push(completion_item("append_string", 3, "fs.append_string(path, data) -> Result<i64, i64>"));
                    items.push(completion_item("exists", 3, "fs.exists(path) -> bool"));
                    items.push(completion_item("remove", 3, "fs.remove(path) -> Result<i64, i64>"));
                    return Json::Array(items);
                }
                "env" => {
                    items.push(completion_item("get", 3, "env.get(key) -> Result<String, i64>"));
                    items.push(completion_item("set", 3, "env.set(key, val) -> void"));
                    items.push(completion_item("args_count", 3, "env.args_count() -> i64"));
                    items.push(completion_item("arg", 3, "env.arg(index: i64) -> Result<String, i64>"));
                    items.push(completion_item("cwd", 3, "env.cwd() -> Result<String, i64>"));
                    return Json::Array(items);
                }
                "json" => {
                    items.push(completion_item("parse", 3, "json.parse(text) -> Result<json.Value, i64>"));
                    items.push(completion_item("object", 3, "json.object() -> json.Value"));
                    items.push(completion_item("array", 3, "json.array() -> json.Value"));
                    items.push(completion_item("Value", 22, "type: json.Value"));
                    return Json::Array(items);
                }
                "http" => {
                    items.push(completion_item("Server", 22, "http.Server.new(addr)"));
                    items.push(completion_item("Request", 22, "type: http.Request"));
                    items.push(completion_item("Response", 22, "type: http.Response"));
                    return Json::Array(items);
                }
                "tcp" => {
                    items.push(completion_item("bind", 3, "tcp.bind(addr) -> Result<tcp.Listener, i64>"));
                    items.push(completion_item("connect", 3, "tcp.connect(addr) -> Result<tcp.Stream, i64>"));
                    items.push(completion_item("Listener", 22, "type: tcp.Listener"));
                    items.push(completion_item("Stream", 22, "type: tcp.Stream"));
                    return Json::Array(items);
                }
                "db" => {
                    items.push(completion_item("open", 3, "db.open(path) -> Result<db.Store, i64>"));
                    items.push(completion_item("redis_connect", 3, "db.redis_connect(addr) -> Result<db.Redis, i64>"));
                    items.push(completion_item("Store", 22, "type: db.Store"));
                    items.push(completion_item("Redis", 22, "type: db.Redis"));
                    return Json::Array(items);
                }
                "pg" => {
                    items.push(completion_item("connect", 3, "pg.connect(conn_str) -> Result<pg.Client, i64>"));
                    items.push(completion_item("Client", 22, "type: pg.Client"));
                    items.push(completion_item("Rows", 22, "type: pg.Rows"));
                    return Json::Array(items);
                }
                "tls" => {
                    items.push(completion_item("connect", 3, "tls.connect(host, port) -> Result<tls.Stream, i64>"));
                    items.push(completion_item("connect_insecure", 3, "tls.connect_insecure(host, port) -> Result<tls.Stream, i64>"));
                    items.push(completion_item("https_get", 3, "tls.https_get(url) -> Result<String, i64>"));
                    items.push(completion_item("https_get_insecure", 3, "tls.https_get_insecure(url) -> Result<String, i64>"));
                    items.push(completion_item("https_post", 3, "tls.https_post(url, body, content_type) -> Result<String, i64>"));
                    items.push(completion_item("Stream", 22, "type: tls.Stream"));
                    return Json::Array(items);
                }
                "shared" => {
                    items.push(completion_item("new", 2, "shared.new(val: T) -> shared<T>"));
                    return Json::Array(items);
                }
                _ => {}
            }

            // Case D: Variable receiver (`p.`, `s.`, `v.`, `m.`, `c.`)
            if let Some(recv_ty) = infer_local_var_type(snap, offset, &lhs_ident) {
                self.push_type_member_completions(snap, &recv_ty, &mut items, &mut seen);
                if !items.is_empty() {
                    return Json::Array(items);
                }
            }
        }

        // General completion: local vars, functions, structs, enums, interfaces, built-ins, keywords
        for vname in collect_local_var_names(&snap.raw_program, offset) {
            if seen.insert(vname.clone()) {
                items.push(completion_item(&vname, 6, "local variable"));
            }
        }
        for (fname, sig) in &snap.typed.functions {
            if !fname.contains("__") && seen.insert(fname.clone()) {
                items.push(completion_item(fname, 3, &format!("fn -> {}", sig.ret)));
            }
        }
        for sname in snap.typed.structs.keys() {
            if !sname.contains("__") && seen.insert(sname.clone()) {
                items.push(completion_item(sname, 22, "struct"));
            }
        }
        for ename in snap.typed.enums.keys() {
            if !ename.contains("__") && seen.insert(ename.clone()) {
                items.push(completion_item(ename, 13, "enum"));
            }
        }
        for item in &snap.raw_program.items {
            if let Item::Interface(iface) = item {
                if !iface.name.name.contains("__") && seen.insert(iface.name.name.clone()) {
                    items.push(completion_item(&iface.name.name, 8, "interface"));
                }
            }
        }
        for (alias, _) in &snap.root_imports {
            if seen.insert(alias.clone()) {
                items.push(completion_item(alias, 9, "imported module"));
            }
        }

        for (bi, detail) in [
            ("print", "builtin: print values to stdout"),
            ("assert", "builtin: assert(cond[, msg])"),
            ("now_ms", "builtin: monotonic clock in ms -> f64"),
            ("black_box", "builtin: black_box(x: T) -> T (anti-DCE barrier for bench)"),
            ("addr_of", "unsafe builtin: addr_of(s: struct) -> u64"),
            ("slice_ptr", "unsafe builtin: slice_ptr(s: Slice<T>) -> u64"),
            ("ptr_read_u8", "unsafe builtin: ptr_read_u8(addr: u64) -> u64 (volatile)"),
            ("ptr_write_u8", "unsafe builtin: ptr_write_u8(addr: u64, val: u64) (volatile)"),
            ("ptr_read_u16", "unsafe builtin: ptr_read_u16(addr: u64) -> u16 (volatile)"),
            ("ptr_write_u16", "unsafe builtin: ptr_write_u16(addr: u64, val: u16) (volatile)"),
            ("ptr_read_u32", "unsafe builtin: ptr_read_u32(addr: u64) -> u32 (volatile)"),
            ("ptr_write_u32", "unsafe builtin: ptr_write_u32(addr: u64, val: u32) (volatile)"),
            ("ptr_read_u64", "unsafe builtin: ptr_read_u64(addr: u64) -> u64 (volatile)"),
            ("ptr_write_u64", "unsafe builtin: ptr_write_u64(addr: u64, val: u64) (volatile)"),
            ("asm!", "unsafe inline assembly: asm!(\"mfence\")"),
            ("u8", "primitive: 8-bit unsigned integer (1-byte ABI)"),
            ("u16", "primitive: 16-bit unsigned integer (2-byte ABI)"),
            ("u32", "primitive: 32-bit unsigned integer (4-byte ABI)"),
            ("i32", "primitive: 32-bit signed integer (4-byte ABI)"),
            ("Ok", "Result.Ok(value)"),
            ("Err", "Result.Err(error)"),
            ("String", "Owned growable UTF-8 string"),
            ("Vec", "Dynamic contiguous array Vec<T>"),
            ("HashMap", "Hash table HashMap<K, V>"),
            ("Table", "64-byte aligned SoA Table<soa struct>"),
            ("Slice", "Zero-copy fat-pointer Slice<T>"),
            ("Result", "Result<T, E> error handling"),
        ] {
            if seen.insert(bi.to_string()) {
                items.push(completion_item(bi, 14, detail));
            }
        }

        for kw in [
            "fn", "pub", "let", "mut", "take", "in", "struct", "soa", "abi", "enum", "interface",
            "impl", "match", "region", "scope", "unsafe", "import", "test", "bench", "if", "else",
            "while", "for", "return", "true", "false",
        ] {
            if seen.insert(kw.to_string()) {
                items.push(completion_item(kw, 14, "DIV keyword"));
            }
        }

        Json::Array(items)
    }

    fn push_type_member_completions(
        &self,
        snap: &DocSnapshot,
        ty: &Type,
        items: &mut Vec<Json>,
        seen: &mut HashSet<String>,
    ) {
        match ty {
            Type::RegionRef { inner, .. } => {
                self.push_type_member_completions(snap, inner, items, seen);
            }
            Type::OwnedString => {
                for (m, d) in [
                    ("push_str", "mut self, s: str | String"),
                    ("push_i64", "mut self, n: i64"),
                    ("equals", "self, s: str | String -> bool"),
                    ("contains", "self, sub: str | String -> bool"),
                    ("len", "field: i64"),
                    ("free", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::JsonValue => {
                for (m, d) in [
                    ("get", "self, key -> Result<json.Value, i64>"),
                    ("get_str", "self, key -> Result<String, i64>"),
                    ("get_i64", "self, key -> Result<i64, i64>"),
                    ("get_f64", "self, key -> Result<f64, i64>"),
                    ("get_bool", "self, key -> Result<bool, i64>"),
                    ("at", "self, idx: i64 -> Result<json.Value, i64>"),
                    ("at_i64", "self, idx: i64 -> Result<i64, i64>"),
                    ("at_str", "self, idx: i64 -> Result<String, i64>"),
                    ("as_str", "self -> Result<String, i64>"),
                    ("as_i64", "self -> Result<i64, i64>"),
                    ("as_f64", "self -> Result<f64, i64>"),
                    ("as_bool", "self -> Result<bool, i64>"),
                    ("has", "self, key -> bool"),
                    ("is_null", "self -> bool"),
                    ("len", "field: i64"),
                    ("set_str", "mut self, key, val -> void"),
                    ("set_i64", "mut self, key, val: i64 -> void"),
                    ("set_f64", "mut self, key, val: f64 -> void"),
                    ("set_bool", "mut self, key, val: bool -> void"),
                    ("set_null", "mut self, key -> void"),
                    ("set", "mut self, key, val: json.Value -> void"),
                    ("push_str", "mut self, val -> void"),
                    ("push_i64", "mut self, val: i64 -> void"),
                    ("push_f64", "mut self, val: f64 -> void"),
                    ("push_bool", "mut self, val: bool -> void"),
                    ("push", "mut self, val: json.Value -> void"),
                    ("stringify", "self -> String"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "http.Server" => {
                for (m, d) in [
                    ("get", "self, path, handler -> http.Server"),
                    ("post", "self, path, handler -> http.Server"),
                    ("put", "self, path, handler -> http.Server"),
                    ("delete", "self, path, handler -> http.Server"),
                    ("listen", "self -> void"),
                    ("serve_n", "self, count: i64 -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "http.Request" => {
                for (m, d) in [
                    ("method", "self -> String"),
                    ("path", "self -> String"),
                    ("query", "self, key -> Result<String, i64>"),
                    ("query_i64", "self, key -> i64"),
                    ("header", "self, name -> Result<String, i64>"),
                    ("body", "self -> String"),
                    ("json", "self -> Result<json.Value, i64>"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "http.Response" => {
                for (m, d) in [
                    ("header", "mut self, name, value -> void"),
                    ("json", "mut self, status: i64, body -> void"),
                    ("send_json", "mut self, status: i64, val: json.Value -> void"),
                    ("text", "mut self, status: i64, body -> void"),
                    ("json_i64", "mut self, status: i64, key, val: i64 -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "tcp.Listener" => {
                for (m, d) in [
                    ("local_port", "self -> i64"),
                    ("accept", "self -> Result<tcp.Stream, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "tcp.Stream" => {
                for (m, d) in [
                    ("write", "mut self, data -> Result<i64, i64>"),
                    ("read_line", "mut self -> Result<String, i64>"),
                    ("read_bytes", "mut self, max_len: i64 -> Result<String, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "db.Store" => {
                for (m, d) in [
                    ("set", "mut self, key, val -> Result<i64, i64>"),
                    ("set_i64", "mut self, key, val: i64 -> Result<i64, i64>"),
                    ("get", "self, key -> Result<String, i64>"),
                    ("get_i64", "self, key -> Result<i64, i64>"),
                    ("has", "self, key -> bool"),
                    ("delete", "mut self, key -> Result<bool, i64>"),
                    ("len", "self -> i64"),
                    ("compact", "mut self -> Result<i64, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "db.Redis" => {
                for (m, d) in [
                    ("ping", "self -> Result<String, i64>"),
                    ("set", "mut self, key, val -> Result<String, i64>"),
                    ("get", "self, key -> Result<String, i64>"),
                    ("incr", "mut self, key -> Result<i64, i64>"),
                    ("del", "mut self, key -> Result<i64, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "pg.Client" => {
                for (m, d) in [
                    ("ping", "mut self -> Result<i64, i64>"),
                    ("exec", "mut self, sql -> Result<i64, i64>"),
                    ("exec_param", "mut self, sql, param1 -> Result<i64, i64>"),
                    ("query", "mut self, sql -> Result<pg.Rows, i64>"),
                    ("query_param", "mut self, sql, param1 -> Result<pg.Rows, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "pg.Rows" => {
                for (m, d) in [
                    ("len", "self -> i64"),
                    ("cols", "self -> i64"),
                    ("col_name", "self, col: i64 -> String"),
                    ("get_str", "self, row: i64, col: i64 -> String"),
                    ("get_i64", "self, row: i64, col: i64 -> Result<i64, i64>"),
                    ("is_null", "self, row: i64, col: i64 -> bool"),
                    ("free", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "tls.Stream" => {
                for (m, d) in [
                    ("write", "mut self, data -> Result<i64, i64>"),
                    ("read_line", "mut self -> Result<String, i64>"),
                    ("read_bytes", "mut self, max_len: i64 -> Result<String, i64>"),
                    ("close", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Str => {
                items.push(completion_item("len", 5, "field: i64"));
            }
            Type::Generic { name, .. } if name == "Vec" => {
                for (m, d) in [
                    ("push", "mut self, item: T"),
                    ("pop", "mut self -> T"),
                    ("len", "field: i64"),
                    ("free", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Generic { name, .. } if name == "HashMap" => {
                for (m, d) in [
                    ("set", "mut self, key: K, val: V"),
                    ("get", "self, key: K -> V"),
                    ("has", "self, key: K -> bool"),
                    ("len", "field: i64"),
                    ("free", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Generic { name, .. } if name == "Table" => {
                for (m, d) in [
                    ("push", "mut self, row: T"),
                    ("len", "field: i64"),
                    ("free", "self -> void"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Generic { name, .. } if name == "Slice" => {
                items.push(completion_item("len", 5, "field: i64"));
            }
            Type::Generic { name, .. } if name == "Task" => {
                items.push(completion_item("join", 2, "self -> T"));
            }
            Type::Generic { name, .. } if name == "shared" => {
                for (m, d) in [
                    ("clone", "self -> shared<T> (atomic O(1) refcount++)"),
                    ("get", "self -> T"),
                    ("set", "mut self, val: T -> void (Perceus in-place reuse)"),
                    ("ref_count", "self -> i64"),
                    ("is_unique", "self -> bool"),
                ] {
                    if seen.insert(m.to_string()) {
                        items.push(completion_item(m, 2, d));
                    }
                }
            }
            Type::Extern(ename) if ename == "ScopeHandle" => {
                items.push(completion_item("spawn", 2, "self, || expr -> Task<T>"));
            }
            Type::Struct { name, .. } => {
                if let Some(sinfo) = snap.typed.structs.get(name) {
                    for (fname, fty) in &sinfo.fields {
                        if seen.insert(fname.clone()) {
                            items.push(completion_item(fname, 5, &format!("field: {}", fty)));
                        }
                    }
                }
                let method_prefix = format!("{}__", name);
                for (fn_name, sig) in &snap.typed.functions {
                    if let Some(mname) = fn_name.strip_prefix(&method_prefix) {
                        if seen.insert(mname.to_string()) {
                            items.push(completion_item(
                                mname,
                                2,
                                &format!("method -> {}", sig.ret),
                            ));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // ========================================================================
    // 4. Document Symbols (`textDocument/documentSymbol`)
    // ========================================================================

    pub fn document_symbols(&self, uri: &str) -> Json {
        let Some(snap) = self.snapshots.get(uri) else {
            return Json::Array(Vec::new());
        };
        let root_len = snap.source_file.src.len();
        let mut syms = Vec::new();

        for item in &snap.raw_program.items {
            match item {
                Item::Struct(s) if s.span.start <= root_len => {
                    syms.push(doc_symbol(&s.name.name, 23, s.span, s.name.span, &snap.source_file));
                }
                Item::Enum(e) if e.span.start <= root_len => {
                    syms.push(doc_symbol(&e.name.name, 10, e.span, e.name.span, &snap.source_file));
                }
                Item::Interface(i) if i.span.start <= root_len => {
                    syms.push(doc_symbol(&i.name.name, 11, i.span, i.name.span, &snap.source_file));
                }
                Item::Impl(imp) if imp.span.start <= root_len => {
                    for m in &imp.methods {
                        syms.push(doc_symbol(&m.name.name, 6, m.span, m.name.span, &snap.source_file));
                    }
                }
                Item::Function(f) if f.span.start <= root_len => {
                    syms.push(doc_symbol(&f.name.name, 12, f.span, f.name.span, &snap.source_file));
                }
                Item::Test(t) if t.span.start <= root_len => {
                    syms.push(doc_symbol(
                        &format!("test \"{}\"", t.name),
                        12,
                        t.span,
                        t.name_span,
                        &snap.source_file,
                    ));
                }
                Item::Bench(b) if b.span.start <= root_len => {
                    syms.push(doc_symbol(
                        &format!("bench \"{}\"", b.name),
                        12,
                        b.span,
                        b.name_span,
                        &snap.source_file,
                    ));
                }
                _ => {}
            }
        }
        Json::Array(syms)
    }

    // ========================================================================
    // 5. Document Formatting (`textDocument/formatting` — Shift+Alt+F in VS Code!)
    // ========================================================================

    pub fn format_document(&self, uri: &str) -> Json {
        let Some(snap) = self.snapshots.get(uri) else {
            return Json::Array(Vec::new());
        };
        let Ok(out) = divc_fmt::format_source(&snap.source_file.src) else {
            // Never corrupt a buffer that currently has syntax errors while user is typing
            return Json::Array(Vec::new());
        };
        if !out.changed {
            return Json::Array(Vec::new());
        }
        let end_span = Span::new(0, snap.source_file.src.len());
        Json::Array(vec![Json::obj(vec![
            ("range", span_to_lsp_range(end_span, &snap.source_file)),
            ("newText", Json::s(out.formatted)),
        ])])
    }
}

// ============================================================================
// Position, Range, Hover & AST Helper Utilities
// ============================================================================

fn line_col_to_offset(src: &str, target_line: usize, target_col: usize) -> Option<usize> {
    let mut cur_line = 0usize;
    let mut line_start = 0usize;
    for (idx, b) in src.bytes().enumerate() {
        if cur_line == target_line {
            break;
        }
        if b == b'\n' {
            cur_line += 1;
            line_start = idx + 1;
        }
    }
    if cur_line != target_line {
        return Some(src.len());
    }
    let slice = &src[line_start..];
    let mut col = 0usize;
    for (rel_byte, ch) in slice.char_indices() {
        if col == target_col || ch == '\n' {
            return Some(line_start + rel_byte);
        }
        col += ch.len_utf16();
    }
    Some(src.len())
}

fn span_to_lsp_range(span: Span, file: &SourceFile) -> Json {
    let (sl, sc) = file.line_col(span.start);
    let end_off = span.end.max(span.start);
    let (el, ec) = file.line_col(end_off);
    Json::obj(vec![
        (
            "start",
            Json::obj(vec![
                ("line", Json::Int(sl.saturating_sub(1) as i64)),
                ("character", Json::Int(sc.saturating_sub(1) as i64)),
            ]),
        ),
        (
            "end",
            Json::obj(vec![
                ("line", Json::Int(el.saturating_sub(1) as i64)),
                ("character", Json::Int(ec.saturating_sub(1) as i64)),
            ]),
        ),
    ])
}

fn span_to_lsp_location(global_span: Span, snap: &DocSnapshot) -> Json {
    if let Some((file, local_span)) = snap.source_map.lookup(global_span) {
        let target_uri = if file.name == snap.source_file.name {
            snap.uri.clone()
        } else {
            path_to_uri(&PathBuf::from(&file.name))
        };
        Json::obj(vec![
            ("uri", Json::s(target_uri)),
            ("range", span_to_lsp_range(local_span, file)),
        ])
    } else {
        Json::obj(vec![
            ("uri", Json::s(snap.uri.clone())),
            ("range", span_to_lsp_range(global_span, &snap.source_file)),
        ])
    }
}

fn diagnostic_to_lsp(d: &Diagnostic, file: &SourceFile) -> Json {
    let mut msg = d.message.clone();
    if let Some(hint) = &d.hint {
        msg.push_str(&format!("\nhelp: {}", hint));
    }
    let severity = match d.severity {
        Severity::Error => 1,
        Severity::Warning => 2,
    };
    Json::obj(vec![
        ("range", span_to_lsp_range(d.span, file)),
        ("severity", Json::Int(severity)),
        ("code", Json::s(d.code.clone())),
        ("source", Json::s("divc")),
        ("message", Json::s(msg)),
    ])
}

fn make_hover(markdown: &str, span: Span, file: &SourceFile) -> Json {
    Json::obj(vec![
        (
            "contents",
            Json::obj(vec![
                ("kind", Json::s("markdown")),
                ("value", Json::s(markdown)),
            ]),
        ),
        ("range", span_to_lsp_range(span, file)),
    ])
}

fn completion_item(label: &str, kind: i64, detail: &str) -> Json {
    Json::obj(vec![
        ("label", Json::s(label)),
        ("kind", Json::Int(kind)),
        ("detail", Json::s(detail)),
    ])
}

fn doc_symbol(name: &str, kind: i64, full: Span, sel: Span, file: &SourceFile) -> Json {
    Json::obj(vec![
        ("name", Json::s(name)),
        ("kind", Json::Int(kind)),
        ("range", span_to_lsp_range(full, file)),
        ("selectionRange", span_to_lsp_range(sel, file)),
    ])
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn word_with_qualifier(src: &str, offset: usize) -> (Option<String>, String, Span) {
    let bytes = src.as_bytes();
    let clamped = offset.min(bytes.len());
    let mut start = clamped;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = clamped;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    let word = src[start..end].to_string();
    let qual = if start >= 2 && bytes[start - 1] == b'.' {
        let mut qstart = start - 1;
        while qstart > 0 && is_ident_byte(bytes[qstart - 1]) {
            qstart -= 1;
        }
        if qstart < start - 1 {
            Some(src[qstart..start - 1].to_string())
        } else {
            None
        }
    } else {
        None
    };
    (qual, word, Span::new(start, end))
}

fn dot_completion_receiver(src: &str, offset: usize) -> Option<String> {
    let bytes = src.as_bytes();
    let mut pos = offset.min(bytes.len());
    // Skip any partially typed member identifier after `.`
    while pos > 0 && is_ident_byte(bytes[pos - 1]) {
        pos -= 1;
    }
    if pos == 0 || bytes[pos - 1] != b'.' {
        return None;
    }
    let dot_pos = pos - 1;
    let mut start = dot_pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    if start < dot_pos {
        Some(src[start..dot_pos].to_string())
    } else {
        None
    }
}

fn keyword_hover_doc(word: &str) -> Option<&'static str> {
    match word {
        "region" => Some("**DIV Lexical Region Arena (`region name { ... }`)**\n\nO(1) bump-pointer memory arena freed in 1 CPU instruction upon exit — zero GC, zero `'a` lifetimes!"),
        "soa" => Some("**DIV First-Class SoA (`soa struct`)**\n\nStores struct fields in separate 64-byte cache-line aligned columns inside `Table<T>` for SIMD speed."),
        "mut" => Some("**DIV Explicit Mutable Borrow (`mut`)**\n\nEnforced by VRA Law of Exclusivity (zero mutable aliasing) and explicitly visible at call sites."),
        "take" => Some("**DIV Affine Ownership Move (`take`)**\n\nTransfers ownership explicitly; VRA guarantees zero use-after-move (`E0301`)."),
        "interface" => Some("**DIV Lightweight Interface (`interface`)**\n\nDeclares a zero-cost static-dispatch method contract verified at compile time (`E0240`–`E0242`)."),
        "impl" => Some("**DIV Implementation Block (`impl`)**\n\nDefines inherent methods (`impl Type`) or interface implementations (`impl Interface for Type`)."),
        "match" => Some("**DIV Exhaustive Pattern Match (`match`)**\n\nCompiler-proven exhaustive matching (`E0225`) over `enum`, `Result<T, E>`, `bool`, and integers."),
        "test" => Some("**DIV Built-in Native Test (`test \"name\" { ... }`)**\n\nExecuted natively via `div test` in milliseconds and automatically stripped from `--exe` production builds."),
        _ => None,
    }
}

fn find_local_def_span(program: &Program, offset: usize, name: &str) -> Option<Span> {
    for item in &program.items {
        match item {
            Item::Function(f) if f.span.start <= offset && offset <= f.span.end => {
                for p in &f.params {
                    if p.name.name == name {
                        return Some(p.name.span);
                    }
                }
                return find_local_in_block(&f.body, offset, name);
            }
            Item::Impl(imp) if imp.span.start <= offset && offset <= imp.span.end => {
                for m in &imp.methods {
                    if m.span.start <= offset && offset <= m.span.end {
                        for p in &m.params {
                            if p.name.name == name {
                                return Some(p.name.span);
                            }
                        }
                        return find_local_in_block(&m.body, offset, name);
                    }
                }
            }
            Item::Test(t) if t.span.start <= offset && offset <= t.span.end => {
                return find_local_in_block(&t.body, offset, name);
            }
            Item::Bench(b) if b.span.start <= offset && offset <= b.span.end => {
                return find_local_in_block(&b.body, offset, name);
            }
            _ => {}
        }
    }
    None
}

fn find_local_in_block(block: &Block, offset: usize, name: &str) -> Option<Span> {
    for stmt in &block.stmts {
        if stmt.span.start > offset {
            break;
        }
        match &stmt.kind {
            StmtKind::Let { pattern, .. } => {
                if let Some(sp) = find_in_pattern(pattern, name) {
                    return Some(sp);
                }
            }
            StmtKind::For { binding, body, .. }
                if stmt.span.start <= offset && offset <= stmt.span.end =>
            {
                if binding.name == name {
                    return Some(binding.span);
                }
                if let Some(sp) = find_local_in_block(body, offset, name) {
                    return Some(sp);
                }
            }
            StmtKind::While { body, .. }
                if stmt.span.start <= offset && offset <= stmt.span.end =>
            {
                if let Some(sp) = find_local_in_block(body, offset, name) {
                    return Some(sp);
                }
            }
            _ => {}
        }
    }
    None
}

fn find_in_pattern(pat: &Pattern, name: &str) -> Option<Span> {
    match pat {
        Pattern::Ident { name: id, .. } if id.name == name => Some(id.span),
        Pattern::Tuple(ps, _) => ps.iter().find_map(|p| find_in_pattern(p, name)),
        _ => None,
    }
}

fn collect_local_var_names(program: &Program, offset: usize) -> Vec<String> {
    let mut out = Vec::new();
    for item in &program.items {
        match item {
            Item::Function(f) if f.span.start <= offset && offset <= f.span.end => {
                for p in &f.params {
                    out.push(p.name.name.clone());
                }
                collect_vars_in_block(&f.body, offset, &mut out);
            }
            Item::Impl(imp) if imp.span.start <= offset && offset <= imp.span.end => {
                for m in &imp.methods {
                    if m.span.start <= offset && offset <= m.span.end {
                        for p in &m.params {
                            out.push(p.name.name.clone());
                        }
                        collect_vars_in_block(&m.body, offset, &mut out);
                    }
                }
            }
            Item::Test(t) if t.span.start <= offset && offset <= t.span.end => {
                collect_vars_in_block(&t.body, offset, &mut out);
            }
            Item::Bench(b) if b.span.start <= offset && offset <= b.span.end => {
                collect_vars_in_block(&b.body, offset, &mut out);
            }
            _ => {}
        }
    }
    out
}

fn collect_vars_in_block(block: &Block, offset: usize, out: &mut Vec<String>) {
    for stmt in &block.stmts {
        if stmt.span.start > offset {
            break;
        }
        match &stmt.kind {
            StmtKind::Let { pattern, .. } => collect_pat_names(pattern, out),
            StmtKind::For { binding, body, .. }
                if stmt.span.start <= offset && offset <= stmt.span.end =>
            {
                out.push(binding.name.clone());
                collect_vars_in_block(body, offset, out);
            }
            StmtKind::While { body, .. }
                if stmt.span.start <= offset && offset <= stmt.span.end =>
            {
                collect_vars_in_block(body, offset, out);
            }
            _ => {}
        }
    }
}

fn collect_pat_names(pat: &Pattern, out: &mut Vec<String>) {
    match pat {
        Pattern::Ident { name, .. } => out.push(name.name.clone()),
        Pattern::Tuple(ps, _) => {
            for p in ps {
                collect_pat_names(p, out);
            }
        }
    }
}

fn infer_local_var_type(snap: &DocSnapshot, offset: usize, var_name: &str) -> Option<Type> {
    // 1. Check enclosing function parameters in `typed.functions`
    for item in &snap.lowered_program.items {
        if let Item::Function(f) = item {
            if f.span.inst_id == 0 && f.span.start <= offset && offset <= f.span.end {
                if let Some(sig) = snap.typed.functions.get(&f.name.name) {
                    if let Some(p) = sig.params.iter().find(|p| p.name == var_name) {
                        return Some(p.ty.clone());
                    }
                }
                // Check `let var_name = <value>` in body
                if let Some(ty) = find_let_value_type(&f.body, offset, var_name, &snap.typed) {
                    return Some(ty);
                }
            }
        } else if let Item::Test(t) = item {
            if t.span.start <= offset && offset <= t.span.end {
                if let Some(ty) = find_let_value_type(&t.body, offset, var_name, &snap.typed) {
                    return Some(ty);
                }
            }
        } else if let Item::Bench(b) = item {
            if b.span.start <= offset && offset <= b.span.end {
                if let Some(ty) = find_let_value_type(&b.body, offset, var_name, &snap.typed) {
                    return Some(ty);
                }
            }
        }
    }
    None
}

fn find_let_value_type(
    block: &Block,
    offset: usize,
    var_name: &str,
    typed: &TypedProgram,
) -> Option<Type> {
    for stmt in &block.stmts {
        if stmt.span.start > offset {
            break;
        }
        if let StmtKind::Let { pattern, value, .. } = &stmt.kind {
            if let Pattern::Ident { name, .. } = pattern {
                if name.name == var_name {
                    if let Some(ty) = typed.expr_types.get(&value.span) {
                        return Some(ty.clone());
                    }
                }
            }
        }
    }
    None
}
