#![allow(dead_code)] // допоміжні методи GC
/// Oberih GC — reference counting garbage collector.
/// Arc<Mutex<>> (потокобезпечний; `spawn` тепер кооперативний, але deadline/
/// timeout досі виконуються в окремих потоках ОС).
/// WeakRef — слабкі посилання для циклічних структур.

use std::sync::{Arc, Mutex, Weak};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;

// Лічильники й реєстр циклів — ЛОКАЛЬНІ ДЛЯ ПОТОКУ, не глобальні для процесу.
//
// Раніше це були глобальні `static` — і `collect_cycles` в одному потоці
// очищав об'єкти ІНШИХ потоків (інших VM, паралельних тестів), а `gcStats()`
// показував суміш чужих лічильників. CI виявив це на Linux і Windows: тести
// збирача циклів, що працюють паралельно, ламали один одного. Кожен VM
// виконується на одному потоці (з `spawn` кооперативним, див. vm::Task), тож
// потік — природна межа «свого» набору об'єктів.
thread_local! {
    /// (виділено, звільнено)
    static STATS: Cell<(usize, usize)> = Cell::new((0, 0));
    static REGISTRY: RefCell<Vec<GcHandle>> = RefCell::new(Vec::new());
    /// Розмір реєстру, при якому наступного разу прибираємо мертві дескриптори.
    static PRUNE_AT: Cell<usize> = Cell::new(PRUNE_MIN);
}

/// Мінімальний поріг прибирання реєстру (див. `register`).
const PRUNE_MIN: usize = 4096;

// try_with: Drop може спрацювати вже під час знищення thread-local сховища
// при завершенні потоку — тоді просто нічого не рахуємо, а не панікуємо.
pub fn gc_alloc() { let _ = STATS.try_with(|s| { let (a, d) = s.get(); s.set((a + 1, d)); }); }
pub fn gc_drop()  { let _ = STATS.try_with(|s| { let (a, d) = s.get(); s.set((a, d + 1)); }); }

#[derive(Debug, Clone)]
pub struct GcStats {
    pub total_allocs: usize,
    pub total_drops:  usize,
    pub live_objects: usize,
}

/// Статистика ПОТОЧНОГО потоку (див. коментар про thread_local вище).
pub fn gc_stats() -> GcStats {
    let (allocs, drops) = STATS.try_with(|s| s.get()).unwrap_or((0, 0));
    GcStats {
        total_allocs: allocs,
        total_drops:  drops,
        live_objects: allocs.saturating_sub(drops),
    }
}

#[derive(Debug, Clone)]
pub struct GcList(pub Arc<Mutex<Vec<crate::vm::Value>>>);

impl GcList {
    pub fn new(elems: Vec<crate::vm::Value>) -> Self {
        gc_alloc();
        let arc = Arc::new(Mutex::new(elems));
        register(GcHandle::List(Arc::downgrade(&arc)));
        GcList(arc)
    }

    /// Ідентичність для трасування циклів: та сама адреса — той самий об'єкт,
    /// незалежно від того, скільки `Value` на нього посилаються.
    pub fn ptr_id(&self) -> usize { Arc::as_ptr(&self.0) as *const () as usize }

    pub fn empty() -> Self { Self::new(vec![]) }

    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    pub fn get(&self, idx: usize) -> Option<crate::vm::Value> {
        self.0.lock().unwrap().get(idx).map(crate::vm::fast_clone)
    }

    pub fn push(&self, v: crate::vm::Value) {
        self.0.lock().unwrap().push(v);
    }

    pub fn pop(&self) -> Option<crate::vm::Value> {
        self.0.lock().unwrap().pop()
    }

    pub fn first(&self) -> Option<crate::vm::Value> {
        self.0.lock().unwrap().first().cloned()
    }

    pub fn last(&self) -> Option<crate::vm::Value> {
        self.0.lock().unwrap().last().cloned()
    }

    pub fn reverse(&self) -> Self {
        let mut v = self.0.lock().unwrap().clone();
        v.reverse();
        Self::new(v)
    }

    pub fn contains(&self, val: &crate::vm::Value) -> bool {
        self.0.lock().unwrap().contains(val)
    }

    pub fn to_vec(&self) -> Vec<crate::vm::Value> {
        self.0.lock().unwrap().clone()
    }

