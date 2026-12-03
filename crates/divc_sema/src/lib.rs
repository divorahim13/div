pub mod mono;
pub mod types;

use divc_parser::ast::*;
use divc_span::{Diagnostic, Span};
use std::collections::{HashMap, HashSet};
use types::*;

#[derive(Debug, Clone, Copy, Default)]
pub struct CheckOptions {
    /// Enforces freestanding `no_std` mode across the entire program (`E0311` on any heap/OS runtime feature).
    pub no_std: bool,
}

pub struct CheckOutput {
    /// Concrete monomorphized & method-desugared `Program` ready for `divc_vra` & Cranelift.
    pub program: Program,
    pub typed: TypedProgram,
    pub diagnostics: Vec<Diagnostic>,
}

/// Runs interface verification, generic monomorphization, method desugaring,
/// and 2-pass semantic type checking over a parsed DIV `Program`.
pub fn check(program: &Program) -> CheckOutput {
    check_with_options(program, CheckOptions::default())
}

/// Same as `check`, with explicit compilation options (e.g. `no_std: true` bare-metal enforcement).
pub fn check_with_options(program: &Program, opts: CheckOptions) -> CheckOutput {
    let (lowered, mut diagnostics) = mono::monomorphize_and_lower(program);
    let mut checker = Checker::new(opts.no_std);
    checker.check_program(&lowered);
    diagnostics.extend(checker.diagnostics);
    CheckOutput {
        program: lowered,
        typed: checker.typed,
        diagnostics,
    }
}

#[derive(Debug, Clone)]
struct VarBinding {
    ty: Type,
    is_mut: bool,
    _span: Span,
}

struct Checker {
    typed: TypedProgram,
    diagnostics: Vec<Diagnostic>,
    imported_namespaces: HashSet<String>,
    scopes: Vec<HashMap<String, VarBinding>>,
    active_regions: Vec<String>,
    current_fn_ret: Option<Type>,
    inferred_closure_ret: Option<Type>,
    loop_depth: usize,
    global_no_std: bool,
    fn_no_std: bool,
    unsafe_depth: usize,
}

impl Checker {
    fn new(global_no_std: bool) -> Self {
        Self {
            typed: TypedProgram::default(),
            diagnostics: Vec::new(),
            imported_namespaces: HashSet::new(),
            scopes: Vec::new(),
            active_regions: Vec::new(),
            current_fn_ret: None,
            inferred_closure_ret: None,
            loop_depth: 0,
            global_no_std,
            fn_no_std: false,
            unsafe_depth: 0,
        }
    }

    fn in_no_std(&self) -> bool {
        self.global_no_std || self.fn_no_std
    }

    fn reject_in_no_std(&mut self, feature: &str, span: Span) {
        if self.in_no_std() {
            self.diagnostics.push(
                Diagnostic::error(
                    "E0311",
                    format!("`{feature}` is not available in `no_std` freestanding mode"),
                    span,
                )
                .with_hint(
                    "`no_std` code compiles with zero heap/OS runtime dependencies; use stack structs, `Slice<T>`, `Result<T, E>`, or `unsafe` raw-pointer intrinsics instead",
                ),
            );
        }
    }

