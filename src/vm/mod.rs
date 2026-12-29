/// Oberih VM — stack-based виконавець bytecode.
/// Нуль залежностей: тільки std::thread і std::sync.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::compiler::bytecode::{Instr, Module, CompiledFn, NumOp};
use crate::gc::{GcList, GcMap, MapKey, OMap};

// ---------------------------------------------------------------------------
// Value — runtime тип
// ---------------------------------------------------------------------------

/// Знищує значення, ПРОПУСКАЮЧИ деструктор для значень без ресурсів (число, булеве, nil).
///
/// Профіль (callgrind) показав, що ~37% усіх інструкцій гарячого циклу йшло на
/// `drop_glue::<Value>`: деструктор `Value` великий (рядки, списки, `Arc`...), компілятор його
/// не вбудовує, тож кожен `pop`/перезапис змінної викликав його навіть для числа, якому нічого
/// звільняти. `forget` для таких значень безпечний: у них немає ресурсів, що тече.
#[inline(always)]
pub(crate) fn discard(v: Value) {
    match v {
        Value::Num(_) | Value::Bool(_) | Value::Nil | Value::Int(_) => std::mem::forget(v),
        _ => drop(v),
    }
}

/// `repr(u8)`: розкладка в пам'яті ВИЗНАЧЕНА (тег u8 на зміщенні 0, далі корисне навантаження) —
/// на неї спирається кадр-резидентний JIT (src/jit1.rs). «Легкі» варіанти (без кучі) йдуть першими:
/// Num=0, Bool=1, Nil=2, Int=3. Порядок варіантів не змінювати без оновлення jit1.
#[derive(Debug, Clone)]
#[repr(u8)]
pub enum Value {
    Num(f64),
    Bool(bool),
    Nil,
    // Точне 64-бітне ціле (літерал `42i`, тип Int). Легкий варіант (тег 3, без кучі).
    Int(i64),
    Str(String),

    // Result<T, E>
    Ok(Box<Value>),
    Err(Box<Value>),

    // Struct — Arc<Mutex<>> для thread-safety (spawn)
    Struct(OberihStruct),

    // List — GcList з reference counting
    List(GcList),

    // WeakRef — слабке посилання для циклічних структур
    WeakRef(crate::gc::WeakList),

    // SpawnHandle
    Spawn(SpawnHandle),

    // Callable
    Fn(String),

    // Enum-значення: (ім'я enum типу, ім'я варіанту)
    EnumVal(String, String),

    // Map — ключ-значення, порядок вставки, посилальний тип
    Map(GcMap),

    // Замикання: (синтетична функція лямбди, захоплені значення)
    Closure(String, Vec<Value>),

    // Скомпільований регулярний вираз (посилальний тип: Arc, компілюється один раз)
    Regex(std::sync::Arc<crate::regex::Regex>, String),  // (скомпільований, вихідний текст шаблону)

    // Канал у стилі Go (спільний між задачами й ядрами, див. `runtime::Channel`)
    Chan(Arc<crate::runtime::Channel>),


    // Незмінний масив байтів (тип Bytes)
    Bytes(Arc<Vec<u8>>),
}

impl Value {
    pub fn is_truthy(&self) -> bool {
        match self {
            Value::Bool(b) => *b,
            Value::Nil     => false,
            Value::Num(n)  => *n != 0.0,
            _              => true,
        }
    }

    pub(crate) fn variant_name(&self) -> Option<&str> {
        match self {
            Value::Ok(_)  => Some("Ok"),
            Value::Err(_) => Some("Err"),
            Value::EnumVal(_, variant) => Some(variant.as_str()),
            // варіант enum з даними: type_name = "Enum.Variant"
            Value::Struct(s) => s.type_name.split_once('.').map(|(_, v)| v),
            _             => None,
        }
    }

    pub(crate) fn unwrap_inner(self) -> Value {
        match self {
            Value::Ok(v) | Value::Err(v) => *v,
            other => other,
        }
    }
}

impl Value {
    /// Представлення для вкладених значень (елементи списку/Map, поля struct, Ok/Err):
    /// рядки беруться в лапки з екрануванням, щоб `["1", 1]` не плутався з `[1, 1]`.
    /// Верхньорівневий `print("текст")` лишається без лапок.
    pub fn repr(&self) -> String {
        match self {
            Value::Str(s) => {
                let mut out = String::with_capacity(s.len() + 2);
                out.push('"');
                for c in s.chars() {
                    match c {
                        '"'  => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        c    => out.push(c),
                    }
                }
                out.push('"');
                out
            }
            other => other.to_string(),
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Value::Num(n)  => {
                if n.fract() == 0.0 && n.abs() < 1e15 {
                    write!(f, "{}", *n as i64)
                } else {
                    write!(f, "{}", n)
                }
            }
            Value::Str(s)  => write!(f, "{}", s),
            Value::Bool(b) => write!(f, "{}", b),
            Value::Nil     => write!(f, "nil"),
            Value::Ok(v)   => write!(f, "Ok({})", v.repr()),
            Value::Err(v)  => write!(f, "Err({})", v.repr()),
            Value::Struct(s) => write!(f, "{}", s),
            Value::List(l)    => write!(f, "{}", l),
            Value::WeakRef(w) => {
                if w.is_alive() {
                    write!(f, "<WeakRef: alive>")
                } else {
                    write!(f, "<WeakRef: dropped>")
                }
            }
            Value::Spawn(_) => write!(f, "<SpawnHandle>"),
            Value::Fn(n)    => write!(f, "<fn {}>", n),
            Value::EnumVal(ty, variant) => write!(f, "{}.{}", ty, variant),
            Value::Map(m)   => write!(f, "{}", m),
            Value::Closure(n, _) => write!(f, "<fn {}>", n),
            Value::Regex(_, pat) => write!(f, "/{}/", pat),
            Value::Chan(c) => write!(f, "<Channel cap={}>", c.capacity()),
            Value::Int(i)  => write!(f, "{}", i),
            Value::Bytes(b) => {
                write!(f, "<Bytes {}", crate::stdlib_crypto::hex_encode(&b[..b.len().min(32)]))?;
                if b.len() > 32 { write!(f, "… len={}", b.len())?; }
                write!(f, ">")
            }
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Num(a),  Value::Num(b))  => (a - b).abs() < f64::EPSILON,
            (Value::Str(a),  Value::Str(b))  => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Nil,     Value::Nil)     => true,
            (Value::Int(a),  Value::Int(b))  => a == b,
            (Value::Bytes(a), Value::Bytes(b)) => a == b,
            (Value::Ok(a),   Value::Ok(b))   => a == b,
            (Value::Err(a),  Value::Err(b))  => a == b,
            (Value::List(a), Value::List(b)) => a == b,
            (Value::Map(a),  Value::Map(b))  => a == b,
            (Value::Closure(n1, c1), Value::Closure(n2, c2)) => n1 == n2 && c1 == c2,
            (Value::Regex(_, p1), Value::Regex(_, p2)) => p1 == p2,
            (Value::Chan(a), Value::Chan(b)) => Arc::ptr_eq(a, b),
            (Value::EnumVal(t1, v1), Value::EnumVal(t2, v2)) => t1 == t2 && v1 == v2,
            (Value::WeakRef(_), Value::WeakRef(_)) => false, // слабкі посилання не рівні
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// OberihStruct
// ---------------------------------------------------------------------------

/// Місце доступу до поля в коді (інструкція): ім'я + кеш «тип → індекс» (старші 48 біт — вказівник
/// інтернованого імені типу, молодші 16 — індекс). Живе стільки ж, скільки код (протікає навмисно).
pub struct FieldSite {
    pub(crate) name: &'static str,
    pub(crate) cell: std::sync::atomic::AtomicU64,
    /// Адреса байтів імені поля, яку ми вже перевірили на цьому індексі (збіг вказівників = збіг імені).
    pub(crate) kptr: std::sync::atomic::AtomicUsize,
}
impl FieldSite {
    pub(crate) fn leak(name: &str) -> &'static FieldSite {
        let n: &'static str = Box::leak(name.to_string().into_boxed_str());
        Box::leak(Box::new(FieldSite { name: n, cell: std::sync::atomic::AtomicU64::new(0), kptr: std::sync::atomic::AtomicUsize::new(0) }))
    }
}

/// Поля struct: швидкий FNV-хеш замість SipHash (імена полів — короткі рядки програміста).
/// Поля struct: невеликий вектор пар (ім'я, значення) з лінійним пошуком. Структури мають кілька
/// полів, тож пошук за довжиною й байтами швидший за хешування і не алокує; порядок — як при створенні.
#[derive(Debug, Clone, Default)]
pub struct FieldMap { items: Vec<(Arc<str>, Value)> }

impl FieldMap {
    #[inline]
    fn pos(&self, name: &str) -> Option<usize> {
        let nb = name.as_bytes();
        self.items.iter().position(|(k, _)| {
            let kb = k.as_bytes();
            // короткі імена порівнюємо вручну: виклик `memcmp` дорожчий за сам цикл
            kb.len() == nb.len() && (kb.as_ptr() == nb.as_ptr() || kb.iter().zip(nb).all(|(a, b)| a == b))
        })
    }
    /// Індекс поля через кеш місця використання (`type_key` — вказівник інтернованого імені типу).
    #[inline]
    fn cached_pos(&self, type_key: u64, site: &FieldSite) -> Option<usize> {
        use std::sync::atomic::Ordering::Relaxed;
        let c = site.cell.load(Relaxed);
        if c >> 16 == type_key {
            let i = (c & 0xFFFF) as usize;
            if let Some((k, _)) = self.items.get(i) {
                if k.as_ptr() as usize == site.kptr.load(Relaxed) { return Some(i); }
            }
        }
        let i = self.pos(site.name)?;
        if i < 0xFFFF {
            site.kptr.store(self.items[i].0.as_ptr() as usize, Relaxed);
            site.cell.store(type_key << 16 | i as u64, Relaxed);
        }
        Some(i)
    }
    #[inline] fn value_at(&self, i: usize) -> &Value { &self.items[i].1 }
    #[inline] fn value_at_mut(&mut self, i: usize) -> &mut Value { &mut self.items[i].1 }
    #[inline] pub fn get(&self, name: &str) -> Option<&Value> { self.pos(name).map(|i| &self.items[i].1) }
    #[inline] pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> { match self.pos(name) { Some(i) => Some(&mut self.items[i].1), None => None } }
    #[allow(dead_code)]
    pub fn contains_key(&self, name: &str) -> bool { self.pos(name).is_some() }
    pub fn insert(&mut self, name: impl Into<Arc<str>>, v: Value) -> Option<Value> {
        let name: Arc<str> = name.into();
        match self.pos(&name) {
            Some(i) => Some(std::mem::replace(&mut self.items[i].1, v)),
            None => { self.items.push((name, v)); None }
        }
    }
    pub fn clear(&mut self) { self.items.clear(); }
    pub fn is_empty(&self) -> bool { self.items.is_empty() }
    #[allow(dead_code)]
    pub fn len(&self) -> usize { self.items.len() }
    pub fn values(&self) -> impl Iterator<Item = &Value> { self.items.iter().map(|(_, v)| v) }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> { self.items.iter().map(|(k, v)| (&**k, v)) }
}

impl IntoIterator for FieldMap {
    type Item = (Arc<str>, Value);
    type IntoIter = std::vec::IntoIter<(Arc<str>, Value)>;
    fn into_iter(self) -> Self::IntoIter { self.items.into_iter() }
}

impl<K: Into<Arc<str>>> FromIterator<(K, Value)> for FieldMap {
    fn from_iter<I: IntoIterator<Item = (K, Value)>>(iter: I) -> Self {
        let mut m = FieldMap::default();
        for (k, v) in iter { m.insert(k, v); }
        m
    }
}

/// Легкий спін-замок для полів struct. Критичні секції — одиниці інструкцій (читання/запис одного поля,
/// клон), тому спінінг дешевший за `std::sync::Mutex`: розблокування — звичайний store (без xchg), немає
/// перевірки «отруєння». Після кількох десятків спінів потік віддає квант (`yield_now`).
pub struct FieldLock {
    locked: std::sync::atomic::AtomicBool,
    data: std::cell::UnsafeCell<FieldMap>,
}
// SAFETY: доступ до `data` лише під замком.
unsafe impl Sync for FieldLock {}
unsafe impl Send for FieldLock {}

pub struct FieldGuard<'a>(&'a FieldLock, bool);

/// Чи може програма виконуватись у кількох потоках зі спільними значеннями. Поки `false`, замки полів
/// не беруться (жоден інший потік не бачить ці значення). Виставляється ПЕРЕД створенням будь-якого
/// потоку, що отримує значення Oberih (виконавці ядер, `parallelMap`), і більше не скидається.
pub static MULTI_THREADED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
pub fn mark_multithreaded() { MULTI_THREADED.store(true, std::sync::atomic::Ordering::SeqCst); }

impl FieldLock {
    pub fn new(v: FieldMap) -> Self { FieldLock { locked: std::sync::atomic::AtomicBool::new(false), data: std::cell::UnsafeCell::new(v) } }
    /// Сумісний із `Mutex::lock().unwrap()` інтерфейс (отруєння немає, тож `Err` не трапляється).
    #[inline]
    pub fn lock(&self) -> Result<FieldGuard<'_>, std::convert::Infallible> {
        use std::sync::atomic::Ordering::*;
        if !MULTI_THREADED.load(Relaxed) { return Ok(FieldGuard(self, false)); }
        if self.locked.compare_exchange(false, true, Acquire, Relaxed).is_err() { self.lock_slow(); }
        Ok(FieldGuard(self, true))
    }
    #[cold]
    fn lock_slow(&self) {
        use std::sync::atomic::Ordering::*;
        let mut spins = 0u32;
        loop {
            while self.locked.load(Relaxed) {
                spins += 1;
                if spins < 64 { std::hint::spin_loop(); } else { std::thread::yield_now(); }
            }
            if self.locked.compare_exchange_weak(false, true, Acquire, Relaxed).is_ok() { return; }
        }
    }
}
impl std::fmt::Debug for FieldLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "FieldLock") }
}
impl std::ops::Deref for FieldGuard<'_> {
    type Target = FieldMap;
    #[inline] fn deref(&self) -> &FieldMap { unsafe { &*self.0.data.get() } }
}
impl std::ops::DerefMut for FieldGuard<'_> {
    #[inline] fn deref_mut(&mut self) -> &mut FieldMap { unsafe { &mut *self.0.data.get() } }
}
impl Drop for FieldGuard<'_> {
    #[inline] fn drop(&mut self) { if self.1 { self.0.locked.store(false, std::sync::atomic::Ordering::Release); } }
}

/// Лічильник посилань для полів struct. Розкладка `strong, weak, data` збігається з `ArcInner`.
/// Поки програма однопотокова (`MULTI_THREADED == false`), клон/знищення — звичайні load+store без
/// атомарних RMW (їх ~20 тактів кожна); після запуску потоків — повноцінні атомарні операції.
/// Перемикання безпечне: прапорець виставляється до створення потоку, що бачить ці значення.
#[repr(C)]
struct RcInner {
    strong: std::sync::atomic::AtomicUsize,
    weak: std::sync::atomic::AtomicUsize,
    data: std::mem::ManuallyDrop<FieldLock>,
}

pub struct FieldRc { ptr: std::ptr::NonNull<RcInner> }
pub struct FieldWeak { ptr: std::ptr::NonNull<RcInner> }
unsafe impl Send for FieldRc {}
unsafe impl Sync for FieldRc {}
unsafe impl Send for FieldWeak {}
unsafe impl Sync for FieldWeak {}

impl FieldRc {
    pub fn new(v: FieldLock) -> FieldRc {
        use std::sync::atomic::AtomicUsize;
        let b = Box::new(RcInner { strong: AtomicUsize::new(1), weak: AtomicUsize::new(1), data: std::mem::ManuallyDrop::new(v) });
        FieldRc { ptr: std::ptr::NonNull::from(Box::leak(b)) }
    }
    #[inline] fn inner(&self) -> &RcInner { unsafe { self.ptr.as_ref() } }
    pub fn as_ptr(&self) -> *const FieldLock { &*self.inner().data as *const FieldLock }
    pub fn strong_count(&self) -> usize { self.inner().strong.load(std::sync::atomic::Ordering::Relaxed) }
    pub fn downgrade(&self) -> FieldWeak {
        self.inner().weak.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FieldWeak { ptr: self.ptr }
    }
}
impl Clone for FieldRc {
    #[inline]
    fn clone(&self) -> FieldRc {
        use std::sync::atomic::Ordering::Relaxed;
        let st = &self.inner().strong;
        if MULTI_THREADED.load(Relaxed) { st.fetch_add(1, Relaxed); }
        else { st.store(st.load(Relaxed) + 1, Relaxed); }
        FieldRc { ptr: self.ptr }
    }
}
impl Drop for FieldRc {
    #[inline]
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::*;
        let st = &self.inner().strong;
        let last = if MULTI_THREADED.load(Relaxed) {
            if st.fetch_sub(1, Release) == 1 { std::sync::atomic::fence(Acquire); true } else { false }
        } else {
            let n = st.load(Relaxed) - 1;
            st.store(n, Relaxed);
            n == 0
        };
        if last { unsafe { self.drop_slow() } }
    }
}
impl FieldRc {
    #[cold]
    #[inline(never)]
    unsafe fn drop_slow(&mut self) {
        std::mem::ManuallyDrop::drop(&mut (*self.ptr.as_ptr()).data);
        // неявне слабке посилання, яке тримали всі сильні
        drop(FieldWeak { ptr: self.ptr });
    }
}
impl std::fmt::Debug for FieldRc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "FieldRc") }
}
impl std::ops::Deref for FieldRc { type Target = FieldLock; #[inline] fn deref(&self) -> &FieldLock { &self.inner().data } }

impl FieldWeak {
    pub fn as_ptr(&self) -> *const FieldLock { unsafe { &*(*self.ptr.as_ptr()).data as *const FieldLock } }
    pub fn strong_count(&self) -> usize { unsafe { self.ptr.as_ref() }.strong.load(std::sync::atomic::Ordering::Acquire) }
    pub fn upgrade(&self) -> Option<FieldRc> {
        use std::sync::atomic::Ordering::*;
        let st = unsafe { &self.ptr.as_ref().strong };
        let mut n = st.load(Relaxed);
        loop {
            if n == 0 { return None; }
            match st.compare_exchange_weak(n, n + 1, Acquire, Relaxed) {
                Ok(_) => return Some(FieldRc { ptr: self.ptr }),
                Err(c) => n = c,
            }
        }
    }
}
impl Clone for FieldWeak {
    fn clone(&self) -> FieldWeak {
        unsafe { self.ptr.as_ref() }.weak.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FieldWeak { ptr: self.ptr }
    }
}
impl Drop for FieldWeak {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::*;
        if unsafe { self.ptr.as_ref() }.weak.fetch_sub(1, Release) == 1 {
            std::sync::atomic::fence(Acquire);
            unsafe { drop(Box::from_raw(self.ptr.as_ptr())); }
        }
    }
}

/// Розкладка struct у пам'яті для нативного інлайн-доступу до полів (див. jit1). Визначається
/// зондуванням на справжніх значеннях; якщо щось не сходиться — `None`, і працюють хелпери.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FieldLayout {
    pub tag: i64,
    pub arc_off: i32,
    pub items_ptr_off: i32,
    pub items_len_off: i32,
    pub stride: i64,
    pub name_off: i32,
    pub val_off: i32,
    pub type_off: i32,
    pub mt_addr: usize,
}

pub(crate) fn field_layout() -> Option<FieldLayout> {
    static L: std::sync::OnceLock<Option<FieldLayout>> = std::sync::OnceLock::new();
    *L.get_or_init(probe_field_layout)
}

fn probe_field_layout() -> Option<FieldLayout> {
    use std::mem::{size_of, ManuallyDrop};
    let mut fm = FieldMap::default();
    for (n, x) in [("a", 1.0), ("b", 2.0), ("c", 3.0)] { fm.insert(n, Value::Num(x)); }
    let fields = FieldRc::new(FieldLock::new(fm));
    let data = fields.as_ptr() as usize;
    let st = OberihStruct { type_name: TypeName::new("__probe"), fields: fields.clone() };
    let v = ManuallyDrop::new(Value::Struct(st));
    let vp = &*v as *const Value as *const usize;
    let tag = unsafe { *(vp as *const u8) } as i64;
    // Точні адреси: Arc<FieldLock> у Value::Struct; дані Arc лежать на +16 від його вказівника.
    let Value::Struct(sref) = &*v else { return None };
    let arc_word = &sref.fields as *const FieldRc as usize - vp as usize;
    if arc_word % 8 != 0 || unsafe { *(&sref.fields as *const FieldRc as *const usize) }.wrapping_sub(0) + 16 != data { return None; }
    let arc_off = arc_word as i32;
    // Вектор полів усередині FieldLock: сканується лише область самого FieldMap.
    let fm_off = fields.data.get() as usize - data;
    let (items_ptr, n) = { let g = fields.lock().ok()?; (g.items.as_ptr() as usize, g.items.len()) };
    if n != 3 { return None; }
    let lp = data as *const usize;
    let (mut po, mut lo) = (None, None);
    let words = std::mem::size_of::<Vec<(Arc<str>, Value)>>() / 8;
    for k in 0..words {
        let w = fm_off / 8 + k;
        let x = unsafe { *lp.add(w) };
        if x == items_ptr { if po.is_some() { return None; } po = Some((w * 8) as i32); }
        else if x == 3 { if lo.is_some() { return None; } lo = Some((w * 8) as i32); }
    }
    let (items_ptr_off, items_len_off) = (po?, lo?);
    // Перше слово Arc<str> — указівник на ArcInner (дані на +16).
    let key: Arc<str> = Arc::from("k");
    let w0 = unsafe { *(&key as *const Arc<str> as *const usize) };
    if w0 + 16 != key.as_ptr() as usize { return None; }
    type Slot = (Arc<str>, Value);
    let name_off = std::mem::offset_of!(Slot, 0) as i32;
    let val_off = std::mem::offset_of!(Slot, 1) as i32;
    if size_of::<Value>() % 8 != 0 { return None; }
    // Вказівник інтернованого імені типу: перше або друге слово `&'static str` усередині Value::Struct.
    let tp = sref.type_name.as_str().as_ptr() as usize;
    let taddr = &sref.type_name as *const TypeName as usize;
    let type_off = {
        let w0 = unsafe { *(taddr as *const usize) };
        let w1 = unsafe { *((taddr + 8) as *const usize) };
        if w0 == tp { (taddr - vp as usize) as i32 } else if w1 == tp { (taddr + 8 - vp as usize) as i32 } else { return None }
    };
    Some(FieldLayout {
        tag, arc_off, items_ptr_off, items_len_off,
        stride: size_of::<Slot>() as i64, name_off, val_off, type_off,
        mt_addr: &MULTI_THREADED as *const std::sync::atomic::AtomicBool as usize,
    })
}

/// Ім'я типу struct: інтернований `&'static str` — клон і знищення без атомарних операцій.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TypeName(&'static str);

impl TypeName {
    pub fn new(s: &str) -> TypeName {
        thread_local! { static CACHE: std::cell::RefCell<std::collections::HashMap<String, &'static str>> = Default::default(); }
        static ALL: Mutex<Option<std::collections::HashSet<&'static str>>> = Mutex::new(None);
        CACHE.with(|c| {
            if let Some(v) = c.borrow().get(s) { return TypeName(v); }
            let mut g = ALL.lock().unwrap_or_else(|p| p.into_inner());
            let set = g.get_or_insert_with(Default::default);
            let st: &'static str = match set.get(s) { Some(x) => x, None => { let l: &'static str = Box::leak(s.to_string().into_boxed_str()); set.insert(l); l } };
            c.borrow_mut().insert(s.to_string(), st);
            TypeName(st)
        })
    }
    #[inline] pub fn as_str(&self) -> &'static str { self.0 }
}
impl std::ops::Deref for TypeName { type Target = str; #[inline] fn deref(&self) -> &str { self.0 } }
impl std::fmt::Display for TypeName { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(self.0) } }
impl std::fmt::Debug for TypeName { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{:?}", self.0) } }
impl PartialEq<str> for TypeName { fn eq(&self, o: &str) -> bool { self.0 == o } }
impl PartialEq<&str> for TypeName { fn eq(&self, o: &&str) -> bool { self.0 == *o } }
impl From<&str> for TypeName { fn from(s: &str) -> Self { TypeName::new(s) } }
impl From<String> for TypeName { fn from(s: String) -> Self { TypeName::new(&s) } }
impl From<&String> for TypeName { fn from(s: &String) -> Self { TypeName::new(s) } }
impl From<Arc<str>> for TypeName { fn from(s: Arc<str>) -> Self { TypeName::new(&s) } }
impl From<&Arc<str>> for TypeName { fn from(s: &Arc<str>) -> Self { TypeName::new(s) } }

#[derive(Debug, Clone)]
pub struct OberihStruct {
    pub type_name: TypeName,
    pub fields:    FieldRc,
}

impl Drop for OberihStruct {
    fn drop(&mut self) {
        if self.fields.strong_count() == 1 {
            crate::gc::gc_drop();
        }
    }
}

/// Незнищенне (інтерноване) ім'я поля. Кеш місця використання (`FieldSite`) впізнає ключ за адресою, тож
/// ключі struct, створених під час роботи (відповіді `httpGet`, `Request`, результати `parallelMap`),
/// мають жити вічно: інакше адреса звільненого ключа діставалась іншому ключу на іншому індексі й
/// `r.status` читав чуже поле. Набір імен обмежений кодом програми, тож пам'ять не росте.
pub fn intern_field(name: &str) -> Arc<str> {
    use std::sync::{Mutex, OnceLock};
    static T: OnceLock<Mutex<std::collections::HashMap<Box<str>, Arc<str>>>> = OnceLock::new();
    let mut m = T.get_or_init(|| Mutex::new(Default::default())).lock().unwrap();
    if let Some(a) = m.get(name) { return a.clone(); }
    let a: Arc<str> = Arc::from(name);
    m.insert(name.into(), a.clone());
    a
}

impl OberihStruct {
    /// Struct з полями в заданому порядку й інтернованими ключами (для struct, що створюються рантаймом).
    pub fn from_pairs(type_name: &str, fields: Vec<(&str, Value)>) -> Self {
        Self::new(type_name, fields.into_iter().map(|(k, v)| (intern_field(k), v)))
    }

    pub fn new(type_name: impl Into<TypeName>, fields: impl IntoIterator<Item = (impl Into<Arc<str>>, Value)>) -> Self {
        let type_name: TypeName = type_name.into();
        let fields: FieldMap = fields.into_iter().collect();
        crate::gc::gc_alloc(); // раніше structи взагалі не рахувались у gc-stats
        let fields = FieldRc::new(FieldLock::new(fields));
        crate::gc::register_struct_fields(fields.downgrade());
        OberihStruct { type_name, fields }
    }

    /// Ідентичність для трасування циклів (див. `gc::collect_cycles`).
    pub fn ptr_id(&self) -> usize { self.fields.as_ptr() as *const () as usize }

    pub fn get(&self, name: &str) -> Option<Value> {
        self.fields.lock().unwrap().get(name).map(fast_clone)
    }

    /// Читання поля з кешем індексу на місці використання: для того самого типу поле лежить на тому самому
    /// місці, тож замість пошуку за ім'ям — одна перевірка збігу імені за індексом.
    #[inline]
    pub(crate) fn get_at(&self, site: &FieldSite) -> Option<Value> {
        let g = self.fields.lock().unwrap();
        let i = g.cached_pos(self.type_name.as_str().as_ptr() as u64, site)?;
        Some(fast_clone(g.value_at(i)))
    }

    /// Запис у поле з кешем індексу (див. `get_at`); при відсутньому полі повертає значення назад.
    #[inline]
    pub(crate) fn set_at(&self, site: &FieldSite, value: Value) -> Result<(), Value> {
        let mut g = self.fields.lock().unwrap();
        match g.cached_pos(self.type_name.as_str().as_ptr() as u64, site) {
            Some(i) => { *g.value_at_mut(i) = value; Ok(()) }
            None => Err(value),
        }
    }

    pub fn set(&self, name: &str, value: Value) -> bool {
        let mut guard = self.fields.lock().unwrap();
        // get_mut: один пошук і без `name.to_string()` (раніше — contains_key + insert
        // з алокацією рядка на КОЖНУ запис поля).
        if let Some(slot) = guard.get_mut(name) {
            *slot = value;
            true
        } else {
            false
        }
    }

    /// Поверхнева копія — новий Arc<Mutex<...>> з тими ж значеннями.
    pub fn shallow_copy(&self) -> Self {
        let fields = self.fields.lock().unwrap().clone();
        OberihStruct::new(self.type_name.clone(), fields)
    }
}

impl std::fmt::Display for OberihStruct {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let _path = match crate::gc::enter_path(self.ptr_id()) {
            Some(g) => g,
            None => return write!(f, "{}{{<цикл>}}", self.type_name),
        };
        // Знімок + сортування за іменем поля: HashMap дає випадковий порядок,
        // а вивід має бути детермінованим.
        let mut fields: Vec<(String, Value)> = self.fields.lock().unwrap()
            .iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        if let Some((_, variant)) = self.type_name.split_once('.') {
            write!(f, "{}(", variant)?;
            for (i, (_, v)) in fields.iter().enumerate() {
                if i > 0 { write!(f, ", ")?; }
                write!(f, "{}", v.repr())?;
            }
            return write!(f, ")");
        }
        write!(f, "{}{{", self.type_name)?;
        for (i, (k, v)) in fields.iter().enumerate() {
            if i > 0 { write!(f, ", ")?; }
            write!(f, "{}: {}", k, v.repr())?;
        }
        write!(f, "}}")
    }
}

// ---------------------------------------------------------------------------
// SpawnHandle
// ---------------------------------------------------------------------------

/// `spawn` тепер — не окремий потік ОС, а кооперативна задача (Task) у
/// власному планувальнику VM (`self.tasks`). SpawnHandle — просто індекс
/// туди; саме join/isDone реалізовані інструкціями `exec_frame_inner`
/// (перевіряються СПЕЦІАЛЬНО, до звичайного виклику методу — див.
/// `Instr::CallMethod`), бо вони мають вміти ПРИЗУПИНИТИ задачу, що
/// звичайний виклик методу (просто `VR<Value>`) зробити не може.
///
/// Дескриптор РАХУЄ посилання (`Arc`): коли знищено останню його копію, слот задачі в
/// планувальнику можна повернути в обіг. Раніше дескриптор був простим числом, слот не
/// звільнявся ніколи, і `spawn` на кожен запит повільно роздував пам'ять (≈126 Б на запит).
#[derive(Debug, Clone)]
pub struct SpawnHandle {
    pub task_id: usize,
    /// Виконавець-власник (дескриптор не можна використовувати на іншому ядрі).
    pub owner: u64,
    #[allow(dead_code)] // тримає ресурс живим (RAII)
    guard: Arc<HandleGuard>,
}

/// Спільний «лічильник посилань» дескриптора: у `Drop` повідомляє VM, що слот більше ніхто
/// не тримає. Список — потокобезпечний, бо значення можуть знищуватись де завгодно.
#[derive(Debug)]
struct HandleGuard {
    id:       usize,
    released: Arc<std::sync::Mutex<Vec<usize>>>,
}

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if let Ok(mut v) = self.released.lock() { v.push(self.id); }
    }
}

impl SpawnHandle {
    /// Дескриптор, що ні з чим не пов'язаний (тести, REPL).
    #[cfg(test)]
    pub fn detached(task_id: usize) -> SpawnHandle {
        SpawnHandle { task_id, owner: 0, guard: Arc::new(HandleGuard { id: usize::MAX, released: Arc::new(std::sync::Mutex::new(Vec::new())) }) }
    }
}

// ---------------------------------------------------------------------------
// RuntimeError
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum RuntimeError {
    // Помилка виконання
    General(String),
    // ? оператор підняв Err — несе значення помилки
    PropagateErr(Value),
    // Явний return зі значенням (для стеку викликів)
    #[allow(dead_code)]
    Return(Value),
}

impl std::fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            RuntimeError::General(msg)     => write!(f, "RuntimeError: {}", msg),
            RuntimeError::PropagateErr(v)  => write!(f, "Незахоплена помилка: Err({})", v),
            RuntimeError::Return(_)        => write!(f, "Return поза функцією"),
        }
    }
}

type VR<T> = Result<T, RuntimeError>;

fn rt_err(msg: impl Into<String>) -> RuntimeError {
    RuntimeError::General(msg.into())
}

// ---------------------------------------------------------------------------
// VM
// ---------------------------------------------------------------------------

/// Один кадр виклику явного стека (див. `exec_frame_inner`). Раніше був
/// локальним типом усередині `exec_frame_inner`; тепер — рівня модуля,
/// бо `Task` (кооперативна задача `spawn`) мусить володіти `Vec<Frame>`
/// МІЖ викликами `run_task_until_suspend` (задача призупиняється й
/// відновлюється багато разів, а не виконується одним Rust-викликом).
struct Frame {
    fn_index: usize,
    ip:       usize,
    stack:    Vec<Value>,
    locals:   Vec<Value>,
    /// `Some` — це «маркер» виклику функції з модифікаторами стійкості: він не має власного коду,
    /// а веде спроби, повтори, fallback і дедлайни; тіло функції виконує кадр НАД ним
    /// (див. `resil_advance`). Саме тому resilient-рекурсія не росте на стеку Rust.
    resil:    Option<Box<ResilFrame>>,
}

/// Мережевий запит, що виконується у робочому потоці. Містить лише прості
/// рядки/числа (НЕ `Value`) — так значення VM ніколи не перетинають межу
/// потоків, а блокуючий `http_request` виконується поза планувальником.
struct IoJob {
    task_id: usize,
    /// Покоління очікування задачі на момент запиту: після перерваного таймаутом очікування
    /// запізніла відповідь не має потрапити в НАСТУПНЕ очікування тієї ж задачі.
    epoch:   u32,
    method:  String,
    url:     String,
    body:    Option<String>,
    timeout: u64,
    headers: Vec<(String, String)>,
}

/// Завершений мережевий запит: робочий потік → планувальник.
pub(crate) struct IoDone {
    task_id: usize,
    epoch:   u32,
    result:  Result<crate::http_client::HttpResponse, String>,
}

