use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use ort::session::Session;
use ort::value::Tensor;
use serde::Deserialize;
use vc_core::{
    DefaultProcessorFactory, F0SubStage, ProcessorFactory, RvcGlobalConfig, StageOutcome,
    StageStatsSnapshot, TelemetryCollector, TelemetryScope, TelemetrySender, TelemetryStage,
    VoiceEngineConfig, VoiceProcessor, VoiceProfile, DEFAULT_STAGE_CAPACITY,
};

use crate::audio::{resample_mono, HighPass80Hz, SolaStitcher, StreamingResampler};
use crate::mel::{estimate_f0_yin, shift_and_quantize_f0, RmvpeMelExtractor};
use crate::session::{build_ort_session, build_ort_session_with_spinning, FastNormalRng};
use crate::vcidx::VcIndex;


#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(hThread: isize, nPriority: i32) -> i32;
}

#[inline]
fn set_worker_above_normal_priority() {
    #[cfg(windows)]
    unsafe {
        // THREAD_PRIORITY_ABOVE_NORMAL (1): защищает RVC от голодания под нагрузкой CS2/игр
        SetThreadPriority(GetCurrentThread(), 1);
    }
}

/// Живая телеметрия 2-ступенчатого конвейера RVC для отображения в GUI.
#[derive(Debug, Clone, Default)]
pub struct RvcLiveStats {
    pub active_voice: String,
    pub stage1_ms: f32,
    pub vec_ms: f32,
    pub f0_ms: f32,
    pub index_ms: f32,
    pub stage2_ms: f32,
    pub e2e_ms: f32,
    pub fifo_ms: f32,
    pub target_fifo_ms: f32,
    pub pipe_rtf: f32,
    pub block_ms: u32,
    pub underruns: u64,
    pub chunks_processed: u64,
    pub vec_backend: String,
    pub f0_backend: String,
    pub gen_backend: String,
}

/// Параметры нейросети RVC, изменяемые в реальном времени без перезагрузки модели.
/// Используются в Тестовой студии (30 сек) для мгновенной настройки голоса на лету.
pub struct RvcLiveParams {
    pitch_semitones: AtomicI32,
    index_rate_bits: AtomicU32,
    protect_bits: AtomicU32,
    rms_mix_bits: AtomicU32,
}

impl RvcLiveParams {
    pub fn new(pitch_semitones: i32, index_rate: f32, protect: f32, rms_mix_rate: f32) -> Self {
        Self {
            pitch_semitones: AtomicI32::new(pitch_semitones.clamp(-24, 24)),
            index_rate_bits: AtomicU32::new(index_rate.clamp(0.0, 1.0).to_bits()),
            protect_bits: AtomicU32::new(protect.clamp(0.0, 0.5).to_bits()),
            rms_mix_bits: AtomicU32::new(rms_mix_rate.clamp(0.0, 1.0).to_bits()),
        }
    }

    pub fn pitch_semitones(&self) -> i32 {
        self.pitch_semitones.load(Ordering::Relaxed)
    }

    pub fn index_rate(&self) -> f32 {
        f32::from_bits(self.index_rate_bits.load(Ordering::Relaxed))
    }

    pub fn protect(&self) -> f32 {
        f32::from_bits(self.protect_bits.load(Ordering::Relaxed))
    }

    pub fn rms_mix_rate(&self) -> f32 {
        f32::from_bits(self.rms_mix_bits.load(Ordering::Relaxed))
    }

    pub fn set_pitch_semitones(&self, v: i32) {
        self.pitch_semitones.store(v.clamp(-24, 24), Ordering::Relaxed);
    }

    pub fn set_index_rate(&self, v: f32) {
        self.index_rate_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_protect(&self, v: f32) {
        self.protect_bits.store(v.clamp(0.0, 0.5).to_bits(), Ordering::Relaxed);
    }

    pub fn set_rms_mix_rate(&self, v: f32) {
        self.rms_mix_bits.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
}

/// Целевой характер голоса для автоподбора параметров нейросети.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoTuneTarget {
    Auto,
    DeepMale,
    MidMale,
    FemaleHigh,
    Cartoon,
}

impl AutoTuneTarget {
    pub fn label(self) -> &'static str {
        match self {
            AutoTuneTarget::Auto => "Авто (сохранить мой тон)",
            AutoTuneTarget::DeepMale => "Низкий мужской",
            AutoTuneTarget::MidMale => "Средний мужской",
            AutoTuneTarget::FemaleHigh => "Женский / высокий",
            AutoTuneTarget::Cartoon => "Мультяшный / персонаж",
        }
    }
}

/// Акустический анализ записанного тестового образца речи (до 30 сек).
#[derive(Debug, Clone)]
pub struct SampleAnalysis {
    pub duration_sec: f32,
    pub speech_rms_db: f32,
    pub noise_floor_db: f32,
    pub recommended_gate_db: f32,
    pub median_f0_hz: f32,
    pub voiced_ratio: f32,
    pub voiced_excerpt_16k: Vec<f32>,
}

/// Результат автоподбора параметров для конкретной модели на основе тестовой записи.
#[derive(Debug, Clone)]
pub struct AutoTuneResult {
    pub pitch_semitones: i32,
    pub index_rate: f32,
    pub protect: f32,
    pub rms_mix_rate: f32,
    pub gain_db: f32,
    pub recommended_gate_db: f32,
    pub user_median_f0_hz: f32,
    pub noise_floor_db: f32,
    pub quality_score: u8,
    pub takes_used: usize,
    pub summary: String,
}


/// Метрики одного прогона RVC-пайплайна (в миллисекундах).
#[derive(Debug, Clone, Copy, Default)]
pub struct ChunkTimings {
    pub contentvec_ms: f32,
    pub f0_ms: f32,
    pub parallel_enc_f0_ms: f32,
    pub index_ms: f32,
    pub stage1_ms: f32,
    pub generator_ms: f32,
    pub total_ms: f32,
    pub frames_100hz: usize,
    pub out_samples: usize,
}

