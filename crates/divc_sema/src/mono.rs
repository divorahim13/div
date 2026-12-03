use divc_parser::ast::*;
use divc_span::{Diagnostic, Span};
use std::collections::{HashMap, HashSet, VecDeque};

const BUILTIN_GENERICS: &[&str] = &["Result", "Slice", "Table", "Vec", "HashMap", "shared", "Task"];
const BUILTIN_RECEIVER_TYPES: &[&str] = &[
    "String",
    "str",
    "Vec",
    "HashMap",
    "Table",
    "Slice",
    "shared",
    "Task",
    "ScopeHandle",
    "http",
    "http.Server",
    "http.Request",
    "http.Response",
    "fs",
    "env",
    "json",
    "json.Value",
];

/// Compact structural type representation used during monomorphization & method resolution.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum MonoType {
    Named(String, Vec<MonoType>),
    RegionRef(String, Box<MonoType>),
    Tuple(Vec<MonoType>),
    Unknown,
}

impl MonoType {
    fn simple(name: impl Into<String>) -> Self {
        MonoType::Named(name.into(), Vec::new())
    }

    /// Canonical identifier-safe mangled key (e.g. `Pair<i64, f64>` -> `Pair__i64__f64`).
    fn mangle(&self) -> String {
        match self {
            MonoType::Named(name, args) => {
                if args.is_empty() {
                    name.replace('.', "__")
                } else {
                    let parts: Vec<String> = args.iter().map(MonoType::mangle).collect();
                    format!("{}__{}", name.replace('.', "__"), parts.join("__"))
                }
            }
            MonoType::RegionRef(r, inner) => format!("ref_{}_{}", r, inner.mangle()),
            MonoType::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(MonoType::mangle).collect();
                format!("tup_{}", parts.join("_"))
            }
            MonoType::Unknown => "unknown".to_string(),
        }
    }

    fn display_name(&self) -> String {
        match self {
            MonoType::Named(name, args) => {
                if args.is_empty() {
                    name.clone()
                } else {
                    let parts: Vec<String> = args.iter().map(MonoType::display_name).collect();
                    format!("{}<{}>", name, parts.join(", "))
                }
            }
            MonoType::RegionRef(r, inner) => format!("@{} {}", r, inner.display_name()),
            MonoType::Tuple(elems) => {
                let parts: Vec<String> = elems.iter().map(MonoType::display_name).collect();
                format!("({})", parts.join(", "))
            }
            MonoType::Unknown => "<unknown>".to_string(),
        }
    }

    fn strip_region(&self) -> &MonoType {
        match self {
            MonoType::RegionRef(_, inner) => inner.strip_region(),
            other => other,
        }
    }
}

#[derive(Debug, Clone)]
struct MethodEntry {
    mangled_fn: String,
    self_mode: ParamMode,
    ret_ty: MonoType,
}

#[derive(Debug, Clone)]
struct ConcreteFnSig {
    ret_ty: MonoType,
}

/// Lowers `interface`, `impl` methods, and user-defined generic `struct`/`enum`/`fn` templates
/// into a 100% concrete monomorphized `Program` ready for `divc_sema`, `divc_vra`, and `Cranelift`.
pub fn monomorphize_and_lower(program: &Program) -> (Program, Vec<Diagnostic>) {
    let mut mono = Monomorphizer::new();
    let lowered = mono.run(program);
    (lowered, mono.diagnostics)
}

struct Monomorphizer {
    diagnostics: Vec<Diagnostic>,

    // Templates collected from the raw Program
    interfaces: HashMap<String, InterfaceDecl>,
    generic_structs: HashMap<String, StructDecl>,
    generic_enums: HashMap<String, EnumDecl>,
    generic_fns: HashMap<String, FnDecl>,
    generic_impls: Vec<ImplDecl>,

    // Concrete metadata for type inference during lowering
    concrete_structs: HashMap<String, HashMap<String, MonoType>>,
    concrete_enums: HashMap<String, HashMap<String, Vec<MonoType>>>,
    concrete_fns: HashMap<String, ConcreteFnSig>,

    // `(concrete_type_key, method_name)` -> lowered function entry
    methods: HashMap<(String, String), MethodEntry>,
    // `(concrete_type_key, interface_name)` -> verified interface impl
    implemented_interfaces: HashSet<(String, String)>,

    // Maps instantiated mangled name (`Pair__i64__f64`) -> `("Pair", [i64, f64])` for unification!
    inst_origins: HashMap<String, (String, Vec<MonoType>)>,
    emitted_structs: HashSet<String>,
    emitted_enums: HashSet<String>,
    emitted_fns: HashSet<String>,
    applied_generic_impls: HashSet<(usize, String)>,

    // Output items & pending functions to lower
    out_imports: Vec<Item>,
    out_structs: Vec<Item>,
    out_enums: Vec<Item>,
    out_fns: Vec<Item>,
    out_tests: Vec<Item>,
    out_benches: Vec<Item>,
    fn_worklist: VecDeque<FnDecl>,

    // Monotonic span instantiation tag (`inst_id > 0`) to guarantee 0 span collisions!
    next_inst_id: u32,

    // Active local scope during body lowering
    var_scopes: Vec<HashMap<String, MonoType>>,
    current_ret_ty: Option<MonoType>,
}

impl Monomorphizer {
    fn new() -> Self {
        Self {
            diagnostics: Vec::new(),
            interfaces: HashMap::new(),
            generic_structs: HashMap::new(),
            generic_enums: HashMap::new(),
            generic_fns: HashMap::new(),
            generic_impls: Vec::new(),
            concrete_structs: HashMap::new(),
            concrete_enums: HashMap::new(),
            concrete_fns: HashMap::new(),
            methods: HashMap::new(),
            implemented_interfaces: HashSet::new(),
            inst_origins: HashMap::new(),
            emitted_structs: HashSet::new(),
            emitted_enums: HashSet::new(),
            emitted_fns: HashSet::new(),
            applied_generic_impls: HashSet::new(),
            out_imports: Vec::new(),
            out_structs: Vec::new(),
            out_enums: Vec::new(),
            out_fns: Vec::new(),
            out_tests: Vec::new(),
            out_benches: Vec::new(),
            fn_worklist: VecDeque::new(),
            next_inst_id: 0,
            var_scopes: Vec::new(),
            current_ret_ty: None,
        }
    }

    fn alloc_inst_id(&mut self) -> u32 {
        self.next_inst_id += 1;
        self.next_inst_id
    }

    fn push_scope(&mut self) {
        self.var_scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.var_scopes.pop();
    }

    fn define_var(&mut self, name: String, ty: MonoType) {
        if let Some(scope) = self.var_scopes.last_mut() {
            scope.insert(name, ty);
        }
    }

    fn lookup_var(&self, name: &str) -> Option<&MonoType> {
        for s in self.var_scopes.iter().rev() {
            if let Some(t) = s.get(name) {
                return Some(t);
            }
        }
        None
    }

