//! Минимальный отправитель Google Cast v2: TLS на порту 8009, фреймы protobuf
//! `CastMessage` с JSON-нагрузками. Запускает Default Media Receiver и заставляет
//! его играть наш URL. Порт CastSession из Chromecast.swift.
//!
//! Отличия от оригинала: один блокирующий поток с очередью команд (SetVolume/Stop),
//! перебор IPv4-адресов вместо сетевых интерфейсов, автопереподключение после обрыва.

use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread;
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, Error as RustlsError, RootCertStore,
    SignatureScheme,
};
use serde_json::{json, Value};

use crate::mdns::CastDevice;
use crate::proto::{cast_message, frame, parse_message, CastFramer, MAX_FRAME_SIZE};

const DEFAULT_RECEIVER: &str = "CC1AD845";
const NS_CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
const NS_HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
const NS_RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
const NS_MEDIA: &str = "urn:x-cast:com.google.cast.media";

const CAST_PORT: u16 = 8009;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

/// Сколько раз переподключаться после обрыва, прежде чем честно сдаться.
/// Паузы 2, 4, 6, 8, 10, 10, ... секунд — всего около 80 с попыток.
pub const MAX_RECONNECT_ATTEMPTS: u32 = 10;
/// Сессия дольше этого считается удачной: после неё попытки считаются заново.
pub const STABLE_SESSION: Duration = Duration::from_secs(60);

/// Команды из других потоков в сессию (опрашивается раз в 100 мс).
pub enum Command {
    SetVolume(f64),
    Stop,
}

fn install_provider() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

/// Колонки используют самоподписанные сертификаты — проверка отключена (как в оригинале).
#[derive(Debug)]
struct NoCertVerifier;

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn tls_error(e: RustlsError) -> io::Error {
    io::Error::new(io::ErrorKind::Other, e.to_string())
}

/// TLS-рукопожатие с колонкой (самоподписанный сертификат, проверка выключена).
fn handshake(tcp: &mut TcpStream, server_ip: IpAddr) -> io::Result<ClientConnection> {
    install_provider();
    let mut config = ClientConfig::builder()
        .with_root_certificates(RootCertStore::empty())
        .with_no_client_auth();
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(NoCertVerifier));
    let mut conn = ClientConnection::new(Arc::new(config), ServerName::from(server_ip))
        .map_err(tls_error)?;
    // Молчащая колонка не должна вечно висеть в рукопожатии.
    tcp.set_read_timeout(Some(CONNECT_TIMEOUT)).ok();
    conn.complete_io(tcp)?;
    if conn.is_handshaking() {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "колонка закрыла соединение во время рукопожатия",
        ));
    }
    Ok(conn)
}

struct Session {
    tcp: TcpStream,
    conn: ClientConnection,
    framer: CastFramer,
    request_id: i64,
    transport_id: Option<String>,
    session_id: Option<String>,
    media_session_id: Option<i64>,
    last_player_state: Option<String>,
    local_ip: String,
    speaker_ip: String,
    /// Колонка хотя бы раз начала играть/буферизировать — IDLE после этого = обрыв.
    ever_played: bool,
    /// Причина обрыва, найденная в сообщениях колонки (проверяется в цикле сессии).
    drop_reason: Option<String>,
}

impl Session {
    fn send(&mut self, ns: &str, payload: Value, dest: &str) -> io::Result<()> {
        let body = cast_message("sender-0", dest, ns, &payload.to_string());
        {
            let mut w = self.conn.writer();
            w.write_all(&frame(&body))?;
        }
        self.conn.write_tls(&mut self.tcp)?;
        self.conn.process_new_packets().map_err(|e| tls_error(e))?;
        Ok(())
    }

    fn next_id(&mut self) -> i64 {
        self.request_id += 1;
        self.request_id
    }
}

