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

pub struct BuiltinDspProcessor {
    kind: BuiltinDspKind,
    phase: f32,
    echo_buf: Vec<f32>,
    echo_pos: usize,
    hp_prev_in: [f32; 8],
    hp_prev_out: [f32; 8],
    lp_prev_out: [f32; 8],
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
        }
    }

    fn reset(&mut self) {
        self.phase = 0.0;
        self.echo_buf.fill(0.0);
        self.echo_pos = 0;
        self.hp_prev_in = [0.0; 8];
        self.hp_prev_out = [0.0; 8];
        self.lp_prev_out = [0.0; 8];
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