    /// Записує значення на місці (список — посилальний тип). false — індекс поза межами.
    pub fn set(&self, idx: usize, v: crate::vm::Value) -> bool {
        let mut g = self.0.lock().unwrap();
        if idx < g.len() { g[idx] = v; true } else { false }
    }

    /// Як `set`, але при виході за межі повертає значення назад.
    pub fn try_set(&self, idx: usize, v: crate::vm::Value) -> Result<(), crate::vm::Value> {
        let mut g = self.0.lock().unwrap();
        if idx < g.len() { g[idx] = v; Ok(()) } else { Err(v) }
    }

    pub fn ref_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    pub fn downgrade(&self) -> WeakList {
        WeakList(Arc::downgrade(&self.0))
    }
}

impl Drop for GcList {
    fn drop(&mut self) {
        if Arc::strong_count(&self.0) == 1 {
            gc_drop();
        }
    }
}

impl PartialEq for GcList {
    fn eq(&self, other: &Self) -> bool {
        // Той самий список: без цього `xs == xs` намагався б двічі взяти
        // один і той самий Mutex і назавжди зависав (deadlock).
        if Arc::ptr_eq(&self.0, &other.0) { return true; }
        let a = self.to_vec();            // lock береться і відпускається одразу
        let b = other.0.lock().unwrap();
        a == *b
    }
}

impl std::fmt::Display for GcList {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let _path = match enter_path(self.ptr_id()) {
            Some(g) => g,
            None => return write!(f, "[<цикл>]"),
        };
        // Знімок, щоб не тримати lock під час друку вкладених значень.
        let items = self.to_vec();
        write!(f, "[")?;
        for (i, v) in items.iter().enumerate() {
            if i > 0 { write!(f, ", ")?; }
            write!(f, "{}", v.repr())?;
        }
        write!(f, "]")
    }
}

#[derive(Debug, Clone)]
pub struct WeakList(pub Weak<Mutex<Vec<crate::vm::Value>>>);

impl WeakList {
    pub fn upgrade(&self) -> Option<GcList> {
        self.0.upgrade().map(GcList)
    }

    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

// ---------------------------------------------------------------------------
// Map
// ---------------------------------------------------------------------------

use std::collections::HashMap;

/// Ключ Map: тільки значення, що мають чітку рівність і хеш.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum MapKey {
    Str(String),
    /// f64 у вигляді бітів (-0.0 нормалізується до 0.0, NaN заборонений)
    Num(u64),
    Bool(bool),
    Int(i64),
}

impl MapKey {
    pub fn from_value(v: &crate::vm::Value) -> Result<MapKey, String> {
        use crate::vm::Value;
        match v {
            Value::Str(s)  => Ok(MapKey::Str(s.clone())),
            Value::Bool(b) => Ok(MapKey::Bool(*b)),
            Value::Int(i)  => Ok(MapKey::Int(*i)),
            Value::Num(n)  => {
                if n.is_nan() { return Err("NaN не може бути ключем Map".into()); }
                let n = if *n == 0.0 { 0.0 } else { *n };
                Ok(MapKey::Num(n.to_bits()))
            }
            other => Err(format!(
                "ключ Map має бути String, Number, Int або Bool, отримано {}", other
            )),
        }
    }

    pub fn to_value(&self) -> crate::vm::Value {
        use crate::vm::Value;
        match self {
            MapKey::Str(s)  => Value::Str(s.clone()),
            MapKey::Num(b)  => Value::Num(f64::from_bits(*b)),
            MapKey::Bool(b) => Value::Bool(*b),
            MapKey::Int(i)  => Value::Int(*i),
        }
    }
}

/// Map зі збереженням порядку вставки: Vec для порядку + HashMap для O(1) пошуку.
/// Видалення лишає «позначку» (None) у Vec, а коли позначок стає забагато —
/// Vec ущільнюється; тож `remove` амортизовано O(1), а порядок не порушується.
#[derive(Debug, Clone, Default)]
pub struct OMap {
    entries: Vec<Option<(MapKey, crate::vm::Value)>>,
    index:   HashMap<MapKey, usize>,
}

impl OMap {
    pub fn new() -> Self { OMap::default() }
    pub fn len(&self) -> usize { self.index.len() }
    pub fn contains(&self, k: &MapKey) -> bool { self.index.contains_key(k) }