/// Скільки секунд чекати завершення запитів при зупинці сервера (`OBERIH_SHUTDOWN_GRACE_SECS`).
fn shutdown_grace_from_env() -> Duration {
    let secs = std::env::var("OBERIH_SHUTDOWN_GRACE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0 && *s <= 3600.0)
        .unwrap_or(20.0);
    Duration::from_secs_f64(secs)
}

/// Перехоплює SIGTERM/SIGINT (Unix) чи Ctrl+C/Ctrl+Break (Windows) і перетворює на подію
/// планувальника. Перший сигнал — graceful-зупинка; повторний — негайний вихід (код 130),
/// щоб завислий сервер завжди можна було вбити. Встановлюється лише разом із `serve`, тож
/// звичайні скрипти зберігають стандартну поведінку Ctrl+C.
#[cfg(not(test))]
fn install_shutdown_handler(tx: mpsc::Sender<SchedEvent>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static SIGNALS: AtomicUsize = AtomicUsize::new(0);
    let result = ctrlc::set_handler(move || {
        if SIGNALS.fetch_add(1, Ordering::SeqCst) >= 1 {
            crate::logging::emit(crate::logging::Level::Warn, "повторний сигнал — негайний вихід", &[]);
            std::process::exit(130);
        }
        crate::logging::emit(
            crate::logging::Level::Info,
            "отримано сигнал завершення — зупиняю сервер, дочекавшись запитів, що виконуються",
            &[],
        );
        let _ = tx.send(SchedEvent::Shutdown);
    });
    if let Err(e) = result {
        // Обробник уже встановлено (другий serve у процесі) — не критично.
        crate::logging::emit(
            crate::logging::Level::Warn,
            "обробник сигналів не встановлено",
            &[crate::logging::Field::str("reason", &e.to_string())],
        );
    }
}

#[cfg(test)]
fn install_shutdown_handler(_tx: mpsc::Sender<SchedEvent>) {}

/// Подія для планувальника: усе, що приходить з інших потоків, іде ОДНИМ
/// каналом — так планувальник може чекати на мережу й на вхідні HTTP-запити
/// одночасно (`recv_timeout` на двох каналах одразу неможливий).
pub(crate) enum SchedEvent {
    /// Завершився вихідний мережевий запит (`httpGet`/...).
    Io(IoDone),
    /// Завершився `parallelMap`: результати з робочих потоків у порядку входу.
    Parallel(usize, u32, Vec<Result<crate::parallel::Transfer, String>>),
    /// Прийшов вхідний HTTP-запит до сервера (`serve`).
    Http(crate::http_server::Incoming),
    /// Сигнал завершення (SIGTERM/SIGINT/Ctrl+C): graceful-зупинка сервера.
    Shutdown,
    /// Інший потік завершив операцію, на яку чекала задача (канал, м'ютекс): покласти значення
    /// в її стек і продовжити. Застарілі (за `epoch`) події ігноруються.
    Resume(usize, u32, Value, Option<Arc<crate::runtime::Channel>>),
    /// Задача на іншому ядрі завершилась: результат у `TaskCell`.
    CellDone(usize, u32, Arc<crate::runtime::TaskCell>),
    /// Нове завдання для цього виконавця (`spawnParallel`).
    StartRemote(Box<crate::runtime::RemoteJob>),
}

/// Що треба знати про запит, щоб при відповіді записати метрики й access-лог.
struct RequestInfo {
    method:  String,
    path:    String,
    remote:  String,
    started: Instant,
    /// (контекст спана запиту, батьківський span id із `traceparent`, початок у unix-нс)
    otel:    Option<(crate::otel::TraceCtx, Option<[u8; 8]>, u64)>,
}

/// Задача-обробник запиту: куди віддати відповідь і що писати в метрики.
struct ServerTask {
    reply: mpsc::Sender<crate::http_server::ServerResponse>,
    info:  RequestInfo,
}

/// Чи вмикати access-лог (по рядку на запит): `OBERIH_ACCESS_LOG=1|true|yes|on|json`.
fn access_log_from_env() -> bool {
    matches!(
        std::env::var("OBERIH_ACCESS_LOG").ok().map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1") | Some("true") | Some("yes") | Some("on") | Some("json")
    )
}

/// Запущений HTTP-сервер (`serve`).
struct ServerState {
    handle:       crate::http_server::ServerHandle,
    /// Функція-обробник `fn(Request) -> відповідь`.
    handler:      Value,
    /// Задача, що викликала `serve` і чекає (`Serving`) завершення сервера.
    serving_task: usize,
    /// Викликано `stopServer()`: нових запитів не приймаємо, чекаємо на поточні.
    stopping:     bool,
}

/// Скільки мережевих запитів одночасно виконується в робочих потоках.
/// Решта чекає у черзі — без цього 10 000 задач з httpGet створили б 10 000
/// потоків ОС і вичерпали б їх.
pub const MAX_IN_FLIGHT_IO: usize = 256;

/// Чому задача призупинена, і що розбудить її знову.
enum SuspendReason {
    /// Чекає завершення мережевого запиту (`httpGet`/`httpPost`/...).
    WaitingIo,
    /// `sleep(ms)`: чекати до цього моменту часу.
    SleepUntil(Instant),
    /// `serve(...)`: сервер працює, задача чекає на його зупинку (`stopServer()`).
    Serving,
    /// `h.join()`: чекати, поки задача `task_id` не стане `Done`.
    /// `deadline` — необов'язковий таймаут (`h.join(secs)`).
    /// `keep` утримує дескриптор, поки очікувач чекає: інакше лічильник посилань міг би впасти
    /// до нуля й слот звільнився б під ногами в очікувача (`spawn f().join()`).
    WaitingOnTask { task_id: usize, deadline: Option<Instant>, #[allow(dead_code)] keep: Option<SpawnHandle> },
    /// Чекати, поки завершиться ХОЧА Б ОДНА з цих задач (`hedging`).
    WaitingAny(Vec<usize>),
}

/// Контекст нативного коду рівня 1 (див. jit1.rs): дає допоміжній функції виклику доступ до VM.
pub(crate) struct CallCtx {
    vm: *mut VM,
    module: *const crate::compiler::bytecode::Module,
    /// Вкладеність нативних викликів (обмежена: далі викликає інтерпретатор зі своїми кадрами).
    depth: usize,
    ticks: u32,
    deadline: Option<Instant>,
    /// Кадри функцій, що почали виконуватись нативно, але далі потребують інтерпретатора
    /// (від зовнішнього до внутрішнього).
    pending: Vec<Frame>,
    /// Дедлайн минув: інтерпретатор повертає помилку тайм-ауту.
    timed_out: bool,
    /// Помилка з вкладеного виклику (колбек тощо).
    error: Option<RuntimeError>,
}

pub(crate) const T1_RET: usize = usize::MAX;
pub(crate) const T1_ERROR: usize = usize::MAX - 1;
pub(crate) const T1_PENDING: usize = 1 << 62;
const T1_MAX_NEST: usize = 100;

/// Вбудовані функції, які можна виконати з нативного коду: без доступу до VM, без призупинення, а
/// при помилці — без побічних ефектів (виклик тоді повторює інтерпретатор і видає повідомлення).
fn t1_pure_builtin(name: &str) -> bool {
    matches!(name,
        "print" | "println" | "toString" | "toNumber" | "toBool"
        | "strLen" | "strTrim" | "strUpper" | "strLower" | "strContains" | "strStartsWith" | "strEndsWith"
        | "strSplit" | "strJoin" | "strReplace" | "strSlice"
        | "floor" | "ceil" | "round" | "abs" | "sqrt" | "pow" | "min" | "max"
        | "keys" | "values" | "entries" | "mapHas" | "mapGet" | "mapSet" | "mapDelete" | "mapMerge"
        | "typeOf" | "len" | "push" | "pop" | "first" | "last" | "reverse" | "contains" | "range"
        | "jsonParse" | "jsonStringify" | "jsonPretty"
        | "append" | "slice" | "concat" | "indexOf" | "sort" | "sum"
        | "strIndexOf" | "strRepeat" | "strPadLeft" | "strPadRight"
        | "sin" | "cos" | "tan" | "log" | "exp" | "pi" | "sign" | "parseNumber")
}

/// Клас виклику `CallGlobal` для імені, що не є користувацькою функцією (кешується в інструкції).
fn classify_global(name: &str, argc: usize) -> usize {
    if name == "len" && argc == 1 { usize::MAX - 3 }
    else if name == "append" && argc == 2 { usize::MAX - 4 }
    else if t1_pure_builtin(name) { usize::MAX }
    else if crate::stdlib_ext::is_higher_order(name) || is_vm_builtin(name) { usize::MAX - 2 }
    else { usize::MAX - 1 }
}

/// Нативний виклик з нативного коду (`CallGlobal`, `CallMethod`, `Call`). Повертає:
/// 0 — не обробляю (нічого не змінено, інструкцію виконає інтерпретатор);
/// 1 — виконано: результат лежить на місці першого спожитого слота;
/// 2 — слоти спожито, кадр(и) потребують інтерпретатора (`cc.pending`);
/// 3 — минув дедлайн задачі (нічого не змінено; `cc.timed_out`);
/// 4 — виклик завершився помилкою (`cc.error`), стек не змінено.
/// `Vec::clear` для значень: легкі варіанти (Num/Bool/Nil/Int) не потребують виклику `drop_glue`.
#[inline(always)]
fn clear_values(v: &mut Vec<Value>) {
    let n = v.len();
    let p = v.as_mut_ptr();
    // SAFETY: спершу робимо довжину 0 (паніка у drop не призведе до подвійного звільнення), далі
    // знищуємо рівно `n` ініціалізованих елементів.
    unsafe {
        v.set_len(0);
        for i in 0..n {
            let e = p.add(i);
            if !matches!(&*e, Value::Num(_) | Value::Bool(_) | Value::Nil | Value::Int(_)) { std::ptr::drop_in_place(e); }
        }
    }
}

/// Доповнює `v` значеннями `Nil` до довжини `size` без `resize` (який клонує значення).
#[inline(always)]
fn fill_nil(v: &mut Vec<Value>, size: usize) {
    let len = v.len();
    if len >= size { return; }
    v.reserve(size - len);
    unsafe {
        let p = v.as_mut_ptr();
        for i in len..size { std::ptr::write(p.add(i), Value::Nil); }
        v.set_len(size);
    }
}

/// Захід у заголовок циклу з нативного коду tier 1: спроба виконати весь цикл нативним регіоном.
/// ≥ 0 — продовжити з цього ip; -1 — не оброблено; -2 — дедлайн (`cc.timed_out`).
pub(crate) unsafe extern "C" fn t1_region(slot: *const crate::jit::RegionSlot, cc: *mut CallCtx, locals: *mut Value) -> i64 {
    let cc = &mut *cc;
    let module = &*cc.module;
    let r = module.jit.region_run(module, &*slot, locals, cc.deadline);
    if r == -2 { cc.timed_out = true; }
    r
}

pub(crate) unsafe extern "C" fn t1_call(cc: *mut CallCtx, sp: *mut Value, ins: *const Instr) -> i64 {
    let cc = &mut *cc;
    if cc.depth >= T1_MAX_NEST { return 0; }
    let vm = &mut *cc.vm;
    let module = &*cc.module;
    if let Some(d) = cc.deadline {
        cc.ticks = cc.ticks.wrapping_add(1);
        if cc.ticks & 0x3FF == 0 && Instant::now() >= d { cc.timed_out = true; return 3; }
    }
    // Ціль: індекс функції, кількість аргументів, чи є приймач/значення-викликач, захоплені значення.
    let (idx, n, first_consumed, captured): (usize, usize, *mut Value, Option<Vec<Value>>) = match &*ins {
        Instr::CallGlobal { name, argc, cache } => {
            let mut c = cache.get();
            if c == 0 {
                if module.find_fn_index(name).is_none() {
                    c = classify_global(name, *argc);
                    cache.set(c);
                } else { return 0; }
            }
            let n = *argc;
            let args = sp.sub(n);
            if c == usize::MAX - 4 {
                // `append(список, значення)` на місці: без розбору імені й без Vec аргументів.
                if let Value::List(l) = &*args {
                    let v = std::ptr::read(args.add(1));
                    l.push(v);
                    return 1;
                }
                return 0;
            }
            if c == usize::MAX - 3 {
                // `len(список)` без розбору імені: найгарячіша вбудована функція.
                if let Value::List(l) = &*args {
                    let k = l.len() as f64;
                    discard(std::ptr::read(args));
                    std::ptr::write(args, Value::Num(k));
                    return 1;
                }
                return t1_pure_call(name, args, n, args);
            }
            if c == usize::MAX {
                return t1_pure_call(name, args, n, args);
            }
            if c == usize::MAX - 2 {
                return t1_vm_call(cc, vm, name, args, n, args, false);
            }
            if c == usize::MAX - 1 { return 0; }
            if module.functions.get(c - 1).map_or(true, |f| f.name != *name) { return 0; }
            (c - 1, n, args, None)
        }
        Instr::CallMethod { name, arg_count, cache } => {
            let c = cache.get();
            if c == 0 { return 0; }
            let recv = &*sp.sub(*arg_count + 1);
            // Гарячий шлях: тип приймача вже перевірено кешем (а отже, і те, що метод «тривіальний»).
            if let Value::Struct(s) = recv {
                if cache.ty_ok(s.type_name.as_str().as_ptr() as usize, c) {
                    let rcv = sp.sub(*arg_count + 1);
                    let r = t1_method_fast(cc, vm, module, c - 1, *arg_count + 1, rcv, rcv, false);
                    if r >= 0 { return r; }
                }
            }
            let hit = match (recv, module.functions.get(c - 1)) {
                (Value::Struct(s), Some(f)) if f.resilience.is_trivial() => {
                    if cache.ty_ok(s.type_name.as_str().as_ptr() as usize, c) { true } else {
                        let nm = f.name.as_bytes();
                        let (t, m) = (s.type_name.as_bytes(), name.as_bytes());
                        let ok = nm.len() == t.len() + 1 + m.len() && nm[..t.len()] == *t && nm[t.len()] == b'.' && nm[t.len() + 1..] == *m;
                        if ok { cache.set_ty(s.type_name.as_str().as_ptr() as usize, c); }
                        ok
                    }
                }
                _ => false,
            };
            if !hit { return 0; }
            (c - 1, *arg_count + 1, sp.sub(*arg_count + 1), None)
        }
        Instr::Call(argc) => {
            let n = *argc;
            let callee = sp.sub(n + 1);
            let args = sp.sub(n);
            match &*callee {
                Value::Fn(name) if !name.starts_with("__builtin_") => {
                    let Some(i) = module.find_fn_index(name) else { return 0 };
                    (i, n, args, None)
                }
                Value::Closure(name, caps) => {
                    let Some(i) = module.find_fn_index(name) else { return 0 };
                    (i, n, args, Some(caps.clone()))
                }
                Value::Fn(b) => {
                    let bn = &b["__builtin_".len()..];
                    if t1_pure_builtin(bn) {
                        return t1_pure_call(bn, args, n, callee);
                    }
                    if crate::stdlib_ext::is_higher_order(bn) || is_vm_builtin(bn) {
                        if let Err(e) = crate::sandbox::check_builtin(bn, std::slice::from_raw_parts(args as *const Value, n)) {
                            cc.error = Some(rt_err(e));
                            return 4;
                        }
                        return t1_vm_call(cc, vm, bn, args, n, callee, true);
                    }
                    return 0;
                }
                _ => return 0,
            }
        }
        _ => return 0,
    };
    let is_call = matches!(&*ins, Instr::Call(_));
    let target = &module.functions[idx];
    if !target.resilience.is_trivial() { return 0; }
    let args = sp.sub(n);
    // Рівень 2: чисто числова функція (лише без приймача/захоплених значень).
    if captured.is_none() && !matches!(&*ins, Instr::CallMethod { .. }) {
        let slice = std::slice::from_raw_parts(args as *const Value, n);
        if let Some(out) = module.jit.try_call(module, idx, slice, cc.deadline) {
            match out {
                crate::jit::JitOutcome::Value(v) => {
                    if is_call { let callee = first_consumed.sub(1); discard(std::ptr::read(callee)); std::ptr::write(callee, v); }
                    else { std::ptr::write(first_consumed, v); }
                    return 1;
                }
                crate::jit::JitOutcome::Timeout => { cc.timed_out = true; return 3; }
                crate::jit::JitOutcome::Bail => {}
            }
        }
    }
    if captured.is_none() {
        let rs = if is_call { args.sub(1) } else { first_consumed };
        let r = t1_method_fast(cc, vm, module, idx, n, args, rs, is_call);
        if r >= 0 { return r; }
    }
    let ncap = captured.as_ref().map_or(0, |c| c.len());
    let size = target.local_count.max(n + ncap);
    let Some(nat) = module.jit1.native_for(module, idx, 0, size) else { return 0 };
    let mut locals: Vec<Value> = vm.take_vec(size);
    if let Some(c) = captured { locals.extend(c); }
    for i in 0..n { locals.push(std::ptr::read(args.add(i))); }
    fill_nil(&mut locals, size);
    // Значення-викликач (Fn/Closure) споживається разом з аргументами.
    let result_slot = if is_call {
        let callee = args.sub(1);
        discard(std::ptr::read(callee));
        callee
    } else { first_consumed };
    t1_run_native(cc, vm, nat, idx, target.code.len(), locals, result_slot)
}

/// Розмір буферів кадру на стеку Rust для швидкого шляху виклику методу.
const FAST_LOCALS: usize = 12;
const FAST_STACK: usize = 16;

/// Виклик методу без `Vec`-кадрів: локальні змінні й стек операндів лежать у буферах на стеку Rust.
/// Повертає -1, якщо швидкий шлях непридатний (тоді працює загальний), інакше — як `t1_call`.
#[inline(never)]
unsafe fn t1_method_fast(cc: &mut CallCtx, vm: &mut VM, module: &Module, idx: usize, n: usize, args: *mut Value, result_slot: *mut Value, is_call: bool) -> i64 {
    use std::mem::MaybeUninit;
    let target = &module.functions[idx];
    let size = target.local_count.max(n);
    if size > FAST_LOCALS { return -1; }
    let Some(nat) = module.jit1.native_for(module, idx, 0, size) else { return -1 };
    let mut lbuf: [MaybeUninit<Value>; FAST_LOCALS] = MaybeUninit::uninit().assume_init();
    let mut sbuf: [MaybeUninit<Value>; FAST_STACK] = MaybeUninit::uninit().assume_init();
    let lp = lbuf.as_mut_ptr() as *mut Value;
    let sp = sbuf.as_mut_ptr() as *mut Value;
    std::ptr::copy_nonoverlapping(args as *const Value, lp, n);
    for i in n..size { std::ptr::write(lp.add(i), Value::Nil); }
    // Точка неповернення: аргументи переїхали в буфер; значення-викликач (Fn) споживається разом з ними.
    if is_call { discard(std::ptr::read(result_slot)); }
    let base = cc.pending.len();
    cc.depth += 1;
    let mut len_out = 0usize;
    let ccp: *mut CallCtx = cc;
    let nip = nat(sp, 0, FAST_STACK, lp, 0, &mut len_out, ccp);
    let cc = &mut *ccp;
    cc.depth -= 1;
    let code_len = target.code.len();
    let done = nip == T1_RET || (nip & T1_PENDING == 0 && nip >= code_len && nip < T1_ERROR);
    if done && len_out >= 1 {
        let v = std::ptr::read(sp.add(len_out - 1));
        for i in 0..len_out - 1 { std::ptr::drop_in_place(sp.add(i)); }
        for i in 0..size {
            let e = lp.add(i);
            if !matches!(&*e, Value::Num(_) | Value::Bool(_) | Value::Nil | Value::Int(_)) { std::ptr::drop_in_place(e); }
        }
        std::ptr::write(result_slot, v);
        return 1;
    }
    // Повільний шлях: переносимо кадр у звичайні вектори й віддаємо загальній логіці.
    let mut stack: Vec<Value> = vm.take_vec(FAST_STACK);
    for i in 0..len_out { stack.push(std::ptr::read(sp.add(i))); }
    let mut locals: Vec<Value> = vm.take_vec(size);
    for i in 0..size { locals.push(std::ptr::read(lp.add(i))); }
    if done {
        let v = stack.pop().unwrap_or(Value::Nil);
        vm.recycle_vec(stack);
        vm.recycle_vec(locals);
        std::ptr::write(result_slot, v);
        return 1;
    }
    if nip == T1_ERROR {
        cc.pending.insert(base, Frame { fn_index: idx, ip: code_len, stack, locals, resil: None });
        return 2;
    }
    let ip = nip & !T1_PENDING;
    cc.pending.insert(base, Frame { fn_index: idx, ip, stack, locals, resil: None });
    2
}

/// Виконує нативно підготовлений кадр; результат — у `result_slot` або кадри в `cc.pending`.
unsafe fn t1_run_native(cc: &mut CallCtx, vm: &mut VM, nat: crate::jit1::NativeFn, idx: usize, code_len: usize, mut locals: Vec<Value>, result_slot: *mut Value) -> i64 {
    let mut stack: Vec<Value> = vm.take_vec(8);
    if stack.capacity() < 8 { stack.reserve(16); }
    let base = cc.pending.len();
    cc.depth += 1;
    let mut len_out = 0usize;
    let ccp: *mut CallCtx = cc;
    let nip = nat(stack.as_mut_ptr(), 0, stack.capacity(), locals.as_mut_ptr(), 0, &mut len_out, ccp);
    let cc = &mut *ccp;
    cc.depth -= 1;
    stack.set_len(len_out);
    if nip == T1_RET || (nip & T1_PENDING == 0 && nip >= code_len && nip < T1_ERROR) {
        let v = stack.pop().unwrap_or(Value::Nil);
        vm.recycle_vec(stack);
        vm.recycle_vec(locals);
        std::ptr::write(result_slot, v);
        return 1;
    }
    if nip == T1_ERROR {
        // Помилку вже збережено в `cc.error`; кадр лишаємо в pending, щоб значення звільнились штатно.
        cc.pending.insert(base, Frame { fn_index: idx, ip: code_len, stack, locals, resil: None });
        return 2;
    }
    let ip = nip & !T1_PENDING;
    cc.pending.insert(base, Frame { fn_index: idx, ip, stack, locals, resil: None });
    2
}

/// Вбудована «безпечна» функція: аргументи клонуються, при помилці нічого не змінено (0).
unsafe fn t1_pure_call(name: &str, args: *mut Value, n: usize, first: *mut Value) -> i64 {
    let v: Vec<Value> = std::slice::from_raw_parts(args as *const Value, n).iter().cloned().collect();
    match crate::stdlib::call_builtin(name, v) {
        Ok(r) => {
            for i in 0..n { discard(std::ptr::read(args.add(i))); }
            if first != args { discard(std::ptr::read(first)); }
            std::ptr::write(first, r);
            1
        }
        // Помилку (і її текст) видасть інтерпретатор, повторивши виклик.
        Err(_) => 0,
    }
}

/// Функції вищого порядку й `vm`-вбудовані: виконуються через VM (колбеки можуть мати побічні
/// ефекти, тому повторювати виклик не можна — помилку повертаємо як є, код 4).
unsafe fn t1_vm_call(cc: &mut CallCtx, vm: &mut VM, name: &str, args: *mut Value, n: usize, first: *mut Value, _is_call: bool) -> i64 {
    let v: Vec<Value> = std::slice::from_raw_parts(args as *const Value, n).iter().cloned().collect();
    let r = if is_vm_builtin(name) { vm.vm_builtin(name, v) } else { vm.call_higher_order(name, v) };
    match r {
        Ok(r) => {
            for i in 0..n { discard(std::ptr::read(args.add(i))); }
            if first != args { discard(std::ptr::read(first)); }
            std::ptr::write(first, r);
            1
        }
        Err(e) => { cc.error = Some(e); 4 }
    }
}


/// Результат одного кроку виконання кадру — див. `exec_frame_inner`.
enum FrameOutcome {
    /// Викликати ІНШУ просту функцію: (індекс у module.functions, локальні змінні нового кадру).
    CallFrame(usize, Vec<Value>),
    /// Resilient-виклик: покласти готовий кадр-маркер.
    CallMarker(Frame),
    /// Кадри, що почали виконуватись нативно (рівень 1 JIT) і продовжуються в інтерпретаторі.
    CallPending(Vec<Frame>),
    /// Поточний (НАЙВЕРХНІШИЙ) кадр завершився цим значенням (явний Return чи кінець коду).
    Return(Value),
    /// Призупинити ВСЮ задачу (не лише поточний кадр) — плановик продовжить
    /// інші готові задачі й поверне керування сюди, коли умова виконається.
    Suspend(SuspendReason),
}

/// Стан кооперативної задачі (`spawn`) у планувальнику VM.
enum TaskState {
    /// Можна виконувати прямо зараз.
    Ready,
    /// Виконується просто зараз (її call_stack винесено з Task на час кроку) —
    /// потрібен, щоб вкладений виклик планувальника (resilient-функція всередині
    /// задачі) не вибрав її повторно як "готову".
    Running,
    /// Призупинена — див. `SuspendReason`.
    Suspended(SuspendReason),
    /// Завершена — значення (чи помилка) готові, і більше не зміняться.
    Done(VR<Value>),
}

/// Кооперативна задача: власний явний стек викликів + стан у планувальнику.
/// "Головна" задача (саме виконання програми) — теж Task (із тих самих
/// причин, що й `spawn`-задачі), просто завжди task_id == той, що очікує
/// викликач `exec_frame_inner`.
struct Task {
    call_stack: Vec<Frame>,
    state:      TaskState,
    /// Кооперативний `deadline`/`timeout`: після цього моменту задачу буде
    /// перервано з помилкою "timeout" (див. `exec_with_limit`,
    /// `drive_until_done`, перевірки в `run_task_until_suspend`).
    deadline:   Option<Instant>,
    /// Задачу скасовано за дедлайном: її слот НЕ можна використовувати повторно
    /// (запізніла відповідь мережевого запиту могла б потрапити іншій задачі).
    cancelled:  bool,
    /// Усі дескриптори `spawn` знищено, а задача ще виконується: її слот звільниться самотужки
    /// при завершенні.
    detached:   bool,
    /// Дедлайн, успадкований при створенні (не залежить від маркерів у стеку).
    base_deadline: Option<Instant>,
    /// Покоління очікування (мережа/parallelMap): росте, коли очікування перервано помилкою.
    epoch:      u32,
    /// Задача — результат `spawnParallel`: кадрів немає, завершується доставкою з робочого потоку.
    par_handle: bool,
    /// Помилка, яку планувальник «вкинув» у призупинену задачу (таймаут): при наступному запуску
    /// стек розмотується до найближчого маркера resilient-виклику.
    pending_err: Option<RuntimeError>,
    /// Бюджети/пули повторів/ключі ідемпотентності цієї задачі (див. `TaskScopes`).
    scopes:     TaskScopes,
}

impl Task {
    fn new(call_stack: Vec<Frame>, state: TaskState) -> Task {
        Task { call_stack, state, deadline: None, cancelled: false, detached: false,
               base_deadline: None, epoch: 0, pending_err: None, scopes: TaskScopes::default(), par_handle: false }
    }
}

/// Стан, що діє «на піддерево викликів» і тому живе в задачі, а не в VM: інакше задачі, що
/// чергуються в планувальнику, бачили б чужі бюджети й пули повторів.
#[derive(Default, Clone)]
struct TaskScopes {
    budgets:     Vec<Arc<Mutex<crate::resilience::BudgetScope>>>,
    idem_keys:   Vec<Value>,
    retry_pools: Vec<Arc<std::sync::atomic::AtomicU32>>,
    trace_depth: usize,
    /// Контекст розподіленого трасування (OpenTelemetry): успадковується дочірніми задачами.
    trace:       Option<crate::otel::TraceCtx>,
}

/// Стан виклику resilient-функції (живе в кадрі-маркері).
struct ResilFrame {
    fn_index: usize,
    args: Vec<Value>,
    keys: MemoKeys,
    phase: Phase,
    attempt: u32,
    max_tries: u32,
    overall: Option<Instant>,
    outer_limit: Option<Instant>,
    limit: Option<Instant>,
    entered: bool,
    entered_pool: bool,
    entered_budget: bool,
    entered_idem: bool,
    bulkhead: Option<Arc<Mutex<u32>>>,
    /// OpenTelemetry: (контекст спана цього виклику, контекст батька для відновлення, початок у unix-нс).
    otel: Option<(crate::otel::TraceCtx, Option<crate::otel::TraceCtx>, u64)>,
    t0: Instant,
    err: Option<RuntimeError>,
}

struct Hedge { hedged: bool, kids: Vec<usize>, hedge_at: Instant, first_failure: Option<VR<Value>> }

enum Phase {
    Launch,
    Attempt,
    Hedge(Box<Hedge>),
    Degrade(Value),
    Fallback(Value),
    Emergency(Option<VR<Value>>),
    Done,
}

enum Begun { Value(Value), Marker(Frame) }

enum Adv { Continue, Suspend(SuspendReason), Finished(VR<Value>) }

/// Найближчий дедлайн задачі: найсуворіший серед маркерів у стеку та успадкованого.
fn eff_deadline(call_stack: &[Frame], base: Option<Instant>) -> Option<Instant> {
    // Межа найближчого (верхнього) маркера вже враховує всі зовнішні (`outer_limit`).
    match call_stack.iter().rev().find_map(|f| f.resil.as_ref()) {
        Some(m) => match m.phase { Phase::Attempt | Phase::Hedge(_) | Phase::Launch => m.limit, _ => m.outer_limit },
        None => base,
    }
}

/// Результат спроби швидкого (без рекурсії Rust) виклику — див. `resolve_plain_call`.
enum CallOutcome {
    /// Проста функція: штовхнути новий Frame у явний стек викликів.
    NewFrame(usize, Vec<Value>),
    /// Уже готове значення (builtin, resilient-функція, чи ціла помилка).
    Value(Value),
    /// Resilient-функція: кадр-маркер, що кладеться у стек задачі.
    Marker(Frame),
}

/// Секунди -> Duration із захистом від NaN/від'ємних/гігантських значень
/// (`Duration::from_secs_f64` у них панікує).
/// Префікс помилки вичерпаного бюджету (`chargeBudget`): такі збої не повторюються.
const BUDGET_ERR_PREFIX: &str = "budget exceeded";

/// Ключі, під якими результат виклику кладеться в `cache`/`idempotent`/`durable`.
#[derive(Default, Clone)]
struct MemoKeys {
    cache: Option<String>,
    idem: Option<String>,
    idem_val: Option<Value>,
    durable: Option<String>,
}

/// Чим закінчилось очікування в `drive_any`.
enum Driven { Done(usize), Timeout, Deadlock(RuntimeError) }

/// Коротке текстове подання значення для траси (обрізане).
fn trace_text(v: &Value, max: usize) -> String { trace_text_str(&v.to_string(), max) }
fn trace_text_str(s: &str, max: usize) -> String {
    let one: String = s.chars().map(|c| if c == '\n' { ' ' } else { c }).collect();
    if one.chars().count() <= max { one } else { format!("{}…", one.chars().take(max).collect::<String>()) }
}

fn secs_to_duration(secs: f64) -> Duration {
    Duration::from_secs_f64(if secs.is_finite() && secs > 0.0 { secs.min(31_536_000.0) } else { 0.0 })
}

pub struct VM {
    /// Індекс інструкції, що виконується (для рядка в повідомленні про помилку).
    err_ip: usize,
    /// Трасa останньої необробленої помилки: (функція, рядок), від місця помилки до `main`.
    err_trace: Vec<(String, u32)>,
    module:    Arc<Module>,
    cb_state:  HashMap<String, CircuitState>,
    rl_state:  HashMap<String, RateLimitState>,
    bh_state:  HashMap<String, Arc<Mutex<u32>>>,
    /// Стек викликів для діагностики
    call_stack: Vec<String>,
    /// Поточна глибина рекурсії Oberih-викликів (exec_frame у exec_frame).
    /// VM досі рекурсивний на рівні Rust (кожен виклик — новий кадр стека
    /// ОС), тож нескінченна чи надто глибока рекурсія користувача раніше
    /// завершувала процес цілком (`stack overflow`, SIGABRT) замість
    /// контрольованої помилки Oberih. Цей лічильник ловить це ДО того, як
    /// реальний стек ОС вичерпається (разом з більшим стеком для потоку
    /// виконання — див. `run_with_big_stack`), і повертає звичайний
    /// RuntimeError, який можна зловити через `Result`/fallback, як і будь-яку
    /// іншу помилку. Справжня, не обмежена стеком рекурсія (довільної
    /// глибини без зростання стека Rust) вимагала б явного стека кадрів
    /// замість рекурсії виконавця — значно більша переробка ядра VM.
    call_depth: usize,
    /// Планувальник кооперативних задач (`spawn`) — див. `Task`/`TaskState`.
    /// Завершені задачі лишаються тут позначеними `Done` (не видаляються
    /// одразу — видалення по index зсунуло б id усіх інших задач); для
    /// довгоживучого процесу з дуже багатьма `spawn` без `join` це означає
    /// повільне зростання пам'яті — відома, незакрита сьогодні межа.
    tasks: Vec<Task>,
    /// Черга готових до виконання задач (FIFO) — замість сканування всього
    /// `tasks` на кожен крок, що давало O(n²) на тисячах задач.
    ready: std::collections::VecDeque<usize>,
    /// Таймери (пробудження `sleep` і дедлайни `join(secs)`), мін-купа за часом.
    /// Записи можуть бути застарілими (задачу вже розбуджено інакше) —
    /// перевіряються при вийманні.
    timers: std::collections::BinaryHeap<std::cmp::Reverse<(Instant, usize)>>,
    /// target -> id задач, що чекають на нього через `join`.
    waiters: HashMap<usize, Vec<usize>>,
    /// Канал завершених мережевих запитів (робочі потоки → планувальник).
    io_tx: mpsc::Sender<SchedEvent>,
    io_rx: mpsc::Receiver<SchedEvent>,
    /// Скільки запитів зараз виконується в робочих потоках.
    io_in_flight: usize,
    /// Запити, що чекають вільного «слоту» (див. MAX_IN_FLIGHT_IO).
    io_queue: std::collections::VecDeque<IoJob>,
    /// Скільки викликів `parallelMap` зараз виконується (окремо від мережевих слотів).
    par_running: usize,
    /// Виклики `parallelMap`, що чекають вільного місця (див. `par_job_cap`).
    par_queue: std::collections::VecDeque<(usize, u32, crate::parallel::ParJob)>,
    /// HTTP-сервер (`serve`), якщо запущено.
    server: Option<ServerState>,
    /// Задачі-обробники запитів: task_id -> канал відповіді в потік з'єднання.
    server_tasks: HashMap<usize, ServerTask>,
    /// Писати access-лог (рядок на запит) — див. `access_log_from_env`.
    access_log: bool,
    /// Коли витікає час на завершення запитів після `stopServer()`/сигналу (див. `shutdown_grace`).
    shutdown_deadline: Option<Instant>,
    /// Скільки чекати завершення запитів, що виконуються, перш ніж їх обірвати (відповідь 503).
    /// За замовчуванням 20 с; змінюється змінною середовища `OBERIH_SHUTDOWN_GRACE_SECS`.
    shutdown_grace: Duration,
    /// Дедлайни призупинених задач (мін-купа; записи можуть бути застарілими).
    deadlines: std::collections::BinaryHeap<std::cmp::Reverse<(Instant, usize)>>,
    epoch_counter: u32,
    /// Унікальний номер цього виконавця (дескриптор `spawn` чужого виконавця не можна `join`-ити тут).
    vm_id: u64,
    /// Виконавець-демон (ядро `spawnParallel`): живе й чекає подій, поки процес працює.
    daemon: bool,
    /// Лічильник завантаженості виконавця (для розподілу завдань між ядрами).
    load: Option<Arc<std::sync::atomic::AtomicUsize>>,
    /// Задачі цього виконавця, чий результат віддається на інше ядро.
    remote_cells: HashMap<usize, Arc<crate::runtime::TaskCell>>,
    /// Скільки задач чекають подій від інших потоків (канали, результати інших ядер).
    remote_waiting: usize,
    /// Порожні Vec<Value> від завершених кадрів — повторно використовуються (без malloc на виклик).
    vec_pool: Vec<Vec<Value>>,
    /// Бюджети/пули/ключі активної задачі (підміняються при перемиканні задач).
    scopes: TaskScopes,
    /// Дедлайн задачі, що виконується просто зараз: вкладений виклик resilient-функції
    /// успадковує суворіший із двох (внутрішня не може жити довше за зовнішню).
    current_task_deadline: Option<Instant>,
    /// Активні спільні бюджети повторів (`retryBudget`): стек у порядку вкладення викликів.
    /// Кожен ПОВТОР (спроба №2 і далі) будь-якої resilient-функції всередині викликає віднімає
    /// 1 від УСІХ активних пулів; коли хоч один порожній — повтори припиняються.
    /// Пам'ять модифікатора `cache` (глибокі копії результатів, TTL, обмежений розмір).
    memo_cache: crate::resilience::Memo,
    /// Результати `idempotent(key: …)`: повторний виклик з тим самим ключем не виконується.
    memo_idem: crate::resilience::Memo,
    /// Активні бюджети (`budget(tokens: …, cost: …)`): стек у порядку вкладення викликів.
    /// Ключі ідемпотентності активних викликів (віддає `currentIdempotencyKey()`).
    /// Вкладеність викликів `traced`-функцій (відступ у трасі).
    /// Слоти `spawn`-задач, дескриптори яких знищено (заповнюється з `HandleGuard::drop`).
    released_handles: Arc<std::sync::Mutex<Vec<usize>>>,
    /// Вільні слоти в `tasks` (завершені задачі-обробники): без повторного
    /// використання довгоживучий сервер ріс би в пам'яті на кожен запит.
    free_slots: Vec<usize>,
}

/// Максимальна кількість задач (`spawn`) на один VM: без ліміту нескінченне
/// створення задач (`fn f() { spawn f() ... }`) тихо з'їдало б усю пам'ять.
/// Імена вбудованих функцій, яким потрібен стан VM (обробляє `vm_builtin`).
pub fn is_vm_builtin(name: &str) -> bool { matches!(name, "currentIdempotencyKey" | "chargeBudget" | "budgetLeft") }

pub const MAX_TASKS: usize = 1_000_000;

static NEXT_VM_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);


/// Максимальна глибина викликів Oberih-функцій (`sum(n) { return n + sum(n-1) }`
/// на глибину понад це дасть помилку, а не впаде процес). Підібрано з запасом
/// відносно розміру стека потоку виконання (`BIG_STACK_SIZE`), емпірично
/// виміряним коштом ~3 КБ стека ОС на один рівень `exec_frame`.
pub const MAX_CALL_DEPTH: usize = 150_000;

/// Межа глибини ЯВНОГО стека кадрів (`exec_frame_inner`'s call_stack) —
/// росте в купі, не на стеку ОС, тож набагато щедріша за MAX_CALL_DEPTH
/// (яка досі діє лише для функцій з модифікаторами стійкості — вони йдуть
/// старим, рекурсивним на рівні Rust шляхом). Межа все одно потрібна:
/// "без обмежень" на практиці означає "вичерпати всю пам'ять процесу й
/// зависнути", а не "справді безмежна рекурсія".
pub const MAX_EXPLICIT_CALL_DEPTH: usize = 500_000;

/// Розмір стека потоку, на якому реально виконується Oberih-програма.
/// Типовий стек головного потоку ОС (8 МБ) вичерпувався вже на ~2500
/// рівнях рекурсії — зась для майже будь-якого нетривіального рекурсивного
/// алгоритму. 512 МБ віртуальної пам'яті майже нічого не коштують, поки
/// сторінки не торкнулись (ОС виділяє їх лінькувато), тож це безпечний запас.
pub(crate) const BIG_STACK_SIZE: usize = 512 * 1024 * 1024;

/// Запускає `f` на НОВОМУ потоці з великим стеком і повертає керування одразу
/// (на відміну від `run_with_big_stack`, що чекає). Для довгоживучих
/// потоків-виконавців (REPL).
pub fn spawn_big_stack_thread<F>(f: F)
where
    F: FnOnce() + Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(BIG_STACK_SIZE)
        .spawn(f)
        .expect("не вдалось створити потік виконання");
}

