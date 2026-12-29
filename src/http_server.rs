//! HTTP-сервер для `serve(port, handler)`.
//!
//! Архітектура така сама, як у `http_client` + планувальника VM: мережевий
//! ввід-вивід виконується у ЗВИЧАЙНИХ потоках ОС над простими рядками, а
//! значення VM (`Value`) НІКОЛИ не перетинають межу потоків.
//!
//!   потік-приймач ──► потік з'єднання: читає й розбирає запит (з лімітами)
//!        │                   │ Incoming { запит, канал відповіді }
//!        │                   ▼
//!        │            планувальник VM: створює кооперативну задачу, що
//!        │            виконує обробник (може `sleep`, `httpGet`, ...)
//!        │                   │ ServerResponse (звичайні рядки)
//!        │                   ▼
//!        └────────── потік з'єднання: пише відповідь і закриває з'єднання
//!
//! Обмеження: тіло запиту й відповіді — лише текст (UTF-8); `Transfer-Encoding: chunked` у запитах
//! не підтримується (відповідь 501). Є keep-alive та необов'язковий rate limiting (`RateLimit`).
#![allow(dead_code)] // API сервера, що використовується лише тестами/іншими режимами

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::gc::{GcMap, MapKey, OMap};
use crate::vm::{OberihStruct, Value};

/// Максимальний сумарний розмір рядка запиту й заголовків.
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Максимальна кількість заголовків у запиті.
pub const MAX_HEADERS: usize = 100;
/// Максимальний розмір тіла запиту.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Максимальна кількість одночасно відкритих з'єднань; решта отримує 503.
pub const MAX_CONNECTIONS: usize = 512;
/// Максимальна кількість параметрів рядка запиту (`?a=1&b=2`).
const MAX_QUERY_PARAMS: usize = 200;

/// Таймаут одного read/write на сокеті.
const IO_TIMEOUT: Duration = Duration::from_secs(15);
/// Загальний ліміт часу на отримання заголовків (захист від повільних клієнтів).
const HEADER_DEADLINE: Duration = Duration::from_secs(10);
/// Загальний ліміт часу на отримання всього запиту разом з тілом.
const REQUEST_DEADLINE: Duration = Duration::from_secs(30);
/// Скільки чекати відповіді від обробника, перш ніж віддати 504.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);

/// Налаштування keep-alive. З'єднання лишається відкритим між запитами (HTTP/1.1), але кожне
/// відкрите з'єднання займає потік ОС, тому простій обмежений, як і кількість запитів на нього.
#[derive(Debug, Clone, Copy)]
pub struct ServerOptions {
    /// Скільки тримати з'єднання відкритим без нового запиту.
    pub keep_alive_idle: Duration,
    /// Максимум запитів на одне з'єднання (потім `Connection: close`). 0 = keep-alive вимкнено.
    pub max_requests_per_connection: usize,
    /// Обмеження частоти запитів на клієнта; `None` — без обмежень.
    pub rate_limit: Option<RateLimit>,
    /// Вбудовані проби `/healthz` (живий) і `/readyz` (готовий; 503 під час graceful shutdown) — повз обробник.
    pub health: bool,
    /// Вбудована кінцева точка `/metrics` (Prometheus) — повз обробник.
    pub metrics: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions { keep_alive_idle: Duration::from_secs(5), max_requests_per_connection: 100, rate_limit: None, health: false, metrics: false }
    }
}

/// Обмеження частоти запитів: токен-бакет на клієнта (IP; для IPv6 — префікс /64).
/// Бакет вміщує `burst` запитів і поповнюється зі швидкістю `per_second`; запит без токена
/// отримує `429 Too Many Requests` з `Retry-After`, обробник його НЕ бачить.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimit {
    pub per_second: f64,
    pub burst: f64,
    /// Брати клієнта з ОСТАННЬОГО елемента `X-Forwarded-For` (його дописує ваш reverse-proxy).
    /// Вмикайте лише за довіреним проксі рівно в один хоп: інакше клієнт підробить заголовок.
    pub trust_forwarded: bool,
}

/// Кількість ключів у таблиці, після якої прибираємо неактивних (пам'ять обмежена).
const RATE_TABLE_CAP: usize = 50_000;

pub struct RateLimiter {
    cfg: RateLimit,
    table: std::sync::Mutex<HashMap<String, (f64, Instant)>>,
}

impl RateLimiter {
    pub fn new(cfg: RateLimit) -> Self { RateLimiter { cfg, table: std::sync::Mutex::new(HashMap::new()) } }

    /// `Ok` — запит дозволено (токен списано); `Err(скільки чекати)`.
    pub fn check(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let mut t = match self.table.lock() { Ok(t) => t, Err(p) => p.into_inner() };
        if t.len() >= RATE_TABLE_CAP && !t.contains_key(key) {
            // спершу прибираємо клієнтів, чий бакет уже повний (їхній стан нічого не втрачає)
            let (rate, burst) = (self.cfg.per_second, self.cfg.burst);
            t.retain(|_, (tok, last)| *tok + now.saturating_duration_since(*last).as_secs_f64() * rate < burst);
            if t.len() >= RATE_TABLE_CAP { t.clear(); } // межа пам'яті важливіша за точність під атакою з мільйонів адрес
        }
        let burst = self.cfg.burst;
        let e = t.entry(key.to_string()).or_insert((burst, now));
        let refill = now.saturating_duration_since(e.1).as_secs_f64() * self.cfg.per_second;
        e.0 = (e.0 + refill).min(burst);
        e.1 = now;
        if e.0 >= 1.0 { e.0 -= 1.0; Ok(()) }
        else { Err(Duration::from_secs_f64(((1.0 - e.0) / self.cfg.per_second).max(0.001))) }
    }
}

/// Ключ клієнта для ліміту: IP без порту (IPv6 — перші 64 біти), за потреби з X-Forwarded-For.
pub fn client_key(req: &ParsedRequest, trust_forwarded: bool) -> String {
    if trust_forwarded {
        if let Some((_, v)) = req.headers.iter().find(|(k, _)| k == "x-forwarded-for") {
            if let Some(last) = v.rsplit(',').next().map(str::trim).filter(|x| !x.is_empty()) {
                return norm_ip(last);
            }
        }
    }
    norm_ip(&req.remote)
}

fn norm_ip(s: &str) -> String {
    let ip = s.parse::<SocketAddr>().map(|a| a.ip()).or_else(|_| s.parse::<std::net::IpAddr>());
    match ip {
        Ok(std::net::IpAddr::V4(a)) => a.to_string(),
        Ok(std::net::IpAddr::V6(a)) => { let o = a.octets(); format!("{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}:{:02x}{:02x}::/64", o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]) }
        Err(_) => s.chars().take(64).collect(), // невпізнане — ключ як є (обмежений за довжиною)
    }
}

