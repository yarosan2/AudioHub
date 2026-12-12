//! Port of AudioHub's AirPlaySession (AirPlay.swift): legacy RAOP sender, unencrypted.
//! RTSP-контроль по TCP, аудио RTP/UDP (ALAC escape, 352 кадра @44.1 кГц), sync-пакеты
//! 0xD4 раз в секунду, ответы на timing-запросы 0xD2→0xD3, досылка потерянных пакетов
//! 0xD5→0xD6 с историей PacketHistory. auth-setup (0x01 + Curve25519-ключ) для колонок
//! с et=4; ответ колонки не нужен для нешифрованного стрима.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::alac::alac_uncompressed;
use crate::mdns::AirPlayDevice;
use crate::resample::StereoResampler;
use crate::rtsp::{Response, RtspClient, RtspError};
use crate::spsc::{AtomicF64, SpscRing};

pub const FRAMES_PER_PACKET: usize = 352;
pub const OUTPUT_RATE: f64 = 44_100.0;
/// Классическая RAOP-задержка: сколько кадров колонка играет «вглубь». ≈1.75 с.
pub const LATENCY_FRAMES: u32 = 77_175;

pub fn latency_seconds() -> f64 {
    LATENCY_FRAMES as f64 / OUTPUT_RATE
}

/// dB → уровень 0…1 (как AirPlaySession.level(fromDB:) в оригинале).
pub fn level_from_db(db: f64) -> f64 {
    if db <= -30.0 {
        0.0
    } else {
        (db + 30.0) / 30.0
    }
}

/// Уровень 0…1 → dB колонки (−30…0, −144 = mute).
pub fn db_from_level(level: f64) -> f64 {
    if level <= 0.001 {
        -144.0
    } else {
        -30.0 + 30.0 * level.min(1.0)
    }
}

const CHUNK_FRAMES: usize = 4096;
const HISTORY_SIZE: usize = 512; // ≈4 с при 125 пакетах/с

/// Последние N RTP-пакетов по номеру последовательности (для досылок 0xD5/0xD6).
pub struct PacketHistory {
    size: usize,
    seqs: Vec<u16>,
    packets: Vec<Option<Vec<u8>>>,
}

impl PacketHistory {
    fn new(size: usize) -> Self {
        Self { size, seqs: vec![0; size], packets: vec![None; size] }
    }

    fn store(&mut self, seq: u16, packet: &[u8]) {
        let i = seq as usize % self.size;
        self.seqs[i] = seq;
        self.packets[i] = Some(packet.to_vec());
    }

    /// Пакет с точно этим номером, если он ещё в истории.
    fn packet(&self, seq: u16) -> Option<&[u8]> {
        let i = seq as usize % self.size;
        if self.seqs[i] == seq {
            self.packets[i].as_deref()
        } else {
            None
        }
    }
}

/// Разбирает запрос досылки (0x80 0xD5: seq, первый пропущенный, количество) и строит
/// ответы: каждый — 0x80 0xD6 + 2 байта длины + исходный RTP-пакет. Пакеты, которых
/// уже нет в истории, считаются пропавшими. None, если это не запрос досылки.
pub fn retransmissions(request: &[u8], history: &PacketHistory) -> Option<(Vec<Vec<u8>>, usize)> {
    if request.len() < 8 || request[1] & 0x7F != 0x55 {
        return None;
    }
    let first = u16::from_be_bytes([request[4], request[5]]);
    let count = u16::from_be_bytes([request[6], request[7]]).min(HISTORY_SIZE as u16) as usize;
    let mut packets = Vec::new();
    let mut missing = 0;
    for i in 0..count {
        let seq = first.wrapping_add(i as u16);
        match history.packet(seq) {
            Some(p) => {
                let mut r = vec![0x80u8, 0xD6, 0x00, 0x01];
                r.extend_from_slice(p);
                packets.push(r);
            }
            None => missing += 1,
        }
    }
    Some((packets, missing))
}

