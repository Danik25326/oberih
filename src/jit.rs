//! JIT-компілятор (Cranelift) для ЧИСТО ЧИСЛОВИХ функцій.
//!
//! Що компілюється: функції, чиї параметри — числа, а тіло складається лише з арифметики,
//! порівнянь, бітових операцій, логіки, циклів/умов, локальних змінних і викликів інших таких
//! самих функцій (і `floor/ceil/abs/sqrt`). Тип кожного значення (Number чи Bool) виводиться
//! статично потоковим аналізом байткоду; будь-що інше (рядки, списки, struct, `?`, виклики
//! невідомих функцій, друк) — функція лишається в інтерпретаторі.
//!
//! Коректність: JIT-функція ЧИСТА (ніяких побічних ефектів), тому будь-яку нештатну ситуацію
//! (ділення на нуль, нецілий операнд бітової операції, надто глибока рекурсія) вона вирішує
//! «відкотом» (bail): повертає керування, а інтерпретатор виконує той самий виклик з нуля й
//! видає точнісінько ту саму помилку/результат, що й без JIT. Дедлайн задачі перевіряється
//! в циклах і на вході у функції.
//!
//! Керування: змінна середовища `OBERIH_NOJIT=1` вимикає JIT.

use crate::compiler::bytecode::{CompiledFn, Instr, Module};
use crate::vm::Value;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{types, AbiParam, Block, InstBuilder, MemFlagsData, Signature, Type};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module as _};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Скільки викликів «холодної» функції без циклів чекаємо перед компіляцією.
const HOT_CALLS: u32 = 20;
/// Максимальна глибина нативної рекурсії; глибше — відкіт в інтерпретатор (у якого свій ліміт).
const MAX_NATIVE_DEPTH: i64 = 6000;
/// Максимум аргументів нативної функції.
const MAX_ARITY: usize = 6;
/// Скільки викликів після `Bail` виконує інтерпретатор, перш ніж знову пробувати нативний код.
const COOLDOWN_CALLS: u32 = 4096;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Ty { Num, Bool }

/// Результат спроби виконати виклик нативно.
pub enum JitOutcome {
    Value(Value),
    /// Нативний код відмовився (помилка/глибина) — виконати виклик в інтерпретаторі.
    Bail,
    /// Дедлайн задачі минув під час нативного виконання.
    Timeout,
}

#[repr(C)]
struct JitCtx {
    status: i64,
    ticks: i64,
    deadline: Option<Instant>,
}

extern "C" fn jit_poll(ctx: *mut JitCtx) {
    // SAFETY: ctx — живий &mut JitCtx зі стеку `call_native`.
    let c = unsafe { &mut *ctx };
    if let Some(d) = c.deadline {
        if Instant::now() >= d { c.status = 2; }
    }
}

const ST_COLD: u8 = 0;
const ST_REJECTED: u8 = 1;
const ST_READY: u8 = 2;

#[derive(Default)]
struct Entry {
    state: AtomicU8,
    calls: AtomicU32,
    /// 0 — ще не розраховано; інакше поріг компіляції + 1.
    thresh: AtomicU32,
    ptr: AtomicUsize,
    /// `arity | (ret_is_bool << 8)`.
    info: AtomicU32,
    /// Ідентичність байткоду, з якого скомпільовано (вказівник ^ довжина).
    code_id: AtomicUsize,
    /// Після `Bail` (напр. рекурсія глибша за MAX_NATIVE_DEPTH) стільки викликів іде в інтерпретатор,
    /// щоб не повторювати марну нативну спробу на кожному рівні (інакше глибока рекурсія квадратична).
    cool: AtomicU32,
}

#[derive(Clone, Copy)]
struct Info { id: FuncId, arity: usize, ret: Ty }

struct Inner {
    module: JITModule,
    fctx: FunctionBuilderContext,
    poll_id: FuncId,
    compiled: HashMap<usize, Info>,
    rejected: std::collections::HashSet<usize>,
    in_progress: Vec<usize>,
}
// SAFETY: JITModule тримає сирі вказівники на власну виконувану пам'ять; доступ — лише під Mutex.
unsafe impl Send for Inner {}

/// Скільки заходів у заголовок циклу потрібно, щоб скомпілювати регіон (у eager-режимі — 2).
const REGION_HOT: u32 = 40;
/// Скільки заходів після невдалої перевірки типів/відкату пропускаємо.
const REGION_COOLDOWN: u32 = 256;

/// Слот гарячого циклу `[h, e]` функції `fn_idx` (адреса стабільна: слоти не звільняються до кінця Jit).
pub struct RegionSlot {
    /// 0 — холодний, 1 — відхилений, 2 — готовий (значення ST_*); читається з нативного коду tier 1.
    pub state: AtomicU8,
    fn_idx: usize,
    h: usize,
    e: usize,
    entries: AtomicU32,
    cool: AtomicU32,
    mismatches: AtomicU32,
    code: Mutex<Option<RegionCode>>,
}

struct RegionCode { ptr: usize, kinds: Vec<u8>, code_id: usize }

impl RegionSlot {
    pub fn state_offset() -> usize { std::mem::offset_of!(RegionSlot, state) }
}

pub struct Jit {
    entries: Vec<Entry>,
    slots: Mutex<Vec<Box<RegionSlot>>>,
    inner: Mutex<Option<Inner>>,
    disabled: bool,
    eager: bool,
}

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "Jit({} fns)", self.entries.len()) }
}

impl Clone for Jit {
    /// Клон модуля починає з порожнього JIT (скомпільований код прив'язаний до оригіналу).
    fn clone(&self) -> Self { Jit::new(self.entries.len()) }
}

fn code_id(f: &CompiledFn) -> usize { (f.code.as_ptr() as usize) ^ f.code.len().rotate_left(48) }

impl Jit {
    pub fn new(n: usize) -> Jit {
        let disabled = std::env::var("OBERIH_NOJIT").map_or(false, |v| !v.is_empty() && v != "0");
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n { entries.push(Entry::default()); }
        let eager = std::env::var("OBERIH_JIT_EAGER").map_or(false, |v| !v.is_empty() && v != "0");
        Jit { entries, slots: Mutex::new(Vec::new()), inner: Mutex::new(None), disabled, eager }
    }

    /// Спроба виконати виклик `idx` нативно. `None` — функція не компілюється (чи ще холодна).
    pub fn try_call(&self, module: &Module, idx: usize, locals: &[Value], deadline: Option<Instant>) -> Option<JitOutcome> {
        if self.disabled { return None; }
        let e = self.entries.get(idx)?;
        let st = e.state.load(Ordering::Acquire);
        if st == ST_REJECTED { return None; }
        let f = module.functions.get(idx)?;
        if st == ST_COLD {
            if f.arity > MAX_ARITY || !f.resilience.is_trivial() { e.state.store(ST_REJECTED, Ordering::Release); return None; }
            let mut th = e.thresh.load(Ordering::Relaxed);
            if th == 0 {
                let loopy = f.code.iter().enumerate().any(|(i, ins)| jump_target(ins).map_or(false, |t| t <= i));
                th = if loopy || self.eager { 1 } else { HOT_CALLS } + 1;
                e.thresh.store(th, Ordering::Relaxed);
            }
            let n = e.calls.fetch_add(1, Ordering::Relaxed) + 1;
            if n + 1 < th { return None; }
            self.compile(module, idx);
            if e.state.load(Ordering::Acquire) != ST_READY { return None; }
        }
        if e.code_id.load(Ordering::Relaxed) != code_id(f) { return None; }
        if e.cool.load(Ordering::Relaxed) > 0 { e.cool.fetch_sub(1, Ordering::Relaxed); return None; }
        let info = e.info.load(Ordering::Relaxed);
        let arity = (info & 0xFF) as usize;
        if locals.len() < arity { return None; }
        let mut args = [0f64; MAX_ARITY];
        for i in 0..arity {
            match &locals[i] { Value::Num(n) => args[i] = *n, _ => return None }
        }
        let ptr = e.ptr.load(Ordering::Acquire);
        let mut ctx = JitCtx { status: 0, ticks: 0, deadline };
        if let Some(d) = deadline { if Instant::now() >= d { return Some(JitOutcome::Timeout); } }
        let r = unsafe { call_native(ptr, arity, &mut ctx, &args) };
        Some(match ctx.status {
            0 => JitOutcome::Value(if info & 0x100 != 0 { Value::Bool(r != 0.0) } else { Value::Num(r) }),
            2 => JitOutcome::Timeout,
            _ => { e.cool.store(COOLDOWN_CALLS, Ordering::Relaxed); JitOutcome::Bail }
        })
    }