/// Розібраний HTTP-запит (лише прості рядки — без `Value`).
#[derive(Debug, Clone)]
pub struct ParsedRequest {
    pub method:  String,
    pub path:    String,
    pub query:   Vec<(String, String)>,
    /// Імена заголовків — у нижньому регістрі.
    pub headers: Vec<(String, String)>,
    pub body:    String,
    pub remote:  String,
    /// Чи дозволяє сам запит залишити з'єднання відкритим: HTTP/1.1 — так, якщо немає
    /// `Connection: close`; HTTP/1.0 — лише з `Connection: keep-alive`.
    pub keep_alive: bool,
}

/// Відповідь, яку потрібно записати клієнтові.
#[derive(Debug, Clone)]
pub struct ServerResponse {
    pub status:  u16,
    pub headers: Vec<(String, String)>,
    pub body:    String,
}

impl ServerResponse {
    pub fn plain(status: u16, body: &str) -> Self {
        ServerResponse { status, headers: Vec::new(), body: body.to_string() }
    }
}

/// Запит, переданий планувальнику, разом із каналом для відповіді.
pub struct Incoming {
    pub req:   ParsedRequest,
    pub reply: mpsc::Sender<ServerResponse>,
}

/// Помилка розбору запиту — перетворюється на відповідь із цим статусом.
#[derive(Debug, PartialEq)]
pub struct HttpError {
    pub status:  u16,
    pub message: &'static str,
}

fn err(status: u16, message: &'static str) -> HttpError {
    HttpError { status, message }
}

// ---------------------------------------------------------------------------
// Розбір запиту
// ---------------------------------------------------------------------------

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// Декодує `%XX` (і, за потреби, `+` як пробіл). Некоректні послідовності
/// лишаються як є; не-UTF-8 байти замінюються на U+FFFD.
pub fn percent_decode(s: &str, plus_as_space: bool) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                    (Some(h), Some(l)) => { out.push((h << 4) | l); i += 3; }
                    _ => { out.push(b'%'); i += 1; }
                }
            }
            b'+' if plus_as_space => { out.push(b' '); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn parse_query(q: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for pair in q.split('&') {
        if pair.is_empty() { continue; }
        if out.len() >= MAX_QUERY_PARAMS { break; }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.push((percent_decode(k, true), percent_decode(v, true)));
    }
    out
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Читає й розбирає один HTTP-запит із потоку, дотримуючись усіх лімітів.
pub fn read_request<R: Read>(stream: &mut R, remote: String) -> Result<ParsedRequest, HttpError> {
    read_request_buf(stream, &mut Vec::with_capacity(2048), remote)
}

/// Те саме, але з буфером, що ЖИВЕ МІЖ запитами на одному з'єднанні: зайві байти (початок
/// наступного, конвеєрного запиту) лишаються в `buf`, а не губляться. Раніше `read_request`
/// відкидав усе після тіла, тому keep-alive був неможливий.
pub fn read_request_buf<R: Read>(stream: &mut R, buf: &mut Vec<u8>, remote: String) -> Result<ParsedRequest, HttpError> {
    let started = Instant::now();
    let mut chunk = [0u8; 4096];

    // 1) рядок запиту й заголовки — до порожнього рядка
    let header_end = loop {
        if let Some(pos) = find_header_end(buf) {
            if pos > MAX_HEADER_BYTES { return Err(err(431, "Request Header Fields Too Large")); }
            break pos;
        }
        if buf.len() > MAX_HEADER_BYTES { return Err(err(431, "Request Header Fields Too Large")); }
        if started.elapsed() > HEADER_DEADLINE { return Err(err(408, "Request Timeout")); }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(err(400, "Bad Request")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => return Err(err(408, "Request Timeout")),
            Err(_) => return Err(err(400, "Bad Request")),
        }
    };

    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split(' ');
    let method  = parts.next().unwrap_or("");
    let target  = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");
    if parts.next().is_some() || method.is_empty() || target.is_empty() || version.is_empty() {
        return Err(err(400, "Bad Request"));
    }
    if !version.starts_with("HTTP/1.") {
        return Err(if version.starts_with("HTTP/") { err(505, "HTTP Version Not Supported") } else { err(400, "Bad Request") });
    }
    if method.len() > 16 || !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(err(400, "Bad Request"));
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() { continue; }
        if headers.len() >= MAX_HEADERS { return Err(err(431, "Request Header Fields Too Large")); }
        let Some((name, value)) = line.split_once(':') else { return Err(err(400, "Bad Request")); };
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || name.contains(' ') { return Err(err(400, "Bad Request")); }
        headers.push((name, value.trim().to_string()));
    }

    // Захист від request smuggling: chunked не підтримуємо взагалі, а
    // суперечливі Content-Length відхиляємо.
    if headers.iter().any(|(k, _)| k == "transfer-encoding") {
        return Err(err(501, "Not Implemented"));
    }
    let mut content_length: Option<usize> = None;
    for (k, v) in &headers {
        if k != "content-length" { continue; }
        if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) { return Err(err(400, "Bad Request")); }
        let n: usize = v.parse().map_err(|_| err(400, "Bad Request"))?;
        if let Some(prev) = content_length {
            if prev != n { return Err(err(400, "Bad Request")); }
        }
        content_length = Some(n);
    }
    let want = content_length.unwrap_or(0);
    if want > MAX_BODY_BYTES { return Err(err(413, "Payload Too Large")); }

    // 2) тіло: докладаємо в буфер, доки не буде рівно `want` байтів після заголовків
    let body_start = header_end + 4;
    while buf.len() < body_start + want {
        if started.elapsed() > REQUEST_DEADLINE { return Err(err(408, "Request Timeout")); }
        match stream.read(&mut chunk) {
            Ok(0) => return Err(err(400, "Bad Request")),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if is_timeout(&e) => return Err(err(408, "Request Timeout")),
            Err(_) => return Err(err(400, "Bad Request")),
        }
    }
    let body: Vec<u8> = buf[body_start..body_start + want].to_vec();
    buf.drain(..body_start + want); // усе, що далі, — початок наступного запиту

    // 3) ціль запиту -> шлях і параметри
    let target = target.split('#').next().unwrap_or("");
    if !target.starts_with('/') { return Err(err(400, "Bad Request")); }
    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));

    // keep-alive: правила RFC 9112 §9.3 (Connection може містити кілька токенів)
    let conn_tokens: Vec<String> = headers.iter().filter(|(k, _)| k == "connection")
        .flat_map(|(_, v)| v.split(',').map(|t| t.trim().to_ascii_lowercase()).collect::<Vec<_>>()).collect();
    let keep_alive = if conn_tokens.iter().any(|t| t == "close") { false }
        else if version == "HTTP/1.0" { conn_tokens.iter().any(|t| t == "keep-alive") }
        else { true };

    Ok(ParsedRequest {
        method:  method.to_string(),
        path:    percent_decode(raw_path, false),
        query:   parse_query(raw_query),
        headers,
        body:    String::from_utf8_lossy(&body).into_owned(),
        remote,
        keep_alive,
    })
}