/// Виконує `f` на окремому потоці з великим стеком (`BIG_STACK_SIZE`) і
/// чекає результат. Усі команди, що реально ВИКОНУЮТЬ Oberih-код (`run`,
/// `test`, REPL), мають йти через це, а не напряму — інакше `MAX_CALL_DEPTH`
/// безглуздий: лічильник підібраний під великий стек, і з типовим стеком
/// головного потоку впаде задовго до ліміту.
pub fn run_with_big_stack<F, T>(f: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .stack_size(BIG_STACK_SIZE)
        .spawn(f)
        .expect("не вдалось створити потік виконання")
        .join()
        .unwrap_or_else(|e| std::panic::resume_unwind(e))
}

#[derive(Debug)]
struct CircuitState {
    failures:    u32,
    open_until:  Option<Instant>,
}

#[derive(Debug)]
struct RateLimitState {
    count:       u32,
    window_start: Instant,
}

impl VM {
    pub fn new(module: Module) -> Self {
        Self::with_shared_module(Arc::new(module))
    }

    /// Нова VM над модулем, що вже лежить в `Arc` — так робочі потоки `parallelMap` діляться
    /// ОДНИМ незмінним байткодом, а не клонують його щоразу.
    pub fn with_shared_module(module: Arc<Module>) -> Self {
        let (io_tx, io_rx) = mpsc::channel();
        VM {
            module,
            cb_state:   HashMap::new(),
            rl_state:   HashMap::new(),
            bh_state:   HashMap::new(),
            call_stack: Vec::new(),
            err_ip: 0,
            err_trace: Vec::new(),
            call_depth: 0,
            tasks: Vec::new(),
            ready: std::collections::VecDeque::new(),
            timers: std::collections::BinaryHeap::new(),
            waiters: HashMap::new(),
            io_tx, io_rx,
            io_in_flight: 0,
            io_queue: std::collections::VecDeque::new(),
            par_running: 0,
            par_queue: std::collections::VecDeque::new(),
            server: None,
            server_tasks: HashMap::new(),
            access_log: access_log_from_env(),
            free_slots: Vec::new(),
            shutdown_deadline: None,
            shutdown_grace: shutdown_grace_from_env(),
            deadlines: Default::default(),
            epoch_counter: 0,
            vm_id: NEXT_VM_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            daemon: false,
            load: None,
            remote_cells: HashMap::new(),
            remote_waiting: 0,
            vec_pool: Vec::new(),
            scopes: TaskScopes::default(),
            memo_cache: Default::default(),
            memo_idem: Default::default(),
            released_handles: Arc::new(std::sync::Mutex::new(Vec::new())),
            current_task_deadline: None,
        }
    }

    /// Виклик точки входу — fn main().
    pub fn run(&mut self) -> VR<Value> {
        self.call_fn("main", vec![])
    }

    /// Виклик функції по імені.
    pub fn call_fn(&mut self, name: &str, args: Vec<Value>) -> VR<Value> {
        // Модуль — `Arc`: беремо посилання на нього замість глибокого `CompiledFn::clone` на кожен виклик.
        let module = Arc::clone(&self.module);
        let compiled = module.find_fn(name)
            .ok_or_else(|| rt_err(format!("Функція '{}' не знайдена", name)))?;

        self.call_stack.push(name.to_string());
        let result = self.call_compiled(compiled, args);
        self.call_stack.pop();

        // Якщо помилка — додаємо стек викликів
        match result {
            Err(RuntimeError::General(msg)) if !msg.contains("\nСтек викликів:") => {
                if self.call_stack.is_empty() {
                    // Ми на верхньому рівні — форматуємо з стеком
                    Err(RuntimeError::General(msg))
                } else {
                    Err(RuntimeError::General(msg))
                }
            }
            other => other,
        }
    }

    /// Викликає будь-яке викликане значення: функцію користувача або builtin
    /// (зокрема функції вищого порядку, яким потрібен доступ до VM).
    pub fn call_value(&mut self, f: &Value, args: Vec<Value>) -> VR<Value> {
        match f {
            Value::Fn(name) if name.starts_with("__builtin_") => {
                let b = &name[10..];
                if is_vm_builtin(b) {
                    self.vm_builtin(b, args)
                } else if crate::stdlib_ext::is_higher_order(b) {
                    self.call_higher_order(b, args)
                } else {
                    crate::stdlib::call_builtin(b, args)
                }
            }
            Value::Fn(name) => self.call_fn(name, args),
            // Замикання: захоплені значення йдуть першими параметрами синтетичної функції
            Value::Closure(name, captured) => {
                let mut full = captured.clone();
                full.extend(args);
                self.call_fn(name, full)
            }
            other => Err(rt_err(format!("Не можна викликати {}", other))),
        }
    }

    /// Вбудовані функції, що читають/міняють стан VM: `currentIdempotencyKey()`, `chargeBudget(tokens[, cost])`,
    /// `budgetLeft()`.
    fn vm_builtin(&mut self, name: &str, args: Vec<Value>) -> VR<Value> {
        let num = |i: usize, what: &str| -> VR<f64> {
            match args.get(i) {
                None => Ok(0.0),
                Some(Value::Num(n)) if n.is_finite() && *n >= 0.0 => Ok(*n),
                Some(o) => Err(rt_err(format!("{}: {} має бути невід'ємним числом, отримано {}", name, what, o))),
            }
        };
        match name {
            "currentIdempotencyKey" => Ok(self.scopes.idem_keys.last().cloned().unwrap_or(Value::Nil)),
            "chargeBudget" => {
                if args.is_empty() || args.len() > 2 { return Err(rt_err("chargeBudget(tokens[, cost]): очікується 1–2 аргументи")); }
                let (tokens, cost) = (num(0, "tokens")?, num(1, "cost")?);
                let arcs = self.scopes.budgets.clone();
                let mut snap: Vec<crate::resilience::BudgetScope> = arcs.iter().map(|a| a.lock().unwrap().clone()).collect();
                let r = crate::resilience::charge(&mut snap, tokens, cost);
                if r.is_ok() { for (a, v) in arcs.iter().zip(snap) { *a.lock().unwrap() = v; } }
                match r {
                    Ok(()) => Ok(Value::Nil),
                    // Як `?`: помилка піднімається до найближчої resilient-функції (там спрацює fallback).
                    Err(what) => Err(RuntimeError::PropagateErr(Value::Str(format!("{}: {}", BUDGET_ERR_PREFIX, what)))),
                }
            }
            "budgetLeft" => {
                if self.scopes.budgets.is_empty() { return Ok(Value::Nil); }
                let snap: Vec<crate::resilience::BudgetScope> = self.scopes.budgets.iter().map(|a| a.lock().unwrap().clone()).collect();
                let (t, c) = crate::resilience::left(&snap);
                let mut m = crate::gc::OMap::new();
                m.insert(crate::gc::MapKey::Str("tokens".into()), t.map(Value::Num).unwrap_or(Value::Nil));
                m.insert(crate::gc::MapKey::Str("cost".into()),   c.map(Value::Num).unwrap_or(Value::Nil));
                Ok(Value::Map(crate::gc::GcMap::new(m)))
            }
            other => Err(rt_err(format!("внутрішня помилка: '{}' не є VM-builtin", other))),
        }
    }

    /// map / filter / reduce / each / any / all / find / sortBy.
    /// Перший аргумент — список, другий — функція (ім'я функції як значення).
    fn call_higher_order(&mut self, name: &str, args: Vec<Value>) -> VR<Value> {
        let list = match args.get(0) {
            Some(Value::List(l)) => l.to_vec(),
            Some(o) => return Err(rt_err(format!("{}: перший аргумент має бути List, отримано {}", name, o))),
            None    => return Err(rt_err(format!("{}: потрібні аргументи (список, функція)", name))),
        };
        let f = match args.get(1) {
            Some(f @ (Value::Fn(_) | Value::Closure(..))) => f.clone(),
            Some(o) => return Err(rt_err(format!(
                "{}: другий аргумент має бути функцією (передайте ім'я функції), отримано {}", name, o
            ))),
            None => return Err(rt_err(format!("{}: потрібна функція другим аргументом", name))),
        };
        match name {
            "map" => {
                let mut out = Vec::with_capacity(list.len());
                for x in list { out.push(self.call_value(&f, vec![x])?); }
                Ok(Value::List(GcList::new(out)))
            }
            "filter" => {
                let mut out = Vec::new();
                for x in list {
                    if self.call_value(&f, vec![x.clone()])?.is_truthy() { out.push(x); }
                }
                Ok(Value::List(GcList::new(out)))
            }
            // reduce(list, f, init?) — f(acc, x); без init береться перший елемент
            "reduce" => {
                let mut it = list.into_iter();
                let mut acc = match args.get(2) {
                    Some(init) => init.clone(),
                    None => it.next().ok_or_else(|| rt_err("reduce: порожній список без початкового значення"))?,
                };
                for x in it { acc = self.call_value(&f, vec![acc, x])?; }
                Ok(acc)
            }
            "each" => {
                for x in list { self.call_value(&f, vec![x])?; }
                Ok(Value::Nil)
            }
            "any" => {
                for x in list { if self.call_value(&f, vec![x])?.is_truthy() { return Ok(Value::Bool(true)); } }
                Ok(Value::Bool(false))
            }
            "all" => {
                for x in list { if !self.call_value(&f, vec![x])?.is_truthy() { return Ok(Value::Bool(false)); } }
                Ok(Value::Bool(true))
            }
            "find" => {
                for x in list {
                    if self.call_value(&f, vec![x.clone()])?.is_truthy() { return Ok(x); }
                }
                Ok(Value::Nil)
            }
            // sortBy(list, keyFn) — стабільне сортування за ключем keyFn(x)
            "sortBy" => {
                let mut keys = Vec::with_capacity(list.len());
                for x in &list { keys.push(self.call_value(&f, vec![x.clone()])?); }
                let sorted = crate::stdlib_ext::sort_by_keys(list, keys)
                    .map_err(|e| rt_err(format!("sortBy: {}", e)))?;
                Ok(Value::List(GcList::new(sorted)))
            }
            other => Err(rt_err(format!("Невідома функція вищого порядку: {}", other))),
        }
    }

    /// Повертає поточний стек викликів як рядок
    /// Рядок верхнього кадру останньої помилки (0 — невідомо).
    pub fn error_line(&self) -> usize {
        self.err_trace.first().map(|(_, l)| *l as usize).unwrap_or(0)
    }

    pub fn format_call_stack(&self) -> String {
        if !self.err_trace.is_empty() {
            let mut s = "Стек викликів:".to_string();
            for (name, line) in &self.err_trace {
                if *line > 0 { s.push_str(&format!("\n  у fn {} (рядок {})", name, line)); }
                else { s.push_str(&format!("\n  у fn {}", name)); }
            }
            return s;
        }
        if self.call_stack.is_empty() {
            return String::new();
        }
        let mut s = "\nСтек викликів:".to_string();
        for (i, name) in self.call_stack.iter().rev().enumerate() {
            s.push_str(&format!("\n  {} fn {}", i, name));
        }
        s
    }


    /// Рядок траси для `traced`-функції: подія, ім'я, глибина; формат (текст/JSON) — як у решти логів.
    fn trace(&self, func: &CompiledFn, event: &str, extra: &[crate::logging::Field]) {
        if !func.resilience.is_traced { return; }
        use crate::logging::Field;
        let mut f = vec![Field::str("fn", &func.name), Field::str("event", event), Field::num("depth", self.scopes.trace_depth as f64)];
        f.extend(extra.iter().cloned());
        crate::logging::emit(crate::logging::Level::Info, "trace", &f);
    }





    /// Успішний (не `Err`) результат: кладемо в `cache`/`idempotent`/`durable`. Результат
    /// fallback-а сюди не потрапляє — зберігаємо лише справжній успіх функції.
    fn remember_success(&mut self, func: &CompiledFn, keys: &MemoKeys, v: &Value) {
        let res = &func.resilience;
        if let (Some(k), Some(ttl)) = (&keys.cache, res.cache_ttl_secs) {
            self.memo_cache.put(k.clone(), Some(secs_to_duration(ttl)), v);
        }
        if let Some(k) = &keys.idem { self.memo_idem.put(k.clone(), None, v); }
        if let Some(k) = &keys.durable {
            match crate::resilience::durable_store(&func.name, k, v) {
                Ok(crate::resilience::Stored::Yes) => {}
                Ok(crate::resilience::Stored::Unsupported) => eprintln!(
                    "попередження: durable у '{}': результат містить функцію чи замикання — на диск не збережено", func.name),
                Err(e) => eprintln!("попередження: {}", e),
            }
        }
    }


    /// Повертає слоти задач, чиї `spawn`-дескриптори вже знищено: завершену задачу звільняємо
    /// одразу, виконувану позначаємо «відв'язаною» (звільниться при завершенні). Слоти
    /// СКАСОВАНИХ задач (`cancelled`) не чіпаємо: запізніла відповідь мережі могла б потрапити
    /// новій задачі в тому самому слоті.
    fn reclaim_spawn_slots(&mut self) {
        let ids: Vec<usize> = match self.released_handles.lock() {
            Ok(mut v) if !v.is_empty() => std::mem::take(&mut *v),
            _ => return,
        };
        for id in ids {
            if id >= self.tasks.len() { continue; }
            if self.tasks[id].cancelled { continue; }
            if matches!(self.tasks[id].state, TaskState::Done(_)) {
                self.release_slot(id);
            } else {
                self.tasks[id].detached = true;
            }
        }
    }

    /// Завершена задача, якої ніхто вже не очікує (усі дескриптори знищено): звільняємо слот.
    fn free_if_detached(&mut self, id: usize) {
        // Задача, результат якої чекає інше ядро, звільняється ПІСЛЯ передачі результату (`wake_waiters_on`).
        if self.tasks[id].detached && !self.tasks[id].cancelled && (self.remote_cells.is_empty() || !self.remote_cells.contains_key(&id)) {
            self.release_slot(id);
        }
    }

    /// Очищає слот і додає його у вільні (без дублювання).
    fn release_slot(&mut self, id: usize) {
        self.tasks[id] = Task::new(Vec::new(), TaskState::Done(Ok(Value::Nil)));
        if !self.free_slots.contains(&id) { self.free_slots.push(id); }
    }

    /// Кладе задачу у вільний слот (або в кінець) і повертає її id.
    fn alloc_task(&mut self, mut task: Task) -> usize {
        task.epoch = self.fresh_epoch();
        if let Some(id) = self.free_slots.pop() {
            self.tasks[id] = task;
            id
        } else {
            self.tasks.push(task);
            self.tasks.len() - 1
        }
    }

    /// Створює дескриптор, що тримає слот `id`.
    fn new_handle(&self, id: usize) -> SpawnHandle {
        SpawnHandle { task_id: id, owner: self.vm_id, guard: Arc::new(HandleGuard { id, released: Arc::clone(&self.released_handles) }) }
    }

    /// Списує один повтор з УСІХ активних пулів `retryBudget`. `false`, якщо хоч один порожній
    /// (тоді нічого не списується).
    // =====================================================================================
    //  Виклики функцій із модифікаторами стійкості — як кадри задачі (без рекурсії Rust)
    // =====================================================================================
    //
    // Resilient-виклик = «маркер» (`Frame::resil`) у стеку задачі + звичайний кадр тіла функції
    // НАД ним. Маркер веде автомат: Launch → Attempt → (повтор | Degrade → Fallback →
    // Emergency) → готово. Помилка (`?`, таймаут) розмотує стек до найближчого маркера, а не
    // вбиває задачу; значення, що повернув кадр тіла, лягає в стек маркера й обробляється тут.
    // Тому глибина resilient-рекурсії обмежена лише пам'яттю (як і звичайної), а `deadline`/
    // `timeout` перериває САМЕ спробу: планувальник вкидає таймаут у призупинену задачу.

