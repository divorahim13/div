use divc_lexer::lex;
use divc_parser::ast::*;
use divc_parser::parse;
use divc_span::{Diagnostic, SourceFile, SourceMap, Span};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Result of loading a DIV entry file and all its transitive user `import` modules.
pub struct LoadOutput {
    pub program: Program,
    pub source_map: SourceMap,
    pub diagnostics: Vec<Diagnostic>,
    pub modules_loaded: usize,
    pub lex_ms: f64,
    pub parse_ms: f64,
    /// Maps root file import alias (e.g. `"math"`) -> canonical module prefix (e.g. `"utils__math__"`).
    pub root_imports: HashMap<String, String>,
}

#[derive(Debug, Clone)]
struct ModuleSymbols {
    display_name: String,
    prefix: String,
    structs: HashMap<String, bool>,    // name -> is_pub
    enums: HashMap<String, bool>,      // name -> is_pub
    interfaces: HashMap<String, bool>, // name -> is_pub
    functions: HashMap<String, bool>,  // name -> is_pub
}

struct LoadedModule {
    is_root: bool,
    program: Program,
    symbols: ModuleSymbols,
    /// Maps local import alias (e.g. `math` for `import utils.math`) -> target module id.
    imports: HashMap<String, usize>,
}

/// Loads an entry `.div` file and recursively resolves all user `import` modules.
///
/// Guarantees:
/// - **Diamond deduplication:** Each canonical file is lexed, parsed, and compiled at most once.
/// - **Cycle detection (`E0402`):** Rejects circular imports cleanly without stack overflow.
/// - **Visibility enforcement (`E0230`):** Private `fn`/`struct`/`enum` items cannot be accessed cross-module.
/// - **Collision-free mangling:** Private helpers in different modules never collide.
/// - **Unified `SourceMap`:** Every AST `Span` is globally unique across all files for exact diagnostics.
pub fn load_program(entry_path: &Path) -> LoadOutput {
    let empty = HashMap::new();
    load_program_with_overrides(entry_path, &empty)
}

/// Loads an entry `.div` file using optional unsaved in-memory buffer overrides (used by `div lsp`).
pub fn load_program_with_overrides(
    entry_path: &Path,
    overrides: &HashMap<PathBuf, String>,
) -> LoadOutput {
    let mut loader = ModuleLoader::new(entry_path, overrides);
    loader.run(entry_path)
}

struct ModuleLoader<'ov> {
    root_dir: PathBuf,
    /// Resolved external packages from `div.toml` (`package_name -> canonical_root_dir`)
    external_packages: HashMap<String, PathBuf>,
    overrides: &'ov HashMap<PathBuf, String>,
    source_map: SourceMap,
    diagnostics: Vec<Diagnostic>,
    /// Canonical filesystem path -> module id in `modules`
    path_to_id: HashMap<PathBuf, usize>,
    /// Active DFS stack for circular import detection
    loading_stack: Vec<(PathBuf, String)>,
    /// Loaded modules stored in dependency-first order (children before parents, root last)
    modules: Vec<Option<LoadedModule>>,
    /// Order in which module items should be emitted into the merged Program
    emit_order: Vec<usize>,
    /// Tracks used canonical prefixes to prevent any collision
    used_prefixes: HashSet<String>,
    lex_ms: f64,
    parse_ms: f64,
}

impl<'ov> ModuleLoader<'ov> {
    fn new(entry_path: &Path, overrides: &'ov HashMap<PathBuf, String>) -> Self {
        let abs_entry = fs::canonicalize(entry_path).unwrap_or_else(|_| entry_path.to_path_buf());
        let entry_dir = abs_entry
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        // Walk upward to locate `div.toml` project root (like Cargo.toml / go.mod)
        let root_dir = find_project_root(&entry_dir).unwrap_or(entry_dir);
        let mut diagnostics = Vec::new();
        let external_packages = match divc_pkg::resolve_package_roots(&root_dir) {
            Ok(pkgs) => pkgs,
            Err(err) => {
                diagnostics.push(
                    Diagnostic::error(
                        "E0403",
                        format!("failed to resolve `div.toml` package dependencies: {err}"),
                        Span::default(),
                    )
                    .with_hint("check `[dependencies]` in `div.toml` or run `div pkg install`"),
                );
                HashMap::new()
            }
        };

        Self {
            root_dir,
            external_packages,
            overrides,
            source_map: SourceMap::new(),
            diagnostics,
            path_to_id: HashMap::new(),
            loading_stack: Vec::new(),
            modules: Vec::new(),
            emit_order: Vec::new(),
            used_prefixes: HashSet::new(),
            lex_ms: 0.0,
            parse_ms: 0.0,
        }
    }

    fn run(&mut self, entry_path: &Path) -> LoadOutput {
        let entry_display = entry_path.display().to_string();
        let _ = self.load_module(entry_path, &entry_display, true, None);

        // Build lookup snapshot of every loaded module's symbol table
        let symbols_by_id: Vec<Option<ModuleSymbols>> = self
            .modules
            .iter()
            .map(|m| m.as_ref().map(|lm| lm.symbols.clone()))
            .collect();

        // Capture root module's `alias -> prefix` map for IDE/LSP completion & go-to-definition
        let mut root_imports = HashMap::new();
        if let Some(Some(root_mod)) = self.modules.first() {
            for (alias, &target_id) in &root_mod.imports {
                if let Some(Some(tsym)) = symbols_by_id.get(target_id) {
                    root_imports.insert(alias.clone(), tsym.prefix.clone());
                }
            }
        }

        // Qualify each module's AST and enforce cross-module `pub` visibility
        let mut merged_items = Vec::new();
        let mut seen_std_imports: HashSet<String> = HashSet::new();

        for &mod_id in &self.emit_order {
            let Some(mut loaded) = self.modules[mod_id].take() else {
                continue;
            };

            let mut qualifier = ModuleQualifier {
                cur_symbols: &loaded.symbols,
                cur_imports: &loaded.imports,
                all_symbols: &symbols_by_id,
                diagnostics: &mut self.diagnostics,
                local_vars: Vec::new(),
            };

            for item in loaded.program.items.drain(..) {
                match item {
                    Item::Import(imp) => {
                        // Preserve built-in `std.*` imports (deduplicated) for divc_sema
                        if imp.path.first().is_some_and(|p| p.name == "std") {
                            let key = imp
                                .path
                                .iter()
                                .map(|p| p.name.as_str())
                                .collect::<Vec<_>>()
                                .join(".");
                            if seen_std_imports.insert(key) {
                                merged_items.push(Item::Import(imp));
                            }
                        }
                    }
                    Item::Struct(mut s) => {
                        qualifier.qualify_struct(&mut s);
                        merged_items.push(Item::Struct(s));
                    }
                    Item::Enum(mut e) => {
                        qualifier.qualify_enum(&mut e);
                        merged_items.push(Item::Enum(e));
                    }
                    Item::Interface(mut iface) => {
                        qualifier.qualify_interface(&mut iface);
                        merged_items.push(Item::Interface(iface));
                    }
                    Item::Impl(mut imp) => {
                        qualifier.qualify_impl(&mut imp);
                        merged_items.push(Item::Impl(imp));
                    }
                    Item::Function(mut f) => {
                        qualifier.qualify_fn(&mut f);
                        merged_items.push(Item::Function(f));
                    }
                    Item::Test(mut t) => {
                        // Only execute tests defined in the root/target file being tested
                        if loaded.is_root {
                            qualifier.qualify_test(&mut t);
                            merged_items.push(Item::Test(t));
                        }
                    }
                    Item::Bench(mut b) => {
                        // Only execute benchmarks defined in the root/target file being benchmarked
                        if loaded.is_root {
                            qualifier.qualify_bench(&mut b);
                            merged_items.push(Item::Bench(b));
                        }
                    }
                }
            }
        }

        LoadOutput {
            program: Program {
                items: merged_items,
            },
            source_map: std::mem::take(&mut self.source_map),
            diagnostics: std::mem::take(&mut self.diagnostics),
            modules_loaded: self.emit_order.len(),
            lex_ms: self.lex_ms,
            parse_ms: self.parse_ms,
            root_imports,
        }
    }

