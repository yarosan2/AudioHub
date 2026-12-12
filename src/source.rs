//! Источник звука для маршрута: весь звук компьютера или одно приложение, плюс
//! непрерывность потока.
//!
//! WASAPI-loopback ничего не отдаёт, пока компьютер молчит (и пока HDMI-монитор
//! спит). На macOS process tap идёт непрерывно, и всё ниже по течению — AirPlay,
//! сервер Chromecast, линия задержки пары — рассчитано на непрерывный поток. Без
//! него AirPlay не получает ни одного пакета и колонка закрывает сессию, а две
//! колонки пары перестают делить общий таймлайн. `GapFiller` досыпает тишину в
//! реальном темпе, когда источник молчит дольше порога.

use std::time::{Duration, Instant};

use crate::capture::SystemCapture;
use crate::proc_capture::ProcessCapture;

pub enum Source {
    System(SystemCapture),
    App(ProcessCapture),
}

impl Source {
    pub fn sample_rate(&self) -> f64 {
        match self {
            Source::System(c) => c.sample_rate(),
            Source::App(c) => c.sample_rate(),
        }
    }

    pub fn next_samples(&self) -> Option<Vec<f32>> {
        match self {
            Source::System(c) => c.next_samples(),
            Source::App(c) => c.next_samples(),
        }
    }
}

/// Сколько источник может молчать, прежде чем досыпать тишину. Больше интервала
/// пакетов WASAPI (10 мс) с запасом на дрожание планировщика.
pub const GAP_THRESHOLD: Duration = Duration::from_millis(100);

/// Считает, сколько кадров тишины досыпать, чтобы поток не прерывался.
pub struct GapFiller {
    rate: f64,
    last_data: Instant,
    /// Кадров тишины выдано с момента последних настоящих данных.
    padded: f64,
}

impl GapFiller {
    pub fn new(rate: f64, now: Instant) -> Self {
        Self { rate, last_data: now, padded: 0.0 }
    }

    /// Пришли настоящие данные.
    pub fn on_data(&mut self, now: Instant) {
        self.last_data = now;
        self.padded = 0.0;
    }

    /// Кадров тишины, которые нужно выдать сейчас (0, пока молчание короче порога).
    /// Тишина покрывает всю паузу с последних данных, так что темп выходит реальным.
    pub fn silence_due(&mut self, now: Instant) -> usize {
        let gap = now.saturating_duration_since(self.last_data);
        if gap < GAP_THRESHOLD {
            return 0;
        }
        let due = (gap.as_secs_f64() * self.rate - self.padded).floor();
        if due < 1.0 {
            return 0;
        }
        self.padded += due;
        due as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_padding_while_data_flows() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(48_000.0, t0);
        for i in 1..100 {
            let t = t0 + Duration::from_millis(10 * i);
            assert_eq!(g.silence_due(t), 0);
            g.on_data(t);
        }
    }

    #[test]
    fn silence_follows_wall_clock_once_quiet() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(48_000.0, t0);
        assert_eq!(g.silence_due(t0 + Duration::from_millis(50)), 0);
        // На пороге выдаётся вся пауза с начала молчания.
        assert_eq!(g.silence_due(t0 + Duration::from_millis(100)), 4_800);
        // Дальше — ровно по времени.
        assert_eq!(g.silence_due(t0 + Duration::from_millis(120)), 960);
        let mut total = 4_800 + 960;
        for ms in (125..=2_000).step_by(5) {
            total += g.silence_due(t0 + Duration::from_millis(ms));
        }
        assert_eq!(total, 96_000); // 2 с тишины за 2 с молчания
    }

    #[test]
    fn data_resets_the_gap() {
        let t0 = Instant::now();
        let mut g = GapFiller::new(48_000.0, t0);
        assert!(g.silence_due(t0 + Duration::from_millis(300)) > 0);
        let t1 = t0 + Duration::from_millis(310);
        g.on_data(t1);
        assert_eq!(g.silence_due(t1 + Duration::from_millis(50)), 0);
        assert_eq!(g.silence_due(t1 + Duration::from_millis(100)), 4_800);
    }
}
