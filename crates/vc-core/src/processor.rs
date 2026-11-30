use std::f32::consts::PI;

use crate::config::{BuiltinDspKind, VoiceEngineConfig, VoiceProfile};

/// Единый интерфейс обработчика голоса.
/// На Этапе 4 локальный ONNX-движок RVC реализует именно этот трейт.
pub trait VoiceProcessor: Send {
    fn process(&mut self, samples: &mut [f32], sample_rate: u32, channels: usize);
    fn reset(&mut self);
    /// Тёплый старт при переключении голоса: получает последние сэмплы микрофона (моно),
    /// чтобы не сбрасывать акустический контекст в нули и сократить паузу на старте фразы.
    fn warm_start(&mut self, _recent_mono: &[f32], _sample_rate: u32) {
        self.reset();
    }
    fn backend_label(&self) -> &'static str;
    /// Причина недоступности процессора (например, ошибка загрузки RVC-модели).
    /// В этом состоянии процессор обязан работать в режиме fail-closed (выдавать тишину).
    fn load_error(&self) -> Option<&str> {
        None
    }
}

/// Фабрика процессоров: позволяет подключать сторонние движки (например, rvc-engine)
/// без изменения логики пулов, хоткеев и трея.
pub trait ProcessorFactory: Send + Sync {
    fn build(&self, profile: &VoiceProfile) -> Box<dyn VoiceProcessor>;
}

pub struct DefaultProcessorFactory;

impl DefaultProcessorFactory {
    /// Fail-closed процессор при ошибке загрузки RVC-модели: выдаёт тишину и сохраняет причину.
    pub fn unavailable(&self, reason: impl Into<String>) -> Box<dyn VoiceProcessor> {
        Box::new(RvcPlaceholderProcessor::with_error(reason))
    }
}

impl ProcessorFactory for DefaultProcessorFactory {
    fn build(&self, profile: &VoiceProfile) -> Box<dyn VoiceProcessor> {
        match &profile.engine {
            VoiceEngineConfig::BuiltinDsp { effect } => {
                Box::new(BuiltinDspProcessor::new(*effect))
            }
            VoiceEngineConfig::RvcOnnx {
                model_path,
                pitch_semitones,
                ..
            } => Box::new(RvcPlaceholderProcessor::new(
                model_path.clone(),
                *pitch_semitones,
            )),
        }
    }
}

#[derive(Clone, Copy)]
struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    z1: f32,
    z2: f32,
}

impl Biquad {
    fn bypass() -> Self {
        Self { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, z1: 0.0, z2: 0.0 }
    }

    fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }

    #[inline]
    fn process(&mut self, x: f32) -> f32 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }

    fn set_highpass(&mut self, sr: f32, freq: f32, q: f32) {
        let w0 = 2.0 * PI * (freq / sr).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha;
        self.b0 = ((1.0 + cos_w0) * 0.5) / a0;
        self.b1 = -(1.0 + cos_w0) / a0;
        self.b2 = ((1.0 + cos_w0) * 0.5) / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn set_peaking(&mut self, sr: f32, freq: f32, q: f32, gain_db: f32) {
        let a = 10.0f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * (freq / sr).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / (2.0 * q.max(0.1));
        let a0 = 1.0 + alpha / a;
        self.b0 = (1.0 + alpha * a) / a0;
        self.b1 = (-2.0 * cos_w0) / a0;
        self.b2 = (1.0 - alpha * a) / a0;
        self.a1 = (-2.0 * cos_w0) / a0;
        self.a2 = (1.0 - alpha / a) / a0;
    }

    fn set_high_shelf(&mut self, sr: f32, freq: f32, gain_db: f32) {
        let a = 10.0f32.powf(gain_db / 40.0);
        let w0 = 2.0 * PI * (freq / sr).clamp(0.001, 0.45);
        let cos_w0 = w0.cos();
        let alpha = w0.sin() * 0.5 * 2.0f32.sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha;
        self.b0 = (a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha)) / a0;
        self.b1 = (-2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0)) / a0;
        self.b2 = (a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha)) / a0;
        self.a1 = (2.0 * ((a - 1.0) - (a + 1.0) * cos_w0)) / a0;
        self.a2 = ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha) / a0;
    }
}

