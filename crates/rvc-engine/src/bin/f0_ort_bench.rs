//! Автономный CLI-бенчмарк исследования производительности RMVPE и ContentVec на CPU
//! (Задача 1.2.3в). Воспроизводит только согласованный участок конвейера (подготовка входа
//! 48 -> 16 кГц, скользящее окно, ContentVec и RMVPE), без VcIndex, Generator, SOLA и WASAPI.

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::Instant;

use ort::session::Session;
use ort::value::Tensor;
use rvc_engine::audio::{HighPass80Hz, StreamingResampler};
use rvc_engine::compute_window_params;
use rvc_engine::mel::{shift_and_quantize_f0, RmvpeMelExtractor};
use rvc_engine::session::build_ort_session;
use serde::{Deserialize, Serialize};
use vc_core::RvcGlobalConfig;

const BENCH_VERSION: &str = "1.2.3g-cpu-final";
const DRIFT_THRESHOLD_PCT: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum BenchLayer {
    Pipeline,
    OrtOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum ExecMode {
    Parallel,
    Sequential,
    VecOnly,
    F0Only,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuiteMode {
    All,
    Pipeline,
    OrtOnly,
    CpuFinal,
}

#[derive(Debug, Clone)]
struct ExperimentSpec {
    code: String,
    layer: BenchLayer,
    exec_mode: ExecMode,
    vec_intra_threads: Option<usize>,
    rmvpe_intra_threads: Option<usize>,
    vec_allow_spinning: Option<bool>,
    rmvpe_allow_spinning: Option<bool>,
    description: String,
}

impl ExperimentSpec {
    fn with_spinning(mut self, vec: Option<bool>, rmvpe: Option<bool>) -> Self {
        self.vec_allow_spinning = vec;
        self.rmvpe_allow_spinning = rmvpe;
        self
    }
}

#[derive(Debug, Clone)]
struct CliArgs {
    wav_path: PathBuf,
    models_dir: Option<PathBuf>,
    vec_model_path: Option<PathBuf>,
    rmvpe_model_path: Option<PathBuf>,
    ort_dll_path: Option<PathBuf>,
    suite: SuiteMode,
    single_run: Option<String>,
    include_e2: bool,
    block_ms: u32,
    extra_context_ms: u32,
    warmup_blocks: usize,
    measured_blocks: usize,
    pitch_semitones: i32,
    save_baseline_f0: Option<PathBuf>,
    compare_baseline_f0: Option<PathBuf>,
    json_out: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct WavData {
    sample_rate: u32,
    channels: u16,
    bits_per_sample: u16,
    format_tag: u16,
    samples: Vec<f32>,
    sha256: String,
    file_size_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReproPassport {
    benchmark_version: String,
    scope_note: String,
    wav_path: String,
    wav_sha256: String,
    wav_file_size_bytes: u64,
    wav_sample_rate: u32,
    wav_channels: u16,
    wav_bits_per_sample: u16,
    wav_format_tag: u16,
    wav_duration_sec: f64,
    wav_total_samples: usize,
    input_mode: String,
    block_ms: u32,
    extra_context_ms: u32,
    right_pad_ms: u32,
    sola_fade_ms: u32,
    sola_search_ms: u32,
    window_ms: u32,
    window_samples_16k: usize,
    step_samples_48k: usize,
    step_samples_16k: usize,
    target_frames_100hz: usize,
    mel_raw_frames: usize,
    mel_padded_frames: usize,
    unique_blocks_in_wav: usize,
    warmup_blocks: usize,
    measured_blocks: usize,
    processing_order: String,
    speech_active_ratio_pct: f64,
    pitch_semitones: i32,
    thread_priority: String,
    vec_model_path: String,
    rmvpe_model_path: String,
    ort_dylib_env: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrtConfigRecord {
    vec_intra_op_threads: Option<usize>,
    rmvpe_intra_op_threads: Option<usize>,
    inter_op_num_threads: usize,
    execution_mode: String,
    graph_optimization: String,
    allow_spinning: String,
    vec_allow_spinning: Option<String>,
    rmvpe_allow_spinning: Option<String>,
    vec_backend: Option<String>,
    rmvpe_backend: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct SummaryStatsMs {
    count: usize,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct SignedSummaryStatsMs {
    count: usize,
    min_ms: f64,
    mean_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ScalarSummary {
    count: usize,
    mean: f64,
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct F0SubStageStats {
    mel: SummaryStatsMs,
    lock_wait: SummaryStatsMs,
    ort_inference: SummaryStatsMs,
    extraction: SummaryStatsMs,
    decode: SummaryStatsMs,
    quantize: SummaryStatsMs,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct ProcessRamSampleMb {
    working_set_mb: f64,
    peak_working_set_mb: f64,
    private_bytes_mb: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct ProcessRamReport {
    available: bool,
    before_warmup: Option<ProcessRamSampleMb>,
    after_warmup: Option<ProcessRamSampleMb>,
    after_measured: Option<ProcessRamSampleMb>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BaselineF0Data {
    source_experiment: String,
    wav_sha256: String,
    window_ms: u32,
    target_frames_100hz: usize,
    measured_blocks: usize,
    pitch: Vec<Vec<i64>>,
    pitchf: Vec<Vec<f32>>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct CentsHistogram {
    exact_0: usize,
    gt_0_le_0_1: usize,
    gt_0_1_le_1: usize,
    gt_1_le_5: usize,
    gt_5: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct F0ComparisonReport {
    baseline_code: String,
    total_frames: usize,
    non_finite_count: usize,
    base_voiced_frames: usize,
    cand_voiced_frames: usize,
    both_voiced_frames: usize,
    vuv_flips_total: usize,
    voiced_to_unvoiced: usize,
    unvoiced_to_voiced: usize,
    vuv_flip_rate_pct: f64,
    exact_pitch_matches: usize,
    exact_pitch_match_pct: f64,
    pitch_diff_eq_1: usize,
    pitch_diff_ge_2: usize,
    max_abs_pitch_diff: i64,
    pitchf_abs_diff_all_hz: Option<ScalarSummary>,
    pitchf_abs_diff_voiced_hz: Option<ScalarSummary>,
    cents_diff_voiced: Option<ScalarSummary>,
    cents_histogram: CentsHistogram,
    significant_deviations: bool,
    note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExperimentReport {
    code: String,
    description: String,
    layer: BenchLayer,
    exec_mode: ExecMode,
    ort_config: OrtConfigRecord,
    warmup_blocks: usize,
    measured_blocks: usize,
    errors: usize,
    wall_total_sec: f64,
    prep: Option<SummaryStatsMs>,
    contentvec: Option<SummaryStatsMs>,
    f0: Option<SummaryStatsMs>,
    f0_substages: Option<F0SubStageStats>,
    enc_f0_wall: SummaryStatsMs,
    features_pipeline_wall: Option<SummaryStatsMs>,
    parallel_overhead: Option<SignedSummaryStatsMs>,
    seq_overhead: Option<SignedSummaryStatsMs>,
    ram: ProcessRamReport,
    f0_comparison: Option<F0ComparisonReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DriftCheckReport {
    baseline_code: String,
    repeat_code: String,
    metric: String,
    mean_diff_pct: f64,
    p95_diff_pct: f64,
    within_3pct: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchSuiteReport {
    passport: ReproPassport,
    experiments: Vec<ExperimentReport>,
    drift_check: Option<DriftCheckReport>,
}

#[derive(Debug, Clone, Copy)]
struct RmvpeBlockSample {
    f0_us: u64,
    mel_us: u64,
    lock_wait_us: u64,
    ort_inference_us: u64,
    extraction_us: u64,
    decode_us: u64,
    quantize_us: u64,
}

struct RmvpeBlockOutput {
    sample: RmvpeBlockSample,
    pitch: Vec<i64>,
    pitchf: Vec<f32>,
}

struct VecBlockOutput {
    dur_us: u64,
    frames_50: usize,
}

type VecRunResult = Option<Result<VecBlockOutput, String>>;
type F0RunResult = Option<Result<RmvpeBlockOutput, String>>;

#[inline]
fn elapsed_us(start: Instant, end: Instant) -> u64 {
    u64::try_from(end.saturating_duration_since(start).as_micros()).unwrap_or(u64::MAX)
}

#[inline]
fn nearest_rank_index(len: usize, num: usize, den: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let rank = (len * num).div_ceil(den);
    rank.saturating_sub(1).min(len - 1)
}

fn summarize_us(values: &[u64]) -> SummaryStatsMs {
    if values.is_empty() {
        return SummaryStatsMs {
            count: 0,
            mean_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
        };
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let sum: u128 = sorted.iter().map(|&v| v as u128).sum();
    let mean_ms = (sum as f64 / n as f64) / 1000.0;
    let p50_ms = sorted[nearest_rank_index(n, 50, 100)] as f64 / 1000.0;
    let p95_ms = sorted[nearest_rank_index(n, 95, 100)] as f64 / 1000.0;
    let p99_ms = sorted[nearest_rank_index(n, 99, 100)] as f64 / 1000.0;
    let max_ms = sorted[n - 1] as f64 / 1000.0;
    SummaryStatsMs {
        count: n,
        mean_ms,
        p50_ms,
        p95_ms,
        p99_ms,
        max_ms,
    }
}

fn summarize_signed_us(values: &[i64]) -> SignedSummaryStatsMs {
    if values.is_empty() {
        return SignedSummaryStatsMs {
            count: 0,
            min_ms: 0.0,
            mean_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
        };
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let sum: i128 = sorted.iter().map(|&v| v as i128).sum();
    SignedSummaryStatsMs {
        count: n,
        min_ms: sorted[0] as f64 / 1000.0,
        mean_ms: (sum as f64 / n as f64) / 1000.0,
        p50_ms: sorted[nearest_rank_index(n, 50, 100)] as f64 / 1000.0,
        p95_ms: sorted[nearest_rank_index(n, 95, 100)] as f64 / 1000.0,
        p99_ms: sorted[nearest_rank_index(n, 99, 100)] as f64 / 1000.0,
        max_ms: sorted[n - 1] as f64 / 1000.0,
    }
}

fn summarize_f64_scalar(values: &[f64]) -> Option<ScalarSummary> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let mean = sorted.iter().sum::<f64>() / (n as f64);
    Some(ScalarSummary {
        count: n,
        mean,
        p50: sorted[nearest_rank_index(n, 50, 100)],
        p95: sorted[nearest_rank_index(n, 95, 100)],
        p99: sorted[nearest_rank_index(n, 99, 100)],
        max: sorted[n - 1],
    })
}

/// Стандартный SHA-256 (FIPS 180-4) без внешних зависимостей.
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
    let mut padded = Vec::with_capacity((data.len() + 9).div_ceil(64) * 64);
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
        for (&k_i, &w_i) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k_i)
                .wrapping_add(w_i);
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

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = String::with_capacity(64);
    for word in h {
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}

fn parse_wav_bytes(bytes: &[u8]) -> Result<WavData, String> {
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Файл не является корректным RIFF/WAVE.".to_string());
    }
    let mut pos = 12usize;
    let mut fmt_tag: Option<u16> = None;
    let mut channels: Option<u16> = None;
    let mut sample_rate: Option<u32> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += 8;
        if pos + chunk_size > bytes.len() {
            return Err("Обрезан чанк внутри WAV-файла.".to_string());
        }
        let payload = &bytes[pos..pos + chunk_size];
        if chunk_id == b"fmt " {
            if payload.len() < 16 {
                return Err("Некорректный fmt-чанк WAV (< 16 байт).".to_string());
            }
            let raw_tag = u16::from_le_bytes([payload[0], payload[1]]);
            let ch = u16::from_le_bytes([payload[2], payload[3]]);
            let sr = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bps = u16::from_le_bytes([payload[14], payload[15]]);
            let resolved_tag = if raw_tag == 0xFFFE && payload.len() >= 40 {
                u16::from_le_bytes([payload[24], payload[25]])
            } else {
                raw_tag
            };
            fmt_tag = Some(resolved_tag);
            channels = Some(ch);
            sample_rate = Some(sr);
            bits_per_sample = Some(bps);
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
        }
        pos += chunk_size + (chunk_size & 1);
    }

    let format_tag = fmt_tag.ok_or_else(|| "В WAV отсутствует fmt-чанк.".to_string())?;
    let channels = channels.ok_or_else(|| "Не удалось прочитать channels.".to_string())?;
    let sample_rate = sample_rate.ok_or_else(|| "Не удалось прочитать sample_rate.".to_string())?;
    let bits_per_sample =
        bits_per_sample.ok_or_else(|| "Не удалось прочитать bits_per_sample.".to_string())?;
    let raw_data = data_slice.ok_or_else(|| "В WAV отсутствует data-чанк.".to_string())?;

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
                "Неподдерживаемый формат WAV: format_tag={format_tag}, bits={bits_per_sample}. Ожидается PCM 16/24/32 или IEEE Float 32."
            ));
        }
    };

    if samples.is_empty() {
        return Err("WAV-файл не содержит аудиосэмплов.".to_string());
    }

    Ok(WavData {
        sample_rate,
        channels,
        bits_per_sample,
        format_tag,
        samples,
        sha256: sha256_hex(bytes),
        file_size_bytes: bytes.len() as u64,
    })
}

fn load_wav_file(path: &Path) -> Result<WavData, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Не удалось прочитать WAV {}: {e}", path.display()))?;
    parse_wav_bytes(&bytes)
}

#[cfg(windows)]
fn sample_process_ram_mb() -> Option<ProcessRamSampleMb> {
    #[repr(C)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(
            process: isize,
            ppsmem_counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        page_fault_count: 0,
        peak_working_set_size: 0,
        working_set_size: 0,
        quota_peak_paged_pool_usage: 0,
        quota_paged_pool_usage: 0,
        quota_peak_non_paged_pool_usage: 0,
        quota_non_paged_pool_usage: 0,
        pagefile_usage: 0,
        peak_pagefile_usage: 0,
        private_usage: 0,
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters as *mut _, counters.cb)
    };
    if ok == 0 {
        return None;
    }
    const MIB: f64 = 1024.0 * 1024.0;
    Some(ProcessRamSampleMb {
        working_set_mb: counters.working_set_size as f64 / MIB,
        peak_working_set_mb: counters.peak_working_set_size as f64 / MIB,
        private_bytes_mb: counters.private_usage as f64 / MIB,
    })
}

#[cfg(not(windows))]
fn sample_process_ram_mb() -> Option<ProcessRamSampleMb> {
    None
}

static BENCH_ORT_DLL_INIT: OnceLock<Result<PathBuf, String>> = OnceLock::new();

#[cfg(windows)]
fn register_bench_safe_dll_dir(dir: &Path) {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    const LOAD_LIBRARY_SEARCH_DEFAULT_DIRS: u32 = 0x0000_1000;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
        fn AddDllDirectory(new_directory: *const u16) -> *mut c_void;
    }

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS);
        let _ = AddDllDirectory(wide.as_ptr());
    }
}

#[cfg(not(windows))]
fn register_bench_safe_dll_dir(_dir: &Path) {}

/// Повторяет логику поиска и безопасной регистрации `onnxruntime.dll` из `session.rs`,
/// чтобы локальный конструктор сессии с `allow_spinning` не требовал правок боевого кода.
fn ensure_bench_ort_dylib_env() -> Result<&'static PathBuf, String> {
    let res = BENCH_ORT_DLL_INIT.get_or_init(|| {
        if let Some(explicit) = env::var_os("ORT_DYLIB_PATH") {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                if let Some(dir) = p.parent() {
                    register_bench_safe_dll_dir(dir);
                }
                return Ok(p);
            }
            return Err(format!(
                "В переменной ORT_DYLIB_PATH указан несуществующий файл: {}",
                p.display()
            ));
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("onnxruntime.dll"));
                candidates.push(dir.join("libs").join("ort").join("onnxruntime.dll"));
            }
            #[cfg(debug_assertions)]
            for anc in exe.ancestors().skip(2).take(3) {
                candidates.push(anc.join("libs").join("ort").join("onnxruntime.dll"));
            }
        }

        if let Some(dll_path) = candidates.into_iter().find(|p| p.is_file()) {
            if let Some(dir) = dll_path.parent() {
                register_bench_safe_dll_dir(dir);
            }
            env::set_var("ORT_DYLIB_PATH", &dll_path);
            return Ok(dll_path);
        }

        Err(
            "Не найдена библиотека onnxruntime.dll. Передайте --ort-dll <путь_к_onnxruntime.dll>."
                .to_string(),
        )
    });

    match res {
        Ok(p) => Ok(p),
        Err(e) => Err(e.clone()),
    }
}

/// Создаёт CPU-сессию для бенчмарка:
/// - при `allow_spinning == None` вызывает производственный `build_ort_session()` напрямую;
/// - при `allow_spinning == Some(enable)` воспроизводит CPU-ветку `build_ort_session()`
///   с единственным намеренным отличием: `.with_intra_op_spinning(enable)`.
fn build_bench_cpu_session(
    model_path: &Path,
    cpu_threads: usize,
    allow_spinning: Option<bool>,
) -> Result<(Session, &'static str), String> {
    let Some(enable_spinning) = allow_spinning else {
        return build_ort_session(model_path, false, false, 0, cpu_threads);
    };

    if !model_path.exists() {
        return Err(format!("ONNX-файл не найден: {}", model_path.display()));
    }

    let dll_path = ensure_bench_ort_dylib_env()?;
    let threads = cpu_threads.clamp(1, 32);
    let cpu_session = Session::builder()
        .and_then(|b| b.with_intra_threads(threads))
        .and_then(|b| b.with_inter_threads(1))
        .and_then(|b| b.with_intra_op_spinning(enable_spinning))
        .and_then(|b| b.commit_from_file(model_path))
        .map_err(|e| {
            format!(
                "Не удалось загрузить ONNX {} (DLL: {}, allow_spinning={}): {}",
                model_path.display(),
                dll_path.display(),
                enable_spinning,
                e
            )
        })?;

    Ok((cpu_session, "CPU"))
}

fn format_session_allow_spinning(
    threads: Option<usize>,
    allow_spinning: Option<bool>,
) -> Option<String> {
    threads?;
    let label = match allow_spinning {
        None => "default (enabled)",
        Some(true) => "true (1)",
        Some(false) => "false (0)",
    };
    Some(label.to_string())
}

fn format_combined_allow_spinning(vec: Option<&str>, rmvpe: Option<&str>) -> String {
    match (vec, rmvpe) {
        (Some(v), Some(r)) if v == r => v.to_string(),
        (Some(v), Some(r)) => format!("ContentVec={v}, RMVPE={r}"),
        (Some(v), None) => format!("ContentVec={v}"),
        (None, Some(r)) => format!("RMVPE={r}"),
        (None, None) => "n/a".to_string(),
    }
}

fn short_spin_tag(label: Option<&str>) -> &'static str {
    match label {
        None => "-",
        Some(s) if s.starts_with("false") => "off",
        Some(s) if s.starts_with("true") => "on",
        Some(_) => "def",
    }
}

