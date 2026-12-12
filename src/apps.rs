//! Приложения со звуком и управление их звуком на этом компьютере.
//!
//! - `list_apps` — аудиосессии default render-устройства (IAudioSessionManager2),
//!   сгруппированные по приложениям: процессы-помощники (вкладки браузера,
//!   Electron) с тем же именем exe относятся к своему корневому процессу — как
//!   группировка помощников в оригинале. Корневой PID годится для process
//!   loopback: он захватывает всё дерево процессов.
//! - `AppMute` — глушит сессии приложения на мониторе, пока звук идёт в колонки,
//!   и возвращает прежнее состояние при остановке. Новые сессии (новая вкладка)
//!   подхватываются `refresh`.
//! - `SpeakerMute` — глушит динамики компьютера целиком (для режима «весь звук»).

use std::collections::{HashMap, HashSet};

use windows::core::Interface;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

/// Приложение со звуком: имя, корневой PID и все PID его аудиосессий.
#[derive(Clone, Debug, PartialEq)]
pub struct App {
    /// Имя для людей: название сессии (если приложение его задало), иначе имя exe.
    pub name: String,
    /// Имя exe корневого процесса без «.exe».
    pub exe: String,
    pub pid: u32,
    pub pids: Vec<u32>,
    pub active: bool,
}

/// Процесс из снимка системы: PID → (родитель, имя exe).
type ProcTable = HashMap<u32, (u32, String)>;

fn process_table() -> ProcTable {
    let mut out = HashMap::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
            let name = String::from_utf16_lossy(&e.szExeFile[..len]);
            out.insert(e.th32ProcessID, (e.th32ParentProcessID, name));
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

/// Корень группы: поднимаемся по родителям, пока у родителя то же имя exe.
pub fn group_root(pid: u32, procs: &ProcTable) -> u32 {
    let mut cur = pid;
    let mut seen = HashSet::new();
    while let Some((parent, name)) = procs.get(&cur) {
        if !seen.insert(cur) {
            break;
        }
        match procs.get(parent) {
            Some((_, pname)) if *parent != 0 && pname.eq_ignore_ascii_case(name) => cur = *parent,
            _ => break,
        }
    }
    cur
}

/// Все потомки `root` (включая его самого).
fn descendants(root: u32, procs: &ProcTable) -> HashSet<u32> {
    let mut out = HashSet::from([root]);
    loop {
        let before = out.len();
        for (pid, (parent, _)) in procs {
            if out.contains(parent) && *pid != 0 {
                out.insert(*pid);
            }
        }
        if out.len() == before {
            return out;
        }
    }
}

/// «msedge.exe» → «msedge».
/// PID корня и всех его потомков сейчас; имя exe корня.
pub fn process_tree(root: u32) -> (Vec<u32>, String) {
    let procs = process_table();
    let exe = procs.get(&root).map(|(_, n)| pretty(n)).unwrap_or_default();
    (descendants(root, &procs).into_iter().collect(), exe)
}

/// PID всех запущенных процессов с этим exe (без «.exe», без учёта регистра).
pub fn pids_of_exe(exe: &str) -> Vec<u32> {
    process_table().into_iter().filter(|(_, (_, n))| pretty(n).eq_ignore_ascii_case(exe)).map(|(p, _)| p).collect()
}

pub(crate) fn journal_add_pub(entry: &str) {
    journal_add(entry);
}

pub(crate) fn journal_remove_pub(entry: &str) {
    journal_remove(entry);
}

fn pretty(name: &str) -> String {
    name.strip_suffix(".exe").or_else(|| name.strip_suffix(".EXE")).unwrap_or(name).to_string()
}

pub(crate) fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn default_device() -> Result<IMMDevice, String> {
    com_init();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("device enumerator: {e}"))?;
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("нет устройства вывода: {e}"))
    }
}

/// Сессии default-устройства: (PID, имя из сессии, активна, сессия).
fn sessions() -> Result<Vec<(u32, String, bool, IAudioSessionControl2)>, String> {
    let device = default_device()?;
    unsafe {
        let manager: IAudioSessionManager2 =
            device.Activate(CLSCTX_ALL, None).map_err(|e| format!("audio session manager: {e}"))?;
        let list = manager.GetSessionEnumerator().map_err(|e| format!("session enumerator: {e}"))?;
        let count = list.GetCount().unwrap_or(0);
        let mut out = Vec::new();
        for i in 0..count {
            let Ok(control) = list.GetSession(i) else { continue };
            let Ok(c2) = control.cast::<IAudioSessionControl2>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid == 0 {
                continue; // системные звуки
            }
            let mut name = String::new();
            if let Ok(w) = c2.GetDisplayName() {
                name = w.to_string().unwrap_or_default();
                CoTaskMemFree(Some(w.0 as *const _));
            }
            // AudioSessionState: 0 = Inactive, 1 = Active, 2 = Expired.
            let state = c2.GetState().map(|s| s.0).unwrap_or(0);
            if state == 2 {
                continue;
            }
            out.push((pid, name, state == 1, c2));
        }
        Ok(out)
    }
}