    /// Слот регіону (цикл `[h, e]` у функції `fn_idx`). `None` — JIT вимкнено або регіон явно не підходить.
    pub fn region_slot(&self, module: &Module, fn_idx: usize, h: usize, e: usize) -> Option<*const RegionSlot> {
        if self.disabled { return None; }
        let f = module.functions.get(fn_idx)?;
        if !f.resilience.is_trivial() || e >= f.code.len() || jump_target(&f.code[e]).is_none() { return None; }
        let mut g = self.slots.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(sl) = g.iter().find(|s| s.fn_idx == fn_idx && s.h == h) { return Some(&**sl as *const RegionSlot); }
        let sl = Box::new(RegionSlot {
            state: AtomicU8::new(ST_COLD), fn_idx, h, e,
            entries: AtomicU32::new(0), cool: AtomicU32::new(0), mismatches: AtomicU32::new(0),
            code: Mutex::new(None),
        });
        let ptr = &*sl as *const RegionSlot;
        g.push(sl);
        Some(ptr)
    }

    /// Захід у заголовок циклу. Повертає: ≥ 0 — цикл виконано нативно, продовжити з цього ip (локальні вже записано);
    /// -1 — нічого не змінено, виконувати як зазвичай; -2 — дедлайн минув.
    ///
    /// # Safety
    /// `locals` вказує на `module.functions[slot.fn_idx].local_count` живих значень.
    pub unsafe fn region_run(&self, module: &Module, slot: &RegionSlot, locals: *mut Value, deadline: Option<Instant>) -> i64 {
        let st = slot.state.load(Ordering::Acquire);
        if st == ST_REJECTED { return -1; }
        let Some(f) = module.functions.get(slot.fn_idx) else { return -1 };
        let lv = std::slice::from_raw_parts(locals as *const Value, f.local_count);
        if st == ST_COLD {
            let th = if self.eager { 2 } else { REGION_HOT };
            let n = slot.entries.fetch_add(1, Ordering::Relaxed) + 1;
            if n < th { return -1; }
            self.compile_region(module, slot, lv);
            if slot.state.load(Ordering::Acquire) != ST_READY { return -1; }
        }
        if slot.cool.load(Ordering::Relaxed) > 0 { slot.cool.fetch_sub(1, Ordering::Relaxed); return -1; }
        let (ptr, ok) = {
            let g = slot.code.lock().unwrap_or_else(|p| p.into_inner());
            let Some(c) = g.as_ref() else { return -1 };
            if c.code_id != code_id(f) { return -1; }
            let ok = c.kinds.iter().enumerate().all(|(i, k)| {
                let tag = *(lv.as_ptr().add(i) as *const u8);
                match *k { KIND_NONE => true, KIND_NUM => tag == 0, KIND_BOOL => tag == 1, _ => tag <= 3 }
            });
            (c.ptr, ok)
        };
        if !ok {
            // Типи змінних не збігаються зі скомпільованою версією: пропускаємо, а після кількох разів — відмовляємось.
            slot.cool.store(REGION_COOLDOWN, Ordering::Relaxed);
            if slot.mismatches.fetch_add(1, Ordering::Relaxed) >= 8 { slot.state.store(ST_REJECTED, Ordering::Release); }
            return -1;
        }
        if let Some(d) = deadline { if Instant::now() >= d { return -2; } }
        let mut ctx = JitCtx { status: 0, ticks: 0, deadline };
        let func: extern "C" fn(*mut JitCtx, i64, *mut Value) -> i64 = std::mem::transmute(ptr);
        let r = func(&mut ctx, 0, locals);
        match ctx.status {
            0 => r,
            2 => -2,
            _ => { slot.cool.store(REGION_COOLDOWN, Ordering::Relaxed); -1 }
        }
    }

    fn compile_region(&self, module: &Module, slot: &RegionSlot, locals: &[Value]) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if slot.state.load(Ordering::Acquire) != ST_COLD { return; }
        if guard.is_none() {
            match std::panic::catch_unwind(Inner::create) {
                Ok(Some(i)) => *guard = Some(i),
                _ => { slot.state.store(ST_REJECTED, Ordering::Release); return; }
            }
        }
        let inner = guard.as_mut().unwrap();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            match inner.build_region(module, slot, locals) {
                Ok((id, kinds)) => if inner.module.finalize_definitions().is_ok() { Some((inner.module.get_finalized_function(id) as usize, kinds)) } else { None },
                Err(()) => None,
            }
        }));
        match res {
            Ok(Some((ptr, kinds))) => {
                // Функції, скомпільовані попутно (викликані з циклу), стають доступними й для звичайних викликів.
                let compiled: Vec<(usize, Info)> = inner.compiled.iter().map(|(k, v)| (*k, *v)).collect();
                for (k, info) in compiled {
                    let Some(en) = self.entries.get(k) else { continue };
                    if en.state.load(Ordering::Acquire) == ST_READY { continue; }
                    let p = inner.module.get_finalized_function(info.id) as usize;
                    en.ptr.store(p, Ordering::Release);
                    en.info.store(info.arity as u32 | if info.ret == Ty::Bool { 0x100 } else { 0 }, Ordering::Relaxed);
                    en.code_id.store(code_id(&module.functions[k]), Ordering::Relaxed);
                    en.state.store(ST_READY, Ordering::Release);
                }
                let f = &module.functions[slot.fn_idx];
                *slot.code.lock().unwrap_or_else(|p| p.into_inner()) = Some(RegionCode { ptr, kinds, code_id: code_id(f) });
                slot.state.store(ST_READY, Ordering::Release);
            }
            _ => {
                inner.compiled.retain(|_, _| false);
                slot.state.store(ST_REJECTED, Ordering::Release);
                *guard = None;
            }
        }
    }

    fn compile(&self, module: &Module, idx: usize) {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Перевірка після взяття замка: інший потік міг уже скомпілювати.
        if self.entries[idx].state.load(Ordering::Acquire) != ST_COLD { return; }
        if guard.is_none() {
            match std::panic::catch_unwind(Inner::create) {
                Ok(Some(i)) => *guard = Some(i),
                _ => { self.disable_all(); return; }
            }
        }
        let inner = guard.as_mut().unwrap();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let ok = inner.build(module, idx).is_ok();
            if ok { inner.module.finalize_definitions().is_ok() } else { false }
        }));
        match res {
            Ok(true) => {
                let compiled: Vec<(usize, Info)> = inner.compiled.iter().map(|(k, v)| (*k, *v)).collect();
                for (k, info) in compiled {
                    let Some(en) = self.entries.get(k) else { continue };
                    if en.state.load(Ordering::Acquire) == ST_READY { continue; }
                    let p = inner.module.get_finalized_function(info.id) as usize;
                    en.ptr.store(p, Ordering::Release);
                    en.info.store(info.arity as u32 | if info.ret == Ty::Bool { 0x100 } else { 0 }, Ordering::Relaxed);
                    en.code_id.store(code_id(&module.functions[k]), Ordering::Relaxed);
                    en.state.store(ST_READY, Ordering::Release);
                }
            }
            _ => {
                // Невдача: частково визначені функції лишаються в модулі, але в обіг не йдуть.
                inner.compiled.retain(|_, _| false);
                self.entries[idx].state.store(ST_REJECTED, Ordering::Release);
                // Модуль із недофіналізованими визначеннями непридатний — починаємо наново.
                *guard = None;
            }
        }
    }

    fn disable_all(&self) {
        for e in &self.entries { e.state.store(ST_REJECTED, Ordering::Release); }
    }
}