    pub fn get(&self, k: &MapKey) -> Option<&crate::vm::Value> {
        let i = *self.index.get(k)?;
        self.entries[i].as_ref().map(|(_, v)| v)
    }

    /// Вставка: існуючий ключ зберігає свою позицію, новий іде в кінець.
    pub fn insert(&mut self, k: MapKey, v: crate::vm::Value) {
        if let Some(&i) = self.index.get(&k) {
            if let Some(slot) = self.entries[i].as_mut() { slot.1 = v; }
        } else {
            self.index.insert(k.clone(), self.entries.len());
            self.entries.push(Some((k, v)));
        }
    }

    /// Амортизовано O(1).
    pub fn remove(&mut self, k: &MapKey) -> Option<crate::vm::Value> {
        let i = self.index.remove(k)?;
        let removed = self.entries[i].take().map(|(_, v)| v);
        let dead = self.entries.len() - self.index.len();
        if dead > 16 && dead > self.entries.len() / 2 {
            self.compact();
        }
        removed
    }

    fn compact(&mut self) {
        let live: Vec<_> = self.entries.drain(..).flatten().collect();
        self.index.clear();
        for (i, (k, _)) in live.iter().enumerate() {
            self.index.insert(k.clone(), i);
        }
        self.entries = live.into_iter().map(Some).collect();
    }

    pub fn snapshot(&self) -> Vec<(MapKey, crate::vm::Value)> {
        self.entries.iter().flatten().cloned().collect()
    }

    /// Розриває цикл (див. `collect_cycles`): звільняє все, що Map тримав.
    pub fn clear(&mut self) { self.entries.clear(); self.index.clear(); }
}

/// Map як значення VM. Посилальний тип (як struct і list): присвоєння і передача
/// у функцію не копіюють дані, зміни бачать усі власники. Arc<Mutex<>> — щоб
/// працювало з `spawn`.
#[derive(Debug, Clone)]
pub struct GcMap(pub Arc<Mutex<OMap>>);

impl GcMap {
    pub fn new(m: OMap) -> Self {
        gc_alloc();
        let arc = Arc::new(Mutex::new(m));
        register(GcHandle::Map(Arc::downgrade(&arc)));
        GcMap(arc)
    }

    pub fn ptr_id(&self) -> usize { Arc::as_ptr(&self.0) as *const () as usize }
    pub fn empty() -> Self { Self::new(OMap::new()) }
    pub fn len(&self) -> usize { self.0.lock().unwrap().len() }
    pub fn get(&self, k: &MapKey) -> Option<crate::vm::Value> {
        self.0.lock().unwrap().get(k).cloned()
    }
    pub fn contains(&self, k: &MapKey) -> bool { self.0.lock().unwrap().contains(k) }
    pub fn insert(&self, k: MapKey, v: crate::vm::Value) { self.0.lock().unwrap().insert(k, v); }
    pub fn remove(&self, k: &MapKey) -> Option<crate::vm::Value> { self.0.lock().unwrap().remove(k) }
    pub fn snapshot(&self) -> Vec<(MapKey, crate::vm::Value)> { self.0.lock().unwrap().snapshot() }
    pub fn keys(&self) -> Vec<crate::vm::Value> {
        self.snapshot().into_iter().map(|(k, _)| k.to_value()).collect()
    }
    pub fn values(&self) -> Vec<crate::vm::Value> {
        self.snapshot().into_iter().map(|(_, v)| v).collect()
    }
}

impl Drop for GcMap {
    fn drop(&mut self) {
        if Arc::strong_count(&self.0) == 1 {
            gc_drop();
        }
    }
}

impl PartialEq for GcMap {
    /// Рівність не залежить від порядку вставки.
    fn eq(&self, other: &Self) -> bool {
        if Arc::ptr_eq(&self.0, &other.0) { return true; }
        let a = self.snapshot();            // lock відпускається одразу
        let b = other.0.lock().unwrap();
        a.len() == b.len() && a.iter().all(|(k, v)| b.get(k) == Some(v))
    }
}

impl std::fmt::Display for GcMap {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let _path = match enter_path(self.ptr_id()) {
            Some(g) => g,
            None => return write!(f, "{{<цикл>}}"),
        };
        // Знімок, щоб не тримати lock під час друку вкладених значень.
        let snap = self.snapshot();
        write!(f, "{{")?;
        for (i, (k, v)) in snap.iter().enumerate() {
            if i > 0 { write!(f, ", ")?; }
            write!(f, "{}: {}", k.to_value().repr(), v.repr())?;
        }
        write!(f, "}}")
    }
}

