//! AudioHub для Windows: звук компьютера или отдельного приложения — в колонки
//! Chromecast и AirPlay, в том числе стереопарой из колонок разных протоколов.
//!
//! Это командная строка; значок в трее — отдельный AudioHub.exe (src/bin/AudioHub.rs).
//! Вся работа маршрута — в engine.rs.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use audiohub_win::apps::{find_app, find_process, list_apps, App};
use audiohub_win::engine::{Options, Route, SourceChoice, Speaker};
use audiohub_win::mdns::{scan_airplay, scan_cast, AirPlayDevice, CastDevice};


const DEFAULT_SCAN_SECONDS: u64 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Airplay,
    Cast,
}

#[derive(Clone, Debug, PartialEq)]
struct Dest {
    kind: Kind,
    query: String,
}

/// Что попросили в `route`: приложение (или весь звук) и колонки.
#[derive(Debug, Default, PartialEq)]
struct RouteArgs {
    app: Option<String>,
    dests: Vec<Dest>,
}

fn parse_speaker(s: &str) -> Option<Dest> {
    let s = s.trim();
    let low = s.to_lowercase();
    if low.starts_with("airplay:") {
        Some(Dest { kind: Kind::Airplay, query: s[8..].trim().to_string() })
    } else if low.starts_with("cast:") {
        Some(Dest { kind: Kind::Cast, query: s[5..].trim().to_string() })
    } else {
        None
    }
}

/// Один аргумент маршрута: «cast:Имя», «airplay:Имя», «app:Имя» или, как в
/// macOS-версии, «Приложение=cast:Имя».
fn parse_route_arg(arg: &str, out: &mut RouteArgs) -> Result<(), String> {
    let low = arg.trim().to_lowercase();
    if low.starts_with("app:") {
        return set_app(out, arg.trim()[4..].trim());
    }
    if let Some(d) = parse_speaker(arg) {
        out.dests.push(d);
        return Ok(());
    }
    if let Some((app, dest)) = arg.split_once('=') {
        let d = parse_speaker(dest).ok_or_else(|| format!("не поняла колонку '{dest}' — нужно cast:<имя> или airplay:<имя>"))?;
        set_app(out, app.trim())?;
        out.dests.push(d);
        return Ok(());
    }
    Err(format!("не поняла '{arg}' — нужно cast:<имя>, airplay:<имя> или app:<приложение>"))
}

fn set_app(out: &mut RouteArgs, app: &str) -> Result<(), String> {
    match &out.app {
        Some(prev) if !prev.eq_ignore_ascii_case(app) => {
            Err(format!("одно приложение за раз (уже выбрано '{prev}')"))
        }
        _ => {
            out.app = Some(app.to_string());
            Ok(())
        }
    }
}

fn find_named<'a, T>(list: &'a [T], q: &str, name: impl Fn(&T) -> &str) -> Option<&'a T> {
    let q = q.to_lowercase();
    list.iter()
        .find(|d| name(d).to_lowercase() == q)
        .or_else(|| list.iter().find(|d| name(d).to_lowercase().contains(&q)))
}

fn names<T>(list: &[T], name: impl Fn(&T) -> &str) -> String {
    if list.is_empty() {
        "ничего".into()
    } else {
        list.iter().map(name).collect::<Vec<_>>().join(", ")
    }
}

fn scan_all(seconds: u64) -> (Vec<AirPlayDevice>, Vec<CastDevice>) {
    let a = thread::spawn(move || scan_airplay(seconds));
    let c = thread::spawn(move || scan_cast(seconds));
    (a.join().unwrap_or_default(), c.join().unwrap_or_default())
}

fn usage() -> ! {
    eprintln!(
        "AudioHub (Windows) — звук компьютера или приложения в колонки Chromecast и AirPlay

  AudioHub.exe                          значок в трее (обычный запуск)
  audiohub-win speakers                 какие колонки есть в сети
  audiohub-win apps                     какие приложения сейчас со звуком
  audiohub-win route [app:<прил.>] <колонка> [<колонка>]
                                        пускать звук, Ctrl+C — стоп

  колонка:  cast:<имя>   airplay:<имя>
  примеры:  audiohub-win route cast:Bedroom                 весь звук компьютера
            audiohub-win route app:Spotify cast:Bedroom     только Spotify
            audiohub-win route Spotify=cast:Bedroom         то же, как в macOS-версии
            audiohub-win route airplay:Kitchen cast:Bedroom стереопара: L — первая, R — вторая

  опции:    --seconds 10     остановиться через 10 с
            --volume-db -12  громкость AirPlay-колонки в dB (−30…0)
            --scan 5         сколько секунд искать колонки
            --offset 500     начальная задержка пары в мс (+ = правая позже)
            --clicks         щелчки вместо звука (настройка пары на слух)
            --keep-local     не глушить звук на этом компьютере"
    );
    std::process::exit(1)
}

