use std::f32::consts::PI;

/// Антиалиасинговый ресемплер моно-аудио (окно Ханна + sinc).
/// При 48 кГц -> 16 кГц подавляет высокочастотный шум вентилятора/свист до попадания в ContentVec и RMVPE.
pub fn resample_mono(input: &[f32], in_sr: u32, out_sr: u32) -> Vec<f32> {
    if input.is_empty() || in_sr == 0 || out_sr == 0 {
        return Vec::new();
    }
    if in_sr == out_sr {
        return input.to_vec();
    }

    let out_len = (((input.len() as u64) * (out_sr as u64) + (in_sr as u64 / 2)) / (in_sr as u64))
        .max(1) as usize;
    let ratio = (in_sr as f64) / (out_sr as f64);
    let cutoff = ((out_sr as f64) / (in_sr as f64)).min(1.0);
    let half = (4.0 / cutoff).ceil() as isize;
    let half_plus = (half as f64) + 1.0;
    let n = input.len() as isize;

    let mut out = Vec::with_capacity(out_len);
    for o in 0..out_len {
        let center = (o as f64) * ratio;
        let base = center.floor() as isize;
        let i_start = (base - half).max(0);
        let i_end = (base + half).min(n - 1);

        let mut acc = 0.0f64;
        let mut w_sum = 0.0f64;
        for i in i_start..=i_end {
            let x = (i as f64) - center;
            let sinc = if x.abs() < 1e-6 {
                1.0
            } else {
                let px = std::f64::consts::PI * x * cutoff;
                px.sin() / px
            };
            let win = 0.5 * (1.0 + (std::f64::consts::PI * x / half_plus).cos());
            let w = sinc * win;
            acc += (input[i as usize] as f64) * w;
            w_sum += w;
        }
        out.push(if w_sum > 1e-8 { (acc / w_sum) as f32 } else { 0.0 });
    }
    out
}

/// Потоковый антиалиасинговый ресемплер с сохранением истории между блоками.
/// Исключает разрывы и ступеньки на границах 120-мс чанков перед ContentVec и RMVPE.
pub struct StreamingResampler {
    in_sr: u32,
    out_sr: u32,
    half: usize,
    buf: Vec<f32>,
    next_center: f64,
}

impl StreamingResampler {
    pub fn new(in_sr: u32, out_sr: u32) -> Self {
        let cutoff = if in_sr > 0 && out_sr > 0 {
            ((out_sr as f64) / (in_sr as f64)).min(1.0)
        } else {
            1.0
        };
        let half = (4.0 / cutoff).ceil() as usize;
        Self {
            in_sr,
            out_sr,
            half,
            buf: vec![0.0f32; half],
            next_center: half as f64,
        }
    }

    pub fn reset(&mut self) {
        self.buf.clear();
        self.buf.resize(self.half, 0.0);
        self.next_center = self.half as f64;
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if input.is_empty() || self.in_sr == 0 || self.out_sr == 0 {
            return Vec::new();
        }
        if self.in_sr == self.out_sr {
            return input.to_vec();
        }

        self.buf.extend_from_slice(input);
        let ratio = (self.in_sr as f64) / (self.out_sr as f64);
        let cutoff = ((self.out_sr as f64) / (self.in_sr as f64)).min(1.0);
        let half = self.half as isize;
        let half_plus = (half as f64) + 1.0;
        let limit = self.buf.len().saturating_sub(self.half) as f64;

        let mut out = Vec::with_capacity((input.len() * self.out_sr as usize) / self.in_sr as usize + 2);
        while self.next_center < limit {
            let center = self.next_center;
            let base = center.floor() as isize;
            let i_start = (base - half).max(0);
            let i_end = (base + half).min(self.buf.len() as isize - 1);

            let mut acc = 0.0f64;
            let mut w_sum = 0.0f64;
            for i in i_start..=i_end {
                let x = (i as f64) - center;
                let sinc = if x.abs() < 1e-6 {
                    1.0
                } else {
                    let px = std::f64::consts::PI * x * cutoff;
                    px.sin() / px
                };
                let win = 0.5 * (1.0 + (std::f64::consts::PI * x / half_plus).cos());
                let w = sinc * win;
                acc += (self.buf[i as usize] as f64) * w;
                w_sum += w;
            }
            out.push(if w_sum > 1e-8 { (acc / w_sum) as f32 } else { 0.0 });
            self.next_center += ratio;
        }

        let consume = (self.next_center.floor() as usize).saturating_sub(self.half);
        if consume > 0 && consume <= self.buf.len() {
            self.buf.drain(..consume);
            self.next_center -= consume as f64;
        }
        out
    }
}