    fn require_unsafe(&mut self, op: &str, span: Span) {
        if self.unsafe_depth == 0 {
            self.diagnostics.push(
                Diagnostic::error(
                    "E0310",
                    format!("`{op}` is an unsafe raw-memory operation and requires an `unsafe {{ ... }}` block"),
                    span,
                )
                .with_hint(format!("wrap this call inside `unsafe {{ {op}(...) }}`")),
            );
        }
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn define_var(&mut self, name: String, binding: VarBinding) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, binding);
        }
    }

    fn lookup_var(&self, name: &str) -> Option<&VarBinding> {
        for scope in self.scopes.iter().rev() {
            if let Some(b) = scope.get(name) {
                return Some(b);
            }
        }
        None
    }

    fn record_expr_type(&mut self, span: Span, ty: Type) -> Type {
        self.typed.expr_types.insert(span, ty.clone());
        ty
    }

    // ========================================================================
    // Two-Pass Entry Point
    // ========================================================================

    fn check_program(&mut self, program: &Program) {
        // --- Pass 1A: Collect imports & struct names ---
        for item in &program.items {
            match item {
                Item::Import(imp) => {
                    if self.global_no_std
                        && imp.path.first().map(|p| p.name.as_str()) == Some("std")
                    {
                        let joined = imp
                            .path
                            .iter()
                            .map(|p| p.name.as_str())
                            .collect::<Vec<_>>()
                            .join(".");
                        self.reject_in_no_std(&format!("import {joined}"), imp.span);
                    }
                    if let Some(last) = imp.path.last() {
                        self.imported_namespaces.insert(last.name.clone());
                    }
                }
                Item::Struct(s) => {
                    if let Some(prev) = self.typed.structs.get(&s.name.name) {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0201",
                                format!("duplicate struct definition `{}`", s.name.name),
                                s.name.span,
                            )
                            .with_hint(format!(
                                "`{}` was already defined earlier in this module (byte {})",
                                s.name.name, prev.span.start
                            )),
                        );
                    } else {
                        self.typed.structs.insert(
                            s.name.name.clone(),
                            StructInfo {
                                name: s.name.name.clone(),
                                layout: s.layout,
                                fields: Vec::new(),
                                field_map: HashMap::new(),
                                span: s.span,
                            },
                        );
                    }
                }
                Item::Enum(e) => {
                    if self.typed.enums.contains_key(&e.name.name)
                        || self.typed.structs.contains_key(&e.name.name)
                    {
                        self.diagnostics.push(Diagnostic::error(
                            "E0201",
                            format!("duplicate type definition `{}`", e.name.name),
                            e.name.span,
                        ));
                    } else {
                        self.typed.enums.insert(
                            e.name.name.clone(),
                            EnumInfo {
                                name: e.name.name.clone(),
                                variants: Vec::new(),
                                variant_map: HashMap::new(),
                                span: e.span,
                            },
                        );
                    }
                }
                Item::Function(_)
                | Item::Test(_)
                | Item::Bench(_)
                | Item::Interface(_)
                | Item::Impl(_) => {}
            }
        }

        // --- Pass 1B: Resolve struct field types, enum variants & function signatures ---
        for item in &program.items {
            match item {
                Item::Enum(e) => {
                    let mut variants = Vec::new();
                    let mut variant_map = HashMap::new();
                    for (idx, v) in e.variants.iter().enumerate() {
                        if variant_map.contains_key(&v.name.name) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0202",
                                format!(
                                    "duplicate variant `{}` in enum `{}`",
                                    v.name.name, e.name.name
                                ),
                                v.name.span,
                            ));
                            continue;
                        }
                        let fields = v.fields.iter().map(|t| self.resolve_type(t)).collect();
                        variant_map.insert(v.name.name.clone(), idx);
                        variants.push(VariantInfo {
                            name: v.name.name.clone(),
                            tag: idx,
                            fields,
                        });
                    }
                    if let Some(info) = self.typed.enums.get_mut(&e.name.name) {
                        info.variants = variants;
                        info.variant_map = variant_map;
                    }
                }
                Item::Struct(s) => {
                    let mut fields = Vec::new();
                    let mut field_map = HashMap::new();
                    for f in &s.fields {
                        let fty = self.resolve_type(&f.ty);
                        if field_map.contains_key(&f.name.name) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0202",
                                format!(
                                    "duplicate field `{}` in struct `{}`",
                                    f.name.name, s.name.name
                                ),
                                f.name.span,
                            ));
                        } else {
                            field_map.insert(f.name.name.clone(), fty.clone());
                            fields.push((f.name.name.clone(), fty));
                        }
                    }
                    if let Some(info) = self.typed.structs.get_mut(&s.name.name) {
                        info.fields = fields;
                        info.field_map = field_map;
                    }
                }
                Item::Function(f) => {
                    self.validate_fn_attributes(f);
                    if self.typed.functions.contains_key(&f.name.name) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0203",
                            format!("duplicate function definition `{}`", f.name.name),
                            f.name.span,
                        ));
                        continue;
                    }
                    let mut params = Vec::new();
                    for p in &f.params {
                        let pty = self.resolve_type(&p.ty);
                        params.push(ParamInfo {
                            name: p.name.name.clone(),
                            mode: p.mode,
                            ty: pty,
                        });
                    }
                    let ret = f
                        .return_type
                        .as_ref()
                        .map(|t| self.resolve_type(t))
                        .unwrap_or(Type::Void);

                    self.typed.functions.insert(
                        f.name.name.clone(),
                        FnSig {
                            name: f.name.name.clone(),
                            is_pub: f.is_pub,
                            is_comptime: f.is_comptime,
                            params,
                            ret,
                            span: f.span,
                        },
                    );
                }
                Item::Import(_)
                | Item::Test(_)
                | Item::Bench(_)
                | Item::Interface(_)
                | Item::Impl(_) => {}
            }
        }

        // --- Pass 2: Type check every function & test body ---
        for item in &program.items {
            match item {
                Item::Function(f) => self.check_fn(f),
                Item::Test(t) => self.check_test(t),
                Item::Bench(b) => self.check_bench(b),
                _ => {}
            }
        }
    }

    fn validate_fn_attributes(&mut self, f: &FnDecl) {
        for attr in &f.attrs {
            match attr.name.name.as_str() {
                "export" => {
                    if !f.is_pub {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0220",
                                format!(
                                    "`@export` function `{}` must be marked `pub`",
                                    f.name.name
                                ),
                                attr.span,
                            )
                            .with_hint(format!(
                                "change declaration to `pub fn {}(...)`",
                                f.name.name
                            )),
                        );
                    }
                    for target in &attr.args {
                        if !matches!(
                            target.name.as_str(),
                            "python" | "node" | "c" | "wasm"
                        ) {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0221",
                                    format!("unknown `@export` target `{}`", target.name),
                                    target.span,
                                )
                                .with_hint("supported targets are: `python`, `node`, `c`, `wasm`"),
                            );
                        }
                    }
                }
                "inline" | "no_std" => {}
                other => {
                    self.diagnostics.push(Diagnostic::error(
                        "E0222",
                        format!("unknown attribute `@{}`", other),
                        attr.span,
                    ));
                }
            }
        }
    }

    // ========================================================================
    // Type Resolution
    // ========================================================================

    fn resolve_type(&mut self, ty: &TypeExpr) -> Type {
        match &ty.kind {
            TypeKind::RegionRef { region, inner } => {
                let inner_ty = self.resolve_type(inner);
                Type::RegionRef {
                    region: region.name.clone(),
                    inner: Box::new(inner_ty),
                }
            }
            TypeKind::Tuple(elems) => {
                let resolved = elems.iter().map(|e| self.resolve_type(e)).collect();
                Type::Tuple(resolved)
            }
            TypeKind::Named { path, generics } => {
                if path.len() > 1 {
                    let ns = &path[0].name;
                    let full = path
                        .iter()
                        .map(|p| p.name.as_str())
                        .collect::<Vec<_>>()
                        .join(".");
                    if full == "json.Value" && self.imported_namespaces.contains("json") {
                        return Type::JsonValue;
                    }
                    if self.imported_namespaces.contains(ns) {
                        return Type::Extern(full);
                    }
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0204",
                            format!("unknown module namespace `{}` in type `{}`", ns, full),
                            ty.span,
                        )
                        .with_hint(format!("did you forget `import std.{}`?", ns)),
                    );
                    return Type::Error;
                }

                let name = path[0].name.as_str();
                match name {
                    "i64" => Type::I64,
                    "u64" => Type::U64,
                    "i32" => Type::I32,
                    "u32" => Type::U32,
                    "u16" => Type::U16,
                    "u8" => Type::U8,
                    "f64" => Type::F64,
                    "bool" => Type::Bool,
                    "str" => Type::Str,
                    "String" => {
                        self.reject_in_no_std("String", ty.span);
                        Type::OwnedString
                    }
                    "void" => Type::Void,
                    "Error" => Type::Extern("Error".to_string()),
                    "Result" | "HashMap" => {
                        if name == "HashMap" {
                            self.reject_in_no_std("HashMap", ty.span);
                        }
                        if generics.len() != 2 {
                            self.diagnostics.push(Diagnostic::error(
                                "E0205",
                                format!(
                                    "`{}` expects 2 type arguments, found {}",
                                    name,
                                    generics.len()
                                ),
                                ty.span,
                            ));
                            return Type::Error;
                        }
                        let a0 = self.resolve_type(&generics[0]);
                        let a1 = self.resolve_type(&generics[1]);
                        Type::Generic {
                            name: name.to_string(),
                            args: vec![a0, a1],
                        }
                    }
                    "Slice" | "Table" | "Vec" | "shared" | "Task" => {
                        if name != "Slice" {
                            self.reject_in_no_std(name, ty.span);
                        }
                        if generics.len() != 1 {
                            self.diagnostics.push(Diagnostic::error(
                                "E0205",
                                format!(
                                    "`{}` expects 1 type argument, found {}",
                                    name,
                                    generics.len()
                                ),
                                ty.span,
                            ));
                            return Type::Error;
                        }
                        let elem = self.resolve_type(&generics[0]);
                        Type::Generic {
                            name: name.to_string(),
                            args: vec![elem],
                        }
                    }
                    _ => {
                        if let Some(sinfo) = self.typed.structs.get(name) {
                            Type::Struct {
                                name: sinfo.name.clone(),
                                layout: sinfo.layout,
                            }
                        } else if let Some(einfo) = self.typed.enums.get(name) {
                            Type::Enum {
                                name: einfo.name.clone(),
                            }
                        } else {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0204",
                                    format!("unknown type `{}`", name),
                                    ty.span,
                                )
                                .with_hint(
                                    "built-in types are `i64`, `u64`, `f64`, `bool`, `str`, `void`, `Result<T, E>`, `Slice<T>`, `Table<T>`",
                                ),
                            );
                            Type::Error
                        }
                    }
                }
            }
        }
    }

    // ========================================================================
    // Function, Block & Statement Checking
    // ========================================================================

    fn check_fn(&mut self, f: &FnDecl) {
        let Some(sig) = self.typed.functions.get(&f.name.name).cloned() else {
            return;
        };

        let prev_fn_no_std = self.fn_no_std;
        self.fn_no_std = f.attrs.iter().any(|a| a.name.name == "no_std");
        self.current_fn_ret = Some(sig.ret.clone());
        self.push_scope();

        for (param_ast, param_info) in f.params.iter().zip(sig.params.iter()) {
            self.define_var(
                param_info.name.clone(),
                VarBinding {
                    ty: param_info.ty.clone(),
                    is_mut: matches!(param_info.mode, ParamMode::Mut | ParamMode::Take),
                    _span: param_ast.span,
                },
            );
        }

        let body_ty = self.check_block(&f.body);

        // If function returns non-void and has a tail expression, verify match
        if sig.ret != Type::Void {
            if let Some(tail) = &f.body.tail_expr {
                if !expr_definitely_returns(tail) && !body_ty.is_compatible_with(&sig.ret) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0210",
                            format!(
                                "function `{}` expects return type `{}`, but tail expression has type `{}`",
                                f.name.name, sig.ret, body_ty
                            ),
                            tail.span,
                        )
                        .with_hint("ensure the final expression matches the declared `->` return type"),
                    );
                }
            } else if !block_definitely_returns(&f.body) {
                self.diagnostics.push(
                    Diagnostic::error(
                        "E0210",
                        format!(
                            "function `{}` declares return type `{}` but may exit without returning a value",
                            f.name.name, sig.ret
                        ),
                        f.name.span,
                    )
                    .with_hint("add a `return` statement or a final tail expression"),
                );
            }
        }

        self.pop_scope();
        self.current_fn_ret = None;
        self.fn_no_std = prev_fn_no_std;
    }

    fn check_test(&mut self, t: &TestDecl) {
        self.current_fn_ret = Some(Type::Void);
        self.push_scope();
        let _ = self.check_block(&t.body);
        self.pop_scope();
        self.current_fn_ret = None;
    }

    fn check_bench(&mut self, b: &BenchDecl) {
        self.current_fn_ret = Some(Type::Void);
        self.push_scope();
        let _ = self.check_block(&b.body);
        self.pop_scope();
        self.current_fn_ret = None;
    }

    fn check_block(&mut self, block: &Block) -> Type {
        self.push_scope();
        for stmt in &block.stmts {
            self.check_stmt(stmt);
        }
        let res = if let Some(tail) = &block.tail_expr {
            self.check_expr(tail)
        } else if matches!(
            block.stmts.last().map(|s| &s.kind),
            Some(StmtKind::Return(_) | StmtKind::Break | StmtKind::Continue)
        ) {
            Type::Never
        } else {
            Type::Void
        };
        self.pop_scope();
        res
    }

    fn check_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { pattern, ty, value } => {
                // Support annotation-driven constructors: `Table.new(cap)`, `Vec.new()`, `HashMap.new()`
                let val_ty = if let (Some(annot), ExprKind::Call { callee, args, .. }) =
                    (ty.as_ref(), &value.kind)
                {
                    if is_table_new_call(callee) {
                        let expected = self.resolve_type(annot);
                        if args.len() != 1 {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!("`Table.new` expects 1 capacity argument, found {}", args.len()),
                                value.span,
                            ));
                        } else {
                            let cap_ty = self.check_expr(&args[0].expr);
                            if !cap_ty.is_error() && !cap_ty.is_integer() {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!("`Table.new` capacity must be integer, found `{}`", cap_ty),
                                    args[0].span,
                                ));
                            }
                        }
                        self.record_expr_type(value.span, expected.clone());
                        expected
                    } else if is_collection_new_call(callee, "Vec")
                        || is_collection_new_call(callee, "HashMap")
                    {
                        let expected = self.resolve_type(annot);
                        if !args.is_empty() {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!("`.new()` expects 0 arguments, found {}", args.len()),
                                value.span,
                            ));
                        }
                        self.record_expr_type(value.span, expected.clone());
                        expected
                    } else {
                        self.check_expr(value)
                    }
                } else {
                    self.check_expr(value)
                };

                let final_ty = if let Some(annot) = ty {
                    let expected = self.resolve_type(annot);
                    if !val_ty.is_compatible_with(&expected) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!(
                                "type mismatch in `let` binding: expected `{}`, found `{}`",
                                expected, val_ty
                            ),
                            value.span,
                        ));
                    }
                    expected
                } else {
                    val_ty
                };
                self.bind_pattern(pattern, final_ty);
            }
            StmtKind::Assign { target, op, value } => {
                let target_ty = self.check_expr(target);
                let value_ty = self.check_expr(value);

                // Verify target is mutable if it's a root identifier
                if let Some(root_ident) = root_var_name(target) {
                    if let Some(binding) = self.lookup_var(root_ident).cloned() {
                        if !binding.is_mut {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0206",
                                    format!("cannot assign to immutable variable `{}`", root_ident),
                                    target.span,
                                )
                                .with_hint(format!(
                                    "declare it as mutable: `let mut {} = ...`",
                                    root_ident
                                )),
                            );
                        }
                    }
                }

                match op {
                    AssignOp::Assign => {
                        if !value_ty.is_compatible_with(&target_ty) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!(
                                    "cannot assign value of type `{}` to `{}`",
                                    value_ty, target_ty
                                ),
                                value.span,
                            ));
                        }
                    }
                    AssignOp::AddAssign
                    | AssignOp::SubAssign
                    | AssignOp::MulAssign
                    | AssignOp::DivAssign => {
                        if !target_ty.is_error()
                            && !matches!(target_ty, Type::Extern(_))
                            && !target_ty.is_numeric()
                        {
                            self.diagnostics.push(Diagnostic::error(
                                "E0212",
                                format!(
                                    "compound arithmetic assignment requires a numeric type, found `{}`",
                                    target_ty
                                ),
                                target.span,
                            ));
                        } else if !value_ty.is_compatible_with(&target_ty) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!(
                                    "type mismatch in compound assignment: left is `{}`, right is `{}`",
                                    target_ty, value_ty
                                ),
                                value.span,
                            ));
                        }
                    }
                }
            }
            StmtKind::Return(expr_opt) => {
                let actual = match expr_opt {
                    Some(e) => self.check_expr(e),
                    None => Type::Void,
                };
                if let Some(expected) = self.current_fn_ret.clone() {
                    if !actual.is_compatible_with(&expected) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0210",
                            format!(
                                "return type mismatch: expected `{}`, found `{}`",
                                expected, actual
                            ),
                            stmt.span,
                        ));
                    }
                } else {
                    self.inferred_closure_ret = Some(actual);
                }
            }
            StmtKind::While { cond, body } => {
                let cond_ty = self.check_expr(cond);
                if !cond_ty.is_compatible_with(&Type::Bool) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0211",
                        format!("`while` condition must be `bool`, found `{}`", cond_ty),
                        cond.span,
                    ));
                }
                self.loop_depth += 1;
                self.check_block(body);
                self.loop_depth -= 1;
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                let iter_ty = self.check_expr(iter);
                let item_ty = match iter_ty {
                    Type::Range(inner) => *inner,
                    Type::Generic { ref name, ref args }
                        if matches!(name.as_str(), "Slice" | "Table" | "Vec") && args.len() == 1 =>
                    {
                        args[0].clone()
                    }
                    Type::Extern(ref name) => Type::Extern(format!("{}.item", name)),
                    Type::Error => Type::Error,
                    other => {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0216",
                                format!("cannot iterate over type `{}` in `for` loop", other),
                                iter.span,
                            )
                            .with_hint("expected a range (`0..10`), `Slice<T>`, or `Table<T>`"),
                        );
                        Type::Error
                    }
                };
                self.push_scope();
                self.define_var(
                    binding.name.clone(),
                    VarBinding {
                        ty: item_ty,
                        is_mut: false,
                        _span: binding.span,
                    },
                );
                self.loop_depth += 1;
                for s in &body.stmts {
                    self.check_stmt(s);
                }
                if let Some(tail) = &body.tail_expr {
                    self.check_expr(tail);
                }
                self.loop_depth -= 1;
                self.pop_scope();
            }
            StmtKind::Break | StmtKind::Continue => {
                if self.loop_depth == 0 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0217",
                        "`break`/`continue` can only be used inside a loop",
                        stmt.span,
                    ));
                }
            }
            StmtKind::Expr(e) => {
                self.check_expr(e);
            }
        }
    }

    fn bind_pattern(&mut self, pattern: &Pattern, ty: Type) {
        match pattern {
            Pattern::Ident { is_mut, name } => {
                self.define_var(
                    name.name.clone(),
                    VarBinding {
                        ty,
                        is_mut: *is_mut,
                        _span: name.span,
                    },
                );
            }
            Pattern::Tuple(pats, span) => match ty {
                Type::Tuple(elems) if elems.len() == pats.len() => {
                    for (p, t) in pats.iter().zip(elems.into_iter()) {
                        self.bind_pattern(p, t);
                    }
                }
                Type::Extern(_) | Type::Error => {
                    for p in pats {
                        self.bind_pattern(p, Type::Extern("tuple_elem".to_string()));
                    }
                }
                other => {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!(
                            "cannot destructure value of type `{}` into a {}-element tuple",
                            other,
                            pats.len()
                        ),
                        *span,
                    ));
                    for p in pats {
                        self.bind_pattern(p, Type::Error);
                    }
                }
            },
        }
    }

    // ========================================================================
    // Expression Checking
    // ========================================================================

    fn check_expr(&mut self, expr: &Expr) -> Type {
        let ty = match &expr.kind {
            ExprKind::Int(_) => Type::I64,
            ExprKind::Float(_) => Type::F64,
            ExprKind::String(_) => Type::Str,
            ExprKind::Bool(_) => Type::Bool,
            ExprKind::Ident(name) => {
                if let Some(binding) = self.lookup_var(name) {
                    binding.ty.clone()
                } else if self.imported_namespaces.contains(name) {
                    Type::Extern(name.clone())
                } else if self.typed.functions.contains_key(name) {
                    let sig = &self.typed.functions[name];
                    Type::Closure {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.ret.clone()),
                    }
                } else {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0200",
                            format!("undefined variable `{}`", name),
                            expr.span,
                        )
                        .with_hint(format!(
                            "check the spelling of `{}` or declare it with `let {} = ...`",
                            name, name
                        )),
                    );
                    Type::Error
                }
            }
            ExprKind::Tuple(elems) => {
                let ts = elems.iter().map(|e| self.check_expr(e)).collect();
                Type::Tuple(ts)
            }
            ExprKind::Unary { op, expr: inner } => {
                let inner_ty = self.check_expr(inner);
                match op {
                    UnaryOp::Neg => {
                        if !inner_ty.is_error() && !inner_ty.is_numeric() {
                            self.diagnostics.push(Diagnostic::error(
                                "E0212",
                                format!("cannot apply unary `-` to type `{}`", inner_ty),
                                expr.span,
                            ));
                            Type::Error
                        } else {
                            inner_ty
                        }
                    }
                    UnaryOp::Not => {
                        if !inner_ty.is_compatible_with(&Type::Bool) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0212",
                                format!("cannot apply unary `!` to type `{}` (expected `bool`)", inner_ty),
                                expr.span,
                            ));
                            Type::Error
                        } else {
                            Type::Bool
                        }
                    }
                }
            }
            ExprKind::Binary { left, op, right } => {
                let lt = self.check_expr(left);
                let rt = self.check_expr(right);
                self.check_binary(*op, lt, rt, expr.span)
            }
            ExprKind::Try(inner) => {
                let inner_ty = self.check_expr(inner);
                match inner_ty {
                    Type::Generic { ref name, ref args } if name == "Result" && args.len() == 2 => {
                        // Ensure enclosing function also returns a compatible Result<_, E>
                        match &self.current_fn_ret {
                            Some(Type::Generic { name: rname, args: rargs })
                                if rname == "Result" && rargs.len() == 2 =>
                            {
                                if !args[1].is_compatible_with(&rargs[1]) {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0218",
                                        format!(
                                            "`?` error type `{}` is incompatible with function error type `{}`",
                                            args[1], rargs[1]
                                        ),
                                        expr.span,
                                    ));
                                }
                            }
                            _ => {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "E0218",
                                        "`?` operator can only be used inside a function returning `Result<T, E>`",
                                        expr.span,
                                    )
                                    .with_hint("change the function return type to `-> Result<..., ...>` or handle with `match`"),
                                );
                            }
                        }
                        args[0].clone()
                    }
                    Type::Extern(name) => Type::Extern(format!("ok({})", name)),
                    Type::Error => Type::Error,
                    other => {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0218",
                                format!("`?` operator requires a `Result<T, E>`, found `{}`", other),
                                expr.span,
                            )
                            .with_hint("only functions returning `Result<T, E>` can be unwrapped with `?`"),
                        );
                        Type::Error
                    }
                }
            }
            ExprKind::Field { target, field } => {
                // Unit enum variant access: `Shape.Point`
                if let ExprKind::Ident(ename) = &target.kind {
                    if let Some(einfo) = self.typed.enums.get(ename).cloned() {
                        if let Some(&tag) = einfo.variant_map.get(&field.name) {
                            let vinfo = &einfo.variants[tag];
                            if !vinfo.fields.is_empty() {
                                self.diagnostics.push(
                                    Diagnostic::error(
                                        "E0207",
                                        format!(
                                            "enum variant `{}.{}` expects {} argument(s)",
                                            ename,
                                            field.name,
                                            vinfo.fields.len()
                                        ),
                                        expr.span,
                                    )
                                    .with_hint(format!("call it like `{}.{}(...)`", ename, field.name)),
                                );
                                return self.record_expr_type(expr.span, Type::Error);
                            }
                            return self.record_expr_type(
                                expr.span,
                                Type::Enum {
                                    name: einfo.name,
                                },
                            );
                        } else {
                            let avail: Vec<&str> =
                                einfo.variants.iter().map(|v| v.name.as_str()).collect();
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0213",
                                    format!("enum `{}` has no variant `{}`", ename, field.name),
                                    field.span,
                                )
                                .with_hint(format!("available variants: {}", avail.join(", "))),
                            );
                            return self.record_expr_type(expr.span, Type::Error);
                        }
                    }
                }
                let target_ty = self.check_expr(target);
                self.resolve_field_access(target_ty, field)
            }
            ExprKind::Index { target, index } => {
                let target_ty = self.check_expr(target);
                let idx_ty = self.check_expr(index);
                if !idx_ty.is_error() && !idx_ty.is_integer() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!("index must be an integer (`i64`/`u64`), found `{}`", idx_ty),
                        index.span,
                    ));
                }
                match target_ty {
                    Type::Generic { ref name, ref args }
                        if matches!(name.as_str(), "Slice" | "Table" | "Vec") && args.len() == 1 =>
                    {
                        args[0].clone()
                    }
                    Type::Extern(n) => Type::Extern(format!("{}[]", n)),
                    Type::Error => Type::Error,
                    other => {
                        self.diagnostics.push(Diagnostic::error(
                            "E0219",
                            format!("type `{}` cannot be indexed", other),
                            target.span,
                        ));
                        Type::Error
                    }
                }
            }
            ExprKind::Call { callee, args, .. } => self.check_call(callee, args, expr.span),
            ExprKind::StructLit { path, fields, .. } => {
                self.check_struct_lit(path, fields, expr.span)
            }
            ExprKind::TypeApply { target, .. } => self.check_expr(target),
            ExprKind::Region { name, body } => {
                self.reject_in_no_std("region arena", expr.span);
                self.active_regions.push(name.name.clone());
                let res = self.check_block(body);
                self.active_regions.pop();
                res
            }
            ExprKind::Unsafe(body) => {
                self.unsafe_depth += 1;
                let res = self.check_block(body);
                self.unsafe_depth -= 1;
                res
            }
            ExprKind::InlineAsm { .. } => {
                self.require_unsafe("asm!", expr.span);
                Type::Void
            }
            ExprKind::RegionAlloc { region, expr: inner } => {
                if !self.active_regions.contains(&region.name) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0215",
                            format!("region `@{}` is not active in this scope", region.name),
                            region.span,
                        )
                        .with_hint(format!(
                            "wrap this allocation inside a `region {} {{ ... }}` block",
                            region.name
                        )),
                    );
                }
                let inner_ty = self.check_expr(inner);
                Type::RegionRef {
                    region: region.name.clone(),
                    inner: Box::new(inner_ty),
                }
            }
            ExprKind::Scope { handle, body } => {
                self.reject_in_no_std("scope |s| structured concurrency", expr.span);
                self.push_scope();
                self.define_var(
                    handle.name.clone(),
                    VarBinding {
                        ty: Type::Extern("ScopeHandle".to_string()),
                        is_mut: false,
                        _span: handle.span,
                    },
                );
                let mut res = Type::Void;
                for s in &body.stmts {
                    self.check_stmt(s);
                }
                if let Some(tail) = &body.tail_expr {
                    res = self.check_expr(tail);
                }
                self.pop_scope();
                res
            }
            ExprKind::Closure { params, body } => {
                let saved_fn_ret = self.current_fn_ret.take();
                let saved_closure_ret = self.inferred_closure_ret.take();
                self.push_scope();
                let mut param_tys = Vec::new();
                for p in params {
                    let pt = Type::Extern(format!("closure_param({})", p.name));
                    param_tys.push(pt.clone());
                    self.define_var(
                        p.name.clone(),
                        VarBinding {
                            ty: pt,
                            is_mut: false,
                            _span: p.span,
                        },
                    );
                }
                let body_ty = self.check_expr(body);
                let ret = if body_ty == Type::Never {
                    self.inferred_closure_ret.take().unwrap_or(Type::Void)
                } else {
                    body_ty
                };
                self.pop_scope();
                self.current_fn_ret = saved_fn_ret;
                self.inferred_closure_ret = saved_closure_ret;
                Type::Closure {
                    params: param_tys,
                    ret: Box::new(ret),
                }
            }
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                let cond_ty = self.check_expr(cond);
                if !cond_ty.is_compatible_with(&Type::Bool) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0211",
                        format!("`if` condition must be `bool`, found `{}`", cond_ty),
                        cond.span,
                    ));
                }
                let then_ty = self.check_block(then_block);
                if let Some(el) = else_branch {
                    let else_ty = self.check_expr(el);
                    if !else_ty.is_compatible_with(&then_ty) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!(
                                "`if` and `else` branches have incompatible types: `{}` vs `{}`",
                                then_ty, else_ty
                            ),
                            el.span,
                        ));
                        Type::Error
                    } else if then_ty == Type::Never {
                        else_ty
                    } else {
                        then_ty
                    }
                } else {
                    Type::Void
                }
            }
            ExprKind::Match { scrutinee, arms } => self.check_match(scrutinee, arms, expr.span),
            ExprKind::Block(b) => self.check_block(b),
        };

        self.record_expr_type(expr.span, ty)
    }

    fn check_binary(&mut self, op: BinaryOp, lt: Type, rt: Type, span: Span) -> Type {
        if lt.is_error() || rt.is_error() {
            return Type::Error;
        }
        if matches!(lt, Type::Extern(_)) || matches!(rt, Type::Extern(_)) {
            return match op {
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte
                | BinaryOp::And
                | BinaryOp::Or => Type::Bool,
                BinaryOp::Range => Type::Range(Box::new(Type::I64)),
                _ => {
                    if !matches!(lt, Type::Extern(_)) {
                        lt
                    } else {
                        rt
                    }
                }
            };
        }

        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                if !lt.is_numeric() || !rt.is_numeric() {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0212",
                            format!(
                                "arithmetic operator `{:?}` requires numeric operands, found `{}` and `{}`",
                                op, lt, rt
                            ),
                            span,
                        )
                        .with_hint("DIV does not perform implicit string/number coercion"),
                    );
                    return Type::Error;
                }
                if !rt.is_compatible_with(&lt) {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0208",
                            format!(
                                "cannot apply `{:?}` between mismatched numeric types `{}` and `{}`",
                                op, lt, rt
                            ),
                            span,
                        )
                        .with_hint("both sides of an arithmetic expression must have the same numeric type"),
                    );
                    return Type::Error;
                }
                lt
            }
            BinaryOp::Range => {
                if !lt.is_integer() || !rt.is_integer() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0212",
                        format!("range `..` requires integers, found `{}` and `{}`", lt, rt),
                        span,
                    ));
                    return Type::Error;
                }
                Type::Range(Box::new(lt))
            }
            BinaryOp::Eq | BinaryOp::Neq => {
                if !rt.is_compatible_with(&lt) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!("cannot compare `{}` with `{}`", lt, rt),
                        span,
                    ));
                }
                Type::Bool
            }
            BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte => {
                if !lt.is_numeric() || !rt.is_numeric() || !rt.is_compatible_with(&lt) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!(
                            "ordering comparison requires matching numeric types, found `{}` and `{}`",
                            lt, rt
                        ),
                        span,
                    ));
                }
                Type::Bool
            }
            BinaryOp::And | BinaryOp::Or => {
                if !lt.is_compatible_with(&Type::Bool) || !rt.is_compatible_with(&Type::Bool) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0212",
                        format!(
                            "logical operator requires `bool` operands, found `{}` and `{}`",
                            lt, rt
                        ),
                        span,
                    ));
                }
                Type::Bool
            }
        }
    }

    fn resolve_field_access(&mut self, target_ty: Type, field: &Ident) -> Type {
        match target_ty {
            Type::Struct { name, .. } => {
                if let Some(info) = self.typed.structs.get(&name) {
                    if let Some(fty) = info.field_map.get(&field.name) {
                        return fty.clone();
                    }
                    let available: Vec<&str> =
                        info.fields.iter().map(|(n, _)| n.as_str()).collect();
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0213",
                            format!("struct `{}` has no field named `{}`", name, field.name),
                            field.span,
                        )
                        .with_hint(format!("available fields: {}", available.join(", "))),
                    );
                    Type::Error
                } else {
                    Type::Error
                }
            }
            Type::RegionRef { inner, .. } => self.resolve_field_access(*inner, field),
            Type::OwnedString | Type::Str | Type::JsonValue if field.name == "len" => Type::I64,
            Type::Generic { ref name, .. }
                if matches!(name.as_str(), "Slice" | "Table" | "Vec" | "HashMap")
                    && field.name == "len" =>
            {
                Type::I64
            }
            Type::Extern(base) => Type::Extern(format!("{}.{}", base, field.name)),
            Type::Error => Type::Error,
            other => {
                self.diagnostics.push(Diagnostic::error(
                    "E0213",
                    format!("cannot access field `.{}` on type `{}`", field.name, other),
                    field.span,
                ));
                Type::Error
            }
        }
    }

    fn check_call(&mut self, callee: &Expr, args: &[CallArg], call_span: Span) -> Type {
        // Enum payload variant constructor: `Shape.Circle(10.0)` / `Shape.Rect(3.0, 4.0)`
        if let ExprKind::Field { target, field } = &callee.kind {
            if let ExprKind::Ident(ename) = &target.kind {
                if let Some(einfo) = self.typed.enums.get(ename).cloned() {
                    if let Some(&tag) = einfo.variant_map.get(&field.name) {
                        let vinfo = &einfo.variants[tag];
                        if args.len() != vinfo.fields.len() {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!(
                                    "enum variant `{}.{}` expects {} argument(s), found {}",
                                    ename,
                                    field.name,
                                    vinfo.fields.len(),
                                    args.len()
                                ),
                                call_span,
                            ));
                        }
                        for (arg, expected_ty) in args.iter().zip(vinfo.fields.iter()) {
                            let actual_ty = self.check_expr(&arg.expr);
                            if !actual_ty.is_compatible_with(expected_ty) {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!(
                                        "argument to `{}.{}` expects `{}`, found `{}`",
                                        ename, field.name, expected_ty, actual_ty
                                    ),
                                    arg.span,
                                ));
                            }
                        }
                        return Type::Enum { name: einfo.name };
                    } else {
                        let avail: Vec<&str> =
                            einfo.variants.iter().map(|v| v.name.as_str()).collect();
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0213",
                                format!("enum `{}` has no variant `{}`", ename, field.name),
                                field.span,
                            )
                            .with_hint(format!("available variants: {}", avail.join(", "))),
                        );
                        return Type::Error;
                    }
                }
            }
        }

        // Built-in `Ok(val)` and `Err(err)` constructors for native `Result<T, E>`!
        if let ExprKind::Ident(fn_name) = &callee.kind {
            if fn_name == "Ok" || fn_name == "Err" {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`{}` expects 1 argument, found {}", fn_name, args.len()),
                        call_span,
                    ));
                    return Type::Error;
                }
                let val_ty = self.check_expr(&args[0].expr);
                if let Some(Type::Generic { name, args: rargs }) = self.current_fn_ret.clone() {
                    if name == "Result" && rargs.len() == 2 {
                        if fn_name == "Ok" {
                            if !val_ty.is_compatible_with(&rargs[0]) {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!(
                                        "`Ok(...)` expects `{}`, found `{}`",
                                        rargs[0], val_ty
                                    ),
                                    args[0].span,
                                ));
                            }
                            return Type::Generic {
                                name: "Result".to_string(),
                                args: rargs,
                            };
                        } else {
                            if !val_ty.is_compatible_with(&rargs[1]) {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!(
                                        "`Err(...)` expects `{}`, found `{}`",
                                        rargs[1], val_ty
                                    ),
                                    args[0].span,
                                ));
                            }
                            return Type::Generic {
                                name: "Result".to_string(),
                                args: rargs,
                            };
                        }
                    }
                }
                return if fn_name == "Ok" {
                    Type::Generic {
                        name: "Result".to_string(),
                        args: vec![val_ty, Type::Extern("Error".to_string())],
                    }
                } else {
                    Type::Generic {
                        name: "Result".to_string(),
                        args: vec![Type::Void, val_ty],
                    }
                };
            }
        }

        // Built-in `String.new()` / `String.from("...")` & instance methods on `String`, `Vec<T>`, `HashMap<K, V>`, `Table<T>`
        if let ExprKind::Field { target, field } = &callee.kind {
            if let ExprKind::Ident(recv_name) = &target.kind {
                // Built-in `std.fs` functions (`import std.fs`)
                if recv_name == "fs" && self.imported_namespaces.contains("fs") {
                    self.reject_in_no_std("std.fs", call_span);
                    let check_str_arg = |checker: &mut Checker, idx: usize, fname: &str| {
                        let aty = checker.check_expr(&args[idx].expr);
                        if !aty.is_compatible_with(&Type::Str)
                            && !aty.is_compatible_with(&Type::OwnedString)
                        {
                            checker.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!("`fs.{}` expects `str` or `String`, found `{}`", fname, aty),
                                args[idx].span,
                            ));
                        }
                    };
                    return match field.name.as_str() {
                        "read_to_string" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`fs.read_to_string` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, "read_to_string");
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        "write_string" | "append_string" => {
                            if args.len() != 2 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`fs.{}` expects 2 arguments, found {}", field.name, args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, &field.name);
                                check_str_arg(self, 1, &field.name);
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::I64, Type::I64],
                            }
                        }
                        "exists" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`fs.exists` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, "exists");
                            }
                            Type::Bool
                        }
                        "remove" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`fs.remove` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, "remove");
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::I64, Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.fs` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.env` functions (`import std.env`)
                if recv_name == "env" && self.imported_namespaces.contains("env") {
                    self.reject_in_no_std("std.env", call_span);
                    let check_str_arg = |checker: &mut Checker, idx: usize, fname: &str| {
                        let aty = checker.check_expr(&args[idx].expr);
                        if !aty.is_compatible_with(&Type::Str)
                            && !aty.is_compatible_with(&Type::OwnedString)
                        {
                            checker.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!("`env.{}` expects `str` or `String`, found `{}`", fname, aty),
                                args[idx].span,
                            ));
                        }
                    };
                    return match field.name.as_str() {
                        "get" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`env.get` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, "get");
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        "set" => {
                            if args.len() != 2 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`env.set` expects 2 arguments, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str_arg(self, 0, "set");
                                check_str_arg(self, 1, "set");
                            }
                            Type::Void
                        }
                        "args_count" => {
                            if !args.is_empty() {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`env.args_count` expects 0 arguments, found {}", args.len()),
                                    call_span,
                                ));
                            }
                            Type::I64
                        }
                        "arg" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`env.arg` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_error() && !aty.is_integer() {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`env.arg` expects `i64`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        "cwd" => {
                            if !args.is_empty() {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`env.cwd` expects 0 arguments, found {}", args.len()),
                                    call_span,
                                ));
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.env` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.json` constructors (`import std.json`)
                if recv_name == "json" && self.imported_namespaces.contains("json") {
                    self.reject_in_no_std("std.json", call_span);
                    return match field.name.as_str() {
                        "parse" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`json.parse` expects 1 argument, found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`json.parse` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::JsonValue, Type::I64],
                            }
                        }
                        "object" | "array" => {
                            if !args.is_empty() {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`json.{}` expects 0 arguments, found {}", field.name, args.len()),
                                    call_span,
                                ));
                            }
                            Type::JsonValue
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.json` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.tcp` networking constructors (`import std.tcp`)
                if recv_name == "tcp" && self.imported_namespaces.contains("tcp") {
                    self.reject_in_no_std("std.tcp", call_span);
                    return match field.name.as_str() {
                        "bind" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`tcp.bind` expects 1 argument (addr), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`tcp.bind` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("tcp.Listener".to_string()), Type::I64],
                            }
                        }
                        "connect" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`tcp.connect` expects 1 argument (addr), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`tcp.connect` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("tcp.Stream".to_string()), Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.tcp` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.db` persistent WAL store & Redis RESP client (`import std.db`)
                if recv_name == "db" && self.imported_namespaces.contains("db") {
                    self.reject_in_no_std("std.db", call_span);
                    return match field.name.as_str() {
                        "open" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`db.open` expects 1 argument (path), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`db.open` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("db.Store".to_string()), Type::I64],
                            }
                        }
                        "redis_connect" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`db.redis_connect` expects 1 argument (addr), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`db.redis_connect` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("db.Redis".to_string()), Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.db` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.pg` native PostgreSQL v3.0 wire driver (`import std.pg`)
                if recv_name == "pg" && self.imported_namespaces.contains("pg") {
                    self.reject_in_no_std("std.pg", call_span);
                    return match field.name.as_str() {
                        "connect" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`pg.connect` expects 1 argument (conn_str), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                let aty = self.check_expr(&args[0].expr);
                                if !aty.is_compatible_with(&Type::Str)
                                    && !aty.is_compatible_with(&Type::OwnedString)
                                {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`pg.connect` expects `str` or `String`, found `{}`", aty),
                                        args[0].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("pg.Client".to_string()), Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.pg` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `std.tls` native OS TLS 1.2/1.3 & HTTPS client (`import std.tls`)
                if recv_name == "tls" && self.imported_namespaces.contains("tls") {
                    self.reject_in_no_std("std.tls", call_span);
                    let check_str = |checker: &mut Checker, idx: usize, fname: &str| {
                        let aty = checker.check_expr(&args[idx].expr);
                        if !aty.is_compatible_with(&Type::Str)
                            && !aty.is_compatible_with(&Type::OwnedString)
                        {
                            checker.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!("`tls.{}` expects `str` or `String`, found `{}`", fname, aty),
                                args[idx].span,
                            ));
                        }
                    };
                    return match field.name.as_str() {
                        "connect" | "connect_insecure" => {
                            if args.len() != 2 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`tls.{}` expects 2 arguments (host, port), found {}", field.name, args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str(self, 0, &field.name);
                                let pty = self.check_expr(&args[1].expr);
                                if !pty.is_error() && !pty.is_integer() {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0208",
                                        format!("`tls.{}` port expects `i64`, found `{}`", field.name, pty),
                                        args[1].span,
                                    ));
                                }
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::Extern("tls.Stream".to_string()), Type::I64],
                            }
                        }
                        "https_get" | "https_get_insecure" => {
                            if args.len() != 1 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`tls.{}` expects 1 argument (url), found {}", field.name, args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str(self, 0, &field.name);
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        "https_post" => {
                            if args.len() != 3 {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0207",
                                    format!("`tls.https_post` expects 3 arguments (url, body, content_type), found {}", args.len()),
                                    call_span,
                                ));
                            } else {
                                check_str(self, 0, "https_post");
                                check_str(self, 1, "https_post");
                                check_str(self, 2, "https_post");
                            }
                            Type::Generic {
                                name: "Result".to_string(),
                                args: vec![Type::OwnedString, Type::I64],
                            }
                        }
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0213",
                                format!("`std.tls` has no function named `{}`", other),
                                field.span,
                            ));
                            Type::Error
                        }
                    };
                }

                // Built-in `shared.new(value)` Perceus CTRC constructor!
                if recv_name == "shared" && field.name == "new" {
                    self.reject_in_no_std("shared.new", call_span);
                    if args.len() != 1 {
                        self.diagnostics.push(Diagnostic::error(
                            "E0207",
                            format!("`shared.new` expects 1 argument, found {}", args.len()),
                            call_span,
                        ));
                        return Type::Error;
                    }
                    let inner_ty = self.check_expr(&args[0].expr);
                    return Type::Generic {
                        name: "shared".to_string(),
                        args: vec![inner_ty],
                    };
                }

                // Static constructors on `String`
                if recv_name == "String" {
                    self.reject_in_no_std("String", call_span);
                    if field.name == "new" {
                        if !args.is_empty() {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!("`String.new()` expects 0 arguments, found {}", args.len()),
                                call_span,
                            ));
                        }
                        return Type::OwnedString;
                    }
                    if field.name == "from" {
                        if args.len() != 1 {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!("`String.from` expects 1 argument, found {}", args.len()),
                                call_span,
                            ));
                        } else {
                            let aty = self.check_expr(&args[0].expr);
                            if !aty.is_compatible_with(&Type::Str) {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!("`String.from` expects `str`, found `{}`", aty),
                                    args[0].span,
                                ));
                            }
                        }
                        return Type::OwnedString;
                    }
                }

                if let Some(binding) = self.lookup_var(recv_name).cloned() {
                    // Structured Concurrency `ScopeHandle.spawn(|| ...)` -> `Task<R>`!
                    if binding.ty == Type::Extern("ScopeHandle".to_string()) && field.name == "spawn" {
                        self.record_expr_type(target.span, binding.ty.clone());
                        if args.len() != 1 {
                            self.diagnostics.push(Diagnostic::error(
                                "E0207",
                                format!("`scope.spawn` expects 1 closure argument, found {}", args.len()),
                                call_span,
                            ));
                            return Type::Error;
                        }
                        let cty = self.check_expr(&args[0].expr);
                        let ret_ty = match cty {
                            Type::Closure { ret, .. } => *ret,
                            other => {
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!("`scope.spawn` expects a closure `|| ...`, found `{}`", other),
                                    args[0].span,
                                ));
                                Type::Error
                            }
                        };
                        return Type::Generic {
                            name: "Task".to_string(),
                            args: vec![ret_ty],
                        };
                    }

                    // Instance methods on `Task<T>` (`t.join() -> T`)
                    if let Type::Generic { ref name, args: ref targs } = binding.ty {
                        if name == "Task" && targs.len() == 1 {
                            let inner_ty = targs[0].clone();
                            self.record_expr_type(target.span, binding.ty.clone());
                            if field.name == "join" {
                                if !args.is_empty() {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0207",
                                        format!("`Task.join` expects 0 arguments, found {}", args.len()),
                                        call_span,
                                    ));
                                }
                                return inner_ty;
                            }
                        }

                        // Instance methods on Perceus `shared<T>`
                        if name == "shared" && targs.len() == 1 {
                            let inner_ty = targs[0].clone();
                            self.record_expr_type(target.span, binding.ty.clone());
                            match field.name.as_str() {
                                "clone" => {
                                    if !args.is_empty() {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`shared.clone` expects 0 arguments, found {}", args.len()),
                                            call_span,
                                        ));
                                    }
                                    return binding.ty.clone();
                                }
                                "get" => {
                                    if !args.is_empty() {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`shared.get` expects 0 arguments, found {}", args.len()),
                                            call_span,
                                        ));
                                    }
                                    return inner_ty;
                                }
                                "set" => {
                                    if !binding.is_mut {
                                        self.diagnostics.push(
                                            Diagnostic::error(
                                                "E0206",
                                                format!("cannot call `.set()` on immutable shared<{}> `{}`", inner_ty, recv_name),
                                                target.span,
                                            )
                                            .with_hint(format!("declare it as mutable: `let mut {} = ...`", recv_name)),
                                        );
                                    }
                                    if args.len() != 1 {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`shared.set` expects 1 argument, found {}", args.len()),
                                            call_span,
                                        ));
                                    } else {
                                        let vt = self.check_expr(&args[0].expr);
                                        if !vt.is_compatible_with(&inner_ty) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`shared.set` expects `{}`, found `{}`", inner_ty, vt),
                                                args[0].span,
                                            ));
                                        }
                                    }
                                    return Type::Void;
                                }
                                "ref_count" => {
                                    if !args.is_empty() {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`shared.ref_count` expects 0 arguments, found {}", args.len()),
                                            call_span,
                                        ));
                                    }
                                    return Type::I64;
                                }
                                "is_unique" => {
                                    if !args.is_empty() {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`shared.is_unique` expects 0 arguments, found {}", args.len()),
                                            call_span,
                                        ));
                                    }
                                    return Type::Bool;
                                }
                                _ => {}
                            }
                        }
                    }

                    // Instance methods on `json.Value`
                    if binding.ty == Type::JsonValue {
                        self.record_expr_type(target.span, Type::JsonValue);
                        return self.check_json_value_method(
                            Some(recv_name),
                            binding.is_mut,
                            target.span,
                            field,
                            args,
                            call_span,
                        );
                    }

                    // Instance methods on `std.tcp`, `std.db` & `std.pg` RAII handles
                    if let Type::Extern(ref ename) = binding.ty {
                        if matches!(
                            ename.as_str(),
                            "tcp.Listener"
                                | "tcp.Stream"
                                | "db.Store"
                                | "db.Redis"
                                | "pg.Client"
                                | "pg.Rows"
                                | "tls.Stream"
                        ) {
                            self.record_expr_type(target.span, binding.ty.clone());
                            return self.check_net_db_method(
                                ename,
                                Some(recv_name),
                                binding.is_mut,
                                target.span,
                                field,
                                args,
                                call_span,
                            );
                        }
                    }

                    // Instance methods on `String`
                    if binding.ty == Type::OwnedString {
                        self.record_expr_type(target.span, Type::OwnedString);
                        match field.name.as_str() {
                            "push_str" => {
                                if !binding.is_mut {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0206",
                                        format!("cannot call `.push_str()` on immutable String `{}`", recv_name),
                                        target.span,
                                    ));
                                }
                                if args.len() == 1 {
                                    let aty = self.check_expr(&args[0].expr);
                                    if !aty.is_compatible_with(&Type::Str)
                                        && !aty.is_compatible_with(&Type::OwnedString)
                                    {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0208",
                                            format!("`push_str` expects `str` or `String`, found `{}`", aty),
                                            args[0].span,
                                        ));
                                    }
                                }
                                return Type::Void;
                            }
                            "push_i64" => {
                                if !binding.is_mut {
                                    self.diagnostics.push(Diagnostic::error(
                                        "E0206",
                                        format!("cannot call `.push_i64()` on immutable String `{}`", recv_name),
                                        target.span,
                                    ));
                                }
                                if args.len() == 1 {
                                    let aty = self.check_expr(&args[0].expr);
                                    if !aty.is_error() && !aty.is_integer() {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0208",
                                            format!("`push_i64` expects `i64`, found `{}`", aty),
                                            args[0].span,
                                        ));
                                    }
                                }
                                return Type::Void;
                            }
                            "equals" | "contains" => {
                                if args.len() == 1 {
                                    let aty = self.check_expr(&args[0].expr);
                                    if !aty.is_compatible_with(&Type::Str)
                                        && !aty.is_compatible_with(&Type::OwnedString)
                                    {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0208",
                                            format!("`String.{}` expects `str` or `String`, found `{}`", field.name, aty),
                                            args[0].span,
                                        ));
                                    }
                                }
                                return Type::Bool;
                            }
                            "free" => return Type::Void,
                            _ => {}
                        }
                    }

                    // Instance methods on `Vec<T>`
                    if let Type::Generic { ref name, args: ref vargs } = binding.ty {
                        if name == "Vec" && vargs.len() == 1 {
                            let elem_ty = vargs[0].clone();
                            self.record_expr_type(target.span, binding.ty.clone());
                            match field.name.as_str() {
                                "push" => {
                                    if !binding.is_mut {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0206",
                                            format!("cannot call `.push()` on immutable Vec `{}`", recv_name),
                                            target.span,
                                        ));
                                    }
                                    if args.len() == 1 {
                                        let aty = self.check_expr(&args[0].expr);
                                        if !aty.is_compatible_with(&elem_ty) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`Vec.push` expects `{}`, found `{}`", elem_ty, aty),
                                                args[0].span,
                                            ));
                                        }
                                    }
                                    return Type::Void;
                                }
                                "pop" => {
                                    if !binding.is_mut {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0206",
                                            format!("cannot call `.pop()` on immutable Vec `{}`", recv_name),
                                            target.span,
                                        ));
                                    }
                                    return elem_ty;
                                }
                                "free" => return Type::Void,
                                _ => {}
                            }
                        }

                        // Instance methods on `HashMap<K, V>`
                        if name == "HashMap" && vargs.len() == 2 {
                            let key_ty = vargs[0].clone();
                            let val_ty = vargs[1].clone();
                            let key_matches = |kt: &Type| -> bool {
                                kt.is_compatible_with(&key_ty)
                                    || (key_ty == Type::Str && *kt == Type::OwnedString)
                                    || (key_ty == Type::OwnedString && *kt == Type::Str)
                            };
                            self.record_expr_type(target.span, binding.ty.clone());
                            match field.name.as_str() {
                                "set" => {
                                    if !binding.is_mut {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0206",
                                            format!("cannot call `.set()` on immutable HashMap `{}`", recv_name),
                                            target.span,
                                        ));
                                    }
                                    if args.len() == 2 {
                                        let kt = self.check_expr(&args[0].expr);
                                        let vt = self.check_expr(&args[1].expr);
                                        if !key_matches(&kt) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`HashMap.set` key expects `{}`, found `{}`", key_ty, kt),
                                                args[0].span,
                                            ));
                                        }
                                        if !vt.is_compatible_with(&val_ty) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`HashMap.set` value expects `{}`, found `{}`", val_ty, vt),
                                                args[1].span,
                                            ));
                                        }
                                    }
                                    return Type::Void;
                                }
                                "get" => {
                                    if args.len() == 1 {
                                        let kt = self.check_expr(&args[0].expr);
                                        if !key_matches(&kt) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`HashMap.get` key expects `{}`, found `{}`", key_ty, kt),
                                                args[0].span,
                                            ));
                                        }
                                    }
                                    return val_ty;
                                }
                                "has" => {
                                    if args.len() == 1 {
                                        let kt = self.check_expr(&args[0].expr);
                                        if !key_matches(&kt) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!("`HashMap.has` key expects `{}`, found `{}`", key_ty, kt),
                                                args[0].span,
                                            ));
                                        }
                                    }
                                    return Type::Bool;
                                }
                                "free" => return Type::Void,
                                _ => {}
                            }
                        }

                        if name == "Table" && vargs.len() == 1 {
                            let elem_ty = vargs[0].clone();
                            self.record_expr_type(target.span, binding.ty.clone());
                            match field.name.as_str() {
                                "push" => {
                                    if !binding.is_mut {
                                        self.diagnostics.push(
                                            Diagnostic::error(
                                                "E0206",
                                                format!("cannot call `.push()` on immutable table `{}`", recv_name),
                                                target.span,
                                            )
                                            .with_hint(format!("declare it as `let mut {}: Table<...> = ...`", recv_name)),
                                        );
                                    }
                                    if args.len() != 1 {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!("`Table.push` expects 1 item argument, found {}", args.len()),
                                            call_span,
                                        ));
                                    } else {
                                        let item_ty = self.check_expr(&args[0].expr);
                                        if !item_ty.is_compatible_with(&elem_ty) {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0208",
                                                format!(
                                                    "`Table.push` expects `{}`, found `{}`",
                                                    elem_ty, item_ty
                                                ),
                                                args[0].span,
                                            ));
                                        }
                                    }
                                    return Type::Void;
                                }
                                "free" => {
                                    return Type::Void;
                                }
                                _ => {}
                            }
                        }
                    }
                }
            } else if !(field.name == "get" && args.len() > 1)
                && matches!(
                    field.name.as_str(),
                    "equals"
                        | "contains"
                        | "join"
                        | "clone"
                        | "ref_count"
                        | "is_unique"
                        | "get"
                        | "get_str"
                        | "get_i64"
                        | "get_f64"
                        | "get_bool"
                        | "at"
                        | "at_i64"
                        | "at_str"
                        | "as_str"
                        | "as_i64"
                        | "as_f64"
                        | "as_bool"
                        | "has"
                        | "is_null"
                        | "stringify"
                        | "free"
                )
            {
                // Chained / temporary receiver methods
                let recv_ty = self.check_expr(target);
                if let Type::Generic { ref name, args: ref targs } = recv_ty {
                    if name == "Task" && targs.len() == 1 && field.name == "join" {
                        return targs[0].clone();
                    }
                    if name == "shared" && targs.len() == 1 {
                        return match field.name.as_str() {
                            "clone" => recv_ty.clone(),
                            "get" => targs[0].clone(),
                            "ref_count" => Type::I64,
                            "is_unique" => Type::Bool,
                            _ => Type::Error,
                        };
                    }
                }
                if recv_ty == Type::JsonValue {
                    return self.check_json_value_method(
                        None,
                        false,
                        target.span,
                        field,
                        args,
                        call_span,
                    );
                }
                if recv_ty == Type::OwnedString && matches!(field.name.as_str(), "equals" | "contains") {
                    if args.len() == 1 {
                        let aty = self.check_expr(&args[0].expr);
                        if !aty.is_compatible_with(&Type::Str)
                            && !aty.is_compatible_with(&Type::OwnedString)
                        {
                            self.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!(
                                    "`String.{}` expects `str` or `String`, found `{}`",
                                    field.name, aty
                                ),
                                args[0].span,
                            ));
                        }
                    }
                    return Type::Bool;
                }
            }
        }

        // Handle built-ins & direct user-defined function calls by name
        if let ExprKind::Ident(fn_name) = &callee.kind {
            if fn_name == "print" {
                self.reject_in_no_std("print", call_span);
                for a in args {
                    self.check_expr(&a.expr);
                }
                return Type::Void;
            }
            if fn_name == "now_ms" {
                self.reject_in_no_std("now_ms", call_span);
                return Type::F64;
            }
            if fn_name == "live_allocs" {
                self.reject_in_no_std("live_allocs", call_span);
                return Type::I64;
            }
            if fn_name == "black_box" {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`black_box` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                    return Type::Error;
                }
                return self.check_expr(&args[0].expr);
            }
            if fn_name == "thread_id" {
                self.reject_in_no_std("thread_id", call_span);
                if !args.is_empty() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`thread_id` expects 0 arguments, found {}", args.len()),
                        call_span,
                    ));
                }
                return Type::I64;
            }
            if fn_name == "sleep_ms" {
                self.reject_in_no_std("sleep_ms", call_span);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`sleep_ms` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let ms_ty = self.check_expr(&args[0].expr);
                    if !ms_ty.is_error() && !ms_ty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`sleep_ms` expects `i64`, found `{}`", ms_ty),
                            args[0].span,
                        ));
                    }
                }
                return Type::Void;
            }
            // Controlled `unsafe` raw-memory & MMIO hardware intrinsics (`E0310` outside `unsafe`)
            if fn_name == "addr_of" {
                self.require_unsafe("addr_of", call_span);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`addr_of` expects 1 struct variable argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let aty = self.check_expr(&args[0].expr);
                    if !matches!(aty, Type::Struct { .. } | Type::RegionRef { .. } | Type::Error) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`addr_of` expects a `struct` value, found `{}`", aty),
                            args[0].span,
                        ));
                    }
                }
                return Type::U64;
            }
            if fn_name == "slice_ptr" {
                self.require_unsafe("slice_ptr", call_span);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`slice_ptr` expects 1 `Slice<T>` argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let aty = self.check_expr(&args[0].expr);
                    let is_slice = matches!(aty, Type::Generic { ref name, .. } if name == "Slice");
                    if !is_slice && !aty.is_error() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`slice_ptr` expects `Slice<T>`, found `{}`", aty),
                            args[0].span,
                        ));
                    }
                }
                return Type::U64;
            }
            if matches!(
                fn_name.as_str(),
                "ptr_read_u8" | "ptr_read_u16" | "ptr_read_u32" | "ptr_read_u64"
            ) {
                self.require_unsafe(fn_name, call_span);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`{fn_name}` expects 1 address argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let aty = self.check_expr(&args[0].expr);
                    if !aty.is_error() && !aty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`{fn_name}` expects integer address, found `{}`", aty),
                            args[0].span,
                        ));
                    }
                }
                return match fn_name.as_str() {
                    "ptr_read_u16" => Type::U16,
                    "ptr_read_u32" => Type::U32,
                    _ => Type::U64,
                };
            }
            if matches!(
                fn_name.as_str(),
                "ptr_write_u8" | "ptr_write_u16" | "ptr_write_u32" | "ptr_write_u64"
            ) {
                self.require_unsafe(fn_name, call_span);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`{fn_name}` expects 2 arguments (addr, val), found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let aty = self.check_expr(&args[0].expr);
                    let vty = self.check_expr(&args[1].expr);
                    if !aty.is_error() && !aty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`{fn_name}` address expects integer, found `{}`", aty),
                            args[0].span,
                        ));
                    }
                    if !vty.is_error() && !vty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`{fn_name}` value expects integer, found `{}`", vty),
                            args[1].span,
                        ));
                    }
                }
                return Type::Void;
            }
            if fn_name == "assert" {
                if args.is_empty() || args.len() > 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`assert` expects 1 or 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let cond_ty = self.check_expr(&args[0].expr);
                    if !cond_ty.is_compatible_with(&Type::Bool) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`assert` condition must be `bool`, found `{}`", cond_ty),
                            args[0].span,
                        ));
                    }
                    if args.len() == 2 {
                        let msg_ty = self.check_expr(&args[1].expr);
                        if !msg_ty.is_compatible_with(&Type::Str) {
                            self.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!("`assert` message must be `str`, found `{}`", msg_ty),
                                args[1].span,
                            ));
                        }
                    }
                }
                return Type::Void;
            }

            if let Some(sig) = self.typed.functions.get(fn_name).cloned() {
                if args.len() != sig.params.len() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!(
                            "function `{}` expects {} argument(s), found {}",
                            fn_name,
                            sig.params.len(),
                            args.len()
                        ),
                        call_span,
                    ));
                }
                for (arg, param) in args.iter().zip(sig.params.iter()) {
                    let arg_ty = self.check_expr(&arg.expr);
                    if !arg_ty.is_compatible_with(&param.ty) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!(
                                "argument `{}` to `{}` expects `{}`, found `{}`",
                                param.name, fn_name, param.ty, arg_ty
                            ),
                            arg.span,
                        ));
                    }
                    // Check immutability when passing a binding as `mut` (including `mut self` methods!)
                    if param.mode == ParamMode::Mut {
                        if let Some(root_ident) = root_var_name(&arg.expr) {
                            if let Some(binding) = self.lookup_var(root_ident) {
                                if !binding.is_mut {
                                    self.diagnostics.push(
                                        Diagnostic::error(
                                            "E0206",
                                            format!(
                                                "cannot pass immutable variable `{}` as `mut` to `{}`",
                                                root_ident, fn_name
                                            ),
                                            arg.span,
                                        )
                                        .with_hint(format!(
                                            "declare it as mutable: `let mut {} = ...`",
                                            root_ident
                                        )),
                                    );
                                }
                            }
                        }
                    }
                    // VRA Layer 1 Call-site Explicitness Rule: `mut` and `take` must be explicit!
                    if param.mode != arg.mode {
                        let expected_kw = match param.mode {
                            ParamMode::In => "in (default)",
                            ParamMode::Mut => "mut",
                            ParamMode::Take => "take",
                        };
                        let found_kw = match arg.mode {
                            ParamMode::In => "in (default)",
                            ParamMode::Mut => "mut",
                            ParamMode::Take => "take",
                        };
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0209",
                                format!(
                                    "parameter mode mismatch for `{}` in call to `{}`: expected `{}`, found `{}`",
                                    param.name, fn_name, expected_kw, found_kw
                                ),
                                arg.span,
                            )
                            .with_hint(match param.mode {
                                ParamMode::Mut => "DIV requires explicit `mut` at the call site so mutations are never hidden".to_string(),
                                ParamMode::Take => "DIV requires explicit `take` at the call site so ownership transfer is always visible".to_string(),
                                ParamMode::In => "remove `mut`/`take` from this argument (parameter is read-only)".to_string(),
                            }),
                        );
                    }
                }
                return sig.ret;
            }
        }

        // Method call or extern function call
        let callee_ty = self.check_expr(callee);
        for a in args {
            self.check_expr(&a.expr);
        }
        if let Type::Extern(ref name) = callee_ty {
            match name.as_str() {
                "http.Server.new"
                | "http.Server.get"
                | "http.Server.post"
                | "http.Server.put"
                | "http.Server.delete" => {
                    return Type::Extern("http.Server".to_string());
                }
                "http.Server.listen" | "http.Server.serve_n" => {
                    return Type::Void;
                }
                "http.Request.query_i64" => {
                    return Type::I64;
                }
                "http.Request.method" | "http.Request.path" | "http.Request.body" => {
                    return Type::OwnedString;
                }
                "http.Request.query" | "http.Request.header" => {
                    return Type::Generic {
                        name: "Result".to_string(),
                        args: vec![Type::OwnedString, Type::I64],
                    };
                }
                "http.Request.json" => {
                    return Type::Generic {
                        name: "Result".to_string(),
                        args: vec![Type::JsonValue, Type::I64],
                    };
                }
                "http.Response.header"
                | "http.Response.json"
                | "http.Response.send_json"
                | "http.Response.text"
                | "http.Response.json_i64" => {
                    return Type::Void;
                }
                _ => {}
            }
        }
        match callee_ty {
            Type::Closure { ret, .. } => *ret,
            Type::Extern(name) => Type::Extern(format!("{}()", name)),
            Type::Error => Type::Error,
            other => {
                self.diagnostics.push(Diagnostic::error(
                    "E0219",
                    format!("expression of type `{}` is not callable", other),
                    callee.span,
                ));
                Type::Error
            }
        }
    }

    fn check_net_db_method(
        &mut self,
        extern_name: &str,
        recv_name: Option<&str>,
        is_mut: bool,
        target_span: Span,
        field: &Ident,
        args: &[CallArg],
        call_span: Span,
    ) -> Type {
        let m = field.name.as_str();
        let require_mut = |checker: &mut Checker| {
            if !is_mut {
                let who = recv_name.unwrap_or(extern_name);
                checker.diagnostics.push(
                    Diagnostic::error(
                        "E0206",
                        format!("cannot call `.{}()` on immutable {} `{}`", m, extern_name, who),
                        target_span,
                    )
                    .with_hint(format!("declare it as mutable: `let mut {} = ...`", who)),
                );
            }
        };
        let check_arity = |checker: &mut Checker, expected: usize| -> bool {
            if args.len() != expected {
                checker.diagnostics.push(Diagnostic::error(
                    "E0207",
                    format!(
                        "`{}.{}` expects {} argument(s), found {}",
                        extern_name,
                        m,
                        expected,
                        args.len()
                    ),
                    call_span,
                ));
                false
            } else {
                true
            }
        };
        let check_str_arg = |checker: &mut Checker, idx: usize, label: &str| {
            let aty = checker.check_expr(&args[idx].expr);
            if !aty.is_compatible_with(&Type::Str) && !aty.is_compatible_with(&Type::OwnedString) {
                checker.diagnostics.push(Diagnostic::error(
                    "E0208",
                    format!(
                        "`{}.{}` {} expects `str` or `String`, found `{}`",
                        extern_name, m, label, aty
                    ),
                    args[idx].span,
                ));
            }
        };
        let check_i64_arg = |checker: &mut Checker, idx: usize, label: &str| {
            let aty = checker.check_expr(&args[idx].expr);
            if !aty.is_error() && !aty.is_integer() {
                checker.diagnostics.push(Diagnostic::error(
                    "E0208",
                    format!(
                        "`{}.{}` {} expects `i64`, found `{}`",
                        extern_name, m, label, aty
                    ),
                    args[idx].span,
                ));
            }
        };

        match (extern_name, m) {
            // ---------------- tcp.Listener ----------------
            ("tcp.Listener", "local_port") => {
                check_arity(self, 0);
                Type::I64
            }
            ("tcp.Listener", "accept") => {
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::Extern("tcp.Stream".to_string()), Type::I64],
                }
            }
            ("tcp.Listener", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- tcp.Stream ----------------
            ("tcp.Stream", "write") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "data");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("tcp.Stream", "read_line") => {
                require_mut(self);
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("tcp.Stream", "read_bytes") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_i64_arg(self, 0, "max_len");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("tcp.Stream", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- db.Store ----------------
            ("db.Store", "set") => {
                require_mut(self);
                if check_arity(self, 2) {
                    check_str_arg(self, 0, "key");
                    check_str_arg(self, 1, "value");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Store", "set_i64") => {
                require_mut(self);
                if check_arity(self, 2) {
                    check_str_arg(self, 0, "key");
                    check_i64_arg(self, 1, "value");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Store", "get") => {
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("db.Store", "get_i64") => {
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Store", "has") => {
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Bool
            }
            ("db.Store", "delete") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::Bool, Type::I64],
                }
            }
            ("db.Store", "len") => {
                check_arity(self, 0);
                Type::I64
            }
            ("db.Store", "compact") => {
                require_mut(self);
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Store", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- db.Redis ----------------
            ("db.Redis", "ping") => {
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("db.Redis", "set") => {
                require_mut(self);
                if check_arity(self, 2) {
                    check_str_arg(self, 0, "key");
                    check_str_arg(self, 1, "value");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("db.Redis", "get") => {
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("db.Redis", "incr") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Redis", "del") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "key");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("db.Redis", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- pg.Client ----------------
            ("pg.Client", "ping") => {
                require_mut(self);
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("pg.Client", "exec") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "sql");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("pg.Client", "exec_param") => {
                require_mut(self);
                if check_arity(self, 2) {
                    check_str_arg(self, 0, "sql");
                    check_str_arg(self, 1, "param1");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("pg.Client", "query") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "sql");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::Extern("pg.Rows".to_string()), Type::I64],
                }
            }
            ("pg.Client", "query_param") => {
                require_mut(self);
                if check_arity(self, 2) {
                    check_str_arg(self, 0, "sql");
                    check_str_arg(self, 1, "param1");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::Extern("pg.Rows".to_string()), Type::I64],
                }
            }
            ("pg.Client", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- pg.Rows ----------------
            ("pg.Rows", "len") => {
                check_arity(self, 0);
                Type::I64
            }
            ("pg.Rows", "cols") => {
                check_arity(self, 0);
                Type::I64
            }
            ("pg.Rows", "col_name") => {
                if check_arity(self, 1) {
                    check_i64_arg(self, 0, "col");
                }
                Type::OwnedString
            }
            ("pg.Rows", "get_str") => {
                if check_arity(self, 2) {
                    check_i64_arg(self, 0, "row");
                    check_i64_arg(self, 1, "col");
                }
                Type::OwnedString
            }
            ("pg.Rows", "get_i64") => {
                if check_arity(self, 2) {
                    check_i64_arg(self, 0, "row");
                    check_i64_arg(self, 1, "col");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("pg.Rows", "is_null") => {
                if check_arity(self, 2) {
                    check_i64_arg(self, 0, "row");
                    check_i64_arg(self, 1, "col");
                }
                Type::Bool
            }
            ("pg.Rows", "free") => {
                check_arity(self, 0);
                Type::Void
            }

            // ---------------- tls.Stream ----------------
            ("tls.Stream", "write") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_str_arg(self, 0, "data");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            ("tls.Stream", "read_line") => {
                require_mut(self);
                check_arity(self, 0);
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("tls.Stream", "read_bytes") => {
                require_mut(self);
                if check_arity(self, 1) {
                    check_i64_arg(self, 0, "max_len");
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            ("tls.Stream", "close") => {
                check_arity(self, 0);
                Type::Void
            }

            _ => {
                for a in args {
                    self.check_expr(&a.expr);
                }
                self.diagnostics.push(Diagnostic::error(
                    "E0213",
                    format!("`{}` has no method named `{}`", extern_name, m),
                    field.span,
                ));
                Type::Error
            }
        }
    }

    fn check_json_value_method(
        &mut self,
        recv_name: Option<&str>,
        is_mut: bool,
        target_span: Span,
        field: &Ident,
        args: &[CallArg],
        call_span: Span,
    ) -> Type {
        let m = field.name.as_str();
        let require_mut = |checker: &mut Checker| {
            if !is_mut {
                let who = recv_name.unwrap_or("json.Value");
                checker.diagnostics.push(
                    Diagnostic::error(
                        "E0206",
                        format!("cannot call `.{}()` on immutable json.Value `{}`", m, who),
                        target_span,
                    )
                    .with_hint(format!("declare it as mutable: `let mut {} = ...`", who)),
                );
            }
        };
        let check_str_arg = |checker: &mut Checker, idx: usize| {
            let aty = checker.check_expr(&args[idx].expr);
            if !aty.is_compatible_with(&Type::Str) && !aty.is_compatible_with(&Type::OwnedString) {
                checker.diagnostics.push(Diagnostic::error(
                    "E0208",
                    format!("`json.Value.{}` expects `str` or `String`, found `{}`", m, aty),
                    args[idx].span,
                ));
            }
        };

        match m {
            "get" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.get` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::JsonValue, Type::I64],
                }
            }
            "get_str" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.get_str` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::OwnedString, Type::I64],
                }
            }
            "get_i64" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.get_i64` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::I64, Type::I64],
                }
            }
            "get_f64" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.get_f64` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::F64, Type::I64],
                }
            }
            "get_bool" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.get_bool` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![Type::Bool, Type::I64],
                }
            }
            "at" | "at_i64" | "at_str" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.{}` expects 1 argument, found {}", m, args.len()),
                        call_span,
                    ));
                } else {
                    let aty = self.check_expr(&args[0].expr);
                    if !aty.is_error() && !aty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.{}` expects `i64`, found `{}`", m, aty),
                            args[0].span,
                        ));
                    }
                }
                let ok_ty = match m {
                    "at" => Type::JsonValue,
                    "at_i64" => Type::I64,
                    _ => Type::OwnedString,
                };
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![ok_ty, Type::I64],
                }
            }
            "as_str" | "as_i64" | "as_f64" | "as_bool" => {
                if !args.is_empty() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.{}` expects 0 arguments, found {}", m, args.len()),
                        call_span,
                    ));
                }
                let ok_ty = match m {
                    "as_str" => Type::OwnedString,
                    "as_i64" => Type::I64,
                    "as_f64" => Type::F64,
                    _ => Type::Bool,
                };
                Type::Generic {
                    name: "Result".to_string(),
                    args: vec![ok_ty, Type::I64],
                }
            }
            "has" => {
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.has` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Bool
            }
            "is_null" => {
                if !args.is_empty() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.is_null` expects 0 arguments, found {}", args.len()),
                        call_span,
                    ));
                }
                Type::Bool
            }
            "stringify" => {
                if !args.is_empty() {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.stringify` expects 0 arguments, found {}", args.len()),
                        call_span,
                    ));
                }
                Type::OwnedString
            }
            "free" => Type::Void,
            "set_str" => {
                require_mut(self);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set_str` expects 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                    check_str_arg(self, 1);
                }
                Type::Void
            }
            "set_i64" => {
                require_mut(self);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set_i64` expects 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                    let vt = self.check_expr(&args[1].expr);
                    if !vt.is_error() && !vt.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.set_i64` value expects `i64`, found `{}`", vt),
                            args[1].span,
                        ));
                    }
                }
                Type::Void
            }
            "set_f64" => {
                require_mut(self);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set_f64` expects 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                    let vt = self.check_expr(&args[1].expr);
                    if !vt.is_compatible_with(&Type::F64) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.set_f64` value expects `f64`, found `{}`", vt),
                            args[1].span,
                        ));
                    }
                }
                Type::Void
            }
            "set_bool" => {
                require_mut(self);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set_bool` expects 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                    let vt = self.check_expr(&args[1].expr);
                    if !vt.is_compatible_with(&Type::Bool) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.set_bool` value expects `bool`, found `{}`", vt),
                            args[1].span,
                        ));
                    }
                }
                Type::Void
            }
            "set_null" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set_null` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Void
            }
            "set" => {
                require_mut(self);
                if args.len() != 2 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.set` expects 2 arguments, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                    let vt = self.check_expr(&args[1].expr);
                    if !vt.is_compatible_with(&Type::JsonValue) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.set` expects `json.Value`, found `{}`", vt),
                            args[1].span,
                        ));
                    }
                }
                Type::Void
            }
            "push_str" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.push_str` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    check_str_arg(self, 0);
                }
                Type::Void
            }
            "push_i64" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.push_i64` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let vt = self.check_expr(&args[0].expr);
                    if !vt.is_error() && !vt.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.push_i64` expects `i64`, found `{}`", vt),
                            args[0].span,
                        ));
                    }
                }
                Type::Void
            }
            "push_f64" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.push_f64` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let vt = self.check_expr(&args[0].expr);
                    if !vt.is_compatible_with(&Type::F64) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.push_f64` expects `f64`, found `{}`", vt),
                            args[0].span,
                        ));
                    }
                }
                Type::Void
            }
            "push_bool" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.push_bool` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let vt = self.check_expr(&args[0].expr);
                    if !vt.is_compatible_with(&Type::Bool) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.push_bool` expects `bool`, found `{}`", vt),
                            args[0].span,
                        ));
                    }
                }
                Type::Void
            }
            "push" => {
                require_mut(self);
                if args.len() != 1 {
                    self.diagnostics.push(Diagnostic::error(
                        "E0207",
                        format!("`json.Value.push` expects 1 argument, found {}", args.len()),
                        call_span,
                    ));
                } else {
                    let vt = self.check_expr(&args[0].expr);
                    if !vt.is_compatible_with(&Type::JsonValue) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("`json.Value.push` expects `json.Value`, found `{}`", vt),
                            args[0].span,
                        ));
                    }
                }
                Type::Void
            }
            other => {
                self.diagnostics.push(Diagnostic::error(
                    "E0213",
                    format!("`json.Value` has no method named `{}`", other),
                    field.span,
                ));
                Type::Error
            }
        }
    }

    fn check_struct_lit(&mut self, path: &[Ident], fields: &[FieldInit], span: Span) -> Type {
        let name = path
            .iter()
            .map(|p| p.name.as_str())
            .collect::<Vec<_>>()
            .join(".");
        let Some(info) = self.typed.structs.get(&name).cloned() else {
            self.diagnostics.push(Diagnostic::error(
                "E0204",
                format!("unknown struct `{}`", name),
                span,
            ));
            for f in fields {
                self.check_expr(&f.value);
            }
            return Type::Error;
        };

        let mut seen = HashSet::new();
        for finit in fields {
            let val_ty = self.check_expr(&finit.value);
            seen.insert(finit.name.name.clone());
            if let Some(expected_ty) = info.field_map.get(&finit.name.name) {
                if !val_ty.is_compatible_with(expected_ty) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!(
                            "field `{}` on `{}` expects `{}`, found `{}`",
                            finit.name.name, name, expected_ty, val_ty
                        ),
                        finit.value.span,
                    ));
                }
            } else {
                self.diagnostics.push(Diagnostic::error(
                    "E0213",
                    format!("struct `{}` has no field `{}`", name, finit.name.name),
                    finit.name.span,
                ));
            }
        }

        let missing: Vec<&str> = info
            .fields
            .iter()
            .map(|(fname, _)| fname.as_str())
            .filter(|fname| !seen.contains(*fname))
            .collect();
        if !missing.is_empty() {
            self.diagnostics.push(
                Diagnostic::error(
                    "E0214",
                    format!(
                        "missing field(s) in `{}` initializer: {}",
                        name,
                        missing.join(", ")
                    ),
                    span,
                )
                .with_hint("all struct fields must be explicitly initialized in DIV"),
            );
        }

        Type::Struct {
            name: info.name,
            layout: info.layout,
        }
    }

    /// Type-checks `match` AND proves exhaustiveness (`E0225`) so no enum/Result case can ever be missed!
    fn check_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], match_span: Span) -> Type {
        let scrut_ty = self.check_expr(scrutinee);
        let mut covered_variants: HashSet<String> = HashSet::new();
        let mut covered_bools: [bool; 2] = [false, false];
        let mut has_wildcard = false;
        let mut result_ty: Option<Type> = None;

        for arm in arms {
            self.push_scope();
            match &arm.pattern {
                MatchPattern::Wildcard(_) => {
                    has_wildcard = true;
                }
                MatchPattern::Int(_, span) => {
                    if !scrut_ty.is_error() && !scrut_ty.is_integer() {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("integer pattern cannot match scrutinee of type `{}`", scrut_ty),
                            *span,
                        ));
                    }
                }
                MatchPattern::Bool(b, span) => {
                    if !scrut_ty.is_compatible_with(&Type::Bool) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0208",
                            format!("boolean pattern cannot match scrutinee of type `{}`", scrut_ty),
                            *span,
                        ));
                    } else {
                        covered_bools[if *b { 1 } else { 0 }] = true;
                    }
                }
                MatchPattern::Variant {
                    path,
                    bindings,
                    span,
                } => {
                    match &scrut_ty {
                        Type::Enum { name: ename } => {
                            let vname = if path.len() == 2 && path[0].name == *ename {
                                path[1].name.as_str()
                            } else if path.len() == 1 {
                                path[0].name.as_str()
                            } else {
                                let full = path
                                    .iter()
                                    .map(|p| p.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(".");
                                self.diagnostics.push(Diagnostic::error(
                                    "E0208",
                                    format!("pattern `{}` does not match enum `{}`", full, ename),
                                    *span,
                                ));
                                ""
                            };
                            if !vname.is_empty() {
                                if let Some(einfo) = self.typed.enums.get(ename).cloned() {
                                    if let Some(&tag) = einfo.variant_map.get(vname) {
                                        covered_variants.insert(vname.to_string());
                                        let vinfo = &einfo.variants[tag];
                                        if bindings.len() != vinfo.fields.len() {
                                            self.diagnostics.push(Diagnostic::error(
                                                "E0207",
                                                format!(
                                                    "pattern `{}.{}` expects {} binding(s), found {}",
                                                    ename,
                                                    vname,
                                                    vinfo.fields.len(),
                                                    bindings.len()
                                                ),
                                                *span,
                                            ));
                                        }
                                        for (b, fty) in bindings.iter().zip(vinfo.fields.iter()) {
                                            self.define_var(
                                                b.name.clone(),
                                                VarBinding {
                                                    ty: fty.clone(),
                                                    is_mut: false,
                                                    _span: b.span,
                                                },
                                            );
                                        }
                                    } else {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0213",
                                            format!("enum `{}` has no variant `{}`", ename, vname),
                                            *span,
                                        ));
                                    }
                                }
                            }
                        }
                        Type::Generic { name, args } if name == "Result" && args.len() == 2 => {
                            let vname = path.last().map(|p| p.name.as_str()).unwrap_or("");
                            match vname {
                                "Ok" | "Err" => {
                                    covered_variants.insert(vname.to_string());
                                    let expected_ty = if vname == "Ok" {
                                        args[0].clone()
                                    } else {
                                        args[1].clone()
                                    };
                                    if bindings.len() != 1 {
                                        self.diagnostics.push(Diagnostic::error(
                                            "E0207",
                                            format!(
                                                "pattern `{}` expects 1 binding, found {}",
                                                vname,
                                                bindings.len()
                                            ),
                                            *span,
                                        ));
                                    } else {
                                        self.define_var(
                                            bindings[0].name.clone(),
                                            VarBinding {
                                                ty: expected_ty,
                                                is_mut: false,
                                                _span: bindings[0].span,
                                            },
                                        );
                                    }
                                }
                                _ => {
                                    self.diagnostics.push(
                                        Diagnostic::error(
                                            "E0208",
                                            format!(
                                                "invalid pattern `{}` for `Result<T, E>`",
                                                vname
                                            ),
                                            *span,
                                        )
                                        .with_hint("expected `Ok(val)` or `Err(err)`"),
                                    );
                                }
                            }
                        }
                        Type::Error => {}
                        other => {
                            self.diagnostics.push(Diagnostic::error(
                                "E0208",
                                format!("variant pattern cannot match type `{}`", other),
                                *span,
                            ));
                        }
                    }
                }
            }

            let arm_ty = self.check_expr(&arm.body);
            self.pop_scope();

            if let Some(ref prev_ty) = result_ty {
                if arm_ty == Type::Never {
                    // Diverging arm (`return`/`break`/`continue`) coerces cleanly to any type!
                } else if *prev_ty == Type::Never {
                    result_ty = Some(arm_ty);
                } else if !arm_ty.is_compatible_with(prev_ty) {
                    self.diagnostics.push(Diagnostic::error(
                        "E0208",
                        format!(
                            "`match` arm returns `{}`, but previous arm returned `{}`",
                            arm_ty, prev_ty
                        ),
                        arm.body.span,
                    ));
                }
            } else {
                result_ty = Some(arm_ty);
            }
        }

        // === EXHAUSTIVENESS PROOF (`E0225`) ===
        if !has_wildcard && !scrut_ty.is_error() {
            match &scrut_ty {
                Type::Enum { name: ename } => {
                    if let Some(einfo) = self.typed.enums.get(ename) {
                        let missing: Vec<&str> = einfo
                            .variants
                            .iter()
                            .map(|v| v.name.as_str())
                            .filter(|v| !covered_variants.contains(*v))
                            .collect();
                        if !missing.is_empty() {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0225",
                                    format!(
                                        "non-exhaustive `match` on enum `{}`: missing variant(s) {}",
                                        ename,
                                        missing.join(", ")
                                    ),
                                    match_span,
                                )
                                .with_hint(format!(
                                    "add arm(s) for {} or add a wildcard `_ => ...` arm",
                                    missing.join(", ")
                                )),
                            );
                        }
                    }
                }
                Type::Generic { name, .. } if name == "Result" => {
                    let mut missing = Vec::new();
                    if !covered_variants.contains("Ok") {
                        missing.push("Ok(...)");
                    }
                    if !covered_variants.contains("Err") {
                        missing.push("Err(...)");
                    }
                    if !missing.is_empty() {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0225",
                                format!(
                                    "non-exhaustive `match` on `Result`: missing {}",
                                    missing.join(", ")
                                ),
                                match_span,
                            )
                            .with_hint("handle both `Ok(v)` and `Err(e)` or add `_ => ...`"),
                        );
                    }
                }
                Type::Bool => {
                    if !(covered_bools[0] && covered_bools[1]) {
                        self.diagnostics.push(Diagnostic::error(
                            "E0225",
                            "non-exhaustive `match` on `bool`: must cover both `true` and `false`",
                            match_span,
                        ));
                    }
                }
                Type::I64 | Type::U64 | Type::I32 | Type::U32 | Type::U16 | Type::U8 => {
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0225",
                            format!("non-exhaustive `match` on `{}`: missing wildcard `_` arm", scrut_ty),
                            match_span,
                        )
                        .with_hint("integer matches must include a catch-all `_ => ...` arm"),
                    );
                }
                _ => {}
            }
        }

        result_ty.unwrap_or(Type::Void)
    }
}

fn is_table_new_call(callee: &Expr) -> bool {
    matches!(
        &callee.kind,
        ExprKind::Field { target, field }
            if matches!(&target.kind, ExprKind::Ident(n) if n == "Table") && field.name == "new"
    )
}

fn is_collection_new_call(callee: &Expr, kind_name: &str) -> bool {
    matches!(
        &callee.kind,
        ExprKind::Field { target, field }
            if matches!(&target.kind, ExprKind::Ident(n) if n == kind_name) && field.name == "new"
    )
}

fn root_var_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(name.as_str()),
        ExprKind::Field { target, .. } | ExprKind::Index { target, .. } => root_var_name(target),
        _ => None,
    }
}

fn block_definitely_returns(block: &Block) -> bool {
    for stmt in &block.stmts {
        if matches!(stmt.kind, StmtKind::Return(_)) {
            return true;
        }
        if let StmtKind::Expr(e) = &stmt.kind {
            if expr_definitely_returns(e) {
                return true;
            }
        }
    }
    if let Some(tail) = &block.tail_expr {
        if expr_definitely_returns(tail) {
            return true;
        }
    }
    false
}

fn expr_definitely_returns(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Block(b)
        | ExprKind::Region { body: b, .. }
        | ExprKind::Scope { body: b, .. }
        | ExprKind::Unsafe(b) => {
            block_definitely_returns(b)
        }
        ExprKind::If {
            then_block,
            else_branch: Some(el),
            ..
        } => block_definitely_returns(then_block) && expr_definitely_returns(el),
        ExprKind::Match { arms, .. } => {
            !arms.is_empty() && arms.iter().all(|a| expr_definitely_returns(&a.body))
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_lexer::lex;
    use divc_parser::parse;

    fn run_check(src: &str) -> CheckOutput {
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        check(&parsed.program)
    }

    #[test]
    fn valid_fib_and_soa_pass_typecheck() {
        let src = r#"
            soa struct FastAccount {
                id: u64,
                balance: f64,
                active: bool,
            }

            @export(python)
            pub fn total(accounts: Table<FastAccount>, fee: f64) -> f64 {
                let mut sum = 0.0
                for acc in accounts {
                    if acc.active {
                        sum += acc.balance * (1.0 - fee)
                    }
                }
                return sum
            }
        "#;
        let out = run_check(src);
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    }

    #[test]
    fn catches_type_mismatch_and_immutability() {
        let src = r#"
            fn bad() -> i64 {
                let x = 10
                x = 20
                return x + "hello"
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0206"), "expected immutability error: {:?}", codes);
        assert!(codes.contains(&"E0212"), "expected arithmetic type error: {:?}", codes);
    }

    #[test]
    fn enforces_explicit_mut_and_take_at_call_site() {
        let src = r#"
            struct Counter { val: i64 }
            fn bump(mut c: Counter) {
                c.val += 1
            }
            fn main() {
                let mut c = Counter { val: 0 }
                bump(c)
            }
        "#;
        let out = run_check(src);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0209");
    }

    #[test]
    fn catches_inactive_region_allocation() {
        let src = r#"
            struct Node { val: i64 }
            fn main() {
                let n = @ghost Node { val: 1 }
            }
        "#;
        let out = run_check(src);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0215");
    }

    #[test]
    fn catches_non_exhaustive_match_on_enum_and_result() {
        let src = r#"
            enum Shape {
                Point,
                Circle(f64),
                Rect(f64, f64),
            }

            fn bad_area(s: Shape) -> f64 {
                match s {
                    Shape.Point => 0.0,
                    Shape.Circle(r) => 3.14 * r * r,
                }
            }

            fn bad_res(r: Result<i64, i64>) -> i64 {
                match r {
                    Ok(v) => v,
                }
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert_eq!(codes, vec!["E0225", "E0225"]);
    }

    #[test]
    fn catches_missing_interface_method_and_bound_violation() {
        let src = r#"
            interface Measurable {
                fn score(self) -> f64
                fn tag(self) -> i64
            }

            struct BadShape { r: f64 }
            struct Plain { v: i64 }

            impl Measurable for BadShape {
                // Wrong return type (i64 instead of f64) AND missing `tag`!
                fn score(self) -> i64 { return 1 }
            }

            fn highest<T: Measurable>(a: T, b: T) -> f64 {
                let sa = a.score()
                let sb = b.score()
                if sa > sb { return sa }
                return sb
            }

            fn main() {
                let p1 = Plain { v: 1 }
                let p2 = Plain { v: 2 }
                let _ = highest(p1, p2)
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0240"), "expected E0240 missing method, got {:?}", codes);
        assert!(codes.contains(&"E0241"), "expected E0241 signature mismatch, got {:?}", codes);
        assert!(codes.contains(&"E0242"), "expected E0242 interface bound error, got {:?}", codes);
    }

    #[test]
    fn enforces_json_immutability_and_strict_type_safety() {
        let src = r#"
            import std.json

            fn takes_json(v: json.Value) -> i64 { return v.len }

            fn bad() {
                let obj = json.object()
                obj.set_str("a", "b")
                let _ = takes_json(123)
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0206"), "expected E0206 immutability error, got {:?}", codes);
        assert!(codes.contains(&"E0208"), "expected E0208 strict json.Value type mismatch, got {:?}", codes);
    }

    #[test]
    fn enforces_tcp_and_db_typing_and_immutability() {
        let src = r#"
            import std.tcp
            import std.db

            fn takes_store(s: db.Store) -> i64 { return s.len() }

            fn bad() -> Result<i64, i64> {
                let store = db.open("test.db")?
                let _ = store.set("k", "v")?
                let _ = takes_store(123)
                let conn = tcp.connect("127.0.0.1:9999")?
                let _ = conn.write("hi")?
                return Ok(0)
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(
            codes.iter().filter(|&&c| c == "E0206").count() == 2,
            "expected 2 E0206 immutability errors (store.set + conn.write), got {:?}",
            codes
        );
        assert!(
            codes.contains(&"E0208"),
            "expected E0208 strict db.Store type mismatch, got {:?}",
            codes
        );
    }

    #[test]
    fn enforces_unsafe_blocks_and_no_std_restrictions() {
        let bad_unsafe = r#"
            fn illegal_mmio() -> u64 {
                return ptr_read_u64(0xB8000)
            }
        "#;
        let out1 = run_check(bad_unsafe);
        let codes1: Vec<&str> = out1.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes1.contains(&"E0310"), "expected E0310 outside unsafe, got {:?}", codes1);

        let bad_nostd = r#"
            @no_std
            pub fn kernel_fn() {
                let s = String.from("heap forbidden")
                print(s)
            }
        "#;
        let out2 = run_check(bad_nostd);
        let codes2: Vec<&str> = out2.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(
            codes2.iter().filter(|&&c| c == "E0311").count() >= 2,
            "expected E0311 for String and print in @no_std, got {:?}",
            codes2
        );
    }

    #[test]
    fn enforces_pg_typing_immutability_and_no_std() {
        let src = r#"
            import std.pg

            fn takes_rows(r: pg.Rows) -> i64 { return r.len() }

            fn bad() -> Result<i64, i64> {
                let conn = pg.connect("postgres://user:pass@127.0.0.1:5432/app")?
                let _ = conn.exec("SELECT 1")?
                let _ = takes_rows(42)
                return Ok(0)
            }
        "#;
        let out = run_check(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0206"), "expected E0206 on immutable pg.Client.exec, got {:?}", codes);
        assert!(codes.contains(&"E0208"), "expected E0208 on takes_rows(42), got {:?}", codes);

        let lexed = lex(src);
        let parsed = parse(src, &lexed.tokens);
        let nostd = check_with_options(&parsed.program, CheckOptions { no_std: true });
        assert!(
            nostd.diagnostics.iter().any(|d| d.code == "E0311"),
            "expected E0311 for std.pg in no_std mode"
        );
    }

    #[test]
    fn enforces_fixed_width_ints_and_inline_asm_unsafe_guard() {
        let valid_nostd = r#"
            @no_std
            abi struct PciHeader {
                vendor: u16,
                device: u16,
                class_rev: u32,
                flags: u8,
                signed_offset: i32,
            }

            @no_std
            pub fn kernel_barrier(mut hdr: PciHeader) -> u32 {
                let b: u8 = hdr.flags + 1
                let v: u16 = hdr.vendor
                let wide: u64 = v
                unsafe {
                    asm!("mfence")
                    let p = addr_of(hdr)
                    let _ = ptr_read_u16(p)
                    let _ = ptr_read_u32(p + 4)
                    ptr_write_u16(p, 0x8086)
                    ptr_write_u32(p + 4, 0xCAFEBABE)
                }
                let _ = wide + b
                return hdr.class_rev
            }
        "#;
        let lexed = lex(valid_nostd);
        let parsed = parse(valid_nostd, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "parse errors: {:?}", parsed.diagnostics);
        let ok = check_with_options(&parsed.program, CheckOptions { no_std: true });
        assert!(
            ok.diagnostics.is_empty(),
            "expected zero errors in valid @no_std fixed-width + asm! code, got {:?}",
            ok.diagnostics
        );

        let bad_asm_and_narrow = r#"
            fn illegal() {
                asm!("cli")
                let x: u32 = 1000
                let y: u8 = x
                let _ = y
            }
        "#;
        let bad = run_check(bad_asm_and_narrow);
        let codes: Vec<&str> = bad.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0310"), "expected E0310 for asm! outside unsafe, got {:?}", codes);
        assert!(codes.contains(&"E0208"), "expected E0208 for narrowing u32 -> u8, got {:?}", codes);
    }
}
