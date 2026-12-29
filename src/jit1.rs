//! Кадр-резидентний JIT (рівень 1): нативний код для БУДЬ-ЯКОЇ функції.
//!
//! Нативний код працює безпосередньо над стеком і локальними змінними кадру інтерпретатора
//! (`Vec<Value>`), тож перейти між ним та інтерпретатором можна на МЕЖІ БУДЬ-ЯКОЇ інструкції:
//! нативний код повертає `ip` інструкції, яку не вміє виконати (виклики, `?`, спавн, рядки,
//! списки-літерали тощо) або чия типова перевірка не пройшла (напр. `+` над рядками), — і
//! інтерпретатор виконує саме її (рівно одну), після чого керування знову віддається нативному
//! коду. Інструкція або виконується нативно ПОВНІСТЮ, або взагалі не чіпає стек (атомарність),
//! тому семантика й помилки лишаються точнісінько інтерпретаторськими.
//!
//! Нативно: константи, локальні змінні, арифметика/порівняння/логіка/бітові операції над числами
//! й bool (з перевіркою типу), переходи, `Dup/Pop/Swap`, доступ до полів struct і елементів
//! списку/Map (через допоміжні Rust-функції зі швидким шляхом). Чисто числові функції додатково
//! мають рівень 2 (src/jit.rs) — регістровий код без стека.
//!
//! Розкладка `Value` (`repr(u8)`) перевіряється при старті; за невідповідності JIT вимикається.

use crate::compiler::bytecode::{CompiledFn, Instr, Module};
use crate::gc::{GcList, GcMap, MapKey, OMap};
use crate::vm::{discard, list_index, FieldSite, OberihStruct, Value, T1_ERROR, T1_PENDING, T1_RET};
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{types, AbiParam, Block, BlockArg, InstBuilder, MemFlagsData, Signature};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Switch};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module as _};
use std::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;

/// `(стек, довжина, ємність, локальні, ip, *довжина_на_виході, контекст) -> ip для інтерпретатора`
/// (спеціальні коди: `T1_RET`, `T1_ERROR`, `ip | T1_PENDING`).
pub type NativeFn = unsafe extern "C" fn(*mut Value, usize, usize, *mut Value, usize, *mut usize, *mut crate::vm::CallCtx) -> usize;

const HOT_ENTRIES: u32 = 20;
const MAX_CODE: usize = 6000;

const ST_COLD: u8 = 0;
const ST_REJECTED: u8 = 1;
const ST_READY: u8 = 2;

#[derive(Default)]
struct E {
    state: AtomicU8,
    count: AtomicU32,
    thresh: AtomicU32,
    ptr: AtomicUsize,
    code_id: AtomicUsize,
    local_count: AtomicUsize,
}

struct Inner {
    module: JITModule,
    fctx: FunctionBuilderContext,
    h_clone: FuncId,
    h_discard: FuncId,
    h_load_index: FuncId,
    h_store_index: FuncId,
    h_load_field: FuncId,
    h_store_field: FuncId,
    h_call: FuncId,
    h_local_field: FuncId,
    h_store_local_field: FuncId,
    h_is_type: FuncId,
    h_op: FuncId,
    h_add_slow: FuncId,
    h_append: FuncId,
    h_load_global: FuncId,
    h_region: FuncId,
    seq: usize,
}
// SAFETY: JITModule тримає сирі вказівники на власну виконувану пам'ять; доступ — під Mutex.
unsafe impl Send for Inner {}

pub struct T1 {
    entries: Vec<E>,
    inner: Mutex<Option<Inner>>,
    disabled: bool,
    /// `OBERIH_JIT_EAGER=1` (для тестів): компілювати кожну функцію з першого входу, без порогу покриття.
    eager: bool,
}

impl std::fmt::Debug for T1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "T1({} fns)", self.entries.len()) }
}
impl Clone for T1 {
    fn clone(&self) -> Self { T1::new(self.entries.len()) }
}

fn code_id(f: &CompiledFn) -> usize { (f.code.as_ptr() as usize) ^ f.code.len().rotate_left(48) }

fn layout_ok() -> bool {
    let sz = std::mem::size_of::<Value>();
    if sz % 8 != 0 || sz < 16 { return false; }
    unsafe {
        let v = Value::Num(1.5);
        let p = &v as *const Value as *const u8;
        if *p != 0 || *(p.add(8) as *const f64) != 1.5 { return false; }
        let t = Value::Bool(true);
        let p = &t as *const Value as *const u8;
        if *p != 1 || *p.add(1) != 1 { return false; }
        let f = Value::Bool(false);
        let p = &f as *const Value as *const u8;
        if *p != 1 || *p.add(1) != 0 { return false; }
        let n = Value::Nil;
        if *(&n as *const Value as *const u8) != 2 { return false; }
        // Рядок — «важкий» тег (> 2).
        let s = Value::Str(String::new());
        if *(&s as *const Value as *const u8) <= 2 { return false; }
    }
    true
}

impl T1 {
    pub fn new(n: usize) -> T1 {
        let disabled = std::env::var("OBERIH_NOJIT").map_or(false, |v| !v.is_empty() && v != "0") || !layout_ok();
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n { entries.push(E::default()); }
        let eager = std::env::var("OBERIH_JIT_EAGER").map_or(false, |v| !v.is_empty() && v != "0");
        T1 { entries, inner: Mutex::new(None), disabled, eager }
    }

    /// Нативний код для кадру функції `idx` (якщо готовий і кадр підходить).
    #[inline(always)]
    pub fn native_for(&self, module: &Module, idx: usize, ip: usize, locals_len: usize) -> Option<NativeFn> {
        // Гарячий шлях: код уже готовий.
        if !self.disabled {
            if let Some(e) = self.entries.get(idx) {
                if e.state.load(Ordering::Acquire) == ST_READY {
                    if locals_len < e.local_count.load(Ordering::Relaxed) { return None; }
                    let f = module.functions.get(idx)?;
                    if e.code_id.load(Ordering::Relaxed) != code_id(f) { return None; }
                    // SAFETY: ptr записано компілятором як адресу нативної функції цієї сигнатури.
                    return Some(unsafe { std::mem::transmute::<usize, NativeFn>(e.ptr.load(Ordering::Acquire)) });
                }
            }
        }
        self.native_for_slow(module, idx, ip, locals_len)
    }

    #[cold]
    #[inline(never)]
    fn native_for_slow(&self, module: &Module, idx: usize, ip: usize, locals_len: usize) -> Option<NativeFn> {
        if self.disabled { return None; }
        let e = self.entries.get(idx)?;
        match e.state.load(Ordering::Acquire) {
            ST_READY => self.native_for(module, idx, ip, locals_len),
            ST_REJECTED => None,
            _ => {
                if ip != 0 { return None; }
                let f = module.functions.get(idx)?;
                if !f.resilience.is_trivial() || f.code.len() > MAX_CODE || f.code.is_empty() {
                    e.state.store(ST_REJECTED, Ordering::Release);
                    return None;
                }
                let mut th = e.thresh.load(Ordering::Relaxed);
                if th == 0 {
                    let loopy = f.code.iter().enumerate().any(|(i, ins)| jump_target(ins).map_or(false, |t| t <= i));
                    th = if loopy || self.eager { 1 } else { HOT_ENTRIES } + 1;
                    e.thresh.store(th, Ordering::Relaxed);
                }
                let n = e.count.fetch_add(1, Ordering::Relaxed) + 1;
                if n + 1 < th { return None; }
                // Покриття: нативно має виконуватись хоча б 40% інструкцій, інакше вхід/вихід
                // коштував би дорожче за інтерпретацію.
                let sup = f.code.iter().filter(|i| supported(i)).count();
                if !self.eager && sup * 5 < f.code.len() * 2 { e.state.store(ST_REJECTED, Ordering::Release); return None; }
                self.compile(module, idx);
                if e.state.load(Ordering::Acquire) == ST_READY { self.native_for(module, idx, ip, locals_len) } else { None }
            }
        }
    }