fn run_contentvec_once(
    encoder_mutex: &Mutex<Session>,
    audio_16k: &[f32],
) -> Result<VecBlockOutput, String> {
    let t0 = Instant::now();
    let mut padded_16k = vec![0.0f32; audio_16k.len() + 320];
    padded_16k[160..160 + audio_16k.len()].copy_from_slice(audio_16k);
    let src_t = Tensor::from_array((vec![1i64, padded_16k.len() as i64], padded_16k))
        .map_err(|e| e.to_string())?;
    let mut guard = encoder_mutex.lock().unwrap_or_else(|e| e.into_inner());
    let outputs = guard
        .run(ort::inputs!["source" => src_t])
        .map_err(|e| format!("ContentVec run error: {e}"))?;
    let (shape, data) = outputs["embed"]
        .try_extract_tensor::<f32>()
        .map_err(|e| format!("ContentVec extract error: {e}"))?;
    let t50 = shape.get(1).copied().unwrap_or(0) as usize;
    let _owned = data.to_vec();
    let dur_us = elapsed_us(t0, Instant::now());
    if t50 == 0 {
        return Err("ContentVec вернул 0 кадров".to_string());
    }
    Ok(VecBlockOutput {
        dur_us,
        frames_50: t50,
    })
}

fn run_rmvpe_once(
    rmvpe_mutex: &Mutex<Session>,
    mel: &RmvpeMelExtractor,
    audio_16k: &[f32],
    target_frames: usize,
    pitch_semitones: i32,
) -> Result<RmvpeBlockOutput, String> {
    let t_total_start = Instant::now();
    let (mel_data, _raw_t, pad_t) = mel.compute_mel(audio_16k);
    let t_mel_end = Instant::now();
    let mel_us = elapsed_us(t_total_start, t_mel_end);

    let mel_t =
        Tensor::from_array((vec![1i64, 128, pad_t as i64], mel_data)).map_err(|e| e.to_string())?;

    let (hidden, lock_wait_us, ort_inference_us, extraction_us) = {
        let t_lock_start = Instant::now();
        let mut guard = rmvpe_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let t_lock_end = Instant::now();
        let lock_wait_us = elapsed_us(t_lock_start, t_lock_end);

        let outputs = guard
            .run(ort::inputs!["input" => mel_t])
            .map_err(|e| format!("RMVPE run error: {e}"))?;
        let t_run_end = Instant::now();
        let ort_inference_us = elapsed_us(t_lock_end, t_run_end);

        let (_shape, data) = outputs["output"]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("RMVPE extract error: {e}"))?;
        let hidden = data.to_vec();
        let t_ext_end = Instant::now();
        let extraction_us = elapsed_us(t_run_end, t_ext_end);
        (hidden, lock_wait_us, ort_inference_us, extraction_us)
    };

    let t_dec_start = Instant::now();
    let f0_hz = mel.decode_f0(&hidden, target_frames, 0.03);
    let t_dec_end = Instant::now();
    let decode_us = elapsed_us(t_dec_start, t_dec_end);

    let (pitch, pitchf) = shift_and_quantize_f0(&f0_hz, pitch_semitones);
    let t_q_end = Instant::now();
    let quantize_us = elapsed_us(t_dec_end, t_q_end);
    let f0_us = elapsed_us(t_total_start, t_q_end);

    Ok(RmvpeBlockOutput {
        sample: RmvpeBlockSample {
            f0_us,
            mel_us,
            lock_wait_us,
            ort_inference_us,
            extraction_us,
            decode_us,
            quantize_us,
        },
        pitch,
        pitchf,
    })
}

