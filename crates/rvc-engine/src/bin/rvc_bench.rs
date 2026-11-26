use std::f32::consts::PI;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rvc_engine::audio::{resample_mono, SolaStitcher};
use rvc_engine::{FastNormalRng, SharedRvcRuntime, VoiceModelAsset};
use vc_core::{ConfigStore, VoiceEngineConfig};

fn main() {
    if let Err(e) = run() {
        eprintln!("ОШИБКА: {}", e);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut voice_id: Option<String> = None;
    let mut force_cpu = false;
    let mut no_fp16 = false;
    let mut no_rmvpe = false;
    let mut vec_backend: Option<String> = None;
    let mut f0_backend: Option<String> = None;
    let mut block_ms_override: Option<u32> = None;
    let mut context_ms_override: Option<u32> = None;
    let mut index_rate_override: Option<f32> = None;
    let mut nprobe_override: Option<usize> = None;
    let mut threads_override: Option<usize> = None;
    let mut in_wav: Option<PathBuf> = None;
    let mut out_wav: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--voice" if i + 1 < args.len() => {
                voice_id = Some(args[i + 1].clone());
                i += 2;
            }
            "--cpu" => {
                force_cpu = true;
                i += 1;
            }
            "--no-fp16" => {
                no_fp16 = true;
                i += 1;
            }
            "--no-rmvpe" => {
                no_rmvpe = true;
                i += 1;
            }
            "--vec-cpu" => {
                vec_backend = Some("cpu".to_string());
                i += 1;
            }
            "--vec-gpu" => {
                vec_backend = Some("directml".to_string());
                i += 1;
            }
            "--f0-cpu" => {
                f0_backend = Some("cpu".to_string());
                i += 1;
            }
            "--f0-gpu" => {
                f0_backend = Some("directml".to_string());
                i += 1;
            }
            "--block-ms" if i + 1 < args.len() => {
                block_ms_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--context-ms" if i + 1 < args.len() => {
                context_ms_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--index-rate" if i + 1 < args.len() => {
                index_rate_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--nprobe" if i + 1 < args.len() => {
                nprobe_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--threads" if i + 1 < args.len() => {
                threads_override = args[i + 1].parse().ok();
                i += 2;
            }
            "--in" if i + 1 < args.len() => {
                in_wav = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_wav = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            _ => i += 1,
        }
    }

    let root = std::env::current_dir().map_err(|e| e.to_string())?;
    let store = ConfigStore::new(&root);
    let configs = store.load_or_init()?;

    let mut rvc_cfg = configs.app.rvc.clone();
    if force_cpu {
        rvc_cfg.use_gpu_directml = false;
    }
    if no_fp16 {
        rvc_cfg.use_fp16 = false;
    }
    if no_rmvpe {
        rvc_cfg.use_rmvpe = false;
    }
    if let Some(vb) = vec_backend {
        rvc_cfg.contentvec_backend = vb;
    }
    if let Some(fb) = f0_backend {
        rvc_cfg.f0_backend = fb;
    }
    if let Some(b) = block_ms_override {
        rvc_cfg.block_ms = b;
    }
    if let Some(c) = context_ms_override {
        rvc_cfg.extra_context_ms = c;
    }
    if let Some(np) = nprobe_override {
        rvc_cfg.index_nprobe = np;
    }
    if let Some(th) = threads_override {
        rvc_cfg.cpu_threads = th;
    }

    let mut profile = match voice_id {
        Some(ref id) => configs
            .voices
            .iter()
            .find(|v| v.id == *id)
            .cloned()
            .ok_or_else(|| format!("Голос '{}' не найден в config/voices.yaml", id))?,
        None => configs
            .voices
            .iter()
            .find(|v| matches!(v.engine, VoiceEngineConfig::RvcOnnx { .. }))
            .cloned()
            .ok_or_else(|| {
                "В config/voices.yaml нет ни одного RVC ONNX голоса.".to_string()
            })?,
    };

    if let Some(ir) = index_rate_override {
        if let VoiceEngineConfig::RvcOnnx { ref mut index_rate, .. } = profile.engine {
            *index_rate = ir;
        }
    }

    println!("=============================================================");
    println!(" VoIceChange — Бенчмарк RVC Engine (Этап 4.7 Конвейер CPU||GPU)");
    println!("=============================================================");
    println!("Голос: {} (id={})", profile.name, profile.id);

    let runtime = SharedRvcRuntime::load(&root, rvc_cfg.clone())?;
    let voice = VoiceModelAsset::load(&root, &profile, &rvc_cfg)?;
    println!(
        "Бэкенды: {} | Generator={} | CPU threads={} | nprobe={}",
        runtime.backend_summary(),
        voice.backend,
        rvc_cfg.cpu_threads,
        rvc_cfg.index_nprobe
    );

    let mut rng = FastNormalRng::new(42);

    if let Some(in_path) = in_wav {
        let out_path = out_wav.unwrap_or_else(|| PathBuf::from("rvc_bench_out.wav"));
        let (samples, sr) = read_wav_mono(&in_path)?;
        println!(
            "\nОфлайн-конвертация WAV: {} ({} Гц, {:.2} сек) -> {}",
            in_path.display(),
            sr,
            samples.len() as f32 / sr as f32,
            out_path.display()
        );

        let block_ms = rvc_cfg.block_ms.clamp(80, 600);
        let extra_ms = rvc_cfg.extra_context_ms.clamp(80, 1200);
        let right_pad_ms = rvc_cfg.right_pad_ms.clamp(0, 120);
        let fade_ms = rvc_cfg.sola_fade_ms.clamp(10, 40);
        let search_ms = rvc_cfg.sola_search_ms.clamp(5, 20);
        let window_ms = ((extra_ms + block_ms + fade_ms + search_ms + right_pad_ms + 19) / 20) * 20;

        let audio_16k = resample_mono(&samples, sr, 16_000);
        let out_sr = voice.model_sample_rate;
        let block_16k = (block_ms as usize) * 16;
        let window_16k = (window_ms as usize) * 16;
        let block_out = ((out_sr as usize) * (block_ms as usize)) / 1000;
        let fade_out = ((out_sr as usize) * (fade_ms as usize)) / 1000;
        let search_out = ((out_sr as usize) * (search_ms as usize)) / 1000;
        let right_pad_out = ((out_sr as usize) * (right_pad_ms as usize)) / 1000;

        let mut sola = SolaStitcher::new(block_out, fade_out, search_out);
        let mut rolling = vec![0.0f32; window_16k];
        let mut output_all = Vec::with_capacity(samples.len());

        for chunk in audio_16k.chunks(block_16k) {
            let n = chunk.len();
            rolling.copy_within(n..window_16k, 0);
            rolling[window_16k - n..].copy_from_slice(chunk);

            let (gen_audio, _) = runtime.run_rvc_chunk(&rolling, &voice, &mut rng)?;
            let end = gen_audio.len().saturating_sub(right_pad_out);
            let start = end.saturating_sub(sola.required_candidate_len());
            output_all.extend(sola.stitch(&gen_audio[start..end]));
        }

        write_wav_pcm16(&out_path, out_sr, &output_all)?;
        println!("Сохранено: {} ({} Гц)", out_path.display(), out_sr);
        return Ok(());
    }

    let block_ms = rvc_cfg.block_ms.clamp(80, 600);
    let raw_window_ms = rvc_cfg.extra_context_ms
        + block_ms
        + rvc_cfg.sola_fade_ms
        + rvc_cfg.sola_search_ms
        + rvc_cfg.right_pad_ms;
    let window_ms = ((raw_window_ms + 19) / 20) * 20;
    let n_16k = (window_ms as usize) * 16;

    let test_audio: Vec<f32> = (0..n_16k)
        .map(|k| {
            let t = k as f32 / 16_000.0;
            0.35 * (2.0 * PI * 180.0 * t).sin()
                + 0.18 * (2.0 * PI * 360.0 * t).sin()
                + 0.08 * (2.0 * PI * 540.0 * t).sin()
        })
        .collect();

    println!(
        "\nЗапуск бенчмарка: окно={} мс ({} сэмплов @ 16кГц), шаг блока={} мс",
        window_ms, n_16k, block_ms
    );

    let _ = runtime.run_rvc_chunk(&test_audio, &voice, &mut rng)?;

    let mut sum_vec = 0.0f32;
    let mut sum_f0 = 0.0f32;
    let mut sum_par = 0.0f32;
    let mut sum_idx = 0.0f32;
    let mut sum_gen = 0.0f32;
    let mut sum_tot = 0.0f32;
    let runs = 5;

    for run_idx in 1..=runs {
        let (out, t) = runtime.run_rvc_chunk(&test_audio, &voice, &mut rng)?;
        let peak = out.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        println!(
            "  Прогон {}/{}: total={:6.1} мс | Vec||F0={:5.1} (vec={:5.1}, f0={:4.1}) | Idx={:4.1} | Gen={:5.1} | peak={:.3}",
            run_idx, runs, t.total_ms, t.parallel_enc_f0_ms, t.contentvec_ms, t.f0_ms, t.index_ms, t.generator_ms, peak
        );
        sum_vec += t.contentvec_ms;
        sum_f0 += t.f0_ms;
        sum_par += t.parallel_enc_f0_ms;
        sum_idx += t.index_ms;
        sum_gen += t.generator_ms;
        sum_tot += t.total_ms;
    }

    let avg_s1 = (sum_par + sum_idx) / runs as f32;
    let avg_gen = sum_gen / runs as f32;
    let avg_tot = sum_tot / runs as f32;
    let pipe_ms = avg_s1.max(avg_gen);
    let rtf = pipe_ms / (block_ms as f32);
    println!("\nСреднее за {} прогонов:", runs);
    println!(
        "  Ступень 1 (CPU): {:.1} мс [Vec||F0={:.1} (vec={:.1}, f0={:.1}) + Index={:.1}]",
        avg_s1,
        sum_par / runs as f32,
        sum_vec / runs as f32,
        sum_f0 / runs as f32,
        sum_idx / runs as f32
    );
    println!("  Ступень 2 (GPU): {:.1} мс [Generator FP16]", avg_gen);
    println!(
        "  Конвейер max(S1,S2) = {:.1} мс (сумма {:.1} мс) на блок {} мс -> pipe_RTF = {:.2}",
        pipe_ms, avg_tot, block_ms, rtf
    );

    if rtf < 0.85 {
        println!("  ВЕРДИКТ: Отличный запас для реального времени в Discord!");
    } else if rtf < 1.0 {
        println!("  ВЕРДИКТ: В пределах реалтайма (можно чуть увеличить block_ms для запаса).");
    } else {
        println!("  ВЕРДИКТ: Медленнее реалтайма (RTF >= 1.0). Попробуй `--vec-cpu` или `--block-ms 320`.");
    }

    Ok(())
}