unsafe fn call_native(ptr: usize, arity: usize, ctx: &mut JitCtx, a: &[f64; MAX_ARITY]) -> f64 {
    use std::mem::transmute as t;
    let c = ctx as *mut JitCtx;
    match arity {
        0 => t::<usize, extern "C" fn(*mut JitCtx, i64) -> f64>(ptr)(c, 0),
        1 => t::<usize, extern "C" fn(*mut JitCtx, i64, f64) -> f64>(ptr)(c, 0, a[0]),
        2 => t::<usize, extern "C" fn(*mut JitCtx, i64, f64, f64) -> f64>(ptr)(c, 0, a[0], a[1]),
        3 => t::<usize, extern "C" fn(*mut JitCtx, i64, f64, f64, f64) -> f64>(ptr)(c, 0, a[0], a[1], a[2]),
        4 => t::<usize, extern "C" fn(*mut JitCtx, i64, f64, f64, f64, f64) -> f64>(ptr)(c, 0, a[0], a[1], a[2], a[3]),
        5 => t::<usize, extern "C" fn(*mut JitCtx, i64, f64, f64, f64, f64, f64) -> f64>(ptr)(c, 0, a[0], a[1], a[2], a[3], a[4]),
        _ => t::<usize, extern "C" fn(*mut JitCtx, i64, f64, f64, f64, f64, f64, f64) -> f64>(ptr)(c, 0, a[0], a[1], a[2], a[3], a[4], a[5]),
    }
}

// ---------------------------------------------------------------------------------------------
// Аналіз байткоду
// ---------------------------------------------------------------------------------------------

fn jump_target(i: &Instr) -> Option<usize> {
    match i {
        Instr::Jump(t) | Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => Some(*t),
        _ => None,
    }
}

/// Суперінструкція ≡ `LoadLocal(a)` (решта послідовності лишається в байткоді як є).
fn norm(i: &Instr) -> std::borrow::Cow<'_, Instr> {
    use std::borrow::Cow::*;
    match i {
        Instr::NumBin { a, .. } | Instr::NumCmpJmp { a, .. } | Instr::NumOpStore { a, .. }
        | Instr::LocalsBin { a, .. } | Instr::LocalsCmpJmp { a, .. } | Instr::LocalField { a, .. } => Owned(Instr::LoadLocal(*a)),
        other => Borrowed(other),
    }
}

#[derive(Clone, PartialEq, Debug)]
struct State { stack: Vec<Ty>, locals: Vec<Option<Ty>> }

#[derive(Clone, Copy)]
#[allow(dead_code)]
enum Callee { User(Info, usize), SelfCall(usize), Floor, Ceil, Abs, Sqrt }

enum Flow { Fall, Jump(usize), Branch(usize), Ret }

impl State {
    fn pop(&mut self) -> Result<Ty, ()> { self.stack.pop().ok_or(()) }
    fn pop_num(&mut self) -> Result<(), ()> { if self.pop()? == Ty::Num { Ok(()) } else { Err(()) } }
    fn pop_bool(&mut self) -> Result<(), ()> { if self.pop()? == Ty::Bool { Ok(()) } else { Err(()) } }
}

/// Злиття станів у точці переходу: стеки мають збігатися; локальна змінна лишається
/// «визначеною» лише з однаковим типом на всіх шляхах.
fn merge(into: &mut State, from: &State) -> Result<bool, ()> {
    if into.stack != from.stack { return Err(()); }
    let mut changed = false;
    for (a, b) in into.locals.iter_mut().zip(&from.locals) {
        if *a != *b && a.is_some() { *a = None; changed = true; }
    }
    Ok(changed)
}

struct Analysis { states: Vec<Option<State>>, ret: Ty, max_depth: usize }

/// Опис регіону (цикл `[h, e]` усередині функції), що компілюється як нативний код у регістрах.
#[derive(Clone)]
struct RegionSpec {
    h: usize,
    e: usize,
    /// Вид кожної локальної на вході: 0 — не використовується, 1 — Num, 2 — Bool, 3 — «легке» невизначене (Nil/Int; лише пишеться).
    kinds: Vec<u8>,
    /// Локальні, які регіон записує (їх треба повернути в пам'ять на виході).
    written: Vec<bool>,
}

const KIND_NONE: u8 = 0;
const KIND_NUM: u8 = 1;
const KIND_BOOL: u8 = 2;
const KIND_LIGHT: u8 = 3;

/// Аналіз регіону: як `analyze`, але старт у `h` з порожнім стеком і типами локальних із `kinds`;
/// переходи за межі `[h, e]` — виходи (стек має бути порожнім).
fn analyze_region(f: &CompiledFn, callees: &HashMap<usize, Callee>, r: &RegionSpec) -> Result<Analysis, ()> {
    let n = f.code.len();
    if r.e >= n || r.h > r.e { return Err(()); }
    let mut states: Vec<Option<State>> = vec![None; n];
    let mut init = State { stack: vec![], locals: vec![None; f.local_count] };
    for (i, k) in r.kinds.iter().enumerate() {
        init.locals[i] = match *k { KIND_NUM => Some(Ty::Num), KIND_BOOL => Some(Ty::Bool), _ => None };
    }
    states[r.h] = Some(init);
    let mut work = vec![r.h];
    let mut max_depth = 0;
    let mut steps = 0usize;
    let mut ret: Option<Ty> = None;
    while let Some(ip) = work.pop() {
        steps += 1;
        if steps > 200_000 { return Err(()); }
        let mut st = states[ip].clone().ok_or(())?;
        let ins = norm(&f.code[ip]);
        if matches!(&*ins, Instr::Return) { return Err(()); }
        let flow = effect(&ins, ip, &mut st, callees, Ty::Num, &mut ret)?;
        max_depth = max_depth.max(st.stack.len());
        let mut targets: Vec<usize> = Vec::new();
        match flow {
            Flow::Fall => targets.push(ip + 1),
            Flow::Jump(t) => targets.push(t),
            Flow::Branch(t) => { targets.push(ip + 1); targets.push(t); }
            Flow::Ret => return Err(()),
        }
        for t in targets {
            if t < r.h || t > r.e {
                // Вихід із регіону: стек порожній; остання інструкція має бути переходом (інакше «падіння» за межу
                // тільки через умовний/безумовний перехід).
                if !st.stack.is_empty() { return Err(()); }
                if t == ip + 1 && ip != r.e { return Err(()); }
                continue;
            }
            match &mut states[t] {
                None => { states[t] = Some(st.clone()); work.push(t); }
                Some(existing) => { if merge(existing, &st)? { work.push(t); } }
            }
        }
    }
    Ok(Analysis { states, ret: Ty::Num, max_depth })
}