/// Для диагностики: громкость и mute динамиков и каждой сессии.
pub fn audio_report() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(d) = default_device() {
        unsafe {
            if let Ok(vol) = d.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                let m = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                let v = vol.GetMasterVolumeLevelScalar().unwrap_or(-1.0);
                out.push(format!("динамики: громкость {:.0} %{}", v * 100.0, if m { ", ЗАГЛУШЕНЫ" } else { "" }));
            }
        }
    }
    let procs = process_table();
    if let Ok(list) = sessions() {
        for (pid, _, active, c2) in list {
            let exe = procs.get(&pid).map(|(_, n)| pretty(n)).unwrap_or_else(|| "?".into());
            let (m, v) = c2
                .cast::<ISimpleAudioVolume>()
                .map(|s| unsafe { (s.GetMute().map(|b| b.as_bool()).unwrap_or(false), s.GetMasterVolume().unwrap_or(-1.0)) })
                .unwrap_or((false, -1.0));
            out.push(format!(
                "{exe} (PID {pid}): {}, громкость {:.0} %{}",
                if active { "играет" } else { "тихо" },
                v * 100.0,
                if m { ", ЗАГЛУШЕНО" } else { "" }
            ));
        }
    }
    out
}

/// Снять mute со всех сессий приложения (по имени exe или названию). Возвращает число.
pub fn unmute_app(query: &str) -> usize {
    let procs = process_table();
    let q = query.to_lowercase();
    let Ok(list) = sessions() else { return 0 };
    let mut n = 0;
    for (pid, name, _, c2) in list {
        let exe = procs.get(&pid).map(|(_, x)| pretty(x).to_lowercase()).unwrap_or_default();
        if exe != q && !name.to_lowercase().contains(&q) && !(exe.contains(&q) && !q.is_empty()) {
            continue;
        }
        if let Ok(v) = c2.cast::<ISimpleAudioVolume>() {
            if unsafe { v.SetMute(false, std::ptr::null()) }.is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// Приложения со звуком, по одному на группу процессов; играющие — первыми.
pub fn list_apps() -> Result<Vec<App>, String> {
    let procs = process_table();
    let mut apps: Vec<App> = Vec::new();
    for (pid, session_name, active, _) in sessions()? {
        let root = group_root(pid, &procs);
        let exe = procs.get(&root).map(|(_, n)| pretty(n)).unwrap_or_default();
        // Название сессии бывает ссылкой на ресурс («@%SystemRoot%\...») — такое не берём.
        let good_session_name = !session_name.is_empty() && !session_name.starts_with('@');
        let name = if good_session_name {
            session_name
        } else if !exe.is_empty() {
            exe.clone()
        } else {
            format!("PID {root}")
        };
        match apps.iter_mut().find(|a| a.pid == root) {
            Some(a) => {
                a.active |= active;
                if !a.pids.contains(&pid) {
                    a.pids.push(pid);
                }
            }
            None => apps.push(App { name, exe, pid: root, pids: vec![pid], active }),
        }
    }
    apps.sort_by(|a, b| b.active.cmp(&a.active).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(apps)
}

/// Приложение по имени: точное (без регистра) лучше частичного, играющее — лучше молчащего.
/// Число — это PID.
pub fn find_app<'a>(apps: &'a [App], query: &str) -> Option<&'a App> {
    if let Ok(pid) = query.trim().parse::<u32>() {
        return apps.iter().find(|a| a.pid == pid || a.pids.contains(&pid));
    }
    let q = pretty(&query.trim().to_lowercase());
    let exact = |a: &&App| a.name.to_lowercase() == q || a.exe.to_lowercase() == q;
    let partial = |a: &&App| a.name.to_lowercase().contains(&q) || a.exe.to_lowercase().contains(&q);
    // Среди совпадений играющее приложение лучше молчащего (список уже так отсортирован).
    apps.iter().find(exact).or_else(|| apps.iter().find(partial))
}

/// Запущенный процесс по имени exe или PID, даже если звука у него ещё нет:
/// захват по процессу работает и для приложения, которое заиграет позже.
pub fn find_process(query: &str) -> Option<App> {
    let procs = process_table();
    let q = query.trim();
    let pid = if let Ok(pid) = q.parse::<u32>() {
        procs.contains_key(&pid).then_some(pid)?
    } else {
        let q = pretty(&q.to_lowercase());
        let by = |exact: bool| {
            let mut v: Vec<u32> = procs
                .iter()
                .filter(|(_, (_, n))| {
                    let n = pretty(&n.to_lowercase());
                    if exact { n == q } else { n.contains(&q) }
                })
                .map(|(p, _)| *p)
                .collect();
            v.sort();
            v
        };
        let found = by(true);
        let found = if found.is_empty() { by(false) } else { found };
        *found.first()?
    };
    let root = group_root(pid, &procs);
    let exe = procs.get(&root).map(|(_, n)| pretty(n)).unwrap_or_default();
    Some(App { name: exe.clone(), exe, pid: root, pids: vec![root], active: false })
}

/// Жив ли процесс (приложение не закрыли).
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code).is_ok();
        let _ = CloseHandle(h);
        ok && code == STILL_ACTIVE
    }
}

