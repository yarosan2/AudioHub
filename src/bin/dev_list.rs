//! Временная диагностика: список устройств вывода и их состояние.
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoInitializeEx, CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

fn main() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(e) => { eprintln!("enumerator: {e}"); std::process::exit(1); }
            };
        for (name, role) in [
            ("eConsole", eConsole),
            ("eMultimedia", eMultimedia),
            ("eCommunications", eCommunications),
        ] {
            println!("render / {name}:");
            list(&enumerator, eRender, role);
        }
        match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            Ok(dev) => {
                println!("default render(console): OK");
                let client: IAudioClient = match dev.Activate(CLSCTX_ALL, None) {
                    Ok(c) => c,
                    Err(e) => { println!("  activate: {e}"); return; }
                };
                let fmt_ptr = match client.GetMixFormat() {
                    Ok(p) => p,
                    Err(e) => { println!("  mix format: {e}"); return; }
                };
                // 24 raw bytes, then interpret as WAVEFORMATEX via read_unaligned.
                let base = fmt_ptr as *const u8;
                let mut raw = [0u8; 24];
                std::ptr::copy_nonoverlapping(base, raw.as_mut_ptr(), 24);
                let rate = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
                let avg = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
                let mut hex = String::new();
                for byte in raw { hex.push_str(&format!("{:02x} ", byte)); }
                println!("  mix: {} Hz, {} ch, avg {} B/s", rate, raw[2], avg);
                let session: IAudioSessionManager2 = match client.GetService() {
                    Ok(s) => s,
                    Err(e) => { println!("  session manager: {e}"); return; }
                };
                let enum_: IAudioSessionEnumerator = match session.GetSessionEnumerator() {
                    Ok(s) => s,
                    Err(e) => { println!("  session enum: {e}"); return; }
                };
                let count = enum_.GetCount().unwrap_or(0);
                for i in 0..count {
                    let ctrl = enum_.GetSession(i);
                    let state = match ctrl { Ok(c) => unsafe { c.GetState().ok() }, Err(_) => None };
                    println!("  session {i}: state {:?}", state.map(|s| s.0));
                }
                let _ = CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
            }
            Err(e) => println!("default render(console): {e}"),
        }
    }
}

unsafe fn list(enum_: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) {
    let coll = match enum_.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
        Ok(c) => c,
        Err(e) => { println!("  enumerate: {e}"); return; }
    };
    let count = match coll.GetCount() { Ok(n) => n, Err(e) => { println!("  count: {e}"); return; } };
    for i in 0..count {
        let dev = match coll.Item(i) { Ok(d) => d, Err(e) => { println!("  item {i}: {e}"); continue; } };
        let id = match dev.GetId() {
            Ok(s) => s.to_string().map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        }
        .unwrap_or_else(|e| format!("<err {e}>"));
        let state = match dev.GetState() { Ok(s) => format!("{:?}", s), Err(_) => String::from("?") };
        println!("  [{state}] {id}");
    }
}