fn effect(ins: &Instr, ip: usize, st: &mut State, callees: &HashMap<usize, Callee>, self_ret: Ty, ret: &mut Option<Ty>) -> Result<Flow, ()> {
    use Instr::*;
    Ok(match ins {
        PushNum(_) => { st.stack.push(Ty::Num); Flow::Fall }
        PushBool(_) => { st.stack.push(Ty::Bool); Flow::Fall }
        LoadLocal(a) => { let t = (*st.locals.get(*a).ok_or(())?).ok_or(())?; st.stack.push(t); Flow::Fall }
        StoreLocal(a) => { let t = st.pop()?; *st.locals.get_mut(*a).ok_or(())? = Some(t); Flow::Fall }
        Add | Sub | Mul | Div | Mod => { st.pop_num()?; st.pop_num()?; st.stack.push(Ty::Num); Flow::Fall }
        Neg | BitNot => { st.pop_num()?; st.stack.push(Ty::Num); Flow::Fall }
        BitAnd | BitOr | BitXor | Shl | Shr => { st.pop_num()?; st.pop_num()?; st.stack.push(Ty::Num); Flow::Fall }
        And | Or => { st.pop_bool()?; st.pop_bool()?; st.stack.push(Ty::Bool); Flow::Fall }
        Not => { st.pop_bool()?; st.stack.push(Ty::Bool); Flow::Fall }
        Lt | Gt | LtEq | GtEq => { st.pop_num()?; st.pop_num()?; st.stack.push(Ty::Bool); Flow::Fall }
        Eq | NotEq => { let a = st.pop()?; let b = st.pop()?; if a != b { return Err(()); } st.stack.push(Ty::Bool); Flow::Fall }
        Jump(t) => Flow::Jump(*t),
        JumpIfFalse(t) | JumpIfTrue(t) => { st.pop_bool()?; Flow::Branch(*t) }
        Return => {
            let t = st.pop()?;
            match ret { Some(r) if *r != t => return Err(()), _ => *ret = Some(t) }
            Flow::Ret
        }
        Pop => { st.pop()?; Flow::Fall }
        Dup => { let t = *st.stack.last().ok_or(())?; st.stack.push(t); Flow::Fall }
        Swap => { let a = st.pop()?; let b = st.pop()?; st.stack.push(a); st.stack.push(b); Flow::Fall }
        Nop => Flow::Fall,
        CallGlobal { argc, .. } => {
            let c = callees.get(&ip).ok_or(())?;
            for _ in 0..*argc { st.pop_num()?; }
            let rt = match c {
                Callee::User(i, _) => i.ret,
                Callee::SelfCall(_) => self_ret,
                _ => Ty::Num,
            };
            st.stack.push(rt);
            Flow::Fall
        }
        _ => return Err(()),
    })
}

