//! HTTP-сервер бесконечного WAV: отдаёт захваченный звук как 16-битный PCM WAV —
//! формат, который Default Media Receiver Chromecast может играть по простой ссылке.
//! Порт PCMStreamServer из StreamServer.swift.
//!
//! Слушатель доступен из LAN (колонка должна забирать звук), поэтому доступ ограничен:
//! путь содержит случайный токен на маршрут, обслуживается только GET/HEAD на этот
//! точный путь, и только с IP-адреса колонки, которой мы отправили ссылку.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Sender, TrySendError};

use crate::spsc::{AtomicF64, SpscRing};

pub const MAX_REQUEST_BYTES: usize = 8_192;
pub const MAX_CLIENTS: usize = 2;
/// Ограничение «в полёте»: чанков в канале клиента. Колонка буферизует и читает
/// не сразу, поэтому запас побольше; отставание прощается в пределах SLOW_GRACE.
pub const MAX_IN_FLIGHT_CHUNKS: usize = 400; // ≈4 с по 10 мс
/// Льготный срок: очередь держится полной столько, и только потом колонка
/// отключается как медленная (у неё есть время догнать и начать читать).
pub const SLOW_GRACE: Duration = Duration::from_secs(8);
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BLOCK_SAMPLES: usize = 16_384 * 2;

struct ClientEntry {
    id: u64,
    tx: Sender<Vec<u8>>,
    /// Когда очередь впервые заполнилась (None — очередь свободна).
    full_since: Option<Instant>,
}

/// Разделяемое состояние сервера (атомы и Arc — потоки без циклов).
struct Inner {
    ring: SpscRing<i16>,
    rate: AtomicF64,
    timeline_bytes: AtomicU64,
    stopped: AtomicBool,
    allowed: Mutex<Option<String>>,
    clients: Mutex<Vec<ClientEntry>>,
    path: String,
    port: u16,
    next_id: AtomicU64,
    refused: AtomicU64,
    header_timeouts: AtomicU64,
    slow_disconnects: AtomicU64,
    /// Колонка сама оборвала HTTP-поток звука (сеть или колонка перестала читать).
    net_disconnects: AtomicU64,
}

