//! Захват звука одного приложения (process loopback, Windows 10 2004+).
//!
//! ActivateAudioInterfaceAsync открывает виртуальное устройство
//! VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK для дерева процессов с заданным PID
//! (браузер со всеми вкладками-помощниками — одно дерево). Результат приходит в
//! completion handler; handler сделан штатным `#[implement]` windows-rs — он сам
//! даёт подсчёт ссылок, QueryInterface и IAgileObject, который нужен
//! ActivateAudioInterfaceAsync (вызов приходит из чужого потока).
//!
//! У виртуального устройства нет mix-формата (GetMixFormat не реализован), формат
//! задаём сами: float32 48 кГц стерео, движок конвертирует (AUTOCONVERTPCM).
//! Если float не приняли — PCM16. Наружу — тот же интерфейс, что у SystemCapture.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{bounded, Receiver, Sender};

use windows::core::{implement, IUnknown, Interface, Ref, HRESULT};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, BLOB, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

use crate::capture::{to_stereo, Event, SampleKind};

pub const CAPTURE_RATE: u32 = 48_000;
const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(5);
const BUFFER_HNS: i64 = 2_000_000; // 200 мс
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Результат активации: ждёт поток захвата, пишет handler.
type Slot = Arc<(Mutex<Option<windows::core::Result<IAudioClient>>>, Condvar)>;

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    slot: Slot,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        operation: Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let result = (|| unsafe {
            let op = operation.ok()?;
            let mut hr = HRESULT(0);
            let mut unk: Option<IUnknown> = None;
            op.GetActivateResult(&mut hr, &mut unk)?;
            hr.ok()?;
            unk.ok_or_else(|| windows::core::Error::from(HRESULT(0x80004003u32 as i32)))? // E_POINTER
                .cast::<IAudioClient>()
        })();
        let (lock, cv) = &*self.slot;
        *lock.lock().unwrap() = Some(result);
        cv.notify_all();
        Ok(())
    }
}

/// Захватчик звука одного приложения. Один поток захвата, один потребитель.
pub struct ProcessCapture {
    stop: Arc<AtomicBool>,
    rx: Receiver<Event>,
    rate: f64,
    handle: Option<JoinHandle<()>>,
}

impl ProcessCapture {
    /// Начинает захват дерева процессов `pid`. Ошибка — если Windows отказала
    /// (старая версия, процесс исчез, формат не принят).
    pub fn start(pid: u32) -> Result<Self, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = bounded::<Event>(16);
        let stop_thread = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            if let Err(msg) = run(&stop_thread, &tx, pid) {
                let _ = tx.send(Event::Failed(msg));
            }
        });
        match rx.recv_timeout(ACTIVATE_TIMEOUT + Duration::from_secs(2)) {
            Ok(Event::Format(rate, _)) => Ok(Self { stop, rx, rate, handle: Some(handle) }),
            Ok(Event::Failed(msg)) => {
                let _ = handle.join();
                Err(msg)
            }
            _ => {
                stop.store(true, Ordering::Relaxed);
                Err("захват приложения не ответил вовремя".into())
            }
        }
    }

    pub fn sample_rate(&self) -> f64 {
        self.rate
    }

    /// Следующий блок чередующихся стерео-сэмплов [-1, 1] или None.
    pub fn next_samples(&self) -> Option<Vec<f32>> {
        match self.rx.try_recv() {
            Ok(Event::Samples(s)) => Some(s),
            Ok(Event::Failed(msg)) => {
                eprintln!("захват приложения остановился: {msg}");
                None
            }
            _ => None,
        }
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for ProcessCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

fn wave_format(float: bool) -> WAVEFORMATEX {
    let bits: u16 = if float { 32 } else { 16 };
    let block = 2 * bits / 8;
    WAVEFORMATEX {
        wFormatTag: if float { WAVE_FORMAT_IEEE_FLOAT } else { WAVE_FORMAT_PCM },
        nChannels: 2,
        nSamplesPerSec: CAPTURE_RATE,
        nAvgBytesPerSec: CAPTURE_RATE * block as u32,
        nBlockAlign: block,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Активирует IAudioClient process loopback для дерева процессов `pid`.
fn activate(pid: u32) -> Result<IAudioClient, String> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        ..Default::default()
    };
    params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
        TargetProcessId: pid,
        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    };
    // PROPVARIANT(VT_BLOB) указывает на params на стеке; Windows копирует
    // параметры внутри вызова. PropVariantClear не вызываем — blob не наш.
    let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    unsafe {
        let inner = &mut prop.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &mut params as *mut _ as *mut u8,
        };
    }
    let slot: Slot = Arc::new((Mutex::new(None), Condvar::new()));
    let handler: IActivateAudioInterfaceCompletionHandler =
        ActivationHandler { slot: Arc::clone(&slot) }.into();
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*prop as *const PROPVARIANT),
            &handler,
        )
    }
    .map_err(|e| format!("ActivateAudioInterfaceAsync: {e}"))?;

    let (lock, cv) = &*slot;
    let guard = lock.lock().unwrap();
    let (mut guard, timeout) = cv
        .wait_timeout_while(guard, ACTIVATE_TIMEOUT, |r| r.is_none())
        .unwrap();
    if timeout.timed_out() {
        return Err("Windows не активировала захват приложения за 5 с".into());
    }
    guard
        .take()
        .unwrap()
        .map_err(|e| format!("активация захвата приложения: {e}"))
}