    fn load_module(
        &mut self,
        file_path: &Path,
        module_display: &str,
        is_root: bool,
        import_span: Option<Span>,
    ) -> Option<usize> {
        let canonical = fs::canonicalize(file_path).unwrap_or_else(|_| file_path.to_path_buf());

        // Check for circular import cycle
        if let Some(pos) = self.loading_stack.iter().position(|(p, _)| *p == canonical) {
            let mut cycle: Vec<String> = self.loading_stack[pos..]
                .iter()
                .map(|(_, name)| name.clone())
                .collect();
            cycle.push(module_display.to_string());
            let span = import_span.unwrap_or_default();
            self.diagnostics.push(
                Diagnostic::error(
                    "E0402",
                    format!("circular import detected: {}", cycle.join(" -> ")),
                    span,
                )
                .with_hint("break the dependency cycle by extracting shared types into a third module"),
            );
            return None;
        }

        // Diamond deduplication: already loaded!
        if let Some(&existing_id) = self.path_to_id.get(&canonical) {
            return Some(existing_id);
        }

        let src = if let Some(ov) = self
            .overrides
            .get(&canonical)
            .or_else(|| self.overrides.get(file_path))
        {
            ov.clone()
        } else {
            match fs::read_to_string(&canonical) {
                Ok(s) => s,
                Err(err) => {
                    let span = import_span.unwrap_or_default();
                    self.diagnostics.push(Diagnostic::error(
                        "E0401",
                        format!(
                            "failed to read module `{}` ({}): {}",
                            module_display,
                            file_path.display(),
                            err
                        ),
                        span,
                    ));
                    return None;
                }
            }
        };

        let display_path = file_path.display().to_string();
        let base_offset = self
            .source_map
            .add_file(SourceFile::new(display_path, src.clone()));

        let t0 = Instant::now();
        let lexed = lex(&src);
        let t1 = Instant::now();
        let mut parsed = parse(&src, &lexed.tokens);
        let t2 = Instant::now();

        self.lex_ms += t1.duration_since(t0).as_secs_f64() * 1000.0;
        self.parse_ms += t2.duration_since(t1).as_secs_f64() * 1000.0;

        for mut d in lexed.diagnostics {
            d.span = d.span.shift(base_offset);
            self.diagnostics.push(d);
        }
        for mut d in parsed.diagnostics {
            d.span = d.span.shift(base_offset);
            self.diagnostics.push(d);
        }

        // Shift all AST spans into global SourceMap coordinate space
        shift_program(&mut parsed.program, base_offset);

        // Reserve module ID
        let mod_id = self.modules.len();
        self.modules.push(None);
        self.path_to_id.insert(canonical.clone(), mod_id);
        self.loading_stack
            .push((canonical.clone(), module_display.to_string()));

        // Collect local symbol visibility table
        let prefix = if is_root {
            String::new()
        } else {
            self.allocate_prefix(module_display, mod_id)
        };

        let mut structs = HashMap::new();
        let mut enums = HashMap::new();
        let mut interfaces = HashMap::new();
        let mut functions = HashMap::new();

        for item in &parsed.program.items {
            match item {
                Item::Struct(s) => {
                    structs.insert(s.name.name.clone(), s.is_pub);
                }
                Item::Enum(e) => {
                    enums.insert(e.name.name.clone(), e.is_pub);
                }
                Item::Interface(iface) => {
                    interfaces.insert(iface.name.name.clone(), iface.is_pub);
                }
                Item::Function(f) => {
                    functions.insert(f.name.name.clone(), f.is_pub);
                }
                Item::Import(_) | Item::Impl(_) | Item::Test(_) | Item::Bench(_) => {}
            }
        }

        // Resolve all non-`std` user `import` declarations recursively
        let cur_dir = canonical
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| self.root_dir.clone());
        let mut imports = HashMap::new();

        let import_decls: Vec<ImportDecl> = parsed
            .program
            .items
            .iter()
            .filter_map(|it| match it {
                Item::Import(imp) => Some(imp.clone()),
                _ => None,
            })
            .collect();