/// Встроенный DSP-эффект смены пола с автоопределением F0:
/// мужской голос (< 160 Гц) -> сдвиг вверх (+6.5 пт) + 3-полосная коррекция тембра,
/// женский голос (> 175 Гц) -> сдвиг вниз (-6.5 пт) + грудная теплота.
struct OppositeGenderDsp {
    ring: Vec<f32>,
    write_pos: usize,
    grain_phase: f32,
    analysis_buf: Vec<f32>,
    analysis_pos: usize,
    decim_cnt: usize,
    smoothed_f0: f32,
    detected_female: bool,
    switch_streak: u8,
    target_ratio: f32,
    current_ratio: f32,
    current_win_len: f32,
    eq_sr: f32,
    eq_m2f: [Biquad; 3],
    eq_f2m: [Biquad; 3],
}

impl OppositeGenderDsp {
    const RING_LEN: usize = 8192;
    const ANALYSIS_LEN: usize = 320; // ~20 мс @ 16 кГц (после прореживания 3:1 от 48 кГц)
    const MALE_TO_FEMALE_RATIO: f32 = 1.455_653_2; // 2^(+6.5 / 12)
    const FEMALE_TO_MALE_RATIO: f32 = 0.686_976_8; // 2^(-6.5 / 12)

    fn new() -> Self {
        let mut s = Self {
            ring: vec![0.0; Self::RING_LEN],
            write_pos: 0,
            grain_phase: 0.0,
            analysis_buf: vec![0.0; Self::ANALYSIS_LEN],
            analysis_pos: 0,
            decim_cnt: 0,
            smoothed_f0: 130.0,
            detected_female: false,
            switch_streak: 0,
            target_ratio: Self::MALE_TO_FEMALE_RATIO,
            current_ratio: Self::MALE_TO_FEMALE_RATIO,
            current_win_len: 2215.0,
            eq_sr: 0.0,
            eq_m2f: [Biquad::bypass(); 3],
            eq_f2m: [Biquad::bypass(); 3],
        };
        s.ensure_eq(48_000.0);
        s
    }

    fn ensure_eq(&mut self, sr: f32) {
        if (self.eq_sr - sr).abs() < 1.0 {
            return;
        }
        self.eq_sr = sr;
        // М -> Ж: убираем грудной бас (< 165 Гц), вырезаем «детскую» гнусавость (~1.9 кГц), добавляем воздух
        self.eq_m2f[0].set_highpass(sr, 165.0, 0.707);
        self.eq_m2f[1].set_peaking(sr, 1900.0, 1.1, -5.0);
        self.eq_m2f[2].set_high_shelf(sr, 5500.0, 3.0);

        // Ж -> М: добавляем грудной резонанс (~160 Гц), прибираем яркость (~2.6 кГц) и смягчаем верх
        self.eq_f2m[0].set_peaking(sr, 160.0, 1.0, 3.5);
        self.eq_f2m[1].set_peaking(sr, 2600.0, 1.2, -3.5);
        self.eq_f2m[2].set_high_shelf(sr, 4500.0, -4.0);
    }

    fn reset(&mut self) {
        self.ring.fill(0.0);
        self.write_pos = 0;
        self.grain_phase = 0.0;
        self.analysis_buf.fill(0.0);
        self.analysis_pos = 0;
        self.decim_cnt = 0;
        self.smoothed_f0 = 130.0;
        self.detected_female = false;
        self.switch_streak = 0;
        self.target_ratio = Self::MALE_TO_FEMALE_RATIO;
        self.current_ratio = Self::MALE_TO_FEMALE_RATIO;
        self.current_win_len = 2215.0;
        for b in &mut self.eq_m2f { b.reset(); }
        for b in &mut self.eq_f2m { b.reset(); }
    }

