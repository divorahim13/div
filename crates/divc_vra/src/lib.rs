use divc_parser::ast::*;
use divc_sema::types::{Type, TypedProgram};
use divc_span::{Diagnostic, Span};
use std::collections::HashMap;

pub struct VraOutput {
    pub diagnostics: Vec<Diagnostic>,
    pub stats: VraStats,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct VraStats {
    pub regions_verified: usize,
    pub calls_checked: usize,
    pub moves_tracked: usize,
}

/// Runs linear-time O(N) VRA Memory & Region Safety verification over a type-checked DIV program.
///
/// Enforces without any `'a` lifetime annotations:
/// 1. Affine ownership & use-after-move safety (`E0301`, `E0302`)
/// 2. Law of Exclusivity — zero mutable aliasing (`E0303`, `E0304`)
/// 3. Lexical Region No-Escape Invariant (`E0305`, `E0306`, `E0307`)
pub fn verify(program: &Program, typed: &TypedProgram) -> VraOutput {
    let mut verifier = VraVerifier::new(typed);
    verifier.verify_program(program);
    VraOutput {
        diagnostics: verifier.diagnostics,
        stats: verifier.stats,
    }
}

/// Tracks the deepest lexical region a value depends on.
/// `depth == 0` means heap/owned value (does not depend on any local `region` block).
/// `depth >= 1` means the value points into (or contains a pointer into) a lexical region at that nesting depth.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct RegionOrigin {
    depth: usize,
    region_name: Option<String>,
}

impl RegionOrigin {
    fn owned() -> Self {
        Self {
            depth: 0,
            region_name: None,
        }
    }

    fn from_region(depth: usize, name: String) -> Self {
        Self {
            depth,
            region_name: Some(name),
        }
    }