/// Подготовленные признаки после Ступени 1 (CPU: ContentVec || F0 + .vcidx).
pub struct Stage1Features {
    pub phone: Vec<f32>,
    pub pitch: Vec<i64>,
    pub pitchf: Vec<f32>,
    pub target_frames: usize,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stage1Timings {
    pub contentvec_ms: f32,
    pub f0_ms: f32,
    pub parallel_enc_f0_ms: f32,
    pub index_ms: f32,
    pub stage1_ms: f32,
}

#[derive(Debug, Deserialize)]
struct VoiceMetaJson {
    #[serde(default)]
    external_har: Option<bool>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    phone_dim: Option<usize>,
    #[serde(default)]
    has_f0: Option<bool>,
    #[serde(default)]
    sample_rate: Option<u32>,
    #[serde(default)]
    hop_length: Option<usize>,
    #[serde(default)]
    inter_channels: Option<usize>,
}

impl VoiceMetaJson {
    fn validate(&self) -> Result<(), String> {
        if let Some(dim) = self.phone_dim {
            if dim != 256 && dim != 768 {
                return Err(format!("Некорректный phone_dim={} в .meta.json (ожидается 256 или 768)", dim));
            }
        }
        if let Some(ch) = self.inter_channels {
            if !(1..=512).contains(&ch) {
                return Err(format!("Некорректный inter_channels={} в .meta.json (допустимо 1..=512)", ch));
            }
        }
        if let Some(sr) = self.sample_rate {
            if !matches!(sr, 32_000 | 40_000 | 48_000) {
                return Err(format!("Неподдерживаемая sample_rate={} в .meta.json", sr));
            }
        }
        if let Some(hop) = self.hop_length {
            if !(160..=1024).contains(&hop) {
                return Err(format!("Некорректный hop_length={} в .meta.json (допустимо 160..=1024)", hop));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GeneratorCacheKey {
    path: PathBuf,
    use_gpu_directml: bool,
    use_fp16: bool,
    gpu_device_id: i32,
    cpu_threads: usize,
}

/// Вычисляет единую длину скользящего окна (кратную 20 мс) для прогрева и стриминга.
pub fn compute_window_params(cfg: &RvcGlobalConfig) -> (u32, u32, u32, u32, u32, u32) {
    let block_ms = cfg.block_ms.clamp(60, 600);
    let extra_ms = cfg.extra_context_ms.clamp(80, 600);
    let right_pad_ms = cfg.right_pad_ms.max(20).clamp(16, 80);
    let sola_fade_ms = cfg.sola_fade_ms.max(20).clamp(16, 40);
    let sola_search_ms = cfg.sola_search_ms.max(16).clamp(12, 24);
    let raw_window_ms = extra_ms + block_ms + sola_fade_ms + sola_search_ms + right_pad_ms;
    let window_ms = raw_window_ms.div_ceil(20) * 20;
    (
        block_ms,
        extra_ms,
        right_pad_ms,
        sola_fade_ms,
        sola_search_ms,
        window_ms,
    )
}

struct CachedGeneratorEntry {
    session: Arc<Mutex<Session>>,
    backend: &'static str,
    external_har: bool,
    phone_dim: usize,
    inter_channels: usize,
    hop_length: usize,
    has_f0: bool,
    model_sample_rate: u32,
}

/// Предзагруженный голос RVC (генератор ONNX + опциональный индекс `.vcidx`).
pub struct VoiceModelAsset {
    pub id: String,
    pub name: String,
    pub session: Arc<Mutex<Session>>,
    pub backend: &'static str,
    pub index: Option<Arc<VcIndex>>,
    pub external_har: bool,
    pub phone_dim: usize,
    pub inter_channels: usize,
    pub hop_length: usize,
    pub has_f0: bool,
    pub model_sample_rate: u32,
    pub pitch_semitones: i32,
    pub index_rate: f32,
    pub protect: f32,
    pub live_params: Arc<RvcLiveParams>,
}

impl VoiceModelAsset {
    pub fn load(
        root_dir: &Path,
        profile: &VoiceProfile,
        rvc_cfg: &RvcGlobalConfig,
    ) -> Result<Self, String> {
        let VoiceEngineConfig::RvcOnnx {
            model_path,
            index_path,
            pitch_semitones,
            index_rate,
            protect,
            sample_rate,
            version,
            has_f0,
        } = &profile.engine
        else {
            return Err(format!("Профиль '{}' не является RVC ONNX", profile.id));
        };

        let onnx_full = resolve_path(root_dir, model_path);
        let (mut session, backend) = build_ort_session(
            &onnx_full,
            rvc_cfg.use_gpu_directml,
            rvc_cfg.use_fp16,
            rvc_cfg.gpu_device_id,
            rvc_cfg.cpu_threads,
        )?;

        let meta = load_voice_meta(&onnx_full);
        if let Some(ref m) = meta {
            m.validate()?;
        }

        let resolved_version = meta
            .as_ref()
            .and_then(|m| m.version.clone())
            .unwrap_or_else(|| version.clone());
        let phone_dim = meta
            .as_ref()
            .and_then(|m| m.phone_dim)
            .unwrap_or_else(|| if resolved_version == "v1" { 256 } else { 768 });
        let inter_channels = meta
            .as_ref()
            .and_then(|m| m.inter_channels)
            .unwrap_or(192);
        let resolved_has_f0 = meta.as_ref().and_then(|m| m.has_f0).unwrap_or(*has_f0);
        let resolved_sr = meta
            .as_ref()
            .and_then(|m| m.sample_rate)
            .unwrap_or(*sample_rate);
        let hop_length = meta
            .as_ref()
            .and_then(|m| m.hop_length)
            .unwrap_or((resolved_sr / 100) as usize);
        let external_har = meta
            .as_ref()
            .and_then(|m| m.external_har)
            .unwrap_or_else(|| session.inputs.iter().any(|i| i.name == "har"));

        let (_, _, _, _, _, window_ms) = compute_window_params(rvc_cfg);
        let warmup_frames = ((window_ms as usize) / 10).max(20);

        warmup_generator(
            &mut session,
            warmup_frames,
            phone_dim,
            inter_channels,
            hop_length,
            resolved_has_f0,
            external_har,
        )?;

        let index = if let Some(idx_str) = index_path {
            if !idx_str.trim().is_empty() && *index_rate > 1e-4 {
                let idx_full = resolve_path(root_dir, idx_str);
                match VcIndex::load(&idx_full) {
                    Ok(vcidx) => {
                        println!(
                            "[rvc-engine] Индекс загружен: {} ({} векторов, {} кластеров)",
                            idx_full.display(),
                            vcidx.n_vectors(),
                            vcidx.n_clusters()
                        );
                        Some(Arc::new(vcidx))
                    }
                    Err(err) => {
                        eprintln!(
                            "[rvc-engine] Предупреждение: не удалось загрузить индекс ({}), работаем без него.",
                            err
                        );
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        println!(
            "[rvc-engine] Голос '{}' загружен ({}, RVC {}, {} Гц, f0={}, external_har={}, warmup_T={})",
            profile.name, backend, resolved_version, resolved_sr, resolved_has_f0, external_har, warmup_frames
        );

        Ok(Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            session: Arc::new(Mutex::new(session)),
            backend,
            index,
            external_har,
            phone_dim,
            inter_channels,
            hop_length,
            has_f0: resolved_has_f0,
            model_sample_rate: resolved_sr,
            pitch_semitones: *pitch_semitones,
            index_rate: *index_rate,
            protect: *protect,
            live_params: Arc::new(RvcLiveParams::new(*pitch_semitones, *index_rate, *protect, 0.65)),
        })
    }
    /// Быстрая загрузка голоса с кэшированием ONNX-сессии DirectML и `.vcidx`:
    /// повторное включение, переключение шаблона или изменение pitch/index_rate занимает < 1 мс!
    fn load_with_cache(
        root_dir: &Path,
        profile: &VoiceProfile,
        rvc_cfg: &RvcGlobalConfig,
        gen_cache: &Mutex<HashMap<GeneratorCacheKey, Arc<CachedGeneratorEntry>>>,
        idx_cache: &Mutex<HashMap<PathBuf, Arc<VcIndex>>>,
    ) -> Result<Self, String> {
        let VoiceEngineConfig::RvcOnnx {
            model_path,
            index_path,
            pitch_semitones,
            index_rate,
            protect,
            sample_rate,
            version,
            has_f0,
        } = &profile.engine
        else {
            return Err(format!("Профиль '{}' не является RVC ONNX", profile.id));
        };

        let onnx_full = resolve_path(root_dir, model_path);
        let cache_key = GeneratorCacheKey {
            path: onnx_full.clone(),
            use_gpu_directml: rvc_cfg.use_gpu_directml,
            use_fp16: rvc_cfg.use_fp16,
            gpu_device_id: rvc_cfg.gpu_device_id,
            cpu_threads: rvc_cfg.cpu_threads,
        };
        let cached_gen = gen_cache
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned());

        let gen_entry = if let Some(entry) = cached_gen {
            entry
        } else {
            let (mut session, backend) = build_ort_session(
                &onnx_full,
                rvc_cfg.use_gpu_directml,
                rvc_cfg.use_fp16,
                rvc_cfg.gpu_device_id,
                rvc_cfg.cpu_threads,
            )?;

            let meta = load_voice_meta(&onnx_full);
            if let Some(ref m) = meta {
                m.validate()?;
            }

            let resolved_version = meta
                .as_ref()
                .and_then(|m| m.version.clone())
                .unwrap_or_else(|| version.clone());
            let phone_dim = meta
                .as_ref()
                .and_then(|m| m.phone_dim)
                .unwrap_or_else(|| if resolved_version == "v1" { 256 } else { 768 });
            let inter_channels = meta
                .as_ref()
                .and_then(|m| m.inter_channels)
                .unwrap_or(192);
            let resolved_has_f0 = meta.as_ref().and_then(|m| m.has_f0).unwrap_or(*has_f0);
            let resolved_sr = meta
                .as_ref()
                .and_then(|m| m.sample_rate)
                .unwrap_or(*sample_rate);
            let hop_length = meta
                .as_ref()
                .and_then(|m| m.hop_length)
                .unwrap_or((resolved_sr / 100) as usize);
            let external_har = meta
                .as_ref()
                .and_then(|m| m.external_har)
                .unwrap_or_else(|| session.inputs.iter().any(|i| i.name == "har"));

            let (_, _, _, _, _, window_ms) = compute_window_params(rvc_cfg);
            let warmup_frames = ((window_ms as usize) / 10).max(20);

            warmup_generator(
                &mut session,
                warmup_frames,
                phone_dim,
                inter_channels,
                hop_length,
                resolved_has_f0,
                external_har,
            )?;

            println!(
                "[rvc-engine] Голос '{}' загружен в кэш ({}, RVC {}, {} Гц, f0={}, external_har={}, warmup_T={})",
                profile.name, backend, resolved_version, resolved_sr, resolved_has_f0, external_har, warmup_frames
            );

            let entry = Arc::new(CachedGeneratorEntry {
                session: Arc::new(Mutex::new(session)),
                backend,
                external_har,
                phone_dim,
                inter_channels,
                hop_length,
                has_f0: resolved_has_f0,
                model_sample_rate: resolved_sr,
            });
            if let Ok(mut guard) = gen_cache.lock() {
                guard.insert(cache_key, Arc::clone(&entry));
            }
            entry
        };

        let index = if let Some(idx_str) = index_path {
            if !idx_str.trim().is_empty() && *index_rate > 1e-4 {
                let idx_full = resolve_path(root_dir, idx_str);
                let cached_idx = idx_cache
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&idx_full).cloned());
                if let Some(vcidx) = cached_idx {
                    Some(vcidx)
                } else {
                    match VcIndex::load(&idx_full) {
                        Ok(vcidx) => {
                            println!(
                                "[rvc-engine] Индекс загружен в кэш: {} ({} векторов, {} кластеров)",
                                idx_full.display(),
                                vcidx.n_vectors(),
                                vcidx.n_clusters()
                            );
                            let arc_idx = Arc::new(vcidx);
                            if let Ok(mut guard) = idx_cache.lock() {
                                guard.insert(idx_full, Arc::clone(&arc_idx));
                            }
                            Some(arc_idx)
                        }
                        Err(err) => {
                            eprintln!(
                                "[rvc-engine] Предупреждение: не удалось загрузить индекс ({}), работаем без него.",
                                err
                            );
                            None
                        }
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        Ok(Self {
            id: profile.id.clone(),
            name: profile.name.clone(),
            session: Arc::clone(&gen_entry.session),
            backend: gen_entry.backend,
            index,
            external_har: gen_entry.external_har,
            phone_dim: gen_entry.phone_dim,
            inter_channels: gen_entry.inter_channels,
            hop_length: gen_entry.hop_length,
            has_f0: gen_entry.has_f0,
            model_sample_rate: gen_entry.model_sample_rate,
            pitch_semitones: *pitch_semitones,
            index_rate: *index_rate,
            protect: *protect,
            live_params: Arc::new(RvcLiveParams::new(*pitch_semitones, *index_rate, *protect, 0.65)),
        })
    }
}

/// Синтезирует вход возбуждения `har` (`[1, T * hop, 1]`) для `GeneratorNSF` на чистом Rust (~0.05 мс).
pub fn synthesize_external_har(
    pitchf: &[f32],
    sr: u32,
    hop: usize,
    rng: &mut FastNormalRng,
) -> Vec<f32> {
    let total = pitchf.len() * hop;
    let mut har = vec![0.0f32; total];
    rng.fill_normal(&mut har);

    let inv_sr = 1.0f64 / (sr.max(8_000) as f64);
    let two_pi = 2.0f64 * std::f64::consts::PI;
    let sine_amp = 0.1f32;
    let noise_std_voiced = 0.003f32;
    let noise_std_unvoiced = sine_amp / 3.0;

    let mut phase_cycles = 0.0f64;
    for (t, &f0_hz) in pitchf.iter().enumerate() {
        let base = t * hop;
        if f0_hz > 0.0 {
            let step = (f0_hz as f64) * inv_sr;
            for i in 0..hop {
                phase_cycles += step;
                phase_cycles -= phase_cycles.floor();
                let sine = (phase_cycles * two_pi).sin() as f32 * sine_amp;
                let noise = har[base + i] * noise_std_voiced;
                har[base + i] = sine + noise;
            }
        } else {
            for i in 0..hop {
                har[base + i] *= noise_std_unvoiced;
            }
        }
    }
    har
}

fn warmup_generator(
    session: &mut Session,
    t: usize,
    phone_dim: usize,
    inter_channels: usize,
    hop_length: usize,
    has_f0: bool,
    external_har: bool,
) -> Result<(), String> {
    let phone_t =
        Tensor::from_array((vec![1i64, t as i64, phone_dim as i64], vec![0.0f32; t * phone_dim]))
            .map_err(|e| e.to_string())?;
    let ds_t = Tensor::from_array((vec![1i64], vec![0i64])).map_err(|e| e.to_string())?;
    let rnd_t = Tensor::from_array((
        vec![1i64, inter_channels as i64, t as i64],
        vec![0.0f32; inter_channels * t],
    ))
    .map_err(|e| e.to_string())?;

    if has_f0 {
        let pitch_t =
            Tensor::from_array((vec![1i64, t as i64], vec![1i64; t])).map_err(|e| e.to_string())?;
        if external_har {
            let har_len = t * hop_length;
            let har_t =
                Tensor::from_array((vec![1i64, har_len as i64, 1i64], vec![0.0f32; har_len]))
                    .map_err(|e| e.to_string())?;
            session.run(ort::inputs![
                "phone" => phone_t,
                "pitch" => pitch_t,
                "har" => har_t,
                "ds" => ds_t,
                "rnd" => rnd_t,
            ]).map_err(|e| format!("Ошибка прогрева генератора (external_har): {}", e))?;
        } else {
            let lengths_t =
                Tensor::from_array((vec![1i64], vec![t as i64])).map_err(|e| e.to_string())?;
            let pitchf_t = Tensor::from_array((vec![1i64, t as i64], vec![0.0f32; t]))
                .map_err(|e| e.to_string())?;
            session.run(ort::inputs![
                "phone" => phone_t,
                "phone_lengths" => lengths_t,
                "pitch" => pitch_t,
                "pitchf" => pitchf_t,
                "ds" => ds_t,
                "rnd" => rnd_t,
            ]).map_err(|e| format!("Ошибка прогрева генератора (f0): {}", e))?;
        }
    } else if external_har {
        session.run(ort::inputs![
            "phone" => phone_t,
            "ds" => ds_t,
            "rnd" => rnd_t,
        ]).map_err(|e| format!("Ошибка прогрева генератора (no-f0 external_har): {}", e))?;
    } else {
        let lengths_t =
            Tensor::from_array((vec![1i64], vec![t as i64])).map_err(|e| e.to_string())?;
        session.run(ort::inputs![
            "phone" => phone_t,
            "phone_lengths" => lengths_t,
            "ds" => ds_t,
            "rnd" => rnd_t,
        ]).map_err(|e| format!("Ошибка прогрева генератора (no-f0): {}", e))?;
    }
    Ok(())
}

/// Общие базовые нейросети (ContentVec v2/v1 + RMVPE), загружаются ОДИН РАЗ на всё приложение.
/// По умолчанию обе сети работают на CPU (не конкурируют с играми/браузером за GPU и экономят ~700 МБ VRAM),
/// а на видеокарте остаётся только компактный 55-МБ генератор в отдельном потоке конвейера.
type Stage1VecOutput = (Vec<f32>, usize, f32);
type Stage1F0Output = (Vec<i64>, Vec<f32>, f32);

struct Stage1VecRaw {
    result: Result<(Vec<f32>, usize), String>,
    dur_us: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct F0SubTimings {
    mel_us: Option<u64>,
    lock_wait_us: Option<u64>,
    ort_inference_us: Option<u64>,
    extraction_us: Option<u64>,
    decode_us: Option<u64>,
    quantize_us: Option<u64>,
    yin_us: Option<u64>,
    failed_stage: Option<F0SubStage>,
}

impl F0SubTimings {
    fn record_into(&self, block_id: u64, telemetry: &TelemetrySender) {
        let completed = [
            (F0SubStage::Mel, self.mel_us),
            (F0SubStage::LockWait, self.lock_wait_us),
            (F0SubStage::OrtInference, self.ort_inference_us),
            (F0SubStage::Extraction, self.extraction_us),
            (F0SubStage::Decode, self.decode_us),
            (F0SubStage::Quantize, self.quantize_us),
            (F0SubStage::Yin, self.yin_us),
        ];
        for (stage, maybe_us) in completed {
            if let Some(us) = maybe_us {
                telemetry.record_f0_sub(block_id, stage, us, StageOutcome::Ok);
            }
        }
        if let Some(failed) = self.failed_stage {
            telemetry.record_f0_sub(block_id, failed, 0, StageOutcome::Error);
        }
    }
}

#[inline]
fn elapsed_us(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

struct Stage1F0Raw {
    result: Result<(Vec<i64>, Vec<f32>), String>,
    dur_us: u64,
    skipped: bool,
    sub_timings: F0SubTimings,
}

struct DrainOnDrop<'a> {
    telemetry: &'a TelemetryCollector,
    scope: TelemetryScope,
}

impl Drop for DrainOnDrop<'_> {
    fn drop(&mut self) {
        let _ = self.telemetry.try_drain_scope(self.scope);
    }
}

#[inline]
fn should_update_live_stats(scope: TelemetryScope) -> bool {
    scope == TelemetryScope::Live
}

fn resolve_stage1_join_results(
    vec_join: thread::Result<Stage1VecRaw>,
    f0_join: thread::Result<Stage1F0Raw>,
    block_id: u64,
    telemetry: &TelemetrySender,
) -> (Result<Stage1VecOutput, String>, Result<Stage1F0Output, String>) {
    let vec_outcome = match vec_join {
        Ok(Stage1VecRaw {
            result: Ok((feats, frames_50)),
            dur_us,
        }) => {
            if frames_50 == 0 {
                telemetry.record_stage(
                    block_id,
                    TelemetryStage::ContentVec,
                    dur_us,
                    StageOutcome::Error,
                );
                Err("ContentVec вернул 0 кадров".to_string())
            } else {
                telemetry.record_stage(
                    block_id,
                    TelemetryStage::ContentVec,
                    dur_us,
                    StageOutcome::Ok,
                );
                Ok((feats, frames_50, (dur_us as f32) / 1000.0))
            }
        }
        Ok(Stage1VecRaw {
            result: Err(err),
            dur_us,
        }) => {
            telemetry.record_stage(
                block_id,
                TelemetryStage::ContentVec,
                dur_us,
                StageOutcome::Error,
            );
            Err(err)
        }
        Err(_) => {
            telemetry.record_stage(block_id, TelemetryStage::ContentVec, 0, StageOutcome::Error);
            Err("ContentVec thread panic".to_string())
        }
    };

    let f0_outcome = match f0_join {
        Ok(Stage1F0Raw {
            result: Ok((pitch, pitchf)),
            dur_us,
            skipped,
            sub_timings,
        }) => {
            if skipped {
                telemetry.record_stage(block_id, TelemetryStage::F0, 0, StageOutcome::Skipped);
            } else {
                telemetry.record_stage(block_id, TelemetryStage::F0, dur_us, StageOutcome::Ok);
                sub_timings.record_into(block_id, telemetry);
            }
            Ok((pitch, pitchf, (dur_us as f32) / 1000.0))
        }
        Ok(Stage1F0Raw {
            result: Err(err),
            dur_us,
            sub_timings,
            ..
        }) => {
            telemetry.record_stage(block_id, TelemetryStage::F0, dur_us, StageOutcome::Error);
            sub_timings.record_into(block_id, telemetry);
            Err(err)
        }
        Err(_) => {
            telemetry.record_stage(block_id, TelemetryStage::F0, 0, StageOutcome::Error);
            Err("F0 thread panic".to_string())
        }
    };

    (vec_outcome, f0_outcome)
}

const STAGE1_CPU_PROFILE_ENV: &str = "VOICECHANGE_STAGE1_CPU_PROFILE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stage1CpuPlan {
    profile_name: &'static str,
    vec_threads: usize,
    rmvpe_threads: usize,
    vec_allow_spinning: Option<bool>,
    rmvpe_allow_spinning: Option<bool>,
    unknown_env_value: bool,
    ignored_non_cpu_parallel: bool,
}

impl Stage1CpuPlan {
    fn allow_spinning_label(opt: Option<bool>) -> &'static str {
        match opt {
            None => "default (enabled)",
            Some(true) => "true (1)",
            Some(false) => "false (0)",
        }
    }

    fn candidate_i(unknown_env_value: bool) -> Self {
        Self {
            profile_name: "candidate_i",
            vec_threads: 6,
            rmvpe_threads: 4,
            vec_allow_spinning: Some(false),
            rmvpe_allow_spinning: Some(false),
            unknown_env_value,
            ignored_non_cpu_parallel: false,
        }
    }
}

fn resolve_stage1_cpu_plan(
    cfg: &RvcGlobalConfig,
    vec_use_dml: bool,
    f0_use_dml: bool,
    raw_env: Option<&str>,
) -> Stage1CpuPlan {
    let cpu_parallel_both = !vec_use_dml && !f0_use_dml && cfg.use_rmvpe;
    let baseline_parallel_threads = (cfg.cpu_threads / 2).clamp(2, 4);
    let non_parallel_threads = cfg.cpu_threads.clamp(1, 6);
    let trimmed = raw_env.map(str::trim).filter(|s| !s.is_empty());

    if !cpu_parallel_both {
        let is_known_profile = trimmed.is_some_and(|v| {
            v.eq_ignore_ascii_case("candidate_i") || v.eq_ignore_ascii_case("baseline_a")
        });
        let unknown_env_value = trimmed.is_some() && !is_known_profile;
        return Stage1CpuPlan {
            profile_name: "standard",
            vec_threads: non_parallel_threads,
            rmvpe_threads: non_parallel_threads,
            vec_allow_spinning: None,
            rmvpe_allow_spinning: None,
            unknown_env_value,
            ignored_non_cpu_parallel: is_known_profile,
        };
    }

    if let Some(v) = trimmed {
        if v.eq_ignore_ascii_case("baseline_a") {
            return Stage1CpuPlan {
                profile_name: "baseline_a",
                vec_threads: baseline_parallel_threads,
                rmvpe_threads: baseline_parallel_threads,
                vec_allow_spinning: None,
                rmvpe_allow_spinning: None,
                unknown_env_value: false,
                ignored_non_cpu_parallel: false,
            };
        }
        let unknown_env_value = !v.eq_ignore_ascii_case("candidate_i");
        return Stage1CpuPlan::candidate_i(unknown_env_value);
    }

    Stage1CpuPlan::candidate_i(false)
}

pub struct SharedRvcRuntime {
    pub cfg: RvcGlobalConfig,
    pub root_dir: PathBuf,
    vec_v2: Option<(Mutex<Session>, &'static str)>,
    vec_v1: Option<(Mutex<Session>, &'static str)>,
    rmvpe: Option<(Mutex<Session>, &'static str)>,
    mel: RmvpeMelExtractor,
    stage1_cpu_plan: Stage1CpuPlan,
    pub live_stats: Mutex<RvcLiveStats>,
    telemetry: Arc<TelemetryCollector>,
    next_block_id: Arc<AtomicU64>,
}

impl SharedRvcRuntime {
    pub fn load(root_dir: &Path, cfg: RvcGlobalConfig) -> Result<Self, String> {
        let base_dir = resolve_path(root_dir, &cfg.base_models_dir);
        let exe_base_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(&cfg.base_models_dir)));
        let find_base = |filename: &str| -> PathBuf {
            let primary = base_dir.join(filename);
            if primary.is_file() {
                return primary;
            }
            if let Some(ref alt_dir) = exe_base_dir {
                let alt = alt_dir.join(filename);
                if alt.is_file() {
                    return alt;
                }
            }
            primary
        };
        let v2_path = find_base("vec-768-layer-12.onnx");
        let v1_path = find_base("vec-256-layer-9.onnx");
        let rmvpe_path = find_base("rmvpe.onnx");

        // По умолчанию ("auto" или "cpu") ContentVec и RMVPE работают на CPU —
        // это полностью изолирует Stage 1 от загруженности GPU в играх/Chrome.
        let vec_use_dml = match cfg.contentvec_backend.to_ascii_lowercase().as_str() {
            "directml" | "gpu" => cfg.use_gpu_directml,
            _ => false,
        };
        let f0_use_dml = match cfg.f0_backend.to_ascii_lowercase().as_str() {
            "directml" | "gpu" => cfg.use_gpu_directml,
            _ => false,
        };

        let raw_profile_env = std::env::var(STAGE1_CPU_PROFILE_ENV).ok();
        let stage1_cpu_plan =
            resolve_stage1_cpu_plan(&cfg, vec_use_dml, f0_use_dml, raw_profile_env.as_deref());
        if stage1_cpu_plan.unknown_env_value {
            vc_core::log_warn(
                "rvc-engine",
                format!(
                    "Неизвестное значение {}='{}' — используется профиль по умолчанию {} ({}/{}, allow_spinning={}).",
                    STAGE1_CPU_PROFILE_ENV,
                    raw_profile_env.as_deref().unwrap_or(""),
                    stage1_cpu_plan.profile_name,
                    stage1_cpu_plan.vec_threads,
                    stage1_cpu_plan.rmvpe_threads,
                    Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.vec_allow_spinning),
                ),
            );
        } else if stage1_cpu_plan.ignored_non_cpu_parallel {
            vc_core::log_warn(
                "rvc-engine",
                format!(
                    "{}='{}' проигнорирован, так как Stage 1 не работает в параллельном CPU-режиме (vec_dml={}, f0_dml={}, use_rmvpe={}).",
                    STAGE1_CPU_PROFILE_ENV,
                    raw_profile_env.as_deref().unwrap_or(""),
                    vec_use_dml,
                    f0_use_dml,
                    cfg.use_rmvpe,
                ),
            );
        }
        vc_core::log_info(
            "rvc-engine",
            format!(
                "Stage1 CPU profile: {} (env={} | ContentVec: intra_op={}, allow_spinning={} | RMVPE: intra_op={}, allow_spinning={})",
                stage1_cpu_plan.profile_name,
                raw_profile_env.as_deref().unwrap_or("<unset>"),
                stage1_cpu_plan.vec_threads,
                Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.vec_allow_spinning),
                stage1_cpu_plan.rmvpe_threads,
                Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.rmvpe_allow_spinning),
            ),
        );

        let (_, _, _, _, _, window_ms) = compute_window_params(&cfg);
        let warmup_16k = (window_ms as usize) * 16;

        let vec_v2 = if v2_path.exists() {
            let (mut sess, backend) = build_ort_session_with_spinning(
                &v2_path,
                vec_use_dml,
                false,
                cfg.gpu_device_id,
                stage1_cpu_plan.vec_threads,
                stage1_cpu_plan.vec_allow_spinning,
            )?;
            let dummy_len = warmup_16k + 320;
            let dummy = Tensor::from_array((vec![1i64, dummy_len as i64], vec![0.0f32; dummy_len]))
                .map_err(|e| e.to_string())?;
            let _ = sess.run(ort::inputs!["source" => dummy]);
            let v2_msg = format!(
                "CPU-сессия ContentVec v2 загружена (profile={}, backend={}, intra_op={}, allow_spinning={}): {}",
                stage1_cpu_plan.profile_name,
                backend,
                stage1_cpu_plan.vec_threads,
                Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.vec_allow_spinning),
                v2_path.display()
            );
            vc_core::log_info("rvc-engine", &v2_msg);
            println!("[rvc-engine] {}", v2_msg);
            Some((Mutex::new(sess), backend))
        } else {
            eprintln!(
                "[rvc-engine] Не найден {} — RVC v2 модели не смогут работать!",
                v2_path.display()
            );
            None
        };

        let vec_v1 = if v1_path.exists() {
            match build_ort_session_with_spinning(
                &v1_path,
                vec_use_dml,
                false,
                cfg.gpu_device_id,
                stage1_cpu_plan.vec_threads,
                stage1_cpu_plan.vec_allow_spinning,
            ) {
                Ok((sess, backend)) => {
                    let v1_msg = format!(
                        "CPU-сессия ContentVec v1 загружена (profile={}, backend={}, intra_op={}, allow_spinning={}): {}",
                        stage1_cpu_plan.profile_name,
                        backend,
                        stage1_cpu_plan.vec_threads,
                        Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.vec_allow_spinning),
                        v1_path.display()
                    );
                    vc_core::log_info("rvc-engine", &v1_msg);
                    println!("[rvc-engine] {}", v1_msg);
                    Some((Mutex::new(sess), backend))
                }
                Err(e) => {
                    eprintln!("[rvc-engine] Не удалось загрузить RVC v1 энкодер: {}", e);
                    None
                }
            }
        } else {
            None
        };

        let mel = RmvpeMelExtractor::new();
        let rmvpe = if cfg.use_rmvpe && rmvpe_path.exists() {
            match build_ort_session_with_spinning(
                &rmvpe_path,
                f0_use_dml,
                false,
                cfg.gpu_device_id,
                stage1_cpu_plan.rmvpe_threads,
                stage1_cpu_plan.rmvpe_allow_spinning,
            ) {
                Ok((mut sess, backend)) => {
                    let (dummy_mel, _, pad_t) = mel.compute_mel(&vec![0.0f32; warmup_16k]);
                    if let Ok(t) = Tensor::from_array((vec![1i64, 128, pad_t as i64], dummy_mel)) {
                        let _ = sess.run(ort::inputs!["input" => t]);
                    }
                    let f0_msg = format!(
                        "CPU-сессия RMVPE загружена (profile={}, backend={}, intra_op={}, allow_spinning={}): {}",
                        stage1_cpu_plan.profile_name,
                        backend,
                        stage1_cpu_plan.rmvpe_threads,
                        Stage1CpuPlan::allow_spinning_label(stage1_cpu_plan.rmvpe_allow_spinning),
                        rmvpe_path.display()
                    );
                    vc_core::log_info("rvc-engine", &f0_msg);
                    println!("[rvc-engine] {}", f0_msg);
                    Some((Mutex::new(sess), backend))
                }
                Err(e) => {
                    eprintln!(
                        "[rvc-engine] Не удалось загрузить RMVPE ({}), используется быстрый YIN.",
                        e
                    );
                    None
                }
            }
        } else {
            if cfg.use_rmvpe {
                eprintln!(
                    "[rvc-engine] rmvpe.onnx не найден в {} — используется встроенный YIN.",
                    base_dir.display()
                );
            }
            None
        };

        let vec_tag = vec_v2
            .as_ref()
            .map(|(_, b)| *b)
            .unwrap_or("отсутствует")
            .to_string();
        let f0_tag = rmvpe
            .as_ref()
            .map(|(_, b)| *b)
            .unwrap_or("YIN-CPU")
            .to_string();
        let block_ms = cfg.block_ms;
        Ok(Self {
            cfg,
            root_dir: root_dir.to_path_buf(),
            vec_v2,
            vec_v1,
            rmvpe,
            mel,
            stage1_cpu_plan,
            live_stats: Mutex::new(RvcLiveStats {
                block_ms,
                vec_backend: vec_tag,
                f0_backend: f0_tag,
                gen_backend: "DirectML-FP16".to_string(),
                ..RvcLiveStats::default()
            }),
            telemetry: Arc::new(TelemetryCollector::default()),
            next_block_id: Arc::new(AtomicU64::new(1)),
        })
    }

    pub fn has_encoder(&self, phone_dim: usize) -> bool {
        if phone_dim == 256 {
            self.vec_v1.is_some()
        } else {
            self.vec_v2.is_some()
        }
    }

    pub fn backend_summary(&self) -> String {
        let v2 = self.vec_v2.as_ref().map(|(_, b)| *b).unwrap_or("отсутствует");
        let f0 = self.rmvpe.as_ref().map(|(_, b)| *b).unwrap_or("YIN-CPU");
        format!("ContentVec={}, F0={}", v2, f0)
    }

    #[inline]
    pub(crate) fn next_block_id(&self) -> u64 {
        self.next_block_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn telemetry_stage_snapshot(
        &self,
        scope: TelemetryScope,
        stage: TelemetryStage,
    ) -> StageStatsSnapshot {
        self.telemetry.stage_snapshot(scope, stage)
    }

    pub fn telemetry_f0_sub_snapshot(
        &self,
        scope: TelemetryScope,
        sub_stage: F0SubStage,
    ) -> StageStatsSnapshot {
        self.telemetry.f0_sub_snapshot(scope, sub_stage)
    }

    pub fn f0_profile_summary(&self) -> String {
        let (block_ms, extra_ms, _right_pad, _fade, _search, window_ms) =
            compute_window_params(&self.cfg);
        let raw_frames = ((window_ms as usize) * 16) / 160 + 1;
        let padded_frames = raw_frames.div_ceil(32) * 32;
        let backend = match self.rmvpe.as_ref() {
            Some((_, b)) => format!("RMVPE ({})", b),
            None => "YIN-CPU".to_string(),
        };
        let spin_tag = match self.stage1_cpu_plan.rmvpe_allow_spinning {
            None => "def",
            Some(true) => "on",
            Some(false) => "off",
        };
        format!(
            "{} | block={} мс, extra={} мс, окно={} мс (mel={}→{} кадров) | S1={} ({}/{}, spin={})",
            backend,
            block_ms,
            extra_ms,
            window_ms,
            raw_frames,
            padded_frames,
            self.stage1_cpu_plan.profile_name,
            self.stage1_cpu_plan.vec_threads,
            self.stage1_cpu_plan.rmvpe_threads,
            spin_tag
        )
    }

    pub fn telemetry_dropped_events(&self, scope: TelemetryScope) -> u64 {
        self.telemetry.dropped_events(scope)
    }

    pub fn set_telemetry_enabled(&self, enabled: bool) {
        self.telemetry.set_enabled(enabled);
    }

    pub fn is_telemetry_enabled(&self) -> bool {
        self.telemetry.is_enabled()
    }

    pub fn reset_telemetry(&self, scope: TelemetryScope) {
        self.telemetry.reset_scope(scope);
    }

    fn select_encoder(
        &self,
        dim: usize,
        block_id: u64,
        telemetry: &TelemetrySender,
    ) -> Result<&Mutex<Session>, String> {
        if dim == 256 {
            match self.vec_v1.as_ref() {
                Some((m, _)) => Ok(m),
                None => {
                    telemetry.record_stage(
                        block_id,
                        TelemetryStage::ContentVec,
                        0,
                        StageOutcome::Error,
                    );
                    Err("Не загружен vec-256-layer-9.onnx для RVC v1".to_string())
                }
            }
        } else {
            match self.vec_v2.as_ref() {
                Some((m, _)) => Ok(m),
                None => {
                    telemetry.record_stage(
                        block_id,
                        TelemetryStage::ContentVec,
                        0,
                        StageOutcome::Error,
                    );
                    Err("Не загружен vec-768-layer-12.onnx для RVC v2".to_string())
                }
            }
        }
    }

    /// Ступень 1 конвейера (CPU): параллельно считает ContentVec и RMVPE/YIN + индекс `.vcidx`.
    pub fn run_stage1_features(
        &self,
        audio_16k: &[f32],
        voice: &VoiceModelAsset,
    ) -> Result<(Stage1Features, Stage1Timings), String> {
        let _drain = DrainOnDrop {
            telemetry: &self.telemetry,
            scope: TelemetryScope::Bench,
        };
        let block_id = self.next_block_id();
        self.run_stage1_features_instrumented(
            audio_16k,
            voice,
            block_id,
            self.telemetry.sender_ref(TelemetryScope::Bench),
        )
    }

    fn run_stage1_features_instrumented(
        &self,
        audio_16k: &[f32],
        voice: &VoiceModelAsset,
        block_id: u64,
        telemetry: &TelemetrySender,
    ) -> Result<(Stage1Features, Stage1Timings), String> {
        let t_s1 = Instant::now();
        let target_frames = (audio_16k.len() / 160).max(2);
        let dim = voice.phone_dim;

        let t_par = Instant::now();
        let encoder_mutex = self.select_encoder(dim, block_id, telemetry)?;

        let (vec_join, f0_join) = thread::scope(|scope| {
            let h_vec = scope.spawn(|| -> Stage1VecRaw {
                let t0 = Instant::now();
                let result = (|| -> Result<(Vec<f32>, usize), String> {
                    let mut padded_16k = vec![0.0f32; audio_16k.len() + 320];
                    padded_16k[160..160 + audio_16k.len()].copy_from_slice(audio_16k);
                    let src_t =
                        Tensor::from_array((vec![1i64, padded_16k.len() as i64], padded_16k))
                            .map_err(|e| e.to_string())?;
                    let mut guard = encoder_mutex.lock().unwrap_or_else(|e| e.into_inner());
                    let outputs = guard
                        .run(ort::inputs!["source" => src_t])
                        .map_err(|e| format!("ContentVec run error: {}", e))?;
                    let (shape, data) = outputs["embed"]
                        .try_extract_tensor::<f32>()
                        .map_err(|e| format!("ContentVec extract error: {}", e))?;
                    let t50 = shape.get(1).copied().unwrap_or(0) as usize;
                    Ok((data.to_vec(), t50))
                })();
                let dur_us = u64::try_from(t0.elapsed().as_micros()).unwrap_or(u64::MAX);
                Stage1VecRaw { result, dur_us }
            });

            let h_f0 = scope.spawn(|| -> Stage1F0Raw {
                if !voice.has_f0 {
                    let f0_hz = vec![0.0f32; target_frames];
                    let (pitch, pitchf) =
                        shift_and_quantize_f0(&f0_hz, voice.live_params.pitch_semitones());
                    return Stage1F0Raw {
                        result: Ok((pitch, pitchf)),
                        dur_us: 0,
                        skipped: true,
                        sub_timings: F0SubTimings::default(),
                    };
                }
                let t_total_start = Instant::now();
                let mut sub = F0SubTimings::default();
                if let Some((ref rmvpe_mutex, _)) = self.rmvpe {
                    let (mel_data, _raw_t, pad_t) = self.mel.compute_mel(audio_16k);
                    let t_mel_end = Instant::now();
                    sub.mel_us = Some(elapsed_us(t_total_start, t_mel_end));

                    let mel_t = match Tensor::from_array((
                        vec![1i64, 128, pad_t as i64],
                        mel_data,
                    )) {
                        Ok(t) => t,
                        Err(e) => {
                            return Stage1F0Raw {
                                result: Err(e.to_string()),
                                dur_us: elapsed_us(t_total_start, Instant::now()),
                                skipped: false,
                                sub_timings: sub,
                            };
                        }
                    };

                    let hidden = {
                        let t_lock_start = Instant::now();
                        let mut guard = rmvpe_mutex.lock().unwrap_or_else(|e| e.into_inner());
                        let t_lock_end = Instant::now();
                        sub.lock_wait_us = Some(elapsed_us(t_lock_start, t_lock_end));

                        let outputs = match guard.run(ort::inputs!["input" => mel_t]) {
                            Ok(out) => out,
                            Err(e) => {
                                sub.failed_stage = Some(F0SubStage::OrtInference);
                                return Stage1F0Raw {
                                    result: Err(format!("RMVPE run error: {}", e)),
                                    dur_us: elapsed_us(t_total_start, Instant::now()),
                                    skipped: false,
                                    sub_timings: sub,
                                };
                            }
                        };
                        let t_run_end = Instant::now();
                        sub.ort_inference_us = Some(elapsed_us(t_lock_end, t_run_end));

                        let data = match outputs["output"].try_extract_tensor::<f32>() {
                            Ok((_shape, data)) => data.to_vec(),
                            Err(e) => {
                                sub.failed_stage = Some(F0SubStage::Extraction);
                                return Stage1F0Raw {
                                    result: Err(format!("RMVPE extract error: {}", e)),
                                    dur_us: elapsed_us(t_total_start, Instant::now()),
                                    skipped: false,
                                    sub_timings: sub,
                                };
                            }
                        };
                        let t_ext_end = Instant::now();
                        sub.extraction_us = Some(elapsed_us(t_run_end, t_ext_end));
                        data
                    };

                    let t_dec_start = Instant::now();
                    let f0_hz = self.mel.decode_f0(&hidden, target_frames, 0.03);
                    let t_dec_end = Instant::now();
                    sub.decode_us = Some(elapsed_us(t_dec_start, t_dec_end));

                    let (pitch, pitchf) =
                        shift_and_quantize_f0(&f0_hz, voice.live_params.pitch_semitones());
                    let t_q_end = Instant::now();
                    sub.quantize_us = Some(elapsed_us(t_dec_end, t_q_end));

                    Stage1F0Raw {
                        result: Ok((pitch, pitchf)),
                        dur_us: elapsed_us(t_total_start, t_q_end),
                        skipped: false,
                        sub_timings: sub,
                    }
                } else {
                    let f0_hz = estimate_f0_yin(audio_16k, target_frames);
                    let t_yin_end = Instant::now();
                    sub.yin_us = Some(elapsed_us(t_total_start, t_yin_end));

                    let (pitch, pitchf) =
                        shift_and_quantize_f0(&f0_hz, voice.live_params.pitch_semitones());
                    let t_q_end = Instant::now();
                    sub.quantize_us = Some(elapsed_us(t_yin_end, t_q_end));

                    Stage1F0Raw {
                        result: Ok((pitch, pitchf)),
                        dur_us: elapsed_us(t_total_start, t_q_end),
                        skipped: false,
                        sub_timings: sub,
                    }
                }
            });

            (h_vec.join(), h_f0.join())
        });

        let parallel_enc_f0_ms = t_par.elapsed().as_secs_f32() * 1000.0;
        let (vec_outcome, f0_outcome) =
            resolve_stage1_join_results(vec_join, f0_join, block_id, telemetry);
        let (feats_50_orig, frames_50, contentvec_ms) = vec_outcome?;
        let (pitch, pitchf, f0_ms) = f0_outcome?;

        let t_idx = Instant::now();
        let cur_index_rate = voice.live_params.index_rate();
        let (feats_50_blended, idx_used) = if let Some(ref idx) = voice.index {
            if idx.dim() == dim && cur_index_rate > 1e-4 {
                (
                    idx.blend_features(
                        &feats_50_orig,
                        frames_50,
                        cur_index_rate,
                        self.cfg.index_nprobe,
                        self.cfg.cpu_threads,
                    ),
                    true,
                )
            } else {
                (feats_50_orig.clone(), false)
            }
        } else {
            (feats_50_orig.clone(), false)
        };
        let idx_us = u64::try_from(t_idx.elapsed().as_micros()).unwrap_or(u64::MAX);
        let index_ms = (idx_us as f32) / 1000.0;
        if idx_used {
            telemetry.record_stage(block_id, TelemetryStage::VcIndex, idx_us, StageOutcome::Ok);
        } else {
            telemetry.record_stage(block_id, TelemetryStage::VcIndex, 0, StageOutcome::Skipped);
        }

        let protect = voice.live_params.protect().clamp(0.0, 0.5);
        let apply_protect = voice.index.is_some() && cur_index_rate > 1e-4 && protect < 0.5;

        let mut phone = vec![0.0f32; target_frames * dim];
        for (t, dst_frame) in phone.chunks_exact_mut(dim).enumerate() {
            let src_idx = (t / 2).min(frames_50 - 1);
            let src_off = src_idx * dim;
            let blended = &feats_50_blended[src_off..src_off + dim];

            if apply_protect && voice.has_f0 && pitchf.get(t).copied().unwrap_or(0.0) < 1.0 {
                let inv_p = 1.0 - protect;
                let orig = &feats_50_orig[src_off..src_off + dim];
                for ((dst, &b), &o) in dst_frame.iter_mut().zip(blended).zip(orig) {
                    *dst = b * protect + o * inv_p;
                }
            } else {
                dst_frame.copy_from_slice(blended);
            }
        }

        let timings = Stage1Timings {
            contentvec_ms,
            f0_ms,
            parallel_enc_f0_ms,
            index_ms,
            stage1_ms: t_s1.elapsed().as_secs_f32() * 1000.0,
        };

        Ok((
            Stage1Features {
                phone,
                pitch,
                pitchf,
                target_frames,
            },
            timings,
        ))
    }

    /// Ступень 2 конвейера (GPU DirectML-FP16): запускает ТОЛЬКО компактный генератор (55 МБ).
    pub fn run_stage2_generator(
        &self,
        feats: Stage1Features,
        voice: &VoiceModelAsset,
        rng: &mut FastNormalRng,
    ) -> Result<(Vec<f32>, f32), String> {
        let _drain = DrainOnDrop {
            telemetry: &self.telemetry,
            scope: TelemetryScope::Bench,
        };
        let block_id = self.next_block_id();
        self.run_stage2_generator_instrumented(
            feats,
            voice,
            rng,
            block_id,
            self.telemetry.sender_ref(TelemetryScope::Bench),
        )
    }

    fn run_stage2_generator_instrumented(
        &self,
        feats: Stage1Features,
        voice: &VoiceModelAsset,
        rng: &mut FastNormalRng,
        block_id: u64,
        telemetry: &TelemetrySender,
    ) -> Result<(Vec<f32>, f32), String> {
        let t_gen = Instant::now();
        let res = (|| -> Result<Vec<f32>, String> {
        let target_frames = feats.target_frames;
        let dim = voice.phone_dim;

        let mut rnd_vec = vec![0.0f32; voice.inter_channels * target_frames];
        rng.fill_normal(&mut rnd_vec);

        let phone_t =
            Tensor::from_array((vec![1i64, target_frames as i64, dim as i64], feats.phone))
                .map_err(|e| e.to_string())?;
        let ds_t = Tensor::from_array((vec![1i64], vec![0i64])).map_err(|e| e.to_string())?;
        let rnd_t = Tensor::from_array((
            vec![1i64, voice.inter_channels as i64, target_frames as i64],
            rnd_vec,
        ))
        .map_err(|e| e.to_string())?;

        let mut audio_out = {
            let mut guard = voice.session.lock().unwrap_or_else(|e| e.into_inner());
            let outputs = if voice.has_f0 {
                let pitch_t = Tensor::from_array((vec![1i64, target_frames as i64], feats.pitch))
                    .map_err(|e| e.to_string())?;
                if voice.external_har {
                    let har_vec = synthesize_external_har(
                        &feats.pitchf,
                        voice.model_sample_rate,
                        voice.hop_length,
                        rng,
                    );
                    let har_len = har_vec.len() as i64;
                    let har_t = Tensor::from_array((vec![1i64, har_len, 1i64], har_vec))
                        .map_err(|e| e.to_string())?;
                    guard
                        .run(ort::inputs![
                            "phone" => phone_t,
                            "pitch" => pitch_t,
                            "har" => har_t,
                            "ds" => ds_t,
                            "rnd" => rnd_t,
                        ])
                        .map_err(|e| format!("RVC generator run error: {}", e))?
                } else {
                    let lengths_t = Tensor::from_array((vec![1i64], vec![target_frames as i64]))
                        .map_err(|e| e.to_string())?;
                    let pitchf_t =
                        Tensor::from_array((vec![1i64, target_frames as i64], feats.pitchf))
                            .map_err(|e| e.to_string())?;
                    guard
                        .run(ort::inputs![
                            "phone" => phone_t,
                            "phone_lengths" => lengths_t,
                            "pitch" => pitch_t,
                            "pitchf" => pitchf_t,
                            "ds" => ds_t,
                            "rnd" => rnd_t,
                        ])
                        .map_err(|e| format!("RVC generator run error: {}", e))?
                }
            } else if voice.external_har {
                guard
                    .run(ort::inputs![
                        "phone" => phone_t,
                        "ds" => ds_t,
                        "rnd" => rnd_t,
                    ])
                    .map_err(|e| format!("RVC generator run error: {}", e))?
            } else {
                let lengths_t = Tensor::from_array((vec![1i64], vec![target_frames as i64]))
                    .map_err(|e| e.to_string())?;
                guard
                    .run(ort::inputs![
                        "phone" => phone_t,
                        "phone_lengths" => lengths_t,
                        "ds" => ds_t,
                        "rnd" => rnd_t,
                    ])
                    .map_err(|e| format!("RVC generator run error: {}", e))?
            };

            let (_shape, data) = outputs["audio"]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("RVC generator extract error: {}", e))?;
            data.to_vec()
        };

        let mut non_finite = 0usize;
        for s in &mut audio_out {
            if !s.is_finite() {
                *s = 0.0;
                non_finite += 1;
            } else {
                *s = s.clamp(-1.0, 1.0);
            }
        }
        if non_finite > 0 {
            static LAST_NAN_WARN: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
            let should_warn = {
                let mut g = LAST_NAN_WARN.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                if g.is_none_or(|prev| now.duration_since(prev) >= std::time::Duration::from_secs(5)) {
                    *g = Some(now);
                    true
                } else {
                    false
                }
            };
            if should_warn {
                vc_core::log_warn(
                    "rvc-engine",
                    format!(
                        "Генератор вернул {} NaN/Inf сэмплов (заменены тишиной; при повторении отключите FP16).",
                        non_finite
                    ),
                );
            }
        }

        Ok(audio_out)
        })();
        let gen_us = u64::try_from(t_gen.elapsed().as_micros()).unwrap_or(u64::MAX);
        match res {
            Ok(audio_out) => {
                telemetry.record_stage(
                    block_id,
                    TelemetryStage::Generator,
                    gen_us,
                    StageOutcome::Ok,
                );
                Ok((audio_out, (gen_us as f32) / 1000.0))
            }
            Err(err) => {
                telemetry.record_stage(
                    block_id,
                    TelemetryStage::Generator,
                    gen_us,
                    StageOutcome::Error,
                );
                Err(err)
            }
        }
    }

    /// Последовательный прогон обеих ступеней (для `rvc-bench` и офлайн-конвертации WAV).
    pub fn run_rvc_chunk(
        &self,
        audio_16k: &[f32],
        voice: &VoiceModelAsset,
        rng: &mut FastNormalRng,
    ) -> Result<(Vec<f32>, ChunkTimings), String> {
        self.run_rvc_chunk_in_scope(audio_16k, voice, rng, TelemetryScope::Bench)
    }

    pub fn run_rvc_chunk_in_scope(
        &self,
        audio_16k: &[f32],
        voice: &VoiceModelAsset,
        rng: &mut FastNormalRng,
        scope: TelemetryScope,
    ) -> Result<(Vec<f32>, ChunkTimings), String> {
        let _drain = DrainOnDrop {
            telemetry: &self.telemetry,
            scope,
        };
        let t_total = Instant::now();
        let block_id = self.next_block_id();
        let sender = self.telemetry.sender_ref(scope);
        let (feats, s1) =
            self.run_stage1_features_instrumented(audio_16k, voice, block_id, sender)?;
        let target_frames = feats.target_frames;
        let (audio_out, generator_ms) =
            self.run_stage2_generator_instrumented(feats, voice, rng, block_id, sender)?;

        let timings = ChunkTimings {
            contentvec_ms: s1.contentvec_ms,
            f0_ms: s1.f0_ms,
            parallel_enc_f0_ms: s1.parallel_enc_f0_ms,
            index_ms: s1.index_ms,
            stage1_ms: s1.stage1_ms,
            generator_ms,
            total_ms: t_total.elapsed().as_secs_f32() * 1000.0,
            frames_100hz: target_frames,
            out_samples: audio_out.len(),
        };
        Ok((audio_out, timings))
    }
}

/// Плавный RVC RMS-огибатель на 64-мс окне (шаг 20 мс, как в оригинальном RVC).
pub fn apply_rms_envelope(input_16k: &[f32], gen_audio: &mut [f32], rms_mix_rate: f32) {
    let n_in = input_16k.len();
    let n_out = gen_audio.len();
    if n_in == 0 || n_out == 0 {
        return;
    }

    let mix = rms_mix_rate.clamp(0.0, 1.0);
    let power = 1.0 - mix;
    let hop_in = 320usize;
    let win_in = 1024usize;
    let n_hops = n_in.div_ceil(hop_in).max(1);
    let win_out = ((win_in as u64 * n_out as u64) / (n_in.max(1) as u64)).max(1) as usize;

    let mut scales = vec![0.0f32; n_hops];
    for (h, scale_slot) in scales.iter_mut().enumerate() {
        let c_in = (h * hop_in + hop_in / 2).min(n_in.saturating_sub(1));
        let i0 = c_in.saturating_sub(win_in / 2);
        let i1 = (i0 + win_in).min(n_in).max(i0 + 1);

        let c_out = ((c_in as u64 * n_out as u64) / (n_in.max(1) as u64)) as usize;
        let o0 = c_out.saturating_sub(win_out / 2);
        let o1 = (o0 + win_out).min(n_out).max(o0 + 1);

        let rms_in = (input_16k[i0..i1].iter().map(|&x| x * x).sum::<f32>()
            / ((i1 - i0) as f32)
            + 1e-10)
            .sqrt();
        let rms_out = (gen_audio[o0..o1].iter().map(|&x| x * x).sum::<f32>()
            / ((o1 - o0) as f32)
            + 1e-10)
            .sqrt();

        *scale_slot = if rms_in < 0.0010 {
            0.0
        } else if rms_in < 0.0040 {
            let g = (rms_in - 0.0010) / (0.0040 - 0.0010);
            (rms_in / rms_out.max(1e-4)).clamp(0.0, 1.5).powf(power) * g
        } else {
            (rms_in / rms_out.max(1e-4)).clamp(0.15, 2.0).powf(power)
        };
    }

    for h in 0..n_hops {
        let o_start = (h * n_out) / n_hops;
        let o_end = (((h + 1) * n_out) / n_hops).min(n_out);
        if o_end <= o_start {
            continue;
        }
        let s0 = if h > 0 { scales[h - 1] } else { scales[0] };
        let s1 = scales[h];
        let len = (o_end - o_start) as f32;
        for (idx, s) in gen_audio[o_start..o_end].iter_mut().enumerate() {
            let t = (idx as f32 + 1.0) / len;
            *s *= s0 + (s1 - s0) * t;
        }
    }
}

struct Stage1Job {
    generation: u64,
    block_id: u64,
    /// Сырой моно-блок в частоте потока (48 кГц): ресемплинг и ФВЧ вынесены с аудиопотока в worker_s1!
    block_mono: Vec<f32>,
    /// Предшествующий живой контекст микрофона (48 кГц) при тёплом переключении голоса (L8).
    seed_context_mono: Option<Vec<f32>>,
    stream_sr: u32,
    force_silent: bool,
}

enum Stage2Job {
    Silent {
        generation: u64,
        stream_sr: u32,
    },
    Voice {
        generation: u64,
        block_id: u64,
        audio_16k: Vec<f32>,
        stream_sr: u32,
        feats: Stage1Features,
        s1_timings: Stage1Timings,
    },
}

struct InferenceResult {
    generation: u64,
    stitched_block: Vec<f32>,
    is_silent: bool,
    e2e_ms: f32,
}

/// Запас сверх пикового E2E: масштабируется с `block_ms`, чтобы короткие блоки (60/80 мс)
/// действительно давали низкую сквозную задержку, а длинные (180+ мс) держали максимальный резерв.
#[inline]
fn cushion_headroom_ms(block_ms: u32) -> f32 {
    ((block_ms as f32) * 0.55).clamp(45.0, 85.0)
}

#[inline]
fn min_cushion_ms(block_ms: u32, use_rmvpe: bool) -> f32 {
    if use_rmvpe {
        ((block_ms as f32) + 45.0).clamp(115.0, 180.0)
    } else {
        ((block_ms as f32) + 30.0).clamp(95.0, 150.0)
    }
}

/// Начальный безопасный запас джиттер-буфера для 2-ступенчатого конвейера `S1(CPU) -> S2(GPU)`.
/// Далее `compute_dynamic_cushion_ms` автоматически подстраивает его под реальный `e2e_peak_ms` железа.
#[inline]
fn initial_cushion_ms(block_ms: u32, use_rmvpe: bool) -> f32 {
    if use_rmvpe {
        ((block_ms as f32) + 75.0).clamp(155.0, 260.0)
    } else {
        ((block_ms as f32) + 55.0).clamp(125.0, 220.0)
    }
}

#[inline]
fn compute_dynamic_cushion_ms(
    block_ms: u32,
    use_rmvpe: bool,
    e2e_peak_ms: f32,
    underrun_penalty_ms: f32,
) -> f32 {
    let headroom = cushion_headroom_ms(block_ms);
    let min_c = min_cushion_ms(block_ms, use_rmvpe);
    (e2e_peak_ms + headroom + underrun_penalty_ms).clamp(min_c, 380.0)
}

pub struct RvcVoiceProcessor {
    voice_name: String,
    backend_tag: &'static str,
    block_ms: u32,
    use_rmvpe: bool,
    dynamic_cushion_ms: f32,
    e2e_peak_ms: f32,
    underrun_penalty_ms: f32,
    clean_voice_blocks: u32,
    last_reset_at: Instant,
    last_penalty_bump_at: Instant,
    last_active_at: Instant,
    current_sr: u32,
    input_stream_accum: Vec<f32>,
    pending_seed_context: Option<Vec<f32>>,
    output_fifo: VecDeque<f32>,
    last_out_sample: f32,
    recover_fade_rem: usize,
    underrun_count: Arc<AtomicU64>,
    fifo_ms_bits: Arc<AtomicU32>,
    target_fifo_ms_bits: Arc<AtomicU32>,
    generation: Arc<AtomicU64>,
    next_block_id: Arc<AtomicU64>,
    pending_s1: Arc<AtomicUsize>,
    s1_tx: Option<Sender<Stage1Job>>,
    res_rx: Receiver<InferenceResult>,
    worker_s1: Option<JoinHandle<()>>,
    worker_s2: Option<JoinHandle<()>>,
}

impl RvcVoiceProcessor {
    pub fn new(runtime: Arc<SharedRvcRuntime>, voice: Arc<VoiceModelAsset>) -> Self {
        Self::new_with_scope(runtime, voice, TelemetryScope::Live)
    }

    pub fn new_with_scope(
        runtime: Arc<SharedRvcRuntime>,
        voice: Arc<VoiceModelAsset>,
        scope: TelemetryScope,
    ) -> Self {
        let (block_ms, _extra_ms, right_pad_ms, sola_fade_ms, sola_search_ms, window_ms) =
            compute_window_params(&runtime.cfg);
        let window_samples_16k = (window_ms as usize) * 16;
        let use_rmvpe = runtime.cfg.use_rmvpe;
        let init_cushion = initial_cushion_ms(block_ms, use_rmvpe);

        let generation = Arc::new(AtomicU64::new(1));
        let pending_s1 = Arc::new(AtomicUsize::new(0));
        let underrun_count = Arc::new(AtomicU64::new(0));
        let fifo_ms_bits = Arc::new(AtomicU32::new(((block_ms as f32) + init_cushion).to_bits()));
        let target_fifo_ms_bits =
            Arc::new(AtomicU32::new(((block_ms as f32) + init_cushion).to_bits()));

        let (s1_tx, s1_rx) = mpsc::channel::<Stage1Job>();
        let (s2_tx, s2_rx) = mpsc::channel::<Stage2Job>();
        let (res_tx, res_rx) = mpsc::channel::<InferenceResult>();

        let voice_name = voice.name.clone();
        let backend_tag = if voice.backend.starts_with("DirectML") {
            "rvc-pipeline-gpu"
        } else {
            "rvc-cpu"
        };

        let next_block_id = Arc::clone(&runtime.next_block_id);
        let sender_s1 = runtime.telemetry.sender(scope);
        let sender_s2 = runtime.telemetry.sender(scope);

        // --- Поток Ступени 1 (CPU: Ресемплинг + ФВЧ + ContentVec || RMVPE + .vcidx) ---
        let gen_s1 = Arc::clone(&generation);
        let pend_s1 = Arc::clone(&pending_s1);
        let rt_s1 = Arc::clone(&runtime);
        let voice_s1 = Arc::clone(&voice);
        let worker_s1 = thread::Builder::new()
            .name(format!("rvc-cpu-s1-{}", voice.id))
            .spawn(move || {
                set_worker_above_normal_priority();
                let mut hpf_16k = HighPass80Hz::new(16_000);
                let mut resampler_sr = 48_000u32;
                let mut resampler_in = StreamingResampler::new(resampler_sr, 16_000);
                let mut rolling_16k = vec![0.0f32; window_samples_16k];
                let mut speech_hangover_blocks: u8 = 0;
                let mut last_gen = 0u64;

                while let Ok(job) = s1_rx.recv() {
                    pend_s1.fetch_sub(1, Ordering::AcqRel);
                    if job.generation != gen_s1.load(Ordering::Acquire) {
                        continue;
                    }
                    if job.stream_sr != resampler_sr {
                        resampler_sr = job.stream_sr;
                        resampler_in = StreamingResampler::new(resampler_sr, 16_000);
                    }
                    if job.generation != last_gen {
                        hpf_16k.reset();
                        resampler_in.reset();
                        rolling_16k.fill(0.0);
                        speech_hangover_blocks = 0;
                        last_gen = job.generation;
                        if let Some(seed_mono) = job.seed_context_mono.as_deref() {
                            if !seed_mono.is_empty() {
                                let mut seed_16k = resample_mono(seed_mono, job.stream_sr, 16_000);
                                hpf_16k.process_in_place(&mut seed_16k);
                                let take = seed_16k.len().min(window_samples_16k);
                                let dst_start = window_samples_16k - take;
                                let src_start = seed_16k.len() - take;
                                rolling_16k[dst_start..].copy_from_slice(&seed_16k[src_start..]);
                            }
                        }
                    }

                    if job.force_silent {
                        let _ = s2_tx.send(Stage2Job::Silent {
                            generation: job.generation,
                            stream_sr: job.stream_sr,
                        });
                        continue;
                    }

                    let mut block_16k = resampler_in.process(&job.block_mono);
                    hpf_16k.process_in_place(&mut block_16k);

                    let n_new = block_16k.len().min(window_samples_16k);
                    let keep = window_samples_16k - n_new;
                    rolling_16k.copy_within(n_new..window_samples_16k, 0);
                    rolling_16k[keep..].copy_from_slice(&block_16k[..n_new]);

                    let block_rms = (block_16k.iter().map(|&x| x * x).sum::<f32>()
                        / (block_16k.len().max(1) as f32))
                        .sqrt();

                    // Мягкий порог (0.0012 ≈ -58 дБ) + выдержка 3 блока, чтобы тихие согласные никогда не обрезались
                    let is_silent = if block_rms >= 0.0012 {
                        speech_hangover_blocks = 3;
                        false
                    } else if speech_hangover_blocks > 0 {
                        speech_hangover_blocks -= 1;
                        false
                    } else {
                        true
                    };

                    if is_silent {
                        let _ = s2_tx.send(Stage2Job::Silent {
                            generation: job.generation,
                            stream_sr: job.stream_sr,
                        });
                        continue;
                    }

                    match rt_s1.run_stage1_features_instrumented(
                        &rolling_16k,
                        &voice_s1,
                        job.block_id,
                        &sender_s1,
                    ) {
                        Ok((feats, s1_timings)) => {
                            if job.generation == gen_s1.load(Ordering::Acquire) {
                                let _ = s2_tx.send(Stage2Job::Voice {
                                    generation: job.generation,
                                    block_id: job.block_id,
                                    audio_16k: rolling_16k.clone(),
                                    stream_sr: job.stream_sr,
                                    feats,
                                    s1_timings,
                                });
                            }
                        }
                        Err(err) => {
                            let _ = rt_s1.telemetry.try_drain_scope(scope);
                            vc_core::log_error(
                                "rvc-engine",
                                format!("Ошибка извлечения признаков ({})", voice_s1.name),
                                Some(err.clone()),
                            );
                            eprintln!("[rvc-s1] Ошибка признаков '{}': {}", voice_s1.name, err);
                            let _ = s2_tx.send(Stage2Job::Silent {
                                generation: job.generation,
                                stream_sr: job.stream_sr,
                            });
                        }
                    }
                }
            })
            .ok();

        // --- Поток Ступени 2 (GPU: только 55-МБ Generator FP16 + RMS + SOLA) ---
        let gen_s2 = Arc::clone(&generation);
        let underrun_s2 = Arc::clone(&underrun_count);
        let fifo_ms_s2 = Arc::clone(&fifo_ms_bits);
        let target_fifo_s2 = Arc::clone(&target_fifo_ms_bits);
        let rt_s2 = Arc::clone(&runtime);
        let voice_s2 = Arc::clone(&voice);
        let worker_s2 = thread::Builder::new()
            .name(format!("rvc-gpu-s2-{}", voice.id))
            .spawn(move || {
                set_worker_above_normal_priority();
                let mut rng = FastNormalRng::new(0x5EED_1234_ABCD_EF01);
                let mut sola_sr = 48_000u32;
                let mut sola = make_sola(sola_sr, block_ms, sola_fade_ms, sola_search_ms);
                let mut last_gen = 0u64;
                let mut log_counter = 0u64;

                while let Ok(job) = s2_rx.recv() {
                    match job {
                        Stage2Job::Silent {
                            generation: jgen,
                            stream_sr,
                        } => {
                            if jgen != gen_s2.load(Ordering::Acquire) {
                                continue;
                            }
                            if jgen != last_gen || stream_sr != sola_sr {
                                sola_sr = stream_sr;
                                sola = make_sola(sola_sr, block_ms, sola_fade_ms, sola_search_ms);
                                last_gen = jgen;
                            }
                            let silent_block = sola.stitch_silence();
                            if jgen == gen_s2.load(Ordering::Acquire) {
                                let _ = res_tx.send(InferenceResult {
                                    generation: jgen,
                                    stitched_block: silent_block,
                                    is_silent: true,
                                    e2e_ms: 0.0,
                                });
                            }
                        }
                        Stage2Job::Voice {
                            generation: jgen,
                            block_id,
                            audio_16k,
                            stream_sr,
                            feats,
                            s1_timings,
                        } => {
                            if jgen != gen_s2.load(Ordering::Acquire) {
                                continue;
                            }
                            if jgen != last_gen || stream_sr != sola_sr {
                                sola_sr = stream_sr;
                                sola = make_sola(sola_sr, block_ms, sola_fade_ms, sola_search_ms);
                                last_gen = jgen;
                            }

                            let t_s2_total = Instant::now();
                            match rt_s2.run_stage2_generator_instrumented(
                                feats,
                                &voice_s2,
                                &mut rng,
                                block_id,
                                &sender_s2,
                            ) {
                                Ok((mut raw_audio, gen_ms)) => {
                                    apply_rms_envelope(
                                        &audio_16k,
                                        &mut raw_audio,
                                        voice_s2.live_params.rms_mix_rate(),
                                    );
                                    let resampled = resample_mono(
                                        &raw_audio,
                                        voice_s2.model_sample_rate,
                                        stream_sr,
                                    );

                                    let right_pad_samples =
                                        (stream_sr as usize * right_pad_ms as usize) / 1000;
                                    let cand_len = sola.required_candidate_len();
                                    let end = resampled.len().saturating_sub(right_pad_samples);
                                    let start = end.saturating_sub(cand_len);
                                    let stitched = sola.stitch(&resampled[start..end]);

                                    let s2_wall_ms = t_s2_total.elapsed().as_secs_f32() * 1000.0;
                                    let e2e_ms = s1_timings.stage1_ms + s2_wall_ms;

                                    log_counter += 1;
                                    let ur_now = underrun_s2.load(Ordering::Relaxed);
                                    let pipe_rtf_now =
                                        s1_timings.stage1_ms.max(gen_ms) / (block_ms as f32);
                                    let fifo_ms_now =
                                        f32::from_bits(fifo_ms_s2.load(Ordering::Relaxed));
                                    let tgt_ms_now =
                                        f32::from_bits(target_fifo_s2.load(Ordering::Relaxed));

                                    if should_update_live_stats(scope) {
                                        if let Ok(mut st) = rt_s2.live_stats.lock() {
                                            st.active_voice = voice_s2.name.clone();
                                            st.stage1_ms = s1_timings.stage1_ms;
                                            st.vec_ms = s1_timings.contentvec_ms;
                                            st.f0_ms = s1_timings.f0_ms;
                                            st.index_ms = s1_timings.index_ms;
                                            st.stage2_ms = gen_ms;
                                            st.e2e_ms = e2e_ms;
                                            st.fifo_ms = fifo_ms_now;
                                            st.target_fifo_ms = tgt_ms_now;
                                            st.pipe_rtf = pipe_rtf_now;
                                            st.block_ms = block_ms;
                                            st.underruns = ur_now;
                                            st.chunks_processed =
                                                st.chunks_processed.saturating_add(1);
                                            st.gen_backend = voice_s2.backend.to_string();
                                        }
                                    }
                                    if log_counter == 1 || log_counter.is_multiple_of(25) {
                                        println!(
                                            "[rvc] {} | S1={:.1}мс || S2={:.1}мс (E2E={:.1}мс) | FIFO={:.0}/{:.0}мс | RTF={:.2} | ur={}",
                                            voice_s2.name,
                                            s1_timings.stage1_ms,
                                            gen_ms,
                                            e2e_ms,
                                            fifo_ms_now,
                                            tgt_ms_now,
                                            pipe_rtf_now,
                                            ur_now
                                        );
                                    }

                                    if jgen == gen_s2.load(Ordering::Acquire) {
                                        let _ = res_tx.send(InferenceResult {
                                            generation: jgen,
                                            stitched_block: stitched,
                                            is_silent: false,
                                            e2e_ms,
                                        });
                                    }
                                }
                                Err(err) => {
                                    thread_local! {
                                        static LAST_ERR: std::cell::RefCell<Option<(String, Instant, u32)>> =
                                            const { std::cell::RefCell::new(None) };
                                    }
                                    let should_log = LAST_ERR.with(|cell| {
                                        let mut guard = cell.borrow_mut();
                                        let now = Instant::now();
                                        match guard.as_mut() {
                                            Some((prev, at, suppressed)) if *prev == err => {
                                                if at.elapsed() >= std::time::Duration::from_secs(5) {
                                                    let n = *suppressed;
                                                    *at = now;
                                                    *suppressed = 0;
                                                    Some(n)
                                                } else {
                                                    *suppressed = suppressed.saturating_add(1);
                                                    None
                                                }
                                            }
                                            _ => {
                                                *guard = Some((err.clone(), now, 0));
                                                Some(0)
                                            }
                                        }
                                    });
                                    if let Some(suppressed) = should_log {
                                        let detail = if suppressed > 0 {
                                            format!("{} (повторено ещё {} раз)", err, suppressed)
                                        } else {
                                            err.clone()
                                        };
                                        vc_core::log_error(
                                            "rvc-engine",
                                            format!("Ошибка генератора ({})", voice_s2.name),
                                            Some(detail),
                                        );
                                    }
                                    let fallback = sola.stitch_silence();
                                    if jgen == gen_s2.load(Ordering::Acquire) {
                                        let _ = res_tx.send(InferenceResult {
                                            generation: jgen,
                                            stitched_block: fallback,
                                            is_silent: true,
                                            e2e_ms: 0.0,
                                        });
                                    }
                                }
                            }
                            let _ = rt_s2.telemetry.try_drain_scope(scope);
                        }
                    }
                }
            })
            .ok();

        let mut proc = Self {
            voice_name,
            backend_tag,
            block_ms,
            use_rmvpe,
            dynamic_cushion_ms: init_cushion,
            e2e_peak_ms: (init_cushion - cushion_headroom_ms(block_ms)).max(60.0),
            underrun_penalty_ms: 0.0,
            clean_voice_blocks: 0,
            last_reset_at: Instant::now(),
            last_penalty_bump_at: Instant::now() - std::time::Duration::from_secs(10),
            last_active_at: Instant::now(),
            current_sr: 48_000,
            input_stream_accum: Vec::with_capacity(16_384),
            pending_seed_context: None,
            output_fifo: VecDeque::with_capacity(65_536),
            last_out_sample: 0.0,
            recover_fade_rem: 0,
            underrun_count,
            fifo_ms_bits,
            target_fifo_ms_bits,
            generation,
            next_block_id,
            pending_s1,
            s1_tx: Some(s1_tx),
            res_rx,
            worker_s1,
            worker_s2,
        };
        proc.prefill_jitter_buffer(48_000, 0.0);
        proc
    }

    fn target_fifo_ms(&self) -> f32 {
        (self.block_ms as f32) + self.dynamic_cushion_ms
    }

    fn preroll_samples(&self, sr: u32) -> usize {
        (((sr as f32) * self.target_fifo_ms()) / 1000.0).round() as usize
    }

    fn prefill_jitter_buffer(&mut self, sr: u32, extra_cold_ms: f32) {
        self.output_fifo.clear();
        let preroll_ms = self.target_fifo_ms() + extra_cold_ms;
        let preroll = (((sr as f32) * preroll_ms) / 1000.0).round() as usize;
        self.output_fifo
            .extend(std::iter::repeat_n(0.0f32, preroll));
    }
}

fn make_sola(sr: u32, block_ms: u32, fade_ms: u32, search_ms: u32) -> SolaStitcher {
    let block_len = ((sr as usize) * (block_ms as usize)) / 1000;
    let fade_len = ((sr as usize) * (fade_ms as usize)) / 1000;
    let search_len = ((sr as usize) * (search_ms as usize)) / 1000;
    SolaStitcher::new(block_len.max(64), fade_len.max(16), search_len.max(16))
}

impl VoiceProcessor for RvcVoiceProcessor {
    fn process(&mut self, samples: &mut [f32], sample_rate: u32, channels: usize) {
        if channels == 0 || samples.is_empty() {
            return;
        }
        let sr = sample_rate.max(8_000);
        if sr != self.current_sr {
            self.current_sr = sr;
            self.reset();
        }

        let frames = samples.len() / channels;
        let cur_gen = self.generation.load(Ordering::Acquire);
        let block_samples_stream = ((sr as usize) * (self.block_ms as usize)) / 1000;

        // 1. Забираем готовые блоки из S2 и отслеживаем ПИКОВОЕ время E2E (быстрый рост, медленный спад),
        // чтобы в нижней точке буфера всегда оставалось >= 85 мс запаса против лагов CS2/Windows!
        while let Ok(res) = self.res_rx.try_recv() {
            if res.generation != cur_gen {
                continue;
            }
            if !res.is_silent && res.e2e_ms > 1.0 {
                if res.e2e_ms > self.e2e_peak_ms {
                    self.e2e_peak_ms = 0.65 * res.e2e_ms + 0.35 * self.e2e_peak_ms;
                } else {
                    self.e2e_peak_ms = 0.015 * res.e2e_ms + 0.985 * self.e2e_peak_ms;
                }
                self.clean_voice_blocks = self.clean_voice_blocks.saturating_add(1);
                if self.clean_voice_blocks >= 20 && self.underrun_penalty_ms > 0.0 {
                    self.underrun_penalty_ms = (self.underrun_penalty_ms - 10.0).max(0.0);
                    self.clean_voice_blocks = 0;
                }
                self.dynamic_cushion_ms = compute_dynamic_cushion_ms(
                    self.block_ms,
                    self.use_rmvpe,
                    self.e2e_peak_ms,
                    self.underrun_penalty_ms,
                );
            }

            let target_fifo = self.preroll_samples(sr);
            if res.is_silent {
                // ВАЖНО: начало silent-блока содержит 20-мс SOLA fade-out прошлого слова!
                // Поэтому лишнюю тишину подрезаем ТОЛЬКО с КОНЦА блока (`..keep_len`), никогда с начала!
                if self.output_fifo.len() > target_fifo + block_samples_stream / 2 {
                    let excess = self.output_fifo.len() - target_fifo;
                    let fade_guard = ((sr as usize) * 35) / 1000;
                    let max_trim = res.stitched_block.len().saturating_sub(fade_guard);
                    let trim = excess.min(max_trim);
                    let keep_len = res.stitched_block.len() - trim;
                    self.output_fifo.extend(&res.stitched_block[..keep_len]);
                } else {
                    self.output_fifo.extend(res.stitched_block);
                    if self.output_fifo.len() < target_fifo {
                        let missing = (target_fifo - self.output_fifo.len())
                            .min(((sr as usize) * 120) / 1000);
                        self.output_fifo
                            .extend(std::iter::repeat_n(0.0f32, missing));
                    }
                }
            } else {
                self.output_fifo.extend(res.stitched_block);
            }
        }

        // Аварийный потолок буфера (только если накопилось > ~1.3 сек)
        let target_fifo = self.preroll_samples(sr);
        let hard_max_fifo = block_samples_stream * 4 + target_fifo;
        while self.output_fifo.len() > hard_max_fifo {
            self.output_fifo.pop_front();
        }

        // 2. Сверхбыстрое накопление моно-сигнала (< 0.02 мс на аудиопотоке)
        // Всегда сохраняем баланс 1 входной блок -> 1 выходной блок!
        let inv_ch = 1.0 / (channels as f32);
        for f in 0..frames {
            let base = f * channels;
            let mut mono = 0.0f32;
            for c in 0..channels {
                mono += samples[base + c];
            }
            self.input_stream_accum.push(mono * inv_ch);
        }

        while self.input_stream_accum.len() >= block_samples_stream {
            let block_mono: Vec<f32> = self
                .input_stream_accum
                .drain(..block_samples_stream)
                .collect();

            if let Some(ref tx) = self.s1_tx {
                let block_id = self.next_block_id.fetch_add(1, Ordering::Relaxed);
                let overloaded = self.pending_s1.load(Ordering::Acquire) >= 6;
                self.pending_s1.fetch_add(1, Ordering::AcqRel);
                let _ = tx.send(Stage1Job {
                    generation: cur_gen,
                    block_id,
                    block_mono: if overloaded { Vec::new() } else { block_mono },
                    seed_context_mono: self.pending_seed_context.take(),
                    stream_sr: sr,
                    force_silent: overloaded,
                });
            }
        }

        // 3. Выдача сэмплов из FIFO
        let mut had_underrun = false;
        for f in 0..frames {
            let v = match self.output_fifo.pop_front() {
                Some(mut s) => {
                    if self.recover_fade_rem > 0 {
                        let t = 1.0 - (self.recover_fade_rem as f32 / 96.0);
                        s = self.last_out_sample * (1.0 - t) + s * t;
                        self.recover_fade_rem -= 1;
                    }
                    self.last_out_sample = s;
                    s
                }
                None => {
                    had_underrun = true;
                    self.recover_fade_rem = 96;
                    self.last_out_sample *= 0.96;
                    self.last_out_sample
                }
            };
            let base = f * channels;
            for c in 0..channels {
                samples[base + c] = v;
            }
        }
        self.last_active_at = Instant::now();
        if had_underrun {
            self.underrun_count.fetch_add(1, Ordering::Relaxed);
            self.clean_voice_blocks = 0;
            let past_grace =
                self.last_reset_at.elapsed() >= std::time::Duration::from_millis(1200);
            let past_cooldown =
                self.last_penalty_bump_at.elapsed() >= std::time::Duration::from_millis(1500);
            if past_grace && past_cooldown {
                self.last_penalty_bump_at = Instant::now();
                self.underrun_penalty_ms = (self.underrun_penalty_ms + 20.0).min(100.0);
                self.dynamic_cushion_ms = compute_dynamic_cushion_ms(
                    self.block_ms,
                    self.use_rmvpe,
                    self.e2e_peak_ms,
                    self.underrun_penalty_ms,
                );
            }
        }

        let fifo_ms = (self.output_fifo.len() as f32 * 1000.0) / (sr as f32);
        self.fifo_ms_bits.store(fifo_ms.to_bits(), Ordering::Relaxed);
        self.target_fifo_ms_bits
            .store(self.target_fifo_ms().to_bits(), Ordering::Relaxed);
    }

    fn reset(&mut self) {
        let was_long_idle = self.last_active_at.elapsed() >= std::time::Duration::from_secs(20);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.input_stream_accum.clear();
        self.pending_seed_context = None;
        self.last_out_sample = 0.0;
        self.recover_fade_rem = 0;
        self.clean_voice_blocks = 0;
        self.underrun_penalty_ms = 0.0;
        self.last_reset_at = Instant::now();
        self.last_active_at = Instant::now();
        while self.res_rx.try_recv().is_ok() {}
        // После долгого простоя (> 20 сек) даём разовый +140 мс запас на пробуждение DirectML/CPU
        // вместо блокирующего Warmup-задания — в ближайшей паузе запас сам сожмётся обратно!
        let extra_cold_ms = if was_long_idle { 140.0 } else { 0.0 };
        self.prefill_jitter_buffer(self.current_sr, extra_cold_ms);
    }

    fn warm_start(&mut self, recent_mono: &[f32], sample_rate: u32) {
        let sr = sample_rate.max(8_000);
        self.current_sr = sr;
        let was_long_idle = self.last_active_at.elapsed() >= std::time::Duration::from_secs(20);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.input_stream_accum.clear();
        // Используем историю микрофона только как акустический контекст для первого НОВОГО блока:
        // не синтезируем уже прозвучавший в Bypass кусок заново, чтобы не было дубля слога.
        self.pending_seed_context = if recent_mono.is_empty() {
            None
        } else {
            Some(recent_mono.to_vec())
        };
        self.last_out_sample = 0.0;
        self.recover_fade_rem = 0;
        self.clean_voice_blocks = 0;
        self.underrun_penalty_ms = 0.0;
        self.last_reset_at = Instant::now();
        self.last_active_at = Instant::now();
        while self.res_rx.try_recv().is_ok() {}

        let extra_cold_ms = if was_long_idle { 100.0 } else { 0.0 };
        self.prefill_jitter_buffer(sr, extra_cold_ms);
    }

    fn backend_label(&self) -> &'static str {
        let _ = &self.voice_name;
        self.backend_tag
    }
}

fn join_with_timeout(
    handle: std::thread::JoinHandle<()>,
    name: &str,
    timeout: std::time::Duration,
) {
    let deadline = std::time::Instant::now() + timeout;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            vc_core::log_warn(
                "rvc-engine",
                format!(
                    "Поток '{}' не завершился за {} мс — отсоединяем, чтобы не блокировать выход.",
                    name,
                    timeout.as_millis()
                ),
            );
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let _ = handle.join();
}

impl Drop for RvcVoiceProcessor {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.s1_tx.take();
        let timeout = std::time::Duration::from_millis(1500);
        if let Some(h1) = self.worker_s1.take() {
            join_with_timeout(h1, "rvc-s1", timeout);
        }
        if let Some(h2) = self.worker_s2.take() {
            join_with_timeout(h2, "rvc-s2", timeout);
        }
    }
}
pub struct RvcProcessorFactory {
    root_dir: PathBuf,
    rvc_cfg: RvcGlobalConfig,
    runtime: Option<Arc<SharedRvcRuntime>>,
    gen_cache: Mutex<HashMap<GeneratorCacheKey, Arc<CachedGeneratorEntry>>>,
    idx_cache: Mutex<HashMap<PathBuf, Arc<VcIndex>>>,
    fallback: DefaultProcessorFactory,
}

impl RvcProcessorFactory {
    pub fn new<P: AsRef<Path>>(root_dir: P, rvc_cfg: RvcGlobalConfig) -> Self {
        let root = root_dir.as_ref().to_path_buf();
        let runtime = match SharedRvcRuntime::load(&root, rvc_cfg.clone()) {
            Ok(rt) => Some(Arc::new(rt)),
            Err(err) => {
                vc_core::log_error("rvc-engine", "Ошибка загрузки базовых моделей (ContentVec/RMVPE)", Some(err.clone()));
                eprintln!("[rvc-engine] Ошибка инициализации базовых моделей: {}", err);
                None
            }
        };

        Self {
            root_dir: root,
            rvc_cfg,
            runtime,
            gen_cache: Mutex::new(HashMap::new()),
            idx_cache: Mutex::new(HashMap::new()),
            fallback: DefaultProcessorFactory,
        }
    }