/// Подключение к первой доступной IPv4-адресу колонки.
fn connect(device: &CastDevice, on_status: &mut dyn FnMut(&str)) -> io::Result<Session> {
    let mut last_err = io::Error::new(io::ErrorKind::Other, "у колонки нет IPv4-адресов");
    for addr in &device.addresses {
        let sock_addr = SocketAddr::from((*addr, CAST_PORT));
        let mut tcp = match TcpStream::connect_timeout(&sock_addr, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(e) => {
                on_status(&format!("через {}: {}, пробую следующий адрес", addr, e));
                last_err = e;
                continue;
            }
        };
        match handshake(&mut tcp, IpAddr::V4(*addr)) {
            Ok(conn) => {
                let local_ip = tcp
                    .local_addr()
                    .map(|a| a.ip().to_string())
                    .unwrap_or_default();
                on_status(&format!("подключено к {}", device.name));
                return Ok(Session {
                    tcp,
                    conn,
                    framer: CastFramer::new(),
                    request_id: 0,
                    transport_id: None,
                    session_id: None,
                    media_session_id: None,
                    last_player_state: None,
                    local_ip,
                    speaker_ip: addr.to_string(),
                    ever_played: false,
                    drop_reason: None,
                });
            }
            Err(e) => {
                on_status(&format!("через {}: TLS {}, пробую следующий адрес", addr, e));
                last_err = e;
            }
        }
    }
    Err(last_err)
}

/// Чем закончилась игровая сессия.
enum SessionEnd {
    /// Пришла команда Stop — остановлено намеренно.
    Stopped,
    /// Обрыв (соединение cast закрыто, плеер ушёл в IDLE, ошибка загрузки) —
    /// имеет смысл переподключаться.
    Dropped(String),
}

/// Пауза перед попыткой номер n: 2, 4, 6, 8, 10, 10, ... секунд.
fn reconnect_delay(attempt: u32) -> Duration {
    Duration::from_secs(2 * attempt.min(5) as u64)
}