/// NTP-время «сейчас» (секунды от 1900 + дробная часть), 8 байт big-endian.
fn ntp_now() -> [u8; 8] {
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
        + 2_208_988_800.0;
    let secs = (t as u64 & 0xFFFF_FFFF) as u32;
    let frac = ((t - t.floor()) * 4_294_967_296.0).clamp(0.0, 4_294_967_295.0) as u32;
    let mut b = [0u8; 8];
    b[0..4].copy_from_slice(&secs.to_be_bytes());
    b[4..8].copy_from_slice(&frac.to_be_bytes());
    b
}

/// SDP для ANNOUNCE (точно как в оригинале, включая финальный \r\n).
fn build_sdp(session_id: u32, local_ip: Ipv4Addr, remote_ip: Ipv4Addr) -> String {
    format!(
        "v=0\r\no=iTunes {} 0 IN IP4 {}\r\ns=iTunes\r\nc=IN IP4 {}\r\nt=0 0\r\nm=audio 0 RTP/AVP 96\r\na=rtpmap:96 AppleLossless\r\na=fmtp:96 {} 0 16 40 10 14 2 255 0 0 44100\r\n",
        session_id, local_ip, remote_ip, FRAMES_PER_PACKET
    )
}

/// Sync-пакет 0xD4: «играть RTP-время (now − latency) при NTP-времени now».
fn build_sync(rtp_time: u32, first: bool) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(20);
    pkt.push(if first { 0x90 } else { 0x80 });
    pkt.push(0xD4);
    pkt.extend_from_slice(&7u16.to_be_bytes());
    pkt.extend_from_slice(&rtp_time.wrapping_sub(LATENCY_FRAMES).to_be_bytes());
    pkt.extend_from_slice(&ntp_now());
    pkt.extend_from_slice(&rtp_time.to_be_bytes());
    pkt
}

/// Параметры из заголовка Transport ответа SETUP.
fn transport_param(transport: &str, key: &str) -> Option<u16> {
    transport.split(';').find_map(|p| {
        p.trim()
            .strip_prefix(key)?
            .strip_prefix('=')?
            .trim()
            .parse()
            .ok()
    })
}