    fn compile(&self, module: &Module, idx: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let e = &self.entries[idx];
        if e.state.load(Ordering::Acquire) != ST_COLD { return; }
        if guard.is_none() {
            match std::panic::catch_unwind(Inner::create) {
                Ok(Some(i)) => *guard = Some(i),
                _ => { for e in &self.entries { e.state.store(ST_REJECTED, Ordering::Release); } return; }
            }
        }
        let inner = guard.as_mut().unwrap();
        let f = &module.functions[idx];
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.build(module, f)));
        match res {
            Ok(Some(ptr)) => {
                e.ptr.store(ptr, Ordering::Release);
                e.code_id.store(code_id(f), Ordering::Relaxed);
                e.local_count.store(f.local_count, Ordering::Relaxed);
                e.state.store(ST_READY, Ordering::Release);
            }
            _ => {
                e.state.store(ST_REJECTED, Ordering::Release);
                // Після невдалої/паніки генерації модуль міг лишитись у частковому стані — починаємо наново.
                *guard = None;
                for (i, en) in self.entries.iter().enumerate() {
                    if i != idx && en.state.load(Ordering::Acquire) == ST_READY {
                        // Раніше скомпільований код лежав у відкинутому модулі: вимикаємо назавжди.
                        en.state.store(ST_REJECTED, Ordering::Release);
                    }
                }
            }
        }
    }
}

fn jump_target(i: &Instr) -> Option<usize> {
    match i {
        Instr::Jump(t) | Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => Some(*t),
        _ => None,
    }
}

fn supported(i: &Instr) -> bool {
    use Instr::*;
    matches!(i,
        PushNum(_) | PushBool(_) | PushNil | LoadLocal(_) | StoreLocal(_)
        | Add | Sub | Mul | Div | Mod | Neg | BitAnd | BitOr | BitXor | BitNot | Shl | Shr
        | And | Or | Not | Eq | NotEq | Lt | Gt | LtEq | GtEq
        | Jump(_) | JumpIfFalse(_) | JumpIfTrue(_) | Pop | Dup | Swap | Nop | Return | AppendLocal { .. }
        | CallGlobal { .. } | CallMethod { .. } | Call(_) | MakeClosure(..) | LoadGlobal(_)
        | LoadField(_) | StoreField(_) | StoreLocalField { .. } | IsType { .. } | LoadIndex | StoreIndex
        | PushStr(_) | PushEnum(..) | MakeOk | MakeErr | TryUnwrap | MakeStruct { .. } | MakeList(_) | MakeMap(_)
        | MatchVariant(_) | MatchLitNum(_) | MatchLitStr(_) | MatchLitBool(_) | MatchWildcard | UnwrapVariantInto(_) | MakeEnumData { .. } | UnwrapField { .. } | PushInner | PushField(_)
        | NumBin { .. } | NumCmpJmp { .. } | NumOpStore { .. } | LocalsBin { .. } | LocalsCmpJmp { .. } | LocalField { .. })
}

/// Суперінструкція ≡ `LoadLocal(a)`; решта послідовності лишається в байткоді.
fn norm(i: &Instr) -> std::borrow::Cow<'_, Instr> {
    use std::borrow::Cow::*;
    match i {
        Instr::NumBin { a, .. } | Instr::NumCmpJmp { a, .. } | Instr::NumOpStore { a, .. }
        | Instr::LocalsBin { a, .. } | Instr::LocalsCmpJmp { a, .. } | Instr::LocalField { a, .. } => Owned(Instr::LoadLocal(*a)),
        other => Borrowed(other),
    }
}

// ---------------------------------------------------------------------------------------------
// Допоміжні функції (швидкі шляхи; 0 — «не обробляю, інструкцію виконає інтерпретатор»)
// ---------------------------------------------------------------------------------------------

unsafe extern "C" fn h_clone(src: *const Value, dst: *mut Value) {
    std::ptr::write(dst, (*src).clone());
}

unsafe extern "C" fn h_discard(p: *mut Value) {
    discard(std::ptr::read(p));
}

unsafe extern "C" fn h_load_index(sp: *mut Value) -> i64 {
    let idx = sp.sub(1);
    let obj = sp.sub(2);
    let v = match (&*obj, &*idx) {
        (Value::List(l), Value::Num(i)) => match list_index(*i) {
            Ok(iu) => match l.get(iu) { Some(v) => v, None => return 0 },
            Err(_) => return 0,
        },
        (Value::Map(m), key) => match crate::gc::MapKey::from_value(key) {
            Ok(k) => m.get(&k).unwrap_or(Value::Nil),
            Err(_) => return 0,
        },
        _ => return 0,
    };
    let o = std::ptr::read(obj);
    let i = std::ptr::read(idx);
    std::ptr::write(obj, v);
    discard(o);
    discard(i);
    1
}

unsafe extern "C" fn h_store_index(sp: *mut Value) -> i64 {
    let val = sp.sub(1);
    let idx = sp.sub(2);
    let obj = sp.sub(3);
    match (&*obj, &*idx) {
        (Value::List(l), Value::Num(i)) => {
            let Ok(iu) = list_index(*i) else { return 0 };
            let v = std::ptr::read(val);
            match l.try_set(iu, v) {
                Ok(()) => { discard(std::ptr::read(obj)); 1 }
                Err(v) => { std::ptr::write(val, v); 0 }
            }
        }
        (Value::Map(m), key) => {
            let Ok(k) = crate::gc::MapKey::from_value(key) else { return 0 };
            m.insert(k, std::ptr::read(val));
            discard(std::ptr::read(obj));
            discard(std::ptr::read(idx));
            1
        }
        _ => 0,
    }
}

/// `LoadLocal(a); LoadField(name)` без клонування struct (економить Arc-клон і drop): кладе поле на стек.
unsafe extern "C" fn h_local_field(dst: *mut Value, local: *const Value, site: *const FieldSite) -> i64 {
    let site = &*site;
    let field = site.name;
    let v = match &*local {
        Value::Struct(s) => match s.get_at(site) { Some(v) => v, None => return 0 },
        Value::Map(m) => m.get(&crate::gc::MapKey::Str(field.to_string())).unwrap_or(Value::Nil),
        _ => return 0,
    };
    std::ptr::write(dst, v);
    1
}

/// Інструкції створення значень і `match` — через одну допоміжну функцію. Кожна або виконується
/// повністю (1), або нічого не змінює (0) — і тоді її виконає інтерпретатор.
unsafe extern "C" fn h_op(sp: *mut Value, locals: *mut Value, ins: *const Instr) -> i64 {
    use std::ptr::{read, write};
    match &*ins {
        Instr::PushStr(s) => { write(sp, Value::Str(s.clone())); 1 }
        Instr::PushEnum(t, v) => { write(sp, Value::EnumVal(t.clone(), v.clone())); 1 }
        Instr::MakeOk => { let top = sp.sub(1); let v = read(top); write(top, Value::Ok(Box::new(v))); 1 }
        Instr::MakeErr => { let top = sp.sub(1); let v = read(top); write(top, Value::Err(Box::new(v))); 1 }
        Instr::TryUnwrap => {
            let top = sp.sub(1);
            match &*top {
                Value::Err(_) => 0, // поширення помилки — справа інтерпретатора
                Value::Ok(_) => { if let Value::Ok(inner) = read(top) { write(top, *inner); } 1 }
                _ => 1,
            }
        }
        Instr::MakeList(n) => {
            let base = sp.sub(*n);
            let elems: Vec<Value> = (0..*n).map(|i| read(base.add(i))).collect();
            write(base, Value::List(GcList::new(elems)));
            1
        }
        Instr::MakeClosure(name, n) => {
            let base = sp.sub(*n);
            let caps: Vec<Value> = (0..*n).map(|i| read(base.add(i))).collect();
            write(base, Value::Closure(name.clone(), caps));
            1
        }
        Instr::MakeStruct { name, field_names } => {
            let n = field_names.len();
            let base = sp.sub(n);
            let vals: Vec<Value> = (0..n).map(|i| read(base.add(i))).collect();
            let fields = field_names.iter().cloned().zip(vals.into_iter());
            write(base, Value::Struct(OberihStruct::new(name.clone(), fields)));
            1
        }
        Instr::MakeMap(n) => {
            let base = sp.sub(*n * 2);
            for i in 0..*n { if MapKey::from_value(&*base.add(2 * i)).is_err() { return 0; } }
            let mut m = OMap::new();
            for i in 0..*n {
                let k = read(base.add(2 * i));
                let v = read(base.add(2 * i + 1));
                if let Ok(key) = MapKey::from_value(&k) { m.insert(key, v); }
            }
            write(base, Value::Map(GcMap::new(m)));
            1
        }
        Instr::MatchVariant(name) => { let m = (*sp.sub(1)).variant_name() == Some(name.as_str()); write(sp, Value::Bool(m)); 1 }
        Instr::MatchLitNum(n) => { let m = matches!(&*sp.sub(1), Value::Num(x) if (x - n).abs() < f64::EPSILON); write(sp, Value::Bool(m)); 1 }
        Instr::MatchLitStr(s) => { let m = matches!(&*sp.sub(1), Value::Str(x) if x == s); write(sp, Value::Bool(m)); 1 }
        Instr::MatchLitBool(b) => { let m = matches!(&*sp.sub(1), Value::Bool(x) if x == b); write(sp, Value::Bool(m)); 1 }
        Instr::MatchWildcard => { write(sp, Value::Bool(true)); 1 }
        Instr::PushInt(n) => { write(sp, Value::Int(*n)); 1 }
        Instr::PushInner => {
            let inner = (*sp.sub(1)).clone().unwrap_inner();
            write(sp, inner);
            1
        }
        Instr::PushField(idx) => {
            let inner = match &*sp.sub(1) {
                Value::Struct(s) => s.get(&idx.to_string()).unwrap_or(Value::Nil),
                _ => Value::Nil,
            };
            write(sp, inner);
            1
        }
        Instr::MakeEnumData { enum_name, variant, argc } => {
            let base = sp.sub(*argc);
            let vals: Vec<Value> = (0..*argc).map(|i| read(base.add(i))).collect();
            let fields = vals.into_iter().enumerate().map(|(i, v)| (i.to_string(), v));
            write(base, Value::Struct(OberihStruct::new(format!("{}.{}", enum_name, variant), fields)));
            1
        }
        Instr::UnwrapField { idx, slot, pop } => {
            let inner = match &*sp.sub(1) {
                Value::Struct(s) => s.get(&idx.to_string()).unwrap_or(Value::Nil),
                _ => Value::Nil,
            };
            *locals.add(*slot) = inner;
            if *pop { drop(read(sp.sub(1))); }
            1
        }
        Instr::UnwrapVariantInto(slot) => {
            let v = read(sp.sub(1));
            *locals.add(*slot) = v.unwrap_inner();
            1
        }
        _ => 0,
    }
}