#[cfg(test)]
mod map_tests {
    use super::*;
    use crate::vm::Value;

    fn k(s: &str) -> MapKey { MapKey::Str(s.into()) }

    #[test]
    fn delete_keeps_order_and_lookup_across_compaction() {
        let mut m = OMap::new();
        for i in 0..200 { m.insert(k(&format!("k{}", i)), Value::Num(i as f64)); }
        // видаляємо всі парні — кілька разів спрацює ущільнення
        for i in (0..200).step_by(2) { assert!(m.remove(&k(&format!("k{}", i))).is_some()); }
        assert_eq!(m.len(), 100);
        let keys: Vec<String> = m.snapshot().into_iter()
            .map(|(k, _)| match k { MapKey::Str(s) => s, _ => unreachable!() }).collect();
        let expected: Vec<String> = (0..200).filter(|i| i % 2 == 1).map(|i| format!("k{}", i)).collect();
        assert_eq!(keys, expected, "порядок порушено");
        for i in (1..200).step_by(2) {
            assert_eq!(m.get(&k(&format!("k{}", i))), Some(&Value::Num(i as f64)));
        }
        assert!(m.get(&k("k0")).is_none());
        // повторна вставка видаленого ключа йде в кінець
        m.insert(k("k0"), Value::Num(0.0));
        assert_eq!(m.snapshot().last().unwrap().0, k("k0"));
    }

    #[test]
    fn delete_is_fast_for_large_maps() {
        let mut m = OMap::new();
        for i in 0..100_000 { m.insert(MapKey::Num(i as u64), Value::Nil); }
        let t = std::time::Instant::now();
        for i in 0..100_000 { m.remove(&MapKey::Num(i as u64)); }
        assert_eq!(m.len(), 0);
        // раніше (O(n) на видалення) це були б секунди/хвилини
        assert!(t.elapsed().as_secs_f64() < 2.0, "видалення надто повільне: {:?}", t.elapsed());
    }
}

// ---------------------------------------------------------------------------
// Виявлення циклів
// ---------------------------------------------------------------------------
//
// Reference counting (усе вище) не звільняє цикли: `a.next = b; b.prev = a`
// тримають одне одного живими назавжди, навіть коли ззовні на них уже ніхто
// не посилається. Це не проблема пам'яті в сенсі unsafe — Rust-виклик просто
// "втрачає" ці байти до завершення процесу — але для довгоживучого процесу
// (найперше — REPL-сесія) це реальна витік пам'яті.
//
// Рішення: реєстр СЛАБКИХ посилань на кожен виділений List/Map/Struct
// (`REGISTRY`), і `collect_cycles(roots)` — класичний mark-and-sweep:
// 1) позначаємо все, до чого можна дістатись з `roots`;
// 2) усе зареєстроване, але НЕ позначене (а отже — недосяжне ззовні,
//    і, раз досі живе при ref-counting, тримається лише циклом) —
//    примусово спорожняємо, розриваючи цикл; нормальний Arc-drop після
//    цього звільняє пам'ять як завжди.
//
// Через специфіку `exec_frame` (рекурсивний Rust-виклик на кожен кадр
// Oberih-функції, без явного стека кадрів) неможливо безпечно перелічити
// ВСІ живі локальні змінні під час виконання довільної програми — це
// вимагало б переписати VM на явний стек кадрів. Тому автоматичний запуск
// є лише в REPL між рядками (там `roots` — це просто `session_vars`,
// повний і точний список), а `gcCollectCycles(...)` як вбудована функція —
// явний, з коренями, які передає сам виклик.

#[derive(Clone)]
enum GcHandle {
    List(Weak<Mutex<Vec<crate::vm::Value>>>),
    Map(Weak<Mutex<OMap>>),
    Struct(crate::vm::FieldWeak),
}

