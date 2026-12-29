//! `parallelMap(f, items[, workers])` — виконання на кількох ядрах.
//!
//! Модель ізоляції (як у Erlang/Web Workers, а не «спільна пам'ять»): кожен робочий потік має
//! СВОЮ `VM`, а значення між потоками передаються ГЛИБОКОЮ КОПІЄЮ (`Transfer`). Тому:
//!   * гонок за даними немає за побудовою — потоки не діляться жодним об'єктом мови;
//!   * `Value` (з `Arc<Mutex<..>>` і потоково-локальним реєстром GC) ніколи не перетинає межу
//!     потоків — перетинає лише `Transfer`, що складається з простих даних;
//!   * зміна списку/struct усередині `f` НЕ видна викликачеві (передається копія) —
//!     результат повертається лише значенням.
//!
//! Планувальник VM не блокується: задача, що викликала `parallelMap`, призупиняється
//! (як на мережевому запиті), а решта кооперативних задач і HTTP-сервер працюють далі.

use std::cell::Cell;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::compiler::bytecode::Module;
use crate::gc::{GcList, GcMap, MapKey, OMap};
use crate::vm::{OberihStruct, RuntimeError, Value, VM};

/// Максимальна вкладеність значення, яке передається між потоками (захист від патологічних
/// структур; цикли відловлюються окремо й дають зрозумілу помилку).
const MAX_TRANSFER_DEPTH: usize = 1000;

/// Верхня межа `workers`, яку можна запросити явно.
pub const MAX_WORKERS: usize = 64;

