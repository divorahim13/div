pub mod ast;

use ast::*;
use divc_lexer::{Token, TokenKind};
use divc_span::{Diagnostic, Span};

pub struct ParseOutput {
    pub program: Program,
    pub diagnostics: Vec<Diagnostic>,
}

const MAX_PARSE_DEPTH: usize = 48;

/// Parses a slice of tokens + original source text into a DIV AST.
pub fn parse(src: &str, tokens: &[Token]) -> ParseOutput {
    let mut parser = Parser {
        src,
        tokens,
        pos: 0,
        depth: 0,
        diagnostics: Vec::new(),
    };
    let program = parser.parse_program();
    ParseOutput {
        program,
        diagnostics: parser.diagnostics,
    }
}

struct Parser<'a> {
    src: &'a str,
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    fn enter_depth(&mut self) -> Result<(), ()> {
        if self.depth >= MAX_PARSE_DEPTH {
            let cur = self.current();
            self.diagnostics.push(Diagnostic::error(
                "E0109",
                "maximum syntax nesting depth exceeded",
                cur.span,
            ));
            return Err(());
        }
        self.depth += 1;
        Ok(())
    }
    fn current(&self) -> Token {
        self.tokens
            .get(self.pos)
            .copied()
            .unwrap_or(Token {
                kind: TokenKind::Eof,
                span: Span::new(self.src.len(), self.src.len()),
            })
    }

    fn peek(&self, offset: usize) -> Token {
        self.tokens
            .get(self.pos + offset)
            .copied()
            .unwrap_or(Token {
                kind: TokenKind::Eof,
                span: Span::new(self.src.len(), self.src.len()),
            })
    }

    fn previous(&self) -> Token {
        if self.pos > 0 {
            self.tokens[self.pos - 1]
        } else {
            self.current()
        }
    }

    fn text(&self, tok: Token) -> &'a str {
        &self.src[tok.span.start..tok.span.end]
    }

    fn at(&self, kind: TokenKind) -> bool {
        self.current().kind == kind
    }

    fn bump(&mut self) -> Token {
        let tok = self.current();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, kind: TokenKind) -> bool {
        if self.at(kind) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token, ()> {
        if self.at(kind) {
            Ok(self.bump())
        } else {
            let cur = self.current();
            self.diagnostics.push(Diagnostic::error(
                "E0100",
                format!(
                    "expected {}, found {}",
                    kind.describe(),
                    cur.kind.describe()
                ),
                cur.span,
            ));
            Err(())
        }
    }

    fn expect_ident(&mut self) -> Result<Ident, ()> {
        let tok = self.expect(TokenKind::Ident)?;
        Ok(Ident {
            name: self.text(tok).to_string(),
            span: tok.span,
        })
    }

    fn has_newline_before_current(&self) -> bool {
        if self.pos == 0 {
            return false;
        }
        let prev_end = self.previous().span.end;
        let cur_start = self.current().span.start;
        self.src[prev_end..cur_start].contains('\n')
    }

    fn synchronize_item(&mut self) {
        while !self.at(TokenKind::Eof) {
            if matches!(
                self.current().kind,
                TokenKind::Fn
                    | TokenKind::Pub
                    | TokenKind::Struct
                    | TokenKind::Soa
                    | TokenKind::Abi
                    | TokenKind::Enum
                    | TokenKind::Interface
                    | TokenKind::Impl
                    | TokenKind::Import
                    | TokenKind::At
                    | TokenKind::Comptime
                    | TokenKind::Test
                    | TokenKind::Bench
            ) {
                break;
            }
            self.bump();
        }
    }

    // ========================================================================
    // Top-Level Items
    // ========================================================================

    fn parse_program(&mut self) -> Program {
        let mut items = Vec::new();
        while !self.at(TokenKind::Eof) {
            let start_pos = self.pos;
            match self.parse_item() {
                Ok(item) => items.push(item),
                Err(()) => {
                    // Guarantee forward progress even if error occurred right on a sync token (`fn`, `@`, `pub`, etc.)
                    if self.pos == start_pos && !self.at(TokenKind::Eof) {
                        self.bump();
                    }
                    self.synchronize_item();
                }
            }
            while self.eat(TokenKind::Semi) {}
            if self.pos == start_pos && !self.at(TokenKind::Eof) {
                self.bump();
            }
        }
        Program { items }
    }

    fn parse_item(&mut self) -> Result<Item, ()> {
        if self.at(TokenKind::Import) {
            return self.parse_import().map(Item::Import);
        }

        if self.at(TokenKind::Test) {
            return self.parse_test().map(Item::Test);
        }

        if self.at(TokenKind::Bench) {
            return self.parse_bench().map(Item::Bench);
        }

        let attrs = self.parse_attributes()?;
        let is_pub = self.eat(TokenKind::Pub);

        if self.at(TokenKind::Comptime) || self.at(TokenKind::Fn) {
            let is_comptime = self.eat(TokenKind::Comptime);
            return self
                .parse_fn(attrs, is_pub, is_comptime)
                .map(Item::Function);
        }

        if matches!(
            self.current().kind,
            TokenKind::Struct | TokenKind::Soa | TokenKind::Abi
        ) {
            return self.parse_struct(attrs, is_pub).map(Item::Struct);
        }

        if self.at(TokenKind::Enum) {
            return self.parse_enum(attrs, is_pub).map(Item::Enum);
        }

        if self.at(TokenKind::Interface) {
            return self.parse_interface(attrs, is_pub).map(Item::Interface);
        }

        if self.at(TokenKind::Impl) {
            return self.parse_impl().map(Item::Impl);
        }

        let cur = self.current();
        self.diagnostics.push(
            Diagnostic::error(
                "E0101",
                format!(
                    "expected top-level item (`fn`, `struct`, `soa struct`, `enum`, `interface`, `impl`, `import`, `test`), found {}",
                    cur.kind.describe()
                ),
                cur.span,
            )
            .with_hint("top-level declarations must be `import`, `fn`, `struct`, `enum`, `interface`, `impl`, or `test`"),
        );
        Err(())
    }

    fn parse_test(&mut self) -> Result<TestDecl, ()> {
        let kw = self.expect(TokenKind::Test)?;
        let name_tok = self.expect(TokenKind::String)?;
        let raw_name = self.text(name_tok);
        let name = unquote_string_literal(raw_name);
        let body = self.parse_block()?;
        let span = kw.span.merge(body.span);
        Ok(TestDecl {
            name,
            name_span: name_tok.span,
            body,
            span,
        })
    }

    fn parse_bench(&mut self) -> Result<BenchDecl, ()> {
        let kw = self.expect(TokenKind::Bench)?;
        let name_tok = self.expect(TokenKind::String)?;
        let raw_name = self.text(name_tok);
        let name = unquote_string_literal(raw_name);
        let body = self.parse_block()?;
        let span = kw.span.merge(body.span);
        Ok(BenchDecl {
            name,
            name_span: name_tok.span,
            body,
            span,
        })
    }

    fn parse_attributes(&mut self) -> Result<Vec<Attribute>, ()> {
        let mut attrs = Vec::new();
        while self.at(TokenKind::At) {
            let at_tok = self.bump();
            let name = self.expect_ident()?;
            let mut end = name.span;
            let mut args = Vec::new();
            if self.eat(TokenKind::LParen) {
                while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                    args.push(self.expect_ident()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                end = self.expect(TokenKind::RParen)?.span;
            }
            attrs.push(Attribute {
                name,
                args,
                span: at_tok.span.merge(end),
            });
        }
        Ok(attrs)
    }

    fn parse_import(&mut self) -> Result<ImportDecl, ()> {
        let kw = self.expect(TokenKind::Import)?;
        let mut path = vec![self.expect_ident()?];
        while self.eat(TokenKind::Dot) {
            path.push(self.expect_ident()?);
        }
        let end = path.last().unwrap().span;
        Ok(ImportDecl {
            path,
            span: kw.span.merge(end),
        })
    }

    fn parse_type_params(&mut self) -> Result<Vec<TypeParam>, ()> {
        let mut type_params = Vec::new();
        if self.eat(TokenKind::Lt) {
            while !self.at(TokenKind::Gt) && !self.at(TokenKind::Eof) {
                let name = self.expect_ident()?;
                let mut end = name.span;
                let bound = if self.eat(TokenKind::Colon) {
                    let b = self.expect_ident()?;
                    end = b.span;
                    Some(b)
                } else {
                    None
                };
                type_params.push(TypeParam {
                    span: name.span.merge(end),
                    name,
                    bound,
                });
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            self.expect(TokenKind::Gt)?;
        }
        Ok(type_params)
    }

    fn parse_struct(&mut self, attrs: Vec<Attribute>, is_pub: bool) -> Result<StructDecl, ()> {
        let start_span = self.current().span;
        let layout = if self.eat(TokenKind::Soa) {
            StructLayout::Soa
        } else if self.eat(TokenKind::Abi) {
            StructLayout::Abi
        } else {
            StructLayout::Default
        };

        self.expect(TokenKind::Struct)?;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::LBrace)?;

        let mut fields = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let fname = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let ty = self.parse_type()?;
            let fspan = fname.span.merge(ty.span);
            fields.push(FieldDecl {
                name: fname,
                ty,
                span: fspan,
            });
            if !self.eat(TokenKind::Comma) && !self.eat(TokenKind::Semi) {
                if !self.at(TokenKind::RBrace) && !self.has_newline_before_current() {
                    break;
                }
            }
        }
        let end = self.expect(TokenKind::RBrace)?.span;
        Ok(StructDecl {
            attrs,
            is_pub,
            layout,
            name,
            type_params,
            fields,
            span: start_span.merge(end),
        })
    }

    fn parse_enum(&mut self, attrs: Vec<Attribute>, is_pub: bool) -> Result<EnumDecl, ()> {
        let kw = self.expect(TokenKind::Enum)?;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(TokenKind::LBrace)?;

        let mut variants = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let vname = self.expect_ident()?;
            let mut end = vname.span;
            let mut fields = Vec::new();
            if self.eat(TokenKind::LParen) {
                while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                    fields.push(self.parse_type()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                end = self.expect(TokenKind::RParen)?.span;
            }
            variants.push(VariantDecl {
                span: vname.span.merge(end),
                name: vname,
                fields,
            });
            if !self.eat(TokenKind::Comma) && !self.eat(TokenKind::Semi) {
                if !self.at(TokenKind::RBrace) && !self.has_newline_before_current() {
                    break;
                }
            }
        }
        let rb = self.expect(TokenKind::RBrace)?;
        Ok(EnumDecl {
            attrs,
            is_pub,
            name,
            type_params,
            variants,
            span: kw.span.merge(rb.span),
        })
    }

    fn parse_param_list(&mut self) -> Result<Vec<Param>, ()> {
        self.expect(TokenKind::LParen)?;
        let mut params = Vec::new();
        while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
            let pstart = self.current().span;
            let mode = if self.eat(TokenKind::Mut) {
                ParamMode::Mut
            } else if self.eat(TokenKind::Take) {
                ParamMode::Take
            } else {
                let _ = self.eat(TokenKind::In);
                ParamMode::In
            };
            let pname = self.expect_ident()?;
            // Support ergonomic method receiver `self`, `mut self`, `take self` without `: Self`
            let pty = if pname.name == "self" && !self.at(TokenKind::Colon) {
                TypeExpr {
                    kind: TypeKind::Named {
                        path: vec![Ident {
                            name: "Self".to_string(),
                            span: pname.span,
                        }],
                        generics: Vec::new(),
                    },
                    span: pname.span,
                }
            } else {
                self.expect(TokenKind::Colon)?;
                self.parse_type()?
            };
            let pspan = pstart.merge(pty.span);
            params.push(Param {
                mode,
                name: pname,
                ty: pty,
                span: pspan,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        self.expect(TokenKind::RParen)?;
        Ok(params)
    }

    fn parse_interface(
        &mut self,
        attrs: Vec<Attribute>,
        is_pub: bool,
    ) -> Result<InterfaceDecl, ()> {
        let kw = self.expect(TokenKind::Interface)?;
        let name = self.expect_ident()?;
        self.expect(TokenKind::LBrace)?;
        let mut methods = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let mkw = self.expect(TokenKind::Fn)?;
            let mname = self.expect_ident()?;
            let params = self.parse_param_list()?;
            let return_type = if self.eat(TokenKind::Arrow) {
                Some(self.parse_type()?)
            } else {
                None
            };
            let mend = return_type
                .as_ref()
                .map(|t| t.span)
                .unwrap_or_else(|| self.previous().span);
            methods.push(InterfaceMethod {
                name: mname,
                params,
                return_type,
                span: mkw.span.merge(mend),
            });
            while self.eat(TokenKind::Semi) {}
        }
        let rb = self.expect(TokenKind::RBrace)?;
        Ok(InterfaceDecl {
            attrs,
            is_pub,
            name,
            methods,
            span: kw.span.merge(rb.span),
        })
    }

    fn parse_impl(&mut self) -> Result<ImplDecl, ()> {
        let kw = self.expect(TokenKind::Impl)?;
        let type_params = self.parse_type_params()?;
        let first_ty = self.parse_type()?;
        let (interface, target_type) = if self.eat(TokenKind::For) {
            let iface_path = match first_ty.kind {
                TypeKind::Named { path, .. } => path,
                _ => {
                    self.diagnostics.push(Diagnostic::error(
                        "E0104",
                        "expected interface name before `for` in `impl` block",
                        first_ty.span,
                    ));
                    return Err(());
                }
            };
            let target = self.parse_type()?;
            (Some(iface_path), target)
        } else {
            (None, first_ty)
        };
        self.expect(TokenKind::LBrace)?;
        let mut methods = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let attrs = self.parse_attributes()?;
            let is_pub = self.eat(TokenKind::Pub);
            let is_comptime = self.eat(TokenKind::Comptime);
            methods.push(self.parse_fn(attrs, is_pub, is_comptime)?);
            while self.eat(TokenKind::Semi) {}
        }
        let rb = self.expect(TokenKind::RBrace)?;
        Ok(ImplDecl {
            type_params,
            interface,
            target_type,
            methods,
            span: kw.span.merge(rb.span),
        })
    }

    fn parse_fn(
        &mut self,
        attrs: Vec<Attribute>,
        is_pub: bool,
        is_comptime: bool,
    ) -> Result<FnDecl, ()> {
        let fn_kw = self.expect(TokenKind::Fn)?;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        let params = self.parse_param_list()?;

        let return_type = if self.eat(TokenKind::Arrow) {
            Some(self.parse_type()?)
        } else {
            None
        };

        let body = self.parse_block()?;
        let span = fn_kw.span.merge(body.span);
        Ok(FnDecl {
            attrs,
            is_pub,
            is_comptime,
            name,
            type_params,
            params,
            return_type,
            body,
            span,
        })
    }

    // ========================================================================
    // Type Expressions
    // ========================================================================

    fn parse_type(&mut self) -> Result<TypeExpr, ()> {
        self.enter_depth()?;
        let res = self.parse_type_inner();
        self.depth -= 1;
        res
    }

    fn parse_type_inner(&mut self) -> Result<TypeExpr, ()> {
        if self.at(TokenKind::At) {
            let at = self.bump();
            let region = self.expect_ident()?;
            let inner = self.parse_type()?;
            let span = at.span.merge(inner.span);
            return Ok(TypeExpr {
                kind: TypeKind::RegionRef {
                    region,
                    inner: Box::new(inner),
                },
                span,
            });
        }

        if self.at(TokenKind::LParen) {
            let lp = self.bump();
            let mut elems = Vec::new();
            while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                elems.push(self.parse_type()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            let rp = self.expect(TokenKind::RParen)?;
            return Ok(TypeExpr {
                kind: TypeKind::Tuple(elems),
                span: lp.span.merge(rp.span),
            });
        }

        let first = self.expect_ident()?;
        let start = first.span;
        let mut path = vec![first];
        while self.eat(TokenKind::Dot) {
            path.push(self.expect_ident()?);
        }
        let mut end = path.last().unwrap().span;
        let mut generics = Vec::new();
        if self.eat(TokenKind::Lt) {
            while !self.at(TokenKind::Gt) && !self.at(TokenKind::Eof) {
                generics.push(self.parse_type()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            end = self.expect(TokenKind::Gt)?.span;
        }
        Ok(TypeExpr {
            kind: TypeKind::Named { path, generics },
            span: start.merge(end),
        })
    }

    // ========================================================================
    // Blocks & Statements
    // ========================================================================

    fn parse_block(&mut self) -> Result<Block, ()> {
        self.enter_depth()?;
        let res = self.parse_block_inner();
        self.depth -= 1;
        res
    }

    fn parse_block_inner(&mut self) -> Result<Block, ()> {
        let lb = self.expect(TokenKind::LBrace)?;
        let mut stmts = Vec::new();
        let mut tail_expr = None;

        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            while self.eat(TokenKind::Semi) {}
            if self.at(TokenKind::RBrace) || self.at(TokenKind::Eof) {
                break;
            }

            let start_pos = self.pos;
            let stmt = match self.parse_stmt() {
                Ok(s) => s,
                Err(()) => {
                    // Guarantee forward progress even when failing at the start of a new line!
                    if self.pos == start_pos && !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
                        self.bump();
                    }
                    // Recover to next statement boundary
                    while !self.at(TokenKind::RBrace)
                        && !self.at(TokenKind::Eof)
                        && !self.has_newline_before_current()
                        && !self.at(TokenKind::Semi)
                    {
                        self.bump();
                    }
                    let _ = self.eat(TokenKind::Semi);
                    continue;
                }
            };

            let had_semi = self.eat(TokenKind::Semi);
            if !had_semi && self.at(TokenKind::RBrace) {
                if let StmtKind::Expr(e) = stmt.kind {
                    tail_expr = Some(Box::new(e));
                    break;
                }
            }
            stmts.push(stmt);
        }

        let rb = self.expect(TokenKind::RBrace)?;
        Ok(Block {
            stmts,
            tail_expr,
            span: lb.span.merge(rb.span),
        })
    }

    fn parse_stmt(&mut self) -> Result<Stmt, ()> {
        match self.current().kind {
            TokenKind::Let => self.parse_let_stmt(),
            TokenKind::Return => self.parse_return_stmt(),
            TokenKind::While => self.parse_while_stmt(),
            TokenKind::For => self.parse_for_stmt(),
            TokenKind::Break => {
                let t = self.bump();
                Ok(Stmt {
                    kind: StmtKind::Break,
                    span: t.span,
                })
            }
            TokenKind::Continue => {
                let t = self.bump();
                Ok(Stmt {
                    kind: StmtKind::Continue,
                    span: t.span,
                })
            }
            _ => {
                let expr = self.parse_expr(true)?;
                let assign_op = match self.current().kind {
                    TokenKind::Eq => Some(AssignOp::Assign),
                    TokenKind::PlusEq => Some(AssignOp::AddAssign),
                    TokenKind::MinusEq => Some(AssignOp::SubAssign),
                    TokenKind::StarEq => Some(AssignOp::MulAssign),
                    TokenKind::SlashEq => Some(AssignOp::DivAssign),
                    _ => None,
                };
                if let Some(op) = assign_op {
                    self.bump();
                    let value = self.parse_expr(true)?;
                    let span = expr.span.merge(value.span);
                    Ok(Stmt {
                        kind: StmtKind::Assign {
                            target: expr,
                            op,
                            value,
                        },
                        span,
                    })
                } else {
                    let span = expr.span;
                    Ok(Stmt {
                        kind: StmtKind::Expr(expr),
                        span,
                    })
                }
            }
        }
    }

    fn parse_let_stmt(&mut self) -> Result<Stmt, ()> {
        let kw = self.expect(TokenKind::Let)?;
        let pattern = self.parse_pattern()?;
        let ty = if self.eat(TokenKind::Colon) {
            Some(self.parse_type()?)
        } else {
            None
        };
        self.expect(TokenKind::Eq)?;
        let value = self.parse_expr(true)?;
        let span = kw.span.merge(value.span);
        Ok(Stmt {
            kind: StmtKind::Let { pattern, ty, value },
            span,
        })
    }

    fn parse_pattern(&mut self) -> Result<Pattern, ()> {
        if self.at(TokenKind::LParen) {
            let lp = self.bump();
            let mut pats = Vec::new();
            while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                pats.push(self.parse_pattern()?);
                if !self.eat(TokenKind::Comma) {
                    break;
                }
            }
            let rp = self.expect(TokenKind::RParen)?;
            Ok(Pattern::Tuple(pats, lp.span.merge(rp.span)))
        } else {
            let is_mut = self.eat(TokenKind::Mut);
            let name = self.expect_ident()?;
            Ok(Pattern::Ident { is_mut, name })
        }
    }

    fn parse_return_stmt(&mut self) -> Result<Stmt, ()> {
        let kw = self.expect(TokenKind::Return)?;
        if self.at(TokenKind::RBrace)
            || self.at(TokenKind::Semi)
            || self.at(TokenKind::Eof)
            || self.has_newline_before_current()
        {
            Ok(Stmt {
                kind: StmtKind::Return(None),
                span: kw.span,
            })
        } else {
            let val = self.parse_expr(true)?;
            let span = kw.span.merge(val.span);
            Ok(Stmt {
                kind: StmtKind::Return(Some(val)),
                span,
            })
        }
    }

    fn parse_while_stmt(&mut self) -> Result<Stmt, ()> {
        let kw = self.expect(TokenKind::While)?;
        let cond = self.parse_expr(false)?;
        let body = self.parse_block()?;
        let span = kw.span.merge(body.span);
        Ok(Stmt {
            kind: StmtKind::While { cond, body },
            span,
        })
    }

    fn parse_for_stmt(&mut self) -> Result<Stmt, ()> {
        let kw = self.expect(TokenKind::For)?;
        let binding = self.expect_ident()?;
        self.expect(TokenKind::In)?;
        let iter = self.parse_expr(false)?;
        let body = self.parse_block()?;
        let span = kw.span.merge(body.span);
        Ok(Stmt {
            kind: StmtKind::For {
                binding,
                iter,
                body,
            },
            span,
        })
    }

    // ========================================================================
    // Expressions (Pratt Precedence Climbing Parser)
    // ========================================================================

    fn parse_expr(&mut self, allow_struct_lit: bool) -> Result<Expr, ()> {
        self.parse_expr_bp(0, allow_struct_lit)
    }

    fn parse_expr_bp(&mut self, min_bp: u8, allow_struct_lit: bool) -> Result<Expr, ()> {
        self.enter_depth()?;
        let res = self.parse_expr_bp_inner(min_bp, allow_struct_lit);
        self.depth -= 1;
        res
    }

    fn parse_expr_bp_inner(&mut self, min_bp: u8, allow_struct_lit: bool) -> Result<Expr, ()> {
        let mut lhs = self.parse_prefix(allow_struct_lit)?;

        loop {
            // Postfix operators
            if self.at(TokenKind::Question) {
                let q = self.bump();
                let span = lhs.span.merge(q.span);
                lhs = Expr {
                    kind: ExprKind::Try(Box::new(lhs)),
                    span,
                };
                continue;
            }

            if self.at(TokenKind::Dot) {
                self.bump();
                let field = self.expect_ident()?;
                let span = lhs.span.merge(field.span);
                lhs = Expr {
                    kind: ExprKind::Field {
                        target: Box::new(lhs),
                        field,
                    },
                    span,
                };
                continue;
            }

            if self.at(TokenKind::LParen) && !self.has_newline_before_current() {
                self.bump();
                let mut args = Vec::new();
                while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                    let astart = self.current().span;
                    let mode = if self.eat(TokenKind::Mut) {
                        ParamMode::Mut
                    } else if self.eat(TokenKind::Take) {
                        ParamMode::Take
                    } else {
                        let _ = self.eat(TokenKind::In);
                        ParamMode::In
                    };
                    let expr = self.parse_expr(true)?;
                    let aspan = astart.merge(expr.span);
                    args.push(CallArg {
                        mode,
                        expr,
                        span: aspan,
                    });
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                let rp = self.expect(TokenKind::RParen)?;
                let span = lhs.span.merge(rp.span);
                let (callee, type_args) = match lhs.kind {
                    ExprKind::TypeApply { target, type_args } => (target, type_args),
                    _ => (Box::new(lhs), Vec::new()),
                };
                lhs = Expr {
                    kind: ExprKind::Call {
                        callee,
                        type_args,
                        args,
                    },
                    span,
                };
                continue;
            }

            if self.at(TokenKind::LBracket) && !self.has_newline_before_current() {
                self.bump();
                let index = self.parse_expr(true)?;
                let rb = self.expect(TokenKind::RBracket)?;
                let span = lhs.span.merge(rb.span);
                lhs = Expr {
                    kind: ExprKind::Index {
                        target: Box::new(lhs),
                        index: Box::new(index),
                    },
                    span,
                };
                continue;
            }

            // Unambiguous postfix generic type arguments:
            // `Pair<i64, f64> { ... }`, `Maybe<i64>.Some(99)`, `identity<i64>(42)` (zero turbofish!)
            if self.at(TokenKind::Lt)
                && !self.has_newline_before_current()
                && self.looks_like_generic_args(allow_struct_lit)
                && expr_to_ident_path(&lhs).is_some()
            {
                self.bump(); // consume `<`
                let mut type_args = Vec::new();
                while !self.at(TokenKind::Gt) && !self.at(TokenKind::Eof) {
                    type_args.push(self.parse_type()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                let gt = self.expect(TokenKind::Gt)?;
                let span = lhs.span.merge(gt.span);
                lhs = Expr {
                    kind: ExprKind::TypeApply {
                        target: Box::new(lhs),
                        type_args,
                    },
                    span,
                };
                continue;
            }

            // Struct literal on path: `User { id: 1, name: "Divo" }` or `Pair<i64, f64> { ... }`
            if allow_struct_lit
                && self.at(TokenKind::LBrace)
                && !self.has_newline_before_current()
                && self.looks_like_struct_lit()
            {
                if let Some((path, type_args)) = expr_to_ident_path_and_type_args(&lhs) {
                    lhs = self.parse_struct_lit_body(path, type_args, lhs.span)?;
                    continue;
                }
            }

            // Infix binary operators
            let Some((op, l_bp, r_bp)) = infix_binding_power(self.current().kind) else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.bump();
            let rhs = self.parse_expr_bp(r_bp, allow_struct_lit)?;
            let span = lhs.span.merge(rhs.span);
            lhs = Expr {
                kind: ExprKind::Binary {
                    left: Box::new(lhs),
                    op,
                    right: Box::new(rhs),
                },
                span,
            };
        }

        Ok(lhs)
    }

    fn looks_like_generic_args(&self, allow_struct_lit: bool) -> bool {
        if !self.at(TokenKind::Lt) {
            return false;
        }
        let mut depth = 0usize;
        let mut offset = 0usize;
        loop {
            match self.peek(offset).kind {
                TokenKind::Lt => depth += 1,
                TokenKind::Gt => {
                    if depth == 0 {
                        return false;
                    }
                    depth -= 1;
                    if depth == 0 {
                        let after = self.peek(offset + 1).kind;
                        return match after {
                            TokenKind::LParen | TokenKind::Dot => true,
                            TokenKind::LBrace => allow_struct_lit,
                            _ => false,
                        };
                    }
                }
                TokenKind::Ident
                | TokenKind::Comma
                | TokenKind::Dot
                | TokenKind::At
                | TokenKind::LParen
                | TokenKind::RParen => {}
                _ => return false,
            }
            offset += 1;
            if offset > 64 {
                return false;
            }
        }
    }

    fn looks_like_struct_lit(&self) -> bool {
        // `{}` or `{ ident : ... }`
        match (self.peek(1).kind, self.peek(2).kind) {
            (TokenKind::RBrace, _) => true,
            (TokenKind::Ident, TokenKind::Colon) => true,
            _ => false,
        }
    }

    fn parse_struct_lit_body(
        &mut self,
        path: Vec<Ident>,
        type_args: Vec<TypeExpr>,
        start: Span,
    ) -> Result<Expr, ()> {
        self.expect(TokenKind::LBrace)?;
        let mut fields = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let fname = self.expect_ident()?;
            self.expect(TokenKind::Colon)?;
            let value = self.parse_expr(true)?;
            let fspan = fname.span.merge(value.span);
            fields.push(FieldInit {
                name: fname,
                value,
                span: fspan,
            });
            if !self.eat(TokenKind::Comma) {
                break;
            }
        }
        let rb = self.expect(TokenKind::RBrace)?;
        Ok(Expr {
            kind: ExprKind::StructLit {
                path,
                type_args,
                fields,
            },
            span: start.merge(rb.span),
        })
    }

    fn parse_prefix(&mut self, allow_struct_lit: bool) -> Result<Expr, ()> {
        let tok = self.current();
        match tok.kind {
            TokenKind::Int => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Int(self.text(tok).to_string()),
                    span: tok.span,
                })
            }
            TokenKind::Float => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Float(self.text(tok).to_string()),
                    span: tok.span,
                })
            }
            TokenKind::String => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::String(self.text(tok).to_string()),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Bool(true),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Bool(false),
                    span: tok.span,
                })
            }
            TokenKind::Ident => {
                if self.text(tok) == "asm" && self.peek(1).kind == TokenKind::Bang {
                    let asm_tok = self.bump(); // consume `asm`
                    self.bump(); // consume `!`
                    self.expect(TokenKind::LParen)?;
                    let str_tok = self.expect(TokenKind::String)?;
                    let template = unquote_string_literal(self.text(str_tok));
                    let rp = self.expect(TokenKind::RParen)?;
                    let span = asm_tok.span.merge(rp.span);
                    return Ok(Expr {
                        kind: ExprKind::InlineAsm { template },
                        span,
                    });
                }
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Ident(self.text(tok).to_string()),
                    span: tok.span,
                })
            }
            TokenKind::Minus => {
                self.bump();
                let inner = self.parse_expr_bp(13, allow_struct_lit)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Neg,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::Bang => {
                self.bump();
                let inner = self.parse_expr_bp(13, allow_struct_lit)?;
                let span = tok.span.merge(inner.span);
                Ok(Expr {
                    kind: ExprKind::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(inner),
                    },
                    span,
                })
            }
            TokenKind::At => {
                self.bump();
                let region = self.expect_ident()?;
                let expr = self.parse_expr_bp(13, allow_struct_lit)?;
                let span = tok.span.merge(expr.span);
                Ok(Expr {
                    kind: ExprKind::RegionAlloc {
                        region,
                        expr: Box::new(expr),
                    },
                    span,
                })
            }
            TokenKind::Region => {
                self.bump();
                let name = self.expect_ident()?;
                let body = self.parse_block()?;
                let span = tok.span.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Region { name, body },
                    span,
                })
            }
            TokenKind::Unsafe => {
                self.bump();
                let body = self.parse_block()?;
                let span = tok.span.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Unsafe(body),
                    span,
                })
            }
            TokenKind::Scope => {
                self.bump();
                self.expect(TokenKind::Pipe)?;
                let handle = self.expect_ident()?;
                self.expect(TokenKind::Pipe)?;
                let body = self.parse_block()?;
                let span = tok.span.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Scope { handle, body },
                    span,
                })
            }
            TokenKind::Shared => {
                self.bump();
                Ok(Expr {
                    kind: ExprKind::Ident("shared".to_string()),
                    span: tok.span,
                })
            }
            TokenKind::OrOr => {
                // Zero-arg closure: `|| expr`
                self.bump();
                let body = self.parse_expr(true)?;
                let span = tok.span.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Closure {
                        params: Vec::new(),
                        body: Box::new(body),
                    },
                    span,
                })
            }
            TokenKind::Pipe => {
                // Parameterized closure: `|x, y| expr`
                self.bump();
                let mut params = Vec::new();
                while !self.at(TokenKind::Pipe) && !self.at(TokenKind::Eof) {
                    params.push(self.expect_ident()?);
                    if !self.eat(TokenKind::Comma) {
                        break;
                    }
                }
                self.expect(TokenKind::Pipe)?;
                let body = self.parse_expr(true)?;
                let span = tok.span.merge(body.span);
                Ok(Expr {
                    kind: ExprKind::Closure {
                        params,
                        body: Box::new(body),
                    },
                    span,
                })
            }
            TokenKind::If => self.parse_if_expr(),
            TokenKind::Match => self.parse_match_expr(),
            TokenKind::LBrace => {
                let b = self.parse_block()?;
                let span = b.span;
                Ok(Expr {
                    kind: ExprKind::Block(b),
                    span,
                })
            }
            TokenKind::LParen => {
                self.bump();
                if self.eat(TokenKind::RParen) {
                    return Ok(Expr {
                        kind: ExprKind::Tuple(Vec::new()),
                        span: tok.span.merge(self.previous().span),
                    });
                }
                let first = self.parse_expr(true)?;
                if self.eat(TokenKind::Comma) {
                    let mut elems = vec![first];
                    while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                        elems.push(self.parse_expr(true)?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    let rp = self.expect(TokenKind::RParen)?;
                    Ok(Expr {
                        kind: ExprKind::Tuple(elems),
                        span: tok.span.merge(rp.span),
                    })
                } else {
                    self.expect(TokenKind::RParen)?;
                    Ok(first)
                }
            }
            _ => {
                self.diagnostics.push(Diagnostic::error(
                    "E0102",
                    format!("expected expression, found {}", tok.kind.describe()),
                    tok.span,
                ));
                Err(())
            }
        }
    }

    fn parse_if_expr(&mut self) -> Result<Expr, ()> {
        let kw = self.expect(TokenKind::If)?;
        let cond = self.parse_expr(false)?;
        let then_block = self.parse_block()?;
        let mut end = then_block.span;
        let else_branch = if self.eat(TokenKind::Else) {
            let el = if self.at(TokenKind::If) {
                self.parse_if_expr()?
            } else {
                let b = self.parse_block()?;
                let s = b.span;
                Expr {
                    kind: ExprKind::Block(b),
                    span: s,
                }
            };
            end = el.span;
            Some(Box::new(el))
        } else {
            None
        };
        Ok(Expr {
            kind: ExprKind::If {
                cond: Box::new(cond),
                then_block,
                else_branch,
            },
            span: kw.span.merge(end),
        })
    }

    fn parse_match_expr(&mut self) -> Result<Expr, ()> {
        let kw = self.expect(TokenKind::Match)?;
        let scrutinee = self.parse_expr(false)?;
        self.expect(TokenKind::LBrace)?;

        let mut arms = Vec::new();
        while !self.at(TokenKind::RBrace) && !self.at(TokenKind::Eof) {
            let pattern = self.parse_match_pattern()?;
            let pat_span = match &pattern {
                MatchPattern::Wildcard(s)
                | MatchPattern::Int(_, s)
                | MatchPattern::Bool(_, s)
                | MatchPattern::Variant { span: s, .. } => *s,
            };
            self.expect(TokenKind::FatArrow)?;
            let body = self.parse_expr(true)?;
            let arm_span = pat_span.merge(body.span);
            arms.push(MatchArm {
                pattern,
                body,
                span: arm_span,
            });
            let _ = self.eat(TokenKind::Comma);
            let _ = self.eat(TokenKind::Semi);
        }

        let rb = self.expect(TokenKind::RBrace)?;
        Ok(Expr {
            kind: ExprKind::Match {
                scrutinee: Box::new(scrutinee),
                arms,
            },
            span: kw.span.merge(rb.span),
        })
    }

    fn parse_match_pattern(&mut self) -> Result<MatchPattern, ()> {
        let tok = self.current();
        match tok.kind {
            TokenKind::Int => {
                self.bump();
                Ok(MatchPattern::Int(self.text(tok).to_string(), tok.span))
            }
            TokenKind::Minus => {
                let minus = self.bump();
                let num = self.expect(TokenKind::Int)?;
                Ok(MatchPattern::Int(
                    format!("-{}", self.text(num)),
                    minus.span.merge(num.span),
                ))
            }
            TokenKind::True => {
                self.bump();
                Ok(MatchPattern::Bool(true, tok.span))
            }
            TokenKind::False => {
                self.bump();
                Ok(MatchPattern::Bool(false, tok.span))
            }
            TokenKind::Ident => {
                let first = self.expect_ident()?;
                if first.name == "_" {
                    return Ok(MatchPattern::Wildcard(first.span));
                }
                let start = first.span;
                let mut path = vec![first];
                while self.eat(TokenKind::Dot) {
                    path.push(self.expect_ident()?);
                }
                let mut end = path.last().unwrap().span;
                let mut bindings = Vec::new();
                if self.eat(TokenKind::LParen) {
                    while !self.at(TokenKind::RParen) && !self.at(TokenKind::Eof) {
                        bindings.push(self.expect_ident()?);
                        if !self.eat(TokenKind::Comma) {
                            break;
                        }
                    }
                    end = self.expect(TokenKind::RParen)?.span;
                }
                Ok(MatchPattern::Variant {
                    path,
                    bindings,
                    span: start.merge(end),
                })
            }
            _ => {
                self.diagnostics.push(Diagnostic::error(
                    "E0103",
                    format!("expected match pattern, found {}", tok.kind.describe()),
                    tok.span,
                ));
                Err(())
            }
        }
    }
}

