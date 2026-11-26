use std::path::{Path, PathBuf};
use std::sync::Once;

use ort::execution_providers::DirectMLExecutionProvider;
use ort::session::Session;

static INIT_ORT_ENV: Once = Once::new();

fn ensure_ort_dylib_env() {
    INIT_ORT_ENV.call_once(|| {
        if std::env::var_os("ORT_DYLIB_PATH").is_some() {
            return;
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("onnxruntime.dll"));
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            candidates.push(cwd.join("libs").join("ort").join("onnxruntime.dll"));
            candidates.push(cwd.join("target").join("release").join("onnxruntime.dll"));
        }

        if let Some(dll_path) = candidates.into_iter().find(|p| p.exists()) {
            if let Some(dir) = dll_path.parent() {
                let current_path = std::env::var("PATH").unwrap_or_default();
                let new_path = format!("{};{}", dir.display(), current_path);
                std::env::set_var("PATH", new_path);
            }
            std::env::set_var("ORT_DYLIB_PATH", &dll_path);
        }
    });
}

/// Подбирает `.fp16.onnx` рядом с FP32-файлом, если включён DirectML + FP16.
pub fn resolve_model_precision_path(fp32_path: &Path, prefer_fp16: bool) -> (PathBuf, bool) {
    if prefer_fp16 {
        let fp16_path = fp32_path.with_extension("fp16.onnx");
        if fp16_path.exists() {
            return (fp16_path, true);
        }
    }
    (fp32_path.to_path_buf(), false)
}

/// Создаёт ONNX Runtime Session с DirectML (FP16/FP32) или многопоточным CPU.
pub fn build_ort_session(
    fp32_model_path: &Path,
    use_directml: bool,
    use_fp16: bool,
    device_id: i32,
    cpu_threads: usize,
) -> Result<(Session, &'static str), String> {
    if !fp32_model_path.exists() {
        return Err(format!("ONNX-файл не найден: {}", fp32_model_path.display()));
    }

    ensure_ort_dylib_env();

    if use_directml {
        let (chosen_path, is_fp16) = resolve_model_precision_path(fp32_model_path, use_fp16);
        let dml_attempt = (|| -> ort::Result<Session> {
            let dml = DirectMLExecutionProvider::default()
                .with_device_id(device_id)
                .build()
                .error_on_failure();
            Session::builder()?
                .with_parallel_execution(false)?
                .with_memory_pattern(false)?
                .with_execution_providers([dml])?
                .commit_from_file(&chosen_path)
        })();

        match dml_attempt {
            Ok(session) => {
                let tag = if is_fp16 {
                    "DirectML-FP16"
                } else {
                    "DirectML-FP32"
                };
                return Ok((session, tag));
            }
            Err(err) => {
                eprintln!(
                    "[rvc-engine] DirectML ({}) недоступен для {} ({}), пробуем запасной режим.",
                    if is_fp16 { "FP16" } else { "FP32" },
                    chosen_path.display(),
                    err
                );
                if is_fp16 {
                    let retry_fp32 = (|| -> ort::Result<Session> {
                        let dml = DirectMLExecutionProvider::default()
                            .with_device_id(device_id)
                            .build()
                            .error_on_failure();
                        Session::builder()?
                            .with_parallel_execution(false)?
                            .with_memory_pattern(false)?
                            .with_execution_providers([dml])?
                            .commit_from_file(fp32_model_path)
                    })();
                    if let Ok(session) = retry_fp32 {
                        return Ok((session, "DirectML-FP32"));
                    }
                }
            }
        }
    }

    let threads = cpu_threads.clamp(1, 32);
    let cpu_session = Session::builder()
        .and_then(|b| b.with_intra_threads(threads))
        .and_then(|b| b.with_inter_threads(1))
        .and_then(|b| b.commit_from_file(fp32_model_path))
        .map_err(|e| format!("Не удалось загрузить ONNX {}: {}", fp32_model_path.display(), e))?;

    Ok((cpu_session, "CPU"))
}

/// Лёгкий детерминированный генератор нормального шума N(0, 1) (Box-Muller).
pub struct FastNormalRng {
    state: u64,
}

impl FastNormalRng {
    pub fn new(seed: u64) -> Self {
        Self {
            state: seed.max(1),
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    #[inline]
    fn next_uniform(&mut self) -> f32 {
        let v = (self.next_u64() >> 40) as u32;
        ((v as f32) + 1.0) / ((1u32 << 24) as f32 + 1.0)
    }

    pub fn fill_normal(&mut self, dst: &mut [f32]) {
        let mut i = 0;
        while i < dst.len() {
            let u1 = self.next_uniform();
            let u2 = self.next_uniform();
            let r = (-2.0 * u1.ln()).sqrt();
            let theta = 2.0 * std::f32::consts::PI * u2;
            dst[i] = r * theta.cos();
            if i + 1 < dst.len() {
                dst[i + 1] = r * theta.sin();
            }
            i += 2;
        }
    }
}