fn run(stop: &AtomicBool, tx: &Sender<Event>, pid: u32) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    // Сначала float, потом PCM16. Клиент после неудачного Initialize
    // переиспользовать нельзя — для второй попытки активируем заново.
    let mut last_err = String::new();
    for (float, kind) in [(true, SampleKind::Float32), (false, SampleKind::Pcm16)] {
        let client = activate(pid)?;
        let fmt = wave_format(float);
        match unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, BUFFER_HNS, 0, &fmt, None) } {
            Ok(()) => return capture_loop(stop, tx, client, kind, fmt),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("формат захвата приложения не принят: {last_err}"))
}

fn capture_loop(
    stop: &AtomicBool,
    tx: &Sender<Event>,
    client: IAudioClient,
    kind: SampleKind,
    fmt: WAVEFORMATEX,
) -> Result<(), String> {
    unsafe {
        let event: HANDLE = CreateEventW(None, false, false, None).map_err(|e| format!("event: {e}"))?;
        let result = (|| {
            client.SetEventHandle(event).map_err(|e| format!("event handle: {e}"))?;
            let capture: IAudioCaptureClient = client.GetService().map_err(|e| format!("capture service: {e}"))?;
            client.Start().map_err(|e| format!("start: {e}"))?;
            let _ = tx.send(Event::Format(fmt.nSamplesPerSec as f64, fmt.nChannels as usize));
            let block_align = fmt.nBlockAlign as usize;
            let channels = fmt.nChannels as usize;
            while !stop.load(Ordering::Relaxed) {
                if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                    continue;
                }
                loop {
                    let packet = capture.GetNextPacketSize().map_err(|e| format!("packet size: {e}"))?;
                    if packet == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut buf_flags = 0u32;
                    capture
                        .GetBuffer(&mut data, &mut frames, &mut buf_flags, None, None)
                        .map_err(|e| format!("get buffer: {e}"))?;
                    let silent = buf_flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                    let block = if frames == 0 {
                        Vec::new()
                    } else if silent || data.is_null() {
                        vec![0f32; frames as usize * 2]
                    } else {
                        let raw = std::slice::from_raw_parts(data, frames as usize * block_align);
                        to_stereo(raw, frames as usize, channels, block_align, kind)
                    };
                    let _ = capture.ReleaseBuffer(frames);
                    if !block.is_empty() {
                        let _ = tx.try_send(Event::Samples(block)); // отстал потребитель — отбросим
                    }
                }
            }
            let _ = client.Stop();
            Ok(())
        })();
        let _ = CloseHandle(event);
        result
    }
}
