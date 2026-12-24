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

pub struct Jit {
    entries: Vec<Entry>,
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
        Jit { entries, inner: Mutex::new(None), disabled, eager }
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
        let gen = self.gen(f, &an, &callees, id, &mut ctx);
        if gen.is_err() { self.compiled.remove(&idx); return Err(()); }
        if self.module.define_function(id, &mut ctx).is_err() { self.compiled.remove(&idx); return Err(()); }
        self.module.clear_context(&mut ctx);
        Ok(info)
    }

    fn gen(&mut self, f: &CompiledFn, an: &Analysis, callees: &HashMap<usize, Callee>, self_id: FuncId, cctx: &mut cranelift_codegen::Context) -> Result<(), ()> {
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

        let locals: Vec<Variable> = (0..f.local_count).map(|_| b.declare_var(types::F64)).collect();
        let stack: Vec<Variable> = (0..an.max_depth + 1).map(|_| b.declare_var(types::F64)).collect();
        for i in 0..f.arity { b.def_var(locals[i], params[2 + i]); }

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
        // Лічильник «тіків»: кожні 4096 — перевірка дедлайну.
        let tick = |b: &mut FunctionBuilder, prop: Block| {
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
            tick(&mut b, prop_block);
        }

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
                Instr::StoreLocal(a) => { let v = top!(1); b.def_var(locals[*a], v); }
                Instr::Add => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fadd(x, y); put!(d - 2, v); }
                Instr::Sub => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fsub(x, y); put!(d - 2, v); }
                Instr::Mul => { let (x, y) = (top!(2), top!(1)); let v = b.ins().fmul(x, y); put!(d - 2, v); }
                Instr::Mod => {
                    let (x, y) = (top!(2), top!(1));
                    let isz = b.ins().fcmp(FloatCC::Equal, y, zero);
                    let ok = b.create_block();
                    b.ins().brif(isz, bail_block, &[], ok, &[]);
                    b.switch_to_block(ok);
                    let q = b.ins().fdiv(x, y);
                    let t = b.ins().trunc(q);
                    let m = b.ins().fmul(t, y);
                    let v = b.ins().fsub(x, m); put!(d - 2, v);
                }
                Instr::Div => {
                    let (x, y) = (top!(2), top!(1));
                    let isz = b.ins().fcmp(FloatCC::Equal, y, zero);
                    let ok = b.create_block();
                    b.ins().brif(isz, bail_block, &[], ok, &[]);
                    b.switch_to_block(ok);
                    let v = b.ins().fdiv(x, y); put!(d - 2, v);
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
                    if *t <= ip { tick(&mut b, prop_block); }
                    b.ins().jump(blocks[t], &[]);
                    terminated = true;
                }
                Instr::JumpIfFalse(t) | Instr::JumpIfTrue(t) => {
                    let x = top!(1);
                    let c = bool_of(&mut b, x);
                    let next = b.create_block();
                    let target = if *t <= ip {
                        // Зворотне ребро: тік робимо в окремому блоці перед стрибком.
                        let hop = b.create_block();
                        hop
                    } else { blocks[t] };
                    if matches!(&*ins, Instr::JumpIfFalse(_)) { b.ins().brif(c, next, &[], target, &[]); }
                    else { b.ins().brif(c, target, &[], next, &[]); }
                    if *t <= ip {
                        b.switch_to_block(target);
                        tick(&mut b, prop_block);
                        b.ins().jump(blocks[t], &[]);
                    }
                    b.switch_to_block(next);
                }
                Instr::Return => { let v = top!(1); b.ins().return_(&[v]); terminated = true; }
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
        // Спільні аварійні блоки.
        b.switch_to_block(bail_block);
        let one = b.ins().iconst(types::I64, 1);
        b.ins().store(mf, one, cptr, 0);
        b.ins().return_(&[zero]);
        b.switch_to_block(prop_block);
        b.ins().return_(&[zero]);
        b.seal_all_blocks();
        b.finalize(tc);
        Ok(())
    }
}

/// f64 → i64 для бітових операцій: ціле в межах ±2^53, інакше відкіт (помилку видасть інтерпретатор).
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