fn speakers() {
    println!("Ищу колонки {DEFAULT_SCAN_SECONDS} с...");
    let (airplays, casts) = scan_all(DEFAULT_SCAN_SECONDS);
    println!("Chromecast:");
    if casts.is_empty() {
        println!("  (не найдено)");
    }
    for d in &casts {
        println!("  cast:{}  [{}]", d.name, d.model);
    }
    println!("AirPlay:");
    if airplays.is_empty() {
        println!("  (не найдено)");
    }
    for d in &airplays {
        let et = if d.et.is_empty() { "-" } else { d.et.as_str() };
        println!("  airplay:{}  [et={}]", d.name, et);
    }
}

fn apps() {
    match list_apps() {
        Ok(list) => {
            if list.is_empty() {
                println!("(нет приложений со звуком — запусти воспроизведение)");
            }
            for a in &list {
                let mark = if a.active { "▶" } else { " " };
                println!("  {mark} app:{}  (PID {}, {}.exe)", a.name, a.pid, a.exe);
            }
        }
        Err(e) => eprintln!("Не смог получить список приложений: {e}"),
    }
}

// Ctrl+C и закрытие окна: остановиться по-хорошему — вернуть звук приложению и
// динамикам, закрыть сессии колонок.
static STOP: AtomicBool = AtomicBool::new(false);
static CLEANED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn on_console_event(kind: u32) -> windows::core::BOOL {
    STOP.store(true, Ordering::SeqCst);
    // При закрытии окна процесс убивают сразу после возврата — ждём уборку (≤ 4 с).
    if kind >= 2 {
        let t = Instant::now();
        while !CLEANED.load(Ordering::SeqCst) && t.elapsed() < Duration::from_secs(4) {
            thread::sleep(Duration::from_millis(20));
        }
    }
    true.into()
}

