use divc_parser::ast::{ParamMode, StructLayout};
use divc_span::Span;
use std::collections::HashMap;
use std::fmt;

/// Resolved semantic type in DIV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Type {
    I64,
    U64,
    I32,
    U32,
    U16,
    U8,
    F64,
    Bool,
    Str,
    OwnedString,
    JsonValue,
    Void,
    /// Bottom type (`!`) for diverging blocks (`return`, `break`, `continue`).
    Never,
    Struct {
        name: String,
        layout: StructLayout,
    },
    Enum {
        name: String,
    },
    /// Built-in / user generic containers: `Result<T, E>`, `Slice<T>`, `Table<T>`
    Generic {
        name: String,
        args: Vec<Type>,
    },
    /// Lexical region-bound pointer: `@r T`
    RegionRef {
        region: String,
        inner: Box<Type>,
    },
    /// Integer range: `0..10`
    Range(Box<Type>),
    Tuple(Vec<Type>),
    Closure {
        params: Vec<Type>,
        ret: Box<Type>,
    },
    /// External imported module type (e.g. `http.Request`) before full stdlib binding
    Extern(String),
    /// Error recovery poison type — suppresses cascading false errors
    Error,
}

impl Type {
    pub fn is_numeric(&self) -> bool {
        matches!(
            self,
            Type::I64
                | Type::U64
                | Type::I32
                | Type::U32
                | Type::U16
                | Type::U8
                | Type::F64
        )
    }

    pub fn is_integer(&self) -> bool {
        matches!(
            self,
            Type::I64 | Type::U64 | Type::I32 | Type::U32 | Type::U16 | Type::U8
        )
    }

    pub fn is_signed_int(&self) -> bool {
        matches!(self, Type::I64 | Type::I32)
    }

    pub fn is_unsigned_int(&self) -> bool {
        matches!(self, Type::U64 | Type::U32 | Type::U16 | Type::U8)
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Type::Error)
    }

    /// Checks whether `actual` can be used where `expected` is required.
    pub fn is_compatible_with(&self, expected: &Type) -> bool {
        if self.is_error()
            || expected.is_error()
            || matches!(self, Type::Never)
            || matches!(expected, Type::Never)
        {
            return true;
        }
        // Strictly typed native stdlib handles (`tcp.*`, `db.*`) must match exactly!
        let is_strict_extern = |t: &Type| {
            matches!(
                t,
                Type::Extern(n)
                    if matches!(
                        n.as_str(),
                        "tcp.Listener"
                            | "tcp.Stream"
                            | "db.Store"
                            | "db.Redis"
                            | "pg.Client"
                            | "pg.Rows"
                            | "tls.Stream"
                    )
            )
        };
        if is_strict_extern(self) || is_strict_extern(expected) {
            return match (self, expected) {
                (Type::Extern(a), Type::Extern(b)) => a == b,
                _ => false,
            };
        }
        // Allow external opaque types to interoperate cleanly until stdlib is loaded
        if matches!(self, Type::Extern(_)) || matches!(expected, Type::Extern(_)) {
            return true;
        }
        match (self, expected) {
            (Type::I64, Type::I64)
            | (Type::U64, Type::U64)
            | (Type::I32, Type::I32)
            | (Type::U32, Type::U32)
            | (Type::U16, Type::U16)
            | (Type::U8, Type::U8)
            | (Type::F64, Type::F64)
            | (Type::Bool, Type::Bool)
            | (Type::Str, Type::Str)
            | (Type::OwnedString, Type::OwnedString)
            | (Type::JsonValue, Type::JsonValue)
            | (Type::Void, Type::Void) => true,
            // Integer literal convenience: integer literals default to i64 and fit fixed-width targets.
            (Type::I64, Type::U64 | Type::I32 | Type::U32 | Type::U16 | Type::U8) => true,
            // Lossless widening of narrow fixed-width integers into 64-bit registers/addresses.
            (Type::U8 | Type::U16 | Type::U32, Type::U64 | Type::I64) => true,
            (Type::I32, Type::I64) => true,
            (
                Type::Struct { name: a, .. },
                Type::Struct { name: b, .. },
            ) => a == b,
            (Type::Enum { name: a }, Type::Enum { name: b }) => a == b,
            (
                Type::Generic { name: na, args: aa },
                Type::Generic { name: nb, args: ab },
            ) => {
                na == nb
                    && aa.len() == ab.len()
                    && aa
                        .iter()
                        .zip(ab.iter())
                        .all(|(x, y)| x.is_compatible_with(y))
            }
            (
                Type::RegionRef {
                    region: ra,
                    inner: ia,
                },
                Type::RegionRef {
                    region: rb,
                    inner: ib,
                },
            ) => ra == rb && ia.is_compatible_with(ib),
            // Dereferencing / projecting a region ref `@r T` into an `in` param expecting `T`
            (Type::RegionRef { inner, .. }, other) => inner.is_compatible_with(other),
            (Type::Range(a), Type::Range(b)) => a.is_compatible_with(b),
            (Type::Tuple(a), Type::Tuple(b)) => {
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.is_compatible_with(y))
            }
            _ => false,
        }
    }
}

impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Type::I64 => write!(f, "i64"),
            Type::U64 => write!(f, "u64"),
            Type::I32 => write!(f, "i32"),
            Type::U32 => write!(f, "u32"),
            Type::U16 => write!(f, "u16"),
            Type::U8 => write!(f, "u8"),
            Type::F64 => write!(f, "f64"),
            Type::Bool => write!(f, "bool"),
            Type::Str => write!(f, "str"),
            Type::OwnedString => write!(f, "String"),
            Type::JsonValue => write!(f, "json.Value"),
            Type::Void => write!(f, "void"),
            Type::Never => write!(f, "!"),
            Type::Struct { name, layout } => match layout {
                StructLayout::Default => write!(f, "{}", name),
                StructLayout::Soa => write!(f, "soa {}", name),
                StructLayout::Abi => write!(f, "abi {}", name),
            },
            Type::Enum { name } => write!(f, "{}", name),
            Type::Generic { name, args } => {
                let gs = args
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{}<{}>", name, gs)
            }
            Type::RegionRef { region, inner } => write!(f, "@{} {}", region, inner),
            Type::Range(inner) => write!(f, "Range<{}>", inner),
            Type::Tuple(elems) => {
                let es = elems
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "({})", es)
            }
            Type::Closure { params, ret } => {
                let ps = params
                    .iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "fn({}) -> {}", ps, ret)
            }
            Type::Extern(name)
                if matches!(
                    name.as_str(),
                    "tcp.Listener"
                        | "tcp.Stream"
                        | "db.Store"
                        | "db.Redis"
                        | "pg.Client"
                        | "pg.Rows"
                        | "tls.Stream"
                ) =>
            {
                write!(f, "{}", name)
            }
            Type::Extern(name) => write!(f, "extern({})", name),
            Type::Error => write!(f, "<error>"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StructInfo {
    pub name: String,
    pub layout: StructLayout,
    pub fields: Vec<(String, Type)>,
    pub field_map: HashMap<String, Type>,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct ParamInfo {
    pub name: String,
    pub mode: ParamMode,
    pub ty: Type,
}

#[derive(Debug, Clone)]
pub struct FnSig {
    pub name: String,
    pub is_pub: bool,
    pub is_comptime: bool,
    pub params: Vec<ParamInfo>,
    pub ret: Type,
    pub span: Span,
}

#[derive(Debug, Clone)]
pub struct VariantInfo {
    pub name: String,
    pub tag: usize,
    pub fields: Vec<Type>,
}

#[derive(Debug, Clone)]
pub struct EnumInfo {
    pub name: String,
    pub variants: Vec<VariantInfo>,
    pub variant_map: HashMap<String, usize>,
    pub span: Span,
}

/// Complete typed side-table produced by `divc_sema` for `divc_vra` & `divc_codegen`.
#[derive(Debug, Default)]
pub struct TypedProgram {
    pub structs: HashMap<String, StructInfo>,
    pub enums: HashMap<String, EnumInfo>,
    pub functions: HashMap<String, FnSig>,
    pub expr_types: HashMap<Span, Type>,
}
