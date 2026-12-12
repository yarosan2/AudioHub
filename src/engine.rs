//! Маршрут звука: источник (весь компьютер или одно приложение) → одна или две колонки.
//! Порт Engine.swift: всё, что делает маршрут, живёт здесь; командная строка и
//! значок в трее — только оболочки над `Route`.
//!
//! - Источник: SystemCapture или ProcessCapture, паузы заполняются тишиной (source.rs).
//! - AirPlay: AirPlaySession (RAOP), задержка фиксирована (≈1.75 с).
//! - Chromecast: HTTP-сервер бесконечного WAV + cast-сессия с переподключением.
//! - Пара (AirPlay + Chromecast): StereoSplit делит на L/R с линией задержки,
//!   PairAligner выравнивает по отчётам Chromecast и компенсирует дрейф.
//! - Приложение глушится на этом компьютере, пока его звук идёт в колонки; в режиме
//!   «весь звук» глушатся динамики компьютера (иначе эхо). При остановке — как было.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::airplay::{latency_seconds, level_from_db, AirPlaySession};
use crate::apps::{App, SpeakerMute};
use crate::devices::AppRedirect;
use crate::capture::SystemCapture;
use crate::cast::{self, Command};
use crate::drift::PairAligner;
use crate::mdns::{AirPlayDevice, CastDevice};
use crate::proc_capture::ProcessCapture;
use crate::source::{GapFiller, Source};
use crate::spsc::AtomicF64;
use crate::stereo_pair::StereoSplit;
use crate::stream_server::PcmStreamServer;

/// AirPlay может заводить соединение не сразу — раньше этого не считаем обрывом.
const AIRPLAY_GRACE: Duration = Duration::from_secs(6);
/// Блок, которым звук раздаётся колонкам (меньше лимита StereoSplit).
const FEED_FRAMES: usize = 4_096;
/// Как часто подхватывать новые процессы приложения (вкладки браузера).
const REDIRECT_REFRESH: Duration = Duration::from_secs(2);
/// Порог «звук есть» (около −60 дБ).
const SOUND_THRESHOLD: f32 = 0.001;
/// Через сколько секунд тишины сказать «источник молчит».
pub const SILENCE_REPORT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub enum Speaker {
    AirPlay(AirPlayDevice),
    Cast(CastDevice),
}

impl Speaker {
    pub fn name(&self) -> &str {
        match self {
            Speaker::AirPlay(d) => &d.name,
            Speaker::Cast(d) => &d.name,
        }
    }

    pub fn is_cast(&self) -> bool {
        matches!(self, Speaker::Cast(_))
    }

    /// «airplay:Имя» / «cast:Имя» — так колонка пишется в командной строке и настройках.
    pub fn id(&self) -> String {
        match self {
            Speaker::AirPlay(d) => format!("airplay:{}", d.name),
            Speaker::Cast(d) => format!("cast:{}", d.name),
        }
    }
}

#[derive(Clone, Debug)]
pub enum SourceChoice {
    /// Весь звук компьютера.
    System,
    /// Одно приложение (дерево процессов).
    App(App),
}

#[derive(Clone, Debug)]
pub struct Options {
    /// Громкость AirPlay-колонки в dB (−30…0), None — не трогать.
    pub airplay_volume_db: Option<f64>,
    /// Задержка пары вручную, мс (+ = правая позже): автовыравнивания не будет.
    /// None — автовыравнивание по замерам.
    pub offset_ms: Option<f64>,
    /// Подстройка на слух, мс: прибавляется к автовыравниванию (её и запоминают).
    pub trim_ms: f64,
    /// Калибровочные щелчки вместо звука.
    pub clicks: bool,
    /// Глушить источник на этом компьютере (приложение или динамики).
    pub mute_local: bool,
    /// Для приложения: увести его звук на это устройство (короткий id MMDevice) вместо
    /// глушения динамиков. None или ошибка — глушить динамики.
    pub app_sink: Option<String>,
}

