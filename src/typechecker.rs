/// Typechecker Oberih.
/// Перевіряє програму до виконання і дає людські повідомлення про помилки.

use std::collections::{HashMap, HashSet};
use crate::parser::ast::*;

thread_local! {
    /// Імена struct/enum, оголошених у перевірюваній програмі. `ty_from_ast` — вільна функція
    /// без контексту, а однолітерне ім'я з великої літери (`T`, `K`) за угодою — параметр
    /// дженерика. Але програма може оголосити `struct P { … }`: тоді `P` — це struct, і
    /// сприймати його як дженерик не можна (раніше `a.x` на `a: P` давало хибну помилку
    /// «доступ до поля на не-struct P»).
    static DECLARED_TYPES: std::cell::RefCell<HashSet<String>> = std::cell::RefCell::new(HashSet::new());
}

/// Відстань Левенштейна (для підказок про опечатки).
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur[j] = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
        }
        prev = cur;
    }
    prev[b.len()]
}

fn is_declared_type(name: &str) -> bool {
    DECLARED_TYPES.with(|d| d.borrow().contains(name))
}

#[derive(Debug, Clone)]
pub struct TypeError {
    pub message: String,
    pub line:    usize,
    pub col:     usize,
}

impl std::fmt::Display for TypeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "Помилка типу на {}:{}: {}", self.line, self.col, self.message)
    }
}

type TR<T> = Result<T, Vec<TypeError>>;

// ---------------------------------------------------------------------------
// Типи в typechecker
// ---------------------------------------------------------------------------

/// Присвоєння `ім'я = ім'я + …` для рядкових змінних (ім'я, рядок, стовпець) — підказка для компілятора.
pub fn string_appends() -> &'static std::sync::Mutex<std::collections::HashSet<(String, usize, usize)>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<(String, usize, usize)>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// Виклики методів, де typechecker довів тип приймача: (рядок, ім'я методу) → struct (або `None`, якщо
/// на тому ж рядку різні типи). Підказка для вбудовування малих методів; коректність від неї не залежить
/// (вбудований код має перевірку типу під час виконання).
pub fn static_methods() -> &'static std::sync::Mutex<std::collections::HashMap<(usize, String), Option<String>>> {
    static S: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<(usize, String), Option<String>>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Ty {
    Number,
    Int,
    Bytes,
    Str,
    Bool,
    Nil,
    Result(Box<Ty>, Box<Ty>),
    List(Box<Ty>),
    Map(Box<Ty>, Box<Ty>),
    Struct(String),
    Enum(String),
    Fn(Vec<Ty>, Box<Ty>),
    Generic(String),   // T, U — незв'язаний параметр
    Unknown,           // для виразів що не вдалось вивести
}

impl std::fmt::Display for Ty {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Ty::Number       => write!(f, "Number"),
            Ty::Int          => write!(f, "Int"),
            Ty::Bytes        => write!(f, "Bytes"),
            Ty::Str          => write!(f, "String"),
            Ty::Bool         => write!(f, "Bool"),
            Ty::Nil          => write!(f, "Nil"),
            Ty::Result(ok, err) => write!(f, "Result<{}, {}>", ok, err),
            Ty::List(t)      => write!(f, "List<{}>", t),
            Ty::Map(k, v)    => write!(f, "Map<{}, {}>", k, v),
            Ty::Struct(n)    => write!(f, "{}", n),
            Ty::Enum(n)      => write!(f, "{}", n),
            Ty::Fn(ps, r)    => {
                let ps: Vec<String> = ps.iter().map(|p| p.to_string()).collect();
                write!(f, "fn({}) -> {}", ps.join(", "), r)
            }
            Ty::Generic(n)   => write!(f, "{}", n),
            Ty::Unknown      => write!(f, "?"),
        }
    }
}

/// Чи може виконання дійти до кінця блоку без `return`. Консервативно: `match` та цикли
/// `while (true)` вважаються такими, що не «провалюються» (щоб не давати хибних помилок).
fn falls_through(block: &Block) -> bool {
    for stmt in block {
        match stmt {
            Stmt::Return { .. } => return false,
            Stmt::If { then_body, else_body: Some(e), .. } => {
                if !falls_through(then_body) && !falls_through(e) { return false; }
            }
            Stmt::While { cond: Expr::Bool(true, _), .. } => return false,
            Stmt::Expr(Expr::Match { .. }) => return false,
            _ => {}
        }
    }
    true
}

fn ty_from_ast(te: &TypeExpr) -> Ty {
    match te {
        TypeExpr::Simple(n) => match n.as_str() {
            "Number" => Ty::Number,
            "Int"    => Ty::Int,
            "Bytes"  => Ty::Bytes,
            "String" => Ty::Str,
            "Bool"   => Ty::Bool,
            "Nil"    => Ty::Nil,
            // Голий `Fn` — «будь-яка функція» (порожній список параметрів + невідоме повернення)
            "Fn"     => Ty::Fn(vec![], Box::new(Ty::Unknown)),
            n if n.len() == 1 && n.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
                 && !is_declared_type(n) => {
                Ty::Generic(n.to_string())
            }
            n        => Ty::Struct(n.to_string()),
        },
        TypeExpr::Func(params, ret) => Ty::Fn(
            params.iter().map(ty_from_ast).collect(),
            Box::new(ret.as_ref().map(|r| ty_from_ast(r)).unwrap_or(Ty::Unknown)),
        ),
        TypeExpr::Generic(name, args) => match name.as_str() {
            "Result" => {
                let ok  = args.get(0).map(ty_from_ast).unwrap_or(Ty::Unknown);
                let err = args.get(1).map(ty_from_ast).unwrap_or(Ty::Unknown);
                Ty::Result(Box::new(ok), Box::new(err))
            }
            "List" => {
                let inner = args.get(0).map(ty_from_ast).unwrap_or(Ty::Unknown);
                Ty::List(Box::new(inner))
            }
            "Map" => {
                let k = args.get(0).map(ty_from_ast).unwrap_or(Ty::Unknown);
                let v = args.get(1).map(ty_from_ast).unwrap_or(Ty::Unknown);
                Ty::Map(Box::new(k), Box::new(v))
            }
            n => Ty::Struct(n.to_string()),
        },
    }
}

