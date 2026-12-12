//! Захват системного микса (WASAPI loopback) с default output-устройства.
//! Порт системной стороны CoreAudioSupport.swift.
//!
//! Поток захвата открывает default render endpoint в shared-режиме с флагом
//! AUDCLNT_STREAMFLAGS_LOOPBACK и читает пакеты опросом (event-driven для
//! loopback ненадёжен между версиями Windows). Mix-формат устройства (обычно
//! float32 стерео 48 кГц) конвертируется в чередующиеся стерео f32 [-1, 1] и
//! уходит через ограниченный канал; если потребитель отстал — новые пакеты
//! отбрасываются (глитч лучше затора).
//!
//! ВАЖНО: loopback снимает микс, но не перенаправляет его — звук continued
//! играть на колонках ПК. Для стереопары это нормально: мы хотим слышать.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded};

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};

pub const POLL: Duration = Duration::from_millis(10);
pub const BUFFER_HNS: i64 = 2_000_000; // 200 мс в единицах 100 нс

pub enum Event {
    Format(f64, usize),
    Samples(Vec<f32>),
    Failed(String),
}

/// Захватчик системного звука. Один поток захвата, один потребитель.
pub struct SystemCapture {
    stop: Arc<AtomicBool>,
    rx: Receiver<Event>,
    rate: f64,
    handle: Option<JoinHandle<()>>,
}

impl SystemCapture {
    /// Запускает захват default output-устройства. Частота берётся из mix-формата
    /// устройства. Ошибки (нет устройств, COM) — Err.
    pub fn start() -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = bounded::<Event>(8);
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || capture_loop(stop_thread, tx));
        match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Event::Format(rate, _channels)) => Ok(Self {
                stop,
                rx,
                rate,
                handle: Some(handle),
            }),
            Ok(Event::Failed(msg)) => {
                let _ = handle.join();
                Err(msg)
            }
            _ => {
                let _ = handle.join();
                Err("capture thread did not report in time".into())
            }
        }
    }

    /// Частота дискретизации захвата (герцы).
    pub fn sample_rate(&self) -> f64 {
        self.rate
    }

    /// Следующий блок чередующихся стерео-сэмплов [-1, 1] или None, если сейчас
    /// ничего нет. Потребитель должен забирать регулярно.
    pub fn next_samples(&self) -> Option<Vec<f32>> {
        // По одному блоку за вызов: если в очереди их несколько, остальные
        // заберутся следующими вызовами (раньше здесь оставался только последний —
        // предыдущие блоки молча терялись).
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                Event::Samples(s) => return Some(s),
                Event::Failed(msg) => eprintln!("capture failed: {msg}"),
                Event::Format(..) => {}
            }
        }
        None
    }

    /// Останавливает захват и ждёт потока. Можно вызывать повторно.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for SystemCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture_loop(stop: Arc<AtomicBool>, tx: Sender<Event>) {
    // COM и все объекты живут в этом потоке до конца.
    match run_capture(stop, tx.clone()) {
        Ok(()) => {}
        Err(msg) => {
            let _ = tx.send(Event::Failed(msg));
        }
    }
}