        for imp in import_decls {
            if imp.path.first().is_some_and(|p| p.name == "std") {
                continue;
            }
            let mod_name = imp
                .path
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            let alias = imp.path.last().unwrap().name.clone();

            match self.resolve_import_file(&cur_dir, &imp.path) {
                Some(resolved_path) => {
                    if let Some(child_id) =
                        self.load_module(&resolved_path, &mod_name, false, Some(imp.span))
                    {
                        imports.insert(alias, child_id);
                    }
                }
                None => {
                    let expected_rel = format!(
                        "{}.div",
                        imp.path
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join("/")
                    );
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0401",
                            format!("cannot find module `{}`", mod_name),
                            imp.span,
                        )
                        .with_hint(format!(
                            "create `{}` relative to `{}` or project root `{}`",
                            expected_rel,
                            cur_dir.display(),
                            self.root_dir.display()
                        )),
                    );
                }
            }
        }

        self.loading_stack.pop();

        let symbols = ModuleSymbols {
            display_name: module_display.to_string(),
            prefix,
            structs,
            enums,
            interfaces,
            functions,
        };

        self.modules[mod_id] = Some(LoadedModule {
            is_root,
            program: parsed.program,
            symbols,
            imports,
        });
        self.emit_order.push(mod_id);

        Some(mod_id)
    }

    fn allocate_prefix(&mut self, module_display: &str, mod_id: usize) -> String {
        let sanitized: String = module_display
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let base = format!("{}__", sanitized.replace('.', "__"));
        if self.used_prefixes.insert(base.clone()) {
            base
        } else {
            let unique = format!("m{}__{}", mod_id, base);
            self.used_prefixes.insert(unique.clone());
            unique
        }
    }

    fn resolve_import_file(&self, cur_dir: &Path, path: &[Ident]) -> Option<PathBuf> {
        let rel_segments: Vec<&str> = path.iter().map(|i| i.name.as_str()).collect();

        // 1. Check external packages resolved from `div.toml` (e.g., `import mathkit` or `import mathkit.stats`)
        if let Some(&first_seg) = rel_segments.first() {
            let pkg_root_opt = self.external_packages.get(first_seg).or_else(|| {
                let hyphenated = first_seg.replace('_', "-");
                self.external_packages.get(&hyphenated)
            });
            if let Some(pkg_root) = pkg_root_opt {
                if let Some(found) = resolve_in_package_root(pkg_root, &rel_segments) {
                    return Some(found);
                }
            }
        }

        // 2. Local project & relative file resolution
        let mut file_rel = PathBuf::new();
        for (idx, seg) in rel_segments.iter().enumerate() {
            if idx + 1 == rel_segments.len() {
                file_rel.push(format!("{}.div", seg));
            } else {
                file_rel.push(seg);
            }
        }

        let mut mod_dir_rel = PathBuf::new();
        for seg in &rel_segments {
            mod_dir_rel.push(seg);
        }
        mod_dir_rel.push("mod.div");

        let mut candidates = vec![
            cur_dir.join(&file_rel),
            self.root_dir.join(&file_rel),
            cur_dir.join(&mod_dir_rel),
            self.root_dir.join(&mod_dir_rel),
            self.root_dir.join("src").join(&file_rel),
            self.root_dir.join("src").join(&mod_dir_rel),
        ];
        if let Some(parent) = cur_dir.parent() {
            candidates.push(parent.join(&file_rel));
            candidates.push(parent.join(&mod_dir_rel));
        }

        candidates.into_iter().find(|p| p.is_file())
    }
}