/// `LoadGlobal`: ім'я функції користувача чи вбудованої (розв'язано при компіляції).
unsafe extern "C" fn h_load_global(sp: *mut Value, ins: *const Instr, is_user: i64) -> i64 {
    if let Instr::LoadGlobal(name) = &*ins {
        let v = if is_user != 0 { Value::Fn(name.clone()) } else { Value::Fn(format!("__builtin_{}", name)) };
        std::ptr::write(sp, v);
        1
    } else { 0 }
}

/// `+` для рядків (Str+Str, Str+Num, Num+Str) — як в інтерпретаторі; інше — 0.
/// `AppendLocal`: якщо локальна і вершина стека — рядки, дописує на місці й знімає вершину (1), інакше 0.
unsafe extern "C" fn h_append(local: *mut Value, sp: *mut Value) -> i64 {
    let r = sp.sub(1);
    match (&mut *local, &*r) {
        (Value::Str(l), Value::Str(s)) => { l.push_str(s); discard(std::ptr::read(r)); 1 }
        _ => 0,
    }
}

unsafe extern "C" fn h_add_slow(sp: *mut Value) -> i64 {
    let (l, r) = (sp.sub(2), sp.sub(1));
    let out = match (&*l, &*r) {
        (Value::Str(a), Value::Str(b)) => { let mut s = String::with_capacity(a.len() + b.len()); s.push_str(a); s.push_str(b); Value::Str(s) }
        (Value::Str(a), Value::Num(b)) => Value::Str(format!("{}{}", a, *b as i64)),
        (Value::Num(a), Value::Str(b)) => Value::Str(format!("{}{}", *a as i64, b)),
        _ => return 0,
    };
    let (lv, rv) = (std::ptr::read(l), std::ptr::read(r));
    std::ptr::write(l, out);
    discard(lv);
    discard(rv);
    1
}

unsafe extern "C" fn h_load_field(sp: *mut Value, site: *const FieldSite) -> i64 {
    let obj = sp.sub(1);
    let site = &*site;
    let field = site.name;
    let v = match &*obj {
        Value::Struct(s) => match s.get_at(site) { Some(v) => v, None => return 0 },
        Value::Map(m) => m.get(&crate::gc::MapKey::Str(field.to_string())).unwrap_or(Value::Nil),
        _ => return 0,
    };
    let o = std::ptr::read(obj);
    std::ptr::write(obj, v);
    discard(o);
    1
}

unsafe extern "C" fn h_is_type(local: *const Value, ty: *const u8, tl: usize) -> i64 {
    let want = std::str::from_utf8_unchecked(std::slice::from_raw_parts(ty, tl));
    matches!(&*local, Value::Struct(s) if s.type_name.as_str() == want) as i64
}

unsafe extern "C" fn h_store_local_field(sp: *mut Value, local: *const Value, site: *const FieldSite) -> i64 {
    let val = sp.sub(1);
    let site = &*site;
    match &*local {
        Value::Struct(s) => {
            let v = std::ptr::read(val);
            match s.set_at(site, v) { Ok(()) => 1, Err(v) => { std::ptr::write(val, v); 0 } }
        }
        Value::Map(m) => { m.insert(crate::gc::MapKey::Str(site.name.to_string()), std::ptr::read(val)); 1 }
        _ => 0,
    }
}

unsafe extern "C" fn h_store_field(sp: *mut Value, site: *const FieldSite) -> i64 {
    let val = sp.sub(1);
    let obj = sp.sub(2);
    let site = &*site;
    let field = site.name;
    match &*obj {
        Value::Struct(s) => {
            let v = std::ptr::read(val);
            match s.set_at(site, v) {
                Ok(()) => { discard(std::ptr::read(obj)); 1 }
                Err(v) => { std::ptr::write(val, v); 0 }
            }
        }
        Value::Map(m) => {
            m.insert(crate::gc::MapKey::Str(field.to_string()), std::ptr::read(val));
            discard(std::ptr::read(obj));
            1
        }
        _ => 0,
    }
}

// ---------------------------------------------------------------------------------------------
// Генерація коду
// ---------------------------------------------------------------------------------------------

impl Inner {
    fn create() -> Option<Inner> {
        let mut flags = settings::builder();
        flags.set("use_colocated_libcalls", "false").ok()?;
        flags.set("is_pic", "false").ok()?;
        flags.set("opt_level", "speed").ok()?;
        flags.set("enable_verifier", "false").ok()?;
        let isa = cranelift_native::builder().ok()?.finish(settings::Flags::new(flags)).ok()?;
        let mut jb = JITBuilder::with_isa(isa, cranelift_module::default_libcall_names());
        jb.symbol("t1_clone", h_clone as *const u8);
        jb.symbol("t1_discard", h_discard as *const u8);
        jb.symbol("t1_load_index", h_load_index as *const u8);
        jb.symbol("t1_store_index", h_store_index as *const u8);
        jb.symbol("t1_load_field", h_load_field as *const u8);
        jb.symbol("t1_store_field", h_store_field as *const u8);
        jb.symbol("t1_call", crate::vm::t1_call as *const u8);
        jb.symbol("t1_region", crate::vm::t1_region as *const u8);
        jb.symbol("t1_local_field", h_local_field as *const u8);
        jb.symbol("t1_store_local_field", h_store_local_field as *const u8);
        jb.symbol("t1_is_type", h_is_type as *const u8);
        jb.symbol("t1_op", h_op as *const u8);
        jb.symbol("t1_add_slow", h_add_slow as *const u8);
        jb.symbol("t1_append", h_append as *const u8);
        jb.symbol("t1_load_global", h_load_global as *const u8);
        let mut module = JITModule::new(jb);
        let decl = |m: &mut JITModule, n: &str, params: usize, ret: bool| -> Option<FuncId> {
            let mut s = m.make_signature();
            for _ in 0..params { s.params.push(AbiParam::new(types::I64)); }
            if ret { s.returns.push(AbiParam::new(types::I64)); }
            m.declare_function(n, Linkage::Import, &s).ok()
        };
        let h_clone = decl(&mut module, "t1_clone", 2, false)?;
        let h_discard = decl(&mut module, "t1_discard", 1, false)?;
        let h_load_index = decl(&mut module, "t1_load_index", 1, true)?;
        let h_store_index = decl(&mut module, "t1_store_index", 1, true)?;
        let h_load_field = decl(&mut module, "t1_load_field", 2, true)?;
        let h_store_field = decl(&mut module, "t1_store_field", 2, true)?;
        let h_call = decl(&mut module, "t1_call", 3, true)?;
        let h_local_field = decl(&mut module, "t1_local_field", 3, true)?;
        let h_store_local_field = decl(&mut module, "t1_store_local_field", 3, true)?;
        let h_is_type = decl(&mut module, "t1_is_type", 3, true)?;
        let h_op = decl(&mut module, "t1_op", 3, true)?;
        let h_add_slow = decl(&mut module, "t1_add_slow", 1, true)?;
        let h_append = decl(&mut module, "t1_append", 2, true)?;
        let h_load_global = decl(&mut module, "t1_load_global", 3, true)?;
        let h_region = decl(&mut module, "t1_region", 3, true)?;
        Some(Inner { module, fctx: FunctionBuilderContext::new(), h_clone, h_discard, h_load_index, h_store_index, h_load_field, h_store_field, h_call, h_local_field, h_store_local_field, h_is_type, h_op, h_add_slow, h_append, h_load_global, h_region, seq: 0 })
    }

