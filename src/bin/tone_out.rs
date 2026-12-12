//! Временная утилита: непрерывный тон 440 Гц в default output на N секунд.
//! Нужен как честный тестовый источник звука (Beep рывками, SoundPlayer не играет).
use std::time::Duration;

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

const FREQ: f32 = 440.0;
const AMP: f32 = 0.2;

fn main() {
    let secs: f64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(10.0);
    if let Err(msg) = play(secs) {
        eprintln!("tone_out: {msg}");
        std::process::exit(1);
    }
}

fn play(secs: f64) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("enumerator: {e}"))?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .map_err(|e| format!("default endpoint: {e}"))?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("activate: {e}"))?;
        let fmt_ptr = client.GetMixFormat().map_err(|e| format!("mix format: {e}"))?;
        let fmt = &*fmt_ptr;
        let rate = fmt.nSamplesPerSec;
        let channels = fmt.nChannels as usize;
        let align = fmt.nBlockAlign as usize;
        let bits = fmt.wBitsPerSample as usize;
        let float32 = bits == 32;
        let step = if float32 { 4 } else { 2 };

        // 10 мс на блок; движок сам решит размер буфера.
        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_NOPERSIST,
            100_000, // 10 мс в 100-нс
            0,
            fmt_ptr,
            None,
        );
        let _ = CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
        if let Err(e) = init {
            return Err(format!("initialize: {e}"));
        }
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("render client: {e}"))?;
        client.Start().map_err(|e| format!("start: {e}"))?;

        let buf_frames = client.GetBufferSize().map_err(|e| format!("buffer size: {e}"))?;
        let chunk = (rate / 100).max(1); // 10 мс кадров
        let total = (rate as f64 * secs) as usize;
        let mut written = 0usize;
        let mut phase = 0f32;
        let dphase = 2.0 * std::f32::consts::PI * FREQ / rate as f32;

        while written < total {
            let padding = client.GetCurrentPadding().map_err(|e| format!("padding: {e}"))?;
            let space = buf_frames.saturating_sub(padding);
            if space == 0 {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let n = (chunk as usize).min(space as usize).min(total - written) as u32;
            let data = render.GetBuffer(n).map_err(|e| format!("get buffer: {e}"))?;
            let slice = std::slice::from_raw_parts_mut(data, n as usize * align);
            for f in 0..n as usize {
                let s = phase.sin() * AMP;
                phase += dphase;
                let base = f * align;
                for c in 0..channels {
                    let off = base + c * step;
                    if float32 {
                        if off + 4 <= slice.len() {
                            let bytes = (s).to_le_bytes();
                            slice[off..off + 4].copy_from_slice(&bytes);
                        }
                    } else if off + 2 <= slice.len() {
                        let v = (s * 32767.0).round() as i16;
                        slice[off..off + 2].copy_from_slice(&v.to_le_bytes());
                    }
                }
            }
            render.ReleaseBuffer(n, 0).map_err(|e| format!("release: {e}"))?;
            written += n as usize;
        }
        client.Stop().ok();
        Ok(())
    }
}