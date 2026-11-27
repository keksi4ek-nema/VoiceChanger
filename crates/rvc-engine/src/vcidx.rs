use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::thread;

const VCIX_MAGIC: &[u8; 4] = b"VCIX";
const VCIX_VERSION: u32 = 1;
const DTYPE_F16: u32 = 1;

static F16_LUT: OnceLock<Box<[f32; 65536]>> = OnceLock::new();

#[inline]
fn f16_lut() -> &'static [f32; 65536] {
    F16_LUT.get_or_init(|| {
        let mut table = Box::new([0.0f32; 65536]);
        for bits in 0..65536u32 {
            table[bits as usize] = decode_f16_bits(bits as u16);
        }
        table
    })
}

fn decode_f16_bits(bits: u16) -> f32 {
    let sign = ((bits >> 15) & 1) as u32;
    let exp = ((bits >> 10) & 0x1F) as i32;
    let mant = (bits & 0x3FF) as u32;

    let f32_bits = if exp == 0 {
        if mant == 0 {
            sign << 31
        } else {
            let mut m = mant;
            let mut e = -14i32;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x3FF;
            let f_exp = ((e + 127) as u32) << 23;
            (sign << 31) | f_exp | (m << 13)
        }
    } else if exp == 31 {
        (sign << 31) | (0xFF << 23) | (mant << 13)
    } else {
        let f_exp = ((exp - 15 + 127) as u32) << 23;
        (sign << 31) | f_exp | (mant << 13)
    };
    f32::from_bits(f32_bits)
}

/// Нативный многопоточный индекс векторов голоса `.vcidx` (IVF CSR + float16).
pub struct VcIndex {
    dim: usize,
    n_vectors: usize,
    n_clusters: usize,
    centroids: Vec<f32>,
    offsets: Vec<u32>,
    vectors_f16: Vec<u16>,
}

impl VcIndex {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, String> {
        let path = path.as_ref();
        let mut file = File::open(path)
            .map_err(|e| format!("Не удалось открыть индекс {}: {}", path.display(), e))?;

        let mut header = [0u8; 32];
        file.read_exact(&mut header)
            .map_err(|e| format!("Повреждён заголовок {}: {}", path.display(), e))?;

        if &header[0..4] != VCIX_MAGIC {
            return Err(format!("Неверная сигнатура .vcidx в {}", path.display()));
        }
        let version = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let dim = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
        let n_vectors = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        let n_clusters = u32::from_le_bytes(header[16..20].try_into().unwrap()) as usize;
        let dtype = u32::from_le_bytes(header[20..24].try_into().unwrap());

        if version != VCIX_VERSION || dtype != DTYPE_F16 || dim == 0 || n_vectors == 0 {
            return Err(format!(
                "Неподдерживаемые параметры .vcidx: ver={}, dtype={}, dim={}, n={}",
                version, dtype, dim, n_vectors
            ));
        }

        // Защита от повреждённых или подменённых файлов: заголовок не должен требовать больше данных,
        // чем реально лежит в файле (иначе — гигантское выделение памяти и аварийное закрытие программы).
        const MAX_DIM: usize = 4096;
        const MAX_CLUSTERS: usize = 65_536;
        if dim > MAX_DIM || n_clusters > MAX_CLUSTERS {
            return Err(format!(
                "Недопустимые размеры .vcidx в {}: dim={}, clusters={}",
                path.display(),
                dim,
                n_clusters
            ));
        }
        let file_len = file
            .metadata()
            .map(|m| m.len())
            .map_err(|e| format!("Не удалось определить размер {}: {}", path.display(), e))?;
        let mut expected_len: u64 = 32;
        if n_clusters > 0 {
            expected_len += (n_clusters as u64) * (dim as u64) * 4 + ((n_clusters as u64) + 1) * 4;
        }
        expected_len += (n_vectors as u64) * (dim as u64) * 2;
        if expected_len > file_len {
            return Err(format!(
                "Файл .vcidx обрезан или повреждён ({}): ожидается {} байт, найдено {}",
                path.display(),
                expected_len,
                file_len
            ));
        }

        let mut centroids = Vec::new();
        let mut offsets = Vec::new();
        if n_clusters > 0 {
            let mut c_bytes = vec![0u8; n_clusters * dim * 4];
            file.read_exact(&mut c_bytes)
                .map_err(|e| format!("Ошибка чтения центроидов {}: {}", path.display(), e))?;
            centroids = c_bytes
                .as_chunks::<4>().0.iter()
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();

            let mut o_bytes = vec![0u8; (n_clusters + 1) * 4];
            file.read_exact(&mut o_bytes)
                .map_err(|e| format!("Ошибка чтения смещений {}: {}", path.display(), e))?;
            offsets = o_bytes
                .as_chunks::<4>().0.iter()
                .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            // Таблица смещений кластеров обязана быть неубывающей и не выходить за число векторов,
            // иначе поиск соседей упадёт с паникой в рабочем потоке нейросети.
            if offsets.windows(2).any(|w| w[0] > w[1])
                || offsets.last().copied().unwrap_or(0) as usize > n_vectors
            {
                return Err(format!("Повреждена таблица кластеров в {}", path.display()));
            }
        }

