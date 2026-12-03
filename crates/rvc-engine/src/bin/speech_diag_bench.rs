//! Автономный диагностический и регрессионный стенд качества речи и шумоподавления RVC.
//!
//! Воспроизводит реальный аудиотракт `NoiseGate -> StreamingResampler (48k->16k) -> HighPass80Hz ->
//! rolling_16k -> worker_s1 silence detector -> ContentVec || RMVPE -> VcIndex + Protect ->
//! Generator -> apply_rms_envelope -> resample_mono -> SolaStitcher -> SoftLimiter`
//! на локальных WAV-записях без изменения production-кода и настроек пользователя.

use std::env;
use std::f32::consts::PI;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use rvc_engine::audio::{resample_mono, HighPass80Hz, SolaStitcher, StreamingResampler};
use rvc_engine::pipeline::{
    apply_rms_envelope, compute_window_params, SharedRvcRuntime, VoiceModelAsset,
};
use rvc_engine::FastNormalRng;
use serde::{Deserialize, Serialize};
use vc_core::dsp::{NoiseGate, SoftLimiter};
use vc_core::{ConfigStore, NoiseGateConfig, VoiceEngineConfig, VoiceProfile};

const DIAG_VERSION: &str = "speech-diag-v1";
const DEFAULT_RNG_SEED: u64 = 0x5EED_1234_ABCD_EF01;
const SEED_STEP: u64 = 0x9E37_79B9_7F4A_7C15;
const STREAM_SR: u32 = 48_000;
const FRAME_10MS_48K: usize = 480;
const WORKER_S1_RMS_THRESH: f32 = 0.0012;
const WORKER_S1_HANGOVER_BLOCKS: u8 = 3;
const LIVE_RMS_MIX_RATE: f32 = 0.65;
const LIMITER_CEILING: f32 = 0.96;