/// Лёгкий ФВЧ 1-го порядка (~80 Гц @ 16 кГц): убирает постоянное смещение (DC)
/// и низкочастотный гул системника/стола до анализа F0 и ContentVec.
pub struct HighPass80Hz {
    alpha: f32,
    prev_x: f32,
    prev_y: f32,
}

impl HighPass80Hz {
    pub fn new(sample_rate: u32) -> Self {
        let sr = sample_rate.max(8_000) as f32;
        let rc = 1.0 / (2.0 * PI * 80.0);
        let dt = 1.0 / sr;
        let alpha = rc / (rc + dt);
        Self {
            alpha,
            prev_x: 0.0,
            prev_y: 0.0,
        }
    }

    pub fn process_in_place(&mut self, buf: &mut [f32]) {
        let a = self.alpha;
        let mut px = self.prev_x;
        let mut py = self.prev_y;
        for s in buf.iter_mut() {
            let x = *s;
            let y = a * (py + x - px);
            px = x;
            py = y;
            *s = y;
        }
        self.prev_x = px;
        self.prev_y = py;
    }

    pub fn reset(&mut self) {
        self.prev_x = 0.0;
        self.prev_y = 0.0;
    }
}

/// Фазово-синхронный склейщик блоков SOLA (Normalized Cross-Correlation + окно Ханна).
/// Устойчив к росту громкости в начале слога и покрывает полный период основного тона
/// даже для низких мужских голосов (80 Гц = 12.5 мс при `search_len >= 16 мс`).
pub struct SolaStitcher {
    block_len: usize,
    fade_len: usize,
    search_len: usize,
    prev_tail: Vec<f32>,
    has_prev: bool,
    fade_in: Vec<f32>,
    fade_out: Vec<f32>,
}

impl SolaStitcher {
    pub fn new(block_len: usize, fade_len: usize, search_len: usize) -> Self {
        let fade_len = fade_len.max(16).min(block_len);
        let mut fade_in = Vec::with_capacity(fade_len);
        let mut fade_out = Vec::with_capacity(fade_len);
        for i in 0..fade_len {
            let t = (i as f32) / (fade_len as f32);
            let w_in = 0.5 * (1.0 - (PI * t).cos());
            fade_in.push(w_in);
            fade_out.push(1.0 - w_in);
        }
        Self {
            block_len,
            fade_len,
            search_len,
            prev_tail: vec![0.0f32; fade_len],
            has_prev: false,
            fade_in,
            fade_out,
        }
    }

    #[inline]
    pub fn required_candidate_len(&self) -> usize {
        self.block_len + self.fade_len + self.search_len
    }

    pub fn reset(&mut self) {
        self.prev_tail.fill(0.0);
        self.has_prev = false;
    }

    /// Плавный уход в тишину (кроссфейд хвоста прошлого блока в 0 без щелчка).
    pub fn stitch_silence(&mut self) -> Vec<f32> {
        let mut out = vec![0.0f32; self.block_len];
        if self.has_prev {
            for i in 0..self.fade_len {
                out[i] = self.prev_tail[i] * self.fade_out[i];
            }
            self.prev_tail.fill(0.0);
            self.has_prev = false;
        }
        out
    }

