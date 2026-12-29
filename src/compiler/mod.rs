pub mod bytecode;
pub mod struct_table;

use std::collections::HashMap;
use crate::parser::ast::*;
use bytecode::*;
use struct_table::StructTable;

#[derive(Debug)]
pub struct CompileError {
    pub message: String,
}

impl std::fmt::Display for CompileError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Помилка компіляції: {}", self.message)
    }
}

type CR<T> = Result<T, CompileError>;

fn err(msg: impl Into<String>) -> CompileError {
    CompileError { message: msg.into() }
}

/// Контекст компіляції однієї функції.
/// Відкритий цикл: місця `break`/`continue`, які треба пропатчити.
struct LoopCtx {
    breaks:          Vec<usize>,
    continues:       Vec<usize>,
    continue_target: Option<usize>,
    match_depth:     usize,
}

struct FnCtx {
    code:       Vec<Instr>,
    lines:      Vec<u32>,
    cur_line:   u32,
    loops:      Vec<LoopCtx>,
    match_depth: usize,
    locals:     Vec<String>,  // ім'я → індекс = позиція в Vec
    resilience: ResilienceMeta,
    /// Режим вбудовування: префікс «замангленних» імен локальних, псевдоніми параметрів і місце результату.
    inl_prefix: Option<String>,
    aliases:    HashMap<String, usize>,
    inl_ret:    Option<(usize, Vec<usize>)>,
}

impl FnCtx {
    fn new() -> Self {
        FnCtx {
            code:       Vec::new(),
            lines:      Vec::new(),
            cur_line:   0,
            loops:      Vec::new(),
            match_depth: 0,
            locals:     Vec::new(),
            resilience: ResilienceMeta::default(),
            inl_prefix: None,
            aliases:    HashMap::new(),
            inl_ret:    None,
        }
    }

    fn emit(&mut self, instr: Instr) -> usize {
        let pos = self.code.len();
        self.code.push(instr);
        self.lines.push(self.cur_line);
        pos
    }

    /// Резервуємо місце для jump — повертаємо позицію для патчу.
    fn emit_jump_placeholder(&mut self, instr: Instr) -> usize {
        self.emit(instr)
    }

    fn patch_jump(&mut self, pos: usize) {
        let target = self.code.len();
        match &mut self.code[pos] {
            Instr::Jump(a) | Instr::JumpIfFalse(a) | Instr::JumpIfTrue(a) => *a = target,
            _ => panic!("patch_jump: не jump на позиції {}", pos),
        }
    }

    fn local_slot(&self, name: &str) -> Option<usize> {
        if let Some(p) = &self.inl_prefix {
            // Усередині вбудованого тіла видно лише його власні імена (бар'єр до локальних викликача).
            if let Some(&s) = self.aliases.get(name) { return Some(s); }
            let m = format!("{}{}", p, name);
            return self.locals.iter().rposition(|n| *n == m);
        }
        self.locals.iter().rposition(|n| n == name)
    }

    fn alloc_local(&mut self, name: &str) -> usize {
        let slot = self.locals.len();
        match &self.inl_prefix {
            Some(p) => self.locals.push(format!("{}{}", p, name)),
            None => self.locals.push(name.to_string()),
        }
        slot
    }

    fn local_count(&self) -> usize {
        self.locals.len()
    }
}


/// Чи можна вбудовувати метод: малий, без циклів/викликів/ділення/індексів (помилка в тілі практично
/// неможлива — лише невідповідність типів, яку відсікає typechecker), працює з полями лише через `self`,
/// закінчується безумовним `return`.
fn inline_eligible(f: &FnDecl, fields: &[String]) -> bool {
    if f.is_resilient || !f.modifiers.is_empty() || !f.type_params.is_empty() || f.params.is_empty() { return false; }
    if f.body.is_empty() || f.body.len() > 8 || !matches!(f.body.last(), Some(Stmt::Return { .. })) { return false; }
    let self_name = f.params[0].name.as_str();
    let mut declared: Vec<String> = f.params.iter().map(|p| p.name.clone()).collect();
    let mut budget = 48usize;
    fn expr_ok(e: &Expr, self_name: &str, fields: &[String], declared: &[String], budget: &mut usize) -> bool {
        if *budget == 0 { return false; }
        *budget -= 1;
        match e {
            Expr::Number(..) | Expr::Int(..) | Expr::Bool(..) | Expr::StringLit(..) => true,
            Expr::Ident(n, _) => declared.iter().any(|d| d == n),
            Expr::Field { object, field, .. } => matches!(object.as_ref(), Expr::Ident(n, _) if n == self_name) && fields.iter().any(|x| x == field),
            Expr::Neg { expr, .. } | Expr::Not { expr, .. } => expr_ok(expr, self_name, fields, declared, budget),
            // Чисті вбудовані функції: помилка можлива лише при нечислових аргументах (їх відсікає typechecker).
            Expr::Call { callee, args, .. } => {
                matches!(callee.as_ref(), Expr::Ident(n, _) if matches!(n.as_str(), "abs" | "floor" | "ceil" | "sqrt" | "min" | "max"))
                    && args.len() <= 2 && args.iter().all(|a| expr_ok(a, self_name, fields, declared, budget))
            }
            // Ділення/остача на ненульову літеральну константу не можуть дати «ділення на нуль».
            Expr::BinOp { op: BinOp::Div | BinOp::Mod, left, right, .. } => {
                matches!(right.as_ref(), Expr::Number(c, _) if *c != 0.0)
                    && expr_ok(left, self_name, fields, declared, budget)
            }
            Expr::BinOp { op, left, right, .. } => {
                matches!(op, BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::Gt
                    | BinOp::LtEq | BinOp::GtEq | BinOp::And | BinOp::Or)
                    && expr_ok(left, self_name, fields, declared, budget) && expr_ok(right, self_name, fields, declared, budget)
            }
            _ => false,
        }
    }
    fn stmts_ok(b: &[Stmt], self_name: &str, fields: &[String], declared: &mut Vec<String>, budget: &mut usize) -> bool {
        for s in b {
            if *budget == 0 { return false; }
            *budget -= 1;
            let ok = match s {
                Stmt::Let { name, value, .. } => {
                    if declared.iter().any(|d| d == name) { return false; }
                    let r = expr_ok(value, self_name, fields, declared, budget); declared.push(name.clone()); r
                }
                Stmt::Return { value, .. } => expr_ok(value, self_name, fields, declared, budget),
                Stmt::Assign { target: Expr::Field { object, field, .. }, value, .. } =>
                    matches!(object.as_ref(), Expr::Ident(n, _) if n == self_name) && fields.iter().any(|x| x == field)
                    && expr_ok(value, self_name, fields, declared, budget),
                Stmt::If { cond, then_body, else_body, .. } => {
                    expr_ok(cond, self_name, fields, declared, budget)
                        && stmts_ok(then_body, self_name, fields, declared, budget)
                        && else_body.as_ref().map_or(true, |e| stmts_ok(e, self_name, fields, declared, budget))
                }
                _ => false,
            };
            if !ok { return false; }
        }
        true
    }
    stmts_ok(&f.body, self_name, fields, &mut declared, &mut budget)
}

