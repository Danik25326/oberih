#![allow(dead_code)] // інструкції й поля, що зараз не генеруються, лишені для сумісності JIT та майбутніх оптимізацій
/// Bytecode інструкції Oberih VM.
/// Stack-based: кожна інструкція працює з вершиною стеку.

/// Кеш індексу цільової функції в самій інструкції виклику (inline cache): 0 — порожньо,
/// інакше `індекс + 1`. Завжди ПЕРЕВІРЯЄТЬСЯ за ім'ям перед використанням (модуль може
/// бути інший, напр. у REPL), тож хибний кеш лише повертає до звичайного пошуку.
#[derive(Debug, Default)]
pub struct CallCache(std::sync::atomic::AtomicUsize, std::sync::atomic::AtomicU64);

impl CallCache {
    #[inline] pub fn get(&self) -> usize { self.0.load(std::sync::atomic::Ordering::Relaxed) }
    #[inline] pub fn set(&self, v: usize) { self.0.store(v, std::sync::atomic::Ordering::Relaxed) }
    /// Чи цей (інтернований) вказівник імені типу вже перевірено для функції `c` (= `get()`)? Пара «вказівник + індекс»
    /// лежить в одному атомарному слові, тож гонка потоків не може розв'язати їх (хибного влучання не буде).
    #[inline] pub fn ty_ok(&self, ptr: usize, c: usize) -> bool {
        c < 65536 && self.1.load(std::sync::atomic::Ordering::Relaxed) == (((ptr as u64) << 16) | c as u64)
    }
    #[inline] pub fn set_ty(&self, ptr: usize, c: usize) {
        if c < 65536 { self.1.store(((ptr as u64) << 16) | c as u64, std::sync::atomic::Ordering::Relaxed) }
    }
}

impl Clone for CallCache {
    fn clone(&self) -> Self { CallCache(std::sync::atomic::AtomicUsize::new(self.get()), std::sync::atomic::AtomicU64::new(0)) }
}

/// Числова операція «суперінструкції» (лише ті, що не можуть дати помилку для двох чисел).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumOp { Add, Sub, Mul, Lt, Gt, Le, Ge }

impl NumOp {
    #[inline(always)]
    pub fn apply(self, x: f64, y: f64) -> crate::vm::Value {
        use crate::vm::Value;
        match self {
            NumOp::Add => Value::Num(x + y),
            NumOp::Sub => Value::Num(x - y),
            NumOp::Mul => Value::Num(x * y),
            NumOp::Lt  => Value::Bool(x < y),
            NumOp::Gt  => Value::Bool(x > y),
            NumOp::Le  => Value::Bool(x <= y),
            NumOp::Ge  => Value::Bool(x >= y),
        }
    }
    #[inline(always)]
    pub fn test(self, x: f64, y: f64) -> bool {
        match self {
            NumOp::Lt => x < y, NumOp::Gt => x > y, NumOp::Le => x <= y, NumOp::Ge => x >= y,
            _ => false,
        }
    }
    fn of(i: &Instr) -> Option<NumOp> {
        Some(match i {
            Instr::Add => NumOp::Add, Instr::Sub => NumOp::Sub, Instr::Mul => NumOp::Mul,
            Instr::Lt => NumOp::Lt, Instr::Gt => NumOp::Gt, Instr::LtEq => NumOp::Le, Instr::GtEq => NumOp::Ge,
            _ => return None,
        })
    }
    fn is_cmp(self) -> bool { matches!(self, NumOp::Lt | NumOp::Gt | NumOp::Le | NumOp::Ge) }
}

/// Пост-обробка байткоду: заміна типових послідовностей «суперінструкціями».
///
/// Сусідні інструкції НЕ видаляються: суперінструкція стає на місце першої, а хвіст
/// пропускається (`ip += n`). Тож адреси переходів лишаються правильними (перехід
/// усередину послідовності просто виконає оригінальні інструкції), а якщо операнди не
/// числа, суперінструкція ведеться як звичайний `LoadLocal` першої інструкції.
pub fn fuse_superinstructions(code: &mut [Instr]) {
    let mut i = 0;
    while i + 1 < code.len() {
        let triple = if i + 2 < code.len() { Some((&code[i], &code[i + 1], &code[i + 2])) } else { None };
        let fused = match triple {
            None => None,
            Some(t) => match t {
            (Instr::LoadLocal(a), Instr::PushNum(c), op) => NumOp::of(op).map(|op| {
                match code.get(i + 3) {
                    Some(Instr::JumpIfFalse(t)) if op.is_cmp() => Instr::NumCmpJmp { a: *a, c: *c, op, target: *t },
                    Some(Instr::StoreLocal(d)) if !op.is_cmp() => Instr::NumOpStore { a: *a, c: *c, op, dst: *d },
                    _ => Instr::NumBin { a: *a, c: *c, op },
                }
            }),
            (Instr::LoadLocal(a), Instr::LoadLocal(b), op) => NumOp::of(op).map(|op| {
                match code.get(i + 3) {
                    Some(Instr::JumpIfFalse(t)) if op.is_cmp() => Instr::LocalsCmpJmp { a: *a, b: *b, op, target: *t },
                    _ => Instr::LocalsBin { a: *a, b: *b, op },
                }
            }),
            _ => None,
            },
        };
        let fused = fused.or_else(|| match (&code[i], &code[i + 1]) {
            (Instr::LoadLocal(a), Instr::LoadField(f)) => Some(Instr::LocalField { a: *a, field: f.clone() }),
            _ => None,
        });
        if let Some(f) = fused { code[i] = f; }
        i += 1;
    }
}

