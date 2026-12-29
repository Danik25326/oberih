//! `spawnParallel`: справжній паралелізм на кількох ядрах (окремі VM, значення копіюються).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_oberih");

struct Out { code: i32, stdout: String, stderr: String, took: Duration }

fn run(name: &str, src: &str) -> Out {
    let d: PathBuf = std::env::temp_dir().join(format!("oberih_par_e2e_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join("prog.obh");
    std::fs::write(&p, src).unwrap();
    let t = Instant::now();
    let o = Command::new(BIN).arg("run").arg(&p).current_dir(&d)
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).output().unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into(), took: t.elapsed() }
}

fn lines(o: &Out) -> Vec<&str> { o.stdout.lines().collect() }

#[test]
fn join_returns_the_result_and_memory_is_shared() {
    let o = run("basic", r#"
fn total(xs: List<Number>, k: Number) -> Number {
    append(xs, 100)
    let s = 0
    for (x in xs) { s = s + x * k }
    return s
}
fn main() -> Number {
    let xs = [1, 2, 3]
    let h = spawnParallel(total, xs, 2)
    println(h.join())
    println(len(xs))
    println(h.isDone())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["212", "4", "true"], "{}", o.stdout); // append у воркері видно викликачеві
}

#[test]
fn an_error_in_the_worker_surfaces_at_join_without_killing_the_program() {
    let o = run("err", r#"
fn boom(n: Number) -> Number {
    panic("збій у воркері")
    return n
}
fn main() -> Number {
    let h = spawnParallel(boom, 1)
    let r = h.join()
    println("після join")
    println(r)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("після join"), "{}", o.stdout);
    assert!(o.stdout.contains("збій у воркері"), "{}", o.stdout);
}

#[test]
fn a_handle_cannot_be_joined_on_another_core() {
    let o = run("foreign", r#"
fn work() -> Number { return 1 }
fn useHandle(h: Number) -> Number { return h.join() }
fn main() -> Number {
    let a = spawn work()
    let b = spawnParallel(useHandle, a)
    println(b.join())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("іншому ядру"), "{}", o.stdout);
}

#[test]
fn join_with_timeout_gives_up_but_the_scheduler_keeps_working() {
    let o = run("timeout", r#"
fn spin(n: Number) -> Number {
    let i = 0
    while (i < n) { i = i + 1 }
    return i
}
fn main() -> Number {
    let h = spawnParallel(spin, 3000000000)
    let r = h.join(0.1)
    println(h.isDone())
    sleep(10)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["false"], "{}", o.stdout);
}

#[test]
fn two_heavy_jobs_overlap_in_time_when_there_are_two_cores() {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let src = r#"
fn work(n: Number) -> Number {
    let i = 0
    let tag = "x"
    let acc = 0
    while (i < n) { acc = acc + i * 2
        i = i + 1 }
    return acc
}
fn main() -> Number {
    let a = spawnParallel(work, 300000000)
    let b = spawnParallel(work, 300000000)
    println(a.join() == b.join())
    return 0
}
"#;
    let seq = run("seq", r#"
fn work(n: Number) -> Number {
    let i = 0
    let tag = "x"
    let acc = 0
    while (i < n) { acc = acc + i * 2
        i = i + 1 }
    return acc
}
fn main() -> Number {
    println(work(300000000) == work(300000000))
    return 0
}
"#);
    let par = run("par", src);
    assert_eq!(lines(&par), ["true"], "{}{}", par.stdout, par.stderr);
    assert_eq!(lines(&seq), ["true"]);
    if cores >= 2 {
        assert!(par.took.as_secs_f64() < seq.took.as_secs_f64() * 0.8,
            "паралельно {:?}, послідовно {:?}", par.took, seq.took);
    }
}

#[test]
fn spawnparallel_runs_beside_cooperative_tasks() {
    let o = run("mixed", r#"
fn heavy(n: Number) -> Number {
    let i = 0
    while (i < n) { i = i + 1 }
    return i
}
fn ticker() -> Number {
    sleep(50)
    return 7
}
fn main() -> Number {
    let h = spawnParallel(heavy, 100000000)
    let t = spawn ticker()
    println(t.join())
    println(h.join() == 100000000)
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["7", "true"], "{}", o.stdout);
}

// ---------------------------------------------------------------- канали, м'ютекс, атомарні

#[test]
fn channel_carries_values_between_cores_and_close_ends_the_loop() {
    let o = run("chan", r#"
fn producer(ch: Channel, n: Number) -> Number {
    let i = 0
    while (i < n) {
        chanSend(ch, i)
        i = i + 1
    }
    chanClose(ch)
    return n
}
fn main() -> Number {
    let ch = channel(3)
    let p = spawnParallel(producer, ch, 2000)
    let sum = 0
    let running = true
    while (running) {
        match chanRecv(ch) {
            Ok(v) => { sum = sum + v },
            Err(e) => { running = false }
        }
    }
    println(sum, p.join())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["1999000 2000"], "{}", o.stdout);
}

#[test]
fn unbuffered_channel_is_a_rendezvous() {
    let o = run("rendezvous", r#"
fn echo(inp: Channel, out: Channel) -> Number {
    let n = 0
    let running = true
    while (running) {
        match chanRecv(inp) {
            Ok(v) => { chanSend(out, v * 2)
                n = n + 1 },
            Err(e) => { running = false }
        }
    }
    chanClose(out)
    return n
}
fn main() -> Number {
    let inp = channel(0)
    let out = channel(0)
    let h = spawnParallel(echo, inp, out)
    chanSend(inp, 5)
    println(chanRecv(out))
    chanSend(inp, 7)
    println(chanRecv(out))
    chanClose(inp)
    println(h.join())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["Ok(10)", "Ok(14)", "2"], "{}", o.stdout);
}

#[test]
fn mutex_and_atomics_make_shared_counters_exact() {
    let o = run("counters", r#"
fn bump(counter: List<Number>, lock: Channel, times: Number) -> Number {
    let i = 0
    while (i < times) {
        mutexLock(lock)
        counter[0] = counter[0] + 1
        mutexUnlock(lock)
        i = i + 1
    }
    return times
}
fn hot(counter: List<Number>, times: Number) -> Number {
    let i = 0
    while (i < times) {
        atomicAdd(counter, 0, 1)
        i = i + 1
    }
    return times
}
fn main() -> Number {
    let a = [0]
    let lock = mutexNew()
    let hs = [spawnParallel(bump, a, lock, 15000), spawnParallel(bump, a, lock, 15000), spawnParallel(bump, a, lock, 15000)]
    for (h in hs) { h.join() }
    let b = [0]
    let gs = [spawnParallel(hot, b, 50000), spawnParallel(hot, b, 50000), spawnParallel(hot, b, 50000)]
    for (g in gs) { g.join() }
    println(a[0], b[0])
    println(atomicCas(b, 0, 150000, 1), atomicCas(b, 0, 150000, 2), b[0])
    println(mutexUnlock(mutexNew()))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["45000 150000", "true false 1", "Err(\"м'ютекс не був заблокований\")"], "{}", o.stdout);
}

#[test]
fn cooperative_tasks_on_one_core_can_wait_on_a_channel_without_blocking_each_other() {
    let o = run("coop_chan", r#"
fn waiter(ch: Channel) -> Number {
    match chanRecv(ch) {
        Ok(v) => { return v },
        Err(e) => { return -1 }
    }
}
fn ticker() -> Number {
    sleep(30)
    return 5
}
fn main() -> Number {
    let ch = channel(0)
    let w = spawn waiter(ch)
    let t = spawn ticker()
    println(t.join())
    chanSend(ch, 42)
    println(w.join())
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert_eq!(lines(&o), ["5", "42"], "{}", o.stdout);
}

#[test]
fn a_receive_abandoned_by_a_deadline_does_not_swallow_the_next_value() {
    let o = run("chan_timeout", r#"
resilient fn waitFor(ch: Channel) -> Number deadline(100ms) fallback(-1) {
    match chanRecv(ch) {
        Ok(v) => { return v },
        Err(e) => { return -2 }
    }
}
fn main() -> Number {
    let ch = channel(2)
    println(waitFor(ch))
    chanSend(ch, 7)
    sleep(50)
    println(chanRecv(ch))
    return 0
}
"#);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    // перший виклик — таймаут; значення, надіслане після нього, лишається в каналі
    assert_eq!(lines(&o), ["-1", "Ok(7)"], "{}", o.stdout);
}

#[test]
fn shared_struct_fields_stay_consistent_across_cores() {
    let o = run("structshare", r####"struct Acc {
    a: Number,
    b: Number
}
fn bump(c: Acc, which: Number, n: Number) -> Number {
    let i = 0
    while (i < n) {
        if (which == 0) { c.a = c.a + 1 } else { c.b = c.b + 1 }
        i = i + 1
    }
    return 0
}
fn main() -> Number {
    let d = Acc(0, 0)
    let h1 = spawnParallel(bump, d, 0, 300000)
    let h2 = spawnParallel(bump, d, 1, 300000)
    h1.join()
    h2.join()
    println(d.a, d.b)
    return 0
}
"####);
    assert_eq!(o.code, 0, "{}{}", o.stdout, o.stderr);
    assert!(o.stdout.contains("300000 300000"), "{}", o.stdout);
}