pub struct Compiler {
    compiled:     Vec<CompiledFn>,
    struct_table: StructTable,
    enum_table:   HashMap<String, Vec<String>>,
    /// "Enum.Variant" -> кількість даних (лише варіанти з даними).
    enum_arity:   HashMap<String, usize>,
    lambda_count: usize,
    /// Ім'я методу → (тип, оголошення) малих методів, придатних для вбудовування.
    inline_methods: HashMap<String, Vec<(String, FnDecl)>>,
    inline_counter: usize,
    inline_enabled: bool,
}

impl Compiler {
    pub fn new() -> Self {
        Compiler {
            compiled:     Vec::new(),
            struct_table: StructTable::new(),
            enum_table:   HashMap::new(),
            enum_arity:   HashMap::new(),
            lambda_count: 0,
            inline_methods: HashMap::new(),
            inline_counter: 0,
            inline_enabled: std::env::var_os("OBERIH_NOINLINE").is_none() && !crate::debugger::active(),
        }
    }

    /// Починає нумерацію лямбд з `base` (REPL: щоб імена не збігались між рядками).
    pub fn with_lambda_base(mut self, base: usize) -> Self {
        self.lambda_count = base;
        self
    }

    pub fn compile_program(mut self, program: &Program) -> CR<Module> {
        // Прохід 1: реєструємо всі struct і enum типи
        for item in &program.items {
            match item {
                Item::Struct(s) => {
                    let fields: Vec<String> = s.fields.iter().map(|f| f.name.clone()).collect();
                    self.struct_table.register(&s.name, fields);
                }
                Item::Enum(e) => {
                    self.enum_table.insert(e.name.clone(), e.variants.clone());
                    for (v, p) in e.variants.iter().zip(e.payloads.iter()) {
                        if !p.is_empty() { self.enum_arity.insert(format!("{}.{}", e.name, v), p.len()); }
                    }
                }
                _ => {}
            }
        }
        // Прохід 1б: малі методи, які можна вбудовувати у місця виклику
        if self.inline_enabled {
            let mut fields_of: HashMap<String, Vec<String>> = HashMap::new();
            for item in &program.items {
                if let Item::Struct(st) = item { fields_of.insert(st.name.clone(), st.fields.iter().map(|f| f.name.clone()).collect()); }
            }
            for item in &program.items {
                if let Item::Fn(f) = item {
                    if let Some(t) = &f.method_of {
                        if let Some(fields) = fields_of.get(t) {
                            if inline_eligible(f, fields) {
                                let short = f.name.rsplit('.').next().unwrap_or(&f.name).to_string();
                                self.inline_methods.entry(short).or_default().push((t.clone(), f.clone()));
                            }
                        }
                    }
                }
            }
        }
        // Прохід 2: компілюємо функції
        for item in &program.items {
            match item {
                Item::Fn(f)     => self.compile_fn(f)?,
                Item::Struct(_) => {}
                Item::Enum(_)   => {}
                Item::Interface(_) => {}
                Item::Import(_) => {}
            }
        }
        Ok(Module::new(self.compiled, self.struct_table))
    }

    /// Лямбда стає синтетичною функцією `__lambda_N(захоплені..., параметри...)`.
    /// Змінні охоплюючої функції, які лямбда використовує, копіюються в момент
    /// створення (`MakeClosure`). Без захоплень значення — звичайне посилання на функцію.
    fn compile_lambda(&mut self, params: &[LambdaParam], body: &LambdaBody, outer: &mut FnCtx) -> CR<()> {
        // 1. Які імена лямбда використовує і які з них — локальні змінні ОХОПЛЮЮЧОЇ функції?
        let mut used = Vec::new();
        match body {
            LambdaBody::Expr(e)   => crate::module_loader::collect_expr_refs(e, &mut used),
            LambdaBody::Block(bs) => for s in bs { crate::module_loader::collect_stmt_refs(s, &mut used); },
        }
        let mut captured: Vec<String> = Vec::new();
        for (name, _, _) in used {
            let is_param = params.iter().any(|p| p.name == name);
            if !is_param && outer.local_slot(&name).is_some() && !captured.contains(&name) {
                captured.push(name);
            }
        }

        // 2. Компілюємо тіло в окрему функцію: [захоплені..., параметри...]
        self.lambda_count += 1;
        let fn_name = format!("__lambda_{}", self.lambda_count);
        let mut ctx = FnCtx::new();
        for name in &captured { ctx.alloc_local(name); }
        for p in params { ctx.alloc_local(&p.name); }
        match body {
            LambdaBody::Expr(e) => {
                self.compile_expr(e, &mut ctx)?;
                ctx.emit(Instr::Return);
            }
            LambdaBody::Block(stmts) => {
                for s in stmts { self.compile_stmt(s, &mut ctx)?; }
                ctx.emit(Instr::PushNil);
                ctx.emit(Instr::Return);
            }
        }
        let local_count = ctx.local_count();
        self.compiled.push(CompiledFn {
            name: fn_name.clone(),
            code: ctx.code,
            lines: ctx.lines,
            local_count,
            local_names: ctx.locals.clone(),
            arity: usize::MAX,
            resilience: ctx.resilience,
        });

        // 3. У охоплюючій функції: значення захоплених змінних -> замикання
        if captured.is_empty() {
            outer.emit(Instr::LoadGlobal(fn_name));
        } else {
            for name in &captured {
                let slot = outer.local_slot(name).expect("захоплена змінна має бути локальною");
                outer.emit(Instr::LoadLocal(slot));
            }
            outer.emit(Instr::MakeClosure(fn_name, captured.len()));
        }
        Ok(())
    }