pub struct PcmStreamServer {
    inner: Arc<Inner>,
    drain_thread: Option<JoinHandle<()>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl PcmStreamServer {
    /// Запускает сервер. `port` = 0 — система сама выберет свободный.
    /// `bind` — адрес прослушивания (0.0.0.0 для всей сети, 127.0.0.1 для тестов).
    pub fn start(bind: &str, port: u16) -> std::io::Result<Self> {
        let listener = TcpListener::bind(format!("{bind}:{port}"))?;
        listener.set_nonblocking(true)?;
        let actual_port = listener.local_addr()?.port();
        let inner = Arc::new(Inner {
            ring: SpscRing::new(48_000 * 2 * 5, 0i16),
            rate: AtomicF64::new(0.0),
            timeline_bytes: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            allowed: Mutex::new(None),
            clients: Mutex::new(Vec::new()),
            path: format!("/{}/stream.wav", random_token()),
            port: actual_port,
            next_id: AtomicU64::new(1),
            refused: AtomicU64::new(0),
            header_timeouts: AtomicU64::new(0),
            slow_disconnects: AtomicU64::new(0),
            net_disconnects: AtomicU64::new(0),
        });
        let drain_inner = Arc::clone(&inner);
        let drain_thread = thread::spawn(move || run_drain_loop(&drain_inner));
        let accept_inner = Arc::clone(&inner);
        let accept_thread = thread::spawn(move || run_accept_loop(listener, &accept_inner));
        Ok(Self {
            inner,
            drain_thread: Some(drain_thread),
            accept_thread: Some(accept_thread),
        })
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn path(&self) -> &str {
        &self.inner.path
    }

    /// Секунды звука на таймлайне сервера (против чего колонка считает currentTime).
    pub fn streamed_seconds(&self) -> f64 {
        // До первого звука считаем время по номинальным 48 кГц:
        // таймлайн должен идти и пока источником идёт тишина.
        let r = self.inner.rate.value();
        let r = if r > 0.0 { r } else { 48_000.0 };
        self.inner.timeline_bytes.load(Ordering::Relaxed) as f64 / (r * 4.0)
    }

    /// Есть ли сейчас клиент, получающий поток.
    pub fn has_clients(&self) -> bool {
        !self.inner.clients.lock().unwrap().is_empty()
    }

    /// Только этот IP обслуживается. None = ещё никто (ставится, когда колонка известна).
    pub fn allow(&self, ip: &str) {
        *self.inner.allowed.lock().unwrap() = Some(normalize_ip(ip));
    }

    /// Сколько запросов отклонено (не тот IP или нет разрешённого адреса).
    pub fn refused_count(&self) -> u64 {
        self.inner.refused.load(Ordering::Relaxed)
    }

    /// Сколько запросов не дождались за 5 с (колонка открыла сокет и пропала).
    pub fn header_timeout_count(&self) -> u64 {
        self.inner.header_timeouts.load(Ordering::Relaxed)
    }

    /// Сколько раз сервер отключил колонку как медленную: очередь «в полёте»
    /// переполнилась — поток не успевал кормить колонку, буфер колонки опустошался.
    pub fn slow_disconnect_count(&self) -> u64 {
        self.inner.slow_disconnects.load(Ordering::Relaxed)
    }

    /// Сколько раз колонка сама оборвала HTTP-поток звука (сбой сети или колонка
    /// перестала читать) — в отличие от «сервер отключил как медленную».
    pub fn net_disconnect_count(&self) -> u64 {
        self.inner.net_disconnects.load(Ordering::Relaxed)
    }

    /// Останавливает прослушивание и отключает всех клиентов. Можно вызывать повторно.
    pub fn stop(&mut self) {
        if self.inner.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        // Закрываем каналы — потоки отправки выйдут сами.
        for c in self.inner.clients.lock().unwrap().drain(..) {
            drop(c.tx);
        }
        if let Some(t) = self.accept_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.drain_thread.take() {
            let _ = t.join();
        }
    }

    /// Ждёт, пока поток начнётся (нужна частота дискретизации для WAV-заголовка).
    pub fn wait_for_audio_format(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.inner.rate.value() == 0.0 {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
        true
    }

    // MARK: AudioSink (поток реального времени)

    /// `stereo` — чередующиеся L/R сэмплы в диапазоне [-1, 1].
    pub fn consume(&self, stereo: &[f32], sample_rate: f64) {
        if self.inner.rate.value() == 0.0 {
            self.inner.rate.set(sample_rate); // только этот поток пишет
        }
        // Пишем циклом: блок больше лимита не обрезается (иначе молча теряются
        // сэмплы и колонка слышит треск). Если буфер полон — write отбросит и
        // посчитает через dropped().
        let mut done = 0usize;
        while done < stereo.len() {
            let n = (stereo.len() - done).min(MAX_BLOCK_SAMPLES);
            let mut scratch: Vec<i16> = Vec::with_capacity(n);
            for i in 0..n {
                let v = stereo[done + i].clamp(-1.0, 1.0) * 32767.0;
                scratch.push(v as i16);
            }
            let w = self.inner.ring.write(&scratch);
            done += w;
            if w == 0 {
                break;
            }
        }
    }
}

impl Drop for PcmStreamServer {
    fn drop(&mut self) {
        self.stop();
    }
}

// MARK: Фоновые потоки

/// Тик раздачи. Отдаётся всё, что накопилось: темп задаёт источник (он идёт в
/// реальном времени и сам заполняет паузы тишиной, source.rs). Ограничивать отдачу
/// «20 мс за тик» нельзя: тик всегда чуть длиннее, звук копится, хвост приходится
/// выбрасывать, а колонка играет быстрее, чем её кормят, и её буфер тает до обрыва.
const DRAIN_TICK: Duration = Duration::from_millis(10);
/// Накопилось больше — это уже лишняя задержка, а не дрожание: старое выбрасываем.
const MAX_BACKLOG_SECONDS: f64 = 0.5;
/// Источник молчит дольше — сервер сам досыпает тишину (страховка: обычно
/// тишину досыпает источник, и раньше).
const SERVER_GAP: Duration = Duration::from_millis(300);

fn run_drain_loop(inner: &Inner) {
    let mut scratch = vec![0i16; 48_000 * 2];
    let mut peak_acc = 0i32;
    let mut dbg_at = Instant::now();
    let mut last_audio = Instant::now();
    let mut padded = 0.0f64; // кадров тишины с last_audio
    loop {
        if inner.stopped.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(DRAIN_TICK);
        let rate = if inner.rate.value() > 0.0 { inner.rate.value() } else { 48_000.0 };
        let avail = inner.ring.available_to_read();
        let mut faded = false;
        let keep = (rate * 2.0 * 0.05) as usize;
        if avail as f64 > rate * 2.0 * MAX_BACKLOG_SECONDS {
            let mut to_drop = avail.saturating_sub(keep) & !1; // целые стерео-кадры
            while to_drop > 0 {
                let lim = to_drop.min(scratch.len());
                let n = inner.ring.read(&mut scratch[..lim]);
                if n == 0 {
                    break;
                }
                to_drop -= n;
            }
            faded = true;
        }
        let count = inner.ring.read(&mut scratch);
        if server_log() && count > 0 {
            let mut peak = 0i32;
            for i in 0..count {
                let a = scratch[i].abs() as i32;
                if a > peak {
                    peak = a;
                }
            }
            if peak > peak_acc {
                peak_acc = peak;
            }
            if dbg_at.elapsed() >= Duration::from_secs(1) {
                println!("[server dbg] пик={:.3} dropped={} avail={}", peak_acc as f64 / 32767.0, inner.ring.dropped(), inner.ring.available_to_read());
                peak_acc = 0;
                dbg_at = Instant::now();
            }
        }
        if faded && count > 1 {
            // Стyk после сброса сглаживаем 10-мс фейдом — иначе щелчок.
            let ramp = 960usize.min(count);
            for i in 0..ramp {
                let a = i as f32 / ramp as f32;
                let w = 0.5 - 0.5 * (std::f32::consts::PI * a).cos();
                scratch[i] = (scratch[i] as f32 * w) as i16;
            }
        }
        let chunk: Vec<u8> = if count == 0 {
            // Источника нет (ещё не начал или остановился): кормим колонку тишиной в
            // реальном темпе — иначе LIVE-поток рвётся и колонка уходит в IDLE.
            let gap = last_audio.elapsed();
            if gap < SERVER_GAP {
                continue;
            }
            let due = (gap.as_secs_f64() * rate - padded).floor().max(0.0);
            padded += due;
            vec![0u8; due as usize * 4]
        } else {
            last_audio = Instant::now();
            padded = 0.0;
            // Сэмплы уходят как 16-битный little-endian PCM.
            let mut c = Vec::with_capacity(count * 2);
            for s in &scratch[..count] {
                c.extend_from_slice(&s.to_le_bytes());
            }
            c
        };
        if chunk.is_empty() {
            continue;
        }
        let mut delivered = false;
        let mut ids_to_remove = Vec::new();
        {
            let mut clients = inner.clients.lock().unwrap();
            for c in clients.iter_mut() {
                match c.tx.try_send(chunk.clone()) {
                    Ok(()) => {
                        delivered = true;
                        c.full_since = None;
                    }
                    Err(TrySendError::Full(_)) => {
                        // Колонка читает медленно или приостановила чтение: даём ей
                        // время догнать (SLOW_GRACE), отключаем только если очередь
                        // стоит полной дольше льготы.
                        let now = Instant::now();
                        match c.full_since {
                            None => c.full_since = Some(now),
                            Some(t) if now.duration_since(t) >= SLOW_GRACE => {
                                inner.slow_disconnects.fetch_add(1, Ordering::Relaxed);
                                if server_log() { println!("[server] клиент #{} отключён как медленный", c.id); }
                                ids_to_remove.push(c.id);
                            }
                            _ => {}
                        }
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        if server_log() { println!("[server] клиент #{} отвалился сам", c.id); }
                        ids_to_remove.push(c.id);
                    }
                }
            }
        }
        if !ids_to_remove.is_empty() {
            inner
                .clients
                .lock()
                .unwrap()
                .retain(|c| !ids_to_remove.contains(&c.id));
        }
        if delivered {
            // Один раз на блок, только если кто-то получил.
            inner.timeline_bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
    }
}

fn run_accept_loop(listener: TcpListener, inner: &Arc<Inner>) {
    loop {
        if inner.stopped.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, addr)) => handle_connection(&stream, &addr.ip().to_string(), inner),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }
}

/// Читает запрос (ограниченный), решает 200/400/403/404/405 и при успехе начинает
/// поток отправки. Работает в потоке accept: запрос маленький, read timeout 5 с.
fn handle_connection(mut stream: &TcpStream, remote_ip: &str, inner: &Arc<Inner>) {
    // Обслуживается только адрес колонки — остальным отказываем до чтения запроса.
    let allowed = inner.allowed.lock().unwrap().clone();
    match &allowed {
        Some(a) if normalize_ip(remote_ip) == *a => {}
        _ => {
            inner.refused.fetch_add(1, Ordering::Relaxed);
            reply(stream, 403);
            return;
        }
    }
    // Сокет, принятый от неблокирующего listener, наследует неблокирующий режим:
    // write_all сразу падает с WSAEWOULDBLOCK, когда буфер отправки полон, — и это
    // ошибочно считается обрывом колонки. Нужен блокирующий режим: запись ждёт
    // освобождения буфера вместо ошибки.
    stream.set_nonblocking(false).ok();
    stream
        .set_read_timeout(Some(DEFAULT_HEADER_TIMEOUT))
        .ok();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let complete = loop {
        match stream.read(&mut chunk) {
            Ok(0) => break false,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break true;
                }
                if buf.len() >= MAX_REQUEST_BYTES {
                    break false;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                inner.header_timeouts.fetch_add(1, Ordering::Relaxed);
                break false;
            }
            Err(_) => break false,
        }
    };
    if !complete {
        reply(stream, 400);
        return;
    }
    let request = String::from_utf8_lossy(&buf).to_string();
    if server_log() {
        println!("[server req] {}", request.replace("\r\n", " | "));
    }
    let status = validate(&request, remote_ip, allowed.as_deref(), &inner.path);
    if server_log() {
        let line = request.lines().next().unwrap_or("");
        println!("[server] {remote_ip}: {line} -> {status}");
    }
    if status != 200 {
        reply(stream, status);
        return;
    }
    let mut response =
        b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nCache-Control: no-cache\r\nAccept-Ranges: bytes\r\nConnection: keep-alive\r\n\r\n"
            .to_vec();
    if request.starts_with("HEAD ") {
        let _ = stream.write_all(&response);
        return;
    }
    if inner.clients.lock().unwrap().len() >= MAX_CLIENTS {
        reply(stream, 503);
        return;
    }
    let r = inner.rate.value();
    response.extend_from_slice(&wav_header(if r > 0.0 { r as u32 } else { 48_000 }, 2, 16));
    if stream.write_all(&response).is_err() {
        return;
    }
    // Поток отправки: получает чанки из канала, пишет в сокет.
    let id = inner.next_id.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = bounded::<Vec<u8>>(MAX_IN_FLIGHT_CHUNKS);
    inner.clients.lock().unwrap().push(ClientEntry { id, tx, full_since: None });
    if server_log() { println!("[server] клиент #{id} получил поток"); }
    let send_inner = Arc::clone(inner);
    let mut send_stream = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => {
            inner.clients.lock().unwrap().retain(|c| c.id != id);
            return;
        }
    };
    send_stream.set_nonblocking(false).ok();
    thread::spawn(move || {
        let mut sent = 0u64;
        loop {
            match rx.recv() {
                Ok(chunk) => {
                    if let Err(e) = send_stream.write_all(&chunk) {
                        // Колонка оборвала HTTP-поток: сбой сети или колонка перестала читать.
                        send_inner.net_disconnects.fetch_add(1, Ordering::Relaxed);
                        if server_log() {
                            let r = send_inner.rate.value();
                            let r = if r > 0.0 { r } else { 48_000.0 };
                            println!("[server] клиент #{id} оборвал поток: {e}; отправлено {:.1} с звука", sent as f64 / (r * 4.0));
                        }
                        break;
                    }
                    sent += chunk.len() as u64;
                }
                Err(_) => break, // канал закрыт (stop)
            }
        }
        send_inner.clients.lock().unwrap().retain(|c| c.id != id);
    });
}