thread_local! {
    /// `true` у робочих потоках `parallelMap`: вкладений `parallelMap` усередині `f` виконується
    /// одним потоком, щоб кількість потоків не росла множенням (ядра × ядра).
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Значення, яке безпечно віддати іншому потоку: лише прості дані, жодних `Arc<Mutex>` мови.
#[derive(Debug, Clone)]
pub enum Transfer {
    Num(f64),
    Str(String),
    Bool(bool),
    Nil,
    Int(i64),
    Bytes(std::sync::Arc<Vec<u8>>),
    Ok(Box<Transfer>),
    Err(Box<Transfer>),
    Struct(String, Vec<(String, Transfer)>),
    List(Vec<Transfer>),
    Map(Vec<(MapKey, Transfer)>),
    Fn(String),
    Closure(String, Vec<Transfer>),
    EnumVal(String, String),
    /// Скомпільований регекс незмінний, тож ділити його між потоками безпечно.
    Regex(Arc<crate::regex::Regex>, String),
}

// ------------------------------------------------------------------ Value -> Transfer

pub fn to_transfer(v: &Value) -> Result<Transfer, String> {
    fn go(v: &Value, path: &mut Vec<usize>) -> Result<Transfer, String> {
        if path.len() >= MAX_TRANSFER_DEPTH {
            return Err(format!("вкладеність значення перевищує {}", MAX_TRANSFER_DEPTH));
        }
        // Контейнери тримаємо у `path`, поки обходимо їхній вміст: повторна поява того самого
        // об'єкта на шляху — цикл, який не можна скопіювати (і взяти його замок удруге = дедлок).
        macro_rules! enter {
            ($id:expr) => {{
                let id = $id;
                if path.contains(&id) { return Err("значення містить цикл посилань".to_string()); }
                path.push(id);
            }};
        }
        Ok(match v {
            Value::Num(n)  => Transfer::Num(*n),
            Value::Str(s)  => Transfer::Str(s.clone()),
            Value::Bool(b) => Transfer::Bool(*b),
            Value::Nil     => Transfer::Nil,
            Value::Int(i)  => Transfer::Int(*i),
            Value::Bytes(b) => Transfer::Bytes(b.clone()),
            Value::Ok(x)   => Transfer::Ok(Box::new(go(x, path)?)),
            Value::Err(x)  => Transfer::Err(Box::new(go(x, path)?)),
            Value::Fn(n)   => Transfer::Fn(n.clone()),
            Value::EnumVal(e, var) => Transfer::EnumVal(e.clone(), var.clone()),
            Value::Regex(re, src)  => Transfer::Regex(re.clone(), src.clone()),
            Value::Closure(n, captured) => {
                let mut out = Vec::with_capacity(captured.len());
                for c in captured { out.push(go(c, path)?); }
                Transfer::Closure(n.clone(), out)
            }
            Value::List(l) => {
                enter!(l.ptr_id());
                // Знімок під замком, обхід — уже без нього.
                let items: Vec<Value> = l.0.lock().unwrap().clone();
                let mut out = Vec::with_capacity(items.len());
                for x in &items { out.push(go(x, path)?); }
                path.pop();
                Transfer::List(out)
            }
            Value::Map(m) => {
                enter!(m.ptr_id());
                let entries = m.snapshot();
                let mut out = Vec::with_capacity(entries.len());
                for (k, x) in &entries { out.push((k.clone(), go(x, path)?)); }
                path.pop();
                Transfer::Map(out)
            }
            Value::Struct(s) => {
                enter!(s.ptr_id());
                let fields: Vec<(String, Value)> = s.fields.lock().unwrap().iter().map(|(k, x)| (k.to_string(), x.clone())).collect();
                let mut out = Vec::with_capacity(fields.len());
                for (k, x) in &fields { out.push((k.clone(), go(x, path)?)); }
                path.pop();
                Transfer::Struct(s.type_name.to_string(), out)
            }
            Value::Spawn(_)   => return Err("дескриптор spawn прив'язаний до планувальника свого потоку".to_string()),
            Value::WeakRef(_) => return Err("слабке посилання (WeakRef) не можна передати між потоками".to_string()),
            Value::Chan(_)    => return Err("канал не можна копіювати в ізольований потік (parallelMap); для спільних даних використовуйте spawnParallel".to_string()),
        })
    }
    go(v, &mut Vec::new())
}

// ------------------------------------------------------------------ Transfer -> Value

/// Будує живе значення з копії. Викликається в потоці-ВЛАСНИКУ нового значення, тож об'єкти
/// реєструються в потоково-локальному реєстрі GC саме цього потоку.
pub fn from_transfer(t: &Transfer) -> Value {
    match t {
        Transfer::Num(n)  => Value::Num(*n),
        Transfer::Str(s)  => Value::Str(s.clone()),
        Transfer::Bool(b) => Value::Bool(*b),
        Transfer::Nil     => Value::Nil,
        Transfer::Int(i)  => Value::Int(*i),
        Transfer::Bytes(b) => Value::Bytes(b.clone()),
        Transfer::Ok(x)   => Value::Ok(Box::new(from_transfer(x))),
        Transfer::Err(x)  => Value::Err(Box::new(from_transfer(x))),
        Transfer::Fn(n)   => Value::Fn(n.clone()),
        Transfer::EnumVal(e, v) => Value::EnumVal(e.clone(), v.clone()),
        Transfer::Regex(re, src) => Value::Regex(re.clone(), src.clone()),
        Transfer::Closure(n, c) => Value::Closure(n.clone(), c.iter().map(from_transfer).collect()),
        Transfer::List(items) => Value::List(GcList::new(items.iter().map(from_transfer).collect())),
        Transfer::Map(entries) => {
            let mut m = OMap::new();
            for (k, x) in entries { m.insert(k.clone(), from_transfer(x)); }
            Value::Map(GcMap::new(m))
        }
        Transfer::Struct(name, fields) => {
            // Порядок полів зберігається, ключі інтернуються (див. `vm::intern_field`).
            Value::Struct(OberihStruct::from_pairs(name.as_str(),
                fields.iter().map(|(k, x)| (k.as_str(), from_transfer(x))).collect()))
        }
    }
}

// ------------------------------------------------------------------ завдання

/// Підготовлене завдання: усе, що потрібно робочим потокам, уже скопійоване в `Transfer`.
pub struct ParJob {
    module:  Arc<Module>,
    func:    Transfer,
    items:   Vec<Transfer>,
    workers: usize,
}

impl ParJob {
    pub fn item_count(&self) -> usize { self.items.len() }
}

/// Перевіряє аргументи `parallelMap(f, items[, workers])` і копіює їх для передачі.
pub fn prepare(args: &[Value], module: &Arc<Module>) -> Result<ParJob, String> {
    if args.len() < 2 || args.len() > 3 {
        return Err(format!("parallelMap: потрібно 2 або 3 аргументи (f, items[, workers]), отримано {}", args.len()));
    }
    let func = match &args[0] {
        Value::Fn(name) => {
            if !name.starts_with("__builtin_") && module.find_fn(name).is_none() {
                return Err(format!("parallelMap: функцію '{}' не знайдено", name));
            }
            to_transfer(&args[0]).map_err(|e| format!("parallelMap: перший аргумент: {}", e))?
        }
        Value::Closure(..) => to_transfer(&args[0]).map_err(|e| format!("parallelMap: перший аргумент: {}", e))?,
        other => return Err(format!("parallelMap: перший аргумент має бути функцією, отримано {}", other)),
    };
    let list = match &args[1] {
        Value::List(l) => l.0.lock().unwrap().clone(),
        other => return Err(format!("parallelMap: другий аргумент має бути List, отримано {}", other)),
    };
    let default_workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(MAX_WORKERS);
    let mut workers = match args.get(2) {
        None => default_workers,
        Some(Value::Num(n)) if n.fract() == 0.0 && *n >= 1.0 && *n <= MAX_WORKERS as f64 => *n as usize,
        Some(other) => return Err(format!("parallelMap: workers має бути цілим числом від 1 до {}, отримано {}", MAX_WORKERS, other)),
    };
    if IN_WORKER.with(|c| c.get()) { workers = 1; }
    let mut items = Vec::with_capacity(list.len());
    for (i, v) in list.iter().enumerate() {
        items.push(to_transfer(v).map_err(|e| format!("parallelMap: елемент {}: {}", i, e))?);
    }
    let workers = workers.min(items.len().max(1));
    Ok(ParJob { module: module.clone(), func, items, workers })
}

// ------------------------------------------------------------------ виконання

/// Скільки робочих потоків `parallelMap` одночасно живе в процесі (усі виклики разом).
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

fn worker_budget() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).max(2) * 2
}