fn compare_f0_against_baseline(
    baseline: &BaselineF0Data,
    cand_pitch: &[Vec<i64>],
    cand_pitchf: &[Vec<f32>],
) -> Result<F0ComparisonReport, String> {
    if baseline.pitch.len() != cand_pitch.len() || baseline.pitchf.len() != cand_pitchf.len() {
        return Err(format!(
            "Несовпадение числа блоков F0 при сверке: baseline={}, candidate={}",
            baseline.pitch.len(),
            cand_pitch.len()
        ));
    }

    let mut total_frames = 0usize;
    let mut non_finite_count = 0usize;
    let mut base_voiced_frames = 0usize;
    let mut cand_voiced_frames = 0usize;
    let mut both_voiced_frames = 0usize;
    let mut voiced_to_unvoiced = 0usize;
    let mut unvoiced_to_voiced = 0usize;
    let mut exact_pitch_matches = 0usize;
    let mut pitch_diff_eq_1 = 0usize;
    let mut pitch_diff_ge_2 = 0usize;
    let mut max_abs_pitch_diff = 0i64;

    let mut all_abs_hz = Vec::new();
    let mut voiced_abs_hz = Vec::new();
    let mut voiced_cents = Vec::new();
    let mut hist = CentsHistogram::default();

    for (blk_idx, ((bp, bpf), (cp, cpf))) in baseline
        .pitch
        .iter()
        .zip(baseline.pitchf.iter())
        .zip(cand_pitch.iter().zip(cand_pitchf.iter()))
        .enumerate()
    {
        if bp.len() != cp.len() || bpf.len() != cpf.len() || bp.len() != bpf.len() {
            return Err(format!(
                "Несовпадение длины кадра в блоке {blk_idx}: baseline=({}, {}), candidate=({}, {})",
                bp.len(),
                bpf.len(),
                cp.len(),
                cpf.len()
            ));
        }

        for (((&b_p, &b_f), &c_p), &c_f) in bp.iter().zip(bpf.iter()).zip(cp.iter()).zip(cpf.iter())
        {
            total_frames += 1;
            let p_diff = (c_p - b_p).abs();
            if p_diff == 0 {
                exact_pitch_matches += 1;
            } else if p_diff == 1 {
                pitch_diff_eq_1 += 1;
            } else {
                pitch_diff_ge_2 += 1;
            }
            if p_diff > max_abs_pitch_diff {
                max_abs_pitch_diff = p_diff;
            }

            if !b_f.is_finite() || !c_f.is_finite() {
                non_finite_count += 1;
                continue;
            }
            all_abs_hz.push((c_f as f64 - b_f as f64).abs());

            let b_voiced = b_f > 0.0;
            let c_voiced = c_f > 0.0;
            if b_voiced {
                base_voiced_frames += 1;
            }
            if c_voiced {
                cand_voiced_frames += 1;
            }
            if b_voiced && !c_voiced {
                voiced_to_unvoiced += 1;
            } else if !b_voiced && c_voiced {
                unvoiced_to_voiced += 1;
            } else if b_voiced && c_voiced {
                both_voiced_frames += 1;
                let abs_hz = (c_f as f64 - b_f as f64).abs();
                voiced_abs_hz.push(abs_hz);
                let cents = 1200.0 * ((c_f as f64) / (b_f as f64)).log2().abs();
                voiced_cents.push(cents);
                if cents == 0.0 {
                    hist.exact_0 += 1;
                } else if cents <= 0.1 {
                    hist.gt_0_le_0_1 += 1;
                } else if cents <= 1.0 {
                    hist.gt_0_1_le_1 += 1;
                } else if cents <= 5.0 {
                    hist.gt_1_le_5 += 1;
                } else {
                    hist.gt_5 += 1;
                }
            }
        }
    }

    let vuv_flips_total = voiced_to_unvoiced + unvoiced_to_voiced;
    let denom = total_frames.max(1) as f64;
    let vuv_flip_rate_pct = (vuv_flips_total as f64) * 100.0 / denom;
    let exact_pitch_match_pct = (exact_pitch_matches as f64) * 100.0 / denom;
    let significant_deviations =
        non_finite_count > 0 || vuv_flips_total > 0 || pitch_diff_ge_2 > 0 || hist.gt_5 > 0;

    let note = if significant_deviations {
        "Обнаружены существенные отличия F0 (NaN/Inf, V/UV flip, |Δpitch|>=2 или >5 cents)."
    } else if hist.gt_0_le_0_1 + hist.gt_0_1_le_1 + hist.gt_1_le_5 > 0 || pitch_diff_eq_1 > 0 {
        "Есть мелкие FP32-расхождения без V/UV-срывов и без существенных отклонений (>5 cents)."
    } else {
        "Полное совпадение pitch и pitchf с эталоном."
    };

    Ok(F0ComparisonReport {
        baseline_code: baseline.source_experiment.clone(),
        total_frames,
        non_finite_count,
        base_voiced_frames,
        cand_voiced_frames,
        both_voiced_frames,
        vuv_flips_total,
        voiced_to_unvoiced,
        unvoiced_to_voiced,
        vuv_flip_rate_pct,
        exact_pitch_matches,
        exact_pitch_match_pct,
        pitch_diff_eq_1,
        pitch_diff_ge_2,
        max_abs_pitch_diff,
        pitchf_abs_diff_all_hz: summarize_f64_scalar(&all_abs_hz),
        pitchf_abs_diff_voiced_hz: summarize_f64_scalar(&voiced_abs_hz),
        cents_diff_voiced: summarize_f64_scalar(&voiced_cents),
        cents_histogram: hist,
        significant_deviations,
        note: note.to_string(),
    })
}

fn evaluate_drift(base: &ExperimentReport, rep: &ExperimentReport) -> DriftCheckReport {
    let (metric, b_stats, r_stats) = match (base.features_pipeline_wall, rep.features_pipeline_wall)
    {
        (Some(b), Some(r)) => ("features_pipeline_wall_ms", b, r),
        _ => ("enc_f0_wall_ms", base.enc_f0_wall, rep.enc_f0_wall),
    };
    let mean_diff_pct = if b_stats.mean_ms > 0.0 {
        ((r_stats.mean_ms - b_stats.mean_ms) / b_stats.mean_ms) * 100.0
    } else {
        0.0
    };
    let p95_diff_pct = if b_stats.p95_ms > 0.0 {
        ((r_stats.p95_ms - b_stats.p95_ms) / b_stats.p95_ms) * 100.0
    } else {
        0.0
    };
    let within_3pct =
        mean_diff_pct.abs() <= DRIFT_THRESHOLD_PCT && p95_diff_pct.abs() <= DRIFT_THRESHOLD_PCT;
    DriftCheckReport {
        baseline_code: base.code.clone(),
        repeat_code: rep.code.clone(),
        metric: metric.to_string(),
        mean_diff_pct,
        p95_diff_pct,
        within_3pct,
    }
}

struct PreparedInputs {
    blocks_48k: Option<Vec<Vec<f32>>>,
    windows_16k: Vec<Vec<f32>>,
    unique_blocks: usize,
    processing_order: String,
    speech_active_ratio_pct: f64,
    input_mode: String,
}