    pub fn backend_summary(&self) -> String {
        match &self.runtime {
            Some(rt) => rt.backend_summary(),
            None => "RVC не инициализирован (только Builtin DSP)".to_string(),
        }
    }

    pub fn live_stats(&self) -> RvcLiveStats {
        match &self.runtime {
            Some(rt) => rt
                .live_stats
                .lock()
                .map(|g| g.clone())
                .unwrap_or_default(),
            None => RvcLiveStats::default(),
        }
    }

    pub fn telemetry_stage_snapshot(
        &self,
        scope: TelemetryScope,
        stage: TelemetryStage,
    ) -> StageStatsSnapshot {
        match &self.runtime {
            Some(rt) => rt.telemetry_stage_snapshot(scope, stage),
            None => StageStatsSnapshot {
                count: 0,
                window_len: 0,
                capacity: DEFAULT_STAGE_CAPACITY,
                evicted: 0,
                mean_us: None,
                p50_us: None,
                p95_us: None,
                p99_us: None,
                max_us: None,
                errors: 0,
                skipped: 0,
            },
        }
    }

    pub fn telemetry_dropped_events(&self, scope: TelemetryScope) -> u64 {
        match &self.runtime {
            Some(rt) => rt.telemetry_dropped_events(scope),
            None => 0,
        }
    }