// ───── журнал заглушённого ─────
//
// Windows запоминает mute приложения и динамиков. Если AudioHub упадёт или его
// закроют через диспетчер задач, пока он глушит, звук на компьютере так и останется
// выключенным. Поэтому всё, что мы заглушили (и что не было заглушено до нас),
// записывается в файл, а `undo_leftover_mutes` при следующем запуске возвращает звук.

fn journal_path() -> std::path::PathBuf {
    crate::settings::dir().join("muted.txt")
}

static JOURNAL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn journal_edit(f: impl FnOnce(&mut Vec<String>)) {
    let _g = JOURNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let p = journal_path();
    let mut lines: Vec<String> =
        std::fs::read_to_string(&p).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(String::from).collect();
    f(&mut lines);
    if lines.is_empty() {
        let _ = std::fs::remove_file(&p);
    } else {
        let _ = std::fs::create_dir_all(crate::settings::dir());
        let _ = std::fs::write(&p, lines.join("\n") + "\n");
    }
}

fn journal_add(entry: &str) {
    journal_edit(|l| l.push(entry.to_string()));
}

fn journal_remove(entry: &str) {
    journal_edit(|l| {
        if let Some(i) = l.iter().position(|x| x == entry) {
            l.remove(i);
        }
    });
}

/// Вернуть звук, который осталось заглушённым после аварийного завершения.
/// Звать при запуске, до первого маршрута. Возвращает, что было исправлено.
pub fn undo_leftover_mutes() -> Vec<String> {
    let mut entries = Vec::new();
    journal_edit(|l| entries = std::mem::take(l));
    let mut fixed = Vec::new();
    for e in entries.iter().collect::<std::collections::BTreeSet<_>>() {
        if e == "speakers" {
            let ok = default_device().ok().and_then(|d| unsafe {
                let vol: IAudioEndpointVolume = d.Activate(CLSCTX_ALL, None).ok()?;
                vol.SetMute(false, std::ptr::null()).ok()
            });
            if ok.is_some() {
                fixed.push("динамики".to_string());
            }
        } else if let Some(exe) = e.strip_prefix("app:") {
            let procs = process_table();
            let Ok(list) = sessions() else { continue };
            let mut any = false;
            for (pid, _, _, c2) in list {
                let same = procs.get(&pid).is_some_and(|(_, n)| pretty(n).eq_ignore_ascii_case(exe));
                if !same {
                    continue;
                }
                if let Ok(vol) = c2.cast::<ISimpleAudioVolume>() {
                    any |= unsafe { vol.SetMute(false, std::ptr::null()).is_ok() };
                }
            }
            if any {
                fixed.push(exe.to_string());
            } else {
                // Приложение сейчас не запущено — вернём звук, когда оно появится.
                journal_add(e);
            }
        } else if let Some(exe) = e.strip_prefix("device:") {
            let pids = pids_of_exe(exe);
            if pids.is_empty() {
                journal_add(e);
            } else {
                for pid in pids {
                    let _ = crate::devices::set_app_device(pid, None);
                }
                fixed.push(format!("{exe} (устройство вывода)"));
            }
        }
    }
    fixed
}

/// Глушит звук приложения на этом компьютере; `restore` (и Drop) возвращает как было.
pub struct AppMute {
    root: u32,
    muted: Vec<(u32, ISimpleAudioVolume, bool)>, // PID, сессия, прежнее состояние
    journaled: Option<String>,
    /// Состояние приложения до нас. Сессии одного приложения делят общий mute: новая
    /// сессия, открытая, пока мы глушим, уже заглушена — её «прежнее» брать отсюда.
    original: Option<bool>,
}

impl AppMute {
    pub fn new(root: u32) -> Self {
        Self { root, muted: Vec::new(), journaled: None, original: None }
    }

