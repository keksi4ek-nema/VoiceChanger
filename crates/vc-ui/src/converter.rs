use std::ffi::OsString;
use std::path::{Path, PathBuf};
use crate::addons::read_pipe_lines_lossy;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Состояние фоновой конвертации `.pth` + `.index` -> `.onnx` + `.vcidx`.
#[derive(Debug, Clone, Default)]
pub struct ConverterJobState {
    pub running: bool,
    pub finished_ok: Option<bool>,
    pub logs: Vec<String>,
    pub output_voice_id: Option<String>,
}

/// Параметры запуска конвертера `.pth` -> `.onnx`.
#[derive(Debug, Clone)]
pub struct ConverterRequest {
    pub root_dir: PathBuf,
    pub pth_path: PathBuf,
    pub index_path: Option<PathBuf>,
    pub voice_id: String,
    pub voice_name: String,
    pub pitch_semitones: i32,
    pub use_fp16: bool,
    pub allow_unsafe_pickle: bool,
}

fn build_converter_args(req: &ConverterRequest, script: &Path) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec![
        script.as_os_str().to_os_string(),
        OsString::from("--pth"),
        req.pth_path.as_os_str().to_os_string(),
        OsString::from("--id"),
        OsString::from(&req.voice_id),
        OsString::from("--name"),
        OsString::from(&req.voice_name),
        OsString::from("--pitch"),
        OsString::from(req.pitch_semitones.to_string()),
        OsString::from("--register"),
    ];
    if let Some(ref idx) = req.index_path {
        args.push(OsString::from("--index"));
        args.push(idx.as_os_str().to_os_string());
    }
    if !req.use_fp16 {
        args.push(OsString::from("--no-fp16"));
    }
    args
}