    pub fn set_telemetry_enabled(&self, enabled: bool) {
        if let Some(ref rt) = self.runtime {
            rt.set_telemetry_enabled(enabled);
        }
    }

    pub fn is_telemetry_enabled(&self) -> bool {
        self.runtime
            .as_ref()
            .is_some_and(|rt| rt.is_telemetry_enabled())
    }

    pub fn has_runtime(&self) -> bool {
        self.runtime.is_some()
    }

    pub fn telemetry_f0_sub_snapshot(
        &self,
        scope: TelemetryScope,
        sub_stage: F0SubStage,
    ) -> StageStatsSnapshot {
        match &self.runtime {
            Some(rt) => rt.telemetry_f0_sub_snapshot(scope, sub_stage),
            None => StageStatsSnapshot {
                count: 0,
                window_len: 0,
                capacity: DEFAULT_STAGE_CAPACITY,
                evicted: 0,
                mean_us: None,
                p50_us: None,
                p95_us: None,
                p99_us: None,
                max_us: None,
                errors: 0,
                skipped: 0,
            },
        }
    }

    pub fn f0_profile_summary(&self) -> String {
        match &self.runtime {
            Some(rt) => rt.f0_profile_summary(),
            None => "RVC не инициализирован".to_string(),
        }
    }