/// Бере до `want` потоків із загального бюджету; завжди дає хоча б один, щоб виклик не завис.
fn reserve_workers(want: usize) -> usize {
    let budget = worker_budget();
    loop {
        let cur = ACTIVE_WORKERS.load(Ordering::SeqCst);
        let grant = want.min(budget.saturating_sub(cur)).max(1);
        if ACTIVE_WORKERS.compare_exchange(cur, cur + grant, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
            return grant;
        }
    }
}

struct Reservation(usize);
impl Drop for Reservation {
    fn drop(&mut self) { ACTIVE_WORKERS.fetch_sub(self.0, Ordering::SeqCst); }
}

/// Виконує завдання на кількох потоках. Результати — у порядку ВХОДУ (не завершення).
/// Помилка одного елемента (рантайм-помилка, паніка, значення, яке не можна передати назад)
/// стає `Err` лише для нього; решта елементів не зачіпається.
pub fn run(job: ParJob) -> Vec<Result<Transfer, String>> {
    let n = job.items.len();
    if n == 0 { return Vec::new(); }
    let granted = reserve_workers(job.workers);
    let _reservation = Reservation(granted);

    let ParJob { module, func, items, .. } = job;
    let next = AtomicUsize::new(0);
    let mut slots: Vec<Option<Result<Transfer, String>>> = (0..n).map(|_| None).collect();
    let mut spawn_error: Option<String> = None;

    std::thread::scope(|s| {
        let mut handles = Vec::new();
        for w in 0..granted {
            let spawned = std::thread::Builder::new()
                .name(format!("oberih-par-{}", w))
                // Той самий великий стек, що й у основного потоку: ліміт глибини рекурсії
                // (`MAX_CALL_DEPTH`) підібраний саме під нього. Віртуальна пам'ять не торкається.
                .stack_size(crate::vm::BIG_STACK_SIZE)
                .spawn_scoped(s, || worker(&module, &func, &items, &next));
            match spawned {
                Ok(h)  => handles.push(h),
                Err(e) => { spawn_error = Some(format!("не вдалось створити робочий потік: {}", e)); break; }
            }
        }
        for h in handles {
            if let Ok(done) = h.join() {
                for (i, r) in done { slots[i] = Some(r); }
            }
        }
    });

    slots.into_iter().map(|r| r.unwrap_or_else(|| Err(
        spawn_error.clone().unwrap_or_else(|| "робочий потік аварійно завершився".to_string())
    ))).collect()
}