    fn build(&mut self, module: &Module, f: &CompiledFn) -> Option<usize> {
        let n = f.code.len();
        let mut sig: Signature = self.module.make_signature();
        for _ in 0..7 { sig.params.push(AbiParam::new(types::I64)); }
        sig.returns.push(AbiParam::new(types::I64));
        self.seq += 1;
        let id = self.module.declare_function(&format!("oberih_t1_{}", self.seq), Linkage::Export, &sig).ok()?;
        let mut cctx = self.module.make_context();
        cctx.func.signature = sig;
        let tc = self.module.target_config();
        let r_clone = self.module.declare_func_in_func(self.h_clone, &mut cctx.func);
        let r_discard = self.module.declare_func_in_func(self.h_discard, &mut cctx.func);
        let r_load_index = self.module.declare_func_in_func(self.h_load_index, &mut cctx.func);
        let r_store_index = self.module.declare_func_in_func(self.h_store_index, &mut cctx.func);
        let r_load_field = self.module.declare_func_in_func(self.h_load_field, &mut cctx.func);
        let r_store_field = self.module.declare_func_in_func(self.h_store_field, &mut cctx.func);
        let r_call = self.module.declare_func_in_func(self.h_call, &mut cctx.func);
        let r_local_field = self.module.declare_func_in_func(self.h_local_field, &mut cctx.func);
        let r_store_local_field = self.module.declare_func_in_func(self.h_store_local_field, &mut cctx.func);
        let r_is_type = self.module.declare_func_in_func(self.h_is_type, &mut cctx.func);
        let r_op = self.module.declare_func_in_func(self.h_op, &mut cctx.func);
        let r_add_slow = self.module.declare_func_in_func(self.h_add_slow, &mut cctx.func);
        let r_append = self.module.declare_func_in_func(self.h_append, &mut cctx.func);
        let r_load_global = self.module.declare_func_in_func(self.h_load_global, &mut cctx.func);
        let r_region = self.module.declare_func_in_func(self.h_region, &mut cctx.func);
        // Заголовки циклів: ip -> слот регіону. Регіон — від заголовка до останнього зворотного переходу на нього.
        let fn_idx = {
            let base = module.functions.as_ptr() as usize;
            let me = f as *const CompiledFn as usize;
            let sz = std::mem::size_of::<CompiledFn>();
            if me >= base && (me - base) % sz == 0 && (me - base) / sz < module.functions.len() { Some((me - base) / sz) } else { None }
        };
        let mut headers: std::collections::HashMap<usize, *const crate::jit::RegionSlot> = std::collections::HashMap::new();
        if let Some(fi) = fn_idx {
            let mut last_back: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
            for (i, ins) in f.code.iter().enumerate() {
                let t = match norm(ins).as_ref() { Instr::Jump(t) | Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => Some(*t), _ => None };
                if let Some(t) = t { if t <= i { let e = last_back.entry(t).or_insert(i); if i > *e { *e = i; } } }
            }
            for (h, e) in last_back {
                if let Some(sp) = module.jit.region_slot(module, fi, h, e) { headers.insert(h, sp); }
            }
        }
        let layout = crate::vm::field_layout();
        let sz = std::mem::size_of::<Value>() as i64;
        let words = (sz / 8) as i32;
        let mf = MemFlagsData::trusted();
        {
            let mut b = FunctionBuilder::new(&mut cctx.func, &mut self.fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let p: Vec<_> = b.block_params(entry).to_vec();
            let (stack, len0, cap, locals, ip0, len_out, ccp) = (p[0], p[1], p[2], p[3], p[4], p[5], p[6]);
            // `sp` — вказівник на перший вільний слот стека (а не індекс): жодних множень в адресах.
            let lenv = b.declare_var(types::I64);
            let off0 = b.ins().imul_imm_s(len0, sz);
            let sp0 = b.ins().iadd(stack, off0);
            b.def_var(lenv, sp0);
            let capoff = b.ins().imul_imm_s(cap, sz);
            let stack_end = b.ins().iadd(stack, capoff);

            let blk: Vec<Block> = (0..=n).map(|_| b.create_block()).collect();
            let exit: Vec<Block> = (0..=n).map(|_| b.create_block()).collect();
            // Блок повторного входу після нативного регіону: диспетчер за ip продовження.
            let disp = if headers.is_empty() { None } else { let d = b.create_block(); b.append_block_param(d, types::I64); Some(d) };

            // Диспетчер входу за `ip`.
            let mut sw = Switch::new();
            for i in 0..n { sw.set_entry(i as u128, blk[i]); }
            sw.emit(&mut b, ip0, exit[n]);

            let zero = {
                // f64 0.0 створюється там, де потрібен (константа дешева).
                ()
            };
            let _ = zero;

            for ip in 0..n {
                b.switch_to_block(blk[ip]);
                let ins = norm(&f.code[ip]);
                let next = blk[ip + 1];
                let ex = exit[ip];
                if let (Some(&slot), Some(dsp)) = (headers.get(&ip), disp) {
                    // Заголовок циклу: якщо слот не відхилено — спробувати виконати весь цикл нативним регіоном.
                    let slotp = b.ins().iconst(types::I64, slot as i64);
                    let stv = b.ins().load(types::I8, mf, slotp, crate::jit::RegionSlot::state_offset() as i32);
                    let rej = b.ins().icmp_imm_s(IntCC::Equal, stv, 1);
                    let (hook, body, neg, chk2) = (b.create_block(), b.create_block(), b.create_block(), b.create_block());
                    b.ins().brif(rej, body, &[], hook, &[]);
                    b.switch_to_block(hook);
                    let rr = b.ins().call(r_region, &[slotp, ccp, locals]);
                    let r = b.inst_results(rr)[0];
                    let isneg = b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0);
                    b.ins().brif(isneg, neg, &[], chk2, &[]);
                    b.switch_to_block(chk2);
                    b.ins().jump(dsp, &[BlockArg::Value(r)]);
                    b.switch_to_block(neg);
                    let is_to = b.ins().icmp_imm_s(IntCC::Equal, r, -2);
                    b.ins().brif(is_to, ex, &[], body, &[]);
                    b.switch_to_block(body);
                }

                macro_rules! len { () => { b.use_var(lenv) } }
                macro_rules! slot_at { ($k:expr) => {{ let l = len!(); b.ins().iadd_imm_s(l, -(($k as i64) * sz)) }} }
                macro_rules! local_addr { ($a:expr) => { b.ins().iadd_imm_s(locals, ($a as i64) * sz) } }
                macro_rules! guard { ($cond:expr) => {{ let ok = b.create_block(); let c = $cond; b.ins().brif(c, ok, &[], ex, &[]); b.switch_to_block(ok); }} }
                macro_rules! guard_cap { () => {{ let l = len!(); let c = b.ins().icmp(IntCC::UnsignedLessThan, l, stack_end); guard!(c); }} }
                macro_rules! set_len_add { ($d:expr) => {{ let l = len!(); let n2 = b.ins().iadd_imm_s(l, ($d as i64) * sz); b.def_var(lenv, n2); }} }
                macro_rules! tag_is { ($addr:expr, $t:expr) => {{ let t = b.ins().load(types::I8, mf, $addr, 0); b.ins().icmp_imm_s(IntCC::Equal, t, $t as i64) }} }
                // Обидва Int (тег 3)? -> блок `yes`, інакше `no`.
                macro_rules! both_int { ($a:expr, $bb:expr, $yes:expr, $no:expr) => {{
                    let ia = tag_is!($a, 3); let ib = tag_is!($bb, 3);
                    let bi = b.ins().band(ia, ib);
                    b.ins().brif(bi, $yes, &[], $no, &[]);
                }} }
                // Int-арифметика зі стрибком в інтерпретатор при переповненні/ділення на нуль:
                // інтерпретатор повторить інструкцію й сам підніме коректну помилку.
                macro_rules! int_op { ($a:expr, $bb:expr, $op:expr) => {{
                    let x = b.ins().load(types::I64, mf, $a, 8);
                    let y = b.ins().load(types::I64, mf, $bb, 8);
                    let r = match $op {
                        Instr::Add => {
                            let r = b.ins().iadd(x, y);
                            let t1 = b.ins().bxor(x, r); let t2 = b.ins().bxor(y, r);
                            let o = b.ins().band(t1, t2);
                            let ok = b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, o, 0);
                            guard!(ok); r
                        }
                        Instr::Sub => {
                            let r = b.ins().isub(x, y);
                            let t1 = b.ins().bxor(x, y); let t2 = b.ins().bxor(x, r);
                            let o = b.ins().band(t1, t2);
                            let ok = b.ins().icmp_imm_s(IntCC::SignedGreaterThanOrEqual, o, 0);
                            guard!(ok); r
                        }
                        Instr::Mul => {
                            let r = b.ins().imul(x, y);
                            let hi = b.ins().smulhi(x, y);
                            let sign = b.ins().sshr_imm_s(r, 63);
                            let ok = b.ins().icmp(IntCC::Equal, hi, sign);
                            guard!(ok); r
                        }
                        _ => {
                            // Div / Mod: y != 0 і не (x == MIN && y == -1)
                            let nz = b.ins().icmp_imm_s(IntCC::NotEqual, y, 0);
                            guard!(nz);
                            let ym1 = b.ins().icmp_imm_s(IntCC::Equal, y, -1);
                            let xmin = b.ins().icmp_imm_s(IntCC::Equal, x, i64::MIN);
                            let bad = b.ins().band(ym1, xmin);
                            let ok = b.ins().icmp_imm_s(IntCC::Equal, bad, 0);
                            guard!(ok);
                            if matches!($op, Instr::Div) { b.ins().sdiv(x, y) } else { b.ins().srem(x, y) }
                        }
                    };
                    b.ins().store(mf, r, $a, 8);
                }} }
                macro_rules! copy_words { ($src:expr, $dst:expr, $n:expr) => {{ for k in 0..$n { let w = b.ins().load(types::I64, mf, $src, (k * 8) as i32); b.ins().store(mf, w, $dst, (k * 8) as i32); } }} }
                // Інлайн-пошук поля struct у локальному `$obj` (однопотоковий режим): у разі невдачі — перехід у `$slow`.
                // Результат — адреса слота значення поля. Кеш індексу/імені — з `FieldSite` (див. vm::FieldSite).
                macro_rules! inline_field_slot { ($obj:expr, $site:expr, $slow:expr, $fl:expr) => {{
                    let fl = $fl;
                    macro_rules! chk { ($c:expr) => {{ let nb = b.create_block(); let c = $c; b.ins().brif(c, nb, &[], $slow, &[]); b.switch_to_block(nb); }} }
                    let mt = b.ins().iconst(types::I64, fl.mt_addr as i64);
                    let mtv = b.ins().load(types::I8, mf, mt, 0);
                    chk!(b.ins().icmp_imm_s(IntCC::Equal, mtv, 0));
                    let t = b.ins().load(types::I8, mf, $obj, 0);
                    chk!(b.ins().icmp_imm_s(IntCC::Equal, t, fl.tag));
                    let arc = b.ins().load(types::I64, mf, $obj, fl.arc_off);
                    let vptr = b.ins().load(types::I64, mf, arc, 16 + fl.items_ptr_off);
                    let vlen = b.ins().load(types::I64, mf, arc, 16 + fl.items_len_off);
                    let cellp = b.ins().iconst(types::I64, &$site.cell as *const _ as i64);
                    let cell = b.ins().load(types::I64, mf, cellp, 0);
                    let mask = b.ins().iconst(types::I64, 0xFFFF);
                    let idx = b.ins().band(cell, mask);
                    chk!(b.ins().icmp(IntCC::UnsignedLessThan, idx, vlen));
                    let strd = b.ins().iconst(types::I64, fl.stride);
                    let off = b.ins().imul(idx, strd);
                    let slot = b.ins().iadd(vptr, off);
                    let nm = b.ins().load(types::I64, mf, slot, fl.name_off);
                    let nm16 = b.ins().iadd_imm_s(nm, 16);
                    let kp = b.ins().iconst(types::I64, &$site.kptr as *const _ as i64);
                    let kv = b.ins().load(types::I64, mf, kp, 0);
                    chk!(b.ins().icmp(IntCC::Equal, nm16, kv));
                    b.ins().iadd_imm_s(slot, fl.val_off as i64)
                }} }
                macro_rules! fall { () => { b.ins().jump(next, &[]); } }

                match &*ins {
                    Instr::PushNum(c) => {
                        guard_cap!();
                        let d = len!();
                        let t = b.ins().iconst(types::I8, 0); b.ins().store(mf, t, d, 0);
                        let v = b.ins().f64const(*c); b.ins().store(mf, v, d, 8);
                        set_len_add!(1); fall!();
                    }
                    Instr::PushInt(c) => {
                        guard_cap!();
                        let d = len!();
                        let t = b.ins().iconst(types::I8, 3); b.ins().store(mf, t, d, 0);
                        let v = b.ins().iconst(types::I64, *c); b.ins().store(mf, v, d, 8);
                        set_len_add!(1); fall!();
                    }
                    Instr::PushBool(x) => {
                        guard_cap!();
                        let d = len!();
                        let t = b.ins().iconst(types::I8, 1); b.ins().store(mf, t, d, 0);
                        let v = b.ins().iconst(types::I8, *x as i64); b.ins().store(mf, v, d, 1);
                        set_len_add!(1); fall!();
                    }
                    Instr::PushNil => {
                        guard_cap!();
                        let d = len!();
                        let t = b.ins().iconst(types::I8, 2); b.ins().store(mf, t, d, 0);
                        set_len_add!(1); fall!();
                    }
                    Instr::LoadLocal(a) if matches!(f.code.get(ip + 1), Some(Instr::LoadField(_))) => {
                        // Пара `LoadLocal; LoadField` → одна допоміжна функція без клонування struct.
                        let Some(Instr::LoadField(fname)) = f.code.get(ip + 1) else { return None };
                        guard_cap!();
                        let dst = len!();
                        let src = local_addr!(*a);
                        let fsite = crate::vm::FieldSite::leak(fname);
                        let site = b.ins().iconst(types::I64, fsite as *const _ as i64);
                        let slow = b.create_block(); let done = b.create_block();
                        if let Some(fl) = layout {
                            let val = inline_field_slot!(src, fsite, slow, fl);
                            let vt = b.ins().load(types::I8, mf, val, 0);
                            let light = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, vt, 3);
                            let fast = b.create_block();
                            b.ins().brif(light, fast, &[], slow, &[]);
                            b.switch_to_block(fast);
                            copy_words!(val, dst, 2);
                            b.ins().jump(done, &[]);
                        } else { b.ins().jump(slow, &[]); }
                        b.switch_to_block(slow);
                        let r = b.ins().call(r_local_field, &[dst, src, site]);
                        let ok = b.inst_results(r)[0];
                        guard!(ok);
                        b.ins().jump(done, &[]);
                        b.switch_to_block(done);
                        set_len_add!(1);
                        b.ins().jump(blk[ip + 2], &[]);
                    }
                    Instr::LoadLocal(_) | Instr::Dup => {
                        guard_cap!();
                        let src = if let Instr::LoadLocal(a) = &*ins { local_addr!(*a) } else { slot_at!(1) };
                        let dst = len!();
                        let tag = b.ins().load(types::I8, mf, src, 0);
                        let light = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, tag, 3);
                        let lb = b.create_block(); let hb = b.create_block(); let jb = b.create_block();
                        b.ins().brif(light, lb, &[], hb, &[]);
                        b.switch_to_block(lb); copy_words!(src, dst, 2); b.ins().jump(jb, &[]);
                        b.switch_to_block(hb); b.ins().call(r_clone, &[src, dst]); b.ins().jump(jb, &[]);
                        b.switch_to_block(jb);
                        set_len_add!(1); fall!();
                    }
                    Instr::StoreLocal(a) => {
                        let top = slot_at!(1);
                        let dst = local_addr!(*a);
                        let otag = b.ins().load(types::I8, mf, dst, 0);
                        let heavy = b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, otag, 3);
                        let hb = b.create_block(); let jb = b.create_block();
                        b.ins().brif(heavy, hb, &[], jb, &[]);
                        b.switch_to_block(hb); b.ins().call(r_discard, &[dst]); b.ins().jump(jb, &[]);
                        b.switch_to_block(jb);
                        copy_words!(top, dst, words);
                        set_len_add!(-1); fall!();
                    }
                    Instr::Pop => {
                        let top = slot_at!(1);
                        let tag = b.ins().load(types::I8, mf, top, 0);
                        let heavy = b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, tag, 3);
                        let hb = b.create_block(); let jb = b.create_block();
                        b.ins().brif(heavy, hb, &[], jb, &[]);
                        b.switch_to_block(hb); b.ins().call(r_discard, &[top]); b.ins().jump(jb, &[]);
                        b.switch_to_block(jb);
                        set_len_add!(-1); fall!();
                    }
                    Instr::Swap => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let mut av = vec![]; let mut bv = vec![];
                        for k in 0..words { av.push(b.ins().load(types::I64, mf, a, k * 8)); bv.push(b.ins().load(types::I64, mf, bb, k * 8)); }
                        for k in 0..words { b.ins().store(mf, bv[k as usize], a, k * 8); b.ins().store(mf, av[k as usize], bb, k * 8); }
                        fall!();
                    }
                    Instr::Nop => { fall!(); }
                    Instr::AppendLocal { slot, skip } => {
                        if *slot >= f.local_count || ip + 1 + *skip > n { return None; }
                        let la = local_addr!(*slot);
                        let sp = len!();
                        let rr = b.ins().call(r_append, &[la, sp]);
                        let ok = b.inst_results(rr)[0];
                        let done = b.create_block();
                        b.ins().brif(ok, done, &[], next, &[]);
                        b.switch_to_block(done);
                        set_len_add!(-1);
                        b.ins().jump(blk[ip + 1 + *skip], &[]);
                    }
                    Instr::Add => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let ta = tag_is!(a, 0); let tb = tag_is!(bb, 0);
                        let both = b.ins().band(ta, tb);
                        let (fast, slow, join) = (b.create_block(), b.create_block(), b.create_block());
                        let (chk, ifast) = (b.create_block(), b.create_block());
                        b.ins().brif(both, fast, &[], chk, &[]);
                        b.switch_to_block(fast);
                        let x = b.ins().load(types::F64, mf, a, 8);
                        let y = b.ins().load(types::F64, mf, bb, 8);
                        let r = b.ins().fadd(x, y);
                        b.ins().store(mf, r, a, 8);
                        b.ins().jump(join, &[]);
                        b.switch_to_block(chk);
                        both_int!(a, bb, ifast, slow);
                        b.switch_to_block(ifast);
                        int_op!(a, bb, Instr::Add);
                        b.ins().jump(join, &[]);
                        b.switch_to_block(slow);
                        let sp = len!();
                        let rr = b.ins().call(r_add_slow, &[sp]);
                        let ok = b.inst_results(rr)[0];
                        let okb = b.create_block();
                        b.ins().brif(ok, okb, &[], ex, &[]);
                        b.switch_to_block(okb);
                        b.ins().jump(join, &[]);
                        b.switch_to_block(join);
                        set_len_add!(-1); fall!();
                    }
                    Instr::PushStr(_) | Instr::PushEnum(..) | Instr::MakeOk | Instr::MakeErr | Instr::TryUnwrap
                    | Instr::MakeList(_) | Instr::MakeClosure(..) | Instr::MakeStruct { .. } | Instr::MakeMap(_) | Instr::MatchVariant(_)
                    | Instr::MatchLitNum(_) | Instr::MatchLitStr(_) | Instr::MatchLitBool(_) | Instr::MatchWildcard
                    | Instr::UnwrapVariantInto(_) | Instr::MakeEnumData { .. } | Instr::UnwrapField { .. } | Instr::PushInner | Instr::PushField(_) => {
                        let delta: i64 = match &*ins {
                            Instr::PushStr(_) | Instr::PushEnum(..) | Instr::MatchVariant(_) | Instr::MatchLitNum(_)
                            | Instr::MatchLitStr(_) | Instr::MatchLitBool(_) | Instr::MatchWildcard => 1,
                            Instr::MakeOk | Instr::MakeErr | Instr::TryUnwrap => 0,
                            Instr::MakeList(n) => 1 - *n as i64,
                            Instr::MakeClosure(_, n) => 1 - *n as i64,
                            Instr::MakeStruct { field_names, .. } => 1 - field_names.len() as i64,
                            Instr::MakeMap(n) => 1 - 2 * *n as i64,
                            Instr::MakeEnumData { argc, .. } => 1 - *argc as i64,
                            Instr::UnwrapField { pop, .. } => if *pop { -1 } else { 0 },
                            Instr::PushInner | Instr::PushField(_) => 1,
                            _ => -1,
                        };
                        if let Instr::UnwrapVariantInto(slot) | Instr::UnwrapField { slot, .. } = &*ins { if *slot >= f.local_count { return None; } }
                        guard_cap!();
                        let sp = len!();
                        let insp = b.ins().iconst(types::I64, &f.code[ip] as *const Instr as i64);
                        let rr = b.ins().call(r_op, &[sp, locals, insp]);
                        let ok = b.inst_results(rr)[0];
                        guard!(ok);
                        set_len_add!(delta); fall!();
                    }
                    Instr::Sub | Instr::Mul | Instr::Div | Instr::Mod => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let ta = tag_is!(a, 0); let tb = tag_is!(bb, 0);
                        let both = b.ins().band(ta, tb);
                        let (numb, chk, intb, join) = (b.create_block(), b.create_block(), b.create_block(), b.create_block());
                        b.ins().brif(both, numb, &[], chk, &[]);
                        b.switch_to_block(chk);
                        both_int!(a, bb, intb, ex);
                        b.switch_to_block(intb);
                        match &*ins { Instr::Sub => int_op!(a, bb, Instr::Sub), Instr::Mul => int_op!(a, bb, Instr::Mul),
                                      Instr::Div => int_op!(a, bb, Instr::Div), _ => int_op!(a, bb, Instr::Mod) }
                        b.ins().jump(join, &[]);
                        b.switch_to_block(numb);
                        let x = b.ins().load(types::F64, mf, a, 8);
                        let y = b.ins().load(types::F64, mf, bb, 8);
                        if matches!(&*ins, Instr::Div | Instr::Mod) {
                            let z = b.ins().f64const(0.0);
                            let nz = b.ins().fcmp(FloatCC::NotEqual, y, z);
                            guard!(nz);
                        }
                        let r = match &*ins {
                            Instr::Add => b.ins().fadd(x, y), Instr::Sub => b.ins().fsub(x, y),
                            Instr::Mul => b.ins().fmul(x, y),
                            Instr::Mod => { let (v, okc) = crate::jit::emit_fmod(&mut b, x, y); guard!(okc); v }
                            _ => b.ins().fdiv(x, y),
                        };
                        b.ins().store(mf, r, a, 8);
                        b.ins().jump(join, &[]);
                        b.switch_to_block(join);
                        set_len_add!(-1); fall!();
                    }
                    Instr::Neg => {
                        let a = slot_at!(1);
                        let t = tag_is!(a, 0); guard!(t);
                        let x = b.ins().load(types::F64, mf, a, 8);
                        let r = b.ins().fneg(x); b.ins().store(mf, r, a, 8);
                        fall!();
                    }
                    Instr::Lt | Instr::Gt | Instr::LtEq | Instr::GtEq | Instr::Eq | Instr::NotEq => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let is_eq = matches!(&*ins, Instr::Eq | Instr::NotEq);
                        let ta = b.ins().load(types::I8, mf, a, 0);
                        let tb = b.ins().load(types::I8, mf, bb, 0);
                        let res;
                        // Int-гілка: обидва Int -> порівняння цілих; результат передається в блок `cj`.
                        let (cj, intc, rest) = (b.create_block(), b.create_block(), b.create_block());
                        b.append_block_param(cj, types::I8);
                        both_int!(a, bb, intc, rest);
                        b.switch_to_block(intc);
                        {
                            let x = b.ins().load(types::I64, mf, a, 8);
                            let y = b.ins().load(types::I64, mf, bb, 8);
                            let cc = match &*ins { Instr::Lt => IntCC::SignedLessThan, Instr::Gt => IntCC::SignedGreaterThan,
                                Instr::LtEq => IntCC::SignedLessThanOrEqual, Instr::GtEq => IntCC::SignedGreaterThanOrEqual,
                                Instr::Eq => IntCC::Equal, _ => IntCC::NotEqual };
                            let r = b.ins().icmp(cc, x, y);
                            b.ins().jump(cj, &[BlockArg::Value(r)]);
                        }
                        b.switch_to_block(rest);
                        if !is_eq {
                            let z = b.ins().iconst(types::I8, 0);
                            let na = b.ins().icmp(IntCC::Equal, ta, z); let nb = b.ins().icmp(IntCC::Equal, tb, z);
                            let both = b.ins().band(na, nb); guard!(both);
                            let x = b.ins().load(types::F64, mf, a, 8);
                            let y = b.ins().load(types::F64, mf, bb, 8);
                            let cc = match &*ins { Instr::Lt => FloatCC::LessThan, Instr::Gt => FloatCC::GreaterThan, Instr::LtEq => FloatCC::LessThanOrEqual, _ => FloatCC::GreaterThanOrEqual };
                            res = b.ins().fcmp(cc, x, y);
                        } else {
                            // Num==Num або Bool==Bool; інші комбінації (Nil, рядки, ...) — інтерпретатор.
                            let same = b.ins().icmp(IntCC::Equal, ta, tb);
                            let le1 = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, ta, 1);
                            let ok = b.ins().band(same, le1); guard!(ok);
                            let x = b.ins().load(types::F64, mf, a, 8);
                            let y = b.ins().load(types::F64, mf, bb, 8);
                            let en = b.ins().fcmp(FloatCC::Equal, x, y);
                            let ba = b.ins().load(types::I8, mf, a, 1); let bb2 = b.ins().load(types::I8, mf, bb, 1);
                            let eb = b.ins().icmp(IntCC::Equal, ba, bb2);
                            let isnum = b.ins().icmp_imm_s(IntCC::Equal, ta, 0);
                            let e = b.ins().select(isnum, en, eb);
                            res = if matches!(&*ins, Instr::Eq) { e } else { b.ins().bxor_imm_s(e, 1) };
                        }
                        b.ins().jump(cj, &[BlockArg::Value(res)]);
                        b.switch_to_block(cj);
                        let res = b.block_params(cj)[0];
                        let one = b.ins().iconst(types::I8, 1); b.ins().store(mf, one, a, 0);
                        b.ins().store(mf, res, a, 1);
                        set_len_add!(-1); fall!();
                    }
                    Instr::Not => {
                        let a = slot_at!(1);
                        let t = tag_is!(a, 1); guard!(t);
                        let v = b.ins().load(types::I8, mf, a, 1);
                        let r = b.ins().bxor_imm_s(v, 1); b.ins().store(mf, r, a, 1);
                        fall!();
                    }
                    Instr::And | Instr::Or => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let ta = tag_is!(a, 1); let tb = tag_is!(bb, 1);
                        let both = b.ins().band(ta, tb); guard!(both);
                        let x = b.ins().load(types::I8, mf, a, 1); let y = b.ins().load(types::I8, mf, bb, 1);
                        let r = if matches!(&*ins, Instr::And) { b.ins().band(x, y) } else { b.ins().bor(x, y) };
                        b.ins().store(mf, r, a, 1);
                        set_len_add!(-1); fall!();
                    }
                    Instr::BitAnd | Instr::BitOr | Instr::BitXor | Instr::Shl | Instr::Shr => {
                        let a = slot_at!(2); let bb = slot_at!(1);
                        let ta = tag_is!(a, 0); let tb = tag_is!(bb, 0);
                        let both = b.ins().band(ta, tb); guard!(both);
                        let x = b.ins().load(types::F64, mf, a, 8); let y = b.ins().load(types::F64, mf, bb, 8);
                        let xi = bit_int(&mut b, x, ex); let yi = bit_int(&mut b, y, ex);
                        let r = match &*ins {
                            Instr::BitAnd => b.ins().band(xi, yi), Instr::BitOr => b.ins().bor(xi, yi), Instr::BitXor => b.ins().bxor(xi, yi),
                            sh => {
                                let bad = b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, yi, 63);
                                let okb = b.ins().icmp_imm_s(IntCC::Equal, bad, 0); guard!(okb);
                                if matches!(sh, Instr::Shl) { b.ins().ishl(xi, yi) } else { b.ins().sshr(xi, yi) }
                            }
                        };
                        let rf = b.ins().fcvt_from_sint(types::F64, r); b.ins().store(mf, rf, a, 8);
                        set_len_add!(-1); fall!();
                    }
                    Instr::BitNot => {
                        let a = slot_at!(1);
                        let t = tag_is!(a, 0); guard!(t);
                        let x = b.ins().load(types::F64, mf, a, 8);
                        let xi = bit_int(&mut b, x, ex);
                        let r = b.ins().bnot(xi);
                        let rf = b.ins().fcvt_from_sint(types::F64, r); b.ins().store(mf, rf, a, 8);
                        fall!();
                    }
                    Instr::Jump(t) => { if *t > n { return None; } b.ins().jump(blk[*t], &[]); }
                    Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => {
                        if *t > n { return None; }
                        let top = slot_at!(1);
                        let tg = tag_is!(top, 1); guard!(tg);
                        let v = b.ins().load(types::I8, mf, top, 1);
                        set_len_add!(-1);
                        if matches!(&*ins, Instr::JumpIfFalse(_)) { b.ins().brif(v, next, &[], blk[*t], &[]); }
                        else { b.ins().brif(v, blk[*t], &[], next, &[]); }
                    }
                    Instr::Return => {
                        let spv = len!();
                        let bytes = b.ins().isub(spv, stack);
                        let l = b.ins().udiv_imm_s(bytes, sz);
                        b.ins().store(mf, l, len_out, 0);
                        let r = b.ins().iconst(types::I64, T1_RET as i64);
                        b.ins().return_(&[r]);
                    }
                    Instr::LoadGlobal(gname) => {
                        let is_user = module.find_fn_index(gname).is_some();
                        if !is_user && !crate::stdlib::is_builtin(gname) { return None; }
                        guard_cap!();
                        let sp = len!();
                        let insp = b.ins().iconst(types::I64, &f.code[ip] as *const Instr as i64);
                        let u = b.ins().iconst(types::I64, is_user as i64);
                        let rr = b.ins().call(r_load_global, &[sp, insp, u]);
                        let ok = b.inst_results(rr)[0];
                        guard!(ok);
                        set_len_add!(1); fall!();
                    }
                    Instr::CallGlobal { .. } | Instr::CallMethod { .. } | Instr::Call(_) => {
                        let consumed = match &*ins { Instr::CallGlobal { argc, .. } => *argc, Instr::CallMethod { arg_count, .. } => *arg_count + 1, Instr::Call(n) => *n + 1, _ => 0 } as i64;
                        // Інтринсики: чисті числові вбудовані функції (abs/floor/ceil/sqrt/min/max) з аргументами Num
                        // виконуються прямо в нативному коді. Інакше (не Num, помилка, користувацька функція з таким
                        // ім'ям) — звичайний шлях нижче, з тією самою семантикою та повідомленнями про помилки.
                        let intrinsic = match &*ins {
                            Instr::CallGlobal { name, argc, .. } if module.find_fn_index(name).is_none() => match (&**name, *argc) {
                                ("abs", 1) | ("floor", 1) | ("ceil", 1) | ("sqrt", 1) | ("min", 2) | ("max", 2) => Some((name.to_string(), *argc)),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some((iname, iargc)) = intrinsic {
                            let (fastb, generic) = (b.create_block(), b.create_block());
                            let a0 = slot_at!(iargc);
                            let mut ok = tag_is!(a0, 0);
                            if iargc == 2 { let a1 = slot_at!(1); let t1 = tag_is!(a1, 0); ok = b.ins().band(ok, t1); }
                            b.ins().brif(ok, fastb, &[], generic, &[]);
                            b.switch_to_block(fastb);
                            let a0 = slot_at!(iargc);
                            let x = b.ins().load(types::F64, mf, a0, 8);
                            let r = match iname.as_str() {
                                "abs"   => b.ins().fabs(x),
                                "floor" => b.ins().floor(x),
                                "ceil"  => b.ins().ceil(x),
                                "sqrt"  => b.ins().sqrt(x),
                                nm => {
                                    // Семантика f64::min/max: NaN-аргумент ігнорується.
                                    let a1 = slot_at!(1);
                                    let y = b.ins().load(types::F64, mf, a1, 8);
                                    let cc = if nm == "min" { FloatCC::LessThan } else { FloatCC::GreaterThan };
                                    let pick = b.ins().fcmp(cc, x, y);
                                    let xy = b.ins().select(pick, x, y);
                                    let x_nan = b.ins().fcmp(FloatCC::Unordered, x, x);
                                    let y_nan = b.ins().fcmp(FloatCC::Unordered, y, y);
                                    let r1 = b.ins().select(y_nan, x, xy);
                                    b.ins().select(x_nan, y, r1)
                                }
                            };
                            b.ins().store(mf, r, a0, 8);
                            set_len_add!(1 - consumed);
                            fall!();
                            b.switch_to_block(generic);
                        }
                        guard_cap!();
                        let sp = len!();
                        let insp = b.ins().iconst(types::I64, &f.code[ip] as *const Instr as i64);
                        let call = b.ins().call(r_call, &[ccp, sp, insp]);
                        let r = b.inst_results(call)[0];
                        let (b1, b2, b3, done, pend, errb) = (b.create_block(), b.create_block(), b.create_block(), b.create_block(), b.create_block(), b.create_block());
                        let is1 = b.ins().icmp_imm_s(IntCC::Equal, r, 1);
                        b.ins().brif(is1, done, &[], b1, &[]);
                        b.switch_to_block(b1);
                        let is2 = b.ins().icmp_imm_s(IntCC::Equal, r, 2);
                        b.ins().brif(is2, pend, &[], b2, &[]);
                        b.switch_to_block(b2);
                        let is4 = b.ins().icmp_imm_s(IntCC::Equal, r, 4);
                        b.ins().brif(is4, errb, &[], b3, &[]);
                        // 0 і 3: нічого не змінено — віддаємо інструкцію інтерпретатору (3 ще й ставить `timed_out`).
                        b.switch_to_block(b3);
                        b.ins().jump(ex, &[]);
                        // 4: помилка в `cc.error` — стек не змінено.
                        b.switch_to_block(errb);
                        let r = b.ins().iconst(types::I64, T1_ERROR as i64);
                        let l0 = len!();
                        let bytes = b.ins().isub(l0, stack);
                        let l = b.ins().udiv_imm_s(bytes, sz);
                        b.ins().store(mf, l, len_out, 0);
                        b.ins().return_(&[r]);
                        // 2: аргументи спожито, кадри — в `cc.pending`; продовжуємо з наступної інструкції.
                        b.switch_to_block(pend);
                        let sp2 = len!();
                        let sp3 = b.ins().iadd_imm_s(sp2, -(consumed * sz));
                        let bytes = b.ins().isub(sp3, stack);
                        let l = b.ins().udiv_imm_s(bytes, sz);
                        b.ins().store(mf, l, len_out, 0);
                        let r = b.ins().iconst(types::I64, (ip as i64 + 1) | T1_PENDING as i64);
                        b.ins().return_(&[r]);
                        // 1: результат на місці першого аргумента.
                        b.switch_to_block(done);
                        set_len_add!(1 - consumed);
                        fall!();
                    }
                    Instr::LoadIndex => {
                        let l = len!();
                        let r = b.ins().call(r_load_index, &[l]);
                        let ok = b.inst_results(r)[0];
                        guard!(ok);
                        set_len_add!(-1); fall!();
                    }
                    Instr::StoreIndex => {
                        let l = len!();
                        let r = b.ins().call(r_store_index, &[l]);
                        let ok = b.inst_results(r)[0];
                        guard!(ok);
                        set_len_add!(-3); fall!();
                    }
                    Instr::IsType { a, ty } => {
                        guard_cap!();
                        let d = len!();
                        let v = local_addr!(*a);
                        let tname = crate::vm::TypeName::new(ty).as_str();
                        let res = if let Some(fl) = layout {
                            let t = b.ins().load(types::I8, mf, v, 0);
                            let is_s = b.ins().icmp_imm_s(IntCC::Equal, t, fl.tag);
                            let w = b.ins().load(types::I64, mf, v, fl.type_off);
                            let want = b.ins().iconst(types::I64, tname.as_ptr() as i64);
                            let eq = b.ins().icmp(IntCC::Equal, w, want);
                            b.ins().band(is_s, eq)
                        } else {
                            let np = b.ins().iconst(types::I64, tname.as_ptr() as i64);
                            let nl = b.ins().iconst(types::I64, tname.len() as i64);
                            let r = b.ins().call(r_is_type, &[v, np, nl]);
                            let r = b.inst_results(r)[0];
                            b.ins().icmp_imm_s(IntCC::NotEqual, r, 0)
                        };
                        let t = b.ins().iconst(types::I8, 1); b.ins().store(mf, t, d, 0);
                        b.ins().store(mf, res, d, 1);
                        set_len_add!(1); fall!();
                    }
                    Instr::StoreLocalField { a, field } => {
                        let l = len!();
                        let src = local_addr!(*a);
                        let fsite = crate::vm::FieldSite::leak(field);
                        let site = b.ins().iconst(types::I64, fsite as *const _ as i64);
                        let slow = b.create_block(); let done = b.create_block();
                        if let Some(fl) = layout {
                            let val = inline_field_slot!(src, fsite, slow, fl);
                            let vt = b.ins().load(types::I8, mf, val, 0);
                            let top = b.ins().iadd_imm_s(l, -sz);
                            let tt = b.ins().load(types::I8, mf, top, 0);
                            let both = { let c1 = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, vt, 3); let c2 = b.ins().icmp_imm_s(IntCC::UnsignedLessThanOrEqual, tt, 3); b.ins().band(c1, c2) };
                            let fast = b.create_block();
                            b.ins().brif(both, fast, &[], slow, &[]);
                            b.switch_to_block(fast);
                            copy_words!(top, val, 2);
                            b.ins().jump(done, &[]);
                        } else { b.ins().jump(slow, &[]); }
                        b.switch_to_block(slow);
                        let r = b.ins().call(r_store_local_field, &[l, src, site]);
                        let ok = b.inst_results(r)[0];
                        guard!(ok);
                        b.ins().jump(done, &[]);
                        b.switch_to_block(done);
                        set_len_add!(-1); fall!();
                    }
                    Instr::LoadField(fname) | Instr::StoreField(fname) => {
                        let l = len!();
                        let site = b.ins().iconst(types::I64, crate::vm::FieldSite::leak(fname) as *const _ as i64);
                        let is_load = matches!(&*ins, Instr::LoadField(_));
                        let r = b.ins().call(if is_load { r_load_field } else { r_store_field }, &[l, site]);
                        let ok = b.inst_results(r)[0];
                        guard!(ok);
                        if !is_load { set_len_add!(-2); }
                        fall!();
                    }
                    _ => { b.ins().jump(ex, &[]); }
                }
            }
            // blk[n]: кінець коду — віддаємо інтерпретатору.
            b.switch_to_block(blk[n]);
            b.ins().jump(exit[n], &[]);
            if let Some(dsp) = disp {
                b.switch_to_block(dsp);
                let v = b.block_params(dsp)[0];
                let mut sw2 = Switch::new();
                for i in 0..n { sw2.set_entry(i as u128, blk[i]); }
                sw2.emit(&mut b, v, exit[n]);
            }
            for i in 0..=n {
                b.switch_to_block(exit[i]);
                let spv = b.use_var(lenv);
                let bytes = b.ins().isub(spv, stack);
                let l = b.ins().udiv_imm_s(bytes, sz);
                b.ins().store(mf, l, len_out, 0);
                let r = b.ins().iconst(types::I64, i as i64);
                b.ins().return_(&[r]);
            }
            b.seal_all_blocks();
            b.finalize(tc);
        }
        self.module.define_function(id, &mut cctx).ok()?;
        self.module.clear_context(&mut cctx);
        self.module.finalize_definitions().ok()?;
        Some(self.module.get_finalized_function(id) as usize)
    }
}

/// f64 → i64 для бітових операцій; нецілі / завеликі значення — вихід (інтерпретатор дасть помилку).
fn bit_int(b: &mut FunctionBuilder, x: cranelift_codegen::ir::Value, bail: Block) -> cranelift_codegen::ir::Value {
    let t = b.ins().trunc(x);
    let is_int = b.ins().fcmp(FloatCC::Equal, t, x);
    let a = b.ins().fabs(x);
    let lim = b.ins().f64const(9_007_199_254_740_992.0);
    let small = b.ins().fcmp(FloatCC::LessThanOrEqual, a, lim);
    let ok_c = b.ins().band(is_int, small);
    let ok = b.create_block();
    b.ins().brif(ok_c, ok, &[], bail, &[]);
    b.switch_to_block(ok);
    b.ins().fcvt_to_sint(types::I64, x)
}