    pub fn reset_telemetry(&self, scope: TelemetryScope) {
        if let Some(ref rt) = self.runtime {
            rt.reset_telemetry(scope);
        }
    }

    /// Собирает процессор для Тестовой студии (30 сек) и возвращает handle `RvcLiveParams`
    /// для изменения тона, похожести и защиты согласных в реальном времени без перезагрузки.
    pub fn build_studio_processor(
        &self,
        profile: &VoiceProfile,
    ) -> Result<(Box<dyn VoiceProcessor>, Arc<RvcLiveParams>), String> {
        match &profile.engine {
            VoiceEngineConfig::BuiltinDsp { .. } => {
                let proc = self.fallback.build(profile);
                let dummy = Arc::new(RvcLiveParams::new(0, 0.5, 0.33, 0.65));
                Ok((proc, dummy))
            }
            VoiceEngineConfig::RvcOnnx { .. } => {
                let Some(ref rt) = self.runtime else {
                    let msg = "Базовые нейросети RVC не загружены — проверьте папку models/base.".to_string();
                    vc_core::log_error("voice-studio", &msg, None);
                    return Err(msg);
                };
                let asset = VoiceModelAsset::load_with_cache(
                    &self.root_dir,
                    profile,
                    &self.rvc_cfg,
                    &self.gen_cache,
                    &self.idx_cache,
                )
                .inspect_err(|e| {
                    vc_core::log_error(
                        "voice-studio",
                        format!("Не удалось открыть модель '{}'", profile.name),
                        Some(e.clone()),
                    );
                })?;
                if !rt.has_encoder(asset.phone_dim) {
                    let msg = format!(
                        "Отсутствует базовый энкодер ({}-dim) для модели '{}'.",
                        asset.phone_dim, profile.name
                    );
                    vc_core::log_error("voice-studio", &msg, None);
                    return Err(msg);
                }
                let live = Arc::clone(&asset.live_params);
                let proc = Box::new(RvcVoiceProcessor::new_with_scope(
                    Arc::clone(rt),
                    Arc::new(asset),
                    TelemetryScope::Studio,
                ));
                Ok((proc, live))
            }
        }
    }