    /// Склеивает очередной блок `candidate` (длиной >= `required_candidate_len()`).
    pub fn stitch(&mut self, candidate: &[f32]) -> Vec<f32> {
        let req = self.required_candidate_len();
        if candidate.len() < req {
            let mut padded = vec![0.0f32; req];
            let offset = req - candidate.len();
            padded[offset..].copy_from_slice(candidate);
            return self.stitch(&padded);
        }

        let center = self.search_len / 2;
        if !self.has_prev {
            let best_off = center;
            let mut out = candidate[best_off..best_off + self.block_len].to_vec();
            for i in 0..self.fade_len {
                out[i] *= self.fade_in[i];
            }
            let tail_start = best_off + self.block_len;
            self.prev_tail
                .copy_from_slice(&candidate[tail_start..tail_start + self.fade_len]);
            self.has_prev = true;
            return out;
        }

        let tail_energy: f64 = self.prev_tail.iter().map(|&v| (v as f64) * (v as f64)).sum();
        let mut best_off = center;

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

            for d in 0..=self.search_len {
                let seg = &candidate[d..d + self.fade_len];
                let mut dot = 0.0f64;
                for i in 0..self.fade_len {
                    dot += (self.prev_tail[i] as f64) * (seg[i] as f64);
                }
                let seg_energy = (prefix_sq[d + self.fade_len] - prefix_sq[d]).max(1e-8);
                let ncc = dot / (tail_energy * seg_energy).sqrt();

                // Лёгкое предпочтение центра среди равнозначных периодов, чтобы курсор не упирался в края
                let dist = ((d as f64) - (center as f64)) / center_f;
                let score = ncc - 0.015 * dist * dist;
                if score > best_score {
                    best_score = score;
                    best_off = d;
                }
            }
        }

        let mut out = candidate[best_off..best_off + self.block_len].to_vec();
        for i in 0..self.fade_len {
            out[i] = self.prev_tail[i] * self.fade_out[i] + out[i] * self.fade_in[i];
        }
        let tail_start = best_off + self.block_len;
        self.prev_tail
            .copy_from_slice(&candidate[tail_start..tail_start + self.fade_len]);

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resample_48k_to_16k_length_and_dc() {
        let input = vec![0.75f32; 4_800];
        let out = resample_mono(&input, 48_000, 16_000);
        assert_eq!(out.len(), 1_600);
        for &s in &out {
            assert!((s - 0.75).abs() < 1e-4);
        }
    }

    #[test]
    fn test_streaming_resampler_is_seamless_across_chunks() {
        let total = 4800 * 3;
        let input: Vec<f32> = (0..total)
            .map(|i| 0.5 * (2.0 * PI * 220.0 * (i as f32) / 48_000.0).sin())
            .collect();
        let mut sr = StreamingResampler::new(48_000, 16_000);
        let mut streamed = Vec::new();
        for chunk in input.chunks(1920) {
            streamed.extend(sr.process(chunk));
        }
        let oneshot = resample_mono(&input, 48_000, 16_000);
        let n = streamed.len().min(oneshot.len());
        for i in 16..(n - 16) {
            assert!((streamed[i] - oneshot[i]).abs() < 1e-4, "mismatch at {i}");
        }
    }

    #[test]
    fn test_sola_stitch_is_click_free() {
        let sr = 48_000.0f32;
        let block = 4_800;
        let fade = 1_152;
        let search = 768;
        let mut sola = SolaStitcher::new(block, fade, search);
        let req = sola.required_candidate_len();

        let make_wave = |phase_offset: f32| -> Vec<f32> {
            (0..req)
                .map(|i| 0.4 * (2.0 * PI * 90.0 * (i as f32) / sr + phase_offset).sin())
                .collect()
        };

        let mut all = Vec::new();
        all.extend(sola.stitch(&make_wave(0.0)));
        all.extend(sola.stitch(&make_wave(1.7)));
        all.extend(sola.stitch(&make_wave(4.1)));
        all.extend(sola.stitch_silence());

        let max_jump = all
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_jump < 0.03, "Unexpected click: max_jump={}", max_jump);
    }
}