/// Все заголовки, которые носят каждый RAOP-запрос (оригинал request()).
fn raop_request(
    rtsp: &mut RtspClient,
    client_instance: &str,
    session_id: u32,
    session_header: Option<&str>,
    method: &str,
    url: &str,
    extra: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<Response, RtspError> {
    let mut hdrs: Vec<(String, String)> = vec![
        ("User-Agent".to_string(), "iTunes/7.6.2 (Windows; N;)".to_string()),
        ("Client-Instance".to_string(), client_instance.to_string()),
        ("DACP-ID".to_string(), client_instance.to_string()),
        ("Active-Remote".to_string(), session_id.to_string()),
    ];
    if let Some(s) = session_header {
        hdrs.push(("Session".to_string(), s.to_string()));
    }
    for (k, v) in extra {
        hdrs.push((k.to_string(), v.to_string()));
    }
    let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    rtsp.request(method, url, &refs, body, timeout)
}

/// Curve25519-публичный ключ для auth-setup (секретный не нужен: стрим нешифрованный).
fn curve25519_public_key() -> Result<[u8; 32], String> {
    let mut secret = [0u8; 32];
    getrandom::getrandom(&mut secret).map_err(|e| format!("random bytes: {e}"))?;
    let sk = x25519_dalek::StaticSecret::from(secret);
    let pk = x25519_dalek::PublicKey::from(&sk);
    Ok(pk.to_bytes())
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    getrandom::getrandom(&mut b).ok();
    u32::from_be_bytes(b)
}

fn random_u16() -> u16 {
    let mut b = [0u8; 2];
    getrandom::getrandom(&mut b).ok();
    u16::from_be_bytes(b)
}

struct WorkerState {
    rtsp: RtspClient,
    control: UdpSocket,
    audio_addr: SocketAddr,
    control_addr: SocketAddr,
    announce_url: String,
    client_instance: String,
    session_id: u32,
    session_header: Option<String>,
    seq: u16,
    rtp_time: u32,
    ssrc: u32,
    first_packet: bool,
    first_sync: bool,
    history: PacketHistory,
    resampler: Option<StereoResampler>,
    pcm: Vec<i16>,
    pcm_start: usize,
    ring: Arc<SpscRing<f32>>,
    input_rate: Arc<AtomicF64>,
    streaming: Arc<AtomicBool>,
    volume_db: Arc<AtomicF64>,
    packets_sent: Arc<AtomicI64>,
    send_errors: Arc<AtomicI64>,
}

impl WorkerState {
    /// Переносит захваченный звук через реземплер и отправляет полные пакеты по 352 кадра.
    fn pump(&mut self) {
        let rate = self.input_rate.value();
        if rate <= 0.0 {
            return;
        }
        if self.resampler.is_none() {
            self.resampler = Some(StereoResampler::new(rate, OUTPUT_RATE));
        }
        let res = self.resampler.as_mut().unwrap();
        let mut in_buf = [0f32; CHUNK_FRAMES * 2];
        let mut out_f32: Vec<f32> = Vec::new();
        loop {
            let n = self.ring.read(&mut in_buf);
            if n < 2 {
                break;
            }
            res.push(&in_buf[..n]);
            out_f32.extend(res.pull());
            if n < CHUNK_FRAMES * 2 {
                break;
            }
        }
        for v in &out_f32 {
            let s = (v.clamp(-1.0, 1.0) * 32767.0).round();
            self.pcm.push(s.clamp(-32768.0, 32767.0) as i16);
        }
        let samples_per_packet = FRAMES_PER_PACKET * 2;
        while self.pcm.len() - self.pcm_start >= samples_per_packet {
            let chunk = self.pcm[self.pcm_start..self.pcm_start + samples_per_packet].to_vec();
            self.send_audio(&chunk);
            self.pcm_start += samples_per_packet;
        }
        if self.pcm_start > 32_768 {
            self.pcm.drain(0..self.pcm_start);
            self.pcm_start = 0;
        }
    }

    fn send_audio(&mut self, samples: &[i16]) {
        let mut pkt = Vec::with_capacity(12 + samples.len() * 2 + 16);
        pkt.push(0x80);
        pkt.push(if self.first_packet { 0xE0 } else { 0x60 });
        pkt.extend_from_slice(&self.seq.to_be_bytes());
        pkt.extend_from_slice(&self.rtp_time.to_be_bytes());
        pkt.extend_from_slice(&self.ssrc.to_be_bytes());
        pkt.extend_from_slice(&alac_uncompressed(samples));
        self.history.store(self.seq, &pkt);
        if self.control.send_to(&pkt, self.audio_addr).is_err() {
            self.send_errors.fetch_add(1, Ordering::Relaxed);
        }
        self.packets_sent.fetch_add(1, Ordering::Relaxed);
        self.first_packet = false;
        self.seq = self.seq.wrapping_add(1);
        self.rtp_time = self.rtp_time.wrapping_add(FRAMES_PER_PACKET as u32);
    }

    fn send_sync(&mut self) {
        if !self.streaming.load(Ordering::Relaxed) {
            return;
        }
        let pkt = build_sync(self.rtp_time, self.first_sync);
        let _ = self.control.send_to(&pkt, self.control_addr);
        self.first_sync = false;
    }

    /// Читает control-порт: колонка просит потерянные пакеты (payload 0x55).
    fn drain_control(&mut self) {
        let mut buf = [0u8; 2048];
        loop {
            match self.control.recv_from(&mut buf) {
                Ok((n, _peer)) => {
                    if let Some((packets, _missing)) = retransmissions(&buf[..n], &self.history) {
                        for p in &packets {
                            let _ = self.control.send_to(p, self.control_addr);
                        }
                    }
                }
                Err(_) => break,
            }
        }
    }
}

fn worker_loop(mut st: WorkerState, stop: Arc<AtomicBool>) {
    let mut next_sync = Instant::now() + Duration::from_secs(1);
    let mut next_ka = Instant::now() + Duration::from_secs(15);
    let mut next_vol = Instant::now();
    let mut last_vol = st.volume_db.value();
    while !stop.load(Ordering::Relaxed) {
        st.pump();
        st.drain_control();
        let now = Instant::now();
        if now >= next_sync {
            st.send_sync();
            next_sync += Duration::from_secs(1);
        }
        if now >= next_ka {
            let _ = raop_request(
                &mut st.rtsp, &st.client_instance, st.session_id, st.session_header.as_deref(),
                "OPTIONS", "*", &[], &[], Duration::from_secs(2),
            );
            next_ka += Duration::from_secs(15);
        }
        if now >= next_vol {
            let want = st.volume_db.value();
            if !want.is_nan() && want.to_bits() != last_vol.to_bits() {
                let body = format!("volume: {:.6}\r\n", want);
                let _ = raop_request(
                    &mut st.rtsp, &st.client_instance, st.session_id, st.session_header.as_deref(),
                    "SET_PARAMETER", &st.announce_url,
                    &[("Content-Type", "text/parameters")], body.as_bytes(), Duration::from_secs(2),
                );
                last_vol = want;
            }
            next_vol += Duration::from_millis(100);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if st.streaming.load(Ordering::Relaxed) {
        let _ = raop_request(
            &mut st.rtsp, &st.client_instance, st.session_id, st.session_header.as_deref(),
            "TEARDOWN", &st.announce_url, &[], &[], Duration::from_secs(1),
        );
    }
}

/// Отвечает на timing-запросы колонки (0xD2) нашим часам (0xD3).
fn timing_loop(sock: UdpSocket, stop: Arc<AtomicBool>) {
    sock.set_read_timeout(Some(Duration::from_millis(200))).ok();
    let mut buf = [0u8; 128];
    while !stop.load(Ordering::Relaxed) {
        match sock.recv_from(&mut buf) {
            Ok((n, peer)) => {
                if n >= 32 && buf[1] & 0x7F == 0x52 {
                    let mut resp = vec![0x80u8, 0xD3, 0x00, 0x07, 0, 0, 0, 0];
                    resp.extend_from_slice(&buf[24..32]); // их время отправки → наш "origin"
                    resp.extend_from_slice(&ntp_now());   // время приёма
                    resp.extend_from_slice(&ntp_now());   // время отправки
                    let _ = sock.send_to(&resp, peer);
                }
            }
            Err(_) => continue,
        }
    }
}

/// Legacy AirPlay (RAOP) приёмник. Аудио подаётся снаружи через consume() (поток захвата),
/// всё остальное внутри: поток воркера (RTSP keepalive, sync, volume, досылки) и поток timing.
pub struct AirPlaySession {
    name: String,
    addresses: Vec<Ipv4Addr>,
    port: u16,
    et: String,
    status: Option<Arc<dyn Fn(String) + Send + Sync>>,
    ring: Arc<SpscRing<f32>>,
    input_rate: Arc<AtomicF64>,
    stop: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    packets_sent: Arc<AtomicI64>,
    send_errors: Arc<AtomicI64>,
    volume_db: Arc<AtomicF64>,
    session_id: u32,
    client_instance: String,
    seq: u16,
    rtp_time: u32,
    ssrc: u32,
    first_packet: bool,
    threads: Vec<JoinHandle<()>>,
}

impl AirPlaySession {
    pub fn new(device: &AirPlayDevice) -> Self {
        let session_id = random_u32().max(1);
        let mut inst = [0u8; 8];
        getrandom::getrandom(&mut inst).ok();
        Self {
            name: device.name.clone(),
            addresses: device.addresses.clone(),
            port: device.port,
            et: device.et.clone(),
            status: None,
            ring: Arc::new(SpscRing::new(48_000 * 2 * 2, 0.0)),
            input_rate: Arc::new(AtomicF64::new(0.0)),
            stop: Arc::new(AtomicBool::new(false)),
            streaming: Arc::new(AtomicBool::new(false)),
            packets_sent: Arc::new(AtomicI64::new(0)),
            send_errors: Arc::new(AtomicI64::new(0)),
            volume_db: Arc::new(AtomicF64::new(f64::NAN)),
            session_id,
            client_instance: format!("{:016X}", u64::from_be_bytes(inst)),
            seq: random_u16(),
            rtp_time: random_u32(),
            ssrc: random_u32(),
            first_packet: true,
            threads: Vec::new(),
        }
    }

    /// Поток захвата (real-time): чередующиеся стерео f32. Без блокировок и аллокаций.
    pub fn consume(&self, stereo: &[f32], sample_rate: f64) {
        if self.input_rate.value() == 0.0 {
            self.input_rate.set(sample_rate);
        }
        self.ring.write(stereo);
    }

    /// Громкость 0…1. Пиковые значения сглажаются воркером (не чаще раза в 100 мс).
    pub fn set_volume(&self, level: f64) {
        self.volume_db.set(db_from_level(level));
    }

    /// Подключение + RTSP-рукопожатие. Блокирует до ~4 с на адрес; пробует все адреса.
    pub fn start(&mut self) -> Result<(), String> {
        let mut stream = None;
        let mut connected_ip = Ipv4Addr::UNSPECIFIED;
        for addr in &self.addresses {
            let sa = SocketAddr::new(IpAddr::V4(*addr), self.port);
            match TcpStream::connect_timeout(&sa, Duration::from_secs(4)) {
                Ok(s) => {
                    stream = Some(s);
                    connected_ip = *addr;
                    break;
                }
                Err(_) => continue,
            }
        }
        let stream = stream.ok_or_else(|| format!("could not reach {}", self.name))?;
        let local_ip = match stream.local_addr().ok().map(|a| a.ip()) {
            Some(IpAddr::V4(v)) => v,
            _ => Ipv4Addr::UNSPECIFIED,
        };
        let mut rtsp = RtspClient::connect(stream);

        let control = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("control socket: {e}"))?;
        control.set_nonblocking(true).ok();
        let timing = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("timing socket: {e}"))?;
        let control_port = control.local_addr().map(|a| a.port()).unwrap_or(0);
        let timing_port = timing.local_addr().map(|a| a.port()).unwrap_or(0);

        // Timing-поток нужен уже во время рукопожатия: колонка может спросить время в SETUP.
        let stop = Arc::clone(&self.stop);
        let timing_thread = {
            let sock = timing;
            let stop2 = Arc::clone(&stop);
            std::thread::spawn(move || timing_loop(sock, stop2))
        };

        let announce_url = format!("rtsp://{}/{}", local_ip, self.session_id);
        let req = |rtsp: &mut RtspClient,
                  method: &str,
                  url: &str,
                  extra: &[(&str, &str)],
                  body: &[u8],
                  timeout: Duration| {
            raop_request(
                rtsp, &self.client_instance, self.session_id, None,
                method, url, extra, body, timeout,
            )
        };

        // OPTIONS — не фатален (оригинал игнорирует ошибку).
        let _ = req(&mut rtsp, "OPTIONS", "*", &[], &[], Duration::from_secs(5));

        // AirPlay 2 с MFi-SAP (et содержит 4) требует auth-setup до ANNOUNCE.
        if self.et.split(',').any(|v| v.trim() == "4") {
            match curve25519_public_key() {
                Ok(pk) => {
                    let mut body = vec![0x01u8];
                    body.extend_from_slice(&pk);
                    let _ = req(
                        &mut rtsp, "POST", "/auth-setup",
                        &[("Content-Type", "application/octet-stream")], &body, Duration::from_secs(5),
                    );
                }
                Err(e) => return Err(format!("auth-setup key: {e}")),
            }
        }

        let sdp = build_sdp(self.session_id, local_ip, connected_ip);
        req(&mut rtsp, "ANNOUNCE", &announce_url,
            &[("Content-Type", "application/sdp")], sdp.as_bytes(), Duration::from_secs(5))
            .map_err(|e| format!("ANNOUNCE: {e}"))?;

        let transport_hdr = format!(
            "RTP/AVP/UDP;unicast;interleaved=0-1;mode=record;control_port={};timing_port={}",
            control_port, timing_port
        );
        let setup = req(&mut rtsp, "SETUP", &announce_url,
            &[("Transport", &transport_hdr)], &[], Duration::from_secs(5))
            .map_err(|e| format!("SETUP: {e}"))?;
        let session_header = setup.headers.get("session")
            .and_then(|v| v.split(';').next())
            .map(|s| s.trim().to_string());
        let transport = setup.headers.get("transport").cloned().unwrap_or_default();
        let server_audio_port = transport_param(&transport, "server_port")
            .ok_or_else(|| format!("no server_port in SETUP transport: {transport}"))?;
        let server_control_port = transport_param(&transport, "control_port")
            .unwrap_or(server_audio_port + 1);

        let rtp_info = format!("seq={};rtptime={}", self.seq, self.rtp_time);
        req(&mut rtsp, "RECORD", &announce_url,
            &[("Range", "npt=0-"), ("RTP-Info", &rtp_info)], &[], Duration::from_secs(5))
            .map_err(|e| format!("RECORD: {e}"))?;

        // Начальная громкость, если задана.
        let want_vol = self.volume_db.value();
        if !want_vol.is_nan() {
            let body = format!("volume: {:.6}\r\n", want_vol);
            let _ = raop_request(
                &mut rtsp, &self.client_instance, self.session_id, None,
                "SET_PARAMETER", &announce_url,
                &[("Content-Type", "text/parameters")], body.as_bytes(), Duration::from_secs(2),
            );
        }

        // Первый sync сразу после RECORD.
        let audio_addr = SocketAddr::new(IpAddr::V4(connected_ip), server_audio_port);
        let control_addr = SocketAddr::new(IpAddr::V4(connected_ip), server_control_port);
        let first_sync_pkt = build_sync(self.rtp_time, true);
        let _ = control.send_to(&first_sync_pkt, control_addr);

        self.streaming.store(true, Ordering::Relaxed);
        if let Some(f) = &self.status {
            f(format!(
                "streaming (audio→{}:{}, latency ≈{:.2} s)",
                connected_ip, server_audio_port, latency_seconds()
            ));
        }

        let stop_w = Arc::clone(&self.stop);
        let state = WorkerState {
            rtsp,
            control,
            audio_addr,
            control_addr,
            announce_url,
            client_instance: self.client_instance.clone(),
            session_id: self.session_id,
            session_header,
            seq: self.seq,
            rtp_time: self.rtp_time,
            ssrc: self.ssrc,
            first_packet: self.first_packet,
            first_sync: false,
            history: PacketHistory::new(HISTORY_SIZE),
            resampler: None,
            pcm: Vec::with_capacity(65_536),
            pcm_start: 0,
            ring: Arc::clone(&self.ring),
            input_rate: Arc::clone(&self.input_rate),
            streaming: Arc::clone(&self.streaming),
            volume_db: Arc::clone(&self.volume_db),
            packets_sent: Arc::clone(&self.packets_sent),
            send_errors: Arc::clone(&self.send_errors),
        };
        let worker = std::thread::spawn(move || worker_loop(state, stop_w));
        self.threads.push(timing_thread);
        self.threads.push(worker);
        Ok(())
    }

    /// Колбэк состояния (логи CLI). Вызывается из start() в главном потоке.
    pub fn set_status(&mut self, f: impl Fn(String) + Send + Sync + 'static) {
        self.status = Some(Arc::new(f));
    }

    pub fn packets_sent(&self) -> i64 {
        self.packets_sent.load(Ordering::Relaxed)
    }

    pub fn send_errors(&self) -> i64 {
        self.send_errors.load(Ordering::Relaxed)
    }

    pub fn streaming(&self) -> bool {
        self.streaming.load(Ordering::Relaxed)
    }

    /// Останавливает: TEARDOWN шлёт воркер, потом потоки join'ятся, сокеты закрываются.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.streaming.store(false, Ordering::Relaxed);
    }
}