        let mut v_bytes = vec![0u8; n_vectors * dim * 2];
        file.read_exact(&mut v_bytes)
            .map_err(|e| format!("Ошибка чтения векторов {}: {}", path.display(), e))?;
        let vectors_f16: Vec<u16> = v_bytes
            .as_chunks::<2>().0.iter()
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();

        let _ = f16_lut();

        Ok(Self {
            dim,
            n_vectors,
            n_clusters,
            centroids,
            offsets,
            vectors_f16,
        })
    }

    pub fn dim(&self) -> usize {
        self.dim
    }

    pub fn n_vectors(&self) -> usize {
        self.n_vectors
    }

    pub fn n_clusters(&self) -> usize {
        self.n_clusters
    }

    /// Многопоточный поиск `k = 8` ближайших соседей для `feats` (`[frames, dim]`).
    pub fn blend_features(
        &self,
        feats: &[f32],
        frames: usize,
        index_rate: f32,
        nprobe: usize,
        threads: usize,
    ) -> Vec<f32> {
        let rate = index_rate.clamp(0.0, 1.0);
        if rate <= 1e-4 || frames == 0 || feats.len() < frames * self.dim {
            return feats.to_vec();
        }

        let dim = self.dim;
        let lut = f16_lut();
        let probe_count = nprobe.clamp(1, self.n_clusters.max(1));
        let worker_count = threads.clamp(1, 16).min(frames);

        let mut out = vec![0.0f32; frames * dim];
        if worker_count <= 1 {
            self.blend_range(feats, &mut out, 0..frames, rate, probe_count, lut);
            return out;
        }

        let frames_per_worker = frames.div_ceil(worker_count);
        thread::scope(|scope| {
            let mut remaining = out.as_mut_slice();
            let mut start_frame = 0usize;
            while start_frame < frames {
                let take_frames = frames_per_worker.min(frames - start_frame);
                let (chunk_out, rest) = remaining.split_at_mut(take_frames * dim);
                remaining = rest;
                let s_f = start_frame;
                scope.spawn(move || {
                    self.blend_range(feats, chunk_out, s_f..s_f + take_frames, rate, probe_count, lut);
                });
                start_frame += take_frames;
            }
        });

        out
    }

