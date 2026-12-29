pub mod ast;

use crate::lexer::{Token, Tok};
use ast::*;

/// Максимальна глибина вкладення AST. Парсер, typechecker, компілятор і форматер рекурсивні,
/// тож без ліміту `((((…` чи `1+1+1+…` на сотні тисяч рівнів переповнює стек і аварійно
/// завершує процес (`stack overflow, aborting`). Рахується сумарно: вкладені дужки/блоки/типи/
/// патерни + довжина ланцюжків операторів, що зараз розбираються.
pub const MAX_AST_DEPTH: usize = 2000;

pub struct Parser {
    tokens: Vec<Tok>,
    pos:    usize,
    depth:  usize,
    /// Імена `const` верхнього рівня (замінюються викликом нульарної функції).
    consts: std::collections::HashSet<String>,
}

#[derive(Debug)]
pub struct ParseError {
    pub message: String,
    pub line:    usize,
    pub col:     usize,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Синтаксична помилка на {}:{}: {}", self.line, self.col, self.message)
    }
}

type PR<T> = Result<T, ParseError>;

impl Parser {
    pub fn new(tokens: Vec<Tok>) -> Self {
        Parser { tokens, pos: 0, depth: 0, consts: Default::default() }
    }

    // --- утиліти ---

    fn too_deep(&self) -> ParseError {
        self.error(format!("Надто глибоке вкладення (понад {} рівнів)", MAX_AST_DEPTH))
    }

    /// Збільшує глибину на 1 (для ланцюжків `a + b + c …`, де кожен крок — новий рівень AST).
    fn bump_chain(&mut self) -> PR<()> {
        self.depth += 1;
        if self.depth > MAX_AST_DEPTH { Err(self.too_deep()) } else { Ok(()) }
    }