impl GcHandle {
    fn id(&self) -> usize {
        match self {
            GcHandle::List(w)   => w.as_ptr() as *const () as usize,
            GcHandle::Map(w)    => w.as_ptr() as *const () as usize,
            GcHandle::Struct(w) => w.as_ptr() as *const () as usize,
        }
    }
    fn is_alive(&self) -> bool {
        match self {
            GcHandle::List(w)   => w.strong_count() > 0,
            GcHandle::Map(w)    => w.strong_count() > 0,
            GcHandle::Struct(w) => w.strong_count() > 0,
        }
    }
    /// Спорожняє об'єкт (розриває цикл). `true`, якщо щось справді впало.
    ///
    /// КРИТИЧНО: `Weak::upgrade()` повертає "сирий" `Arc<Mutex<...>>`, а НЕ
    /// `GcList`/`GcMap`/`OberihStruct` — тобто БЕЗ їхнього кастомного `Drop`,
    /// який власне і викликає `gc_drop()`. Якщо просто дати цьому сирому
    /// `Arc` вийти зі скоупу як є, останнє посилання на об'єкт звільниться
    /// TИХО, без обліку — і `gc-stats`/`gcStats()` назавжди "забудуть" один
    /// об'єкт на кожен розірваний цикл (реальної витік пам'яті при цьому
    /// немає, і `WeakRef`/is_alive після цього так само коректні — рахунок
    /// просто розходиться зі станом). Тому обгортаємо назад у типізований
    /// wrapper НАПРЯМУ (не через `::new()`, щоб не викликати повторний
    /// `gc_alloc()`/реєстрацію) — так його `Drop` відпрацює як завжди.
    fn clear(&self) -> bool {
        match self {
            GcHandle::List(w) => match w.upgrade() {
                Some(arc) => {
                    let temp = GcList(arc);
                    let had = { let mut g = temp.0.lock().unwrap(); let had = !g.is_empty(); g.clear(); had };
                    had
                }
                None => false,
            },
            GcHandle::Map(w) => match w.upgrade() {
                Some(arc) => {
                    let temp = GcMap(arc);
                    let had = { let mut g = temp.0.lock().unwrap(); let had = g.len() > 0; g.clear(); had };
                    had
                }
                None => false,
            },
            GcHandle::Struct(w) => match w.upgrade() {
                Some(arc) => {
                    let temp = crate::vm::OberihStruct { type_name: crate::vm::TypeName::new(""), fields: arc };
                    let had = { let mut g = temp.fields.lock().unwrap(); let had = !g.is_empty(); g.clear(); had };
                    had
                }
                None => false,
            },
        }
    }
}

// --- Захист від циклів під час друку / JSON-серіалізації ---
//
// Структура з циклом (`a["next"] = b; b["prev"] = a`) при наївному рекурсивному
// друці дає нескінченну рекурсію й `stack overflow` — крах УСЬОГО процесу від
// звичайного `println(a)` чи `:vars` у REPL. Тому кожен контейнер, що друкується,
// записує свій id у «поточний шлях»; повторний вхід у вже відкритий контейнер —
// це цикл, і замість рекурсії друкується заглушка. Глибина обмежена теж
// (захист від дуже глибоких, але нециклічних структур).
thread_local! {
    static PRINT_PATH: RefCell<Vec<usize>> = RefCell::new(Vec::new());
}

pub struct PathGuard;

impl Drop for PathGuard {
    fn drop(&mut self) {
        let _ = PRINT_PATH.try_with(|p| { p.borrow_mut().pop(); });
    }
}

/// `Some(guard)` — можна друкувати (id додано на шлях, зніметься при drop);
/// `None` — це цикл (або надмірна глибина), друкувати вміст не можна.
pub fn enter_path(id: usize) -> Option<PathGuard> {
    PRINT_PATH.try_with(|p| {
        let mut p = p.borrow_mut();
        if p.contains(&id) || p.len() >= 500 { None } else { p.push(id); Some(PathGuard) }
    }).ok().flatten()
}

