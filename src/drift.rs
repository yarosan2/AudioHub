//! Port of AudioHub's DriftEstimator.swift: tracks how a Chromecast's latency changes
//! over time so a stereo pair stays aligned, plus the pair offset arithmetic.

pub struct DriftEstimator {
    pub window: usize,
    pub settle: f64,
    pub deadband: f64,
    jump_window: usize,
    jump_threshold: f64,
    slope_span: f64,
    samples: Vec<f64>,
    sample_times: Vec<f64>,
    centres: Vec<(f64, f64)>,
    pub rate: f64,
    playing_since: Option<f64>,
    reference: Option<f64>,
    latency: Option<f64>,
    pub correction: f64,
}

impl DriftEstimator {
    pub fn new() -> Self {
        Self {
            window: 121, settle: 15.0, deadband: 0.001,
            jump_window: 11, jump_threshold: 0.05, slope_span: 300.0,
            samples: Vec::new(), sample_times: Vec::new(), centres: Vec::new(),
            rate: 0.0, playing_since: None, reference: None, latency: None, correction: 0.0,
        }
    }

    fn median(a: &[f64]) -> f64 {
        let mut s = a.to_vec();
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        s[s.len() / 2]
    }

    fn update(&mut self) {
        match (self.reference, self.latency) {
            (Some(reference), Some(latency)) => {
                let estimate = latency - reference;
                if (estimate - self.correction).abs() > self.deadband {
                    self.correction = estimate;
                }
            }
            _ => self.correction = 0.0,
        }
    }

    /// Feed one report. `time` is a monotonic clock in seconds.
    pub fn add(&mut self, time: f64, sent: f64, position: f64, playing: bool) {
        if !playing { self.playing_since = None; return; }
        if self.playing_since.is_none() { self.playing_since = Some(time); }
        if time - self.playing_since.unwrap() < self.settle { return; }
        self.samples.push(sent - position);
        self.sample_times.push(time);
        if self.samples.len() > self.window {
            let excess = self.samples.len() - self.window;
            self.samples.drain(..excess);
            self.sample_times.drain(..excess);
        }
        if self.samples.len() > self.jump_window * 2 {
            if let Some(latency) = self.latency {
                let tail = &self.samples[self.samples.len() - self.jump_window..];
                if (Self::median(tail) - latency).abs() > self.jump_threshold {
                    let tail_t = &self.sample_times[self.sample_times.len() - self.jump_window..];
                    self.samples = tail.to_vec();
                    self.sample_times = tail_t.to_vec();
                    self.centres.clear();
                    self.rate = 0.0;
                }
            }
        }
        if self.samples.len() < self.jump_window { return; }
        let median = Self::median(&self.samples);
        let centre = (self.sample_times[0] + *self.sample_times.last().unwrap()) / 2.0;
        self.centres.push((centre, median));
        self.centres.retain(|&(t, _)| centre - t <= self.slope_span * 3.0);
        if let Some(&(oldest_t, oldest_l)) = self.centres.first() {
            if centre - oldest_t >= self.slope_span {
                self.rate = ((median - oldest_l) / (centre - oldest_t)).clamp(-1e-4, 1e-4);
            }
        }
        self.latency = Some(median + self.rate * (time - centre));
        if self.reference.is_none() && self.samples.len() >= self.window {
            self.reference = self.latency;
        }
        self.update();
    }

    pub fn current_latency(&self) -> Option<f64> { self.latency }

    pub fn recalibrate(&mut self) {
        self.reference = self.latency;
        self.correction = 0.0;
    }

    /// Полный сброс после переподключения: currentTime колонки обнуляется,
    /// старые образцы больше не согласованы с таймлайном сервера.
    pub fn reset(&mut self) {
        self.samples.clear();
        self.sample_times.clear();
        self.centres.clear();
        self.rate = 0.0;
        self.playing_since = None;
        self.reference = None;
        self.latency = None;
        self.correction = 0.0;
    }
}

pub struct PairAligner {
    pub base_ms: f64,
    pub drift_ms: f64,
    pub auto_drift: bool,
    pub fixed_latency_l: Option<f64>,
    pub fixed_latency_r: Option<f64>,
    pub left: DriftEstimator,
    pub right: DriftEstimator,
}

impl PairAligner {
    pub fn new(base_ms: f64) -> Self {
        Self {
            base_ms, drift_ms: 0.0, auto_drift: true,
            fixed_latency_l: None, fixed_latency_r: None,
            left: DriftEstimator::new(), right: DriftEstimator::new(),
        }
    }

    pub fn applied_ms(&self) -> f64 { self.base_ms + self.drift_ms }
    pub fn latency_l(&self) -> Option<f64> { self.fixed_latency_l.or(self.left.current_latency()) }
    pub fn latency_r(&self) -> Option<f64> { self.fixed_latency_r.or(self.right.current_latency()) }
    pub fn can_auto_align(&self) -> bool { self.latency_l().is_some() && self.latency_r().is_some() }

