//! Значок в трее — замена меню-бара macOS-версии (MenuBarUI.swift).
//!
//! Меню: источник (весь звук или приложение), колонки (две разных типов — пара),
//! общая громкость, громкость колонок, подстройка пары, «глушить на этом
//! компьютере», автозапуск, журнал. Маршрут запоминается (settings.rs) и
//! восстанавливается сам: при запуске, когда приложение снова открыли, когда колонка
//! снова доступна.
//!
//! Потоки: окно и меню — главный поток; `worker` раз в 2 с сверяет, что должно
//! играть, с тем, что играет, и запускает/останавливает Route (запуск блокирует на
//! секунды — не в потоке окна); поиск колонок — свой поток по запросу.

use std::cell::RefCell;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::Graphics::Gdi::{CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::apps::{find_process, list_apps, process_alive, App};
use crate::engine::{Options, Route, SourceChoice, Speaker};
use crate::mdns::{scan_airplay, scan_cast, AirPlayDevice, CastDevice};
use crate::settings::{self, Settings};

// ───────────────────────── язык ─────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Lang {
    Ru,
    Uk,
    En,
}

fn lang() -> Lang {
    static L: OnceLock<Lang> = OnceLock::new();
    *L.get_or_init(|| match unsafe { GetUserDefaultUILanguage() } & 0x3ff {
        0x19 => Lang::Ru,
        0x22 => Lang::Uk,
        _ => Lang::En,
    })
}

fn tr(ru: &'static str, uk: &'static str, en: &'static str) -> &'static str {
    match lang() {
        Lang::Ru => ru,
        Lang::Uk => uk,
        Lang::En => en,
    }
}

// ───────────────────────── состояние ─────────────────────────

#[derive(Clone, Debug, PartialEq)]
enum Phase {
    Idle,
    Starting,
    Running,
    /// Ждём приложение или колонку; маршрут включится сам.
    Waiting(String),
    Error(String),
}

/// Что сейчас запущено — чтобы заметить, что пользователь выбрал другое.
#[derive(Clone, Debug, PartialEq)]
struct Spec {
    app: Option<String>,
    speakers: Vec<String>,
    mute_local: bool,
    app_sink: Option<String>,
}

impl Spec {
    fn of(s: &Settings) -> Self {
        Spec { app: s.app.clone(), speakers: s.speakers.clone(), mute_local: s.mute_local, app_sink: s.app_sink.clone() }
    }
}

struct Shared {
    settings: Mutex<Settings>,
    airplays: Mutex<Vec<AirPlayDevice>>,
    casts: Mutex<Vec<CastDevice>>,
    scanning: AtomicBool,
    scanned: AtomicBool,
    apps: Mutex<Vec<App>>,
    route: Mutex<Option<(Route, Spec, u32)>>, // маршрут, что запущено, PID приложения (0 — весь звук)
    phase: Mutex<Phase>,
    kick: (Mutex<bool>, Condvar),
    hwnd: AtomicIsize,
    quit: AtomicBool,
    notice: Mutex<Option<String>>,
    clicks: AtomicBool,
}

impl Shared {
    fn wake(&self) {
        let (m, cv) = &self.kick;
        *m.lock().unwrap() = true;
        cv.notify_all();
    }

    fn update_ui(&self) {
        let h = self.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(h as *mut _)), WM_UPDATE, WPARAM(0), LPARAM(0));
            }
        }
    }

    fn set_phase(&self, p: Phase) {
        let mut cur = self.phase.lock().unwrap();
        if *cur != p {
            if let Phase::Error(e) | Phase::Waiting(e) = &p {
                log(&format!("состояние: {e}"));
            }
            *cur = p;
            drop(cur);
            self.update_ui();
        }
    }

    fn save(&self) {
        self.settings.lock().unwrap().save();
    }

    /// Найти колонки (в своём потоке). Повторный запрос во время поиска ничего не делает.
    fn scan(self: &Arc<Self>) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        self.update_ui();
        let me = Arc::clone(self);
        thread::spawn(move || {
            let a = thread::spawn(|| scan_airplay(4));
            let c = thread::spawn(|| scan_cast(4));
            let a = a.join().unwrap_or_default();
            let c = c.join().unwrap_or_default();
            log(&format!("поиск колонок: AirPlay {}, Chromecast {}", a.len(), c.len()));
            // Пропавшую колонку не забываем сразу: mDNS иногда отвечает не всем.
            merge(&mut me.airplays.lock().unwrap(), a, |d| d.name.clone());
            merge(&mut me.casts.lock().unwrap(), c, |d| d.name.clone());
            me.scanned.store(true, Ordering::SeqCst);
            me.scanning.store(false, Ordering::SeqCst);
            me.wake();
            me.update_ui();
        });
    }

    fn speaker(&self, id: &str) -> Option<Speaker> {
        if let Some(name) = id.strip_prefix("airplay:") {
            self.airplays.lock().unwrap().iter().find(|d| d.name == name).cloned().map(Speaker::AirPlay)
        } else if let Some(name) = id.strip_prefix("cast:") {
            self.casts.lock().unwrap().iter().find(|d| d.name == name).cloned().map(Speaker::Cast)
        } else {
            None
        }
    }
}