fn prepare_inputs(
    wav: &WavData,
    need_pipeline: bool,
    window_samples_16k: usize,
    step_samples_48k: usize,
    step_samples_16k: usize,
    total_iters: usize,
) -> Result<PreparedInputs, String> {
    if wav.sample_rate == 48_000 {
        let unique_blocks = wav.samples.len() / step_samples_48k;
        if unique_blocks == 0 {
            return Err(format!(
                "WAV слишком короткий ({} сэмплов @ 48 кГц < 1 блок = {} сэмплов).",
                wav.samples.len(),
                step_samples_48k
            ));
        }
        let blocks_48k: Vec<Vec<f32>> = (0..unique_blocks)
            .map(|i| {
                let s = i * step_samples_48k;
                wav.samples[s..s + step_samples_48k].to_vec()
            })
            .collect();

        // Готовим эталонный массив 16 кГц окон тем же кодом подготовки входа, что и в Live.
        let mut resampler_in = StreamingResampler::new(48_000, 16_000);
        let mut hpf_16k = HighPass80Hz::new(16_000);
        let mut rolling_16k = vec![0.0f32; window_samples_16k];
        let mut windows_16k = Vec::with_capacity(total_iters);
        let mut active_blocks = 0usize;

        for iter_idx in 0..total_iters {
            let block_48k = &blocks_48k[iter_idx % unique_blocks];
            let mut block_16k = resampler_in.process(block_48k);
            hpf_16k.process_in_place(&mut block_16k);
            let n_new = block_16k.len().min(window_samples_16k);
            let keep = window_samples_16k - n_new;
            rolling_16k.copy_within(n_new..window_samples_16k, 0);
            rolling_16k[keep..].copy_from_slice(&block_16k[..n_new]);

            let rms = (block_16k.iter().map(|&x| x * x).sum::<f32>()
                / (block_16k.len().max(1) as f32))
                .sqrt();
            if rms >= 0.0012 {
                active_blocks += 1;
            }
            windows_16k.push(rolling_16k.clone());
        }

        let processing_order = if unique_blocks >= total_iters {
            format!("linear 0..{}", total_iters - 1)
        } else {
            format!("cyclic modulo {unique_blocks} for 0..{}", total_iters - 1)
        };
        let speech_active_ratio_pct = (active_blocks as f64) * 100.0 / (total_iters.max(1) as f64);

        Ok(PreparedInputs {
            blocks_48k: Some(blocks_48k),
            windows_16k,
            unique_blocks,
            processing_order,
            speech_active_ratio_pct,
            input_mode: "wav_48k_mono_live_prep".to_string(),
        })
    } else if wav.sample_rate == 16_000 {
        if need_pipeline {
            return Err(
                "Pipeline benchmark требует исходный WAV 48 кГц mono (как в Live). Для 16 кГц WAV используйте --suite ort-only."
                    .to_string(),
            );
        }
        let mut audio_16k = wav.samples.clone();
        let mut hpf_16k = HighPass80Hz::new(16_000);
        hpf_16k.process_in_place(&mut audio_16k);

        let unique_blocks = audio_16k.len() / step_samples_16k;
        if unique_blocks == 0 {
            return Err("16 кГц WAV слишком короткий (< 1 шага блока).".to_string());
        }
        let mut rolling_16k = vec![0.0f32; window_samples_16k];
        let mut windows_16k = Vec::with_capacity(total_iters);
        let mut active_blocks = 0usize;

        for iter_idx in 0..total_iters {
            let s = (iter_idx % unique_blocks) * step_samples_16k;
            let block = &audio_16k[s..s + step_samples_16k];
            let n_new = block.len().min(window_samples_16k);
            let keep = window_samples_16k - n_new;
            rolling_16k.copy_within(n_new..window_samples_16k, 0);
            rolling_16k[keep..].copy_from_slice(&block[..n_new]);
            let rms =
                (block.iter().map(|&x| x * x).sum::<f32>() / (block.len().max(1) as f32)).sqrt();
            if rms >= 0.0012 {
                active_blocks += 1;
            }
            windows_16k.push(rolling_16k.clone());
        }

        let processing_order = if unique_blocks >= total_iters {
            format!("linear 0..{}", total_iters - 1)
        } else {
            format!("cyclic modulo {unique_blocks} for 0..{}", total_iters - 1)
        };
        let speech_active_ratio_pct = (active_blocks as f64) * 100.0 / (total_iters.max(1) as f64);

        Ok(PreparedInputs {
            blocks_48k: None,
            windows_16k,
            unique_blocks,
            processing_order,
            speech_active_ratio_pct,
            input_mode: "pre_16k_mono_ort_only_not_comparable_to_live".to_string(),
        })
    } else {
        Err(format!(
            "Неподдерживаемая частота WAV: {} Гц. Ожидается 48000 Гц mono (предпочтительно) или 16000 Гц mono для ort-only.",
            wav.sample_rate
        ))
    }
}

struct RunContext<'a> {
    vec_model_path: &'a Path,
    rmvpe_model_path: &'a Path,
    inputs: &'a PreparedInputs,
    window_samples_16k: usize,
    target_frames: usize,
    warmup_blocks: usize,
    measured_blocks: usize,
    pitch_semitones: i32,
}