fn resolve_in_package_root(pkg_root: &Path, segments: &[&str]) -> Option<PathBuf> {
    if segments.len() == 1 {
        let name = segments[0];
        let candidates = [
            pkg_root.join("src").join("lib.div"),
            pkg_root.join("lib.div"),
            pkg_root.join("src").join(format!("{name}.div")),
            pkg_root.join(format!("{name}.div")),
            pkg_root.join("src").join("mod.div"),
            pkg_root.join("mod.div"),
        ];
        return candidates.into_iter().find(|p| p.is_file());
    }

    let sub = &segments[1..];
    let mut file_rel = PathBuf::new();
    for (idx, seg) in sub.iter().enumerate() {
        if idx + 1 == sub.len() {
            file_rel.push(format!("{seg}.div"));
        } else {
            file_rel.push(seg);
        }
    }
    let mut dir_mod_rel = PathBuf::new();
    for seg in sub {
        dir_mod_rel.push(seg);
    }
    dir_mod_rel.push("mod.div");

    let candidates = [
        pkg_root.join("src").join(&file_rel),
        pkg_root.join(&file_rel),
        pkg_root.join("src").join(&dir_mod_rel),
        pkg_root.join(&dir_mod_rel),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn find_project_root(start_dir: &Path) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        if dir.join("div.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

// ============================================================================
// AST Qualification & Cross-Module Visibility Checker (`E0230`, `E0231`)
// ============================================================================

struct ModuleQualifier<'a> {
    cur_symbols: &'a ModuleSymbols,
    cur_imports: &'a HashMap<String, usize>,
    all_symbols: &'a [Option<ModuleSymbols>],
    diagnostics: &'a mut Vec<Diagnostic>,
    local_vars: Vec<HashSet<String>>,
}

impl<'a> ModuleQualifier<'a> {
    fn push_scope(&mut self) {
        self.local_vars.push(HashSet::new());
    }

    fn pop_scope(&mut self) {
        self.local_vars.pop();
    }

    fn add_local(&mut self, name: &str) {
        if let Some(scope) = self.local_vars.last_mut() {
            scope.insert(name.to_string());
        }
    }

    fn bind_pattern(&mut self, pat: &Pattern) {
        match pat {
            Pattern::Ident { name, .. } => self.add_local(&name.name),
            Pattern::Tuple(pats, _) => {
                for p in pats {
                    self.bind_pattern(p);
                }
            }
        }
    }

    fn is_local(&self, name: &str) -> bool {
        self.local_vars.iter().rev().any(|s| s.contains(name))
    }

    fn imported_module(&self, alias: &str) -> Option<&'a ModuleSymbols> {
        let &id = self.cur_imports.get(alias)?;
        self.all_symbols.get(id)?.as_ref()
    }

    fn qualify_type_params(&mut self, tps: &mut [TypeParam]) {
        for tp in tps {
            if let Some(bound) = &mut tp.bound {
                if !self.cur_symbols.prefix.is_empty()
                    && self.cur_symbols.interfaces.contains_key(&bound.name)
                {
                    bound.name = format!("{}{}", self.cur_symbols.prefix, bound.name);
                }
            }
        }
    }

    fn qualify_struct(&mut self, s: &mut StructDecl) {
        self.qualify_type_params(&mut s.type_params);
        if !self.cur_symbols.prefix.is_empty() {
            s.name.name = format!("{}{}", self.cur_symbols.prefix, s.name.name);
        }
        for f in &mut s.fields {
            self.qualify_type(&mut f.ty);
        }
    }

    fn qualify_enum(&mut self, e: &mut EnumDecl) {
        self.qualify_type_params(&mut e.type_params);
        if !self.cur_symbols.prefix.is_empty() {
            e.name.name = format!("{}{}", self.cur_symbols.prefix, e.name.name);
        }
        for v in &mut e.variants {
            for fty in &mut v.fields {
                self.qualify_type(fty);
            }
        }
    }

    fn qualify_interface(&mut self, iface: &mut InterfaceDecl) {
        if !self.cur_symbols.prefix.is_empty() {
            iface.name.name = format!("{}{}", self.cur_symbols.prefix, iface.name.name);
        }
        for m in &mut iface.methods {
            for p in &mut m.params {
                self.qualify_type(&mut p.ty);
            }
            if let Some(ret) = &mut m.return_type {
                self.qualify_type(ret);
            }
        }
    }

    fn qualify_impl(&mut self, imp: &mut ImplDecl) {
        self.qualify_type_params(&mut imp.type_params);
        if let Some(iface_path) = &mut imp.interface {
            if iface_path.len() == 1 {
                let name = &iface_path[0].name;
                if !self.cur_symbols.prefix.is_empty()
                    && self.cur_symbols.interfaces.contains_key(name)
                {
                    iface_path[0].name = format!("{}{}", self.cur_symbols.prefix, name);
                }
            } else if iface_path.len() == 2 {
                let alias = iface_path[0].name.clone();
                let iname = iface_path[1].name.clone();
                let full_span = iface_path[0].span.merge(iface_path[1].span);
                if let Some(target) = self.imported_module(&alias) {
                    if let Some(&is_pub) = target.interfaces.get(&iname) {
                        if !is_pub {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0230",
                                    format!("interface `{}.{}` is private", alias, iname),
                                    full_span,
                                )
                                .with_hint(format!(
                                    "mark it as `pub interface {}` in module `{}`",
                                    iname, target.display_name
                                )),
                            );
                        }
                        *iface_path = vec![Ident {
                            name: format!("{}{}", target.prefix, iname),
                            span: full_span,
                        }];
                    } else {
                        self.diagnostics.push(Diagnostic::error(
                            "E0231",
                            format!(
                                "module `{}` has no interface named `{}`",
                                target.display_name, iname
                            ),
                            iface_path[1].span,
                        ));
                    }
                }
            }
        }
        self.qualify_type(&mut imp.target_type);
        for m in &mut imp.methods {
            // Do NOT mangle method name here — `divc_sema` mangles `Type__method`!
            self.qualify_type_params(&mut m.type_params);
            for p in &mut m.params {
                self.qualify_type(&mut p.ty);
            }
            if let Some(ret) = &mut m.return_type {
                self.qualify_type(ret);
            }
            self.local_vars.clear();
            self.push_scope();
            for p in &m.params {
                self.add_local(&p.name.name);
            }
            self.qualify_block(&mut m.body);
            self.pop_scope();
        }
    }

    fn qualify_fn(&mut self, f: &mut FnDecl) {
        self.qualify_type_params(&mut f.type_params);
        if !self.cur_symbols.prefix.is_empty() {
            f.name.name = format!("{}{}", self.cur_symbols.prefix, f.name.name);
        }
        for p in &mut f.params {
            self.qualify_type(&mut p.ty);
        }
        if let Some(ret) = &mut f.return_type {
            self.qualify_type(ret);
        }
        self.local_vars.clear();
        self.push_scope();
        for p in &f.params {
            self.add_local(&p.name.name);
        }
        self.qualify_block(&mut f.body);
        self.pop_scope();
    }

    fn qualify_test(&mut self, t: &mut TestDecl) {
        self.local_vars.clear();
        self.push_scope();
        self.qualify_block(&mut t.body);
        self.pop_scope();
    }

    fn qualify_bench(&mut self, b: &mut BenchDecl) {
        self.local_vars.clear();
        self.push_scope();
        self.qualify_block(&mut b.body);
        self.pop_scope();
    }

    fn qualify_type(&mut self, ty: &mut TypeExpr) {
        match &mut ty.kind {
            TypeKind::RegionRef { inner, .. } => self.qualify_type(inner),
            TypeKind::Tuple(elems) => {
                for e in elems {
                    self.qualify_type(e);
                }
            }
            TypeKind::Named { path, generics } => {
                for g in generics {
                    self.qualify_type(g);
                }
                if path.len() == 1 {
                    let name = &path[0].name;
                    if !self.cur_symbols.prefix.is_empty()
                        && (self.cur_symbols.structs.contains_key(name)
                            || self.cur_symbols.enums.contains_key(name))
                    {
                        path[0].name = format!("{}{}", self.cur_symbols.prefix, name);
                    }
                } else if path.len() == 2 {
                    let alias = path[0].name.clone();
                    let type_name = path[1].name.clone();
                    let full_span = path[0].span.merge(path[1].span);
                    if let Some(target) = self.imported_module(&alias) {
                        if let Some(&is_pub) = target
                            .structs
                            .get(&type_name)
                            .or_else(|| target.enums.get(&type_name))
                        {
                            if !is_pub {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "E0230",
                                        format!("type `{}.{}` is private", alias, type_name),
                                        full_span,
                                    )
                                    .with_hint(format!(
                                        "mark `{}` as `pub` in module `{}`",
                                        type_name, target.display_name
                                    )),
                                );
                            }
                            *path = vec![Ident {
                                name: format!("{}{}", target.prefix, type_name),
                                span: full_span,
                            }];
                        } else {
                            self.diagnostics.push(Diagnostic::error(
                                "E0231",
                                format!(
                                    "module `{}` has no type named `{}`",
                                    target.display_name, type_name
                                ),
                                path[1].span,
                            ));
                        }
                    }
                }
            }
        }
    }

    fn qualify_block(&mut self, block: &mut Block) {
        self.push_scope();
        for stmt in &mut block.stmts {
            self.qualify_stmt(stmt);
        }
        if let Some(tail) = &mut block.tail_expr {
            self.qualify_expr(tail);
        }
        self.pop_scope();
    }

    fn qualify_stmt(&mut self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let { pattern, ty, value } => {
                if let Some(t) = ty {
                    self.qualify_type(t);
                }
                self.qualify_expr(value);
                self.bind_pattern(pattern);
            }
            StmtKind::Assign { target, value, .. } => {
                self.qualify_expr(target);
                self.qualify_expr(value);
            }
            StmtKind::Return(opt) => {
                if let Some(e) = opt {
                    self.qualify_expr(e);
                }
            }
            StmtKind::While { cond, body } => {
                self.qualify_expr(cond);
                self.qualify_block(body);
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                self.qualify_expr(iter);
                self.push_scope();
                self.add_local(&binding.name);
                self.qualify_block(body);
                self.pop_scope();
            }
            StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Expr(e) => self.qualify_expr(e),
        }
    }

    fn qualify_expr(&mut self, expr: &mut Expr) {
        match &mut expr.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::String(_) | ExprKind::Bool(_) => {}
            ExprKind::Ident(name) => {
                if !self.is_local(name)
                    && !self.cur_symbols.prefix.is_empty()
                    && self.cur_symbols.functions.contains_key(name)
                {
                    *name = format!("{}{}", self.cur_symbols.prefix, name);
                }
            }
            ExprKind::Tuple(elems) => {
                for e in elems {
                    self.qualify_expr(e);
                }
            }
            ExprKind::Unary { expr: inner, .. } | ExprKind::Try(inner) => {
                self.qualify_expr(inner);
            }
            ExprKind::Binary { left, right, .. } => {
                self.qualify_expr(left);
                self.qualify_expr(right);
            }
            ExprKind::Index { target, index } => {
                self.qualify_expr(target);
                self.qualify_expr(index);
            }
            ExprKind::StructLit {
                path,
                type_args,
                fields,
            } => {
                for ta in type_args {
                    self.qualify_type(ta);
                }
                for f in fields {
                    self.qualify_expr(&mut f.value);
                }
                if path.len() == 1 {
                    let name = &path[0].name;
                    if !self.cur_symbols.prefix.is_empty()
                        && self.cur_symbols.structs.contains_key(name)
                    {
                        path[0].name = format!("{}{}", self.cur_symbols.prefix, name);
                    }
                } else if path.len() == 2 {
                    let alias = path[0].name.clone();
                    let sname = path[1].name.clone();
                    let full_span = path[0].span.merge(path[1].span);
                    if let Some(target) = self.imported_module(&alias) {
                        if let Some(&is_pub) = target.structs.get(&sname) {
                            if !is_pub {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "E0230",
                                        format!("struct `{}.{}` is private", alias, sname),
                                        full_span,
                                    )
                                    .with_hint(format!(
                                        "mark it as `pub struct {}` in module `{}`",
                                        sname, target.display_name
                                    )),
                                );
                            }
                            *path = vec![Ident {
                                name: format!("{}{}", target.prefix, sname),
                                span: full_span,
                            }];
                        } else {
                            self.diagnostics.push(Diagnostic::error(
                                "E0231",
                                format!(
                                    "module `{}` has no struct named `{}`",
                                    target.display_name, sname
                                ),
                                path[1].span,
                            ));
                        }
                    }
                }
            }
            ExprKind::Call {
                callee,
                type_args,
                args,
            } => {
                for ta in type_args {
                    self.qualify_type(ta);
                }
                for a in args {
                    self.qualify_expr(&mut a.expr);
                }
                self.qualify_call_callee(callee);
            }
            ExprKind::TypeApply { target, type_args } => {
                for ta in type_args {
                    self.qualify_type(ta);
                }
                // Qualify `Maybe<i64>` or `math.Maybe<i64>`
                if let ExprKind::Ident(ename) = &mut target.kind {
                    if !self.is_local(ename)
                        && !self.cur_symbols.prefix.is_empty()
                        && (self.cur_symbols.enums.contains_key(ename)
                            || self.cur_symbols.structs.contains_key(ename)
                            || self.cur_symbols.functions.contains_key(ename))
                    {
                        *ename = format!("{}{}", self.cur_symbols.prefix, ename);
                    }
                } else {
                    self.qualify_expr(target);
                }
            }
            ExprKind::Field { target, field } => {
                // Case 1: Imported module unit enum variant `math.Sign.Positive`
                if let ExprKind::Field {
                    target: inner_t,
                    field: enum_ident,
                } = &mut target.kind
                {
                    if let ExprKind::Ident(alias) = &inner_t.kind {
                        if !self.is_local(alias) {
                            let alias_clone = alias.clone();
                            let ename = enum_ident.name.clone();
                            let enum_span = inner_t.span.merge(enum_ident.span);
                            if let Some(target_mod) = self.imported_module(&alias_clone) {
                                if let Some(&is_pub) = target_mod.enums.get(&ename) {
                                    if !is_pub {
                                        self.diagnostics.push(
                                            Diagnostic::error(
                                                "E0230",
                                                format!("enum `{}.{}` is private", alias_clone, ename),
                                                enum_span,
                                            )
                                            .with_hint(format!(
                                                "mark it as `pub enum {}` in module `{}`",
                                                ename, target_mod.display_name
                                            )),
                                        );
                                    }
                                    target.kind =
                                        ExprKind::Ident(format!("{}{}", target_mod.prefix, ename));
                                    return;
                                } else {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0231",
                                        format!(
                                            "module `{}` has no enum named `{}`",
                                            target_mod.display_name, ename
                                        ),
                                        enum_ident.span,
                                    ));
                                    return;
                                }
                            }
                        }
                    }
                }

                // Case 2: `alias.fn_name` (function pointer) or local `Enum.Variant`
                if let ExprKind::Ident(alias) = &target.kind {
                    if !self.is_local(alias) {
                        let alias_clone = alias.clone();
                        if let Some(target_mod) = self.imported_module(&alias_clone) {
                            let fname = field.name.clone();
                            if let Some(&is_pub) = target_mod.functions.get(&fname) {
                                if !is_pub {
                                    self.diagnostics.push(
                                        Diagnostic::error(
                                            "E0230",
                                            format!(
                                                "function `{}.{}` is private",
                                                alias_clone, fname
                                            ),
                                            expr.span,
                                        )
                                        .with_hint(format!(
                                            "mark it as `pub fn {}` in module `{}`",
                                            fname, target_mod.display_name
                                        )),
                                    );
                                }
                                expr.kind =
                                    ExprKind::Ident(format!("{}{}", target_mod.prefix, fname));
                                return;
                            } else {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0231",
                                    format!(
                                        "module `{}` has no item named `{}`",
                                        target_mod.display_name, fname
                                    ),
                                    field.span,
                                ));
                                return;
                            }
                        } else if !self.cur_symbols.prefix.is_empty()
                            && self.cur_symbols.enums.contains_key(&alias_clone)
                        {
                            target.kind =
                                ExprKind::Ident(format!("{}{}", self.cur_symbols.prefix, alias_clone));
                            return;
                        }
                    }
                }

                self.qualify_expr(target);
            }
            ExprKind::Region { body, .. } | ExprKind::Unsafe(body) => self.qualify_block(body),
            ExprKind::InlineAsm { .. } => {}
            ExprKind::RegionAlloc { expr: inner, .. } => self.qualify_expr(inner),
            ExprKind::Scope { handle, body } => {
                self.push_scope();
                self.add_local(&handle.name);
                self.qualify_block(body);
                self.pop_scope();
            }
            ExprKind::Closure { params, body } => {
                self.push_scope();
                for p in params {
                    self.add_local(&p.name);
                }
                self.qualify_expr(body);
                self.pop_scope();
            }
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                self.qualify_expr(cond);
                self.qualify_block(then_block);
                if let Some(el) = else_branch {
                    self.qualify_expr(el);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                self.qualify_expr(scrutinee);
                for arm in arms {
                    self.qualify_match_pattern(&mut arm.pattern);
                    self.push_scope();
                    if let MatchPattern::Variant { bindings, .. } = &arm.pattern {
                        for b in bindings {
                            self.add_local(&b.name);
                        }
                    }
                    self.qualify_expr(&mut arm.body);
                    self.pop_scope();
                }
            }
            ExprKind::Block(b) => self.qualify_block(b),
        }
    }

    fn qualify_call_callee(&mut self, callee: &mut Expr) {
        // Case 1: Imported module enum payload constructor `math.Shape.Circle(...)`
        if let ExprKind::Field { target, .. } = &mut callee.kind {
            if let ExprKind::Field {
                target: inner_t,
                field: enum_ident,
            } = &mut target.kind
            {
                if let ExprKind::Ident(alias) = &inner_t.kind {
                    if !self.is_local(alias) {
                        let alias_clone = alias.clone();
                        let ename = enum_ident.name.clone();
                        let enum_span = inner_t.span.merge(enum_ident.span);
                        if let Some(target_mod) = self.imported_module(&alias_clone) {
                            if let Some(&is_pub) = target_mod.enums.get(&ename) {
                                if !is_pub {
                                    self.diagnostics.push(
                                        Diagnostic::error(
                                            "E0230",
                                            format!("enum `{}.{}` is private", alias_clone, ename),
                                            enum_span,
                                        )
                                        .with_hint(format!(
                                            "mark it as `pub enum {}` in module `{}`",
                                            ename, target_mod.display_name
                                        )),
                                    );
                                }
                                target.kind =
                                    ExprKind::Ident(format!("{}{}", target_mod.prefix, ename));
                                return;
                            } else {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0231",
                                    format!(
                                        "module `{}` has no enum named `{}`",
                                        target_mod.display_name, ename
                                    ),
                                    enum_ident.span,
                                ));
                                return;
                            }
                        }
                    }
                }
            }
        }

        // Case 2: Imported module function call `math.add(1, 2)` or local enum `Shape.Circle(r)`
        if let ExprKind::Field { target, field } = &mut callee.kind {
            if let ExprKind::Ident(alias) = &target.kind {
                if !self.is_local(alias) {
                    let alias_clone = alias.clone();
                    if let Some(target_mod) = self.imported_module(&alias_clone) {
                        let fname = field.name.clone();
                        if let Some(&is_pub) = target_mod.functions.get(&fname) {
                            if !is_pub {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "E0230",
                                        format!("function `{}.{}` is private", alias_clone, fname),
                                        callee.span,
                                    )
                                    .with_hint(format!(
                                        "mark it as `pub fn {}(...)` in module `{}`",
                                        fname, target_mod.display_name
                                    )),
                                );
                            }
                            callee.kind =
                                ExprKind::Ident(format!("{}{}", target_mod.prefix, fname));
                            return;
                        } else {
                            self.diagnostics.push(Diagnostic::error(
                                "E0231",
                                format!(
                                    "module `{}` has no function named `{}`",
                                    target_mod.display_name, fname
                                ),
                                field.span,
                            ));
                            return;
                        }
                    } else if !self.cur_symbols.prefix.is_empty()
                        && self.cur_symbols.enums.contains_key(&alias_clone)
                    {
                        target.kind =
                            ExprKind::Ident(format!("{}{}", self.cur_symbols.prefix, alias_clone));
                        return;
                    }
                }
            }
        }

        // Case 3: Local bare function call or method call on expression
        self.qualify_expr(callee);
    }

    fn qualify_match_pattern(&mut self, pat: &mut MatchPattern) {
        if let MatchPattern::Variant { path, .. } = pat {
            if path.len() == 3 {
                // `math.Sign.Positive` -> `utils__math__Sign.Positive`
                let alias = path[0].name.clone();
                let ename = path[1].name.clone();
                let enum_span = path[0].span.merge(path[1].span);
                if let Some(target_mod) = self.imported_module(&alias) {
                    if let Some(&is_pub) = target_mod.enums.get(&ename) {
                        if !is_pub {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0230",
                                    format!("enum `{}.{}` is private", alias, ename),
                                    enum_span,
                                )
                                .with_hint(format!(
                                    "mark it as `pub enum {}` in module `{}`",
                                    ename, target_mod.display_name
                                )),
                            );
                        }
                        let variant = path[2].clone();
                        *path = vec![
                            Ident {
                                name: format!("{}{}", target_mod.prefix, ename),
                                span: enum_span,
                            },
                            variant,
                        ];
                    } else {
                        self.diagnostics.push(Diagnostic::error(
                            "E0231",
                            format!(
                                "module `{}` has no enum named `{}`",
                                target_mod.display_name, ename
                            ),
                            path[1].span,
                        ));
                    }
                }
            } else if path.len() == 2 {
                // Local enum `Sign.Positive` -> `utils__math__Sign.Positive`
                if !self.cur_symbols.prefix.is_empty()
                    && self.cur_symbols.enums.contains_key(&path[0].name)
                {
                    path[0].name = format!("{}{}", self.cur_symbols.prefix, path[0].name);
                }
            }
        }
    }
}