pub fn spawn_rvc_converter(req: ConverterRequest, state: Arc<Mutex<ConverterJobState>>) {
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.running = true;
        st.finished_ok = None;
        st.logs.clear();
        st.output_voice_id = Some(req.voice_id.clone());
        st.logs.push(format!("Запуск конвертации «{}»...", req.voice_name));
    }
    vc_core::log_info(
        "converter",
        format!(
            "Начата конвертация голоса '{}' (pth={}, unsafe_pickle={})",
            req.voice_name,
            req.pth_path.display(),
            req.allow_unsafe_pickle
        ),
    );

    let state_err = Arc::clone(&state);
    let res = thread::Builder::new()
        .name("vc-rvc-converter".to_string())
        .spawn(move || {
            let py = req.root_dir.join("tools/rvc-converter/venv/Scripts/python.exe");
            let script = req.root_dir.join("tools/rvc-converter/convert.py");
            if !py.exists() || !script.exists() {
                let err = format!(
                    "Не найден Python venv ({}) или convert.py",
                    py.display()
                );
                vc_core::log_error("converter", "Конвертер не настроен", Some(err.clone()));
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.logs.push(format!("ОШИБКА: {}", err));
                st.running = false;
                st.finished_ok = Some(false);
                return;
            }

            let mut cmd = Command::new(&py);
            cmd.current_dir(&req.root_dir)
                .args(build_converter_args(&req, &script));
            if req.allow_unsafe_pickle {
                cmd.env("VC_ALLOW_UNSAFE_PICKLE", "1");
            } else {
                cmd.env_remove("VC_ALLOW_UNSAFE_PICKLE");
            }
            cmd.env("PYTHONUTF8", "1")
                .env("PYTHONIOENCODING", "utf-8:replace")
                .env("PYTHONUNBUFFERED", "1")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(windows)]
            {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            let push_conv_log = |st_arc: &Arc<Mutex<ConverterJobState>>, msg: String| {
                let mut st = st_arc.lock().unwrap_or_else(|e| e.into_inner());
                st.logs.push(msg);
                if st.logs.len() > 500 {
                    let drain_n = st.logs.len() - 500;
                    st.logs.drain(..drain_n);
                }
            };

            match cmd.spawn() {
                Ok(mut child) => {
                    let stderr_handle = child.stderr.take().map(|stderr| {
                        let state_stderr = Arc::clone(&state);
                        thread::spawn(move || {
                            let mut primary_err = String::new();
                            let mut fallback_err = String::new();
                            read_pipe_lines_lossy(stderr, |line| {
                                let trimmed = line.trim();
                                if !trimmed.is_empty() {
                                    let lower = trimmed.to_ascii_lowercase();
                                    if lower.starts_with("error:")
                                        || lower.contains("exception")
                                        || lower.contains("traceback")
                                        || lower.contains("runtimeerror")
                                    {
                                        primary_err = trimmed.to_string();
                                    } else if !lower.starts_with("warning:")
                                        && !lower.contains("userwarning")
                                        && !lower.contains("futurewarning")
                                    {
                                        fallback_err = trimmed.to_string();
                                    }
                                    let mut st =
                                        state_stderr.lock().unwrap_or_else(|e| e.into_inner());
                                    st.logs.push(format!("[stderr] {}", line));
                                    if st.logs.len() > 500 {
                                        let drain_n = st.logs.len() - 500;
                                        st.logs.drain(..drain_n);
                                    }
                                }
                            });
                            if !primary_err.is_empty() {
                                primary_err
                            } else {
                                fallback_err
                            }
                        })
                    });

                    if let Some(stdout) = child.stdout.take() {
                        read_pipe_lines_lossy(stdout, |line| {
                            if !line.trim().is_empty() {
                                push_conv_log(&state, line);
                            }
                        });
                    }

                    let last_err_line = stderr_handle
                        .and_then(|h| h.join().ok())
                        .unwrap_or_default();
                    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                    if ok {
                        vc_core::log_info(
                            "converter",
                            format!("Голос '{}' успешно сконвертирован и добавлен.", req.voice_name),
                        );
                    } else {
                        vc_core::log_error(
                            "converter",
                            format!("Конвертация голоса '{}' завершилась с ошибкой", req.voice_name),
                            if last_err_line.is_empty() {
                                None
                            } else {
                                Some(last_err_line)
                            },
                        );
                    }
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.running = false;
                    st.finished_ok = Some(ok);
                    st.logs.push(if ok {
                        "Конвертация успешно завершена! Профиль добавлен в config/voices.yaml."
                            .to_string()
                    } else {
                        "Конвертация завершилась с ошибкой (подробности в журнале).".to_string()
                    });
                }
                Err(e) => {
                    let msg = format!("Не удалось запустить конвертер: {}", e);
                    vc_core::log_error("converter", &msg, None);
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    st.running = false;
                    st.finished_ok = Some(false);
                    st.logs.push(msg);
                }
            }
        });

    if let Err(e) = res {
        let msg = format!("Не удалось создать поток конвертации: {}", e);
        vc_core::log_error("converter", &msg, None);
        let mut st = state_err.lock().unwrap_or_else(|e| e.into_inner());
        st.running = false;
        st.finished_ok = Some(false);
        st.logs.push(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_converter_args_flags() {
        let script = Path::new("tools/rvc-converter/convert.py");
        let base_req = ConverterRequest {
            root_dir: PathBuf::from("."),
            pth_path: PathBuf::from("voice.pth"),
            index_path: Some(PathBuf::from("voice.index")),
            voice_id: "test_voice".to_string(),
            voice_name: "Test Voice".to_string(),
            pitch_semitones: 0,
            use_fp16: true,
            allow_unsafe_pickle: false,
        };

        let args_fp16: Vec<String> = build_converter_args(&base_req, script)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args_fp16.contains(&"--register".to_string()));
        assert!(args_fp16.contains(&"--index".to_string()));
        assert!(!args_fp16.contains(&"--fp16".to_string()));
        assert!(!args_fp16.contains(&"--no-fp16".to_string()));

        let mut no_fp16_req = base_req;
        no_fp16_req.use_fp16 = false;
        no_fp16_req.index_path = None;
        let args_fp32: Vec<String> = build_converter_args(&no_fp16_req, script)
            .into_iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args_fp32.contains(&"--register".to_string()));
        assert!(args_fp32.contains(&"--no-fp16".to_string()));
        assert!(!args_fp32.contains(&"--index".to_string()));
    }
}