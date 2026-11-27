use std::f32::consts::PI;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

pub const RMVPE_SR: u32 = 16_000;
pub const RMVPE_N_FFT: usize = 1024;
pub const RMVPE_HOP: usize = 160;
pub const RMVPE_N_MELS: usize = 128;
pub const RMVPE_N_BINS: usize = 360;

/// Предвычисленный экстрактор 128-полосной HTK мел-спектрограммы для `rmvpe.onnx`.
pub struct RmvpeMelExtractor {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    mel_basis: Vec<f32>, // [128, 513] row-major
    cents_mapping: [f32; RMVPE_N_BINS],
}

impl RmvpeMelExtractor {
    pub fn new() -> Self {
        let mut planner = FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(RMVPE_N_FFT);

        // Периодическое окно Ханна (идентично torch.hann_window(1024)).
        let window: Vec<f32> = (0..RMVPE_N_FFT)
            .map(|n| 0.5 * (1.0 - (2.0 * PI * n as f32 / RMVPE_N_FFT as f32).cos()))
            .collect();

        let mel_basis = build_htk_mel_basis(
            RMVPE_SR as f32,
            RMVPE_N_FFT,
            RMVPE_N_MELS,
            30.0,
            8000.0,
        );

        let mut cents_mapping = [0.0f32; RMVPE_N_BINS];
        for (i, slot) in cents_mapping.iter_mut().enumerate() {
            *slot = 20.0 * (i as f32) + 1_997.379_4;
        }

        Self {
            fft,
            window,
            mel_basis,
            cents_mapping,
        }
    }

    /// Считает log-mel спектрограмму `[1, 128, padded_frames]` с дополнением оси времени
    /// до кратности 32 (обязательное требование U-Net внутри `rmvpe.onnx`).
    /// Возвращает `(mel_tensor_data, raw_frames, padded_frames)`.
    pub fn compute_mel(&self, audio_16k: &[f32]) -> (Vec<f32>, usize, usize) {
        let pad = RMVPE_N_FFT / 2;
        let n = audio_16k.len();
        if n == 0 {
            return (vec![1e-5f32.ln(); RMVPE_N_MELS * 32], 1, 32);
        }

        // Reflect-padding на 512 сэмплов с каждой стороны (как torch.stft(center=True)).
        let mut padded = vec![0.0f32; n + 2 * pad];
        padded[pad..pad + n].copy_from_slice(audio_16k);
        for i in 0..pad {
            let left_src = (pad - i).min(n.saturating_sub(1));
            padded[i] = audio_16k[left_src];
            let right_off = i + 1;
            let right_src = n.saturating_sub(1 + right_off.min(n.saturating_sub(1)));
            padded[pad + n + i] = audio_16k[right_src];
        }

        let raw_frames = n / RMVPE_HOP + 1;
        let padded_frames = raw_frames.div_ceil(32) * 32;
        let n_freqs = RMVPE_N_FFT / 2 + 1;

        let mut mel_out = vec![1e-5f32.ln(); RMVPE_N_MELS * padded_frames];
        let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); RMVPE_N_FFT];
        let mut mag = vec![0.0f32; n_freqs];

        for t in 0..raw_frames {
            let start = t * RMVPE_HOP;
            for i in 0..RMVPE_N_FFT {
                let sample = padded.get(start + i).copied().unwrap_or(0.0);
                fft_buf[i] = Complex::new(sample * self.window[i], 0.0);
            }
            self.fft.process(&mut fft_buf);

            for k in 0..n_freqs {
                let c = fft_buf[k];
                mag[k] = (c.re * c.re + c.im * c.im + 1e-9).sqrt();
            }

            for m in 0..RMVPE_N_MELS {
                let row = &self.mel_basis[m * n_freqs..(m + 1) * n_freqs];
                let mut acc = 0.0f32;
                for k in 0..n_freqs {
                    acc += row[k] * mag[k];
                }
                mel_out[m * padded_frames + t] = acc.max(1e-5).ln();
            }
        }

        // Повторяем последний кадр для дополнения до кратности 32.
        if padded_frames > raw_frames && raw_frames > 0 {
            let last = raw_frames - 1;
            for m in 0..RMVPE_N_MELS {
                let v = mel_out[m * padded_frames + last];
                for t in raw_frames..padded_frames {
                    mel_out[m * padded_frames + t] = v;
                }
            }
        }

        (mel_out, raw_frames, padded_frames)
    }

    /// Декодирует выход `rmvpe.onnx` `[1, padded_frames, 360]` в массив F0 (Гц) длины `target_frames`.
    pub fn decode_f0(&self, hidden: &[f32], target_frames: usize, threshold: f32) -> Vec<f32> {
        let mut f0 = vec![0.0f32; target_frames];
        let avail_frames = hidden.len() / RMVPE_N_BINS;

        for (t, f0_slot) in f0.iter_mut().enumerate() {
            let src_t = t.min(avail_frames.saturating_sub(1));
            let row = &hidden[src_t * RMVPE_N_BINS..(src_t + 1) * RMVPE_N_BINS];

            let mut best_idx = 0usize;
            let mut best_val = row[0];
            for (i, &v) in row.iter().enumerate().skip(1) {
                if v > best_val {
                    best_val = v;
                    best_idx = i;
                }
            }

            if best_val <= threshold {
                *f0_slot = 0.0;
                continue;
            }

            let lo = best_idx.saturating_sub(4);
            let hi = (best_idx + 4).min(RMVPE_N_BINS - 1);
            let mut prod = 0.0f32;
            let mut sum = 0.0f32;
            for i in lo..=hi {
                let w = row[i];
                prod += w * self.cents_mapping[i];
                sum += w;
            }

            if sum > 1e-8 {
                let cent = prod / sum;
                *f0_slot = 10.0 * 2.0f32.powf(cent / 1200.0);
            }
        }
        f0
    }
}