    fn compile_fn(&mut self, f: &FnDecl) -> CR<()> {
        let mut ctx = FnCtx::new();

        // Параметри — перші локальні слоти
        for p in &f.params {
            ctx.alloc_local(&p.name);
        }

        // Resilience метадані
        self.compile_modifiers(&f.name, &f.params, &f.modifiers, &mut ctx)?;

        // Тіло
        for stmt in &f.body {
            self.compile_stmt(stmt, &mut ctx)?;
        }

        // Неявний return nil якщо функція не повертає явно
        ctx.emit(Instr::PushNil);
        ctx.emit(Instr::Return);

        let local_count = ctx.local_count();
        self.compiled.push(CompiledFn {
            name:        f.name.clone(),
            code:        ctx.code,
            lines:       ctx.lines,
            local_count,
            local_names: ctx.locals.clone(),
            arity:       f.params.len(),
            resilience:  ctx.resilience,
        });
        Ok(())
    }

    /// Компілює вираз `fallback(...)`/`emergencyFallback(...)` у СИНТЕТИЧНУ функцію з тими самими
    /// параметрами, що й власник: вона обчислює вираз і повертає його значення. Так працюють
    /// `fallback("текст")`, `fallback(Ok(-1))`, `fallback(cached(id))` — усе, що раніше мовчки
    /// відкидалось (враховувалась лише форма «ім'я функції»).
    fn synth_fallback_fn(&mut self, owner: &str, kind: &str, params: &[Param], e: &Expr) -> CR<String> {
        let name = format!("__{}::{}", kind, owner);
        let mut fctx = FnCtx::new();
        for p in params { fctx.alloc_local(&p.name); }
        self.compile_expr(e, &mut fctx)?;
        fctx.emit(Instr::Return);
        let local_count = fctx.local_count();
        self.compiled.push(CompiledFn { name: name.clone(), code: fctx.code, lines: fctx.lines, local_count, local_names: fctx.locals.clone(), arity: usize::MAX, resilience: Default::default() });
        Ok(name)
    }

    fn compile_modifiers(&mut self, owner: &str, params: &[Param], mods: &[Modifier], ctx: &mut FnCtx) -> CR<()> {
        use Modifier::*;
        for m in mods {
            match m {
                Deadline(d)         => ctx.resilience.deadline_secs = Some(d.to_secs()),
                RetryBudget(n)      => ctx.resilience.retry_budget   = Some(*n),
                Retries(n)          => ctx.resilience.retries         = Some(*n),
                Fallback(e)         => {
                    // `fallback(ім'я)` — викликається функція з тими самими аргументами;
                    // будь-який інший вираз компілюється в синтетичну функцію.
                    ctx.resilience.fallback_fn = Some(match e.as_ref() {
                        Expr::Ident(name, _) => name.clone(),
                        other => self.synth_fallback_fn(owner, "fallback", params, other)?,
                    });
                }
                Timeout(d)          => ctx.resilience.timeout_secs    = Some(d.to_secs()),
                CircuitBreaker { fail_threshold, cooldown } => {
                    ctx.resilience.circuit_breaker = Some(CircuitBreakerMeta {
                        fail_threshold: *fail_threshold,
                        cooldown_secs:  cooldown.to_secs(),
                    });
                }
                Idempotent { key }  => {
                    ctx.resilience.is_idempotent = true;
                    ctx.resilience.idempotent_key_fn = Some(self.synth_fallback_fn(owner, "idempotent", params, key)?);
                }
                Cache { ttl }       => ctx.resilience.cache_ttl_secs   = Some(ttl.to_secs()),
                EmergencyFallback(e) => {
                    ctx.resilience.emergency_fn = Some(match e.as_ref() {
                        Expr::Ident(name, _) => name.clone(),
                        other => self.synth_fallback_fn(owner, "emergency", params, other)?,
                    });
                }
                RateLimit { n, per } => {
                    ctx.resilience.rate_limit = Some(RateLimitMeta {
                        n:        *n,
                        per_secs: per.to_secs(),
                    });
                }
                Bulkhead { max_concurrent } => ctx.resilience.bulkhead_max = Some(*max_concurrent),
                Hedging { after }   => ctx.resilience.hedging_after_secs = Some(after.to_secs()),
                Durable             => ctx.resilience.is_durable = true,
                Traced              => ctx.resilience.is_traced  = true,
                Budget { tokens, cost } => {
                    ctx.resilience.budget_tokens = *tokens;
                    ctx.resilience.budget_cost   = *cost;
                }
            }
        }
        if ctx.resilience.hedging_after_secs.is_some() && !ctx.resilience.is_idempotent {
            return Err(err(format!(
                "функція '{}': hedging запускає другу спробу, поки перша ще йде, тож побічні ефекти можуть виконатись двічі — додайте `idempotent(key: …)`, щоб підтвердити, що це безпечно",
                owner)));
        }
        Ok(())
    }

