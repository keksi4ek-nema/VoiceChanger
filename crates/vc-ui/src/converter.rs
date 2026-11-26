use std::io::{BufRead, BufReader};
use std::path::PathBuf;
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

pub fn spawn_rvc_converter(
    root_dir: PathBuf,
    pth_path: PathBuf,
    index_path: Option<PathBuf>,
    voice_id: String,
    voice_name: String,
    pitch_semitones: i32,
    use_fp16: bool,
    state: Arc<Mutex<ConverterJobState>>,
) {
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.running = true;
        st.finished_ok = None;
        st.logs.clear();
        st.output_voice_id = Some(voice_id.clone());
        st.logs.push(format!("Запуск конвертации «{}»...", voice_name));
    }
    vc_core::log_info(
        "converter",
        format!(
            "Начата конвертация голоса '{}' (pth={})",
            voice_name,
            pth_path.display()
        ),
    );

    let state_err = Arc::clone(&state);
    let res = thread::Builder::new()
        .name("vc-rvc-converter".to_string())
        .spawn(move || {
            let py = root_dir.join("tools/rvc-converter/venv/Scripts/python.exe");
            let script = root_dir.join("tools/rvc-converter/convert.py");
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
            cmd.current_dir(&root_dir)
                .arg(&script)
                .arg("--pth")
                .arg(&pth_path)
                .arg("--id")
                .arg(&voice_id)
                .arg("--name")
                .arg(&voice_name)
                .arg("--pitch")
                .arg(pitch_semitones.to_string());
            if let Some(ref idx) = index_path {
                cmd.arg("--index").arg(idx);
            }
            if use_fp16 {
                cmd.arg("--fp16");
            }
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            #[cfg(windows)]
            {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }

            match cmd.spawn() {
                Ok(mut child) => {
                    let mut last_err_line = String::new();
                    if let Some(stdout) = child.stdout.take() {
                        let reader = BufReader::new(stdout);
                        for line in reader.lines().flatten() {
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            st.logs.push(line);
                        }
                    }
                    if let Some(stderr) = child.stderr.take() {
                        let reader = BufReader::new(stderr);
                        for line in reader.lines().flatten() {
                            if !line.trim().is_empty() {
                                last_err_line = line.clone();
                            }
                            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                            st.logs.push(format!("[stderr] {}", line));
                        }
                    }
                    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
                    if ok {
                        vc_core::log_info(
                            "converter",
                            format!("Голос '{}' успешно сконвертирован и добавлен.", voice_name),
                        );
                    } else {
                        vc_core::log_error(
                            "converter",
                            format!("Конвертация голоса '{}' завершилась с ошибкой", voice_name),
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