    fn run(&mut self, program: &Program) -> Program {
        // --- Pass 1: Partition templates vs concrete items ---
        let mut raw_concrete_structs = Vec::new();
        let mut raw_concrete_enums = Vec::new();
        let mut raw_concrete_impls = Vec::new();
        let mut raw_concrete_fns = Vec::new();
        let mut raw_tests = Vec::new();
        let mut raw_benches = Vec::new();

        for item in &program.items {
            match item {
                Item::Import(imp) => self.out_imports.push(Item::Import(imp.clone())),
                Item::Interface(iface) => {
                    self.interfaces.insert(iface.name.name.clone(), iface.clone());
                }
                Item::Struct(s) => {
                    if s.type_params.is_empty() {
                        raw_concrete_structs.push(s.clone());
                    } else {
                        self.generic_structs.insert(s.name.name.clone(), s.clone());
                    }
                }
                Item::Enum(e) => {
                    if e.type_params.is_empty() {
                        raw_concrete_enums.push(e.clone());
                    } else {
                        self.generic_enums.insert(e.name.name.clone(), e.clone());
                    }
                }
                Item::Impl(imp) => {
                    if imp.type_params.is_empty() {
                        raw_concrete_impls.push(imp.clone());
                    } else {
                        self.generic_impls.push(imp.clone());
                    }
                }
                Item::Function(f) => {
                    if f.type_params.is_empty() {
                        raw_concrete_fns.push(f.clone());
                    } else {
                        self.generic_fns.insert(f.name.name.clone(), f.clone());
                    }
                }
                Item::Test(t) => raw_tests.push(t.clone()),
                Item::Bench(b) => raw_benches.push(b.clone()),
            }
        }

        // --- Pass 2: Lower concrete struct & enum definitions ---
        for mut s in raw_concrete_structs {
            let mut field_map = HashMap::new();
            for f in &mut s.fields {
                let mt = self.lower_type_expr(&mut f.ty);
                field_map.insert(f.name.name.clone(), mt);
            }
            self.concrete_structs.insert(s.name.name.clone(), field_map);
            self.emitted_structs.insert(s.name.name.clone());
            self.out_structs.push(Item::Struct(s));
        }

        for mut e in raw_concrete_enums {
            let mut vmap = HashMap::new();
            for v in &mut e.variants {
                let mut fts = Vec::new();
                for ft in &mut v.fields {
                    fts.push(self.lower_type_expr(ft));
                }
                vmap.insert(v.name.name.clone(), fts);
            }
            self.concrete_enums.insert(e.name.name.clone(), vmap);
            self.emitted_enums.insert(e.name.name.clone());
            self.out_enums.push(Item::Enum(e));
        }

        // --- Pass 3: Process concrete `impl` blocks (verify interfaces & register methods) ---
        for imp in raw_concrete_impls {
            self.register_concrete_impl(imp);
        }

        // --- Pass 4: Pre-register concrete top-level function signatures ---
        for f in &mut raw_concrete_fns {
            for p in &mut f.params {
                let _ = self.lower_type_expr(&mut p.ty);
            }
            let ret_ty = f
                .return_type
                .as_mut()
                .map(|r| self.lower_type_expr(r))
                .unwrap_or_else(|| MonoType::simple("void"));
            self.concrete_fns
                .insert(f.name.name.clone(), ConcreteFnSig { ret_ty });
            self.emitted_fns.insert(f.name.name.clone());
        }
        for f in raw_concrete_fns {
            self.fn_worklist.push_back(f);
        }

        // --- Pass 5: Lower concrete test blocks (may enqueue monomorphized generics!) ---
        for mut t in raw_tests {
            self.var_scopes.clear();
            self.current_ret_ty = Some(MonoType::simple("void"));
            self.push_scope();
            self.lower_block(&mut t.body, None);
            self.pop_scope();
            self.current_ret_ty = None;
            self.out_tests.push(Item::Test(t));
        }

        // --- Pass 5B: Lower concrete bench blocks (may enqueue monomorphized generics!) ---
        for mut b in raw_benches {
            self.var_scopes.clear();
            self.current_ret_ty = Some(MonoType::simple("void"));
            self.push_scope();
            self.lower_block(&mut b.body, None);
            self.pop_scope();
            self.current_ret_ty = None;
            self.out_benches.push(Item::Bench(b));
        }

        // --- Pass 6: Drain function worklist until fixed point (handles nested generics!) ---
        while let Some(mut f) = self.fn_worklist.pop_front() {
            let ret_ty = self
                .concrete_fns
                .get(&f.name.name)
                .map(|s| s.ret_ty.clone())
                .unwrap_or_else(|| MonoType::simple("void"));

            self.var_scopes.clear();
            self.current_ret_ty = Some(ret_ty.clone());
            self.push_scope();
            for p in &mut f.params {
                let pt = self.lower_type_expr(&mut p.ty);
                self.define_var(p.name.name.clone(), pt);
            }
            let expected = if ret_ty == MonoType::simple("void") {
                None
            } else {
                Some(ret_ty)
            };
            self.lower_block(&mut f.body, expected.as_ref());
            self.pop_scope();
            self.current_ret_ty = None;
            self.out_fns.push(Item::Function(f));
        }

        // Assemble clean concrete Program
        let mut items = Vec::new();
        items.append(&mut self.out_imports);
        items.append(&mut self.out_structs);
        items.append(&mut self.out_enums);
        items.append(&mut self.out_fns);
        items.append(&mut self.out_tests);
        items.append(&mut self.out_benches);
        Program { items }
    }

    // ========================================================================
    // Interface Verification & `impl` Registration
    // ========================================================================

    fn register_concrete_impl(&mut self, mut imp: ImplDecl) {
        let target_mt = self.lower_type_expr(&mut imp.target_type);
        let target_key = target_mt.mangle();
        let target_ty_expr = imp.target_type.clone();

        // Substitute `Self` -> `target_ty_expr` across every method in this impl block
        let mut self_subst = HashMap::new();
        self_subst.insert("Self".to_string(), target_ty_expr.clone());

        let mut prepared_methods: Vec<FnDecl> = Vec::new();
        for mut m in imp.methods {
            subst_fn_types(&mut m, &self_subst);
            prepared_methods.push(m);
        }

        // If `impl Interface for TargetType`, verify completeness & exact signatures!
        if let Some(iface_path) = &imp.interface {
            let iface_name = iface_path
                .last()
                .map(|i| i.name.clone())
                .unwrap_or_default();
            let iface_span = iface_path
                .first()
                .map(|p| p.span)
                .unwrap_or(imp.span);

            if let Some(iface_decl) = self.interfaces.get(&iface_name).cloned() {
                let mut impl_by_name: HashMap<String, &FnDecl> = HashMap::new();
                for m in &prepared_methods {
                    impl_by_name.insert(m.name.name.clone(), m);
                }

                let mut all_valid = true;
                for req in &iface_decl.methods {
                    match impl_by_name.get(&req.name.name) {
                        None => {
                            all_valid = false;
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0240",
                                    format!(
                                        "missing method `{}` required by interface `{}` for type `{}`",
                                        req.name.name,
                                        iface_name,
                                        target_mt.display_name()
                                    ),
                                    imp.span,
                                )
                                .with_hint(format!(
                                    "implement `fn {}(...)` inside `impl {} for {}`",
                                    req.name.name,
                                    iface_name,
                                    target_mt.display_name()
                                )),
                            );
                        }
                        Some(found) => {
                            if found.params.len() != req.params.len() {
                                all_valid = false;
                                self.diagnostics.push(Diagnostic::error(
                                    "E0241",
                                    format!(
                                        "method `{}` in `impl {} for {}` has {} parameter(s), but interface `{}` requires {}",
                                        req.name.name,
                                        iface_name,
                                        target_mt.display_name(),
                                        found.params.len(),
                                        iface_name,
                                        req.params.len()
                                    ),
                                    found.name.span,
                                ));
                            } else {
                                for (fp, rp) in found.params.iter().zip(req.params.iter()) {
                                    if fp.mode != rp.mode {
                                        all_valid = false;
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0241",
                                            format!(
                                                "parameter `{}` of method `{}` has mode `{:?}`, expected `{:?}` by interface `{}`",
                                                fp.name.name, req.name.name, fp.mode, rp.mode, iface_name
                                            ),
                                            fp.span,
                                        ));
                                    }
                                    let mut req_pty = rp.ty.clone();
                                    subst_type_expr(&mut req_pty, &self_subst);
                                    let req_mt = self.eval_type_expr_readonly(&req_pty);
                                    let found_mt = self.eval_type_expr_readonly(&fp.ty);
                                    if req_mt != MonoType::Unknown
                                        && found_mt != MonoType::Unknown
                                        && req_mt != found_mt
                                    {
                                        all_valid = false;
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0241",
                                            format!(
                                                "parameter `{}` of method `{}` expects type `{}`, found `{}`",
                                                fp.name.name,
                                                req.name.name,
                                                req_mt.display_name(),
                                                found_mt.display_name()
                                            ),
                                            fp.ty.span,
                                        ));
                                    }
                                }
                            }