fn analyze(f: &CompiledFn, callees: &HashMap<usize, Callee>, self_ret: Ty) -> Result<Analysis, ()> {
    let n = f.code.len();
    if n == 0 || f.local_count < f.arity { return Err(()); }
    let mut states: Vec<Option<State>> = vec![None; n];
    let mut init = State { stack: vec![], locals: vec![None; f.local_count] };
    for i in 0..f.arity { init.locals[i] = Some(Ty::Num); }
    states[0] = Some(init);
    let mut work = vec![0usize];
    let mut ret: Option<Ty> = None;
    let mut max_depth = 0;
    let mut steps = 0usize;
    while let Some(ip) = work.pop() {
        steps += 1;
        if steps > 200_000 { return Err(()); }
        let mut st = states[ip].clone().ok_or(())?;
        let ins = norm(&f.code[ip]);
        let flow = effect(&ins, ip, &mut st, callees, self_ret, &mut ret)?;
        max_depth = max_depth.max(st.stack.len());
        let mut targets: Vec<usize> = Vec::new();
        match flow {
            Flow::Fall => targets.push(ip + 1),
            Flow::Jump(t) => targets.push(t),
            Flow::Branch(t) => { targets.push(ip + 1); targets.push(t); }
            Flow::Ret => {}
        }
        for t in targets {
            if t >= n { return Err(()); }
            match &mut states[t] {
                None => { states[t] = Some(st.clone()); work.push(t); }
                Some(existing) => { if merge(existing, &st)? { work.push(t); } }
            }
        }
    }
    Ok(Analysis { states, ret: ret.ok_or(())?, max_depth })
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
        jb.symbol("oberih_jit_poll", jit_poll as *const u8);
        let mut module = JITModule::new(jb);
        let ptr = module.target_config().pointer_type();
        let mut sig = module.make_signature();
        sig.params.push(AbiParam::new(ptr));
        let poll_id = module.declare_function("oberih_jit_poll", Linkage::Import, &sig).ok()?;
        Some(Inner { module, fctx: FunctionBuilderContext::new(), poll_id, compiled: HashMap::new(), rejected: Default::default(), in_progress: vec![] })
    }

    fn sig(&mut self, arity: usize) -> Signature {
        let mut s = self.module.make_signature();
        s.params.push(AbiParam::new(types::I64)); // ctx
        s.params.push(AbiParam::new(types::I64)); // depth
        for _ in 0..arity { s.params.push(AbiParam::new(types::F64)); }
        s.returns.push(AbiParam::new(types::F64));
        s
    }

    fn build(&mut self, module: &Module, idx: usize) -> Result<Info, ()> {
        if let Some(i) = self.compiled.get(&idx) { return Ok(*i); }
        if self.rejected.contains(&idx) { return Err(()); }
        if self.in_progress.contains(&idx) { return Err(()); }
        let f = module.functions.get(idx).ok_or(())?;
        if f.arity > MAX_ARITY || !f.resilience.is_trivial() { self.rejected.insert(idx); return Err(()); }
        self.in_progress.push(idx);
        let r = self.build_inner(module, idx, f);
        self.in_progress.pop();
        if r.is_err() { self.rejected.insert(idx); }
        r
    }

    fn build_inner(&mut self, module: &Module, idx: usize, f: &CompiledFn) -> Result<Info, ()> {
        // 1. Розв'язуємо виклики (спершу компілюємо викликані функції).
        let mut callees: HashMap<usize, Callee> = HashMap::new();
        for (ip, ins) in f.code.iter().enumerate() {
            if let Instr::CallGlobal { name, argc, .. } = ins {
                match module.find_fn_index(name) {
                    Some(ci) if ci == idx => {
                        if *argc != f.arity { return Err(()); }
                        callees.insert(ip, Callee::SelfCall(ci));
                    }
                    Some(ci) => {
                        let info = self.build(module, ci)?;
                        if info.arity != *argc { return Err(()); }
                        callees.insert(ip, Callee::User(info, ci));
                    }
                    None => {
                        let c = match (name.as_str(), *argc) {
                            ("floor", 1) => Callee::Floor, ("ceil", 1) => Callee::Ceil,
                            ("abs", 1) => Callee::Abs, ("sqrt", 1) => Callee::Sqrt,
                            _ => return Err(()),
                        };
                        callees.insert(ip, c);
                    }
                }
            }
        }
        // 2. Тип повернення: для рекурсії припускаємо Num, далі перевіряємо.
        let mut assumed = Ty::Num;
        let mut an = analyze(f, &callees, assumed)?;
        if an.ret != assumed {
            assumed = an.ret;
            an = analyze(f, &callees, assumed)?;
            if an.ret != assumed { return Err(()); }
        }
        // 3. Оголошення й генерація.
        let sig = self.sig(f.arity);
        let id = self.module.declare_function(&format!("oberih_fn_{}", idx), Linkage::Export, &sig).map_err(|_| ())?;
        let info = Info { id, arity: f.arity, ret: an.ret };
        // Самовиклик бачить власний id через `compiled` ще до завершення.
        self.compiled.insert(idx, info);
        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        let gen = self.gen(f, &an, &callees, id, &mut ctx, None);
        if gen.is_err() { self.compiled.remove(&idx); return Err(()); }
        if self.module.define_function(id, &mut ctx).is_err() { self.compiled.remove(&idx); return Err(()); }
        self.module.clear_context(&mut ctx);
        Ok(info)
    }

    fn build_region(&mut self, module: &Module, slot: &RegionSlot, locals: &[Value]) -> Result<(FuncId, Vec<u8>), ()> {
        let f = module.functions.get(slot.fn_idx).ok_or(())?;
        let (h, e) = (slot.h, slot.e);
        if e >= f.code.len() || h > e || locals.len() < f.local_count { return Err(()); }
        // 1. Які локальні використовуються / змінюються в регіоні.
        let mut touched = vec![false; f.local_count];
        let mut written = vec![false; f.local_count];
        for ip in h..=e {
            match &*norm(&f.code[ip]) {
                Instr::LoadLocal(a) => { *touched.get_mut(*a).ok_or(())? = true; }
                Instr::StoreLocal(a) => { *touched.get_mut(*a).ok_or(())? = true; written[*a] = true; }
                _ => {}
            }
        }
        // 2. Вид кожної за поточними значеннями (рядки/списки тощо — «важкі» — не підходять).
        let mut kinds = vec![KIND_NONE; f.local_count];
        for i in 0..f.local_count {
            if !touched[i] { continue; }
            let tag = unsafe { *(&locals[i] as *const Value as *const u8) };
            kinds[i] = match tag { 0 => KIND_NUM, 1 => KIND_BOOL, 2 | 3 => KIND_LIGHT, _ => return Err(()) };
        }
        let spec = RegionSpec { h, e, kinds: kinds.clone(), written };
        // 3. Виклики всередині регіону (числові функції й вбудовані).
        let mut callees: HashMap<usize, Callee> = HashMap::new();
        for ip in h..=e {
            if let Instr::CallGlobal { name, argc, .. } = &f.code[ip] {
                match module.find_fn_index(name) {
                    Some(ci) if ci == slot.fn_idx => return Err(()),
                    Some(ci) => {
                        let info = self.build(module, ci)?;
                        if info.arity != *argc { return Err(()); }
                        callees.insert(ip, Callee::User(info, ci));
                    }
                    None => {
                        let c = match (name.as_str(), *argc) {
                            ("floor", 1) => Callee::Floor, ("ceil", 1) => Callee::Ceil,
                            ("abs", 1) => Callee::Abs, ("sqrt", 1) => Callee::Sqrt,
                            _ => return Err(()),
                        };
                        callees.insert(ip, c);
                    }
                }
            }
        }
        let an = analyze_region(f, &callees, &spec)?;
        let mut sig = self.module.make_signature();
        for _ in 0..3 { sig.params.push(AbiParam::new(types::I64)); }
        sig.returns.push(AbiParam::new(types::I64));
        let name = format!("oberih_region_{}_{}_{}", slot.fn_idx, h, self.compiled.len());
        let id = self.module.declare_function(&name, Linkage::Export, &sig).map_err(|_| ())?;
        let mut ctx = self.module.make_context();
        ctx.func.signature = sig;
        let gen = self.gen(f, &an, &callees, id, &mut ctx, Some(&spec));
        if gen.is_err() { return Err(()); }
        self.module.define_function(id, &mut ctx).map_err(|_| ())?;
        self.module.clear_context(&mut ctx);
        Ok((id, kinds))
    }

    fn gen(&mut self, f: &CompiledFn, an: &Analysis, callees: &HashMap<usize, Callee>, self_id: FuncId, cctx: &mut cranelift_codegen::Context, region: Option<&RegionSpec>) -> Result<(), ()> {
        let n = f.code.len();
        let tc = self.module.target_config();
        let poll_ref = self.module.declare_func_in_func(self.poll_id, &mut cctx.func);
        let self_ref = self.module.declare_func_in_func(self_id, &mut cctx.func);
        let mut callee_refs: HashMap<usize, cranelift_codegen::ir::FuncRef> = HashMap::new();
        for (ip, c) in callees {
            if let Callee::User(i, _) = c { callee_refs.insert(*ip, self.module.declare_func_in_func(i.id, &mut cctx.func)); }
        }
        let mut b = FunctionBuilder::new(&mut cctx.func, &mut self.fctx);
        let mf = MemFlagsData::trusted();
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        let params: Vec<_> = b.block_params(entry).to_vec();
        let (cptr, depth) = (params[0], params[1]);
        let regmem = params.get(2).copied();

        let locals: Vec<Variable> = (0..f.local_count).map(|_| b.declare_var(types::F64)).collect();
        let stack: Vec<Variable> = (0..an.max_depth + 1).map(|_| b.declare_var(types::F64)).collect();
        let vsz = std::mem::size_of::<Value>() as i64;
        match region {
            None => { for i in 0..f.arity { b.def_var(locals[i], params[2 + i]); } }
            Some(r) => {
                // Вхід у регіон: локальні Num/Bool завантажуються з пам'яті кадру в змінні (регістри).
                let base = regmem.ok_or(())?;
                for (i, k) in r.kinds.iter().enumerate() {
                    match *k {
                        KIND_NUM => { let v = b.ins().load(types::F64, mf, base, (i as i64 * vsz + 8) as i32); b.def_var(locals[i], v); }
                        KIND_BOOL => {
                            let byte = b.ins().load(types::I8, mf, base, (i as i64 * vsz + 1) as i32);
                            let w = b.ins().uextend(types::I32, byte);
                            let v = b.ins().fcvt_from_uint(types::F64, w);
                            b.def_var(locals[i], v);
                        }
                        _ => {}
                    }
                }
            }
        }

        // Регіон: єдиний тип запису для кожної змінної, що змінюється; для «невизначених» на вході — прапорець запису.
        let mut store_ty: Vec<Option<Ty>> = vec![None; f.local_count];
        let mut defv: Vec<Option<Variable>> = vec![None; f.local_count];
        if let Some(r) = region {
            for ip in r.h..=r.e {
                let Some(st) = &an.states[ip] else { continue };
                if let Instr::StoreLocal(a) = &*norm(&f.code[ip]) {
                    let t = *st.stack.last().ok_or(())?;
                    match store_ty[*a] { None => store_ty[*a] = Some(t), Some(o) if o == t => {}, _ => return Err(()) }
                }
            }
            for i in 0..f.local_count {
                if let Some(t) = store_ty[i] {
                    match r.kinds[i] {
                        KIND_NUM if t != Ty::Num => return Err(()),
                        KIND_BOOL if t != Ty::Bool => return Err(()),
                        KIND_LIGHT => {
                            let v = b.declare_var(types::I64);
                            let z = b.ins().iconst(types::I64, 0);
                            b.def_var(v, z);
                            defv[i] = Some(v);
                        }
                        _ => {}
                    }
                }
            }
        }
        let zero = b.ins().f64const(0.0);
        let bail_block = b.create_block();
        let prop_block = b.create_block();

        // Блоки для всіх досяжних цілей переходів.
        let mut blocks: HashMap<usize, Block> = HashMap::new();
        for (ip, ins) in f.code.iter().enumerate() {
            if an.states[ip].is_none() { continue; }
            if let Some(t) = jump_target(ins) {
                if an.states.get(t).map_or(false, |s| s.is_some()) { blocks.entry(t).or_insert_with(|| b.create_block()); }
            }
        }

        let status_check = |b: &mut FunctionBuilder, then_prop: Block| {
            let st = b.ins().load(types::I64, mf, cptr, 0);
            let cont = b.create_block();
            b.ins().brif(st, then_prop, &[], cont, &[]);
            b.switch_to_block(cont);
        };
        // Лічильник «тіків»: кожні 4096 — перевірка дедлайну. У зворотних ребрах лічильник — у регістрі
        // (змінна), а не в пам'яті контексту: інакше ланцюг store→load на кожній ітерації коштує більше за саме тіло циклу.
        let tickv = b.declare_var(types::I64);
        {
            let z = b.ins().iconst(types::I64, 0);
            b.def_var(tickv, z);
        }
        let tick = |b: &mut FunctionBuilder, prop: Block| {
            let t = b.use_var(tickv);
            let t1 = b.ins().iadd_imm_s(t, 1);
            b.def_var(tickv, t1);
            let m = b.ins().band_imm_s(t1, 0xFFF);
            let cont = b.create_block();
            let pollb = b.create_block();
            b.ins().brif(m, cont, &[], pollb, &[]);
            b.switch_to_block(pollb);
            b.ins().call(poll_ref, &[cptr]);
            let st = b.ins().load(types::I64, mf, cptr, 0);
            b.ins().brif(st, prop, &[], cont, &[]);
            b.switch_to_block(cont);
        };
        // Вхід у функцію: спільний лічильник у контексті (рахує виклики між функціями).
        let tick_entry = |b: &mut FunctionBuilder, prop: Block| {
            let t = b.ins().load(types::I64, mf, cptr, 8);
            let t1 = b.ins().iadd_imm_s(t, 1);
            b.ins().store(mf, t1, cptr, 8);
            let m = b.ins().band_imm_s(t1, 0xFFF);
            let cont = b.create_block();
            let pollb = b.create_block();
            b.ins().brif(m, cont, &[], pollb, &[]);
            b.switch_to_block(pollb);
            b.ins().call(poll_ref, &[cptr]);
            let st = b.ins().load(types::I64, mf, cptr, 0);
            b.ins().brif(st, prop, &[], cont, &[]);
            b.switch_to_block(cont);
        };

        // Вхід: глибина + тік.
        {
            let too_deep = b.ins().icmp_imm_s(IntCC::SignedGreaterThan, depth, MAX_NATIVE_DEPTH);
            let ok = b.create_block();
            b.ins().brif(too_deep, bail_block, &[], ok, &[]);
            b.switch_to_block(ok);
            tick_entry(&mut b, prop_block);
        }

        // Виходи з регіону: (блок, цільовий ip, типи локальних у точці виходу).
        let mut pending_exits: Vec<(Block, usize, Vec<Option<Ty>>)> = Vec::new();
        let in_region = |t: usize| region.map_or(true, |r| t >= r.h && t <= r.e);

        // Зворотне ребро. Функція: тік із викликом poll у холодній гілці. Регіон: без викликів у циклі — кожні 4096
        // ітерацій регіон віддає керування (записавши змінні) на ip цілі, а дедлайн перевіряє Rust перед повторним входом.
        // Виклик усередині гарячого циклу змусив би регістровий розподіл тримати змінні в пам'яті.
        macro_rules! backedge_tick { ($target:expr, $state:expr, $ip:expr) => {{
            if region.is_some() {
                if !$state.stack.is_empty() && !matches!(&*norm(&f.code[$ip]), Instr::JumpIfFalse(_) | Instr::JumpIfTrue(_)) { return Err(()); }
                let t0 = b.use_var(tickv);
                let t1 = b.ins().iadd_imm_s(t0, 1);
                b.def_var(tickv, t1);
                let m = b.ins().band_imm_s(t1, 0xFFF);
                let cont = b.create_block();
                let eb = b.create_block();
                b.set_cold_block(eb);
                b.ins().brif(m, cont, &[], eb, &[]);
                // Для умовного переходу на цей момент стек уже без умови (див. аналіз): ціль — порожній стек.
                pending_exits.push((eb, $target, $state.locals.clone()));
                b.switch_to_block(cont);
            } else {
                tick(&mut b, prop_block);
            }
        }} }

        let mut terminated = false;
        for ip in 0..n {
            let Some(st) = &an.states[ip] else { continue };
            if let Some(&blk) = blocks.get(&ip) {
                if !terminated { b.ins().jump(blk, &[]); }
                b.switch_to_block(blk);
                terminated = false;
            } else if terminated {
                // Досяжний лише через перехід, але блоку нема — неможливо (див. вище).
                return Err(());
            }
            let ins = norm(&f.code[ip]);
            let d = st.stack.len();
            macro_rules! top { ($k:expr) => { b.use_var(stack[d - $k]) } }
            macro_rules! put { ($slot:expr, $v:expr) => {{ let v = $v; b.def_var(stack[$slot], v); }} }
            let bool_of = |b: &mut FunctionBuilder, v| b.ins().fcmp(FloatCC::NotEqual, v, zero);
            let f_of_bool = |b: &mut FunctionBuilder, c| { let one = b.ins().f64const(1.0); b.ins().select(c, one, zero) };
            match &*ins {
                Instr::PushNum(c) => { let v = b.ins().f64const(*c); put!(d, v); }
                Instr::PushBool(x) => { let v = b.ins().f64const(if *x { 1.0 } else { 0.0 }); put!(d, v); }
                Instr::LoadLocal(a) => { let v = b.use_var(locals[*a]); put!(d, v); }
                Instr::StoreLocal(a) => { let v = top!(1); b.def_var(locals[*a], v); if let Some(dv) = defv[*a] { let one = b.ins().iconst(types::I64, 1); b.def_var(dv, one); } }
                Instr::Add => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fadd(x, y); put!(d - 2, v); }
                Instr::Sub => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fsub(x, y); put!(d - 2, v); }
                Instr::Mul => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fmul(x, y); put!(d - 2, v); }
                Instr::Mod => {
                    let (x, y) = (top!(2), top!(1));
                    if const_f64(&b, y).and_then(pow2_recip).is_none() {
                        let isz = b.ins().fcmp(FloatCC::Equal, y, zero);
                        let nz = b.create_block();
                        b.ins().brif(isz, bail_block, &[], nz, &[]);
                        b.switch_to_block(nz);
                    }
                    let (v, okc) = emit_fmod(&mut b, x, y);
                    let ok = b.create_block();
                    b.ins().brif(okc, ok, &[], bail_block, &[]);
                    b.switch_to_block(ok);
                    put!(d - 2, v);
                }
                Instr::Div => {
                    let (x, y) = (top!(2), top!(1));
                    if let Some(rc) = const_f64(&b, y).and_then(pow2_recip) {
                        let r = b.ins().f64const(rc);
                        let v = b.ins().fmul(x, r); put!(d - 2, v);
                    } else {
                        let isz = b.ins().fcmp(FloatCC::Equal, y, zero);
                        let ok = b.create_block();
                        b.ins().brif(isz, bail_block, &[], ok, &[]);
                        b.switch_to_block(ok);
                        let v = b.ins().fdiv(x, y); put!(d - 2, v);
                    }
                }
                Instr::Neg => { let x = top!(1); let v = b.ins().fneg(x); put!(d - 1, v); }
                Instr::BitAnd | Instr::BitOr | Instr::BitXor | Instr::Shl | Instr::Shr => {
                    let (x, y) = (top!(2), top!(1));
                    let xi = bit_int(&mut b, x, bail_block);
                    let r = match &*ins {
                        Instr::BitAnd => { let yi = bit_int(&mut b, y, bail_block); b.ins().band(xi, yi) }
                        Instr::BitOr => { let yi = bit_int(&mut b, y, bail_block); b.ins().bor(xi, yi) }
                        Instr::BitXor => { let yi = bit_int(&mut b, y, bail_block); b.ins().bxor(xi, yi) }
                        shift => {
                            // Кількість зсуву: ціле 0..=63 (інакше — відкіт: помилку дасть інтерпретатор).
                            let yi = bit_int(&mut b, y, bail_block);
                            let bad = b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, yi, 63);
                            let ok = b.create_block();
                            b.ins().brif(bad, bail_block, &[], ok, &[]);
                            b.switch_to_block(ok);
                            if matches!(shift, Instr::Shl) { b.ins().ishl(xi, yi) } else { b.ins().sshr(xi, yi) }
                        }
                    };
                    let v = b.ins().fcvt_from_sint(types::F64, r); put!(d - 2, v);
                }
                Instr::BitNot => {
                    let x = top!(1);
                    let xi = bit_int(&mut b, x, bail_block);
                    let r = b.ins().bnot(xi);
                    let v = b.ins().fcvt_from_sint(types::F64, r); put!(d - 1, v);
                }
                Instr::And | Instr::Or => {
                    let (x, y) = (top!(2), top!(1));
                    let (cx, cy) = (bool_of(&mut b, x), bool_of(&mut b, y));
                    let c = if matches!(&*ins, Instr::And) { b.ins().band(cx, cy) } else { b.ins().bor(cx, cy) };
                    let v = f_of_bool(&mut b, c); put!(d - 2, v);
                }
                Instr::Not => { let x = top!(1); let c = b.ins().fcmp(FloatCC::Equal, x, zero); let v = f_of_bool(&mut b, c); put!(d - 1, v); }
                Instr::Lt | Instr::Gt | Instr::LtEq | Instr::GtEq | Instr::Eq | Instr::NotEq => {
                    let (x, y) = (top!(2), top!(1));
                    let cc = match &*ins {
                        Instr::Lt => FloatCC::LessThan, Instr::Gt => FloatCC::GreaterThan,
                        Instr::LtEq => FloatCC::LessThanOrEqual, Instr::GtEq => FloatCC::GreaterThanOrEqual,
                        Instr::Eq => FloatCC::Equal, _ => FloatCC::NotEqual,
                    };
                    let c = b.ins().fcmp(cc, x, y);
                    let v = f_of_bool(&mut b, c); put!(d - 2, v);
                }
                Instr::Jump(t) => {
                    if *t <= ip && in_region(*t) { backedge_tick!(*t, st, ip); }
                    let tb = if in_region(*t) { blocks[t] } else {
                        let eb = b.create_block();
                        pending_exits.push((eb, *t, st.locals.clone()));
                        eb
                    };
                    b.ins().jump(tb, &[]);
                    terminated = true;
                }
                Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => {
                    let x = top!(1);
                    let c = bool_of(&mut b, x);
                    let next = b.create_block();
                    let back = *t <= ip && in_region(*t);
                    let target = if back {
                        // Зворотне ребро: тік робимо в окремому блоці перед стрибком.
                        let hop = b.create_block();
                        hop
                    } else if in_region(*t) { blocks[t] } else {
                        let eb = b.create_block();
                        pending_exits.push((eb, *t, st.locals.clone()));
                        eb
                    };
                    if matches!(&*ins, Instr::JumpIfFalse(_)) { b.ins().brif(c, next, &[], target, &[]); }
                    else { b.ins().brif(c, target, &[], next, &[]); }
                    if back {
                        b.switch_to_block(target);
                        backedge_tick!(*t, st, ip);
                        b.ins().jump(blocks[t], &[]);
                    }
                    b.switch_to_block(next);
                    // Регіон: «падіння» з останньої інструкції (умовний перехід) — вихід на e + 1.
                    if let Some(r) = region { if ip == r.e {
                        let eb = b.create_block();
                        pending_exits.push((eb, ip + 1, st.locals.clone()));
                        b.ins().jump(eb, &[]);
                        terminated = true;
                    } }
                }
                Instr::Return => { if region.is_some() { return Err(()); } let v = top!(1); b.ins().return_(&[v]); terminated = true; }
                Instr::Pop | Instr::Nop => {}
                Instr::Dup => { let v = top!(1); put!(d, v); }
                Instr::Swap => { let (x, y) = (top!(2), top!(1)); put!(d - 2, y); put!(d - 1, x); }
                Instr::CallGlobal { argc, .. } => {
                    let c = callees[&ip];
                    let args: Vec<_> = (0..*argc).map(|k| b.use_var(stack[d - argc + k])).collect();
                    let slot = d - argc;
                    match c {
                        Callee::Floor => { let v = b.ins().floor(args[0]); put!(slot, v); }
                        Callee::Ceil => { let v = b.ins().ceil(args[0]); put!(slot, v); }
                        Callee::Abs => { let v = b.ins().fabs(args[0]); put!(slot, v); }
                        Callee::Sqrt => { let v = b.ins().sqrt(args[0]); put!(slot, v); }
                        Callee::User(..) | Callee::SelfCall(_) => {
                            let fr = if let Callee::User(..) = c { callee_refs[&ip] } else { self_ref };
                            let d1 = b.ins().iadd_imm_s(depth, 1);
                            let mut a = vec![cptr, d1];
                            a.extend(args);
                            let call = b.ins().call(fr, &a);
                            let r = b.inst_results(call)[0];
                            put!(slot, r);
                            status_check(&mut b, prop_block);
                        }
                    }
                }
                _ => return Err(()),
            }
        }
        if !terminated { return Err(()); }
        // Виходи з регіону: повертаємо змінені локальні в пам'ять кадру й віддаємо ip продовження.
        if let Some(r) = region {
            let base = regmem.ok_or(())?;
            for (eb, t, _lt) in &pending_exits {
                b.switch_to_block(*eb);
                for (i, w) in r.written.iter().enumerate() {
                    if !*w { continue; }
                    let Some(ty) = store_ty[i] else { continue };
                    let off = i as i64 * vsz;
                    let (wb, after) = (b.create_block(), b.create_block());
                    match defv[i] {
                        Some(dv) => { let d = b.use_var(dv); b.ins().brif(d, wb, &[], after, &[]); }
                        None => { b.ins().jump(wb, &[]); }
                    }
                    b.switch_to_block(wb);
                    let v = b.use_var(locals[i]);
                    match ty {
                        Ty::Num => {
                            let tg = b.ins().iconst(types::I8, 0);
                            b.ins().store(mf, tg, base, off as i32);
                            b.ins().store(mf, v, base, (off + 8) as i32);
                        }
                        Ty::Bool => {
                            let c = b.ins().fcmp(FloatCC::NotEqual, v, zero);
                            let one = b.ins().iconst(types::I8, 1);
                            let zero8 = b.ins().iconst(types::I8, 0);
                            let bv = b.ins().select(c, one, zero8);
                            b.ins().store(mf, one, base, off as i32);
                            b.ins().store(mf, bv, base, (off + 1) as i32);
                        }
                    }
                    b.ins().jump(after, &[]);
                    b.switch_to_block(after);
                }
                let tv = b.ins().iconst(types::I64, *t as i64);
                b.ins().return_(&[tv]);
            }
        }
        // Спільні аварійні блоки.
        b.switch_to_block(bail_block);
        let one = b.ins().iconst(types::I64, 1);
        b.ins().store(mf, one, cptr, 0);
        if region.is_some() { let m1 = b.ins().iconst(types::I64, -1); b.ins().return_(&[m1]); } else { b.ins().return_(&[zero]); }
        b.switch_to_block(prop_block);
        if region.is_some() { let m1 = b.ins().iconst(types::I64, -1); b.ins().return_(&[m1]); } else { b.ins().return_(&[zero]); }
        b.seal_all_blocks();
        b.finalize(tc);
        Ok(())
    }
}