    // --- Stmt ---


    /// Вбудовує виклик малого методу `obj.m(args)`, якщо typechecker довів тип приймача, а тіло методу
    /// безпечне (див. `inline_eligible`). Код: параметри → локальні змінні, `self` — псевдонім локальної
    /// змінної приймача (без клонування `Arc`), `IsType`-захист із запасним звичайним викликом.
    fn try_inline(&mut self, object: &Expr, method: &str, args: &[Expr], line: usize, ctx: &mut FnCtx) -> CR<bool> {
        if !self.inline_enabled || ctx.inl_prefix.is_some() { return Ok(false); }
        let Some(cands) = self.inline_methods.get(method) else { return Ok(false) };
        let hinted = crate::typechecker::static_methods().lock().ok()
            .and_then(|g| g.get(&(line, method.to_string())).cloned()).flatten();
        let Some(ty) = hinted else { return Ok(false) };
        let Some((_, decl)) = cands.iter().find(|(t, _)| *t == ty) else { return Ok(false) };
        if decl.params.len() != args.len() + 1 { return Ok(false); }
        let decl = decl.clone();
        let saved_line = ctx.cur_line;
        self.inline_counter += 1;
        let prefix = format!("\u{1}i{}:", self.inline_counter);
        // 1. приймач: локальна змінна використовується напряму, інакше — у тимчасову
        let self_slot = match object {
            Expr::Ident(n, _) if ctx.local_slot(n).is_some() => ctx.local_slot(n).unwrap(),
            _ => {
                self.compile_expr(object, ctx)?;
                let slot = ctx.alloc_local(&format!("{}self", prefix));
                ctx.emit(Instr::StoreLocal(slot));
                slot
            }
        };
        // 2. аргументи → тимчасові (обчислюються в контексті викликача, по порядку)
        let mut temps = Vec::new();
        for (a, p) in args.iter().zip(decl.params.iter().skip(1)) {
            self.compile_expr(a, ctx)?;
            let slot = ctx.alloc_local(&format!("{}{}", prefix, p.name));
            ctx.emit(Instr::StoreLocal(slot));
            temps.push((p.name.clone(), slot));
        }
        let ret = ctx.alloc_local(&format!("{}ret", prefix));
        // 3. захист типу приймача
        ctx.cur_line = saved_line;
        ctx.emit(Instr::IsType { a: self_slot, ty: ty.clone() });
        let jf = ctx.emit_jump_placeholder(Instr::JumpIfFalse(0));
        // 4. тіло методу в режимі вбудовування
        ctx.inl_prefix = Some(prefix.clone());
        ctx.aliases.insert(decl.params[0].name.clone(), self_slot);
        for (n, s) in &temps { ctx.aliases.insert(n.clone(), *s); }
        ctx.inl_ret = Some((ret, Vec::new()));
        let mut res = Ok(());
        for st in &decl.body { res = self.compile_stmt(st, ctx); if res.is_err() { break; } }
        let (_, jumps) = ctx.inl_ret.take().unwrap_or((ret, Vec::new()));
        ctx.inl_prefix = None;
        ctx.aliases.clear();
        res?;
        // 5. запасний шлях: звичайний виклик
        ctx.cur_line = saved_line;
        ctx.patch_jump(jf);
        ctx.emit(Instr::LoadLocal(self_slot));
        for (_, s) in &temps { ctx.emit(Instr::LoadLocal(*s)); }
        ctx.emit(Instr::CallMethod { name: method.to_string(), arg_count: args.len(), cache: Default::default() });
        ctx.emit(Instr::StoreLocal(ret));
        for j in jumps { ctx.patch_jump(j); }
        ctx.emit(Instr::LoadLocal(ret));
        Ok(true)
    }