fn run_capture(stop: Arc<AtomicBool>, tx: Sender<Event>) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(e) => return Err(format!("device enumerator: {e}")),
            };
        let device = match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
            Ok(d) => d,
            Err(e) => return Err(format!("no default output device: {e}")),
        };
        let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(e) => return Err(format!("audio client: {e}")),
        };
        let fmt_ptr = match client.GetMixFormat() {
            Ok(p) => p,
            Err(e) => return Err(format!("mix format: {e}")),
        };
        let fmt = &*fmt_ptr;
        let rate = fmt.nSamplesPerSec as f64;
        let channels = fmt.nChannels as usize;
        let block_align = fmt.nBlockAlign as usize;
        let bits = fmt.wBitsPerSample as usize;
        // Mix-формат loopback почти всегда float32; PCM16 — редкий случай.
        let kind = if bits == 32 {
            SampleKind::Float32
        } else if bits == 16 {
            SampleKind::Pcm16
        } else {
            let _ = CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
            return Err(format!("unsupported mix format: {bits} bits"));
        };
        if channels == 0 || rate <= 0.0 {
            let _ = CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
            return Err("mix format has no channels/rate".into());
        }
        let init = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            BUFFER_HNS,
            0,
            fmt_ptr,
            None,
        );
        let _ = CoTaskMemFree(Some(fmt_ptr as *const std::ffi::c_void));
        if let Err(e) = init {
            return Err(format!("initialize loopback: {e}"));
        }
        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(c) => c,
            Err(e) => return Err(format!("capture service: {e}")),
        };
        if let Err(e) = client.Start() {
            return Err(format!("start capture: {e}"));
        }
        let _ = tx.send(Event::Format(rate, channels));

        // Temporary diagnostics: AUDIOHUB_CAP_DEBUG=1 prints stats on stop.
        let dbg = std::env::var("AUDIOHUB_CAP_DEBUG").is_ok();
        let mut n_packets = 0u64;
        let mut n_frames = 0u64;
        let mut n_silent = 0u64;
        let mut n_drops = 0u64;
        let mut n_empty = 0u64;
        let mut pattern = String::new();
        let mut peak = 0f32;

        while !stop.load(Ordering::Relaxed) {
            let packet = match capture.GetNextPacketSize() {
                Ok(p) => p,
                Err(e) => {
                    let _ = client.Stop();
                    return Err(format!("packet size: {e}"));
                }
            };
            if packet == 0 {
                n_empty += 1;
                thread::sleep(POLL);
                continue;
            }
            n_packets += 1;
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut buf_flags = 0u32;
            match capture.GetBuffer(&mut data, &mut frames, &mut buf_flags, None, None) {
                Ok(()) => {}
                Err(e) => {
                    let _ = client.Stop();
                    return Err(format!("get buffer: {e}"));
                }
            }
            n_frames += frames as u64;
            let silent = (buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
            if silent {
                n_silent += 1;
                if pattern.len() < 300 { pattern.push('S'); }
            } else if pattern.len() < 300 {
                pattern.push('.');
            }
            if frames > 0 && !data.is_null() && !silent {
                let byte_len = frames as usize * block_align;
                let raw = std::slice::from_raw_parts(data as *const u8, byte_len);
                let stereo = to_stereo(raw, frames as usize, channels, block_align, kind);
                for v in &stereo {
                    let a = v.abs();
                    if a > peak {
                        peak = a;
                    }
                }
                if tx.try_send(Event::Samples(stereo)).is_err() { n_drops += 1; } // отстал — отбросим
            }
            let _ = capture.ReleaseBuffer(frames);
        }
        let _ = client.Stop();
        if dbg {
            eprintln!(
                "capture stats: packets={n_packets} frames={n_frames} secs={:.2} silent={n_silent} drops={n_drops} empty_polls={n_empty} peak={peak:.3}",
                n_frames as f64 / rate
            );
            eprintln!("pattern: {pattern}");
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum SampleKind {
    Float32,
    Pcm16,
}

/// Разворачивает interleaved-кадры в стерео f32 [-1, 1]. Если каналов больше
/// двух — берём первые два; если один — дублируем.
pub fn to_stereo(raw: &[u8], frames: usize, channels: usize, block_align: usize, kind: SampleKind) -> Vec<f32> {
    let mut out = Vec::with_capacity(frames * 2);
    let step = bytes_per(kind);
    for f in 0..frames {
        let base = f * block_align;
        let l = read_sample(raw, base, kind);
        let r = if channels >= 2 {
            read_sample(raw, base + step, kind)
        } else {
            l
        };
        out.push(l.clamp(-1.0, 1.0));
        out.push(r.clamp(-1.0, 1.0));
    }
    out
}

pub fn bytes_per(kind: SampleKind) -> usize {
    match kind {
        SampleKind::Float32 => 4,
        SampleKind::Pcm16 => 2,
    }
}

pub fn read_sample(raw: &[u8], off: usize, kind: SampleKind) -> f32 {
    match kind {
        SampleKind::Float32 => {
            if off + 4 > raw.len() {
                return 0.0;
            }
            f32::from_le_bytes([raw[off], raw[off + 1], raw[off + 2], raw[off + 3]])
        }
        SampleKind::Pcm16 => {
            if off + 2 > raw.len() {
                return 0.0;
            }
            i16::from_le_bytes([raw[off], raw[off + 1]]) as f32 / 32768.0
        }
    }
}