impl Drop for AirPlaySession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_store_and_lookup() {
        let mut h = PacketHistory::new(4);
        h.store(5, &[1, 2, 3]);
        assert_eq!(h.packet(5), Some(&[1u8, 2, 3][..]));
        assert_eq!(h.packet(6), None);
        // Слот 5 и 1 совпадают (5 % 4 == 1): перезапись zатирает старый пакет.
        h.store(1, &[9]);
        assert_eq!(h.packet(5), None);
        assert_eq!(h.packet(1), Some(&[9u8][..]));
    }

    #[test]
    fn retransmission_requests_are_answered() {
        let mut h = PacketHistory::new(512);
        h.store(10, &[0xA0, 0x01]);
        h.store(11, &[0xB0, 0x02]);
        // 0x80 0xD5, first=10, count=2
        let req = vec![0x80, 0xD5, 0, 0, 0, 10, 0, 2];
        let (packets, missing) = retransmissions(&req, &h).unwrap();
        assert_eq!(missing, 0);
        assert_eq!(packets.len(), 2);
        assert_eq!(&packets[0][..4], &[0x80, 0xD6, 0x00, 0x01]);
        assert_eq!(&packets[0][4..], &[0xA0, 0x01]);
    }

    #[test]
    fn missing_packets_are_counted() {
        let h = PacketHistory::new(512);
        let req = vec![0x80, 0xD5, 0, 0, 0, 100, 0, 3];
        let (packets, missing) = retransmissions(&req, &h).unwrap();
        assert!(packets.is_empty());
        assert_eq!(missing, 3);
    }

    #[test]
    fn non_resend_requests_are_ignored() {
        let h = PacketHistory::new(512);
        assert!(retransmissions(&[0x80, 0xD4, 0, 0, 0, 0, 0, 0], &h).is_none());
        assert!(retransmissions(&[0x80], &h).is_none());
    }

    #[test]
    fn sync_packet_layout() {
        let pkt = build_sync(1000, true);
        assert_eq!(pkt.len(), 20);
        assert_eq!(pkt[0], 0x90); // первый sync с маркером
        assert_eq!(pkt[1], 0xD4);
        assert_eq!(&pkt[2..4], &[0x00, 0x07]);
        let play_time = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        assert_eq!(play_time, 1000u32.wrapping_sub(LATENCY_FRAMES));
        assert_eq!(u32::from_be_bytes([pkt[16], pkt[17], pkt[18], pkt[19]]), 1000);
        // Обычный sync без маркера.
        assert_eq!(build_sync(1000, false)[0], 0x80);
    }

    #[test]
    fn ntp_now_is_plausible() {
        let b = ntp_now();
        let secs = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        // 2020-е годы в NTP-эпохе: больше 3.8 млрд секунд.
        assert!(secs > 3_800_000_000);
    }

    #[test]
    fn volume_mapping() {
        assert_eq!(db_from_level(1.0), 0.0);
        assert_eq!(db_from_level(0.5), -15.0);
        assert_eq!(db_from_level(0.0), -144.0);
        assert_eq!(db_from_level(0.001), -144.0);
        assert_eq!(level_from_db(0.0), 1.0);
        assert_eq!(level_from_db(-15.0), 0.5);
        assert_eq!(level_from_db(-30.0), 0.0);
        assert_eq!(level_from_db(-60.0), 0.0);
    }

    #[test]
    fn transport_params_parse() {
        let t = "interleaved=0-1;server_port=1234;control_port=5678";
        assert_eq!(transport_param(t, "server_port"), Some(1234));
        assert_eq!(transport_param(t, "control_port"), Some(5678));
        assert_eq!(transport_param(t, "timing_port"), None);
    }

    #[test]
    fn sdp_has_required_fields() {
        let sdp = build_sdp(42, Ipv4Addr::new(192, 168, 1, 10), Ipv4Addr::new(192, 168, 1, 20));
        assert!(sdp.contains("o=iTunes 42 0 IN IP4 192.168.1.10"));
        assert!(sdp.contains("c=IN IP4 192.168.1.20"));
        assert!(sdp.contains("a=rtpmap:96 AppleLossless"));
        assert!(sdp.contains("a=fmtp:96 352 0 16 40 10 14 2 255 0 0 44100"));
        assert!(sdp.ends_with("\r\n"));
    }
}