    fn compile_stmt(&mut self, stmt: &Stmt, ctx: &mut FnCtx) -> CR<()> {
        let sl = match stmt {
            Stmt::Let { span, .. } | Stmt::Return { span, .. } | Stmt::If { span, .. }
            | Stmt::While { span, .. } | Stmt::For { span, .. } | Stmt::Assign { span, .. }
            | Stmt::Break { span } | Stmt::Continue { span } => span.line as u32,
            Stmt::Expr(e) => e.span().line as u32,
        };
        if sl != 0 { ctx.cur_line = sl; }
        match stmt {
            Stmt::Let { name, value, .. } => {
                self.compile_expr(value, ctx)?;
                let slot = ctx.alloc_local(name);
                ctx.emit(Instr::StoreLocal(slot));
            }

            Stmt::Return { value, .. } => {
                self.compile_expr(value, ctx)?;
                if let Some((res, _)) = &ctx.inl_ret {
                    let res = *res;
                    ctx.emit(Instr::StoreLocal(res));
                    let j = ctx.emit_jump_placeholder(Instr::Jump(0));
                    if let Some((_, js)) = &mut ctx.inl_ret { js.push(j); }
                } else {
                    ctx.emit(Instr::Return);
                }
            }

            Stmt::Assign { target, value, .. } => {
                self.compile_assign(target, value, ctx)?;
            }

            Stmt::If { cond, then_body, else_body, .. } => {
                self.compile_expr(cond, ctx)?;
                let jf = ctx.emit_jump_placeholder(Instr::JumpIfFalse(0));

                for s in then_body {
                    self.compile_stmt(s, ctx)?;
                }

                if let Some(else_b) = else_body {
                    let je = ctx.emit_jump_placeholder(Instr::Jump(0));
                    ctx.patch_jump(jf);
                    for s in else_b {
                        self.compile_stmt(s, ctx)?;
                    }
                    ctx.patch_jump(je);
                } else {
                    ctx.patch_jump(jf);
                }
            }

            Stmt::Break { .. } | Stmt::Continue { .. } => {
                let is_break = matches!(stmt, Stmt::Break { .. });
                let md = ctx.match_depth;
                let lp = ctx.loops.last().ok_or_else(|| err(if is_break { "break поза циклом" } else { "continue поза циклом" }))?;
                if lp.match_depth != md {
                    return Err(err("break/continue не можна всередині гілки match (винесіть match з циклу або використайте if)"));
                }
                if is_break {
                    let j = ctx.emit_jump_placeholder(Instr::Jump(0));
                    ctx.loops.last_mut().unwrap().breaks.push(j);
                } else if let Some(t) = lp.continue_target {
                    ctx.emit(Instr::Jump(t));
                } else {
                    let j = ctx.emit_jump_placeholder(Instr::Jump(0));
                    ctx.loops.last_mut().unwrap().continues.push(j);
                }
            }

            Stmt::While { cond, body, .. } => {
                let loop_start = ctx.code.len();
                self.compile_expr(cond, ctx)?;
                let jf = ctx.emit_jump_placeholder(Instr::JumpIfFalse(0));
                let md = ctx.match_depth;
                ctx.loops.push(LoopCtx { breaks: vec![], continues: vec![], continue_target: Some(loop_start), match_depth: md });
                for s in body {
                    self.compile_stmt(s, ctx)?;
                }
                ctx.emit(Instr::Jump(loop_start));
                ctx.patch_jump(jf);
                let lp = ctx.loops.pop().unwrap();
                for b in lp.breaks { ctx.patch_jump(b); }
            }

            Stmt::For { var, iter, body, .. } => {
                // for (x in list) -> ітерація по індексах
                // Компілюємо як:
                //   let __iter = iter
                //   let __i = 0
                //   while (__i < len(__iter)) { let x = __iter[__i]; body; __i = __i + 1 }
                // __iterable(iter): List -> як є, Map -> знімок ключів, String -> символи.
                ctx.emit(Instr::LoadGlobal("__iterable".into()));
                self.compile_expr(iter, ctx)?;
                ctx.emit(Instr::Call(1));
                let iter_slot = ctx.alloc_local("__iter");
                ctx.emit(Instr::StoreLocal(iter_slot));

                ctx.emit(Instr::PushNum(0.0));
                let i_slot = ctx.alloc_local("__i");
                ctx.emit(Instr::StoreLocal(i_slot));

                let loop_start = ctx.code.len();

                // умова: __i < len(__iter)
                ctx.emit(Instr::LoadLocal(i_slot));
                // Конвенція виклику: спочатку callee, потім аргументи.
                ctx.emit(Instr::LoadGlobal("len".into()));
                ctx.emit(Instr::LoadLocal(iter_slot));
                ctx.emit(Instr::Call(1));
                ctx.emit(Instr::Lt);
                let jf = ctx.emit_jump_placeholder(Instr::JumpIfFalse(0));

                // let x = __iter[__i]
                ctx.emit(Instr::LoadLocal(iter_slot));
                ctx.emit(Instr::LoadLocal(i_slot));
                ctx.emit(Instr::LoadIndex);
                let var_slot = ctx.alloc_local(var);
                ctx.emit(Instr::StoreLocal(var_slot));

                let md = ctx.match_depth;
                ctx.loops.push(LoopCtx { breaks: vec![], continues: vec![], continue_target: None, match_depth: md });
                for s in body {
                    self.compile_stmt(s, ctx)?;
                }
                let lp = ctx.loops.pop().unwrap();
                for c in lp.continues { ctx.patch_jump(c); }

                // __i = __i + 1
                ctx.emit(Instr::LoadLocal(i_slot));
                ctx.emit(Instr::PushNum(1.0));
                ctx.emit(Instr::Add);
                ctx.emit(Instr::StoreLocal(i_slot));

                ctx.emit(Instr::Jump(loop_start));
                ctx.patch_jump(jf);
                for b in lp.breaks { ctx.patch_jump(b); }
            }

            Stmt::Expr(e) => {
                self.compile_expr(e, ctx)?;
                ctx.emit(Instr::Pop);  // результат не потрібен
            }
        }
        Ok(())
    }

    fn compile_assign(&mut self, target: &Expr, value: &Expr, ctx: &mut FnCtx) -> CR<()> {
        match target {
            Expr::Ident(name, nsp) => {
                // `s = s + a + b …` для рядкової локальної (за даними typechecker): дописування на місці.
                if let Some((l, ops)) = crate::parser::ast::add_spine(value) {
                    if l == name && ops.iter().all(|o| crate::parser::ast::operand_ignores(o, name)) {
                        let line = value.span().line;
                        let marked = crate::typechecker::string_appends().lock()
                            .map(|s| s.contains(&(name.clone(), line, 0))).unwrap_or(false);
                        if let (true, Some(slot)) = (marked, ctx.local_slot(name)) {
                            let _ = nsp;
                            for o in ops {
                                self.compile_expr(o, ctx)?;
                                ctx.emit(Instr::AppendLocal { slot, skip: 4 });
                                ctx.emit(Instr::LoadLocal(slot));
                                ctx.emit(Instr::Swap);
                                ctx.emit(Instr::Add);
                                ctx.emit(Instr::StoreLocal(slot));
                            }
                            return Ok(());
                        }
                    }
                }
                self.compile_expr(value, ctx)?;
                let slot = ctx.local_slot(name)
                    .ok_or_else(|| err(format!("Невідома змінна '{}'", name)))?;
                ctx.emit(Instr::StoreLocal(slot));
            }
            Expr::Field { object, field, .. } => {
                // object.field = value
                // -> compile object (референція), compile value, StoreField
                if let Expr::Ident(n, _) = &**object {
                    if let Some(slot) = ctx.local_slot(n) {
                        self.compile_expr(value, ctx)?;
                        ctx.emit(Instr::StoreLocalField { a: slot, field: field.clone() });
                        return Ok(());
                    }
                }
                self.compile_expr(object, ctx)?;
                self.compile_expr(value, ctx)?;
                ctx.emit(Instr::StoreField(field.clone()));
            }
            Expr::Index { object, index, .. } => {
                self.compile_expr(object, ctx)?;
                self.compile_expr(index, ctx)?;
                self.compile_expr(value, ctx)?;
                ctx.emit(Instr::StoreIndex);
            }
            _ => return Err(err("Невалідна ліва частина присвоєння")),
        }
        Ok(())
    }

