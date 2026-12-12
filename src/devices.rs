//! Устройства вывода и «устройство вывода для приложения».
//!
//! Чтобы приложение звучало только в колонках, его выводят на устройство, которое
//! никто не слушает (как EarTrumpet и «Параметры → Звук → Громкость приложений»).
//! Process loopback забирает звук приложения на любом устройстве, а динамики
//! компьютера и остальные приложения остаются как были.
//!
//! Назначение устройства приложению — недокументированный, но давно стабильный
//! интерфейс Windows.Media.Internal.AudioPolicyConfig (его же используют EarTrumpet
//! и SoundVolumeView). Windows запоминает выбор для приложения, поэтому возврат к
//! «по умолчанию» записывается в журнал (apps.rs) — на случай аварийного выхода.

use std::collections::HashSet;
use std::ffi::c_void;

use windows::core::{GUID, HRESULT, HSTRING, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};

#[derive(Clone, Debug)]
pub struct Device {
    /// Короткий id MMDevice: «{0.0.0.00000000}.{guid}».
    pub id: String,
    pub name: String,
    /// DEVICE_STATE_*: 1 активно, 2 отключено, 4 нет в системе, 8 не подключено (гнездо пустое).
    pub state: u32,
    pub default: bool,
}

impl Device {
    pub fn state_name(&self) -> &'static str {
        match self.state {
            1 => "активно",
            2 => "отключено",
            4 => "нет в системе",
            8 => "не подключено",
            _ => "?",
        }
    }

    /// Виртуальный кабель: его выход — чей-то микрофон, туда звук приложения не отправляем.
    pub fn is_virtual_cable(&self) -> bool {
        let n = self.name.to_lowercase();
        n.contains("cable") || n.contains("vb-audio") || n.contains("voicemeeter")
    }

    /// Годится как «заглушка» для звука приложения.
    pub fn usable_as_sink(&self) -> bool {
        self.state == 1 && !self.default && !self.is_virtual_cable()
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    crate::apps::com_init();
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| format!("device enumerator: {e}")) }
}

fn pwstr(p: PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Все устройства вывода (в любом состоянии).
pub fn render_devices() -> Result<Vec<Device>, String> {
    let en = enumerator()?;
    unsafe {
        let default_id = en.GetDefaultAudioEndpoint(eRender, eConsole).ok().and_then(|d| d.GetId().ok()).map(pwstr);
        let list = en
            .EnumAudioEndpoints(eRender, DEVICE_STATE(0xF))
            .map_err(|e| format!("EnumAudioEndpoints: {e}"))?;
        let mut out = Vec::new();
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(d) = list.Item(i) else { continue };
            let id = d.GetId().map(pwstr).unwrap_or_default();
            let state = d.GetState().map(|s| s.0).unwrap_or(0);
            let name = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_default();
            let default = default_id.as_deref() == Some(id.as_str());
            out.push(Device { id, name, state, default });
        }
        Ok(out)
    }
}

/// Устройства, куда можно увести звук приложения (активные, не основное, не виртуальный кабель).
pub fn sink_candidates() -> Vec<Device> {
    render_devices().unwrap_or_default().into_iter().filter(Device::usable_as_sink).collect()
}

// ───── устройство для приложения ─────

#[link(name = "combase", kind = "raw-dylib")]
extern "system" {
    fn RoGetActivationFactory(class: *mut c_void, iid: *const GUID, factory: *mut *mut c_void) -> HRESULT;
}

/// IAudioPolicyConfigFactory: Windows 10 21H2+ и Windows 11; запасной — 1803…21H1.
const IID_POLICY_NEW: GUID = GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
const IID_POLICY_OLD: GUID = GUID::from_u128(0x2a59116d_6c4f_45e0_a74f_707e3fef9258);
/// Номер SetPersistedDefaultAudioEndpoint в таблице методов: 3 IUnknown + 3 IInspectable + 19.
const SLOT_SET_PERSISTED: usize = 25;
const SLOT_RELEASE: usize = 2;

type SetPersistedFn = unsafe extern "system" fn(this: *mut c_void, pid: u32, flow: i32, role: i32, device: *mut c_void) -> HRESULT;
type ReleaseFn = unsafe extern "system" fn(this: *mut c_void) -> u32;

/// Полный id устройства в формате, который ждёт AudioPolicyConfig.
fn full_device_id(short: &str) -> String {
    format!(r"\\?\SWD#MMDEVAPI#{short}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}")
}