    fn blend_range(
        &self,
        feats: &[f32],
        out_chunk: &mut [f32],
        frame_range: std::ops::Range<usize>,
        rate: f32,
        probe_count: usize,
        lut: &[f32; 65536],
    ) {
        const K: usize = 8;
        let start_frame = frame_range.start;
        let count = frame_range.len();
        let dim = self.dim;
        let inv_rate = 1.0 - rate;

        let mut cluster_scores: Vec<(f32, usize)> = Vec::with_capacity(self.n_clusters);
        let mut top_k: [(f32, usize); K] = [(f32::INFINITY, 0); K];
        let mut blended_vec = vec![0.0f32; dim];

        for local_t in 0..count {
            let t = start_frame + local_t;
            let query = &feats[t * dim..(t + 1) * dim];
            top_k.fill((f32::INFINITY, 0));
            let mut worst_pos = 0usize;
            let mut worst_dist = f32::INFINITY;

            if self.n_clusters > 0 {
                cluster_scores.clear();
                for c in 0..self.n_clusters {
                    let cent = &self.centroids[c * dim..(c + 1) * dim];
                    let d = l2_sq_f32(query, cent);
                    cluster_scores.push((d, c));
                }
                if probe_count < cluster_scores.len() {
                    cluster_scores.select_nth_unstable_by(probe_count, |a, b| {
                        a.0.total_cmp(&b.0)
                    });
                }

                for &(_, c) in cluster_scores.iter().take(probe_count) {
                    let start = self.offsets[c] as usize;
                    let end = self.offsets[c + 1] as usize;
                    for vec_idx in start..end {
                        let cand = &self.vectors_f16[vec_idx * dim..(vec_idx + 1) * dim];
                        let d = l2_sq_f16(query, cand, lut, worst_dist);
                        if d < worst_dist {
                            top_k[worst_pos] = (d, vec_idx);
                            let mut new_worst_pos = 0;
                            let mut new_worst_dist = top_k[0].0;
                            for (j, &(dist, _)) in top_k.iter().enumerate().skip(1) {
                                if dist > new_worst_dist {
                                    new_worst_dist = dist;
                                    new_worst_pos = j;
                                }
                            }
                            worst_pos = new_worst_pos;
                            worst_dist = new_worst_dist;
                        }
                    }
                }
            } else {
                for vec_idx in 0..self.n_vectors {
                    let cand = &self.vectors_f16[vec_idx * dim..(vec_idx + 1) * dim];
                    let d = l2_sq_f16(query, cand, lut, worst_dist);
                    if d < worst_dist {
                        top_k[worst_pos] = (d, vec_idx);
                        let mut new_worst_pos = 0;
                        let mut new_worst_dist = top_k[0].0;
                        for (j, &(dist, _)) in top_k.iter().enumerate().skip(1) {
                            if dist > new_worst_dist {
                                new_worst_dist = dist;
                                new_worst_pos = j;
                            }
                        }
                        worst_pos = new_worst_pos;
                        worst_dist = new_worst_dist;
                    }
                }
            }

            let mut weights = [0.0f32; K];
            let mut weight_sum = 0.0f32;
            for j in 0..K {
                if top_k[j].0.is_finite() {
                    let inv = 1.0 / (top_k[j].0 + 1e-6);
                    let w = inv * inv;
                    weights[j] = w;
                    weight_sum += w;
                }
            }

            let dst = &mut out_chunk[local_t * dim..(local_t + 1) * dim];
            if weight_sum <= 0.0 {
                dst.copy_from_slice(query);
                continue;
            }

            blended_vec.fill(0.0);
            let inv_w_sum = 1.0 / weight_sum;
            for j in 0..K {
                let w = weights[j] * inv_w_sum;
                if w > 0.0 {
                    let vec_idx = top_k[j].1;
                    let v = &self.vectors_f16[vec_idx * dim..(vec_idx + 1) * dim];
                    for d_i in 0..dim {
                        blended_vec[d_i] += w * lut[v[d_i] as usize];
                    }
                }
            }

            for d_i in 0..dim {
                dst[d_i] = blended_vec[d_i] * rate + query[d_i] * inv_rate;
            }
        }
    }
}

#[inline]
fn l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut sum = 0.0f32;
    let chunks = a.len() / 8;
    for i in 0..chunks {
        let o = i * 8;
        let d0 = a[o] - b[o];
        let d1 = a[o + 1] - b[o + 1];
        let d2 = a[o + 2] - b[o + 2];
        let d3 = a[o + 3] - b[o + 3];
        let d4 = a[o + 4] - b[o + 4];
        let d5 = a[o + 5] - b[o + 5];
        let d6 = a[o + 6] - b[o + 6];
        let d7 = a[o + 7] - b[o + 7];
        sum += d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3 + d4 * d4 + d5 * d5 + d6 * d6 + d7 * d7;
    }
    for i in (chunks * 8)..a.len() {
        let d = a[i] - b[i];
        sum += d * d;
    }
    sum
}

#[inline]
fn l2_sq_f16(query: &[f32], cand: &[u16], lut: &[f32; 65536], cutoff: f32) -> f32 {
    let mut sum = 0.0f32;
    let chunks = query.len() / 8;
    for i in 0..chunks {
        let o = i * 8;
        let d0 = query[o] - lut[cand[o] as usize];
        let d1 = query[o + 1] - lut[cand[o + 1] as usize];
        let d2 = query[o + 2] - lut[cand[o + 2] as usize];
        let d3 = query[o + 3] - lut[cand[o + 3] as usize];
        let d4 = query[o + 4] - lut[cand[o + 4] as usize];
        let d5 = query[o + 5] - lut[cand[o + 5] as usize];
        let d6 = query[o + 6] - lut[cand[o + 6] as usize];
        let d7 = query[o + 7] - lut[cand[o + 7] as usize];
        sum += d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3 + d4 * d4 + d5 * d5 + d6 * d6 + d7 * d7;
        if sum >= cutoff {
            return sum;
        }
    }
    for i in (chunks * 8)..query.len() {
        let d = query[i] - lut[cand[i] as usize];
        sum += d * d;
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_f16_decoding_accuracy() {
        let lut = f16_lut();
        assert_eq!(lut[0x0000], 0.0);
        assert_eq!(lut[0x3C00], 1.0);
        assert_eq!(lut[0xBC00], -1.0);
        assert_eq!(lut[0x3800], 0.5);
        assert!((lut[0x4248] - 3.140625).abs() < 1e-4);
    }
}
