//! Port of AudioHub's StereoPair.swift: splits a stereo stream between two sinks
//! (left channel mono to one, right channel to the other) with a delay line that
//! holds back the side playing earlier, crossfaded retargeting, and calibration clicks.

pub const FADE_SECONDS: f32 = 0.03;
pub const SLEW_LIMIT_MS: f32 = 5.0;
pub const MAX_SLEW_PER_SAMPLE: f32 = 0.001;
const CAPACITY: usize = 48_000 * 21; // up to ~20 s of delay at 48 kHz
const MAX_BLOCK: usize = 16_384;

/// Fractional read position `delay` samples behind the write position, with linear
/// interpolation. Small changes glide (slew-limited, <=0.1% speed change); larger
/// ones crossfade from the old position to the new one.
pub struct DelayTap {
    delay: f64,
    target: f64,
    fade_from: f64,
    fade_pos: usize,
    fade_len: usize,
    pending_fade_len: usize,
    slew_limit: f64,
}

impl DelayTap {
    pub fn new() -> Self {
        Self { delay: 0.0, target: 0.0, fade_from: 0.0, fade_pos: 0, fade_len: 0, pending_fade_len: 1, slew_limit: 0.0 }
    }

    pub fn retarget(&mut self, new_delay: f64, fade_length: usize, slew_limit: f64) {
        self.target = new_delay;
        self.pending_fade_len = fade_length;
        self.slew_limit = slew_limit;
    }

    fn start_fade(&mut self, length: usize) {
        self.fade_from = self.delay;
        self.delay = self.target;
        self.fade_pos = 0;
        self.fade_len = length;
    }

    fn read(line: &[f32], write: usize, delay: f64) -> f32 {
        let x = write as f64 - delay;
        let base = x.floor();
        let f = (x - base) as f32;
        let i = ((base as i64).rem_euclid(CAPACITY as i64)) as usize;
        if f == 0.0 { return line[i]; }
        let j = (i + 1) % CAPACITY;
        line[i] * (1.0 - f) + line[j] * f
    }

    pub fn next(&mut self, line: &[f32], write: usize) -> f32 {
        if self.fade_len == 0 && self.delay != self.target {
            let diff = self.target - self.delay;
            if diff.abs() > self.slew_limit {
                self.start_fade(self.pending_fade_len);
            } else {
                self.delay += diff.clamp(-MAX_SLEW_PER_SAMPLE as f64, MAX_SLEW_PER_SAMPLE as f64);
            }
        }
        let current = Self::read(line, write, self.delay);
        if self.fade_len == 0 { return current; }
        let old = Self::read(line, write, self.fade_from);
        let t = self.fade_pos as f32 / self.fade_len as f32;
        self.fade_pos += 1;
        if self.fade_pos >= self.fade_len { self.fade_len = 0; }
        old * (1.0 - t) + current * t
    }
}

/// Splits stereo input into mono-left and mono-right outputs with independent delay.
pub struct StereoSplit {
    line_l: Vec<f32>,
    line_r: Vec<f32>,
    out_l: Vec<f32>,
    out_r: Vec<f32>,
    write: usize,
    click_pos: u64,
    tap_l: DelayTap,
    tap_r: DelayTap,
    pub delay_ms: f32,
    pub correction_ms: f32,
    pub clicks: bool,
}

impl StereoSplit {
    pub fn new() -> Self {
        Self {
            line_l: vec![0.0; CAPACITY],
            line_r: vec![0.0; CAPACITY],
            out_l: vec![0.0; MAX_BLOCK * 2],
            out_r: vec![0.0; MAX_BLOCK * 2],
            write: 0, click_pos: 0,
            tap_l: DelayTap::new(), tap_r: DelayTap::new(),
            delay_ms: 0.0, correction_ms: 0.0, clicks: false,
        }
    }