fn reply(mut stream: &TcpStream, status: u16) {
    let text = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        503 => "Service Unavailable",
        _ => "Error",
    };
    let r = format!("HTTP/1.1 {status} {text}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    let _ = stream.write_all(r.as_bytes());
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// Диагностика HTTP-сервера: логи соединений при AUDIOHUB_SERVER_LOG=1.
fn server_log() -> bool {
    std::env::var("AUDIOHUB_SERVER_LOG").is_ok()
}

fn random_token() -> String {
    // 16 случайных байт в hex: xorshift64 от системного времени.
    let seed = {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        t ^ (t.wrapping_shl(32).wrapping_mul(0x9E3779B97F4A7C15))
    };
    let mut state = seed | 1;
    let mut out = String::with_capacity(32);
    for _ in 0..16 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.push_str(&format!("{:02x}", (state & 0xFF) as u8));
    }
    out
}

/// "192.168.1.5%en0" → "192.168.1.5", "::ffff:192.168.1.5" → "192.168.1.5".
pub fn normalize_ip(ip: &str) -> String {
    let mut s = ip.split('%').next().unwrap_or(ip).to_string();
    if s.starts_with('[') && s.ends_with(']') {
        s = s[1..s.len() - 1].to_string();
    }
    if s.to_lowercase().starts_with("::ffff:") && s.contains('.') {
        s = s[7..].to_string();
    }
    s
}

