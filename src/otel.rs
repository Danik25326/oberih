//! Розподілене трасування у стандарті OpenTelemetry — без зовнішніх залежностей.
//!
//! Вмикається змінною середовища `OBERIH_OTLP_ENDPOINT` (або стандартною `OTEL_EXPORTER_OTLP_ENDPOINT`),
//! наприклад `http://collector:4318` — спани відправляються на `<endpoint>/v1/traces` у форматі OTLP/HTTP
//! JSON (його приймають OpenTelemetry Collector, Jaeger, Tempo, Grafana Cloud, Honeycomb…). Ім'я сервісу —
//! `OTEL_SERVICE_NAME` (типово `oberih-app`). Без змінної все вимкнено й коштує одну перевірку атомарного прапорця.
//!
//! Що трасується автоматично:
//!   * вхідний HTTP-запит `serve` (SERVER-спан); заголовок `traceparent` (W3C Trace Context) продовжує чужу трасу;
//!   * кожен виклик функції зі стійкістю (INTERNAL-спан): атрибути `oberih.fn`, `oberih.attempts`, помилка;
//!   * вихідні `httpGet/httpPost/httpRequest…` (CLIENT-спан) + заголовок `traceparent` у запиті.
//! Спани збираються у фоновому потоці й надсилаються пакетами (≤64 або раз на 2 с); збій експорту
//! ніколи не впливає на програму (лічильник `oberih_otel_export_failures_total`).

use std::cell::Cell;
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceCtx {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static FAILURES: AtomicU64 = AtomicU64::new(0);
static EXPORTED: AtomicU64 = AtomicU64::new(0);
static TX: OnceLock<Mutex<mpsc::Sender<Msg>>> = OnceLock::new();

thread_local! {
    static CURRENT: Cell<Option<TraceCtx>> = const { Cell::new(None) };
}

enum Msg { Span(Box<Span>), Flush(mpsc::Sender<()>) }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { Internal = 1, Server = 2, Client = 3 }

pub struct Span {
    pub ctx: TraceCtx,
    pub parent: Option<[u8; 8]>,
    pub name: String,
    pub kind: Kind,
    pub start_ns: u64,
    pub end_ns: u64,
    pub attrs: Vec<(String, String)>,
    pub error: Option<String>,
}

#[inline]
pub fn enabled() -> bool { ENABLED.load(Ordering::Relaxed) }

pub fn now_ns() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0)
}

pub fn failures() -> u64 { FAILURES.load(Ordering::Relaxed) }
pub fn exported() -> u64 { EXPORTED.load(Ordering::Relaxed) }

/// Поточний контекст трасування потоку виконання (його виставляє планувальник при перемиканні задач).
pub fn current() -> Option<TraceCtx> { CURRENT.with(|c| c.get()) }
pub fn set_current(c: Option<TraceCtx>) { CURRENT.with(|x| x.set(c)); }

// ── ідентифікатори ───────────────────────────────────────────────────────────

fn rand_u64() -> u64 {
    // RandomState сіється ОС-випадковістю для кожного екземпляра; додатково домішуємо час і лічильник.
    static CTR: AtomicU64 = AtomicU64::new(1);
    let mut h = RandomState::new().build_hasher();
    h.write_u64(now_ns());
    h.write_u64(CTR.fetch_add(1, Ordering::Relaxed));
    h.finish()
}

fn rand_bytes<const N: usize>() -> [u8; N] {
    loop {
        let mut out = [0u8; N];
        let mut i = 0;
        while i < N {
            let r = rand_u64().to_le_bytes();
            for b in r { if i < N { out[i] = b; i += 1; } }
        }
        if out.iter().any(|b| *b != 0) { return out; } // нульові id заборонені специфікацією
    }
}