                            // Verify return type matches interface declaration
                            let req_ret_mt = match &req.return_type {
                                Some(rt) => {
                                    let mut rcopy = rt.clone();
                                    subst_type_expr(&mut rcopy, &self_subst);
                                    self.eval_type_expr_readonly(&rcopy)
                                }
                                None => MonoType::simple("void"),
                            };
                            let found_ret_mt = match &found.return_type {
                                Some(rt) => self.eval_type_expr_readonly(rt),
                                None => MonoType::simple("void"),
                            };
                            if req_ret_mt != MonoType::Unknown
                                && found_ret_mt != MonoType::Unknown
                                && req_ret_mt != found_ret_mt
                            {
                                all_valid = false;
                                self.diagnostics.push(Diagnostic::error(
                                    "E0241",
                                    format!(
                                        "method `{}` in `impl {} for {}` returns `{}`, but interface `{}` requires `{}`",
                                        req.name.name,
                                        iface_name,
                                        target_mt.display_name(),
                                        found_ret_mt.display_name(),
                                        iface_name,
                                        req_ret_mt.display_name()
                                    ),
                                    found.name.span,
                                ));
                            }
                        }
                    }
                }

                if all_valid {
                    self.implemented_interfaces
                        .insert((target_key.clone(), iface_name));
                }
            } else {
                self.diagnostics.push(
                    Diagnostic::error(
                        "E0243",
                        format!("unknown interface `{}` in `impl` block", iface_name),
                        iface_span,
                    )
                    .with_hint(format!(
                        "declare it first with `interface {} {{ ... }}`",
                        iface_name
                    )),
                );
            }
        }

        // Emit every method as a lowered top-level function `<Target>__<method>`
        for mut m in prepared_methods {
            let orig_name = m.name.name.clone();
            let mangled = format!("{}__{}", target_key, orig_name);
            let self_mode = m
                .params
                .first()
                .map(|p| p.mode)
                .unwrap_or(ParamMode::In);

            for p in &mut m.params {
                let _ = self.lower_type_expr(&mut p.ty);
            }
            let ret_ty = m
                .return_type
                .as_mut()
                .map(|r| self.lower_type_expr(r))
                .unwrap_or_else(|| MonoType::simple("void"));

            self.methods.insert(
                (target_key.clone(), orig_name),
                MethodEntry {
                    mangled_fn: mangled.clone(),
                    self_mode,
                    ret_ty: ret_ty.clone(),
                },
            );

            if self.emitted_fns.insert(mangled.clone()) {
                m.name.name = mangled.clone();
                self.concrete_fns
                    .insert(mangled, ConcreteFnSig { ret_ty });
                self.fn_worklist.push_back(m);
            }
        }
    }

    /// Instantiates any matching generic `impl<T> ...` blocks for a newly materialized concrete type.
    fn apply_generic_impls_for(&mut self, concrete_name: &str, concrete_mt: &MonoType) {
        let count = self.generic_impls.len();
        for idx in 0..count {
            if self
                .applied_generic_impls
                .contains(&(idx, concrete_name.to_string()))
            {
                continue;
            }
            let gimpl = self.generic_impls[idx].clone();
            let tp_names: HashSet<String> =
                gimpl.type_params.iter().map(|tp| tp.name.name.clone()).collect();
            let mut bindings: HashMap<String, MonoType> = HashMap::new();
            if self.unify_type_expr(&gimpl.target_type, concrete_mt, &tp_names, &mut bindings)
                && gimpl
                    .type_params
                    .iter()
                    .all(|tp| bindings.contains_key(&tp.name.name))
            {
                // Verify any bounds on `impl<T: Bound>`
                let bounds_ok = gimpl.type_params.iter().all(|tp| {
                    if let Some(bound) = &tp.bound {
                        let key = bindings[&tp.name.name].mangle();
                        self.implemented_interfaces
                            .contains(&(key, bound.name.clone()))
                    } else {
                        true
                    }
                });
                if !bounds_ok {
                    continue;
                }

                self.applied_generic_impls
                    .insert((idx, concrete_name.to_string()));

                let inst_id = self.alloc_inst_id();
                let mut subst: HashMap<String, TypeExpr> = HashMap::new();
                for (k, v) in &bindings {
                    subst.insert(k.clone(), self.mono_type_to_type_expr(v, gimpl.span));
                }

                let mut spec = gimpl;
                stamp_impl_inst(&mut spec, inst_id);
                spec.type_params.clear();
                subst_type_expr(&mut spec.target_type, &subst);
                for m in &mut spec.methods {
                    subst_fn_types(m, &subst);
                }
                self.register_concrete_impl(spec);
            }
        }
    }

    // ========================================================================
    // On-Demand Generic Struct, Enum & Function Instantiation
    // ========================================================================

    fn instantiate_struct(
        &mut self,
        base_name: &str,
        type_args: &[MonoType],
        use_span: Span,
    ) -> MonoType {
        let Some(tpl) = self.generic_structs.get(base_name).cloned() else {
            return MonoType::Named(base_name.to_string(), type_args.to_vec());
        };
        if tpl.type_params.len() != type_args.len() {
            self.diagnostics.push(Diagnostic::error(
                "E0205",
                format!(
                    "generic struct `{}` expects {} type argument(s), found {}",
                    base_name,
                    tpl.type_params.len(),
                    type_args.len()
                ),
                use_span,
            ));
            return MonoType::Unknown;
        }
        let mangled = MonoType::Named(base_name.to_string(), type_args.to_vec()).mangle();
        let concrete_mt = MonoType::simple(mangled.clone());
        self.inst_origins
            .insert(mangled.clone(), (base_name.to_string(), type_args.to_vec()));

        if self.emitted_structs.insert(mangled.clone()) {
            let inst_id = self.alloc_inst_id();
            let mut subst = HashMap::new();
            for (tp, arg) in tpl.type_params.iter().zip(type_args.iter()) {
                subst.insert(tp.name.name.clone(), self.mono_type_to_type_expr(arg, use_span));
            }
            let mut spec = tpl;
            stamp_struct_inst(&mut spec, inst_id);
            spec.type_params.clear();
            spec.name.name = mangled.clone();

            let mut field_map = HashMap::new();
            for f in &mut spec.fields {
                subst_type_expr(&mut f.ty, &subst);
                let ft = self.lower_type_expr(&mut f.ty);
                field_map.insert(f.name.name.clone(), ft);
            }
            self.concrete_structs.insert(mangled.clone(), field_map);
            self.out_structs.push(Item::Struct(spec));

            // Instantiate any matching `impl<T> Pair<T, ...>` blocks!
            let full_origin_mt = MonoType::Named(base_name.to_string(), type_args.to_vec());
            self.apply_generic_impls_for(&mangled, &full_origin_mt);
        }
        concrete_mt
    }

    fn instantiate_enum(
        &mut self,
        base_name: &str,
        type_args: &[MonoType],
        use_span: Span,
    ) -> MonoType {
        let Some(tpl) = self.generic_enums.get(base_name).cloned() else {
            return MonoType::Named(base_name.to_string(), type_args.to_vec());
        };
        if tpl.type_params.len() != type_args.len() {
            self.diagnostics.push(Diagnostic::error(
                "E0205",
                format!(
                    "generic enum `{}` expects {} type argument(s), found {}",
                    base_name,
                    tpl.type_params.len(),
                    type_args.len()
                ),
                use_span,
            ));
            return MonoType::Unknown;
        }
        let mangled = MonoType::Named(base_name.to_string(), type_args.to_vec()).mangle();
        let concrete_mt = MonoType::simple(mangled.clone());
        self.inst_origins
            .insert(mangled.clone(), (base_name.to_string(), type_args.to_vec()));

        if self.emitted_enums.insert(mangled.clone()) {
            let inst_id = self.alloc_inst_id();
            let mut subst = HashMap::new();
            for (tp, arg) in tpl.type_params.iter().zip(type_args.iter()) {
                subst.insert(tp.name.name.clone(), self.mono_type_to_type_expr(arg, use_span));
            }
            let mut spec = tpl;
            stamp_enum_inst(&mut spec, inst_id);
            spec.type_params.clear();
            spec.name.name = mangled.clone();

            let mut vmap = HashMap::new();
            for v in &mut spec.variants {
                let mut fts = Vec::new();
                for fty in &mut v.fields {
                    subst_type_expr(fty, &subst);
                    fts.push(self.lower_type_expr(fty));
                }
                vmap.insert(v.name.name.clone(), fts);
            }
            self.concrete_enums.insert(mangled.clone(), vmap);
            self.out_enums.push(Item::Enum(spec));

            let full_origin_mt = MonoType::Named(base_name.to_string(), type_args.to_vec());
            self.apply_generic_impls_for(&mangled, &full_origin_mt);
        }
        concrete_mt
    }

    fn instantiate_fn(
        &mut self,
        base_name: &str,
        type_args: &[MonoType],
        call_span: Span,
    ) -> Option<(String, MonoType)> {
        let tpl = self.generic_fns.get(base_name)?.clone();
        if tpl.type_params.len() != type_args.len() {
            self.diagnostics.push(Diagnostic::error(
                "E0205",
                format!(
                    "generic function `{}` expects {} type argument(s), found {}",
                    base_name,
                    tpl.type_params.len(),
                    type_args.len()
                ),
                call_span,
            ));
            return None;
        }

        // Enforce interface bounds on every generic type parameter (`T: Measurable`)!
        for (tp, arg_mt) in tpl.type_params.iter().zip(type_args.iter()) {
            if let Some(bound) = &tp.bound {
                let arg_key = arg_mt.strip_region().mangle();
                if !self
                    .implemented_interfaces
                    .contains(&(arg_key, bound.name.clone()))
                {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0242",
                            format!(
                                "type `{}` does not implement interface `{}` (required by `{}: {}` on `{}`)",
                                arg_mt.display_name(),
                                bound.name,
                                tp.name.name,
                                bound.name,
                                base_name
                            ),
                            call_span,
                        )
                        .with_hint(format!(
                            "add `impl {} for {} {{ ... }}` or pass a type implementing `{}`",
                            bound.name,
                            arg_mt.display_name(),
                            bound.name
                        )),
                    );
                }
            }
        }

        let mangled = MonoType::Named(base_name.to_string(), type_args.to_vec()).mangle();
        if let Some(sig) = self.concrete_fns.get(&mangled) {
            return Some((mangled, sig.ret_ty.clone()));
        }

        let inst_id = self.alloc_inst_id();
        let mut subst = HashMap::new();
        for (tp, arg) in tpl.type_params.iter().zip(type_args.iter()) {
            subst.insert(
                tp.name.name.clone(),
                self.mono_type_to_type_expr(arg, call_span),
            );
        }

        let mut spec = tpl;
        stamp_fn_inst(&mut spec, inst_id);
        spec.type_params.clear();
        spec.name.name = mangled.clone();
        subst_fn_types(&mut spec, &subst);

        for p in &mut spec.params {
            let _ = self.lower_type_expr(&mut p.ty);
        }
        let ret_ty = spec
            .return_type
            .as_mut()
            .map(|r| self.lower_type_expr(r))
            .unwrap_or_else(|| MonoType::simple("void"));

        self.concrete_fns.insert(
            mangled.clone(),
            ConcreteFnSig {
                ret_ty: ret_ty.clone(),
            },
        );
        self.emitted_fns.insert(mangled.clone());
        self.fn_worklist.push_back(spec);

        Some((mangled, ret_ty))
    }

    // ========================================================================
    // Type Lowering & Unification
    // ========================================================================

    fn lower_type_expr(&mut self, ty: &mut TypeExpr) -> MonoType {
        match &mut ty.kind {
            TypeKind::RegionRef { region, inner } => {
                let imt = self.lower_type_expr(inner);
                MonoType::RegionRef(region.name.clone(), Box::new(imt))
            }
            TypeKind::Tuple(elems) => {
                let mts = elems.iter_mut().map(|e| self.lower_type_expr(e)).collect();
                MonoType::Tuple(mts)
            }
            TypeKind::Named { path, generics } => {
                let g_mts: Vec<MonoType> = generics
                    .iter_mut()
                    .map(|g| self.lower_type_expr(g))
                    .collect();
                if path.len() == 1 {
                    let name = path[0].name.clone();
                    if !g_mts.is_empty() && !BUILTIN_GENERICS.contains(&name.as_str()) {
                        if self.generic_structs.contains_key(&name) {
                            let concrete = self.instantiate_struct(&name, &g_mts, ty.span);
                            let mangled = concrete.mangle();
                            path[0].name = mangled;
                            generics.clear();
                            return concrete;
                        }
                        if self.generic_enums.contains_key(&name) {
                            let concrete = self.instantiate_enum(&name, &g_mts, ty.span);
                            let mangled = concrete.mangle();
                            path[0].name = mangled;
                            generics.clear();
                            return concrete;
                        }
                    }
                    MonoType::Named(name, g_mts)
                } else {
                    let full = path
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    MonoType::Named(full, g_mts)
                }
            }
        }
    }

    fn eval_type_expr_readonly(&self, ty: &TypeExpr) -> MonoType {
        match &ty.kind {
            TypeKind::RegionRef { region, inner } => {
                MonoType::RegionRef(region.name.clone(), Box::new(self.eval_type_expr_readonly(inner)))
            }
            TypeKind::Tuple(elems) => {
                MonoType::Tuple(elems.iter().map(|e| self.eval_type_expr_readonly(e)).collect())
            }
            TypeKind::Named { path, generics } => {
                let g_mts: Vec<MonoType> = generics
                    .iter()
                    .map(|g| self.eval_type_expr_readonly(g))
                    .collect();
                if path.len() == 1 {
                    let name = &path[0].name;
                    if !g_mts.is_empty()
                        && !BUILTIN_GENERICS.contains(&name.as_str())
                        && (self.generic_structs.contains_key(name)
                            || self.generic_enums.contains_key(name))
                    {
                        return MonoType::simple(
                            MonoType::Named(name.clone(), g_mts).mangle(),
                        );
                    }
                    MonoType::Named(name.clone(), g_mts)
                } else {
                    let full = path
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    MonoType::Named(full, g_mts)
                }
            }
        }
    }

    fn mono_type_to_type_expr(&self, mt: &MonoType, span: Span) -> TypeExpr {
        match mt {
            MonoType::Named(name, args) => {
                if !args.is_empty() && BUILTIN_GENERICS.contains(&name.as_str()) {
                    TypeExpr {
                        kind: TypeKind::Named {
                            path: vec![Ident {
                                name: name.clone(),
                                span,
                            }],
                            generics: args
                                .iter()
                                .map(|a| self.mono_type_to_type_expr(a, span))
                                .collect(),
                        },
                        span,
                    }
                } else if !args.is_empty() {
                    TypeExpr {
                        kind: TypeKind::Named {
                            path: vec![Ident {
                                name: mt.mangle(),
                                span,
                            }],
                            generics: Vec::new(),
                        },
                        span,
                    }
                } else {
                    TypeExpr {
                        kind: TypeKind::Named {
                            path: vec![Ident {
                                name: name.clone(),
                                span,
                            }],
                            generics: Vec::new(),
                        },
                        span,
                    }
                }
            }
            MonoType::RegionRef(r, inner) => TypeExpr {
                kind: TypeKind::RegionRef {
                    region: Ident {
                        name: r.clone(),
                        span,
                    },
                    inner: Box::new(self.mono_type_to_type_expr(inner, span)),
                },
                span,
            },
            MonoType::Tuple(elems) => TypeExpr {
                kind: TypeKind::Tuple(
                    elems
                        .iter()
                        .map(|e| self.mono_type_to_type_expr(e, span))
                        .collect(),
                ),
                span,
            },
            MonoType::Unknown => TypeExpr {
                kind: TypeKind::Named {
                    path: vec![Ident {
                        name: "i64".to_string(),
                        span,
                    }],
                    generics: Vec::new(),
                },
                span,
            },
        }
    }

    /// Unifies a generic `TypeExpr` pattern (e.g. `Pair<A, B>` or `T`) against a concrete `MonoType`.
    fn unify_type_expr(
        &self,
        pat: &TypeExpr,
        actual: &MonoType,
        tp_names: &HashSet<String>,
        bindings: &mut HashMap<String, MonoType>,
    ) -> bool {
        if *actual == MonoType::Unknown {
            return true;
        }
        let actual_unwrapped = actual.strip_region();
        match &pat.kind {
            TypeKind::Named { path, generics } if path.len() == 1 => {
                let pname = &path[0].name;
                if generics.is_empty() && tp_names.contains(pname) {
                    if let Some(prev) = bindings.get(pname) {
                        return prev == actual_unwrapped;
                    }
                    bindings.insert(pname.clone(), actual_unwrapped.clone());
                    return true;
                }
                match actual_unwrapped {
                    MonoType::Named(aname, aargs) => {
                        if aname == pname && aargs.len() == generics.len() {
                            return generics
                                .iter()
                                .zip(aargs.iter())
                                .all(|(g, a)| self.unify_type_expr(g, a, tp_names, bindings));
                        }
                        // Check if `aname` is a previously monomorphized struct/enum (e.g. `Pair__i64__f64`)!
                        if aargs.is_empty() {
                            if let Some((orig_base, orig_args)) = self.inst_origins.get(aname) {
                                if orig_base == pname && orig_args.len() == generics.len() {
                                    return generics.iter().zip(orig_args.iter()).all(|(g, a)| {
                                        self.unify_type_expr(g, a, tp_names, bindings)
                                    });
                                }
                            }
                        }
                        false
                    }
                    _ => false,
                }
            }
            TypeKind::Tuple(pelems) => match actual_unwrapped {
                MonoType::Tuple(aelems) if pelems.len() == aelems.len() => pelems
                    .iter()
                    .zip(aelems.iter())
                    .all(|(p, a)| self.unify_type_expr(p, a, tp_names, bindings)),
                _ => false,
            },
            TypeKind::RegionRef { inner, .. } => {
                self.unify_type_expr(inner, actual_unwrapped, tp_names, bindings)
            }
            _ => true,
        }
    }

    // ========================================================================
    // Block, Statement & Expression Lowering
    // ========================================================================

    fn lower_block(&mut self, block: &mut Block, expected: Option<&MonoType>) -> MonoType {
        self.push_scope();
        for stmt in &mut block.stmts {
            self.lower_stmt(stmt);
        }
        let res = if let Some(tail) = &mut block.tail_expr {
            self.lower_expr(tail, expected)
        } else {
            MonoType::simple("void")
        };
        self.pop_scope();
        res
    }

    fn bind_pattern(&mut self, pat: &Pattern, ty: MonoType) {
        match pat {
            Pattern::Ident { name, .. } => self.define_var(name.name.clone(), ty),
            Pattern::Tuple(pats, _) => {
                if let MonoType::Tuple(elems) = ty {
                    for (p, et) in pats.iter().zip(elems.into_iter()) {
                        self.bind_pattern(p, et);
                    }
                } else {
                    for p in pats {
                        self.bind_pattern(p, MonoType::Unknown);
                    }
                }
            }
        }
    }

    fn lower_stmt(&mut self, stmt: &mut Stmt) {
        match &mut stmt.kind {
            StmtKind::Let { pattern, ty, value } => {
                let annot_mt = ty.as_mut().map(|t| self.lower_type_expr(t));
                let val_mt = self.lower_expr(value, annot_mt.as_ref());
                let final_mt = annot_mt.unwrap_or(val_mt);
                self.bind_pattern(pattern, final_mt);
            }
            StmtKind::Assign { target, value, .. } => {
                let tmt = self.lower_expr(target, None);
                self.lower_expr(value, Some(&tmt));
            }
            StmtKind::Return(opt) => {
                let expected = self.current_ret_ty.clone();
                if let Some(e) = opt {
                    self.lower_expr(e, expected.as_ref());
                }
            }
            StmtKind::While { cond, body } => {
                self.lower_expr(cond, None);
                self.lower_block(body, None);
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                let iter_mt = self.lower_expr(iter, None);
                let elem_mt = match iter_mt {
                    MonoType::Named(ref n, ref args)
                        if matches!(n.as_str(), "Slice" | "Table" | "Vec" | "Range")
                            && args.len() == 1 =>
                    {
                        args[0].clone()
                    }
                    _ => MonoType::simple("i64"),
                };
                self.push_scope();
                self.define_var(binding.name.clone(), elem_mt);
                self.lower_block(body, None);
                self.pop_scope();
            }
            StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Expr(e) => {
                self.lower_expr(e, None);
            }
        }
    }

    fn lower_expr(&mut self, expr: &mut Expr, expected: Option<&MonoType>) -> MonoType {
        let span = expr.span;
        match &mut expr.kind {
            ExprKind::Int(_) => MonoType::simple("i64"),
            ExprKind::Float(_) => MonoType::simple("f64"),
            ExprKind::String(_) => MonoType::simple("str"),
            ExprKind::Bool(_) => MonoType::simple("bool"),
            ExprKind::Ident(name) => self
                .lookup_var(name)
                .cloned()
                .unwrap_or(MonoType::Unknown),
            ExprKind::Tuple(elems) => {
                let mts = elems.iter_mut().map(|e| self.lower_expr(e, None)).collect();
                MonoType::Tuple(mts)
            }
            ExprKind::Unary { op, expr: inner } => {
                let t = self.lower_expr(inner, None);
                match op {
                    UnaryOp::Not => MonoType::simple("bool"),
                    UnaryOp::Neg => t,
                }
            }
            ExprKind::Binary { left, op, right } => {
                let lt = self.lower_expr(left, None);
                let _rt = self.lower_expr(right, None);
                match op {
                    BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Lte
                    | BinaryOp::Gt
                    | BinaryOp::Gte
                    | BinaryOp::And
                    | BinaryOp::Or => MonoType::simple("bool"),
                    BinaryOp::Range => MonoType::Named("Range".to_string(), vec![lt]),
                    _ => lt,
                }
            }
            ExprKind::Try(inner) => {
                let it = self.lower_expr(inner, None);
                if let MonoType::Named(ref n, ref args) = it {
                    if n == "Result" && args.len() == 2 {
                        return args[0].clone();
                    }
                }
                MonoType::Unknown
            }
            ExprKind::Index { target, index } => {
                let tmt = self.lower_expr(target, None);
                self.lower_expr(index, None);
                if let MonoType::Named(ref n, ref args) = tmt {
                    if matches!(n.as_str(), "Slice" | "Table" | "Vec") && args.len() == 1 {
                        return args[0].clone();
                    }
                }
                MonoType::Unknown
            }
            ExprKind::StructLit {
                path,
                type_args,
                fields,
            } => {
                let mut explicit_tas: Vec<MonoType> = type_args
                    .iter_mut()
                    .map(|ta| self.lower_type_expr(ta))
                    .collect();
                let mut field_mts: Vec<(String, MonoType)> = Vec::new();
                for f in fields.iter_mut() {
                    let ft = self.lower_expr(&mut f.value, None);
                    field_mts.push((f.name.name.clone(), ft));
                }

                if path.len() == 1 {
                    let base = path[0].name.clone();
                    if let Some(tpl) = self.generic_structs.get(&base).cloned() {
                        if explicit_tas.is_empty() {
                            // Infer generic struct type args from field init values & expected type!
                            let tp_names: HashSet<String> = tpl
                                .type_params
                                .iter()
                                .map(|tp| tp.name.name.clone())
                                .collect();
                            let mut bindings = HashMap::new();
                            if let Some(exp) = expected {
                                if let Some((ebase, eargs)) = self.inst_origins.get(&exp.mangle()) {
                                    if ebase == &base && eargs.len() == tpl.type_params.len() {
                                        for (tp, ea) in tpl.type_params.iter().zip(eargs.iter()) {
                                            bindings.insert(tp.name.name.clone(), ea.clone());
                                        }
                                    }
                                }
                            }
                            for (fname, fval_mt) in &field_mts {
                                if let Some(fdecl) = tpl.fields.iter().find(|d| d.name.name == *fname) {
                                    self.unify_type_expr(&fdecl.ty, fval_mt, &tp_names, &mut bindings);
                                }
                            }
                            explicit_tas = tpl
                                .type_params
                                .iter()
                                .map(|tp| bindings.get(&tp.name.name).cloned().unwrap_or(MonoType::Unknown))
                                .collect();
                        }
                        let concrete = self.instantiate_struct(&base, &explicit_tas, span);
                        path[0].name = concrete.mangle();
                        type_args.clear();
                        return concrete;
                    }
                    type_args.clear();
                    return MonoType::simple(base);
                }
                MonoType::Unknown
            }
            ExprKind::Field { target, field } => {
                // Case 1: Explicit generic unit enum variant: `Maybe<i64>.None`
                if let ExprKind::TypeApply {
                    target: inner_t,
                    type_args,
                } = &mut target.kind
                {
                    if let ExprKind::Ident(ename) = &inner_t.kind {
                        let base = ename.clone();
                        let tas: Vec<MonoType> = type_args
                            .iter_mut()
                            .map(|ta| self.lower_type_expr(ta))
                            .collect();
                        if self.generic_enums.contains_key(&base) {
                            let concrete = self.instantiate_enum(&base, &tas, span);
                            target.kind = ExprKind::Ident(concrete.mangle());
                            return concrete;
                        }
                    }
                }

                // Case 2: Inferred generic unit enum variant: `Maybe.None` (from `expected` hint!)
                if let ExprKind::Ident(ename) = &target.kind {
                    if self.generic_enums.contains_key(ename) {
                        let base = ename.clone();
                        if let Some(exp) = expected {
                            let exp_key = exp.strip_region().mangle();
                            if let Some((orig_base, orig_args)) =
                                self.inst_origins.get(&exp_key).cloned()
                            {
                                if orig_base == base {
                                    let concrete = self.instantiate_enum(&base, &orig_args, span);
                                    target.kind = ExprKind::Ident(concrete.mangle());
                                    return concrete;
                                }
                            }
                        }
                    } else if self.concrete_enums.contains_key(ename) {
                        return MonoType::simple(ename.clone());
                    }
                }

                let tmt = self.lower_expr(target, None);
                let stripped = tmt.strip_region();
                if field.name == "len" {
                    return MonoType::simple("i64");
                }
                if let MonoType::Named(sname, args) = stripped {
                    if args.is_empty() {
                        if let Some(fields) = self.concrete_structs.get(sname) {
                            if let Some(fty) = fields.get(&field.name) {
                                return fty.clone();
                            }
                        }
                    }
                }
                MonoType::Unknown
            }
            ExprKind::TypeApply { target, type_args } => {
                for ta in type_args {
                    self.lower_type_expr(ta);
                }
                self.lower_expr(target, None)
            }
            ExprKind::Call {
                callee,
                type_args,
                args,
            } => self.lower_call(callee, type_args, args, span, expected),
            ExprKind::Region { body, .. } | ExprKind::Unsafe(body) => {
                self.lower_block(body, expected)
            }
            ExprKind::InlineAsm { .. } => MonoType::simple("void"),
            ExprKind::RegionAlloc { region, expr: inner } => {
                let imt = self.lower_expr(inner, None);
                MonoType::RegionRef(region.name.clone(), Box::new(imt))
            }
            ExprKind::Scope { handle, body } => {
                self.push_scope();
                self.define_var(handle.name.clone(), MonoType::simple("ScopeHandle"));
                let res = self.lower_block(body, expected);
                self.pop_scope();
                res
            }
            ExprKind::Closure { params, body } => {
                self.push_scope();
                for p in params {
                    self.define_var(p.name.clone(), MonoType::Unknown);
                }
                let res = self.lower_expr(body, None);
                self.pop_scope();
                res
            }
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                self.lower_expr(cond, None);
                let tmt = self.lower_block(then_block, expected);
                if let Some(el) = else_branch {
                    let _emt = self.lower_expr(el, expected);
                    tmt
                } else {
                    MonoType::simple("void")
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                let scrut_mt = self.lower_expr(scrutinee, None);
                let scrut_key = scrut_mt.strip_region().mangle();
                let scrut_origin_base = self
                    .inst_origins
                    .get(&scrut_key)
                    .map(|(b, _)| b.clone());

                let mut arm_res = MonoType::Unknown;
                for arm in arms.iter_mut() {
                    self.push_scope();
                    if let MatchPattern::Variant { path, bindings, .. } = &mut arm.pattern {
                        // Rewrite `Maybe.Some(v)` -> `Maybe__i64.Some(v)` when matching `Maybe__i64`!
                        if path.len() == 2 {
                            if let Some(ref orig_base) = scrut_origin_base {
                                if path[0].name == *orig_base {
                                    path[0].name = scrut_key.clone();
                                }
                            }
                        }

                        // Bind destructured payload variables for accurate downstream inference
                        let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                        if let Some(vmap) = self.concrete_enums.get(&scrut_key).cloned() {
                            if let Some(ftys) = vmap.get(vname) {
                                for (b, ft) in bindings.iter().zip(ftys.iter()) {
                                    self.define_var(b.name.clone(), ft.clone());
                                }
                            }
                        } else if let MonoType::Named(ref n, ref rargs) = scrut_mt {
                            if n == "Result" && rargs.len() == 2 && bindings.len() == 1 {
                                let bt = if vname == "Ok" {
                                    rargs[0].clone()
                                } else {
                                    rargs[1].clone()
                                };
                                self.define_var(bindings[0].name.clone(), bt);
                            }
                        }
                    }
                    let am = self.lower_expr(&mut arm.body, expected);
                    if arm_res == MonoType::Unknown && am != MonoType::Unknown {
                        arm_res = am;
                    }
                    self.pop_scope();
                }
                arm_res
            }
            ExprKind::Block(b) => self.lower_block(b, expected),
        }
    }

    fn lower_call(
        &mut self,
        callee: &mut Expr,
        type_args: &mut Vec<TypeExpr>,
        args: &mut Vec<CallArg>,
        call_span: Span,
        expected: Option<&MonoType>,
    ) -> MonoType {
        let mut explicit_tas: Vec<MonoType> = type_args
            .iter_mut()
            .map(|ta| self.lower_type_expr(ta))
            .collect();
        let mut arg_mts: Vec<MonoType> = Vec::with_capacity(args.len());
        for a in args.iter_mut() {
            arg_mts.push(self.lower_expr(&mut a.expr, None));
        }

        // Case 1: Generic enum payload constructor with explicit type args: `Maybe<i64>.Some(99)`
        if let ExprKind::Field { target, .. } = &mut callee.kind {
            if let ExprKind::TypeApply {
                target: inner_t,
                type_args: enum_tas,
            } = &mut target.kind
            {
                if let ExprKind::Ident(ename) = &inner_t.kind {
                    let base = ename.clone();
                    let tas: Vec<MonoType> = enum_tas
                        .iter_mut()
                        .map(|ta| self.lower_type_expr(ta))
                        .collect();
                    if self.generic_enums.contains_key(&base) {
                        let concrete = self.instantiate_enum(&base, &tas, call_span);
                        target.kind = ExprKind::Ident(concrete.mangle());
                        type_args.clear();
                        return concrete;
                    }
                }
            }
        }

        // Case 2: `Enum.Variant(...)` (generic or concrete) OR method call `obj.method(args...)`!
        if let ExprKind::Field { target, field } = &mut callee.kind {
            // 2a. Generic enum payload constructor with inferred type args: `Maybe.Some(99)`!
            if let ExprKind::Ident(ename) = &target.kind {
                if let Some(tpl) = self.generic_enums.get(ename).cloned() {
                    let base = ename.clone();
                    let tp_names: HashSet<String> = tpl
                        .type_params
                        .iter()
                        .map(|tp| tp.name.name.clone())
                        .collect();
                    let mut bindings = HashMap::new();
                    if let Some(vdecl) = tpl.variants.iter().find(|v| v.name.name == field.name) {
                        for (fty, amt) in vdecl.fields.iter().zip(arg_mts.iter()) {
                            self.unify_type_expr(fty, amt, &tp_names, &mut bindings);
                        }
                    }
                    if let Some(exp) = expected {
                        if let Some((ebase, eargs)) = self.inst_origins.get(&exp.mangle()) {
                            if ebase == &base {
                                for (tp, ea) in tpl.type_params.iter().zip(eargs.iter()) {
                                    bindings.entry(tp.name.name.clone()).or_insert_with(|| ea.clone());
                                }
                            }
                        }
                    }
                    let inferred: Vec<MonoType> = tpl
                        .type_params
                        .iter()
                        .map(|tp| bindings.get(&tp.name.name).cloned().unwrap_or(MonoType::Unknown))
                        .collect();
                    let concrete = self.instantiate_enum(&base, &inferred, call_span);
                    target.kind = ExprKind::Ident(concrete.mangle());
                    type_args.clear();
                    return concrete;
                }
                if self.concrete_enums.contains_key(ename) {
                    type_args.clear();
                    return MonoType::simple(ename.clone());
                }
                // Static built-ins `String.from`, `Vec.new`, `Table.new`, `HashMap.new`, `fs.*`, `env.*`
                if BUILTIN_RECEIVER_TYPES.contains(&ename.as_str()) {
                    if ename == "String" {
                        return MonoType::simple("String");
                    }
                    if ename == "fs" {
                        return match field.name.as_str() {
                            "read_to_string" => MonoType::Named(
                                "Result".to_string(),
                                vec![MonoType::simple("String"), MonoType::simple("i64")],
                            ),
                            "write_string" | "append_string" | "remove" => MonoType::Named(
                                "Result".to_string(),
                                vec![MonoType::simple("i64"), MonoType::simple("i64")],
                            ),
                            "exists" => MonoType::simple("bool"),
                            _ => MonoType::Unknown,
                        };
                    }
                    if ename == "env" {
                        return match field.name.as_str() {
                            "get" | "arg" | "cwd" => MonoType::Named(
                                "Result".to_string(),
                                vec![MonoType::simple("String"), MonoType::simple("i64")],
                            ),
                            "args_count" => MonoType::simple("i64"),
                            "set" => MonoType::simple("void"),
                            _ => MonoType::Unknown,
                        };
                    }
                    if ename == "json" {
                        return match field.name.as_str() {
                            "parse" => MonoType::Named(
                                "Result".to_string(),
                                vec![MonoType::simple("json.Value"), MonoType::simple("i64")],
                            ),
                            "object" | "array" => MonoType::simple("json.Value"),
                            _ => MonoType::Unknown,
                        };
                    }
                    if ename == "shared" && field.name == "new" {
                        let inner = arg_mts.first().cloned().unwrap_or(MonoType::Unknown);
                        return MonoType::Named("shared".to_string(), vec![inner]);
                    }
                    return expected.cloned().unwrap_or(MonoType::Unknown);
                }
            }

            // 2b. Instance method call `obj.method(args...)` -> desugar to `Type__method(obj, args...)`!
            let recv_mt = self.lower_expr(target, None);
            let recv_stripped = recv_mt.strip_region();
            let recv_base_name = match recv_stripped {
                MonoType::Named(n, _) => n.as_str(),
                _ => "",
            };
            if BUILTIN_RECEIVER_TYPES.contains(&recv_base_name) {
                return match (recv_base_name, field.name.as_str()) {
                    ("String", "equals" | "contains") => MonoType::simple("bool"),
                    ("Vec", "pop") => {
                        if let MonoType::Named(_, ref a) = recv_stripped {
                            a.first().cloned().unwrap_or(MonoType::Unknown)
                        } else {
                            MonoType::Unknown
                        }
                    }
                    ("HashMap", "get") => {
                        if let MonoType::Named(_, ref a) = recv_stripped {
                            a.get(1).cloned().unwrap_or(MonoType::Unknown)
                        } else {
                            MonoType::Unknown
                        }
                    }
                    ("HashMap", "has") => MonoType::simple("bool"),
                    ("ScopeHandle", "spawn") => {
                        let ret = arg_mts.first().cloned().unwrap_or(MonoType::simple("void"));
                        MonoType::Named("Task".to_string(), vec![ret])
                    }
                    ("Task", "join") => {
                        if let MonoType::Named(_, ref a) = recv_stripped {
                            a.first().cloned().unwrap_or(MonoType::simple("void"))
                        } else {
                            MonoType::simple("void")
                        }
                    }
                    ("shared", "clone") => recv_stripped.clone(),
                    ("shared", "get") => {
                        if let MonoType::Named(_, ref a) = recv_stripped {
                            a.first().cloned().unwrap_or(MonoType::Unknown)
                        } else {
                            MonoType::Unknown
                        }
                    }
                    ("shared", "ref_count") => MonoType::simple("i64"),
                    ("shared", "is_unique") => MonoType::simple("bool"),
                    ("json.Value", "get" | "at") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("json.Value"), MonoType::simple("i64")],
                    ),
                    ("json.Value", "get_str" | "at_str" | "as_str") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("String"), MonoType::simple("i64")],
                    ),
                    ("json.Value", "get_i64" | "at_i64" | "as_i64") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("i64"), MonoType::simple("i64")],
                    ),
                    ("json.Value", "get_f64" | "as_f64") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("f64"), MonoType::simple("i64")],
                    ),
                    ("json.Value", "get_bool" | "as_bool") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("bool"), MonoType::simple("i64")],
                    ),
                    ("json.Value", "has" | "is_null") => MonoType::simple("bool"),
                    ("json.Value", "stringify") => MonoType::simple("String"),
                    ("http.Server", "get" | "post" | "put" | "delete") => {
                        MonoType::simple("http.Server")
                    }
                    ("http.Request", "method" | "path" | "body") => MonoType::simple("String"),
                    ("http.Request", "query" | "header") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("String"), MonoType::simple("i64")],
                    ),
                    ("http.Request", "query_i64") => MonoType::simple("i64"),
                    ("http.Request", "json") => MonoType::Named(
                        "Result".to_string(),
                        vec![MonoType::simple("json.Value"), MonoType::simple("i64")],
                    ),
                    _ => MonoType::simple("void"),
                };
            }

            let recv_key = recv_stripped.mangle();
            let method_name = field.name.clone();
            if let Some(entry) = self
                .methods
                .get(&(recv_key, method_name))
                .cloned()
            {
                let recv_expr = (**target).clone();
                let recv_span = recv_expr.span;
                callee.kind = ExprKind::Ident(entry.mangled_fn);
                type_args.clear();
                args.insert(
                    0,
                    CallArg {
                        mode: entry.self_mode,
                        expr: recv_expr,
                        span: recv_span,
                    },
                );
                return entry.ret_ty;
            }
            return MonoType::Unknown;
        }

        // Case 3: Direct function call (`identity(42)`, `higher_score(c1, c2)`, `Ok(v)`, `foo(x)`)
        if let ExprKind::Ident(fn_name) = &mut callee.kind {
            if fn_name == "Ok" || fn_name == "Err" {
                if let Some(exp) = expected {
                    return exp.clone();
                }
                if let Some(ret) = &self.current_ret_ty {
                    if let MonoType::Named(n, _) = ret {
                        if n == "Result" {
                            return ret.clone();
                        }
                    }
                }
                let inner = arg_mts.first().cloned().unwrap_or(MonoType::Unknown);
                return if fn_name == "Ok" {
                    MonoType::Named("Result".to_string(), vec![inner, MonoType::Unknown])
                } else {
                    MonoType::Named("Result".to_string(), vec![MonoType::simple("void"), inner])
                };
            }
            if fn_name == "now_ms" {
                return MonoType::simple("f64");
            }
            if fn_name == "live_allocs" {
                return MonoType::simple("i64");
            }
            if fn_name == "print" || fn_name == "assert" {
                return MonoType::simple("void");
            }

            // Generic function call -> infer missing type args, check interface bounds, monomorphize!
            if let Some(tpl) = self.generic_fns.get(fn_name.as_str()).cloned() {
                if explicit_tas.is_empty() {
                    let tp_names: HashSet<String> = tpl
                        .type_params
                        .iter()
                        .map(|tp| tp.name.name.clone())
                        .collect();
                    let mut bindings = HashMap::new();
                    for (p, amt) in tpl.params.iter().zip(arg_mts.iter()) {
                        self.unify_type_expr(&p.ty, amt, &tp_names, &mut bindings);
                    }
                    if let (Some(ret_ast), Some(exp)) = (&tpl.return_type, expected) {
                        self.unify_type_expr(ret_ast, exp, &tp_names, &mut bindings);
                    }
                    explicit_tas = tpl
                        .type_params
                        .iter()
                        .map(|tp| {
                            bindings
                                .get(&tp.name.name)
                                .cloned()
                                .unwrap_or(MonoType::Unknown)
                        })
                        .collect();
                }
                let base = fn_name.clone();
                if let Some((mangled, ret_ty)) = self.instantiate_fn(&base, &explicit_tas, call_span)
                {
                    *fn_name = mangled;
                    type_args.clear();
                    return ret_ty;
                }
                type_args.clear();
                return MonoType::Unknown;
            }

            // Concrete function call
            type_args.clear();
            if let Some(sig) = self.concrete_fns.get(fn_name.as_str()) {
                return sig.ret_ty.clone();
            }
        }

        type_args.clear();
        MonoType::Unknown
    }
}