impl Default for Options {
    fn default() -> Self {
        Self { airplay_volume_db: None, offset_ms: None, trim_ms: 0.0, clicks: false, mute_local: true, app_sink: None }
    }
}

pub type Log = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct AirPlayStatus {
    pub name: String,
    pub packets: i64,
    pub errors: i64,
    pub streaming: bool,
}

#[derive(Clone, Debug, Default)]
pub struct CastStatus {
    pub name: String,
    pub seconds: f64,
    pub clients: bool,
    pub state: String,
    pub volume: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct PairStatus {
    pub left: String,
    pub right: String,
    pub applied_ms: f64,
    pub drift_ms: f64,
    pub latency_l: Option<f64>,
    pub latency_r: Option<f64>,
    pub aligned: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub source: String,
    pub airplay: Option<AirPlayStatus>,
    pub cast: Option<CastStatus>,
    pub pair: Option<PairStatus>,
    /// Маршрут закончился сам (колонка пропала и т. п.) — причина.
    pub ended: Option<String>,
    /// Пик звука источника за последние полсекунды (до общей громкости), 0…1.
    pub source_peak: f32,
    /// Сколько секунд источник молчит (0 — звук есть).
    pub silent_seconds: f64,
}

impl Status {
    /// Одна строка для консоли и подсказки значка.
    pub fn line(&self) -> String {
        let mut parts = Vec::new();
        if let Some(a) = &self.airplay {
            parts.push(format!("airplay: {} пакетов, {} ошибок", a.packets, a.errors));
        }
        if let Some(c) = &self.cast {
            let state = if c.state.is_empty() { "…" } else { c.state.as_str() };
            parts.push(format!("cast: {state}, {:.0} с звука", c.seconds));
        }
        if let Some(p) = &self.pair {
            let fmt = |o: Option<f64>| o.map(|v| format!("{v:.2} с")).unwrap_or_else(|| "…".into());
            parts.push(format!(
                "пара: задержка {:.0} мс (дрейф {:+.1}), L {}, R {}",
                p.applied_ms, p.drift_ms, fmt(p.latency_l), fmt(p.latency_r)
            ));
        }
        if self.silent_seconds >= SILENCE_REPORT.as_secs_f64() {
            parts.push(format!("источник молчит {:.0} с", self.silent_seconds));
        } else {
            parts.push(format!("уровень {:.2}", self.source_peak));
        }
        if let Some(e) = &self.ended {
            parts.push(format!("остановлен: {e}"));
        }
        parts.join(" | ")
    }
}

/// Всё, что нужно потоку cast и раздаче для стереопары.
#[derive(Clone)]
struct PairCtx {
    aligner: Arc<Mutex<PairAligner>>,
    splitter: Arc<Mutex<StereoSplit>>,
    /// true — левый канал в AirPlay, правый в Chromecast.
    left_is_airplay: bool,
    auto_aligned: Arc<AtomicBool>,
    /// Подстройка на слух поверх автовыравнивания, мс.
    trim: Arc<AtomicF64>,
}

impl PairCtx {
    fn cast_on_right(&self) -> bool {
        self.left_is_airplay
    }