    #[inline]
    fn read_ring_cubic(&self, delay: f32) -> f32 {
        let len = self.ring.len();
        let d = delay.clamp(2.0, (len - 4) as f32);
        let read_f = (self.write_pos as f32) - d;
        let read_wrapped = if read_f < 0.0 {
            read_f + len as f32
        } else {
            read_f
        };
        let i1 = (read_wrapped.floor() as usize) % len;
        let i0 = (i1 + len - 1) % len;
        let i2 = (i1 + 1) % len;
        let i3 = (i1 + 2) % len;
        let t = read_wrapped - read_wrapped.floor();

        let y0 = self.ring[i0];
        let y1 = self.ring[i1];
        let y2 = self.ring[i2];
        let y3 = self.ring[i3];
        let c0 = y1;
        let c1 = 0.5 * (y2 - y0);
        let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
        let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
        ((c3 * t + c2) * t + c1) * t + c0
    }

    fn estimate_f0_autocorr(buf: &[f32], eff_sr: f32) -> Option<f32> {
        let n = buf.len();
        if n < 64 {
            return None;
        }
        let mean = buf.iter().sum::<f32>() / (n as f32);
        let mut energy = 0.0f32;
        for &s in buf {
            let v = s - mean;
            energy += v * v;
        }
        let rms = (energy / (n as f32)).sqrt();
        if rms < 0.015 {
            return None;
        }

        let min_lag = ((eff_sr / 340.0).round() as usize).clamp(8, n / 2);
        let max_lag = ((eff_sr / 75.0).round() as usize).clamp(min_lag + 1, n - 16);

        let mut corrs = Vec::with_capacity(max_lag - min_lag + 1);
        let mut global_max = 0.0f32;
        for lag in min_lag..=max_lag {
            let limit = n - lag;
            let mut num = 0.0f32;
            let mut e1 = 0.0f32;
            let mut e2 = 0.0f32;
            for i in 0..limit {
                let a = buf[i] - mean;
                let b = buf[i + lag] - mean;
                num += a * b;
                e1 += a * a;
                e2 += b * b;
            }
            let denom = (e1 * e2).sqrt();
            let corr = if denom > 1e-8 { num / denom } else { 0.0 };
            if corr > global_max {
                global_max = corr;
            }
            corrs.push(corr);
        }

        if global_max < 0.45 {
            return None;
        }

        // Берём первый локальный пик >= 85% от глобального максимума,
        // чтобы не проваливаться на октаву вниз (субгармонику 2*T) на женских голосах.
        let threshold = (global_max * 0.85).max(0.45);
        for i in 0..corrs.len() {
            let c = corrs[i];
            if c < threshold {
                continue;
            }
            let prev = if i > 0 { corrs[i - 1] } else { f32::NEG_INFINITY };
            let next = if i + 1 < corrs.len() { corrs[i + 1] } else { f32::NEG_INFINITY };
            if c >= prev && c >= next {
                let lag = min_lag + i;
                return Some(eff_sr / (lag as f32));
            }
        }
        None
    }

    fn update_gender_from_window(&mut self, eff_sr: f32) {
        let Some(f0) = Self::estimate_f0_autocorr(&self.analysis_buf, eff_sr) else {
            return;
        };
        self.smoothed_f0 = self.smoothed_f0 * 0.7 + f0 * 0.3;

        // Гистерезис 160..175 Гц + 4 устойчивых окна (~80 мс) против ложных переключений
        let want_female = if self.detected_female {
            self.smoothed_f0 >= 160.0
        } else {
            self.smoothed_f0 > 175.0
        };

        if want_female != self.detected_female {
            self.switch_streak = self.switch_streak.saturating_add(1);
            if self.switch_streak >= 4 {
                self.detected_female = want_female;
                self.switch_streak = 0;
                self.target_ratio = if self.detected_female {
                    Self::FEMALE_TO_MALE_RATIO
                } else {
                    Self::MALE_TO_FEMALE_RATIO
                };
            }
        } else {
            self.switch_streak = 0;
        }
    }