/// Новые результаты поиска заменяют старые записи с тем же именем, остальные остаются.
fn merge<T: Clone>(old: &mut Vec<T>, new: Vec<T>, key: impl Fn(&T) -> String) {
    for n in new {
        match old.iter_mut().find(|o| key(o) == key(&n)) {
            Some(o) => *o = n,
            None => old.push(n),
        }
    }
}

// ───────────────────────── журнал ─────────────────────────

fn log_path() -> std::path::PathBuf {
    settings::dir().join("audiohub.log")
}

fn log(line: &str) {
    static FILE: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
    let file = FILE.get_or_init(|| {
        let _ = std::fs::create_dir_all(settings::dir());
        let p = log_path();
        if std::fs::metadata(&p).map(|m| m.len() > 1_000_000).unwrap_or(false) {
            let _ = std::fs::rename(&p, p.with_extension("old.log"));
        }
        Mutex::new(OpenOptions::new().create(true).append(true).open(p).ok())
    });
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    if let Some(f) = file.lock().unwrap().as_mut() {
        let _ = writeln!(
            f,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {line}",
            t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
        );
    }
}

// ───────────────────────── фоновая работа ─────────────────────────

fn worker(shared: Arc<Shared>) {
    let mut next_try = Instant::now();
    let mut last_scan_request = Instant::now() - Duration::from_secs(3600);
    while !shared.quit.load(Ordering::SeqCst) {
        if let Ok(apps) = list_apps() {
            *shared.apps.lock().unwrap() = apps;
        }
        reconcile(&shared, &mut next_try, &mut last_scan_request);
        shared.update_ui();
        let (m, cv) = &shared.kick;
        let guard = m.lock().unwrap();
        let (mut guard, _) = cv.wait_timeout_while(guard, Duration::from_secs(2), |k| !*k).unwrap();
        *guard = false;
    }
    // Выход: остановить маршрут (звук — обратно на компьютер). Включённость
    // маршрута остаётся в настройках — при следующем запуске он восстановится.
    if let Some((mut r, _, _)) = shared.route.lock().unwrap().take() {
        r.stop();
    }
}

/// Сверить, что должно играть, с тем, что играет.
fn reconcile(shared: &Arc<Shared>, next_try: &mut Instant, last_scan: &mut Instant) {
    let s = shared.settings.lock().unwrap().clone();
    let want = s.active && !s.speakers.is_empty();
    let spec = Spec::of(&s);

    {
        let mut slot = shared.route.lock().unwrap();
        if let Some((route, running, pid)) = slot.as_mut() {
            let status = route.status();
            let reason = if !want || *running != spec {
                Some(None)
            } else if let Some(e) = status.ended {
                Some(Some(format!("{}: {e}", tr("Остановлено", "Зупинено", "Stopped"))))
            } else if *pid != 0 && !process_alive(*pid) {
                Some(Some(format!("{} {}", tr("Приложение закрыто, жду", "Застосунок закрито, чекаю", "App closed, waiting for"), s.app.clone().unwrap_or_default())))
            } else {
                None
            };
            match reason {
                None => {
                    // Подстройка пары на слух — в настройки (для этой пары колонок).
                    if let Some(key) = s.pair_key() {
                        let trim = route.trim_ms();
                        if s.offsets.get(&key).copied().unwrap_or(0.0) != trim {
                            shared.settings.lock().unwrap().offsets.insert(key, trim);
                            shared.save();
                        }
                    }
                    shared.set_phase(Phase::Running);
                    return;
                }
                Some(why) => {
                    let (mut r, _, _) = slot.take().unwrap();
                    drop(slot);
                    r.stop();
                    log("маршрут остановлен");
                    match why {
                        Some(msg) => {
                            notify(shared, &msg);
                            shared.set_phase(Phase::Waiting(msg));
                            *next_try = Instant::now() + Duration::from_secs(5);
                        }
                        None => shared.set_phase(Phase::Idle),
                    }
                }
            }
        }
    }
    if !want {
        shared.set_phase(Phase::Idle);
        return;
    }
    if Instant::now() < *next_try {
        return;
    }

    // Источник.
    let (source, pid) = match &s.app {
        None => (SourceChoice::System, 0),
        Some(exe) => {
            let found = shared
                .apps
                .lock()
                .unwrap()
                .iter()
                .find(|a| a.exe.eq_ignore_ascii_case(exe) || a.name.eq_ignore_ascii_case(exe))
                .cloned()
                .or_else(|| find_process(exe).filter(|a| a.exe.eq_ignore_ascii_case(exe)));
            match found {
                Some(app) => {
                    let pid = app.pid;
                    (SourceChoice::App(app), pid)
                }
                None => {
                    shared.set_phase(Phase::Waiting(format!("{} {exe}", tr("Жду приложение", "Чекаю застосунок", "Waiting for")))) ;
                    return;
                }
            }
        }
    };

    // Колонки.
    let mut speakers = Vec::new();
    for id in &s.speakers {
        match shared.speaker(id) {
            Some(sp) => speakers.push(sp),
            None => {
                if last_scan.elapsed() >= Duration::from_secs(20) {
                    *last_scan = Instant::now();
                    shared.scan();
                }
                let name = id.split_once(':').map(|x| x.1).unwrap_or(id);
                shared.set_phase(Phase::Waiting(format!("{} {name}", tr("Ищу колонку", "Шукаю колонку", "Looking for"))));
                return;
            }
        }
    }

    shared.set_phase(Phase::Starting);
    let opts = Options {
        mute_local: s.mute_local,
        trim_ms: s.pair_key().and_then(|k| s.offsets.get(&k).copied()).unwrap_or(0.0),
        clicks: shared.clicks.load(Ordering::Relaxed),
        // «Заглушка» — только пока она годится (активна, не основное устройство, не кабель).
        app_sink: s.app_sink.clone().filter(|id| crate::devices::sink_candidates().iter().any(|d| &d.id == id)),
        ..Options::default()
    };
    let logger = Arc::new(|l: String| log(&l));
    for f in crate::apps::undo_leftover_mutes() {
        log(&format!("вернул звук, оставшийся заглушённым: {f}"));
    }
    log(&format!("запуск: {:?} → {:?}", s.app, s.speakers));
    match Route::start(source, speakers, opts, logger) {
        Ok(route) => {
            route.set_gain(if s.muted { 0.0 } else { s.gain });
            for sp in route.speakers() {
                if let Some(v) = s.speaker_volume.get(&sp.id()) {
                    route.set_speaker_volume(sp.is_cast(), *v);
                }
            }
            *shared.route.lock().unwrap() = Some((route, spec, pid));
            shared.set_phase(Phase::Running);
        }
        Err(e) => {
            log(&format!("не запустилось: {e}"));
            shared.set_phase(Phase::Error(e));
            *next_try = Instant::now() + Duration::from_secs(10);
        }
    }
}