    /// Consume one block of interleaved stereo; returns (left_mono, right_mono).
    pub fn consume(&mut self, stereo: &[f32], sample_rate: f64) -> (&[f32], &[f32]) {
        let n = (stereo.len() / 2).min(MAX_BLOCK);
        let rate = sample_rate as usize;
        let ms = self.delay_ms as f64 + self.correction_ms as f64;
        let delay = (ms.abs() / 1000.0 * sample_rate).min((CAPACITY - MAX_BLOCK - 2) as f64);
        let slew_l = if ms < 0.0 { delay } else { 0.0 };
        let slew_r = if ms > 0.0 { delay } else { 0.0 };
        let fade_len = ((FADE_SECONDS * sample_rate as f32) as usize).max(1);
        let slew = SLEW_LIMIT_MS as f64 / 1000.0 * sample_rate;
        self.tap_l.retarget(slew_l, fade_len, slew);
        self.tap_r.retarget(slew_r, fade_len, slew);

        let click_len = rate / 250;              // 4 ms burst
        let half_period = (rate / 2_000).max(1); // ~1 kHz square wave
        for f in 0..n {
            let mut l = stereo[2 * f];
            let mut r = stereo[2 * f + 1];
            if self.clicks {
                let p = self.click_pos % rate as u64;
                let is_marker = (self.click_pos / rate as u64) % 10 == 0;
                let len = if is_marker { rate as u64 * 3 / 10 } else { click_len as u64 };
                let c: f32 = if p < len { if (p / half_period as u64) % 2 == 0 { 0.5 } else { -0.5 } } else { 0.0 };
                l = c; r = c;
                self.click_pos += 1;
            }
            self.line_l[self.write] = l;
            self.line_r[self.write] = r;
            let vl = self.tap_l.next(&self.line_l, self.write);
            let vr = self.tap_r.next(&self.line_r, self.write);
            self.out_l[2 * f] = vl; self.out_l[2 * f + 1] = vl;
            self.out_r[2 * f] = vr; self.out_r[2 * f + 1] = vr;
            self.write = (self.write + 1) % CAPACITY;
        }
        (&self.out_l[..2 * n], &self.out_r[..2 * n])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_delay_passes_through() {
        let mut s = StereoSplit::new();
        let input: Vec<f32> = (0..200).map(|i| i as f32 / 200.0).collect();
        let (l, r) = s.consume(&input, 48_000.0);
        assert_eq!(l[0], input[0]);
        assert_eq!(r[0], input[1]);
        assert_eq!(l[1], l[0]); // mono
    }

    /// With a positive delay the right side is held back. The first few samples fade
    /// in from the undelayed position, so check that the right side arrives later
    /// than the left side rather than expecting an exact zero at sample 0.
    #[test]
    fn positive_delay_holds_right() {
        let mut s = StereoSplit::new();
        s.delay_ms = 100.0; // ~4800 samples at 48 kHz
        // Feed enough silence-then-tone so we can see the right side arrive late.
        let mut input = vec![0.0f32; 4800 * 2]; // silence first
        input.extend(vec![1.0f32; 200 * 2]);    // then a tone
        let (l, r) = s.consume(&input, 48_000.0);
        // Left (no delay) sees the tone immediately; right (100 ms delay) has not
        // reached it yet at the same output index.
        let tone_start_l = l.windows(2).position(|w| w[0] != 0.0).unwrap();
        let tone_start_r = r.windows(2).position(|w| w[0] != 0.0);
        assert!(tone_start_r.is_none() || tone_start_r.unwrap() > tone_start_l,
            "right should lag behind left: l={} r={:?}", tone_start_l, tone_start_r);
    }

    #[test]
    fn clicks_replace_audio() {
        let mut s = StereoSplit::new();
        s.clicks = true;
        let input = vec![1.0; 48_000 * 2];
        let (l, _) = s.consume(&input, 48_000.0);
        assert!(l.iter().any(|&v| v != 0.0));
        assert!(l.iter().any(|&v| v == 0.0));
    }
}