pub fn new_trace() -> TraceCtx { TraceCtx { trace_id: rand_bytes::<16>(), span_id: rand_bytes::<8>() } }
pub fn child_of(p: &TraceCtx) -> TraceCtx { TraceCtx { trace_id: p.trace_id, span_id: rand_bytes::<8>() } }

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{:02x}", x)).collect() }

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|c| c.is_ascii_hexdigit()) { return None; }
    let mut out = [0u8; N];
    for i in 0..N { out[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?; }
    if out.iter().all(|b| *b == 0) { return None; }
    Some(out)
}

/// W3C Trace Context: `00-<trace-id 32 hex>-<parent-id 16 hex>-<flags 2 hex>`.
pub fn parse_traceparent(v: &str) -> Option<TraceCtx> {
    let parts: Vec<&str> = v.trim().split('-').collect();
    if parts.len() < 4 || parts[0] != "00" || parts[3].len() != 2 { return None; }
    if u8::from_str_radix(parts[3], 16).is_err() { return None; }
    Some(TraceCtx { trace_id: unhex::<16>(parts[1])?, span_id: unhex::<8>(parts[2])? })
}

pub fn format_traceparent(c: &TraceCtx) -> String {
    format!("00-{}-{}-01", hex(&c.trace_id), hex(&c.span_id))
}

// ── експорт ──────────────────────────────────────────────────────────────────

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// OTLP/HTTP JSON (`ExportTraceServiceRequest`).
pub fn encode_otlp(spans: &[Box<Span>], service: &str) -> String {
    let mut o = String::new();
    o.push_str("{\"resourceSpans\":[{\"resource\":{\"attributes\":[{\"key\":\"service.name\",\"value\":{\"stringValue\":");
    o.push_str(&json_str(service));
    o.push_str("}},{\"key\":\"telemetry.sdk.name\",\"value\":{\"stringValue\":\"oberih\"}}]},");
    o.push_str("\"scopeSpans\":[{\"scope\":{\"name\":\"oberih\",\"version\":");
    o.push_str(&json_str(env!("CARGO_PKG_VERSION")));
    o.push_str("},\"spans\":[");
    for (i, s) in spans.iter().enumerate() {
        if i > 0 { o.push(','); }
        o.push_str(&format!("{{\"traceId\":\"{}\",\"spanId\":\"{}\",", hex(&s.ctx.trace_id), hex(&s.ctx.span_id)));
        if let Some(p) = &s.parent { o.push_str(&format!("\"parentSpanId\":\"{}\",", hex(p))); }
        o.push_str(&format!("\"name\":{},\"kind\":{},\"startTimeUnixNano\":\"{}\",\"endTimeUnixNano\":\"{}\",\"attributes\":[",
            json_str(&s.name), s.kind as u8, s.start_ns, s.end_ns.max(s.start_ns)));
        for (j, (k, v)) in s.attrs.iter().enumerate() {
            if j > 0 { o.push(','); }
            o.push_str(&format!("{{\"key\":{},\"value\":{{\"stringValue\":{}}}}}", json_str(k), json_str(v)));
        }
        o.push_str("],\"status\":");
        match &s.error {
            Some(m) => o.push_str(&format!("{{\"code\":2,\"message\":{}}}", json_str(m))),
            None => o.push_str("{\"code\":1}"),
        }
        o.push('}');
    }
    o.push_str("]}]}]}");
    o
}

fn endpoint_from_env() -> Option<String> {
    for k in ["OBERIH_OTLP_ENDPOINT", "OTEL_EXPORTER_OTLP_ENDPOINT"] {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim().trim_end_matches('/').to_string();
            if !v.is_empty() { return Some(v); }
        }
    }
    None
}

/// Вмикає трасування, якщо задано ендпоінт. Викликається один раз при старті програми.
pub fn init() {
    if let Some(ep) = endpoint_from_env() { start(ep, std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "oberih-app".into())); }
}