// ---------------------------------------------------------------------------
// Запис відповіді
// ---------------------------------------------------------------------------

pub fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue", 101 => "Switching Protocols",
        200 => "OK", 201 => "Created", 202 => "Accepted", 204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently", 302 => "Found", 303 => "See Other",
        304 => "Not Modified", 307 => "Temporary Redirect", 308 => "Permanent Redirect",
        400 => "Bad Request", 401 => "Unauthorized", 403 => "Forbidden", 404 => "Not Found",
        405 => "Method Not Allowed", 408 => "Request Timeout", 409 => "Conflict",
        410 => "Gone", 411 => "Length Required", 413 => "Payload Too Large",
        415 => "Unsupported Media Type", 422 => "Unprocessable Entity",
        429 => "Too Many Requests", 431 => "Request Header Fields Too Large",
        500 => "Internal Server Error", 501 => "Not Implemented", 502 => "Bad Gateway",
        503 => "Service Unavailable", 504 => "Gateway Timeout", 505 => "HTTP Version Not Supported",
        _ => "Unknown",
    }
}

/// Записує відповідь. Заголовки від користувача очищаються: імена — лише
/// `[A-Za-z0-9_-]`, у значеннях вилучаються CR/LF (захист від response splitting).
pub fn write_response<W: Write>(w: &mut W, resp: &ServerResponse, head_only: bool) -> std::io::Result<()> {
    write_response_ka(w, resp, head_only, None)
}

/// `keep_alive`: `Some((idle, залишилось_запитів))` — з'єднання лишається відкритим і про це
/// повідомляється клієнтові; `None` — `Connection: close`.
pub fn write_response_ka<W: Write>(
    w: &mut W, resp: &ServerResponse, head_only: bool, keep_alive: Option<(Duration, usize)>,
) -> std::io::Result<()> {
    let status = if (100..=599).contains(&resp.status) { resp.status } else { 500 };
    let no_body = head_only || status == 204 || status == 304;
    let body_bytes = resp.body.as_bytes();

    let mut head = String::with_capacity(256);
    head.push_str(&format!("HTTP/1.1 {} {}\r\n", status, reason(status)));
    let mut has_content_type = false;
    for (k, v) in &resp.headers {
        let lk = k.to_ascii_lowercase();
        if matches!(lk.as_str(), "content-length" | "connection" | "transfer-encoding") { continue; }
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') { continue; }
        let clean: String = v.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        if lk == "content-type" { has_content_type = true; }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(&clean);
        head.push_str("\r\n");
    }
    if !has_content_type {
        head.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    }
    let declared_len = if status == 204 || status == 304 { 0 } else { body_bytes.len() };
    match keep_alive {
        Some((idle, left)) => head.push_str(&format!(
            "Content-Length: {}\r\nConnection: keep-alive\r\nKeep-Alive: timeout={}, max={}\r\n\r\n",
            declared_len, idle.as_secs().max(1), left)),
        None => head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", declared_len)),
    }

    w.write_all(head.as_bytes())?;
    if !no_body {
        w.write_all(body_bytes)?;
    }
    w.flush()
}

// ---------------------------------------------------------------------------
// Сервер: потік-приймач і потоки з'єднань
// ---------------------------------------------------------------------------