impl Default for RmvpeMelExtractor {
    fn default() -> Self {
        Self::new()
    }
}

/// Запасной сверхбыстрый детектор F0 на чистом Rust (YIN), если `rmvpe.onnx` отключён.
pub fn estimate_f0_yin(audio_16k: &[f32], target_frames: usize) -> Vec<f32> {
    let win = 640usize;
    let hop = RMVPE_HOP;
    let min_tau = 16usize; // ~1000 Гц
    let max_tau = 320usize; // ~50 Гц
    let mut f0 = vec![0.0f32; target_frames];
    let mut diff = vec![0.0f32; max_tau + 1];
    let mut cmnd = vec![0.0f32; max_tau + 1];

    for (t, f0_slot) in f0.iter_mut().enumerate() {
        let center = t * hop;
        let start = center.saturating_sub(win / 2);
        if start + win > audio_16k.len() {
            continue;
        }
        let frame = &audio_16k[start..start + win];
        let energy: f32 = frame.iter().map(|&x| x * x).sum::<f32>() / (win as f32);
        if energy < 1e-5 {
            continue;
        }

        diff.fill(0.0);
        let half = win - max_tau;
        for tau in 1..=max_tau {
            let mut s = 0.0f32;
            for i in 0..half {
                let d = frame[i] - frame[i + tau];
                s += d * d;
            }
            diff[tau] = s;
        }

        cmnd[0] = 1.0;
        let mut running = 0.0f32;
        for tau in 1..=max_tau {
            running += diff[tau];
            cmnd[tau] = if running > 1e-9 {
                diff[tau] * (tau as f32) / running
            } else {
                1.0
            };
        }

        let mut tau_found = None;
        for tau in min_tau..max_tau {
            if cmnd[tau] < 0.15 {
                let mut best = tau;
                while best + 1 < max_tau && cmnd[best + 1] < cmnd[best] {
                    best += 1;
                }
                tau_found = Some(best);
                break;
            }
        }

        if let Some(tau) = tau_found {
            let freq = (RMVPE_SR as f32) / (tau as f32);
            if (50.0..=1100.0).contains(&freq) {
                *f0_slot = freq;
            }
        }
    }
    f0
}