/// Реєструє об'єкт для збирача циклів.
///
/// ВАЖЛИВО (витік, знайдений soak-тестом): реєстр тримає `Weak` на КОЖЕН створений список/Map/
/// struct. Доки жив хоч один `Weak`, Rust не звільняє пам'ять під сам `Arc` (≈100–200 байт),
/// навіть коли значення вже знищене. Раніше реєстр чистився лише в `collect_cycles` — а в
/// довготривалій програмі (сервер) її ніхто не викликає, тож пам'ять росла пропорційно
/// ЗАГАЛЬНІЙ кількості створених об'єктів (≈14 КБ на запит у `/work`, ≈0,6 КБ у `/health`).
///
/// Тепер, щойно реєстр подвоївся порівняно з останнім прибиранням, мертві дескриптори
/// видаляються: амортизовано O(1) на об'єкт, а пам'ять обмежена кількістю ЖИВИХ об'єктів.
/// Цикли лишаються в реєстрі (їхні об'єкти тримають один одного), тож `gcCollectCycles` їх бачить.
fn register(h: GcHandle) {
    let _ = REGISTRY.try_with(|r| {
        // try_borrow_mut: якщо реєстр уже позичений (збирання циклів), просто пропускаємо
        // прибирання — вставка не повинна панікувати.
        let Ok(mut r) = r.try_borrow_mut() else { return };
        r.push(h);
        let limit = PRUNE_AT.try_with(|p| p.get()).unwrap_or(usize::MAX);
        if r.len() >= limit {
            r.retain(|h| h.is_alive());
            let next = (r.len() * 2).max(PRUNE_MIN);
            let _ = PRUNE_AT.try_with(|p| p.set(next));
        }
    });
}

/// Кількість дескрипторів у реєстрі поточного потоку (лише для тестів).
#[cfg(test)]
pub fn registry_len() -> usize { REGISTRY.with(|r| r.borrow().len()) }

/// Викликає `OberihStruct::new` — реєструє поля struct для трасування циклів.
/// Публічна обгортка, бо сам `GcHandle` приватний для цього модуля.
pub fn register_struct_fields(w: crate::vm::FieldWeak) {
    register(GcHandle::Struct(w));
}

/// Позначає `v` і все, до чого можна дістатись з нього, як досяжне.
/// `visited` — ідентичність уже позначених контейнерів (щоб не зациклитись
/// на самому цикл, який ми ж і шукаємо — сама структура даних тут цілком
/// звичайна цикл-стійка обходка графа).
fn trace_value(v: &crate::vm::Value, visited: &mut HashSet<usize>, worklist: &mut Vec<crate::vm::Value>) {
    use crate::vm::Value;
    match v {
        Value::List(l) => {
            if visited.insert(l.ptr_id()) { worklist.extend(l.to_vec()); }
        }
        Value::Map(m) => {
            if visited.insert(m.ptr_id()) { worklist.extend(m.values()); }
        }
        Value::Struct(s) => {
            if visited.insert(s.ptr_id()) {
                worklist.extend(s.fields.lock().unwrap().values().cloned());
            }
        }
        Value::Closure(_, captured) => worklist.extend(captured.iter().cloned()),
        Value::Ok(b) | Value::Err(b) => worklist.push((**b).clone()),
        // WeakRef навмисно НЕ трасуємо — слабке посилання не повинне утримувати
        // об'єкт живим і не рахується "шляхом" для mark-фази.
        // Spawn — лише індекс задачі в планувальнику VM (див. vm::SpawnHandle);
        // значення, що вона тримає, живуть у її власному стеку викликів і не
        // доступні цій вільній функції. Це відома межа: збирач циклів не бачить
        // локальних змінних ще не завершених задач — тож у `gcCollectCycles`
        // передавайте явно все, що вони ще використовують.
        Value::Spawn(_) => {}
        _ => {} // Num/Str/Bool/Nil/EnumVal/Fn — без вкладених Value
    }
}

/// Запускає збирання циклів: усе, зареєстроване в REGISTRY, але недосяжне
/// з `roots`, примусово спорожняється. Повертає кількість очищених об'єктів.
///
/// БЕЗПЕКА: викликайте лише тоді, коли `roots` справді містить ВСІ значення,
/// які програма ще використовує (усі активні змінні/поля), і коли жоден
/// інший потік (`spawn`) паралельно не читає/не пише ці самі List/Map/Struct —
/// інакше можна розірвати структуру, яка комусь ще потрібна. REPL це гарантує
/// сам (запускає тільки коли немає незавершених `spawn`); при виклику
/// `gcCollectCycles(...)` з коду програми відповідальність на розробнику.
pub fn collect_cycles(roots: &[crate::vm::Value]) -> usize {
    // Коли працюють кілька ядер, значення можуть бути досяжні з локальних змінних задач ІНШИХ
    // потоків, яких цей збирач не бачить: розірвати такий об'єкт — зіпсувати чужу програму.
    // Тому збирання циклів вимкнено, щойно запущено багатоядерний рантайм (цикли звільняються
    // лише після завершення процесу; звичайні, ациклічні значення звільняє лічильник посилань).
    if crate::runtime::multi_threaded() { return 0; }
    // Знімок живих handle'ів ЦЬОГО потоку; borrow відпускаємо одразу, бо
    // `clear()` нижче спричиняє каскад Drop'ів, що не повинен тримати реєстр.
    let handles: Vec<GcHandle> = REGISTRY.with(|r| {
        let mut r = r.borrow_mut();
        r.retain(|h| h.is_alive());
        r.clone()
    });

    let mut visited: HashSet<usize> = HashSet::new();
    let mut worklist: Vec<crate::vm::Value> = roots.to_vec();
    while let Some(v) = worklist.pop() {
        trace_value(&v, &mut visited, &mut worklist);
    }

    let doomed: Vec<GcHandle> = handles.into_iter()
        .filter(|h| h.is_alive() && !visited.contains(&h.id()))
        .collect();
    doomed.iter().filter(|h| h.clear()).count()
}