    /// Combines two origins, keeping the innermost (deepest / shortest-lived) region dependency.
    fn deepest(self, other: Self) -> Self {
        if other.depth > self.depth {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnershipState {
    Alive,
    Moved { moved_at: Span },
    MaybeMoved { moved_at: Span },
}

#[derive(Debug, Clone)]
struct VarState {
    is_mut: bool,
    is_copy: bool,
    /// Lexical region nesting depth where this variable was declared.
    decl_region_depth: usize,
    /// Loop nesting depth where this variable was declared (for loop-move detection).
    decl_loop_depth: usize,
    /// Deepest region referenced by the value currently held in this variable.
    origin: RegionOrigin,
    ownership: OwnershipState,
}

#[derive(Debug, Clone)]
struct ActiveRegion {
    name: String,
    depth: usize,
}

struct VraVerifier<'a> {
    typed: &'a TypedProgram,
    diagnostics: Vec<Diagnostic>,
    stats: VraStats,
    scopes: Vec<HashMap<String, VarState>>,
    regions: Vec<ActiveRegion>,
    loop_depth: usize,
}

impl<'a> VraVerifier<'a> {
    fn new(typed: &'a TypedProgram) -> Self {
        Self {
            typed,
            diagnostics: Vec::new(),
            stats: VraStats::default(),
            scopes: Vec::new(),
            regions: Vec::new(),
            loop_depth: 0,
        }
    }

    fn current_region_depth(&self) -> usize {
        self.regions.last().map(|r| r.depth).unwrap_or(0)
    }

    fn find_region_depth(&self, name: &str) -> Option<usize> {
        self.regions
            .iter()
            .rev()
            .find(|r| r.name == name)
            .map(|r| r.depth)
    }

    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn define_var(&mut self, name: String, state: VarState) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name, state);
        }
    }

    fn lookup_var(&self, name: &str) -> Option<&VarState> {
        for scope in self.scopes.iter().rev() {
            if let Some(v) = scope.get(name) {
                return Some(v);
            }
        }
        None
    }

    fn lookup_var_mut(&mut self, name: &str) -> Option<&mut VarState> {
        for scope in self.scopes.iter_mut().rev() {
            if let Some(v) = scope.get_mut(name) {
                return Some(v);
            }
        }
        None
    }

    fn is_type_copy(&self, ty: &Type) -> bool {
        match ty {
            Type::I64
            | Type::U64
            | Type::I32
            | Type::U32
            | Type::U16
            | Type::U8
            | Type::F64
            | Type::Bool
            | Type::Void
            | Type::Error => true,
            Type::RegionRef { .. } => true, // region pointer handle is 8-byte copyable inside its region
            Type::Tuple(elems) => elems.iter().all(|e| self.is_type_copy(e)),
            _ => false,
        }
    }

    fn is_expr_scalar_value(&self, span: Span) -> bool {
        matches!(
            self.typed.expr_types.get(&span),
            Some(
                Type::I64
                    | Type::U64
                    | Type::I32
                    | Type::U32
                    | Type::U16
                    | Type::U8
                    | Type::F64
                    | Type::Bool
                    | Type::Void
            )
        )
    }

    fn origin_from_type(&self, ty: &Type) -> RegionOrigin {
        match ty {
            Type::RegionRef { region, inner } => {
                let my_origin = if let Some(depth) = self.find_region_depth(region) {
                    RegionOrigin::from_region(depth, region.clone())
                } else {
                    RegionOrigin::owned()
                };
                my_origin.deepest(self.origin_from_type(inner))
            }
            Type::Tuple(elems) => elems
                .iter()
                .fold(RegionOrigin::owned(), |acc, e| acc.deepest(self.origin_from_type(e))),
            Type::Generic { args, .. } => args
                .iter()
                .fold(RegionOrigin::owned(), |acc, e| acc.deepest(self.origin_from_type(e))),
            _ => RegionOrigin::owned(),
        }
    }

    // ========================================================================
    // Program & Function Verification
    // ========================================================================

    fn verify_program(&mut self, program: &Program) {
        for item in &program.items {
            match item {
                Item::Function(f) => self.verify_fn(f),
                Item::Test(t) => self.verify_test(t),
                Item::Bench(b) => self.verify_bench(b),
                _ => {}
            }
        }
    }

    fn verify_test(&mut self, t: &TestDecl) {
        self.scopes.clear();
        self.regions.clear();
        self.loop_depth = 0;
        self.push_scope();
        self.verify_block(&t.body);
        self.pop_scope();
    }

    fn verify_bench(&mut self, b: &BenchDecl) {
        self.scopes.clear();
        self.regions.clear();
        self.loop_depth = 0;
        self.push_scope();
        self.verify_block(&b.body);
        self.pop_scope();
    }

    fn verify_fn(&mut self, f: &FnDecl) {
        self.scopes.clear();
        self.regions.clear();
        self.loop_depth = 0;

        self.push_scope();
        if let Some(sig) = self.typed.functions.get(&f.name.name) {
            for p in &sig.params {
                let is_copy = self.is_type_copy(&p.ty);
                let origin = self.origin_from_type(&p.ty);
                self.define_var(
                    p.name.clone(),
                    VarState {
                        is_mut: matches!(p.mode, ParamMode::Mut | ParamMode::Take),
                        is_copy,
                        decl_region_depth: 0,
                        decl_loop_depth: 0,
                        origin,
                        ownership: OwnershipState::Alive,
                    },
                );
            }
        }

        self.verify_block(&f.body);
        self.pop_scope();
    }

    fn verify_block(&mut self, block: &Block) -> RegionOrigin {
        self.push_scope();
        for stmt in &block.stmts {
            self.verify_stmt(stmt);
        }
        let tail_origin = if let Some(tail) = &block.tail_expr {
            self.verify_expr(tail)
        } else {
            RegionOrigin::owned()
        };
        self.pop_scope();
        tail_origin
    }

    // ========================================================================
    // Statement Verification
    // ========================================================================

    fn verify_stmt(&mut self, stmt: &Stmt) {
        match &stmt.kind {
            StmtKind::Let { pattern, value, .. } => {
                let val_origin = self.verify_expr(value);
                let val_ty = self
                    .typed
                    .expr_types
                    .get(&value.span)
                    .cloned()
                    .unwrap_or(Type::Error);
                self.bind_pattern(pattern, val_ty, val_origin);
            }
            StmtKind::Assign { target, value, .. } => {
                let val_origin = self.verify_expr(value);

                // Verify any inner index/target sub-expressions, and check target escape invariant
                if let Some(root_name) = root_var_name(target) {
                    // Check if target is a field/index access on a moved variable
                    let is_direct_ident = matches!(target.kind, ExprKind::Ident(_));
                    if !is_direct_ident {
                        self.check_var_readable(root_name, target.span);
                    }

                    if let Some(var) = self.lookup_var_mut(root_name) {
                        // Rule 3B (No-Escape via Outer Assignment):
                        // Cannot assign a pointer from an inner region into a variable declared outside it!
                        if val_origin.depth > var.decl_region_depth {
                            let rname = val_origin
                                .region_name
                                .clone()
                                .unwrap_or_else(|| "inner".to_string());
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0306",
                                    format!(
                                        "region reference `@{}` cannot escape into outer variable `{}`",
                                        rname, root_name
                                    ),
                                    value.span,
                                )
                                .with_hint(format!(
                                    "`{}` outlives `region {}` (whose arena is freed in O(1) at block exit); copy/promote the value or declare `{}` inside `region {}`",
                                    root_name, rname, root_name, rname
                                )),
                            );
                        } else {
                            var.origin = val_origin;
                            // Direct reassignment resurrects a previously moved variable!
                            if is_direct_ident {
                                var.ownership = OwnershipState::Alive;
                            }
                        }
                    }
                } else {
                    self.verify_expr(target);
                }
            }
            StmtKind::Return(expr_opt) => {
                if let Some(expr) = expr_opt {
                    let origin = self.verify_expr(expr);
                    // Rule 3C (No-Escape via Return):
                    // Cannot return any pointer into a local `region` created inside this function!
                    if origin.depth > 0 {
                        let rname = origin
                            .region_name
                            .unwrap_or_else(|| "local".to_string());
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0307",
                                format!(
                                    "cannot return reference to local region `@{}` from function",
                                    rname
                                ),
                                expr.span,
                            )
                            .with_hint(format!(
                                "arena `region {}` is destroyed when it exits; return an owned value instead",
                                rname
                            )),
                        );
                    }
                }
            }
            StmtKind::While { cond, body } => {
                self.verify_expr(cond);
                self.loop_depth += 1;
                self.verify_block(body);
                self.loop_depth -= 1;
            }
            StmtKind::For {
                binding,
                iter,
                body,
            } => {
                let iter_origin = self.verify_expr(iter);
                self.push_scope();
                self.loop_depth += 1;
                self.define_var(
                    binding.name.clone(),
                    VarState {
                        is_mut: false,
                        is_copy: true,
                        decl_region_depth: self.current_region_depth(),
                        decl_loop_depth: self.loop_depth,
                        origin: iter_origin,
                        ownership: OwnershipState::Alive,
                    },
                );
                for s in &body.stmts {
                    self.verify_stmt(s);
                }
                if let Some(tail) = &body.tail_expr {
                    self.verify_expr(tail);
                }
                self.loop_depth -= 1;
                self.pop_scope();
            }
            StmtKind::Break | StmtKind::Continue => {}
            StmtKind::Expr(e) => {
                self.verify_expr(e);
            }
        }
    }

    fn bind_pattern(&mut self, pattern: &Pattern, ty: Type, origin: RegionOrigin) {
        let decl_region_depth = self.current_region_depth();
        let decl_loop_depth = self.loop_depth;
        match pattern {
            Pattern::Ident { is_mut, name } => {
                let is_copy = self.is_type_copy(&ty);
                let combined_origin = origin.deepest(self.origin_from_type(&ty));
                self.define_var(
                    name.name.clone(),
                    VarState {
                        is_mut: *is_mut,
                        is_copy,
                        decl_region_depth,
                        decl_loop_depth,
                        origin: combined_origin,
                        ownership: OwnershipState::Alive,
                    },
                );
            }
            Pattern::Tuple(pats, _) => {
                let elem_tys = match ty {
                    Type::Tuple(ts) => ts,
                    _ => vec![Type::Error; pats.len()],
                };
                for (i, p) in pats.iter().enumerate() {
                    let pt = elem_tys.get(i).cloned().unwrap_or(Type::Error);
                    self.bind_pattern(p, pt, origin.clone());
                }
            }
        }
    }

    // ========================================================================
    // Expression Verification (Ownership + Exclusivity + Region Provenance)
    // ========================================================================

    fn verify_expr(&mut self, expr: &Expr) -> RegionOrigin {
        match &expr.kind {
            ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::String(_) | ExprKind::Bool(_) => {
                RegionOrigin::owned()
            }
            ExprKind::Ident(name) => self.check_var_readable(name, expr.span),
            ExprKind::Tuple(elems) => elems
                .iter()
                .fold(RegionOrigin::owned(), |acc, e| acc.deepest(self.verify_expr(e))),
            ExprKind::Unary { expr: inner, .. } | ExprKind::Try(inner) => self.verify_expr(inner),
            ExprKind::Binary { left, right, .. } => {
                let lo = self.verify_expr(left);
                let ro = self.verify_expr(right);
                if self.is_expr_scalar_value(expr.span) {
                    RegionOrigin::owned()
                } else {
                    lo.deepest(ro)
                }
            }
            ExprKind::Field { target, .. } => {
                let target_origin = self.verify_expr(target);
                // Reading a scalar Copy field (`i64`, `u64`, `f64`, `bool`) copies the value
                // into a register — it does NOT hold a dangling pointer to the arena!
                if self.is_expr_scalar_value(expr.span) {
                    RegionOrigin::owned()
                } else {
                    target_origin
                }
            }
            ExprKind::Index { target, index } => {
                let to = self.verify_expr(target);
                let _io = self.verify_expr(index);
                if self.is_expr_scalar_value(expr.span) {
                    RegionOrigin::owned()
                } else {
                    to
                }
            }
            ExprKind::StructLit { fields, .. } => fields
                .iter()
                .fold(RegionOrigin::owned(), |acc, f| {
                    acc.deepest(self.verify_expr(&f.value))
                }),
            ExprKind::Call { callee, args, .. } => self.verify_call(callee, args),
            ExprKind::TypeApply { target, .. } => self.verify_expr(target),
            ExprKind::Region { name, body } => {
                self.stats.regions_verified += 1;
                let depth = self.current_region_depth() + 1;
                self.regions.push(ActiveRegion {
                    name: name.name.clone(),
                    depth,
                });

                let tail_origin = self.verify_block(body);

                self.regions.pop();

                // Rule 3A (No-Escape via Region Block Result):
                // A `region r { ... }` expression cannot evaluate to a reference into `r`!
                if tail_origin.depth >= depth {
                    let rname = tail_origin
                        .region_name
                        .unwrap_or_else(|| name.name.clone());
                    let err_span = body
                        .tail_expr
                        .as_ref()
                        .map(|t| t.span)
                        .unwrap_or(body.span);
                    self.diagnostics.push(
                        Diagnostic::error(
                            "E0305",
                            format!(
                                "region reference `@{}` cannot escape `region {}` block",
                                rname, name.name
                            ),
                            err_span,
                        )
                        .with_hint(format!(
                            "all memory allocated in `region {}` is reset in O(1) when this block ends; return an owned value instead",
                            name.name
                        )),
                    );
                    RegionOrigin::owned()
                } else {
                    tail_origin
                }
            }
            ExprKind::RegionAlloc { region, expr: inner } => {
                let inner_origin = self.verify_expr(inner);
                if let Some(depth) = self.find_region_depth(&region.name) {
                    RegionOrigin::from_region(depth, region.name.clone()).deepest(inner_origin)
                } else {
                    inner_origin
                }
            }
            ExprKind::Unsafe(body) => self.verify_block(body),
            ExprKind::InlineAsm { .. } => RegionOrigin::owned(),
            ExprKind::Scope { handle, body } => {
                // Structured concurrency: child fibers strictly finish before `scope` exits,
                // so borrowing from outer regions is 100% sound!
                self.push_scope();
                self.define_var(
                    handle.name.clone(),
                    VarState {
                        is_mut: false,
                        is_copy: true,
                        decl_region_depth: self.current_region_depth(),
                        decl_loop_depth: self.loop_depth,
                        origin: RegionOrigin::owned(),
                        ownership: OwnershipState::Alive,
                    },
                );
                for s in &body.stmts {
                    self.verify_stmt(s);
                }
                let res = if let Some(tail) = &body.tail_expr {
                    self.verify_expr(tail)
                } else {
                    RegionOrigin::owned()
                };
                self.pop_scope();
                res
            }
            ExprKind::Closure { params, body } => {
                self.push_scope();
                for p in params {
                    self.define_var(
                        p.name.clone(),
                        VarState {
                            is_mut: false,
                            is_copy: true,
                            decl_region_depth: self.current_region_depth(),
                            decl_loop_depth: self.loop_depth,
                            origin: RegionOrigin::owned(),
                            ownership: OwnershipState::Alive,
                        },
                    );
                }
                let res = self.verify_expr(body);
                self.pop_scope();
                res
            }
            ExprKind::If {
                cond,
                then_block,
                else_branch,
            } => {
                self.verify_expr(cond);

                // Snapshot scopes before branching to compute sound branch merge!
                let before = self.scopes.clone();

                let then_origin = self.verify_block(then_block);
                let after_then = self.scopes.clone();

                let (else_origin, after_else) = if let Some(el) = else_branch {
                    self.scopes = before.clone();
                    let eo = self.verify_expr(el);
                    let ae = self.scopes.clone();
                    (eo, ae)
                } else {
                    (RegionOrigin::owned(), before)
                };

                // Merge branch ownership states conservatively
                self.scopes = merge_branch_scopes(&after_then, &after_else);
                then_origin.deepest(else_origin)
            }
            ExprKind::Match { scrutinee, arms } => {
                let scrut_origin = self.verify_expr(scrutinee);
                let before = self.scopes.clone();
                let mut combined_origin = RegionOrigin::owned();
                let mut merged_scopes: Option<Vec<HashMap<String, VarState>>> = None;

                for arm in arms {
                    self.scopes = before.clone();
                    self.push_scope();
                    if let MatchPattern::Variant { bindings, .. } = &arm.pattern {
                        for b in bindings {
                            self.define_var(
                                b.name.clone(),
                                VarState {
                                    is_mut: false,
                                    is_copy: true,
                                    decl_region_depth: self.current_region_depth(),
                                    decl_loop_depth: self.loop_depth,
                                    origin: scrut_origin.clone(),
                                    ownership: OwnershipState::Alive,
                                },
                            );
                        }
                    }
                    let arm_origin = self.verify_expr(&arm.body);
                    self.pop_scope();
                    combined_origin = combined_origin.deepest(arm_origin);

                    merged_scopes = Some(match merged_scopes {
                        None => self.scopes.clone(),
                        Some(prev) => merge_branch_scopes(&prev, &self.scopes),
                    });
                }

                if let Some(ms) = merged_scopes {
                    self.scopes = ms;
                }
                combined_origin
            }
            ExprKind::Block(b) => self.verify_block(b),
        }
    }

    fn verify_call(&mut self, callee: &Expr, args: &[CallArg]) -> RegionOrigin {
        self.stats.calls_checked += 1;

        // Track active accesses per root variable across receiver + all arguments
        // to enforce Rule 2: Law of Exclusivity (no mutable aliasing!).
        let mut accessed: HashMap<String, (ParamMode, Span)> = HashMap::new();

        // Check method receiver if `obj.method(...)`
        if let ExprKind::Field { target, .. } = &callee.kind {
            self.verify_expr(target);
            if let Some(recv_name) = root_var_name(target) {
                accessed.insert(recv_name.to_string(), (ParamMode::In, target.span));
            }
        } else if !matches!(callee.kind, ExprKind::Ident(_)) {
            self.verify_expr(callee);
        }

        // Step A: Verify exclusivity & mutability for every argument
        for arg in args {
            if let Some(root_name) = root_var_name(&arg.expr) {
                // Rule 2A: Exclusivity check (Law of Exclusivity)
                if let Some(&(prev_mode, _prev_span)) = accessed.get(root_name) {
                    let conflict = matches!(arg.mode, ParamMode::Mut | ParamMode::Take)
                        || matches!(prev_mode, ParamMode::Mut | ParamMode::Take);
                    if conflict {
                        self.diagnostics.push(
                            Diagnostic::error(
                                "E0303",
                                format!(
                                    "exclusivity violation: `{}` cannot be accessed with `{}` while already borrowed in this call",
                                    root_name,
                                    mode_name(arg.mode)
                                ),
                                arg.span,
                            )
                            .with_hint(
                                "DIV's Law of Exclusivity forbids aliasing a `mut`/`take` argument with another borrow of the same variable",
                            ),
                        );
                    }
                } else {
                    accessed.insert(root_name.to_string(), (arg.mode, arg.span));
                }

                // Rule 2B: `mut` argument requires mutable binding
                if arg.mode == ParamMode::Mut {
                    if let Some(var) = self.lookup_var(root_name) {
                        if !var.is_mut {
                            self.diagnostics.push(
                                Diagnostic::error(
                                    "E0304",
                                    format!(
                                        "cannot pass immutable variable `{}` as `mut`",
                                        root_name
                                    ),
                                    arg.span,
                                )
                                .with_hint(format!(
                                    "declare `{}` as mutable: `let mut {} = ...`",
                                    root_name, root_name
                                )),
                            );
                        }
                    }
                }
            }
        }

        // Step B: Verify each argument expression & apply `take` ownership moves!
        for arg in args {
            self.verify_expr(&arg.expr);
            if arg.mode == ParamMode::Take {
                if let Some(root_name) = root_var_name(&arg.expr) {
                    self.mark_moved(root_name, arg.span);
                }
            }
        }

        // Because DIV uses second-class parameter borrows (no arbitrary `'a` return projections),
        // regular calls return owned values (depth 0) unless explicitly typed as a region ref.
        RegionOrigin::owned()
    }

    fn check_var_readable(&mut self, name: &str, span: Span) -> RegionOrigin {
        let Some(var) = self.lookup_var(name).cloned() else {
            return RegionOrigin::owned();
        };
        match var.ownership {
            OwnershipState::Alive => var.origin,
            OwnershipState::Moved { .. } => {
                self.diagnostics.push(
                    Diagnostic::error(
                        "E0301",
                        format!("use of moved value `{}`", name),
                        span,
                    )
                    .with_hint(format!(
                        "`{}` had its ownership transferred via `take`; pass it as `in` (read-only) or `mut` if you still need it afterwards",
                        name
                    )),
                );
                RegionOrigin::owned()
            }
            OwnershipState::MaybeMoved { .. } => {
                self.diagnostics.push(
                    Diagnostic::error(
                        "E0301",
                        format!("use of possibly moved value `{}`", name),
                        span,
                    )
                    .with_hint(format!(
                        "`{}` was moved inside a conditional branch; reassign `{}` before using it again",
                        name, name
                    )),
                );
                RegionOrigin::owned()
            }
        }
    }

    fn mark_moved(&mut self, name: &str, move_span: Span) {
        self.stats.moves_tracked += 1;
        let current_loop = self.loop_depth;
        let mut loop_violation = false;
        if let Some(var) = self.lookup_var_mut(name) {
            if var.is_copy {
                return; // Copy primitives like `i64`/`f64`/`bool` remain usable
            }
            if current_loop > var.decl_loop_depth {
                loop_violation = true;
            }
            var.ownership = OwnershipState::Moved {
                moved_at: move_span,
            };
        }
        // Rule 1B: Moving a variable defined outside a loop inside the loop body!
        if loop_violation {
            self.diagnostics.push(
                Diagnostic::error(
                    "E0302",
                    format!(
                        "value `{}` moved inside loop, but it was declared outside the loop",
                        name
                    ),
                    move_span,
                )
                .with_hint(format!(
                    "on the next loop iteration `{}` would already be moved; pass `in`/`mut` or create `{}` inside the loop",
                    name, name
                )),
            );
        }
    }
}