    fn process(&mut self, samples: &mut [f32], sr: f32, channels: usize) {
        let frames = samples.len() / channels;
        let decim = ((sr / 16_000.0).round() as usize).max(1);
        let eff_sr = sr / (decim as f32);
        self.ensure_eq(sr);
        let base_delay = (sr * 0.004).clamp(32.0, 256.0);
        let ratio_slew = 1.0 - (-1.0 / (0.045 * sr)).exp(); // 45 мс плавный переход
        let win_slew = 1.0 - (-1.0 / (0.120 * sr)).exp(); // 120 мс плавная подстройка окна под период F0
        let inv_ch = 1.0 / (channels as f32);

        for f in 0..frames {
            let base = f * channels;
            let mut mono = 0.0f32;
            for c in 0..channels {
                let s = samples[base + c];
                if s.is_finite() {
                    mono += s;
                }
            }
            mono *= inv_ch;

            // Анализ F0 на прореженном потоке (~16 кГц)
            self.decim_cnt += 1;
            if self.decim_cnt >= decim {
                self.decim_cnt = 0;
                self.analysis_buf[self.analysis_pos] = mono;
                self.analysis_pos += 1;
                if self.analysis_pos >= Self::ANALYSIS_LEN {
                    self.analysis_pos = 0;
                    self.update_gender_from_window(eff_sr);
                }
            }

            self.ring[self.write_pos] = mono;
            self.current_ratio += (self.target_ratio - self.current_ratio) * ratio_slew;

            // Синхронизация длины окна с целым числом периодов тона (убирает «робота» при кроссфейде)
            let f0_clamped = self.smoothed_f0.clamp(80.0, 320.0);
            let period_samples = sr / f0_clamped;
            let periods_per_half = (0.022 * f0_clamped).round().clamp(2.0, 7.0);
            let target_win = (2.0 * periods_per_half * period_samples).clamp(512.0, 4096.0);
            self.current_win_len += (target_win - self.current_win_len) * win_slew;
            let window_len = self.current_win_len;

            // Двухголовый гранулярный pitch-shifter с окном Ханна (в фазе по периоду F0)
            let phase_step = (1.0 - self.current_ratio) / window_len;
            self.grain_phase = (self.grain_phase + phase_step).rem_euclid(1.0);
            let p1 = self.grain_phase;
            let p2 = (p1 + 0.5).rem_euclid(1.0);

            let w1 = 0.5 - 0.5 * (2.0 * PI * p1).cos();
            let w2 = 0.5 - 0.5 * (2.0 * PI * p2).cos();
            let s1 = self.read_ring_cubic(base_delay + p1 * window_len);
            let s2 = self.read_ring_cubic(base_delay + p2 * window_len);
            let mut out = s1 * w1 + s2 * w2;

            // 3-полосная тембровая коррекция под целевой пол
            if self.current_ratio > 1.0 {
                for b in &mut self.eq_m2f {
                    out = b.process(out);
                }
            } else {
                for b in &mut self.eq_f2m {
                    out = b.process(out);
                }
            }

            let final_s = if out.is_finite() {
                out.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            for c in 0..channels {
                samples[base + c] = final_s;
            }

            self.write_pos = (self.write_pos + 1) % Self::RING_LEN;
        }
    }
}

pub struct BuiltinDspProcessor {
    kind: BuiltinDspKind,
    phase: f32,
    echo_buf: Vec<f32>,
    echo_pos: usize,
    hp_prev_in: [f32; 8],
    hp_prev_out: [f32; 8],
    lp_prev_out: [f32; 8],
    opposite_gender: OppositeGenderDsp,
}

impl BuiltinDspProcessor {
    pub fn new(kind: BuiltinDspKind) -> Self {
        Self {
            kind,
            phase: 0.0,
            echo_buf: vec![0.0; 48_000 * 2],
            echo_pos: 0,
            hp_prev_in: [0.0; 8],
            hp_prev_out: [0.0; 8],
            lp_prev_out: [0.0; 8],
            opposite_gender: OppositeGenderDsp::new(),
        }
    }
}

impl VoiceProcessor for BuiltinDspProcessor {
    fn process(&mut self, samples: &mut [f32], sample_rate: u32, channels: usize) {
        if channels == 0 || samples.is_empty() {
            return;
        }
        let sr = sample_rate.max(8_000) as f32;
        let ch = channels.min(8);
        let frames = samples.len() / channels;

        match self.kind {
            BuiltinDspKind::Robot => {
                let inc = 2.0 * PI * 90.0 / sr;
                for f in 0..frames {
                    let carrier = self.phase.sin();
                    self.phase += inc;
                    if self.phase > 2.0 * PI {
                        self.phase -= 2.0 * PI;
                    }
                    let base = f * channels;
                    for c in 0..channels {
                        samples[base + c] *= carrier;
                    }
                }
            }
            BuiltinDspKind::Tremolo => {
                let inc = 2.0 * PI * 14.0 / sr;
                for f in 0..frames {
                    let lfo = 0.55 + 0.45 * self.phase.sin();
                    self.phase += inc;
                    if self.phase > 2.0 * PI {
                        self.phase -= 2.0 * PI;
                    }
                    let base = f * channels;
                    for c in 0..channels {
                        samples[base + c] *= lfo;
                    }
                }
            }
            BuiltinDspKind::Quiet => {
                for s in samples.iter_mut() {
                    *s *= 0.35;
                }
            }
            BuiltinDspKind::Echo => {
                let delay = ((sr * 0.120) as usize * channels).clamp(channels, self.echo_buf.len());
                for s in samples.iter_mut() {
                    let delayed = self.echo_buf[self.echo_pos];
                    let out = (*s + delayed * 0.45).clamp(-1.0, 1.0);
                    self.echo_buf[self.echo_pos] = out;
                    *s = out;
                    self.echo_pos += 1;
                    if self.echo_pos >= delay {
                        self.echo_pos = 0;
                    }
                }
            }
            BuiltinDspKind::Radio => {
                // Простой полосовой фильтр (~350..3200 Гц) + лёгкий овердрайв эффекта рации.
                let hp_alpha = 0.94f32;
                let lp_alpha = 0.32f32;
                for f in 0..frames {
                    let base = f * channels;
                    for c in 0..ch {
                        let x = samples[base + c];
                        let hp = hp_alpha * (self.hp_prev_out[c] + x - self.hp_prev_in[c]);
                        self.hp_prev_in[c] = x;
                        self.hp_prev_out[c] = hp;

                        let lp = self.lp_prev_out[c] + lp_alpha * (hp - self.lp_prev_out[c]);
                        self.lp_prev_out[c] = lp;

                        samples[base + c] = (lp * 2.4).tanh() * 0.85;
                    }
                }
            }
            BuiltinDspKind::OppositeGender => {
                self.opposite_gender.process(samples, sr, channels);
            }
        }
    }