#[derive(Debug, Clone)]
pub enum Instr {
    /// `LoadLocal a; LoadField field` без клонування struct.
    LocalField { a: usize, field: String },
    /// `LoadLocal a; PushNum c; op` (суперінструкція, див. `fuse_superinstructions`).
    NumBin { a: usize, c: f64, op: NumOp },
    /// `LoadLocal a; PushNum c; cmp; JumpIfFalse target`.
    NumCmpJmp { a: usize, c: f64, op: NumOp, target: usize },
    /// `LoadLocal a; PushNum c; op; StoreLocal dst`.
    NumOpStore { a: usize, c: f64, op: NumOp, dst: usize },
    /// `LoadLocal a; LoadLocal b; op`.
    LocalsBin { a: usize, b: usize, op: NumOp },
    /// `LoadLocal a; LoadLocal b; cmp; JumpIfFalse target`.
    LocalsCmpJmp { a: usize, b: usize, op: NumOp, target: usize },
    // --- Константи ---
    PushNum(f64),
    PushStr(String),
    PushBool(bool),
    PushEnum(String, String),  // (ім'я enum типу, ім'я варіанту)
    PushNil,

    // --- Змінні ---
    LoadLocal(usize),   // завантажити зі слоту локальної змінної
    StoreLocal(usize),  // зберегти в слот
    LoadGlobal(String), // завантажити глобальну функцію/константу
    /// Виклик глобальної (користувацької або вбудованої) функції за ім'ям —
    /// об'єднання `LoadGlobal(name) + Call(argc)` без проміжного `Value::Fn`
    /// (економить виділення рядка та повторний пошук функції на кожен виклик).
    /// Аргументи вже лежать на стеку (перший — найглибше).
    CallGlobal { name: String, argc: usize, cache: CallCache },
    LoadField(String),  // pop struct -> push struct.field
    StoreField(String), // pop value, pop struct -> struct.field = value
    /// `locals[a].field = pop()` без клонування/знищення посилання на struct (`self.n = …`).
    StoreLocalField { a: usize, field: String },
    /// Кладе `true`, якщо `locals[a]` — struct типу `ty` (захист вбудованого методу; див. `Compiler::try_inline`).
    IsType { a: usize, ty: String },

    // --- Арифметика ---
    Add,
    Sub,
    Mul,
    Div,
    /// `a % b` = `a - trunc(a / b) * b` (знак як у діленого); ділення на нуль — помилка.
    Mod,
    Neg,

    // --- Бітові (операнди — Number, що представляє 32-бітне ціле зі знаком) ---
    BitAnd,
    BitOr,
    BitXor,
    BitNot,
    Shl,
    Shr,

    // --- Логічні ---
    And,
    Or,
    Not,

    // --- Порівняння ---
    Eq,
    NotEq,
    Lt,
    Gt,
    LtEq,
    GtEq,

    // --- Result<T,E> ---
    MakeOk,     // pop value -> push Ok(value)
    MakeErr,    // pop value -> push Err(value)
    TryUnwrap,  // pop Result: якщо Ok -> push value; якщо Err -> PropagateErr

    // --- Struct ---
    MakeStruct { name: String, field_names: Vec<std::sync::Arc<str>> }, // pop N fields -> push Struct
    CopyStruct,  // pop struct -> push глибока копія

    // --- Список ---
    MakeList(usize),    // pop N елементів -> push List
    MakeMap(usize),     // pop 2N (key, value, ...) -> push Map
    MakeClosure(String, usize), // pop N захоплених значень -> push Closure(fn, captured)
    LoadIndex,          // pop index, pop list -> push list[index]
    StoreIndex,         // pop value, pop index, pop list -> list[index] = value

    // --- Виклики ---
    Call(usize),         // pop N args + callee -> push result
    CallMethod { name: String, arg_count: usize, cache: CallCache }, // pop N args + receiver -> push result
    Return,

    // --- Jumps ---
    Jump(usize),         // безумовний стрибок на адресу
    JumpIfFalse(usize),  // pop bool -> стрибок якщо false
    JumpIfTrue(usize),   // pop bool -> стрибок якщо true