    /// Анализирует 30-секундную тестовую запись голоса (48 кГц моно):
    /// измеряет уровень фонового шума, громкость речи, медианный тон голоса (F0) и выбирает
    /// самый чистый 1.2-секундный фрагмент речи для нейросетевого зондирования.
    pub fn analyze_sample(&self, samples_48k: &[f32]) -> SampleAnalysis {
        let duration_sec = samples_48k.len() as f32 / 48_000.0;
        if samples_48k.len() < 1600 {
            return SampleAnalysis {
                duration_sec,
                speech_rms_db: -60.0,
                noise_floor_db: -60.0,
                recommended_gate_db: -40.0,
                median_f0_hz: 140.0,
                voiced_ratio: 0.0,
                voiced_excerpt_16k: vec![0.0f32; 16_000],
            };
        }

        let mut audio_16k = resample_mono(samples_48k, 48_000, 16_000);
        let mut hpf = HighPass80Hz::new(16_000);
        hpf.process_in_place(&mut audio_16k);

        // 1. Разбиваем на окна по 50 мс (800 сэмплов @ 16 кГц) для оценки шума и речи
        let win = 800usize;
        let mut frame_dbs = Vec::with_capacity(audio_16k.len() / win + 1);
        for chunk in audio_16k.chunks(win) {
            if chunk.len() < 200 {
                continue;
            }
            let rms = (chunk.iter().map(|&x| x * x).sum::<f32>() / chunk.len() as f32).sqrt();
            let db = if rms < 1e-5 { -90.0 } else { (20.0 * rms.log10()).clamp(-90.0, 0.0) };
            frame_dbs.push(db);
        }
        let mut sorted_dbs = frame_dbs.clone();
        sorted_dbs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let noise_floor_db = if sorted_dbs.is_empty() {
            -55.0
        } else {
            let p15 = ((sorted_dbs.len() as f32) * 0.15) as usize;
            sorted_dbs[p15.min(sorted_dbs.len() - 1)].clamp(-70.0, -25.0)
        };
        let speech_rms_db = if sorted_dbs.is_empty() {
            -22.0
        } else {
            let p80 = ((sorted_dbs.len() as f32) * 0.80) as usize;
            sorted_dbs[p80.min(sorted_dbs.len() - 1)].clamp(-45.0, -3.0)
        };
        let recommended_gate_db = (noise_floor_db + 7.0).clamp(-48.0, (speech_rms_db - 8.0).clamp(-48.0, -22.0));

        // 2. Выбираем самый выразительный речевой фрагмент ~1.2 сек (19200 сэмплов @ 16 кГц)
        let excerpt_len = 19_200usize.min(audio_16k.len());
        let mut best_start = 0usize;
        let mut best_energy = -1.0f32;
        let step = 3_200usize;
        let mut pos = 0usize;
        while pos + excerpt_len <= audio_16k.len() {
            let slice = &audio_16k[pos..pos + excerpt_len];
            let energy: f32 = slice.iter().map(|&x| x * x).sum::<f32>() / slice.len() as f32;
            if energy > best_energy {
                best_energy = energy;
                best_start = pos;
            }
            pos += step;
        }
        let voiced_excerpt_16k = audio_16k[best_start..best_start + excerpt_len].to_vec();

        // 3. Оцениваем медианный тон голоса (F0) по речевым фрагментам (до первых 10 сек)
        let f0_scan_len = audio_16k.len().min(160_000);
        let frames_100hz = (f0_scan_len / 160).max(2);
        let f0_hz = estimate_f0_yin(&audio_16k[..f0_scan_len], frames_100hz);
        let mut voiced_f0: Vec<f32> = f0_hz
            .iter()
            .copied()
            .filter(|&f| (65.0..=450.0).contains(&f))
            .collect();
        voiced_f0.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let voiced_ratio = voiced_f0.len() as f32 / (f0_hz.len().max(1) as f32);
        let median_f0_hz = if voiced_f0.is_empty() {
            135.0
        } else {
            voiced_f0[voiced_f0.len() / 2]
        };

        SampleAnalysis {
            duration_sec,
            speech_rms_db,
            noise_floor_db,
            recommended_gate_db,
            median_f0_hz,
            voiced_ratio,
            voiced_excerpt_16k,
        }
    }