    /// Автовыравнивание по замерам плюс подстройка на слух. Зовётся с захваченным aligner.
    fn align(&self, a: &mut PairAligner) {
        a.auto_align();
        let trim = self.trim.value();
        if trim != 0.0 {
            let base = a.base_ms;
            a.set_offset(base + trim);
        }
        self.auto_aligned.store(true, Ordering::Relaxed);
        self.splitter.lock().unwrap().delay_ms = a.applied_ms() as f32;
    }
}

pub struct Route {
    stop: Arc<AtomicBool>,
    supervisor: Option<JoinHandle<()>>,
    cast_thread: Option<JoinHandle<()>>,
    control: Arc<Mutex<Vec<Command>>>,
    status: Arc<Mutex<Status>>,
    gain: Arc<AtomicF64>,
    pair: Option<PairCtx>,
    airplay: Option<Arc<AirPlaySession>>,
    server: Option<Arc<PcmStreamServer>>,
    speakers: Vec<Speaker>,
}

impl Route {
    /// Запускает маршрут. Блокирует на время подключения AirPlay (до нескольких секунд).
    pub fn start(source: SourceChoice, speakers: Vec<Speaker>, opts: Options, log: Log) -> Result<Route, String> {
        if speakers.is_empty() || speakers.len() > 2 {
            return Err("нужна одна колонка или пара из двух".into());
        }
        let airplay_dev = speakers.iter().find_map(|s| match s {
            Speaker::AirPlay(d) => Some(d.clone()),
            _ => None,
        });
        let cast_dev = speakers.iter().find_map(|s| match s {
            Speaker::Cast(d) => Some(d.clone()),
            _ => None,
        });
        if speakers.len() == 2 && (airplay_dev.is_none() || cast_dev.is_none()) {
            return Err("пара — это одна AirPlay-колонка и одна Chromecast".into());
        }
        let left_is_airplay = (speakers.len() == 2).then(|| !speakers[0].is_cast());

        // 1. Источник — первым: дешевле всего упасть до подключения колонок.
        let (src, source_name) = match &source {
            SourceChoice::System => (Source::System(SystemCapture::start()?), "весь звук компьютера".to_string()),
            SourceChoice::App(app) => (
                Source::App(ProcessCapture::start(app.pid).map_err(|e| format!("захват {}: {e}", app.name))?),
                app.name.clone(),
            ),
        };
        let rate = src.sample_rate();

        // 2. AirPlay: соединение до раздачи, иначе не узнаем, что колонка не отвечает.
        let airplay = match &airplay_dev {
            Some(dev) => {
                let mut s = AirPlaySession::new(dev);
                let l = Arc::clone(&log);
                let name = dev.name.clone();
                s.set_status(move |msg| l(format!("[airplay {name}] {msg}")));
                if let Some(db) = opts.airplay_volume_db {
                    s.set_volume(level_from_db(db));
                }
                s.start().map_err(|e| format!("AirPlay {}: {e}", dev.name))?;
                Some(Arc::new(s))
            }
            None => None,
        };

        // 3. Chromecast: сервер со звуком.
        let server = match &cast_dev {
            Some(_) => Some(Arc::new(
                PcmStreamServer::start("0.0.0.0", 0).map_err(|e| format!("сервер звука: {e}"))?,
            )),
            None => None,
        };

        // 4. Пара.
        let pair = left_is_airplay.map(|left_is_airplay| {
            let mut a = PairAligner::new(opts.offset_ms.unwrap_or(0.0).clamp(-20_000.0, 20_000.0));
            if left_is_airplay {
                a.fixed_latency_l = Some(latency_seconds());
            } else {
                a.fixed_latency_r = Some(latency_seconds());
            }
            let mut sp = StereoSplit::new();
            sp.clicks = opts.clicks;
            sp.delay_ms = a.applied_ms() as f32;
            PairCtx {
                aligner: Arc::new(Mutex::new(a)),
                splitter: Arc::new(Mutex::new(sp)),
                left_is_airplay,
                auto_aligned: Arc::new(AtomicBool::new(opts.offset_ms.is_some())),
                trim: Arc::new(AtomicF64::new(opts.trim_ms)),
            }
        });

        let status = Arc::new(Mutex::new(Status {
            source: source_name,
            airplay: airplay_dev.as_ref().map(|d| AirPlayStatus { name: d.name.clone(), streaming: true, ..Default::default() }),
            cast: cast_dev.as_ref().map(|d| CastStatus { name: d.name.clone(), ..Default::default() }),
            pair: pair.as_ref().map(|p| PairStatus {
                left: speakers[0].name().to_string(),
                right: speakers[1].name().to_string(),
                aligned: p.auto_aligned.load(Ordering::Relaxed),
                ..Default::default()
            }),
            ended: None,
            source_peak: 0.0,
            silent_seconds: 0.0,
        }));

        // 5. Cast-сессия (свой поток, с переподключением).
        let control: Arc<Mutex<Vec<Command>>> = Arc::new(Mutex::new(Vec::new()));
        let cast_thread = match (cast_dev, &server) {
            (Some(dev), Some(sv)) => Some(spawn_cast(dev, Arc::clone(sv), pair.clone(), Arc::clone(&control), Arc::clone(&status), Arc::clone(&log))),
            _ => None,
        };

        // 6. Раздача: источник → колонки; глушение; статус.
        let stop = Arc::new(AtomicBool::new(false));
        let gain = Arc::new(AtomicF64::new(1.0));
        let sup = Supervisor {
            source: src,
            choice: source,
            rate,
            mute_local: opts.mute_local,
            app_sink: opts.app_sink.clone(),
            airplay: airplay.clone(),
            server: server.clone(),
            pair: pair.clone(),
            status: Arc::clone(&status),
            stop: Arc::clone(&stop),
            gain: Arc::clone(&gain),
            log: Arc::clone(&log),
        };
        let supervisor = Some(thread::spawn(move || sup.run()));

        Ok(Route {
            stop,
            supervisor,
            cast_thread,
            control,
            status,
            gain,
            pair,
            airplay,
            server,
            speakers,
        })
    }