    // --- Expr ---

    fn compile_expr(&mut self, expr: &Expr, ctx: &mut FnCtx) -> CR<()> {
        let ln = expr.span().line as u32;
        if ln != 0 { ctx.cur_line = ln; }
        match expr {
            Expr::Ident(name, _) if name == "nil" && ctx.local_slot("nil").is_none() => { ctx.emit(Instr::PushNil); }
            Expr::Number(n, _)    => { ctx.emit(Instr::PushNum(*n)); }
            Expr::Int(n, _)       => { ctx.emit(Instr::PushInt(*n)); }
            Expr::StringLit(s, _) => { ctx.emit(Instr::PushStr(s.clone())); }
            Expr::Bool(b, _)      => { ctx.emit(Instr::PushBool(*b)); }

            Expr::Ident(name, _) => {
                if let Some(slot) = ctx.local_slot(name) {
                    ctx.emit(Instr::LoadLocal(slot));
                } else {
                    ctx.emit(Instr::LoadGlobal(name.clone()));
                }
            }

            Expr::ResultCtor { variant, value, .. } => {
                self.compile_expr(value, ctx)?;
                match variant {
                    ResultVariant::Ok  => ctx.emit(Instr::MakeOk),
                    ResultVariant::Err => ctx.emit(Instr::MakeErr),
                };
            }

            Expr::BinOp { op, left, right, .. } => {
                self.compile_expr(left, ctx)?;
                self.compile_expr(right, ctx)?;
                let instr = match op {
                    BinOp::Add   => Instr::Add,
                    BinOp::Sub   => Instr::Sub,
                    BinOp::Mul   => Instr::Mul,
                    BinOp::Div   => Instr::Div,
                    BinOp::Mod   => Instr::Mod,
                    BinOp::Eq    => Instr::Eq,
                    BinOp::NotEq => Instr::NotEq,
                    BinOp::Lt    => Instr::Lt,
                    BinOp::Gt    => Instr::Gt,
                    BinOp::LtEq  => Instr::LtEq,
                    BinOp::GtEq  => Instr::GtEq,
                    BinOp::And   => Instr::And,
                    BinOp::Or    => Instr::Or,
                    BinOp::BitAnd => Instr::BitAnd,
                    BinOp::BitOr  => Instr::BitOr,
                    BinOp::BitXor => Instr::BitXor,
                    BinOp::Shl    => Instr::Shl,
                    BinOp::Shr    => Instr::Shr,
                };
                ctx.emit(instr);
            }

            Expr::Neg { expr, .. } => {
                self.compile_expr(expr, ctx)?;
                ctx.emit(Instr::Neg);
            }

            Expr::BitNot { expr, .. } => {
                self.compile_expr(expr, ctx)?;
                ctx.emit(Instr::BitNot);
            }

            Expr::Not { expr, .. } => {
                self.compile_expr(expr, ctx)?;
                ctx.emit(Instr::Not);
            }

            Expr::Try { expr, .. } => {
                self.compile_expr(expr, ctx)?;
                ctx.emit(Instr::TryUnwrap);
            }

            Expr::Lambda { params, body, .. } => {
                self.compile_lambda(params, body, ctx)?;
            }

            Expr::Field { object, field, .. } => {
                // Enum.Variant — ім'я зліва це enum тип, а не змінна.
                // Локальна змінна з тим самим ім'ям має пріоритет (тінюємо enum).
                if let Expr::Ident(name, _) = object.as_ref() {
                    if ctx.local_slot(name).is_none() {
                        if let Some(variants) = self.enum_table.get(name.as_str()) {
                            if !variants.iter().any(|v| v == field) {
                                return Err(err(format!(
                                    "Enum '{}' не має варіанту '{}'",
                                    name, field
                                )));
                            }
                            if self.enum_arity.contains_key(&format!("{}.{}", name, field)) {
                                return Err(err(format!("Варіант '{}.{}' містить дані: {}.{}(…)", name, field, name, field)));
                            }
                            ctx.emit(Instr::PushEnum(name.clone(), field.clone()));
                            return Ok(());
                        }
                    }
                }
                self.compile_expr(object, ctx)?;
                ctx.emit(Instr::LoadField(field.clone()));
            }

            Expr::Index { object, index, .. } => {
                self.compile_expr(object, ctx)?;
                self.compile_expr(index, ctx)?;
                ctx.emit(Instr::LoadIndex);
            }

            Expr::Call { callee, args, .. } => {
                // Перевіряємо чи це конструктор struct
                if let Expr::Ident(name, _) = callee.as_ref() {
                    if let Some(field_names) = self.struct_table.fields(name).cloned() {
                        if field_names.len() != args.len() {
                            return Err(err(format!(
                                "Struct '{}' потребує {} полів, передано {}",
                                name, field_names.len(), args.len()
                            )));
                        }
                        for a in args {
                            self.compile_expr(a, ctx)?;
                        }
                        ctx.emit(Instr::MakeStruct {
                            name:        name.clone(),
                            field_names: field_names.iter().map(|f| std::sync::Arc::<str>::from(f.as_str())).collect(),
                        });
                        return Ok(());
                    }
                }
                // Виклик глобальної функції за ім'ям (не локальна змінна/замикання):
                // одна інструкція замість LoadGlobal + Call.
                if let Expr::Ident(name, _) = callee.as_ref() {
                    if ctx.local_slot(name).is_none() && !bytecode::is_suspending_builtin(name) {
                        for a in args {
                            self.compile_expr(a, ctx)?;
                        }
                        ctx.emit(Instr::CallGlobal { name: name.clone(), argc: args.len(), cache: Default::default() });
                        return Ok(());
                    }
                }
                // Звичайний виклик функції
                self.compile_expr(callee, ctx)?;
                let n = args.len();
                for a in args {
                    self.compile_expr(a, ctx)?;
                }
                ctx.emit(Instr::Call(n));
            }

            Expr::MethodCall { object, method, args, .. } => {
                // Конструктор варіанту enum з даними: Shape.Circle(5)
                if let Expr::Ident(en, _) = object.as_ref() {
                    if ctx.local_slot(en).is_none() {
                        if let Some(&n) = self.enum_arity.get(&format!("{}.{}", en, method)) {
                            if n != args.len() {
                                return Err(err(format!("'{}.{}' потребує {} значень, передано {}", en, method, n, args.len())));
                            }
                            for a in args { self.compile_expr(a, ctx)?; }
                            ctx.emit(Instr::MakeEnumData { enum_name: en.clone(), variant: method.clone(), argc: n });
                            return Ok(());
                        }
                    }
                }
                if self.try_inline(object, method, args, expr.span().line, ctx)? { return Ok(()); }
                self.compile_expr(object, ctx)?;
                let n = args.len();
                for a in args {
                    self.compile_expr(a, ctx)?;
                }
                ctx.emit(Instr::CallMethod { name: method.clone(), arg_count: n, cache: Default::default() });
            }

            Expr::Match { scrutinee, arms, .. } => {
                self.compile_match(scrutinee, arms, ctx)?;
            }

            Expr::Block { stmts, .. } => {
                // Усі інструкції виконуються; значення блоку — останній вираз-інструкція,
                // інакше Nil. `return` усередині — звичайний вихід із функції.
                let n = stmts.len();
                let mut produced = false;
                for (i, s) in stmts.iter().enumerate() {
                    if i + 1 == n {
                        if let Stmt::Expr(e) = s {
                            self.compile_expr(e, ctx)?;
                            produced = true;
                            continue;
                        }
                    }
                    self.compile_stmt(s, ctx)?;
                }
                if !produced { ctx.emit(Instr::PushNil); }
            }

            Expr::Spawn { fn_name, args, .. } => {
                let n = args.len();
                for a in args {
                    self.compile_expr(a, ctx)?;
                }
                ctx.emit(Instr::Spawn { fn_name: fn_name.clone(), arg_count: n });
            }

            Expr::List(elems, _) => {
                let n = elems.len();
                for e in elems {
                    self.compile_expr(e, ctx)?;
                }
                ctx.emit(Instr::MakeList(n));
            }

            Expr::Map(entries, _) => {
                for (k, v) in entries {
                    self.compile_expr(k, ctx)?;
                    self.compile_expr(v, ctx)?;
                }
                ctx.emit(Instr::MakeMap(entries.len()));
            }
        }
        Ok(())
    }