/// Тип результату для вбудованих функцій, де він залежить від аргументів (Map).
fn builtin_ret_ty(name: &str, args: &[Ty]) -> Option<Ty> {
    match name {
        "typeOf" => return Some(Ty::Str),
        "toInt" => return Some(Ty::Int),
        "bytes" | "bytesSlice" => return Some(Ty::Bytes),
        "bytesToHex" => return Some(Ty::Str),
        "bytesToList" => return Some(Ty::List(Box::new(Ty::Number))),
        "bytesFromHex" | "bytesFromList" | "readBytes" => return Some(Ty::Result(Box::new(Ty::Bytes), Box::new(Ty::Str))),
        "bytesToString" => return Some(Ty::Result(Box::new(Ty::Str), Box::new(Ty::Str))),
        "writeBytes" => return Some(Ty::Result(Box::new(Ty::Nil), Box::new(Ty::Str))),
        _ => {}
    }
    let (k, v) = match args.first() {
        Some(Ty::Map(k, v)) => (k.clone(), v.clone()),
        _ => return None,
    };
    Some(match name {
        "keys"      => Ty::List(k),
        "values"    => Ty::List(v),
        "entries"   => Ty::List(Box::new(Ty::List(Box::new(Ty::Unknown)))),
        "mapHas"    => Ty::Bool,
        "mapGet" | "mapDelete" => *v,
        "mapSet" | "mapMerge"  => args[0].clone(),
        "len"       => Ty::Number,
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Середовище типів
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct TyEnv {
    scopes: Vec<HashMap<String, Ty>>,
}

impl TyEnv {
    fn new() -> Self {
        TyEnv { scopes: vec![HashMap::new()] }
    }

    fn push(&mut self) { self.scopes.push(HashMap::new()); }
    fn pop(&mut self)  { self.scopes.pop(); }

    fn define(&mut self, name: &str, ty: Ty) {
        self.scopes.last_mut().unwrap().insert(name.to_string(), ty);
    }

    fn lookup(&self, name: &str) -> Option<&Ty> {
        for scope in self.scopes.iter().rev() {
            if let Some(t) = scope.get(name) {
                return Some(t);
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Typechecker
// ---------------------------------------------------------------------------

pub struct Typechecker {
    fn_sigs:        HashMap<String, (Vec<Ty>, Ty)>,
    struct_fields:  HashMap<String, HashMap<String, Ty>>,
    enum_variants:  HashMap<String, Vec<String>>,
    /// "Enum.Variant" -> типи даних
    enum_payloads:  HashMap<String, Vec<Ty>>,
    /// interface -> [(метод, типи параметрів без self, тип результату)]
    interfaces:     HashMap<String, Vec<(String, Vec<Ty>, Ty)>>,
    /// struct_type_params: struct name -> [param names]
    struct_type_params: HashMap<String, Vec<String>>,
    /// var_generic_map: variable name -> {T -> concrete type}
    var_generic_map: HashMap<String, HashMap<String, Ty>>,
    /// Імена `const` у поточній функції.
    consts: std::collections::HashSet<String>,
    /// Перевіряти, що імена функцій/змінних визначені. LSP вимикає це для файлу з `import`:
    /// він аналізує один файл і не знає імпортованих імен.
    strict_names: bool,
    errors:         Vec<TypeError>,
    loop_depth:     usize,
}

impl Typechecker {
    pub fn new() -> Self {
        Typechecker {
            fn_sigs:            HashMap::new(),
            struct_fields:      HashMap::new(),
            enum_variants:      HashMap::new(),
            enum_payloads:      HashMap::new(),
            interfaces:         HashMap::new(),
            struct_type_params: HashMap::new(),
            var_generic_map:    HashMap::new(),
            consts:             Default::default(),
            errors:             Vec::new(),
            loop_depth:         0,
            strict_names:       true,
        }
    }

    /// Вимикає перевірку визначеності імен (для аналізу одного файлу з невирішеними `import`).
    pub fn without_name_checks(mut self) -> Self { self.strict_names = false; self }

    /// Ім'я, яке рантайм знає без оголошення в користувацькому коді: struct/enum, вбудовані
    /// функції (звичайні й «призупиняючі»), службові `__…`.
    fn is_known_global(&self, name: &str) -> bool {
        self.fn_sigs.contains_key(name)
            || is_declared_type(name)
            || name.starts_with("__")
            || crate::stdlib::is_builtin(name)
            || crate::compiler::bytecode::is_suspending_builtin(name)
    }

    /// Повідомляє про невизначене ім'я з підказкою «можливо, ви мали на увазі…».
    fn undefined_name(&mut self, name: &str, what: &str, env: &TyEnv, span: &Span) {
        if !self.strict_names { return; }
        let mut cands: Vec<String> = self.fn_sigs.keys().filter(|k| !k.contains('.')).cloned().collect();
        cands.extend(DECLARED_TYPES.with(|d| d.borrow().iter().cloned().collect::<Vec<_>>()));
        for scope in &env.scopes { cands.extend(scope.keys().cloned()); }
        cands.extend(crate::lsp::BUILTINS.iter().map(|s| s.to_string()));
        let hint = cands.iter()
            .map(|c| (edit_distance(name, c), c))
            // Відстань 2 допускаємо лише для довших імен: `foo` -> `cos` — це шум, а не підказка.
            .filter(|(d, _)| *d == 1 || (*d == 2 && name.chars().count() >= 6))
            .min_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)))
            .map(|(_, c)| format!(". Можливо, ви мали на увазі '{}'?", c))
            .unwrap_or_default();
        self.error(format!("Невизначена {} '{}'{}", what, name, hint), span);
    }

    fn error(&mut self, msg: impl Into<String>, span: &Span) {
        self.errors.push(TypeError {
            message: msg.into(),
            line:    span.line,
            col:     span.col,
        });
    }

    pub fn check(mut self, program: &Program) -> TR<()> {
        DECLARED_TYPES.with(|d| {
            let mut d = d.borrow_mut();
            d.clear();
            for item in &program.items {
                match item {
                    Item::Struct(s) => { d.insert(s.name.clone()); }
                    Item::Enum(e)   => { d.insert(e.name.clone()); }
                    Item::Interface(i) => { d.insert(i.name.clone()); }
                    _ => {}
                }
            }
        });
        // Прохід 1: реєструємо сигнатури
        for item in &program.items {
            match item {
                Item::Fn(f) => {
                    let params: Vec<Ty> = f.params.iter().map(|p| ty_from_ast(&p.ty)).collect();
                    let ret = ty_from_ast(&f.return_type);
                    if self.fn_sigs.contains_key(&f.name) {
                        self.errors.push(TypeError {
                            message: format!("функція '{}' оголошена кілька разів", f.name),
                            line: f.span.line, col: f.span.col,
                        });
                    }
                    self.fn_sigs.insert(f.name.clone(), (params, ret));
                }
                Item::Struct(s) => {
                    let mut fields = HashMap::new();
                    for field in &s.fields {
                        fields.insert(field.name.clone(), ty_from_ast(&field.ty));
                    }
                    self.struct_fields.insert(s.name.clone(), fields);
                    // Реєструємо generic параметри struct
                    if !s.type_params.is_empty() {
                        self.struct_type_params.insert(s.name.clone(), s.type_params.clone());
                    }
                }
                Item::Enum(e) => {
                    self.enum_variants.insert(e.name.clone(), e.variants.clone());
                    for (v, p) in e.variants.iter().zip(e.payloads.iter()) {
                        if !p.is_empty() {
                            self.enum_payloads.insert(format!("{}.{}", e.name, v), p.iter().map(ty_from_ast).collect());
                        }
                    }
                }
                Item::Interface(i) => {
                    let ms = i.methods.iter().map(|m| (
                        m.name.clone(),
                        m.params.iter().map(|p| ty_from_ast(&p.ty)).collect::<Vec<_>>(),
                        ty_from_ast(&m.return_type),
                    )).collect();
                    self.interfaces.insert(i.name.clone(), ms);
                }
                Item::Import(_) => {}
            }
        }

        // Прохід 2: перевіряємо тіла функцій
        for item in &program.items {
            if let Item::Fn(f) = item {
                self.check_fn(f);
            }
        }

        // Перевірка resilience: resilient fn повинна мати deadline
        for item in &program.items {
            if let Item::Fn(f) = item {
                if f.is_resilient {
                    let has_deadline = f.modifiers.iter().any(|m| matches!(m, Modifier::Deadline(_)));
                    if !has_deadline {
                        self.errors.push(TypeError {
                            message: format!(
                                "resilient fn '{}': відсутній deadline. \
                                 Без deadline функція може висіти нескінченно.",
                                f.name
                            ),
                            line: f.span.line,
                            col:  f.span.col,
                        });
                    }
                }
            }
        }

        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(self.errors)
        }
    }

    fn is_variant_name(&self, name: &str) -> bool {
        self.enum_variants.values().any(|vs| vs.iter().any(|v| v == name))
    }

    /// Визначає імена, які вводить патерн, з типами (де вони відомі), і перевіряє арність.
    fn bind_pattern(&mut self, p: &Pattern, ty: &Ty, env: &mut TyEnv, span: &Span) {
        match p {
            Pattern::Bind(n) if !self.is_variant_name(n) => env.define(n, ty.clone()),
            Pattern::Ctor(n, inner) => {
                let t = self.variant_payload(ty, n).into_iter().next().unwrap_or(Ty::Unknown);
                self.bind_pattern(inner, &t, env, span)
            }
            Pattern::Data(vn, subs) => {
                let tys = match ty {
                    Ty::Enum(en) | Ty::Struct(en) => self.enum_payloads.get(&format!("{}.{}", en, vn)).cloned(),
                    _ => None,
                };
                if let Some(t) = &tys {
                    if t.len() != subs.len() {
                        self.errors.push(TypeError {
                            message: format!("варіант '{}' має {} значень, у патерні {}", vn, t.len(), subs.len()),
                            line: span.line, col: span.col,
                        });
                    }
                }
                for (i, s) in subs.iter().enumerate() {
                    let t = tys.as_ref().and_then(|t| t.get(i).cloned()).unwrap_or(Ty::Unknown);
                    self.bind_pattern(s, &t, env, span);
                }
            }
            _ => {}
        }
    }

    /// Приводить патерн до канонічного вигляду: (ім'я варіанту, підпатерни) або None (підходить усьому).
    fn variant_of(&self, p: &Pattern) -> Option<Option<(String, Vec<Pattern>)>> {
        match p {
            Pattern::Wildcard => Some(None),
            Pattern::Bind(n) if !self.is_variant_name(n) => Some(None),
            Pattern::Bind(n) => Some(Some((n.clone(), vec![]))),
            Pattern::Variant(n) => Some(Some((n.rsplit('.').next().unwrap_or(n).to_string(), vec![]))),
            Pattern::Ctor(n, inner) => Some(Some((n.clone(), vec![(**inner).clone()]))),
            Pattern::Data(n, subs) => Some(Some((n.clone(), subs.clone()))),
            Pattern::Literal(_) => None, // літерал не покриває тип повністю
        }
    }

    /// Типи даних варіанту `v` типу `ty` (для Result — один Unknown).
    fn variant_payload(&self, ty: &Ty, v: &str) -> Vec<Ty> {
        match ty {
            Ty::Enum(n) | Ty::Struct(n) => self.enum_payloads.get(&format!("{}.{}", n, v)).cloned().unwrap_or_default(),
            Ty::Result(ok, err) => vec![if v == "Ok" { (**ok).clone() } else { (**err).clone() }],
            _ => vec![],
        }
    }

    /// Рядки таблиці патернів, що лишаються, коли перша колонка — варіант `v`.
    fn specialize_rows(&self, rows: &[Vec<Pattern>], ty: &Ty, v: &str) -> (Vec<Vec<Pattern>>, Vec<Ty>) {
        let tys = self.variant_payload(ty, v);
        let arity = tys.len();
        let mut out = Vec::new();
        for r in rows {
            match self.variant_of(&r[0]) {
                Some(None) => {
                    let mut nr = vec![Pattern::Wildcard; arity];
                    nr.extend_from_slice(&r[1..]);
                    out.push(nr);
                }
                Some(Some((n, subs))) if n == v => {
                    let mut nr = subs;
                    nr.resize(arity.max(nr.len()), Pattern::Wildcard);
                    nr.extend_from_slice(&r[1..]);
                    out.push(nr);
                }
                _ => {}
            }
        }
        (out, tys)
    }

    /// Чи покривають рядки всі значення (класична перевірка повноти по матриці патернів).
    fn exhaustive(&self, rows: Vec<Vec<Pattern>>, tys: Vec<Ty>) -> bool {
        if tys.is_empty() && rows.first().map_or(true, |r| r.is_empty()) {
            return !rows.is_empty();
        }
        if rows.is_empty() { return false; }
        // Перші колонки типу; якщо типів менше, ніж колонок (невідома арність) — Unknown.
        let width = rows[0].len();
        let mut tys = tys;
        tys.resize(width, Ty::Unknown);
        let t0 = tys[0].clone();
        let variants: Option<Vec<String>> = match &t0 {
            Ty::Enum(n) | Ty::Struct(n) => self.enum_variants.get(n.as_str()).cloned(),
            Ty::Result(..) => Some(vec!["Ok".to_string(), "Err".to_string()]),
            _ => None,
        };
        match variants {
            Some(vs) => vs.iter().all(|v| {
                let (nr, mut ntys) = self.specialize_rows(&rows, &t0, v);
                ntys.extend_from_slice(&tys[1..]);
                self.exhaustive(nr, ntys)
            }),
            None => {
                // Тип без перелічуваних варіантів: лишаємо рядки, де перша колонка підходить усьому.
                let nr: Vec<Vec<Pattern>> = rows.iter()
                    .filter(|r| matches!(self.variant_of(&r[0]), Some(None)))
                    .map(|r| r[1..].to_vec())
                    .collect();
                self.exhaustive(nr, tys[1..].to_vec())
            }
        }
    }

    fn check_fn(&mut self, f: &FnDecl) {
        self.consts.clear();
        let mut env = TyEnv::new();

        // Параметри в scope
        for p in &f.params {
            env.define(&p.name, ty_from_ast(&p.ty));
        }

        let expected_ret = ty_from_ast(&f.return_type);
        // Вирази в модифікаторах бачать параметри; невідомі імена й невідповідність типу fallback — помилки.
        for m in &f.modifiers {
            match m {
                Modifier::Fallback(e) | Modifier::EmergencyFallback(e) => {
                    let t = self.infer_expr(e, &env);
                    // `fallback(ім'я_функції)`: викликається з тими самими аргументами — порівнюємо її результат
                    let t = if let Ty::Fn(_, r) = t { *r } else { t };
                    if !matches!(t, Ty::Unknown) && !matches!(expected_ret, Ty::Unknown)
                        && !self.types_compatible(&t, &expected_ret) {
                        let sp = e.span();
                        self.errors.push(TypeError {
                            message: format!("fn '{}': fallback має тип {}, а функція повертає {}", f.name, t, expected_ret),
                            line: sp.line, col: sp.col,
                        });
                    }
                }
                Modifier::Idempotent { key } => { self.infer_expr(key, &env); }
                _ => {}
            }
        }
        self.check_block(&f.body, &mut env, &expected_ret, &f.span);
        // Усі шляхи мають закінчуватись `return`: інакше функція мовчки поверне nil.
        if !matches!(expected_ret, Ty::Nil | Ty::Unknown | Ty::Generic(_)) && falls_through(&f.body) {
            self.errors.push(TypeError {
                message: format!("fn '{}': не всі шляхи виконання повертають значення типу {}", f.name, expected_ret),
                line: f.span.line, col: f.span.col,
            });
        }
    }

    fn check_block(&mut self, block: &Block, env: &mut TyEnv, ret_ty: &Ty, _span: &Span) {
        env.push();
        for stmt in block {
            self.check_stmt(stmt, env, ret_ty);
        }
        env.pop();
    }

    fn check_stmt(&mut self, stmt: &Stmt, env: &mut TyEnv, ret_ty: &Ty) {
        match stmt {
            Stmt::Let { name, ty: declared, value, span, constant } => {
                if *constant { self.consts.insert(name.clone()); } else { self.consts.remove(name); }
                let mut ty = self.infer_expr(value, env);
                // Анотація: перевіряємо значення і надалі використовуємо ДЕКЛАРОВАНИЙ тип
                // (важливо для порожніх `[]` і `{}`, чий тип інакше невідомий).
                if let Some(decl) = declared {
                    let decl_ty = ty_from_ast(decl);
                    if !self.types_compatible(&ty, &decl_ty) {
                        self.errors.push(TypeError {
                            message: format!("let {}: очікується {}, отримано {}", name, decl_ty, ty),
                            line: span.line, col: span.col,
                        });
                    }
                    ty = decl_ty;
                }
                // Якщо це generic struct — зберігаємо прив'язку T -> конкретний тип
                if let Expr::Call { callee, args, .. } = value {
                    if let Expr::Ident(struct_name, _) = callee.as_ref() {
                        if let Some(type_params) = self.struct_type_params.get(struct_name.as_str()).cloned() {
                            let mut generic_map = HashMap::new();
                            for (param, arg) in type_params.iter().zip(args.iter()) {
                                let arg_ty = self.infer_expr(arg, env);
                                generic_map.insert(param.clone(), arg_ty);
                            }
                            self.var_generic_map.insert(name.clone(), generic_map);
                        }
                    }
                }
                env.define(name, ty);
            }

            Stmt::Return { value, span } => {
                let ty = self.infer_expr(value, env);
                if !self.types_compatible(&ty, ret_ty) {
                    self.errors.push(TypeError {
                        message: format!(
                            "return: очікується {}, отримано {}",
                            ret_ty, ty
                        ),
                        line: span.line,
                        col:  span.col,
                    });
                }
            }

            Stmt::If { cond, then_body, else_body, span, .. } => {
                let cond_ty = self.infer_expr(cond, env);
                if !matches!(cond_ty, Ty::Bool | Ty::Unknown) {
                    self.errors.push(TypeError {
                        message: format!("умова if має бути Bool, отримано {}", cond_ty),
                        line: span.line,
                        col:  span.col,
                    });
                }
                self.check_block(then_body, env, ret_ty, span);
                if let Some(else_b) = else_body {
                    self.check_block(else_b, env, ret_ty, span);
                }
            }

            Stmt::While { cond, body, span, .. } => {
                let cond_ty = self.infer_expr(cond, env);
                if !matches!(cond_ty, Ty::Bool | Ty::Unknown) {
                    self.errors.push(TypeError {
                        message: format!("умова while має бути Bool, отримано {}", cond_ty),
                        line: span.line,
                        col:  span.col,
                    });
                }
                self.loop_depth += 1;
                self.check_block(body, env, ret_ty, span);
                self.loop_depth -= 1;
            }

            Stmt::Break { span } | Stmt::Continue { span } => {
                if self.loop_depth == 0 {
                    self.errors.push(TypeError {
                        message: "break/continue поза циклом".to_string(),
                        line: span.line, col: span.col,
                    });
                }
            }

            Stmt::For { var, iter, body, span, .. } => {
                let iter_ty = self.infer_expr(iter, env);
                let elem_ty = match &iter_ty {
                    Ty::List(inner) => *inner.clone(),
                    Ty::Map(k, _)   => *k.clone(),   // for (k in map) перебирає ключі
                    Ty::Str         => Ty::Str,      // for (c in "abc") перебирає символи
                    Ty::Unknown     => Ty::Unknown,
                    other           => {
                        self.errors.push(TypeError {
                            message: format!("for: ітерувати можна List, Map (ключі) або String, отримано {}", other),
                            line: span.line,
                            col:  span.col,
                        });
                        Ty::Unknown
                    }
                };
                env.push();
                env.define(var, elem_ty);
                self.loop_depth += 1;
                self.check_block(body, env, ret_ty, span);
                self.loop_depth -= 1;
                env.pop();
            }

            Stmt::Assign { target, value, span, .. } => {
                if let Expr::Ident(n, _) = target {
                    if self.consts.contains(n) {
                        self.errors.push(TypeError {
                            message: format!("'{}' оголошено через const — присвоїти значення вдруге не можна", n),
                            line: span.line, col: span.col,
                        });
                    }
                }
                let val_ty = self.infer_expr(value, env);
                let tgt_ty = self.infer_expr(target, env);
                // `s = s + …` для рядка: компілятор замінить копіювання на дописування на місці.
                if let (Expr::Ident(n, _), Ty::Str) = (target, &tgt_ty) {
                    if let Some((l, _)) = crate::parser::ast::add_spine(value) {
                        if l == n { string_appends().lock().unwrap_or_else(|p| p.into_inner()).insert((n.clone(), value.span().line, 0)); }
                    }
                }
                if !self.types_compatible(&val_ty, &tgt_ty) && !matches!(tgt_ty, Ty::Unknown) {
                    self.errors.push(TypeError {
                        message: format!(
                            "присвоєння: несумісні типи {} і {}",
                            tgt_ty, val_ty
                        ),
                        line: span.line,
                        col:  span.col,
                    });
                }
            }

            Stmt::Expr(e) => {
                let t = self.infer_expr(e, env);
                // Результат-помилка, відкинутий мовчки, — типове джерело «saved ok» після невдачі.
                if matches!(t, Ty::Result(..)) && matches!(e, Expr::Call { .. }) {
                    let sp = e.span();
                    self.errors.push(TypeError {
                        message: "значення Result проігноровано: обробіть його (`?`, `match`) або запишіть у змінну `let _r = ...`".to_string(),
                        line: sp.line, col: sp.col,
                    });
                }
            }
        }
    }

    fn infer_expr(&mut self, expr: &Expr, env: &TyEnv) -> Ty {
        match expr {
            Expr::Number(_, _)    => Ty::Number,
            Expr::Int(_, _)       => Ty::Int,
            Expr::StringLit(_, _) => Ty::Str,
            Expr::Bool(_, _)      => Ty::Bool,

            Expr::Ident(name, _span) => {
                if let Some(ty) = env.lookup(name) {
                    ty.clone()
                } else if name == "nil" {
                    Ty::Nil
                } else if let Some((params, ret)) = self.fn_sigs.get(name).cloned() {
                    Ty::Fn(params, Box::new(ret))
                } else if self.struct_fields.contains_key(name.as_str()) {
                    // Конструктор struct
                    Ty::Struct(name.clone())
                } else {
                    // enum, вбудована функція — відомі; решта — невизначене ім'я.
                    if !self.is_known_global(name) {
                        self.undefined_name(name, "змінна чи функція", env, _span);
                    }
                    Ty::Unknown
                }
            }

            Expr::ResultCtor { variant, value, .. } => {
                let inner = self.infer_expr(value, env);
                match variant {
                    ResultVariant::Ok  => Ty::Result(Box::new(inner), Box::new(Ty::Unknown)),
                    ResultVariant::Err => Ty::Result(Box::new(Ty::Unknown), Box::new(inner)),
                }
            }

            Expr::BinOp { op, left, right, span } => {
                let l = self.infer_expr(left, env);
                let r = self.infer_expr(right, env);
                match op {
                    BinOp::Add => {
                        match (&l, &r) {
                            (Ty::Number, Ty::Number) => Ty::Number,
                            (Ty::Int, Ty::Int) => Ty::Int,
                            (Ty::Bytes, Ty::Bytes) => Ty::Bytes,
                            (Ty::Int, Ty::Number) | (Ty::Number, Ty::Int) => {
                                self.errors.push(TypeError {
                                    message: "не можна змішувати Int і Number: використайте toInt(…) або toNumber(…)".into(),
                                    line: span.line, col: span.col,
                                });
                                Ty::Unknown
                            }
                            (Ty::Str, _) | (_, Ty::Str) => Ty::Str,
                            (Ty::Unknown, _) | (_, Ty::Unknown) => Ty::Unknown,
                            _ => {
                                self.errors.push(TypeError {
                                    message: format!("+ не підтримується між {} і {}", l, r),
                                    line: span.line, col: span.col,
                                });
                                Ty::Unknown
                            }
                        }
                    }
                    BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                        if matches!((&l, &r), (Ty::Int, Ty::Int)) { return Ty::Int; }
                        if matches!((&l, &r), (Ty::Int, Ty::Number) | (Ty::Number, Ty::Int)) {
                            self.errors.push(TypeError {
                                message: "не можна змішувати Int і Number: використайте toInt(…) або toNumber(…)".into(),
                                line: span.line, col: span.col,
                            });
                            return Ty::Unknown;
                        }
                        if !matches!((&l, &r), (Ty::Number, Ty::Number) | (Ty::Unknown, _) | (_, Ty::Unknown)) {
                            self.errors.push(TypeError {
                                message: format!("арифметика тільки для Number, отримано {} і {}", l, r),
                                line: span.line, col: span.col,
                            });
                        }
                        Ty::Number
                    }
                    BinOp::Eq | BinOp::NotEq => Ty::Bool,
                    BinOp::And | BinOp::Or => {
                        // && і || — обидва операнди мають бути Bool або Unknown
                        Ty::Bool
                    }
                    BinOp::Lt | BinOp::Gt | BinOp::LtEq | BinOp::GtEq => {
                        if !matches!((&l, &r), (Ty::Number, Ty::Number) | (Ty::Int, Ty::Int) | (Ty::Unknown, _) | (_, Ty::Unknown)) {
                            self.errors.push(TypeError {
                                message: format!("порівняння тільки для Number, отримано {} і {}", l, r),
                                line: span.line, col: span.col,
                            });
                        }
                        Ty::Bool
                    }
                    BinOp::BitAnd | BinOp::BitOr | BinOp::BitXor | BinOp::Shl | BinOp::Shr => {
                        if matches!((&l, &r), (Ty::Int, Ty::Int)) || (matches!(op, BinOp::Shl | BinOp::Shr) && matches!((&l, &r), (Ty::Int, Ty::Number))) {
                            return Ty::Int;
                        }
                        if !matches!((&l, &r), (Ty::Number, Ty::Number) | (Ty::Unknown, _) | (_, Ty::Unknown)) {
                            self.errors.push(TypeError {
                                message: format!("бітові оператори тільки для Number, отримано {} і {}", l, r),
                                line: span.line, col: span.col,
                            });
                        }
                        Ty::Number
                    }
                }
            }

            Expr::Neg { expr, span } => {
                let t = self.infer_expr(expr, env);
                if matches!(t, Ty::Int) { return Ty::Int; }
                if !matches!(t, Ty::Number | Ty::Unknown) {
                    self.errors.push(TypeError {
                        message: format!("унарний мінус тільки для Number або Int, отримано {}", t),
                        line: span.line, col: span.col,
                    });
                }
                Ty::Number
            }

            Expr::BitNot { expr, span } => {
                let t = self.infer_expr(expr, env);
                if matches!(t, Ty::Int) { return Ty::Int; }
                if !matches!(t, Ty::Number | Ty::Unknown) {
                    self.errors.push(TypeError {
                        message: format!("`~` тільки для Number або Int, отримано {}", t),
                        line: span.line, col: span.col,
                    });
                }
                Ty::Number
            }

            Expr::Not { expr, .. } => {
                self.infer_expr(expr, env);
                Ty::Bool
            }

            Expr::Try { expr, span } => {
                let t = self.infer_expr(expr, env);
                match t {
                    Ty::Result(ok, _) => *ok,
                    Ty::Unknown       => Ty::Unknown,
                    other => {
                        self.errors.push(TypeError {
                            message: format!("? можна застосувати тільки до Result<T,E>, отримано {}", other),
                            line: span.line, col: span.col,
                        });
                        Ty::Unknown
                    }
                }
            }

            Expr::Field { object, field, span } => {
                // Enum.Variant — спеціальний випадок: object це ім'я enum типу,
                // а не змінна. Перевіряємо це ДО infer_expr(object), щоб не
                // плутати з локальною змінною з тим самим ім'ям.
                if let Expr::Ident(name, _) = object.as_ref() {
                    if env.lookup(name).is_none() {
                        if let Some(variants) = self.enum_variants.get(name.as_str()).cloned() {
                            if !variants.iter().any(|v| v == field) {
                                self.errors.push(TypeError {
                                    message: format!(
                                        "Enum '{}' не має варіанту '{}'",
                                        name, field
                                    ),
                                    line: span.line, col: span.col,
                                });
                            }
                            if self.enum_payloads.contains_key(&format!("{}.{}", name, field)) {
                                self.errors.push(TypeError {
                                    message: format!("варіант '{}.{}' містить дані: {}.{}(…)", name, field, name, field),
                                    line: span.line, col: span.col,
                                });
                            }
                            return Ty::Enum(name.clone());
                        }
                    }
                }

                let obj_ty = self.infer_expr(object, env);
                let var_name = if let Expr::Ident(n, _) = object.as_ref() {
                    Some(n.clone())
                } else { None };
                match &obj_ty {
                    Ty::Struct(name) => {
                        if let Some(fields) = self.struct_fields.get(name.as_str()) {
                            let field_ty = fields.get(field.as_str()).cloned().unwrap_or_else(|| {
                                self.errors.push(TypeError {
                                    message: format!(
                                        "Struct '{}' не має поля '{}'",
                                        name, field
                                    ),
                                    line: span.line, col: span.col,
                                });
                                Ty::Unknown
                            });
                            if let Ty::Generic(ref param) = field_ty {
                                if let Some(ref var) = var_name {
                                    if let Some(gmap) = self.var_generic_map.get(var.as_str()) {
                                        if let Some(concrete) = gmap.get(param.as_str()) {
                                            return concrete.clone();
                                        }
                                    }
                                }
                            }
                            field_ty
                        } else {
                            Ty::Unknown
                        }
                    }
                    // `m.key` == m["key"]: доступний, коли ключі — String
                    Ty::Map(k, v) => {
                        if matches!(**k, Ty::Str | Ty::Unknown) {
                            *v.clone()
                        } else {
                            self.errors.push(TypeError {
                                message: format!(
                                    "доступ `.{}` до {} можливий лише для Map з ключами String",
                                    field, obj_ty
                                ),
                                line: span.line, col: span.col,
                            });
                            Ty::Unknown
                        }
                    }
                    Ty::Unknown => Ty::Unknown, // Unknown може мати будь-яке поле — не помилка
                    other => {
                        self.errors.push(TypeError {
                            message: format!("доступ до поля '{}' на не-struct {}", field, other),
                            line: span.line, col: span.col,
                        });
                        Ty::Unknown
                    }
                }
            }

            Expr::Call { callee, args, span } => {
                if let Expr::Ident(name, _) = callee.as_ref() {
                    // Конструктор struct
                    if self.struct_fields.contains_key(name.as_str()) {
                        let expected = self.struct_fields.get(name.as_str())
                            .map(|f| f.len()).unwrap_or(0);
                        if args.len() != expected {
                            self.errors.push(TypeError {
                                message: format!(
                                    "Struct '{}': очікується {} аргументів, передано {}",
                                    name, expected, args.len()
                                ),
                                line: span.line, col: span.col,
                            });
                        }
                        return Ty::Struct(name.clone());
                    }
                    // Звичайна функція
                    if let Some((param_tys, ret_ty)) = self.fn_sigs.get(name.as_str()).cloned() {
                        if args.len() != param_tys.len() {
                            self.errors.push(TypeError {
                                message: format!(
                                    "fn '{}': очікується {} аргументів, передано {}",
                                    name, param_tys.len(), args.len()
                                ),
                                line: span.line, col: span.col,
                            });
                        }
                        for (arg, expected) in args.iter().zip(param_tys.iter()) {
                            let arg_ty = self.infer_expr(arg, env);
                            if !self.types_compatible(&arg_ty, expected) {
                                self.errors.push(TypeError {
                                    message: {
                                        let mut m = format!("fn '{}': аргумент має тип {}, очікується {}", name, arg_ty, expected);
                                        if let (Ty::Struct(a), Ty::Struct(i)) = (&arg_ty, expected) {
                                            let miss = self.missing_methods(a, i);
                                            if self.interfaces.contains_key(i.as_str()) && !miss.is_empty() {
                                                m.push_str(&format!(" ('{}' не реалізує метод(и) інтерфейсу: {})", a, miss.join(", ")));
                                            }
                                        }
                                        m
                                    },
                                    line: span.line, col: span.col,
                                });
                            }
                        }
                        return ret_ty;
                    }
                }
                let arg_tys: Vec<Ty> = args.iter().map(|a| self.infer_expr(a, env)).collect();
                if let Expr::Ident(name, sp) = callee.as_ref() {
                    if let Some(t) = builtin_ret_ty(name, &arg_tys) { return t; }
                    // Локальна змінна (замикання, параметр `Fn`) — не помилка.
                    if env.lookup(name).is_none() && !self.is_known_global(name) {
                        self.undefined_name(name, "функція", env, sp);
                    }
                }
                Ty::Unknown
            }

            Expr::MethodCall { object, method, args, span } => {
                // Конструктор варіанту enum з даними
                {
                    if let Expr::Ident(en, _) = object.as_ref() {
                        if env.lookup(en).is_none() {
                            if let Some(tys) = self.enum_payloads.get(&format!("{}.{}", en, method)).cloned() {
                                if tys.len() != args.len() {
                                    self.errors.push(TypeError {
                                        message: format!("'{}.{}' очікує {} значень, передано {}", en, method, tys.len(), args.len()),
                                        line: span.line, col: span.col,
                                    });
                                }
                                for (a, t) in args.iter().zip(tys.iter()) {
                                    let at = self.infer_expr(a, env);
                                    if !self.types_compatible(&at, t) {
                                        self.errors.push(TypeError {
                                            message: format!("'{}.{}': очікується {}, отримано {}", en, method, t, at),
                                            line: span.line, col: span.col,
                                        });
                                    }
                                }
                                return Ty::Enum(en.clone());
                            }
                        }
                    }
                }
                let obj_ty = self.infer_expr(object, env);
                for a in args { self.infer_expr(a, env); }
                match &obj_ty {
                    Ty::Struct(name) if self.interfaces.contains_key(name.as_str()) => {
                        match self.interfaces[name.as_str()].iter().find(|(m, _, _)| m == method) {
                            Some((_, params, ret)) => {
                                if params.len() != args.len() {
                                    self.errors.push(TypeError {
                                        message: format!("'{}.{}' очікує {} аргументів, передано {}", name, method, params.len(), args.len()),
                                        line: span.line, col: span.col,
                                    });
                                }
                                ret.clone()
                            }
                            None => {
                                self.errors.push(TypeError {
                                    message: format!("інтерфейс '{}' не має методу '{}'", name, method),
                                    line: span.line, col: span.col,
                                });
                                Ty::Unknown
                            }
                        }
                    }
                    Ty::Struct(name) => {
                        let method_name = format!("{}.{}", name, method);
                        if let Some((_, ret)) = self.fn_sigs.get(&method_name).cloned() {
                            {
                                let mut g = static_methods().lock().unwrap_or_else(|p| p.into_inner());
                                let e = g.entry((span.line, method.clone())).or_insert_with(|| Some(name.clone()));
                                if e.as_deref() != Some(name.as_str()) { *e = None; }
                            }
                            ret
                        } else {
                            // Відомий struct без такого методу й без поля-функції — помилка до запуску.
                            if let Some(fields) = self.struct_fields.get(name.as_str()) {
                                if !fields.contains_key(method.as_str()) {
                                    self.errors.push(TypeError {
                                        message: format!("Struct '{}' не має методу '{}'", name, method),
                                        line: span.line, col: span.col,
                                    });
                                }
                            }
                            Ty::Unknown
                        }
                    }
                    Ty::Str => match method.as_str() {
                        "len"        => Ty::Number,
                        "trim"       => Ty::Str,
                        "toUpper"    => Ty::Str,
                        "toLower"    => Ty::Str,
                        "contains"   => Ty::Bool,
                        "startsWith" => Ty::Bool,
                        "split"      => Ty::List(Box::new(Ty::Str)),
                        _ => Ty::Unknown,
                    },
                    Ty::List(_) => match method.as_str() {
                        "len"   => Ty::Number,
                        "push"  => obj_ty.clone(),
                        "pop"   => Ty::Unknown,
                        "first" => Ty::Unknown,
                        "last"  => Ty::Unknown,
                        _ => Ty::Unknown,
                    },
                    Ty::Map(k, v) => match method.as_str() {
                        "len"     => Ty::Number,
                        "keys"    => Ty::List(k.clone()),
                        "values"  => Ty::List(v.clone()),
                        "entries" => Ty::List(Box::new(Ty::List(Box::new(Ty::Unknown)))),
                        "has"     => Ty::Bool,
                        "get" | "delete" => *v.clone(),
                        "set" | "merge"  => obj_ty.clone(),
                        _ => Ty::Unknown,
                    },
                    _ => Ty::Unknown,
                }
            }

            Expr::Match { scrutinee, arms, span } => {
                let sc_ty = self.infer_expr(scrutinee, env);
                // Повнота: без `_` усі варіанти enum (або Ok і Err) мають бути покриті.
                if !arms.iter().any(|a| matches!(a.pattern, Pattern::Wildcard)) {
                    let all: Option<Vec<String>> = match &sc_ty {
                        Ty::Enum(n) | Ty::Struct(n) => self.enum_variants.get(n.as_str()).cloned(),
                        Ty::Result(..) => Some(vec!["Ok".to_string(), "Err".to_string()]),
                        _ => None,
                    };
                    if let Some(all) = all {
                        let rows: Vec<Vec<Pattern>> = arms.iter().map(|a| vec![a.pattern.clone()]).collect();
                        let missing: Vec<&String> = all.iter().filter(|v| {
                            let probe = self.specialize_rows(&rows, &sc_ty, v);
                            !self.exhaustive(probe.0, probe.1)
                        }).collect();
                        if !missing.is_empty() {
                            self.errors.push(TypeError {
                                message: format!("match не покриває: {} (додайте гілки або `_`)",
                                    missing.iter().map(|m| m.as_str()).collect::<Vec<_>>().join(", ")),
                                line: span.line, col: span.col,
                            });
                        }
                    }
                }
                let mut result_ty = Ty::Unknown;
                for arm in arms {
                    let mut arm_env = env.clone();
                    self.bind_pattern(&arm.pattern, &sc_ty, &mut arm_env, span);
                    let arm_ty = self.infer_expr(&arm.body, &arm_env);
                    // Пропускаємо arm якщо його тип Number і result_ty вже відомий
                    // (це arm з return statement, не значення match)
                    if matches!(result_ty, Ty::Unknown) || matches!(arm_ty, Ty::Unknown) {
                        if !matches!(arm_ty, Ty::Unknown) {
                            result_ty = arm_ty;
                        }
                    }
                }
                result_ty
            }

            Expr::Block { stmts, .. } => {
                // Власна область видимості; тип — тип останнього виразу-інструкції.
                // Тип повернення охоплюючої функції тут невідомий, тож `return` не звіряється.
                let mut inner = env.clone();
                inner.push();
                let n = stmts.len();
                let mut tail = Ty::Unknown;
                for (i, s) in stmts.iter().enumerate() {
                    if i + 1 == n {
                        if let Stmt::Expr(e) = s { tail = self.infer_expr(e, &inner); break; }
                    }
                    self.check_stmt(s, &mut inner, &Ty::Unknown);
                }
                tail
            }

            Expr::Spawn { fn_name, args, span } => {
                if env.lookup(fn_name).is_none() && !self.is_known_global(fn_name) {
                    self.undefined_name(fn_name, "функція", env, span);
                }
                if let Some((param_tys, _)) = self.fn_sigs.get(fn_name.as_str()).cloned() {
                    if args.len() != param_tys.len() {
                        self.errors.push(TypeError {
                            message: format!(
                                "spawn {}: очікується {} аргументів, передано {}",
                                fn_name, param_tys.len(), args.len()
                            ),
                            line: span.line, col: span.col,
                        });
                    }
                }
                for a in args { self.infer_expr(a, env); }
                Ty::Unknown // SpawnHandle — поки Unknown
            }

            Expr::Index { object, index, span } => {
                let obj_ty = self.infer_expr(object, env);
                let idx_ty = self.infer_expr(index, env);
                match obj_ty {
                    Ty::Map(k, v) => {
                        if !self.types_compatible(&idx_ty, &k) {
                            self.errors.push(TypeError {
                                message: format!(
                                    "ключ Map<{}, {}> має бути {}, отримано {}",
                                    k, v, k, idx_ty
                                ),
                                line: span.line, col: span.col,
                            });
                        }
                        *v
                    }
                    // Тип невідомий (напр. результат jsonParse): індекс може бути й ключем.
                    Ty::Unknown | Ty::Generic(_) => Ty::Unknown,
                    other => {
                        if !matches!(idx_ty, Ty::Number | Ty::Unknown) {
                            self.errors.push(TypeError {
                                message: format!("індекс має бути Number, отримано {}", idx_ty),
                                line: span.line, col: span.col,
                            });
                        }
                        match other {
                            Ty::List(inner) => *inner,
                            Ty::Str         => Ty::Str,
                            Ty::Bytes       => Ty::Number,
                            _               => Ty::Unknown,
                        }
                    }
                }
            }

            Expr::List(elems, lspan) => {
                let mut inner = elems.first().map(|e| self.infer_expr(e, env)).unwrap_or(Ty::Unknown);
                let mut seen = vec![inner.clone()];
                for e in elems.iter().skip(1) {
                    let t = self.infer_expr(e, env);
                    seen.push(t.clone());
                    if !self.types_compatible(&t, &inner) {
                        // Різні struct зі спільним інтерфейсом: список цього інтерфейсу.
                        if let Some(i) = self.common_interface(&seen) {
                            inner = Ty::Struct(i);
                            continue;
                        }
                        self.errors.push(TypeError {
                            message: format!("елементи списку мають різні типи: {} і {}", inner, t),
                            line: lspan.line, col: lspan.col,
                        });
                    }
                }
                Ty::List(Box::new(inner))
            }

            Expr::Lambda { params, ret, body, span } => {
                // Тіло бачить змінні охоплюючої області (вони захоплюються за значенням).
                let mut inner = env.clone();
                inner.push();
                let param_tys: Vec<Ty> = params.iter()
                    .map(|p| p.ty.as_ref().map(ty_from_ast).unwrap_or(Ty::Unknown))
                    .collect();
                for (p, ty) in params.iter().zip(param_tys.iter()) {
                    inner.define(&p.name, ty.clone());
                }
                let ret_ty = match body {
                    LambdaBody::Expr(e) => {
                        let t = self.infer_expr(e, &inner);
                        if let Some(r) = ret {
                            let declared = ty_from_ast(r);
                            if !self.types_compatible(&t, &declared) {
                                self.errors.push(TypeError {
                                    message: format!("лямбда: очікується {}, отримано {}", declared, t),
                                    line: span.line, col: span.col,
                                });
                            }
                            declared
                        } else { t }
                    }
                    LambdaBody::Block(stmts) => {
                        let declared = ret.as_ref().map(ty_from_ast).unwrap_or(Ty::Unknown);
                        self.check_block(stmts, &mut inner, &declared, span);
                        declared
                    }
                };
                Ty::Fn(param_tys, Box::new(ret_ty))
            }

            Expr::Map(entries, span) => {
                let mut key_ty: Option<Ty> = None;
                let mut val_ty: Option<Ty> = None;
                let (mut key_mixed, mut val_mixed) = (false, false);
                for (k, v) in entries {
                    let kt = self.infer_expr(k, env);
                    let vt = self.infer_expr(v, env);
                    if matches!(kt, Ty::List(_) | Ty::Map(..) | Ty::Struct(_) | Ty::Enum(_)
                                  | Ty::Nil | Ty::Fn(..) | Ty::Result(..)) {
                        self.errors.push(TypeError {
                            message: format!("ключ Map має бути String, Number або Bool, отримано {}", kt),
                            line: span.line, col: span.col,
                        });
                    }
                    match &key_ty { None => key_ty = Some(kt), Some(p) if *p != kt => key_mixed = true, _ => {} }
                    match &val_ty { None => val_ty = Some(vt), Some(p) if *p != vt => val_mixed = true, _ => {} }
                }
                let k = if key_mixed { Ty::Unknown } else { key_ty.unwrap_or(Ty::Unknown) };
                let v = if val_mixed { Ty::Unknown } else { val_ty.unwrap_or(Ty::Unknown) };
                Ty::Map(Box::new(k), Box::new(v))
            }
        }
    }

    /// Чи задовольняє struct `ty` інтерфейс `iface` (структурно: імена, кількість і типи параметрів, результат).
    fn implements(&self, ty: &str, iface: &str) -> bool {
        let Some(ms) = self.interfaces.get(iface) else { return false };
        if !self.struct_fields.contains_key(ty) { return false; }
        ms.iter().all(|(m, params, ret)| {
            match self.fn_sigs.get(&format!("{}.{}", ty, m)) {
                Some((ps, r)) => ps.len() == params.len() + 1
                    && ps.iter().skip(1).zip(params.iter()).all(|(a, b)| self.types_compatible(a, b))
                    && self.types_compatible(r, ret),
                None => false,
            }
        })
    }

    /// Методи інтерфейсу, яких бракує struct (для зрозумілого повідомлення).
    fn missing_methods(&self, ty: &str, iface: &str) -> Vec<String> {
        let Some(ms) = self.interfaces.get(iface) else { return vec![] };
        ms.iter().filter(|(m, params, ret)| match self.fn_sigs.get(&format!("{}.{}", ty, m)) {
            Some((ps, r)) => !(ps.len() == params.len() + 1
                && ps.iter().skip(1).zip(params.iter()).all(|(a, b)| self.types_compatible(a, b))
                && self.types_compatible(r, ret)),
            None => true,
        }).map(|(m, _, _)| m.clone()).collect()
    }

    /// Спільний інтерфейс для кількох struct-типів (для списків різних типів).
    fn common_interface(&self, tys: &[Ty]) -> Option<String> {
        let mut names: Vec<&String> = self.interfaces.keys().collect();
        names.sort();
        names.into_iter().find(|i| tys.iter().all(|t| match t {
            Ty::Struct(n) => n == *i || self.implements(n, i),
            _ => false,
        })).cloned()
    }

    fn types_compatible(&self, got: &Ty, expected: &Ty) -> bool {
        if matches!(got, Ty::Unknown) || matches!(expected, Ty::Unknown) {
            return true;
        }
        if matches!(got, Ty::Generic(_)) || matches!(expected, Ty::Generic(_)) {
            return true;
        }
        match (got, expected) {
            (Ty::Number, Ty::Number) => true,
            (Ty::Int,    Ty::Int)    => true,
            (Ty::Bytes,  Ty::Bytes)  => true,
            (Ty::Str,    Ty::Str)    => true,
            (Ty::Bool,   Ty::Bool)   => true,
            (Ty::Nil,    Ty::Nil)    => true,
            (Ty::Struct(a), Ty::Struct(b)) => a == b || self.implements(a, b),
            (Ty::Enum(a),   Ty::Enum(b))   => a == b,
            // Ім'я типу в анотації розв'язується як struct, поки не відомо, що це enum.
            (Ty::Struct(a), Ty::Enum(b)) | (Ty::Enum(a), Ty::Struct(b)) => a == b,
            (Ty::List(a),   Ty::List(b))   => self.types_compatible(a, b),
            (Ty::Map(k1, v1), Ty::Map(k2, v2)) => {
                self.types_compatible(k1, k2) && self.types_compatible(v1, v2)
            }
            // Функції: голий `Fn` приймає будь-яку; сигнатура `Fn(A) -> R` вимагає
            // однакової кількості параметрів і сумісних типів.
            (Ty::Fn(pg, rg), Ty::Fn(pe, re)) => {
                // «Голий» Fn з будь-якого боку (сигнатура невідома) сумісний з чим завгодно —
                // це стосується як параметрів функцій (`f: Fn`), так і функцій, що ПОВЕРТАЮТЬ
                // голий `Fn` (типовий випадок `fn makeAdder(...) -> Fn`).
                if pe.is_empty() && matches!(**re, Ty::Unknown) { return true; }
                if pg.is_empty() && matches!(**rg, Ty::Unknown) { return true; }
                pg.len() == pe.len()
                    && pg.iter().zip(pe.iter()).all(|(g, e)| self.types_compatible(e, g))
                    && self.types_compatible(rg, re)
            }
            (Ty::Result(ok1, err1), Ty::Result(ok2, err2)) => {
                self.types_compatible(ok1, ok2) && self.types_compatible(err1, err2)
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn check(src: &str) -> Result<(), Vec<TypeError>> {
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        Typechecker::new().check(&program)
    }

    #[test]
    fn test_valid_fn() {
        assert!(check("fn add(a: Number, b: Number) -> Number { return a }").is_ok());
    }

    #[test]
    fn test_missing_deadline() {
        let src = r#"
resilient fn getOrder(id: String) -> String
    retryBudget(3)
{
    return id
}
"#;
        let errs = check(src).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("deadline")));
    }

    #[test]
    fn test_wrong_arg_count() {
        let src = r#"
fn add(a: Number, b: Number) -> Number { return a }
fn main() -> Number { return add(1) }
"#;
        let errs = check(src).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("аргументів")));
    }

    #[test]
    fn test_struct_missing_field() {
        let src = r#"
struct Point { x: Number, y: Number }
fn test() -> Number {
    let p = Point(1, 2)
    return p.z
}
"#;
        let errs = check(src).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("поля")));
    }

    #[test]
    fn test_try_on_non_result() {
        let src = r#"
fn bad(x: Number) -> Number {
    return x?
}
"#;
        let errs = check(src).unwrap_err();
        assert!(errs.iter().any(|e| e.message.contains("Result")));
    }

    #[test]
    fn test_bare_fn_return_is_compatible_both_ways() {
        // Регресія: fn, що повертає голий `Fn`, не можна було передати туди,
        // де очікується конкретна сигнатура `Fn(Number) -> Number`.
        assert!(check(r#"
fn makeAdder(n: Number) -> Fn { return fn(x) => x + n }
fn applyTwice(f: Fn(Number) -> Number, x: Number) -> Number { return f(f(x)) }
fn main() -> Number { return applyTwice(makeAdder(1), 0) }
"#).is_ok());
    }

    #[test]
    fn test_lambda_and_fn_types() {
        assert!(check("fn ap(f: Fn(Number) -> Number, x: Number) -> Number { return f(x) }\nfn main() -> Number { return ap(fn(x) => x + 1, 2) }").is_ok());
        assert!(check("fn ap(f: Fn, x: Number) -> Number { return f(x) }\nfn main() -> Number { return ap(fn(a, b) => a, 2) }").is_ok()); // голий Fn — будь-яка
        // неправильна кількість параметрів
        let e = check("fn ap(f: Fn(Number) -> Number) -> Number { return f(1) }\nfn main() -> Number { return ap(fn(a, b) => a) }").unwrap_err();
        assert!(e[0].message.contains("очікується"), "{:?}", e);
        // передали не функцію
        assert!(check("fn ap(f: Fn(Number) -> Number) -> Number { return f(1) }\nfn main() -> Number { return ap(5) }").is_err());
        // повернення лямбди не того типу
        assert!(check("fn main() -> Number { let f = fn(x: Number) -> Number { return x }\n return 0 }").is_ok());
    }

    #[test]
    fn test_let_annotation_checked() {
        assert!(check("fn main() -> Number { let xs: List<Number> = []\n let m: Map<String, Number> = {}\n return 0 }").is_ok());
        assert!(check("fn main() -> Number { let s: String = 5\n return 0 }").is_err());
        // порожній Map з анотацією тепер захищає значення
        assert!(check("fn main() -> Number { let m: Map<String, Number> = {}\n m[\"a\"] = \"x\"\n return 0 }").is_err());
    }

    #[test]
    fn test_bitwise_type_errors() {
        assert!(check("fn main() -> Number { return 1 & 2 }").is_ok());
        assert!(check("fn main() -> Number { return ~1 }").is_ok());
        assert!(check(r#"fn main() -> Number { return "a" & 1 }"#).is_err());
        assert!(check(r#"fn main() -> Number { return ~"a" }"#).is_err());
    }
}

#[cfg(test)]
mod single_letter_type_tests {
    use super::*;

    fn check_src(src: &str) -> Result<(), Vec<String>> {
        let toks = crate::lexer::Lexer::new(src).tokenize().unwrap();
        let prog = crate::parser::Parser::new(toks).parse_program().unwrap();
        Typechecker::new().check(&prog).map_err(|e| e.into_iter().map(|x| x.message).collect())
    }

    #[test]
    fn single_letter_struct_name_is_a_struct_not_a_generic() {
        // Раніше: «доступ до поля 'x' на не-struct P».
        assert!(check_src("struct P { x: Number }\nfn f(a: P) -> Number {\n    return a.x\n}\nfn main() -> Number {\n    return f(P(1))\n}\n").is_ok());
        assert!(check_src("enum E { A, B }\nfn f(e: E) -> E {\n    return e\n}\nfn main() -> Number {\n    return 0\n}\n").is_ok());
    }

    #[test]
    fn real_generics_still_work_and_declared_names_do_not_leak_between_checks() {
        assert!(check_src("fn id<T>(x: T) -> T {\n    return x\n}\nfn main() -> Number {\n    return id(1)\n}\n").is_ok());
        // `T` оголошено структурою в ПЕРШІЙ програмі; у другій T знову дженерик.
        assert!(check_src("struct T { v: Number }\nfn main() -> Number {\n    return 0\n}\n").is_ok());
        assert!(check_src("fn id<T>(x: T) -> T {\n    return x\n}\nfn main() -> Number {\n    return id(2)\n}\n").is_ok());
    }
}

#[cfg(test)]
mod undefined_name_tests {
    use super::*;

    fn errs(src: &str) -> Vec<String> {
        let toks = crate::lexer::Lexer::new(src).tokenize().unwrap();
        let prog = crate::parser::Parser::new(toks).parse_program().unwrap();
        match Typechecker::new().check(&prog) { Ok(_) => vec![], Err(e) => e.into_iter().map(|x| x.message).collect() }
    }
    fn main_with(body: &str) -> String { format!("fn main() -> Number {{\n{body}\n    return 0\n}}\n") }

    #[test]
    fn undefined_function_variable_constructor_and_spawn_target_are_reported() {
        // Раніше всі чотири давали «✓ типи коректні», а падали лише під час виконання.
        for (src, what) in [
            (main_with("    let x = foo(1)"), "foo"),
            (main_with("    let x = y + 1"), "y"),
            (main_with("    let p = Q(1, 2)"), "Q"),
            (main_with("    let h = spawn nothere(1)"), "nothere"),
        ] {
            let e = errs(&src);
            assert!(e.iter().any(|m| m.contains("Невизначена") && m.contains(&format!("'{what}'"))), "{what}: {e:?}");
        }
    }

    #[test]
    fn defined_names_are_never_reported() {
        // Контроль: усе, що рантайм справді визнає, проходить.
        let src = "struct P { x: Number }\nenum Color { Red, Green }\n\
                   fn double(n: Number) -> Number {\n    return n * 2\n}\n\
                   fn apply(g: Fn(Number) -> Number, v: Number) -> Number {\n    return g(v)\n}\n\
                   fn main() -> Number {\n\
                   \x20   let f = fn(a: Number) => a + 1\n\
                   \x20   let p = P(1)\n    let c = Color.Red\n    let h = spawn double(2)\n\
                   \x20   let r = apply(double, f(2))\n    println(toString(r))\n    sleep(1)\n\
                   \x20   let items = [1, 2]\n    for (it in items) {\n        println(toString(it))\n    }\n\
                   \x20   return p.x\n}\n";
        assert_eq!(errs(src), Vec::<String>::new());
    }

    #[test]
    fn typo_gets_a_did_you_mean_hint() {
        let src = "fn compute(n: Number) -> Number {\n    return n\n}\nfn main() -> Number {\n    let value = 1\n    return compte(valu)\n}\n";
        let e = errs(src);
        assert!(e.iter().any(|m| m.contains("'compte'") && m.contains("Можливо") && m.contains("'compute'")), "{e:?}");
        assert!(e.iter().any(|m| m.contains("'valu'") && m.contains("'value'")), "{e:?}");
        // Без схожого імені підказки немає.
        let e = errs(&main_with("    let z = zzzzzz(1)"));
        assert!(e.iter().all(|m| !m.contains("Можливо")), "{e:?}");
        // Коротке ім'я не отримує випадкової підказки на відстані 2 (`foo` -> `cos`).
        let e = errs(&main_with("    let z = foo(1)"));
        assert!(e.iter().all(|m| !m.contains("Можливо")), "{e:?}");
    }

    #[test]
    fn name_checks_can_be_disabled_for_single_file_analysis() {
        let toks = crate::lexer::Lexer::new(&main_with("    let x = fromModule(1)")).tokenize().unwrap();
        let prog = crate::parser::Parser::new(toks).parse_program().unwrap();
        assert!(Typechecker::new().without_name_checks().check(&prog).is_ok());
        assert!(Typechecker::new().check(&prog).is_err());
    }

    #[test]
    fn edit_distance_basics() {
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("", "ab"), 2);
    }
}