#[cfg(test)]
mod cycle_tests {
    use super::*;
    use crate::vm::{OberihStruct, Value};
    use std::collections::HashMap;

    fn make_struct(name: &str) -> OberihStruct {
        OberihStruct::new(name.to_string(), HashMap::<String, Value>::new())
    }

    #[test]
    fn breaks_a_two_node_struct_cycle() {
        let a = make_struct("Node");
        let b = make_struct("Node");
        a.fields.lock().unwrap().insert("next", Value::Struct(b.clone()));
        b.fields.lock().unwrap().insert("prev", Value::Struct(a.clone()));
        // Тепер a і b тримають одне одного; локальні змінні a/b (Rust) ще живі,
        // але жодного Oberih-кореня на них немає.
        let swept = collect_cycles(&[]);
        assert!(swept >= 2, "мало розірвати обидва вузли циклу, розірвано {}", swept);
        assert!(a.get("next").is_none(), "поле мало спорожніти після розриву циклу");
        assert!(b.get("prev").is_none());
    }

    #[test]
    fn does_not_touch_objects_reachable_from_roots() {
        let a = make_struct("Node");
        let b = make_struct("Node");
        a.fields.lock().unwrap().insert("next", Value::Struct(b.clone()));
        b.fields.lock().unwrap().insert("prev", Value::Struct(a.clone()));
        // a переданий як корінь -> весь цикл (a і b) лишається живим.
        let swept = collect_cycles(&[Value::Struct(a.clone())]);
        assert_eq!(swept, 0);
        assert!(a.get("next").is_some());
        assert!(b.get("prev").is_some());
    }

    #[test]
    fn list_and_map_cycles_are_broken_too() {
        let list = GcList::new(vec![Value::Nil]);
        let map  = GcMap::new(OMap::new());
        map.insert(MapKey::Str("l".into()), Value::List(list.clone()));
        list.set(0, Value::Map(map.clone()));
        let swept = collect_cycles(&[]);
        assert!(swept >= 2);
        assert_eq!(list.len(), 0);
        assert_eq!(map.len(), 0);
    }

    #[test]
    fn non_cyclic_garbage_is_not_double_counted_as_a_problem() {
        // Звичайне (нециклічне) сміття вже звільнене ref-counting до виклику
        // collect_cycles — воно не мало б навіть потрапити в підрахунок,
        // бо Drop уже прибрав його з реєстру (is_alive() == false).
        { let _tmp = GcList::new(vec![Value::Num(1.0)]); }
        let swept = collect_cycles(&[]);
        assert_eq!(swept, 0, "нециклічне сміття не повинно рахуватись тут — воно вже звільнене");
    }
}

#[cfg(test)]
mod cycle_scale_tests {
    use super::*;
    use crate::vm::Value;

    #[test]
    fn many_independent_map_pairs_are_all_freed() {
        let before = gc_stats();
        for _ in 0..100 {
            let a = GcMap::new(OMap::new());
            let b = GcMap::new(OMap::new());
            a.insert(MapKey::Str("next".into()), Value::Map(b.clone()));
            b.insert(MapKey::Str("prev".into()), Value::Map(a.clone()));
            // a, b виходять з області видимості тут — цикл, недосяжний ззовні.
        }
        let leaked = gc_stats();
        assert_eq!(leaked.live_objects - before.live_objects, 200, "усі 200 мали лишитись живими (цикл)");

        let swept = collect_cycles(&[]);
        let cleaned = gc_stats();
        eprintln!("swept={} live_before={} live_after={}", swept, leaked.live_objects, cleaned.live_objects);
        assert_eq!(cleaned.live_objects, before.live_objects, "усі 200 мали звільнитись, лишилось {}", cleaned.live_objects - before.live_objects);
    }