fn execute_experiment(
    spec: &ExperimentSpec,
    ctx: &RunContext<'_>,
    baseline_f0: Option<&BaselineF0Data>,
    wav_sha256: &str,
    window_ms: u32,
) -> Result<(ExperimentReport, Option<BaselineF0Data>), String> {
    let vec_session = match spec.vec_intra_threads {
        Some(t) => {
            let (s, tag) = build_bench_cpu_session(ctx.vec_model_path, t, spec.vec_allow_spinning)?;
            Some((Mutex::new(s), tag.to_string()))
        }
        None => None,
    };
    let rmvpe_session = match spec.rmvpe_intra_threads {
        Some(t) => {
            let (s, tag) =
                build_bench_cpu_session(ctx.rmvpe_model_path, t, spec.rmvpe_allow_spinning)?;
            Some((Mutex::new(s), tag.to_string()))
        }
        None => None,
    };

    let mel = RmvpeMelExtractor::new();
    let total_iters = ctx.warmup_blocks + ctx.measured_blocks;
    let ram_before_warmup = sample_process_ram_mb();
    let mut ram_after_warmup = None;

    let mut prep_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut vec_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut f0_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut mel_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut lock_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut ort_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut ext_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut dec_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut q_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut enc_f0_wall_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut features_wall_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut par_overhead_us_vec = Vec::with_capacity(ctx.measured_blocks);
    let mut seq_overhead_us_vec = Vec::with_capacity(ctx.measured_blocks);

    let mut captured_pitch: Vec<Vec<i64>> = Vec::with_capacity(ctx.measured_blocks);
    let mut captured_pitchf: Vec<Vec<f32>> = Vec::with_capacity(ctx.measured_blocks);

    let mut resampler_in = StreamingResampler::new(48_000, 16_000);
    let mut hpf_16k = HighPass80Hz::new(16_000);
    let mut rolling_16k = vec![0.0f32; ctx.window_samples_16k];
    let mut errors = 0usize;

    let mut measured_start_wall: Option<Instant> = None;

    for iter_idx in 0..total_iters {
        if iter_idx == ctx.warmup_blocks {
            ram_after_warmup = sample_process_ram_mb();
            measured_start_wall = Some(Instant::now());
        }

        let (t_block_start, t_enc_f0_start, prep_us_opt, audio_16k_ref): (
            Instant,
            Instant,
            Option<u64>,
            &[f32],
        ) = match spec.layer {
            BenchLayer::Pipeline => {
                let blocks_48k = ctx.inputs.blocks_48k.as_ref().ok_or_else(|| {
                    "Отсутствуют 48 кГц блоки для Pipeline benchmark.".to_string()
                })?;
                let block_48k = &blocks_48k[iter_idx % ctx.inputs.unique_blocks];
                let t_bs = Instant::now();
                let mut block_16k = resampler_in.process(block_48k);
                hpf_16k.process_in_place(&mut block_16k);
                let n_new = block_16k.len().min(ctx.window_samples_16k);
                let keep = ctx.window_samples_16k - n_new;
                rolling_16k.copy_within(n_new..ctx.window_samples_16k, 0);
                rolling_16k[keep..].copy_from_slice(&block_16k[..n_new]);
                let t_pe = Instant::now();
                (
                    t_bs,
                    t_pe,
                    Some(elapsed_us(t_bs, t_pe)),
                    rolling_16k.as_slice(),
                )
            }
            BenchLayer::OrtOnly => {
                let t_bs = Instant::now();
                (
                    t_bs,
                    t_bs,
                    None,
                    ctx.inputs.windows_16k[iter_idx].as_slice(),
                )
            }
        };

        let (vec_res, f0_res): (VecRunResult, F0RunResult) = match spec.exec_mode {
            ExecMode::Parallel => {
                let (v_m, _) = vec_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия ContentVec.".to_string())?;
                let (f_m, _) = rmvpe_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия RMVPE.".to_string())?;
                let (vj, fj) = thread::scope(|scope| {
                    let hv = scope.spawn(|| run_contentvec_once(v_m, audio_16k_ref));
                    let hf = scope.spawn(|| {
                        run_rmvpe_once(
                            f_m,
                            &mel,
                            audio_16k_ref,
                            ctx.target_frames,
                            ctx.pitch_semitones,
                        )
                    });
                    (hv.join(), hf.join())
                });
                let vr = match vj {
                    Ok(r) => r,
                    Err(_) => Err("ContentVec thread panic".to_string()),
                };
                let fr = match fj {
                    Ok(r) => r,
                    Err(_) => Err("RMVPE thread panic".to_string()),
                };
                (Some(vr), Some(fr))
            }
            ExecMode::Sequential => {
                let (v_m, _) = vec_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия ContentVec.".to_string())?;
                let (f_m, _) = rmvpe_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия RMVPE.".to_string())?;
                let vr = run_contentvec_once(v_m, audio_16k_ref);
                let fr = run_rmvpe_once(
                    f_m,
                    &mel,
                    audio_16k_ref,
                    ctx.target_frames,
                    ctx.pitch_semitones,
                );
                (Some(vr), Some(fr))
            }
            ExecMode::VecOnly => {
                let (v_m, _) = vec_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия ContentVec.".to_string())?;
                (Some(run_contentvec_once(v_m, audio_16k_ref)), None)
            }
            ExecMode::F0Only => {
                let (f_m, _) = rmvpe_session
                    .as_ref()
                    .ok_or_else(|| "Не загружена сессия RMVPE.".to_string())?;
                (
                    None,
                    Some(run_rmvpe_once(
                        f_m,
                        &mel,
                        audio_16k_ref,
                        ctx.target_frames,
                        ctx.pitch_semitones,
                    )),
                )
            }
        };
        let t_enc_f0_end = Instant::now();

        if iter_idx < ctx.warmup_blocks {
            if let Some(Err(e)) = vec_res {
                return Err(format!("Ошибка ContentVec на прогреве: {e}"));
            }
            if let Some(Err(e)) = f0_res {
                return Err(format!("Ошибка RMVPE на прогреве: {e}"));
            }
            continue;
        }

        let enc_f0_wall_us = elapsed_us(t_enc_f0_start, t_enc_f0_end);
        let features_wall_us = elapsed_us(t_block_start, t_enc_f0_end);

        let vec_ok = match vec_res {
            Some(Ok(v)) => {
                let _ = v.frames_50;
                Some(v.dur_us)
            }
            Some(Err(e)) => {
                errors += 1;
                eprintln!("[{}] Ошибка ContentVec (блок {}): {e}", spec.code, iter_idx);
                None
            }
            None => None,
        };
        let f0_ok = match f0_res {
            Some(Ok(f)) => Some(f),
            Some(Err(e)) => {
                errors += 1;
                eprintln!("[{}] Ошибка RMVPE (блок {}): {e}", spec.code, iter_idx);
                None
            }
            None => None,
        };

        if let Some(p_us) = prep_us_opt {
            prep_us_vec.push(p_us);
            features_wall_us_vec.push(features_wall_us);
        }
        enc_f0_wall_us_vec.push(enc_f0_wall_us);

        if let Some(v_us) = vec_ok {
            vec_us_vec.push(v_us);
        }
        if let Some(f_out) = f0_ok {
            let s = f_out.sample;
            f0_us_vec.push(s.f0_us);
            mel_us_vec.push(s.mel_us);
            lock_us_vec.push(s.lock_wait_us);
            ort_us_vec.push(s.ort_inference_us);
            ext_us_vec.push(s.extraction_us);
            dec_us_vec.push(s.decode_us);
            q_us_vec.push(s.quantize_us);
            captured_pitch.push(f_out.pitch);
            captured_pitchf.push(f_out.pitchf);

            if let Some(v_us) = vec_ok {
                match spec.exec_mode {
                    ExecMode::Parallel => {
                        let max_pair = v_us.max(s.f0_us) as i64;
                        par_overhead_us_vec.push((enc_f0_wall_us as i64) - max_pair);
                    }
                    ExecMode::Sequential => {
                        let sum_pair = (v_us + s.f0_us) as i64;
                        seq_overhead_us_vec.push((enc_f0_wall_us as i64) - sum_pair);
                    }
                    ExecMode::VecOnly | ExecMode::F0Only => {}
                }
            }
        }
    }

    let wall_total_sec = measured_start_wall
        .map(|t| t.elapsed().as_secs_f64())
        .unwrap_or(0.0);
    let ram_after_measured = sample_process_ram_mb();

    let captured_baseline = if !captured_pitch.is_empty() && errors == 0 {
        Some(BaselineF0Data {
            source_experiment: spec.code.clone(),
            wav_sha256: wav_sha256.to_string(),
            window_ms,
            target_frames_100hz: ctx.target_frames,
            measured_blocks: captured_pitch.len(),
            pitch: captured_pitch.clone(),
            pitchf: captured_pitchf.clone(),
        })
    } else {
        None
    };

    let f0_comparison = match (baseline_f0, !captured_pitch.is_empty()) {
        (Some(base), true) if errors == 0 => Some(compare_f0_against_baseline(
            base,
            &captured_pitch,
            &captured_pitchf,
        )?),
        _ => None,
    };

    let f0_substages = if !f0_us_vec.is_empty() {
        Some(F0SubStageStats {
            mel: summarize_us(&mel_us_vec),
            lock_wait: summarize_us(&lock_us_vec),
            ort_inference: summarize_us(&ort_us_vec),
            extraction: summarize_us(&ext_us_vec),
            decode: summarize_us(&dec_us_vec),
            quantize: summarize_us(&q_us_vec),
        })
    } else {
        None
    };

    let vec_allow_spinning =
        format_session_allow_spinning(spec.vec_intra_threads, spec.vec_allow_spinning);
    let rmvpe_allow_spinning =
        format_session_allow_spinning(spec.rmvpe_intra_threads, spec.rmvpe_allow_spinning);
    let allow_spinning = format_combined_allow_spinning(
        vec_allow_spinning.as_deref(),
        rmvpe_allow_spinning.as_deref(),
    );

    let report = ExperimentReport {
        code: spec.code.clone(),
        description: spec.description.clone(),
        layer: spec.layer,
        exec_mode: spec.exec_mode,
        ort_config: OrtConfigRecord {
            vec_intra_op_threads: spec.vec_intra_threads,
            rmvpe_intra_op_threads: spec.rmvpe_intra_threads,
            inter_op_num_threads: 1,
            execution_mode: "default (ORT_SEQUENTIAL / parallel_execution=false)".to_string(),
            graph_optimization: "default (ORT_ENABLE_ALL)".to_string(),
            allow_spinning,
            vec_allow_spinning,
            rmvpe_allow_spinning,
            vec_backend: vec_session.as_ref().map(|(_, b)| b.clone()),
            rmvpe_backend: rmvpe_session.as_ref().map(|(_, b)| b.clone()),
        },
        warmup_blocks: ctx.warmup_blocks,
        measured_blocks: ctx.measured_blocks,
        errors,
        wall_total_sec,
        prep: if prep_us_vec.is_empty() {
            None
        } else {
            Some(summarize_us(&prep_us_vec))
        },
        contentvec: if vec_us_vec.is_empty() {
            None
        } else {
            Some(summarize_us(&vec_us_vec))
        },
        f0: if f0_us_vec.is_empty() {
            None
        } else {
            Some(summarize_us(&f0_us_vec))
        },
        f0_substages,
        enc_f0_wall: summarize_us(&enc_f0_wall_us_vec),
        features_pipeline_wall: if features_wall_us_vec.is_empty() {
            None
        } else {
            Some(summarize_us(&features_wall_us_vec))
        },
        parallel_overhead: if par_overhead_us_vec.is_empty() {
            None
        } else {
            Some(summarize_signed_us(&par_overhead_us_vec))
        },
        seq_overhead: if seq_overhead_us_vec.is_empty() {
            None
        } else {
            Some(summarize_signed_us(&seq_overhead_us_vec))
        },
        ram: ProcessRamReport {
            available: ram_after_measured.is_some(),
            before_warmup: ram_before_warmup,
            after_warmup: ram_after_warmup,
            after_measured: ram_after_measured,
        },
        f0_comparison,
    };

    Ok((report, captured_baseline))
}

fn spec_by_code(code: &str) -> Result<ExperimentSpec, String> {
    let mk = |c: &str,
              layer: BenchLayer,
              exec_mode: ExecMode,
              v: Option<usize>,
              r: Option<usize>,
              desc: &str| ExperimentSpec {
        code: c.to_string(),
        layer,
        exec_mode,
        vec_intra_threads: v,
        rmvpe_intra_threads: r,
        vec_allow_spinning: None,
        rmvpe_allow_spinning: None,
        description: desc.to_string(),
    };
    match code {
        "B" => Ok(mk(
            "B",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(4),
            Some(4),
            "Baseline: ContentVec=4 || RMVPE=4 (Pipeline 48k->16k)",
        )),
        "A" => Ok(mk(
            "A",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(4),
            Some(2),
            "ContentVec=4 || RMVPE=2 (Pipeline 48k->16k)",
        )),
        "C" => Ok(mk(
            "C",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(4),
            Some(6),
            "ContentVec=4 || RMVPE=6 (Pipeline 48k->16k)",
        )),
        "D" => Ok(mk(
            "D",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(4),
            Some(8),
            "ContentVec=4 || RMVPE=8 (Pipeline 48k->16k)",
        )),
        "E" => Ok(mk(
            "E",
            BenchLayer::Pipeline,
            ExecMode::Sequential,
            Some(4),
            Some(4),
            "ContentVec=4 -> RMVPE=4 последовательно (Pipeline 48k->16k)",
        )),
        "E2" => Ok(mk(
            "E2",
            BenchLayer::Pipeline,
            ExecMode::Sequential,
            Some(8),
            Some(8),
            "ContentVec=8 -> RMVPE=8 последовательно (Pipeline 48k->16k)",
        )),
        "B-repeat" => Ok(mk(
            "B-repeat",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(4),
            Some(4),
            "Повтор Baseline для контроля дрейфа (Pipeline 48k->16k)",
        )),
        "S-Vec" => Ok(mk(
            "S-Vec",
            BenchLayer::OrtOnly,
            ExecMode::VecOnly,
            Some(4),
            None,
            "ORT-only: только ContentVec=4 (16k окна)",
        )),
        "S-2" => Ok(mk(
            "S-2",
            BenchLayer::OrtOnly,
            ExecMode::F0Only,
            None,
            Some(2),
            "ORT-only: только RMVPE=2 (16k окна)",
        )),
        "S-4" => Ok(mk(
            "S-4",
            BenchLayer::OrtOnly,
            ExecMode::F0Only,
            None,
            Some(4),
            "ORT-only: только RMVPE=4 (16k окна)",
        )),
        "S-6" => Ok(mk(
            "S-6",
            BenchLayer::OrtOnly,
            ExecMode::F0Only,
            None,
            Some(6),
            "ORT-only: только RMVPE=6 (16k окна)",
        )),
        "S-8" => Ok(mk(
            "S-8",
            BenchLayer::OrtOnly,
            ExecMode::F0Only,
            None,
            Some(8),
            "ORT-only: только RMVPE=8 (16k окна)",
        )),
        "B-ort" => Ok(mk(
            "B-ort",
            BenchLayer::OrtOnly,
            ExecMode::Parallel,
            Some(4),
            Some(4),
            "ORT-only: ContentVec=4 || RMVPE=4 (16k окна)",
        )),
        "E-ort" => Ok(mk(
            "E-ort",
            BenchLayer::OrtOnly,
            ExecMode::Sequential,
            Some(4),
            Some(4),
            "ORT-only: ContentVec=4 -> RMVPE=4 последовательно (16k окна)",
        )),
        "F" => Ok(mk(
            "F",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(6),
            Some(4),
            "ContentVec=6 || RMVPE=4, allow_spinning=Default (Pipeline 48k->16k)",
        )),
        "G" => Ok(mk(
            "G",
            BenchLayer::Pipeline,
            ExecMode::Parallel,
            Some(6),
            Some(3),
            "ContentVec=6 || RMVPE=3, allow_spinning=Default (Pipeline 48k->16k)",
        )),
        "H" => {
            let spec = mk(
                "H",
                BenchLayer::Pipeline,
                ExecMode::Parallel,
                Some(4),
                Some(4),
                "ContentVec=4 || RMVPE=4, allow_spinning=false (Pipeline 48k->16k)",
            );
            Ok(spec.with_spinning(Some(false), Some(false)))
        }
        "I" => {
            let spec = mk(
                "I",
                BenchLayer::Pipeline,
                ExecMode::Parallel,
                Some(6),
                Some(4),
                "ContentVec=6 || RMVPE=4, allow_spinning=false (Pipeline 48k->16k)",
            );
            Ok(spec.with_spinning(Some(false), Some(false)))
        }
        _ => Err(format!(
            "Неизвестный код эксперимента '{code}'. Допустимо: B, A, C, D, E, E2, F, G, H, I, B-repeat, S-Vec, S-2, S-4, S-6, S-8, B-ort, E-ort."
        )),
    }
}

