//! Временная диагностика: сколько звука реально даёт захват.
//! busy-режим (без сна) показывает потолок захвата; sleep-режим — как его видит потребитель.
use std::time::Instant;

fn run(sleep: Duration_ms, secs: u64) -> (u64, u64) {
    let capture = audiohub_win::capture::SystemCapture::start().expect("capture");
    let mut blocks = 0u64;
    let mut frames = 0u64;
    let deadline = Instant::now() + std::time::Duration::from_secs(secs);
    while Instant::now() < deadline {
        if let Some(b) = capture.next_samples() {
            blocks += 1;
            frames += (b.len() / 2) as u64;
        } else if sleep > 0 {
            std::thread::sleep(std::time::Duration::from_millis(sleep));
        }
    }
    (blocks, frames)
}

type Duration_ms = u64;

fn main() {
    let secs: u64 = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let mode = std::env::args().nth(2).unwrap_or_else(|| "busy".into());
    let sleep = if mode == "sleep4" { 4 } else { 0 };
    let (blocks, frames) = run(sleep, secs);
    println!("mode={mode} blocks={blocks} frames={frames} seconds_of_audio={:.2} (окно {} с)", frames as f64 / 48000.0, secs);
}