#[derive(Debug, Clone)]
struct CliArgs {
    wav_path: PathBuf,
    config_root: PathBuf,
    voice_id: Option<String>,
    ort_dll_path: Option<PathBuf>,
    out_dir: PathBuf,
    label: String,
    override_gate_enabled: Option<bool>,
    override_gate_db: Option<f32>,
    override_index_rate: Option<f32>,
    override_protect: Option<f32>,
    override_rms_mix: Option<f32>,
    seed: u64,
    seeds_count: usize,
    save_wavs: bool,
    compare_baseline: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct WavMono {
    sample_rate: u32,
    bits_per_sample: u16,
    format_tag: u16,
    samples: Vec<f32>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct StatsMs {
    count: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiagPassport {
    diag_version: String,
    label: String,
    wav_path: String,
    wav_sha256: String,
    wav_sample_rate: u32,
    wav_bits_per_sample: u16,
    wav_format_tag: u16,
    wav_duration_sec: f64,
    config_root: String,
    voice_id: String,
    voice_name: String,
    vec_backend: String,
    f0_backend: String,
    gen_backend: String,
    stage1_profile: String,
    gate_enabled: bool,
    gate_threshold_db: f32,
    gate_attack_ms: f32,
    gate_hold_ms: f32,
    gate_release_ms: f32,
    block_ms: u32,
    extra_context_ms: u32,
    right_pad_ms: u32,
    sola_fade_ms: u32,
    sola_search_ms: u32,
    window_ms: u32,
    index_rate: f32,
    protect: f32,
    rms_mix_rate: f32,
    gain_db: f32,
    pitch_semitones: i32,
    seed: u64,
    seeds_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AlignmentInfo {
    theoretical_lag_samples: usize,
    theoretical_lag_ms: f64,
    measured_xcorr_lag_samples: usize,
    measured_xcorr_lag_ms: f64,
    xcorr_peak: f64,
    recording_kind: String,
    noise_floor_t0_db: f64,
    speech_p80_t0_db: f64,
    speech_islands_count: usize,
    total_frames_10ms: usize,
    speech_frames_10ms: usize,
    onset_frames_10ms: usize,
    offset_frames_10ms: usize,
    quiet_or_fricative_frames_10ms: usize,
    post_word_tail_frames_10ms: usize,
    pause_frames_10ms: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DropEvent {
    start_sec: f64,
    end_sec: f64,
    duration_ms: usize,
    region: String,
    t0_db: f64,
    t1_db: f64,
    t5a_db: f64,
    t5b_db: f64,
    t6_db: f64,
    drop_t0_to_t6_db: f64,
    primary_stage: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProblemAMetrics {
    onset_clipped_ms_mean: f64,
    onset_clipped_ms_max: f64,
    onset_drop_t0_to_t1_db: f64,
    onset_drop_t0_to_t6_db: f64,
    quiet_fricative_erased_t1_pct: f64,
    quiet_fricative_erased_t6_pct: f64,
    offset_drop_t0_to_t1_db: f64,
    offset_drop_t5a_to_t5b_db: f64,
    offset_drop_t0_to_t6_db: f64,
    speech_blocks_total: usize,
    speech_blocks_dropped_by_s1_vad: usize,
    hf_consonant_ratio_t0_pct: f64,
    hf_consonant_ratio_t6_pct: f64,
    hf_consonant_delta_db: f64,
    protect_disabled_on_fricative_pct: f64,
    sola_jump_ge_6ms_count: usize,
    sola_max_jump_ms: f64,
    sola_ncc_p05: f64,
    sola_ncc_min: f64,
    boundary_click_ratio: f64,
    top_drop_events: Vec<DropEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProblemBMetrics {
    total_blocks: usize,
    s1_active_blocks: usize,
    s1_hangover_blocks: usize,
    s1_silent_blocks: usize,
    noise_pass_rate_t1_pct: f64,
    noise_pass_rate_t2_pct: f64,
    post_word_babble_mean_db: f64,
    post_word_babble_max_db: f64,
    post_word_babble_boost_db: f64,
    pause_noise_t0_mean_db: f64,
    pause_noise_t1_mean_db: f64,
    pause_noise_t6_mean_db: f64,
    pause_noise_boost_t6_vs_t0_db: f64,
    rms_env_noise_boost_t5b_vs_t2_db: f64,
    rms_env_branch_b1_pct: f64,
    rms_env_branch_b2_pct: f64,
    rms_env_branch_b3_pct: f64,
    rms_env_clamp015_active_pct: f64,
    rmvpe_voiced_on_pause_pct: f64,
    output_mod_2_8hz_on_pause: f64,
    gen_errors: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PerfMetrics {
    active_voice_blocks: usize,
    contentvec: Option<StatsMs>,
    f0: Option<StatsMs>,
    vcindex: Option<StatsMs>,
    stage1: Option<StatsMs>,
    generator: Option<StatsMs>,
    est_pipe_rtf_mean: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MultiSeedStability {
    seeds_tested: Vec<u64>,
    frame_energy_std_mean_db: f64,
    frame_energy_std_p95_db: f64,
    onset_clipped_ms_per_seed: Vec<f64>,
    quiet_erased_t6_pct_per_seed: Vec<f64>,
    pause_boost_db_per_seed: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SavedWavs {
    after_gate: Option<String>,
    after_gen_raw_sola: Option<String>,
    after_rms_env_sola: Option<String>,
    final_out: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RegressionDelta {
    baseline_path: String,
    delta_onset_clipped_ms: f64,
    delta_quiet_erased_t6_pct: f64,
    delta_offset_drop_t6_db: f64,
    delta_s1_dropped_blocks: i64,
    delta_sola_jumps: i64,
    delta_post_word_babble_db: f64,
    delta_pause_noise_boost_db: f64,
    delta_contentvec_mean_ms: Option<f64>,
    delta_generator_mean_ms: Option<f64>,
    no_noise_regression: bool,
    no_perf_regression: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DiagReport {
    passport: DiagPassport,
    alignment: AlignmentInfo,
    problem_a: ProblemAMetrics,
    problem_b: ProblemBMetrics,
    perf: PerfMetrics,
    multi_seed: Option<MultiSeedStability>,
    saved_wavs: SavedWavs,
    regression: Option<RegressionDelta>,
}

/// Диагностическое зеркало `SolaStitcher` — вычисляет точно те же `best_off` и `ncc_peak`,
/// не меняя production `audio.rs`.
struct SolaProbe {
    block_len: usize,
    fade_len: usize,
    search_len: usize,
    prev_tail: Vec<f32>,
    has_prev: bool,
    prev_off: Option<usize>,
}

#[derive(Debug, Clone, Copy)]
struct SolaStepStat {
    delta_off_ms: f64,
    ncc_peak: Option<f64>,
}

impl SolaProbe {
    fn new(block_len: usize, fade_len: usize, search_len: usize) -> Self {
        let fade_len = fade_len.max(16).min(block_len);
        Self {
            block_len,
            fade_len,
            search_len,
            prev_tail: vec![0.0f32; fade_len],
            has_prev: false,
            prev_off: None,
        }
    }

    fn required_candidate_len(&self) -> usize {
        self.block_len + self.fade_len + self.search_len
    }

    fn on_silence(&mut self) {
        self.prev_tail.fill(0.0);
        self.has_prev = false;
        self.prev_off = None;
    }

    fn on_voice(&mut self, candidate: &[f32], sr: u32) -> SolaStepStat {
        let req = self.required_candidate_len();
        if candidate.len() < req {
            let mut padded = vec![0.0f32; req];
            let offset = req - candidate.len();
            padded[offset..].copy_from_slice(candidate);
            return self.on_voice(&padded, sr);
        }

        let center = self.search_len / 2;
        if !self.has_prev {
            let best_off = center;
            let tail_start = best_off + self.block_len;
            self.prev_tail
                .copy_from_slice(&candidate[tail_start..tail_start + self.fade_len]);
            self.has_prev = true;
            self.prev_off = Some(best_off);
            return SolaStepStat {
                delta_off_ms: 0.0,
                ncc_peak: None,
            };
        }

        let tail_energy: f64 = self
            .prev_tail
            .iter()
            .map(|&v| (v as f64) * (v as f64))
            .sum();
        let mut best_off = center;
        let mut best_ncc: Option<f64> = None;

        if tail_energy > 1e-8 && self.search_len > 0 {
            let scan_len = self.fade_len + self.search_len;
            let mut prefix_sq = Vec::with_capacity(scan_len + 1);
            prefix_sq.push(0.0f64);
            let mut acc = 0.0f64;
            for &s in &candidate[..scan_len] {
                acc += (s as f64) * (s as f64);
                prefix_sq.push(acc);
            }
            let center_f = (center.max(1)) as f64;
            let mut best_score = f64::NEG_INFINITY;
            let mut best_raw_ncc = 0.0f64;

            for d in 0..=self.search_len {
                let seg = &candidate[d..d + self.fade_len];
                let mut dot = 0.0f64;
                for (&a, &b) in self.prev_tail.iter().zip(seg.iter()) {
                    dot += (a as f64) * (b as f64);
                }
                let seg_energy = (prefix_sq[d + self.fade_len] - prefix_sq[d]).max(1e-8);
                let ncc = dot / (tail_energy * seg_energy).sqrt();
                let dist = ((d as f64) - (center as f64)) / center_f;
                let score = ncc - 0.015 * dist * dist;
                if score > best_score {
                    best_score = score;
                    best_off = d;
                    best_raw_ncc = ncc;
                }
            }
            best_ncc = Some(best_raw_ncc);
        }

        let delta_off_ms = self
            .prev_off
            .map(|p| (best_off.abs_diff(p) as f64) * 1000.0 / (sr as f64))
            .unwrap_or(0.0);

        let tail_start = best_off + self.block_len;
        self.prev_tail
            .copy_from_slice(&candidate[tail_start..tail_start + self.fade_len]);
        self.prev_off = Some(best_off);

        SolaStepStat {
            delta_off_ms,
            ncc_peak: best_ncc,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RmsEnvProbeCounts {
    hops_total: usize,
    branch_b1: usize,
    branch_b2: usize,
    branch_b3: usize,
    clamp015_hits: usize,
    low_in_boost_sum_db: f64,
    low_in_boost_count: usize,
}

/// Диагностическое зеркало `apply_rms_envelope` (анализирует ровно ту же формулу `pipeline.rs`).
fn probe_rms_envelope(
    input_16k: &[f32],
    gen_audio_before: &[f32],
    rms_mix_rate: f32,
    counts: &mut RmsEnvProbeCounts,
) {
    let n_in = input_16k.len();
    let n_out = gen_audio_before.len();
    if n_in == 0 || n_out == 0 {
        return;
    }

    let mix = rms_mix_rate.clamp(0.0, 1.0);
    let power = 1.0 - mix;
    let hop_in = 320usize;
    let win_in = 1024usize;
    let n_hops = n_in.div_ceil(hop_in).max(1);
    let win_out = ((win_in as u64 * n_out as u64) / (n_in.max(1) as u64)).max(1) as usize;

    // Берём только 4 хопа (80 мс), соответствующие излучаемому окну `[112..192 мс]` (хопы 5..9 из 12)
    let lo_hop = (n_hops / 2).saturating_sub(1);
    let hi_hop = (lo_hop + 4).min(n_hops);

    for h in lo_hop..hi_hop {
        let c_in = (h * hop_in + hop_in / 2).min(n_in.saturating_sub(1));
        let i0 = c_in.saturating_sub(win_in / 2);
        let i1 = (i0 + win_in).min(n_in).max(i0 + 1);

        let c_out = ((c_in as u64 * n_out as u64) / (n_in.max(1) as u64)) as usize;
        let o0 = c_out.saturating_sub(win_out / 2);
        let o1 = (o0 + win_out).min(n_out).max(o0 + 1);

        let rms_in = (input_16k[i0..i1].iter().map(|&x| x * x).sum::<f32>() / ((i1 - i0) as f32)
            + 1e-10)
            .sqrt();
        let rms_out = (gen_audio_before[o0..o1].iter().map(|&x| x * x).sum::<f32>()
            / ((o1 - o0) as f32)
            + 1e-10)
            .sqrt();

        counts.hops_total += 1;
        let ratio = rms_in / rms_out.max(1e-4);
        let scale = if rms_in < 0.0010 {
            counts.branch_b1 += 1;
            0.0
        } else if rms_in < 0.0040 {
            counts.branch_b2 += 1;
            let g = (rms_in - 0.0010) / (0.0040 - 0.0010);
            ratio.clamp(0.0, 1.5).powf(power) * g
        } else {
            counts.branch_b3 += 1;
            if ratio < 0.15 {
                counts.clamp015_hits += 1;
            }
            ratio.clamp(0.15, 2.0).powf(power)
        };

        // Фиксируем буст на тихих/шумовых хопах (-58..-38 dBFS, т.е. rms_in в 0.0012..0.0126)
        if (0.0012..=0.0126).contains(&rms_in) && scale > 0.0 {
            let out_after = (rms_out * scale).max(1e-7);
            let boost_db = 20.0 * (out_after as f64 / rms_in as f64).log10();
            counts.low_in_boost_sum_db += boost_db;
            counts.low_in_boost_count += 1;
        }
    }
}

/// Простой биквад-фильтр Баттерворта 2-го порядка ВЧ @ 2000 Гц (для выделения ВЧ-энергии согласных 2–7 кГц).
struct HighPass2kHz {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    x1: f32,
    x2: f32,
    y1: f32,
    y2: f32,
}

impl HighPass2kHz {
    fn new(sr: u32) -> Self {
        let fs = sr.max(8_000) as f32;
        let fc = 2000.0f32;
        let w0 = 2.0 * PI * fc / fs;
        let cos_w0 = w0.cos();
        let alpha = w0.sin() / std::f32::consts::SQRT_2;
        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            x1: 0.0,
            x2: 0.0,
            y1: 0.0,
            y2: 0.0,
        }
    }

    fn filter(&mut self, samples: &[f32]) -> Vec<f32> {
        let mut out = Vec::with_capacity(samples.len());
        for &x in samples {
            let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
                - self.a1 * self.y1
                - self.a2 * self.y2;
            self.x2 = self.x1;
            self.x1 = x;
            self.y2 = self.y1;
            self.y1 = y;
            out.push(y);
        }
        out
    }
}

fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, bytes4) in w[..16].iter_mut().zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*bytes4);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Не удалось прочитать {}: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

fn read_wav_mono(path: &Path) -> Result<WavMono, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Не удалось прочитать WAV {}: {e}", path.display()))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(format!("Некорректный WAV-файл: {}", path.display()));
    }

    let mut pos = 12usize;
    let mut format_tag = None;
    let mut channels = None;
    let mut sample_rate = None;
    let mut bits_per_sample = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let sz = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + sz > bytes.len() {
            return Err("Обрезан чанк внутри WAV.".to_string());
        }
        if id == b"fmt " {
            if sz < 16 {
                return Err("Слишком короткий fmt-чанк WAV.".to_string());
            }
            format_tag = Some(u16::from_le_bytes([bytes[pos], bytes[pos + 1]]));
            channels = Some(u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]));
            sample_rate = Some(u32::from_le_bytes([
                bytes[pos + 4],
                bytes[pos + 5],
                bytes[pos + 6],
                bytes[pos + 7],
            ]));
            bits_per_sample = Some(u16::from_le_bytes([bytes[pos + 14], bytes[pos + 15]]));
        } else if id == b"data" {
            data_slice = Some(&bytes[pos..pos + sz]);
        }
        pos += sz + (sz & 1);
    }

    let format_tag = format_tag.ok_or_else(|| "Отсутствует fmt-чанк WAV.".to_string())?;
    let channels = channels.ok_or_else(|| "Не найдено число каналов WAV.".to_string())?;
    let sample_rate = sample_rate.ok_or_else(|| "Не найдена частота WAV.".to_string())?;
    let bits_per_sample = bits_per_sample.ok_or_else(|| "Не найдена битность WAV.".to_string())?;
    let raw_data = data_slice.ok_or_else(|| "Отсутствует data-чанк WAV.".to_string())?;

    if channels != 1 {
        return Err(format!(
            "Требуется mono WAV (channels=1), но в файле channels={channels}."
        ));
    }

    let samples = match (format_tag, bits_per_sample) {
        (1, 16) => raw_data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| i16::from_le_bytes(c) as f32 / 32_768.0)
            .collect::<Vec<f32>>(),
        (1, 24) => raw_data
            .as_chunks::<3>()
            .0
            .iter()
            .map(|&c| {
                let sign = if (c[2] & 0x80) != 0 { 0xFF } else { 0x00 };
                let v = i32::from_le_bytes([c[0], c[1], c[2], sign]);
                v as f32 / 8_388_608.0
            })
            .collect::<Vec<f32>>(),
        (1, 32) => raw_data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| i32::from_le_bytes(c) as f32 / 2_147_483_648.0)
            .collect::<Vec<f32>>(),
        (3, 32) => raw_data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&c| f32::from_le_bytes(c).clamp(-1.0, 1.0))
            .collect::<Vec<f32>>(),
        _ => {
            return Err(format!(
                "Неподдерживаемый формат WAV: tag={format_tag}, bits={bits_per_sample}."
            ));
        }
    };

    Ok(WavMono {
        sample_rate,
        bits_per_sample,
        format_tag,
        samples,
    })
}

fn write_wav_pcm16(path: &Path, samples: &[f32], sr: u32) -> Result<(), String> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&(sr * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());

    for &s in samples {
        let clamped = if s.is_finite() {
            s.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let pcm = (clamped * 32_767.0).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    fs::write(path, out).map_err(|e| format!("Не удалось записать WAV {}: {e}", path.display()))
}

#[inline]
fn rms_of(slice: &[f32]) -> f64 {
    if slice.is_empty() {
        return 0.0;
    }
    let sum: f64 = slice.iter().map(|&x| (x as f64) * (x as f64)).sum();
    (sum / (slice.len() as f64)).sqrt()
}

#[inline]
fn rms_to_db(rms: f64) -> f64 {
    if rms <= 1e-5 {
        -100.0
    } else {
        (20.0 * rms.log10()).clamp(-100.0, 0.0)
    }
}

fn quantile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize_ms(vals: &[f64]) -> Option<StatsMs> {
    if vals.is_empty() {
        return None;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mean_ms = sorted.iter().sum::<f64>() / (sorted.len() as f64);
    Some(StatsMs {
        count: sorted.len(),
        mean_ms: round2(mean_ms),
        p50_ms: round2(quantile(&sorted, 0.50)),
        p95_ms: round2(quantile(&sorted, 0.95)),
        p99_ms: round2(quantile(&sorted, 0.99)),
        max_ms: round2(*sorted.last().unwrap_or(&0.0)),
    })
}

#[inline]
fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[inline]
fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn frame_rms_db_10ms(samples: &[f32], offset: usize, count: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(count);
    for f in 0..count {
        let s0 = offset + f * FRAME_10MS_48K;
        let s1 = (s0 + FRAME_10MS_48K).min(samples.len());
        if s0 >= samples.len() || s1 <= s0 {
            out.push(-100.0);
        } else {
            out.push(rms_to_db(rms_of(&samples[s0..s1])));
        }
    }
    out
}

fn frame_hf_ratio_10ms(
    samples: &[f32],
    hf_samples: &[f32],
    offset: usize,
    count: usize,
) -> Vec<f64> {
    let mut out = Vec::with_capacity(count);
    for f in 0..count {
        let s0 = offset + f * FRAME_10MS_48K;
        let s1 = (s0 + FRAME_10MS_48K)
            .min(samples.len())
            .min(hf_samples.len());
        if s0 >= s1 {
            out.push(0.0);
        } else {
            let full_e: f64 = samples[s0..s1]
                .iter()
                .map(|&x| (x as f64) * (x as f64))
                .sum();
            let hf_e: f64 = hf_samples[s0..s1]
                .iter()
                .map(|&x| (x as f64) * (x as f64))
                .sum();
            if full_e < 1e-10 {
                out.push(0.0);
            } else {
                out.push((hf_e / full_e).clamp(0.0, 1.0));
            }
        }
    }
    out
}

/// Уточняет лаг `T0 -> T6` по нормированной кросс-корреляции 10-мс RMS-огибающих в окне `[0..90 мс]`.
fn measure_envelope_xcorr_lag(t0: &[f32], t6: &[f32]) -> (usize, f64) {
    let env_step = 48usize; // 1 мс шаг для точной оценки лага
    let n0 = t0.len() / env_step;
    let n6 = t6.len() / env_step;
    if n0 < 120 || n6 < 120 {
        return (0, 0.0);
    }
    let e0: Vec<f64> = (0..n0)
        .map(|i| rms_of(&t0[i * env_step..(i + 1) * env_step]))
        .collect();
    let e6: Vec<f64> = (0..n6)
        .map(|i| rms_of(&t6[i * env_step..(i + 1) * env_step]))
        .collect();

    let max_lag_ms = 90usize.min(n6.saturating_sub(20));
    let mut best_lag_ms = 0usize;
    let mut best_corr = f64::NEG_INFINITY;

    for lag in 0..=max_lag_ms {
        let len = n0.min(n6 - lag);
        if len < 50 {
            continue;
        }
        let mut dot = 0.0f64;
        let mut s0 = 0.0f64;
        let mut s6 = 0.0f64;
        for (&a, &b) in e0[..len].iter().zip(&e6[lag..lag + len]) {
            dot += a * b;
            s0 += a * a;
            s6 += b * b;
        }
        let denom = (s0 * s6).sqrt();
        let corr = if denom > 1e-12 { dot / denom } else { 0.0 };
        if corr > best_corr {
            best_corr = corr;
            best_lag_ms = lag;
        }
    }
    (best_lag_ms * env_step, best_corr.max(0.0))
}

/// Оценивает слогоподобную модуляцию огибающей в полосе 2–8 Гц на неречевых кадрах (100 Гц сетка).
fn compute_pause_modulation_2_8hz(t6_db: &[f64], is_pause: &[bool]) -> f64 {
    // Преобразуем dB в линейный RMS и ищем среднюю вариацию между быстрым (30 мс) и медленным (250 мс) скользящим средним
    let mut vals = Vec::new();
    let n = t6_db.len().min(is_pause.len());
    if n < 30 {
        return 0.0;
    }
    let lin: Vec<f64> = t6_db
        .iter()
        .map(|&db| {
            if db <= -95.0 {
                0.0
            } else {
                10.0f64.powf(db / 20.0)
            }
        })
        .collect();

    for i in 12..n.saturating_sub(12) {
        if !is_pause[i] {
            continue;
        }
        let fast = (lin[i - 1] + lin[i] + lin[i + 1]) / 3.0;
        let slow: f64 = lin[i - 12..=i + 12].iter().sum::<f64>() / 25.0;
        vals.push((fast - slow).abs());
    }
    if vals.is_empty() {
        return 0.0;
    }
    let mean_dev = vals.iter().sum::<f64>() / (vals.len() as f64);
    round3(mean_dev * 1000.0)
}

/// Оценивает коэффициент кликов на границах 80-мс блоков (пик |Δx| на стыке / медиана внутри блока).
fn compute_boundary_click_ratio(samples: &[f32], block_samples: usize) -> f64 {
    if samples.len() < block_samples * 3 || block_samples < 64 {
        return 0.0;
    }
    let mut interior = Vec::new();
    let mut boundaries = Vec::new();
    let n_blocks = samples.len() / block_samples;
    for b in 1..n_blocks {
        let edge = b * block_samples;
        if edge + 4 >= samples.len() || edge < 4 {
            continue;
        }
        let mut edge_max = 0.0f64;
        for j in (edge - 2)..=(edge + 2) {
            edge_max = edge_max.max((samples[j] - samples[j - 1]).abs() as f64);
        }
        let mid = edge - block_samples / 2;
        let mut mid_max = 0.0f64;
        for j in (mid - 2)..=(mid + 2) {
            mid_max = mid_max.max((samples[j] - samples[j - 1]).abs() as f64);
        }
        if mid_max > 1e-4 {
            boundaries.push(edge_max);
            interior.push(mid_max);
        }
    }
    if interior.is_empty() {
        return 0.0;
    }
    interior.sort_by(|a, b| a.total_cmp(b));
    boundaries.sort_by(|a, b| a.total_cmp(b));
    let med_int = quantile(&interior, 0.50).max(1e-6);
    let p95_bnd = quantile(&boundaries, 0.95);
    round2(p95_bnd / med_int)
}

struct SingleSeedRun {
    t1_after_gate: Vec<f32>,
    t5a_raw_sola: Vec<f32>,
    t5b_env_sola: Vec<f32>,
    t6_final: Vec<f32>,
    block_is_silent: Vec<bool>,
    block_is_hangover: Vec<bool>,
    block_frame_pitchf: Vec<[f32; 8]>,
    block_protect_active: Vec<[bool; 8]>,
    sola_steps: Vec<SolaStepStat>,
    rms_env_counts: RmsEnvProbeCounts,
    vec_ms: Vec<f64>,
    f0_ms: Vec<f64>,
    idx_ms: Vec<f64>,
    s1_ms: Vec<f64>,
    gen_ms: Vec<f64>,
    gen_errors: usize,
}

fn run_single_pass(
    t0: &[f32],
    gate_cfg: &NoiseGateConfig,
    runtime: &SharedRvcRuntime,
    voice: &VoiceModelAsset,
    gain_db: f32,
    seed: u64,
) -> Result<SingleSeedRun, String> {
    let (block_ms, _extra_ms, right_pad_ms, sola_fade_ms, sola_search_ms, window_ms) =
        compute_window_params(&runtime.cfg);
    let block_samples_48k = ((STREAM_SR as usize) * (block_ms as usize)) / 1000;
    let fade_samples_48k = ((STREAM_SR as usize) * (sola_fade_ms as usize)) / 1000;
    let search_samples_48k = ((STREAM_SR as usize) * (sola_search_ms as usize)) / 1000;
    let right_pad_samples_48k = ((STREAM_SR as usize) * (right_pad_ms as usize)) / 1000;
    let window_samples_16k = (window_ms as usize) * 16;

    // 1. Входной NoiseGate пакетами по 10 мс (480 сэмплов), как в WASAPI
    let mut gate = NoiseGate::new(gate_cfg.clone());
    let mut t1_after_gate = t0.to_vec();
    for chunk in t1_after_gate.chunks_mut(FRAME_10MS_48K) {
        gate.process(chunk, STREAM_SR, 1);
    }

    // 2. Потоковая обработка блоками по 80 мс (3840 сэмплов)
    let mut resampler_in = StreamingResampler::new(STREAM_SR, 16_000);
    let mut hpf_16k = HighPass80Hz::new(16_000);
    let mut rolling_16k = vec![0.0f32; window_samples_16k];
    let mut speech_hangover: u8 = 0;

    let mut rng = FastNormalRng::new(seed);
    let mut sola_env = SolaStitcher::new(block_samples_48k, fade_samples_48k, search_samples_48k);
    let mut sola_raw = SolaStitcher::new(block_samples_48k, fade_samples_48k, search_samples_48k);
    let mut sola_probe = SolaProbe::new(block_samples_48k, fade_samples_48k, search_samples_48k);
    let limiter = SoftLimiter::new(LIMITER_CEILING);

    let n_blocks = t1_after_gate.len() / block_samples_48k;
    let mut t5a_raw_sola = Vec::with_capacity(n_blocks * block_samples_48k);
    let mut t5b_env_sola = Vec::with_capacity(n_blocks * block_samples_48k);
    let mut t6_final = Vec::with_capacity(n_blocks * block_samples_48k);

    let mut block_is_silent = Vec::with_capacity(n_blocks);
    let mut block_is_hangover = Vec::with_capacity(n_blocks);
    let mut block_frame_pitchf = Vec::with_capacity(n_blocks);
    let mut block_protect_active = Vec::with_capacity(n_blocks);
    let mut sola_steps = Vec::with_capacity(n_blocks);
    let mut rms_env_counts = RmsEnvProbeCounts::default();

    let mut vec_ms = Vec::new();
    let mut f0_ms = Vec::new();
    let mut idx_ms = Vec::new();
    let mut s1_ms = Vec::new();
    let mut gen_ms = Vec::new();
    let mut gen_errors = 0usize;

    let cur_rms_mix = voice.live_params.rms_mix_rate();
    let cur_index_rate = voice.live_params.index_rate();
    let cur_protect = voice.live_params.protect().clamp(0.0, 0.5);
    let protect_enabled = voice.index.is_some() && cur_index_rate > 1e-4 && cur_protect < 0.5;

    for b in 0..n_blocks {
        let block_48k = &t1_after_gate[b * block_samples_48k..(b + 1) * block_samples_48k];
        let mut block_16k = resampler_in.process(block_48k);
        hpf_16k.process_in_place(&mut block_16k);

        let n_new = block_16k.len().min(window_samples_16k);
        let keep = window_samples_16k - n_new;
        rolling_16k.copy_within(n_new..window_samples_16k, 0);
        rolling_16k[keep..].copy_from_slice(&block_16k[..n_new]);

        let block_rms = rms_of(&block_16k) as f32;
        let (is_silent, is_hangover) = if block_rms >= WORKER_S1_RMS_THRESH {
            speech_hangover = WORKER_S1_HANGOVER_BLOCKS;
            (false, false)
        } else if speech_hangover > 0 {
            speech_hangover -= 1;
            (false, true)
        } else {
            (true, false)
        };

        block_is_silent.push(is_silent);
        block_is_hangover.push(is_hangover);

        if is_silent {
            let s_raw = sola_raw.stitch_silence();
            let s_env = sola_env.stitch_silence();
            sola_probe.on_silence();
            let mut s_fin = s_env.clone();
            limiter.process(&mut s_fin, gain_db);
            t5a_raw_sola.extend_from_slice(&s_raw);
            t5b_env_sola.extend_from_slice(&s_env);
            t6_final.extend_from_slice(&s_fin);
            block_frame_pitchf.push([0.0; 8]);
            block_protect_active.push([false; 8]);
            continue;
        }

        let (feats, s1_t) = runtime.run_stage1_features(&rolling_16k, voice)?;
        vec_ms.push(s1_t.contentvec_ms as f64);
        f0_ms.push(s1_t.f0_ms as f64);
        idx_ms.push(s1_t.index_ms as f64);
        s1_ms.push(s1_t.stage1_ms as f64);

        // Из 24 кадров окна (240 мс) излучаемый 80-мс срез [112..192 мс] соответствует кадрам 11..19
        let mut slice_pf = [0.0f32; 8];
        let mut slice_prot = [false; 8];
        for (j, slot) in slice_pf.iter_mut().enumerate() {
            let pf = feats.pitchf.get(11 + j).copied().unwrap_or(0.0);
            *slot = pf;
            slice_prot[j] = protect_enabled && voice.has_f0 && pf < 1.0;
        }
        block_frame_pitchf.push(slice_pf);
        block_protect_active.push(slice_prot);

        match runtime.run_stage2_generator(feats, voice, &mut rng) {
            Ok((raw_audio_before, g_ms)) => {
                gen_ms.push(g_ms as f64);
                probe_rms_envelope(
                    &rolling_16k,
                    &raw_audio_before,
                    cur_rms_mix,
                    &mut rms_env_counts,
                );

                // Ветка без apply_rms_envelope (T5a)
                let resampled_raw =
                    resample_mono(&raw_audio_before, voice.model_sample_rate, STREAM_SR);
                let cand_len = sola_raw.required_candidate_len();
                let end_raw = resampled_raw.len().saturating_sub(right_pad_samples_48k);
                let start_raw = end_raw.saturating_sub(cand_len);
                let stitched_raw = sola_raw.stitch(&resampled_raw[start_raw..end_raw]);

                // Реальная ветка с apply_rms_envelope (T5b -> T6)
                let mut env_audio = raw_audio_before;
                apply_rms_envelope(&rolling_16k, &mut env_audio, cur_rms_mix);
                let resampled_env = resample_mono(&env_audio, voice.model_sample_rate, STREAM_SR);
                let end_env = resampled_env.len().saturating_sub(right_pad_samples_48k);
                let start_env = end_env.saturating_sub(cand_len);
                let cand_slice = &resampled_env[start_env..end_env];
                let step_stat = sola_probe.on_voice(cand_slice, STREAM_SR);
                sola_steps.push(step_stat);

                let stitched_env = sola_env.stitch(cand_slice);
                let mut stitched_fin = stitched_env.clone();
                limiter.process(&mut stitched_fin, gain_db);

                t5a_raw_sola.extend_from_slice(&stitched_raw);
                t5b_env_sola.extend_from_slice(&stitched_env);
                t6_final.extend_from_slice(&stitched_fin);
            }
            Err(_) => {
                gen_errors += 1;
                let s_raw = sola_raw.stitch_silence();
                let s_env = sola_env.stitch_silence();
                sola_probe.on_silence();
                let mut s_fin = s_env.clone();
                limiter.process(&mut s_fin, gain_db);
                t5a_raw_sola.extend_from_slice(&s_raw);
                t5b_env_sola.extend_from_slice(&s_env);
                t6_final.extend_from_slice(&s_fin);
            }
        }
    }

    Ok(SingleSeedRun {
        t1_after_gate,
        t5a_raw_sola,
        t5b_env_sola,
        t6_final,
        block_is_silent,
        block_is_hangover,
        block_frame_pitchf,
        block_protect_active,
        sola_steps,
        rms_env_counts,
        vec_ms,
        f0_ms,
        idx_ms,
        s1_ms,
        gen_ms,
        gen_errors,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameClass {
    SpeechCore,
    Onset,
    Offset,
    PostWordTail,
    PauseNoise,
}

fn analyze_run(
    t0: &[f32],
    run: &SingleSeedRun,
    block_ms: u32,
) -> (AlignmentInfo, ProblemAMetrics, ProblemBMetrics, PerfMetrics) {
    let block_samples = ((STREAM_SR as usize) * (block_ms as usize)) / 1000;
    // Теоретический лаг: 48 мс (сдвиг окна SOLA) + 0.25 мс (StreamingResampler) = 2316 сэмплов @ 48к
    let theoretical_lag_samples = 2316usize;
    let (measured_lag_samples, xcorr_peak) = measure_envelope_xcorr_lag(t0, &run.t6_final);

    let usable_t6_len = run.t6_final.len().saturating_sub(theoretical_lag_samples);
    let total_frames = (t0.len().min(usable_t6_len)) / FRAME_10MS_48K;

    let t0_db = frame_rms_db_10ms(t0, 0, total_frames);
    let t1_db = frame_rms_db_10ms(&run.t1_after_gate, 0, total_frames);
    let t5a_db = frame_rms_db_10ms(&run.t5a_raw_sola, theoretical_lag_samples, total_frames);
    let t5b_db = frame_rms_db_10ms(&run.t5b_env_sola, theoretical_lag_samples, total_frames);
    let t6_db = frame_rms_db_10ms(&run.t6_final, theoretical_lag_samples, total_frames);

    let mut hp0 = HighPass2kHz::new(STREAM_SR);
    let mut hp6 = HighPass2kHz::new(STREAM_SR);
    let t0_hf = hp0.filter(t0);
    let t6_hf = hp6.filter(&run.t6_final);
    let hf_ratio_t0 = frame_hf_ratio_10ms(t0, &t0_hf, 0, total_frames);
    let hf_ratio_t6 =
        frame_hf_ratio_10ms(&run.t6_final, &t6_hf, theoretical_lag_samples, total_frames);

    let mut sorted_t0 = t0_db.clone();
    sorted_t0.sort_by(|a, b| a.total_cmp(b));
    let noise_floor_db = quantile(&sorted_t0, 0.15);
    let speech_p80_db = quantile(&sorted_t0, 0.80);
    let speech_p95_db = quantile(&sorted_t0, 0.95);
    let dynamic_range = speech_p95_db - noise_floor_db;
    let is_noise_only = dynamic_range < 8.0 || speech_p95_db < -48.0;

    // Детекция речевых островов на T0 (если запись не является чистым шумом)
    let speech_thresh_db = (noise_floor_db + 8.0).max(-52.0);
    let mut raw_speech = vec![false; total_frames];
    if !is_noise_only {
        for (slot, &db) in raw_speech.iter_mut().zip(&t0_db) {
            if db >= speech_thresh_db {
                *slot = true;
            }
        }
        // Заполнение коротких провалов <= 60 мс (6 кадров) внутри слова
        let mut i = 0usize;
        while i < total_frames {
            if raw_speech[i] {
                let mut j = i + 1;
                while j < total_frames && !raw_speech[j] {
                    j += 1;
                }
                if j < total_frames && (j - i - 1) <= 6 {
                    for slot in &mut raw_speech[i + 1..j] {
                        *slot = true;
                    }
                }
                i = j;
            } else {
                i += 1;
            }
        }
    }

    // Выделение островов речи (>= 40 мс = 4 кадра)
    let mut islands: Vec<(usize, usize)> = Vec::new();
    let mut idx = 0usize;
    while idx < total_frames {
        if raw_speech[idx] {
            let start = idx;
            while idx < total_frames && raw_speech[idx] {
                idx += 1;
            }
            if idx - start >= 4 {
                islands.push((start, idx));
            }
        } else {
            idx += 1;
        }
    }

    // Классификация каждого 10-мс кадра
    let mut classes = vec![FrameClass::PauseNoise; total_frames];
    for (isl_idx, &(s, e)) in islands.iter().enumerate() {
        for slot in &mut classes[s..e] {
            *slot = FrameClass::SpeechCore;
        }
        let pause_before = if isl_idx == 0 {
            s
        } else {
            s.saturating_sub(islands[isl_idx - 1].1)
        };
        if pause_before >= 20 {
            let on_end = (s + 5).min(e);
            for slot in &mut classes[s..on_end] {
                *slot = FrameClass::Onset;
            }
        }
        let pause_after = if isl_idx + 1 < islands.len() {
            islands[isl_idx + 1].0.saturating_sub(e)
        } else {
            total_frames.saturating_sub(e)
        };
        if pause_after >= 20 {
            let off_start = e.saturating_sub(6).max(s);
            for slot in &mut classes[off_start..e] {
                if *slot != FrameClass::Onset {
                    *slot = FrameClass::Offset;
                }
            }
            let tail_end = (e + 40).min(e + pause_after).min(total_frames);
            for slot in &mut classes[e..tail_end] {
                *slot = FrameClass::PostWordTail;
            }
        }
    }

    let is_speech_frame = |c: FrameClass| {
        matches!(
            c,
            FrameClass::SpeechCore | FrameClass::Onset | FrameClass::Offset
        )
    };
    let is_pause_frame =
        |c: FrameClass| matches!(c, FrameClass::PauseNoise | FrameClass::PostWordTail);

    // Маркеры тихих/фрикативных кадров внутри речи
    let quiet_ceiling_db = speech_p95_db - 12.0;
    let mut is_quiet_or_fric = vec![false; total_frames];
    for (i, slot) in is_quiet_or_fric.iter_mut().enumerate() {
        if is_speech_frame(classes[i]) && (t0_db[i] <= quiet_ceiling_db || hf_ratio_t0[i] >= 0.35) {
            *slot = true;
        }
    }

    // Статистика по началам слов (Onsets)
    let mut onset_clipped_vec = Vec::new();
    for (isl_idx, &(s, e)) in islands.iter().enumerate() {
        let pause_before = if isl_idx == 0 {
            s
        } else {
            s.saturating_sub(islands[isl_idx - 1].1)
        };
        if pause_before < 20 {
            continue;
        }
        let mut clipped_frames = 0usize;
        for f in s..(s + 15).min(e) {
            if t1_db[f] < t0_db[f] - 12.0 || t6_db[f] < -55.0 {
                clipped_frames += 1;
            } else {
                break;
            }
        }
        onset_clipped_vec.push((clipped_frames * 10) as f64);
    }
    let onset_clipped_ms_mean = if onset_clipped_vec.is_empty() {
        0.0
    } else {
        onset_clipped_vec.iter().sum::<f64>() / (onset_clipped_vec.len() as f64)
    };
    let onset_clipped_ms_max = onset_clipped_vec.iter().copied().fold(0.0f64, f64::max);

    let mean_diff_for = |pred: &dyn Fn(usize) -> bool, a: &[f64], b: &[f64]| -> f64 {
        let mut sum = 0.0f64;
        let mut cnt = 0usize;
        for i in 0..total_frames {
            if pred(i) {
                sum += a[i] - b[i];
                cnt += 1;
            }
        }
        if cnt == 0 {
            0.0
        } else {
            round2(sum / (cnt as f64))
        }
    };

    let onset_drop_t0_to_t1 = mean_diff_for(&|i| classes[i] == FrameClass::Onset, &t0_db, &t1_db);
    let onset_drop_t0_to_t6 = mean_diff_for(&|i| classes[i] == FrameClass::Onset, &t0_db, &t6_db);
    let offset_drop_t0_to_t1 = mean_diff_for(&|i| classes[i] == FrameClass::Offset, &t0_db, &t1_db);
    let offset_drop_t5a_to_t5b =
        mean_diff_for(&|i| classes[i] == FrameClass::Offset, &t5a_db, &t5b_db);
    let offset_drop_t0_to_t6 = mean_diff_for(&|i| classes[i] == FrameClass::Offset, &t0_db, &t6_db);

    let mut qf_total = 0usize;
    let mut qf_erased_t1 = 0usize;
    let mut qf_erased_t6 = 0usize;
    let mut hf0_sum = 0.0f64;
    let mut hf6_sum = 0.0f64;
    let mut fric_total = 0usize;
    let mut fric_prot_disabled = 0usize;

    for i in 0..total_frames {
        if is_quiet_or_fric[i] {
            qf_total += 1;
            if t1_db[i] < t0_db[i] - 12.0 || t1_db[i] <= -70.0 {
                qf_erased_t1 += 1;
            }
            if t6_db[i] < t0_db[i] - 12.0 || t6_db[i] <= -60.0 {
                qf_erased_t6 += 1;
            }
        }
        if is_speech_frame(classes[i]) && hf_ratio_t0[i] >= 0.35 {
            fric_total += 1;
            hf0_sum += hf_ratio_t0[i];
            hf6_sum += hf_ratio_t6[i];
            let blk = (i * FRAME_10MS_48K + theoretical_lag_samples) / block_samples;
            let sub_f =
                ((i * FRAME_10MS_48K + theoretical_lag_samples) % block_samples) / FRAME_10MS_48K;
            if let Some(prot_arr) = run.block_protect_active.get(blk) {
                if !prot_arr[sub_f.min(7)] {
                    fric_prot_disabled += 1;
                }
            }
        }
    }

    let pct = |num: usize, den: usize| -> f64 {
        if den == 0 {
            0.0
        } else {
            round2((num as f64) * 100.0 / (den as f64))
        }
    };

    let hf0_mean = if fric_total > 0 {
        hf0_sum / (fric_total as f64)
    } else {
        0.0
    };
    let hf6_mean = if fric_total > 0 {
        hf6_sum / (fric_total as f64)
    } else {
        0.0
    };
    let hf_delta_db = if hf0_mean > 1e-4 && hf6_mean > 1e-4 {
        round2(10.0 * (hf6_mean / hf0_mean).log10())
    } else {
        0.0
    };

    // Проверка блоков, где T0 содержит речь, но worker_s1 пометил блок как Silent
    let mut speech_blocks_total = 0usize;
    let mut speech_blocks_dropped_s1 = 0usize;
    let frames_per_block = block_samples / FRAME_10MS_48K;
    for (b, &is_sil) in run.block_is_silent.iter().enumerate() {
        let f_start = b * frames_per_block;
        let f_end = (f_start + frames_per_block).min(total_frames);
        if f_start >= f_end {
            continue;
        }
        let has_speech = (f_start..f_end).any(|f| is_speech_frame(classes[f]));
        if has_speech {
            speech_blocks_total += 1;
            if is_sil {
                speech_blocks_dropped_s1 += 1;
            }
        }
    }

    // Поиск топ-15 наиболее заметных провалов речи (подряд >= 20 мс, где T6 упал >= 12 дБ к T0)
    let mut drop_events: Vec<DropEvent> = Vec::new();
    let mut i = 0usize;
    while i < total_frames {
        let is_drop = is_speech_frame(classes[i])
            && t0_db[i] >= -48.0
            && (t0_db[i] - t6_db[i] >= 12.0 || t6_db[i] <= -60.0);
        if is_drop {
            let s = i;
            while i < total_frames
                && is_speech_frame(classes[i])
                && (t0_db[i] - t6_db[i] >= 10.0 || t6_db[i] <= -60.0)
            {
                i += 1;
            }
            if i - s >= 2 {
                let len = (i - s) as f64;
                let avg = |arr: &[f64]| arr[s..i].iter().sum::<f64>() / len;
                let a0 = avg(&t0_db);
                let a1 = avg(&t1_db);
                let a5a = avg(&t5a_db);
                let a5b = avg(&t5b_db);
                let a6 = avg(&t6_db);

                let blk_mid = ((s + i) / 2) / frames_per_block.max(1);
                let s1_sil = run.block_is_silent.get(blk_mid).copied().unwrap_or(false);
                let primary_stage = if a0 - a1 >= 10.0 {
                    "NoiseGate (T0->T1)"
                } else if s1_sil {
                    "worker_s1_VAD (T1->T2)"
                } else if a5a - a5b >= 8.0 {
                    "apply_rms_envelope (T5a->T5b)"
                } else if a5b - a6 >= 6.0 {
                    "SOLA_or_Limiter (T5b->T6)"
                } else {
                    "ContentVec_Index_Generator (T2->T5a)"
                };

                let region = match classes[s] {
                    FrameClass::Onset => "onset",
                    FrameClass::Offset => "offset",
                    _ => {
                        if is_quiet_or_fric[s] {
                            "quiet/fricative"
                        } else {
                            "speech_core"
                        }
                    }
                };

                drop_events.push(DropEvent {
                    start_sec: round3((s as f64) * 0.01),
                    end_sec: round3((i as f64) * 0.01),
                    duration_ms: (i - s) * 10,
                    region: region.to_string(),
                    t0_db: round2(a0),
                    t1_db: round2(a1),
                    t5a_db: round2(a5a),
                    t5b_db: round2(a5b),
                    t6_db: round2(a6),
                    drop_t0_to_t6_db: round2(a0 - a6),
                    primary_stage: primary_stage.to_string(),
                });
            }
        } else {
            i += 1;
        }
    }
    drop_events.sort_by(|a, b| b.drop_t0_to_t6_db.total_cmp(&a.drop_t0_to_t6_db));
    drop_events.truncate(15);

    // SOLA статистика
    let sola_jump_ge_6ms = run
        .sola_steps
        .iter()
        .filter(|s| s.delta_off_ms >= 6.0)
        .count();
    let sola_max_jump_ms = run
        .sola_steps
        .iter()
        .map(|s| s.delta_off_ms)
        .fold(0.0f64, f64::max);
    let mut nccs: Vec<f64> = run.sola_steps.iter().filter_map(|s| s.ncc_peak).collect();
    nccs.sort_by(|a, b| a.total_cmp(b));
    let sola_ncc_p05 = if nccs.is_empty() {
        1.0
    } else {
        round3(quantile(&nccs, 0.05))
    };
    let sola_ncc_min = nccs.first().copied().map(round3).unwrap_or(1.0);
    let boundary_click_ratio = compute_boundary_click_ratio(&run.t6_final, block_samples);

    // Метрики Проблемы B (шум и псевдоречь)
    let mut tail_t6_sum = 0.0f64;
    let mut tail_t6_max = -100.0f64;
    let mut tail_boost_sum = 0.0f64;
    let mut tail_cnt = 0usize;

    let mut pause_t0_sum = 0.0f64;
    let mut pause_t1_sum = 0.0f64;
    let mut pause_t6_sum = 0.0f64;
    let mut pause_t1_pass = 0usize;
    let mut pause_cnt = 0usize;
    let mut pause_mask = vec![false; total_frames];

    for (i, mask_slot) in pause_mask.iter_mut().enumerate() {
        if classes[i] == FrameClass::PostWordTail {
            tail_cnt += 1;
            tail_t6_sum += t6_db[i];
            tail_t6_max = tail_t6_max.max(t6_db[i]);
            tail_boost_sum += t6_db[i] - t0_db[i];
        }
        if is_pause_frame(classes[i]) {
            *mask_slot = true;
            pause_cnt += 1;
            pause_t0_sum += t0_db[i];
            pause_t1_sum += t1_db[i];
            pause_t6_sum += t6_db[i];
            if t1_db[i] > -65.0 {
                pause_t1_pass += 1;
            }
        }
    }

    let mut pause_blocks_total = 0usize;
    let mut pause_blocks_passed_s1 = 0usize;
    let mut pause_f0_frames_total = 0usize;
    let mut pause_f0_voiced = 0usize;
    for (b, &is_sil) in run.block_is_silent.iter().enumerate() {
        let f_start = b * frames_per_block;
        let f_end = (f_start + frames_per_block).min(total_frames);
        if f_start >= f_end {
            continue;
        }
        let all_pause = (f_start..f_end).all(|f| is_pause_frame(classes[f]));
        if all_pause {
            pause_blocks_total += 1;
            if !is_sil {
                pause_blocks_passed_s1 += 1;
            }
            if let Some(pfs) = run.block_frame_pitchf.get(b) {
                for &pf in pfs {
                    pause_f0_frames_total += 1;
                    if pf >= 1.0 {
                        pause_f0_voiced += 1;
                    }
                }
            }
        }
    }

    let s1_silent_blocks = run.block_is_silent.iter().filter(|&&x| x).count();
    let s1_hangover_blocks = run.block_is_hangover.iter().filter(|&&x| x).count();
    let s1_active_blocks = run.block_is_silent.len().saturating_sub(s1_silent_blocks);

    let pause_t0_mean = if pause_cnt > 0 {
        pause_t0_sum / (pause_cnt as f64)
    } else {
        -100.0
    };
    let pause_t1_mean = if pause_cnt > 0 {
        pause_t1_sum / (pause_cnt as f64)
    } else {
        -100.0
    };
    let pause_t6_mean = if pause_cnt > 0 {
        pause_t6_sum / (pause_cnt as f64)
    } else {
        -100.0
    };

    let rc = run.rms_env_counts;
    let rms_env_noise_boost = if rc.low_in_boost_count > 0 {
        round2(rc.low_in_boost_sum_db / (rc.low_in_boost_count as f64))
    } else {
        0.0
    };

    let output_mod_2_8hz = compute_pause_modulation_2_8hz(&t6_db, &pause_mask);

    let alignment = AlignmentInfo {
        theoretical_lag_samples,
        theoretical_lag_ms: round2((theoretical_lag_samples as f64) * 1000.0 / (STREAM_SR as f64)),
        measured_xcorr_lag_samples: measured_lag_samples,
        measured_xcorr_lag_ms: round2((measured_lag_samples as f64) * 1000.0 / (STREAM_SR as f64)),
        xcorr_peak: round3(xcorr_peak),
        recording_kind: if is_noise_only {
            "noise_only".to_string()
        } else {
            "speech".to_string()
        },
        noise_floor_t0_db: round2(noise_floor_db),
        speech_p80_t0_db: round2(speech_p80_db),
        speech_islands_count: islands.len(),
        total_frames_10ms: total_frames,
        speech_frames_10ms: classes.iter().filter(|&&c| is_speech_frame(c)).count(),
        onset_frames_10ms: classes.iter().filter(|&&c| c == FrameClass::Onset).count(),
        offset_frames_10ms: classes.iter().filter(|&&c| c == FrameClass::Offset).count(),
        quiet_or_fricative_frames_10ms: qf_total,
        post_word_tail_frames_10ms: tail_cnt,
        pause_frames_10ms: pause_cnt,
    };

    let problem_a = ProblemAMetrics {
        onset_clipped_ms_mean: round2(onset_clipped_ms_mean),
        onset_clipped_ms_max: round2(onset_clipped_ms_max),
        onset_drop_t0_to_t1_db: onset_drop_t0_to_t1,
        onset_drop_t0_to_t6_db: onset_drop_t0_to_t6,
        quiet_fricative_erased_t1_pct: pct(qf_erased_t1, qf_total),
        quiet_fricative_erased_t6_pct: pct(qf_erased_t6, qf_total),
        offset_drop_t0_to_t1_db: offset_drop_t0_to_t1,
        offset_drop_t5a_to_t5b_db: offset_drop_t5a_to_t5b,
        offset_drop_t0_to_t6_db: offset_drop_t0_to_t6,
        speech_blocks_total,
        speech_blocks_dropped_by_s1_vad: speech_blocks_dropped_s1,
        hf_consonant_ratio_t0_pct: round2(hf0_mean * 100.0),
        hf_consonant_ratio_t6_pct: round2(hf6_mean * 100.0),
        hf_consonant_delta_db: hf_delta_db,
        protect_disabled_on_fricative_pct: pct(fric_prot_disabled, fric_total),
        sola_jump_ge_6ms_count: sola_jump_ge_6ms,
        sola_max_jump_ms: round2(sola_max_jump_ms),
        sola_ncc_p05,
        sola_ncc_min,
        boundary_click_ratio,
        top_drop_events: drop_events,
    };

    let problem_b = ProblemBMetrics {
        total_blocks: run.block_is_silent.len(),
        s1_active_blocks,
        s1_hangover_blocks,
        s1_silent_blocks,
        noise_pass_rate_t1_pct: pct(pause_t1_pass, pause_cnt),
        noise_pass_rate_t2_pct: pct(pause_blocks_passed_s1, pause_blocks_total),
        post_word_babble_mean_db: if tail_cnt > 0 {
            round2(tail_t6_sum / (tail_cnt as f64))
        } else {
            -100.0
        },
        post_word_babble_max_db: if tail_cnt > 0 {
            round2(tail_t6_max)
        } else {
            -100.0
        },
        post_word_babble_boost_db: if tail_cnt > 0 {
            round2(tail_boost_sum / (tail_cnt as f64))
        } else {
            0.0
        },
        pause_noise_t0_mean_db: round2(pause_t0_mean),
        pause_noise_t1_mean_db: round2(pause_t1_mean),
        pause_noise_t6_mean_db: round2(pause_t6_mean),
        pause_noise_boost_t6_vs_t0_db: round2(pause_t6_mean - pause_t0_mean),
        rms_env_noise_boost_t5b_vs_t2_db: rms_env_noise_boost,
        rms_env_branch_b1_pct: pct(rc.branch_b1, rc.hops_total),
        rms_env_branch_b2_pct: pct(rc.branch_b2, rc.hops_total),
        rms_env_branch_b3_pct: pct(rc.branch_b3, rc.hops_total),
        rms_env_clamp015_active_pct: pct(rc.clamp015_hits, rc.hops_total),
        rmvpe_voiced_on_pause_pct: pct(pause_f0_voiced, pause_f0_frames_total),
        output_mod_2_8hz_on_pause: output_mod_2_8hz,
        gen_errors: run.gen_errors,
    };

    let s1_st = summarize_ms(&run.s1_ms);
    let gen_st = summarize_ms(&run.gen_ms);
    let est_pipe_rtf_mean = match (s1_st, gen_st) {
        (Some(s1), Some(g)) => Some(round3(s1.mean_ms.max(g.mean_ms) / (block_ms as f64))),
        _ => None,
    };

    let perf = PerfMetrics {
        active_voice_blocks: run.gen_ms.len(),
        contentvec: summarize_ms(&run.vec_ms),
        f0: summarize_ms(&run.f0_ms),
        vcindex: summarize_ms(&run.idx_ms),
        stage1: s1_st,
        generator: gen_st,
        est_pipe_rtf_mean,
    };

    (alignment, problem_a, problem_b, perf)
}

fn compare_with_baseline(
    base_path: &Path,
    cur_a: &ProblemAMetrics,
    cur_b: &ProblemBMetrics,
    cur_perf: &PerfMetrics,
) -> Result<RegressionDelta, String> {
    let raw = fs::read_to_string(base_path).map_err(|e| {
        format!(
            "Не удалось прочитать baseline JSON {}: {e}",
            base_path.display()
        )
    })?;
    let base: DiagReport = serde_json::from_str(&raw)
        .map_err(|e| format!("Некорректный baseline JSON {}: {e}", base_path.display()))?;

    let d_onset = round2(cur_a.onset_clipped_ms_mean - base.problem_a.onset_clipped_ms_mean);
    let d_qf =
        round2(cur_a.quiet_fricative_erased_t6_pct - base.problem_a.quiet_fricative_erased_t6_pct);
    let d_off = round2(cur_a.offset_drop_t0_to_t6_db - base.problem_a.offset_drop_t0_to_t6_db);
    let d_s1_drop = (cur_a.speech_blocks_dropped_by_s1_vad as i64)
        - (base.problem_a.speech_blocks_dropped_by_s1_vad as i64);
    let d_sola =
        (cur_a.sola_jump_ge_6ms_count as i64) - (base.problem_a.sola_jump_ge_6ms_count as i64);
    let d_babble = round2(cur_b.post_word_babble_mean_db - base.problem_b.post_word_babble_mean_db);
    let d_pause_boost =
        round2(cur_b.pause_noise_boost_t6_vs_t0_db - base.problem_b.pause_noise_boost_t6_vs_t0_db);

    let d_cv = match (cur_perf.contentvec, base.perf.contentvec) {
        (Some(c), Some(b)) => Some(round2(c.mean_ms - b.mean_ms)),
        _ => None,
    };
    let d_gen = match (cur_perf.generator, base.perf.generator) {
        (Some(c), Some(b)) => Some(round2(c.mean_ms - b.mean_ms)),
        _ => None,
    };

    let no_noise_regression = d_babble <= 1.5 && d_pause_boost <= 1.5;
    let no_perf_regression = d_cv.unwrap_or(0.0) <= 2.5 && d_gen.unwrap_or(0.0) <= 2.5;

    Ok(RegressionDelta {
        baseline_path: base_path.display().to_string(),
        delta_onset_clipped_ms: d_onset,
        delta_quiet_erased_t6_pct: d_qf,
        delta_offset_drop_t6_db: d_off,
        delta_s1_dropped_blocks: d_s1_drop,
        delta_sola_jumps: d_sola,
        delta_post_word_babble_db: d_babble,
        delta_pause_noise_boost_db: d_pause_boost,
        delta_contentvec_mean_ms: d_cv,
        delta_generator_mean_ms: d_gen,
        no_noise_regression,
        no_perf_regression,
    })
}

fn render_report_md(r: &DiagReport) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Диагностический отчёт качества речи (`{}`)",
        r.passport.label
    );
    let _ = writeln!(s);
    let _ = writeln!(s, "## 1. Паспорт прогона");
    let _ = writeln!(
        s,
        "- **WAV:** `{}` ({} Гц, {} bit, {:.2} с, SHA-256: `{}`)",
        r.passport.wav_path,
        r.passport.wav_sample_rate,
        r.passport.wav_bits_per_sample,
        r.passport.wav_duration_sec,
        r.passport.wav_sha256
    );
    let _ = writeln!(
        s,
        "- **Голос:** `{}` ({}) | Backends: CV={}, F0={}, Gen={}",
        r.passport.voice_id,
        r.passport.voice_name,
        r.passport.vec_backend,
        r.passport.f0_backend,
        r.passport.gen_backend
    );
    let _ = writeln!(s, "- **Профиль Stage 1:** `{}`", r.passport.stage1_profile);
    let _ = writeln!(s, "- **NoiseGate:** enabled={}, threshold={:.1} dB, attack={:.1} мс, hold={:.1} мс, release={:.1} мс", r.passport.gate_enabled, r.passport.gate_threshold_db, r.passport.gate_attack_ms, r.passport.gate_hold_ms, r.passport.gate_release_ms);
    let _ = writeln!(s, "- **RVC:** block={} мс, extra={} мс, window={} мс, index_rate={:.2}, protect={:.2}, rms_mix={:.2}, gain={:+.1} dB, seed=0x{:016X}", r.passport.block_ms, r.passport.extra_context_ms, r.passport.window_ms, r.passport.index_rate, r.passport.protect, r.passport.rms_mix_rate, r.passport.gain_db, r.passport.seed);
    let _ = writeln!(s);

    let _ = writeln!(s, "## 2. Выравнивание и сегментация T0 (10-мс сетка)");
    let _ = writeln!(s, "- **Тип записи:** `{}` | **Шумовой пол T0 (p15):** {:.2} dBFS | **Речь T0 (p80):** {:.2} dBFS", r.alignment.recording_kind, r.alignment.noise_floor_t0_db, r.alignment.speech_p80_t0_db);
    let _ = writeln!(
        s,
        "- **Лаг T0→T6:** теор. {:.2} мс ({} сэмплов) | xcorr {:.2} мс (peak={:.3})",
        r.alignment.theoretical_lag_ms,
        r.alignment.theoretical_lag_samples,
        r.alignment.measured_xcorr_lag_ms,
        r.alignment.xcorr_peak
    );
    let _ = writeln!(s, "- **Островов речи:** {} | Кадров 10 мс: всего={}, речь={}, onset={}, offset={}, тихие/фрик={}, пост-хвосты={}, паузы={}", r.alignment.speech_islands_count, r.alignment.total_frames_10ms, r.alignment.speech_frames_10ms, r.alignment.onset_frames_10ms, r.alignment.offset_frames_10ms, r.alignment.quiet_or_fricative_frames_10ms, r.alignment.post_word_tail_frames_10ms, r.alignment.pause_frames_10ms);
    let _ = writeln!(s);

    let _ = writeln!(
        s,
        "## 3. Проблема A — Потеря речи, согласных, начал и окончаний"
    );
    let _ = writeln!(s, "| Показатель | Значение |");
    let _ = writeln!(s, "|---|---:|");
    let _ = writeln!(
        s,
        "| Обрезание начал слов (onset clipped mean / max) | {:.1} / {:.1} мс |",
        r.problem_a.onset_clipped_ms_mean, r.problem_a.onset_clipped_ms_max
    );
    let _ = writeln!(
        s,
        "| Потеря на началах слов T0→T1 (NoiseGate) / T0→T6 (итог) | {:.2} / {:.2} дБ |",
        r.problem_a.onset_drop_t0_to_t1_db, r.problem_a.onset_drop_t0_to_t6_db
    );
    let _ = writeln!(
        s,
        "| Стёрто тихих/фрикативных кадров в T1 (NoiseGate) / T6 (итог) | {:.1}% / {:.1}% |",
        r.problem_a.quiet_fricative_erased_t1_pct, r.problem_a.quiet_fricative_erased_t6_pct
    );
    let _ = writeln!(
        s,
        "| Потеря окончаний слов T0→T1 / T5a→T5b (rms_env) / T0→T6 | {:.2} / {:.2} / {:.2} дБ |",
        r.problem_a.offset_drop_t0_to_t1_db,
        r.problem_a.offset_drop_t5a_to_t5b_db,
        r.problem_a.offset_drop_t0_to_t6_db
    );
    let _ = writeln!(
        s,
        "| Речевых блоков (80 мс) сброшено `worker_s1` VAD | {} / {} |",
        r.problem_a.speech_blocks_dropped_by_s1_vad, r.problem_a.speech_blocks_total
    );
    let _ = writeln!(
        s,
        "| Доля ВЧ (2–7 кГц) на согласных T0 / T6 (ΔдБ) | {:.1}% / {:.1}% ({:+.2} дБ) |",
        r.problem_a.hf_consonant_ratio_t0_pct,
        r.problem_a.hf_consonant_ratio_t6_pct,
        r.problem_a.hf_consonant_delta_db
    );
    let _ = writeln!(
        s,
        "| Protect отключён на согласных (pitchf >= 1.0) | {:.1}% |",
        r.problem_a.protect_disabled_on_fricative_pct
    );
    let _ = writeln!(
        s,
        "| Скачки SOLA >= 6 мс (max скачок / NCC p05 / min) | {} ({:.2} мс / {:.3} / {:.3}) |",
        r.problem_a.sola_jump_ge_6ms_count,
        r.problem_a.sola_max_jump_ms,
        r.problem_a.sola_ncc_p05,
        r.problem_a.sola_ncc_min
    );
    let _ = writeln!(
        s,
        "| Boundary click ratio (стыки 80 мс) | {:.2}x |",
        r.problem_a.boundary_click_ratio
    );
    let _ = writeln!(s);

    if !r.problem_a.top_drop_events.is_empty() {
        let _ = writeln!(s, "### Топ проблемных провалов речи (таймкоды на T0)");
        let _ = writeln!(s, "| Интервал (с) | Длит. | Зона | T0 dB | T1 dB | T5a dB | T5b dB | T6 dB | Δ(T0-T6) | Основной узел |");
        let _ = writeln!(s, "|---|---:|---|---:|---:|---:|---:|---:|---:|---|");
        for ev in &r.problem_a.top_drop_events {
            let _ = writeln!(s, "| {:.2}..{:.2} | {} мс | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} | {} |", ev.start_sec, ev.end_sec, ev.duration_ms, ev.region, ev.t0_db, ev.t1_db, ev.t5a_db, ev.t5b_db, ev.t6_db, ev.drop_t0_to_t6_db, ev.primary_stage);
        }
        let _ = writeln!(s);
    }

    let _ = writeln!(s, "## 4. Проблема B — Контроль фонового шума и псевдоречи");
    let _ = writeln!(s, "| Показатель | Значение |");
    let _ = writeln!(s, "|---|---:|");
    let _ = writeln!(
        s,
        "| Блоков S1: всего / активных / hangover / silent | {} / {} / {} / {} |",
        r.problem_b.total_blocks,
        r.problem_b.s1_active_blocks,
        r.problem_b.s1_hangover_blocks,
        r.problem_b.s1_silent_blocks
    );
    let _ = writeln!(
        s,
        "| Пропускание шума пауз в T1 (NoiseGate) / T2 (S1 VAD) | {:.1}% / {:.1}% |",
        r.problem_b.noise_pass_rate_t1_pct, r.problem_b.noise_pass_rate_t2_pct
    );
    let _ = writeln!(s, "| Пост-речевые хвосты 0..400 мс (mean / max / boost vs T0) | {:.1} / {:.1} dBFS ({:+.1} дБ) |", r.problem_b.post_word_babble_mean_db, r.problem_b.post_word_babble_max_db, r.problem_b.post_word_babble_boost_db);
    let _ = writeln!(
        s,
        "| Шум пауз T0 / T1 / T6 (итоговый boost T6-T0) | {:.1} / {:.1} / {:.1} dBFS ({:+.1} дБ) |",
        r.problem_b.pause_noise_t0_mean_db,
        r.problem_b.pause_noise_t1_mean_db,
        r.problem_b.pause_noise_t6_mean_db,
        r.problem_b.pause_noise_boost_t6_vs_t0_db
    );
    let _ = writeln!(
        s,
        "| Усиление тихого входа (-58..-38 dBFS) в `apply_rms_envelope` | {:+.2} дБ |",
        r.problem_b.rms_env_noise_boost_t5b_vs_t2_db
    );
    let _ = writeln!(s, "| Ветви `apply_rms_envelope` B1 / B2 / B3 (clamp 0.15) | {:.1}% / {:.1}% / {:.1}% ({:.1}%) |", r.problem_b.rms_env_branch_b1_pct, r.problem_b.rms_env_branch_b2_pct, r.problem_b.rms_env_branch_b3_pct, r.problem_b.rms_env_clamp015_active_pct);
    let _ = writeln!(
        s,
        "| Ложный RMVPE voiced на паузах/гуле (`pitchf >= 1.0`) | {:.1}% |",
        r.problem_b.rmvpe_voiced_on_pause_pct
    );
    let _ = writeln!(
        s,
        "| Модуляция выхода 2–8 Гц на паузах (индекс бормотания) | {:.3} |",
        r.problem_b.output_mod_2_8hz_on_pause
    );
    let _ = writeln!(s);

    let _ = writeln!(
        s,
        "## 5. Производительность (контроль нерегрессии Candidate I)"
    );
    let fmt_s = |st: Option<StatsMs>| match st {
        Some(v) => format!(
            "{:.2} / {:.2} / {:.2} / {:.2} мс",
            v.mean_ms, v.p95_ms, v.p99_ms, v.max_ms
        ),
        None => "—".to_string(),
    };
    let _ = writeln!(
        s,
        "- **ContentVec (m/p95/p99/max):** {}",
        fmt_s(r.perf.contentvec)
    );
    let _ = writeln!(s, "- **F0 / RMVPE (m/p95/p99/max):** {}", fmt_s(r.perf.f0));
    let _ = writeln!(
        s,
        "- **VcIndex (m/p95/p99/max):** {}",
        fmt_s(r.perf.vcindex)
    );
    let _ = writeln!(s, "- **Stage 1 (m/p95/p99/max):** {}", fmt_s(r.perf.stage1));
    let _ = writeln!(
        s,
        "- **Generator (m/p95/p99/max):** {}",
        fmt_s(r.perf.generator)
    );
    if let Some(rtf) = r.perf.est_pipe_rtf_mean {
        let _ = writeln!(s, "- **Оценка `pipe_RTF` (mean):** {:.3}", rtf);
    }

    if let Some(ref ms) = r.multi_seed {
        let _ = writeln!(s);
        let _ = writeln!(
            s,
            "## 6. Устойчивость к случайности генератора ({} seeds)",
            ms.seeds_tested.len()
        );
        let _ = writeln!(
            s,
            "- **Межсидовый разброс 10-мс энергии T6 (mean / p95):** {:.2} / {:.2} дБ",
            ms.frame_energy_std_mean_db, ms.frame_energy_std_p95_db
        );
        let _ = writeln!(
            s,
            "- **Onset clipped (мс) по сидам:** {:?}",
            ms.onset_clipped_ms_per_seed
        );
        let _ = writeln!(
            s,
            "- **Quiet erased T6 (%) по сидам:** {:?}",
            ms.quiet_erased_t6_pct_per_seed
        );
        let _ = writeln!(
            s,
            "- **Pause boost (дБ) по сидам:** {:?}",
            ms.pause_boost_db_per_seed
        );
    }

    if let Some(ref reg) = r.regression {
        let _ = writeln!(s);
        let _ = writeln!(
            s,
            "## 7. Регрессионное сравнение против `{}`",
            reg.baseline_path
        );
        let _ = writeln!(s, "- Δ onset clipped: {:+.2} мс | Δ quiet erased T6: {:+.2} п.п. | Δ offset drop: {:+.2} дБ | Δ S1 drops: {:+} | Δ SOLA jumps: {:+}", reg.delta_onset_clipped_ms, reg.delta_quiet_erased_t6_pct, reg.delta_offset_drop_t6_db, reg.delta_s1_dropped_blocks, reg.delta_sola_jumps);
        let _ = writeln!(s, "- Δ post-word babble: {:+.2} дБ | Δ pause boost: {:+.2} дБ | **No noise regression:** {}", reg.delta_post_word_babble_db, reg.delta_pause_noise_boost_db, reg.no_noise_regression);
        let _ = writeln!(
            s,
            "- Δ ContentVec: {:?} мс | Δ Generator: {:?} мс | **No perf regression:** {}",
            reg.delta_contentvec_mean_ms, reg.delta_generator_mean_ms, reg.no_perf_regression
        );
    }

    s
}

fn print_usage() {
    println!(
        "Использование: speech_diag_bench --wav <PATH> --out-dir <DIR> [ОПЦИИ]\n\
         \n\
         Опции:\n\
           --config-root <DIR>              Папка VoIceChange с config/app.yaml и models/ (по умолчанию: %LOCALAPPDATA%\\Programs\\VoIceChange)\n\
           --voice <ID>                     ID голоса из voices.yaml (по умолчанию: zhirinovsky)\n\
           --ort-dll <PATH>                 Явный путь к onnxruntime.dll\n\
           --label <NAME>                   Метка прогона для отчёта (по умолчанию: prod)\n\
           --override-gate-enabled <bool>   Контрфактуальное переопределение NoiseGate (true/false)\n\
           --override-gate-db <f32>         Контрфактуальный порог NoiseGate (dBFS)\n\
           --override-index-rate <f32>      Контрфактуальный index_rate (0.0..1.0)\n\
           --override-protect <f32>         Контрфактуальный protect (0.0..0.5)\n\
           --override-rms-mix <f32>         Контрфактуальный rms_mix_rate (0.0..1.0)\n\
           --seed <u64>                     Начальный seed FastNormalRng\n\
           --seeds <N>                      Число сидов для оценки вариативности (по умолчанию: 1)\n\
           --no-wavs                        Не сохранять 4 промежуточных WAV-файла\n\
           --compare-baseline <JSON>        Сравнить метрики с эталонным diag_report.json"
    );
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    if raw.is_empty() || raw.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(None);
    }

    let default_root = env::var_os("LOCALAPPDATA")
        .map(|d| PathBuf::from(d).join("Programs").join("VoIceChange"))
        .unwrap_or_else(|| PathBuf::from("."));

    let mut wav_path: Option<PathBuf> = None;
    let mut config_root = default_root;
    let mut voice_id: Option<String> = None;
    let mut ort_dll_path: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut label = "prod".to_string();
    let mut override_gate_enabled = None;
    let mut override_gate_db = None;
    let mut override_index_rate = None;
    let mut override_protect = None;
    let mut override_rms_mix = None;
    let mut seed = DEFAULT_RNG_SEED;
    let mut seeds_count = 1usize;
    let mut save_wavs = true;
    let mut compare_baseline = None;

    let mut i = 0usize;
    while i < raw.len() {
        let flag = raw[i].as_str();
        let next_val = |idx: usize| -> Result<String, String> {
            raw.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("Отсутствует значение для {flag}"))
        };
        match flag {
            "--wav" => {
                wav_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--config-root" => {
                config_root = PathBuf::from(next_val(i)?);
                i += 2;
            }
            "--voice" => {
                voice_id = Some(next_val(i)?);
                i += 2;
            }
            "--ort-dll" => {
                ort_dll_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--out-dir" => {
                out_dir = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--label" => {
                label = next_val(i)?;
                i += 2;
            }
            "--override-gate-enabled" => {
                let v = next_val(i)?;
                override_gate_enabled = Some(
                    v.parse::<bool>()
                        .map_err(|_| format!("Некорректный bool '{v}'"))?,
                );
                i += 2;
            }
            "--override-gate-db" => {
                let v = next_val(i)?;
                override_gate_db = Some(
                    v.parse::<f32>()
                        .map_err(|_| format!("Некорректный f32 '{v}'"))?,
                );
                i += 2;
            }
            "--override-index-rate" => {
                let v = next_val(i)?;
                override_index_rate = Some(
                    v.parse::<f32>()
                        .map_err(|_| format!("Некорректный f32 '{v}'"))?,
                );
                i += 2;
            }
            "--override-protect" => {
                let v = next_val(i)?;
                override_protect = Some(
                    v.parse::<f32>()
                        .map_err(|_| format!("Некорректный f32 '{v}'"))?,
                );
                i += 2;
            }
            "--override-rms-mix" => {
                let v = next_val(i)?;
                override_rms_mix = Some(
                    v.parse::<f32>()
                        .map_err(|_| format!("Некорректный f32 '{v}'"))?,
                );
                i += 2;
            }
            "--seed" => {
                let v = next_val(i)?;
                seed = v
                    .parse::<u64>()
                    .map_err(|_| format!("Некорректный seed '{v}'"))?;
                i += 2;
            }
            "--seeds" => {
                let v = next_val(i)?;
                seeds_count = v
                    .parse::<usize>()
                    .map_err(|_| format!("Некорректный --seeds '{v}'"))?
                    .clamp(1, 5);
                i += 2;
            }
            "--no-wavs" => {
                save_wavs = false;
                i += 1;
            }
            "--compare-baseline" => {
                compare_baseline = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            _ => return Err(format!("Неизвестный аргумент: {flag}")),
        }
    }

    let wav_path = wav_path.ok_or_else(|| "Не указан обязательный аргумент --wav".to_string())?;
    let out_dir = out_dir.ok_or_else(|| "Не указан обязательный аргумент --out-dir".to_string())?;

    Ok(Some(CliArgs {
        wav_path,
        config_root,
        voice_id,
        ort_dll_path,
        out_dir,
        label,
        override_gate_enabled,
        override_gate_db,
        override_index_rate,
        override_protect,
        override_rms_mix,
        seed,
        seeds_count,
        save_wavs,
        compare_baseline,
    }))
}

fn select_voice_profile<'a>(
    voices: &'a [VoiceProfile],
    requested: Option<&str>,
    config_root: &Path,
) -> Result<&'a VoiceProfile, String> {
    if let Some(req) = requested {
        return voices
            .iter()
            .find(|v| v.id == req)
            .ok_or_else(|| format!("Профиль голоса '{req}' не найден в voices.yaml."));
    }

    if let Some(v) = voices.iter().find(|v| v.id == "zhirinovsky") {
        return Ok(v);
    }

    voices
        .iter()
        .find(|v| match &v.engine {
            VoiceEngineConfig::RvcOnnx { model_path, .. } => {
                let p = Path::new(model_path);
                let full = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    config_root.join(p)
                };
                full.is_file()
            }
            VoiceEngineConfig::BuiltinDsp { .. } => false,
        })
        .ok_or_else(|| "В voices.yaml не найден ни один доступный RVC-профиль.".to_string())
}

fn run_main() -> Result<(), String> {
    let Some(args) = parse_args()? else {
        return Ok(());
    };

    if let Some(ref dll) = args.ort_dll_path {
        if !dll.is_file() {
            return Err(format!("Не найден --ort-dll: {}", dll.display()));
        }
        env::set_var("ORT_DYLIB_PATH", dll);
    } else {
        let candidate_dll = args.config_root.join("onnxruntime.dll");
        if candidate_dll.is_file() && env::var_os("ORT_DYLIB_PATH").is_none() {
            env::set_var("ORT_DYLIB_PATH", &candidate_dll);
        }
    }

    let app_yaml = args.config_root.join("config").join("app.yaml");
    let voices_yaml = args.config_root.join("config").join("voices.yaml");
    if !app_yaml.is_file() || !voices_yaml.is_file() {
        return Err(format!(
            "В {} не найдены config/app.yaml и config/voices.yaml (работаем строго read-only).",
            args.config_root.display()
        ));
    }

    let loaded = ConfigStore::new(&args.config_root).load_or_init()?;
    let voice_profile =
        select_voice_profile(&loaded.voices, args.voice_id.as_deref(), &args.config_root)?;

    let mut gate_cfg = loaded.app.noise_gate.clone();
    if let Some(en) = args.override_gate_enabled {
        gate_cfg.enabled = en;
    }
    if let Some(db) = args.override_gate_db {
        gate_cfg.threshold_db = db;
    }

    let wav = read_wav_mono(&args.wav_path)?;
    if wav.sample_rate != STREAM_SR {
        return Err(format!(
            "Требуется WAV 48000 Гц (как WASAPI), получено {} Гц.",
            wav.sample_rate
        ));
    }
    let wav_sha256 = sha256_file_hex(&args.wav_path)?;

    let runtime = SharedRvcRuntime::load(&args.config_root, loaded.app.rvc.clone())?;
    let voice = VoiceModelAsset::load(&args.config_root, voice_profile, &loaded.app.rvc)?;

    if let Some(ir) = args.override_index_rate {
        voice.live_params.set_index_rate(ir);
    }
    if let Some(pr) = args.override_protect {
        voice.live_params.set_protect(pr);
    }
    if let Some(rm) = args.override_rms_mix {
        voice.live_params.set_rms_mix_rate(rm);
    } else {
        voice.live_params.set_rms_mix_rate(LIVE_RMS_MIX_RATE);
    }

    fs::create_dir_all(&args.out_dir)
        .map_err(|e| format!("Не удалось создать {}: {e}", args.out_dir.display()))?;

    let (block_ms, extra_ms, right_pad_ms, sola_fade_ms, sola_search_ms, window_ms) =
        compute_window_params(&loaded.app.rvc);

    let primary_run = run_single_pass(
        &wav.samples,
        &gate_cfg,
        &runtime,
        &voice,
        voice_profile.gain_db,
        args.seed,
    )?;
    let (alignment, problem_a, problem_b, perf) = analyze_run(&wav.samples, &primary_run, block_ms);

    // Опциональная проверка устойчивости на нескольких сидах
    let multi_seed = if args.seeds_count > 1 {
        let mut seeds_tested = vec![args.seed];
        let mut onset_vec = vec![problem_a.onset_clipped_ms_mean];
        let mut quiet_vec = vec![problem_a.quiet_fricative_erased_t6_pct];
        let mut pause_vec = vec![problem_b.pause_noise_boost_t6_vs_t0_db];
        let mut per_seed_t6_db = vec![frame_rms_db_10ms(
            &primary_run.t6_final,
            alignment.theoretical_lag_samples,
            alignment.total_frames_10ms,
        )];

        for k in 1..args.seeds_count {
            let s = args.seed.wrapping_add(SEED_STEP.wrapping_mul(k as u64));
            let r_k = run_single_pass(
                &wav.samples,
                &gate_cfg,
                &runtime,
                &voice,
                voice_profile.gain_db,
                s,
            )?;
            let (_, pa_k, pb_k, _) = analyze_run(&wav.samples, &r_k, block_ms);
            seeds_tested.push(s);
            onset_vec.push(pa_k.onset_clipped_ms_mean);
            quiet_vec.push(pa_k.quiet_fricative_erased_t6_pct);
            pause_vec.push(pb_k.pause_noise_boost_t6_vs_t0_db);
            per_seed_t6_db.push(frame_rms_db_10ms(
                &r_k.t6_final,
                alignment.theoretical_lag_samples,
                alignment.total_frames_10ms,
            ));
        }

        let mut frame_stds = Vec::with_capacity(alignment.total_frames_10ms);
        let n_s = per_seed_t6_db.len() as f64;
        for f in 0..alignment.total_frames_10ms {
            let mean: f64 = per_seed_t6_db.iter().map(|v| v[f]).sum::<f64>() / n_s;
            let var: f64 = per_seed_t6_db
                .iter()
                .map(|v| (v[f] - mean) * (v[f] - mean))
                .sum::<f64>()
                / n_s;
            frame_stds.push(var.sqrt());
        }
        frame_stds.sort_by(|a, b| a.total_cmp(b));
        let std_mean = if frame_stds.is_empty() {
            0.0
        } else {
            frame_stds.iter().sum::<f64>() / (frame_stds.len() as f64)
        };
        Some(MultiSeedStability {
            seeds_tested,
            frame_energy_std_mean_db: round2(std_mean),
            frame_energy_std_p95_db: round2(quantile(&frame_stds, 0.95)),
            onset_clipped_ms_per_seed: onset_vec,
            quiet_erased_t6_pct_per_seed: quiet_vec,
            pause_boost_db_per_seed: pause_vec,
        })
    } else {
        None
    };

    let saved_wavs = if args.save_wavs {
        let p1 = args.out_dir.join("01_after_gate.wav");
        let p2 = args.out_dir.join("02_after_gen_raw_sola.wav");
        let p3 = args.out_dir.join("03_after_rms_env_sola.wav");
        let p4 = args.out_dir.join("04_final_out.wav");
        write_wav_pcm16(&p1, &primary_run.t1_after_gate, STREAM_SR)?;
        write_wav_pcm16(&p2, &primary_run.t5a_raw_sola, STREAM_SR)?;
        write_wav_pcm16(&p3, &primary_run.t5b_env_sola, STREAM_SR)?;
        write_wav_pcm16(&p4, &primary_run.t6_final, STREAM_SR)?;
        SavedWavs {
            after_gate: Some(p1.display().to_string()),
            after_gen_raw_sola: Some(p2.display().to_string()),
            after_rms_env_sola: Some(p3.display().to_string()),
            final_out: Some(p4.display().to_string()),
        }
    } else {
        SavedWavs {
            after_gate: None,
            after_gen_raw_sola: None,
            after_rms_env_sola: None,
            final_out: None,
        }
    };

    let regression = match args.compare_baseline {
        Some(ref bp) => Some(compare_with_baseline(bp, &problem_a, &problem_b, &perf)?),
        None => None,
    };

    let (vec_b, f0_b) = {
        let st = runtime.live_stats.lock().unwrap_or_else(|e| e.into_inner());
        (st.vec_backend.clone(), st.f0_backend.clone())
    };

    let report = DiagReport {
        passport: DiagPassport {
            diag_version: DIAG_VERSION.to_string(),
            label: args.label,
            wav_path: args.wav_path.display().to_string(),
            wav_sha256,
            wav_sample_rate: wav.sample_rate,
            wav_bits_per_sample: wav.bits_per_sample,
            wav_format_tag: wav.format_tag,
            wav_duration_sec: round2((wav.samples.len() as f64) / (wav.sample_rate as f64)),
            config_root: args.config_root.display().to_string(),
            voice_id: voice.id.clone(),
            voice_name: voice.name.clone(),
            vec_backend: vec_b,
            f0_backend: f0_b,
            gen_backend: voice.backend.to_string(),
            stage1_profile: runtime.f0_profile_summary(),
            gate_enabled: gate_cfg.enabled,
            gate_threshold_db: gate_cfg.threshold_db,
            gate_attack_ms: gate_cfg.attack_ms,
            gate_hold_ms: gate_cfg.hold_ms,
            gate_release_ms: gate_cfg.release_ms,
            block_ms,
            extra_context_ms: extra_ms,
            right_pad_ms,
            sola_fade_ms,
            sola_search_ms,
            window_ms,
            index_rate: voice.live_params.index_rate(),
            protect: voice.live_params.protect(),
            rms_mix_rate: voice.live_params.rms_mix_rate(),
            gain_db: voice_profile.gain_db,
            pitch_semitones: voice.live_params.pitch_semitones(),
            seed: args.seed,
            seeds_count: args.seeds_count,
        },
        alignment,
        problem_a,
        problem_b,
        perf,
        multi_seed,
        saved_wavs,
        regression,
    };

    let json_path = args.out_dir.join("diag_report.json");
    let md_path = args.out_dir.join("diag_report.md");
    let json_str = serde_json::to_string_pretty(&report)
        .map_err(|e| format!("Ошибка сериализации JSON: {e}"))?;
    fs::write(&json_path, json_str)
        .map_err(|e| format!("Не удалось записать {}: {e}", json_path.display()))?;
    let md_str = render_report_md(&report);
    fs::write(&md_path, &md_str)
        .map_err(|e| format!("Не удалось записать {}: {e}", md_path.display()))?;

    println!("\n{}", md_str);
    println!("JSON: {}", json_path.display());
    println!("MD  : {}", md_path.display());
    Ok(())
}

fn main() {
    if let Err(err) = run_main() {
        eprintln!("[speech_diag_bench] Ошибка: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wav_pcm16_roundtrip() {
        let dir = env::temp_dir().join(format!("vc_speech_diag_wav_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_mono.wav");
        let orig: Vec<f32> = (0..960)
            .map(|i| (2.0 * PI * 440.0 * (i as f32) / 48_000.0).sin() * 0.5)
            .collect();
        write_wav_pcm16(&path, &orig, STREAM_SR).expect("write wav");
        let loaded = read_wav_mono(&path).expect("read wav");
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(loaded.sample_rate, STREAM_SR);
        assert_eq!(loaded.samples.len(), orig.len());
        let max_err = orig
            .iter()
            .zip(&loaded.samples)
            .map(|(&a, &b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(max_err < 1e-4, "max_err={max_err}");
    }

    #[test]
    fn test_probe_rms_envelope_detects_boost_and_clamp015() {
        let input_16k = vec![0.0056f32; 3840]; // ~ -45 dBFS
        let gen_before = vec![0.15f32; 11_520]; // ~ -16.5 dBFS @ 48k
        let mut counts = RmsEnvProbeCounts::default();
        probe_rms_envelope(&input_16k, &gen_before, 0.65, &mut counts);

        assert_eq!(counts.hops_total, 4);
        assert_eq!(counts.branch_b3, 4);
        assert_eq!(counts.clamp015_hits, 4);
        assert_eq!(counts.low_in_boost_count, 4);
        let mean_boost = counts.low_in_boost_sum_db / (counts.low_in_boost_count as f64);
        assert!(
            mean_boost > 20.0 && mean_boost < 25.0,
            "expected ~+22.8 dB boost, got {mean_boost:.2}"
        );
    }

    #[test]
    fn test_sola_probe_matches_zero_jump_on_periodic_wave() {
        let block = 3840usize;
        let fade = 960usize;
        let search = 768usize;
        let mut probe = SolaProbe::new(block, fade, search);
        let req = probe.required_candidate_len();
        let make_wave = |phase: f32| -> Vec<f32> {
            (0..req)
                .map(|i| 0.4 * (2.0 * PI * 120.0 * (i as f32) / 48_000.0 + phase).sin())
                .collect()
        };
        let s1 = probe.on_voice(&make_wave(0.0), STREAM_SR);
        let s2 = probe.on_voice(&make_wave(0.0), STREAM_SR);
        assert_eq!(s1.delta_off_ms, 0.0);
        assert!(s2.ncc_peak.unwrap_or(0.0) > 0.95);
    }

    #[test]
    fn test_analyze_run_attributes_noise_gate_onset_clip() {
        // 2.0 сек тишины + 0.8 сек тихого слова (-40 dBFS, ниже порога -36 dB) + 0.8 сек паузы
        let sr = STREAM_SR as usize;
        let mut t0 = vec![0.0002f32; sr * 3];
        let quiet_amp = 0.01f32 * std::f32::consts::SQRT_2; // -40 dBFS
        for (i, slot) in t0[sr..(sr + (sr * 8 / 10))].iter_mut().enumerate() {
            *slot = quiet_amp * (2.0 * PI * 300.0 * (i as f32) / (sr as f32)).sin();
        }
        // Громкий речевой остров позже (-20 dBFS), чтобы запись считалась speech
        let loud_amp = 0.1f32 * std::f32::consts::SQRT_2;
        for (i, slot) in t0[(sr * 2)..(sr * 2 + sr / 2)].iter_mut().enumerate() {
            *slot = loud_amp * (2.0 * PI * 250.0 * (i as f32) / (sr as f32)).sin();
        }

        let mut gate = NoiseGate::new(NoiseGateConfig {
            enabled: true,
            threshold_db: -36.0,
            attack_ms: 4.0,
            hold_ms: 180.0,
            release_ms: 140.0,
        });
        let mut t1 = t0.clone();
        for chunk in t1.chunks_mut(FRAME_10MS_48K) {
            gate.process(chunk, STREAM_SR, 1);
        }

        // Имитируем выход T6 со сдвигом 2316 сэмплов, повторяющий T1
        let mut t6 = vec![0.0f32; 2316];
        t6.extend_from_slice(&t1);
        let n_blocks = t0.len() / 3840;
        let run = SingleSeedRun {
            t1_after_gate: t1,
            t5a_raw_sola: t6.clone(),
            t5b_env_sola: t6.clone(),
            t6_final: t6,
            block_is_silent: vec![false; n_blocks],
            block_is_hangover: vec![false; n_blocks],
            block_frame_pitchf: vec![[200.0; 8]; n_blocks],
            block_protect_active: vec![[false; 8]; n_blocks],
            sola_steps: Vec::new(),
            rms_env_counts: RmsEnvProbeCounts::default(),
            vec_ms: Vec::new(),
            f0_ms: Vec::new(),
            idx_ms: Vec::new(),
            s1_ms: Vec::new(),
            gen_ms: Vec::new(),
            gen_errors: 0,
        };

        let (align, pa, _, _) = analyze_run(&t0, &run, 80);
        assert_eq!(align.recording_kind, "speech");
        assert!(pa.quiet_fricative_erased_t1_pct > 50.0);
        assert!(
            pa.top_drop_events
                .iter()
                .any(|e| e.primary_stage == "NoiseGate (T0->T1)"),
            "expected NoiseGate attribution in {:?}",
            pa.top_drop_events
        );
    }
}