    fn compile_match(&mut self, scrutinee: &Expr, arms: &[MatchArm], ctx: &mut FnCtx) -> CR<()> {
        // Алгоритм:
        //   compile scrutinee
        //   для кожного arm:
        //     Dup scrutinee
        //     compile pattern check -> bool на стеку
        //     JumpIfFalse next_arm
        //     [якщо Ctor: UnwrapVariantInto(slot)]
        //     compile body
        //     Jump end
        //   next_arm:
        //   ...
        //   end: Pop (scrutinee що залишився)

        self.compile_expr(scrutinee, ctx)?;

        let mut end_jumps: Vec<usize> = Vec::new();

        for arm in arms {
            // [scrut] -> [scrut, dup]; перевірка споживає dup при успіху.
            // При невдачі dup лишається на стеку — знімаємо його в «майданчику» невдачі.
            ctx.emit(Instr::Dup);
            let fails = self.compile_pattern(&arm.pattern, ctx);

            // Тіло arm: стек [scrut] -> [scrut, результат]
            ctx.match_depth += 1;
            let body_res = self.compile_expr(&arm.body, ctx);
            ctx.match_depth -= 1;
            body_res?;
            let je = ctx.emit_jump_placeholder(Instr::Jump(0));
            end_jumps.push(je);

            if !fails.is_empty() {
                for jf in fails {
                    ctx.patch_jump(jf);
                }
                ctx.emit(Instr::Pop);
            }
        }

        // Pop scrutinee що залишився якщо жоден arm не спрацював
        // Жоден arm не підійшов: це помилка, а не тихий nil.
        ctx.emit(Instr::PushStr("match: жодна гілка не підійшла для значення".to_string()));
        ctx.emit(Instr::CallGlobal { name: "panic".to_string(), argc: 1, cache: Default::default() });

        // Патчимо всі end_jumps
        for je in end_jumps {
            ctx.patch_jump(je);
        }

        // Pop scrutinee
        ctx.emit(Instr::Swap);
        ctx.emit(Instr::Pop);

        Ok(())
    }

    /// Чи є `name` варіантом якогось enum (тоді голе ім'я в патерні — варіант, а не зв'язування).
    fn is_variant_name(&self, name: &str) -> bool {
        self.enum_table.values().any(|vs| vs.iter().any(|v| v == name))
    }