struct ActiveGuard(Arc<AtomicUsize>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Керування запущеним сервером.
pub struct ServerHandle {
    stop:   Arc<AtomicBool>,
    addr:   SocketAddr,
    active: Arc<AtomicUsize>,
}

impl ServerHandle {
    pub fn addr(&self) -> SocketAddr { self.addr }

    /// Припиняє приймати нові з'єднання (уже прийняті доробляються).
    pub fn stop(&self) {
        if self.stop.swap(true, Ordering::SeqCst) { return; }
        // Блокуючий accept() можна розбудити лише з'єднанням — підключаємось самі до себе.
        let mut wake = self.addr;
        if wake.ip().is_unspecified() {
            wake.set_ip(if wake.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() });
        }
        let _ = TcpStream::connect_timeout(&wake, Duration::from_secs(1));
    }

    /// Чекає (не довше `max`), поки всі потоки з'єднань допишуть відповіді.
    pub fn wait_idle(&self, max: Duration) {
        let start = Instant::now();
        while self.active.load(Ordering::SeqCst) > 0 && start.elapsed() < max {
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

fn serve_connection<F>(mut stream: TcpStream, handler: &F, stop: &AtomicBool, opts: ServerOptions, limiter: Option<&RateLimiter>)
where
    F: Fn(Incoming) -> bool,
{
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_nodelay(true);
    let remote = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();

    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut served: usize = 0;
    loop {
        // Простій між запитами (не перед першим): чекаємо перший байт короткими відрізками, щоб
        // помічати зупинку сервера й не тримати потік довше за `keep_alive_idle`.
        if served > 0 && buf.is_empty() {
            let idle_start = Instant::now();
            let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
            let mut chunk = [0u8; 4096];
            loop {
                if stop.load(Ordering::SeqCst) || idle_start.elapsed() >= opts.keep_alive_idle { return; }
                match stream.read(&mut chunk) {
                    Ok(0) => return, // клієнт закрив з'єднання
                    Ok(n) => { buf.extend_from_slice(&chunk[..n]); break; }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted || is_timeout(&e) => continue,
                    Err(_) => return,
                }
            }
            let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
        }

        let req = match read_request_buf(&mut stream, &mut buf, remote.clone()) {
            Ok(r) => r,
            Err(e) => {
                crate::metrics::http_rejected(e.status);
                let _ = write_response(&mut stream, &ServerResponse::plain(e.status, e.message), false);
                return; // після помилки розбору з'єднання не повторюємо (синхронізація потоку втрачена)
            }
        };
        served += 1;
        let head_only = req.method == "HEAD";
        let keep = req.keep_alive
            && opts.max_requests_per_connection > 0
            && served < opts.max_requests_per_connection
            && !stop.load(Ordering::SeqCst);
        let ka = if keep { Some((opts.keep_alive_idle, opts.max_requests_per_connection - served)) } else { None };

        // Вбудовані службові точки: не рахуються як трафік, не обмежуються rateLimit, не потребують обробника.
        if (opts.health || opts.metrics) && (req.method == "GET" || req.method == "HEAD") {
            let builtin = match req.path.as_str() {
                "/healthz" if opts.health => Some(ServerResponse::plain(200, "ok")),
                "/readyz" if opts.health => Some(if stop.load(Ordering::SeqCst) { ServerResponse::plain(503, "draining") } else { ServerResponse::plain(200, "ready") }),
                "/metrics" if opts.metrics => {
                    let mut r = ServerResponse::plain(200, &crate::metrics::render());
                    r.headers.push(("Content-Type".to_string(), "text/plain; version=0.0.4; charset=utf-8".to_string()));
                    Some(r)
                }
                _ => None,
            };
            if let Some(resp) = builtin {
                if write_response_ka(&mut stream, &resp, head_only, ka).is_err() || ka.is_none() { return; }
                continue;
            }
        }
        if let (Some(l), Some(rl)) = (limiter, opts.rate_limit) {
            if let Err(wait) = l.check(&client_key(&req, rl.trust_forwarded), Instant::now()) {
                crate::metrics::http_rejected(429);
                let mut resp = ServerResponse::plain(429, "Too Many Requests");
                resp.headers.push(("Retry-After".to_string(), format!("{}", wait.as_secs_f64().ceil().max(1.0) as u64)));
                if write_response_ka(&mut stream, &resp, head_only, ka).is_err() || ka.is_none() { return; }
                continue;
            }
        }
        let (tx, rx) = mpsc::channel();
        if !handler(Incoming { req, reply: tx }) {
            crate::metrics::http_rejected(503);
            let _ = write_response(&mut stream, &ServerResponse::plain(503, "Service Unavailable"), head_only);
            return;
        }
        let resp = match rx.recv_timeout(HANDLER_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                crate::metrics::http_rejected(504);
                ServerResponse::plain(504, "Gateway Timeout")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                crate::metrics::http_rejected(500);
                ServerResponse::plain(500, "Internal Server Error")
            }
        };
        // 504/500 від самого сервера — з'єднання закриваємо (стан обробника невідомий).
        let ka = if matches!(resp.status, 500 | 504) && ka.is_some() { None } else { ka };
        if write_response_ka(&mut stream, &resp, head_only, ka).is_err() || ka.is_none() { return; }
    }
}

/// Запускає сервер. `on_request` передає запит планувальнику й повертає
/// `false`, якщо планувальник уже недоступний (тоді клієнт отримує 503).
pub fn start<F>(host: &str, port: u16, on_request: F) -> Result<ServerHandle, String>
where
    F: Fn(Incoming) -> bool + Send + Sync + 'static,
{
    start_with(host, port, ServerOptions::default(), on_request)
}

pub fn start_with<F>(host: &str, port: u16, opts: ServerOptions, on_request: F) -> Result<ServerHandle, String>
where
    F: Fn(Incoming) -> bool + Send + Sync + 'static,
{
    let listener = TcpListener::bind((host, port))
        .map_err(|e| format!("не вдалось відкрити {}:{}: {}", host, port, e))?;
    let addr = listener.local_addr().map_err(|e| format!("local_addr: {}", e))?;
    let stop   = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let handler = Arc::new(on_request);
    let limiter: Option<Arc<RateLimiter>> = opts.rate_limit.map(|c| Arc::new(RateLimiter::new(c)));

    let stop_for_loop   = Arc::clone(&stop);
    let active_for_loop = Arc::clone(&active);
    std::thread::Builder::new()
        .name("oberih-accept".to_string())
        .spawn(move || {
            for conn in listener.incoming() {
                if stop_for_loop.load(Ordering::SeqCst) { break; }
                let stream = match conn {
                    Ok(s) => s,
                    Err(_) => {
                        // Тимчасова помилка (наприклад, вичерпано дескриптори) — не крутимось у порожню.
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                };
                if active_for_loop.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    crate::metrics::http_rejected(503);
                    let mut s = stream;
                    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                    let _ = write_response(&mut s, &ServerResponse::plain(503, "Service Unavailable"), false);
                    continue;
                }
                active_for_loop.fetch_add(1, Ordering::SeqCst);
                let handler = Arc::clone(&handler);
                let active  = Arc::clone(&active_for_loop);
                let stop_c  = Arc::clone(&stop_for_loop);
                let limiter = limiter.clone();
                let spawned = std::thread::Builder::new()
                    .stack_size(512 * 1024)
                    .spawn(move || {
                        let _guard = ActiveGuard(active);
                        // Паніка в одному з'єднанні не має зачіпати решту.
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            serve_connection(stream, &*handler, &stop_c, opts, limiter.as_deref());
                        }));
                    });
                if spawned.is_err() {
                    // Потік не створено — замикання (і ActiveGuard) не виконалось.
                    active_for_loop.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })
        .map_err(|e| format!("не вдалось запустити потік-приймач: {}", e))?;

    Ok(ServerHandle { stop, addr, active })
}

// ---------------------------------------------------------------------------
// Перетворення між HTTP і значеннями мови
// ---------------------------------------------------------------------------

fn pairs_to_map(pairs: &[(String, String)]) -> Value {
    let mut m = OMap::new();
    for (k, v) in pairs {
        m.insert(MapKey::Str(k.clone()), Value::Str(v.clone()));
    }
    Value::Map(GcMap::new(m))
}

/// Запит -> `Request`-struct з полями `method`, `path`, `query` (Map),
/// `headers` (Map, імена в нижньому регістрі), `body`, `remote`.
pub fn request_to_value(req: &ParsedRequest) -> Value {
    Value::Struct(OberihStruct::from_pairs("Request", vec![
        ("method",  Value::Str(req.method.clone())),
        ("path",    Value::Str(req.path.clone())),
        ("query",   pairs_to_map(&req.query)),
        ("headers", pairs_to_map(&req.headers)),
        ("body",    Value::Str(req.body.clone())),
        ("remote",  Value::Str(req.remote.clone())),
    ]))
}

fn internal_error(why: &str) -> ServerResponse {
    // Деталі — лише в stderr: клієнтові внутрішні помилки не розкриваємо.
    eprintln!("[oberih] помилка обробника запиту: {}", why);
    ServerResponse::plain(500, "Internal Server Error")
}

fn from_getter(get: &dyn Fn(&str) -> Option<Value>) -> ServerResponse {
    let status: u16 = match get("status") {
        None | Some(Value::Nil) => 200,
        Some(Value::Num(n)) if n >= 100.0 && n <= 599.0 && n.fract() == 0.0 => n as u16,
        Some(other) => return internal_error(&format!("status має бути цілим числом 100..599, отримано {}", other)),
    };
    let body = match get("body") {
        None | Some(Value::Nil) => String::new(),
        Some(Value::Str(s)) => s,
        Some(other) => other.to_string(),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    match get("headers") {
        None | Some(Value::Nil) => {}
        Some(Value::Map(m)) => {
            for (k, v) in m.snapshot() {
                if let MapKey::Str(name) = k {
                    let value = match v { Value::Str(s) => s, other => other.to_string() };
                    headers.push((name, value));
                }
            }
        }
        Some(other) => return internal_error(&format!("headers має бути Map, отримано {}", other)),
    }
    ServerResponse { status, headers, body }
}

/// Значення, яке повернув обробник -> відповідь.
///   * `String`            -> 200 із цим тілом
///   * `Map`/struct        -> поля `status` (за замовчуванням 200), `body`, `headers`
///   * `nil`               -> 204 без тіла
///   * `Ok(x)`             -> як `x`; `Err(..)` та інше -> 500
/// Четвертий аргумент `serve`: Map/struct із налаштуваннями сервера.
/// `rateLimit` (запитів/с на клієнта, > 0), `burst` (розмір сплеску ≥ 1, типово = ceil(rateLimit)),
/// `trustForwarded` (Bool). Невідомий ключ чи неправильний тип — помилка, а не мовчазне ігнорування.
pub fn parse_server_options(v: &Value) -> Result<ServerOptions, String> {
    let mut opts = ServerOptions::default();
    let pairs: Vec<(String, Value)> = match v {
        Value::Map(m) => m.snapshot().into_iter().map(|(k, v)| (match k { MapKey::Str(s) => s, other => format!("{:?}", other) }, v)).collect(),
        Value::Nil => return Ok(opts),
        other => return Err(format!("serve: четвертий аргумент — Map налаштувань, отримано {}", other)),
    };
    let (mut rate, mut burst, mut trust) = (None, None, false);
    for (k, val) in pairs {
        match (k.as_str(), &val) {
            ("rateLimit", Value::Num(n)) if n.is_finite() && *n > 0.0 => rate = Some(*n),
            ("rateLimit", _) => return Err("serve: rateLimit — число > 0 (запитів на секунду на клієнта)".to_string()),
            ("burst", Value::Num(n)) if n.is_finite() && *n >= 1.0 => burst = Some(*n),
            ("burst", _) => return Err("serve: burst — число ≥ 1".to_string()),
            ("trustForwarded", Value::Bool(b)) => trust = *b,
            ("trustForwarded", _) => return Err("serve: trustForwarded — Bool".to_string()),
            ("health", Value::Bool(b)) => opts.health = *b,
            ("health", _) => return Err("serve: health — Bool".to_string()),
            ("metrics", Value::Bool(b)) => opts.metrics = *b,
            ("metrics", _) => return Err("serve: metrics — Bool".to_string()),
            (other, _) => return Err(format!("serve: невідоме налаштування `{}` (є rateLimit, burst, trustForwarded, health, metrics)", other)),
        }
    }
    if burst.is_some() && rate.is_none() { return Err("serve: burst має сенс лише разом із rateLimit".to_string()); }
    if trust && rate.is_none() { return Err("serve: trustForwarded має сенс лише разом із rateLimit".to_string()); }
    if let Some(r) = rate { opts.rate_limit = Some(RateLimit { per_second: r, burst: burst.unwrap_or_else(|| r.ceil().max(1.0)), trust_forwarded: trust }); }
    Ok(opts)
}

pub fn value_to_response(v: &Value) -> ServerResponse {
    match v {
        Value::Str(s) => ServerResponse::plain(200, s),
        Value::Nil    => ServerResponse::plain(204, ""),
        Value::Ok(inner) => value_to_response(inner),
        Value::Err(e) => internal_error(&format!("обробник повернув помилку: {}", e)),
        Value::Map(m) => from_getter(&|k: &str| m.get(&MapKey::Str(k.to_string()))),
        Value::Struct(s) => from_getter(&|k: &str| s.get(k)),
        other => internal_error(&format!("обробник має повертати String, Map або struct, отримано {}", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(raw: &str) -> Result<ParsedRequest, HttpError> {
        read_request(&mut Cursor::new(raw.as_bytes().to_vec()), "1.2.3.4:5".to_string())
    }

    #[test]
    fn percent_decoding_and_plus() {
        assert_eq!(percent_decode("a%20b%2Fc", false), "a b/c");
        assert_eq!(percent_decode("a+b", false), "a+b");
        assert_eq!(percent_decode("a+b", true), "a b");
        assert_eq!(percent_decode("%D1%8F", false), "я");
        // некоректні послідовності лишаються як є
        assert_eq!(percent_decode("100%", false), "100%");
        assert_eq!(percent_decode("%zz", false), "%zz");
    }

    #[test]
    fn query_parsing() {
        let q = parse_query("a=1&b=&c&d=%D1%8F+x");
        assert_eq!(q, vec![
            ("a".to_string(), "1".to_string()),
            ("b".to_string(), "".to_string()),
            ("c".to_string(), "".to_string()),
            ("d".to_string(), "я x".to_string()),
        ]);
    }

    #[test]
    fn parses_simple_get() {
        let r = parse("GET /a%20b?x=1&y=2 HTTP/1.1\r\nHost: h\r\nX-Token: Abc\r\n\r\n").unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.path, "/a b");
        assert_eq!(r.query.len(), 2);
        assert!(r.headers.contains(&("x-token".to_string(), "Abc".to_string())));
        assert_eq!(r.body, "");
        assert_eq!(r.remote, "1.2.3.4:5");
    }

    #[test]
    fn parses_post_body() {
        let r = parse("POST /p HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello").unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.body, "hello");
    }

    #[test]
    fn extra_bytes_after_body_are_ignored() {
        let r = parse("POST /p HTTP/1.1\r\nContent-Length: 2\r\n\r\nhiEXTRA").unwrap();
        assert_eq!(r.body, "hi");
    }

    #[test]
    fn rejects_malformed_and_dangerous_requests() {
        assert_eq!(parse("GARBAGE\r\n\r\n").unwrap_err().status, 400);
        assert_eq!(parse("get / HTTP/1.1\r\n\r\n").unwrap_err().status, 400);
        assert_eq!(parse("GET / HTTP/2\r\n\r\n").unwrap_err().status, 505);
        assert_eq!(parse("GET x HTTP/1.1\r\n\r\n").unwrap_err().status, 400);
        // chunked — не підтримується (і захист від smuggling)
        assert_eq!(parse("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap_err().status, 501);
        // суперечливі Content-Length
        assert_eq!(parse("POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab").unwrap_err().status, 400);
        assert_eq!(parse("POST / HTTP/1.1\r\nContent-Length: -1\r\n\r\n").unwrap_err().status, 400);
        // тіло більше за ліміт
        let big = format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", MAX_BODY_BYTES + 1);
        assert_eq!(parse(&big).unwrap_err().status, 413);
        // обірване тіло
        assert_eq!(parse("POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\nab").unwrap_err().status, 400);
    }

    #[test]
    fn rejects_oversized_headers() {
        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEADER_BYTES + 100));
        assert_eq!(parse(&huge).unwrap_err().status, 431);
        let mut many = String::from("GET / HTTP/1.1\r\n");
        for i in 0..(MAX_HEADERS + 5) { many.push_str(&format!("H{}: v\r\n", i)); }
        many.push_str("\r\n");
        assert_eq!(parse(&many).unwrap_err().status, 431);
    }

    #[test]
    fn writes_well_formed_response_and_sanitizes_headers() {
        let resp = ServerResponse {
            status: 201,
            headers: vec![
                ("X-Ok".to_string(), "fine".to_string()),
                // спроба впровадити ще один заголовок через CRLF у значенні
                ("X-Evil".to_string(), "a\r\nSet-Cookie: pwned=1".to_string()),
                // некоректне ім'я заголовка — відкидається
                ("Bad Name".to_string(), "x".to_string()),
                // ці заголовки встановлює лише сервер
                ("Content-Length".to_string(), "999".to_string()),
                ("Connection".to_string(), "keep-alive".to_string()),
            ],
            body: "hello".to_string(),
        };
        let mut out: Vec<u8> = Vec::new();
        write_response(&mut out, &resp, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 201 Created\r\n"));
        assert!(text.contains("X-Ok: fine\r\n"));
        assert!(text.contains("X-Evil: aSet-Cookie: pwned=1\r\n"));
        assert!(!text.contains("\r\nSet-Cookie:"));
        assert!(!text.contains("Bad Name"));
        assert!(text.contains("Content-Length: 5\r\n"));
        assert!(!text.contains("999"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(!text.contains("keep-alive"));
        assert!(text.contains("Content-Type: text/plain; charset=utf-8\r\n"));
        assert!(text.ends_with("\r\n\r\nhello"));
    }

    #[test]
    fn head_and_204_have_no_body() {
        let mut out: Vec<u8> = Vec::new();
        write_response(&mut out, &ServerResponse::plain(200, "abc"), true).unwrap();
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("Content-Length: 3\r\n"));
        assert!(t.ends_with("\r\n\r\n"));

        let mut out2: Vec<u8> = Vec::new();
        write_response(&mut out2, &ServerResponse::plain(204, "ignored"), false).unwrap();
        let t2 = String::from_utf8(out2).unwrap();
        assert!(t2.contains("Content-Length: 0\r\n"));
        assert!(t2.ends_with("\r\n\r\n"));
    }

    #[test]
    fn value_to_response_variants() {
        let r = value_to_response(&Value::Str("hi".to_string()));
        assert_eq!((r.status, r.body.as_str()), (200, "hi"));

        let r = value_to_response(&Value::Nil);
        assert_eq!(r.status, 204);

        let mut m = OMap::new();
        m.insert(MapKey::Str("status".to_string()), Value::Num(404.0));
        m.insert(MapKey::Str("body".to_string()), Value::Str("nope".to_string()));
        let mut h = OMap::new();
        h.insert(MapKey::Str("Content-Type".to_string()), Value::Str("application/json".to_string()));
        m.insert(MapKey::Str("headers".to_string()), Value::Map(GcMap::new(h)));
        let r = value_to_response(&Value::Map(GcMap::new(m)));
        assert_eq!(r.status, 404);
        assert_eq!(r.body, "nope");
        assert_eq!(r.headers, vec![("Content-Type".to_string(), "application/json".to_string())]);

        // за замовчуванням status = 200
        let mut m2 = OMap::new();
        m2.insert(MapKey::Str("body".to_string()), Value::Str("x".to_string()));
        assert_eq!(value_to_response(&Value::Map(GcMap::new(m2))).status, 200);

        // некоректний status і помилка обробника -> 500
        let mut bad = OMap::new();
        bad.insert(MapKey::Str("status".to_string()), Value::Num(9999.0));
        assert_eq!(value_to_response(&Value::Map(GcMap::new(bad))).status, 500);
        assert_eq!(value_to_response(&Value::Err(Box::new(Value::Str("boom".to_string())))).status, 500);
        assert_eq!(value_to_response(&Value::Num(1.0)).status, 500);
    }

    // ----- rate limiting -----

    #[test]
    fn token_bucket_allows_a_burst_then_refills() {
        let l = RateLimiter::new(RateLimit { per_second: 2.0, burst: 3.0, trust_forwarded: false });
        let t0 = Instant::now();
        for _ in 0..3 { assert!(l.check("a", t0).is_ok()); }
        let wait = l.check("a", t0).unwrap_err();
        assert!(wait >= Duration::from_millis(400) && wait <= Duration::from_millis(600), "{wait:?}");
        // інший клієнт не страждає
        assert!(l.check("b", t0).is_ok());
        // через 0.5 с (при 2/с) з'являється рівно один токен
        let t1 = t0 + Duration::from_millis(500);
        assert!(l.check("a", t1).is_ok());
        assert!(l.check("a", t1).is_err());
        // довга пауза не накопичує більше burst
        let t2 = t1 + Duration::from_secs(3600);
        for _ in 0..3 { assert!(l.check("a", t2).is_ok()); }
        assert!(l.check("a", t2).is_err());
    }

    #[test]
    fn client_key_ignores_port_groups_ipv6_and_honours_forwarded_only_when_trusted() {
        let mut r = parse("GET / HTTP/1.1\r\nX-Forwarded-For: 9.9.9.9, 7.7.7.7\r\n\r\n").unwrap();
        r.remote = "1.2.3.4:5555".to_string();
        assert_eq!(client_key(&r, false), "1.2.3.4");
        r.remote = "1.2.3.4:6666".to_string();
        assert_eq!(client_key(&r, false), "1.2.3.4", "інший порт — той самий клієнт");
        assert_eq!(client_key(&r, true), "7.7.7.7", "довіряємо лише останньому (доданому проксі) елементу");
        r.remote = "[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:80".to_string();
        let a = client_key(&r, false);
        r.remote = "[2001:db8:1:2:1:2:3:4]:81".to_string();
        assert_eq!(a, client_key(&r, false), "одна /64 — один клієнт");
        r.remote = "[2001:db8:1:3::1]:81".to_string();
        assert_ne!(a, client_key(&r, false));
    }

    #[test]
    fn limiter_table_stays_bounded() {
        let l = RateLimiter::new(RateLimit { per_second: 1.0, burst: 1.0, trust_forwarded: false });
        let t = Instant::now();
        for i in 0..(RATE_TABLE_CAP + 10) { let _ = l.check(&format!("k{i}"), t); }
        assert!(l.table.lock().unwrap().len() <= RATE_TABLE_CAP + 1);
    }

    #[test]
    fn server_options_validation() {
        let m = |pairs: Vec<(&str, Value)>| { let mut o = OMap::new(); for (k, v) in pairs { o.insert(MapKey::Str(k.to_string()), v); } Value::Map(GcMap::new(o)) };
        assert!(parse_server_options(&Value::Nil).unwrap().rate_limit.is_none());
        let o = parse_server_options(&m(vec![("rateLimit", Value::Num(5.5))])).unwrap().rate_limit.unwrap();
        assert_eq!((o.per_second, o.burst, o.trust_forwarded), (5.5, 6.0, false));
        let o = parse_server_options(&m(vec![("rateLimit", Value::Num(10.0)), ("burst", Value::Num(50.0)), ("trustForwarded", Value::Bool(true))])).unwrap().rate_limit.unwrap();
        assert_eq!((o.burst, o.trust_forwarded), (50.0, true));
        for bad in [
            vec![("rateLimit", Value::Num(0.0))], vec![("rateLimit", Value::Str("x".into()))], vec![("burst", Value::Num(3.0))],
            vec![("trustForwarded", Value::Bool(true))], vec![("rateLimit", Value::Num(1.0)), ("nope", Value::Num(1.0))],
            vec![("rateLimit", Value::Num(1.0)), ("burst", Value::Num(0.5))],
        ] { assert!(parse_server_options(&m(bad)).is_err()); }
        assert!(parse_server_options(&Value::Num(1.0)).is_err());
    }

    #[test]
    fn server_answers_429_with_retry_after_and_keeps_the_connection() {
        let opts = ServerOptions { rate_limit: Some(RateLimit { per_second: 0.5, burst: 2.0, trust_forwarded: false }), ..ServerOptions::default() };
        let (h, addr, remotes) = test_server(opts);
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        let mut codes = Vec::new();
        let mut last_head = String::new();
        for _ in 0..4 {
            s.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let (st, head, _) = read_one(&mut s, &mut pend).expect("429 не рве з'єднання");
            codes.push(st);
            last_head = head;
        }
        assert_eq!(codes, [200, 200, 429, 429], "{codes:?}");
        assert!(last_head.contains("Retry-After: 2"), "{last_head}");
        assert!(last_head.contains("Connection: keep-alive"), "{last_head}");
        assert_eq!(remotes.lock().unwrap().len(), 2, "обробник бачить лише дозволені запити");
        h.stop();
    }

    // ----- keep-alive (раніше: одне з'єднання = один запит, Connection: close завжди) -----

    use std::net::TcpStream as Tcp;
    use std::sync::{Arc as A, Mutex as M};

    fn parse_bytes(raw: &[u8]) -> ParsedRequest { read_request(&mut std::io::Cursor::new(raw.to_vec()), "r".into()).unwrap() }

    #[test]
    fn pipelined_requests_in_one_buffer_are_parsed_one_by_one_without_loss() {
        let raw = b"POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET /b?x=1 HTTP/1.1\r\n\r\nPOST /c HTTP/1.1\r\nContent-Length: 2\r\n\r\nzz".to_vec();
        let mut cur = std::io::Cursor::new(raw);
        let mut buf = Vec::new();
        let r1 = read_request_buf(&mut cur, &mut buf, "r".into()).unwrap();
        assert_eq!((r1.method.as_str(), r1.path.as_str(), r1.body.as_str()), ("POST", "/a", "abc"));
        let r2 = read_request_buf(&mut cur, &mut buf, "r".into()).unwrap();
        assert_eq!((r2.method.as_str(), r2.path.as_str(), r2.body.as_str()), ("GET", "/b", ""));
        let r3 = read_request_buf(&mut cur, &mut buf, "r".into()).unwrap();
        assert_eq!((r3.path.as_str(), r3.body.as_str()), ("/c", "zz"));
        assert!(buf.is_empty(), "після останнього запиту в буфері нічого не лишається");
    }

    #[test]
    fn keep_alive_follows_http_rules() {
        assert!(parse_bytes(b"GET / HTTP/1.1\r\n\r\n").keep_alive, "HTTP/1.1 за замовчуванням тримає");
        assert!(!parse_bytes(b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n").keep_alive);
        assert!(!parse_bytes(b"GET / HTTP/1.1\r\nConnection: Keep-Alive, Close\r\n\r\n").keep_alive, "close перемагає");
        assert!(!parse_bytes(b"GET / HTTP/1.0\r\n\r\n").keep_alive, "HTTP/1.0 за замовчуванням закриває");
        assert!(parse_bytes(b"GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n").keep_alive);
    }

    #[test]
    fn response_announces_keep_alive_or_close() {
        let mut b = Vec::new();
        write_response_ka(&mut b, &ServerResponse::plain(200, "ok"), false, Some((Duration::from_secs(5), 7))).unwrap();
        let t = String::from_utf8(b).unwrap();
        assert!(t.contains("Connection: keep-alive\r\n") && t.contains("Keep-Alive: timeout=5, max=7\r\n"), "{t}");
        let mut b = Vec::new();
        write_response(&mut b, &ServerResponse::plain(200, "ok"), false).unwrap();
        assert!(String::from_utf8(b).unwrap().contains("Connection: close\r\n"));
    }

    /// Читає одну відповідь (заголовки + тіло за Content-Length). `None`, якщо сервер закрив з'єднання.
    fn read_one(s: &mut Tcp, pending: &mut Vec<u8>) -> Option<(u16, String, String)> {
        s.set_read_timeout(Some(Duration::from_secs(5))).ok();
        let mut chunk = [0u8; 1024];
        loop {
            if let Some(pos) = pending.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&pending[..pos]).to_string();
                let len = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                if pending.len() >= pos + 4 + len {
                    let body = String::from_utf8_lossy(&pending[pos + 4..pos + 4 + len]).to_string();
                    pending.drain(..pos + 4 + len);
                    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
                    return Some((status, head, body));
                }
            }
            match s.read(&mut chunk) { Ok(0) | Err(_) => return None, Ok(n) => pending.extend_from_slice(&chunk[..n]) }
        }
    }

    fn test_server(opts: ServerOptions) -> (ServerHandle, SocketAddr, A<M<Vec<String>>>) {
        let remotes = A::new(M::new(Vec::new()));
        let r2 = A::clone(&remotes);
        let h = start_with("127.0.0.1", 0, opts, move |inc: Incoming| {
            r2.lock().unwrap().push(inc.req.remote.clone());
            let _ = inc.reply.send(ServerResponse::plain(200, &format!("hi {}", inc.req.path)));
            true
        }).unwrap();
        let addr = h.addr();
        (h, addr, remotes)
    }

    #[test]
    fn several_requests_travel_over_one_connection() {
        let (h, addr, remotes) = test_server(ServerOptions::default());
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        for i in 0..4 {
            s.write_all(format!("GET /r{i} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).unwrap();
            let (st, head, body) = read_one(&mut s, &mut pend).expect("з'єднання має лишатись відкритим");
            assert_eq!(st, 200);
            assert_eq!(body, format!("hi /r{i}"));
            assert!(head.contains("Connection: keep-alive"), "{head}");
        }
        let uniq: std::collections::HashSet<String> = remotes.lock().unwrap().iter().cloned().collect();
        assert_eq!(uniq.len(), 1, "усі 4 запити прийшли з ОДНОГО з'єднання: {uniq:?}");
        h.stop();
    }

    #[test]
    fn connection_close_and_http10_end_the_connection_after_the_response() {
        let (h, addr, _) = test_server(ServerOptions::default());
        for req in ["GET /a HTTP/1.1\r\nConnection: close\r\n\r\n", "GET /a HTTP/1.0\r\n\r\n"] {
            let mut s = Tcp::connect(addr).unwrap();
            let mut pend = Vec::new();
            s.write_all(req.as_bytes()).unwrap();
            let (_, head, _) = read_one(&mut s, &mut pend).unwrap();
            assert!(head.contains("Connection: close"), "{head}");
            assert!(read_one(&mut s, &mut pend).is_none(), "після Connection: close сервер закриває з'єднання");
        }
        h.stop();
    }

    #[test]
    fn builtin_probes_and_metrics_bypass_the_handler_and_the_rate_limit() {
        let opts = ServerOptions {
            health: true, metrics: true,
            rate_limit: Some(RateLimit { per_second: 0.1, burst: 1.0, trust_forwarded: false }),
            ..ServerOptions::default()
        };
        let (h, addr, remotes) = test_server(opts);
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        for _ in 0..5 {
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let (st, _, body) = read_one(&mut s, &mut pend).unwrap();
            assert_eq!((st, body.as_str()), (200, "ok"));
        }
        s.write_all(b"GET /readyz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (st, _, body) = read_one(&mut s, &mut pend).unwrap();
        assert_eq!((st, body.as_str()), (200, "ready"));
        s.write_all(b"GET /metrics HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (st, head, body) = read_one(&mut s, &mut pend).unwrap();
        assert_eq!(st, 200);
        assert!(head.contains("text/plain; version=0.0.4"), "{head}");
        assert!(body.contains("oberih_build_info"), "{body}");
        assert!(remotes.lock().unwrap().is_empty(), "обробник не мав бачити службові запити");
        // Звичайний запит іде в обробник; POST на /healthz — теж у обробник.
        s.write_all(b"GET /x HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (_, _, body) = read_one(&mut s, &mut pend).unwrap();
        assert_eq!(body, "hi /x");
        h.stop();
    }

    #[test]
    fn probes_are_off_unless_enabled() {
        let (h, addr, _) = test_server(ServerOptions::default());
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
        let (_, _, body) = read_one(&mut s, &mut pend).unwrap();
        assert_eq!(body, "hi /healthz");
        h.stop();
    }

    #[test]
    fn server_options_accept_health_and_metrics() {
        let m = |pairs: Vec<(&str, Value)>| { let mut o = OMap::new(); for (k, v) in pairs { o.insert(MapKey::Str(k.to_string()), v); } Value::Map(GcMap::new(o)) };
        let o = parse_server_options(&m(vec![("health", Value::Bool(true)), ("metrics", Value::Bool(true))])).unwrap();
        assert!(o.health && o.metrics);
        assert!(parse_server_options(&m(vec![("health", Value::Num(1.0))])).is_err());
    }

    #[test]
    fn pipelined_requests_over_the_wire_get_ordered_responses() {
        let (h, addr, _) = test_server(ServerOptions::default());
        let mut s = Tcp::connect(addr).unwrap();
        s.write_all(b"GET /1 HTTP/1.1\r\n\r\nGET /2 HTTP/1.1\r\n\r\nGET /3 HTTP/1.1\r\n\r\n").unwrap();
        let mut pend = Vec::new();
        for i in 1..=3 {
            let (_, _, body) = read_one(&mut s, &mut pend).unwrap();
            assert_eq!(body, format!("hi /{i}"));
        }
        h.stop();
    }

    #[test]
    fn request_cap_per_connection_ends_with_connection_close() {
        let (h, addr, _) = test_server(ServerOptions { keep_alive_idle: Duration::from_secs(5), max_requests_per_connection: 2, rate_limit: None, health: false, metrics: false });
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        s.write_all(b"GET /a HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_one(&mut s, &mut pend).unwrap().1.contains("keep-alive"));
        s.write_all(b"GET /b HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_one(&mut s, &mut pend).unwrap().1.contains("Connection: close"), "другий запит — останній");
        assert!(read_one(&mut s, &mut pend).is_none());
        // 0 = keep-alive вимкнено повністю
        let (h0, a0, _) = test_server(ServerOptions { keep_alive_idle: Duration::from_secs(5), max_requests_per_connection: 0, rate_limit: None, health: false, metrics: false });
        let mut s0 = Tcp::connect(a0).unwrap();
        s0.write_all(b"GET /a HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_one(&mut s0, &mut Vec::new()).unwrap().1.contains("Connection: close"));
        h.stop(); h0.stop();
    }

    #[test]
    fn idle_connection_is_closed_after_the_idle_timeout() {
        let (h, addr, _) = test_server(ServerOptions { keep_alive_idle: Duration::from_millis(400), max_requests_per_connection: 100, rate_limit: None, health: false, metrics: false });
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        s.write_all(b"GET /a HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_one(&mut s, &mut pend).is_some());
        let t = Instant::now();
        assert!(read_one(&mut s, &mut pend).is_none(), "сервер мав закрити простоюче з'єднання");
        assert!(t.elapsed() < Duration::from_secs(3), "закрито за {:?}", t.elapsed());
        h.stop();
    }

    #[test]
    fn stopping_the_server_closes_idle_keep_alive_connections_quickly() {
        // Інакше graceful shutdown чекав би весь keep_alive_idle (5 с) на кожне з'єднання.
        let (h, addr, _) = test_server(ServerOptions::default());
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        s.write_all(b"GET /a HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_one(&mut s, &mut pend).is_some());
        h.stop();
        let t = Instant::now();
        h.wait_idle(Duration::from_secs(3));
        assert!(read_one(&mut s, &mut pend).is_none());
        assert!(t.elapsed() < Duration::from_secs(2), "зупинка забрала {:?}", t.elapsed());
    }

    #[test]
    fn a_malformed_second_request_gets_400_and_the_connection_is_closed() {
        let (h, addr, _) = test_server(ServerOptions::default());
        let mut s = Tcp::connect(addr).unwrap();
        let mut pend = Vec::new();
        s.write_all(b"GET /ok HTTP/1.1\r\n\r\n").unwrap();
        assert_eq!(read_one(&mut s, &mut pend).unwrap().0, 200);
        s.write_all(b"BROKEN\r\n\r\n").unwrap();
        assert_eq!(read_one(&mut s, &mut pend).unwrap().0, 400);
        assert!(read_one(&mut s, &mut pend).is_none(), "після помилки розбору з'єднання закрито");
        h.stop();
    }
}