    /// Полная многоступенчатая автокалибровка модели по НЕСКОЛЬКИМ тестовым записям пользователя
    /// (спокойная, быстрая, громкая, тихая речь) с отчётом о прогрессе `0.0..=1.0`.
    pub fn auto_calibrate_voice_multi<F>(
        &self,
        profile: &VoiceProfile,
        takes: &[(String, Arc<Vec<f32>>)],
        target: AutoTuneTarget,
        mut on_progress: F,
    ) -> Result<AutoTuneResult, String>
    where
        F: FnMut(f32, String),
    {
        if takes.is_empty() {
            return Err("Добавьте хотя бы одну тестовую запись голоса.".to_string());
        }

        on_progress(
            0.05,
            format!("Этап 1/4: анализ акустики ({} зап.)...", takes.len()),
        );

        let mut analyses: Vec<(String, SampleAnalysis)> = Vec::new();
        for (idx, (label, samples)) in takes.iter().enumerate() {
            let a = self.analyze_sample(samples);
            if a.voiced_ratio >= 0.03 {
                analyses.push((label.clone(), a));
            }
            let p = 0.05 + 0.15 * ((idx + 1) as f32 / takes.len() as f32);
            on_progress(p, format!("Этап 1/4: проанализирована запись «{}»", label));
        }

        if analyses.is_empty() {
            let msg = "На выбранных записях почти не слышно речи. Запишите 5–15 сек обычного разговора ближе к микрофону.".to_string();
            vc_core::log_warn("voice-studio", &msg);
            return Err(msg);
        }

        let takes_used = analyses.len();

        // Сводные акустические параметры по всем записям пользователя:
        // - медианный тон F0
        // - шум фона (медиана)
        // - самая тихая речь (чтобы шумодав НИКОГДА не резал тихие слова!)
        let mut f0s: Vec<f32> = analyses.iter().map(|(_, a)| a.median_f0_hz).collect();
        f0s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let user_median_f0_hz = f0s[f0s.len() / 2];

        let mut noises: Vec<f32> = analyses.iter().map(|(_, a)| a.noise_floor_db).collect();
        noises.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let noise_floor_db = noises[noises.len() / 2];
        let worst_noise_db = *noises.last().unwrap_or(&noise_floor_db);

        let quietest_speech_db = analyses
            .iter()
            .map(|(_, a)| a.speech_rms_db)
            .fold(f32::INFINITY, f32::min);
        let avg_speech_db =
            analyses.iter().map(|(_, a)| a.speech_rms_db).sum::<f32>() / (takes_used as f32);

        // Идеальный порог RMS Noise Gate: выше шума фона, но с запасом минимум 11 дБ ниже тихой речи (и не выше -36 дБ)
        let upper_safe_gate = (quietest_speech_db - 11.0).clamp(-52.0, -36.0);
        let recommended_gate_db = (worst_noise_db + 4.5).clamp(-52.0, upper_safe_gate);

        let base_pitch: i32 = match target {
            AutoTuneTarget::Auto => 0,
            AutoTuneTarget::DeepMale => {
                (12.0 * (95.0f32 / user_median_f0_hz.max(60.0)).log2())
                    .round()
                    .clamp(-12.0, 6.0) as i32
            }
            AutoTuneTarget::MidMale => {
                (12.0 * (128.0f32 / user_median_f0_hz.max(60.0)).log2())
                    .round()
                    .clamp(-10.0, 8.0) as i32
            }
            AutoTuneTarget::FemaleHigh => {
                (12.0 * (225.0f32 / user_median_f0_hz.max(60.0)).log2())
                    .round()
                    .clamp(-4.0, 12.0) as i32
            }
            AutoTuneTarget::Cartoon => {
                (12.0 * (285.0f32 / user_median_f0_hz.max(60.0)).log2())
                    .round()
                    .clamp(0.0, 12.0) as i32
            }
        };

        // Встроенный DSP-голос
        if !matches!(profile.engine, VoiceEngineConfig::RvcOnnx { .. }) {
            let gain_db = ((-16.0 - avg_speech_db) * 2.0).round() * 0.5;
            let gain_db = gain_db.clamp(-9.0, 9.0);
            on_progress(1.0, "Готово!".to_string());
            let summary = format!(
                "Проверено записей: {} • Ваш тон: {:.0} Гц • Шум: {:.0} дБ -> Шумодав {:.0} дБ, Громкость {:+.1} дБ",
                takes_used, user_median_f0_hz, noise_floor_db, recommended_gate_db, gain_db
            );
            vc_core::log_info("voice-studio", format!("Автокалибровка DSP '{}': {}", profile.name, summary));
            return Ok(AutoTuneResult {
                pitch_semitones: 0,
                index_rate: 0.5,
                protect: 0.33,
                rms_mix_rate: 0.65,
                gain_db,
                recommended_gate_db,
                user_median_f0_hz,
                noise_floor_db,
                quality_score: 92,
                takes_used,
                summary,
            });
        }

        let Some(ref rt) = self.runtime else {
            return Err("Базовые нейросети RVC не загружены.".to_string());
        };
        let asset = VoiceModelAsset::load_with_cache(
            &self.root_dir,
            profile,
            &self.rvc_cfg,
            &self.gen_cache,
            &self.idx_cache,
        )?;
        let has_index = asset.index.is_some();

        // Берём до 3 самых разных речевых фрагментов из записей для быстрого, но точного зондирования
        let probe_excerpts: Vec<&[f32]> = analyses
            .iter()
            .take(3)
            .map(|(_, a)| a.voiced_excerpt_16k.as_slice())
            .collect();

        let eval_audio_quality = |raw_out: &[f32]| -> (f32, f32, f32) {
            if raw_out.is_empty() {
                return (-60.0, 1.0, -20.0);
            }
            let rms = (raw_out.iter().map(|&x| x * x).sum::<f32>() / raw_out.len() as f32).sqrt();
            let peak = raw_out.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
            let clip_ratio =
                raw_out.iter().filter(|&&x| x.abs() > 0.95).count() as f32 / raw_out.len() as f32;
            let out_rms_db = if rms < 1e-5 { -60.0 } else { (20.0 * rms.log10()).clamp(-60.0, 0.0) };

            // Оценка резкости/металлизации: доля высокочастотных скачков от сэмпла к сэмплу
            let mut diff_sq = 0.0f64;
            for w in raw_out.windows(2) {
                let d = (w[1] - w[0]) as f64;
                diff_sq += d * d;
            }
            let harshness = ((diff_sq / raw_out.len().max(1) as f64).sqrt() as f32) / rms.max(1e-4);

            let crest = peak / rms.max(1e-4);
            let crest_pen = (crest - 5.2).abs() * 0.45;
            let harsh_pen = (harshness - 0.55).max(0.0) * 3.5;
            let score = -clip_ratio * 35.0 - crest_pen - harsh_pen
                + if out_rms_db > -30.0 { 3.0 } else { -6.0 };
            (out_rms_db, clip_ratio, score)
        };

        // --- ЭТАП 2/4: Подбор тона голоса (pitch_semitones) ---
        let pitch_candidates: Vec<i32> = if target == AutoTuneTarget::Auto {
            vec![0, -2, 2]
        } else {
            vec![
                base_pitch,
                (base_pitch - 2).clamp(-12, 12),
                (base_pitch + 2).clamp(-12, 12),
            ]
        };

        let init_index = if has_index { 0.50 } else { 0.0 };
        let init_protect = 0.35;
        let mut rng = FastNormalRng::new(0xA170_701E_1234_5678);
        let mut best_pitch = base_pitch;
        let mut best_pitch_score = f32::NEG_INFINITY;

        for (pi, &cand_pitch) in pitch_candidates.iter().enumerate() {
            let p = 0.22 + 0.32 * (pi as f32 / pitch_candidates.len().max(1) as f32);
            on_progress(
                p,
                format!(
                    "Этап 2/4: проверяем тон {:+} полут. на {} записях...",
                    cand_pitch,
                    probe_excerpts.len()
                ),
            );
            asset.live_params.set_pitch_semitones(cand_pitch);
            asset.live_params.set_index_rate(init_index);
            asset.live_params.set_protect(init_protect);

            let mut total_score = 0.0f32;
            let mut valid = 0usize;
            for excerpt in &probe_excerpts {
                if let Ok((mut raw_out, _)) =
                    rt.run_rvc_chunk_in_scope(excerpt, &asset, &mut rng, TelemetryScope::Studio)
                {
                    apply_rms_envelope(excerpt, &mut raw_out, 0.68);
                    let (_db, _clip, sc) = eval_audio_quality(&raw_out);
                    total_score += sc;
                    valid += 1;
                }
            }
            if valid > 0 {
                let avg_sc = total_score / (valid as f32)
                    - ((cand_pitch - base_pitch).abs() as f32) * 0.22;
                if avg_sc > best_pitch_score {
                    best_pitch_score = avg_sc;
                    best_pitch = cand_pitch;
                }
            }
        }

        // --- ЭТАП 3/4: Подбор похожести (index_rate) и чёткости дикции (protect) ---
        let mut best_index = if has_index { 0.50 } else { 0.0 };
        let mut best_protect = if noise_floor_db > -36.0 { 0.40 } else { 0.35 };
        if has_index {
            let pairs = [(0.38f32, 0.42f32), (0.55f32, 0.35f32), (0.72f32, 0.28f32)];
            let mut best_ip_score = f32::NEG_INFINITY;
            asset.live_params.set_pitch_semitones(best_pitch);

            for (ii, &(idx_r, prot)) in pairs.iter().enumerate() {
                let p = 0.56 + 0.24 * (ii as f32 / pairs.len() as f32);
                on_progress(
                    p,
                    format!(
                        "Этап 3/4: подбираем чистоту дикции (индекс {:.0}%, защита {:.2})...",
                        idx_r * 100.0,
                        prot
                    ),
                );
                asset.live_params.set_index_rate(idx_r);
                asset.live_params.set_protect(prot);

                let mut total_score = 0.0f32;
                let mut valid = 0usize;
                for excerpt in &probe_excerpts {
                    if let Ok((mut raw_out, _)) =
                    rt.run_rvc_chunk_in_scope(excerpt, &asset, &mut rng, TelemetryScope::Studio)
                {
                        apply_rms_envelope(excerpt, &mut raw_out, 0.68);
                        let (_db, _clip, sc) = eval_audio_quality(&raw_out);
                        total_score += sc;
                        valid += 1;
                    }
                }
                if valid > 0 {
                    // Лёгкий бонус за золотую середину (0.55), чтобы сохранять узнаваемый тембр без хрипа
                    let timbre_bonus = if (idx_r - 0.55).abs() < 0.05 { 0.25 } else { 0.0 };
                    let avg_sc = total_score / (valid as f32) + timbre_bonus;
                    if avg_sc > best_ip_score {
                        best_ip_score = avg_sc;
                        best_index = idx_r;
                        best_protect = prot;
                    }
                }
            }
        } else {
            on_progress(0.76, "Этап 3/4: индекс не подключён — используем чистую защиту дикции...".to_string());
        }

        // --- ЭТАП 4/4: Финальная калибровка громкости по ВСЕМ записям (0% клиппинга!) ---
        on_progress(
            0.84,
            format!("Этап 4/4: выравниваем громкость по {} записям...", takes_used),
        );
        let best_rms_mix = 0.68f32;
        asset.live_params.set_pitch_semitones(best_pitch);
        asset.live_params.set_index_rate(best_index);
        asset.live_params.set_protect(best_protect);

        let mut rms_dbs = Vec::new();
        let mut max_peak = 0.0f32;
        let mut max_clip_ratio = 0.0f32;
        for (_, a) in &analyses {
            if let Ok((mut raw_out, _)) = rt.run_rvc_chunk_in_scope(
                &a.voiced_excerpt_16k,
                &asset,
                &mut rng,
                TelemetryScope::Studio,
            )
            {
                apply_rms_envelope(&a.voiced_excerpt_16k, &mut raw_out, best_rms_mix);
                if !raw_out.is_empty() {
                    let (db, clip, _) = eval_audio_quality(&raw_out);
                    let pk = raw_out.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
                    rms_dbs.push(db);
                    max_peak = max_peak.max(pk);
                    max_clip_ratio = max_clip_ratio.max(clip);
                }
            }
        }

        let avg_out_db = if rms_dbs.is_empty() {
            -18.0
        } else {
            rms_dbs.iter().sum::<f32>() / (rms_dbs.len() as f32)
        };
        // Цель -16 dBFS, но ограничиваем сверху так, чтобы пик на самой громкой записи не превышал -1.5 dBFS!
        let headroom_limit_db = if max_peak > 1e-4 {
            (-1.5 - 20.0 * max_peak.log10()).clamp(-12.0, 12.0)
        } else {
            9.0
        };
        let raw_gain = (-16.0 - avg_out_db).min(headroom_limit_db).clamp(-9.0, 9.0);
        let rec_gain_db = (raw_gain * 2.0).round() * 0.5;

        // Итоговая оценка качества 0..100
        let snr_db = (avg_speech_db - noise_floor_db).clamp(0.0, 45.0);
        let snr_pts = (snr_db / 30.0).min(1.0) * 35.0;
        let clip_pts = (1.0 - (max_clip_ratio * 20.0).min(1.0)) * 35.0;
        let takes_pts = ((takes_used as f32).min(3.0) / 3.0) * 15.0;
        let base_pts = 15.0;
        let quality_score = (snr_pts + clip_pts + takes_pts + base_pts).round().clamp(45.0, 99.0) as u8;

        on_progress(1.0, "Идеальные настройки подобраны!".to_string());

        let summary = format!(
            "Проанализировано записей: {} • Ваш тон: {:.0} Гц • Фон: {:.0} дБ -> Тон {:+} полут., Похожесть {:.0}%, Дикция {:.2}, Громкость {:+.1} дБ, Шумодав {:.0} дБ",
            takes_used,
            user_median_f0_hz,
            noise_floor_db,
            best_pitch,
            best_index * 100.0,
            best_protect,
            rec_gain_db,
            recommended_gate_db
        );
        vc_core::log_info(
            "voice-studio",
            format!(
                "Автокалибровка '{}' (оценка {}/100): {}",
                profile.name, quality_score, summary
            ),
        );

        Ok(AutoTuneResult {
            pitch_semitones: best_pitch,
            index_rate: best_index,
            protect: best_protect,
            rms_mix_rate: best_rms_mix,
            gain_db: rec_gain_db,
            recommended_gate_db,
            user_median_f0_hz,
            noise_floor_db,
            quality_score,
            takes_used,
            summary,
        })
    }
}
impl ProcessorFactory for RvcProcessorFactory {
    fn build(&self, profile: &VoiceProfile) -> Box<dyn VoiceProcessor> {
        match &profile.engine {
            VoiceEngineConfig::BuiltinDsp { .. } => self.fallback.build(profile),
            VoiceEngineConfig::RvcOnnx { .. } => {
                let Some(ref rt) = self.runtime else {
                    let reason = "Не установлены базовые модели RVC (ContentVec / RMVPE). Установите движок во вкладке «Дополнения».";
                    vc_core::log_warn(
                        "rvc-engine",
                        format!("Голос '{}' недоступен (fail-closed тишина): {}", profile.name, reason),
                    );
                    return self.fallback.unavailable(reason);
                };

                match VoiceModelAsset::load_with_cache(&self.root_dir, profile, &self.rvc_cfg, &self.gen_cache, &self.idx_cache) {
                    Ok(asset) => {
                        if !rt.has_encoder(asset.phone_dim) {
                            let reason = format!(
                                "Отсутствует базовый энкодер ContentVec ({}-dim). Установите движок во вкладке «Дополнения».",
                                asset.phone_dim
                            );
                            vc_core::log_warn(
                                "rvc-engine",
                                format!("Голос '{}' недоступен (fail-closed тишина): {}", profile.name, reason),
                            );
                            return self.fallback.unavailable(reason);
                        }
                        Box::new(RvcVoiceProcessor::new_with_scope(
                            Arc::clone(rt),
                            Arc::new(asset),
                            TelemetryScope::Live,
                        ))
                    }
                    Err(err) => {
                        vc_core::log_error(
                            "rvc-engine",
                            format!("Не удалось загрузить модель голоса '{}'", profile.name),
                            Some(err.clone()),
                        );
                        self.fallback.unavailable(format!("Ошибка загрузки модели: {}", err))
                    }
                }
            }
        }
    }
}

/// Ищет `.meta.json` рядом с моделью с учётом суффикса `.fp16.onnx`
/// (`jirinovsky.fp16.onnx` -> `jirinovsky.meta.json`).
fn load_voice_meta(onnx_full: &Path) -> Option<VoiceMetaJson> {
    let mut candidates = vec![onnx_full.with_extension("meta.json")];
    if let Some(fname) = onnx_full.file_name().and_then(|n| n.to_str()) {
        if let Some(stem) = fname.strip_suffix(".fp16.onnx") {
            if let Some(parent) = onnx_full.parent() {
                candidates.push(parent.join(format!("{stem}.meta.json")));
            }
        }
    }
    for cand in candidates {
        if let Ok(text) = fs::read_to_string(&cand) {
            if let Ok(meta) = serde_json::from_str::<VoiceMetaJson>(&text) {
                return Some(meta);
            }
        }
    }
    if let Some(parent) = onnx_full.parent() {
        if let Ok(entries) = fs::read_dir(parent) {
            let mut metas: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with(".meta.json"))
                })
                .collect();
            if metas.len() == 1 {
                if let Ok(text) = fs::read_to_string(metas.remove(0)) {
                    if let Ok(meta) = serde_json::from_str::<VoiceMetaJson>(&text) {
                        return Some(meta);
                    }
                }
            }
        }
    }
    None
}

fn resolve_path(root: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    }
}

#[cfg(test)]
mod cushion_tests {
    use super::{compute_dynamic_cushion_ms, initial_cushion_ms};

    #[test]
    fn test_adaptive_cushion_scales_with_block_and_hardware() {
        // Игровой профиль 80 мс (RMVPE): стартовый FIFO ~235 мс (вместо прежних 320 мс)
        let init_80 = initial_cushion_ms(80, true);
        assert!((init_80 - 155.0).abs() < 0.01);

        // Быстрая GPU (E2E = 45 мс) на 80 мс упирается в безопасный минимум 125 мс -> FIFO 205 мс
        let fast_80 = compute_dynamic_cushion_ms(80, true, 45.0, 0.0);
        assert!((fast_80 - 125.0).abs() < 0.01);

        // RX 5500 (E2E = 110 мс) на 80 мс -> cushion 155 мс -> FIFO 235 мс
        let rx_80 = compute_dynamic_cushion_ms(80, true, 110.0, 0.0);
        assert!((rx_80 - 155.0).abs() < 0.01);

        // Слабый ПК (E2E = 240 мс + штраф 40 мс) автоматически расширяет буфер до 346 мс (< 380 мс)
        let slow_120 = compute_dynamic_cushion_ms(120, true, 240.0, 40.0);
        assert!(slow_120 > 340.0 && slow_120 <= 380.0);
    }

    #[test]
    fn test_yin_profile_allows_tighter_cushion() {
        let init_60_yin = initial_cushion_ms(60, false);
        assert!((init_60_yin - 125.0).abs() < 0.01);
        let fast_60_yin = compute_dynamic_cushion_ms(60, false, 40.0, 0.0);
        assert!((fast_60_yin - 95.0).abs() < 0.01);
    }
}

#[cfg(test)]
mod telemetry_integration_tests {
    use super::*;
    use std::collections::HashSet;

    fn make_empty_runtime(tag: &str) -> SharedRvcRuntime {
        let dir = std::env::temp_dir().join(format!(
            "vc_rvc_telemetry_empty_{}_{}",
            tag,
            std::process::id()
        ));
        let cfg = RvcGlobalConfig {
            base_models_dir: dir.join("no_models").to_string_lossy().into_owned(),
            use_rmvpe: false,
            ..RvcGlobalConfig::default()
        };
        let rt = SharedRvcRuntime::load(&dir, cfg).expect("load empty runtime without ONNX");
        assert!(!rt.has_encoder(768));
        assert!(!rt.has_encoder(256));
        rt
    }