/// f64 → i64 для бітових операцій: ціле в межах ±2^53, інакше відкіт (помилку видасть інтерпретатор).

/// Значення `v`, якщо воно — константа `f64const` (для заміни ділення на степінь двійки множенням).
fn const_f64(b: &FunctionBuilder, v: cranelift_codegen::ir::Value) -> Option<f64> {
    use cranelift_codegen::ir::{InstructionData, Opcode, ValueDef};
    if let ValueDef::Result(inst, _) = b.func.dfg.value_def(v) {
        if let InstructionData::UnaryIeee64 { opcode: Opcode::F64const, imm } = b.func.dfg.insts[inst] {
            return Some(f64::from_bits(imm.bits()));
        }
    }
    None
}

/// Обернене до `c`, якщо `c` — точний степінь двійки (тоді `x / c == x * (1/c)` для будь-якого `x`).
fn pow2_recip(c: f64) -> Option<f64> {
    let exact = c.is_finite() && c > 0.0 && c.to_bits() & ((1u64 << 52) - 1) == 0;
    if exact && c >= 2f64.powi(-1000) && c <= 2f64.powi(1000) { Some(1.0 / c) } else { None }
}

/// Точний `x % y` (як `fmod`: знак результату — знак `x`). Повертає `(значення, придатність)`; якщо
/// придатність хибна (величезне частка, NaN/inf), значення недійсне й треба відкотитись в інтерпретатор.
/// Для степеня двійки в константі `y` придатність завжди істинна й `fdiv` не потрібен.
pub(crate) fn emit_fmod(b: &mut FunctionBuilder, x: cranelift_codegen::ir::Value, y: cranelift_codegen::ir::Value) -> (cranelift_codegen::ir::Value, cranelift_codegen::ir::Value) {
    if let Some(rc) = const_f64(b, y).and_then(pow2_recip) {
        let r = b.ins().f64const(rc);
        let q = b.ins().fmul(x, r);
        let t = b.ins().trunc(q);
        let m = b.ins().fmul(t, y);
        let d = b.ins().fsub(x, m);
        let v = b.ins().fcopysign(d, x);
        let ok = b.ins().iconst(types::I8, 1);
        return (v, ok);
    }
    // Швидкий шлях: обидва операнди — цілі до 2^53, y != 0 → цілочисельний залишок (`srem`, для константи
    // компілятор замінює ділення множенням). Знак нуля відновлює `fcopysign`.
    let lim53 = b.ins().f64const(9_007_199_254_740_992.0);
    let zero = b.ins().f64const(0.0);
    let tx = b.ins().trunc(x);
    let ax = b.ins().fabs(x);
    let c1 = b.ins().fcmp(FloatCC::Equal, tx, x);
    let c3 = b.ins().fcmp(FloatCC::LessThan, ax, lim53);
    let mut is_int = b.ins().band(c1, c3);
    // y-константа (ціле, ненульове, < 2^53) не потребує перевірок у виконанні
    let y_known = const_f64(b, y).map_or(false, |c| c.trunc() == c && c != 0.0 && c.abs() < 9_007_199_254_740_992.0);
    if !y_known {
        let ty = b.ins().trunc(y);
        let ay0 = b.ins().fabs(y);
        let c2 = b.ins().fcmp(FloatCC::Equal, ty, y);
        let c4 = b.ins().fcmp(FloatCC::LessThan, ay0, lim53);
        let c5 = b.ins().fcmp(FloatCC::NotEqual, y, zero);
        let cy = b.ins().band(c2, c4);
        let cy = b.ins().band(cy, c5);
        is_int = b.ins().band(is_int, cy);
    }
    let (int_blk, gen_blk, join) = (b.create_block(), b.create_block(), b.create_block());
    b.append_block_param(join, types::F64);
    b.append_block_param(join, types::I8);
    b.ins().brif(is_int, int_blk, &[], gen_blk, &[]);
    b.switch_to_block(int_blk);
    // Для цілих x, y < 2^53 часткa x/y округлюється так, що trunc дає точну цілу частку (відхилення на 1
    // можливе лише при x >= 2^53), t*y <= x точне, різниця точна: проста формула тут дає рівно fmod.
    let qf = b.ins().fdiv(x, y);
    let tf = b.ins().trunc(qf);
    let mf_ = b.ins().fmul(tf, y);
    let rf = b.ins().fsub(x, mf_);
    let vi = b.ins().fcopysign(rf, x);
    let one8 = b.ins().iconst(types::I8, 1);
    b.ins().jump(join, &[vi.into(), one8.into()]);
    b.switch_to_block(gen_blk);
    let q = b.ins().fdiv(x, y);
    let aq = b.ins().fabs(q);
    let lim = b.ins().f64const(4_503_599_627_370_496.0); // 2^52: частка гарантовано відрізняється від істинної не більш ніж на 1
    let small = b.ins().fcmp(FloatCC::LessThan, aq, lim);
    let ay = b.ins().fabs(y);
    let inf = b.ins().f64const(f64::INFINITY);
    let fin = b.ins().fcmp(FloatCC::LessThan, ay, inf);
    let ok = b.ins().band(small, fin);
    let t = b.ins().trunc(q);
    let nt = b.ins().fneg(t);
    let r0 = b.ins().fma(nt, y, x);
    // Частка могла округлитись угору до цілого: тоді залишок має знак, протилежний `x` — виправляємо на |y|.
    let xneg = b.ins().fcmp(FloatCC::LessThan, x, zero);
    let rneg = b.ins().fcmp(FloatCC::LessThan, r0, zero);
    let rpos = b.ins().fcmp(FloatCC::GreaterThan, r0, zero);
    let nxneg = b.ins().bxor_imm_u(xneg, 1);
    let wrong_a = b.ins().band(rneg, nxneg);
    let wrong_b = b.ins().band(rpos, xneg);
    let wrong = b.ins().bor(wrong_a, wrong_b);
    let nay = b.ins().fneg(ay);
    let adj = b.ins().select(xneg, nay, ay);
    let fixed = b.ins().fadd(r0, adj);
    let r1 = b.ins().select(wrong, fixed, r0);
    let v = b.ins().fcopysign(r1, x);
    b.ins().jump(join, &[v.into(), ok.into()]);
    b.switch_to_block(join);
    let v = b.block_params(join)[0];
    let ok = b.block_params(join)[1];
    (v, ok)
}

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

#[allow(dead_code)]
fn _types(_: Type) {}