// ============================================================================
// AST Type Parameter Substitution (`T -> ConcreteTypeExpr`)
// ============================================================================

fn subst_type_expr(ty: &mut TypeExpr, subst: &HashMap<String, TypeExpr>) {
    match &mut ty.kind {
        TypeKind::RegionRef { inner, .. } => subst_type_expr(inner, subst),
        TypeKind::Tuple(elems) => {
            for e in elems {
                subst_type_expr(e, subst);
            }
        }
        TypeKind::Named { path, generics } => {
            for g in generics.iter_mut() {
                subst_type_expr(g, subst);
            }
            if path.len() == 1 && generics.is_empty() {
                if let Some(rep) = subst.get(&path[0].name) {
                    let orig_span = ty.span;
                    *ty = rep.clone();
                    ty.span = orig_span;
                }
            }
        }
    }
}

fn subst_fn_types(f: &mut FnDecl, subst: &HashMap<String, TypeExpr>) {
    for p in &mut f.params {
        subst_type_expr(&mut p.ty, subst);
    }
    if let Some(ret) = &mut f.return_type {
        subst_type_expr(ret, subst);
    }
    subst_block(&mut f.body, subst);
}

fn subst_block(block: &mut Block, subst: &HashMap<String, TypeExpr>) {
    for s in &mut block.stmts {
        subst_stmt(s, subst);
    }
    if let Some(tail) = &mut block.tail_expr {
        subst_expr(tail, subst);
    }
}