fn notify(shared: &Shared, msg: &str) {
    *shared.notice.lock().unwrap() = Some(msg.to_string());
    shared.update_ui();
}

// ───────────────────────── автозапуск ─────────────────────────

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("AudioHub");

fn autostart_enabled() -> bool {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_READ, &mut key).is_err() {
            return false;
        }
        let ok = RegQueryValueExW(key, RUN_VALUE, None, None, None, None).is_ok();
        let _ = RegCloseKey(key);
        ok
    }
}

fn set_autostart(on: bool) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, KEY_SET_VALUE, &mut key).is_err() {
            return;
        }
        if on {
            if let Ok(exe) = std::env::current_exe() {
                let v: Vec<u16> = format!("\"{}\"", exe.display()).encode_utf16().chain(Some(0)).collect();
                let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
                let _ = RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(key, RUN_VALUE);
        }
        let _ = RegCloseKey(key);
    }
}

// ───────────────────────── значок ─────────────────────────

/// Значок-динамик 32×32, нарисованный в памяти (с волнами, когда звук идёт).
fn make_icon(rgb: (u8, u8, u8), waves: bool) -> HICON {
    const N: usize = 32;
    let mut px = vec![0u32; N * N];
    let inside = |x: f32, y: f32| -> bool {
        // Корпус и раструб динамика.
        let body = (4.0..11.0).contains(&x) && (12.0..20.0).contains(&y);
        let cone = (11.0..18.0).contains(&x) && {
            let k = x - 11.0;
            y >= 12.0 - k && y <= 20.0 + k
        };
        let wave = waves && {
            let (dx, dy) = (x - 17.0, y - 16.0);
            let r = (dx * dx + dy * dy).sqrt();
            let ang = dy.atan2(dx).abs();
            dx > 0.0 && ang < 0.9 && ((r > 5.5 && r < 7.8) || (r > 10.0 && r < 12.3))
        };
        body || cone || wave
    };
    for y in 0..N {
        for x in 0..N {
            // 4×4 субпикселя — сглаживание краёв.
            let mut cov = 0;
            for sy in 0..4 {
                for sx in 0..4 {
                    if inside(x as f32 + (sx as f32 + 0.5) / 4.0, y as f32 + (sy as f32 + 0.5) / 4.0) {
                        cov += 1;
                    }
                }
            }
            let a = (cov * 255 / 16) as u32;
            // Предумноженный BGRA.
            let (r, g, b) = (rgb.0 as u32 * a / 255, rgb.1 as u32 * a / 255, rgb.2 as u32 * a / 255);
            px[y * N + x] = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: N as i32,
                biHeight: -(N as i32), // сверху вниз
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let color = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default();
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, N * N);
        }
        let mask = CreateBitmap(N as i32, N as i32, 1, 1, None);
        let info = ICONINFO { fIcon: true.into(), xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        icon
    }
}

// ───────────────────────── окно и меню ─────────────────────────

const WM_TRAY: u32 = WM_APP + 1;
const WM_UPDATE: u32 = WM_APP + 2;