    fn reset(&mut self) {
        self.phase = 0.0;
        self.echo_buf.fill(0.0);
        self.echo_pos = 0;
        self.hp_prev_in = [0.0; 8];
        self.hp_prev_out = [0.0; 8];
        self.lp_prev_out = [0.0; 8];
        self.opposite_gender.reset();
    }

    fn backend_label(&self) -> &'static str {
        "builtin-dsp"
    }
}

/// Безопасная fail-closed заглушка для недоступного RVC-слота:
/// никогда не пропускает оригинальный голос, всегда выдаёт тишину и хранит причину ошибки.
pub struct RvcPlaceholderProcessor {
    error_reason: String,
}

impl RvcPlaceholderProcessor {
    pub fn new(model_path: String, _pitch_semitones: i32) -> Self {
        Self {
            error_reason: format!(
                "Нейросетевой движок RVC не инициализирован (модель: {})",
                model_path
            ),
        }
    }

    pub fn with_error(reason: impl Into<String>) -> Self {
        Self {
            error_reason: reason.into(),
        }
    }
}

impl VoiceProcessor for RvcPlaceholderProcessor {
    fn process(&mut self, samples: &mut [f32], _sample_rate: u32, _channels: usize) {
        samples.fill(0.0);
    }

    fn reset(&mut self) {}