// ============================================================================
// Recursive AST Span Shifter (maps file-local spans into global SourceMap space)
// ============================================================================

fn shift_program(program: &mut Program, offset: usize) {
    if offset == 0 {
        return;
    }
    for item in &mut program.items {
        shift_item(item, offset);
    }
}

fn shift_ident(id: &mut Ident, offset: usize) {
    id.span = id.span.shift(offset);
}

fn shift_attrs(attrs: &mut [Attribute], offset: usize) {
    for a in attrs {
        shift_ident(&mut a.name, offset);
        for arg in &mut a.args {
            shift_ident(arg, offset);
        }
        a.span = a.span.shift(offset);
    }
}

fn shift_type_params(tps: &mut [TypeParam], offset: usize) {
    for tp in tps {
        shift_ident(&mut tp.name, offset);
        if let Some(b) = &mut tp.bound {
            shift_ident(b, offset);
        }
        tp.span = tp.span.shift(offset);
    }
}

fn shift_item(item: &mut Item, offset: usize) {
    match item {
        Item::Import(imp) => {
            for p in &mut imp.path {
                shift_ident(p, offset);
            }
            imp.span = imp.span.shift(offset);
        }
        Item::Struct(s) => {
            shift_attrs(&mut s.attrs, offset);
            shift_ident(&mut s.name, offset);
            shift_type_params(&mut s.type_params, offset);
            for f in &mut s.fields {
                shift_ident(&mut f.name, offset);
                shift_type(&mut f.ty, offset);
                f.span = f.span.shift(offset);
            }
            s.span = s.span.shift(offset);
        }
        Item::Enum(e) => {
            shift_attrs(&mut e.attrs, offset);
            shift_ident(&mut e.name, offset);
            shift_type_params(&mut e.type_params, offset);
            for v in &mut e.variants {
                shift_ident(&mut v.name, offset);
                for fty in &mut v.fields {
                    shift_type(fty, offset);
                }
                v.span = v.span.shift(offset);
            }
            e.span = e.span.shift(offset);
        }
        Item::Interface(iface) => {
            shift_attrs(&mut iface.attrs, offset);
            shift_ident(&mut iface.name, offset);
            for m in &mut iface.methods {
                shift_ident(&mut m.name, offset);
                for p in &mut m.params {
                    shift_ident(&mut p.name, offset);
                    shift_type(&mut p.ty, offset);
                    p.span = p.span.shift(offset);
                }
                if let Some(ret) = &mut m.return_type {
                    shift_type(ret, offset);
                }
                m.span = m.span.shift(offset);
            }
            iface.span = iface.span.shift(offset);
        }
        Item::Impl(imp) => {
            shift_type_params(&mut imp.type_params, offset);
            if let Some(iface) = &mut imp.interface {
                for p in iface {
                    shift_ident(p, offset);
                }
            }
            shift_type(&mut imp.target_type, offset);
            for m in &mut imp.methods {
                shift_attrs(&mut m.attrs, offset);
                shift_ident(&mut m.name, offset);
                shift_type_params(&mut m.type_params, offset);
                for p in &mut m.params {
                    shift_ident(&mut p.name, offset);
                    shift_type(&mut p.ty, offset);
                    p.span = p.span.shift(offset);
                }
                if let Some(ret) = &mut m.return_type {
                    shift_type(ret, offset);
                }
                shift_block(&mut m.body, offset);
                m.span = m.span.shift(offset);
            }
            imp.span = imp.span.shift(offset);
        }
        Item::Function(f) => {
            shift_attrs(&mut f.attrs, offset);
            shift_ident(&mut f.name, offset);
            shift_type_params(&mut f.type_params, offset);
            for p in &mut f.params {
                shift_ident(&mut p.name, offset);
                shift_type(&mut p.ty, offset);
                p.span = p.span.shift(offset);
            }
            if let Some(ret) = &mut f.return_type {
                shift_type(ret, offset);
            }
            shift_block(&mut f.body, offset);
            f.span = f.span.shift(offset);
        }
        Item::Test(t) => {
            t.name_span = t.name_span.shift(offset);
            shift_block(&mut t.body, offset);
            t.span = t.span.shift(offset);
        }
        Item::Bench(b) => {
            b.name_span = b.name_span.shift(offset);
            shift_block(&mut b.body, offset);
            b.span = b.span.shift(offset);
        }
    }
}