    pub fn status(&self) -> Status {
        let mut s = self.status.lock().unwrap().clone();
        if let Some(t) = &self.cast_thread {
            if t.is_finished() && s.ended.is_none() {
                s.ended = Some("Chromecast-сессия закончилась".into());
            }
        }
        s
    }

    pub fn speakers(&self) -> &[Speaker] {
        &self.speakers
    }

    /// Общая громкость всего, что играет маршрут (0…1).
    pub fn set_gain(&self, level: f64) {
        self.gain.set(level.clamp(0.0, 1.0));
    }

    pub fn gain(&self) -> f64 {
        self.gain.value()
    }

    /// Собственная громкость колонки (0…1).
    pub fn set_speaker_volume(&self, cast: bool, level: f64) {
        let level = level.clamp(0.0, 1.0);
        if cast {
            cast::request_volume(&self.control, level);
        } else if let Some(a) = &self.airplay {
            a.set_volume(level);
        }
    }

    pub fn is_pair(&self) -> bool {
        self.pair.is_some()
    }

    /// Задержка пары вручную, мс (+ = правая позже). Автоподстройка дрейфа считает от неё.
    pub fn set_offset(&self, ms: f64) {
        if let Some(p) = &self.pair {
            let mut a = p.aligner.lock().unwrap();
            a.set_offset(ms);
            p.auto_aligned.store(true, Ordering::Relaxed);
            p.splitter.lock().unwrap().delay_ms = a.applied_ms() as f32;
        }
    }

    pub fn offset_ms(&self) -> Option<f64> {
        self.pair.as_ref().map(|p| p.aligner.lock().unwrap().base_ms)
    }

    /// Выровнять пару по текущим замерам (плюс подстройка на слух). false — замеров ещё нет.
    pub fn auto_align(&self) -> bool {
        let Some(p) = &self.pair else { return false };
        let mut a = p.aligner.lock().unwrap();
        if !a.can_auto_align() {
            return false;
        }
        p.align(&mut a);
        true
    }

    /// Подстройка на слух: сдвинуть пару на `delta` мс (+ = правая позже). Возвращает
    /// новую подстройку — её и стоит запомнить (автовыравнивание прибавит её снова).
    pub fn nudge(&self, delta: f64) -> Option<f64> {
        let p = self.pair.as_ref()?;
        let trim = p.trim.value() + delta;
        p.trim.set(trim);
        let mut a = p.aligner.lock().unwrap();
        let base = a.base_ms;
        a.set_offset(base + delta);
        p.splitter.lock().unwrap().delay_ms = a.applied_ms() as f32;
        Some(trim)
    }

    /// Убрать подстройку на слух (вернуться к чистому автовыравниванию).
    pub fn reset_trim(&self) {
        if let Some(p) = &self.pair {
            let trim = p.trim.value();
            if trim != 0.0 {
                self.nudge(-trim);
            }
        }
    }