    fn backend_label(&self) -> &'static str {
        "rvc-unavailable"
    }

    fn load_error(&self) -> Option<&str> {
        Some(&self.error_reason)
    }
}

#[cfg(test)]
mod opposite_gender_tests {
    use super::*;

    fn gen_voice_wave(freq_hz: f32, sr: u32, secs: f32) -> Vec<f32> {
        let n = (sr as f32 * secs) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / sr as f32;
                0.35 * (2.0 * PI * freq_hz * t).sin()
                    + 0.15 * (2.0 * PI * 2.0 * freq_hz * t).sin()
            })
            .collect()
    }

    fn measure_f0_hz(samples: &[f32], sr: u32) -> f32 {
        let decim = (sr / 16_000).max(1) as usize;
        let tail: Vec<f32> = samples
            .iter()
            .skip(samples.len() / 2)
            .step_by(decim)
            .take(640)
            .copied()
            .collect();
        OppositeGenderDsp::estimate_f0_autocorr(&tail, sr as f32 / decim as f32)
            .expect("F0 должен определяться на синтетическом сигнале")
    }

    #[test]
    fn test_opposite_gender_male_input_shifts_pitch_up() {
        let mut proc = BuiltinDspProcessor::new(BuiltinDspKind::OppositeGender);
        let mut buf = gen_voice_wave(120.0, 48_000, 1.0);
        proc.process(&mut buf, 48_000, 1);

        assert!(!proc.opposite_gender.detected_female);
        assert!(proc.opposite_gender.current_ratio > 1.25);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let out_f0 = measure_f0_hz(&buf, 48_000);
        assert!(out_f0 > 155.0 && out_f0 < 195.0, "ожидался сдвиг вверх (~175 Гц), получено {out_f0}");
    }

    #[test]
    fn test_opposite_gender_female_input_shifts_pitch_down() {
        let mut proc = BuiltinDspProcessor::new(BuiltinDspKind::OppositeGender);
        let mut buf = gen_voice_wave(230.0, 48_000, 1.0);
        proc.process(&mut buf, 48_000, 1);

        assert!(proc.opposite_gender.detected_female);
        assert!(proc.opposite_gender.current_ratio < 0.80);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        let out_f0 = measure_f0_hz(&buf, 48_000);
        assert!(out_f0 > 135.0 && out_f0 < 175.0, "ожидался сдвиг вниз (~158 Гц), получено {out_f0}");
    }

    #[test]
    fn test_opposite_gender_hysteresis_and_silence_stability() {
        let mut proc = BuiltinDspProcessor::new(BuiltinDspKind::OppositeGender);
        let mut male = gen_voice_wave(120.0, 48_000, 0.5);
        proc.process(&mut male, 48_000, 1);
        assert!(!proc.opposite_gender.detected_female);

        // Тишина не должна менять определённый пол
        let mut silence = vec![0.0f32; 48_000 / 2];
        proc.process(&mut silence, 48_000, 1);
        assert!(!proc.opposite_gender.detected_female);

        // Короткий всплеск высокого тона (25 мс) не должен переключать пол
        let mut blip = gen_voice_wave(230.0, 48_000, 0.025);
        proc.process(&mut blip, 48_000, 1);
        assert!(!proc.opposite_gender.detected_female);

        // Устойчивый женский голос (0.5 сек) должен переключить режим
        let mut female = gen_voice_wave(230.0, 48_000, 0.5);
        proc.process(&mut female, 48_000, 1);
        assert!(proc.opposite_gender.detected_female);
    }

    #[test]
    fn test_opposite_gender_stereo_and_reset() {
        let mut proc = BuiltinDspProcessor::new(BuiltinDspKind::OppositeGender);
        let mono = gen_voice_wave(220.0, 48_000, 0.4);
        let mut stereo = Vec::with_capacity(mono.len() * 2);
        for s in mono {
            stereo.push(s);
            stereo.push(s);
        }
        proc.process(&mut stereo, 48_000, 2);
        assert!(stereo.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert!(proc.opposite_gender.detected_female);

        proc.reset();
        assert!(!proc.opposite_gender.detected_female);
    }
}