fn build_experiment_plan(args: &CliArgs) -> Result<Vec<ExperimentSpec>, String> {
    if let Some(ref single) = args.single_run {
        return Ok(vec![spec_by_code(single)?]);
    }
    let mut codes: Vec<&str> = Vec::new();
    match args.suite {
        SuiteMode::Pipeline => {
            codes.extend(["B", "A", "C", "D", "E"]);
            if args.include_e2 {
                codes.push("E2");
            }
            codes.push("B-repeat");
        }
        SuiteMode::OrtOnly => {
            codes.extend(["S-Vec", "S-2", "S-4", "S-6", "S-8", "B-ort", "E-ort"]);
        }
        SuiteMode::All => {
            codes.extend(["B", "A", "C", "D", "E"]);
            if args.include_e2 {
                codes.push("E2");
            }
            codes.push("B-repeat");
            codes.extend(["S-Vec", "S-2", "S-4", "S-6", "S-8", "B-ort", "E-ort"]);
        }
        SuiteMode::CpuFinal => {
            codes.extend(["B", "F", "G", "H", "I", "B-repeat"]);
        }
    }
    codes.into_iter().map(spec_by_code).collect()
}

fn print_usage() {
    println!(
        "Использование: f0_ort_bench --wav <PATH> --models-dir <DIR> [ОПЦИИ]\n\
         \n\
         Обязательные:\n\
           --wav <PATH>                 Локальный mono WAV (48 кГц для pipeline/all; 48/16 кГц для ort-only)\n\
           --models-dir <DIR>           Папка с vec-768-layer-12.onnx и rmvpe.onnx\n\
                                        (либо явно --vec-model <PATH> и --rmvpe-model <PATH>)\n\
         \n\
         Опции:\n\
           --suite <all|pipeline|ort-only|cpu-final>  Набор прогонов (по умолчанию: all)\n\
           --run <CODE>                     Один прогон (B, A..E2, F, G, H, I, B-repeat, S-Vec, S-2..S-8, B-ort, E-ort)\n\
           --include-e2                     Добавить E2 (8/8 последовательно) в suite pipeline/all\n\
           --ort-dll <PATH>                 Явный путь к onnxruntime.dll (задаёт ORT_DYLIB_PATH)\n\
           --block-ms <N>                   Длина блока, мс (по умолчанию: 80)\n\
           --extra-context-ms <N>           Контекст слева, мс (по умолчанию: 100)\n\
           --warmup <N>                     Прогревочных блоков (по умолчанию: 20)\n\
           --measured <N>                   Измерительных блоков (по умолчанию: 250)\n\
           --pitch-semitones <N>            Сдвиг тона (по умолчанию: 0)\n\
           --save-baseline-f0 <PATH>        Сохранить эталонный F0 (pitch/pitchf) в JSON\n\
           --compare-baseline-f0 <PATH>     Сравнить F0 текущего прогона с эталонным JSON\n\
           --json-out <PATH>                Сохранить полный JSON-отчёт"
    );
}

fn parse_args() -> Result<Option<CliArgs>, String> {
    let raw: Vec<String> = env::args().skip(1).collect();
    if raw.is_empty() || raw.iter().any(|a| a == "--help" || a == "-h") {
        print_usage();
        return Ok(None);
    }

    let mut wav_path: Option<PathBuf> = None;
    let mut models_dir: Option<PathBuf> = None;
    let mut vec_model_path: Option<PathBuf> = None;
    let mut rmvpe_model_path: Option<PathBuf> = None;
    let mut ort_dll_path: Option<PathBuf> = None;
    let mut suite = SuiteMode::All;
    let mut single_run: Option<String> = None;
    let mut include_e2 = false;
    let mut block_ms = 80u32;
    let mut extra_context_ms = 100u32;
    let mut warmup_blocks = 20usize;
    let mut measured_blocks = 250usize;
    let mut pitch_semitones = 0i32;
    let mut save_baseline_f0: Option<PathBuf> = None;
    let mut compare_baseline_f0: Option<PathBuf> = None;
    let mut json_out: Option<PathBuf> = None;

    let mut i = 0usize;
    while i < raw.len() {
        let flag = raw[i].as_str();
        let next_val = |idx: usize| -> Result<String, String> {
            raw.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("Отсутствует значение для аргумента {flag}"))
        };
        match flag {
            "--wav" => {
                wav_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--models-dir" => {
                models_dir = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--vec-model" => {
                vec_model_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--rmvpe-model" => {
                rmvpe_model_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--ort-dll" => {
                ort_dll_path = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--suite" => {
                let v = next_val(i)?;
                suite = match v.as_str() {
                    "all" => SuiteMode::All,
                    "pipeline" => SuiteMode::Pipeline,
                    "ort-only" => SuiteMode::OrtOnly,
                    "cpu-final" => SuiteMode::CpuFinal,
                    _ => return Err(format!("Недопустимый --suite '{v}'")),
                };
                i += 2;
            }
            "--run" => {
                single_run = Some(next_val(i)?);
                i += 2;
            }
            "--include-e2" => {
                include_e2 = true;
                i += 1;
            }
            "--block-ms" => {
                let v = next_val(i)?;
                block_ms = v
                    .parse()
                    .map_err(|_| format!("Некорректный --block-ms '{v}'"))?;
                i += 2;
            }
            "--extra-context-ms" => {
                let v = next_val(i)?;
                extra_context_ms = v
                    .parse()
                    .map_err(|_| format!("Некорректный --extra-context-ms '{v}'"))?;
                i += 2;
            }
            "--warmup" => {
                let v = next_val(i)?;
                warmup_blocks = v
                    .parse()
                    .map_err(|_| format!("Некорректный --warmup '{v}'"))?;
                i += 2;
            }
            "--measured" => {
                let v = next_val(i)?;
                measured_blocks = v
                    .parse()
                    .map_err(|_| format!("Некорректный --measured '{v}'"))?;
                i += 2;
            }
            "--pitch-semitones" => {
                let v = next_val(i)?;
                pitch_semitones = v
                    .parse()
                    .map_err(|_| format!("Некорректный --pitch-semitones '{v}'"))?;
                i += 2;
            }
            "--save-baseline-f0" => {
                save_baseline_f0 = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--compare-baseline-f0" => {
                compare_baseline_f0 = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            "--json-out" => {
                json_out = Some(PathBuf::from(next_val(i)?));
                i += 2;
            }
            other => return Err(format!("Неизвестный аргумент: {other}")),
        }
    }

    let wav_path = wav_path.ok_or_else(|| "Не указан обязательный аргумент --wav".to_string())?;
    if measured_blocks == 0 {
        return Err("--measured должен быть >= 1".to_string());
    }

    Ok(Some(CliArgs {
        wav_path,
        models_dir,
        vec_model_path,
        rmvpe_model_path,
        ort_dll_path,
        suite,
        single_run,
        include_e2,
        block_ms,
        extra_context_ms,
        warmup_blocks,
        measured_blocks,
        pitch_semitones,
        save_baseline_f0,
        compare_baseline_f0,
        json_out,
    }))
}

fn fmt_opt_stat(s: Option<SummaryStatsMs>) -> String {
    match s {
        Some(v) => format!("{:.2} / {:.2}", v.mean_ms, v.p95_ms),
        None => "—".to_string(),
    }
}

fn fmt_opt_signed(s: Option<SignedSummaryStatsMs>) -> String {
    match s {
        Some(v) => format!("{:+.2} / {:+.2}", v.mean_ms, v.p95_ms),
        None => "—".to_string(),
    }
}