/// Ждёт delay, но сразу выходит, если в очереди появилась команда Stop.
/// Команды из очереди не забирает — их обработает сессия.
fn wait_for_stop(control: &Mutex<Vec<Command>>, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    loop {
        if control.lock().unwrap().iter().any(|c| matches!(c, Command::Stop)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Игровая сессия: блокируется, пока колонка играет или пока не придёт Stop.
///
/// `url_fn` получает (наш LAN IP, IP колонки) и возвращает URL потока — так ссылка
/// достижима для колонки. `control` — очередь команд из других потоков.
/// `gen` — счётчик поколений сессии: растёт при каждом (пере)подключении, по нему
/// другие потоки понимают, что была переподключение.
///
/// После обрыва соединяемся заново (до MAX_RECONNECT_ATTEMPTS раз): Xiaomi после
/// обрыва HTTP-потока уходит в IDLE, и новый LOAD перезапускает поток.
pub fn play<F>(
    device: &CastDevice,
    url_fn: F,
    control: &Mutex<Vec<Command>>,
    gen: &AtomicU64,
    on_status: &mut dyn FnMut(&str),
    on_playback: &mut dyn FnMut(f64, &str),
    on_volume: &mut dyn FnMut(f64),
) -> io::Result<()>
where
    F: Fn(&str, &str) -> String,
{
    // Первая попытка: если колонка недоступна сразу — ошибка без переподключений.
    let mut sess = connect(device, on_status)?;
    sess.tcp
        .set_read_timeout(Some(Duration::from_millis(100)))
        .ok();
    let mut attempt = 0u32;
    loop {
        gen.fetch_add(1, Ordering::Relaxed);
        let session_started = Instant::now();
        let end = run_session(&mut sess, &url_fn, control, on_status, on_playback, on_volume);
        // Сессия, которая проработала долго, — не череда неудач: счёт попыток заново.
        if session_started.elapsed() >= STABLE_SESSION {
            attempt = 0;
        }
        match end {
            Ok(SessionEnd::Stopped) => return Ok(()),
            Ok(SessionEnd::Dropped(reason)) => {
                on_status(&format!("обрыв: {reason}"));
                if attempt >= MAX_RECONNECT_ATTEMPTS {
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        format!("колонка не переподключилась после {} попыток", attempt),
                    ));
                }
            }
            Err(e) => {
                on_status(&format!("сбой сессии: {e}"));
                if attempt >= MAX_RECONNECT_ATTEMPTS {
                    return Err(e);
                }
            }
        }
        attempt += 1;
        let delay = reconnect_delay(attempt);
        on_status(&format!(
            "переподключение через {} с (попытка {}/{})",
            delay.as_secs(),
            attempt,
            MAX_RECONNECT_ATTEMPTS
        ));
        if wait_for_stop(control, delay) {
            return Ok(());
        }
        sess = match connect(device, on_status) {
            Ok(s) => s,
            Err(e) => {
                on_status(&format!("подключение не удалось: {e}"));
                continue;
            }
        };
        sess.tcp
            .set_read_timeout(Some(Duration::from_millis(100)))
            .ok();
    }
}

/// Одна игровая сессия на уже открытом соединении: CONNECT, LAUNCH, затем цикл
/// чтения/команд/пульсов. Возвращает, чем закончилась.
fn run_session<F>(
    sess: &mut Session,
    url_fn: &F,
    control: &Mutex<Vec<Command>>,
    on_status: &mut dyn FnMut(&str),
    on_playback: &mut dyn FnMut(f64, &str),
    on_volume: &mut dyn FnMut(f64),
) -> io::Result<SessionEnd>
where
    F: Fn(&str, &str) -> String,
{
    sess.send(NS_CONNECTION, json!({"type": "CONNECT"}), "receiver-0")?;
    let rid = sess.next_id();
    sess.send(
        NS_RECEIVER,
        json!({"type": "LAUNCH", "appId": DEFAULT_RECEIVER, "requestId": rid}),
        "receiver-0",
    )?;

    let mut last_ping = Instant::now();
    let mut last_poll = Instant::now();
    let mut buf = [0u8; MAX_FRAME_SIZE];

    loop {
        // Команды из других потоков.
        let cmds: Vec<Command> = {
            let mut q = control.lock().unwrap();
            std::mem::take(&mut *q)
        };
        for cmd in cmds {
            match cmd {
                Command::SetVolume(level) => {
                    let rid = sess.next_id();
                    sess.send(
                        NS_RECEIVER,
                        json!({"type": "SET_VOLUME", "volume": {"level": level}, "requestId": rid}),
                        "receiver-0",
                    )?;
                }
                Command::Stop => {
                    if let Some(sid) = sess.session_id.clone() {
                        let rid = sess.next_id();
                        sess.send(
                            NS_RECEIVER,
                            json!({"type": "STOP", "sessionId": sid, "requestId": rid}),
                            "receiver-0",
                        )
                        .ok();
                    }
                    thread::sleep(Duration::from_millis(300));
                    return Ok(SessionEnd::Stopped);
                }
            }
        }

        // Чтение фреймов.
        let got_data = match sess.conn.read_tls(&mut sess.tcp) {
            Ok(0) => {
                on_status("соединение cast закрыто");
                return Ok(SessionEnd::Dropped("соединение cast закрыто".into()));
            }
            Ok(_) => true,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                false
            }
            Err(e) => return Err(e),
        };
        if got_data {
            sess.conn.process_new_packets().map_err(|e| tls_error(e))?;
            loop {
                let read = {
                    let mut reader = sess.conn.reader();
                    reader.read(&mut buf)
                };
                match read {
                    Ok(0) => {
                        on_status("соединение cast закрыто");
                        return Ok(SessionEnd::Dropped("соединение cast закрыто".into()));
                    }
                    Ok(n) => {
                        match sess.framer.feed(&buf[..n]) {
                            Ok(frames) => {
                                for body in frames {
                                    handle_frame(
                                        sess,
                                        &body,
                                        url_fn,
                                        on_status,
                                        on_playback,
                                        on_volume,
                                    );
                                }
                            }
                            Err(e) => {
                                return Ok(SessionEnd::Dropped(format!(
                                    "ошибка протокола cast: {e}"
                                )));
                            }
                        }
                    }
                    Err(_) => break, // расшифрованных данных пока нет — ждём в следующей итерации
                }
            }
            if let Some(reason) = sess.drop_reason.take() {
                return Ok(SessionEnd::Dropped(reason));
            }
        }

        // Пульс каждые 5 секунд.
        if last_ping.elapsed() >= Duration::from_secs(5) {
            sess.send(NS_HEARTBEAT, json!({"type": "PING"}), "receiver-0").ok();
            last_ping = Instant::now();
        }
        // Опрос состояния раз в секунду, пока есть медиасессия.
        if sess.media_session_id.is_some() && last_poll.elapsed() >= Duration::from_secs(1) {
            let mid = sess.media_session_id.unwrap();
            let rid = sess.next_id();
            let dest = sess.transport_id.clone().unwrap_or_else(|| "receiver-0".to_string());
            sess.send(
                NS_MEDIA,
                json!({"type": "GET_STATUS", "mediaSessionId": mid, "requestId": rid}),
                &dest,
            )
            .ok();
            last_poll = Instant::now();
        }
    }
}