    #[test]
    fn test_shared_runtime_block_id_is_unique_across_threads() {
        let rt = Arc::new(make_empty_runtime("block_id"));

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let rt_c = Arc::clone(&rt);
                thread::spawn(move || {
                    (0..100).map(|_| rt_c.next_block_id()).collect::<Vec<u64>>()
                })
            })
            .collect();

        let mut all = HashSet::with_capacity(400);
        for h in handles {
            for id in h.join().expect("thread join") {
                assert!(id >= 1);
                assert!(all.insert(id), "duplicate block_id: {id}");
            }
        }
        assert_eq!(all.len(), 400);
    }

    #[test]
    fn test_missing_encoder_records_error_and_drains_synchronously() {
        let rt = make_empty_runtime("missing_encoder");

        let res = {
            let _drain = DrainOnDrop {
                telemetry: &rt.telemetry,
                scope: TelemetryScope::Bench,
            };
            let block_id = rt.next_block_id();
            rt.select_encoder(768, block_id, rt.telemetry.sender_ref(TelemetryScope::Bench))
        };
        assert!(res.is_err());

        let snap = rt.telemetry_stage_snapshot(TelemetryScope::Bench, TelemetryStage::ContentVec);
        assert_eq!(snap.count, 0);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.total_events(), 1);
        assert_eq!(snap.mean_us, None);
        assert_eq!(snap.p50_us, None);
        assert_eq!(snap.max_us, None);

        let live_snap =
            rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::ContentVec);
        assert_eq!(live_snap.total_events(), 0);
    }

    #[test]
    fn test_stage1_scoped_thread_panic_records_error_without_unwinding() {
        let rt = make_empty_runtime("scoped_panic");
        let block_id = rt.next_block_id();
        let sender = rt.telemetry.sender(TelemetryScope::Live);

        let (vec_join, f0_join) = thread::scope(|scope| {
            let h_vec = scope.spawn(|| -> Stage1VecRaw {
                panic!("simulated ContentVec panic");
            });
            let h_f0 = scope.spawn(|| -> Stage1F0Raw {
                Stage1F0Raw {
                    result: Ok((vec![1], vec![0.0])),
                    dur_us: 0,
                    skipped: true,
                    sub_timings: F0SubTimings::default(),
                }
            });
            (h_vec.join(), h_f0.join())
        });

        let (vec_res, f0_res) = resolve_stage1_join_results(vec_join, f0_join, block_id, &sender);
        assert!(vec_res.is_err());
        assert!(f0_res.is_ok());

        let cv = rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::ContentVec);
        assert_eq!(cv.count, 0);
        assert_eq!(cv.errors, 1);
        assert_eq!(cv.total_events(), 1);
        assert_eq!(cv.mean_us, None);
        assert_eq!(cv.p50_us, None);
        assert_eq!(cv.max_us, None);

        let f0 = rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::F0);
        assert_eq!(f0.count, 0);
        assert_eq!(f0.skipped, 1);
        assert_eq!(f0.errors, 0);
        assert_eq!(f0.total_events(), 1);
        assert_eq!(f0.mean_us, None);
    }

    #[test]
    fn test_live_stats_scope_guard_and_studio_bench_isolation() {
        assert!(should_update_live_stats(TelemetryScope::Live));
        assert!(!should_update_live_stats(TelemetryScope::Studio));
        assert!(!should_update_live_stats(TelemetryScope::Bench));

        let rt = make_empty_runtime("isolation");
        {
            let _drain = DrainOnDrop {
                telemetry: &rt.telemetry,
                scope: TelemetryScope::Studio,
            };
            let id = rt.next_block_id();
            let _ = rt.select_encoder(256, id, rt.telemetry.sender_ref(TelemetryScope::Studio));
        }

        let studio =
            rt.telemetry_stage_snapshot(TelemetryScope::Studio, TelemetryStage::ContentVec);
        let live = rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::ContentVec);
        let bench = rt.telemetry_stage_snapshot(TelemetryScope::Bench, TelemetryStage::ContentVec);

        assert_eq!(studio.errors, 1);
        assert_eq!(live.total_events(), 0);
        assert_eq!(bench.total_events(), 0);

        let live_stats = rt.live_stats.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(live_stats.chunks_processed, 0);
    }

    #[test]
    fn test_factory_readonly_telemetry_getters() {
        let dir =
            std::env::temp_dir().join(format!("vc_rvc_factory_getters_{}", std::process::id()));
        let cfg = RvcGlobalConfig {
            base_models_dir: dir.join("no_models").to_string_lossy().into_owned(),
            use_rmvpe: false,
            ..RvcGlobalConfig::default()
        };
        let factory = RvcProcessorFactory::new(&dir, cfg);
        assert!(factory.has_runtime());
        assert!(factory.is_telemetry_enabled());

        factory.set_telemetry_enabled(false);
        assert!(!factory.is_telemetry_enabled());

        factory.set_telemetry_enabled(true);
        assert!(factory.is_telemetry_enabled());
    }

    #[test]
    fn test_f0_sub_rmvpe_records_all_six_substages_without_yin() {
        let rt = make_empty_runtime("f0_sub_rmvpe");
        let block_id = rt.next_block_id();
        let sender = rt.telemetry.sender(TelemetryScope::Live);

        let vec_join: thread::Result<Stage1VecRaw> = Ok(Stage1VecRaw {
            result: Ok((vec![0.0; 768], 1)),
            dur_us: 10_000,
        });
        let f0_join: thread::Result<Stage1F0Raw> = Ok(Stage1F0Raw {
            result: Ok((vec![1], vec![0.0])),
            dur_us: 92_000,
            skipped: false,
            sub_timings: F0SubTimings {
                mel_us: Some(2_500),
                lock_wait_us: Some(50),
                ort_inference_us: Some(87_000),
                extraction_us: Some(450),
                decode_us: Some(1_100),
                quantize_us: Some(100),
                yin_us: None,
                failed_stage: None,
            },
        });

        let (v_res, f_res) = resolve_stage1_join_results(vec_join, f0_join, block_id, &sender);
        assert!(v_res.is_ok());
        assert!(f_res.is_ok());

        let f0 = rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::F0);
        assert_eq!(f0.count, 1);
        assert_eq!(f0.mean_us, Some(92_000.0));

        let mut sum_mean = 0.0f64;
        for sub in F0SubStage::RMVPE_STAGES {
            let s = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, sub);
            assert_eq!(s.count, 1);
            assert_eq!(s.errors, 0);
            sum_mean += s.mean_us.expect("RMVPE sub-stage must have mean");
        }
        assert!(sum_mean <= f0.mean_us.unwrap());

        let yin = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::Yin);
        assert_eq!(yin.total_events(), 0);
        assert_eq!(yin.mean_us, None);
    }

    #[test]
    fn test_f0_sub_yin_fallback_stays_separate_from_rmvpe() {
        let rt = make_empty_runtime("f0_sub_yin");
        let block_id = rt.next_block_id();
        let sender = rt.telemetry.sender(TelemetryScope::Bench);

        let vec_join: thread::Result<Stage1VecRaw> = Ok(Stage1VecRaw {
            result: Ok((vec![0.0; 768], 1)),
            dur_us: 8_000,
        });
        let f0_join: thread::Result<Stage1F0Raw> = Ok(Stage1F0Raw {
            result: Ok((vec![1], vec![0.0])),
            dur_us: 3_200,
            skipped: false,
            sub_timings: F0SubTimings {
                yin_us: Some(3_050),
                quantize_us: Some(120),
                ..F0SubTimings::default()
            },
        });

        let (v_res, f_res) = resolve_stage1_join_results(vec_join, f0_join, block_id, &sender);
        assert!(v_res.is_ok());
        assert!(f_res.is_ok());

        let yin = rt.telemetry_f0_sub_snapshot(TelemetryScope::Bench, F0SubStage::Yin);
        let quant = rt.telemetry_f0_sub_snapshot(TelemetryScope::Bench, F0SubStage::Quantize);
        assert_eq!(yin.count, 1);
        assert_eq!(yin.p50_us, Some(3_050));
        assert_eq!(quant.count, 1);
        assert_eq!(quant.p50_us, Some(120));

        for rmvpe_only in [
            F0SubStage::Mel,
            F0SubStage::LockWait,
            F0SubStage::OrtInference,
            F0SubStage::Extraction,
            F0SubStage::Decode,
        ] {
            let s = rt.telemetry_f0_sub_snapshot(TelemetryScope::Bench, rmvpe_only);
            assert_eq!(s.total_events(), 0);
            assert_eq!(s.mean_us, None);
        }
    }

    #[test]
    fn test_f0_sub_partial_error_preserves_completed_substages() {
        let rt = make_empty_runtime("f0_sub_partial_err");
        let block_id = rt.next_block_id();
        let sender = rt.telemetry.sender(TelemetryScope::Live);

        let vec_join: thread::Result<Stage1VecRaw> = Ok(Stage1VecRaw {
            result: Ok((vec![0.0; 768], 1)),
            dur_us: 9_000,
        });
        let f0_join: thread::Result<Stage1F0Raw> = Ok(Stage1F0Raw {
            result: Err("RMVPE run error: simulated".to_string()),
            dur_us: 4_500,
            skipped: false,
            sub_timings: F0SubTimings {
                mel_us: Some(2_100),
                lock_wait_us: Some(40),
                failed_stage: Some(F0SubStage::OrtInference),
                ..F0SubTimings::default()
            },
        });

        let (v_res, f_res) = resolve_stage1_join_results(vec_join, f0_join, block_id, &sender);
        assert!(v_res.is_ok());
        assert!(f_res.is_err());

        let f0 = rt.telemetry_stage_snapshot(TelemetryScope::Live, TelemetryStage::F0);
        assert_eq!(f0.count, 0);
        assert_eq!(f0.errors, 1);

        let mel = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::Mel);
        let lock = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::LockWait);
        let ort = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::OrtInference);
        let ext = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::Extraction);
        let dec = rt.telemetry_f0_sub_snapshot(TelemetryScope::Live, F0SubStage::Decode);

        assert_eq!(mel.count, 1);
        assert_eq!(mel.p50_us, Some(2_100));
        assert_eq!(lock.count, 1);
        assert_eq!(lock.p50_us, Some(40));
        assert_eq!(ort.count, 0);
        assert_eq!(ort.errors, 1);
        assert_eq!(ext.total_events(), 0);
        assert_eq!(dec.total_events(), 0);
    }

    #[test]
    fn test_f0_profile_summary_reflects_actual_config() {
        let dir =
            std::env::temp_dir().join(format!("vc_rvc_f0_profile_cfg_{}", std::process::id()));
        let cfg = RvcGlobalConfig {
            base_models_dir: dir.join("no_models").to_string_lossy().into_owned(),
            use_rmvpe: false,
            block_ms: 80,
            extra_context_ms: 100,
            cpu_threads: 8,
            index_nprobe: 4,
            ..RvcGlobalConfig::default()
        };
        let rt = SharedRvcRuntime::load(&dir, cfg).expect("load runtime with 80/100 config");
        let summary = rt.f0_profile_summary();
        assert!(summary.contains("YIN-CPU"));
        assert!(summary.contains("block=80 мс"));
        assert!(summary.contains("extra=100 мс"));
        assert!(summary.contains("окно=240 мс"));
        assert!(summary.contains("mel=25→32 кадров"));
        assert!(summary.contains("S1=standard (6/6, spin=def)"));
    }

    #[test]
    fn test_stage1_cpu_profile_defaults_to_candidate_i_and_supports_overrides() {
        let cfg = RvcGlobalConfig {
            cpu_threads: 8,
            use_rmvpe: true,
            ..RvcGlobalConfig::default()
        };

        // По умолчанию (unset) — Candidate I (6/4, allow_spinning=false)
        let def_plan = resolve_stage1_cpu_plan(&cfg, false, false, None);
        assert_eq!(def_plan.profile_name, "candidate_i");
        assert_eq!(def_plan.vec_threads, 6);
        assert_eq!(def_plan.rmvpe_threads, 4);
        assert_eq!(def_plan.vec_allow_spinning, Some(false));
        assert_eq!(def_plan.rmvpe_allow_spinning, Some(false));
        assert!(!def_plan.unknown_env_value);
        assert!(!def_plan.ignored_non_cpu_parallel);

        // Пустое значение — эквивалентно unset (Candidate I)
        let empty_plan = resolve_stage1_cpu_plan(&cfg, false, false, Some("   "));
        assert_eq!(empty_plan, def_plan);

        // Явное candidate_i — эквивалентно новому профилю по умолчанию
        let explicit_i = resolve_stage1_cpu_plan(&cfg, false, false, Some("  CANDIDATE_I "));
        assert_eq!(explicit_i, def_plan);

        // Явный возврат к Baseline A (4/4, allow_spinning=Default)
        let base_a = resolve_stage1_cpu_plan(&cfg, false, false, Some("  BASELINE_A "));
        assert_eq!(base_a.profile_name, "baseline_a");
        assert_eq!(base_a.vec_threads, 4);
        assert_eq!(base_a.rmvpe_threads, 4);
        assert_eq!(base_a.vec_allow_spinning, None);
        assert_eq!(base_a.rmvpe_allow_spinning, None);
        assert!(!base_a.unknown_env_value);
        assert!(!base_a.ignored_non_cpu_parallel);

        // Неизвестное значение — предупреждение + безопасное использование Candidate I
        let unk = resolve_stage1_cpu_plan(&cfg, false, false, Some("candidate_x"));
        assert_eq!(unk.profile_name, "candidate_i");
        assert_eq!(unk.vec_threads, 6);
        assert_eq!(unk.rmvpe_threads, 4);
        assert_eq!(unk.vec_allow_spinning, Some(false));
        assert_eq!(unk.rmvpe_allow_spinning, Some(false));
        assert!(unk.unknown_env_value);
        assert!(!unk.ignored_non_cpu_parallel);
    }

    #[test]
    fn test_stage1_cpu_profile_does_not_affect_dml_or_yin() {
        let cfg = RvcGlobalConfig {
            cpu_threads: 8,
            use_rmvpe: true,
            ..RvcGlobalConfig::default()
        };

        // DirectML для ContentVec, RMVPE или обоих: профиль Stage 1 не применяется
        for (vec_dml, f0_dml) in [(true, false), (false, true), (true, true)] {
            let dml_unset = resolve_stage1_cpu_plan(&cfg, vec_dml, f0_dml, None);
            assert_eq!(dml_unset.profile_name, "standard");
            assert_eq!(dml_unset.vec_threads, 6);
            assert_eq!(dml_unset.rmvpe_threads, 6);
            assert_eq!(dml_unset.vec_allow_spinning, None);
            assert_eq!(dml_unset.rmvpe_allow_spinning, None);
            assert!(!dml_unset.unknown_env_value);
            assert!(!dml_unset.ignored_non_cpu_parallel);

            for known_env in ["candidate_i", "baseline_a"] {
                let p = resolve_stage1_cpu_plan(&cfg, vec_dml, f0_dml, Some(known_env));
                assert_eq!(p.profile_name, "standard");
                assert_eq!(p.vec_threads, 6);
                assert_eq!(p.rmvpe_threads, 6);
                assert_eq!(p.vec_allow_spinning, None);
                assert_eq!(p.rmvpe_allow_spinning, None);
                assert!(!p.unknown_env_value);
                assert!(p.ignored_non_cpu_parallel);
            }

            let dml_unk = resolve_stage1_cpu_plan(&cfg, vec_dml, f0_dml, Some("unknown"));
            assert_eq!(dml_unk.profile_name, "standard");
            assert_eq!(dml_unk.vec_threads, 6);
            assert_eq!(dml_unk.rmvpe_threads, 6);
            assert_eq!(dml_unk.vec_allow_spinning, None);
            assert_eq!(dml_unk.rmvpe_allow_spinning, None);
            assert!(dml_unk.unknown_env_value);
            assert!(!dml_unk.ignored_non_cpu_parallel);
        }

        // YIN-режим (use_rmvpe=false): сохраняются стандартные параметры без Candidate I
        let yin_cfg = RvcGlobalConfig {
            cpu_threads: 8,
            use_rmvpe: false,
            ..RvcGlobalConfig::default()
        };
        let yin_def = resolve_stage1_cpu_plan(&yin_cfg, false, false, None);
        assert_eq!(yin_def.profile_name, "standard");
        assert_eq!(yin_def.vec_threads, 6);
        assert_eq!(yin_def.rmvpe_threads, 6);
        assert_eq!(yin_def.vec_allow_spinning, None);
        assert_eq!(yin_def.rmvpe_allow_spinning, None);
        assert!(!yin_def.unknown_env_value);
        assert!(!yin_def.ignored_non_cpu_parallel);

        let yin_i = resolve_stage1_cpu_plan(&yin_cfg, false, false, Some("candidate_i"));
        assert_eq!(yin_i.profile_name, "standard");
        assert_eq!(yin_i.vec_threads, 6);
        assert_eq!(yin_i.rmvpe_threads, 6);
        assert_eq!(yin_i.vec_allow_spinning, None);
        assert_eq!(yin_i.rmvpe_allow_spinning, None);
        assert!(!yin_i.unknown_env_value);
        assert!(yin_i.ignored_non_cpu_parallel);
    }
}