/// Решает, чем ответить на запрос: 200 или 400/403/404/405.
pub fn validate(request: &str, remote_ip: &str, allowed_ip: Option<&str>, path: &str) -> u16 {
    let first_line = request.split('\n').next().unwrap_or("").trim_end_matches('\r');
    let parts: Vec<&str> = first_line.split(' ').collect();
    if parts.len() != 3 || !parts[2].starts_with("HTTP/1.") {
        return 400;
    }
    match allowed_ip {
        Some(a) if normalize_ip(remote_ip) == a => {}
        _ => return 403,
    }
    if parts[0] != "GET" && parts[0] != "HEAD" {
        return 405;
    }
    // Строку запроса игнорируем, но сам путь должен совпадать точно.
    let path_only = parts[1].split('?').next().unwrap_or("");
    if path_only != path {
        return 404;
    }
    200
}

pub fn wav_header(sample_rate: u32, channels: u16, bits: u16) -> Vec<u8> {
    let mut d = Vec::with_capacity(44);
    let block = channels * bits / 8;
    d.extend_from_slice(b"RIFF");
    d.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    d.extend_from_slice(b"WAVE");
    d.extend_from_slice(b"fmt ");
    d.extend_from_slice(&16u32.to_le_bytes());
    d.extend_from_slice(&1u16.to_le_bytes()); // PCM
    d.extend_from_slice(&channels.to_le_bytes());
    d.extend_from_slice(&sample_rate.to_le_bytes());
    d.extend_from_slice(&(sample_rate * u32::from(block)).to_le_bytes());
    d.extend_from_slice(&block.to_le_bytes());
    d.extend_from_slice(&bits.to_le_bytes());
    d.extend_from_slice(b"data");
    d.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_exact_layout() {
        let h = wav_header(48_000, 2, 16);
        assert_eq!(h.len(), 44);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(&h[8..12], b"WAVE");
        assert_eq!(&h[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(h[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(h[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(h[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(h[28..32].try_into().unwrap()), 48_000 * 4);
        assert_eq!(&h[36..40], b"data");
    }

    #[test]
    fn normalize_ip_variants() {
        assert_eq!(normalize_ip("192.168.1.5"), "192.168.1.5");
        assert_eq!(normalize_ip("192.168.1.5%en0"), "192.168.1.5");
        assert_eq!(normalize_ip("[::1]"), "::1");
        assert_eq!(normalize_ip("::ffff:192.168.1.5"), "192.168.1.5");
    }

    #[test]
    fn validate_status_codes() {
        let path = "/abc/stream.wav";
        // 200: всё верно
        assert_eq!(
            validate(&format!("GET {} HTTP/1.1\r\nHost: x\r\n\r\n", path), "10.0.0.5", Some("10.0.0.5"), path),
            200
        );
        // 200: HEAD тоже можно, query-строка игнорируется
        assert_eq!(
            validate(&format!("HEAD {}?x=1 HTTP/1.1\r\n\r\n", path), "10.0.0.5", Some("10.0.0.5"), path),
            200
        );
        // 403: не тот IP
        assert_eq!(validate(&format!("GET {} HTTP/1.1\r\n\r\n", path), "10.0.0.6", Some("10.0.0.5"), path), 403);
        // 403: ещё никто не разрешён
        assert_eq!(validate(&format!("GET {} HTTP/1.1\r\n\r\n", path), "10.0.0.5", None, path), 403);
        // 404: другой путь
        assert_eq!(validate("GET /wrong HTTP/1.1\r\n\r\n", "10.0.0.5", Some("10.0.0.5"), path), 404);
        // 405: другой метод
        assert_eq!(validate(&format!("POST {} HTTP/1.1\r\n\r\n", path), "10.0.0.5", Some("10.0.0.5"), path), 405);
        // 400: мусорная первая строка
        assert_eq!(validate("nonsense\r\n\r\n", "10.0.0.5", Some("10.0.0.5"), path), 400);
    }

    #[test]
    fn server_streams_audio_to_allowed_client() {
        let mut server = PcmStreamServer::start("127.0.0.1", 0).unwrap();
        server.allow("127.0.0.1");
        // Секунда звука 48 кГц стерео.
        server.consume(&vec![0.5f32; 96_000], 48_000.0);
        assert!(server.wait_for_audio_format(Duration::from_secs(2)));

        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        write!(stream, "GET {} HTTP/1.1\r\nHost: x\r\n\r\n", server.path()).unwrap();
        let mut buf = Vec::new();
        let mut acc = [0u8; 65_536];
        let deadline = Instant::now() + Duration::from_secs(5);
        // Ждём заголовки + WAV-заголовок + хотя бы 1000 байт звука.
        while Instant::now() < deadline {
            server.consume(&vec![0.5f32; 4_800], 48_000.0);
            let n = match stream.read(&mut acc) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(_) => break,
            };
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&acc[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                if buf.len() >= pos + 4 + 44 + 1000 {
                    break;
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf).to_string();
        assert!(text.starts_with("HTTP/1.1 200 OK"));
        assert!(text.contains("Content-Type: audio/wav"));
        let body_start = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&buf[body_start..body_start + 4], b"RIFF");
        assert!(buf.len() > body_start + 44, "should carry audio");
        assert!(server.streamed_seconds() > 0.0);
        assert!(server.has_clients());
        server.stop();
    }

    #[test]
    fn server_refuses_unknown_client() {
        let mut server = PcmStreamServer::start("127.0.0.1", 0).unwrap();
        // Никому не разрешено → 403.
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "GET {} HTTP/1.1\r\n\r\n", server.path()).unwrap();
        let mut resp = [0u8; 256];
        let n = stream.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 403"));
        assert_eq!(server.refused_count(), 1);
        server.stop();
    }

    #[test]
    fn server_rejects_wrong_path() {
        let mut server = PcmStreamServer::start("127.0.0.1", 0).unwrap();
        server.allow("127.0.0.1");
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(stream, "GET /nope HTTP/1.1\r\n\r\n").unwrap();
        let mut resp = [0u8; 256];
        let n = stream.read(&mut resp).unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 404"));
        server.stop();
    }

    #[test]
    fn server_keeps_stream_alive_with_silence() {
        let mut server = PcmStreamServer::start("127.0.0.1", 0).unwrap();
        server.allow("127.0.0.1");
        // Звук не проигрывается вовсе: колонка должна получать непрерывную тишину.
        let mut stream = TcpStream::connect(("127.0.0.1", server.port())).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        write!(stream, "GET {} HTTP/1.1\r\nHost: x\r\n\r\n", server.path()).unwrap();
        let mut buf = Vec::new();
        let mut acc = [0u8; 65_536];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && buf.len() < 44 + 2000 {
            match stream.read(&mut acc) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&acc[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut => continue,
                Err(_) => break,
            }
        }
        assert!(String::from_utf8_lossy(&buf).starts_with("HTTP/1.1 200 OK"));
        let body_start = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        assert_eq!(&buf[body_start..body_start + 4], b"RIFF");
        assert!(buf.len() >= body_start + 44 + 1000, "тишина должна течь");
        assert!(server.streamed_seconds() > 0.0);
        server.stop();
    }

    #[test]
    fn disconnect_counters_start_at_zero() {
        let server = PcmStreamServer::start("127.0.0.1", 0).unwrap();
        assert_eq!(server.slow_disconnect_count(), 0);
        assert_eq!(server.net_disconnect_count(), 0);
        assert_eq!(server.header_timeout_count(), 0);
    }
}