fn worker(module: &Arc<Module>, func: &Transfer, items: &[Transfer], next: &AtomicUsize) -> Vec<(usize, Result<Transfer, String>)> {
    IN_WORKER.with(|c| c.set(true));
    let mut done = Vec::new();
    let mut vm = VM::with_shared_module(module.clone());
    loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= items.len() { break; }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            // Функція й аргумент копіюються ДЛЯ КОЖНОГО елемента: захоплені замиканням значення
            // не стають прихованим спільним станом між елементами одного потоку.
            let f = from_transfer(func);
            let arg = from_transfer(&items[i]);
            vm.call_value(&f, vec![arg])
        }));
        let result = match outcome {
            Ok(Ok(v)) | Ok(Err(RuntimeError::Return(v))) => to_transfer(&v)
                .map_err(|e| format!("результат не можна передати між потоками: {}", e)),
            Ok(Err(e)) => {
                vm = VM::with_shared_module(module.clone()); // після помилки стан VM не довіряємо
                Err(e.to_string())
            }
            Err(_) => {
                vm = VM::with_shared_module(module.clone());
                Err("внутрішня помилка (паніка в робочому потоці)".to_string())
            }
        };
        done.push((i, result));
    }
    done
}

/// Збирає результат для задачі, що чекала: список `Ok(значення)` / `Err(повідомлення)`.
pub fn results_to_value(results: Vec<Result<Transfer, String>>) -> Value {
    let items = results.into_iter().map(|r| match r {
        Ok(t)  => Value::Ok(Box::new(from_transfer(&t))),
        Err(e) => Value::Err(Box::new(Value::Str(e))),
    }).collect();
    Value::List(GcList::new(items))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn roundtrip(v: &Value) -> Value { from_transfer(&to_transfer(v).unwrap()) }

    #[test]
    fn values_survive_a_roundtrip_through_transfer() {
        let mut fields = HashMap::new();
        fields.insert("x".to_string(), Value::Num(1.5));
        fields.insert("tags".to_string(), Value::List(GcList::new(vec![Value::Str("a".into()), Value::Bool(true), Value::Nil])));
        let s = Value::Struct(OberihStruct::new("P", fields));
        let mut m = OMap::new();
        m.insert(MapKey::Str("k".into()), Value::Ok(Box::new(Value::Num(2.0))));
        m.insert(MapKey::Num(3.0f64.to_bits()), Value::Err(Box::new(Value::Str("e".into()))));
        let all = Value::List(GcList::new(vec![s, Value::Map(GcMap::new(m)), Value::EnumVal("E".into(), "A".into()), Value::Closure("f".into(), vec![Value::Num(7.0)])]));
        let back = roundtrip(&all);
        assert_eq!(format!("{}", all), format!("{}", back));
    }

    #[test]
    fn copy_is_independent_of_the_original() {
        let l = GcList::new(vec![Value::Num(1.0)]);
        let copy = roundtrip(&Value::List(l.clone()));
        l.0.lock().unwrap().push(Value::Num(2.0));
        match copy { Value::List(c) => assert_eq!(c.len(), 1, "зміна оригіналу не має зачіпати копію"), _ => panic!() }
    }

    #[test]
    fn cycles_and_untransferable_values_are_errors_not_hangs() {
        let l = GcList::new(vec![]);
        l.0.lock().unwrap().push(Value::List(l.clone()));
        let e = to_transfer(&Value::List(l.clone())).unwrap_err();
        assert!(e.contains("цикл"), "{e}");
        l.0.lock().unwrap().clear(); // розриваємо цикл, щоб не текла пам'ять у тесті

        let shared = GcList::new(vec![Value::Num(1.0)]);
        let dag = Value::List(GcList::new(vec![Value::List(shared.clone()), Value::List(shared)]));
        assert!(to_transfer(&dag).is_ok(), "один і той самий об'єкт у двох місцях — не цикл");

        let e = to_transfer(&Value::Spawn(crate::vm::SpawnHandle::detached(0))).unwrap_err();
        assert!(e.contains("spawn"), "{e}");
    }
}