/// Разбор одного фрейма: PING→PONG, поиск transportId и загрузка URL, состояние плеера.
fn handle_frame<F>(
    sess: &mut Session,
    body: &[u8],
    url_fn: &F,
    on_status: &mut dyn FnMut(&str),
    on_playback: &mut dyn FnMut(f64, &str),
    on_volume: &mut dyn FnMut(f64),
) where
    F: Fn(&str, &str) -> String,
{
    let Some(msg) = parse_message(body) else {
        on_status(&format!("пропущено повреждённое сообщение cast ({} байт)", body.len()));
        return;
    };
    let Ok(j) = serde_json::from_str::<Value>(&msg.payload_utf8) else {
        return;
    };
    let type_ = j.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let source = if msg.source_id.is_empty() { "receiver-0" } else { &msg.source_id };
    if std::env::var("AUDIOHUB_CAST_DEBUG").is_ok() {
        let payload: String = msg.payload_utf8.chars().take(400).collect();
        println!("[cast msg] {}/{}: {}", msg.namespace, type_, payload);
    }

    match (msg.namespace.as_str(), type_) {
        (NS_HEARTBEAT, "PING") => {
            sess.send(NS_HEARTBEAT, json!({"type": "PONG"}), source).ok();
        }
        (NS_RECEIVER, "RECEIVER_STATUS") => {
            if let Some(status) = j.get("status") {
                if let Some(vol) = status.get("volume") {
                    let level = vol.get("level").and_then(|v| v.as_f64());
                    let muted = vol.get("muted").and_then(|v| v.as_bool());
                    on_status(&format!(
                        "громкость колонки: {} muted: {}",
                        level.map(|l| l.to_string()).unwrap_or("?".into()),
                        muted.map(|m| m.to_string()).unwrap_or("?".into()),
                    ));
                    if let Some(l) = level {
                        on_volume(l);
                    }
                }
                let apps = status.get("applications").and_then(|a| a.as_array());
                if sess.transport_id.is_none() {
                    if let Some(app) = apps.and_then(|apps| {
                        apps.iter().find(|a| {
                            a.get("appId").and_then(|x| x.as_str()) == Some(DEFAULT_RECEIVER)
                        })
                    }) {
                        if let Some(tid) = app.get("transportId").and_then(|t| t.as_str()) {
                            sess.transport_id = Some(tid.to_string());
                            sess.session_id =
                                app.get("sessionId").and_then(|s| s.as_str()).map(String::from);
                            sess.send(NS_CONNECTION, json!({"type": "CONNECT"}), tid).ok();
                            let url = url_fn(&sess.local_ip, &sess.speaker_ip);
                            let artist = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "PC".into());
                            let rid = sess.next_id();
                            sess.send(
                                NS_MEDIA,
                                json!({
                                    "type": "LOAD", "requestId": rid, "autoplay": true, "currentTime": 0,
                                    "media": {
                                        "contentId": url, "contentType": "audio/wav", "streamType": "LIVE",
                                        "metadata": {"metadataType": 3, "title": "AudioHub", "artist": artist},
                                    },
                                }),
                                tid,
                            )
                            .ok();
                        }
                    }
                }
            }
        }
        (NS_MEDIA, "MEDIA_STATUS") => {
            if let Some(arr) = j.get("status").and_then(|s| s.as_array()) {
                if let Some(s) = arr.first() {
                    if sess.media_session_id.is_none() {
                        if let Some(id) = s.get("mediaSessionId").and_then(|v| v.as_i64()) {
                            sess.media_session_id = Some(id);
                        }
                    }
                    let state = s.get("playerState").and_then(|v| v.as_str()).map(String::from);
                    if let Some(state) = state.clone() {
                        if state == "PLAYING" || state == "BUFFERING" {
                            sess.ever_played = true;
                        }
                        if sess.last_player_state.as_deref() != Some(state.as_str()) {
                            sess.last_player_state = Some(state.clone());
                            let idle = s.get("idleReason").and_then(|v| v.as_str());
                            match idle {
                                Some(r) => on_status(&format!("плеер: {state} ({r})")),
                                None => on_status(&format!("плеер: {state}")),
                            }
                        }
                        // IDLE после начала игры = поток закончился (обрыв HTTP-потока):
                        // Xiaomi так уходит в IDLE и сама не возвращается.
                        if state == "IDLE" && sess.ever_played && sess.drop_reason.is_none() {
                            sess.drop_reason =
                                Some("плеер ушёл в IDLE — поток закончился".to_string());
                        }
                    }
                    if let Some(t) = s.get("currentTime").and_then(|v| v.as_f64()) {
                        let st = state.or(sess.last_player_state.clone()).unwrap_or_default();
                        on_playback(t, &st);
                    }
                }
            }
        }
        (NS_MEDIA, "LOAD_FAILED")
        | (NS_MEDIA, "LOAD_CANCELLED")
        | (NS_MEDIA, "INVALID_REQUEST")
        | (NS_RECEIVER, "LAUNCH_ERROR") => {
            on_status(&format!("ошибка: {j}"));
            if sess.drop_reason.is_none() {
                sess.drop_reason = Some(format!("загрузка не удалась: {type_}"));
            }
        }
        _ => {}
    }
}