fn shift_type(ty: &mut TypeExpr, offset: usize) {
    ty.span = ty.span.shift(offset);
    match &mut ty.kind {
        TypeKind::Named { path, generics } => {
            for p in path {
                shift_ident(p, offset);
            }
            for g in generics {
                shift_type(g, offset);
            }
        }
        TypeKind::RegionRef { region, inner } => {
            shift_ident(region, offset);
            shift_type(inner, offset);
        }
        TypeKind::Tuple(elems) => {
            for e in elems {
                shift_type(e, offset);
            }
        }
    }
}

fn shift_pattern(pat: &mut Pattern, offset: usize) {
    match pat {
        Pattern::Ident { name, .. } => shift_ident(name, offset),
        Pattern::Tuple(pats, span) => {
            for p in pats {
                shift_pattern(p, offset);
            }
            *span = span.shift(offset);
        }
    }
}

fn shift_block(block: &mut Block, offset: usize) {
    for s in &mut block.stmts {
        shift_stmt(s, offset);
    }
    if let Some(tail) = &mut block.tail_expr {
        shift_expr(tail, offset);
    }
    block.span = block.span.shift(offset);
}

fn shift_stmt(stmt: &mut Stmt, offset: usize) {
    stmt.span = stmt.span.shift(offset);
    match &mut stmt.kind {
        StmtKind::Let { pattern, ty, value } => {
            shift_pattern(pattern, offset);
            if let Some(t) = ty {
                shift_type(t, offset);
            }
            shift_expr(value, offset);
        }
        StmtKind::Assign { target, value, .. } => {
            shift_expr(target, offset);
            shift_expr(value, offset);
        }
        StmtKind::Return(opt) => {
            if let Some(e) = opt {
                shift_expr(e, offset);
            }
        }
        StmtKind::While { cond, body } => {
            shift_expr(cond, offset);
            shift_block(body, offset);
        }
        StmtKind::For {
            binding,
            iter,
            body,
        } => {
            shift_ident(binding, offset);
            shift_expr(iter, offset);
            shift_block(body, offset);
        }
        StmtKind::Break | StmtKind::Continue => {}
        StmtKind::Expr(e) => shift_expr(e, offset),
    }
}