fn read_wav_mono(path: &Path) -> Result<(Vec<f32>, u32), String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|mut f| f.read_to_end(&mut bytes))
        .map_err(|e| format!("Не удалось прочитать WAV {}: {}", path.display(), e))?;

    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Поддерживается только стандартный несжатый WAV (RIFF/WAVE)".to_string());
    }

    let mut pos = 12usize;
    let mut audio_fmt = 1u16;
    let mut channels = 1u16;
    let mut sample_rate = 48_000u32;
    let mut bits_per_sample = 16u16;
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let body_start = pos + 8;
        let body_end = (body_start + size).min(bytes.len());
        if id == b"fmt " && body_end >= body_start + 16 {
            audio_fmt = u16::from_le_bytes(bytes[body_start..body_start + 2].try_into().unwrap());
            channels =
                u16::from_le_bytes(bytes[body_start + 2..body_start + 4].try_into().unwrap());
            sample_rate =
                u32::from_le_bytes(bytes[body_start + 4..body_start + 8].try_into().unwrap());
            bits_per_sample =
                u16::from_le_bytes(bytes[body_start + 14..body_start + 16].try_into().unwrap());
        } else if id == b"data" {
            data_slice = Some(&bytes[body_start..body_end]);
        }
        pos = body_end + (size % 2);
    }

    let raw = data_slice.ok_or_else(|| "В WAV не найден блок data".to_string())?;
    let ch = channels.max(1) as usize;
    let mut mono = Vec::new();

    if audio_fmt == 1 && bits_per_sample == 16 {
        for frame in raw.chunks_exact(2 * ch) {
            let mut acc = 0.0f32;
            for c in 0..ch {
                let s = i16::from_le_bytes([frame[c * 2], frame[c * 2 + 1]]) as f32 / 32768.0;
                acc += s;
            }
            mono.push(acc / ch as f32);
        }
    } else if audio_fmt == 3 && bits_per_sample == 32 {
        for frame in raw.chunks_exact(4 * ch) {
            let mut acc = 0.0f32;
            for c in 0..ch {
                let s = f32::from_le_bytes([
                    frame[c * 4],
                    frame[c * 4 + 1],
                    frame[c * 4 + 2],
                    frame[c * 4 + 3],
                ]);
                acc += s;
            }
            mono.push(acc / ch as f32);
        }
    } else {
        return Err(format!(
            "Неподдерживаемый формат WAV: fmt={}, bits={}.",
            audio_fmt, bits_per_sample
        ));
    }

    Ok((mono, sample_rate))
}

fn write_wav_pcm16(path: &Path, sample_rate: u32, samples: &[f32]) -> Result<(), String> {
    let mut f = File::create(path)
        .map_err(|e| format!("Не удалось создать WAV {}: {}", path.display(), e))?;
    let data_bytes = (samples.len() * 2) as u32;
    let mut header = Vec::with_capacity(44);
    header.extend_from_slice(b"RIFF");
    header.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    header.extend_from_slice(b"WAVE");
    header.extend_from_slice(b"fmt ");
    header.extend_from_slice(&16u32.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&1u16.to_le_bytes());
    header.extend_from_slice(&sample_rate.to_le_bytes());
    header.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    header.extend_from_slice(&2u16.to_le_bytes());
    header.extend_from_slice(&16u16.to_le_bytes());
    header.extend_from_slice(b"data");
    header.extend_from_slice(&data_bytes.to_le_bytes());
    f.write_all(&header).map_err(|e| e.to_string())?;

    let mut pcm_bytes = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let q = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        pcm_bytes.extend_from_slice(&q.to_le_bytes());
    }
    f.write_all(&pcm_bytes).map_err(|e| e.to_string())
}