    /// Починає виклик `module.functions[idx]`: або одразу готове значення (кеш/ідемпотентність/
    /// durable), або маркер, який треба покласти в стек задачі.
    fn resil_begin(&mut self, idx: usize, args: Vec<Value>) -> VR<Begun> {
        use crate::logging::Field;
        let module = Arc::clone(&self.module);
        let func = &module.functions[idx];
        let res = &func.resilience;
        if res.is_traced {
            let a = args.iter().map(|a| trace_text(a, 80)).collect::<Vec<_>>().join(", ");
            self.trace(func, "start", &[Field::str("args", &a)]);
        }
        let t0 = Instant::now();

        // --- cache / idempotent / durable: результат уже відомий — функцію не виконуємо ---
        let mut keys = MemoKeys::default();
        if res.cache_ttl_secs.is_some() {
            // Аргументи, що не копіюються (spawn-дескриптор, WeakRef), просто не кешуємо.
            keys.cache = crate::resilience::key_of(&args).map(|k| format!("{}\u{1e}{}", func.name, k));
            if let Some(k) = &keys.cache {
                if let Some(v) = self.memo_cache.get(k) { return Ok(self.resil_immediate(func, "cache-hit", t0, v)); }
            }
        }
        if let Some(kf) = &res.idempotent_key_fn {
            let kv = self.call_fn(kf, args.clone())?;
            let k = crate::resilience::key_of(&[kv.clone()]).ok_or_else(|| rt_err(format!(
                "idempotent у '{}': ключ має бути даними (число, рядок, список…), отримано {}", func.name, kv)))?;
            let k = format!("{}\u{1e}{}", func.name, k);
            if let Some(v) = self.memo_idem.get(&k) { return Ok(self.resil_immediate(func, "idempotent-replay", t0, v)); }
            keys.idem = Some(k);
            keys.idem_val = Some(kv);
        }
        if res.is_durable {
            let k = crate::resilience::key_of(&args).ok_or_else(|| rt_err(format!(
                "durable у '{}': аргументи містять значення, яке не можна зберегти (spawn-дескриптор, WeakRef)", func.name)))?;
            match crate::resilience::durable_load(&func.name, &k) {
                Ok(Some(v)) => return Ok(self.resil_immediate(func, "durable-replay", t0, v)),
                Ok(None) => {}
                Err(e) => return Err(rt_err(e)),
            }
            keys.durable = Some(k);
        }

        // --- Circuit breaker / rate limit / bulkhead: відмова веде одразу до fallback ---
        let mut reject: Option<&'static str> = None;
        if let Some(_cb) = &res.circuit_breaker {
            let state = self.cb_state.entry(func.name.clone()).or_insert_with(|| CircuitState { failures: 0, open_until: None });
            if let Some(until) = state.open_until {
                if Instant::now() < until { reject = Some("circuit open"); }
                else { state.open_until = None; state.failures = 0; }
            }
        }
        if reject.is_none() {
            if let Some(rl) = &res.rate_limit {
                let state = self.rl_state.entry(func.name.clone()).or_insert_with(|| RateLimitState { count: 0, window_start: Instant::now() });
                if state.window_start.elapsed().as_secs_f64() > rl.per_secs {
                    state.count = 0;
                    state.window_start = Instant::now();
                }
                if state.count >= rl.n { reject = Some("rate limited"); } else { state.count += 1; }
            }
        }
        let mut bulkhead = None;
        if reject.is_none() {
            if let Some(max) = res.bulkhead_max {
                let counter = self.bh_state.entry(func.name.clone()).or_insert_with(|| Arc::new(Mutex::new(0))).clone();
                let full = { let mut g = counter.lock().unwrap(); if *g >= max { true } else { *g += 1; false } };
                if full { reject = Some("bulkhead full"); } else { bulkhead = Some(counter); }
            }
        }

        if reject.is_some() { crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::Rejected); }
        let otel = if crate::otel::enabled() {
            let parent = self.scopes.trace;
            let ctx = parent.as_ref().map(crate::otel::child_of).unwrap_or_else(crate::otel::new_trace);
            self.scopes.trace = Some(ctx);
            crate::otel::set_current(Some(ctx));
            Some((ctx, parent, crate::otel::now_ns()))
        } else { None };
        let outer_limit = self.current_task_deadline;
        let m = ResilFrame {
            fn_index: idx,
            args,
            keys,
            phase: match reject { Some(r) => Phase::Degrade(Value::Str(r.into())), None => Phase::Launch },
            attempt: 0,
            max_tries: res.retries.unwrap_or(0).saturating_add(1),
            // Загальний дедлайн рахується ОДИН раз (не на кожну спробу).
            overall: res.deadline_secs.map(|d| t0 + secs_to_duration(d)),
            outer_limit,
            limit: outer_limit,
            entered: false,
            entered_pool: false,
            entered_budget: false,
            entered_idem: false,
            bulkhead,
            otel,
            t0,
            err: None,
        };
        Ok(Begun::Marker(Frame { fn_index: idx, ip: 0, stack: Vec::new(), locals: Vec::new(), resil: Some(Box::new(m)) }))
    }

    fn resil_immediate(&self, func: &CompiledFn, event: &str, t0: Instant, v: Value) -> Begun {
        crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::CacheHit);
        crate::metrics::resil_call(&func.name, true, t0.elapsed().as_secs_f64());
        if func.resilience.is_traced {
            use crate::logging::Field;
            self.trace(func, event, &[]);
            self.trace(func, "ok", &[Field::str("result", &trace_text(&v, 200)), Field::num("ms", t0.elapsed().as_secs_f64() * 1000.0)]);
        }
        Begun::Value(v)
    }

    /// Кладе у стек виклик функції `name` (або повертає готове значення, якщо воно відоме одразу).
    fn push_call(&mut self, module: &Arc<Module>, call_stack: &mut Vec<Frame>, name: &str, args: Vec<Value>) -> VR<Option<Value>> {
        let idx = module.find_fn_index(name).ok_or_else(|| rt_err(format!("Функція '{}' не знайдена", name)))?;
        if call_stack.len() >= MAX_EXPLICIT_CALL_DEPTH {
            return Err(rt_err(format!("перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.", MAX_EXPLICIT_CALL_DEPTH)));
        }
        let target = &module.functions[idx];
        if target.resilience.is_trivial() {
            match module.jit.try_call(module, idx, &args, self.current_task_deadline) {
                Some(crate::jit::JitOutcome::Value(v)) => return Ok(Some(v)),
                Some(crate::jit::JitOutcome::Timeout) => return Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into()))))),
                _ => {}
            }
            let mut locals = vec![Value::Nil; target.local_count.max(args.len())];
            for (i, a) in args.into_iter().enumerate() { locals[i] = a; }
            call_stack.push(Frame { fn_index: idx, ip: 0, stack: Vec::with_capacity(8), locals, resil: None });
            return Ok(None);
        }
        match self.resil_begin(idx, args)? {
            Begun::Value(v) => Ok(Some(v)),
            Begun::Marker(f) => { call_stack.push(f); Ok(None) }
        }
    }

    fn enter_resil_scopes(&mut self, m: &mut ResilFrame, res: &crate::compiler::bytecode::ResilienceMeta) {
        if let Some(n) = res.retry_budget { self.scopes.retry_pools.push(Arc::new(std::sync::atomic::AtomicU32::new(n))); m.entered_pool = true; }
        if res.budget_tokens.is_some() || res.budget_cost.is_some() {
            self.scopes.budgets.push(Arc::new(Mutex::new(crate::resilience::BudgetScope { tokens: res.budget_tokens, cost: res.budget_cost })));
            m.entered_budget = true;
        }
        if let Some(v) = &m.keys.idem_val { self.scopes.idem_keys.push(v.clone()); m.entered_idem = true; }
        if res.is_traced { self.scopes.trace_depth += 1; }
    }

    fn leave_resil_scopes(&mut self, m: &ResilFrame, res: &crate::compiler::bytecode::ResilienceMeta) {
        if m.entered_pool   { self.scopes.retry_pools.pop(); }
        if m.entered_budget { self.scopes.budgets.pop(); }
        if m.entered_idem   { self.scopes.idem_keys.pop(); }
        if m.entered && res.is_traced { self.scopes.trace_depth = self.scopes.trace_depth.saturating_sub(1); }
        if let Some(c) = &m.bulkhead { let mut g = c.lock().unwrap(); *g = g.saturating_sub(1); }
    }

    /// Крок автомата маркера (маркер — найверхніший кадр стека задачі).
    fn resil_advance(&mut self, module: &Arc<Module>, _task_id: usize, call_stack: &mut Vec<Frame>) -> VR<Adv> {
        use crate::logging::Field;
        let marker_idx = call_stack.len() - 1;
        let mut m = call_stack[marker_idx].resil.take().unwrap();
        let func = &module.functions[m.fn_index];
        let res = &func.resilience;

        // Що прийшло: помилка (розмотування/таймаут) або значення завершеного кадру нагорі.
        let mut incoming: Option<VR<Value>> = match m.err.take() {
            Some(e) => Some(Err(e)),
            None => call_stack[marker_idx].stack.pop().map(Ok),
        };
        call_stack[marker_idx].stack.clear();
        // У фазі hedging значення в стеку — лише «сигнал пробудження»; про результат кажуть задачі-діти.
        if matches!(m.phase, Phase::Hedge(_)) && matches!(incoming, Some(Ok(_))) { incoming = None; }

        macro_rules! put_back { () => { call_stack[marker_idx].resil = Some(m); }; }
        // Запускає виклик `name` (fallback/emergency) під маркером у фазі `$phase`.
        macro_rules! launch_call { ($lbl:lifetime, $name:expr, $phase:expr) => {{
            m.phase = $phase;
            let args = m.args.clone();
            put_back!();
            match self.push_call(module, call_stack, &$name, args) {
                Ok(None) => return Ok(Adv::Continue),
                Ok(Some(v)) => { m = call_stack[marker_idx].resil.take().unwrap(); incoming = Some(Ok(v)); continue $lbl; }
                Err(e) => { m = call_stack[marker_idx].resil.take().unwrap(); break $lbl Err(e); }
            }
        }}; }

        let finished: VR<Value> = 'sm: loop {
            match std::mem::replace(&mut m.phase, Phase::Done) {
                Phase::Launch => {
                    if !m.entered { m.entered = true; self.enter_resil_scopes(&mut m, res); }
                    // Межа цієї спроби: загальний дедлайн, `timeout` на спробу й дедлайн зовнішнього
                    // контексту (береться менший).
                    let mut limit = m.outer_limit;
                    let mut tighten = |d: Instant| limit = Some(limit.map_or(d, |l| l.min(d)));
                    if let Some(o) = m.overall { tighten(o); }
                    if let Some(t) = res.timeout_secs { tighten(Instant::now() + secs_to_duration(t)); }
                    m.limit = limit;
                    self.current_task_deadline = limit;
                    if let Some(after) = res.hedging_after_secs {
                        let kid = match self.new_call_task(func, m.args.clone(), limit) { Ok(k) => k, Err(e) => break 'sm Err(e) };
                        m.phase = Phase::Hedge(Box::new(Hedge { hedged: false, kids: vec![kid], hedge_at: Instant::now() + secs_to_duration(after), first_failure: None }));
                        incoming = None;
                        continue 'sm;
                    }
                    if call_stack.len() >= MAX_EXPLICIT_CALL_DEPTH {
                        break 'sm Err(rt_err(format!("перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.", MAX_EXPLICIT_CALL_DEPTH)));
                    }
                    let target = func;
                    let mut locals = vec![Value::Nil; target.local_count.max(m.args.len())];
                    for (i, a) in m.args.iter().enumerate() { locals[i] = a.clone(); }
                    let fn_index = m.fn_index;
                    m.phase = Phase::Attempt;
                    put_back!();
                    call_stack.push(Frame { fn_index, ip: 0, stack: Vec::with_capacity(8), locals, resil: None });
                    return Ok(Adv::Continue);
                }

                Phase::Hedge(mut h) => {
                    // Помилка самого маркера (таймаут цілого виклику): діти більше не потрібні.
                    if let Some(Err(e)) = incoming.take() {
                        for k in h.kids.drain(..) { self.discard_task(k); }
                        incoming = Some(Err(e));
                        m.phase = Phase::Attempt;
                        continue 'sm;
                    }
                    let mut winner: Option<VR<Value>> = None;
                    let mut live = Vec::new();
                    for k in std::mem::take(&mut h.kids) {
                        let done = match &self.tasks[k].state { TaskState::Done(r) => Some(r.clone()), _ => None };
                        match done {
                            Some(r) => {
                                self.reap_task(k);
                                let soft = matches!(&r, Ok(Value::Err(_)) | Err(RuntimeError::PropagateErr(_)));
                                if winner.is_none() {
                                    if !soft { winner = Some(r); } else if h.first_failure.is_none() { h.first_failure = Some(r); }
                                }
                            }
                            None => live.push(k),
                        }
                    }
                    if let Some(w) = winner {
                        for k in live { self.discard_task(k); }
                        incoming = Some(w);
                        m.phase = Phase::Attempt;
                        continue 'sm;
                    }
                    if live.is_empty() {
                        incoming = Some(h.first_failure.take().unwrap_or_else(|| Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))))));
                        m.phase = Phase::Attempt;
                        continue 'sm;
                    }
                    h.kids = live;
                    // Перша спроба забарилась — стартує друга.
                    if !h.hedged && h.kids.len() == 1 && Instant::now() >= h.hedge_at {
                        h.hedged = true;
                        crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::Hedge);
                        let kid = match self.new_call_task(func, m.args.clone(), m.limit) { Ok(k) => k, Err(e) => { m.phase = Phase::Hedge(h); break 'sm Err(e) } };
                        h.kids.push(kid);
                        if res.is_traced { self.trace(func, "hedge", &[Field::num("after_ms", res.hedging_after_secs.unwrap_or(0.0) * 1000.0)]); }
                    }
                    let reason = if h.kids.len() == 1 {
                        SuspendReason::WaitingOnTask { task_id: h.kids[0], deadline: if h.hedged { None } else { Some(h.hedge_at) }, keep: None }
                    } else {
                        SuspendReason::WaitingAny(h.kids.clone())
                    };
                    m.phase = Phase::Hedge(h);
                    put_back!();
                    return Ok(Adv::Suspend(reason));
                }

                Phase::Attempt => {
                    let r = incoming.take().unwrap_or_else(|| Err(rt_err("внутрішня помилка: маркер без результату спроби")));
                    // Невдача = помилка через `?` АБО повернене значення `Err(..)`.
                    let failure: Option<Value> = match &r {
                        Ok(Value::Err(e)) => Some((**e).clone()),
                        Err(RuntimeError::PropagateErr(e)) => Some(e.clone()),
                        _ => None,
                    };
                    let Some(e) = failure else {
                        match r {
                            Ok(v) => {
                                if let Some(state) = self.cb_state.get_mut(&func.name) { state.failures = 0; }
                                self.remember_success(func, &m.keys, &v);
                                break 'sm Ok(v);
                            }
                            Err(other) => break 'sm Err(other), // жорстка помилка виконання — не повторюється
                        }
                    };
                    if let Some(cb_meta) = &res.circuit_breaker {
                        if let Some(state) = self.cb_state.get_mut(&func.name) {
                            state.failures += 1;
                            if state.failures >= cb_meta.fail_threshold {
                                state.open_until = Some(Instant::now() + Duration::from_secs_f64(cb_meta.cooldown_secs));
                            }
                        }
                    }
                    // Вичерпаний бюджет повтором не поправиш; прострочений дедлайн — теж.
                    let budget_spent = matches!(&e, Value::Str(s) if s.starts_with(BUDGET_ERR_PREFIX));
                    let now = Instant::now();
                    let time_left = m.overall.map_or(true, |o| now < o) && m.outer_limit.map_or(true, |o| now < o);
                    if matches!(&e, Value::Str(s) if s == "timeout") || matches!(&e, Value::Err(b) if matches!(&**b, Value::Str(s) if s == "timeout")) { crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::Timeout); }
                    if !budget_spent && m.attempt + 1 < m.max_tries && time_left && self.take_retry_from_pools() {
                        crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::Retry);
                        if res.is_traced { self.trace(func, "retry", &[Field::num("attempt", (m.attempt + 2) as f64), Field::str("after", &trace_text(&e, 120))]); }
                        m.attempt += 1;
                        m.phase = Phase::Launch;
                        continue 'sm;
                    }
                    if res.is_traced && res.fallback_fn.is_some() { self.trace(func, "fallback", &[Field::str("reason", &trace_text(&e, 120))]); }
                    m.phase = Phase::Degrade(e);
                    continue 'sm;
                }

                Phase::Degrade(reason) => {
                    // fallback/emergencyFallback виконуються в контексті ЗОВНІШНЬОГО дедлайну.
                    m.limit = m.outer_limit;
                    self.current_task_deadline = m.limit;
                    let (fb, em) = (res.fallback_fn.clone(), res.emergency_fn.clone());
                    if fb.is_some() || em.is_some() { crate::metrics::resil_event(&func.name, crate::metrics::ResilEvent::Fallback); }
                    if let Some(name) = fb { launch_call!('sm, name, Phase::Fallback(reason)); }
                    if let Some(name) = em { launch_call!('sm, name, Phase::Emergency(None)); }
                    break 'sm Ok(Value::Err(Box::new(reason)));
                }

                Phase::Fallback(_reason) => {
                    let r = incoming.take().unwrap_or_else(|| Err(rt_err("внутрішня помилка: маркер без результату fallback")));
                    match r {
                        Ok(v) if !matches!(v, Value::Err(_)) => break 'sm Ok(v),
                        failed => match res.emergency_fn.clone() {
                            Some(name) => { launch_call!('sm, name, Phase::Emergency(Some(failed))); }
                            None => break 'sm failed,
                        },
                    }
                }

                Phase::Emergency(failed) => {
                    let r = incoming.take().unwrap_or_else(|| Err(rt_err("внутрішня помилка: маркер без результату emergencyFallback")));
                    break 'sm match failed {
                        Some(f) => match r { Ok(v) => Ok(v), Err(_) => f },
                        None => r,
                    };
                }

                Phase::Done => break 'sm Err(rt_err("внутрішня помилка: маркер уже завершено")),
            }
        };

        let finished = match finished {
            Err(RuntimeError::PropagateErr(e)) => Ok(Value::Err(Box::new(e))),
            f => f,
        };
        // Виклик завершено: прибираємо маркер і його «області» (бюджет, пул, ключ, bulkhead).
        call_stack.pop();
        self.leave_resil_scopes(&m, res);
        crate::metrics::resil_call(&func.name, matches!(&finished, Ok(v) if !matches!(v, Value::Err(_))), m.t0.elapsed().as_secs_f64());
        if let Some((ctx, parent, start)) = m.otel {
            self.scopes.trace = parent;
            crate::otel::set_current(parent);
            let error = match &finished {
                Ok(Value::Err(e)) => Some(trace_text(e, 200)),
                Err(e) => Some(trace_text_str(&e.to_string(), 200)),
                _ => None,
            };
            crate::otel::record(crate::otel::Span {
                ctx, parent: parent.map(|p| p.span_id), name: func.name.clone(), kind: crate::otel::Kind::Internal,
                start_ns: start, end_ns: crate::otel::now_ns(),
                attrs: vec![("oberih.fn".into(), func.name.clone()), ("oberih.attempts".into(), (m.attempt + 1).to_string())],
                error,
            });
        }
        if res.is_traced {
            let ms = m.t0.elapsed().as_secs_f64() * 1000.0;
            match &finished {
                Ok(Value::Err(e)) => self.trace(func, "err",  &[Field::str("error", &trace_text(e, 200)), Field::num("ms", ms)]),
                Ok(v)             => self.trace(func, "ok",   &[Field::str("result", &trace_text(v, 200)), Field::num("ms", ms)]),
                Err(e)            => self.trace(func, "fail", &[Field::str("error", &trace_text_str(&e.to_string(), 200)), Field::num("ms", ms)]),
            }
        }
        self.current_task_deadline = m.outer_limit;
        Ok(Adv::Finished(finished))
    }

    /// Розмотує стек до найближчого маркера й передає йому помилку. `Err(e)` — маркерів немає.
    fn unwind_to_marker(call_stack: &mut Vec<Frame>, e: RuntimeError) -> Result<(), RuntimeError> {
        match call_stack.iter().rposition(|f| f.resil.is_some()) {
            Some(i) => { call_stack.truncate(i + 1); call_stack[i].resil.as_mut().unwrap().err = Some(e); Ok(()) }
            None => Err(e),
        }
    }

    /// Звільняє ресурси маркерів, що лишились у стеку задачі, яка завершується аварійно
    /// (лічильники bulkhead мають повернутись, інакше слоти зникнуть назавжди).
    fn release_markers(&mut self, call_stack: &[Frame]) {
        for f in call_stack {
            if let Some(m) = &f.resil {
                if let Some(c) = &m.bulkhead { let mut g = c.lock().unwrap(); *g = g.saturating_sub(1); }
            }
        }
    }

    /// Діти `hedging`: забрати слот завершеної задачі.
    fn reap_task(&mut self, id: usize) {
        if !self.tasks[id].cancelled && matches!(self.tasks[id].state, TaskState::Done(_)) {
            self.release_slot(id);
        }
    }

    /// Діти `hedging`: програвша спроба скасовується і слот звільняється (запізнілі відповіді
    /// мережі відсікає покоління `epoch`, тому повторне використання слота безпечне).
    fn discard_task(&mut self, id: usize) {
        if !matches!(self.tasks[id].state, TaskState::Done(_)) {
            self.cancel_task(id, "hedge-cancelled");
        }
        self.tasks[id].cancelled = false;
        self.release_slot(id);
    }

    /// Вкидає таймаут у призупинену задачу: при наступному запуску її стек розмотається до
    /// найближчого маркера (або задача завершиться з помилкою таймауту).
    fn inject_timeout(&mut self, id: usize) {
        let epoch = self.fresh_epoch();
        let t = &mut self.tasks[id];
        t.pending_err = Some(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))));
        t.epoch = epoch;
        t.deadline = None;
        t.state = TaskState::Ready;
        self.ready.push_back(id);
    }

    #[inline]
    fn take_vec(&mut self, cap: usize) -> Vec<Value> {
        match self.vec_pool.pop() {
            Some(mut v) => { if v.capacity() < cap { v.reserve(cap); } v }
            None => Vec::with_capacity(cap.max(8)),
        }
    }

    #[inline]
    fn recycle_vec(&mut self, mut v: Vec<Value>) {
        if v.capacity() <= 64 && self.vec_pool.len() < 4096 {
            clear_values(&mut v);
            self.vec_pool.push(v);
        }
    }

    fn fresh_epoch(&mut self) -> u32 { self.epoch_counter = self.epoch_counter.wrapping_add(1); self.epoch_counter }

    fn expire_deadlines(&mut self) {
        let now = Instant::now();
        while let Some(std::cmp::Reverse((when, id))) = self.deadlines.peek().cloned() {
            if when > now { break; }
            self.deadlines.pop();
            let Some(t) = self.tasks.get(id) else { continue };
            if t.deadline != Some(when) { continue; }
            // `Serving` (сервер працює) і задачі, що вже біжать, не чіпаємо: перші живуть до stopServer,
            // другі перевірять дедлайн самі (тики у `run_frames`).
            if matches!(t.state, TaskState::Suspended(ref r) if !matches!(r, SuspendReason::Serving)) {
                self.inject_timeout(id);
            }
        }
    }

    fn earliest_deadline(&mut self) -> Option<Instant> {
        while let Some(std::cmp::Reverse((when, id))) = self.deadlines.peek().cloned() {
            let live = self.tasks.get(id).map_or(false, |t| t.deadline == Some(when) && matches!(t.state, TaskState::Suspended(_)));
            if live { return Some(when); }
            self.deadlines.pop();
        }
        None
    }

    fn take_retry_from_pools(&mut self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        if self.scopes.retry_pools.iter().any(|p| p.load(SeqCst) == 0) { return false; }
        for p in &self.scopes.retry_pools { p.fetch_sub(1, SeqCst); }
        true
    }



    /// Перериває задачу за дедлайном: вона стає `Done(Err("timeout"))`, а її слот
    /// більше не використовується повторно.
    #[allow(dead_code)]
    fn cancel_with_timeout(&mut self, id: usize) { self.cancel_task(id, "timeout") }

    fn cancel_task(&mut self, id: usize, why: &str) {
        let err = RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str(why.into()))));
        {
            let cs = std::mem::take(&mut self.tasks[id].call_stack);
            self.release_markers(&cs);
            let epoch = self.fresh_epoch();
            let t = &mut self.tasks[id];
            t.epoch = epoch;
            t.state = TaskState::Done(Err(err));
            t.deadline = None;
            t.cancelled = true;
        }
        self.wake_waiters_on(id);
        self.finish_server_task(id);
    }

    // --- Головний виконавець: stack machine ---

    /// Тонка обгортка навколо `exec_frame_inner`: лічить глибину рекурсії і
    /// повертає контрольовану помилку замість краху процесу, коли ліміт
    /// перевищено. Сама логіка виконання — в `exec_frame_inner`, без змін.
    fn exec_frame(&mut self, func: &CompiledFn, args: Vec<Value>) -> VR<Value> {
        self.call_depth += 1;
        if self.call_depth > MAX_CALL_DEPTH {
            self.call_depth -= 1;
            return Err(rt_err(format!(
                "перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.",
                MAX_CALL_DEPTH
            )));
        }
        let result = self.exec_frame_inner(func, args);
        self.call_depth -= 1;
        result
    }

    /// Створює готову до виконання задачу з одним кадром — виклик `func(args)`.
    fn new_call_task(&mut self, func: &CompiledFn, args: Vec<Value>, deadline: Option<Instant>) -> VR<usize> {
        let fns = &self.module.functions;
        let off = (func as *const CompiledFn as usize).wrapping_sub(fns.as_ptr() as usize) / std::mem::size_of::<CompiledFn>();
        let start_idx = if off < fns.len() && std::ptr::eq(&fns[off], func) { off } else {
            self.module.find_fn_index(&func.name)
                .ok_or_else(|| rt_err(format!("внутрішня помилка: функція '{}' не знайдена в модулі", func.name)))?
        };
        let mut locals = vec![Value::Nil; func.local_count.max(args.len())];
        for (i, a) in args.into_iter().enumerate() { locals[i] = a; }
        let mut task = Task::new(
            vec![Frame { fn_index: start_idx, ip: 0, stack: Vec::with_capacity(8), locals, resil: None }],
            TaskState::Ready,
        );
        task.deadline = deadline;
        task.base_deadline = deadline;
        task.scopes = self.scopes.clone();
        let task_id = self.alloc_task(task);
        self.ready.push_back(task_id);
        Ok(task_id)
    }


    /// Швидкий шлях виклику без задачі планувальника (колбеки `map`/`filter`/…, `call_fn`): функція одразу
    /// виконується нативним кодом рівня 1 у буферах на стеку Rust. Якщо вона завершилась — результат готовий;
    /// якщо нативний код віддав керування інтерпретатору (непідтримувана інструкція, виклик, що потребує
    /// кадрів) — кадри переносяться в звичайну задачу й виконуються з того самого місця, нічого не повторюється.
    /// `Err(args)` — швидкий шлях непридатний (нічого не змінено).
    fn fast_native_call(&mut self, func: &CompiledFn, args: Vec<Value>) -> Result<VR<Value>, Vec<Value>> {
        use std::mem::MaybeUninit;
        let n = args.len();
        let size = func.local_count.max(n);
        if size > FAST_LOCALS || !func.resilience.is_trivial()
            || crate::profiler::ENABLED.load(std::sync::atomic::Ordering::Relaxed)
            || crate::debugger::ACTIVE.load(std::sync::atomic::Ordering::Relaxed) { return Err(args); }
        let module = Arc::clone(&self.module);
        let fns = &module.functions;
        let idx = (func as *const CompiledFn as usize).wrapping_sub(fns.as_ptr() as usize) / std::mem::size_of::<CompiledFn>();
        if idx >= fns.len() || !std::ptr::eq(&fns[idx], func) { return Err(args); }
        let Some(nat) = module.jit1.native_for(&module, idx, 0, size) else { return Err(args) };
        // SAFETY: буфери — `MaybeUninit`; ініціалізуємо `size` локальних, стек наповнює нативний код
        // у межах FAST_STACK, довжину повертає `len_out`; усі значення далі або переносяться, або знищуються.
        unsafe {
            let mut lbuf: [MaybeUninit<Value>; FAST_LOCALS] = MaybeUninit::uninit().assume_init();
            let mut sbuf: [MaybeUninit<Value>; FAST_STACK] = MaybeUninit::uninit().assume_init();
            let lp = lbuf.as_mut_ptr() as *mut Value;
            let sp = sbuf.as_mut_ptr() as *mut Value;
            for (i, a) in args.into_iter().enumerate() { std::ptr::write(lp.add(i), a); }
            for i in n..size { std::ptr::write(lp.add(i), Value::Nil); }
            let mut cc = CallCtx { vm: self as *mut VM, module: Arc::as_ptr(&module), depth: 0, ticks: 0, deadline: self.current_task_deadline, timed_out: false, error: None, pending: Vec::new() };
            let mut len_out = 0usize;
            let nip = nat(sp, 0, FAST_STACK, lp, 0, &mut len_out, &mut cc);
            let drop_all = |len_out: usize| {
                for i in 0..len_out { std::ptr::drop_in_place(sp.add(i)); }
                for i in 0..size { std::ptr::drop_in_place(lp.add(i)); }
            };
            if cc.timed_out {
                drop_all(len_out);
                return Ok(Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into()))))));
            }
            if let Some(e) = cc.error.take() {
                drop_all(len_out);
                if matches!(e, RuntimeError::General(_)) {
                    self.err_trace = vec![(func.name.clone(), func.lines.get(self.err_ip).copied().unwrap_or(0))];
                }
                return Ok(Err(e));
            }
            let code_len = func.code.len();
            if nip == T1_ERROR {
                drop_all(len_out);
                return Ok(Err(rt_err("внутрішня помилка: нативний код завершився помилкою без опису")));
            }
            if nip == T1_RET || (nip & T1_PENDING == 0 && nip >= code_len) {
                let v = if len_out >= 1 { len_out -= 1; std::ptr::read(sp.add(len_out)) } else { Value::Nil };
                drop_all(len_out);
                return Ok(Ok(v));
            }
            // Перенос кадру в звичайні вектори й виконання як задачі.
            let mut stack: Vec<Value> = self.take_vec(FAST_STACK);
            for i in 0..len_out { stack.push(std::ptr::read(sp.add(i))); }
            let mut locals: Vec<Value> = self.take_vec(size);
            for i in 0..size { locals.push(std::ptr::read(lp.add(i))); }
            let ip = nip & !T1_PENDING;
            let mut frames = vec![Frame { fn_index: idx, ip, stack, locals, resil: None }];
            frames.extend(std::mem::take(&mut cc.pending));
            let mut task = Task::new(frames, TaskState::Ready);
            task.deadline = self.current_task_deadline;
            task.base_deadline = self.current_task_deadline;
            task.scopes = self.scopes.clone();
            let task_id = self.alloc_task(task);
            self.ready.push_back(task_id);
            Ok(self.drive_call_task(task_id))
        }
    }

    fn exec_frame_inner(&mut self, func: &CompiledFn, args: Vec<Value>) -> VR<Value> {
        // --- Явний стек кадрів замість рекурсії Rust ---
        //
        // Раніше виклик Oberih-функції з іншої Oberih-функції (у тому числі
        // виклик самої себе — рекурсія) рекурсивно викликав ЦЮ Rust-функцію
        // знову, тож глибина виклику Oberih була обмежена стеком ОС. Тепер
        // кожен ЗВИЧАЙНИЙ (без модифікаторів стійкості) виклик користувацької
        // функції чи методу struct штовхає НОВИЙ Frame у call_stack (звичайний
        // Vec, росте в купі) замість нового Rust-кадру — глибина обмежена лише
        // пам'яттю.
        //
        // Функції З модифікаторами стійкості (`deadline`/`retryBudget`/
        // `circuitBreaker`/`rateLimit`/`bulkhead`/`fallback`) НАДАЛІ йдуть
        // через рекурсивний шлях (`call_fn`): їхня retry-логіка зав'язана на
        // рекурсивні виклики. Але `timeout`/`deadline` тепер КООПЕРАТИВНІ (не окремий
        // потік ОС): такий виклик — звичайна задача планувальника з дедлайном. На
        // практиці такі виклики — межові (API-запити), а не глибока
        // алгоритмічна рекурсія, тож лишаються обмеженими великим стеком
        // потоку (`run_with_big_stack`) і лічильником `MAX_CALL_DEPTH`, як і
        // раніше. Так само на старому шляху лишаються виклики функцій,
        // збережених у Map (`m.fn(...)`), і колбеки функцій вищого порядку
        // (`map`/`filter`/...) — вони НЕ накопичують глибину Rust-стека самі
        // по собі (кожен виклик завершується до початку наступного), тож не
        // є частиною проблеми, яку цей рефакторинг вирішує.
        let args = match self.fast_native_call(func, args) {
            Ok(r) => return r,
            Err(a) => a,
        };
        let deadline = self.current_task_deadline;
        let task_id = self.new_call_task(func, args, deadline)?;
        self.drive_call_task(task_id)
    }

    /// Доганяє задачу з готовими кадрами до завершення й звільняє її слот.
    fn drive_call_task(&mut self, task_id: usize) -> VR<Value> {
        let module = Arc::clone(&self.module);

        // Вкладений планувальник запускає інші задачі й змінює `current_task_deadline`;
        // після повернення в задачу, що нас викликала, відновлюємо її дедлайн.
        let saved_deadline = self.current_task_deadline;
        let result = self.drive_until_done(&module, task_id);
        self.current_task_deadline = saved_deadline;

        // Ця задача не має зовнішніх посилань (на неї ніхто не робить join), тож після
        // нормального завершення слот можна використати знову: інакше кожен виклик
        // колбеку (`map`/`filter`) чи resilient-функції назавжди лишав би запис у
        // `tasks` — довгоживучий сервер повільно ріс би в пам'яті.
        if !self.tasks[task_id].cancelled && matches!(self.tasks[task_id].state, TaskState::Done(_)) {
            self.tasks[task_id] = Task::new(Vec::new(), TaskState::Done(Ok(Value::Nil)));
            self.free_slots.push(task_id);
        }
        result
    }

    /// Звичайний виклик resilient-функції ззовні циклу задач (колбеки, `call_fn`): новий
    /// планувальний «острівець» із кадром-маркером; усередині рекурсії Rust немає.
    fn call_compiled(&mut self, func: &CompiledFn, args: Vec<Value>) -> VR<Value> {
        if func.resilience.is_trivial() {
            // Граница виклику: `?` без resilient-обгортки перетворюється на значення `Err(..)`.
            return match self.exec_frame(func, args) {
                Err(RuntimeError::PropagateErr(e)) => Ok(Value::Err(Box::new(e))),
                r => r,
            };
        }
        let idx = self.module.find_fn_index(&func.name)
            .ok_or_else(|| rt_err(format!("внутрішня помилка: функція '{}' не знайдена в модулі", func.name)))?;
        match self.resil_begin(idx, args)? {
            Begun::Value(v) => Ok(v),
            Begun::Marker(f) => self.exec_marker(f),
        }
    }

    fn exec_marker(&mut self, frame: Frame) -> VR<Value> {
        self.call_depth += 1;
        if self.call_depth > MAX_CALL_DEPTH {
            self.call_depth -= 1;
            return Err(rt_err(format!("перевищено максимальну глибину рекурсії ({}).", MAX_CALL_DEPTH)));
        }
        let module = Arc::clone(&self.module);
        let mut task = Task::new(vec![frame], TaskState::Ready);
        task.scopes = self.scopes.clone();
        task.base_deadline = self.current_task_deadline;
        task.deadline = self.current_task_deadline;
        let id = self.alloc_task(task);
        self.ready.push_back(id);
        let saved = self.current_task_deadline;
        let result = self.drive_until_done(&module, id);
        self.current_task_deadline = saved;
        self.call_depth -= 1;
        self.reap_task(id);
        result
    }

    /// Планувальник: просуває готові задачі (`run_task_until_suspend`), поки
    /// `target` не стане `Done`. Єдине місце, де процес РЕАЛЬНО блокується —
    /// коротке очікування до найближчого пробудження, коли жодна задача не
    /// готова прямо зараз (усі сплять чи чекають одна одну); якщо жодна
    /// задача ніколи не стане готовою — звичайна помилка "дедлок", не вічне
    /// зависання.
    fn drive_until_done(&mut self, module: &Arc<Module>, target: usize) -> VR<Value> {
        match self.drive_any(module, &[target], None) {
            Driven::Done(id) => match &self.tasks[id].state { TaskState::Done(r) => r.clone(), _ => unreachable!() },
            Driven::Deadlock(e) => Err(e),
            Driven::Timeout => unreachable!("без `until` таймаут неможливий"),
        }
    }

    /// Те саме, але чекає на ПЕРШУ завершену з кількох задач і (за потреби) повертається в
    /// момент `until`, навіть якщо жодна ще не завершилась (потрібне для `hedging`).
    fn drive_any(&mut self, module: &Arc<Module>, targets: &[usize], until: Option<Instant>) -> Driven {
        loop {
            for &t in targets {
                if matches!(self.tasks[t].state, TaskState::Done(_)) { return Driven::Done(t); }
            }
            self.expire_deadlines();
            let target_deadline: Option<Instant> = self.earliest_deadline();
            if let Some(u) = until { if Instant::now() >= u { return Driven::Timeout; } }
            // Час на graceful-зупинку сервера вичерпано — обриваємо запити, що лишились.
            if let Some(d) = self.shutdown_deadline {
                if Instant::now() >= d {
                    self.abort_server_tasks();
                }
            }
            // Спершу забираємо вже завершені запити й прострочені таймери —
            // інакше безперервно готові задачі «голодували» б ті, хто чекає.
            self.drain_io();
            self.wake_ready_sleepers();
            match self.pick_ready_task() {
                Some(id) => self.run_task_until_suspend(module, id),
                None => {
                    let mut wake = self.earliest_wake();
                    // Дедлайн — теж момент пробудження: планувальник не проспить його.
                    for extra in [target_deadline, self.shutdown_deadline, until] {
                        if let Some(d) = extra {
                            wake = Some(match wake { Some(w) if w < d => w, _ => d });
                        }
                    }
                    if self.daemon || self.io_in_flight > 0 || self.par_running > 0 || self.server.is_some() || self.remote_waiting > 0 {
                        // Чекаємо на МЕРЕЖУ (чи вхідні HTTP-запити), але не довше найближчого таймера.
                        let timeout = wake
                            .map(|w| w.saturating_duration_since(Instant::now()))
                            .unwrap_or(Duration::from_secs(3600));
                        match self.io_rx.recv_timeout(timeout) {
                            Ok(ev) => self.handle_event(ev),
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                            Err(mpsc::RecvTimeoutError::Disconnected) => return Driven::Deadlock(rt_err("внутрішня помилка: канал мережевих запитів закрито")),
                        }
                    } else if let Some(when) = wake {
                        let now = Instant::now();
                        if when > now { std::thread::sleep(when - now); }
                    } else {
                        return Driven::Deadlock(rt_err(
                            "дедлок: усі задачі (spawn/join) взаємно очікують одна одну, жодна не може просунутись"
                        ));
                    }
                }
            }
        }
    }

    /// Якщо `name` — проста (без resilience-модифікаторів) Oberih-функція,
    /// повертає дані для НОВОГО кадру явного стека (швидкий шлях, без
    /// рекурсії Rust). Інакше — виконує існуючим рекурсивним шляхом
    /// (`call_fn`, з усією логікою retry/circuit-breaker/timeout) і
    /// повертає вже готове значення.
    fn resolve_plain_call(&mut self, module: &Module, name: &str, args: Vec<Value>) -> VR<CallOutcome> {
        if let Some(idx) = module.find_fn_index(name) {
            if module.functions[idx].resilience.is_trivial() {
                let target = &module.functions[idx];
                let mut locals = vec![Value::Nil; target.local_count.max(args.len())];
                for (i, a) in args.into_iter().enumerate() { locals[i] = a; }
                return Ok(CallOutcome::NewFrame(idx, locals));
            }
            return match self.resil_begin(idx, args)? {
                Begun::Value(v) => Ok(CallOutcome::Value(v)),
                Begun::Marker(f) => Ok(CallOutcome::Marker(f)),
            };
        }
        Ok(CallOutcome::Value(self.call_fn(name, args)?))
    }

    /// Запускає мережевий запит у робочому потоці, або ставить у чергу, якщо
    /// усі слоти зайняті. Блокуючий `http_request` ніколи не виконується в
    /// потоці планувальника.
    fn start_io(&mut self, mut job: IoJob) {
        job.epoch = self.tasks[job.task_id].epoch;
        if self.io_in_flight >= MAX_IN_FLIGHT_IO {
            self.io_queue.push_back(job);
            return;
        }
        self.io_in_flight += 1;
        let tx = self.io_tx.clone();
        let (task_id, epoch) = (job.task_id, job.epoch);
        let spawned = std::thread::Builder::new()
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                // catch_unwind: навіть паніка в робочому потоці має
                // ДОСТАВИТИ відповідь, інакше задача чекала б вічно.
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::http_client::http_request_with(&job.method, &job.url, job.body.as_deref(), job.timeout, &job.headers)
                })).unwrap_or_else(|_| Err("внутрішня помилка HTTP-клієнта (паніка в робочому потоці)".to_string()));
                let _ = tx.send(SchedEvent::Io(IoDone { task_id: job.task_id, epoch: job.epoch, result }));
            });
        if let Err(e) = spawned {
            // ОС не дала потік — доставляємо помилку тим самим каналом, а не панікуємо.
            let _ = self.io_tx.send(SchedEvent::Io(IoDone { task_id, epoch, result: Err(format!("не вдалось створити потік для мережевого запиту: {}", e)) }));
        }
    }

    /// Забирає всі вже завершені запити, не блокуючись.
    fn drain_io(&mut self) {
        while let Ok(ev) = self.io_rx.try_recv() {
            self.handle_event(ev);
        }
    }

    fn handle_event(&mut self, ev: SchedEvent) {
        match ev {
            SchedEvent::Io(done)   => self.deliver_io(done),
            SchedEvent::Parallel(task_id, epoch, results) => self.deliver_parallel(task_id, epoch, results),
            SchedEvent::Http(inc)  => self.on_http_request(inc),
            SchedEvent::Shutdown   => self.request_server_stop(),
            SchedEvent::Resume(task_id, epoch, v, rescue) => self.deliver_resume(task_id, epoch, v, rescue),
            SchedEvent::CellDone(task_id, epoch, cell) => self.deliver_cell(task_id, epoch, cell),
            SchedEvent::StartRemote(job) => self.start_remote(*job),
        }
    }

    // --- HTTP-сервер (`serve`) ---

    /// `serve(port, handler[, host[, налаштування]])`: відкриває порт і запускає потік-приймач.
    /// Помилка (порт зайнятий тощо) повертається викликачеві як `Err(текст)`.
    fn start_server(&mut self, host: &str, port: u16, handler: Value, task_id: usize, sopts: crate::http_server::ServerOptions) -> Result<(), String> {
        if self.server.is_some() {
            return Err("serve: сервер уже запущено в цьому процесі".to_string());
        }
        // Mutex навколо Sender — щоб замикання гарантовано було Sync.
        let tx = Mutex::new(self.io_tx.clone());
        let handle = crate::http_server::start_with(host, port, sopts, move |inc| {
            match tx.lock() {
                Ok(t)  => t.send(SchedEvent::Http(inc)).is_ok(),
                Err(_) => false,
            }
        })?;
        crate::logging::emit(
            crate::logging::Level::Info,
            "HTTP-сервер слухає",
            &[crate::logging::Field::str("addr", &handle.addr().to_string())],
        );
        install_shutdown_handler(self.io_tx.clone());
        self.server = Some(ServerState { handle, handler, serving_task: task_id, stopping: false });
        Ok(())
    }

    /// Вхідний HTTP-запит: створює кооперативну задачу з обробником.
    fn on_http_request(&mut self, inc: crate::http_server::Incoming) {
        use crate::http_server::ServerResponse;
        let info = RequestInfo {
            method:  inc.req.method.clone(),
            path:    inc.req.path.clone(),
            remote:  inc.req.remote.clone(),
            started: Instant::now(),
            otel: if crate::otel::enabled() {
                let incoming = inc.req.headers.iter().find(|(k, _)| k == "traceparent").and_then(|(_, v)| crate::otel::parse_traceparent(v));
                Some(match incoming {
                    Some(p) => (crate::otel::child_of(&p), Some(p.span_id), crate::otel::now_ns()),
                    None => (crate::otel::new_trace(), None, crate::otel::now_ns()),
                })
            } else { None },
        };
        crate::metrics::http_started();
        let (handler, stopping) = match &self.server {
            Some(s) => (s.handler.clone(), s.stopping),
            None => {
                self.send_reply(&inc.reply, &info, ServerResponse::plain(503, "Service Unavailable"));
                return;
            }
        };
        if stopping {
            self.send_reply(&inc.reply, &info, ServerResponse::plain(503, "Service Unavailable"));
            return;
        }
        let req_val = crate::http_server::request_to_value(&inc.req);
        let (name, full_args): (String, Vec<Value>) = match &handler {
            Value::Fn(n) if !n.starts_with("__builtin_") => (n.clone(), vec![req_val]),
            Value::Closure(n, captured) => {
                let mut full = captured.clone();
                full.push(req_val);
                (n.clone(), full)
            }
            _ => {
                self.send_reply(&inc.reply, &info, ServerResponse::plain(500, "Internal Server Error"));
                return;
            }
        };
        let module = Arc::clone(&self.module);
        match self.resolve_plain_call(&module, &name, full_args) {
            Ok(CallOutcome::NewFrame(idx, locals)) => {
                let mut task = Task::new(
                    vec![Frame { fn_index: idx, ip: 0, stack: Vec::with_capacity(8), locals, resil: None }],
                    TaskState::Ready,
                );
                task.scopes.trace = info.otel.map(|o| o.0);
                let task_id = self.alloc_task(task);
                self.ready.push_back(task_id);
                self.server_tasks.insert(task_id, ServerTask { reply: inc.reply, info });
            }
            Ok(CallOutcome::Marker(frame)) => {
                let mut task = Task::new(vec![frame], TaskState::Ready);
                task.scopes = TaskScopes::default();
                task.scopes.trace = info.otel.map(|o| o.0);
                let task_id = self.alloc_task(task);
                self.ready.push_back(task_id);
                self.server_tasks.insert(task_id, ServerTask { reply: inc.reply, info });
            }
            // Обробник з модифікаторами стійкості виконується синхронно (як і `spawn` такої функції).
            Ok(CallOutcome::Value(v)) => {
                self.send_reply(&inc.reply, &info, crate::http_server::value_to_response(&v));
            }
            Err(e) => {
                crate::logging::emit(
                    crate::logging::Level::Error,
                    "обробник запиту завершився помилкою",
                    &[crate::logging::Field::str("error", &e.to_string()), crate::logging::Field::str("path", &info.path)],
                );
                self.send_reply(&inc.reply, &info, ServerResponse::plain(500, "Internal Server Error"));
            }
        }
    }

    /// Єдине місце, де відповідь іде клієнтові: рахує метрики, пише access-лог (якщо
    /// увімкнено) і передає відповідь потоку з'єднання.
    fn send_reply(
        &self,
        reply: &mpsc::Sender<crate::http_server::ServerResponse>,
        info: &RequestInfo,
        resp: crate::http_server::ServerResponse,
    ) {
        let secs = info.started.elapsed().as_secs_f64();
        crate::metrics::http_finished(&info.method, resp.status, secs);
        if let Some((ctx, parent, start)) = info.otel {
            crate::otel::record(crate::otel::Span {
                ctx, parent, name: format!("{} {}", info.method, info.path), kind: crate::otel::Kind::Server,
                start_ns: start, end_ns: crate::otel::now_ns(),
                attrs: vec![
                    ("http.method".into(), info.method.clone()), ("http.target".into(), info.path.clone()),
                    ("http.status_code".into(), resp.status.to_string()), ("net.peer.name".into(), info.remote.clone()),
                ],
                error: if resp.status >= 500 { Some(format!("HTTP {}", resp.status)) } else { None },
            });
        }
        if self.access_log {
            crate::logging::emit(
                crate::logging::Level::Info,
                "http_request",
                &[
                    crate::logging::Field::str("method", &info.method),
                    crate::logging::Field::str("path", &info.path),
                    crate::logging::Field::num("status", resp.status as f64),
                    crate::logging::Field::num("duration_ms", (secs * 100_000.0).round() / 100.0),
                    crate::logging::Field::str("remote", &info.remote),
                ],
            );
        }
        let _ = reply.send(resp);
    }

    /// Задача-обробник завершилась: віддає відповідь клієнтові й звільняє слот.
    fn finish_server_task(&mut self, task_id: usize) {
        let Some(task) = self.server_tasks.remove(&task_id) else { return };
        let resp = match &self.tasks[task_id].state {
            TaskState::Done(Ok(v))  => crate::http_server::value_to_response(v),
            TaskState::Done(Err(e)) => {
                crate::logging::emit(
                    crate::logging::Level::Error,
                    "обробник запиту завершився помилкою",
                    &[crate::logging::Field::str("error", &e.to_string()), crate::logging::Field::str("path", &task.info.path)],
                );
                crate::http_server::ServerResponse::plain(500, "Internal Server Error")
            }
            _ => return,
        };
        self.send_reply(&task.reply, &task.info, resp);
        self.tasks[task_id] = Task::new(Vec::new(), TaskState::Done(Ok(Value::Nil)));
        self.free_slots.push(task_id);
        self.maybe_finish_stop();
    }

    /// `stopServer()`: припиняє приймати нові з'єднання; `serve` повернеться,
    /// коли завершаться всі запити, що вже обробляються.
    fn request_server_stop(&mut self) {
        if let Some(s) = self.server.as_mut() {
            if !s.stopping {
                s.stopping = true;
                s.handle.stop();
                self.shutdown_deadline = Some(Instant::now() + self.shutdown_grace);
            }
        }
        self.maybe_finish_stop();
    }

    /// Час на завершення запитів вичерпано: обриваємо ті, що лишились (клієнти отримують 503),
    /// щоб зупинка сервера не залежала від завислого обробника.
    fn abort_server_tasks(&mut self) {
        self.shutdown_deadline = None;
        let ids: Vec<usize> = self.server_tasks.keys().copied().collect();
        if !ids.is_empty() {
            crate::logging::emit(
                crate::logging::Level::Warn,
                "час на завершення вичерпано — обриваю запити",
                &[crate::logging::Field::num("aborted_requests", ids.len() as f64)],
            );
        }
        for id in ids {
            if let Some(task) = self.server_tasks.remove(&id) {
                self.send_reply(&task.reply, &task.info, crate::http_server::ServerResponse::plain(503, "Service Unavailable"));
            }
            let t = &mut self.tasks[id];
            t.call_stack.clear();
            t.state = TaskState::Done(Ok(Value::Nil));
            t.deadline = None;
            t.cancelled = true; // слот не використовується повторно (запізніла відповідь мережі)
        }
        self.maybe_finish_stop();
    }

    fn maybe_finish_stop(&mut self) {
        let done = matches!(&self.server, Some(s) if s.stopping) && self.server_tasks.is_empty();
        if !done { return; }
        self.shutdown_deadline = None;
        if let Some(s) = self.server.take() {
            // Дати потокам з'єднань дописати відповіді, перш ніж `serve` повернеться.
            s.handle.wait_idle(Duration::from_secs(5));
            let t = &mut self.tasks[s.serving_task];
            if matches!(t.state, TaskState::Suspended(SuspendReason::Serving)) {
                t.call_stack.last_mut().unwrap().stack.push(Value::Ok(Box::new(Value::Nil)));
                t.state = TaskState::Ready;
                self.ready.push_back(s.serving_task);
            }
        }
    }

    /// Доставляє результат запиту задачі, що на нього чекала, і запускає
    /// наступний запит із черги (звільнився слот).
    fn deliver_io(&mut self, done: IoDone) {
        self.io_in_flight = self.io_in_flight.saturating_sub(1);
        if let Some(job) = self.io_queue.pop_front() {
            self.start_io(job);
        }
        let waiting = matches!(
            self.tasks.get(done.task_id).map(|t| (&t.state, t.epoch)),
            Some((TaskState::Suspended(SuspendReason::WaitingIo), e)) if e == done.epoch
        );
        if !waiting { return; }
        let value = match done.result {
            Ok(resp) => Value::Ok(Box::new(crate::http_client::response_to_value(resp))),
            Err(e)   => Value::Err(Box::new(Value::Str(e))),
        };
        let t = &mut self.tasks[done.task_id];
        t.call_stack.last_mut().unwrap().stack.push(value);
        t.state = TaskState::Ready;
        self.ready.push_back(done.task_id);
    }

    /// Скільки викликів `parallelMap` можуть виконуватись одночасно; решта чекає в черзі
    /// (як мережеві запити за `MAX_IN_FLIGHT_IO`): сервер, що на кожен запит кличе
    /// `parallelMap`, не створює необмежену кількість потоків.
    fn par_job_cap() -> usize {
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(2)
    }

    fn start_parallel(&mut self, task_id: usize, job: crate::parallel::ParJob) {
        let epoch = self.tasks[task_id].epoch;
        if self.par_running >= Self::par_job_cap() {
            self.par_queue.push_back((task_id, epoch, job));
        } else {
            self.launch_parallel(task_id, epoch, job);
        }
    }

    /// Запускає диспетчерський потік завдання. Збій створення потоку не панікує, а доставляється
    /// тим самим каналом: `Err` для кожного елемента.
    fn launch_parallel(&mut self, task_id: usize, epoch: u32, job: crate::parallel::ParJob) {
        self.par_running += 1;
        let tx = self.io_tx.clone();
        let n = job.item_count();
        let tx2 = tx.clone();
        mark_multithreaded();
        let spawned = std::thread::Builder::new().name("oberih-parallel".into()).spawn(move || {
            let results = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| crate::parallel::run(job)))
                .unwrap_or_else(|_| (0..n).map(|_| Err("внутрішня помилка parallelMap (паніка)".to_string())).collect());
            let _ = tx.send(SchedEvent::Parallel(task_id, epoch, results));
        });
        if let Err(e) = spawned {
            let msg = format!("parallelMap: не вдалось створити потік: {}", e);
            let _ = tx2.send(SchedEvent::Parallel(task_id, epoch, (0..n).map(|_| Err(msg.clone())).collect()));
        }
    }

    /// Результат `parallelMap`: будимо задачу списком `Ok(значення)`/`Err(повідомлення)`.
    fn deliver_parallel(&mut self, task_id: usize, epoch: u32, results: Vec<Result<crate::parallel::Transfer, String>>) {
        self.par_running = self.par_running.saturating_sub(1);
        if let Some((tid, ep, job)) = self.par_queue.pop_front() {
            self.launch_parallel(tid, ep, job);
        }
        let waiting = matches!(
            self.tasks.get(task_id).map(|t| (&t.state, t.epoch)),
            Some((TaskState::Suspended(SuspendReason::WaitingIo), e)) if e == epoch
        );
        if !waiting { return; }
        let value = crate::parallel::results_to_value(results);
        let t = &mut self.tasks[task_id];
        t.call_stack.last_mut().unwrap().stack.push(value);
        t.state = TaskState::Ready;
        self.ready.push_back(task_id);
    }

    /// Інший потік завершив операцію, на яку чекала задача (канал/м'ютекс).
    fn deliver_resume(&mut self, task_id: usize, epoch: u32, v: Value, rescue: Option<Arc<crate::runtime::Channel>>) {
        let waiting = matches!(
            self.tasks.get(task_id).map(|t| (&t.state, t.epoch)),
            Some((TaskState::Suspended(SuspendReason::WaitingIo), e)) if e == epoch
        );
        if !waiting {
            // Застаріла подія (очікування перервано таймаутом): отримане значення не губимо.
            if let (Some(ch), Value::Ok(inner)) = (rescue, v) { ch.requeue(*inner); }
            return;
        }
        self.remote_waiting = self.remote_waiting.saturating_sub(1);
        let t = &mut self.tasks[task_id];
        match t.call_stack.last_mut() {
            Some(f) => f.stack.push(v),
            None => return,
        }
        t.state = TaskState::Ready;
        self.ready.push_back(task_id);
    }

    /// Задача-посередник `spawnParallel`: результат із іншого ядра готовий.
    fn deliver_cell(&mut self, task_id: usize, epoch: u32, cell: Arc<crate::runtime::TaskCell>) {
        let waiting = matches!(
            self.tasks.get(task_id).map(|t| (&t.state, t.epoch, t.par_handle)),
            Some((TaskState::Suspended(SuspendReason::WaitingIo), e, true)) if e == epoch
        );
        if !waiting { return; }
        let r = match cell.result() {
            Some(Ok(v)) => Ok(v),
            Some(Err(e)) => Err(rt_err(e)),
            None => return,
        };
        self.remote_waiting = self.remote_waiting.saturating_sub(1);
        self.tasks[task_id].state = TaskState::Done(r);
        self.wake_waiters_on(task_id);
        self.free_if_detached(task_id);
    }

    /// Нове завдання з іншого ядра: стає звичайною кооперативною задачею цього виконавця.
    fn start_remote(&mut self, job: crate::runtime::RemoteJob) {
        let crate::runtime::RemoteJob { module, func, args, cell } = job;
        let finish = |vm: &mut VM, r: Result<Value, String>| {
            cell.complete(r);
            if let Some(l) = &vm.load { l.fetch_sub(1, std::sync::atomic::Ordering::Relaxed); }
        };
        if !Arc::ptr_eq(&self.module, &module) {
            return finish(self, Err("внутрішня помилка: завдання для іншого модуля".to_string()));
        }
        let (name, full) = match func {
            Value::Fn(n) if !n.starts_with("__builtin_") => (n, args),
            Value::Closure(n, mut captured) => { captured.extend(args); (n, captured) }
            _ => return finish(self, Err("spawnParallel: потрібна користувацька функція".to_string())),
        };
        let Some(idx) = module.find_fn_index(&name) else {
            return finish(self, Err(format!("spawnParallel: функцію '{}' не знайдено", name)));
        };
        let target = &module.functions[idx];
        let task = if target.resilience.is_trivial() {
            let mut locals = vec![Value::Nil; target.local_count.max(full.len())];
            for (i, a) in full.into_iter().enumerate() { locals[i] = a; }
            Task::new(vec![Frame { fn_index: idx, ip: 0, stack: Vec::with_capacity(8), locals, resil: None }], TaskState::Ready)
        } else {
            match self.resil_begin(idx, full) {
                Ok(Begun::Marker(f)) => Task::new(vec![f], TaskState::Ready),
                Ok(Begun::Value(v)) => return finish(self, Ok(v)),
                Err(e) => return finish(self, Err(e.to_string())),
            }
        };
        let id = self.alloc_task(task);
        self.tasks[id].detached = true;
        self.remote_cells.insert(id, cell);
        self.ready.push_back(id);
    }

    /// Канал, яким цьому виконавцеві надсилають події з інших потоків.
    pub(crate) fn event_sender(&self) -> mpsc::Sender<SchedEvent> { self.io_tx.clone() }

    /// Ядро-демон: безкінечно виконує задачі, що надходять від інших ядер.
    pub(crate) fn run_daemon(&mut self, load: Arc<std::sync::atomic::AtomicUsize>) {
        self.load = Some(load);
        self.daemon = true;
        let module = Arc::clone(&self.module);
        let _ = self.drive_any(&module, &[], None);
    }

    fn pick_ready_task(&mut self) -> Option<usize> {
        while let Some(id) = self.ready.pop_front() {
            // Запис міг застаріти (задача вже не Ready) — пропускаємо.
            if matches!(self.tasks[id].state, TaskState::Ready) {
                return Some(id);
            }
        }
        None
    }

    fn earliest_wake(&mut self) -> Option<Instant> {
        while let Some(std::cmp::Reverse((when, id))) = self.timers.peek().cloned() {
            if self.timer_is_live(when, id) { return Some(when); }
            self.timers.pop(); // застарілий — задачу вже розбуджено іншим шляхом
        }
        None
    }

    /// Чи досі задача `id` призупинена саме до цього моменту `when`.
    fn timer_is_live(&self, when: Instant, id: usize) -> bool {
        match &self.tasks[id].state {
            TaskState::Suspended(SuspendReason::SleepUntil(w)) => *w == when,
            TaskState::Suspended(SuspendReason::WaitingOnTask { deadline: Some(d), .. }) => *d == when,
            _ => false,
        }
    }

    /// Будить задачі, чий час сну настав, і задачі, чий `join`-таймаут сплив
    /// (доставляючи їм помилку таймауту).
    fn wake_ready_sleepers(&mut self) {
        let now = Instant::now();
        while let Some(std::cmp::Reverse((when, id))) = self.timers.peek().cloned() {
            if when > now { break; }
            self.timers.pop();
            if !self.timer_is_live(when, id) { continue; }
            let was_sleep = matches!(self.tasks[id].state, TaskState::Suspended(SuspendReason::SleepUntil(_)));
            let value = if was_sleep { Value::Nil } else { Value::Err(Box::new(Value::Str("timeout".into()))) };
            self.tasks[id].call_stack.last_mut().unwrap().stack.push(value);
            self.tasks[id].state = TaskState::Ready;
            self.ready.push_back(id);
        }
    }

    /// Доставляє результат завершеної задачі `finished` усім, хто чекав на неї
    /// через `join`, і переводить їх у `Ready`. Викликається одразу після
    /// того, як задача стає `Done`.
    fn wake_waiters_on(&mut self, finished: usize) {
        // Гарячий шлях (колбеки map/filter…): ніхто не чекає й задача не віддалена — нічого робити.
        if self.remote_cells.is_empty() && self.waiters.is_empty() { return; }
        let result = match &self.tasks[finished].state {
            TaskState::Done(r) => r.clone(),
            _ => return,
        };
        // Задачу запущено з іншого ядра (`spawnParallel`): віддаємо результат власнику.
        if let Some(cell) = self.remote_cells.remove(&finished) {
            cell.complete(result.clone().map_err(|e| e.to_string()));
            if let Some(l) = &self.load { l.fetch_sub(1, std::sync::atomic::Ordering::Relaxed); }
            if self.tasks[finished].detached && !self.tasks[finished].cancelled {
                self.waiters.remove(&finished);
                self.release_slot(finished);
                return;
            }
        }
        let Some(waiter_ids) = self.waiters.remove(&finished) else { return };
        for w in waiter_ids {
            let still_waiting = match &self.tasks[w].state {
                TaskState::Suspended(SuspendReason::WaitingOnTask { task_id, .. }) => *task_id == finished,
                TaskState::Suspended(SuspendReason::WaitingAny(ids)) => ids.contains(&finished),
                _ => false,
            };
            if !still_waiting { continue; } // вже розбуджено таймаутом
            let value = match &result {
                Ok(v) => v.clone(),
                Err(e) => Value::Err(Box::new(Value::Str(e.to_string()))),
            };
            self.tasks[w].call_stack.last_mut().unwrap().stack.push(value);
            self.tasks[w].state = TaskState::Ready;
            self.ready.push_back(w);
        }
    }

    /// Виконує задачу `task_id`, поки вона не призупиниться (`Suspend`) чи не
    /// завершиться (`Return`/помилка). Це те, що РАНІШЕ було одним суцільним
    /// тілом `exec_frame_inner` — тепер методом, що можна викликати багато
    /// разів на ОДНІЙ задачі (бере call_stack, виконує, або зберігає назад
    /// для наступного виклику, або остаточно позначає Done).
    fn run_task_until_suspend(&mut self, module: &Arc<Module>, task_id: usize) {
        let mut call_stack = std::mem::take(&mut self.tasks[task_id].call_stack);
        self.tasks[task_id].state = TaskState::Running;
        // Кооперативний дедлайн: час перевіряється не на кожній інструкції (це дорого),
        // а раз на 1024 зворотних переходів/викликів кадрів — цього досить, щоб
        // перервати будь-який нескінченний цикл чи затяжну рекурсію.
        let saved_scopes = std::mem::replace(&mut self.scopes, std::mem::take(&mut self.tasks[task_id].scopes));
        if crate::otel::enabled() { crate::otel::set_current(self.scopes.trace); }
        let base_deadline = self.tasks[task_id].base_deadline;
        self.current_task_deadline = eff_deadline(&call_stack, base_deadline);
        let mut ticks: u32 = 0;
        // Помилка, яку планувальник вкинув у призупинену задачу (таймаут).
        let mut pending = self.tasks[task_id].pending_err.take();

        let outcome: VR<FrameOutcome> = loop {
        if let Some(e) = pending.take() {
            if let Err(e) = Self::unwind_to_marker(&mut call_stack, e) { break Err(e); }
        }
        let r: VR<FrameOutcome> = (|| -> VR<FrameOutcome> { 'frames: loop {
            if call_stack.last().unwrap().resil.is_some() {
                match self.resil_advance(module, task_id, &mut call_stack)? {
                    Adv::Continue => continue 'frames,
                    Adv::Suspend(r) => break 'frames Ok(FrameOutcome::Suspend(r)),
                    Adv::Finished(Err(e)) => break 'frames Err(e),
                    Adv::Finished(Ok(v)) => {
                        if call_stack.is_empty() { break 'frames Ok(FrameOutcome::Return(v)); }
                        call_stack.last_mut().unwrap().stack.push(v);
                        continue 'frames;
                    }
                }
            }
            let fn_index = call_stack.last().unwrap().fn_index;
            if crate::profiler::ENABLED.load(std::sync::atomic::Ordering::Relaxed) {
                crate::profiler::enter(fn_index, call_stack.last().unwrap().ip == 0);
            }
            let code = &module.functions[fn_index].code;
            let mut ip     = std::mem::take(&mut call_stack.last_mut().unwrap().ip);
            let mut stack  = std::mem::take(&mut call_stack.last_mut().unwrap().stack);
            let mut locals = std::mem::take(&mut call_stack.last_mut().unwrap().locals);

            macro_rules! pop {
                () => {
                    stack.pop().ok_or_else(|| rt_err("Stack underflow"))?
                };
            }

            macro_rules! push {
                ($v:expr) => {
                    stack.push($v)
                };
            }

            // Знімає зі стека `n` аргументів у порядку виклику (перший — найглибший)
            // одним split_off замість n pop + reverse. Якщо стек коротший за `n`
            // (не має траплятись у скомпільованому коді) — стара поведінка: Nil.
            macro_rules! take_args {
                ($n:expr) => {{
                    let n: usize = $n;
                    if stack.len() >= n {
                        let at = stack.len() - n;
                        stack.split_off(at)
                    } else {
                        let mut v: Vec<Value> = (0..n).map(|_| stack.pop().unwrap_or(Value::Nil)).collect();
                        v.reverse();
                        v
                    }
                }};
            }

            // Рівень 1 JIT: нативний код виконує інструкції кадру, а нестандартну віддає інтерпретатору.
            let native = module.jit1.native_for(&module, fn_index, ip, locals.len());
            let mut skip_native = false;
            let mut cc = CallCtx { vm: self as *mut VM, module: Arc::as_ptr(&module), depth: 0, ticks: 0, deadline: self.current_task_deadline, timed_out: false, error: None, pending: Vec::new() };
            let outcome: FrameOutcome = 'inner: loop {
                if let Some(nat) = native {
                    if skip_native { skip_native = false; } else {
                        if stack.capacity() - stack.len() < 8 { stack.reserve(16); }
                        let mut len_out = stack.len();
                        // SAFETY: нативний код пише лише в межах ємності стека й `locals`
                        // (довжину `locals` перевірено в `native_for`), `len_out` — нова довжина стека;
                        // `cc` живе довше за виклик.
                        let nip = unsafe { nat(stack.as_mut_ptr(), stack.len(), stack.capacity(), locals.as_mut_ptr(), ip, &mut len_out, &mut cc) };
                        unsafe { stack.set_len(len_out) };
                        if cc.timed_out {
                            return Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))));
                        }
                        if let Some(e) = cc.error.take() { return Err(e); }
                        if nip == T1_RET {
                            break 'inner FrameOutcome::Return(stack.pop().ok_or_else(|| rt_err("Stack underflow"))?);
                        }
                        if nip & T1_PENDING != 0 {
                            ip = nip & !T1_PENDING;
                            break 'inner FrameOutcome::CallPending(std::mem::take(&mut cc.pending));
                        }
                        ip = nip;
                        skip_native = true;
                    }
                }
                if ip >= code.len() {
                    // Дійшли до кінця без явного Return — як і раніше, повертаємо nil.
                    break 'inner FrameOutcome::Return(stack.pop().unwrap_or(Value::Nil));
                }
                if crate::debugger::ACTIVE.load(std::sync::atomic::Ordering::Relaxed) {
                    crate::debugger::on_instr(&module.functions[fn_index], ip, call_stack.len(), &locals, &stack, &|| {
                        call_stack.iter().rev().skip(1).map(|fr| {
                            let cf = &module.functions[fr.fn_index];
                            let l = cf.lines.get(fr.ip.saturating_sub(1)).copied().unwrap_or(0);
                            format!("{} (рядок {})", cf.name, l)
                        }).collect()
                    });
                }
                let instr = &code[ip];
                self.err_ip = ip;
                ip += 1;

                match instr {
                Instr::PushNum(n)  => push!(Value::Num(*n)),
                Instr::PushStr(s)  => push!(Value::Str(s.clone())),
                Instr::PushEnum(ty, variant) => push!(Value::EnumVal(ty.clone(), variant.clone())),
                Instr::PushBool(b) => push!(Value::Bool(*b)),
                Instr::PushNil     => push!(Value::Nil),

                // ---- суперінструкції (див. `fuse_superinstructions`): швидкий шлях лише для чисел;
                // інакше поводяться як звичайний `LoadLocal` — решта оригінальних інструкцій
                // лежить одразу за ними.
                Instr::LocalField { a, field } => {
                    if let Some(Value::Struct(st)) = locals.get(*a) {
                        if let Some(v) = st.get(field) {
                            push!(v);
                            ip += 1;
                            continue;
                        }
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }
                Instr::NumBin { a, c, op } => {
                    if let Some(Value::Num(x)) = locals.get(*a) {
                        let v = op.apply(*x, *c);
                        push!(v);
                        ip += 2;
                        continue;
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }
                Instr::NumCmpJmp { a, c, op, target } => {
                    if let Some(Value::Num(x)) = locals.get(*a) {
                        ip = if op.test(*x, *c) { ip + 3 } else { *target };
                        continue;
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }
                Instr::NumOpStore { a, c, op, dst } => {
                    if let (Some(Value::Num(x)), true) = (locals.get(*a), *dst < locals.len()) {
                        let r = match op { NumOp::Add => *x + *c, NumOp::Sub => *x - *c, _ => *x * *c };
                        discard(std::mem::replace(&mut locals[*dst], Value::Num(r)));
                        ip += 3;
                        continue;
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }
                Instr::LocalsBin { a, b, op } => {
                    if let (Some(Value::Num(x)), Some(Value::Num(y))) = (locals.get(*a), locals.get(*b)) {
                        let v = op.apply(*x, *y);
                        push!(v);
                        ip += 2;
                        continue;
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }
                Instr::LocalsCmpJmp { a, b, op, target } => {
                    if let (Some(Value::Num(x)), Some(Value::Num(y))) = (locals.get(*a), locals.get(*b)) {
                        ip = if op.test(*x, *y) { ip + 3 } else { *target };
                        continue;
                    }
                    let v = locals.get(*a).cloned().ok_or_else(|| rt_err(format!("Невірний слот {}", a)))?;
                    push!(v);
                }

                Instr::LoadLocal(slot) => {
                    // Швидкий шлях для чисел (найчастіший випадок у циклах).
                    if let Some(Value::Num(n)) = locals.get(*slot) {
                        let n = *n;
                        push!(Value::Num(n));
                        continue;
                    }
                    let v = locals.get(*slot)
                        .cloned()
                        .ok_or_else(|| rt_err(format!("Невірний слот {}", slot)))?;
                    push!(v);
                }
                Instr::AppendLocal { slot, skip } => {
                    if let (Some(Value::Str(r)), Some(Value::Str(l))) = (stack.last(), locals.get_mut(*slot)) {
                        // Дописування на місці: String росте амортизовано, без копії всього рядка.
                        l.push_str(r);
                        drop(stack.pop());
                        ip += *skip;
                    }
                }

                Instr::StoreLocal(slot) => {
                    let v = pop!();
                    if *slot >= locals.len() {
                        locals.resize(*slot + 1, Value::Nil);
                    }
                    discard(std::mem::replace(&mut locals[*slot], v));
                }

                Instr::LoadGlobal(name) => {
                    if self.module.find_fn(name).is_some() {
                        push!(Value::Fn(name.clone()));
                    } else if crate::stdlib::is_builtin(name) {
                        push!(Value::Fn(format!("__builtin_{}", name)));
                    } else {
                        return Err(rt_err(format!("Невідоме ім'я: '{}'", name)));
                    }
                }

                Instr::LoadField(field) => {
                    let obj = pop!();
                    match obj {
                        Value::Struct(s) => {
                            let v = s.get(field)
                                .ok_or_else(|| rt_err(format!("Поле '{}' не існує", field)))?;
                            push!(v);
                        }
                        // `m.key` — це m["key"]; зручно для JSON (`resp.info.summary`).
                        Value::Map(m) => {
                            push!(m.get(&MapKey::Str(field.clone())).unwrap_or(Value::Nil));
                        }
                        _ => return Err(rt_err(format!("LoadField на не-struct: {}", obj))),
                    }
                }

                Instr::IsType { a, ty } => {
                    let is = matches!(locals.get(*a), Some(Value::Struct(s)) if s.type_name.as_str() == ty.as_str());
                    push!(Value::Bool(is));
                }

                Instr::StoreLocalField { a, field } => {
                    let value = pop!();
                    match locals.get(*a) {
                        Some(Value::Struct(s)) => {
                            if !s.set(field, value) {
                                return Err(rt_err(format!("Поле '{}' не існує в {}", field, s.type_name)));
                            }
                        }
                        Some(Value::Map(m)) => m.insert(MapKey::Str(field.clone()), value),
                        Some(_) => return Err(rt_err("StoreField на не-struct")),
                        None => return Err(rt_err(format!("Невірний слот {}", a))),
                    }
                }

                Instr::StoreField(field) => {
                    let value = pop!();
                    let obj   = pop!();
                    match obj {
                        Value::Struct(s) => {
                            if !s.set(field, value) {
                                return Err(rt_err(format!("Поле '{}' не існує в {}", field, s.type_name)));
                            }
                        }
                        Value::Map(m) => m.insert(MapKey::Str(field.clone()), value),
                        _ => return Err(rt_err("StoreField на не-struct")),
                    }
                }

                Instr::Add => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_mut_slice() {
                        // Результат пишемо прямо в слот лівого операнда (змінюється лише f64,
                        // тег не чіпаємо), а правий — число, тож звільняти нічого не треба.
                        *a = *a + *b;
                        std::mem::forget(stack.pop());
                        continue;
                    }
                    let r = pop!(); let l = pop!();
                    match (l, r) {
                        (Value::Num(a),  Value::Num(b))  => push!(Value::Num(a + b)),
                        (Value::Str(a),  Value::Str(b))  => push!(Value::Str(a + &b)),
                        (Value::Str(a),  Value::Num(b))  => push!(Value::Str(format!("{}{}", a, b as i64))),
                        (Value::Num(a),  Value::Str(b))  => push!(Value::Str(format!("{}{}", a as i64, b))),
                        (Value::Int(a),  Value::Int(b))  => push!(Value::Int(a.checked_add(b).ok_or_else(|| rt_err("Переповнення Int"))?)),
                        (Value::Bytes(a), Value::Bytes(b)) => {
                            let mut v = Vec::with_capacity(a.len() + b.len());
                            v.extend_from_slice(&a); v.extend_from_slice(&b);
                            push!(Value::Bytes(Arc::new(v)))
                        }
                        (Value::Str(a),  Value::Int(b))  => push!(Value::Str(format!("{}{}", a, b))),
                        (Value::Int(a),  Value::Str(b))  => push!(Value::Str(format!("{}{}", a, b))),
                        (l, r) => return Err(rt_err(format!("Не можна додати {} і {}", l, r))),
                    }
                }
                Instr::Sub => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_mut_slice() {
                        // Результат пишемо прямо в слот лівого операнда (змінюється лише f64,
                        // тег не чіпаємо), а правий — число, тож звільняти нічого не треба.
                        *a = *a - *b;
                        std::mem::forget(stack.pop());
                        continue;
                    }
                    let r = pop!(); let l = pop!();
                    match (l, r) {
                        (Value::Num(a), Value::Num(b)) => push!(Value::Num(a - b)),
                        (Value::Int(a), Value::Int(b)) => push!(Value::Int(a.checked_sub(b).ok_or_else(|| rt_err("Переповнення Int"))?)),
                        _ => return Err(rt_err("Sub тільки для чисел (або двох Int)")),
                    }
                }
                Instr::Mul => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_mut_slice() {
                        // Результат пишемо прямо в слот лівого операнда (змінюється лише f64,
                        // тег не чіпаємо), а правий — число, тож звільняти нічого не треба.
                        *a = *a * *b;
                        std::mem::forget(stack.pop());
                        continue;
                    }
                    let r = pop!(); let l = pop!();
                    match (l, r) {
                        (Value::Num(a), Value::Num(b)) => push!(Value::Num(a * b)),
                        (Value::Int(a), Value::Int(b)) => push!(Value::Int(a.checked_mul(b).ok_or_else(|| rt_err("Переповнення Int"))?)),
                        _ => return Err(rt_err("Mul тільки для чисел (або двох Int)")),
                    }
                }
                Instr::Div => {
                    let r = pop!(); let l = pop!();
                    match (l, r) {
                        (Value::Num(a), Value::Num(b)) => {
                            if b == 0.0 { return Err(rt_err("Ділення на нуль")); }
                            push!(Value::Num(a / b))
                        }
                        (Value::Int(a), Value::Int(b)) => {
                            if b == 0 { return Err(rt_err("Ділення на нуль")); }
                            push!(Value::Int(a.checked_div(b).ok_or_else(|| rt_err("Переповнення Int"))?))
                        }
                        _ => return Err(rt_err("Div тільки для чисел (або двох Int)")),
                    }
                }
                Instr::Mod => {
                    let r = pop!(); let l = pop!();
                    match (l, r) {
                        (Value::Num(a), Value::Num(b)) => {
                            if b == 0.0 { return Err(rt_err("Ділення на нуль")); }
                            push!(Value::Num(a % b))
                        }
                        (Value::Int(a), Value::Int(b)) => {
                            if b == 0 { return Err(rt_err("Ділення на нуль")); }
                            push!(Value::Int(a.checked_rem(b).ok_or_else(|| rt_err("Переповнення Int"))?))
                        }
                        _ => return Err(rt_err("% тільки для чисел (або двох Int)")),
                    }
                }
                Instr::Neg => {
                    let v = pop!();
                    match v {
                        Value::Num(n) => push!(Value::Num(-n)),
                        Value::Int(n) => push!(Value::Int(n.checked_neg().ok_or_else(|| rt_err("Переповнення Int"))?)),
                        _ => return Err(rt_err("Neg тільки для чисел")),
                    }
                }

                Instr::BitAnd => { let r = pop!(); let l = pop!(); if let (Value::Int(a), Value::Int(b)) = (&l, &r) { push!(Value::Int(a & b)); continue; } push!(Value::Num((as_bit_int(&l)? & as_bit_int(&r)?) as f64)); }
                Instr::BitOr  => { let r = pop!(); let l = pop!(); if let (Value::Int(a), Value::Int(b)) = (&l, &r) { push!(Value::Int(a | b)); continue; } push!(Value::Num((as_bit_int(&l)? | as_bit_int(&r)?) as f64)); }
                Instr::BitXor => { let r = pop!(); let l = pop!(); if let (Value::Int(a), Value::Int(b)) = (&l, &r) { push!(Value::Int(a ^ b)); continue; } push!(Value::Num((as_bit_int(&l)? ^ as_bit_int(&r)?) as f64)); }
                Instr::BitNot => { let v = pop!(); if let Value::Int(a) = &v { push!(Value::Int(!a)); continue; } push!(Value::Num(!as_bit_int(&v)? as f64)); }
                Instr::Shl => {
                    let r = pop!(); let l = pop!();
                    if let Value::Int(a) = &l {
                        let n = as_shift_amount(&r)?;
                        push!(Value::Int(a.wrapping_shl(n))); continue;
                    }
                    push!(Value::Num((as_bit_int(&l)?.wrapping_shl(as_shift_amount(&r)?)) as f64));
                }
                Instr::Shr => {
                    let r = pop!(); let l = pop!();
                    if let Value::Int(a) = &l {
                        let n = as_shift_amount(&r)?;
                        push!(Value::Int(a.wrapping_shr(n))); continue;
                    }
                    push!(Value::Num((as_bit_int(&l)?.wrapping_shr(as_shift_amount(&r)?)) as f64));
                }

                Instr::And => {
                    let r = pop!(); let l = pop!();
                    push!(Value::Bool(l.is_truthy() && r.is_truthy()));
                }
                Instr::Or => {
                    let r = pop!(); let l = pop!();
                    push!(Value::Bool(l.is_truthy() || r.is_truthy()));
                }
                Instr::Not => {
                    let v = pop!();
                    push!(Value::Bool(!v.is_truthy()));
                }

                Instr::Eq    => { let r=pop!(); let l=pop!(); push!(Value::Bool(l==r)); }
                Instr::NotEq => { let r=pop!(); let l=pop!(); push!(Value::Bool(l!=r)); }
                Instr::Lt => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_slice() {
                        let r = *a < *b;
                        // Обидва операнди — числа: деструктор не потрібен.
                        std::mem::forget(stack.pop());
                        if let Some(top) = stack.last_mut() {
                            std::mem::forget(std::mem::replace(top, Value::Bool(r)));
                        }
                        continue;
                    }
                    let r=pop!(); let l=pop!();
                    match (l,r) { (Value::Num(a),Value::Num(b)) => push!(Value::Bool(a<b)), (Value::Int(a),Value::Int(b)) => push!(Value::Bool(a<b)), _ => return Err(rt_err("Lt тільки для чисел (або двох Int)")) }
                }
                Instr::Gt => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_slice() {
                        let r = *a > *b;
                        // Обидва операнди — числа: деструктор не потрібен.
                        std::mem::forget(stack.pop());
                        if let Some(top) = stack.last_mut() {
                            std::mem::forget(std::mem::replace(top, Value::Bool(r)));
                        }
                        continue;
                    }
                    let r=pop!(); let l=pop!();
                    match (l,r) { (Value::Num(a),Value::Num(b)) => push!(Value::Bool(a>b)), (Value::Int(a),Value::Int(b)) => push!(Value::Bool(a>b)), _ => return Err(rt_err("Gt тільки для чисел (або двох Int)")) }
                }
                Instr::LtEq => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_slice() {
                        let r = *a <= *b;
                        // Обидва операнди — числа: деструктор не потрібен.
                        std::mem::forget(stack.pop());
                        if let Some(top) = stack.last_mut() {
                            std::mem::forget(std::mem::replace(top, Value::Bool(r)));
                        }
                        continue;
                    }
                    let r=pop!(); let l=pop!();
                    match (l,r) { (Value::Num(a),Value::Num(b)) => push!(Value::Bool(a<=b)), (Value::Int(a),Value::Int(b)) => push!(Value::Bool(a<=b)), _ => return Err(rt_err("LtEq тільки для чисел (або двох Int)")) }
                }
                Instr::GtEq => {
                    // Швидкий шлях: два числа на верхівці стека — без pop/Option/кортежу.
                    if let [.., Value::Num(a), Value::Num(b)] = stack.as_slice() {
                        let r = *a >= *b;
                        // Обидва операнди — числа: деструктор не потрібен.
                        std::mem::forget(stack.pop());
                        if let Some(top) = stack.last_mut() {
                            std::mem::forget(std::mem::replace(top, Value::Bool(r)));
                        }
                        continue;
                    }
                    let r=pop!(); let l=pop!();
                    match (l,r) { (Value::Num(a),Value::Num(b)) => push!(Value::Bool(a>=b)), (Value::Int(a),Value::Int(b)) => push!(Value::Bool(a>=b)), _ => return Err(rt_err("GtEq тільки для чисел (або двох Int)")) }
                }

                Instr::MakeOk  => { let v=pop!(); push!(Value::Ok(Box::new(v))); }
                Instr::MakeErr => { let v=pop!(); push!(Value::Err(Box::new(v))); }

                Instr::TryUnwrap => {
                    let v = pop!();
                    match v {
                        Value::Ok(inner)  => push!(*inner),
                        Value::Err(inner) => return Err(RuntimeError::PropagateErr(*inner)),
                        other => push!(other), // не Result — прозоро
                    }
                }

                Instr::MakeStruct { name, field_names } => {
                    let mut vals: Vec<Value> = (0..field_names.len())
                        .map(|_| stack.pop().unwrap_or(Value::Nil))
                        .collect();
                    vals.reverse();
                    let fields = field_names.iter().cloned().zip(vals.into_iter());
                    push!(Value::Struct(OberihStruct::new(name.clone(), fields)));
                }

                Instr::MakeEnumData { enum_name, variant, argc } => {
                    let mut vals: Vec<Value> = (0..*argc)
                        .map(|_| stack.pop().unwrap_or(Value::Nil))
                        .collect();
                    vals.reverse();
                    let fields = vals.into_iter().enumerate().map(|(i, v)| (i.to_string(), v));
                    push!(Value::Struct(OberihStruct::new(format!("{}.{}", enum_name, variant), fields)));
                }

                Instr::UnwrapField { idx, slot, pop } => {
                    let v = if *pop { pop!() } else { stack.last().cloned().unwrap_or(Value::Nil) };
                    let inner = match &v {
                        Value::Struct(s) => s.get(&idx.to_string()).unwrap_or(Value::Nil),
                        _ => Value::Nil,
                    };
                    if *slot >= locals.len() {
                        locals.resize(*slot + 1, Value::Nil);
                    }
                    locals[*slot] = inner;
                }

                Instr::CopyStruct => {
                    let v = pop!();
                    match v {
                        Value::Struct(s) => push!(Value::Struct(s.shallow_copy())),
                        other => push!(other),
                    }
                }

                Instr::MakeList(n) => {
                    let mut elems: Vec<Value> = (0..*n).map(|_| stack.pop().unwrap_or(Value::Nil)).collect();
                    elems.reverse();
                    push!(Value::List(GcList::new(elems)));
                }

                Instr::MakeClosure(name, n) => {
                    let mut caps: Vec<Value> = (0..*n).map(|_| stack.pop().unwrap_or(Value::Nil)).collect();
                    caps.reverse();
                    push!(Value::Closure(name.clone(), caps));
                }

                Instr::MakeMap(n) => {
                    let mut flat: Vec<Value> = (0..*n * 2).map(|_| stack.pop().unwrap_or(Value::Nil)).collect();
                    flat.reverse();
                    let mut m = OMap::new();
                    let mut it = flat.into_iter();
                    while let (Some(k), Some(val)) = (it.next(), it.next()) {
                        let key = MapKey::from_value(&k).map_err(|e| rt_err(e))?;
                        m.insert(key, val);   // дублікат ключа: виграє останній
                    }
                    push!(Value::Map(GcMap::new(m)));
                }

                Instr::LoadIndex => {
                    let idx = pop!(); let obj = pop!();
                    match (obj, idx) {
                        (Value::List(l), Value::Num(i)) => {
                            let i = list_index(i)?;
                            match l.get(i) {
                                Some(v) => push!(v),
                                None => return Err(rt_err(format!("індекс {} поза межами списку (довжина {})", i, l.len()))),
                            }
                        }
                        (Value::Bytes(b), Value::Num(i)) => {
                            let iu = list_index(i)?;
                            match b.get(iu) {
                                Some(x) => push!(Value::Num(*x as f64)),
                                None => return Err(rt_err(format!("індекс {} поза межами Bytes (довжина {})", iu, b.len()))),
                            }
                        }
                        (Value::Str(st), Value::Num(i)) => {
                            let iu = list_index(i)?;
                            match st.chars().nth(iu) {
                                Some(c) => push!(Value::Str(c.to_string().into())),
                                None => return Err(rt_err(format!("індекс {} поза межами рядка (довжина {})", iu, st.chars().count()))),
                            }
                        }
                        (Value::Map(m), key) => {
                            let key = MapKey::from_value(&key).map_err(|e| rt_err(e))?;
                            push!(m.get(&key).unwrap_or(Value::Nil));
                        }
                        (obj, idx) => return Err(rt_err(format!(
                            "індексація [] можлива для List (Number), String (Number) і Map, отримано {}[{}]", obj, idx
                        ))),
                    }
                }

                Instr::StoreIndex => {
                    // Список і Map — посилальні типи: змінюємо на місці, нічого не кладемо на стек.
                    let val = pop!(); let idx = pop!(); let obj = pop!();
                    match (obj, idx) {
                        (Value::List(l), Value::Num(i)) => {
                            let iu = list_index(i)?;
                            if !l.set(iu, val) {
                                return Err(rt_err(format!(
                                    "індекс {} поза межами списку (довжина {})", iu, l.len()
                                )));
                            }
                        }
                        (Value::Map(m), key) => {
                            let key = MapKey::from_value(&key).map_err(|e| rt_err(e))?;
                            m.insert(key, val);
                        }
                        (obj, idx) => return Err(rt_err(format!(
                            "присвоєння [] можливе для List (Number) і Map, отримано {}[{}]", obj, idx
                        ))),
                    }
                }



                Instr::Call(n) => {
                    let call_args: Vec<Value> = take_args!(*n);
                    let callee = pop!();
                    // Пісочниця: перевірка дозволів ДО виклику будь-якої вбудованої функції
                    // (покриває й мережеві «призупиняючі», які йдуть повз stdlib::call_builtin).
                    if let Value::Fn(b) = &callee {
                        if let Some(n) = b.strip_prefix("__builtin_") {
                            crate::sandbox::check_builtin(n, &call_args).map_err(|e| rt_err(e))?;
                        }
                    }
                    let (name, full_args) = match &callee {
                        Value::Fn(name) if !name.starts_with("__builtin_") => (name.clone(), call_args),
                        Value::Closure(name, captured) => {
                            let mut full = captured.clone();
                            full.extend(call_args);
                            (name.clone(), full)
                        }
                        // `sleep(ms)` — перехоплюємо ДО звичайного виклику builtin: замість
                        // блокуючого std::thread::sleep (застарявив би ВЕСЬ планувальник,
                        // не лише цю задачу) призупиняємо саме цю задачу; інші готові задачі
                        // тим часом продовжують виконуватись. Результат (nil) доставляє
                        // планувальник при пробудженні — див. wake_ready_sleepers.
                        Value::Fn(builtin_name) if builtin_name == "__builtin_sleep" => {
                            let ms = match call_args.first() {
                                Some(Value::Num(n)) => *n,
                                _ => return Err(rt_err("sleep: потрібен Number (мілісекунди)")),
                            };
                            let wake = Instant::now() + Duration::from_secs_f64((ms.max(0.0)) / 1000.0);
                            break 'inner FrameOutcome::Suspend(SuspendReason::SleepUntil(wake));
                        }
                        // `httpGet`/`httpPost`/`httpPut`/`httpDelete` — НЕ блокуємо планувальник:
                        // запит іде в робочий потік, ця задача призупиняється, решта продовжує
                        // працювати. Результат (`Ok(відповідь)`/`Err(текст)`) доставить deliver_io.
                        Value::Fn(b) if matches!(b.as_str(),
                            "__builtin_httpGet" | "__builtin_httpPost" | "__builtin_httpPut" | "__builtin_httpDelete") => {
                            let kind = &b["__builtin_".len()..];
                            let url = match call_args.first() {
                                Some(Value::Str(s)) => s.clone(),
                                other => return Err(rt_err(format!(
                                    "{}: аргумент 0 має бути String, отримано {}", kind,
                                    other.map(|v| v.to_string()).unwrap_or_else(|| "нічого".into())
                                ))),
                            };
                            let (method, body, timeout_idx) = match kind {
                                "httpGet"    => ("GET",    None, 1),
                                "httpDelete" => ("DELETE", None, 1),
                                "httpPost"   => ("POST", Some(call_args.get(1).map(|v| v.to_string()).unwrap_or_default()), 2),
                                _            => ("PUT",  Some(call_args.get(1).map(|v| v.to_string()).unwrap_or_default()), 2),
                            };
                            let timeout = call_args.get(timeout_idx)
                                .and_then(|v| if let Value::Num(n) = v { Some(*n as u64) } else { None })
                                .unwrap_or(10);
                            self.start_io(IoJob { task_id, epoch: 0, method: method.to_string(), url, body, timeout, headers: Vec::new() });
                            break 'inner FrameOutcome::Suspend(SuspendReason::WaitingIo);
                        }
                        // `parallelMap(f, items[, workers])`: робота на ІНШИХ ЯДРАХ. Кожен потік має
                        // власну VM, значення копіюються. Задача призупиняється, як на мережевому запиті.
                        // `spawnParallel(f, арг...)`: ОДНЕ завдання на іншому ядрі (Go-style). Дані СПІЛЬНІ
                        // (без копіювання); повертає звичайний хендл (`join`/`isDone`).
                        Value::Fn(b) if b == "__builtin_spawnParallel" => {
                            let Some(f) = call_args.first().cloned() else {
                                return Err(rt_err("spawnParallel: потрібна функція першим аргументом"));
                            };
                            match &f {
                                Value::Fn(n) if !n.starts_with("__builtin_") => {
                                    if module.find_fn_index(n).is_none() {
                                        return Err(rt_err(format!("spawnParallel: функцію '{}' не знайдено", n)));
                                    }
                                }
                                Value::Closure(..) => {}
                                other => return Err(rt_err(format!("spawnParallel: перший аргумент має бути функцією, отримано {}", other))),
                            }
                            self.reclaim_spawn_slots();
                            if self.tasks.len() - self.free_slots.len() >= MAX_TASKS {
                                return Err(rt_err(format!("перевищено максимальну кількість задач spawn ({})", MAX_TASKS)));
                            }
                            let mut t = Task::new(Vec::new(), TaskState::Suspended(SuspendReason::WaitingIo));
                            t.par_handle = true;
                            let new_id = self.alloc_task(t);
                            let cell = crate::runtime::TaskCell::new();
                            let epoch = self.tasks[new_id].epoch;
                            self.remote_waiting += 1;
                            cell.register(crate::runtime::Waiter { tx: self.io_tx.clone(), task_id: new_id, epoch, rescue: None });
                            let job = crate::runtime::RemoteJob { module: Arc::clone(&self.module), func: f, args: call_args[1..].to_vec(), cell: Arc::clone(&cell) };
                            if let Err(e) = crate::runtime::dispatch(job) { cell.complete(Err(format!("spawnParallel: {}", e))); }
                            let handle = self.new_handle(new_id);
                            push!(Value::Spawn(handle));
                            continue 'inner;
                        }
                        // Канали й м'ютекс (кооперативні: призупиняють ЗАДАЧУ, а не потік).
                        Value::Fn(b) if b == "__builtin_chanSend" || b == "__builtin_chanRecv" || b == "__builtin_mutexLock" => {
                            use crate::runtime::{RecvRes, SendRes, Waiter, CLOSED};
                            let what = &b[10..];
                            let ch = match call_args.first() {
                                Some(Value::Chan(c)) => Arc::clone(c),
                                other => return Err(rt_err(format!("{}: перший аргумент має бути каналом, отримано {}", what,
                                    other.map(|v| v.to_string()).unwrap_or_else(|| "нічого".into())))),
                            };
                            let w = Waiter { tx: self.io_tx.clone(), task_id, epoch: self.tasks[task_id].epoch, rescue: if b != "__builtin_chanSend" { Some(Arc::clone(&ch)) } else { None } };
                            let closed = || Value::Err(Box::new(Value::Str(CLOSED.to_string())));
                            if b == "__builtin_chanSend" {
                                let v = call_args.get(1).cloned().unwrap_or(Value::Nil);
                                match ch.send(v, Some(w)) {
                                    SendRes::Done => push!(Value::Ok(Box::new(Value::Nil))),
                                    SendRes::Closed => push!(closed()),
                                    SendRes::Block => { self.remote_waiting += 1; break 'inner FrameOutcome::Suspend(SuspendReason::WaitingIo); }
                                }
                            } else {
                                match ch.recv(Some(w)) {
                                    RecvRes::Value(v) => push!(Value::Ok(Box::new(v))),
                                    RecvRes::Closed => push!(closed()),
                                    RecvRes::Block => { self.remote_waiting += 1; break 'inner FrameOutcome::Suspend(SuspendReason::WaitingIo); }
                                }
                            }
                            continue 'inner;
                        }
                        Value::Fn(b) if b == "__builtin_parallelMap" => {
                            let job = crate::parallel::prepare(&call_args, &self.module).map_err(|e| rt_err(e))?;
                            self.start_parallel(task_id, job);
                            break 'inner FrameOutcome::Suspend(SuspendReason::WaitingIo);
                        }
                        // `httpRequest(метод, url, {headers, body, timeout})` — той самий асинхронний
                        // шлях, але з власними заголовками (Authorization, Content-Type, ключі API).
                        Value::Fn(b) if b == "__builtin_httpRequest" => {
                            let a = crate::stdlib::parse_http_request_args(&call_args).map_err(|e| rt_err(e))?;
                            self.start_io(IoJob { task_id, epoch: 0, method: a.method, url: a.url, body: a.body, timeout: a.timeout, headers: a.headers });
                            break 'inner FrameOutcome::Suspend(SuspendReason::WaitingIo);
                        }
                        // `serve(port, handler[, host])` — запускає HTTP-сервер; ця задача
                        // призупиняється (`Serving`), а кожен запит виконується в НОВІЙ
                        // кооперативній задачі. Повертає `Ok(nil)` після `stopServer()`
                        // чи `Err(текст)`, якщо порт не вдалось відкрити.
                        Value::Fn(b) if b == "__builtin_serve" => {
                            let port = match call_args.first() {
                                Some(Value::Num(n)) if *n >= 0.0 && *n <= 65535.0 && n.fract() == 0.0 => *n as u16,
                                _ => return Err(rt_err("serve: перший аргумент — порт (ціле число 0..65535)")),
                            };
                            let handler = match call_args.get(1) {
                                Some(h @ Value::Fn(_)) | Some(h @ Value::Closure(..)) => h.clone(),
                                _ => return Err(rt_err("serve: другий аргумент — функція-обробник fn(req)")),
                            };
                            let host = match call_args.get(2) {
                                None => "0.0.0.0".to_string(),
                                Some(Value::Str(h)) => h.clone(),
                                _ => return Err(rt_err("serve: третій аргумент (host) має бути String")),
                            };
                            let sopts = match call_args.get(3) {
                                None => crate::http_server::ServerOptions::default(),
                                Some(v) => crate::http_server::parse_server_options(v).map_err(|e| rt_err(e))?,
                            };
                            match self.start_server(&host, port, handler, task_id, sopts) {
                                Ok(()) => break 'inner FrameOutcome::Suspend(SuspendReason::Serving),
                                Err(msg) => {
                                    push!(Value::Err(Box::new(Value::Str(msg))));
                                    continue 'inner;
                                }
                            }
                        }
                        Value::Fn(b) if b == "__builtin_stopServer" => {
                            self.request_server_stop();
                            push!(Value::Nil);
                            continue 'inner;
                        }
                        Value::Fn(_) => {
                            // Інші __builtin_*: нема сенсу штовхати кадр — це нативний Rust-виклик.
                            let result = self.call_value(&callee, call_args)?;
                            push!(result);
                            continue 'inner;
                        }
                        _ => return Err(rt_err(format!("Не можна викликати {}", callee))),
                    };
                    match self.resolve_plain_call(&module, &name, full_args)? {
                        CallOutcome::NewFrame(idx, new_locals) => {
                            break 'inner FrameOutcome::CallFrame(idx, new_locals);
                        }
                        CallOutcome::Marker(f) => break 'inner FrameOutcome::CallMarker(f),
                        CallOutcome::Value(v) => push!(v),
                    }
                }

                Instr::CallGlobal { name, argc, cache } => {
                    // Швидкий шлях: проста користувацька функція — аргументи переносяться
                    // зі стека прямо в локальні змінні нового кадру (одна алокація).
                    let cached = {
                        let c = cache.get();
                        if c >= usize::MAX - 8 { None }
                        else if c != 0 && module.functions.get(c - 1).map_or(false, |f| f.name == *name) { Some(c - 1) }
                        else {
                            let r = module.find_fn_index(name);
                            match r {
                                Some(i) => cache.set(i + 1),
                                None => cache.set(classify_global(name, *argc)),
                            }
                            r
                        }
                    };
                    if let Some(idx) = cached {
                        let target = &module.functions[idx];
                        if target.resilience.is_trivial() && stack.len() >= *argc {
                            let size = target.local_count.max(*argc);
                            let at = stack.len() - *argc;
                            let mut new_locals: Vec<Value> = self.take_vec(size);
                            new_locals.extend(stack.drain(at..));
                            new_locals.resize(size, Value::Nil);
                            break 'inner FrameOutcome::CallFrame(idx, new_locals);
                        }
                    }
                    let call_args: Vec<Value> = take_args!(*argc);
                    // Користувацька функція має пріоритет над вбудованою (як і в LoadGlobal).
                    if let Some(idx) = cached {
                        let target = &module.functions[idx];
                        if target.resilience.is_trivial() {
                            let mut new_locals = vec![Value::Nil; target.local_count.max(call_args.len())];
                            for (i, a) in call_args.into_iter().enumerate() { new_locals[i] = a; }
                            break 'inner FrameOutcome::CallFrame(idx, new_locals);
                        }
                        match self.resil_begin(idx, call_args)? {
                            Begun::Value(v) => push!(v),
                            Begun::Marker(f) => break 'inner FrameOutcome::CallMarker(f),
                        }
                    } else if cache.get() != usize::MAX - 1 || crate::stdlib::is_builtin(name) {
                        // Те саме, що call_value для __builtin_*, але без format!/зрізання префікса.
                        let result = if is_vm_builtin(name) {
                            self.vm_builtin(name, call_args)?
                        } else if crate::stdlib_ext::is_higher_order(name) {
                            self.call_higher_order(name, call_args)?
                        } else {
                            crate::stdlib::call_builtin(name, call_args)?
                        };
                        push!(result);
                    } else {
                        return Err(rt_err(format!("Невідоме ім'я: '{}'", name)));
                    }
                }

                Instr::CallMethod { name, arg_count, cache } => {
                    // Найшвидший шлях: метод struct, що вже є в inline-кеші, — приймач і аргументи
                    // переїжджають зі стека просто в локальні змінні нового кадру (без Vec-ів).
                    if stack.len() > *arg_count {
                        let at = stack.len() - *arg_count - 1;
                        let c = cache.get();
                        if c != 0 {
                            let hit = match (&stack[at], module.functions.get(c - 1)) {
                                (Value::Struct(s), Some(f)) if f.resilience.is_trivial() => {
                                    if cache.ty_ok(s.type_name.as_str().as_ptr() as usize, c) { true } else {
                                        let n = f.name.as_bytes();
                                        let (t, m) = (s.type_name.as_bytes(), name.as_bytes());
                                        let ok = n.len() == t.len() + 1 + m.len() && n[..t.len()] == *t && n[t.len()] == b'.' && n[t.len() + 1..] == *m;
                                        if ok { cache.set_ty(s.type_name.as_str().as_ptr() as usize, c); }
                                        ok
                                    }
                                }
                                _ => false,
                            };
                            if hit {
                                let target = &module.functions[c - 1];
                                let size = target.local_count.max(*arg_count + 1);
                                let mut new_locals: Vec<Value> = self.take_vec(size);
                                new_locals.extend(stack.drain(at..));
                                fill_nil(&mut new_locals, size);
                                break 'inner FrameOutcome::CallFrame(c - 1, new_locals);
                            }
                        }
                    }
                    let call_args: Vec<Value> = take_args!(*arg_count);
                    let receiver = pop!();
                    // Метод struct — найчастіший випадок, де варто уникнути рекурсії
                    // Rust (тіла методів часто самі рекурсивні: обхід дерева/списку).
                    // Для решти приймачів (String/List/Map/Regex/...) методи — нативні
                    // Rust-функції без Oberih-рекурсії, тож лишаються як є.
                    if let Value::Struct(s) = &receiver {
                        // Inline-кеш: ім'я `Тип.метод` перевіряється без побудови рядка.
                        let c = cache.get();
                        let hit = c != 0 && module.functions.get(c - 1).map_or(false, |f| {
                            let n = f.name.as_bytes();
                            let (t, m) = (s.type_name.as_bytes(), name.as_bytes());
                            n.len() == t.len() + 1 + m.len() && n[..t.len()] == *t && n[t.len()] == b'.' && n[t.len() + 1..] == *m
                        });
                        let found = if hit { Some(c - 1) } else {
                            let mut fn_name = String::with_capacity(s.type_name.len() + 1 + name.len());
                            fn_name.push_str(&s.type_name);
                            fn_name.push('.');
                            fn_name.push_str(name);
                            let r = module.find_fn_index(&fn_name);
                            if let Some(i) = r { cache.set(i + 1); }
                            r
                        };
                        // Приймач і аргументи переміщуємо (без клонування) лише коли метод
                        // знайдено — обидві гілки нижче завершують ітерацію.
                        if let Some(idx) = found {
                            let target = &module.functions[idx];
                            if target.resilience.is_trivial() {
                                let mut new_locals = vec![Value::Nil; target.local_count.max(call_args.len() + 1)];
                                new_locals[0] = receiver;
                                for (i, a) in call_args.into_iter().enumerate() { new_locals[i + 1] = a; }
                                break 'inner FrameOutcome::CallFrame(idx, new_locals);
                            }
                            let mut full_args = Vec::with_capacity(call_args.len() + 1);
                            full_args.push(receiver);
                            full_args.extend(call_args);
                            match self.resil_begin(idx, full_args)? {
                                Begun::Value(v) => { push!(v); continue 'inner; }
                                Begun::Marker(f) => break 'inner FrameOutcome::CallMarker(f),
                            }
                        }
                    }
                    // `h.join()`/`h.join(timeoutSecs)`/`h.isDone()` — так само як sleep,
                    // перехоплюємо ДО звичайного виклику методу: join має вміти
                    // ПРИЗУПИНИТИ цю задачу (не блокувати планувальник), поки цільова
                    // задача не завершиться.
                    if let Value::Spawn(h) = &receiver {
                        let target = h.task_id;
                        if h.owner != self.vm_id {
                            return Err(rt_err("spawn-хендл належить іншому ядру: join/isDone працюють лише там, де його створено (передайте результат через канал)"));
                        }
                        // Кожен рядок REPL створює НОВИЙ VM, тож хендл із попереднього
                        // рядка вказує на задачу, якої тут уже нема — це помилка
                        // користувача, а не привід панікувати на виході за межі.
                        if target >= self.tasks.len() {
                            return Err(rt_err(
                                "spawn-хендл не належить цьому виконанню (напр. створений в іншому рядку REPL — задачі не переживають рядок)"
                            ));
                        }
                        match name.as_str() {
                            "join" => {
                                if let TaskState::Done(result) = &self.tasks[target].state {
                                    let value = match result {
                                        Ok(v) => v.clone(),
                                        Err(e) => Value::Err(Box::new(Value::Str(e.to_string()))),
                                    };
                                    push!(value);
                                    continue 'inner;
                                }
                                let deadline = call_args.first().and_then(|v| match v {
                                    Value::Num(secs) => Some(Instant::now() + Duration::from_secs_f64(*secs)),
                                    _ => None,
                                });
                                break 'inner FrameOutcome::Suspend(SuspendReason::WaitingOnTask { task_id: target, deadline, keep: Some(h.clone()) });
                            }
                            "isDone" => {
                                push!(Value::Bool(matches!(self.tasks[target].state, TaskState::Done(_))));
                                continue 'inner;
                            }
                            _ => return Err(rt_err(format!("Невідомий метод spawn хендлу: {}", name))),
                        }
                    }
                    let result = self.call_method(receiver, name, call_args)?;
                    push!(result);
                }

                Instr::Return => {
                    break 'inner FrameOutcome::Return(pop!());
                }

                Instr::Jump(addr) => {
                    if let Some(d) = self.current_task_deadline {
                        ticks = ticks.wrapping_add(1);
                        if ticks & 0x3FF == 0 && Instant::now() >= d {
                            return Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))));
                        }
                    }
                    ip = *addr;
                }
                Instr::JumpIfFalse(addr) => {
                    let cond = pop!();
                    let falsy = !cond.is_truthy();
                    discard(cond);
                    if falsy {
                        ip = *addr;
                    }
                }
                Instr::JumpIfTrue(addr) => {
                    let cond = pop!();
                    let truthy = cond.is_truthy();
                    discard(cond);
                    if truthy {
                        ip = *addr;
                    }
                }

                Instr::MatchVariant(name) => {
                    let v = pop!();
                    let matches = v.variant_name() == Some(name.as_str());
                    // Кладемо v назад (scrutinee потрібен для UnwrapVariantInto)
                    push!(v);
                    push!(Value::Bool(matches));
                }

                Instr::MatchLitNum(n) => {
                    let v = pop!();
                    let m = matches!(&v, Value::Num(x) if (x - n).abs() < f64::EPSILON);
                    push!(v);
                    push!(Value::Bool(m));
                }

                Instr::MatchLitStr(s) => {
                    let v = pop!();
                    let m = matches!(&v, Value::Str(x) if x == s);
                    push!(v);
                    push!(Value::Bool(m));
                }

                Instr::MatchLitBool(b) => {
                    let v = pop!();
                    let m = matches!(&v, Value::Bool(x) if x == b);
                    push!(v);
                    push!(Value::Bool(m));
                }

                Instr::MatchWildcard => {
                    push!(Value::Bool(true));
                }

                Instr::PushInt(n) => { push!(Value::Int(*n)); }

                Instr::PushInner => {
                    let inner = stack.last().cloned().map(|v| v.unwrap_inner()).unwrap_or(Value::Nil);
                    push!(inner);
                }

                Instr::PushField(idx) => {
                    let inner = match stack.last() {
                        Some(Value::Struct(s)) => s.get(&idx.to_string()).unwrap_or(Value::Nil),
                        _ => Value::Nil,
                    };
                    push!(inner);
                }

                Instr::UnwrapVariantInto(slot) => {
                    let v = pop!();
                    let inner = v.unwrap_inner();
                    if *slot >= locals.len() {
                        locals.resize(*slot + 1, Value::Nil);
                    }
                    locals[*slot] = inner;
                }


                Instr::Spawn { fn_name, arg_count } => {
                    let mut spawn_args: Vec<Value> = (0..*arg_count)
                        .map(|_| stack.pop().unwrap_or(Value::Nil))
                        .collect();
                    spawn_args.reverse();

                    let idx = module.find_fn_index(fn_name)
                        .ok_or_else(|| rt_err(format!("spawn: функцію '{}' не знайдено", fn_name)))?;
                    let target_fn = &module.functions[idx];

                    self.reclaim_spawn_slots();
                    if self.tasks.len() - self.free_slots.len() >= MAX_TASKS {
                        return Err(rt_err(format!(
                            "перевищено максимальну кількість задач spawn ({}). Можливо, задача безкінечно створює нові.",
                            MAX_TASKS
                        )));
                    }
                    let new_id;
                    if target_fn.resilience.is_trivial() {
                        // Звичайна функція: кооперативна задача, що виконується
                        // планувальником поруч з іншими (НЕ окремий потік ОС).
                        let mut new_locals = vec![Value::Nil; target_fn.local_count.max(spawn_args.len())];
                        for (i, a) in spawn_args.into_iter().enumerate() { new_locals[i] = a; }
                        new_id = self.alloc_task(Task::new(
                            vec![Frame { fn_index: idx, ip: 0, stack: Vec::with_capacity(8), locals: new_locals, resil: None }],
                            TaskState::Ready,
                        ));
                        self.ready.push_back(new_id);
                    } else {
                        // Функція з модифікаторами стійкості (deadline/retry/...):
                        // їхня логіка зав'язана на старий рекурсивний механізм
                        // (call_fn), що не вміє призупинятись, тож таку функцію
                        // виконуємо ОДРАЗУ й синхронно, а задачу створюємо вже
                        // завершеною. Чесне обмеження: `spawn` resilient-функції
                        // не конкурентний із рештою (блокує до завершення).
                        match self.resil_begin(idx, spawn_args) {
                            Ok(Begun::Marker(f)) => {
                                let mut t = Task::new(vec![f], TaskState::Ready);
                                t.scopes = self.scopes.clone();
                                t.base_deadline = self.current_task_deadline;
                                new_id = self.alloc_task(t);
                                self.ready.push_back(new_id);
                            }
                            Ok(Begun::Value(v)) => { new_id = self.alloc_task(Task::new(Vec::new(), TaskState::Done(Ok(v)))); }
                            Err(e) => { new_id = self.alloc_task(Task::new(Vec::new(), TaskState::Done(Err(e)))); }
                        }
                    }
                    let handle = self.new_handle(new_id);
                    push!(Value::Spawn(handle));
                }

                Instr::Dup => {
                    let v = stack.last()
                        .cloned()
                        .ok_or_else(|| rt_err("Dup: порожній стек"))?;
                    push!(v);
                }
                Instr::Pop  => { discard(pop!()); }
                Instr::Swap => {
                    let a = pop!(); let b = pop!();
                    push!(a); push!(b);
                }
                Instr::Nop => {}
                }
            };

            {
                let top = call_stack.last_mut().unwrap();
                top.ip     = ip;
                top.stack  = stack;
                top.locals = locals;
            }

            match outcome {
                FrameOutcome::CallFrame(idx, new_locals) => {
                    // JIT: чисто числова функція виконується нативно; Bail — звичайний шлях.
                    match module.jit.try_call(&module, idx, &new_locals, self.current_task_deadline) {
                        Some(crate::jit::JitOutcome::Value(v)) => {
                            self.recycle_vec(new_locals);
                            call_stack.last_mut().unwrap().stack.push(v);
                            continue 'frames;
                        }
                        Some(crate::jit::JitOutcome::Timeout) => {
                            break 'frames Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))));
                        }
                        _ => {}
                    }
                    if let Some(d) = self.current_task_deadline {
                        ticks = ticks.wrapping_add(1);
                        if ticks & 0x3FF == 0 && Instant::now() >= d {
                            break 'frames Err(RuntimeError::PropagateErr(Value::Err(Box::new(Value::Str("timeout".into())))));
                        }
                    }
                    if call_stack.len() >= MAX_EXPLICIT_CALL_DEPTH {
                        break 'frames Err(rt_err(format!(
                            "перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.",
                            MAX_EXPLICIT_CALL_DEPTH
                        )));
                    }
                    let st = self.take_vec(8);
                    call_stack.push(Frame { fn_index: idx, ip: 0, stack: st, locals: new_locals, resil: None });
                    continue 'frames;
                }
                FrameOutcome::CallPending(frames) => {
                    for f in frames {
                        if call_stack.len() >= MAX_EXPLICIT_CALL_DEPTH {
                            break 'frames Err(rt_err(format!(
                                "перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.",
                                MAX_EXPLICIT_CALL_DEPTH
                            )));
                        }
                        call_stack.push(f);
                    }
                    continue 'frames;
                }
                FrameOutcome::CallMarker(f) => {
                    if call_stack.len() >= MAX_EXPLICIT_CALL_DEPTH {
                        break 'frames Err(rt_err(format!(
                            "перевищено максимальну глибину рекурсії ({}). Можливо, функція викликає сама себе без умови завершення.",
                            MAX_EXPLICIT_CALL_DEPTH
                        )));
                    }
                    call_stack.push(f);
                    continue 'frames;
                }
                FrameOutcome::Return(value) => {
                    if let Some(f) = call_stack.pop() {
                        self.recycle_vec(f.stack);
                        self.recycle_vec(f.locals);
                    }
                    if call_stack.is_empty() {
                        break 'frames Ok(FrameOutcome::Return(value));
                    }
                    call_stack.last_mut().unwrap().stack.push(value);
                    continue 'frames;
                }
                FrameOutcome::Suspend(reason) => {
                    break 'frames Ok(FrameOutcome::Suspend(reason));
                }
            }
        } })();
        match r {
            Err(e) => {
                // Трасa: функція і рядок кожного кадру (верхній — за `err_ip`, нижні — за точкою виклику).
                let trace: Vec<(String, u32)> = if matches!(e, RuntimeError::General(_)) && !call_stack.iter().any(|f| f.resil.is_some()) {
                    let n = call_stack.len();
                    call_stack.iter().enumerate().rev().take(40).filter(|(_, f)| f.resil.is_none()).map(|(i, f)| {
                        let func = &module.functions[f.fn_index];
                        let at = if i + 1 == n { self.err_ip } else { f.ip.saturating_sub(1) };
                        (func.name.clone(), func.lines.get(at).copied().unwrap_or(0))
                    }).collect()
                } else { Vec::new() };
                // Помилка (`?`, таймаут, збій виконання) розмотує стек до найближчого resilient-виклику.
                if let Err(e) = Self::unwind_to_marker(&mut call_stack, e) { self.err_trace = trace; break Err(e); }
                self.current_task_deadline = eff_deadline(&call_stack, base_deadline);
            }
            ok => break ok,
        }
        };
        self.tasks[task_id].scopes = std::mem::replace(&mut self.scopes, saved_scopes);
        if crate::otel::enabled() { crate::otel::set_current(None); }

        match outcome {
            Err(e) => {
                self.tasks[task_id].state = TaskState::Done(Err(e));
                self.free_if_detached(task_id);
            }
            Ok(FrameOutcome::Return(value)) => {
                self.tasks[task_id].state = TaskState::Done(Ok(value));
                self.free_if_detached(task_id);
            }
            Ok(FrameOutcome::Suspend(reason)) => {
                match &reason {
                    SuspendReason::WaitingIo => {} // розбудить deliver_io
                    SuspendReason::Serving   => {} // розбудить maybe_finish_stop
                    SuspendReason::SleepUntil(w) => {
                        self.timers.push(std::cmp::Reverse((*w, task_id)));
                    }
                    SuspendReason::WaitingOnTask { task_id: target, deadline, .. } => {
                        self.waiters.entry(*target).or_default().push(task_id);
                        if let Some(d) = deadline {
                            self.timers.push(std::cmp::Reverse((*d, task_id)));
                        }
                    }
                    SuspendReason::WaitingAny(ids) => {
                        for t in ids { self.waiters.entry(*t).or_default().push(task_id); }
                    }
                }
                // Дедлайн призупиненої задачі: найсуворіший серед активних спроб. Коли він мине,
                // планувальник вкине таймаут (див. `expire_deadlines`).
                let d = eff_deadline(&call_stack, base_deadline);
                self.tasks[task_id].call_stack = call_stack;
                self.tasks[task_id].deadline = d;
                if let (Some(d), false) = (d, matches!(reason, SuspendReason::Serving)) {
                    self.deadlines.push(std::cmp::Reverse((d, task_id)));
                }
                self.tasks[task_id].state = TaskState::Suspended(reason);
                return;
            }
            Ok(FrameOutcome::CallFrame(..)) | Ok(FrameOutcome::CallMarker(..)) | Ok(FrameOutcome::CallPending(..)) => unreachable!("CallFrame обробляється всередині циклу, не виходить з нього"),
        }
        self.wake_waiters_on(task_id);
        self.finish_server_task(task_id);
    }



    // --- Методи ---

    fn call_method(&mut self, receiver: Value, method: &str, args: Vec<Value>) -> VR<Value> {
        match &receiver {
            Value::Str(_) => self.call_str_method(receiver, method, args),
            Value::List(_) => self.call_list_method(receiver, method, args),
            Value::Map(_)  => self.call_map_method(receiver, method, args),
            Value::Regex(..) => crate::regex_ops::regex_method(receiver, method, args),
            Value::Struct(s) => {
                let fn_name = format!("{}.{}", s.type_name, method);
                if self.module.find_fn(&fn_name).is_some() {
                    let mut full_args = vec![receiver];
                    full_args.extend(args);
                    self.call_fn(&fn_name, full_args)
                } else {
                    Err(rt_err(format!("Метод '{}' не знайдено", fn_name)))
                }
            }
            // Value::Spawn: "join"/"isDone" перехоплюються РАНІШЕ, у самому
            // Instr::CallMethod (бо join мусить вміти ПРИЗУПИНИТИ задачу, а
            // call_method повертає лише готове VR<Value>) — сюди виклик дійде
            // лише якщо десь виник Value::Spawn поза тим шляхом, що само по
            // собі було б помилкою логіки VM.
            Value::Spawn(_) => Err(rt_err(format!(
                "внутрішня помилка: виклик методу '{}' на SpawnHandle мав бути перехоплений у Instr::CallMethod", method
            ))),
            Value::WeakRef(w) => {
                match method {
                    "upgrade" => match w.upgrade() {
                        Some(list) => Ok(Value::Ok(Box::new(Value::List(list)))),
                        None       => Ok(Value::Err(Box::new(Value::Str("об'єкт звільнено".into())))),
                    },
                    "isAlive" => Ok(Value::Bool(w.is_alive())),
                    _ => Err(rt_err(format!("Невідомий метод WeakRef: {}", method))),
                }
            }
            _ => Err(rt_err(format!("Метод '{}' недоступний для {}", method, receiver))),
        }
    }

    fn call_map_method(&mut self, receiver: Value, method: &str, args: Vec<Value>) -> VR<Value> {
        let m = match receiver { Value::Map(m) => m, _ => unreachable!() };
        // Вбудовані операції мають пріоритет; інакше `m.name(args)` викликає
        // функцію, збережену під ключем "name" (Map як об'єкт із методами).
        const BUILTIN: [&str; 9] = ["len", "keys", "values", "entries", "has", "get", "set", "delete", "merge"];
        if !BUILTIN.contains(&method) {
            if let Some(f @ (Value::Fn(_) | Value::Closure(..))) = m.get(&MapKey::Str(method.to_string())) {
                return self.call_value(&f, args);
            }
        }
        crate::stdlib::map_op(&m, method, args)
    }

    fn call_str_method(&self, receiver: Value, method: &str, args: Vec<Value>) -> VR<Value> {
        let s = match receiver { Value::Str(s) => s, _ => unreachable!() };
        match method {
            "len"        => Ok(Value::Num(s.chars().count() as f64)),
            "trim"       => Ok(Value::Str(s.trim().to_string())),
            "toUpper"    => Ok(Value::Str(s.to_uppercase())),
            "toLower"    => Ok(Value::Str(s.to_lowercase())),
            "contains"   => {
                if let Some(Value::Str(p)) = args.into_iter().next() {
                    Ok(Value::Bool(s.contains(p.as_str())))
                } else { Err(rt_err("contains потребує String")) }
            }
            "startsWith" => {
                if let Some(Value::Str(p)) = args.into_iter().next() {
                    Ok(Value::Bool(s.starts_with(p.as_str())))
                } else { Err(rt_err("startsWith потребує String")) }
            }
            "split" => {
                if let Some(Value::Str(sep)) = args.into_iter().next() {
                    let parts: Vec<Value> = s.split(sep.as_str()).map(|p| Value::Str(p.to_string())).collect();
                    Ok(Value::List(GcList::new(parts)))
                } else { Err(rt_err("split потребує String")) }
            }
            _ => Err(rt_err(format!("Невідомий метод рядка: {}", method))),
        }
    }

    fn call_list_method(&self, receiver: Value, method: &str, args: Vec<Value>) -> VR<Value> {
        let l = match receiver { Value::List(l) => l, _ => unreachable!() };
        match method {
            "len"     => Ok(Value::Num(l.len() as f64)),
            "push"    => {
                if let Some(v) = args.into_iter().next() { l.push(v); }
                Ok(Value::List(l))
            }
            "pop"     => Ok(l.pop().unwrap_or(Value::Nil)),
            "first"   => Ok(l.first().unwrap_or(Value::Nil)),
            "last"    => Ok(l.last().unwrap_or(Value::Nil)),
            "reverse" => Ok(Value::List(l.reverse())),
            "contains" => {
                let item = args.into_iter().next().unwrap_or(Value::Nil);
                Ok(Value::Bool(l.contains(&item)))
            }
            _ => Err(rt_err(format!("Невідомий метод списку: {}", method))),
        }
    }

}