/// Применяет сдвиг тона `pitch_semitones` и квантует F0 в грубый индекс `1..=255` (стандарт RVC).
pub fn shift_and_quantize_f0(f0_hz: &[f32], pitch_semitones: i32) -> (Vec<i64>, Vec<f32>) {
    let f0_min = 50.0f32;
    let f0_max = 1100.0f32;
    let f0_mel_min = 1127.0 * (1.0 + f0_min / 700.0).ln();
    let f0_mel_max = 1127.0 * (1.0 + f0_max / 700.0).ln();
    let shift = 2.0f32.powf(pitch_semitones as f32 / 12.0);

    let mut pitch = Vec::with_capacity(f0_hz.len());
    let mut pitchf = Vec::with_capacity(f0_hz.len());

    for &raw in f0_hz {
        let shifted = if raw > 0.0 { raw * shift } else { 0.0 };
        pitchf.push(shifted);

        if shifted <= 0.0 {
            pitch.push(1);
        } else {
            let mel = 1127.0 * (1.0 + shifted / 700.0).ln();
            let norm = (mel - f0_mel_min) * 254.0 / (f0_mel_max - f0_mel_min) + 1.0;
            let quantized = norm.round().clamp(1.0, 255.0) as i64;
            pitch.push(quantized);
        }
    }

    (pitch, pitchf)
}

fn hz_to_mel_htk(f: f32) -> f32 {
    2595.0 * (1.0 + f / 700.0).log10()
}

fn mel_to_hz_htk(m: f32) -> f32 {
    700.0 * (10.0f32.powf(m / 2595.0) - 1.0)
}

fn build_htk_mel_basis(
    sr: f32,
    n_fft: usize,
    n_mels: usize,
    fmin: f32,
    fmax: f32,
) -> Vec<f32> {
    let n_freqs = n_fft / 2 + 1;
    let mel_min = hz_to_mel_htk(fmin);
    let mel_max = hz_to_mel_htk(fmax);

    let mut mel_f = Vec::with_capacity(n_mels + 2);
    for i in 0..(n_mels + 2) {
        let m = mel_min + (mel_max - mel_min) * (i as f32) / ((n_mels + 1) as f32);
        mel_f.push(mel_to_hz_htk(m));
    }

    let mut basis = vec![0.0f32; n_mels * n_freqs];
    for m in 0..n_mels {
        let f_left = mel_f[m];
        let f_center = mel_f[m + 1];
        let f_right = mel_f[m + 2];
        let enorm = 2.0 / (f_right - f_left);

        for k in 0..n_freqs {
            let freq = (sr * 0.5) * (k as f32) / ((n_freqs - 1) as f32);
            let lower = (freq - f_left) / (f_center - f_left);
            let upper = (f_right - freq) / (f_right - f_center);
            let w = lower.min(upper).max(0.0) * enorm;
            basis[m * n_freqs + k] = w;
        }
    }
    basis
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_mel_padding_multiple_of_32() {
        let ext = RmvpeMelExtractor::new();
        let audio = vec![0.1f32; 10_880]; // 680 ms @ 16kHz
        let (mel, raw, padded) = ext.compute_mel(&audio);
        assert_eq!(raw, 69);
        assert_eq!(padded % 32, 0);
        assert_eq!(mel.len(), RMVPE_N_MELS * padded);
        assert!(mel.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_yin_detects_220hz_sine() {
        let n = 4800;
        let audio: Vec<f32> = (0..n)
            .map(|i| (2.0 * PI * 220.0 * (i as f32) / 16000.0).sin() * 0.5)
            .collect();
        let f0 = estimate_f0_yin(&audio, 30);
        let mid = f0[15];
        assert!((mid - 220.0).abs() < 6.0, "expected ~220Hz, got {}", mid);
    }

    #[test]
    fn test_shift_and_quantize() {
        let (p, pf) = shift_and_quantize_f0(&[0.0, 220.0], 12);
        assert_eq!(p[0], 1);
        assert_eq!(pf[0], 0.0);
        assert!((pf[1] - 440.0).abs() < 0.1);
        assert!(p[1] > 100 && p[1] < 160);
    }
}