/// Останавливает сессию из другого потока: ставит флаг; поток play() отправит STOP.
pub fn request_stop(control: &Mutex<Vec<Command>>) {
    control.lock().unwrap().push(Command::Stop);
}

/// Громкость 0…1 из другого потока.
pub fn request_volume(control: &Mutex<Vec<Command>>, level: f64) {
    control.lock().unwrap().push(Command::SetVolume(level));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// Колонка с адресом, на котором никто не отвечает (локальный отказ соединения).
    fn dead_device() -> CastDevice {
        CastDevice {
            name: "Тестовая колонка".into(),
            model: String::new(),
            addresses: vec![Ipv4Addr::new(127, 0, 0, 1)],
            port: 8009,
        }
    }

    #[test]
    fn play_reports_failure_when_speaker_unreachable() {
        let device = dead_device();
        let control = Mutex::new(Vec::new());
        let gen = AtomicU64::new(0);
        let mut seen: Vec<String> = Vec::new();
        let res = play(
            &device,
            |_local_ip, _speaker_ip| "http://127.0.0.1:9/no-such.wav".to_string(),
            &control,
            &gen,
            &mut |s: &str| seen.push(s.to_string()),
            &mut |_time, _state| {},
            &mut |_vol| {},
        );
        assert!(res.is_err(), "колонка не отвечает — должна быть ошибка");
        assert!(seen.iter().any(|s| s.contains("пробую следующий адрес")));
        assert_eq!(gen.load(Ordering::Relaxed), 0, "сессия не начиналась");
    }

    #[test]
    fn commands_from_other_threads_queue_up() {
        let control = Mutex::new(Vec::new());
        request_volume(&control, 0.5);
        request_stop(&control);
        let q = control.lock().unwrap();
        assert_eq!(q.len(), 2);
        assert!(matches!(q[0], Command::SetVolume(_)));
        assert!(matches!(q[1], Command::Stop));
    }

    #[test]
    fn dead_device_has_no_addresses_error() {
        let device = CastDevice {
            name: "Пустая".into(),
            model: String::new(),
            addresses: vec![],
            port: 8009,
        };
        let mut seen: Vec<String> = Vec::new();
        let control = Mutex::new(Vec::new());
        let gen = AtomicU64::new(0);
        let res = play(
            &device,
            |_l, _s| String::new(),
            &control,
            &gen,
            &mut |s: &str| seen.push(s.to_string()),
            &mut |_, _| {},
            &mut |_| {},
        );
        assert!(res.is_err());
    }

    #[test]
    fn reconnect_delay_grows_and_caps() {
        assert_eq!(reconnect_delay(1), Duration::from_secs(2));
        assert_eq!(reconnect_delay(3), Duration::from_secs(6));
        assert_eq!(reconnect_delay(5), Duration::from_secs(10));
        assert_eq!(reconnect_delay(9), Duration::from_secs(10));
    }

    #[test]
    fn wait_for_stop_interrupts_on_stop_command() {
        let control = Mutex::new(Vec::new());
        request_stop(&control);
        assert!(wait_for_stop(&control, Duration::from_secs(5)));
    }

    #[test]
    fn wait_for_stop_waits_full_delay_without_commands() {
        let control = Mutex::new(Vec::new());
        let t0 = Instant::now();
        assert!(!wait_for_stop(&control, Duration::from_millis(200)));
        assert!(t0.elapsed() >= Duration::from_millis(150));
    }

    #[test]
    fn wait_for_stop_leaves_other_commands_in_queue() {
        let control = Mutex::new(Vec::new());
        request_volume(&control, 0.5);
        request_stop(&control);
        assert!(wait_for_stop(&control, Duration::from_millis(100)));
        assert_eq!(control.lock().unwrap().len(), 2);
    }
}