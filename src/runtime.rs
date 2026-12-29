//! Багатоядерний рантайм: виконавці (VM-потоки), результати задач між ядрами й канали.
//!
//! Модель — як у Go: кожне ядро має свого ВИКОНАВЦЯ (потік ОС із власним кооперативним
//! планувальником задач), а ДАНІ СПІЛЬНІ: List/Map/struct — це `Arc<Mutex<..>>`, тож задача на
//! одному ядрі бачить зміни, зроблені задачею на іншому. Окремі операції над списком/Map/struct
//! атомарні (під замком об'єкта); складені («прочитати, змінити, записати») — ні, для них
//! є канали, м'ютекс (`mutexLock`) і `atomicAdd`/`atomicCas`.
//!
//! Блокування кооперативне: `chanRecv`/`chanSend`/`mutexLock` не блокують потік ОС, а
//! ПРИЗУПИНЯЮТЬ задачу; решта задач цього ядра працює далі. Задачу будить подія
//! `SchedEvent::Resume`, яку надсилає інший потік через канал планувальника.
#![allow(dead_code)] // допоміжні методи каналів

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use crate::compiler::bytecode::Module;
use crate::vm::{SchedEvent, Value, VM};

/// Хто саме чекає: планувальник (канал подій), задача в ньому і «покоління» очікування.
#[derive(Clone)]
pub struct Waiter {
    pub tx:      mpsc::Sender<SchedEvent>,
    pub task_id: usize,
    pub epoch:   u32,
    /// Для отримувача з каналу: якщо очікування вже скасовано (таймаут), значення повертається
    /// в цей канал, а не губиться.
    pub rescue:  Option<Arc<Channel>>,
}

impl Waiter {
    /// Будить задачу, передаючи їй значення (результат операції).
    fn wake(&self, v: Value) {
        let _ = self.tx.send(SchedEvent::Resume(self.task_id, self.epoch, v, self.rescue.clone()));
    }
}

// ------------------------------------------------------------------ результат задачі

/// Результат задачі, що виконується на іншому ядрі.
pub struct TaskCell {
    result:  Mutex<Option<Result<Value, String>>>,
    waiters: Mutex<Vec<Waiter>>,
}

impl TaskCell {
    pub fn new() -> Arc<TaskCell> {
        Arc::new(TaskCell { result: Mutex::new(None), waiters: Mutex::new(Vec::new()) })
    }

    pub fn complete(self: &Arc<Self>, r: Result<Value, String>) {
        *self.result.lock().unwrap() = Some(r);
        let ws: Vec<Waiter> = std::mem::take(&mut *self.waiters.lock().unwrap());
        for w in ws { let _ = w.tx.send(SchedEvent::CellDone(w.task_id, w.epoch, Arc::clone(self))); }
    }

    /// Підписує задачу на завершення. Якщо результат уже є — сповіщає одразу.
    pub fn register(self: &Arc<Self>, w: Waiter) {
        self.waiters.lock().unwrap().push(w.clone());
        if self.result.lock().unwrap().is_some() {
            // Дубль сповіщення (з `complete`) безпечний: другий раз задача вже не чекає.
            let _ = w.tx.send(SchedEvent::CellDone(w.task_id, w.epoch, Arc::clone(self)));
        }
    }

    pub fn result(&self) -> Option<Result<Value, String>> { self.result.lock().unwrap().clone() }
}

// ------------------------------------------------------------------ канали

struct ChanState {
    buf:   VecDeque<Value>,
    closed: bool,
    recvq: VecDeque<Waiter>,
    sendq: VecDeque<(Waiter, Value)>,
}

/// Канал у стилі Go: буферизований (`cap > 0`) або безбуферний (`cap == 0`, відправник чекає
/// отримувача). Працює між задачами одного ядра й між ядрами.
pub struct Channel {
    cap: usize,
    st:  Mutex<ChanState>,
}

impl std::fmt::Debug for Channel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "<Channel cap={}>", self.cap) }
}

pub const CLOSED: &str = "канал закрито";

pub enum SendRes { Done, Closed, Block }
pub enum RecvRes { Value(Value), Closed, Block }

impl Channel {
    pub fn new(cap: usize) -> Arc<Channel> {
        Arc::new(Channel { cap, st: Mutex::new(ChanState { buf: VecDeque::new(), closed: false, recvq: VecDeque::new(), sendq: VecDeque::new() }) })
    }

    pub fn capacity(&self) -> usize { self.cap }
    pub fn len(&self) -> usize { self.st.lock().unwrap().buf.len() }
    pub fn ptr_id(self: &Arc<Self>) -> usize { Arc::as_ptr(self) as usize }