    /// Виконує рекурсивний розбір на рівень глибше; глибина відновлюється в будь-якому разі.
    fn nested<T>(&mut self, f: impl FnOnce(&mut Self) -> PR<T>) -> PR<T> {
        if self.depth >= MAX_AST_DEPTH { return Err(self.too_deep()); }
        let saved = self.depth;
        self.depth = saved + 1;
        let r = f(self);
        self.depth = saved;
        r
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos].kind
    }

    fn peek_at(&self, n: usize) -> Option<&Token> {
        self.tokens.get(self.pos + n).map(|t| &t.kind)
    }

    fn peek_tok(&self) -> &Tok {
        &self.tokens[self.pos]
    }

    fn span(&self) -> Span {
        let s = &self.tokens[self.pos].span;
        Span { line: s.line, col: s.col }
    }

    fn advance(&mut self) -> &Token {
        let tok = &self.tokens[self.pos];
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        &tok.kind
    }

    fn expect(&mut self, expected: &Token) -> PR<()> {
        if self.peek() == expected {
            self.advance();
            Ok(())
        } else {
            let s = self.peek_tok();
            Err(ParseError {
                message: format!("Очікувалось {:?}, отримано {:?}", expected, self.peek()),
                line: s.span.line,
                col:  s.span.col,
            })
        }
    }

    fn expect_ident(&mut self) -> PR<String> {
        if let Token::Ident(name) = self.peek().clone() {
            self.advance();
            Ok(name)
        } else {
            let s = self.peek_tok();
            Err(ParseError {
                message: format!("Очікувався ідентифікатор, отримано {:?}", self.peek()),
                line: s.span.line,
                col:  s.span.col,
            })
        }
    }

    fn check(&self, tok: &Token) -> bool {
        self.peek() == tok
    }

    fn eat(&mut self, tok: &Token) -> bool {
        if self.peek() == tok {
            self.advance();
            true
        } else {
            false
        }
    }

    fn error(&self, msg: impl Into<String>) -> ParseError {
        let s = self.peek_tok();
        ParseError { message: msg.into(), line: s.span.line, col: s.span.col }
    }

    // --- точка входу ---

    pub fn parse_program(&mut self) -> PR<Program> {
        let mut items = Vec::new();
        // Попереднє сканування: `const ІМ'Я` на верхньому рівні.
        let mut d = 0i32;
        for i in 0..self.tokens.len() {
            match &self.tokens[i].kind {
                Token::LBrace => d += 1,
                Token::RBrace => d -= 1,
                Token::Const if d == 0 => {
                    if let Some(Tok { kind: Token::Ident(n), .. }) = self.tokens.get(i + 1) {
                        self.consts.insert(n.clone());
                    }
                }
                _ => {}
            }
        }
        while !self.check(&Token::Eof) {
            items.push(self.parse_item()?);
        }
        Ok(Program { items })
    }

    fn parse_item(&mut self) -> PR<Item> {
        match self.peek().clone() {
            Token::Import   => Ok(Item::Import(self.parse_import()?)),
            Token::Struct   => Ok(Item::Struct(self.parse_struct(false)?)),
            Token::Enum     => Ok(Item::Enum(self.parse_enum()?)),
            Token::Interface => Ok(Item::Interface(self.parse_interface()?)),
            Token::Const    => {
                // const ІМ'Я: Тип = вираз  ->  fn ІМ'Я() -> Тип { return вираз }
                let span = self.span();
                self.advance();
                let name = self.expect_ident()?;
                if !self.eat(&Token::Colon) {
                    return Err(self.error(format!("const '{}' на верхньому рівні потребує тип: const {}: Number = …", name, name)));
                }
                let return_type = self.parse_type_expr()?;
                self.expect(&Token::Assign)?;
                let value = self.parse_expr()?;
                let end_line = self.span().line;
                Ok(Item::Fn(FnDecl {
                    is_private: false, is_resilient: false, name, method_of: None,
                    type_params: vec![], params: vec![], return_type, modifiers: vec![],
                    body: vec![Stmt::Return { value: value, span: span.clone() }],
                    span, end_line,
                }))
            }
            Token::Private  => {
                self.advance();
                match self.peek().clone() {
                    Token::Struct => Ok(Item::Struct(self.parse_struct(true)?)),
                    Token::Fn     => {
                        self.advance(); // споживаємо `fn`, як в гілках `fn`/`resilient fn`
                        Ok(Item::Fn(self.parse_fn(true, false)?))
                    }
                    _ => Err(self.error("після 'private' очікується 'fn' або 'struct'")),
                }
            }
            Token::Resilient => {
                self.advance();
                self.expect(&Token::Fn)?;
                Ok(Item::Fn(self.parse_fn(false, true)?))
            }
            Token::Fn => {
                self.advance();
                Ok(Item::Fn(self.parse_fn(false, false)?))
            }
            // `test "назва" { … }` — блок тесту; внутрішньо це fn з іменем `test "назва"`.
            Token::Ident(ref w) if w == "test"
                && matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(Token::StringLit(_))) =>
            {
                let span = self.span();
                self.advance();
                let title = match self.peek().clone() { Token::StringLit(t) => t, _ => unreachable!() };
                self.advance();
                if !matches!(self.peek(), Token::LBrace) {
                    return Err(self.error("після назви тесту очікується '{'"));
                }
                self.advance();
                let body = self.parse_block()?;
                let end_line = self.span().line;
                self.expect(&Token::RBrace)?;
                Ok(Item::Fn(FnDecl {
                    is_private: false, is_resilient: false,
                    name: format!("test \"{}\"", title), method_of: None,
                    type_params: vec![], params: vec![],
                    return_type: TypeExpr::Simple("Nil".to_string()),
                    modifiers: vec![], body, span, end_line,
                }))
            }
            _ => Err(self.error(format!("Неочікуваний токен {:?} на рівні програми", self.peek()))),
        }
    }

    // --- import ---

    fn parse_import(&mut self) -> PR<ImportDecl> {
        let span = self.span();
        self.expect(&Token::Import)?;
        if let Token::StringLit(path) = self.peek().clone() {
            self.advance();
            let mut alias = None;
            if matches!(self.peek(), Token::Ident(s) if s == "as") {
                self.advance();
                alias = Some(self.expect_ident()?);
            }
            Ok(ImportDecl { path, alias, span })
        } else {
            Err(self.error("після 'import' очікується рядковий шлях"))
        }
    }

    // --- struct ---

    fn parse_struct(&mut self, is_private: bool) -> PR<StructDecl> {
        let span = self.span();
        self.expect(&Token::Struct)?;
        let name = self.expect_ident()?;
        let type_params = self.parse_type_params()?;
        self.expect(&Token::LBrace)?;
        let mut fields = Vec::new();
        while !self.check(&Token::RBrace) {
            let fspan = self.span();
            let fname = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let ty = self.parse_type_expr()?;
            fields.push(StructField { name: fname, ty, span: fspan });
            self.eat(&Token::Comma);
        }
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;
        Ok(StructDecl { is_private, name, type_params, fields, span, end_line })
    }

    // --- interface ---

    fn parse_interface(&mut self) -> PR<InterfaceDecl> {
        let span = self.span();
        self.expect(&Token::Interface)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut methods = Vec::new();
        while !self.check(&Token::RBrace) {
            let mspan = self.span();
            self.expect(&Token::Fn)?;
            let mname = self.expect_ident()?;
            self.expect(&Token::LParen)?;
            match self.peek().clone() {
                Token::Ident(s) if s == "self" => { self.advance(); self.eat(&Token::Comma); }
                _ => return Err(self.error(format!("метод інтерфейсу '{}.{}' має починатися з `self`", name, mname))),
            }
            let params = self.parse_params()?;
            self.expect(&Token::RParen)?;
            self.expect(&Token::Arrow)?;
            let return_type = self.parse_type_expr()?;
            methods.push(MethodSig { name: mname, params, return_type, span: mspan });
        }
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;
        Ok(InterfaceDecl { name, methods, span, end_line })
    }

    // --- enum ---

    fn parse_enum(&mut self) -> PR<EnumDecl> {
        let span = self.span();
        self.expect(&Token::Enum)?;
        let name = self.expect_ident()?;
        self.expect(&Token::LBrace)?;
        let mut variants = Vec::new();
        let mut variant_lines = Vec::new();
        let mut payloads = Vec::new();
        while !self.check(&Token::RBrace) {
            variant_lines.push(self.span().line);
            variants.push(self.expect_ident()?);
            let mut tys = Vec::new();
            if self.eat(&Token::LParen) {
                while !self.check(&Token::RParen) {
                    tys.push(self.parse_type_expr()?);
                    if !self.eat(&Token::Comma) { break; }
                }
                self.expect(&Token::RParen)?;
                if tys.is_empty() {
                    return Err(self.error("варіант enum з дужками має містити хоча б один тип"));
                }
            }
            payloads.push(tys);
            self.eat(&Token::Comma);
        }
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;
        Ok(EnumDecl { name, variants, payloads, variant_lines, span, end_line })
    }

    // --- fn ---

    fn parse_fn(&mut self, is_private: bool, is_resilient: bool) -> PR<FnDecl> {
        let span = self.span();
        let name = self.expect_ident()?;

        // fn Point.distance — метод
        let method_of = if self.eat(&Token::Dot) {
            let method_name = self.expect_ident()?;
            let struct_name = name.clone();
            // переносимо ім'я: struct_name + "." + method_name
            return self.parse_fn_rest(
                is_private, is_resilient,
                format!("{}.{}", struct_name, method_name),
                Some(struct_name),
                span,
            );
        } else {
            None
        };

        self.parse_fn_rest(is_private, is_resilient, name, method_of, span)
    }

    fn parse_fn_rest(
        &mut self,
        is_private: bool,
        is_resilient: bool,
        name: String,
        method_of: Option<String>,
        span: Span,
    ) -> PR<FnDecl> {
        let type_params = self.parse_type_params()?;
        self.expect(&Token::LParen)?;
        let params = self.parse_params()?;
        self.expect(&Token::RParen)?;
        let return_type = if self.eat(&Token::Arrow) {
            self.parse_type_expr()?
        } else {
            TypeExpr::Simple("Nil".to_string())
        };

        // Модифікатори стійкості
        let mut modifiers = Vec::new();
        while self.is_modifier_start() {
            modifiers.push(self.parse_modifier()?);
        }

        self.expect(&Token::LBrace)?;
        let body = self.parse_block()?;
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;

        Ok(FnDecl {
            is_private, is_resilient, name, method_of,
            type_params, params, return_type, modifiers, body, span, end_line,
        })
    }

    fn is_modifier_start(&self) -> bool {
        matches!(self.peek(),
            Token::Deadline | Token::RetryBudget | Token::Retries |
            Token::Fallback | Token::Timeout | Token::CircuitBreaker |
            Token::Idempotent | Token::Cache | Token::EmergencyFallback |
            Token::RateLimit | Token::Bulkhead | Token::Hedging |
            Token::Durable | Token::Traced | Token::Budget
        ) || matches!(self.peek(), Token::Ident(n) if matches!(n.as_str(),
            "deadline" | "retryBudget" | "retries" | "fallback" | "timeout" |
            "circuitBreaker" | "idempotent" | "cache" | "emergencyFallback" |
            "rateLimit" | "bulkhead" | "hedging" | "durable" | "traced" | "budget"
        ))
    }

    fn parse_modifier(&mut self) -> PR<Modifier> {
        // Нормалізуємо токен — Ident("deadline") або Token::Deadline однакові
        let name = match self.peek().clone() {
            Token::Ident(n) => { self.advance(); n }
            Token::Deadline        => { self.advance(); "deadline".to_string() }
            Token::RetryBudget     => { self.advance(); "retryBudget".to_string() }
            Token::Retries         => { self.advance(); "retries".to_string() }
            Token::Fallback        => { self.advance(); "fallback".to_string() }
            Token::Timeout         => { self.advance(); "timeout".to_string() }
            Token::CircuitBreaker  => { self.advance(); "circuitBreaker".to_string() }
            Token::Idempotent      => { self.advance(); "idempotent".to_string() }
            Token::Cache           => { self.advance(); "cache".to_string() }
            Token::EmergencyFallback => { self.advance(); "emergencyFallback".to_string() }
            Token::RateLimit       => { self.advance(); "rateLimit".to_string() }
            Token::Bulkhead        => { self.advance(); "bulkhead".to_string() }
            Token::Hedging         => { self.advance(); "hedging".to_string() }
            Token::Durable         => { self.advance(); return Ok(Modifier::Durable) }
            Token::Traced          => { self.advance(); return Ok(Modifier::Traced) }
            Token::Budget          => { self.advance(); "budget".to_string() }
            _ => return Err(self.error("Очікувався модифікатор")),
        };

        // durable і traced без дужок
        if name == "durable" { return Ok(Modifier::Durable); }
        if name == "traced"  { return Ok(Modifier::Traced); }

        self.expect(&Token::LParen)?;
        let m = match name.as_str() {
            "deadline" => Modifier::Deadline(self.parse_duration()?),
            "retryBudget" => Modifier::RetryBudget(self.expect_u32()?),
            "retries"     => Modifier::Retries(self.expect_u32()?),
            "fallback"    => Modifier::Fallback(Box::new(self.parse_expr()?)),
            "timeout"     => Modifier::Timeout(self.parse_duration()?),
            "circuitBreaker" => {
                self.expect_named("failThreshold")?;
                let ft = self.expect_u32()?;
                self.expect(&Token::Comma)?;
                self.expect_named("cooldown")?;
                let cd = self.parse_duration()?;
                Modifier::CircuitBreaker { fail_threshold: ft, cooldown: cd }
            }
            "idempotent" => {
                self.expect_named("key")?;
                Modifier::Idempotent { key: Box::new(self.parse_expr()?) }
            }
            "cache" => {
                self.expect_named("ttl")?;
                Modifier::Cache { ttl: self.parse_duration()? }
            }
            "emergencyFallback" => Modifier::EmergencyFallback(Box::new(self.parse_expr()?)),
            "rateLimit" => {
                let n = self.expect_u32()?;
                self.expect(&Token::Comma)?;
                self.expect_named("per")?;
                let per = self.parse_duration()?;
                Modifier::RateLimit { n, per }
            }
            "bulkhead" => {
                self.expect_named("maxConcurrent")?;
                Modifier::Bulkhead { max_concurrent: self.expect_u32()? }
            }
            "hedging" => {
                self.expect_named("after")?;
                Modifier::Hedging { after: self.parse_duration()? }
            }
            "budget" => {
                let mut tokens_val = None;
                let mut cost_val   = None;
                while !self.check(&Token::RParen) {
                    let key = self.expect_ident()?;
                    // Раніше невідомі імена мовчки ігнорувались: `budget(tokens: 100, cst: 2)`
                    // (опечатка) просто втрачав ліміт вартості без жодного попередження
                    // (знайдено нічним фазингом).
                    if key != "tokens" && key != "cost" {
                        return Err(self.error(format!(
                            "Невідомий параметр '{}' у budget (очікується 'tokens' або 'cost')", key)));
                    }
                    self.expect(&Token::Colon)?;
                    let v = self.expect_number()?;
                    match key.as_str() {
                        "tokens" => tokens_val = Some(v),
                        _        => cost_val   = Some(v),
                    }
                    self.eat(&Token::Comma);
                }
                Modifier::Budget { tokens: tokens_val, cost: cost_val }
            }
            _ => return Err(self.error(format!("Невідомий модифікатор '{}'", name))),
        };
        self.expect(&Token::RParen)?;
        Ok(m)
    }

    fn expect_named(&mut self, name: &str) -> PR<()> {
        let ident = self.expect_ident()?;
        if ident != name {
            return Err(self.error(format!("Очікувався параметр '{}'", name)));
        }
        self.expect(&Token::Colon)
    }

    fn expect_u32(&mut self) -> PR<u32> {
        if let Token::Number(n) = self.peek().clone() {
            // Раніше `n as u32` мовчки давало: 0.5 -> 0, -3 -> 0, 1e20 -> u32::MAX
            // (`retries(-3)` означало «без повторів», а форматер друкував `retries(0)`).
            if n.fract() != 0.0 || n < 0.0 || n > u32::MAX as f64 {
                return Err(self.error(format!(
                    "Очікувалось невід'ємне ціле число (0..={}), отримано {}", u32::MAX, n)));
            }
            self.advance();
            Ok(n as u32)
        } else {
            Err(self.error("Очікувалось ціле число"))
        }
    }

    fn expect_number(&mut self) -> PR<f64> {
        if let Token::Number(n) = self.peek().clone() {
            self.advance();
            Ok(n)
        } else {
            Err(self.error("Очікувалось число"))
        }
    }

    fn parse_duration(&mut self) -> PR<Duration> {
        let value = self.expect_number()?;
        if !value.is_finite() || value < 0.0 {
            return Err(self.error(format!("Тривалість не може бути від'ємною чи нескінченною, отримано {}", value)));
        }
        let unit = match self.peek().clone() {
            Token::Ident(u) => {
                self.advance();
                match u.as_str() {
                    "ms" => TimeUnit::Ms,
                    "s"  => TimeUnit::S,
                    "m"  => TimeUnit::M,
                    _ => return Err(self.error(format!("Невідома одиниця часу '{}'", u))),
                }
            }
            _ => return Err(self.error("Очікувалась одиниця часу: ms, s, m")),
        };
        Ok(Duration { value, unit })
    }

    // --- type params <T, U> ---

    fn parse_type_params(&mut self) -> PR<Vec<String>> {
        if !self.check(&Token::Lt) {
            return Ok(vec![]);
        }
        self.advance();
        let mut params = Vec::new();
        while !self.check(&Token::Gt) {
            params.push(self.expect_ident()?);
            self.eat(&Token::Comma);
        }
        self.expect(&Token::Gt)?;
        Ok(params)
    }

    // --- params ---

    fn parse_params(&mut self) -> PR<Vec<Param>> {
        let mut params = Vec::new();
        while !self.check(&Token::RParen) {
            let span = self.span();
            let name = self.expect_ident()?;
            self.expect(&Token::Colon)?;
            let ty = self.parse_type_expr()?;
            params.push(Param { name, ty, span });
            self.eat(&Token::Comma);
        }
        Ok(params)
    }

    // --- type expr ---

    fn parse_type_expr(&mut self) -> PR<TypeExpr> {
        self.nested(|p| p.parse_type_expr_inner())
    }

    fn parse_type_expr_inner(&mut self) -> PR<TypeExpr> {
        let mut name = self.expect_ident()?;
        // `alias.Type` (тип з простору імен модуля); у виконанні це вже `alias::Type`.
        if self.check(&Token::Dot) && matches!(self.peek_at(1), Some(Token::Ident(_))) {
            self.advance();
            name = format!("{}.{}", name, self.expect_ident()?);
        }
        // Тип функції: Fn(A, B) -> R
        if name == "Fn" && self.check(&Token::LParen) {
            self.advance();
            let mut params = Vec::new();
            while !self.check(&Token::RParen) {
                params.push(self.parse_type_expr()?);
                if !self.eat(&Token::Comma) { break; }
            }
            self.expect(&Token::RParen)?;
            let ret = if self.eat(&Token::Arrow) { Some(Box::new(self.parse_type_expr()?)) } else { None };
            return Ok(TypeExpr::Func(params, ret));
        }
        if self.check(&Token::Lt) {
            self.advance();
            let mut args = Vec::new();
            while !self.check(&Token::Gt) {
                args.push(self.parse_type_expr()?);
                self.eat(&Token::Comma);
            }
            self.expect(&Token::Gt)?;
            Ok(TypeExpr::Generic(name, args))
        } else {
            Ok(TypeExpr::Simple(name))
        }
    }

    // --- block ---

    fn parse_block(&mut self) -> PR<Block> {
        self.nested(|p| p.parse_block_inner())
    }

    fn parse_block_inner(&mut self) -> PR<Block> {
        let mut stmts = Vec::new();
        while !self.check(&Token::RBrace) && !self.check(&Token::Eof) {
            stmts.push(self.parse_stmt()?);
        }
        Ok(stmts)
    }

    // --- stmt ---

    fn parse_stmt(&mut self) -> PR<Stmt> {
        self.nested(|p| p.parse_stmt_inner())
    }

    fn parse_stmt_inner(&mut self) -> PR<Stmt> {
        match self.peek().clone() {
            Token::Let | Token::Const => self.parse_let(),
            Token::Return => self.parse_return(),
            Token::Break    => { let span = self.span(); self.advance(); Ok(Stmt::Break { span }) }
            Token::Continue => { let span = self.span(); self.advance(); Ok(Stmt::Continue { span }) }
            Token::If     => self.parse_if(),
            Token::While  => self.parse_while(),
            Token::For    => self.parse_for(),
            _             => self.parse_expr_or_assign(),
        }
    }

    fn parse_let(&mut self) -> PR<Stmt> {
        let span = self.span();
        let constant = self.check(&Token::Const);
        if constant { self.advance(); } else { self.expect(&Token::Let)?; }
        let name = self.expect_ident()?;
        let ty = if self.eat(&Token::Colon) { Some(self.parse_type_expr()?) } else { None };
        self.expect(&Token::Assign)?;
        let value = self.parse_expr()?;
        Ok(Stmt::Let { name, ty, value, span, constant })
    }

    fn parse_return(&mut self) -> PR<Stmt> {
        let span = self.span();
        self.expect(&Token::Return)?;
        // `return` без значення (перед `}`) повертає nil
        if self.check(&Token::RBrace) {
            return Ok(Stmt::Return { value: Expr::Ident("nil".to_string(), span.clone()), span });
        }
        let value = self.parse_expr()?;
        Ok(Stmt::Return { value, span })
    }

    fn parse_if(&mut self) -> PR<Stmt> {
        let span = self.span();
        self.expect(&Token::If)?;
        self.expect(&Token::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.expect(&Token::LBrace)?;
        let then_body = self.parse_block()?;
        let then_end = self.span().line;
        self.expect(&Token::RBrace)?;
        let mut end_line = then_end;
        let else_body = if self.check(&Token::Else) && matches!(self.peek_at(1), Some(Token::If)) {
            // `else if` — вкладений if в else-блоці
            self.advance();
            let inner = self.parse_if()?;
            end_line = match &inner { Stmt::If { end_line, .. } => *end_line, _ => end_line };
            Some(vec![inner])
        } else if self.eat(&Token::Else) {
            self.expect(&Token::LBrace)?;
            let b = self.parse_block()?;
            end_line = self.span().line;
            self.expect(&Token::RBrace)?;
            Some(b)
        } else {
            None
        };
        Ok(Stmt::If { cond, then_body, else_body, span, then_end, end_line })
    }

    fn parse_while(&mut self) -> PR<Stmt> {
        let span = self.span();
        self.expect(&Token::While)?;
        self.expect(&Token::LParen)?;
        let cond = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.expect(&Token::LBrace)?;
        let body = self.parse_block()?;
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;
        Ok(Stmt::While { cond, body, span, end_line })
    }

    fn parse_for(&mut self) -> PR<Stmt> {
        let span = self.span();
        self.expect(&Token::For)?;
        self.expect(&Token::LParen)?;
        let var = self.expect_ident()?;
        self.expect(&Token::In)?;
        let iter = self.parse_expr()?;
        self.expect(&Token::RParen)?;
        self.expect(&Token::LBrace)?;
        let body = self.parse_block()?;
        let end_line = self.span().line;
        self.expect(&Token::RBrace)?;
        Ok(Stmt::For { var, iter, body, span, end_line })
    }

    fn parse_expr_or_assign(&mut self) -> PR<Stmt> {
        let span = self.span();
        let expr = self.parse_expr()?;
        let compound = match self.peek() {
            Token::PlusAssign    => Some(BinOp::Add),
            Token::MinusAssign   => Some(BinOp::Sub),
            Token::StarAssign    => Some(BinOp::Mul),
            Token::SlashAssign   => Some(BinOp::Div),
            Token::PercentAssign => Some(BinOp::Mod),
            _ => None,
        };
        if let Some(op) = compound {
            self.advance();
            let rhs = self.parse_expr()?;
            let value = Expr::BinOp { op: op.clone(), left: Box::new(expr.clone()), right: Box::new(rhs), span: span.clone() };
            Ok(Stmt::Assign { target: expr, value, span, compound: Some(op) })
        } else if self.eat(&Token::Assign) {
            let value = self.parse_expr()?;
            Ok(Stmt::Assign { target: expr, value, span, compound: None })
        } else {
            Ok(Stmt::Expr(expr))
        }
    }

    // --- expr (Pratt parser) ---

    fn parse_expr(&mut self) -> PR<Expr> {
        self.nested(|p| p.parse_expr_inner())
    }

    fn parse_expr_inner(&mut self) -> PR<Expr> {
        self.parse_logical_or()
    }

    fn parse_logical_or(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_logical_and()?;
        let chain_base = self.depth;
        while self.check(&Token::Or) {
            self.advance();
            let right = self.parse_logical_and()?;
            self.bump_chain()?;
            left = Expr::BinOp {
                op: BinOp::Or,
                left: Box::new(left),
                right: Box::new(right),
                span: span.clone(),
            };
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_logical_and(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_comparison()?;
        let chain_base = self.depth;
        while self.check(&Token::And) {
            self.advance();
            let right = self.parse_comparison()?;
            self.bump_chain()?;
            left = Expr::BinOp {
                op: BinOp::And,
                left: Box::new(left),
                right: Box::new(right),
                span: span.clone(),
            };
        }
        self.depth = chain_base;
        Ok(left)
    }

    /// `>` + `>`, СУСІДНІ (один одразу за одним, без місця для ще одного
    /// символу між ними) — права частина `>>`. Навмисно НЕ окремий токен
    /// лексера: інакше `Map<String, List<Number>>` (закривається `>>`, тобто
    /// двома `>`, що закривають два вкладені дженерики) зламався б, бо
    /// парсер типів чекає на дженерик ОДНУ `Gt` за раз. Тут, на рівні
    /// виразів, де дженериків немає, безпечно об'єднати дві сусідні `Gt` в
    /// один оператор зсуву.
    fn check_shr(&self) -> bool {
        if !matches!(self.peek(), Token::Gt) { return false; }
        let (a, b) = (&self.tokens[self.pos].span, match self.tokens.get(self.pos + 1) {
            Some(t) => &t.span,
            None => return false,
        });
        matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(Token::Gt))
            && a.line == b.line && b.col == a.col + 1
    }

    fn parse_comparison(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_bit_or()?;
        let chain_base = self.depth;
        loop {
            let op = match self.peek() {
                Token::Eq    => BinOp::Eq,
                Token::NotEq => BinOp::NotEq,
                Token::Lt    => BinOp::Lt,
                Token::Gt    => BinOp::Gt,
                Token::LtEq  => BinOp::LtEq,
                Token::GtEq  => BinOp::GtEq,
                _            => break,
            };
            self.advance();
            let right = self.parse_bit_or()?;
            self.bump_chain()?;
            left = Expr::BinOp {
                op,
                left:  Box::new(left),
                right: Box::new(right),
                span:  span.clone(),
            };
        }
        self.depth = chain_base;
        Ok(left)
    }

    // Бітові `| ^ &` навмисно тісніші за порівняння й слабші за зсуви — як у
    // Python (там це той самий відомий нюанс: `1 | 2 == 3` це `(1|2) == 3`,
    // а не `1 | (2==3)`). Рівні окремі (а не всі разом), щоб `a & b | c`
    // мало очевидний, передбачуваний розбір зліва направо за пріоритетом,
    // а не плутанину між трьома різними операторами на одному рівні.

    fn parse_bit_or(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_bit_xor()?;
        let chain_base = self.depth;
        while matches!(self.peek(), Token::Pipe) {
            self.advance();
            let right = self.parse_bit_xor()?;
            self.bump_chain()?;
            left = Expr::BinOp { op: BinOp::BitOr, left: Box::new(left), right: Box::new(right), span: span.clone() };
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_bit_xor(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_bit_and()?;
        let chain_base = self.depth;
        while matches!(self.peek(), Token::Caret) {
            self.advance();
            let right = self.parse_bit_and()?;
            self.bump_chain()?;
            left = Expr::BinOp { op: BinOp::BitXor, left: Box::new(left), right: Box::new(right), span: span.clone() };
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_bit_and(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_shift()?;
        let chain_base = self.depth;
        while matches!(self.peek(), Token::Amp) {
            self.advance();
            let right = self.parse_shift()?;
            self.bump_chain()?;
            left = Expr::BinOp { op: BinOp::BitAnd, left: Box::new(left), right: Box::new(right), span: span.clone() };
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_shift(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_additive()?;
        let chain_base = self.depth;
        loop {
            if matches!(self.peek(), Token::Shl) {
                self.advance();
                let right = self.parse_additive()?;
                self.bump_chain()?;
                left = Expr::BinOp { op: BinOp::Shl, left: Box::new(left), right: Box::new(right), span: span.clone() };
            } else if self.check_shr() {
                self.advance(); self.advance(); // дві сусідні `Gt`
                let right = self.parse_additive()?;
                self.bump_chain()?;
                left = Expr::BinOp { op: BinOp::Shr, left: Box::new(left), right: Box::new(right), span: span.clone() };
            } else {
                break;
            }
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_additive(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_multiplicative()?;
        let chain_base = self.depth;
        loop {
            let op = match self.peek() {
                Token::Plus  => BinOp::Add,
                Token::Minus => BinOp::Sub,
                _            => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            self.bump_chain()?;
            left = Expr::BinOp {
                op,
                left:  Box::new(left),
                right: Box::new(right),
                span:  span.clone(),
            };
        }
        self.depth = chain_base;
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut left = self.parse_unary()?;
        let chain_base = self.depth;
        loop {
            let op = match self.peek() {
                Token::Star  => BinOp::Mul,
                Token::Slash => BinOp::Div,
                Token::Percent => BinOp::Mod,
                _            => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            self.bump_chain()?;
            left = Expr::BinOp {
                op,
                left:  Box::new(left),
                right: Box::new(right),
                span:  span.clone(),
            };
        }
        self.depth = chain_base;
        Ok(left)
    }

    /// Унарні `!` і `-`. Операнд — повний postfix-вираз, тому `!f(x)` це `!(f(x))`,
    /// а `-a.b[0]` це `-(a.b[0])` (раніше `!f(x)` парсилось як `(!f)(x)` і падало).
    fn parse_unary(&mut self) -> PR<Expr> {
        self.nested(|p| p.parse_unary_inner())
    }

    fn parse_unary_inner(&mut self) -> PR<Expr> {
        let span = self.span();
        if self.eat(&Token::Not) {
            let expr = self.parse_unary()?;
            return Ok(Expr::Not { expr: Box::new(expr), span });
        }
        if self.eat(&Token::Minus) {
            let expr = self.parse_unary()?;
            return Ok(Expr::Neg { expr: Box::new(expr), span });
        }
        if self.eat(&Token::Tilde) {
            let expr = self.parse_unary()?;
            return Ok(Expr::BitNot { expr: Box::new(expr), span });
        }
        self.parse_try()
    }

    fn parse_try(&mut self) -> PR<Expr> {
        let span = self.span();
        let mut expr = self.parse_postfix()?;
        let chain_base = self.depth;
        while self.eat(&Token::Question) {
            self.bump_chain()?;
            expr = Expr::Try { expr: Box::new(expr), span: span.clone() };
        }
        self.depth = chain_base;
        Ok(expr)
    }

    fn parse_postfix(&mut self) -> PR<Expr> {
        let mut expr = self.parse_primary()?;
        let chain_base = self.depth;
        loop {
            let span = self.span();
            if self.eat(&Token::Dot) {
                let field = self.expect_ident()?;
                if self.check(&Token::LParen) {
                    // method call
                    self.advance();
                    let args = self.parse_args()?;
                    self.expect(&Token::RParen)?;
                    self.bump_chain()?;
                    expr = Expr::MethodCall {
                        object: Box::new(expr),
                        method: field,
                        args,
                        span,
                    };
                } else {
                    self.bump_chain()?;
                    expr = Expr::Field { object: Box::new(expr), field, span };
                }
            } else if self.check(&Token::LParen) {
                self.advance();
                let args = self.parse_args()?;
                self.expect(&Token::RParen)?;
                self.bump_chain()?;
                expr = Expr::Call { callee: Box::new(expr), args, span };
            } else if self.check(&Token::LBracket) {
                self.advance();
                let index = self.parse_expr()?;
                self.expect(&Token::RBracket)?;
                self.bump_chain()?;
                expr = Expr::Index { object: Box::new(expr), index: Box::new(index), span };
            } else {
                break;
            }
        }
        self.depth = chain_base;
        Ok(expr)
    }

    fn parse_primary(&mut self) -> PR<Expr> {
        let span = self.span();
        match self.peek().clone() {
            Token::Number(n) => {
                self.advance();
                Ok(Expr::Number(n, span))
            }
            Token::IntLit(n) => {
                self.advance();
                Ok(Expr::Int(n, span))
            }
            Token::StringLit(s) => {
                self.advance();
                Ok(Expr::StringLit(s, span))
            }
            Token::Bool(b) => {
                self.advance();
                Ok(Expr::Bool(b, span))
            }
            Token::Ok => {
                self.advance();
                self.expect(&Token::LParen)?;
                let val = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::ResultCtor { variant: ResultVariant::Ok, value: Box::new(val), span })
            }
            Token::Err => {
                self.advance();
                self.expect(&Token::LParen)?;
                let val = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::ResultCtor { variant: ResultVariant::Err, value: Box::new(val), span })
            }
            Token::Spawn => {
                self.advance();
                let fn_name = self.expect_ident()?;
                self.expect(&Token::LParen)?;
                let args = self.parse_args()?;
                self.expect(&Token::RParen)?;
                Ok(Expr::Spawn { fn_name, args, span })
            }
            Token::Match => {
                self.advance();
                let scrutinee = self.parse_expr()?;
                self.expect(&Token::LBrace)?;
                let mut arms = Vec::new();
                while !self.check(&Token::RBrace) {
                    let arm_span = self.span();
                    let pattern = self.parse_pattern()?;
                    self.expect(&Token::FatArrow)?;
                    // Arm body: або блок { ... } або простий вираз
                    let body = if self.check(&Token::LBrace) {
                        self.advance();
                        let stmts = self.parse_block()?;
                        self.expect(&Token::RBrace)?;
                        block_to_expr(stmts, &arm_span)?
                    } else {
                        self.parse_expr()?
                    };
                    arms.push(MatchArm { pattern, body, span: arm_span });
                    self.eat(&Token::Comma);
                }
                self.expect(&Token::RBrace)?;
                Ok(Expr::Match { scrutinee: Box::new(scrutinee), arms, span })
            }
            Token::If => {
                self.advance();
                self.expect(&Token::LParen)?;
                let cond = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                self.expect(&Token::LBrace)?;
                let then_stmts = self.parse_block()?;
                self.expect(&Token::RBrace)?;
                let then_expr = block_to_expr(then_stmts, &span)?;
                let else_expr = if self.eat(&Token::Else) {
                    self.expect(&Token::LBrace)?;
                    let else_stmts = self.parse_block()?;
                    self.expect(&Token::RBrace)?;
                    Box::new(block_to_expr(else_stmts, &span)?)
                } else {
                    Box::new(Expr::Bool(false, span.clone()))
                };
                Ok(Expr::Match {
                    scrutinee: Box::new(cond),
                    arms: vec![
                        MatchArm {
                            pattern: Pattern::Literal(LiteralPat::Bool(true)),
                            body:    then_expr,
                            span:    span.clone(),
                        },
                        MatchArm {
                            pattern: Pattern::Wildcard,
                            body:    *else_expr,
                            span:    span.clone(),
                        },
                    ],
                    span,
                })
            }
            // Лямбда: fn(x, y: Number) => вираз  |  fn(x) -> T { ... }  |  fn(x) { ... }
            Token::Fn => {
                self.advance();
                self.expect(&Token::LParen)?;
                let mut params = Vec::new();
                while !self.check(&Token::RParen) {
                    let name = self.expect_ident()?;
                    let ty = if self.eat(&Token::Colon) { Some(self.parse_type_expr()?) } else { None };
                    params.push(LambdaParam { name, ty });
                    if !self.eat(&Token::Comma) { break; }
                }
                self.expect(&Token::RParen)?;
                let ret = if self.eat(&Token::Arrow) { Some(self.parse_type_expr()?) } else { None };
                let body = if self.eat(&Token::FatArrow) {
                    if ret.is_some() {
                        return Err(self.error("лямбда з `=>` не може мати `-> Тип`; використайте `{ ... }`"));
                    }
                    LambdaBody::Expr(Box::new(self.parse_expr()?))
                } else {
                    self.expect(&Token::LBrace)?;
                    let stmts = self.parse_block()?;
                    self.expect(&Token::RBrace)?;
                    LambdaBody::Block(stmts)
                };
                Ok(Expr::Lambda { params, ret, body, span })
            }
            Token::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(expr)
            }
            Token::LBracket => {
                self.advance();
                let mut elems = Vec::new();
                while !self.check(&Token::RBracket) {
                    elems.push(self.parse_expr()?);
                    if !self.eat(&Token::Comma) && !self.check(&Token::RBracket) {
                        return Err(self.error("очікується ',' або ']' між елементами списку".to_string()));
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(Expr::List(elems, span))
            }
            Token::LBrace => {
                self.advance();
                let mut entries = Vec::new();
                while !self.check(&Token::RBrace) {
                    let key = self.parse_expr()?;
                    self.expect(&Token::Colon)?;
                    let val = self.parse_expr()?;
                    entries.push((key, val));
                    if !self.eat(&Token::Comma) && !self.check(&Token::RBrace) {
                        return Err(self.error("очікується ',' або '}' між записами Map".to_string()));
                    }
                }
                self.expect(&Token::RBrace)?;
                Ok(Expr::Map(entries, span))
            }
            Token::Ident(name) => {
                self.advance();
                if self.consts.contains(&name) && !self.check(&Token::LParen) {
                    return Ok(Expr::Call { callee: Box::new(Expr::Ident(name, span.clone())), args: vec![], span });
                }
                Ok(Expr::Ident(name, span))
            }
            other => Err(self.error(format!("Неочікуваний токен у виразі: {:?}", other))),
        }
    }

    fn parse_args(&mut self) -> PR<Vec<Expr>> {
        let mut args = Vec::new();
        while !self.check(&Token::RParen) {
            args.push(self.parse_expr()?);
            if !self.eat(&Token::Comma) && !self.check(&Token::RParen) {
                return Err(self.error("очікується ',' або ')' між аргументами".to_string()));
            }
        }
        Ok(args)
    }

    fn parse_pattern(&mut self) -> PR<Pattern> {
        self.nested(|p| p.parse_pattern_inner())
    }

    /// Патерн усередині `Ctor(...)`: голе ім'я зв'язує значення (або є варіантом без даних —
    /// це вирішує компілятор за таблицею enum).
    fn parse_subpattern(&mut self) -> PR<Pattern> {
        if let Token::Ident(name) = self.peek().clone() {
            if name != "_" && !matches!(self.tokens.get(self.pos + 1).map(|t| &t.kind), Some(Token::LParen)) {
                self.advance();
                return Ok(Pattern::Bind(name));
            }
        }
        self.parse_pattern()
    }

    fn parse_pattern_inner(&mut self) -> PR<Pattern> {
        match self.peek().clone() {
            Token::Ident(name) if name == "_" => {
                self.advance();
                Ok(Pattern::Wildcard)
            }
            Token::Number(n) => {
                self.advance();
                Ok(Pattern::Literal(LiteralPat::Number(n)))
            }
            Token::StringLit(s) => {
                self.advance();
                Ok(Pattern::Literal(LiteralPat::Str(s)))
            }
            Token::Bool(b) => {
                self.advance();
                Ok(Pattern::Literal(LiteralPat::Bool(b)))
            }
            Token::Ok | Token::Err => {
                let name = if self.check(&Token::Ok) { "Ok" } else { "Err" };
                self.advance();
                self.expect(&Token::LParen)?;
                let inner = self.parse_subpattern()?;
                self.expect(&Token::RParen)?;
                Ok(Pattern::Ctor(name.into(), Box::new(inner)))
            }
            Token::Ident(name) => {
                self.advance();
                if self.check(&Token::LParen) {
                    self.advance();
                    let mut subs = vec![self.parse_subpattern()?];
                    while self.eat(&Token::Comma) { subs.push(self.parse_subpattern()?); }
                    self.expect(&Token::RParen)?;
                    Ok(Pattern::Data(name, subs))
                } else {
                    Ok(Pattern::Variant(name))
                }
            }
            _ => Err(self.error("Невалідний патерн у match")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;

    fn parse(src: &str) -> Program {
        let tokens = Lexer::new(src).tokenize().unwrap();
        Parser::new(tokens).parse_program().unwrap()
    }

    #[test]
    fn test_simple_fn() {
        let p = parse("fn add(a: Number, b: Number) -> Number { return a }");
        assert_eq!(p.items.len(), 1);
        if let Item::Fn(f) = &p.items[0] {
            assert_eq!(f.name, "add");
            assert_eq!(f.params.len(), 2);
            assert!(!f.is_resilient);
        } else {
            panic!("Очікувалась FnDecl");
        }
    }

    #[test]
    fn test_resilient_fn_with_modifiers() {
        let src = r#"
resilient fn getOrder(id: String) -> String
    deadline(2s)
    retryBudget(3)
    fallback("cached")
{
    return id
}
"#;
        let p = parse(src);
        if let Item::Fn(f) = &p.items[0] {
            assert!(f.is_resilient);
            assert_eq!(f.modifiers.len(), 3);
            assert!(matches!(f.modifiers[0], Modifier::Deadline(_)));
            assert!(matches!(f.modifiers[1], Modifier::RetryBudget(3)));
            assert!(matches!(f.modifiers[2], Modifier::Fallback(_)));
        }
    }

    #[test]
    fn test_struct() {
        let p = parse("struct Point { x: Number, y: Number }");
        if let Item::Struct(s) = &p.items[0] {
            assert_eq!(s.name, "Point");
            assert_eq!(s.fields.len(), 2);
        }
    }

    #[test]
    fn test_enum() {
        let p = parse("enum Status { Active, Inactive, Pending }");
        if let Item::Enum(e) = &p.items[0] {
            assert_eq!(e.name, "Status");
            assert_eq!(e.variants, vec!["Active", "Inactive", "Pending"]);
        }
    }

    #[test]
    fn test_match_expr() {
        let src = r#"
fn test() -> String {
    return match x {
        Ok(v) => v,
        Err(e) => "err",
        _ => "other"
    }
}
"#;
        let p = parse(src);
        if let Item::Fn(f) = &p.items[0] {
            if let Stmt::Return { value: Expr::Match { arms, .. }, .. } = &f.body[0] {
                assert_eq!(arms.len(), 3);
                assert!(matches!(arms[0].pattern, Pattern::Ctor(_, _)));
                assert!(matches!(arms[2].pattern, Pattern::Wildcard));
            } else {
                panic!("Очікувався match у return");
            }
        }
    }

    #[test]
    fn test_spawn() {
        let src = r#"
fn main() -> Number {
    let h = spawn fetchData("url")
    return 0
}
"#;
        let p = parse(src);
        if let Item::Fn(f) = &p.items[0] {
            if let Stmt::Let { value: Expr::Spawn { fn_name, .. }, .. } = &f.body[0] {
                assert_eq!(fn_name, "fetchData");
            } else {
                panic!("Очікувався spawn");
            }
        }
    }

    // ----- Регресія з нічного фазингу -----

    fn parse_src(src: &str) -> Result<Program, ParseError> {
        let toks = crate::lexer::Lexer::new(src).tokenize().unwrap();
        Parser::new(toks).parse_program()
    }

    #[test]
    fn unknown_budget_parameter_is_an_error_not_silently_dropped() {
        let ok = "resilient fn f() -> Number\n    budget(tokens: 100, cost: 0.5)\n{\n    return 1\n}\n";
        assert!(parse_src(ok).is_ok());
        for bad in ["budget(tokens: 100, cst: 2)", "budget(ens: 0.5)", "budget(token: 1)"] {
            let src = format!("resilient fn f() -> Number\n    {bad}\n{{\n    return 1\n}}\n");
            let e = parse_src(&src).err().unwrap_or_else(|| panic!("`{bad}` мало б відхилятись"));
            assert!(e.message.contains("Невідомий параметр") && e.message.contains("budget"), "{}", e.message);
        }
    }

    #[test]
    fn modifier_counts_and_durations_are_validated_not_silently_truncated() {
        let wrap = |m: &str| format!("resilient fn f() -> Number\n    {m}\n{{\n    return 1\n}}\n");
        for bad in ["retries(0.5)", "retries(-3)", "retryBudget(-1)", "retries(99999999999)", "circuitBreaker(failThreshold: 1.5, cooldown: 1s)",
                    "rateLimit(-2, per: 1s)", "bulkhead(maxConcurrent: 0.1)", "deadline(-1s)", "timeout(-5ms)"] {
            assert!(parse_src(&wrap(bad)).is_err(), "`{bad}` мало б відхилятись");
        }
        // Контроль: коректні значення (у т.ч. нуль і дробова тривалість) проходять.
        for good in ["retries(0)", "retries(3)", "retryBudget(10)", "deadline(0.5s)", "deadline(250ms)", "timeout(2m)",
                     "circuitBreaker(failThreshold: 5, cooldown: 30s)", "rateLimit(100, per: 1s)", "bulkhead(maxConcurrent: 8)"] {
            assert!(parse_src(&wrap(good)).is_ok(), "`{good}` мало б проходити: {:?}", parse_src(&wrap(good)).err().map(|e| e.message));
        }
    }
}

/// Перетворює блок інструкцій на вираз.
/// Єдиний вираз-інструкція `{ expr }` → сам `expr`; порожній блок → `false` (як і раніше);
/// будь-що інше → `Expr::Block`, що зберігає ВСІ інструкції (раніше все, крім останнього
/// `return`/виразу, мовчки відкидалось).
fn block_to_expr(mut stmts: Vec<ast::Stmt>, span: &ast::Span) -> Result<ast::Expr, ParseError> {
    if stmts.is_empty() {
        return Ok(ast::Expr::Bool(false, span.clone()));
    }
    if stmts.len() == 1 && matches!(stmts[0], ast::Stmt::Expr(_)) {
        if let Some(ast::Stmt::Expr(e)) = stmts.pop() { return Ok(e); }
    }
    Ok(ast::Expr::Block { stmts, span: span.clone() })
}