fn infix_binding_power(kind: TokenKind) -> Option<(BinaryOp, u8, u8)> {
    let res = match kind {
        TokenKind::OrOr => (BinaryOp::Or, 1, 2),
        TokenKind::AndAnd => (BinaryOp::And, 3, 4),
        TokenKind::EqEq => (BinaryOp::Eq, 5, 6),
        TokenKind::BangEq => (BinaryOp::Neq, 5, 6),
        TokenKind::Lt => (BinaryOp::Lt, 7, 8),
        TokenKind::LtEq => (BinaryOp::Lte, 7, 8),
        TokenKind::Gt => (BinaryOp::Gt, 7, 8),
        TokenKind::GtEq => (BinaryOp::Gte, 7, 8),
        TokenKind::DotDot => (BinaryOp::Range, 8, 9),
        TokenKind::Plus => (BinaryOp::Add, 9, 10),
        TokenKind::Minus => (BinaryOp::Sub, 9, 10),
        TokenKind::Star => (BinaryOp::Mul, 11, 12),
        TokenKind::Slash => (BinaryOp::Div, 11, 12),
        TokenKind::Percent => (BinaryOp::Rem, 11, 12),
        _ => return None,
    };
    Some(res)
}

fn expr_to_ident_path_and_type_args(expr: &Expr) -> Option<(Vec<Ident>, Vec<TypeExpr>)> {
    match &expr.kind {
        ExprKind::TypeApply { target, type_args } => {
            let path = expr_to_ident_path(target)?;
            Some((path, type_args.clone()))
        }
        _ => expr_to_ident_path(expr).map(|p| (p, Vec::new())),
    }
}