    // --- Match ---
    MatchVariant(String),       // peek Result: якщо variant == name -> push true, інакше false
    MatchLitNum(f64),
    MatchLitStr(String),
    MatchLitBool(bool),
    MatchWildcard,              // завжди true
    MakeEnumData { enum_name: String, variant: String, argc: usize }, // argc значень -> EnumData
    UnwrapField { idx: usize, slot: usize, pop: bool }, // поле варіанту -> локальна
    PushInt(i64),
    PushInner,                         // кладе внутрішнє значення Ok/Err, не знімаючи верхівку
    PushField(usize),                  // кладе поле варіанту з даними, не знімаючи верхівку
    UnwrapVariantInto(usize),   // pop Result -> push value -> StoreLocal(slot)

    // --- Spawn ---
    Spawn { fn_name: String, arg_count: usize }, // pop N args -> push SpawnHandle

    // --- Дублювання / drop ---
    Dup,    // дублювати вершину стеку
    Pop,    // викинути вершину стеку
    Swap,   // поміняти два верхні елементи
    /// `s = s + rhs` для рядкової локальної: якщо `s` і вершина стека — рядки, дописує на місці (амортизовано O(1))
    /// і стрибає на `ip + 1 + skip`; інакше нічого не змінює й виконується звичайна послідовність далі.
    AppendLocal { slot: usize, skip: usize },

    // --- Діагностика ---
    Nop,
}

/// Скомпільована функція — ім'я + список інструкцій + кількість локальних слотів.
#[derive(Debug, Clone)]
pub struct CompiledFn {
    pub name:       String,
    pub code:       Vec<Instr>,
    /// Рядок вихідного коду для кожної інструкції (`lines.len() == code.len()`; 0 — невідомо).
    pub lines:      Vec<u32>,
    pub local_count: usize,
    /// Імена локальних слотів (для дебагера; порожньо, якщо невідомо).
    pub local_names: Vec<String>,
    /// Кількість параметрів (usize::MAX — невідомо/не для JIT: лямбди, синтетичні функції).
    pub arity: usize,
    /// Resilience метадані — зберігаються для VM щоб застосувати під час виклику.
    pub resilience: ResilienceMeta,
}

/// Resilience параметри скомпільованої функції.
#[derive(Debug, Clone, Default)]
pub struct ResilienceMeta {
    pub deadline_secs:     Option<f64>,
    pub retry_budget:      Option<u32>,
    pub retries:           Option<u32>,
    pub fallback_fn:       Option<String>,
    /// Аварійний варіант (`emergencyFallback`): викликається, коли не вдався навіть `fallback`.
    pub emergency_fn:      Option<String>,
    pub timeout_secs:      Option<f64>,
    pub circuit_breaker:   Option<CircuitBreakerMeta>,
    pub rate_limit:        Option<RateLimitMeta>,
    pub bulkhead_max:      Option<u32>,
    pub hedging_after_secs: Option<f64>,
    pub is_idempotent:     bool,
    /// Синтетична функція, що за аргументами виклику обчислює ключ ідемпотентності (`idempotent(key: …)`).
    pub idempotent_key_fn: Option<String>,
    pub cache_ttl_secs:    Option<f64>,
    pub is_durable:        bool,
    pub is_traced:         bool,
    pub budget_tokens:     Option<f64>,
    pub budget_cost:       Option<f64>,
    /// Кеш `is_trivial` (заповнюється в `Module::new`, коли метадані вже остаточні).
    pub trivial_cache:     Option<bool>,
}

impl ResilienceMeta {
    /// true, якщо ЖОДЕН модифікатор не впливає на виконання (`call_compiled`
    /// звелася б до звичайного виклику). Такі функції можна викликати через
    /// швидкий шлях явного стека кадрів (без рекурсії Rust) у VM — див.
    /// vm::exec_frame_inner. Тут перелічено ВСІ модифікатори: кожен із них має
    /// рантайм-ефект (cache, idempotent, durable, traced, hedging, budget — теж).
    #[inline]
    pub fn is_trivial(&self) -> bool {
        match self.trivial_cache { Some(b) => b, None => self.compute_trivial() }
    }

    pub fn compute_trivial(&self) -> bool {
        self.deadline_secs.is_none()
            && self.retry_budget.is_none()
            && self.retries.is_none()
            && self.fallback_fn.is_none()
            && self.emergency_fn.is_none()
            && self.timeout_secs.is_none()
            && self.circuit_breaker.is_none()
            && self.rate_limit.is_none()
            && self.bulkhead_max.is_none()
            && self.hedging_after_secs.is_none()
            && !self.is_idempotent
            && self.cache_ttl_secs.is_none()
            && !self.is_durable
            && !self.is_traced
            && self.budget_tokens.is_none()
            && self.budget_cost.is_none()
    }
}