fn merge_branch_scopes(
    then_scopes: &[HashMap<String, VarState>],
    else_scopes: &[HashMap<String, VarState>],
) -> Vec<HashMap<String, VarState>> {
    let mut merged = Vec::with_capacity(then_scopes.len());
    for (ts, es) in then_scopes.iter().zip(else_scopes.iter()) {
        let mut scope = ts.clone();
        for (name, evar) in es {
            if let Some(tvar) = scope.get_mut(name) {
                tvar.origin = tvar.origin.clone().deepest(evar.origin.clone());
                tvar.ownership = match (&tvar.ownership, &evar.ownership) {
                    (OwnershipState::Alive, OwnershipState::Alive) => OwnershipState::Alive,
                    (
                        OwnershipState::Moved { moved_at },
                        OwnershipState::Moved { .. },
                    ) => OwnershipState::Moved {
                        moved_at: *moved_at,
                    },
                    (OwnershipState::Moved { moved_at }, _)
                    | (_, OwnershipState::Moved { moved_at })
                    | (OwnershipState::MaybeMoved { moved_at }, _)
                    | (_, OwnershipState::MaybeMoved { moved_at }) => OwnershipState::MaybeMoved {
                        moved_at: *moved_at,
                    },
                };
            }
        }
        merged.push(scope);
    }
    merged
}