/// Число -> ціле для бітових операцій. Межі — "безпечний цілий" діапазон
/// f64 (|n| <= 2^53): поза ним подвійна точність уже не представляє кожне
/// ціле точно, тож результат був би оманливим, а не просто "великим числом".
fn as_bit_int(v: &Value) -> VR<i64> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::Num(n) if n.fract() == 0.0 && n.is_finite() && n.abs() <= 9_007_199_254_740_992.0 => Ok(*n as i64),
        Value::Num(n) => Err(rt_err(format!(
            "бітові оператори потребують цілого числа в межах ±2^53, отримано {}", n
        ))),
        other => Err(rt_err(format!("бітові оператори потребують Number, отримано {}", other))),
    }
}

/// Кількість зсуву: 0..=63 (як i64 має 64 біти; більший зсув — майже завжди
/// помилка в коді, а не задум, тому це помилка, а не мовчазне обнулення).
fn as_shift_amount(v: &Value) -> VR<u32> {
    let n = as_bit_int(v)?;
    if !(0..=63).contains(&n) {
        return Err(rt_err(format!("зсув має бути в межах 0..=63, отримано {}", n)));
    }
    Ok(n as u32)
}

/// Число -> індекс списку: тільки невід'ємне ціле (раніше `xs[-1]` мовчки давало xs[0]).
/// Клонування без виклику загального `Clone` для «легких» значень (число/булеве/nil).
#[inline(always)]
pub(crate) fn fast_clone(v: &Value) -> Value {
    match v {
        Value::Num(n) => Value::Num(*n),
        Value::Bool(b) => Value::Bool(*b),
        Value::Nil => Value::Nil,
        other => other.clone(),
    }
}