    pub fn trim_ms(&self) -> f64 {
        self.pair.as_ref().map(|p| p.trim.value()).unwrap_or(0.0)
    }

    pub fn set_clicks(&self, on: bool) {
        if let Some(p) = &self.pair {
            p.splitter.lock().unwrap().clicks = on;
        }
    }

    /// Останавливает всё и возвращает звук на компьютер. Можно звать повторно.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.supervisor.take() {
            let _ = t.join();
        }
        cast::request_stop(&self.control);
        if let Some(t) = self.cast_thread.take() {
            let _ = t.join();
        }
        if let Some(mut a) = self.airplay.take() {
            if let Some(s) = Arc::get_mut(&mut a) {
                s.stop();
            }
        }
        if let Some(mut sv) = self.server.take() {
            if let Some(s) = Arc::get_mut(&mut sv) {
                s.stop();
            }
        }
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        self.stop();
    }
}

fn spawn_cast(
    dev: CastDevice,
    server: Arc<PcmStreamServer>,
    pair: Option<PairCtx>,
    control: Arc<Mutex<Vec<Command>>>,
    status: Arc<Mutex<Status>>,
    log: Log,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let name = dev.name.clone();
        let port = server.port();
        let path = server.path().to_string();
        let gen = AtomicU64::new(0);
        let start = Instant::now();
        // Колонка считает currentTime с нуля в каждой новой сессии (после
        // переподключения), а таймлайн сервера идёт дальше. Замер задержки ведём от
        // таймлайна на момент начала сессии.
        let mut seen_gen = 0u64;
        let mut base = 0.0f64;
        let url_fn = |local_ip: &str, speaker_ip: &str| {
            server.allow(speaker_ip);
            format!("http://{local_ip}:{port}{path}")
        };
        let l_status = Arc::clone(&log);
        let status_p = Arc::clone(&status);
        let status_v = Arc::clone(&status);
        let res = cast::play(
            &dev,
            url_fn,
            &control,
            &gen,
            &mut |msg: &str| l_status(format!("[cast {name}] {msg}")),
            &mut |position: f64, state: &str| {
                if let Some(c) = status_p.lock().unwrap().cast.as_mut() {
                    c.state = state.to_string();
                }
                let Some(ctx) = &pair else { return };
                let g = gen.load(Ordering::Relaxed);
                if g != seen_gen {
                    seen_gen = g;
                    base = server.streamed_seconds();
                    if g >= 2 {
                        ctx.aligner.lock().unwrap().reset_cast_drift(ctx.cast_on_right());
                        log("[пара] колонка переподключилась — замер задержки начат заново, смещение сохранено.".into());
                    }
                }
                // Отчёты считаются, только пока звук реально доставляется: во время
                // обрыва колонка доигрывает буфер, это не говорит о живой задержке.
                let sent = server.streamed_seconds() - base;
                let playing = state == "PLAYING" && server.has_clients();
                if std::env::var("AUDIOHUB_PAIR_LOG").is_ok() {
                    log(format!("[pair dbg] pos={position:.2} sent={sent:.2} state={state} playing={playing}"));
                }
                let t = start.elapsed().as_secs_f64();
                let mut a = ctx.aligner.lock().unwrap();
                a.report(!ctx.cast_on_right(), t, sent, position, playing);
                if !ctx.auto_aligned.load(Ordering::Relaxed) && a.can_auto_align() {
                    ctx.align(&mut a);
                    log(format!(
                        "[пара] автовыравнивание: задержка {:.0} мс (подстройка {:+.0}, L {:.2} с, R {:.2} с)",
                        a.base_ms,
                        ctx.trim.value(),
                        a.latency_l().unwrap_or(0.0),
                        a.latency_r().unwrap_or(0.0)
                    ));
                }
                let applied = a.applied_ms();
                drop(a);
                ctx.splitter.lock().unwrap().delay_ms = applied as f32;
            },
            &mut |vol: f64| {
                if let Some(c) = status_v.lock().unwrap().cast.as_mut() {
                    c.volume = Some(vol);
                }
            },
        );
        let reason = match res {
            Ok(()) => "сессия закрыта".to_string(),
            Err(e) => e.to_string(),
        };
        log(format!("[cast {name}] {reason}"));
        let mut s = status.lock().unwrap();
        if s.ended.is_none() {
            s.ended = Some(format!("Chromecast {name}: {reason}"));
        }
    })
}