fn expr_to_ident_path(expr: &Expr) -> Option<Vec<Ident>> {
    match &expr.kind {
        ExprKind::Ident(name) => Some(vec![Ident {
            name: name.clone(),
            span: expr.span,
        }]),
        ExprKind::Field { target, field } => {
            let mut path = expr_to_ident_path(target)?;
            path.push(field.clone());
            Some(path)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use divc_lexer::lex;

    #[test]
    fn parse_precedence_correctly() {
        let src = "fn main() -> i64 { 1 + 2 * 3 }";
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty());
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);

        let Item::Function(f) = &parsed.program.items[0] else {
            panic!("expected fn");
        };
        let tail = f.body.tail_expr.as_ref().expect("tail expr");
        match &tail.kind {
            ExprKind::Binary { op, right, .. } => {
                assert_eq!(*op, BinaryOp::Add);
                assert!(matches!(
                    right.kind,
                    ExprKind::Binary {
                        op: BinaryOp::Mul,
                        ..
                    }
                ));
            }
            _ => panic!("expected binary add"),
        }
    }

    #[test]
    fn parse_full_div_http_and_soa_features() {
        let src = r#"
            import std.http

            soa struct FastAccount {
                id: u64,
                balance: f64,
                active: bool,
            }

            @export(python, node)
            pub fn handle(req: http.Request, mut res: http.Response) -> Result<void, Error> {
                region req_arena {
                    let (u, orders) = scope |s| {
                        let t1 = s.spawn(|| fetch_user(req.id))
                        let t2 = s.spawn(|| fetch_orders(req.id))
                        (t1.join()?, t2.join()?)
                    }
                    let summary = @req_arena Summary { total: u.score + 1.0 }
                    res.json(200, summary)
                }
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 3);
    }

    #[test]
    fn parse_enum_and_match_expressions() {
        let src = r#"
            enum Shape {
                Point,
                Circle(f64),
                Rect(f64, f64),
            }

            fn area(s: Shape) -> f64 {
                match s {
                    Shape.Point => 0.0,
                    Shape.Circle(r) => 3.14 * r * r,
                    Shape.Rect(w, h) => w * h,
                }
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 2);
        assert!(matches!(parsed.program.items[0], Item::Enum(_)));
    }

    #[test]
    fn parse_test_declarations() {
        let src = r#"
            fn add(a: i64, b: i64) -> i64 { a + b }

            test "basic addition works" {
                assert(add(2, 3) == 5)
                assert(add(-1, 1) == 0, "negative plus positive")
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 2);
        match &parsed.program.items[1] {
            Item::Test(t) => assert_eq!(t.name, "basic addition works"),
            other => panic!("expected Item::Test, got {:?}", other),
        }
    }

    #[test]
    fn parse_generics_interfaces_and_impls() {
        let src = r#"
            interface Measurable {
                fn score(self) -> f64
            }

            struct Pair<A, B> {
                first: A,
                second: B,
            }

            enum Maybe<T> {
                None,
                Some(T),
            }

            impl Measurable for Pair<i64, f64> {
                fn score(self) -> f64 {
                    return self.second
                }
            }

            fn higher<T: Measurable>(a: T, b: T) -> f64 {
                if a.score() < b.score() {
                    return b.score()
                }
                let p = Pair<i64, f64> { first: 1, second: 2.5 }
                let m = Maybe<i64>.Some(p.first)
                return a.score()
            }
        "#;
        let lexed = lex(src);
        assert!(lexed.diagnostics.is_empty(), "{:?}", lexed.diagnostics);
        let parsed = parse(src, &lexed.tokens);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        assert_eq!(parsed.program.items.len(), 5);
        assert!(matches!(parsed.program.items[0], Item::Interface(_)));
        assert!(matches!(parsed.program.items[3], Item::Impl(_)));
    }

    #[test]
    fn recovery_never_infinite_loops_on_malformed_sync_tokens_or_deep_nesting() {
        // Regression lock for real OOM/infinite-loop bugs caught by divc_fuzz Campaign 1!
        let cases = [
            "@export() @() pub fn 123() {}",
            "fn f() {\n    =\n    +\n    )\n}",
            &format!("fn deep() {{ let x = {}1{} }}", "(".repeat(250), ")".repeat(250)),
            "fn a() { { { { { { { { { {",
        ];
        for src in cases {
            let lexed = lex(src);
            let parsed = parse(src, &lexed.tokens);
            assert!(!parsed.diagnostics.is_empty(), "expected syntax error for `{src}`");
        }
    }
}

fn unquote_string_literal(raw: &str) -> String {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}