fn subst_stmt(stmt: &mut Stmt, subst: &HashMap<String, TypeExpr>) {
    match &mut stmt.kind {
        StmtKind::Let { ty, value, .. } => {
            if let Some(t) = ty {
                subst_type_expr(t, subst);
            }
            subst_expr(value, subst);
        }
        StmtKind::Assign { target, value, .. } => {
            subst_expr(target, subst);
            subst_expr(value, subst);
        }
        StmtKind::Return(opt) => {
            if let Some(e) = opt {
                subst_expr(e, subst);
            }
        }
        StmtKind::While { cond, body } => {
            subst_expr(cond, subst);
            subst_block(body, subst);
        }
        StmtKind::For { iter, body, .. } => {
            subst_expr(iter, subst);
            subst_block(body, subst);
        }
        StmtKind::Break | StmtKind::Continue => {}
        StmtKind::Expr(e) => subst_expr(e, subst),
    }
}

fn subst_expr(expr: &mut Expr, subst: &HashMap<String, TypeExpr>) {
    match &mut expr.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::String(_)
        | ExprKind::Bool(_)
        | ExprKind::Ident(_) => {}
        ExprKind::Tuple(elems) => {
            for e in elems {
                subst_expr(e, subst);
            }
        }
        ExprKind::Unary { expr: inner, .. } | ExprKind::Try(inner) => subst_expr(inner, subst),
        ExprKind::Binary { left, right, .. } => {
            subst_expr(left, subst);
            subst_expr(right, subst);
        }
        ExprKind::Field { target, .. } => subst_expr(target, subst),
        ExprKind::Index { target, index } => {
            subst_expr(target, subst);
            subst_expr(index, subst);
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            subst_expr(callee, subst);
            for ta in type_args {
                subst_type_expr(ta, subst);
            }
            for a in args {
                subst_expr(&mut a.expr, subst);
            }
        }
        ExprKind::StructLit {
            path,
            type_args,
            fields,
        } => {
            if path.len() == 1 && type_args.is_empty() {
                if let Some(TypeExpr {
                    kind: TypeKind::Named {
                        path: rpath,
                        generics: rgen,
                    },
                    ..
                }) = subst.get(&path[0].name)
                {
                    *path = rpath.clone();
                    *type_args = rgen.clone();
                }
            }
            for ta in type_args {
                subst_type_expr(ta, subst);
            }
            for f in fields {
                subst_expr(&mut f.value, subst);
            }
        }
        ExprKind::TypeApply { target, type_args } => {
            subst_expr(target, subst);
            for ta in type_args {
                subst_type_expr(ta, subst);
            }
        }
        ExprKind::Region { body, .. }
        | ExprKind::Scope { body, .. }
        | ExprKind::Unsafe(body)
        | ExprKind::Block(body) => {
            subst_block(body, subst);
        }
        ExprKind::InlineAsm { .. } => {}
        ExprKind::RegionAlloc { expr: inner, .. } | ExprKind::Closure { body: inner, .. } => {
            subst_expr(inner, subst);
        }
        ExprKind::If {
            cond,
            then_block,
            else_branch,
        } => {
            subst_expr(cond, subst);
            subst_block(then_block, subst);
            if let Some(el) = else_branch {
                subst_expr(el, subst);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            subst_expr(scrutinee, subst);
            for arm in arms {
                subst_expr(&mut arm.body, subst);
            }
        }
    }
}