/// Назначить процессу устройство вывода (`None` — вернуть «по умолчанию»).
pub fn set_app_device(pid: u32, device: Option<&str>) -> Result<(), String> {
    crate::apps::com_init();
    unsafe {
        let class = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");
        let class_raw: *mut c_void = std::mem::transmute_copy(&class);
        let mut factory: *mut c_void = std::ptr::null_mut();
        let mut hr = RoGetActivationFactory(class_raw, &IID_POLICY_NEW, &mut factory);
        if hr.is_err() {
            hr = RoGetActivationFactory(class_raw, &IID_POLICY_OLD, &mut factory);
        }
        if hr.is_err() || factory.is_null() {
            return Err(format!("AudioPolicyConfig недоступен: {hr:?}"));
        }
        let vtbl = *(factory as *const *const usize);
        let set: SetPersistedFn = std::mem::transmute(*vtbl.add(SLOT_SET_PERSISTED));
        let release: ReleaseFn = std::mem::transmute(*vtbl.add(SLOT_RELEASE));

        let dev = device.map(|d| HSTRING::from(full_device_id(d)));
        let dev_raw: *mut c_void = match &dev {
            Some(h) => std::mem::transmute_copy(h),
            None => std::ptr::null_mut(),
        };
        let mut result = Ok(());
        for role in [eConsole, eMultimedia] {
            let hr = set(factory, pid, eRender.0, role.0, dev_raw);
            if hr.is_err() {
                result = Err(format!("SetPersistedDefaultAudioEndpoint(pid {pid}): {hr:?}"));
            }
        }
        release(factory);
        result
    }
}

/// Уводит звук приложения (всего дерева процессов) на устройство-«заглушку» и
/// возвращает «по умолчанию» по `restore`/Drop. `refresh` подхватывает новые процессы.
pub struct AppRedirect {
    root: u32,
    device: String,
    done: HashSet<u32>,
    journal: Option<String>,
}

impl AppRedirect {
    pub fn new(root: u32, device: &str) -> Self {
        Self { root, device: device.to_string(), done: HashSet::new(), journal: None }
    }

    /// Возвращает число процессов, переведённых сейчас; Err — если не удалось ни одного.
    pub fn refresh(&mut self) -> Result<usize, String> {
        let (pids, exe) = crate::apps::process_tree(self.root);
        if self.journal.is_none() && !exe.is_empty() {
            let e = format!("device:{exe}");
            crate::apps::journal_add_pub(&e); // до переключения: упадём — вернём при следующем запуске
            self.journal = Some(e);
        }
        let mut n = 0;
        let mut last_err = None;
        for pid in pids {
            if self.done.contains(&pid) {
                continue;
            }
            match set_app_device(pid, Some(&self.device)) {
                Ok(()) => {
                    self.done.insert(pid);
                    n += 1;
                }
                Err(e) => last_err = Some(e),
            }
        }
        match (n, self.done.is_empty(), last_err) {
            (0, true, Some(e)) => Err(e),
            _ => Ok(n),
        }
    }

    pub fn restore(&mut self) {
        for pid in self.done.drain() {
            let _ = set_app_device(pid, None);
        }
        if let Some(e) = self.journal.take() {
            crate::apps::journal_remove_pub(&e);
        }
    }
}

impl Drop for AppRedirect {
    fn drop(&mut self) {
        self.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_id_format() {
        assert_eq!(
            full_device_id("{0.0.0.00000000}.{416e74f5-ff66-4fa4-95d1-28f204689105}"),
            r"\\?\SWD#MMDEVAPI#{0.0.0.00000000}.{416e74f5-ff66-4fa4-95d1-28f204689105}#{e6327cad-dcec-4949-ae8a-991e976a79d2}"
        );
    }

    #[test]
    fn cables_are_never_sinks() {
        let d = |name: &str, state, default| Device { id: String::new(), name: name.into(), state, default };
        assert!(!d("CABLE Input (VB-Audio Virtual Cable)", 1, false).usable_as_sink());
        assert!(!d("CABLE In 16ch (VB-Audio Virtual Cable)", 1, false).usable_as_sink());
        assert!(!d("Monitor (NVIDIA High Definition Audio)", 1, true).usable_as_sink()); // основное
        assert!(!d("Speakers (Realtek(R) Audio)", 8, false).usable_as_sink()); // гнездо пустое
        assert!(d("Speakers (Realtek(R) Audio)", 1, false).usable_as_sink());
    }
}
