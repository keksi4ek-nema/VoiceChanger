use crate::config::NoiseGateConfig;

#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

/// Pre-DSP Noise Gate на честном RMS-детекторе с гистерезисом (-6 дБ на закрытие):
/// точно совпадает с порогом автокалибровки (не открывается от одиночных пиков фонового шума,
/// но мгновенно открывается на речи и держит тихие согласные).
pub struct NoiseGate {
    cfg: NoiseGateConfig,
    gain: f32,
    env_sq: f32,
    is_open: bool,
    hold_samples_left: u32,
}

impl NoiseGate {
    pub fn new(cfg: NoiseGateConfig) -> Self {
        Self {
            cfg,
            gain: 0.0,
            env_sq: 0.0,
            is_open: false,
            hold_samples_left: 0,
        }
    }

    pub fn update_config(&mut self, cfg: NoiseGateConfig) {
        self.cfg = cfg;
    }

    pub fn reset(&mut self) {
        self.gain = 0.0;
        self.env_sq = 0.0;
        self.is_open = false;
        self.hold_samples_left = 0;
    }

    #[inline]
    pub fn is_open(&self) -> bool {
        !self.cfg.enabled || self.gain > 0.05
    }

    pub fn process(&mut self, samples: &mut [f32], sample_rate: u32, channels: usize) {
        if !self.cfg.enabled || channels == 0 || samples.is_empty() {
            return;
        }

        let sr = sample_rate.max(8_000) as f32;
        let open_thresh = db_to_linear(self.cfg.threshold_db);
        let open_sq = open_thresh * open_thresh;
        // Широкий гистерезис 8 дБ: открывшись на речи, гейт надёжно держит тихие согласные и окончания слов
        let close_thresh = db_to_linear(self.cfg.threshold_db - 8.0);
        let close_sq = close_thresh * close_thresh;

        // Значения из настроек применяются как есть; ограничения нужны только от деления на ноль и нечисловых значений.
        let attack_ms = if self.cfg.attack_ms.is_finite() { self.cfg.attack_ms.clamp(0.1, 200.0) } else { 4.0 };
        let release_ms = if self.cfg.release_ms.is_finite() { self.cfg.release_ms.clamp(1.0, 5_000.0) } else { 160.0 };
        let hold_ms = if self.cfg.hold_ms.is_finite() { self.cfg.hold_ms.clamp(0.0, 5_000.0) } else { 220.0 };
        let attack_step = 1.0 / ((attack_ms * 0.001) * sr);
        let release_step = 1.0 / ((release_ms * 0.001) * sr);
        let hold_frames = ((hold_ms * 0.001) * sr) as u32;
        // Быстрый RMS-интегратор: 2 мс на открытие, 45 мс на плавный спад (без провалов на согласных)
        let env_attack = 1.0 - (-1.0 / (0.002 * sr)).exp();
        let env_release = 1.0 - (-1.0 / (0.045 * sr)).exp();
        let inv_ch = 1.0 / (channels as f32);

        let frames = samples.len() / channels;
        for f in 0..frames {
            let base = f * channels;
            let mut sq_sum = 0.0f32;
            for c in 0..channels {
                let s = samples[base + c];
                sq_sum += s * s;
            }
            let energy = sq_sum * inv_ch;

            if energy > self.env_sq {
                self.env_sq += (energy - self.env_sq) * env_attack;
            } else {
                self.env_sq += (energy - self.env_sq) * env_release;
            }

            let trigger = if self.is_open {
                self.env_sq >= close_sq
            } else {
                self.env_sq >= open_sq
            };

            if trigger {
                self.is_open = true;
                self.hold_samples_left = hold_frames;
                self.gain = (self.gain + attack_step).min(1.0);
            } else if self.hold_samples_left > 0 {
                self.hold_samples_left -= 1;
                self.gain = (self.gain + attack_step).min(1.0);
            } else {
                self.is_open = false;
                self.gain = (self.gain - release_step).max(0.0);
            }

            let g = self.gain;
            for c in 0..channels {
                samples[base + c] *= g;
            }
        }
    }
}

/// Post-DSP: применяет персональный Gain слота и мягкий лимитер против клиппинга.
pub struct SoftLimiter {
    ceiling: f32,
}

impl SoftLimiter {
    pub fn new(ceiling: f32) -> Self {
        Self {
            ceiling: ceiling.clamp(0.1, 0.99),
        }
    }

    pub fn process(&self, samples: &mut [f32], gain_db: f32) {
        let gain = db_to_linear(gain_db.clamp(-24.0, 18.0));
        let ceil = self.ceiling;
        let knee = 0.7 * ceil;
        let headroom = (ceil - knee).max(1e-5);
        for s in samples.iter_mut() {
            if !s.is_finite() {
                *s = 0.0;
                continue;
            }
            let v = *s * gain;
            let a = v.abs();
            *s = if a <= knee {
                v
            } else {
                v.signum() * (knee + headroom * ((a - knee) / headroom).tanh())
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_noise_gate_attenuates_quiet_and_passes_voice() {
        let mut gate = NoiseGate::new(NoiseGateConfig {
            enabled: true,
            threshold_db: -30.0,
            attack_ms: 1.0,
            hold_ms: 10.0,
            release_ms: 5.0,
        });

        let mut quiet = vec![0.001f32; 480];
        gate.process(&mut quiet, 48_000, 1);
        assert!(quiet.last().copied().unwrap() < 0.0001);

        let mut loud = vec![0.5f32; 960];
        gate.process(&mut loud, 48_000, 1);
        assert!((loud.last().copied().unwrap() - 0.5).abs() < 0.01);
    }

    #[test]
    fn test_soft_limiter_is_continuous_and_bounded() {
        let ceil = 0.96f32;
        let limiter = SoftLimiter::new(ceil);
        let n = 6000usize;
        let mut buf: Vec<f32> = (0..=n)
            .map(|i| -3.0 + 6.0 * (i as f32) / (n as f32))
            .collect();
        limiter.process(&mut buf, 0.0);

        let mut max_step = 0.0f32;
        for w in buf.windows(2) {
            assert!(w[0].is_finite() && w[1].is_finite());
            assert!(w[0].abs() <= ceil + 1e-6);
            assert!(w[1] >= w[0] - 1e-6, "Лимитер нарушил монотонность: {} -> {}", w[0], w[1]);
            max_step = max_step.max((w[1] - w[0]).abs());
        }
        assert!(
            max_step <= 0.002,
            "Обнаружен скачок на пороге лимитера: max_step={}",
            max_step
        );

        let mut bad = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
        limiter.process(&mut bad, 0.0);
        assert_eq!(bad[0], 0.0);
        assert_eq!(bad[1], 0.0);
        assert_eq!(bad[2], 0.0);
        assert!((bad[3] - 0.25).abs() < 1e-6);
    }
}