// ============================================================================
// Monomorphized Span Stamping (`span.with_inst(inst_id)`) — Zero Collisions!
// ============================================================================

fn stamp_ident(id: &mut Ident, inst: u32) {
    id.span = id.span.with_inst(inst);
}

fn stamp_type(ty: &mut TypeExpr, inst: u32) {
    ty.span = ty.span.with_inst(inst);
    match &mut ty.kind {
        TypeKind::Named { path, generics } => {
            for p in path {
                stamp_ident(p, inst);
            }
            for g in generics {
                stamp_type(g, inst);
            }
        }
        TypeKind::RegionRef { region, inner } => {
            stamp_ident(region, inst);
            stamp_type(inner, inst);
        }
        TypeKind::Tuple(elems) => {
            for e in elems {
                stamp_type(e, inst);
            }
        }
    }
}

fn stamp_struct_inst(s: &mut StructDecl, inst: u32) {
    s.span = s.span.with_inst(inst);
    stamp_ident(&mut s.name, inst);
    for f in &mut s.fields {
        f.span = f.span.with_inst(inst);
        stamp_ident(&mut f.name, inst);
        stamp_type(&mut f.ty, inst);
    }
}

fn stamp_enum_inst(e: &mut EnumDecl, inst: u32) {
    e.span = e.span.with_inst(inst);
    stamp_ident(&mut e.name, inst);
    for v in &mut e.variants {
        v.span = v.span.with_inst(inst);
        stamp_ident(&mut v.name, inst);
        for f in &mut v.fields {
            stamp_type(f, inst);
        }
    }
}