fn route(args: &[String]) {
    let mut parsed = RouteArgs::default();
    let mut seconds: Option<f64> = None;
    let mut scan_seconds = DEFAULT_SCAN_SECONDS;
    let mut opts = Options::default();
    let mut i = 0;
    let value = |i: usize| args.get(i + 1).and_then(|s| s.parse::<f64>().ok());
    while i < args.len() {
        match args[i].as_str() {
            "--seconds" => {
                seconds = value(i);
                i += 2;
            }
            "--volume-db" => {
                opts.airplay_volume_db = value(i);
                i += 2;
            }
            "--scan" => {
                scan_seconds = value(i).map(|v| v as u64).unwrap_or(DEFAULT_SCAN_SECONDS);
                i += 2;
            }
            "--offset" => {
                opts.offset_ms = value(i);
                i += 2;
            }
            "--clicks" => {
                opts.clicks = true;
                i += 1;
            }
            "--keep-local" => {
                opts.mute_local = false;
                i += 1;
            }
            "--sink" => {
                // Увести звук приложения на это устройство (часть имени), а не глушить динамики.
                let q = args.get(i + 1).map(|s| s.to_lowercase()).unwrap_or_default();
                let found = audiohub_win::devices::sink_candidates().into_iter().find(|d| d.name.to_lowercase().contains(&q));
                match found {
                    Some(d) => {
                        println!("Звук приложения на компьютере → {}", d.name);
                        opts.app_sink = Some(d.id);
                    }
                    None => {
                        eprintln!("Нет свободного устройства '{q}' (команда audio покажет устройства).");
                        std::process::exit(1);
                    }
                }
                i += 2;
            }
            other => {
                if let Err(e) = parse_route_arg(other, &mut parsed) {
                    eprintln!("{e}");
                    usage();
                }
                i += 1;
            }
        }
    }
    if parsed.dests.is_empty() {
        usage();
    }
    if parsed.dests.len() > 2 {
        eprintln!("Не больше двух колонок (две — это стереопара).");
        std::process::exit(1);
    }

    // Приложение — до поиска колонок: если его нет, ждать сеть незачем.
    let source = match &parsed.app {
        None => SourceChoice::System,
        Some(q) => {
            let list = list_apps().unwrap_or_default();
            match find_app(&list, q).cloned().or_else(|| find_process(q)) {
                Some(app) => SourceChoice::App(app),
                None => {
                    let have = names(&list, |a: &App| a.name.as_str());
                    eprintln!("Нет приложения '{q}' (со звуком сейчас: {have}). Проверь `audiohub-win apps`.");
                    std::process::exit(1);
                }
            }
        }
    };

    println!("Ищу колонки {scan_seconds} с...");
    let (airplays, casts) = scan_all(scan_seconds);
    let mut speakers = Vec::new();
    for d in &parsed.dests {
        let sp = match d.kind {
            Kind::Airplay => find_named(&airplays, &d.query, |x| x.name.as_str()).map(|x| Speaker::AirPlay(x.clone())),
            Kind::Cast => find_named(&casts, &d.query, |x| x.name.as_str()).map(|x| Speaker::Cast(x.clone())),
        };
        match sp {
            Some(s) => speakers.push(s),
            None => {
                let have = match d.kind {
                    Kind::Airplay => names(&airplays, |x| x.name.as_str()),
                    Kind::Cast => names(&casts, |x| x.name.as_str()),
                };
                eprintln!("Нет колонки '{}' (есть: {have})", d.query);
                std::process::exit(1);
            }
        }
    }

    unsafe {
        let _ = windows::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_event), true);
    }
    for f in audiohub_win::apps::undo_leftover_mutes() {
        println!("Вернул звук, оставшийся заглушённым после прошлого запуска: {f}");
    }
    let log = Arc::new(|s: String| println!("{s}"));
    let mut route = match Route::start(source, speakers, opts.clone(), log) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Не запустилось: {e}");
            std::process::exit(1);
        }
    };
    let st = route.status();
    let names_line = route.speakers().iter().map(|s| s.id()).collect::<Vec<_>>().join(" + ");
    println!("{} → {names_line}", st.source);
    if let Some(p) = &st.pair {
        println!("Стереопара: L — {}, R — {}. Выравнивание — автоматически, ~30–40 с.", p.left, p.right);
    }
    if opts.mute_local && (opts.app_sink.is_none() || parsed.app.is_none()) {
        println!("Динамики компьютера заглушены, пока звук идёт в колонки (--keep-local — оставить).");
    }
    println!("Звук идёт. Ctrl+C — стоп.");

    let started = Instant::now();
    let mut last_line = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(200));
        if STOP.load(Ordering::SeqCst) {
            break;
        }
        if seconds.is_some_and(|s| started.elapsed().as_secs_f64() >= s) {
            break;
        }
        let st = route.status();
        if let Some(e) = &st.ended {
            eprintln!("Маршрут остановился: {e}");
            break;
        }
        if last_line.elapsed() >= Duration::from_secs(5) {
            last_line = Instant::now();
            println!("  {}", st.line());
        }
    }
    route.stop();
    CLEANED.store(true, Ordering::SeqCst);
    println!("Остановлено, звук возвращён на компьютер.");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    match args[0].as_str() {
        "speakers" => speakers(),
        "apps" | "list" => apps(),
        "audio" => {
            for l in audiohub_win::apps::audio_report() {
                println!("  {l}");
            }
            println!("Устройства вывода:");
            match audiohub_win::devices::render_devices() {
                Ok(list) => {
                    for d in list {
                        let def = if d.default { "  ← по умолчанию" } else { "" };
                        println!("  [{}] {}{def}\n      {}", d.state_name(), d.name, d.id);
                    }
                }
                Err(e) => println!("  {e}"),
            }
        }
        "unmute" => {
            let q = args.get(1).map(String::as_str).unwrap_or("");
            let n = audiohub_win::apps::unmute_app(q);
            let fixed = audiohub_win::apps::undo_leftover_mutes();
            println!("Снят mute с {n} сессий '{q}'; по журналу: {fixed:?}");
        }
        "route" => route(&args[1..]),
        "scan" => {
            let s = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SCAN_SECONDS);
            let (a, c) = scan_all(s);
            println!("AirPlay: {}", names(&a, |x| x.name.as_str()));
            println!("Chromecast: {}", names(&c, |x| x.name.as_str()));
        }
        "-h" | "--help" | "help" => usage(),
        other => {
            eprintln!("Неизвестная команда '{other}'.");
            usage();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<RouteArgs, String> {
        let mut out = RouteArgs::default();
        for a in args {
            parse_route_arg(a, &mut out)?;
        }
        Ok(out)
    }

    #[test]
    fn speakers_keep_their_case() {
        let r = parse(&["cast:Kitchen", "AIRPLAY: Kitchen Mini"]).unwrap();
        assert_eq!(r.app, None);
        assert_eq!(r.dests[0], Dest { kind: Kind::Cast, query: "Kitchen".into() });
        assert_eq!(r.dests[1], Dest { kind: Kind::Airplay, query: "Kitchen Mini".into() });
    }

    #[test]
    fn app_forms() {
        let r = parse(&["app:Spotify", "cast:Bedroom"]).unwrap();
        assert_eq!(r.app.as_deref(), Some("Spotify"));
        let r = parse(&["Spotify=cast:Bedroom"]).unwrap();
        assert_eq!(r.app.as_deref(), Some("Spotify"));
        assert_eq!(r.dests.len(), 1);
        // Одно приложение в две колонки — пара.
        let r = parse(&["Spotify=airplay:A", "spotify=cast:B"]).unwrap();
        assert_eq!(r.dests.len(), 2);
        assert!(parse(&["Spotify=cast:A", "Music=cast:B"]).is_err());
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(parse(&["Kitchen"]).is_err());
        assert!(parse(&["Spotify=Kitchen"]).is_err());
    }

    #[test]
    fn exact_name_beats_partial() {
        let list = vec!["Kitchen".to_string(), "Kitchen TV".to_string()];
        assert_eq!(find_named(&list, "kitchen", |s| s.as_str()).unwrap(), "Kitchen");
        assert_eq!(find_named(&list, "tv", |s| s.as_str()).unwrap(), "Kitchen TV");
        assert!(find_named(&list, "nope", |s| s.as_str()).is_none());
    }
}
