use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ort::execution_providers::DirectMLExecutionProvider;
use ort::session::Session;

static ORT_DLL_INIT: OnceLock<Result<PathBuf, String>> = OnceLock::new();

/// Явно находит и фиксирует путь к `onnxruntime.dll` (совместимой с `ort 2.0.0-rc.10`)
/// строго в папке приложения (без поиска в CWD и без изменения PATH).
fn ensure_ort_dylib_env() -> Result<&'static PathBuf, String> {
    let res = ORT_DLL_INIT.get_or_init(|| {
        if let Some(explicit) = std::env::var_os("ORT_DYLIB_PATH") {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                if let Some(dir) = p.parent() {
                    register_safe_dll_dir(dir);
                }
                vc_core::log_info(
                    "rvc-ort",
                    format!("Используется onnxruntime.dll из ORT_DYLIB_PATH: {}", p.display()),
                );
                return Ok(p);
            }
            let msg = format!(
                "В переменной ORT_DYLIB_PATH указан несуществующий файл: {}",
                p.display()
            );
            vc_core::log_error("rvc-ort", &msg, None);
            return Err(msg);
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                candidates.push(dir.join("onnxruntime.dll"));
                candidates.push(dir.join("libs").join("ort").join("onnxruntime.dll"));
            }
            // В debug/dev-сборках разрешаем поиск libs/ort вверх от target/debug
            #[cfg(debug_assertions)]
            for anc in exe.ancestors().skip(2).take(3) {
                candidates.push(anc.join("libs").join("ort").join("onnxruntime.dll"));
            }
        }

        if let Some(dll_path) = candidates.into_iter().find(|p| p.is_file()) {
            if let Some(dir) = dll_path.parent() {
                register_safe_dll_dir(dir);
            }
            std::env::set_var("ORT_DYLIB_PATH", &dll_path);
            vc_core::log_info(
                "rvc-ort",
                format!("Загружается локальный ONNX Runtime: {}", dll_path.display()),
            );
            return Ok(dll_path);
        }

        let msg = "Не найдена библиотека onnxruntime.dll (требуется версия, совместимая с ort 2.0.0-rc.10). Поместите onnxruntime.dll и DirectML.dll рядом с vc-ui.exe."
            .to_string();
        vc_core::log_error("rvc-ort", &msg, None);
        Err(msg)
    });

    match res {
        Ok(p) => Ok(p),
        Err(e) => Err(e.clone()),
    }
}

/// Ограничивает порядок поиска DLL безопасными каталогами (исключает CWD) и регистрирует
/// каталог с `onnxruntime.dll` / `DirectML.dll` без изменения переменной окружения `PATH`.
#[cfg(windows)]
fn register_safe_dll_dir(dir: &Path) {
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
fn register_safe_dll_dir(_dir: &Path) {}

/// Подбирает `.fp16.onnx` рядом с FP32-файлом (или корректно распознаёт уже переданный `.fp16.onnx`).
pub fn resolve_model_precision_path(model_path: &Path, prefer_fp16: bool) -> (PathBuf, bool) {
    let fname = model_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if let Some(stem) = fname.strip_suffix(".fp16.onnx") {
        if !prefer_fp16 {
            if let Some(parent) = model_path.parent() {
                let fp32_sibling = parent.join(format!("{stem}.onnx"));
                if fp32_sibling.exists() {
                    return (fp32_sibling, false);
                }
            }
        }
        return (model_path.to_path_buf(), true);
    }

    if prefer_fp16 {
        let fp16_path = model_path.with_extension("fp16.onnx");
        if fp16_path.exists() {
            return (fp16_path, true);
        }
    }
    (model_path.to_path_buf(), false)
}

/// Создаёт ONNX Runtime Session с DirectML (FP16/FP32) или многопоточным CPU.
pub fn build_ort_session(
    fp32_model_path: &Path,
    use_directml: bool,
    use_fp16: bool,
    device_id: i32,
    cpu_threads: usize,
) -> Result<(Session, &'static str), String> {
    build_ort_session_with_spinning(
        fp32_model_path,
        use_directml,
        use_fp16,
        device_id,
        cpu_threads,
        None,
    )
}

/// Создаёт ONNX Runtime Session с опциональным управлением `session.intra_op.allow_spinning`
/// для CPU-ветки (`None` = поведение по умолчанию ORT, идентичное `build_ort_session`).
pub fn build_ort_session_with_spinning(
    fp32_model_path: &Path,
    use_directml: bool,
    use_fp16: bool,
    device_id: i32,
    cpu_threads: usize,
    cpu_allow_spinning: Option<bool>,
) -> Result<(Session, &'static str), String> {
    if !fp32_model_path.exists() {
        return Err(format!("ONNX-файл не найден: {}", fp32_model_path.display()));
    }

    let dll_path = ensure_ort_dylib_env()?;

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
                vc_core::log_warn(
                    "rvc-ort",
                    format!(
                        "DirectML ({}) недоступен для {} ({}), пробуем запасной режим.",
                        if is_fp16 { "FP16" } else { "FP32" },
                        chosen_path.display(),
                        err
                    ),
                );
                if is_fp16 && chosen_path != fp32_model_path {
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
        .and_then(|b| match cpu_allow_spinning {
            Some(enable) => b.with_intra_op_spinning(enable),
            None => Ok(b),
        })
        .and_then(|b| b.commit_from_file(fp32_model_path))
        .map_err(|e| {
            let msg = format!(
                "Не удалось загрузить ONNX {} (DLL: {}; проверьте, что версия onnxruntime.dll совместима с ort 2.0.0-rc.10): {}",
                fp32_model_path.display(),
                dll_path.display(),
                e
            );
            vc_core::log_error("rvc-ort", "Ошибка инициализации ONNX Runtime", Some(msg.clone()));
            msg
        })?;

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