    /// Компілює патерн. Вхід: значення на верхівці стеку. Успіх: значення споживається
    /// (стек без нього). Невдача: стрибок зі значенням на верхівці — повертаємо ці стрибки.
    fn compile_pattern(&mut self, p: &Pattern, ctx: &mut FnCtx) -> Vec<usize> {
        let mut fails = Vec::new();
        match p {
            Pattern::Wildcard => { ctx.emit(Instr::Pop); }
            Pattern::Bind(n) if self.is_variant_name(n) => {
                return self.compile_pattern(&Pattern::Variant(n.clone()), ctx);
            }
            Pattern::Bind(n) => {
                let slot = ctx.alloc_local(n);
                ctx.emit(Instr::StoreLocal(slot));
            }
            Pattern::Literal(lit) => {
                match lit {
                    LiteralPat::Number(n) => ctx.emit(Instr::MatchLitNum(*n)),
                    LiteralPat::Str(s)    => ctx.emit(Instr::MatchLitStr(s.clone())),
                    LiteralPat::Bool(b)   => ctx.emit(Instr::MatchLitBool(*b)),
                };
                fails.push(ctx.emit_jump_placeholder(Instr::JumpIfFalse(0)));
                ctx.emit(Instr::Pop);
            }
            Pattern::Variant(name) => {
                ctx.emit(Instr::MatchVariant(name.clone()));
                fails.push(ctx.emit_jump_placeholder(Instr::JumpIfFalse(0)));
                ctx.emit(Instr::Pop);
            }
            Pattern::Ctor(ctor, inner) => {
                ctx.emit(Instr::MatchVariant(ctor.clone()));
                fails.push(ctx.emit_jump_placeholder(Instr::JumpIfFalse(0)));
                match inner.as_ref() {
                    Pattern::Bind(b) if !self.is_variant_name(b) => {
                        let slot = ctx.alloc_local(b);
                        ctx.emit(Instr::UnwrapVariantInto(slot)); // знімає значення
                    }
                    other => {
                        ctx.emit(Instr::PushInner);
                        self.nested(other, ctx, &mut fails);
                        ctx.emit(Instr::Pop);
                    }
                }
            }
            Pattern::Data(name, subs) => {
                ctx.emit(Instr::MatchVariant(name.clone()));
                fails.push(ctx.emit_jump_placeholder(Instr::JumpIfFalse(0)));
                let simple = |this: &Self, s: &Pattern| match s {
                    Pattern::Wildcard => true,
                    Pattern::Bind(b) => !this.is_variant_name(b),
                    _ => false,
                };
                if subs.iter().all(|s| simple(self, s)) {
                    let binds: Vec<(usize, &String)> = subs.iter().enumerate()
                        .filter_map(|(i, s)| if let Pattern::Bind(b) = s { Some((i, b)) } else { None })
                        .collect();
                    if binds.is_empty() {
                        ctx.emit(Instr::Pop);
                    }
                    let n = binds.len();
                    for (k, (i, b)) in binds.into_iter().enumerate() {
                        let slot = ctx.alloc_local(b);
                        ctx.emit(Instr::UnwrapField { idx: i, slot, pop: k + 1 == n });
                    }
                } else {
                    for (i, s) in subs.iter().enumerate() {
                        ctx.emit(Instr::PushField(i));
                        self.nested(s, ctx, &mut fails);
                    }
                    ctx.emit(Instr::Pop);
                }
            }
        }
        fails
    }

    /// Підпатерн: стек [v, f]. Успіх -> [v]. Невдача -> [v] (майданчик знімає f) і стрибок у `fails`.
    fn nested(&mut self, sub: &Pattern, ctx: &mut FnCtx, fails: &mut Vec<usize>) {
        let sub_fails = self.compile_pattern(sub, ctx);
        if !sub_fails.is_empty() {
            let over = ctx.emit_jump_placeholder(Instr::Jump(0));
            for jf in sub_fails { ctx.patch_jump(jf); }
            ctx.emit(Instr::Pop);
            fails.push(ctx.emit_jump_placeholder(Instr::Jump(0)));
            ctx.patch_jump(over);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn compile(src: &str) -> Module {
        let tokens = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        Compiler::new().compile_program(&program).unwrap()
    }

    #[test]
    fn test_compile_simple_fn() {
        let m = compile("fn add(a: Number, b: Number) -> Number { return a }");
        let f = m.find_fn("add").unwrap();
        assert!(!f.code.is_empty());
        // перші два слоти — параметри
        assert!(f.local_count >= 2);
    }

    #[test]
    fn test_compile_resilience_meta() {
        let src = r#"
resilient fn getOrder(id: String) -> String
    deadline(2s)
    retryBudget(3)
    timeout(500ms)
{
    return id
}
"#;
        let m = compile(src);
        let f = m.find_fn("getOrder").unwrap();
        assert_eq!(f.resilience.deadline_secs, Some(2.0));
        assert_eq!(f.resilience.retry_budget,  Some(3));
        assert_eq!(f.resilience.timeout_secs,  Some(0.5));
    }

    #[test]
    fn test_compile_if() {
        let src = r#"
fn check(x: Number) -> Number {
    if (x > 0) {
        return x
    } else {
        return 0
    }
}
"#;
        let m = compile(src);
        let f = m.find_fn("check").unwrap();
        // має містити JumpIfFalse і Jump
        let has_jf = f.code.iter().any(|i| matches!(i, Instr::JumpIfFalse(_)));
        let has_j  = f.code.iter().any(|i| matches!(i, Instr::Jump(_)));
        assert!(has_jf, "if має генерувати JumpIfFalse");
        assert!(has_j,  "else має генерувати Jump");
    }

    #[test]
    fn test_compile_result_ctor() {
        let src = "fn wrap(x: Number) -> String { return Ok(x) }";
        let m = compile(src);
        let f = m.find_fn("wrap").unwrap();
        let has_make_ok = f.code.iter().any(|i| matches!(i, Instr::MakeOk));
        assert!(has_make_ok, "Ok(x) має генерувати MakeOk");
    }

    #[test]
    fn test_compile_spawn() {
        let src = r#"
fn main() -> Number {
    let h = spawn fetchData("url")
    return 0
}
fn fetchData(url: String) -> String { return url }
"#;
        let m = compile(src);
        let f = m.find_fn("main").unwrap();
        let has_spawn = f.code.iter().any(|i| matches!(i, Instr::Spawn { .. }));
        assert!(has_spawn, "spawn має генерувати Instr::Spawn");
    }
}