    /// Відправлення. `waiter == None` — спроба без блокування (`Block` означає «було б блокування»).
    pub fn send(&self, v: Value, waiter: Option<Waiter>) -> SendRes {
        let mut st = self.st.lock().unwrap();
        if st.closed { return SendRes::Closed; }
        if let Some(r) = st.recvq.pop_front() {
            r.wake(Value::Ok(Box::new(v)));
            return SendRes::Done;
        }
        if st.buf.len() < self.cap {
            st.buf.push_back(v);
            return SendRes::Done;
        }
        match waiter {
            Some(w) => { st.sendq.push_back((w, v)); SendRes::Block }
            None => SendRes::Block,
        }
    }

    pub fn recv(&self, waiter: Option<Waiter>) -> RecvRes {
        let mut st = self.st.lock().unwrap();
        if let Some(v) = st.buf.pop_front() {
            if let Some((w, sv)) = st.sendq.pop_front() {
                st.buf.push_back(sv);
                w.wake(Value::Ok(Box::new(Value::Nil)));
            }
            return RecvRes::Value(v);
        }
        if let Some((w, sv)) = st.sendq.pop_front() {
            w.wake(Value::Ok(Box::new(Value::Nil)));
            return RecvRes::Value(sv);
        }
        if st.closed { return RecvRes::Closed; }
        match waiter {
            Some(w) => { st.recvq.push_back(w); RecvRes::Block }
            None => RecvRes::Block,
        }
    }

    /// Повертає в канал значення, яке не вдалось доставити (отримувач уже не чекає).
    pub fn requeue(&self, v: Value) {
        let mut st = self.st.lock().unwrap();
        if st.closed { return; }
        if let Some(r) = st.recvq.pop_front() {
            r.wake(Value::Ok(Box::new(v)));
        } else {
            st.buf.push_front(v);
        }
    }

    pub fn close(&self) -> bool {
        let mut st = self.st.lock().unwrap();
        if st.closed { return false; }
        st.closed = true;
        let closed_err = || Value::Err(Box::new(Value::Str(CLOSED.to_string())));
        for r in st.recvq.drain(..) { r.wake(closed_err()); }
        for (w, _) in st.sendq.drain(..) { w.wake(closed_err()); }
        true
    }
}

// ------------------------------------------------------------------ виконавці

/// Завдання для іншого ядра: викликати функцію й покласти результат у `cell`.
pub struct RemoteJob {
    pub module: Arc<Module>,
    pub func:   Value,
    pub args:   Vec<Value>,
    pub cell:   Arc<TaskCell>,
}

struct Worker {
    tx:   Mutex<mpsc::Sender<SchedEvent>>,
    load: Arc<AtomicUsize>,
}

struct Runtime {
    module:  Arc<Module>,
    workers: Vec<Worker>,
    next:    AtomicUsize,
}

static RUNTIMES: Mutex<Vec<Arc<Runtime>>> = Mutex::new(Vec::new());
static STARTED: AtomicUsize = AtomicUsize::new(0);

/// Чи вже запущено хоч одного додаткового виконавця (тоді збирач циклів вимкнено: див. `gc`).
pub fn multi_threaded() -> bool { STARTED.load(Ordering::SeqCst) > 0 }

pub fn worker_count() -> usize {
    std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(2, 64)
}

fn runtime_for(module: &Arc<Module>) -> Result<Arc<Runtime>, String> {
    let mut all = RUNTIMES.lock().unwrap();
    if let Some(r) = all.iter().find(|r| Arc::ptr_eq(&r.module, module)) { return Ok(Arc::clone(r)); }
    let n = worker_count();
    crate::vm::mark_multithreaded();
    let mut workers = Vec::with_capacity(n);
    for i in 0..n {
        let (ready_tx, ready_rx) = mpsc::channel();
        let load = Arc::new(AtomicUsize::new(0));
        let (m, l) = (Arc::clone(module), Arc::clone(&load));
        std::thread::Builder::new()
            .name(format!("oberih-core-{}", i))
            .stack_size(crate::vm::BIG_STACK_SIZE)
            .spawn(move || {
                let mut vm = VM::with_shared_module(m);
                let _ = ready_tx.send(vm.event_sender());
                vm.run_daemon(l);
            })
            .map_err(|e| format!("не вдалось створити потік виконавця: {}", e))?;
        let tx = ready_rx.recv().map_err(|_| "виконавець не запустився".to_string())?;
        workers.push(Worker { tx: Mutex::new(tx), load });
    }
    STARTED.fetch_add(1, Ordering::SeqCst);
    let rt = Arc::new(Runtime { module: Arc::clone(module), workers, next: AtomicUsize::new(0) });
    all.push(Arc::clone(&rt));
    Ok(rt)
}