fn stamp_impl_inst(imp: &mut ImplDecl, inst: u32) {
    imp.span = imp.span.with_inst(inst);
    stamp_type(&mut imp.target_type, inst);
    for m in &mut imp.methods {
        stamp_fn_inst(m, inst);
    }
}

fn stamp_fn_inst(f: &mut FnDecl, inst: u32) {
    f.span = f.span.with_inst(inst);
    stamp_ident(&mut f.name, inst);
    for p in &mut f.params {
        p.span = p.span.with_inst(inst);
        stamp_ident(&mut p.name, inst);
        stamp_type(&mut p.ty, inst);
    }
    if let Some(r) = &mut f.return_type {
        stamp_type(r, inst);
    }
    stamp_block(&mut f.body, inst);
}

fn stamp_block(b: &mut Block, inst: u32) {
    b.span = b.span.with_inst(inst);
    for s in &mut b.stmts {
        stamp_stmt(s, inst);
    }
    if let Some(t) = &mut b.tail_expr {
        stamp_expr(t, inst);
    }
}

fn stamp_stmt(s: &mut Stmt, inst: u32) {
    s.span = s.span.with_inst(inst);
    match &mut s.kind {
        StmtKind::Let { pattern, ty, value } => {
            stamp_pattern(pattern, inst);
            if let Some(t) = ty {
                stamp_type(t, inst);
            }
            stamp_expr(value, inst);
        }
        StmtKind::Assign { target, value, .. } => {
            stamp_expr(target, inst);
            stamp_expr(value, inst);
        }
        StmtKind::Return(opt) => {
            if let Some(e) = opt {
                stamp_expr(e, inst);
            }
        }
        StmtKind::While { cond, body } => {
            stamp_expr(cond, inst);
            stamp_block(body, inst);
        }
        StmtKind::For {
            binding,
            iter,
            body,
        } => {
            stamp_ident(binding, inst);
            stamp_expr(iter, inst);
            stamp_block(body, inst);
        }
        StmtKind::Break | StmtKind::Continue => {}
        StmtKind::Expr(e) => stamp_expr(e, inst),
    }
}