fn print_summary_table(report: &BenchSuiteReport) {
    println!(
        "\n=== Паспорт воспроизводимости ({}) ===",
        report.passport.benchmark_version
    );
    println!("Область охвата : {}", report.passport.scope_note);
    println!(
        "WAV            : {} ({} Гц, {} ch, {} bit, {:.2} с, SHA-256={})",
        report.passport.wav_path,
        report.passport.wav_sample_rate,
        report.passport.wav_channels,
        report.passport.wav_bits_per_sample,
        report.passport.wav_duration_sec,
        report.passport.wav_sha256
    );
    println!(
        "Окно           : block={} мс, extra={} мс -> window={} мс ({} сэмплов @ 16к, mel={}->{} кадров)",
        report.passport.block_ms,
        report.passport.extra_context_ms,
        report.passport.window_ms,
        report.passport.window_samples_16k,
        report.passport.mel_raw_frames,
        report.passport.mel_padded_frames
    );
    println!(
        "Выборка        : warmup={}, measured={}, order={}, active_speech={:.1}%",
        report.passport.warmup_blocks,
        report.passport.measured_blocks,
        report.passport.processing_order,
        report.passport.speech_active_ratio_pct
    );

    println!(
        "\n{:<9} {:<5} {:<7} {:<9} {:>14} {:>14} {:>14} {:>15} {:>14} {:>9}",
        "Code",
        "Layer",
        "Thr",
        "Spin",
        "CV (m/p95)",
        "F0 (m/p95)",
        "EncF0W(m/p95)",
        "FeatPipe(m/p95)",
        "ParOvhd(m/p95)",
        "RAM WS MB"
    );
    println!("{}", "-".repeat(120));

    for e in &report.experiments {
        let layer_s = match e.layer {
            BenchLayer::Pipeline => "pipe",
            BenchLayer::OrtOnly => "ort",
        };
        let v_t = e
            .ort_config
            .vec_intra_op_threads
            .map_or("-".to_string(), |v| v.to_string());
        let r_t = e
            .ort_config
            .rmvpe_intra_op_threads
            .map_or("-".to_string(), |v| v.to_string());
        let th_s = format!("{v_t}/{r_t}");
        let spin_s = format!(
            "{}/{}",
            short_spin_tag(e.ort_config.vec_allow_spinning.as_deref()),
            short_spin_tag(e.ort_config.rmvpe_allow_spinning.as_deref())
        );
        let ram_s = e
            .ram
            .after_measured
            .map_or("—".to_string(), |r| format!("{:.1}", r.working_set_mb));
        println!(
            "{:<9} {:<5} {:<7} {:<9} {:>14} {:>14} {:>14} {:>15} {:>14} {:>9}",
            e.code,
            layer_s,
            th_s,
            spin_s,
            fmt_opt_stat(e.contentvec),
            fmt_opt_stat(e.f0),
            fmt_opt_stat(Some(e.enc_f0_wall)),
            fmt_opt_stat(e.features_pipeline_wall),
            fmt_opt_signed(e.parallel_overhead),
            ram_s
        );
    }

    if let Some(ref d) = report.drift_check {
        println!(
            "\nКонтроль дрейфа ({} vs {}, {}): mean={:+.2}%, p95={:+.2}% -> {}",
            d.baseline_code,
            d.repeat_code,
            d.metric,
            d.mean_diff_pct,
            d.p95_diff_pct,
            if d.within_3pct {
                "OK (<= 3%)"
            } else {
                "ПРЕВЫШЕН ПОРОГ 3% (повторить серию)"
            }
        );
    }
}

fn run_main() -> Result<(), String> {
    let Some(args) = parse_args()? else {
        return Ok(());
    };

    if let Some(ref dll) = args.ort_dll_path {
        if !dll.is_file() {
            return Err(format!("Указанный --ort-dll не найден: {}", dll.display()));
        }
        env::set_var("ORT_DYLIB_PATH", dll);
    }

    let resolve_model = |explicit: &Option<PathBuf>, fname: &str| -> Result<PathBuf, String> {
        if let Some(ref p) = explicit {
            return Ok(p.clone());
        }
        let dir = args
            .models_dir
            .as_ref()
            .ok_or_else(|| format!("Укажите --models-dir или явный путь для {fname}"))?;
        Ok(dir.join(fname))
    };

    let vec_model_path = resolve_model(&args.vec_model_path, "vec-768-layer-12.onnx")?;
    let rmvpe_model_path = resolve_model(&args.rmvpe_model_path, "rmvpe.onnx")?;

    let plan = build_experiment_plan(&args)?;
    let need_pipeline = plan.iter().any(|s| s.layer == BenchLayer::Pipeline);

    let cfg = RvcGlobalConfig {
        block_ms: args.block_ms,
        extra_context_ms: args.extra_context_ms,
        cpu_threads: 8,
        index_nprobe: 4,
        ..RvcGlobalConfig::default()
    };
    let (block_ms, extra_ms, right_pad_ms, sola_fade_ms, sola_search_ms, window_ms) =
        compute_window_params(&cfg);
    let window_samples_16k = (window_ms as usize) * 16;
    let target_frames = (window_samples_16k / 160).max(2);
    let mel_raw_frames = window_samples_16k / 160 + 1;
    let mel_padded_frames = mel_raw_frames.div_ceil(32) * 32;
    let step_samples_48k = 48_000usize * (block_ms as usize) / 1000;
    let step_samples_16k = 16_000usize * (block_ms as usize) / 1000;

    let wav = load_wav_file(&args.wav_path)?;
    let total_iters = args.warmup_blocks + args.measured_blocks;
    let inputs = prepare_inputs(
        &wav,
        need_pipeline,
        window_samples_16k,
        step_samples_48k,
        step_samples_16k,
        total_iters,
    )?;

    let mut active_baseline: Option<BaselineF0Data> = match args.compare_baseline_f0 {
        Some(ref path) => {
            let txt = fs::read_to_string(path)
                .map_err(|e| format!("Не удалось прочитать baseline F0 {}: {e}", path.display()))?;
            let parsed: BaselineF0Data = serde_json::from_str(&txt)
                .map_err(|e| format!("Некорректный JSON baseline F0: {e}"))?;
            if parsed.wav_sha256 != wav.sha256 {
                return Err(format!(
                    "SHA-256 WAV не совпадает с эталоном F0: baseline={}, current={}",
                    parsed.wav_sha256, wav.sha256
                ));
            }
            Some(parsed)
        }
        None => None,
    };

    let ctx = RunContext {
        vec_model_path: &vec_model_path,
        rmvpe_model_path: &rmvpe_model_path,
        inputs: &inputs,
        window_samples_16k,
        target_frames,
        warmup_blocks: args.warmup_blocks,
        measured_blocks: args.measured_blocks,
        pitch_semitones: args.pitch_semitones,
    };

    let mut reports = Vec::with_capacity(plan.len());
    for (idx, spec) in plan.iter().enumerate() {
        println!(
            "[{}/{}] Запуск {}: {} ...",
            idx + 1,
            plan.len(),
            spec.code,
            spec.description
        );
        let (rep, captured) =
            execute_experiment(spec, &ctx, active_baseline.as_ref(), &wav.sha256, window_ms)?;
        if active_baseline.is_none() && (spec.code == "B" || args.save_baseline_f0.is_some()) {
            if let Some(ref bdata) = captured {
                if let Some(ref save_path) = args.save_baseline_f0 {
                    let json = serde_json::to_string(bdata)
                        .map_err(|e| format!("Ошибка сериализации baseline F0: {e}"))?;
                    fs::write(save_path, json)
                        .map_err(|e| format!("Не удалось записать {}: {e}", save_path.display()))?;
                }
                active_baseline = captured;
            }
        }
        reports.push(rep);
    }

    let drift_check = match (
        reports.iter().find(|r| r.code == "B"),
        reports.iter().find(|r| r.code == "B-repeat"),
    ) {
        (Some(b), Some(r)) => Some(evaluate_drift(b, r)),
        _ => None,
    };

    let passport = ReproPassport {
        benchmark_version: BENCH_VERSION.to_string(),
        scope_note: "Воспроизводит только согласованный участок (подготовка входа 48->16 кГц + HPF80 + rolling_16k, ContentVec и RMVPE); не включает VcIndex, Generator, SOLA и WASAPI.".to_string(),
        wav_path: args.wav_path.display().to_string(),
        wav_sha256: wav.sha256,
        wav_file_size_bytes: wav.file_size_bytes,
        wav_sample_rate: wav.sample_rate,
        wav_channels: wav.channels,
        wav_bits_per_sample: wav.bits_per_sample,
        wav_format_tag: wav.format_tag,
        wav_duration_sec: wav.samples.len() as f64 / wav.sample_rate as f64,
        wav_total_samples: wav.samples.len(),
        input_mode: inputs.input_mode,
        block_ms,
        extra_context_ms: extra_ms,
        right_pad_ms,
        sola_fade_ms,
        sola_search_ms,
        window_ms,
        window_samples_16k,
        step_samples_48k,
        step_samples_16k,
        target_frames_100hz: target_frames,
        mel_raw_frames,
        mel_padded_frames,
        unique_blocks_in_wav: inputs.unique_blocks,
        warmup_blocks: args.warmup_blocks,
        measured_blocks: args.measured_blocks,
        processing_order: inputs.processing_order,
        speech_active_ratio_pct: inputs.speech_active_ratio_pct,
        pitch_semitones: args.pitch_semitones,
        thread_priority: "Normal (isolated benchmark)".to_string(),
        vec_model_path: vec_model_path.display().to_string(),
        rmvpe_model_path: rmvpe_model_path.display().to_string(),
        ort_dylib_env: env::var("ORT_DYLIB_PATH").unwrap_or_else(|_| "(auto)".to_string()),
    };

    let suite_report = BenchSuiteReport {
        passport,
        experiments: reports,
        drift_check,
    };

    print_summary_table(&suite_report);

    if let Some(ref json_path) = args.json_out {
        let pretty = serde_json::to_string_pretty(&suite_report)
            .map_err(|e| format!("Ошибка сериализации JSON-отчёта: {e}"))?;
        fs::write(json_path, pretty)
            .map_err(|e| format!("Не удалось записать {}: {e}", json_path.display()))?;
        println!("\nJSON-отчёт сохранён: {}", json_path.display());
    }

    Ok(())
}

