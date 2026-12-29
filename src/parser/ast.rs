#![allow(dead_code)] // span/name зберігаються для діагностик і LSP
/// AST Oberih.
/// Кожен вузол несе Span для діагностики.

#[derive(Debug, Clone)]
pub struct Span {
    pub line: usize,
    pub col: usize,
}

// ---------------------------------------------------------------------------
// Програма
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Program {
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub enum Item {
    Import(ImportDecl),
    Fn(FnDecl),
    Struct(StructDecl),
    Enum(EnumDecl),
    Interface(InterfaceDecl),
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ImportDecl {
    pub path: String,
    /// `import "x.obh" as m` — простір імен модуля.
    pub alias: Option<String>,
    pub span: Span,
}

// ---------------------------------------------------------------------------
// Функція
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct FnDecl {
    pub is_private:   bool,
    pub is_resilient: bool,
    pub name:         String,
    pub method_of:    Option<String>,   // fn Point.distance -> Some("Point")
    pub type_params:  Vec<String>,      // generics <T, U>
    pub params:       Vec<Param>,
    pub return_type:  TypeExpr,
    pub modifiers:    Vec<Modifier>,
    pub body:         Block,
    pub span:         Span,
    /// Рядок закриваючої `}` (потрібен форматеру для прив'язки коментарів).
    pub end_line:     usize,
}

#[derive(Debug, Clone)]
pub struct Param {
    pub name: String,
    pub ty:   TypeExpr,
    pub span: Span,
}

// ---------------------------------------------------------------------------
// Resilience модифікатори
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Modifier {
    Deadline(Duration),
    RetryBudget(u32),
    Retries(u32),
    Fallback(Box<Expr>),
    Timeout(Duration),
    CircuitBreaker { fail_threshold: u32, cooldown: Duration },
    Idempotent { key: Box<Expr> },
    Cache { ttl: Duration },
    EmergencyFallback(Box<Expr>),
    RateLimit { n: u32, per: Duration },
    Bulkhead { max_concurrent: u32 },
    Hedging { after: Duration },
    Durable,
    Traced,
    Budget { tokens: Option<f64>, cost: Option<f64> },
}

#[derive(Debug, Clone)]
pub struct Duration {
    pub value: f64,
    pub unit:  TimeUnit,
}

impl Duration {
    pub fn to_secs(&self) -> f64 {
        match self.unit {
            TimeUnit::Ms => self.value / 1000.0,
            TimeUnit::S  => self.value,
            TimeUnit::M  => self.value * 60.0,
        }
    }
}

#[derive(Debug, Clone)]
pub enum TimeUnit { Ms, S, M }

// ---------------------------------------------------------------------------
// Struct / Enum
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StructDecl {
    pub is_private:  bool,
    pub name:        String,
    pub type_params: Vec<String>,
    pub fields:      Vec<StructField>,
    pub span:        Span,
    pub end_line:    usize,
}

#[derive(Debug, Clone)]
pub struct StructField {
    pub name: String,
    pub ty:   TypeExpr,
    pub span: Span,
}

/// `interface Shape { fn area(self) -> Number }` — структурний інтерфейс (як у Go):
/// struct задовольняє його, якщо має методи з такими самими іменами й сигнатурами.
#[derive(Debug, Clone)]
pub struct InterfaceDecl {
    pub name:      String,
    pub methods:   Vec<MethodSig>,
    pub span:      Span,
    pub end_line:  usize,
}

#[derive(Debug, Clone)]
pub struct MethodSig {
    pub name:        String,
    /// Параметри без `self`.
    pub params:      Vec<Param>,
    pub return_type: TypeExpr,
    pub span:        Span,
}

#[derive(Debug, Clone)]
pub struct EnumDecl {
    pub name:     String,
    pub variants: Vec<String>,
    /// Типи даних кожного варіанту (паралельно з `variants`; порожній — без даних).
    pub payloads: Vec<Vec<TypeExpr>>,
    /// Рядок оголошення кожного варіанту (паралельно з `variants`).
    pub variant_lines: Vec<usize>,
    pub span:     Span,
    pub end_line: usize,
}

// ---------------------------------------------------------------------------
// Типи
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum TypeExpr {
    Simple(String),
    Generic(String, Vec<TypeExpr>),  // Result<T, E>, List<T>
    /// Тип функції: `Fn(Number, String) -> Bool` (`-> R` необов'язковий)
    Func(Vec<TypeExpr>, Option<Box<TypeExpr>>),
}

impl TypeExpr {
    pub fn name(&self) -> &str {
        match self {
            TypeExpr::Simple(n)     => n,
            TypeExpr::Generic(n, _) => n,
            TypeExpr::Func(..)      => "Fn",
        }
    }
}

// ---------------------------------------------------------------------------
// Блок і інструкції
// ---------------------------------------------------------------------------

pub type Block = Vec<Stmt>;

#[derive(Debug, Clone)]
pub enum Stmt {
    Let {
        name:  String,
        /// Необов'язкова анотація: `let xs: List<Number> = []`
        ty:    Option<TypeExpr>,
        value: Expr,
        span:  Span,
        /// `const x = …` — перез­присвоїти не можна.
        constant: bool,
    },
    Return {
        value: Expr,
        span:  Span,
    },
    If {
        cond:      Expr,
        then_body: Block,
        else_body: Option<Block>,
        span:      Span,
        /// Рядок `}` що закриває then-блок і рядок фінальної `}` всієї інструкції.
        then_end:  usize,
        end_line:  usize,
    },
    While {
        cond: Expr,
        body: Block,
        span: Span,
        end_line: usize,
    },
    For {
        var:  String,
        iter: Expr,
        body: Block,
        span: Span,
        end_line: usize,
    },
    Expr(Expr),  // виклик або присвоєння як інструкція
    Assign {
        target: Expr,  // lvalue: x, x.f, x[i]
        /// Для `x op= e` тут `x op e` (ціль обчислюється двічі); `compound` лише для форматера.
        value:  Expr,
        span:   Span,
        compound: Option<BinOp>,
    },
    Break    { span: Span },
    Continue { span: Span },
}

// ---------------------------------------------------------------------------
// Вирази
// ---------------------------------------------------------------------------

/// Параметр лямбди: тип необов'язковий (`fn(x) => x * 2`).
#[derive(Debug, Clone)]
pub struct LambdaParam {
    pub name: String,
    pub ty:   Option<TypeExpr>,
}

#[derive(Debug, Clone)]
pub enum LambdaBody {
    /// `fn(x) => x * 2`
    Expr(Box<Expr>),
    /// `fn(x) -> Number { return x * 2 }`
    Block(Vec<Stmt>),
}

#[derive(Debug, Clone)]
pub enum Expr {
    /// Анонімна функція. Захоплює змінні охоплюючої функції ЗА ЗНАЧЕННЯМ
    /// у момент створення (List/Map/struct — посилальні, тож їхні зміни видно).
    Lambda {
        params: Vec<LambdaParam>,
        ret:    Option<TypeExpr>,
        body:   LambdaBody,
        span:   Span,
    },
    // Літерали
    Number(f64, Span),
    Int(i64, Span),
    StringLit(String, Span),
    Bool(bool, Span),

    // Змінна або ім'я функції
    Ident(String, Span),

    // Ok(...) / Err(...)
    ResultCtor { variant: ResultVariant, value: Box<Expr>, span: Span },

    // Арифметика і порівняння
    BinOp { op: BinOp, left: Box<Expr>, right: Box<Expr>, span: Span },

    // Унарний мінус
    Neg { expr: Box<Expr>, span: Span },
    BitNot { expr: Box<Expr>, span: Span },

    // Логічне заперечення
    Not { expr: Box<Expr>, span: Span },

    // ? оператор
    Try { expr: Box<Expr>, span: Span },

    // Виклик функції: name(args)
    Call { callee: Box<Expr>, args: Vec<Expr>, span: Span },

    // Доступ до поля: expr.field
    Field { object: Box<Expr>, field: String, span: Span },

    // Виклик методу: expr.method(args)
    MethodCall { object: Box<Expr>, method: String, args: Vec<Expr>, span: Span },

    // Індекс: expr[i]
    Index { object: Box<Expr>, index: Box<Expr>, span: Span },

    // match expr { ... }
    Match { scrutinee: Box<Expr>, arms: Vec<MatchArm>, span: Span },

    // spawn fn(args)
    Spawn { fn_name: String, args: Vec<Expr>, span: Span },

    // Колекції
    List(Vec<Expr>, Span),
    Map(Vec<(Expr, Expr)>, Span),
    /// Блок інструкцій у позиції виразу (тіло гілки `match`, гілки `if`-виразу):
    /// `Ok(v) => { println("ok") \n v }`. Значення — останній вираз-інструкція, інакше Nil.
    /// `return` усередині — справжній вихід із функції. Раніше парсер викидав усе, крім
    /// останнього виразу (тихо губились `let`, присвоєння, виклики, цикли), а `fmt` стирав код.
    Block { stmts: Vec<Stmt>, span: Span },
}

impl Expr {
    pub fn span(&self) -> &Span {
        match self {
            Expr::Number(_, s)       => s,
            Expr::Int(_, s)          => s,
            Expr::StringLit(_, s)    => s,
            Expr::Bool(_, s)         => s,
            Expr::Ident(_, s)        => s,
            Expr::ResultCtor { span, .. } => span,
            Expr::BinOp { span, .. } => span,
            Expr::Neg { span, .. }   => span,
            Expr::BitNot { span, .. } => span,
            Expr::Not { span, .. }   => span,
            Expr::Try { span, .. }   => span,
            Expr::Call { span, .. }  => span,
            Expr::Field { span, .. } => span,
            Expr::MethodCall { span, .. } => span,
            Expr::Index { span, .. } => span,
            Expr::Match { span, .. } => span,
            Expr::Spawn { span, .. } => span,
            Expr::List(_, s)         => s,
            Expr::Map(_, s)          => s,
            Expr::Lambda { span, .. } => span,
            Expr::Block { span, .. } => span,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum BinOp {
    Add, Sub, Mul, Div, Mod,
    Eq, NotEq, Lt, Gt, LtEq, GtEq,
    And, Or,
    BitAnd, BitOr, BitXor, Shl, Shr,
}

#[derive(Debug, Clone)]
pub enum ResultVariant { Ok, Err }

// ---------------------------------------------------------------------------
// Match
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct MatchArm {
    pub pattern: Pattern,
    pub body:    Expr,
    pub span:    Span,
}

#[derive(Debug, Clone)]
pub enum Pattern {
    Wildcard,                          // _
    Literal(LiteralPat),               // 42, "str", true
    Variant(String),                   // Active, Inactive
    Ctor(String, Box<Pattern>),        // Ok(v), Err(e), Ok(Rect(w, h))
    Data(String, Vec<Pattern>),        // Rect(w, h) — варіант enum з даними
    Bind(String),                      // ім'я всередині патерна: зв'язує значення
}

#[derive(Debug, Clone)]
pub enum LiteralPat {
    Number(f64),
    Str(String),
    Bool(bool),
}

/// `s + a + b + …` (лівоасоціативний ланцюжок `+`, що починається зі змінної `s`) → (`s`, [a, b, …]).
pub fn add_spine(e: &Expr) -> Option<(&str, Vec<&Expr>)> {
    let mut ops: Vec<&Expr> = Vec::new();
    let mut cur = e;
    loop {
        match cur {
            Expr::BinOp { op: BinOp::Add, left, right, .. } => { ops.push(right); cur = left; }
            Expr::Ident(n, _) if !ops.is_empty() => { ops.reverse(); return Some((n.as_str(), ops)); }
            _ => return None,
        }
    }
}

/// Операнд безпечно обчислювати після часткового дописування в `name`: не згадує `name`.
pub fn operand_ignores(e: &Expr, name: &str) -> bool {
    match e {
        Expr::StringLit(..) | Expr::Number(..) | Expr::Int(..) | Expr::Bool(..) => true,
        Expr::Ident(n, _) => n != name,
        Expr::Field { object, .. } => operand_ignores(object, name),
        Expr::Call { callee, args, .. } => matches!(&**callee, Expr::Ident(c, _) if c != name) && args.iter().all(|a| operand_ignores(a, name)),
        _ => false,
    }
}