// Команды меню.
const CMD_TOGGLE: u32 = 1;
const CMD_RESCAN: u32 = 2;
const CMD_MUTE_LOCAL: u32 = 3;
const CMD_AUTOSTART: u32 = 4;
const CMD_LOG: u32 = 5;
const CMD_QUIT: u32 = 6;
const CMD_ALIGN: u32 = 7;
const CMD_CLICKS: u32 = 8;
const CMD_RESET_TRIM: u32 = 9;
const CMD_SYSTEM: u32 = 100;
const CMD_APP0: u32 = 101; // …+i
const CMD_SPEAKER0: u32 = 200; // …+i
const CMD_NUDGE0: u32 = 300; // +100, +10, −10, −100
const NUDGES: [f64; 4] = [100.0, 10.0, -10.0, -100.0];
const CMD_GAIN0: u32 = 400; // +k (1…10) → k×10 %
const CMD_MUTE: u32 = 411;
const CMD_SPVOL0: u32 = 500; // + 20×колонка + k
const CMD_SINK0: u32 = 600; // 600 — глушить динамики, 601+i — устройство

struct Ui {
    hwnd: HWND,
    shared: Arc<Shared>,
    icons: [HICON; 3], // молчит, играет, ждёт/ошибка
    taskbar_created: u32,
    menu_apps: Vec<App>,
    menu_speakers: Vec<String>,
    menu_sinks: Vec<String>,
    shown_icon: usize,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

fn wide_into(dst: &mut [u16], s: &str) {
    let v: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..v.len()].copy_from_slice(&v);
    dst[v.len()] = 0;
}