/// Глушение источника на этом компьютере — в своём потоке: COM-объекты громкости
/// живут в нём, а медленные вызовы (перечисление сессий) не задерживают раздачу звука.
/// По `stop` возвращает всё как было.
///
/// Mute или громкость сессии приложения Windows применяет ДО process loopback —
/// захват получает тишину (проверено 12.12: с mute сессии Traydio уровень 0.00, без —
/// 0.18). Поэтому для приложения: если выбрано устройство-«заглушка», его звук уводится
/// туда (devices::AppRedirect) — остальные звуки компьютера остаются на динамиках.
/// Иначе (и для «весь звук») глушатся динамики целиком: их mute применяется после
/// обоих видов loopback.
fn spawn_muter(choice: SourceChoice, sink: Option<String>, stop: Arc<AtomicBool>, log: Log) -> JoinHandle<()> {
    thread::spawn(move || {
        if let (SourceChoice::App(app), Some(sink)) = (&choice, &sink) {
            let mut r = AppRedirect::new(app.pid, sink);
            match r.refresh() {
                Ok(_) => {
                    let mut last = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(50));
                        if last.elapsed() >= REDIRECT_REFRESH {
                            last = Instant::now();
                            let _ = r.refresh(); // новые процессы приложения
                        }
                    }
                    r.restore();
                    return;
                }
                Err(e) => {
                    r.restore();
                    log(format!("не смог увести звук приложения на другое устройство ({e}) — глушу динамики"));
                }
            }
        }
        match SpeakerMute::mute() {
            Ok(mut m) => {
                while !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
                m.restore();
            }
            Err(e) => log(format!("не смог заглушить динамики компьютера: {e}")),
        }
    })
}

struct Supervisor {
    source: Source,
    choice: SourceChoice,
    rate: f64,
    mute_local: bool,
    app_sink: Option<String>,
    airplay: Option<Arc<AirPlaySession>>,
    server: Option<Arc<PcmStreamServer>>,
    pair: Option<PairCtx>,
    status: Arc<Mutex<Status>>,
    stop: Arc<AtomicBool>,
    gain: Arc<AtomicF64>,
    log: Log,
}

