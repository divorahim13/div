use divc_span::Span;
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq)]
pub struct Ident {
    pub name: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Program {
    pub items: Vec<Item>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Attribute {
    pub name: Ident,
    pub args: Vec<Ident>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Import(ImportDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Interface(InterfaceDecl),
    Impl(ImplDecl),
    Function(FnDecl),
    Test(TestDecl),
    Bench(BenchDecl),
}

/// Generic type parameter with optional interface bound: `T` or `T: Measurable`
#[derive(Debug, Clone, PartialEq)]
pub struct TypeParam {
    pub name: Ident,
    pub bound: Option<Ident>,
    pub span: Span,
}

/// Lightweight interface (trait) declaration:
/// `interface Measurable { fn score(self) -> f64 }`
#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceDecl {
    pub attrs: Vec<Attribute>,
    pub is_pub: bool,
    pub name: Ident,
    pub methods: Vec<InterfaceMethod>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceMethod {
    pub name: Ident,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub span: Span,
}

/// Method or interface implementation block:
/// `impl Circle { ... }` or `impl Measurable for Circle { ... }`
#[derive(Debug, Clone, PartialEq)]
pub struct ImplDecl {
    pub type_params: Vec<TypeParam>,
    pub interface: Option<Vec<Ident>>,
    pub target_type: TypeExpr,
    pub methods: Vec<FnDecl>,
    pub span: Span,
}

/// Built-in unit test declaration: `test "human readable name" { assert(...) }`
#[derive(Debug, Clone, PartialEq)]
pub struct TestDecl {
    pub name: String,
    pub name_span: Span,
    pub body: Block,
    pub span: Span,
}

/// Built-in microbenchmark declaration: `bench "human readable name" { ... }`
#[derive(Debug, Clone, PartialEq)]
pub struct BenchDecl {
    pub name: String,
    pub name_span: Span,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EnumDecl {
    pub attrs: Vec<Attribute>,
    pub is_pub: bool,
    pub name: Ident,
    pub type_params: Vec<TypeParam>,
    pub variants: Vec<VariantDecl>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VariantDecl {
    pub name: Ident,
    pub fields: Vec<TypeExpr>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ImportDecl {
    pub path: Vec<Ident>,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StructLayout {
    Default, // Array of Structs (AoS)
    Soa,     // First-class Struct of Arrays (SoA) for SIMD & Cache locality
    Abi,     // Versioned Stable ABI layout (div_abi_v1)
}

#[derive(Debug, Clone, PartialEq)]
pub struct StructDecl {
    pub attrs: Vec<Attribute>,
    pub is_pub: bool,
    pub layout: StructLayout,
    pub name: Ident,
    pub type_params: Vec<TypeParam>,
    pub fields: Vec<FieldDecl>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDecl {
    pub name: Ident,
    pub ty: TypeExpr,
    pub span: Span,
}

/// VRA Layer 1 parameter passing convention (replaces Rust's `&'a` / `&'a mut` / move).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamMode {
    In,   // default: immutable second-class borrow
    Mut,  // exclusive mutable second-class borrow
    Take, // affine ownership transfer (move)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub mode: ParamMode,
    pub name: Ident,
    pub ty: TypeExpr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FnDecl {
    pub attrs: Vec<Attribute>,
    pub is_pub: bool,
    pub is_comptime: bool,
    pub name: Ident,
    pub type_params: Vec<TypeParam>,
    pub params: Vec<Param>,
    pub return_type: Option<TypeExpr>,
    pub body: Block,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeExpr {
    pub kind: TypeKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TypeKind {
    Named {
        path: Vec<Ident>,
        generics: Vec<TypeExpr>,
    },
    /// Region-bound safe pointer: `@r Node`
    RegionRef {
        region: Ident,
        inner: Box<TypeExpr>,
    },
    Tuple(Vec<TypeExpr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub tail_expr: Option<Box<Expr>>,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Pattern {
    Ident { is_mut: bool, name: Ident },
    Tuple(Vec<Pattern>, Span),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StmtKind {
    Let {
        pattern: Pattern,
        ty: Option<TypeExpr>,
        value: Expr,
    },
    Assign {
        target: Expr,
        op: AssignOp,
        value: Expr,
    },
    Return(Option<Expr>),
    While {
        cond: Expr,
        body: Block,
    },
    For {
        binding: Ident,
        iter: Expr,
        body: Block,
    },
    Break,
    Continue,
    Expr(Expr),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CallArg {
    pub mode: ParamMode,
    pub expr: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldInit {
    pub name: Ident,
    pub value: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Range,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ExprKind {
    Int(String),
    Float(String),
    String(String),
    Bool(bool),
    Ident(String),
    Tuple(Vec<Expr>),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    Try(Box<Expr>), // `expr?`
    Field {
        target: Box<Expr>,
        field: Ident,
    },
    Index {
        target: Box<Expr>,
        index: Box<Expr>,
    },
    Call {
        callee: Box<Expr>,
        type_args: Vec<TypeExpr>,
        args: Vec<CallArg>,
    },
    StructLit {
        path: Vec<Ident>,
        type_args: Vec<TypeExpr>,
        fields: Vec<FieldInit>,
    },
    /// Generic type application on a value/enum path: `Maybe<i64>` in `Maybe<i64>.Some(99)`
    TypeApply {
        target: Box<Expr>,
        type_args: Vec<TypeExpr>,
    },
    /// Lexical Region / Arena block: `region req { ... }`
    Region {
        name: Ident,
        body: Block,
    },
    /// Region allocation: `@req Node { val: 10 }`
    RegionAlloc {
        region: Ident,
        expr: Box<Expr>,
    },
    /// Structured concurrency scope: `scope |s| { ... }`
    Scope {
        handle: Ident,
        body: Block,
    },
    Closure {
        params: Vec<Ident>,
        body: Box<Expr>,
    },
    If {
        cond: Box<Expr>,
        then_block: Block,
        else_branch: Option<Box<Expr>>,
    },
    Match {
        scrutinee: Box<Expr>,
        arms: Vec<MatchArm>,
    },
    Unsafe(Block),
    /// First-class inline assembly statement (must be inside `unsafe { ... }`): `asm!("mfence")`
    InlineAsm {
        template: String,
    },
    Block(Block),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchArm {
    pub pattern: MatchPattern,
    pub body: Expr,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MatchPattern {
    Wildcard(Span),
    Int(String, Span),
    Bool(bool, Span),
    Variant {
        path: Vec<Ident>,
        bindings: Vec<Ident>,
        span: Span,
    },
}

// ============================================================================
// Pretty AST Tree Printer (Beginner-Friendly Visualization)
// ============================================================================

pub fn pretty_print(program: &Program) -> String {
    let mut out = String::new();
    writeln!(out, "Program ({} items)", program.items.len()).unwrap();
    for item in &program.items {
        fmt_item(item, 1, &mut out);
    }
    out
}

fn indent(level: usize, out: &mut String) {
    for _ in 0..level {
        out.push_str("  ");
    }
}

fn fmt_attrs(attrs: &[Attribute], level: usize, out: &mut String) {
    for attr in attrs {
        indent(level, out);
        let args: Vec<&str> = attr.args.iter().map(|a| a.name.as_str()).collect();
        if args.is_empty() {
            writeln!(out, "@{}", attr.name.name).unwrap();
        } else {
            writeln!(out, "@{}({})", attr.name.name, args.join(", ")).unwrap();
        }
    }
}

fn fmt_type(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named { path, generics } => {
            let base = path
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            if generics.is_empty() {
                base
            } else {
                let gs = generics.iter().map(fmt_type).collect::<Vec<_>>().join(", ");
                format!("{}<{}>", base, gs)
            }
        }
        TypeKind::RegionRef { region, inner } => format!("@{} {}", region.name, fmt_type(inner)),
        TypeKind::Tuple(elems) => {
            let es = elems.iter().map(fmt_type).collect::<Vec<_>>().join(", ");
            format!("({})", es)
        }
    }
}

fn fmt_pattern(pat: &Pattern) -> String {
    match pat {
        Pattern::Ident { is_mut, name } => {
            if *is_mut {
                format!("mut {}", name.name)
            } else {
                name.name.clone()
            }
        }
        Pattern::Tuple(pats, _) => {
            let ps = pats.iter().map(fmt_pattern).collect::<Vec<_>>().join(", ");
            format!("({})", ps)
        }
    }
}

fn fmt_type_params(tps: &[TypeParam]) -> String {
    if tps.is_empty() {
        return String::new();
    }
    let parts = tps
        .iter()
        .map(|tp| match &tp.bound {
            Some(b) => format!("{}: {}", tp.name.name, b.name),
            None => tp.name.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!("<{}>", parts)
}

fn fmt_item(item: &Item, level: usize, out: &mut String) {
    match item {
        Item::Import(imp) => {
            indent(level, out);
            let path = imp
                .path
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            writeln!(out, "Import {}", path).unwrap();
        }
        Item::Struct(s) => {
            fmt_attrs(&s.attrs, level, out);
            indent(level, out);
            let vis = if s.is_pub { "pub " } else { "" };
            let layout = match s.layout {
                StructLayout::Default => "",
                StructLayout::Soa => "soa ",
                StructLayout::Abi => "abi ",
            };
            writeln!(
                out,
                "Struct {}{}{}{}",
                vis,
                layout,
                s.name.name,
                fmt_type_params(&s.type_params)
            )
            .unwrap();
            for f in &s.fields {
                indent(level + 1, out);
                writeln!(out, "Field {}: {}", f.name.name, fmt_type(&f.ty)).unwrap();
            }
        }
        Item::Enum(e) => {
            fmt_attrs(&e.attrs, level, out);
            indent(level, out);
            let vis = if e.is_pub { "pub " } else { "" };
            writeln!(
                out,
                "Enum {}{}{}",
                vis,
                e.name.name,
                fmt_type_params(&e.type_params)
            )
            .unwrap();
            for v in &e.variants {
                indent(level + 1, out);
                if v.fields.is_empty() {
                    writeln!(out, "Variant {}", v.name.name).unwrap();
                } else {
                    let fs = v
                        .fields
                        .iter()
                        .map(fmt_type)
                        .collect::<Vec<_>>()
                        .join(", ");
                    writeln!(out, "Variant {}({})", v.name.name, fs).unwrap();
                }
            }
        }
        Item::Interface(iface) => {
            fmt_attrs(&iface.attrs, level, out);
            indent(level, out);
            let vis = if iface.is_pub { "pub " } else { "" };
            writeln!(out, "Interface {}{}", vis, iface.name.name).unwrap();
            for m in &iface.methods {
                indent(level + 1, out);
                let ret = m
                    .return_type
                    .as_ref()
                    .map(|t| format!(" -> {}", fmt_type(t)))
                    .unwrap_or_default();
                writeln!(out, "Method {}({} params){}", m.name.name, m.params.len(), ret).unwrap();
            }
        }
        Item::Impl(imp) => {
            indent(level, out);
            let tps = fmt_type_params(&imp.type_params);
            if let Some(iface) = &imp.interface {
                let iname = iface
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                writeln!(out, "Impl{} {} for {}", tps, iname, fmt_type(&imp.target_type)).unwrap();
            } else {
                writeln!(out, "Impl{} {}", tps, fmt_type(&imp.target_type)).unwrap();
            }
            for m in &imp.methods {
                fmt_item(&Item::Function(m.clone()), level + 1, out);
            }
        }
        Item::Function(f) => {
            fmt_attrs(&f.attrs, level, out);
            indent(level, out);
            let vis = if f.is_pub { "pub " } else { "" };
            let ct = if f.is_comptime { "comptime " } else { "" };
            let params = f
                .params
                .iter()
                .map(|p| {
                    let m = match p.mode {
                        ParamMode::In => "in ",
                        ParamMode::Mut => "mut ",
                        ParamMode::Take => "take ",
                    };
                    format!("{}{}: {}", m, p.name.name, fmt_type(&p.ty))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let ret = f
                .return_type
                .as_ref()
                .map(|t| format!(" -> {}", fmt_type(t)))
                .unwrap_or_default();
            writeln!(
                out,
                "Fn {}{}{}{}({}){}",
                vis,
                ct,
                f.name.name,
                fmt_type_params(&f.type_params),
                params,
                ret
            )
            .unwrap();
            fmt_block(&f.body, level + 1, out);
        }
        Item::Test(t) => {
            indent(level, out);
            writeln!(out, "Test {:?}", t.name).unwrap();
            fmt_block(&t.body, level + 1, out);
        }
        Item::Bench(b) => {
            indent(level, out);
            writeln!(out, "Bench {:?}", b.name).unwrap();
            fmt_block(&b.body, level + 1, out);
        }
    }
}

fn fmt_block(block: &Block, level: usize, out: &mut String) {
    for stmt in &block.stmts {
        fmt_stmt(stmt, level, out);
    }
    if let Some(tail) = &block.tail_expr {
        indent(level, out);
        writeln!(out, "TailExpr").unwrap();
        fmt_expr(tail, level + 1, out);
    }
}

fn fmt_stmt(stmt: &Stmt, level: usize, out: &mut String) {
    match &stmt.kind {
        StmtKind::Let { pattern, ty, value } => {
            indent(level, out);
            let ty_str = ty
                .as_ref()
                .map(|t| format!(": {}", fmt_type(t)))
                .unwrap_or_default();
            writeln!(out, "Let {}{}", fmt_pattern(pattern), ty_str).unwrap();
            fmt_expr(value, level + 1, out);
        }
        StmtKind::Assign { target, op, value } => {
            indent(level, out);
            writeln!(out, "Assign {:?}", op).unwrap();
            fmt_expr(target, level + 1, out);
            fmt_expr(value, level + 1, out);
        }
        StmtKind::Return(expr) => {
            indent(level, out);
            writeln!(out, "Return").unwrap();
            if let Some(e) = expr {
                fmt_expr(e, level + 1, out);
            }
        }
        StmtKind::While { cond, body } => {
            indent(level, out);
            writeln!(out, "While").unwrap();
            fmt_expr(cond, level + 1, out);
            fmt_block(body, level + 1, out);
        }
        StmtKind::For {
            binding,
            iter,
            body,
        } => {
            indent(level, out);
            writeln!(out, "For {}", binding.name).unwrap();
            fmt_expr(iter, level + 1, out);
            fmt_block(body, level + 1, out);
        }
        StmtKind::Break => {
            indent(level, out);
            writeln!(out, "Break").unwrap();
        }
        StmtKind::Continue => {
            indent(level, out);
            writeln!(out, "Continue").unwrap();
        }
        StmtKind::Expr(e) => fmt_expr(e, level, out),
    }
}

fn fmt_expr(expr: &Expr, level: usize, out: &mut String) {
    indent(level, out);
    match &expr.kind {
        ExprKind::Int(v) => writeln!(out, "Int({})", v).unwrap(),
        ExprKind::Float(v) => writeln!(out, "Float({})", v).unwrap(),
        ExprKind::String(v) => writeln!(out, "String({})", v).unwrap(),
        ExprKind::Bool(v) => writeln!(out, "Bool({})", v).unwrap(),
        ExprKind::Ident(v) => writeln!(out, "Ident({})", v).unwrap(),
        ExprKind::Tuple(elems) => {
            writeln!(out, "Tuple").unwrap();
            for e in elems {
                fmt_expr(e, level + 1, out);
            }
        }
        ExprKind::Unary { op, expr } => {
            writeln!(out, "Unary({:?})", op).unwrap();
            fmt_expr(expr, level + 1, out);
        }
        ExprKind::Binary { left, op, right } => {
            writeln!(out, "Binary({:?})", op).unwrap();
            fmt_expr(left, level + 1, out);
            fmt_expr(right, level + 1, out);
        }
        ExprKind::Try(inner) => {
            writeln!(out, "Try(?)").unwrap();
            fmt_expr(inner, level + 1, out);
        }
        ExprKind::Field { target, field } => {
            writeln!(out, "Field(.{})", field.name).unwrap();
            fmt_expr(target, level + 1, out);
        }
        ExprKind::Index { target, index } => {
            writeln!(out, "Index").unwrap();
            fmt_expr(target, level + 1, out);
            fmt_expr(index, level + 1, out);
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            if type_args.is_empty() {
                writeln!(out, "Call ({} args)", args.len()).unwrap();
            } else {
                let tas = type_args.iter().map(fmt_type).collect::<Vec<_>>().join(", ");
                writeln!(out, "Call<{}> ({} args)", tas, args.len()).unwrap();
            }
            fmt_expr(callee, level + 1, out);
            for a in args {
                indent(level + 1, out);
                writeln!(out, "Arg({:?})", a.mode).unwrap();
                fmt_expr(&a.expr, level + 2, out);
            }
        }
        ExprKind::StructLit {
            path,
            type_args,
            fields,
        } => {
            let p = path
                .iter()
                .map(|x| x.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            if type_args.is_empty() {
                writeln!(out, "StructLit {}", p).unwrap();
            } else {
                let tas = type_args.iter().map(fmt_type).collect::<Vec<_>>().join(", ");
                writeln!(out, "StructLit {}<{}>", p, tas).unwrap();
            }
            for f in fields {
                indent(level + 1, out);
                writeln!(out, "FieldInit {}:", f.name.name).unwrap();
                fmt_expr(&f.value, level + 2, out);
            }
        }
        ExprKind::TypeApply { target, type_args } => {
            let tas = type_args.iter().map(fmt_type).collect::<Vec<_>>().join(", ");
            writeln!(out, "TypeApply<{}>", tas).unwrap();
            fmt_expr(target, level + 1, out);
        }
        ExprKind::Region { name, body } => {
            writeln!(out, "RegionArena({})", name.name).unwrap();
            fmt_block(body, level + 1, out);
        }
        ExprKind::Unsafe(body) => {
            writeln!(out, "Unsafe").unwrap();
            fmt_block(body, level + 1, out);
        }
        ExprKind::InlineAsm { template } => {
            writeln!(out, "InlineAsm({:?})", template).unwrap();
        }
        ExprKind::RegionAlloc { region, expr } => {
            writeln!(out, "RegionAlloc(@{})", region.name).unwrap();
            fmt_expr(expr, level + 1, out);
        }
        ExprKind::Scope { handle, body } => {
            writeln!(out, "StructuredScope(|{}|)", handle.name).unwrap();
            fmt_block(body, level + 1, out);
        }
        ExprKind::Closure { params, body } => {
            let ps = params
                .iter()
                .map(|p| p.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(out, "Closure(|{}|)", ps).unwrap();
            fmt_expr(body, level + 1, out);
        }
        ExprKind::If {
            cond,
            then_block,
            else_branch,
        } => {
            writeln!(out, "If").unwrap();
            fmt_expr(cond, level + 1, out);
            indent(level + 1, out);
            writeln!(out, "Then").unwrap();
            fmt_block(then_block, level + 2, out);
            if let Some(el) = else_branch {
                indent(level + 1, out);
                writeln!(out, "Else").unwrap();
                fmt_expr(el, level + 2, out);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            writeln!(out, "Match ({} arms)", arms.len()).unwrap();
            fmt_expr(scrutinee, level + 1, out);
            for arm in arms {
                indent(level + 1, out);
                let pat_str = match &arm.pattern {
                    MatchPattern::Wildcard(_) => "_".to_string(),
                    MatchPattern::Int(v, _) => v.clone(),
                    MatchPattern::Bool(b, _) => b.to_string(),
                    MatchPattern::Variant { path, bindings, .. } => {
                        let p = path
                            .iter()
                            .map(|x| x.name.as_str())
                            .collect::<Vec<_>>()
                            .join(".");
                        if bindings.is_empty() {
                            p
                        } else {
                            let bs = bindings
                                .iter()
                                .map(|b| b.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            format!("{}({})", p, bs)
                        }
                    }
                };
                writeln!(out, "Arm {} =>", pat_str).unwrap();
                fmt_expr(&arm.body, level + 2, out);
            }
        }
        ExprKind::Block(b) => {
            writeln!(out, "Block").unwrap();
            fmt_block(b, level + 1, out);
        }
    }
}