fn main() {
    if let Err(err) = run_main() {
        eprintln!("[f0_ort_bench] Ошибка: {err}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pcm16_wav(
        sample_rate: u32,
        channels: u16,
        samples: &[i16],
        with_junk: bool,
    ) -> Vec<u8> {
        let data_bytes_len = (samples.len() * 2) as u32;
        let junk_len = if with_junk { 12u32 } else { 0u32 };
        let riff_size = 4 + 24 + junk_len + 8 + data_bytes_len;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        if with_junk {
            out.extend_from_slice(b"JUNK");
            out.extend_from_slice(&4u32.to_le_bytes());
            out.extend_from_slice(&[0u8; 4]);
        }
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * (channels as u32) * 2;
        out.extend_from_slice(&byte_rate.to_le_bytes());
        let block_align = channels * 2;
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes_len.to_le_bytes());
        for &s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn test_sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn test_wav_parser_handles_junk_and_rejects_stereo() {
        let mono_bytes = make_pcm16_wav(48_000, 1, &[0, 16_384, -16_384, 32_767], true);
        let parsed = parse_wav_bytes(&mono_bytes).expect("valid mono pcm16 wav");
        assert_eq!(parsed.sample_rate, 48_000);
        assert_eq!(parsed.channels, 1);
        assert_eq!(parsed.bits_per_sample, 16);
        assert_eq!(parsed.samples.len(), 4);
        assert!((parsed.samples[1] - 0.5).abs() < 1e-4);
        assert!((parsed.samples[2] + 0.5).abs() < 1e-4);

        let stereo_bytes = make_pcm16_wav(48_000, 2, &[0, 0, 100, 100], false);
        assert!(parse_wav_bytes(&stereo_bytes).is_err());
    }

    #[test]
    fn test_summary_stats_quantiles_and_signed_overhead() {
        let vals: Vec<u64> = (1..=100).map(|x| x * 1_000).collect();
        let s = summarize_us(&vals);
        assert_eq!(s.count, 100);
        assert!((s.mean_ms - 50.5).abs() < 1e-6);
        assert!((s.p50_ms - 50.0).abs() < 1e-6);
        assert!((s.p95_ms - 95.0).abs() < 1e-6);
        assert!((s.p99_ms - 99.0).abs() < 1e-6);
        assert!((s.max_ms - 100.0).abs() < 1e-6);

        let ov = summarize_signed_us(&[-100, 500, 1_500, 2_500]);
        assert_eq!(ov.count, 4);
        assert!((ov.min_ms + 0.1).abs() < 1e-6);
        assert!((ov.mean_ms - 1.1).abs() < 1e-6);
        assert!((ov.max_ms - 2.5).abs() < 1e-6);
    }

    #[test]
    fn test_f0_comparison_distinguishes_micro_fp32_from_significant() {
        let base = BaselineF0Data {
            source_experiment: "B".to_string(),
            wav_sha256: "abc".to_string(),
            window_ms: 240,
            target_frames_100hz: 4,
            measured_blocks: 1,
            pitch: vec![vec![0, 60, 62, 64]],
            pitchf: vec![vec![0.0, 200.0, 220.0, 240.0]],
        };

        let micro_rep = compare_f0_against_baseline(
            &base,
            &[vec![0, 60, 62, 64]],
            &[vec![0.0, 200.01, 220.0, 239.99]],
        )
        .expect("micro comparison");
        assert!(!micro_rep.significant_deviations);
        assert_eq!(micro_rep.vuv_flips_total, 0);
        assert_eq!(micro_rep.exact_pitch_matches, 4);
        assert_eq!(micro_rep.cents_histogram.exact_0, 1);
        assert_eq!(micro_rep.cents_histogram.gt_0_le_0_1, 2);
        assert_eq!(micro_rep.cents_histogram.gt_5, 0);

        let sig_rep = compare_f0_against_baseline(
            &base,
            &[vec![50, 60, 64, 64]],
            &[vec![120.0, 200.0, 230.0, f32::NAN]],
        )
        .expect("significant comparison");
        assert!(sig_rep.significant_deviations);
        assert_eq!(sig_rep.non_finite_count, 1);
        assert_eq!(sig_rep.unvoiced_to_voiced, 1);
        assert_eq!(sig_rep.pitch_diff_ge_2, 2);
        assert_eq!(sig_rep.cents_histogram.gt_5, 1);
    }

    #[test]
    fn test_drift_check_threshold() {
        let mk_rep = |code: &str, mean_ms: f64, p95_ms: f64| ExperimentReport {
            code: code.to_string(),
            description: String::new(),
            layer: BenchLayer::Pipeline,
            exec_mode: ExecMode::Parallel,
            ort_config: OrtConfigRecord {
                vec_intra_op_threads: Some(4),
                rmvpe_intra_op_threads: Some(4),
                inter_op_num_threads: 1,
                execution_mode: String::new(),
                graph_optimization: String::new(),
                allow_spinning: String::new(),
                vec_allow_spinning: None,
                rmvpe_allow_spinning: None,
                vec_backend: None,
                rmvpe_backend: None,
            },
            warmup_blocks: 20,
            measured_blocks: 250,
            errors: 0,
            wall_total_sec: 10.0,
            prep: None,
            contentvec: None,
            f0: None,
            f0_substages: None,
            enc_f0_wall: SummaryStatsMs {
                count: 250,
                mean_ms,
                p50_ms: mean_ms,
                p95_ms,
                p99_ms: p95_ms,
                max_ms: p95_ms,
            },
            features_pipeline_wall: Some(SummaryStatsMs {
                count: 250,
                mean_ms,
                p50_ms: mean_ms,
                p95_ms,
                p99_ms: p95_ms,
                max_ms: p95_ms,
            }),
            parallel_overhead: None,
            seq_overhead: None,
            ram: ProcessRamReport {
                available: false,
                before_warmup: None,
                after_warmup: None,
                after_measured: None,
            },
            f0_comparison: None,
        };

        let ok = evaluate_drift(&mk_rep("B", 50.0, 55.0), &mk_rep("B-repeat", 51.0, 56.0));
        assert!(ok.within_3pct);
        let bad = evaluate_drift(&mk_rep("B", 50.0, 55.0), &mk_rep("B-repeat", 50.5, 58.0));
        assert!(!bad.within_3pct);
    }

    #[test]
    fn test_cpu_final_suite_plan_and_specs() {
        let dummy_args = CliArgs {
            wav_path: PathBuf::from("dummy.wav"),
            models_dir: None,
            vec_model_path: None,
            rmvpe_model_path: None,
            ort_dll_path: None,
            suite: SuiteMode::CpuFinal,
            single_run: None,
            include_e2: false,
            block_ms: 80,
            extra_context_ms: 100,
            warmup_blocks: 20,
            measured_blocks: 250,
            pitch_semitones: 0,
            save_baseline_f0: None,
            compare_baseline_f0: None,
            json_out: None,
        };
        let plan = build_experiment_plan(&dummy_args).expect("cpu-final plan");
        let codes: Vec<&str> = plan.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(codes, vec!["B", "F", "G", "H", "I", "B-repeat"]);

        let f = &plan[1];
        assert_eq!(
            (f.vec_intra_threads, f.rmvpe_intra_threads),
            (Some(6), Some(4))
        );
        assert_eq!((f.vec_allow_spinning, f.rmvpe_allow_spinning), (None, None));
        assert_eq!(
            (f.layer, f.exec_mode),
            (BenchLayer::Pipeline, ExecMode::Parallel)
        );

        let g = &plan[2];
        assert_eq!(
            (g.vec_intra_threads, g.rmvpe_intra_threads),
            (Some(6), Some(3))
        );
        assert_eq!((g.vec_allow_spinning, g.rmvpe_allow_spinning), (None, None));

        let h = &plan[3];
        assert_eq!(
            (h.vec_intra_threads, h.rmvpe_intra_threads),
            (Some(4), Some(4))
        );
        assert_eq!(
            (h.vec_allow_spinning, h.rmvpe_allow_spinning),
            (Some(false), Some(false))
        );

        let i_spec = &plan[4];
        assert_eq!(
            (i_spec.vec_intra_threads, i_spec.rmvpe_intra_threads),
            (Some(6), Some(4))
        );
        assert_eq!(
            (i_spec.vec_allow_spinning, i_spec.rmvpe_allow_spinning),
            (Some(false), Some(false))
        );
    }

    #[test]
    fn test_legacy_1_2_3v_specs_preserved() {
        let legacy_codes = [
            "B", "A", "C", "D", "E", "E2", "B-repeat", "S-Vec", "S-2", "S-4", "S-6", "S-8",
            "B-ort", "E-ort",
        ];
        for code in legacy_codes {
            let spec = spec_by_code(code).expect("legacy spec must remain valid");
            assert_eq!(spec.code, code);
            assert_eq!(spec.vec_allow_spinning, None);
            assert_eq!(spec.rmvpe_allow_spinning, None);
        }
    }

    #[test]
    fn test_allow_spinning_label_formatting() {
        let v_def = format_session_allow_spinning(Some(4), None);
        let r_def = format_session_allow_spinning(Some(4), None);
        assert_eq!(v_def.as_deref(), Some("default (enabled)"));
        assert_eq!(
            format_combined_allow_spinning(v_def.as_deref(), r_def.as_deref()),
            "default (enabled)"
        );
        assert_eq!(short_spin_tag(v_def.as_deref()), "def");

        let v_off = format_session_allow_spinning(Some(6), Some(false));
        let r_off = format_session_allow_spinning(Some(4), Some(false));
        assert_eq!(v_off.as_deref(), Some("false (0)"));
        assert_eq!(r_off.as_deref(), Some("false (0)"));
        assert_eq!(
            format_combined_allow_spinning(v_off.as_deref(), r_off.as_deref()),
            "false (0)"
        );
        assert_eq!(short_spin_tag(v_off.as_deref()), "off");

        let unused = format_session_allow_spinning(None, Some(false));
        assert_eq!(unused, None);
        assert_eq!(short_spin_tag(unused.as_deref()), "-");
    }
}