impl Ui {
    fn nid(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uCallbackMessage: WM_TRAY,
            ..Default::default()
        }
    }

    fn add_icon(&mut self) {
        let mut nid = self.nid();
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.hIcon = self.icons[self.shown_icon];
        wide_into(&mut nid.szTip, "AudioHub");
        unsafe {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
        self.refresh();
    }

    fn headline(&self) -> String {
        let phase = self.shared.phase.lock().unwrap().clone();
        let s = self.shared.settings.lock().unwrap().clone();
        let src = s.app.clone().unwrap_or_else(|| tr("весь звук", "весь звук", "all sound").to_string());
        let names: Vec<&str> = s.speakers.iter().map(|id| id.split_once(':').map(|x| x.1).unwrap_or(id)).collect();
        match phase {
            Phase::Idle => tr("Ничего не направлено", "Нічого не спрямовано", "Nothing routed").to_string(),
            Phase::Starting => format!("{} {src} → {}", tr("Запускаю", "Запускаю", "Starting"), names.join(" + ")),
            Phase::Running => {
                let silent = self
                    .shared
                    .route
                    .try_lock()
                    .ok()
                    .and_then(|r| r.as_ref().map(|(r, _, _)| r.status().silent_seconds))
                    .unwrap_or(0.0);
                if silent >= crate::engine::SILENCE_REPORT.as_secs_f64() {
                    format!("▶ {src} → {} — {}", names.join(" + "), tr("источник молчит", "джерело мовчить", "source is silent"))
                } else {
                    format!("▶ {src} → {}", names.join(" + "))
                }
            }
            Phase::Waiting(m) => m,
            Phase::Error(e) => format!("{}: {e}", tr("Ошибка", "Помилка", "Error")),
        }
    }

    /// Обновить значок, подсказку и показать уведомление, если есть.
    fn refresh(&mut self) {
        let phase = self.shared.phase.lock().unwrap().clone();
        let idx = match phase {
            Phase::Running => 1,
            Phase::Idle => 0,
            _ => 2,
        };
        self.shown_icon = idx;
        let mut nid = self.nid();
        nid.uFlags = NIF_ICON | NIF_TIP;
        nid.hIcon = self.icons[idx];
        wide_into(&mut nid.szTip, &format!("AudioHub — {}", self.headline()));
        if let Some(msg) = self.shared.notice.lock().unwrap().take() {
            nid.uFlags |= NIF_INFO;
            nid.dwInfoFlags = NIIF_INFO;
            wide_into(&mut nid.szInfoTitle, "AudioHub");
            wide_into(&mut nid.szInfo, &msg);
        }
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn show_menu(&mut self) {
        let shared = Arc::clone(&self.shared);
        let s = shared.settings.lock().unwrap().clone();
        let phase = shared.phase.lock().unwrap().clone();
        self.menu_apps = shared.apps.lock().unwrap().clone();
        let airplays = shared.airplays.lock().unwrap().clone();
        let casts = shared.casts.lock().unwrap().clone();
        let mut speakers: Vec<(String, String, bool)> = Vec::new(); // id, подпись, найдена
        for d in &casts {
            speakers.push((format!("cast:{}", d.name), format!("{}  (Chromecast)", d.name), true));
        }
        for d in &airplays {
            speakers.push((format!("airplay:{}", d.name), format!("{}  (AirPlay)", d.name), true));
        }
        for id in &s.speakers {
            if !speakers.iter().any(|(i, _, _)| i == id) {
                let name = id.split_once(':').map(|x| x.1).unwrap_or(id);
                speakers.push((id.clone(), format!("{name}  ({})", tr("не найдена", "не знайдена", "not found")), false));
            }
        }
        self.menu_speakers = speakers.iter().map(|x| x.0.clone()).collect();

        let route_info = shared.route.lock().unwrap().as_ref().map(|(r, _, _)| (r.status(), r.trim_ms()));

        unsafe {
            let menu = CreatePopupMenu().unwrap();
            let add = |m: HMENU, id: u32, text: &str, checked: bool, enabled: bool| {
                let mut f = MF_STRING;
                if checked {
                    f |= MF_CHECKED;
                }
                if !enabled {
                    f |= MF_GRAYED;
                }
                let _ = AppendMenuW(m, f, id as usize, &HSTRING::from(text));
            };
            let radio = |m: HMENU, id: u32, text: &str, checked: bool| {
                let mut f = MF_STRING | MENU_ITEM_FLAGS(0x200); // MFT_RADIOCHECK
                if checked {
                    f |= MF_CHECKED;
                }
                let _ = AppendMenuW(m, f, id as usize, &HSTRING::from(text));
            };
            let sep = |m: HMENU| {
                let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
            };
            let sub = |m: HMENU, child: HMENU, text: &str| {
                let _ = AppendMenuW(m, MF_POPUP, child.0 as usize, &HSTRING::from(text));
            };

            add(menu, 0, &self.headline(), false, false);
            if let Some((st, trim)) = &route_info {
                if let Some(p) = &st.pair {
                    let fmt = |o: Option<f64>| o.map(|v| format!("{v:.2}")).unwrap_or_else(|| "…".into());
                    let line = if p.aligned {
                        format!(
                            "{} {:.0} {} ({} {:+.0}), L {} / R {} {}",
                            tr("Пара: задержка", "Пара: затримка", "Pair: delay"),
                            p.applied_ms,
                            tr("мс", "мс", "ms"),
                            tr("на слух", "на слух", "by ear"),
                            trim,
                            fmt(p.latency_l),
                            fmt(p.latency_r),
                            tr("с", "с", "s")
                        )
                    } else {
                        tr("Пара: измеряю задержку (~30–40 с)…", "Пара: вимірюю затримку (~30–40 с)…", "Pair: measuring delay (~30–40 s)…").to_string()
                    };
                    add(menu, 0, &line, false, false);
                }
            }
            sep(menu);
            let active = s.active && !s.speakers.is_empty();
            if active {
                add(menu, CMD_TOGGLE, tr("Остановить", "Зупинити", "Stop"), false, true);
            } else {
                let label = if s.speakers.is_empty() {
                    tr("Начать (сначала выбери колонку)", "Почати (спершу вибери колонку)", "Start (choose a speaker first)")
                } else {
                    tr("Начать", "Почати", "Start")
                };
                add(menu, CMD_TOGGLE, label, false, !s.speakers.is_empty());
            }
            sep(menu);

            // Источник.
            let src = CreatePopupMenu().unwrap();
            radio(src, CMD_SYSTEM, tr("Весь звук компьютера", "Весь звук комп'ютера", "All computer sound"), s.app.is_none());
            sep(src);
            if self.menu_apps.is_empty() {
                add(src, 0, tr("(нет приложений со звуком)", "(немає застосунків зі звуком)", "(no apps playing audio)"), false, false);
            }
            let mut chosen_listed = false;
            for (i, a) in self.menu_apps.iter().enumerate().take(90) {
                let chosen = s.app.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(&a.exe) || x.eq_ignore_ascii_case(&a.name));
                chosen_listed |= chosen;
                let mark = if a.active { "▶ " } else { "    " };
                radio(src, CMD_APP0 + i as u32, &format!("{mark}{}", a.name), chosen);
            }
            if let (Some(app), false) = (&s.app, chosen_listed) {
                add(src, 0, &format!("{app}  ({})", tr("не запущено", "не запущено", "not running")), true, false);
            }
            let src_title = match &s.app {
                None => format!("{}: {}", tr("Источник", "Джерело", "Source"), tr("весь звук", "весь звук", "all sound")),
                Some(a) => format!("{}: {a}", tr("Источник", "Джерело", "Source")),
            };
            sub(menu, src, &src_title);

            // Колонки.
            let spk = CreatePopupMenu().unwrap();
            if speakers.is_empty() {
                let t = if shared.scanning.load(Ordering::SeqCst) || !shared.scanned.load(Ordering::SeqCst) {
                    tr("Ищу колонки…", "Шукаю колонки…", "Searching for speakers…")
                } else {
                    tr("(колонки не найдены)", "(колонки не знайдено)", "(no speakers found)")
                };
                add(spk, 0, t, false, false);
            }
            for (i, (id, label, found)) in speakers.iter().enumerate() {
                let pos = s.speakers.iter().position(|x| x == id);
                let side = match (pos, s.speakers.len()) {
                    (Some(0), 2) => format!("  — {}", tr("левая", "ліва", "left")),
                    (Some(1), 2) => format!("  — {}", tr("правая", "права", "right")),
                    _ => String::new(),
                };
                let _ = found;
                add(spk, CMD_SPEAKER0 + i as u32, &format!("{label}{side}"), pos.is_some(), true);
            }
            sep(spk);
            let rescan = if shared.scanning.load(Ordering::SeqCst) {
                tr("Ищу…", "Шукаю…", "Searching…")
            } else {
                tr("Найти колонки заново", "Шукати колонки знову", "Search for speakers again")
            };
            add(spk, CMD_RESCAN, rescan, false, !shared.scanning.load(Ordering::SeqCst));
            add(spk, 0, tr("Две колонки AirPlay + Chromecast — стереопара", "Дві колонки AirPlay + Chromecast — стереопара", "AirPlay + Chromecast = stereo pair"), false, false);
            sub(menu, spk, tr("Колонки", "Колонки", "Speakers"));

            // Громкость.
            let vol = CreatePopupMenu().unwrap();
            for k in (1..=10).rev() {
                let level = k as f64 / 10.0;
                radio(vol, CMD_GAIN0 + k, &format!("{} %", k * 10), !s.muted && (s.gain - level).abs() < 0.05);
            }
            sep(vol);
            add(vol, CMD_MUTE, tr("Без звука", "Без звуку", "Mute"), s.muted, true);
            sub(menu, vol, &format!("{}: {}", tr("Громкость", "Гучність", "Volume"), if s.muted { "—".to_string() } else { format!("{:.0} %", s.gain * 100.0) }));

            // Громкость колонок (собственная громкость колонки).
            if !s.speakers.is_empty() {
                let spv = CreatePopupMenu().unwrap();
                for (n, id) in s.speakers.iter().enumerate() {
                    let one = CreatePopupMenu().unwrap();
                    let current = s.speaker_volume.get(id).copied();
                    for k in (1..=10).rev() {
                        let level = k as f64 / 10.0;
                        radio(one, CMD_SPVOL0 + 20 * n as u32 + k, &format!("{} %", k * 10), current.is_some_and(|c| (c - level).abs() < 0.05));
                    }
                    let name = id.split_once(':').map(|x| x.1).unwrap_or(id);
                    sub(spv, one, name);
                }
                sub(menu, spv, tr("Громкость колонок", "Гучність колонок", "Speaker volume"));
            }

            // Стереопара.
            if s.speakers.len() == 2 {
                let pair = CreatePopupMenu().unwrap();
                let running = route_info.is_some();
                add(pair, CMD_ALIGN, tr("Выровнять заново по замерам", "Вирівняти знову за вимірами", "Re-align from measurements"), false, running);
                sep(pair);
                let labels = [
                    tr("Правая позже на 100 мс", "Права пізніше на 100 мс", "Right later by 100 ms"),
                    tr("Правая позже на 10 мс", "Права пізніше на 10 мс", "Right later by 10 ms"),
                    tr("Правая раньше на 10 мс", "Права раніше на 10 мс", "Right earlier by 10 ms"),
                    tr("Правая раньше на 100 мс", "Права раніше на 100 мс", "Right earlier by 100 ms"),
                ];
                for (i, l) in labels.iter().enumerate() {
                    add(pair, CMD_NUDGE0 + i as u32, l, false, running);
                }
                add(pair, CMD_RESET_TRIM, tr("Сбросить подстройку на слух", "Скинути підстроювання на слух", "Reset by-ear adjustment"), false, running);
                sep(pair);
                add(pair, CMD_CLICKS, tr("Щелчки для настройки на слух", "Клацання для налаштування на слух", "Calibration clicks"), shared.clicks.load(Ordering::Relaxed), true);
                sub(menu, pair, tr("Стереопара", "Стереопара", "Stereo pair"));
            }
            sep(menu);
            add(menu, CMD_MUTE_LOCAL, tr("Глушить на этом компьютере", "Глушити на цьому комп'ютері", "Silence on this computer"), s.mute_local, true);
            // Как глушить приложение: увести на устройство-«заглушку» или глушить динамики.
            {
                let sinks = crate::devices::sink_candidates();
                let chosen_ok = s.app_sink.as_ref().is_some_and(|id| sinks.iter().any(|d| &d.id == id));
                let how = CreatePopupMenu().unwrap();
                radio(how, CMD_SINK0, tr("Глушить динамики компьютера (весь звук)", "Глушити динаміки комп'ютера (весь звук)", "Mute the computer's speakers (all sound)"), !chosen_ok);
                sep(how);
                if sinks.is_empty() {
                    add(how, 0, tr("(нет свободного устройства вывода)", "(немає вільного пристрою виводу)", "(no spare output device)"), false, false);
                }
                for (i, d) in sinks.iter().enumerate().take(20) {
                    let label = format!("{} {}", tr("Увести приложение на", "Відвести застосунок на", "Send the app to"), d.name);
                    radio(how, CMD_SINK0 + 1 + i as u32, &label, s.app_sink.as_ref() == Some(&d.id));
                }
                sep(how);
                add(how, 0, tr("Для приложения: остальной звук остаётся на динамиках", "Для застосунку: решта звуку лишається на динаміках", "For one app: other sound stays on the speakers"), false, false);
                self.menu_sinks = sinks.into_iter().map(|d| d.id).collect();
                sub(menu, how, tr("Как глушить приложение", "Як глушити застосунок", "How to silence the app"));
            }
            add(menu, CMD_AUTOSTART, tr("Запускать при входе в Windows", "Запускати під час входу у Windows", "Start at sign-in"), autostart_enabled(), true);
            add(menu, CMD_LOG, tr("Открыть журнал", "Відкрити журнал", "Open log"), false, true);
            add(menu, CMD_QUIT, tr("Выход", "Вихід", "Quit"), false, true);

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(self.hwnd);
            let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, pt.x, pt.y, None, self.hwnd, None);
            let _ = PostMessageW(Some(self.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu); // подменю удаляются вместе с ним
            if cmd.0 > 0 {
                self.command(cmd.0 as u32);
            }
        }
        let _ = phase;
    }

    fn command(&mut self, cmd: u32) {
        let shared = Arc::clone(&self.shared);
        let with_route = |f: &dyn Fn(&Route)| {
            if let Some((r, _, _)) = shared.route.lock().unwrap().as_ref() {
                f(r);
            }
        };
        {
            let mut s = shared.settings.lock().unwrap();
            match cmd {
                CMD_TOGGLE => s.active = !s.active && !s.speakers.is_empty(),
                CMD_RESCAN => {
                    drop(s);
                    shared.scan();
                    return;
                }
                CMD_MUTE_LOCAL => s.mute_local = !s.mute_local,
                CMD_SINK0 => s.app_sink = None,
                c if (CMD_SINK0 + 1..CMD_SINK0 + 21).contains(&c) => {
                    s.app_sink = self.menu_sinks.get((c - CMD_SINK0 - 1) as usize).cloned();
                }
                CMD_AUTOSTART => {
                    set_autostart(!autostart_enabled());
                    return;
                }
                CMD_LOG => {
                    let p = HSTRING::from(log_path().as_os_str());
                    unsafe {
                        ShellExecuteW(None, w!("open"), &p, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                    }
                    return;
                }
                CMD_QUIT => unsafe {
                    drop(s);
                    let _ = DestroyWindow(self.hwnd);
                    return;
                },
                CMD_ALIGN => {
                    drop(s);
                    with_route(&|r| {
                        r.auto_align();
                    });
                    return;
                }
                CMD_CLICKS => {
                    let on = !shared.clicks.load(Ordering::Relaxed);
                    shared.clicks.store(on, Ordering::Relaxed);
                    drop(s);
                    with_route(&|r| r.set_clicks(on));
                    return;
                }
                CMD_RESET_TRIM => {
                    if let Some(k) = s.pair_key() {
                        s.offsets.remove(&k);
                    }
                    drop(s);
                    with_route(&|r| r.reset_trim());
                    shared.save();
                    return;
                }
                CMD_SYSTEM => s.app = None,
                c if (CMD_APP0..CMD_APP0 + 90).contains(&c) => {
                    if let Some(a) = self.menu_apps.get((c - CMD_APP0) as usize) {
                        s.app = Some(if a.exe.is_empty() { a.name.clone() } else { a.exe.clone() });
                    }
                }
                c if (CMD_SPEAKER0..CMD_SPEAKER0 + 100).contains(&c) => {
                    if let Some(id) = self.menu_speakers.get((c - CMD_SPEAKER0) as usize).cloned() {
                        toggle_speaker(&mut s.speakers, &id);
                        if s.speakers.is_empty() {
                            s.active = false;
                        } else if !s.active {
                            s.active = true; // выбрал колонку — значит, хочет слушать
                        }
                    }
                }
                c if (CMD_NUDGE0..CMD_NUDGE0 + 4).contains(&c) => {
                    let delta = NUDGES[(c - CMD_NUDGE0) as usize];
                    let key = s.pair_key();
                    drop(s);
                    let mut trim = None;
                    with_route(&|r| {
                        let _ = r.nudge(delta);
                    });
                    if let Some((r, _, _)) = shared.route.lock().unwrap().as_ref() {
                        trim = Some(r.trim_ms());
                    }
                    if let (Some(k), Some(t)) = (key, trim) {
                        shared.settings.lock().unwrap().offsets.insert(k, t);
                        shared.save();
                    }
                    return;
                }
                c if (CMD_GAIN0 + 1..=CMD_GAIN0 + 10).contains(&c) => {
                    s.gain = (c - CMD_GAIN0) as f64 / 10.0;
                    s.muted = false;
                    let g = s.gain;
                    drop(s);
                    with_route(&|r| r.set_gain(g));
                    shared.save();
                    return;
                }
                CMD_MUTE => {
                    s.muted = !s.muted;
                    let g = if s.muted { 0.0 } else { s.gain };
                    drop(s);
                    with_route(&|r| r.set_gain(g));
                    shared.save();
                    return;
                }
                c if (CMD_SPVOL0..CMD_SPVOL0 + 40).contains(&c) => {
                    let n = ((c - CMD_SPVOL0) / 20) as usize;
                    let k = (c - CMD_SPVOL0) % 20;
                    if let Some(id) = s.speakers.get(n).cloned() {
                        let level = k as f64 / 10.0;
                        s.speaker_volume.insert(id.clone(), level);
                        drop(s);
                        with_route(&|r| r.set_speaker_volume(id.starts_with("cast:"), level));
                        shared.save();
                    }
                    return;
                }
                _ => return,
            }
        }
        shared.save();
        shared.wake();
        self.refresh();
    }
}

/// Выбор колонки: повторный клик снимает; две — только разных типов (новая колонка
/// того же типа заменяет прежнюю); первая выбранная — левая.
fn toggle_speaker(list: &mut Vec<String>, id: &str) {
    if let Some(i) = list.iter().position(|x| x == id) {
        list.remove(i);
        return;
    }
    let kind = |s: &str| s.split(':').next().unwrap_or("").to_string();
    if let Some(i) = list.iter().position(|x| kind(x) == kind(id)) {
        list[i] = id.to_string();
    } else if list.len() < 2 {
        list.push(id.to_string());
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = UI.with(|ui| {
        let Ok(mut guard) = ui.try_borrow_mut() else { return false };
        let Some(ui) = guard.as_mut() else { return false };
        match msg {
            WM_TRAY => {
                let ev = lp.0 as u32;
                if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                    ui.show_menu();
                }
                true
            }
            WM_UPDATE => {
                ui.refresh();
                true
            }
            m if m == ui.taskbar_created && m != 0 => {
                ui.add_icon(); // Проводник перезапустился — значок надо добавить заново
                true
            }
            _ => false,
        }
    });
    if handled {
        return LRESULT(0);
    }
    match msg {
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Запуск значка в трее. Возвращается после «Выход».
pub fn run() {
    unsafe {
        // Один экземпляр.
        let mutex = CreateMutexW(None, true, w!("Local\\AudioHub-Tray"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            MessageBoxW(None, &HSTRING::from(tr("AudioHub уже запущен — значок в трее.", "AudioHub вже запущено — значок у треї.", "AudioHub is already running — see the tray icon.")), w!("AudioHub"), MB_OK | MB_ICONINFORMATION);
            return;
        }
        log("— запуск —");
        // У программы без консоли паника не видна — пишем её в журнал.
        std::panic::set_hook(Box::new(|info| {
            let bt = std::backtrace::Backtrace::force_capture();
            log(&format!("ПАНИКА: {info}\n{bt}"));
        }));

        let shared = Arc::new(Shared {
            settings: Mutex::new(Settings::load()),
            airplays: Mutex::new(Vec::new()),
            casts: Mutex::new(Vec::new()),
            scanning: AtomicBool::new(false),
            scanned: AtomicBool::new(false),
            apps: Mutex::new(Vec::new()),
            route: Mutex::new(None),
            phase: Mutex::new(Phase::Idle),
            kick: (Mutex::new(false), Condvar::new()),
            hwnd: AtomicIsize::new(0),
            quit: AtomicBool::new(false),
            notice: Mutex::new(None),
            clicks: AtomicBool::new(false),
        });

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let class = w!("AudioHubTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), class, w!("AudioHub"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(hinst.into()), None) else {
            return;
        };
        shared.hwnd.store(hwnd.0 as isize, Ordering::Relaxed);

        let mut ui = Ui {
            hwnd,
            shared: Arc::clone(&shared),
            icons: [
                make_icon((128, 128, 128), false),
                make_icon((0, 120, 215), true),
                make_icon((225, 140, 0), false),
            ],
            taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
            menu_apps: Vec::new(),
            menu_speakers: Vec::new(),
            menu_sinks: Vec::new(),
            shown_icon: 0,
        };
        ui.add_icon();
        UI.with(|u| *u.borrow_mut() = Some(ui));

        shared.scan();
        let w = {
            let s = Arc::clone(&shared);
            thread::spawn(move || worker(s))
        };

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // Выход.
        shared.quit.store(true, Ordering::SeqCst);
        shared.wake();
        let _ = w.join();
        UI.with(|u| {
            if let Some(ui) = u.borrow_mut().take() {
                let nid = ui.nid();
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                for i in ui.icons {
                    let _ = DestroyIcon(i);
                }
            }
        });
        log("— выход —");
        if let Ok(m) = mutex {
            let _ = CloseHandle(m);
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_selection_rules() {
        let mut l = Vec::new();
        toggle_speaker(&mut l, "cast:A");
        assert_eq!(l, ["cast:A"]);
        toggle_speaker(&mut l, "airplay:B"); // пара: L — cast:A, R — airplay:B
        assert_eq!(l, ["cast:A", "airplay:B"]);
        toggle_speaker(&mut l, "cast:C"); // тот же тип — заменяет, место (L) сохраняется
        assert_eq!(l, ["cast:C", "airplay:B"]);
        toggle_speaker(&mut l, "airplay:B"); // повторный клик — снять
        assert_eq!(l, ["cast:C"]);
        toggle_speaker(&mut l, "cast:C");
        assert!(l.is_empty());
    }

    #[test]
    fn merge_keeps_missing_and_updates_found() {
        let mut old = vec![("a".to_string(), 1), ("b".to_string(), 1)];
        merge(&mut old, vec![("b".to_string(), 2), ("c".to_string(), 2)], |x| x.0.clone());
        assert_eq!(old, vec![("a".to_string(), 1), ("b".to_string(), 2), ("c".to_string(), 2)]);
    }
}