    /// Глушит все сессии дерева процессов, которые ещё не заглушены (новые вкладки
    /// заводят новые сессии — звать периодически). Возвращает число новых.
    pub fn refresh(&mut self) -> usize {
        let procs = process_table();
        let tree = descendants(self.root, &procs);
        let Ok(list) = sessions() else { return 0 };
        let mut added = 0;
        for (pid, _, _, c2) in list {
            if !tree.contains(&pid) {
                continue;
            }
            let Ok(vol) = c2.cast::<ISimpleAudioVolume>() else { continue };
            if self.muted.iter().any(|(_, v, _)| v == &vol) {
                continue;
            }
            unsafe {
                let was = match self.original {
                    Some(w) => w,
                    None => vol.GetMute().map(|b| b.as_bool()).unwrap_or(false),
                };
                self.original = Some(was);
                if !was && self.journaled.is_none() {
                    if let Some((_, n)) = procs.get(&self.root) {
                        let entry = format!("app:{}", pretty(n));
                        journal_add(&entry); // до SetMute: упадём между ними — звук всё равно вернётся
                        self.journaled = Some(entry);
                    }
                }
                if vol.SetMute(true, std::ptr::null()).is_ok() {
                    self.muted.push((pid, vol, was));
                    added += 1;
                }
            }
        }
        added
    }

    pub fn restore(&mut self) {
        for (_, vol, was) in self.muted.drain(..) {
            unsafe {
                let _ = vol.SetMute(was, std::ptr::null());
            }
        }
        if let Some(e) = self.journaled.take() {
            journal_remove(&e);
        }
    }
}

impl Drop for AppMute {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Глушит динамики компьютера (default-устройство) и возвращает прежнее при остановке.
pub struct SpeakerMute {
    vol: Option<(IAudioEndpointVolume, bool)>,
}

impl SpeakerMute {
    pub fn mute() -> Result<Self, String> {
        let device = default_device()?;
        unsafe {
            let vol: IAudioEndpointVolume =
                device.Activate(CLSCTX_ALL, None).map_err(|e| format!("endpoint volume: {e}"))?;
            let was = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            if !was {
                journal_add("speakers");
            }
            if let Err(e) = vol.SetMute(true, std::ptr::null()) {
                if !was {
                    journal_remove("speakers");
                }
                return Err(format!("mute: {e}"));
            }
            Ok(Self { vol: Some((vol, was)) })
        }
    }

    /// Были ли динамики заглушены ещё до нас.
    pub fn was_muted(&self) -> bool {
        self.vol.as_ref().map(|(_, was)| *was).unwrap_or(false)
    }

    pub fn restore(&mut self) {
        if let Some((vol, was)) = self.vol.take() {
            unsafe {
                let _ = vol.SetMute(was, std::ptr::null());
            }
            if !was {
                journal_remove("speakers");
            }
        }
    }
}

impl Drop for SpeakerMute {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(rows: &[(u32, u32, &str)]) -> ProcTable {
        rows.iter().map(|&(p, parent, n)| (p, (parent, n.to_string()))).collect()
    }

    #[test]
    fn helpers_group_under_their_root() {
        let t = table(&[
            (1, 0, "explorer.exe"),
            (10, 1, "msedge.exe"),
            (11, 10, "msedge.exe"),
            (12, 11, "msedge.exe"),
            (20, 1, "Traydio.exe"),
        ]);
        assert_eq!(group_root(12, &t), 10);
        assert_eq!(group_root(10, &t), 10); // родитель explorer — другое имя
        assert_eq!(group_root(20, &t), 20);
        assert_eq!(group_root(99, &t), 99); // неизвестный PID — сам себе корень
        assert_eq!(descendants(10, &t), HashSet::from([10, 11, 12]));
    }

    #[test]
    fn parent_cycles_do_not_hang() {
        // PID переиспользуются: родитель может «оказаться» потомком.
        let t = table(&[(5, 6, "a.exe"), (6, 5, "a.exe")]);
        let r = group_root(5, &t);
        assert!(r == 5 || r == 6);
    }

    #[test]
    fn find_prefers_exact_then_partial_and_pid() {
        let apps = vec![
            App { name: "msedge".into(), exe: "msedge".into(), pid: 10, pids: vec![10, 12], active: true },
            App { name: "Traydio".into(), exe: "Trdo".into(), pid: 20, pids: vec![20], active: true },
            App { name: "Traydio Helper".into(), exe: "TrdoHelper".into(), pid: 30, pids: vec![30], active: false },
        ];
        assert_eq!(find_app(&apps, "traydio").unwrap().pid, 20);
        assert_eq!(find_app(&apps, "trdo.exe").unwrap().pid, 20); // по имени exe
        assert_eq!(find_app(&apps, "helper").unwrap().pid, 30);
        assert_eq!(find_app(&apps, "edge").unwrap().pid, 10);
        assert_eq!(find_app(&apps, "12").unwrap().pid, 10);
        assert!(find_app(&apps, "spotify").is_none());
    }

    #[test]
    fn list_does_not_panic() {
        let _ = list_apps();
    }
}