/// Віддає завдання найменш завантаженому ядру.
pub fn dispatch(job: RemoteJob) -> Result<(), String> {
    let rt = runtime_for(&job.module)?;
    let n = rt.workers.len();
    let start = rt.next.fetch_add(1, Ordering::Relaxed);
    let mut best = start % n;
    let mut best_load = rt.workers[best].load.load(Ordering::Relaxed);
    for k in 1..n {
        let i = (start + k) % n;
        let l = rt.workers[i].load.load(Ordering::Relaxed);
        if l < best_load { best = i; best_load = l; }
    }
    rt.workers[best].load.fetch_add(1, Ordering::Relaxed);
    let tx = rt.workers[best].tx.lock().unwrap().clone();
    tx.send(SchedEvent::StartRemote(Box::new(job))).map_err(|_| "виконавець завершився".to_string())
}

// ------------------------------------------------------------------ атомарні операції

/// `atomicAdd(список, індекс, дельта)` → нове значення. Усе під замком списку.
pub fn atomic_add(list: &crate::gc::GcList, idx: usize, delta: f64) -> Result<f64, String> {
    let mut g = list.0.lock().unwrap();
    match g.get_mut(idx) {
        Some(Value::Num(n)) => { *n += delta; Ok(*n) }
        Some(other) => Err(format!("atomicAdd: елемент {} — не число ({})", idx, other)),
        None => Err(format!("atomicAdd: індекс {} поза межами списку довжини {}", idx, g.len())),
    }
}

/// `atomicCas(список, індекс, очікуване, нове)` → `true`, якщо замінено.
pub fn atomic_cas(list: &crate::gc::GcList, idx: usize, expected: &Value, new: Value) -> Result<bool, String> {
    let mut g = list.0.lock().unwrap();
    let len = g.len();
    match g.get_mut(idx) {
        Some(slot) => { if slot == expected { *slot = new; Ok(true) } else { Ok(false) } }
        None => Err(format!("atomicCas: індекс {} поза межами списку довжини {}", idx, len)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn num(n: f64) -> Value { Value::Num(n) }

    #[test]
    fn buffered_channel_keeps_order_and_reports_would_block() {
        let ch = Channel::new(2);
        assert!(matches!(ch.send(num(1.0), None), SendRes::Done));
        assert!(matches!(ch.send(num(2.0), None), SendRes::Done));
        assert!(matches!(ch.send(num(3.0), None), SendRes::Block));
        assert!(matches!(ch.recv(None), RecvRes::Value(Value::Num(n)) if n == 1.0));
        assert!(matches!(ch.recv(None), RecvRes::Value(Value::Num(n)) if n == 2.0));
        assert!(matches!(ch.recv(None), RecvRes::Block));
    }

    #[test]
    fn closed_channel_drains_then_reports_closed() {
        let ch = Channel::new(1);
        assert!(matches!(ch.send(num(7.0), None), SendRes::Done));
        assert!(ch.close());
        assert!(!ch.close());
        assert!(matches!(ch.send(num(8.0), None), SendRes::Closed));
        assert!(matches!(ch.recv(None), RecvRes::Value(Value::Num(n)) if n == 7.0));
        assert!(matches!(ch.recv(None), RecvRes::Closed));
    }

    #[test]
    fn unbuffered_send_waits_for_a_receiver_and_hands_the_value_over() {
        let ch = Channel::new(0);
        let (tx, rx) = mpsc::channel();
        let w = Waiter { tx, task_id: 5, epoch: 9, rescue: None };
        assert!(matches!(ch.send(num(4.0), Some(w)), SendRes::Block));
        assert!(matches!(ch.recv(None), RecvRes::Value(Value::Num(n)) if n == 4.0));
        match rx.try_recv() {
            Ok(SchedEvent::Resume(5, 9, Value::Ok(_), _)) => {}
            _ => panic!("відправника мало розбудити"),
        }
    }

    #[test]
    fn atomic_add_is_exact_under_contention() {
        let l = crate::gc::GcList::new(vec![num(0.0)]);
        let hs: Vec<_> = (0..8).map(|_| { let l = l.clone(); std::thread::spawn(move || { for _ in 0..10_000 { atomic_add(&l, 0, 1.0).unwrap(); } }) }).collect();
        for h in hs { h.join().unwrap(); }
        assert_eq!(l.get(0), Some(num(80_000.0)));
    }

    #[test]
    fn cas_replaces_only_when_the_value_matches() {
        let l = crate::gc::GcList::new(vec![num(1.0)]);
        assert!(atomic_cas(&l, 0, &num(1.0), num(2.0)).unwrap());
        assert!(!atomic_cas(&l, 0, &num(1.0), num(3.0)).unwrap());
        assert_eq!(l.get(0), Some(num(2.0)));
    }
}