fn stamp_pattern(p: &mut Pattern, inst: u32) {
    match p {
        Pattern::Ident { name, .. } => stamp_ident(name, inst),
        Pattern::Tuple(ps, span) => {
            *span = span.with_inst(inst);
            for sub in ps {
                stamp_pattern(sub, inst);
            }
        }
    }
}

fn stamp_expr(e: &mut Expr, inst: u32) {
    e.span = e.span.with_inst(inst);
    match &mut e.kind {
        ExprKind::Int(_)
        | ExprKind::Float(_)
        | ExprKind::String(_)
        | ExprKind::Bool(_)
        | ExprKind::Ident(_) => {}
        ExprKind::Tuple(es) => {
            for sub in es {
                stamp_expr(sub, inst);
            }
        }
        ExprKind::Unary { expr: inner, .. } | ExprKind::Try(inner) => stamp_expr(inner, inst),
        ExprKind::Binary { left, right, .. } => {
            stamp_expr(left, inst);
            stamp_expr(right, inst);
        }
        ExprKind::Field { target, field } => {
            stamp_expr(target, inst);
            stamp_ident(field, inst);
        }
        ExprKind::Index { target, index } => {
            stamp_expr(target, inst);
            stamp_expr(index, inst);
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            stamp_expr(callee, inst);
            for ta in type_args {
                stamp_type(ta, inst);
            }
            for a in args {
                a.span = a.span.with_inst(inst);
                stamp_expr(&mut a.expr, inst);
            }
        }
        ExprKind::StructLit {
            path,
            type_args,
            fields,
        } => {
            for p in path {
                stamp_ident(p, inst);
            }
            for ta in type_args {
                stamp_type(ta, inst);
            }
            for f in fields {
                f.span = f.span.with_inst(inst);
                stamp_ident(&mut f.name, inst);
                stamp_expr(&mut f.value, inst);
            }
        }
        ExprKind::TypeApply { target, type_args } => {
            stamp_expr(target, inst);
            for ta in type_args {
                stamp_type(ta, inst);
            }
        }
        ExprKind::Region { name, body } => {
            stamp_ident(name, inst);
            stamp_block(body, inst);
        }
        ExprKind::Unsafe(body) => stamp_block(body, inst),
        ExprKind::InlineAsm { .. } => {}
        ExprKind::RegionAlloc { region, expr: inner } => {
            stamp_ident(region, inst);
            stamp_expr(inner, inst);
        }
        ExprKind::Scope { handle, body } => {
            stamp_ident(handle, inst);
            stamp_block(body, inst);
        }
        ExprKind::Closure { params, body } => {
            for p in params {
                stamp_ident(p, inst);
            }
            stamp_expr(body, inst);
        }
        ExprKind::If {
            cond,
            then_block,
            else_branch,
        } => {
            stamp_expr(cond, inst);
            stamp_block(then_block, inst);
            if let Some(el) = else_branch {
                stamp_expr(el, inst);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            stamp_expr(scrutinee, inst);
            for arm in arms {
                arm.span = arm.span.with_inst(inst);
                match &mut arm.pattern {
                    MatchPattern::Wildcard(s) | MatchPattern::Int(_, s) | MatchPattern::Bool(_, s) => {
                        *s = s.with_inst(inst);
                    }
                    MatchPattern::Variant {
                        path,
                        bindings,
                        span,
                    } => {
                        *span = span.with_inst(inst);
                        for p in path {
                            stamp_ident(p, inst);
                        }
                        for b in bindings {
                            stamp_ident(b, inst);
                        }
                    }
                }
                stamp_expr(&mut arm.body, inst);
            }
        }
        ExprKind::Block(b) => stamp_block(b, inst),
    }
}