    pub fn set_offset(&mut self, ms: f64) {
        self.base_ms = ms.clamp(-20_000.0, 20_000.0);
        self.left.recalibrate();
        self.right.recalibrate();
        self.drift_ms = 0.0;
    }

    pub fn auto_align(&mut self) {
        if let (Some(l), Some(r)) = (self.latency_l(), self.latency_r()) {
            self.set_offset(((l - r) * 1000.0).round());
        }
    }

    pub fn set_auto_drift(&mut self, on: bool) {
        self.auto_drift = on;
        self.update_drift();
    }

    /// Сбросить измеренную задержку колонки Chromecast после её переподключения:
    /// новая сессия начинается с currentTime 0, старые замеры становятся мусором.
    /// Смещение пары (base_ms) остаётся — оно всё ещё правильное для той же колонки.
    pub fn reset_cast_drift(&mut self, cast_on_right: bool) {
        if cast_on_right { self.right.reset(); } else { self.left.reset(); }
        self.drift_ms = 0.0;
    }

    pub fn report(&mut self, left_side: bool, time: f64, sent: f64, position: f64, playing: bool) {
        if left_side { self.left.add(time, sent, position, playing); }
        else { self.right.add(time, sent, position, playing); }
        self.update_drift();
    }

    fn update_drift(&mut self) {
        self.drift_ms = if self.auto_drift { (self.left.correction - self.right.correction) * 1000.0 } else { 0.0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Steady drift: latency creeps up slowly. After enough reports the estimator
    /// should track it. We feed reports every 2 s with a known drift rate and check
    /// the estimate stays close to the true value.
    #[test]
    fn steady_drift_is_tracked() {
        let mut d = DriftEstimator::new();
        // Drift rate: 0.3 ms/min = 5e-6 s/s. Report every 2 s.
        // We need > window (121) reports for reference to be set, then check correction.
        let mut sent = 0.0f64;
        let mut true_latency = 2.0f64;
        for i in 0..300 {
            let t = i as f64 * 2.0;
            true_latency += 5e-6 * 2.0;
            sent += 2.0; d.add(t, sent, sent - true_latency, true);
        }
        // After 300 reports the estimator has a reference and tracks drift.
        let est = d.current_latency().expect("no latency estimate");
        // The estimate should be within 50 ms of the true latency (drift is tiny).
        assert!((est - true_latency).abs() < 0.05,
            "estimate {} vs true {}", est, true_latency);
    }

    #[test]
    fn settle_period_is_skipped() {
        let mut d = DriftEstimator::new();
        d.add(1.0, 2.0, 0.0, true); // within settle period (15 s)
        assert!(d.current_latency().is_none());
    }

    #[test]
    fn rebuffer_jump_is_followed() {
        let mut d = DriftEstimator::new();
        // Feed enough reports to get past settle and jump_window.
        for i in 0..40 { let t = i as f64 * 2.0; d.add(t, 2.0, 0.0, true); }
        let before = d.current_latency().expect("no latency");
        // Jump: latency suddenly increases by 1 s.
        for i in 40..60 { let t = i as f64 * 2.0; d.add(t, 3.0, 0.0, true); }
        let after = d.current_latency().expect("no latency after jump");
        assert!(after > before + 0.5,
            "jump not followed: {} -> {}", before, after);
    }

    #[test]
    fn aligner_offset_is_difference() {
        let mut a = PairAligner::new(0.0);
        a.fixed_latency_l = Some(2.0);
        a.fixed_latency_r = Some(1.5);
        a.auto_align();
        assert!((a.base_ms - 500.0).abs() < 1.0,
            "expected ~500 ms offset, got {}", a.base_ms);
    }

    #[test]
    fn reset_clears_everything() {
        let mut d = DriftEstimator::new();
        for i in 0..200 { let t = i as f64 * 2.0; d.add(t, 2.0, 0.0, true); }
        assert!(d.current_latency().is_some());
        d.reset();
        assert!(d.current_latency().is_none());
        assert_eq!(d.correction, 0.0);
        assert_eq!(d.rate, 0.0);
    }

    #[test]
    fn reset_cast_drift_touches_only_the_cast_side() {
        let mut a = PairAligner::new(500.0);
        a.fixed_latency_r = Some(8.0);
        // Нагоним данные в оба измерителя.
        for i in 0..200 { let t = i as f64 * 2.0; a.left.add(t, 2.0, 0.0, true); a.right.add(t, 2.0, 0.0, true); }
        a.reset_cast_drift(true); // колонка справа
        assert!(a.right.current_latency().is_none());
        assert!(a.left.current_latency().is_some());
        assert_eq!(a.base_ms, 500.0, "смещение пары сохраняется");
        a.reset_cast_drift(false); // колонка слева
        assert!(a.left.current_latency().is_none());
    }
}