fn shift_expr(expr: &mut Expr, offset: usize) {
    expr.span = expr.span.shift(offset);
    match &mut expr.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::String(_)
        | ExprKind::Bool(_)
        | ExprKind::Ident(_) => {}
        ExprKind::Tuple(elems) => {
            for e in elems {
                shift_expr(e, offset);
            }
        }
        ExprKind::Unary { expr: inner, .. } | ExprKind::Try(inner) => shift_expr(inner, offset),
        ExprKind::Binary { left, right, .. } => {
            shift_expr(left, offset);
            shift_expr(right, offset);
        }
        ExprKind::Field { target, field } => {
            shift_expr(target, offset);
            shift_ident(field, offset);
        }
        ExprKind::Index { target, index } => {
            shift_expr(target, offset);
            shift_expr(index, offset);
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            shift_expr(callee, offset);
            for ta in type_args {
                shift_type(ta, offset);
            }
            for a in args {
                shift_expr(&mut a.expr, offset);
                a.span = a.span.shift(offset);
            }
        }
        ExprKind::StructLit {
            path,
            type_args,
            fields,
        } => {
            for p in path {
                shift_ident(p, offset);
            }
            for ta in type_args {
                shift_type(ta, offset);
            }
            for f in fields {
                shift_ident(&mut f.name, offset);
                shift_expr(&mut f.value, offset);
                f.span = f.span.shift(offset);
            }
        }
        ExprKind::TypeApply { target, type_args } => {
            shift_expr(target, offset);
            for ta in type_args {
                shift_type(ta, offset);
            }
        }
        ExprKind::Region { name, body } => {
            shift_ident(name, offset);
            shift_block(body, offset);
        }
        ExprKind::Unsafe(body) => shift_block(body, offset),
        ExprKind::InlineAsm { .. } => {}
        ExprKind::RegionAlloc { region, expr: inner } => {
            shift_ident(region, offset);
            shift_expr(inner, offset);
        }
        ExprKind::Scope { handle, body } => {
            shift_ident(handle, offset);
            shift_block(body, offset);
        }
        ExprKind::Closure { params, body } => {
            for p in params {
                shift_ident(p, offset);
            }
            shift_expr(body, offset);
        }
        ExprKind::If {
            cond,
            then_block,
            else_branch,
        } => {
            shift_expr(cond, offset);
            shift_block(then_block, offset);
            if let Some(el) = else_branch {
                shift_expr(el, offset);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            shift_expr(scrutinee, offset);
            for arm in arms {
                shift_match_pattern(&mut arm.pattern, offset);
                shift_expr(&mut arm.body, offset);
                arm.span = arm.span.shift(offset);
            }
        }
        ExprKind::Block(b) => shift_block(b, offset),
    }
}