pub(crate) fn list_index(i: f64) -> VR<usize> {
    if i < 0.0 || i.fract() != 0.0 || !i.is_finite() {
        return Err(rt_err(format!("індекс списку має бути невід'ємним цілим, отримано {}", i)));
    }
    Ok(i as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::lexer::Lexer;
    use crate::parser::Parser;

    fn run(src: &str) -> Value {
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm  = VM::new(module);
        vm.run().unwrap()
    }

    /// Підказка typechecker каже «V», а в змінній лежить W: вбудований захист має відправити виклик
    /// звичайним шляхом (а не виконати чуже тіло).
    #[test]
    fn inline_guard_falls_back_to_a_real_call() {
        let src = ["struct V {", "    x: Number", "}", "struct W {", "    x: Number", "}",
            "fn V.getx(self: V) -> Number {", "    return self.x", "}",
            "fn W.getx(self: W) -> Number {", "    return self.x * 100", "}",
            "fn main() -> Number {", "    let w = W(3)", "    return w.getx()", "}"].join("\n");
        crate::typechecker::static_methods().lock().unwrap().insert((14, "getx".to_string()), Some("V".to_string()));
        match run(&src) { Value::Num(n) => assert_eq!(n, 300.0), other => panic!("{:?}", other) }
    }

    #[test]
    fn test_arithmetic() {
        let v = run("fn main() -> Number { return 2 + 3 * 4 }");
        // 2 + 12 = 14 (немає пріоритету — left-to-right без дужок)
        assert!(matches!(v, Value::Num(_)));
    }

    #[test]
    fn test_if_else() {
        let v = run(r#"
fn main() -> Number {
    if (10 > 5) {
        return 1
    } else {
        return 0
    }
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_result_ok() {
        let v = run(r#"
fn safe(x: Number) -> String {
    return Ok(x)
}
fn main() -> String {
    return safe(42)
}
"#);
        assert!(matches!(v, Value::Ok(_)));
    }

    #[test]
    fn superinstructions_keep_generic_semantics() {
        // Не-числові операнди йдуть звичайним шляхом: рядок + число, порівняння змінних у циклі.
        let v = run(r#"
fn main() -> String {
    let s = "a"
    let t = s + 1
    let i = 0
    let n = 5
    let acc = 0
    while (i < n) {
        acc = acc + i * 2
        i = i + 1
    }
    return t + "/" + acc
}
"#);
        assert_eq!(format!("{}", v), "a1/20");
    }

    #[test]
    fn superinstructions_keep_original_tail_for_jump_targets() {
        use crate::compiler::bytecode::{fuse_superinstructions, Instr};
        let mut code = vec![
            Instr::LoadLocal(0), Instr::PushNum(2.0), Instr::Lt, Instr::JumpIfFalse(9),
            Instr::PushNil, Instr::Return,
        ];
        fuse_superinstructions(&mut code);
        assert!(matches!(code[0], Instr::NumCmpJmp { .. }));
        // Хвіст на місці: перехід на індекс 1..3 виконає звичайні інструкції.
        assert!(matches!(code[1], Instr::PushNum(_)));
        assert!(matches!(code[2], Instr::Lt));
        assert!(matches!(code[3], Instr::JumpIfFalse(9)));
    }

    #[test]
    fn test_try_propagate() {
        let v = run(r#"
fn fail() -> String {
    return Err("щось пішло не так")
}
fn main() -> String {
    let r = fail()?
    return r
}
"#);
        // ? пробрасує Err, функція повертає Err
        assert!(matches!(v, Value::Err(_)));
    }

    #[test]
    fn test_while_loop() {
        let v = run(r#"
fn main() -> Number {
    let x = 0
    while (x < 5) {
        x = x + 1
    }
    return x
}
"#);
        assert_eq!(v, Value::Num(5.0));
    }

    #[test]
    fn test_spawn_join() {
        let v = run(r#"
fn work(n: Number) -> Number {
    return n + 1
}
fn main() -> Number {
    let h = spawn work(41)
    let r = h.join()
    return r
}
"#);
        assert_eq!(v, Value::Num(42.0));
    }

    #[test]
    fn test_operator_precedence() {
        assert_eq!(run("fn main() -> Number { return 2 + 3 * 4 }"), Value::Num(14.0));
        assert_eq!(run("fn main() -> Number { return (2 + 3) * 4 }"), Value::Num(20.0));
        assert_eq!(run("fn main() -> Number { return 10 - 4 - 3 }"), Value::Num(3.0));
    }

    #[test]
    fn test_for_loop_sums_list() {
        // Регресія: `for` пушив аргумент len() раніше за callee -> "Не можна викликати [..]".
        let v = run(r#"
fn sum(arr: List<Number>) -> Number {
    let t = 0
    for (n in arr) { t = t + n }
    return t
}
fn main() -> Number { return sum([10, 20, 30]) }
"#);
        assert_eq!(v, Value::Num(60.0));
    }

    #[test]
    fn test_enum_equality_and_match() {
        // Регресія: enum раніше парсився, але компілятор ігнорував Item::Enum.
        let v = run(r#"
enum Status { Active, Inactive }
fn main() -> Number {
    let s = Status.Active
    let same = s == Status.Active
    let other = s == Status.Inactive
    let r = match s { Active => 1, Inactive => 2, _ => 3 }
    if (same) { if (other) { return 100 } }
    return r
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_private_fn_parses() {
        // Регресія: `private fn` не споживав токен `fn` і давав синтаксичну помилку.
        let v = run(r#"
private fn helper(x: Number) -> Number { return x + 1 }
fn main() -> Number { return helper(41) }
"#);
        assert_eq!(v, Value::Num(42.0));
    }

    fn run_err(src: &str) -> String {
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm  = VM::new(module);
        format!("{}", vm.run().unwrap_err())
    }

    #[test]
    fn test_map_get_set_len_delete() {
        let v = run(r#"
fn main() -> Number {
    let m = {"a": 1, "b": 2}
    m["c"] = 3
    m.d = 4
    mapDelete(m, "b")
    return len(m) * 100 + m["a"] * 10 + m.d
}
"#);
        assert_eq!(v, Value::Num(3.0 * 100.0 + 10.0 + 4.0));
    }

    #[test]
    fn test_map_missing_key_is_nil_and_get_default() {
        let v = run(r#"
fn main() -> Number {
    let m = {"a": 1}
    if (mapHas(m, "zzz")) { return 0 }
    let missing = m["zzz"]
    if (missing == m["also-missing"]) { return mapGet(m, "zzz", 7) }   // обидва nil
    return 0
}
"#);
        assert_eq!(v, Value::Num(7.0));
    }

    #[test]
    fn test_map_is_reference_type() {
        // Map передається у функцію за посиланням (як struct/list).
        let v = run(r#"
fn bump(m: Map<String, Number>) -> Number {
    m["n"] = m["n"] + 1
    return 0
}
fn main() -> Number {
    let m = {"n": 1}
    bump(m)
    bump(m)
    return m["n"]
}
"#);
        assert_eq!(v, Value::Num(3.0));
    }

    #[test]
    fn test_map_insertion_order_and_for_over_keys() {
        let v = run(r#"
fn main() -> Number {
    let m = {"z": 1, "a": 2, "m": 3}
    m["a"] = 20          // існуючий ключ не змінює позицію
    let out = ""
    for (k in m) { out = out + k }
    if (out == "zam") { return m["a"] }
    return -1
}
"#);
        assert_eq!(v, Value::Num(20.0));
    }

    #[test]
    fn test_map_equality_ignores_order() {
        let v = run(r#"
fn main() -> Number {
    if ({"a": 1, "b": 2} == {"b": 2, "a": 1}) {
        if ({"a": 1} == {"a": 2}) { return 0 }
        return 1
    }
    return 0
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_map_merge_creates_new_map() {
        let v = run(r#"
fn main() -> Number {
    let a = {"x": 1}
    let b = mapMerge(a, {"x": 5, "y": 2})
    return a["x"] * 100 + b["x"] * 10 + len(b)
}
"#);
        assert_eq!(v, Value::Num(100.0 + 50.0 + 2.0));
    }

    #[test]
    fn test_map_number_keys_and_zero_normalization() {
        let v = run(r#"
fn main() -> Number {
    let m = {1: 10, 2.5: 20}
    m[0] = 5
    return m[1] + m[2.5] + m[0 - 0]
}
"#);
        assert_eq!(v, Value::Num(35.0));
    }

    #[test]
    fn test_map_bad_key_is_runtime_error() {
        let e = run_err(r#"
fn main() -> Number {
    let m = {"a": 1}
    m[[1]] = 2
    return 0
}
"#);
        assert!(e.contains("ключ Map має бути"), "{}", e);
    }

    #[test]
    fn test_json_object_is_map() {
        let v = run(r#"
fn main() -> Number {
    let r = jsonParse("{\"a\": {\"b\": [10, 20]}, \"n\": 3}")?
    return r.a.b[1] + r["n"] + len(keys(r))
}
"#);
        assert_eq!(v, Value::Num(20.0 + 3.0 + 2.0));
    }

    #[test]
    fn test_list_index_assignment_mutates_in_place() {
        // Регресія: `xs[i] = v` мовчки нічого не робив (і лишав сміття на стеку).
        let v = run(r#"
fn main() -> Number {
    let a = [1, 2, 3]
    a[0] = 9
    a[2] = a[0] + 1
    return a[0] * 100 + a[1] * 10 + a[2]
}
"#);
        assert_eq!(v, Value::Num(900.0 + 20.0 + 10.0));
        assert!(run_err("fn main() -> Number { let a = [1]\n a[5] = 1\n return 0 }").contains("поза межами"));
        assert!(run_err("fn main() -> Number { let a = [1]\n return a[0 - 1] }").contains("невід'ємним"));
    }

    #[test]
    fn test_same_collection_equality_does_not_deadlock() {
        // Регресія: `xs == xs` двічі брав один Mutex і зависав.
        let v = run(r#"
fn main() -> Number {
    let a = [1, 2]
    let m = {"k": 1}
    if (a == a) { if (m == m) { return 1 } }
    return 0
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_for_over_string_chars() {
        let v = run(r#"
fn main() -> Number {
    let n = 0
    for (c in "héy") { n = n + 1 }
    return n
}
"#);
        assert_eq!(v, Value::Num(3.0));
    }

    #[test]
    fn test_map_filter_reduce_sortby() {
        // Регресія: map/filter були оголошені як builtin, але не реалізовані.
        let v = run(r#"
fn dbl(x: Number) -> Number { return x * 2 }
fn big(x: Number) -> Bool { return x > 4 }
fn add(a: Number, b: Number) -> Number { return a + b }
fn neg(x: Number) -> Number { return 0 - x }
fn main() -> Number {
    let m = map([1, 2, 3, 4], dbl)          // [2,4,6,8]
    let f = filter(m, big)                  // [6,8]
    let r = reduce(f, add, 0)               // 14
    let s = sortBy([1, 3, 2], neg)          // [3,2,1]
    return r * 100 + s[0] * 10 + s[2]
}
"#);
        assert_eq!(v, Value::Num(1400.0 + 30.0 + 1.0));
    }

    #[test]
    fn test_higher_order_errors_are_clear() {
        let e = run_err("fn main() -> Number { return len(map([1], 5)) }");
        assert!(e.contains("має бути функцією"), "{}", e);
        let e = run_err("fn f(x: Number) -> Number { return x }\nfn main() -> Number { return len(map(7, f)) }");
        assert!(e.contains("має бути List"), "{}", e);
    }

    #[test]
    fn test_append_is_in_place_push_is_not() {
        let v = run(r#"
fn main() -> Number {
    let a = [1]
    append(a, 2)
    let b = push(a, 3)
    return len(a) * 10 + len(b)
}
"#);
        assert_eq!(v, Value::Num(23.0));
    }

    #[test]
    fn test_sort_and_slice() {
        let v = run(r#"
fn main() -> Number {
    let s = sort([3, 1, 2])
    let t = slice(s, 1)
    return s[0] * 100 + t[0] * 10 + len(t)
}
"#);
        assert_eq!(v, Value::Num(100.0 + 20.0 + 2.0));
        assert!(run_err(r#"fn main() -> Number { return len(sort([1, "a"])) }"#).contains("не можна порівняти"));
    }

    #[test]
    fn test_date_roundtrip() {
        let v = run(r#"
fn main() -> Number {
    let t = timeFromParts(2024, 2, 29, 23, 59, 58)
    let p = dateParts(t)
    return p.year * 10000 + p.month * 100 + p.day
}
"#);
        assert_eq!(v, Value::Num(20240229.0));
    }

    #[test]
    fn test_unary_binds_looser_than_postfix() {
        // Регресія: `!f(x)` парсилось як `(!f)(x)` -> "Не можна викликати false".
        let v = run(r#"
fn f(x: Number) -> Number { return x * 2 }
fn t() -> Bool { return true }
fn main() -> Number {
    let m = {"a": 5}
    let xs = [4, 8]
    if (!t()) { return 0 }
    return -f(3) + -m.a + -xs[1] + (2 - -3)     // -6 + -5 + -8 + 5 = -14
}
"#);
        assert_eq!(v, Value::Num(-14.0));
    }

    #[test]
    fn test_lambda_captures_by_value() {
        let v = run(r#"
fn main() -> Number {
    let k = 10
    let f = fn(x) => x * k
    k = 999                      // не впливає на вже створене замикання
    return f(3)
}
"#);
        assert_eq!(v, Value::Num(30.0));
    }

    #[test]
    fn test_closure_per_loop_iteration_and_currying() {
        let v = run(r#"
fn main() -> Number {
    let fs = []
    for (i in range(0, 3)) { append(fs, fn() => i * 10) }
    let curried = fn(a) => fn(b) => a * b
    let sum = reduce(map(fs, fn(f) => f()), fn(a, b) => a + b, 0)   // 0+10+20
    return sum + curried(6)(7)                                       // 30 + 42
}
"#);
        assert_eq!(v, Value::Num(72.0));
    }

    #[test]
    fn test_lambda_block_body_and_returned_closure() {
        let v = run(r#"
fn makeCounterStep(step: Number) -> Fn {
    return fn(x: Number) -> Number {
        let y = x + step
        return y * 2
    }
}
fn main() -> Number {
    let g = makeCounterStep(5)
    return g(1) + makeCounterStep(0)(10)     // 12 + 20
}
"#);
        assert_eq!(v, Value::Num(32.0));
    }

    #[test]
    fn test_lambdas_with_higher_order_and_map_methods() {
        let v = run(r#"
fn main() -> Number {
    let base = 100
    let evens = filter([1, 2, 3, 4], fn(x) => x - floor(x / 2) * 2 == 0)
    let sorted = sortBy([3, 1, 2], fn(x) => 0 - x)
    let obj = {"add": fn(a, b) => a + b + base}
    return len(evens) * 1000 + sorted[0] * 100 + obj.add(1, 2)     // 2000 + 300 + 103
}
"#);
        assert_eq!(v, Value::Num(2403.0));
    }

    #[test]
    fn test_repr_quotes_nested_strings_only() {
        let v = run(r#"fn main() -> String { return toString(["a", 1, {"k": "v\n"}]) }"#);
        assert_eq!(v, Value::Str("[\"a\", 1, {\"k\": \"v\\n\"}]".to_string()));
        assert_eq!(run(r#"fn main() -> String { return "plain" }"#), Value::Str("plain".into()));
    }

    #[test]
    fn test_regex_compile_test_find_replace() {
        let v = run(r#"
fn main() -> Number {
    let re = regex("(\\d+)-(\\d+)")?
    if (!re.test("555-1234")) { return -1 }
    let m = re.find("id 555-1234 end")
    if (m.groups[1] != "555") { return -2 }
    if (m.groups[2] != "1234") { return -3 }
    let swapped = re.replace("555-1234", "$2-$1")
    if (swapped != "1234-555") { return -4 }
    if (len(reFindAll("\\d+", "a1 b22 c333")) != 3) { return -5 }
    return 42
}
"#);
        assert_eq!(v, Value::Num(42.0));
    }

    #[test]
    fn test_regex_no_match_and_bad_pattern_are_values_not_crashes() {
        let v = run(r#"
fn main() -> Number {
    let re = regex("abc")?
    let m = re.find("xyz")
    if (typeOf(m) != "Nil") { return -1 }
    let bad = regex("(unterminated")
    return 1
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_regex_split_and_case_insensitive() {
        let v = run(r#"
fn main() -> Number {
    let parts = reSplit("\\s*,\\s*", "a, b ,c")
    if (len(parts) != 3) { return -1 }
    if (parts[1] != "b") { return -2 }
    if (!reTest("(?i)hello", "HELLO")) { return -3 }
    return 1
}
"#);
        assert_eq!(v, Value::Num(1.0));
    }

    #[test]
    fn test_bitwise_basic_ops() {
        assert_eq!(run("fn main() -> Number { return 6 & 3 }"), Value::Num(2.0));
        assert_eq!(run("fn main() -> Number { return 6 | 1 }"), Value::Num(7.0));
        assert_eq!(run("fn main() -> Number { return 6 ^ 5 }"), Value::Num(3.0));
        assert_eq!(run("fn main() -> Number { return ~0 }"), Value::Num(-1.0));
        assert_eq!(run("fn main() -> Number { return ~5 }"), Value::Num(-6.0));
        assert_eq!(run("fn main() -> Number { return 1 << 10 }"), Value::Num(1024.0));
        assert_eq!(run("fn main() -> Number { return 256 >> 4 }"), Value::Num(16.0));
    }

    #[test]
    fn test_bitwise_precedence_matches_python() {
        // `|`/`^`/`&` тісніші за порівняння, слабші за зсуви — як у Python:
        // 1 | 2 == 3  ==  (1|2) == 3  ==  true (НЕ 1 | (2==3))
        assert_eq!(run("fn main() -> Bool { return 1 | 2 == 3 }"), Value::Bool(true));
        assert_eq!(run("fn main() -> Number { return 4 & 6 | 1 }"), Value::Num(5.0)); // (4&6)|1
        assert_eq!(run("fn main() -> Number { return 2 << 1 + 1 }"), Value::Num(8.0)); // 2<<(1+1)
        assert_eq!(run("fn main() -> Number { return 1 + 2 << 1 }"), Value::Num(6.0)); // (1+2)<<1
    }

    #[test]
    fn test_nested_generics_still_parse_after_adding_shift_operator() {
        // Регресія, якої НЕ МАЄ статись: якби `>>` лексувався одним токеном,
        // `Map<String, List<Number>>` (закінчується на дві `>`) зламався б.
        let v = run(r#"
fn wrap(n: Number) -> Map<String, List<Number>> {
    return {"items": [n, n]}
}
fn main() -> Number {
    let m = wrap(7)
    return m["items"][0] + m["items"][1]
}
"#);
        assert_eq!(v, Value::Num(14.0));
    }

    #[test]
    fn test_bitwise_errors_are_clear() {
        let e = run_err(r#"fn main() -> Number { return 1.5 & 2 }"#);
        assert!(e.contains("цілого числа"), "{}", e);
        let e = run_err(r#"fn main() -> Number { return "a" | 1 }"#);
        assert!(e.contains("Number"), "{}", e);
        let e = run_err(r#"fn main() -> Number { return 1 << 64 }"#);
        assert!(e.contains("0..=63"), "{}", e);
        let e = run_err(r#"fn main() -> Number { return 1 << -1 }"#);
        assert!(e.contains("0..=63"), "{}", e);
    }

    #[test]
    fn test_deep_recursion_succeeds_with_big_stack() {
        // Регресія: раніше ЦЕ САМЕ (сума рекурсією до 100000) обвалювало
        // весь процес (`stack overflow`, SIGABRT) вже на ~2500 рівнях з
        // типовим 8 МБ стеком головного потоку. Тепер — через run_with_big_stack
        // і запас у MAX_CALL_DEPTH — має пройти без помилок.
        let src = r#"
fn sum(n: Number) -> Number {
    if (n <= 0) { return 0 }
    return n + sum(n - 1)
}
fn main() -> Number { return sum(100000) }
"#.to_string();
        let v = run_with_big_stack(move || run(&src));
        assert_eq!(v, Value::Num(5_000_050_000.0)); // 100000*100001/2
    }

    #[test]
    fn test_runaway_recursion_is_a_catchable_error_not_a_crash() {
        let src = r#"
fn infinite(n: Number) -> Number { return infinite(n) }
fn main() -> Number { return infinite(1) }
"#.to_string();
        let e = run_with_big_stack(move || run_err(&src));
        assert!(e.contains("глибину рекурсії"), "{}", e);
        // Проста (без resilience) пряма рекурсія тепер іде швидким шляхом
        // явного стека кадрів -> межа MAX_EXPLICIT_CALL_DEPTH, а не
        // MAX_CALL_DEPTH (та діє лише для resilient-функцій, див. тест нижче).
        assert!(e.contains(&MAX_EXPLICIT_CALL_DEPTH.to_string()), "{}", e);
    }

    #[test]
    fn test_bounded_recursion_inside_resilient_fn_still_works() {
        // Функції З модифікаторами стійкості навмисно НЕ йдуть швидким шляхом
        // явного стека кадрів (їхня retry/timeout-логіка зав'язана на
        // рекурсивний механізм з окремим потоком на КОЖЕН виклик — див.
        // exec_with_timeout) — цей тест лише перевіряє, що після рефакторингу
        // звичайна, НЕглибока рекурсія всередині resilient-функції й далі
        // працює коректно. Навмисно НЕ глибока: кожен рекурсивний виклик такої
        // функції реально створює новий потік ОС (окреме, вже наявне
        // архітектурне обмеження, не виправлене сьогодні), тож перевірка
        // СПРАВЖНЬОЇ глибокої/нескінченної рекурсії тут створила б тисячі
        // реальних потоків — повільно й по суті тестувало б інше.
        let src = r#"
resilient fn countdown(n: Number) -> Number
    deadline(5s)
{
    if (n <= 0) { return 0 }
    return 1 + countdown(n - 1)
}
fn main() -> Number { return countdown(20) }
"#.to_string();
        let v = run_with_big_stack(move || run(&src));
        assert_eq!(v, Value::Num(20.0));
    }

    #[test]
    fn test_mutual_recursion_also_counts_toward_the_same_depth_limit() {
        let src = r#"
fn isEven(n: Number) -> Bool {
    if (n == 0) { return true }
    return isOdd(n - 1)
}
fn isOdd(n: Number) -> Bool {
    if (n == 0) { return false }
    return isEven(n - 1)
}
fn main() -> Bool { return isEven(50000) }
"#.to_string();
        let v = run_with_big_stack(move || {
            let tokens  = Lexer::new(&src).tokenize().unwrap();
            let program = Parser::new(tokens).parse_program().unwrap();
            let module  = Compiler::new().compile_program(&program).unwrap();
            VM::new(module).run().unwrap()
        });
        assert_eq!(v, Value::Bool(true));
    }

    #[test]
    fn test_process_keeps_working_normally_after_a_depth_limit_error() {
        // Найважливіша властивість: помилка глибини рекурсії — ЗВИЧАЙНА
        // помилка виконання, не крах процесу. Той самий виклик VM::run()
        // після неї продовжує працювати як зазвичай.
        let src1 = "fn f(n: Number) -> Number { return f(n) }\nfn main() -> Number { return f(1) }".to_string();
        let src2 = "fn main() -> Number { return 2 + 2 }".to_string();
        let (e, ok) = run_with_big_stack(move || (run_err(&src1), run(&src2)));
        assert!(e.contains("глибину рекурсії"));
        assert_eq!(ok, Value::Num(4.0));
    }

    #[test]
    fn test_deep_recursion_through_struct_method_uses_explicit_stack() {
        // CallMethod на struct теж має йти швидким шляхом (явний стек), не
        // лише звичайні Instr::Call — інакше глибока рекурсія через метод
        // (дуже поширений патерн: обхід дерева/списку через self-методи)
        // і далі впиралась би у старий, набагато менший ліміт.
        let src = r#"
struct Counter { n: Number }
fn Counter.sumDown(self: Counter) -> Number {
    if (self.n <= 0) { return 0 }
    let next = Counter(self.n - 1)
    return self.n + next.sumDown()
}
fn main() -> Number {
    let c = Counter(50000)
    return c.sumDown()
}
"#.to_string();
        let v = run_with_big_stack(move || run(&src));
        assert_eq!(v, Value::Num(50000.0 * 50001.0 / 2.0));
    }

    #[test]
    fn test_closures_still_capture_correctly_through_explicit_stack() {
        // Лямбди компілюються в окремі синтетичні функції (__lambda_N) і
        // йдуть через той самий Instr::Call fast-path — захоплені значення
        // мають лишатись коректними при глибокій рекурсії довкола них.
        let src = r#"
fn applyN(f: Fn(Number) -> Number, x: Number, n: Number) -> Number {
    if (n <= 0) { return x }
    return applyN(f, f(x), n - 1)
}
fn main() -> Number {
    let factor = 2
    let double = fn(x) => x * factor
    return applyN(double, 1, 20)   // 2^20
}
"#.to_string();
        let v = run_with_big_stack(move || run(&src));
        assert_eq!(v, Value::Num(1048576.0));
    }


    #[test]
    fn test_spawned_tasks_run_concurrently_not_sequentially() {
        // П'ять задач по 200 мс мають перекриватись (≈200 мс загалом), а не йти
        // послідовно (≥1000 мс) — доказ, що sleep більше не блокує планувальник.
        // Межі навмисно широкі (700 мс): навантажені CI-runner'и (macOS, Windows)
        // з паралельними тестами легко додають сотні мілісекунд — тест має ловити
        // різницю в ПОРЯДОК (послідовно vs паралельно), а не міряти точність таймера.
        let src = r#"
fn nap(n: Number) -> Number {
    sleep(200)
    return n
}
fn main() -> Number {
    let a = spawn nap(1)
    let b = spawn nap(2)
    let c = spawn nap(3)
    let d = spawn nap(4)
    let e = spawn nap(5)
    return a.join() + b.join() + c.join() + d.join() + e.join()
}
"#;
        let start = std::time::Instant::now();
        let v = run(src);
        let elapsed = start.elapsed();
        assert_eq!(v, Value::Num(15.0));
        assert!(elapsed.as_millis() < 700, "задачі йшли послідовно: {:?}", elapsed);
        assert!(elapsed.as_millis() >= 190, "sleep не спрацював: {:?}", elapsed);
    }

    #[test]
    fn test_tasks_wake_in_deadline_order_not_spawn_order() {
        let v = run(r#"
fn tell(log: List<String>, name: String, ms: Number) -> Number {
    sleep(ms)
    append(log, name)
    return 0
}
fn main() -> String {
    let log = []
    let a = spawn tell(log, "a", 400)
    let b = spawn tell(log, "b", 50)
    let c = spawn tell(log, "c", 200)
    a.join()
    b.join()
    c.join()
    return strJoin(",", log)
}
"#);
        assert_eq!(v, Value::Str("b,c,a".into()));
    }

    #[test]
    fn test_nested_spawn_join_and_isdone() {
        let v = run(r#"
fn leaf(n: Number) -> Number { return n * 2 }
fn parent(n: Number) -> Number {
    let x = spawn leaf(n)
    let y = spawn leaf(n + 1)
    return x.join() + y.join()
}
fn main() -> Number {
    let p = spawn parent(5)
    let r = p.join()
    if (p.isDone()) { return r }
    return -1
}
"#);
        assert_eq!(v, Value::Num(22.0));
    }

    #[test]
    fn test_join_timeout_returns_err_and_main_continues() {
        let v = run(r#"
fn slow() -> Number {
    sleep(1000)
    return 1
}
fn main() -> String {
    let h = spawn slow()
    return toString(h.join(0.05))
}
"#);
        assert_eq!(v, Value::Str("Err(\"timeout\")".into()));
    }

    #[test]
    fn test_error_inside_task_is_delivered_to_join_not_a_crash() {
        let v = run(r#"
fn boom() -> Number { return toNumber("не число") }
fn main() -> Bool {
    let h = spawn boom()
    let r = h.join()
    return typeOf(r) == "Result"
}
"#);
        assert_eq!(v, Value::Bool(true));
    }

    #[test]
    fn test_many_concurrent_tasks_scale_linearly() {
        // Раніше планувальник сканував усі задачі на кожен крок (O(n²)); тепер
        // черга готових + купа таймерів. 20 000 сплячих задач мають завершитись
        // за долі секунди, не хвилини.
        let src = r#"
fn leaf(n: Number) -> Number {
    sleep(20)
    return n
}
fn main() -> Number {
    let hs = []
    for (i in range(0, 20000)) { append(hs, spawn leaf(1)) }
    let t = 0
    for (h in hs) { t = t + h.join() }
    return t
}
"#;
        let start = std::time::Instant::now();
        let v = run(src);
        assert_eq!(v, Value::Num(20000.0));
        assert!(start.elapsed().as_secs() < 5, "планувальник повільний: {:?}", start.elapsed());
    }

    #[test]
    fn test_stale_spawn_handle_is_an_error_not_a_panic() {
        // Хендл з ІНШОГО VM (як у REPL, де кожен рядок — новий VM) не має
        // вішати панікою на виході за межі `tasks`.
        let tokens  = Lexer::new("fn main() -> Number { return 0 }").tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm = VM::new(module);
        vm.run().unwrap();
        let src = "fn use(h: Number) -> Number { return h.join() }\nfn main() -> Number { return 0 }";
        let _ = src; // сам кейс перевіряється нижче через пряме значення
        let tokens  = Lexer::new("fn f(h: Number) -> Number { return h.join() }").tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm2 = VM::new(module);
        let r = vm2.call_fn("f", vec![Value::Spawn(SpawnHandle::detached(999))]);
        assert!(r.is_err(), "очікувалась помилка, а не Ok: {:?}", r);
    }

    /// Локальний HTTP-сервер для тестів: кожне з'єднання — окремий потік,
    /// відповідає "ok:<шлях>" після затримки `delay_ms`. Повертає порт.
    fn start_slow_server(delay_ms: u64) -> u16 {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut stream = match conn { Ok(s) => s, Err(_) => continue };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    std::thread::sleep(std::time::Duration::from_millis(delay_ms));
                    let body = format!("ok:{}", path);
                    let _ = write!(stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(), body);
                });
            }
        });
        port
    }

    #[test]
    fn test_http_requests_overlap_instead_of_blocking_each_other() {
        // 8 запитів по 300 мс: блокуюче виконання дало б ≥2400 мс, неблокуюче — ≈300.
        let port = start_slow_server(300);
        let src = format!(r#"
fn fetch(i: Number) -> String {{
    let r = httpGet("http://127.0.0.1:{}/r" + toString(i))?
    return r.body
}}
fn main() -> String {{
    let hs = []
    for (i in range(0, 8)) {{ append(hs, spawn fetch(i)) }}
    let out = []
    for (h in hs) {{ append(out, h.join()) }}
    return strJoin(",", out)
}}
"#, port);
        let start = std::time::Instant::now();
        let v = run(&src);
        let elapsed = start.elapsed();
        assert_eq!(v, Value::Str("ok:/r0,ok:/r1,ok:/r2,ok:/r3,ok:/r4,ok:/r5,ok:/r6,ok:/r7".into()));
        assert!(elapsed.as_millis() < 1500, "запити йшли послідовно: {:?}", elapsed);
    }

    #[test]
    fn test_http_does_not_block_other_tasks_from_running() {
        // Поки одна задача чекає повільний сервер (1500 мс), інша має встигнути
        // виконати кілька sleep(30) — тобто планувальник НЕ заблокований мережею.
        // Запас >10× (було 400 мс проти 250 — на навантаженому macOS-runner'і
        // sleep'и розтягувались понад 400 мс і тест хибно падав).
        let port = start_slow_server(1500);
        let src = format!(r#"
fn slowFetch() -> Number {{
    let r = httpGet("http://127.0.0.1:{}/x")?
    return 1
}}
fn ticker() -> Number {{
    let ticks = 0
    while (ticks < 5) {{
        sleep(30)
        ticks = ticks + 1
    }}
    return ticks
}}
fn main() -> Number {{
    let f = spawn slowFetch()
    let t = spawn ticker()
    let ticks = t.join()
    let tickerDoneBeforeFetch = !f.isDone()
    f.join()
    if (tickerDoneBeforeFetch) {{ return ticks }}
    return -1
}}
"#, port);
        assert_eq!(run(&src), Value::Num(5.0));
    }

    #[test]
    fn test_http_queue_handles_more_requests_than_worker_slots() {
        // Більше запитів, ніж MAX_IN_FLIGHT_IO одночасно: надлишок має чекати в
        // черзі й усе одно завершитись, а не створити тисячі потоків чи загубитись.
        let port = start_slow_server(30);
        let n = MAX_IN_FLIGHT_IO + 44;
        let src = format!(r#"
fn fetch(i: Number) -> Number {{
    let r = httpGet("http://127.0.0.1:{}/q")?
    return r.status
}}
fn main() -> Number {{
    let hs = []
    for (i in range(0, {})) {{ append(hs, spawn fetch(i)) }}
    let ok = 0
    for (h in hs) {{ if (h.join() == 200) {{ ok = ok + 1 }} }}
    return ok
}}
"#, port, n);
        assert_eq!(run(&src), Value::Num(n as f64));
    }

    #[test]
    fn test_http_connection_error_is_a_result_err_not_a_crash() {
        let v = run(r#"
fn main() -> String {
    let r = httpGet("http://127.0.0.1:1/nothing")
    return typeOf(r)
}
"#);
        assert_eq!(v, Value::Str("Result".into()));
    }

    #[test]
    fn test_printing_and_json_of_cyclic_structures_do_not_crash() {
        // Регресія: друк/JSON структури з циклом (`a.next = b; b.prev = a`)
        // рекурсував без кінця й валив ВЕСЬ процес `stack overflow`-ом.
        let v = run(r#"
fn main() -> String {
    let a = {"v": 1, "t": "a"}
    let b = {"v": 2, "t": "b"}
    a["next"] = b
    b["prev"] = a
    let xs = [1, "x"]
    append(xs, xs)
    return toString(a) + " | " + toString(xs) + " | " + jsonStringify(a)
}
"#);
        let text = match v { Value::Str(s) => s, other => panic!("очікувався рядок, отримано {:?}", other) };
        assert!(text.contains("<цикл>"), "{}", text);
        assert!(text.contains("\"prev\":null"), "JSON циклу має давати null: {}", text);
    }

    // --- Тести швидких шляхів виклику (CallGlobal / take_args / методи struct) ---

    fn run_num(src: &str) -> f64 {
        match run(src) {
            Value::Num(n) => n,
            other => panic!("очікувалось число, отримано {:?}", other),
        }
    }

    #[test]
    fn test_call_global_arg_order() {
        // перший аргумент має потрапити в перший слот
        let n = run_num("fn sub(a: Number, b: Number) -> Number { return a - b }\nfn main() -> Number { return sub(10, 3) }");
        assert_eq!(n, 7.0);
    }

    #[test]
    fn test_call_global_recursion() {
        let n = run_num("fn fib(n: Number) -> Number { if (n < 2) { return n } return fib(n - 1) + fib(n - 2) }\nfn main() -> Number { return fib(15) }");
        assert_eq!(n, 610.0);
    }

    #[test]
    fn test_call_global_builtin() {
        let n = run_num("fn main() -> Number { return abs(0 - 5) + floor(2.7) }");
        assert_eq!(n, 7.0);
    }

    #[test]
    fn test_call_global_user_fn_shadows_builtin() {
        // користувацька функція має пріоритет над вбудованою (як і в LoadGlobal)
        let n = run_num("fn abs(x: Number) -> Number { return 42 }\nfn main() -> Number { return abs(1) }");
        assert_eq!(n, 42.0);
    }

    #[test]
    fn test_call_global_unknown_name_is_error() {
        let tokens  = Lexer::new("fn main() -> Number { return nope(1) }").tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm  = VM::new(module);
        assert!(vm.run().is_err());
    }

    #[test]
    fn test_struct_method_with_args_and_mutation() {
        let src = "struct Counter {\n    n: Number\n}\n\
                   fn Counter.add(self: Counter, d: Number) -> Number {\n    self.n = self.n + d\n    return self.n\n}\n\
                   fn main() -> Number {\n    let c = Counter(1)\n    c.add(5)\n    return c.add(10)\n}";
        assert_eq!(run_num(src), 16.0);
    }

    #[test]
    fn test_find_fn_index_survives_functions_pushed_after_build() {
        // REPL додає функції в `module.functions` напряму — індекс-підказка про них
        // не знає, тож пошук має впасти назад на лінійний (і знайти їх).
        let tokens  = Lexer::new("fn a() -> Number { return 1 }").tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let mut module = Compiler::new().compile_program(&program).unwrap();
        let extra = {
            let t = Lexer::new("fn b() -> Number { return 2 }").tokenize().unwrap();
            let p = Parser::new(t).parse_program().unwrap();
            Compiler::new().compile_program(&p).unwrap().functions[0].clone()
        };
        module.functions.push(extra);
        assert!(module.find_fn("a").is_some());
        assert!(module.find_fn("b").is_some());
        assert!(module.find_fn("c").is_none());
        assert_eq!(module.find_fn_index("b"), Some(1));
    }

    // --- HTTP-сервер (serve / stopServer) ---

    fn free_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    }

    /// Мінімальний HTTP-клієнт для тестів: чекає (до 5 с), поки сервер почне слухати.
    fn http_raw(port: u16, request: &str) -> String {
        use std::io::{Read, Write};
        let mut stream = None;
        for _ in 0..250 {
            match std::net::TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => { stream = Some(s); break; }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        let mut s = stream.expect("сервер не почав слухати за 5 с");
        s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        // Клієнт читає до ЗАКРИТТЯ з'єднання, тож мусить про це попросити (`Connection: close`):
        // сервер за HTTP/1.1 тримає з'єднання відкритим (keep-alive).
        let request = if request.to_ascii_lowercase().contains("\r\nconnection:") { request.to_string() }
                      else { request.replacen("\r\n\r\n", "\r\nConnection: close\r\n\r\n", 1) };
        s.write_all(request.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out
    }

    #[test]
    fn test_http_server_roundtrip_query_body_headers_and_stop() {
        let port = free_port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    if (req.path == "/stop") {{
        stopServer()
        return {{"status": 200, "body": "bye"}}
    }}
    if (req.method == "POST") {{
        return {{"status": 201, "body": "got:" + req.body, "headers": {{"X-Test": "yes"}}}}
    }}
    return {{"status": 200, "body": "hello " + req.method + " " + req.path + " q=" + req.query["x"]}}
}}
fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1")
    return 0
}}
"#, port = port);
        let client = std::thread::spawn(move || {
            let a = http_raw(port, "GET /hello?x=1 HTTP/1.1\r\nHost: t\r\n\r\n");
            let b = http_raw(port, "POST /p HTTP/1.1\r\nHost: t\r\nContent-Length: 3\r\n\r\nabc");
            let c = http_raw(port, "GET /stop HTTP/1.1\r\nHost: t\r\n\r\n");
            (a, b, c)
        });
        let result = run(&src);
        let (a, b, c) = client.join().unwrap();
        assert!(matches!(result, Value::Num(n) if n == 0.0), "main має повернути 0 після stopServer, отримано {:?}", result);
        assert!(a.starts_with("HTTP/1.1 200 OK\r\n"), "{}", a);
        assert!(a.ends_with("hello GET /hello q=1"), "{}", a);
        assert!(b.starts_with("HTTP/1.1 201 Created\r\n"), "{}", b);
        assert!(b.contains("X-Test: yes\r\n"), "{}", b);
        assert!(b.ends_with("got:abc"), "{}", b);
        assert!(c.ends_with("bye"), "{}", c);
    }

    #[test]
    fn test_http_server_handles_requests_concurrently() {
        let port = free_port();
        let src = format!(r#"
fn slow(req: Map) -> Map {{
    if (req.path == "/stop") {{
        stopServer()
        return {{"body": "bye"}}
    }}
    if (req.path == "/ping") {{
        return {{"body": "pong"}}
    }}
    sleep(400)
    return {{"body": "done " + req.path}}
}}
fn main() -> Number {{
    let r = serve({port}, slow, "127.0.0.1")
    return 0
}}
"#, port = port);
        let client = std::thread::spawn(move || {
            // Спершу дочекаємось, поки сервер справді готовий (на завантаженій машині старт
            // VM і прив'язка порту можуть тривати сотні мс) — і лише тоді запускаємо секундомір.
            let ready = http_raw(port, "GET /ping HTTP/1.1\r\nHost: t\r\n\r\n");
            assert!(ready.ends_with("pong"), "{}", ready);
            let start = std::time::Instant::now();
            let handles: Vec<_> = (0..5).map(|i| {
                std::thread::spawn(move || http_raw(port, &format!("GET /r{} HTTP/1.1\r\nHost: t\r\n\r\n", i)))
            }).collect();
            let outs: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
            let elapsed = start.elapsed();
            let stop = http_raw(port, "GET /stop HTTP/1.1\r\nHost: t\r\n\r\n");
            (outs, elapsed, stop)
        });
        run(&src);
        let (outs, elapsed, stop) = client.join().unwrap();
        for (i, o) in outs.iter().enumerate() {
            assert!(o.ends_with(&format!("done /r{}", i)), "{}", o);
        }
        assert!(stop.ends_with("bye"));
        // 5 запитів по 400 мс послідовно = 2000 мс; кооперативно — близько 400 мс.
        // Поріг 1500 мс залишає великий запас на навантажену машину, але все ще
        // чітко відрізняє паралельне виконання від послідовного.
        assert!(elapsed < std::time::Duration::from_millis(1500), "запити виконувались не одночасно: {:?}", elapsed);
    }

    #[test]
    fn test_http_server_handler_error_is_500_and_server_keeps_working() {
        let port = free_port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    if (req.path == "/stop") {{
        stopServer()
        return {{"body": "bye"}}
    }}
    if (req.path == "/boom") {{
        let z = 0
        return {{"body": toString(1 / z)}}
    }}
    return {{"body": "ok"}}
}}
fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1")
    return 0
}}
"#, port = port);
        let client = std::thread::spawn(move || {
            let a = http_raw(port, "GET /boom HTTP/1.1\r\nHost: t\r\n\r\n");
            let b = http_raw(port, "GET /fine HTTP/1.1\r\nHost: t\r\n\r\n");
            let bad = http_raw(port, "NOT A REQUEST\r\n\r\n");
            let c = http_raw(port, "GET /stop HTTP/1.1\r\nHost: t\r\n\r\n");
            (a, b, bad, c)
        });
        run(&src);
        let (a, b, bad, c) = client.join().unwrap();
        assert!(a.starts_with("HTTP/1.1 500 Internal Server Error\r\n"), "{}", a);
        // деталі помилки не розкриваються клієнтові
        assert!(!a.contains("нуль"), "{}", a);
        assert!(b.ends_with("ok"), "{}", b);
        assert!(bad.starts_with("HTTP/1.1 400 Bad Request\r\n"), "{}", bad);
        assert!(c.ends_with("bye"), "{}", c);
    }

    #[test]
    fn test_serve_reports_port_in_use_as_err_value() {
        // Порт зайнятий — serve повертає Err(текст), а не валить програму.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    return {{"body": "x"}}
}}
fn main() -> String {{
    let r = serve({port}, handle, "127.0.0.1")
    let kind = match r {{
        Ok(v) => "ok",
        Err(e) => "err"
    }}
    return kind
}}
"#, port = port);
        match run(&src) {
            Value::Str(s) => assert_eq!(s, "err"),
            other => panic!("очікувався рядок, отримано {:?}", other),
        }
        drop(l);
    }

    // --- Кооперативний deadline/timeout (без потоків ОС) ---

    fn timed<F: FnOnce() -> Value + Send + 'static>(f: F) -> (Value, std::time::Duration) {
        let start = std::time::Instant::now();
        let v = run_with_big_stack(f);
        (v, start.elapsed())
    }

    fn expect_timeout(v: Value) {
        match v {
            Value::Str(s) => assert!(s.starts_with("err:") && s.contains("timeout"), "{}", s),
            other => panic!("очікувався timeout, отримано {:?}", other),
        }
    }

    #[test]
    fn test_deadline_interrupts_an_infinite_loop() {
        let src = r#"
resilient fn spin() -> Number
    deadline(200ms)
{
    let i = 0
    while (true) { i = i + 1 }
    return i
}
fn main() -> String {
    let r = spin()
    return match r {
        Ok(v) => "ok",
        Err(e) => "err:" + toString(e)
    }
}
"#.to_string();
        let (v, took) = timed(move || run(&src));
        expect_timeout(v);
        assert!(took < std::time::Duration::from_secs(5), "цикл не перервано вчасно: {:?}", took);
    }

    #[test]
    fn test_deadline_wakes_a_sleeping_function() {
        let src = r#"
resilient fn slow() -> Number
    deadline(200ms)
{
    sleep(5000)
    return 1
}
fn main() -> String {
    let r = slow()
    return match r {
        Ok(v) => "ok",
        Err(e) => "err:" + toString(e)
    }
}
"#.to_string();
        let (v, took) = timed(move || run(&src));
        expect_timeout(v);
        // має прокинутись о дедлайні (~200 мс), а не після 5 с сну
        assert!(took < std::time::Duration::from_secs(3), "{:?}", took);
    }

    #[test]
    fn test_deadline_interrupts_heavy_recursion() {
        let src = r#"
fn fib(n: Number) -> Number {
    if (n < 2) { return n }
    return fib(n - 1) + fib(n - 2)
}
resilient fn heavy() -> Number
    deadline(200ms)
{
    return fib(40)
}
fn main() -> String {
    let r = heavy()
    return match r {
        Ok(v) => "ok",
        Err(e) => "err:" + toString(e)
    }
}
"#.to_string();
        let (v, took) = timed(move || run(&src));
        expect_timeout(v);
        assert!(took < std::time::Duration::from_secs(5), "{:?}", took);
    }

    #[test]
    fn test_fast_function_with_deadline_still_returns_normally() {
        let src = r#"
resilient fn quick() -> Number
    deadline(5s)
{
    return 7
}
fn main() -> Number { return quick() }
"#.to_string();
        let (v, _) = timed(move || run(&src));
        assert_eq!(v, Value::Num(7.0));
    }

    #[test]
    fn test_timed_out_function_does_not_keep_running_in_background() {
        // Старий timeout залишав потік жити далі: функція продовжувала б працювати
        // й після помилки "timeout". Тепер вона зупиняється повністю.
        let src = r#"
resilient fn work(log: List<Number>) -> Number
    deadline(200ms)
{
    while (true) { append(log, 1) }
    return 0
}
fn main() -> Number {
    let log = []
    let r = work(log)
    let n1 = len(log)
    sleep(300)
    let n2 = len(log)
    return n2 - n1
}
"#.to_string();
        let (v, _) = timed(move || run(&src));
        assert_eq!(v, Value::Num(0.0), "функція після таймауту продовжила працювати у фоні");
    }

    #[test]
    fn test_nested_deadline_cannot_outlive_the_outer_one() {
        let src = r#"
resilient fn inner() -> Number
    deadline(10s)
{
    sleep(5000)
    return 1
}
resilient fn outer() -> Number
    deadline(200ms)
{
    let r = inner()
    return 2
}
fn main() -> Number { return outer() }
"#.to_string();
        let (v, took) = timed(move || run(&src));
        assert_eq!(v, Value::Num(2.0));
        assert!(took < std::time::Duration::from_secs(3), "внутрішній дедлайн не успадкував зовнішній: {:?}", took);
    }

    #[test]
    fn test_runaway_recursion_through_resilient_fn_is_a_catchable_error() {
        // Раніше кожен виклик resilient-функції створював потік ОС, і така рекурсія
        // вичерпувала потоки (тест на це видалено). Тепер — межа явного стека кадрів (MAX_EXPLICIT_CALL_DEPTH).
        let src = r#"
resilient fn infinite(n: Number) -> Number
    deadline(5s)
{
    return infinite(n + 1)
}
fn main() -> Number { return infinite(1) }
"#.to_string();
        let e = run_with_big_stack(move || run_err(&src));
        assert!(e.contains("глибину рекурсії"), "{}", e);
        assert!(e.contains(&MAX_EXPLICIT_CALL_DEPTH.to_string()), "{}", e);
    }

    #[test]
    fn test_callback_tasks_do_not_accumulate() {
        // Кожен виклик колбеку (`map`) створює внутрішню задачу; їхні слоти мають
        // повторно використовуватись, інакше довгоживучий сервер ріс би в пам'яті.
        let src = r#"
fn inc(x: Number) -> Number { return x + 1 }
fn main() -> Number {
    let xs = []
    let i = 0
    while (i < 2000) {
        append(xs, i)
        i = i + 1
    }
    let ys = map(xs, inc)
    return len(ys)
}
"#;
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm  = VM::new(module);
        let r = vm.run().unwrap();
        assert_eq!(r, Value::Num(2000.0));
        assert!(vm.tasks.len() < 50, "слоти задач не використовуються повторно: {}", vm.tasks.len());
    }

    #[test]
    fn test_numeric_fast_paths_compute_correctly() {
        // Усі змінені швидкі шляхи: +, -, *, <, >, <=, >=, умови, перезапис змінної,
        // а також повільний шлях для рядків (він має працювати як і раніше).
        let src = r#"
fn main() -> Number {
    let a = 7
    let b = a * 3 - 4 + 2
    let lt = b < 20
    let gt = b > 19
    let le = b <= 19
    let ge = b >= 20
    let n = 0
    if (lt) { n = n + 1 }
    if (gt) { n = n + 10 }
    if (le) { n = n + 100 }
    if (ge) { n = n + 1000 }
    let s = "x"
    s = s + "y"
    if (s == "xy") { n = n + 5 }
    let xs = [1, 2]
    xs = [3]
    if (len(xs) == 1) { n = n + 20 }
    return n
}
"#;
        // b = 19: lt(+1) ok, gt(+10) no, le(+100) ok, ge(+1000) no, строка(+5), список(+20)
        assert_eq!(run_num(src), 126.0);
    }

    // --- Graceful shutdown ---

    fn compile_vm(src: &str) -> VM {
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        VM::new(module)
    }

    #[test]
    fn test_shutdown_signal_drains_inflight_requests_then_serve_returns() {
        let port = free_port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    if (req.path == "/ping") {{
        return {{"body": "pong"}}
    }}
    sleep(800)
    return {{"body": "finished " + req.path}}
}}
fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1")
    return 7
}}
"#, port = port);
        let mut vm = compile_vm(&src);
        let tx = vm.io_tx.clone();
        let client = std::thread::spawn(move || {
            let ready = http_raw(port, "GET /ping HTTP/1.1\r\nHost: t\r\n\r\n");
            assert!(ready.ends_with("pong"), "{}", ready);
            let slow = std::thread::spawn(move || http_raw(port, "GET /slow HTTP/1.1\r\nHost: t\r\n\r\n"));
            std::thread::sleep(std::time::Duration::from_millis(300)); // запит уже виконується в обробнику
            tx.send(SchedEvent::Shutdown).unwrap(); // те саме, що SIGTERM
            slow.join().unwrap()
        });
        let result = vm.run().unwrap();
        let slow_response = client.join().unwrap();
        // запит, що виконувався у момент сигналу, ДОВЕДЕНО до кінця (а не обірвано)...
        assert!(slow_response.starts_with("HTTP/1.1 200 OK\r\n"), "{}", slow_response);
        assert!(slow_response.ends_with("finished /slow"), "{}", slow_response);
        // ...а після цього serve повернувся, і main пішла далі
        assert_eq!(result, Value::Num(7.0));
    }

    #[test]
    fn test_shutdown_grace_expiry_aborts_stuck_requests_with_503() {
        let port = free_port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    if (req.path == "/ping") {{
        return {{"body": "pong"}}
    }}
    sleep(30000)
    return {{"body": "never"}}
}}
fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1")
    return 7
}}
"#, port = port);
        let mut vm = compile_vm(&src);
        vm.shutdown_grace = std::time::Duration::from_millis(400);
        let tx = vm.io_tx.clone();
        let client = std::thread::spawn(move || {
            let ready = http_raw(port, "GET /ping HTTP/1.1\r\nHost: t\r\n\r\n");
            assert!(ready.ends_with("pong"), "{}", ready);
            let stuck = std::thread::spawn(move || http_raw(port, "GET /stuck HTTP/1.1\r\nHost: t\r\n\r\n"));
            std::thread::sleep(std::time::Duration::from_millis(300));
            tx.send(SchedEvent::Shutdown).unwrap();
            stuck.join().unwrap()
        });
        let started = std::time::Instant::now();
        let result = vm.run().unwrap();
        let elapsed = started.elapsed();
        let stuck_response = client.join().unwrap();
        // завислий запит не тримає зупинку: після grace (400 мс) його обірвано з 503
        assert!(stuck_response.starts_with("HTTP/1.1 503"), "{}", stuck_response);
        assert!(elapsed < std::time::Duration::from_secs(10), "зупинка зависла на {:?}", elapsed);
        assert_eq!(result, Value::Num(7.0));
    }

    // --- Логи й метрики ---

    #[test]
    fn test_metric_builtins_accumulate_and_render() {
        // Реєстр метрик глобальний для процесу, тож ім'я унікальне для цього тесту.
        let src = r#"
fn main() -> String {
    metricInc("vm_test_jobs")
    metricInc("vm_test_jobs")
    metricAdd("vm_test_jobs", 5)
    return metrics()
}
"#;
        match run(src) {
            Value::Str(text) => {
                assert!(text.contains("# TYPE vm_test_jobs counter\nvm_test_jobs 7\n"), "{}", text);
                assert!(text.contains("# TYPE oberih_http_requests_total counter"), "{}", text);
            }
            other => panic!("очікувався рядок, отримано {:?}", other),
        }
    }

    #[test]
    fn test_metric_builtins_reject_bad_names_and_values() {
        assert!(run_err("fn main() -> Number { metricInc(\"bad name\")\n return 0 }").contains("некоректне ім'я метрики"));
        assert!(run_err("fn main() -> Number { metricAdd(\"vm_test_neg\", 0 - 1)\n return 0 }").contains("невід'ємним"));
        assert!(run_err("fn main() -> Number { metricInc(\"oberih_custom\")\n return 0 }").contains("зарезервовано"));
    }

    #[test]
    fn test_log_builtins_work_and_validate_arguments() {
        let ok = r#"
fn main() -> Number {
    logInfo("тест логу", {"user": "ann", "n": 3})
    logWarn("без полів")
    logError("помилка", {"code": 500})
    logDebug("за замовчуванням приховано")
    log("info", "через log", {"k": "v"})
    return 1
}
"#;
        assert_eq!(run_num(ok), 1.0);
        assert!(run_err("fn main() -> Number { log(\"loud\", \"x\")\n return 0 }").contains("невідомий рівень"));
        assert!(run_err("fn main() -> Number { logInfo(\"x\", 5)\n return 0 }").contains("поля логу мають бути Map"));
    }

    /// Значення серії у виводі Prometheus (0, якщо серії ще немає).
    fn metric_value(text: &str, series: &str) -> f64 {
        let prefix = format!("{} ", series);
        text.lines()
            .find(|l| l.starts_with(&prefix))
            .and_then(|l| l[prefix.len()..].trim().parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    #[test]
    fn test_server_exports_request_metrics_end_to_end() {
        let port = free_port();
        let src = format!(r#"
fn handle(req: Map) -> Map {{
    if (req.path == "/stop") {{
        stopServer()
        return {{"body": "bye"}}
    }}
    if (req.path == "/metrics") {{
        return {{"body": metrics()}}
    }}
    if (req.path == "/boom") {{
        let z = 0
        return {{"body": toString(1 / z)}}
    }}
    return {{"body": "ok"}}
}}
fn main() -> Number {{
    let r = serve({port}, handle, "127.0.0.1")
    return 0
}}
"#, port = port);
        let client = std::thread::spawn(move || {
            let metrics_req = "GET /metrics HTTP/1.1\r\nHost: t\r\n\r\n";
            let before = http_raw(port, metrics_req);
            for _ in 0..3 {
                http_raw(port, "GET /hello HTTP/1.1\r\nHost: t\r\n\r\n");
            }
            http_raw(port, "GET /boom HTTP/1.1\r\nHost: t\r\n\r\n");
            http_raw(port, "NOT A REQUEST\r\n\r\n");
            let after = http_raw(port, metrics_req);
            http_raw(port, "GET /stop HTTP/1.1\r\nHost: t\r\n\r\n");
            (before, after)
        });
        run(&src);
        let (before, after) = client.join().unwrap();
        // Реєстр глобальний (інші тести теж роблять запити), тож перевіряємо ПРИРІСТ: він
        // має бути щонайменше таким, як наш власний трафік.
        let get200 = "oberih_http_requests_total{method=\"GET\",status=\"200\"}";
        let get500 = "oberih_http_requests_total{method=\"GET\",status=\"500\"}";
        let rej400 = "oberih_http_rejected_total{status=\"400\"}";
        let count  = "oberih_http_request_duration_seconds_count";
        assert!(metric_value(&after, get200) >= metric_value(&before, get200) + 3.0, "{}", after);
        assert!(metric_value(&after, get500) >= metric_value(&before, get500) + 1.0, "{}", after);
        assert!(metric_value(&after, rej400) >= metric_value(&before, rej400) + 1.0, "{}", after);
        assert!(metric_value(&after, count)  >= metric_value(&before, count)  + 4.0, "{}", after);
        // гістограма й gauge присутні
        assert!(after.contains("oberih_http_request_duration_seconds_bucket{le=\"+Inf\"}"), "{}", after);
        assert!(after.contains("oberih_http_in_flight_requests "), "{}", after);
    }

    // ----- Блоки в гілках match / if-виразу (раніше всі інструкції, крім останньої, губились) -----

    fn num(v: Value) -> f64 { match v { Value::Num(n) => n, other => panic!("очікувалось число, отримано {:?}", other) } }

    #[test]
    fn match_arm_block_runs_all_statements() {
        // `let` і присвоєння в гілці раніше мовчки відкидались: результат був 20, а не 25.
        let r = run("fn main() -> Number {\n    let total = 0\n    let v = match 2 {\n        1 => { total = total + 100 \n 10 }\n        _ => {\n            let a = 20\n            total = total + 5\n            a\n        }\n    }\n    return v + total\n}\n");
        assert_eq!(num(r), 25.0);
    }

    #[test]
    fn match_arm_block_without_tail_expression_is_nil_but_runs() {
        let r = run("fn main() -> Number {\n    let total = 0\n    let v = match 1 {\n        1 => { total = 7 \n total = total + 1 }\n        _ => { total = 99 }\n    }\n    return total\n}\n");
        assert_eq!(num(r), 8.0);
    }

    #[test]
    fn return_inside_match_arm_returns_from_the_function() {
        // Раніше `return 5` у гілці ставав ЗНАЧЕННЯМ гілки, і функція повертала 105.
        let r = run("fn f() -> Number {\n    let x = match 1 {\n        1 => { return 5 }\n        _ => 2\n    }\n    return x + 100\n}\nfn main() -> Number { return f() }\n");
        assert_eq!(num(r), 5.0);
        // Контроль: коли гілка з return не спрацьовує, виконання продовжується.
        let r = run("fn f() -> Number {\n    let x = match 2 {\n        1 => { return 5 }\n        _ => 2\n    }\n    return x + 100\n}\nfn main() -> Number { return f() }\n");
        assert_eq!(num(r), 102.0);
    }

    #[test]
    fn print_then_return_in_err_arm_like_the_shipped_examples() {
        // Шаблон з examples/28,29,19: у Err-гілці вивести помилку й вийти з функції.
        let r = run("fn g() -> Result<Number, String> { return Err(\"boom\") }\nfn main() -> Number {\n    let v = match g() {\n        Ok(n) => n,\n        Err(e) => {\n            println(\"помилка: \" + e)\n            return 42\n        }\n    }\n    return v + 1000\n}\n");
        assert_eq!(num(r), 42.0);
    }

    #[test]
    fn if_expression_branches_keep_all_statements() {
        let r = run("fn main() -> Number {\n    let n = 0\n    let v = if (true) {\n        n = n + 3\n        n * 2\n    } else {\n        n = 100\n        0\n    }\n    return v + n\n}\n");
        assert_eq!(num(r), 9.0);
    }

    #[test]
    fn single_expression_arm_block_and_empty_block_keep_old_behaviour() {
        assert_eq!(num(run("fn main() -> Number {\n    return match 1 { 1 => { 7 } _ => { 8 } }\n}\n")), 7.0);
        assert!(matches!(run("fn main() -> Bool {\n    return match 1 { 1 => {} _ => true }\n}\n"), Value::Bool(false)));
    }

    // ----- Семантика модифікаторів стійкості (раніше: retryBudget ігнорувався, deadline стартував
    // заново на кожну спробу й губився при наявності timeout, emergencyFallback та вирази в
    // fallback мовчки відкидались) -----

    const FAILING: &str = "fn failing() -> Result<Number, String> {\n    return Err(\"inner\")\n}\n";

    fn run_res(src: &str) -> f64 { num(run(&format!("{FAILING}{src}"))) }

    #[test]
    fn deadline_is_one_total_budget_across_all_retries() {
        let r = run_res("resilient fn slow(log: List<Number>) -> Result<Number, String>\n    deadline(300ms)\n    retries(10)\n{\n    append(log, 1)\n    sleep(100)\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn main() -> Number {\n    let l = []\n    let t = now()\n    let r = slow(l)\n    let el = now() - t\n    if (el > 700) { return 9000 + len(l) }\n    return len(l)\n}\n");
        assert!(r <= 4.0, "спроб має бути ≤ 4 за загальні 300 мс (і час < 700 мс), результат {r}");
    }

    #[test]
    fn per_attempt_timeout_and_total_deadline_work_together() {
        let r = run_res("resilient fn hang(log: List<Number>) -> Result<Number, String>\n    timeout(500ms)\n    deadline(150ms)\n    retries(5)\n{\n    append(log, 1)\n    sleep(5000)\n    return Ok(1)\n}\n\
                         fn main() -> Number {\n    let l = []\n    let t = now()\n    let r = hang(l)\n    if (now() - t > 700) { return 9000 + len(l) }\n    return len(l)\n}\n");
        assert_eq!(r, 1.0, "загальний дедлайн 150 мс вичерпано на першій спробі; повторів немає (і час < 700 мс)");
        let r = run_res("resilient fn hang(log: List<Number>) -> Result<Number, String>\n    timeout(100ms)\n    deadline(5s)\n    retries(2)\n{\n    append(log, 1)\n    sleep(5000)\n    return Ok(1)\n}\n\
                         fn main() -> Number {\n    let l = []\n    let r = hang(l)\n    return len(l)\n}\n");
        assert_eq!(r, 3.0);
    }

    const LEAF_ROOT: &str = "resilient fn leaf(log: List<Number>) -> Result<Number, String>\n    deadline(5s)\n    retries(5)\n{\n    append(log, 1)\n    let v = failing()?\n    return Ok(v)\n}\n";

    #[test]
    fn retry_budget_caps_total_retries_of_the_whole_call_tree() {
        let with = run_res(&format!("{LEAF_ROOT}resilient fn root(log: List<Number>) -> Result<Number, String>\n    deadline(5s)\n    retryBudget(2)\n{{\n    let a = leaf(log)?\n    return Ok(a)\n}}\n\
                         fn main() -> Number {{\n    let l = []\n    let r = root(l)\n    return len(l)\n}}\n"));
        assert_eq!(with, 3.0);
        let without = run_res(&format!("{LEAF_ROOT}fn main() -> Number {{\n    let l = []\n    let r = leaf(l)\n    return len(l)\n}}\n"));
        assert_eq!(without, 6.0, "контроль: без retryBudget діє лише retries");
    }

    #[test]
    fn retry_budget_is_shared_between_sibling_calls_and_released_afterwards() {
        let src = format!("{LEAF_ROOT}resilient fn root(a: List<Number>, b: List<Number>) -> Number\n    deadline(5s)\n    retryBudget(3)\n{{\n    let x = leaf(a)\n    let y = leaf(b)\n    return 0\n}}\n\
                         fn main() -> Number {{\n    let a = []\n    let b = []\n    let c = []\n    root(a, b)\n    let z = leaf(c)\n    return len(a) * 100 + len(b) * 10 + len(c)\n}}\n");
        assert_eq!(run_res(&src), 416.0);
    }

    #[test]
    fn retry_budget_zero_means_no_retries_at_all() {
        let r = run_res(&format!("{LEAF_ROOT}resilient fn root(log: List<Number>) -> Number\n    deadline(5s)\n    retryBudget(0)\n{{\n    let x = leaf(log)\n    return 0\n}}\n\
                         fn main() -> Number {{\n    let l = []\n    root(l)\n    return len(l)\n}}\n"));
        assert_eq!(r, 1.0);
    }

    #[test]
    fn fallback_accepts_literals_calls_and_expressions_over_parameters() {
        let r = run_res("resilient fn a(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(Ok(-7))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         resilient fn b(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(Ok(n * 2))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn cached(n: Number) -> Result<Number, String> {\n    return Ok(n + 100)\n}\n\
                         resilient fn c(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(cached(n))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         resilient fn d(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(cached)\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn unwrap(r: Result<Number, String>) -> Number {\n    return match r {\n        Ok(v) => v,\n        Err(e) => -999\n    }\n}\n\
                         fn main() -> Number {\n    return unwrap(a(1)) * 1000000 + unwrap(b(4)) * 10000 + unwrap(c(5)) * 100 + unwrap(d(6))\n}\n");
        assert_eq!(r, -7.0 * 1_000_000.0 + 8.0 * 10_000.0 + 105.0 * 100.0 + 106.0);
    }

    #[test]
    fn emergency_fallback_is_the_last_resort_when_fallback_fails_or_is_absent() {
        let r = run_res("fn badFb(n: Number) -> Result<Number, String> {\n    return Err(\"fb\")\n}\n\
                         resilient fn a(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(badFb)\n    emergencyFallback(Ok(n + 1))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         resilient fn b(n: Number) -> Result<Number, String>\n    deadline(5s)\n    emergencyFallback(Ok(-5))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn okFb(n: Number) -> Result<Number, String> {\n    return Ok(50)\n}\n\
                         resilient fn c(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(okFb)\n    emergencyFallback(Ok(-1))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         resilient fn d(n: Number) -> Result<Number, String>\n    deadline(5s)\n    fallback(badFb)\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn unwrap(r: Result<Number, String>) -> Number {\n    return match r {\n        Ok(v) => v,\n        Err(e) => -999\n    }\n}\n\
                         fn main() -> Number {\n    return unwrap(a(9)) * 1000000 + unwrap(b(0)) * 10000 + unwrap(c(0)) * 100 + unwrap(d(0))\n}\n");
        assert_eq!(r, 10.0 * 1_000_000.0 - 5.0 * 10_000.0 + 50.0 * 100.0 - 999.0);
    }

    #[test]
    fn fallback_applies_when_the_call_is_rejected_before_running() {
        let r = run_res("resilient fn cb(n: Number) -> Result<Number, String>\n    deadline(5s)\n    circuitBreaker(failThreshold: 1, cooldown: 60s)\n    fallback(Ok(-3))\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         resilient fn rl(n: Number) -> Result<Number, String>\n    deadline(5s)\n    rateLimit(1, per: 60s)\n    fallback(Ok(-4))\n{\n    return Ok(n)\n}\n\
                         resilient fn cb2(n: Number) -> Result<Number, String>\n    deadline(5s)\n    circuitBreaker(failThreshold: 1, cooldown: 60s)\n{\n    let v = failing()?\n    return Ok(v)\n}\n\
                         fn unwrap(r: Result<Number, String>) -> Number {\n    return match r {\n        Ok(v) => v,\n        Err(e) => -999\n    }\n}\n\
                         fn main() -> Number {\n    let a = unwrap(cb(1))\n    let b = unwrap(cb(1))\n    let c = unwrap(rl(7))\n    let d = unwrap(rl(8))\n    let e = unwrap(cb2(1))\n    let f = unwrap(cb2(1))\n    return b * 10000 + d * 100 + f\n}\n");
        assert_eq!(r, -3.0 * 10_000.0 - 4.0 * 100.0 - 999.0);
    }

    // ----- Слоти spawn-задач повертаються в обіг (раніше tasks ніколи не стискався) -----

    fn run_with_task_count(src: &str) -> (Value, usize) {
        let tokens  = Lexer::new(src).tokenize().unwrap();
        let program = Parser::new(tokens).parse_program().unwrap();
        let module  = Compiler::new().compile_program(&program).unwrap();
        let mut vm  = VM::new(module);
        let v = vm.run().unwrap();
        (v, vm.tasks.len())
    }

    const CHILD: &str = "fn child(n: Number) -> Number {\n    return n * 2\n}\n";

    #[test]
    fn spawn_with_join_does_not_grow_the_task_table() {
        // 5000 spawn+join поспіль: слоти звільняються, коли дескриптор знищено. Раніше таблиця
        // росла до 5000+ (і впиралась у MAX_TASKS на довгій роботі).
        let (v, tasks) = run_with_task_count(&format!("{CHILD}fn main() -> Number {{\n    let total = 0\n    let i = 0\n    while (i < 5000) {{\n        let h = spawn child(i)\n        total = total + h.join()\n        i = i + 1\n    }}\n    return total\n}}\n"));
        assert!(matches!(v, Value::Num(n) if n == 2.0 * (4999.0 * 5000.0 / 2.0)), "{v:?}");
        assert!(tasks < 100, "таблиця задач розрослась до {tasks}");
    }

    #[test]
    fn fire_and_forget_spawn_is_reclaimed_when_it_finishes() {
        // Дескриптор не зберігається взагалі: задача відв'язана й звільняє слот сама.
        let (v, tasks) = run_with_task_count(&format!("{CHILD}fn main() -> Number {{\n    let i = 0\n    while (i < 3000) {{\n        spawn child(i)\n        sleep(0)\n        i = i + 1\n    }}\n    return i\n}}\n"));
        assert!(matches!(v, Value::Num(n) if n == 3000.0));
        assert!(tasks < 100, "таблиця задач розрослась до {tasks}");
    }

    #[test]
    fn a_task_whose_handle_is_still_held_keeps_its_result_until_joined() {
        // Контроль: слот НЕ звільняється, поки дескриптор живий (результат ще потрібен).
        let (v, _) = run_with_task_count(&format!("{CHILD}fn main() -> Number {{\n    let keep = spawn child(21)\n    let i = 0\n    while (i < 200) {{\n        let h = spawn child(i)\n        h.join()\n        i = i + 1\n    }}\n    return keep.join()\n}}\n"));
        assert!(matches!(v, Value::Num(n) if n == 42.0), "{v:?}");
    }

    #[test]
    fn spawn_then_join_in_one_expression_does_not_lose_the_slot() {
        // `spawn f(x).join()`: дескриптор — тимчасовий; очікувач тримає його сам (keep).
        let (v, _) = run_with_task_count(&format!("{CHILD}fn slow(n: Number) -> Number {{\n    sleep(20)\n    return n + 1\n}}\nfn main() -> Number {{\n    let a = spawn slow(1).join()\n    let b = spawn child(5).join()\n    return a * 100 + b\n}}\n"));
        assert!(matches!(v, Value::Num(n) if n == 210.0), "{v:?}");
    }

    // ----- parallelMap: виконання на кількох ядрах -----

    /// Розгортає `Result<Number, String>`: Err -> -1.
    const UNWRAP: &str = "fn unwrap(r: Result<Number, String>) -> Number {\n    return match r {\n        Ok(v) => v,\n        Err(e) => -1\n    }\n}\n";

    fn run_par(src: &str) -> f64 { num(run(&format!("{UNWRAP}{src}"))) }

    #[test]
    fn parallel_map_returns_results_in_input_order() {
        let r = run_par("fn tag(n: Number) -> Number {\n    return n * 10\n}\nfn main() -> Number {\n    let r = parallelMap(tag, [3, 1, 2, 5, 4], 4)\n    return unwrap(first(r)) * 100000 + unwrap(last(r))\n}\n");
        assert_eq!(r, 30.0 * 100_000.0 + 40.0, "порядок результатів збігається з порядком входу, а не завершення");
    }

    #[test]
    fn one_failing_item_does_not_affect_the_others() {
        let r = run_par("fn risky(n: Number) -> Number {\n    if (n == 3) {\n        panic(\"boom\")\n    }\n    return n * 2\n}\nfn main() -> Number {\n    let r = parallelMap(risky, [1, 2, 3, 4, 5])\n    let ok = 0\n    let bad = 0\n    for (x in r) {\n        match x {\n            Ok(v) => { ok = ok + v },\n            Err(e) => { bad = bad + 1 }\n        }\n    }\n    return ok * 10 + bad\n}\n");
        assert_eq!(r, (2.0 + 4.0 + 8.0 + 10.0) * 10.0 + 1.0, "3-й елемент дав Err, решта Ok");
    }

    #[test]
    fn closures_structs_maps_and_strings_travel_between_threads() {
        let r = run_par("struct P { x: Number, name: String }\nfn bump(p: P) -> P {\n    return P(p.x + 1, p.name + \"!\")\n}\nfn count(m: Map<String, Number>) -> Number {\n    return len(keys(m))\n}\nfn main() -> Number {\n    let k = 100\n    let a = parallelMap(fn(x: Number) => x + k, [1, 2, 3])\n    let b = parallelMap(bump, [P(1, \"a\"), P(2, \"bb\")])\n    let c = parallelMap(count, [{\"a\": 1, \"b\": 2}, {\"z\": 9}])\n    let sa = unwrap(a[0]) + unwrap(a[2])\n    let sb = match b[1] {\n        Ok(p) => p.x * 10 + len(p.name),\n        Err(e) => -1\n    }\n    return sa * 10000 + sb * 100 + unwrap(c[0]) * 10 + unwrap(c[1])\n}\n");
        // a: 101 + 103 = 204; b[1]: x=3, name="bb!" (3) -> 33; c: 2 і 1
        assert_eq!(r, 204.0 * 10_000.0 + 33.0 * 100.0 + 2.0 * 10.0 + 1.0);
    }

    #[test]
    fn worker_mutations_are_not_visible_to_the_caller() {
        // Ізоляція: функція в потоці змінює СВОЮ копію списку; оригінал лишається цілим.
        let r = run_par("fn grow(l: List<Number>) -> Number {\n    append(l, 99)\n    return len(l)\n}\nfn main() -> Number {\n    let shared = [1, 2, 3]\n    let r = parallelMap(grow, [shared, shared])\n    return unwrap(r[0]) * 100 + unwrap(r[1]) * 10 + len(shared)\n}\n");
        assert_eq!(r, 4.0 * 100.0 + 4.0 * 10.0 + 3.0);
    }

    #[test]
    fn empty_list_and_single_worker_work() {
        assert_eq!(run_par("fn f(n: Number) -> Number {\n    return n + 1\n}\nfn main() -> Number {\n    return len(parallelMap(f, []))\n}\n"), 0.0);
        assert_eq!(run_par("fn f(n: Number) -> Number {\n    return n + 1\n}\nfn main() -> Number {\n    let r = parallelMap(f, [1, 2, 3], 1)\n    return unwrap(r[0]) + unwrap(r[1]) + unwrap(r[2])\n}\n"), 9.0);
    }

    #[test]
    fn parallel_map_does_not_block_other_tasks() {
        // Поки `parallelMap` рахує, кооперативна задача встигає виконатись (планувальник вільний).
        let r = run_par("fn busy(n: Number) -> Number {\n    let i = 0\n    while (i < 300000) {\n        i = i + 1\n    }\n    return n\n}\nfn ticker() -> Number {\n    sleep(1)\n    return 7\n}\nfn main() -> Number {\n    let t = spawn ticker()\n    let r = parallelMap(busy, [1, 2, 3, 4])\n    return t.join() * 100 + unwrap(r[3])\n}\n");
        assert_eq!(r, 704.0);
    }

    #[test]
    fn parallel_map_rejects_bad_arguments_with_clear_errors() {
        let module = std::sync::Arc::new(Compiler::new().compile_program(&Parser::new(Lexer::new("fn f(n: Number) -> Number { return n }").tokenize().unwrap()).parse_program().unwrap()).unwrap());
        let f = Value::Fn("f".into());
        let list = Value::List(crate::gc::GcList::new(vec![Value::Num(1.0)]));
        assert!(crate::parallel::prepare(&[f.clone(), list.clone()], &module).is_ok());
        for (args, want) in [
            (vec![Value::Num(1.0), list.clone()], "перший аргумент"),
            (vec![f.clone(), Value::Num(1.0)], "другий аргумент"),
            (vec![f.clone(), list.clone(), Value::Num(0.0)], "workers"),
            (vec![f.clone(), list.clone(), Value::Num(65.0)], "workers"),
            (vec![f.clone(), list.clone(), Value::Num(1.5)], "workers"),
            (vec![Value::Fn("немає".into()), list.clone()], "не знайдено"),
            (vec![f.clone()], "аргументи"),
        ] {
            let e = crate::parallel::prepare(&args, &module).err().unwrap_or_else(|| panic!("{want}: мало б відхилятись"));
            assert!(e.contains(want), "{e}");
        }
        // елемент, який не можна передати (дескриптор spawn)
        let bad = Value::List(crate::gc::GcList::new(vec![Value::Num(1.0), Value::Spawn(SpawnHandle::detached(0))]));
        let e = crate::parallel::prepare(&[f, bad], &module).err().unwrap();
        assert!(e.contains("елемент 1"), "{e}");
    }

    #[test]
    fn parallel_map_really_uses_several_cores() {
        let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
        if cores < 2 { eprintln!("пропущено: одне ядро"); return; }
        // CPU-важкі однакові завдання: частка часу parallelMap до послідовного (×1000).
        // Тести йдуть паралельно в одному процесі, а CI-раннери мають 2-3 спільні ядра, тож один замір
        // може потрапити на зайняті ядра (macOS CI дав 929/1000): беремо найкращий із кількох спроб.
        let mut ratios = Vec::new();
        for _ in 0..6 {
            let ratio = run_par("fn heavy(n: Number) -> Number {\n    let i = 0\n    let tag = \"x\"\n    let s = 0\n    while (i < 1500000) {\n        s = s + i\n        i = i + 1\n    }\n    return s + n\n}\nfn main() -> Number {\n    let items = [1, 2, 3, 4, 5, 6, 7, 8]\n    let t0 = now()\n    let seq = []\n    for (x in items) {\n        append(seq, heavy(x))\n    }\n    let t1 = now()\n    let par = parallelMap(heavy, items)\n    let t2 = now()\n    if (unwrap(par[0]) != seq[0]) { return 99999 }\n    return floor((t2 - t1) * 1000 / (t1 - t0))\n}\n");
            if ratio < 850.0 { return; }
            ratios.push(ratio);
        }
        panic!("паралельно мало б бути помітно швидше за послідовне: частки {ratios:?}/1000 на {cores} ядрах");
    }
}

#[cfg(test)]
mod layout_probe_tests {
    #[test]
    fn field_layout_probe_succeeds_on_this_platform() {
        let l = super::field_layout();
        eprintln!("{:?}", l);
        assert!(l.is_some(), "зонд розкладки struct не пройшов: інлайн-доступ до полів вимкнено");
    }
}

#[cfg(test)]
mod field_rc_tests {
    use super::*;

    #[test]
    fn weak_outlives_strong_without_double_free() {
        let rc = FieldRc::new(FieldLock::new(FieldMap::default()));
        let w = rc.downgrade();
        let w2 = w.clone();
        assert_eq!(rc.strong_count(), 1);
        let rc2 = rc.clone();
        assert_eq!(rc.strong_count(), 2);
        drop(rc);
        assert!(w.upgrade().is_some());
        drop(rc2);
        assert!(w.upgrade().is_none() && w2.upgrade().is_none());
        assert_eq!(w.strong_count(), 0);
    }

    #[test]
    fn nested_structs_are_freed_once() {
        let inner = OberihStruct::new("In", vec![("v", Value::Num(1.0))]);
        let outer = OberihStruct::new("Out", vec![("i", Value::Struct(inner.clone())), ("j", Value::Struct(inner))]);
        let o2 = outer.clone();
        drop(outer);
        assert!(matches!(o2.get("i"), Some(Value::Struct(_))));
    }

    #[test]
    fn clones_from_many_threads_keep_the_count_exact() {
        mark_multithreaded();
        let rc = FieldRc::new(FieldLock::new(FieldMap::default()));
        let hs: Vec<_> = (0..4).map(|_| { let r = rc.clone(); std::thread::spawn(move || { for _ in 0..20_000 { let c = r.clone(); drop(c); } }) }).collect();
        for h in hs { h.join().unwrap(); }
        assert_eq!(rc.strong_count(), 1);
    }
}