#[derive(Debug, Clone)]
pub struct CircuitBreakerMeta {
    pub fail_threshold: u32,
    pub cooldown_secs:  f64,
}

#[derive(Debug, Clone)]
pub struct RateLimitMeta {
    pub n:        u32,
    pub per_secs: f64,
}

/// Весь скомпільований модуль.
#[derive(Debug, Clone)]
pub struct Module {
    pub functions:    Vec<CompiledFn>,
    pub struct_table: crate::compiler::struct_table::StructTable,
    /// Підказка ім'я -> індекс у `functions` (O(1) замість лінійного пошуку).
    /// Лише підказка: `functions` лишається публічним (REPL додає в нього
    /// функції напряму), тому кожне влучання перевіряється, а при промаху
    /// `find_fn_index` падає назад на лінійний пошук — результат завжди такий
    /// самий, як у старого `iter().position(..)` (перша функція з цим іменем).
    fn_hint: std::collections::HashMap<String, usize, FnvBuild>,
    /// Скільки функцій було в `functions`, коли будувалась підказка. REPL лише
    /// ДОДАЄ функції в кінець, тож на промаху достатньо переглянути хвіст
    /// `functions[hinted_len..]` — а не всі функції (це робило кожен виклик
    /// вбудованої функції O(кількість користувацьких функцій)).
    hinted_len: usize,
    /// JIT числових функцій (див. src/jit.rs).
    pub jit: crate::jit::Jit,
    /// Кадр-резидентний JIT для будь-яких функцій (src/jit1.rs).
    pub jit1: crate::jit1::T1,
}

impl Module {
    pub fn new(functions: Vec<CompiledFn>, struct_table: crate::compiler::struct_table::StructTable) -> Self {
        let mut fn_hint: std::collections::HashMap<String, usize, FnvBuild> =
            std::collections::HashMap::with_capacity_and_hasher(functions.len(), FnvBuild::default());
        for (i, f) in functions.iter().enumerate() {
            fn_hint.entry(f.name.clone()).or_insert(i); // перше входження, як у position()
        }
        let hinted_len = functions.len();
        let mut functions = functions;
        if !crate::debugger::active() { for f in functions.iter_mut() { fuse_superinstructions(&mut f.code); } }
        for f in functions.iter_mut() { f.resilience.trivial_cache = Some(f.resilience.compute_trivial()); }
        let jit = crate::jit::Jit::new(functions.len());
        let jit1 = crate::jit1::T1::new(functions.len());
        Module { functions, struct_table, fn_hint, hinted_len, jit, jit1 }
    }

    pub fn find_fn_index(&self, name: &str) -> Option<usize> {
        match self.fn_hint.get(name) {
            Some(&i) => {
                if self.functions.get(i).map_or(false, |f| f.name == name) {
                    return Some(i);
                }
                // Підказка влучила, але не підтвердилась (ім'я змінили на місці) — повний пошук.
                self.functions.iter().position(|f| f.name == name)
            }
            None => {
                // Промах підказки: нові функції могли бути додані в кінець після побудови
                // (REPL лише додає) — дивимось тільки на хвіст.
                let start = self.hinted_len.min(self.functions.len());
                self.functions[start..].iter().position(|f| f.name == name).map(|i| i + start)
            }
        }
    }

    pub fn find_fn(&self, name: &str) -> Option<&CompiledFn> {
        self.find_fn_index(name).map(|i| &self.functions[i])
    }
}

/// Простий швидкий хешер FNV-1a для коротких ключів (імена функцій).
/// Стандартний SipHash захищає від hash-flooding, тут ключі — імена з
/// власної програми, тож ця властивість не потрібна, а швидкість важлива:
/// пошук функції виконується на КОЖЕН виклик.
#[derive(Debug, Clone, Copy)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self { Fnv(0xcbf29ce484222325) }
}

impl std::hash::Hasher for Fnv {
    fn finish(&self) -> u64 { self.0 }
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }
}

pub type FnvBuild = std::hash::BuildHasherDefault<Fnv>;

/// Вбудовані функції, які обробляє `Instr::Call` напряму (призупиняють задачу чи
/// керують планувальником): sleep, неблокуючі HTTP-виклики, serve/stopServer.
/// Їх обробляє `Instr::Call` (з `FrameOutcome::Suspend`), тож компілятор НЕ має
/// замінювати такі виклики швидкою інструкцією `CallGlobal`, яка цієї логіки не має.
pub fn is_suspending_builtin(name: &str) -> bool {
    matches!(name, "sleep" | "httpGet" | "httpPost" | "httpPut" | "httpDelete" | "httpRequest" | "parallelMap" | "spawnParallel" | "chanSend" | "chanRecv" | "mutexLock" | "serve" | "stopServer")
}