    #[test]
    fn collect_cycles_in_one_thread_never_touches_another_threads_objects() {
        // Регресія для вади, яку знайшов CI (Linux/Windows): реєстр був ГЛОБАЛЬНИМ,
        // тож збирач у одному потоці очищав живі об'єкти іншого потоку/VM.
        use std::sync::mpsc;
        let (ready_tx, ready_rx) = mpsc::channel();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel();

        let owner = std::thread::spawn(move || {
            // Цей потік тримає цикл, НЕдосяжний з жодних "коренів" — для ЧУЖОГО
            // збирача він мав би бути сміттям, але він належить цьому потоку.
            let a = GcMap::new(OMap::new());
            let b = GcMap::new(OMap::new());
            a.insert(MapKey::Str("next".into()), crate::vm::Value::Map(b.clone()));
            b.insert(MapKey::Str("prev".into()), crate::vm::Value::Map(a.clone()));
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();             // чекаємо, поки інший потік відбудує збирач
            done_tx.send((a.len(), b.len())).unwrap();
        });

        ready_rx.recv().unwrap();
        let swept_elsewhere = collect_cycles(&[]);   // ІНШИЙ потік: нічого спільного з owner
        go_tx.send(()).unwrap();
        let (alen, blen) = done_rx.recv().unwrap();
        owner.join().unwrap();

        assert_eq!(alen, 1, "чужий збирач спорожнив об'єкт іншого потоку");
        assert_eq!(blen, 1, "чужий збирач спорожнив об'єкт іншого потоку");
        let _ = swept_elsewhere;
    }

    // ----- Витік реєстру (знайдено soak-тестом) -----

    #[test]
    fn registry_stays_bounded_when_objects_die() {
        // Раніше кожен знищений об'єкт лишав у реєстрі Weak (і пам'ять під Arc) НАЗАВЖДИ:
        // 200 000 короткоживучих Map давали 200 000 дескрипторів. Тепер реєстр обмежений
        // кількістю ЖИВИХ об'єктів плюс поріг прибирання.
        for i in 0..200_000usize {
            let _m = GcMap::empty();
            let _l = GcList::new(vec![crate::vm::Value::Num(i as f64)]);
        }
        let n = registry_len();
        assert!(n <= 4 * PRUNE_MIN, "реєстр розрісся до {n} дескрипторів, хоча живих об'єктів немає");
    }

    #[test]
    fn pruning_keeps_live_objects_and_cycles_collectable() {
        // Живі об'єкти не втрачаються при прибиранні, а цикл усе ще збирається.
        let keep: Vec<GcList> = (0..10_000).map(|i| GcList::new(vec![crate::vm::Value::Num(i as f64)])).collect();
        let (wa, wb);
        {
            let a = GcList::new(vec![]);
            let b = GcList::new(vec![]);
            a.0.lock().unwrap().push(crate::vm::Value::List(b.clone()));
            b.0.lock().unwrap().push(crate::vm::Value::List(a.clone()));
            wa = Arc::downgrade(&a.0);
            wb = Arc::downgrade(&b.0);
        } // a і b недосяжні, але тримають одне одного
        assert!(wa.upgrade().is_some() && wb.upgrade().is_some(), "цикл мав вижити без збирача");
        for _ in 0..50_000 { let _t = GcMap::empty(); } // кілька циклів прибирання
        assert!(registry_len() >= keep.len(), "живі об'єкти не мають зникати з реєстру");
        let roots: Vec<crate::vm::Value> = keep.iter().cloned().map(crate::vm::Value::List).collect();
        assert!(collect_cycles(&roots) >= 1, "цикл із двох списків має збиратись і після прибирання реєстру");
        assert!(wa.upgrade().is_none() && wb.upgrade().is_none(), "обидва вузли циклу мають бути звільнені");
        assert!(keep.iter().all(|l| l.0.lock().unwrap().len() == 1), "корені не чіпаємо");
    }
}
