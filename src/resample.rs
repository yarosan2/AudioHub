//! Линейный интерполяционный реземплер чередующегося стерео f32.
//! Заменяет роль AVAudioConverter из AirPlay.swift (например, 48 кГц захвата → 44.1 кГц
//! RAOP). Точность линейной интерполяции достаточна для RAOP; при несовпадении частот
//! хвостовые кадры досылаются при следующей порции (потери не больше одного кадра
//! на конце потока).

pub struct StereoResampler {
    /// Кадров входа на один кадр выхода.
    step: f64,
    /// Непрочитанные кадры входа (чередующиеся стерео f32).
    buf: Vec<f32>,
    /// Позиция чтения внутри buf, в кадрах (дробная).
    pos: f64,
}

impl StereoResampler {
    pub fn new(in_rate: f64, out_rate: f64) -> Self {
        Self { step: in_rate / out_rate, buf: Vec::new(), pos: 0.0 }
    }

    /// Добавляет порцию входа (чередующиеся стерео f32).
    pub fn push(&mut self, input: &[f32]) {
        self.buf.extend_from_slice(input);
    }

    /// Выдаёт все готовые выходные кадры (чередующиеся стерео f32).
    pub fn pull(&mut self) -> Vec<f32> {
        let mut out = Vec::new();
        let total_frames = self.buf.len() / 2;
        while (self.pos as usize) + 1 < total_frames {
            let i = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            let l = self.buf[i * 2] * (1.0 - frac) + self.buf[(i + 1) * 2] * frac;
            let r = self.buf[i * 2 + 1] * (1.0 - frac) + self.buf[(i + 1) * 2 + 1] * frac;
            out.push(l);
            out.push(r);
            self.pos += self.step;
        }
        // Периодически убираем полностью отработанные кадры (как pcmStart в оригинале).
        if self.pos > 32_768.0 {
            let drop = (self.pos as usize).min(total_frames.saturating_sub(1));
            if drop > 0 {
                self.buf.drain(0..drop * 2);
                self.pos -= drop as f64;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_rate_passes_frames_through() {
        let mut r = StereoResampler::new(48_000.0, 48_000.0);
        r.push(&[1.0, 2.0, 3.0, 4.0]); // два кадра
        assert_eq!(r.pull(), vec![1.0, 2.0]); // первый кадр
        r.push(&[5.0, 6.0]);
        assert_eq!(r.pull(), vec![3.0, 4.0]); // хвост дослан следующей порцией
        assert!(r.pull().is_empty());
    }

    #[test]
    fn constant_signal_survives_downsample() {
        let mut r = StereoResampler::new(48_000.0, 24_000.0); // step = 2
        r.push(&[0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5, 0.5]); // 4 кадра
        let out = r.pull();
        assert_eq!(out, vec![0.5, 0.5, 0.5, 0.5]); // 2 выходных кадра
    }

    #[test]
    fn constant_signal_survives_upsample() {
        let mut r = StereoResampler::new(44_100.0, 48_000.0);
        r.push(&[0.7, 0.7, 0.7, 0.7]);
        let out = r.pull();
        assert!(!out.is_empty() && out.len() % 2 == 0);
        for v in &out {
            assert!((v - 0.7).abs() < 1e-6);
        }
    }

    #[test]
    fn sine_keeps_shape_and_count() {
        let in_rate = 48_000.0;
        let out_rate = 44_100.0;
        let n = 9_600usize; // 0.2 с
        let mut input = Vec::with_capacity(n * 2);
        for i in 0..n {
            let v = (2.0 * std::f32::consts::PI * 1000.0 * i as f32 / in_rate as f32).sin();
            input.push(v);
            input.push(v);
        }
        let mut r = StereoResampler::new(in_rate, out_rate);
        r.push(&input);
        let out = r.pull();
        let expected = ((n - 1) as f64 * out_rate / in_rate) as usize;
        assert!((out.len() / 2).abs_diff(expected) <= 2, "frames: {} vs {}", out.len() / 2, expected);
        let max = out.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(max > 0.9 && max <= 1.01, "max amp: {max}");
    }
}