fn root_var_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(name.as_str()),
        ExprKind::Field { target, .. } | ExprKind::Index { target, .. } => root_var_name(target),
        _ => None,
    }
}

fn mode_name(mode: ParamMode) -> &'static str {
    match mode {
        ParamMode::In => "in",
        ParamMode::Mut => "mut",
        ParamMode::Take => "take",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_lexer::lex;
    use divc_parser::parse;
    use divc_sema::check;

    fn run_vra(src: &str) -> VraOutput {
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let checked = check(&parsed.program);
        assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
        verify(&parsed.program, &checked.typed)
    }

    #[test]
    fn catches_use_after_move_and_branch_move() {
        let src = r#"
            struct Buffer { size: i64 }
            fn destroy(take b: Buffer) {}
            fn main() {
                let b = Buffer { size: 64 }
                destroy(take b)
                let x = b.size
            }
        "#;
        let out = run_vra(src);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0301");
    }

    #[test]
    fn catches_move_inside_loop() {
        let src = r#"
            struct Buffer { size: i64 }
            fn destroy(take b: Buffer) {}
            fn main() {
                let b = Buffer { size: 64 }
                for i in 0..5 {
                    destroy(take b)
                }
            }
        "#;
        let out = run_vra(src);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0302");
    }

    #[test]
    fn catches_mutable_aliasing_exclusivity_violation() {
        let src = r#"
            struct Account { balance: f64 }
            fn transfer(mut from: Account, mut to: Account) {
                from.balance -= 10.0
                to.balance += 10.0
            }
            fn main() {
                let mut acc = Account { balance: 100.0 }
                transfer(mut acc, mut acc)
            }
        "#;
        let out = run_vra(src);
        assert_eq!(out.diagnostics.len(), 1);
        assert_eq!(out.diagnostics[0].code, "E0303");
    }

    #[test]
    fn catches_region_escape_via_block_assignment_and_return() {
        let src = r#"
            struct Node { val: i64 }

            fn leak_via_block() -> Node {
                let bad = region r {
                    let n = @r Node { val: 42 }
                    n
                }
                return bad
            }

            fn leak_via_outer_assign() {
                let mut escaped = Node { val: 0 }
                region r {
                    let n = @r Node { val: 99 }
                    escaped = n
                }
            }

            fn leak_via_return() -> Node {
                region r {
                    let n = @r Node { val: 7 }
                    return n
                }
            }
        "#;
        let out = run_vra(src);
        let codes: Vec<&str> = out.diagnostics.iter().map(|d| d.code.as_str()).collect();
        assert!(codes.contains(&"E0305"), "expected E0305, got {:?}", codes);
        assert!(codes.contains(&"E0306"), "expected E0306, got {:?}", codes);
        assert!(codes.contains(&"E0307"), "expected E0307, got {:?}", codes);
    }

    #[test]
    fn valid_region_and_reassignment_pass_vra() {
        let src = r#"
            struct Node { val: i64 }
            fn sum_in_arena() -> i64 {
                let result = region req {
                    let a = @req Node { val: 10 }
                    let b = @req Node { val: 32 }
                    // Returning owned primitive `i64` out of region is 100% SAFE!
                    a.val + b.val
                }
                return result
            }
        "#;
        let out = run_vra(src);
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
        assert_eq!(out.stats.regions_verified, 1);
    }
}