impl Supervisor {
    fn run(self) {
        let mute_stop = Arc::new(AtomicBool::new(false));
        let muter = self.mute_local.then(|| spawn_muter(self.choice.clone(), self.app_sink.clone(), Arc::clone(&mute_stop), Arc::clone(&self.log)));

        let started = Instant::now();
        let mut filler = GapFiller::new(self.rate, Instant::now());
        let mut last_status = Instant::now();
        let mut prev_slow = 0u64;
        let mut prev_net = 0u64;
        let mut window_peak = 0f32;
        let mut last_sound = Instant::now();
        let mut silence_logged = false;
        while !self.stop.load(Ordering::Relaxed) {
            let mut got = false;
            while let Some(mut block) = self.source.next_samples() {
                got = true;
                let p = block.iter().fold(0f32, |m, v| m.max(v.abs()));
                window_peak = window_peak.max(p);
                if p > SOUND_THRESHOLD {
                    last_sound = Instant::now();
                }
                self.apply_gain(&mut block);
                self.feed(&block);
            }
            let now = Instant::now();
            if got {
                filler.on_data(now);
            } else {
                let frames = filler.silence_due(now);
                if frames > 0 {
                    self.feed(&vec![0f32; frames * 2]);
                }
            }
            if now.duration_since(last_status) >= Duration::from_millis(500) {
                last_status = now;
                let silent = now.duration_since(last_sound);
                {
                    let mut s = self.status.lock().unwrap();
                    s.source_peak = window_peak;
                    s.silent_seconds = if silent >= Duration::from_millis(500) { silent.as_secs_f64() } else { 0.0 };
                }
                window_peak = 0.0;
                if silent >= SILENCE_REPORT && !silence_logged {
                    silence_logged = true;
                    (self.log)(format!("источник молчит уже {} с ({})", SILENCE_REPORT.as_secs(), self.status.lock().unwrap().source));
                } else if silent < SILENCE_REPORT && silence_logged {
                    silence_logged = false;
                    (self.log)("звук от источника пошёл".to_string());
                }
                if let Some(reason) = self.update_status(started, &mut prev_slow, &mut prev_net) {
                    let mut s = self.status.lock().unwrap();
                    if s.ended.is_none() {
                        s.ended = Some(reason);
                    }
                }
                if self.status.lock().unwrap().ended.is_some() {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(4));
        }
        // Звук — обратно на компьютер.
        mute_stop.store(true, Ordering::Relaxed);
        if let Some(t) = muter {
            let _ = t.join();
        }
    }

    fn apply_gain(&self, block: &mut [f32]) {
        let g = self.gain.value() as f32;
        if g < 0.999 {
            for v in block.iter_mut() {
                *v *= g;
            }
        }
    }

    /// Раздаёт блок колонкам кусками (StereoSplit принимает не больше 16384 кадров).
    fn feed(&self, block: &[f32]) {
        for chunk in block.chunks(FEED_FRAMES * 2) {
            match &self.pair {
                Some(ctx) => {
                    let mut sp = ctx.splitter.lock().unwrap();
                    let (l, r) = sp.consume(chunk, self.rate);
                    let (to_airplay, to_cast) = if ctx.left_is_airplay { (l, r) } else { (r, l) };
                    if let Some(a) = &self.airplay {
                        a.consume(to_airplay, self.rate);
                    }
                    if let Some(s) = &self.server {
                        s.consume(to_cast, self.rate);
                    }
                }
                None => {
                    if let Some(a) = &self.airplay {
                        a.consume(chunk, self.rate);
                    }
                    if let Some(s) = &self.server {
                        s.consume(chunk, self.rate);
                    }
                }
            }
        }
    }

    /// Обновляет статус; Some(причина), если маршрут пора закончить.
    fn update_status(&self, started: Instant, prev_slow: &mut u64, prev_net: &mut u64) -> Option<String> {
        let mut end = None;
        let mut s = self.status.lock().unwrap();
        if let (Some(a), Some(st)) = (&self.airplay, s.airplay.as_mut()) {
            st.packets = a.packets_sent();
            st.errors = a.send_errors();
            st.streaming = a.streaming();
            if started.elapsed() > AIRPLAY_GRACE && !a.streaming() {
                end = Some(format!("AirPlay {} потерял соединение", st.name));
            }
        }
        if let (Some(sv), Some(st)) = (&self.server, s.cast.as_mut()) {
            st.seconds = sv.streamed_seconds();
            st.clients = sv.has_clients();
            let slow = sv.slow_disconnect_count();
            let net = sv.net_disconnect_count();
            if slow > *prev_slow {
                (self.log)(format!("[cast {}] сервер отключил колонку: она перестала читать поток", st.name));
            }
            if net > *prev_net {
                (self.log)(format!("[cast {}] колонка оборвала поток (сеть или колонка)", st.name));
            }
            *prev_slow = slow;
            *prev_net = net;
        }
        if let (Some(ctx), Some(st)) = (&self.pair, s.pair.as_mut()) {
            let a = ctx.aligner.lock().unwrap();
            st.applied_ms = a.applied_ms();
            st.drift_ms = a.drift_ms;
            st.latency_l = a.latency_l();
            st.latency_r = a.latency_r();
            st.aligned = ctx.auto_aligned.load(Ordering::Relaxed);
        }
        end
    }
}