pub fn start(endpoint: String, service: String) {
    if TX.get().is_some() { return; }
    let url = if endpoint.ends_with("/v1/traces") { endpoint } else { format!("{}/v1/traces", endpoint) };
    let (tx, rx) = mpsc::channel::<Msg>();
    if TX.set(Mutex::new(tx)).is_err() { return; }
    ENABLED.store(true, Ordering::SeqCst);
    std::thread::Builder::new().name("oberih-otel".into()).spawn(move || {
        let mut batch: Vec<Box<Span>> = Vec::new();
        let send = |batch: &mut Vec<Box<Span>>| {
            if batch.is_empty() { return; }
            let body = encode_otlp(batch, &service);
            let hdrs = vec![("Content-Type".to_string(), "application/json".to_string())];
            // Власні запити експортера не трасуються (немає поточного контексту в цьому потоці).
            match crate::http_client::http_request_with("POST", &url, Some(&body), 5, &hdrs) {
                Ok(r) if r.status < 300 => { EXPORTED.fetch_add(batch.len() as u64, Ordering::Relaxed); }
                _ => { FAILURES.fetch_add(1, Ordering::Relaxed); }
            }
            batch.clear();
        };
        loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Msg::Span(s)) => { batch.push(s); if batch.len() >= 64 { send(&mut batch); } }
                Ok(Msg::Flush(done)) => { while let Ok(m) = rx.try_recv() { if let Msg::Span(s) = m { batch.push(s); } } send(&mut batch); let _ = done.send(()); }
                Err(mpsc::RecvTimeoutError::Timeout) => send(&mut batch),
                Err(mpsc::RecvTimeoutError::Disconnected) => { send(&mut batch); return; }
            }
            // Не накопичуємо без меж, якщо колектор недоступний.
            if batch.len() > 5000 { batch.drain(..2500); }
        }
    }).ok();
}

pub fn record(span: Span) {
    if !enabled() { return; }
    if let Some(tx) = TX.get() {
        if let Ok(t) = tx.lock() { let _ = t.send(Msg::Span(Box::new(span))); }
    }
}

/// Дочекатися відправки накопичених спанів (перед виходом процесу).
pub fn flush() {
    if !enabled() { return; }
    if let Some(tx) = TX.get() {
        let (d_tx, d_rx) = mpsc::channel();
        if let Ok(t) = tx.lock() { if t.send(Msg::Flush(d_tx)).is_err() { return; } }
        let _ = d_rx.recv_timeout(Duration::from_secs(6));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparent_roundtrip_and_validation() {
        let c = new_trace();
        let s = format_traceparent(&c);
        assert_eq!(parse_traceparent(&s), Some(c));
        assert!(parse_traceparent("00-00000000000000000000000000000000-0000000000000001-01").is_none());
        assert!(parse_traceparent("01-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").is_none());
        assert!(parse_traceparent("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331").is_none());
        assert!(parse_traceparent("garbage").is_none());
        let ok = parse_traceparent("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").unwrap();
        assert_eq!(hex(&ok.trace_id), "0af7651916cd43dd8448eb211c80319c");
        assert_eq!(hex(&ok.span_id), "b7ad6b7169203331");
    }

    #[test]
    fn ids_are_unique_and_nonzero() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..2000 { let c = new_trace(); assert!(seen.insert(c.trace_id)); assert!(c.span_id.iter().any(|b| *b != 0)); }
    }

    #[test]
    fn otlp_json_is_valid_and_escaped() {
        let t = new_trace();
        let s = Box::new(Span {
            ctx: child_of(&t), parent: Some(t.span_id), name: "GET /a\"b".into(), kind: Kind::Server,
            start_ns: 10, end_ns: 20, attrs: vec![("http.target".into(), "/x\n".into())], error: Some("boom".into()),
        });
        let j = encode_otlp(&[s], "svc");
        let v = crate::json::json_parse(&j).expect("OTLP JSON має бути валідним JSON");
        let _ = v;
        assert!(j.contains("\"name\":\"GET /a\\\"b\""), "{}", j);
        assert!(j.contains("\"parentSpanId\""), "{}", j);
        assert!(j.contains("\"code\":2"), "{}", j);
        assert!(j.contains("\"startTimeUnixNano\":\"10\""), "{}", j);
    }
}