fn shift_match_pattern(pat: &mut MatchPattern, offset: usize) {
    match pat {
        MatchPattern::Wildcard(s) | MatchPattern::Int(_, s) | MatchPattern::Bool(_, s) => {
            *s = s.shift(offset);
        }
        MatchPattern::Variant {
            path,
            bindings,
            span,
        } => {
            for p in path {
                shift_ident(p, offset);
            }
            for b in bindings {
                shift_ident(b, offset);
            }
            *span = span.shift(offset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_codegen_cranelift::compile_jit;
    use divc_sema::check;
    use divc_vra::verify;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn make_temp_project(name: &str) -> PathBuf {
        let id = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "divc_mod_test_{}_{}_{}",
            name,
            std::process::id(),
            id
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn loads_diamond_imports_checks_types_and_executes_natively() {
        let root = make_temp_project("diamond");
        fs::create_dir_all(root.join("utils")).unwrap();

        fs::write(
            root.join("utils/math.div"),
            r#"
pub struct Point {
    x: i64,
    y: i64,
}

pub enum Sign {
    Pos,
    Neg,
}

fn private_bias() -> i64 {
    return 10
}

pub fn add_biased(a: i64, b: i64) -> i64 {
    return a + b + private_bias()
}

pub fn classify(v: i64) -> Sign {
    if v >= 0 { return Sign.Pos }
    return Sign.Neg
}
"#,
        )
        .unwrap();

        fs::write(
            root.join("utils/pricing.div"),
            r#"
import utils.math

// Deliberately same private helper name as math.div — must not collide!
fn private_bias() -> i64 {
    return 100
}

pub fn calc(p: math.Point) -> i64 {
    return math.add_biased(p.x, p.y) + private_bias()
}
"#,
        )
        .unwrap();

        let main_path = root.join("main.div");
        fs::write(
            &main_path,
            r#"
import utils.math
import utils.pricing

fn run_calc() -> i64 {
    let p = math.Point { x: 3, y: 4 }
    let s = math.classify(p.x)
    let bonus = match s {
        math.Sign.Pos => 1,
        math.Sign.Neg => 0,
    }
    return pricing.calc(p) + bonus
}
"#,
        )
        .unwrap();

        let loaded = load_program(&main_path);
        assert!(loaded.diagnostics.is_empty(), "{:?}", loaded.diagnostics);
        assert_eq!(loaded.modules_loaded, 3);

        let checked = check(&loaded.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);

        let vra = verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);

        let compiled = compile_jit(&checked.program, &checked.typed).unwrap();
        // (3 + 4 + 10) + 100 + 1 = 118
        assert_eq!(compiled.call_i64("run_calc").unwrap(), 118);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_private_cross_module_access() {
        let root = make_temp_project("privacy");
        fs::write(
            root.join("secret.div"),
            r#"
struct Hidden { v: i64 }
fn internal_fn() -> i64 { return 99 }
"#,
        )
        .unwrap();
        let main_path = root.join("main.div");
        fs::write(
            &main_path,
            r#"
import secret

fn main() {
    let h = secret.Hidden { v: 1 }
    let x = secret.internal_fn()
    print(h.v, x)
}
"#,
        )
        .unwrap();

        let loaded = load_program(&main_path);
        let codes: Vec<&str> = loaded.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0230"), "expected E0230, got {:?}", codes);
        assert_eq!(codes.iter().filter(|&&c| c == "E0230").count(), 2);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_circular_imports() {
        let root = make_temp_project("cycle");
        fs::write(root.join("a.div"), "import b\npub fn fa() -> i64 { return 1 }\n").unwrap();
        fs::write(root.join("b.div"), "import a\npub fn fb() -> i64 { return 2 }\n").unwrap();

        let loaded = load_program(&root.join("a.div"));
        let codes: Vec<&str> = loaded.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0402"), "expected E0402, got {:?}", codes);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_transitive_external_packages_from_div_toml_and_executes_natively() {
        let root = make_temp_project("ext_pkg");
        let math_dir = root.join("mathkit");
        let bill_dir = root.join("billing");
        let app_dir = root.join("app");
        fs::create_dir_all(math_dir.join("src")).unwrap();
        fs::create_dir_all(bill_dir.join("src")).unwrap();
        fs::create_dir_all(app_dir.join("src")).unwrap();

        fs::write(
            math_dir.join("div.toml"),
            "[package]\nname = \"mathkit\"\nversion = \"0.1.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n",
        )
        .unwrap();
        fs::write(
            math_dir.join("src/lib.div"),
            "pub fn clamp_min(v: i64, lo: i64) -> i64 { if v < lo { return lo } return v }\n",
        )
        .unwrap();
        fs::write(
            math_dir.join("src/stats.div"),
            "pub fn pct(amount: i64, p: i64) -> i64 { return (amount * p) / 100 }\n",
        )
        .unwrap();

        fs::write(
            bill_dir.join("div.toml"),
            "[package]\nname = \"billing\"\nversion = \"0.2.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n[dependencies]\nmathkit = { path = \"../mathkit\" }\n",
        )
        .unwrap();
        fs::write(
            bill_dir.join("src/lib.div"),
            r#"
import mathkit
import mathkit.stats

pub fn net_invoice(gross: i64, discount_pct: i64) -> i64 {
    let disc = stats.pct(gross, discount_pct)
    return mathkit.clamp_min(gross - disc, 0)
}
"#,
        )
        .unwrap();

        fs::write(
            app_dir.join("div.toml"),
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\nedition = \"2026\"\nlicense = \"MIT\"\n\n[dependencies]\nbilling = { path = \"../billing\" }\nmathkit = { path = \"../mathkit\" }\n",
        )
        .unwrap();
        let entry = app_dir.join("src/main.div");
        fs::write(
            &entry,
            r#"
import billing
import mathkit.stats

fn compute_checkout() -> i64 {
    let net = billing.net_invoice(20000, 15)
    let tax = stats.pct(net, 10)
    return net + tax
}
"#,
        )
        .unwrap();

        let loaded = load_program(&entry);
        assert!(
            loaded.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            loaded.diagnostics
        );
        // 4 modules loaded: app/src/main.div + billing/src/lib.div + mathkit/src/lib.div + mathkit/src/stats.div
        assert_eq!(loaded.modules_loaded, 4);

        let checked = divc_sema::check(&loaded.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        let vra = divc_vra::verify(&checked.program, &checked.typed);
        assert!(vra.diagnostics.is_empty(), "{:?}", vra.diagnostics);
        let compiled = divc_codegen_cranelift::compile_jit(&checked.program, &checked.typed).unwrap();
        // 20000 - 15% = 17000; + 10% tax = 18700!
        assert_eq!(compiled.call_i64("compute_checkout").unwrap(), 18700);

        let _ = fs::remove_dir_all(&root);
    }
}
