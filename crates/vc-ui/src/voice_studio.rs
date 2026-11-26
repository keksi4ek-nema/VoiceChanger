use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvc_engine::{AutoTuneResult, AutoTuneTarget, RvcLiveParams, RvcProcessorFactory};
use vc_core::dsp::{NoiseGate, SoftLimiter};
use vc_core::{NoiseGateConfig, VoiceProfile};

const STUDIO_SAMPLE_RATE: u32 = 48_000;
pub const MAX_RECORD_SECS: f32 = 30.0;
const MAX_RECORD_SAMPLES: usize = (STUDIO_SAMPLE_RATE as usize) * 30;
pub const MAX_SAVED_TAKES: usize = 6;

pub const SITUATION_PRESETS: &[&str] = &[
    "Спокойная речь",
    "Быстрая речь",
    "Громкий голос",
    "Тихий голос",
    "Проверка дикции",
];

/// Одна сохранённая тестовая запись пользователя в банке студии.
#[derive(Clone)]
pub struct SavedStudioTake {
    pub id: String,
    pub label: String,
    pub duration_sec: f32,
    pub samples: Arc<Vec<f32>>,
    pub waveform_bars: Vec<f32>,
    pub included: bool,
}

fn samples_dir(root_dir: &Path) -> PathBuf {
    root_dir.join("config").join("studio_samples")
}

/// Записывает моно f32 @ 48 кГц в стандартный RIFF WAV (PCM16) без внешних библиотек.
fn write_wav_pcm16(path: &Path, samples: &[f32]) -> Result<(), String> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&STUDIO_SAMPLE_RATE.to_le_bytes());
    out.extend_from_slice(&(STUDIO_SAMPLE_RATE * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        let pcm = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&pcm.to_le_bytes());
    }
    fs::write(path, out).map_err(|e| format!("Не удалось сохранить WAV {}: {}", path.display(), e))
}

fn read_wav_pcm16(path: &Path) -> Result<Vec<f32>, String> {
    let bytes =
        fs::read(path).map_err(|e| format!("Не удалось прочитать {}: {}", path.display(), e))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("Некорректный формат WAV".to_string());
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let chunk_id = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let data_end = (data_start + chunk_len).min(bytes.len());
        if chunk_id == b"data" {
            let mut out = Vec::with_capacity((data_end - data_start) / 2);
            for pair in bytes[data_start..data_end].chunks_exact(2) {
                let s = i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
                out.push(s);
            }
            return Ok(out);
        }
        pos = data_end + (chunk_len % 2);
    }
    Err("В WAV-файле отсутствует секция data".to_string())
}

/// Загружает все сохранённые тестовые записи из `config/studio_samples/`.
pub fn load_saved_takes(root_dir: &Path) -> Vec<SavedStudioTake> {
    let dir = samples_dir(root_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut wav_paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("wav"))
        .collect();
    wav_paths.sort();

    let mut out = Vec::new();
    for wp in wav_paths {
        let Some(stem) = wp.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(samples) = read_wav_pcm16(&wp) else {
            continue;
        };
        if samples.len() < 4800 {
            continue;
        }
        let meta_path = wp.with_extension("txt");
        let label = fs::read_to_string(&meta_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Тестовая запись".to_string());
        let dur = samples.len() as f32 / STUDIO_SAMPLE_RATE as f32;
        let bars = compute_waveform_bars(&samples, 96);
        out.push(SavedStudioTake {
            id: stem.to_string(),
            label,
            duration_sec: dur,
            samples: Arc::new(samples),
            waveform_bars: bars,
            included: true,
        });
    }
    out
}

/// Сохраняет новую тестовую запись на диск (`config/studio_samples/<id>.wav` + `.txt`).
pub fn persist_studio_take(
    root_dir: &Path,
    label: &str,
    samples: Vec<f32>,
) -> Result<SavedStudioTake, String> {
    let dir = samples_dir(root_dir);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Не удалось создать папку {}: {}", dir.display(), e))?;

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(1);
    let id = format!("take_{}", ts);
    let wav_path = dir.join(format!("{}.wav", id));
    let meta_path = dir.join(format!("{}.txt", id));

    write_wav_pcm16(&wav_path, &samples)?;
    let clean_label = if label.trim().is_empty() {
        "Тестовая запись".to_string()
    } else {
        label.trim().to_string()
    };
    let _ = fs::write(&meta_path, &clean_label);

    let dur = samples.len() as f32 / STUDIO_SAMPLE_RATE as f32;
    let bars = compute_waveform_bars(&samples, 96);
    Ok(SavedStudioTake {
        id,
        label: clean_label,
        duration_sec: dur,
        samples: Arc::new(samples),
        waveform_bars: bars,
        included: true,
    })
}

pub fn delete_studio_take_files(root_dir: &Path, take_id: &str) {
    let dir = samples_dir(root_dir);
    let _ = fs::remove_file(dir.join(format!("{}.wav", take_id)));
    let _ = fs::remove_file(dir.join(format!("{}.txt", take_id)));
}

/// Вычисляет `bars` пиковых столбиков (0.0..=1.0) для мини-волны записи.
pub fn compute_waveform_bars(samples: &[f32], bars: usize) -> Vec<f32> {
    if samples.is_empty() || bars == 0 {
        return vec![0.0; bars];
    }
    let chunk = (samples.len() / bars).max(1);
    let mut out = Vec::with_capacity(bars);
    for i in 0..bars {
        let start = i * chunk;
        if start >= samples.len() {
            out.push(0.0);
            continue;
        }
        let end = ((i + 1) * chunk).min(samples.len());
        let mut peak = 0.0f32;
        for &s in &samples[start..end] {
            peak = peak.max(s.abs());
        }
        out.push(peak.clamp(0.0, 1.0));
    }
    out
}

/// Запись чистого тестового образца с микрофона (до 30 секунд @ 48 кГц моно).
pub struct VoiceRecorder {
    running: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    level_db: Arc<AtomicU32>,
    recorded_len: Arc<AtomicU32>,
    samples: Arc<Mutex<Vec<f32>>>,
    error: Arc<Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
}

impl VoiceRecorder {
    /// Записывает чистый образец речи (до 30 сек) напрямую с физического микрофона WASAPI
    /// (минуя виртуальный кабель), с резервным переходом на системный `WAVE_MAPPER`.
    pub fn start(mic_id: Option<String>) -> Result<Self, String> {
        let running = Arc::new(AtomicBool::new(true));
        let finished = Arc::new(AtomicBool::new(false));
        let level_db = Arc::new(AtomicU32::new((-90.0f32).to_bits()));
        let recorded_len = Arc::new(AtomicU32::new(0));
        let samples = Arc::new(Mutex::new(Vec::with_capacity(
            STUDIO_SAMPLE_RATE as usize * 15,
        )));
        let error = Arc::new(Mutex::new(None));

        #[cfg(windows)]
        {
            let run_f = Arc::clone(&running);
            let fin_f = Arc::clone(&finished);
            let lvl = Arc::clone(&level_db);
            let rlen = Arc::clone(&recorded_len);
            let buf = Arc::clone(&samples);
            let err_slot = Arc::clone(&error);
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

            let resolved_mic_id = vc_core::pick_real_microphone(mic_id.as_deref()).map(|m| m.id);
            let worker = thread::Builder::new()
                .name("vc-studio-recorder".to_string())
                .spawn(move || {
                    if let Some(mid) = resolved_mic_id {
                        if run_wasapi_recorder(&mid, &run_f, &fin_f, &lvl, &rlen, &buf, &init_tx) {
                            return;
                        }
                    }
                    winmm_studio::run_record(run_f, fin_f, lvl, rlen, buf, err_slot, init_tx);
                })
                .map_err(|e| format!("Не удалось запустить поток записи: {}", e))?;

            match init_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    running,
                    finished,
                    level_db,
                    recorded_len,
                    samples,
                    error,
                    worker: Some(worker),
                }),
                Ok(Err(e)) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    vc_core::log_error(
                        "voice-studio",
                        "Ошибка запуска записи (30 сек)",
                        Some(e.clone()),
                    );
                    Err(e)
                }
                Err(_) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    let msg = "Микрофон не ответил вовремя при запуске записи.".to_string();
                    vc_core::log_error("voice-studio", &msg, None);
                    Err(msg)
                }
            }
        }

        #[cfg(not(windows))]
        {
            Err("Запись тестового образца поддерживается только на Windows.".to_string())
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    pub fn elapsed_sec(&self) -> f32 {
        (self.recorded_len.load(Ordering::Relaxed) as f32) / (STUDIO_SAMPLE_RATE as f32)
    }

    pub fn level_db(&self) -> f32 {
        f32::from_bits(self.level_db.load(Ordering::Relaxed))
    }

    pub fn stop_and_take(mut self) -> Result<Vec<f32>, String> {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
        if let Ok(guard) = self.error.lock() {
            if let Some(ref e) = *guard {
                return Err(e.clone());
            }
        }
        let data = self
            .samples
            .lock()
            .map(|mut g| std::mem::take(&mut *g))
            .unwrap_or_default();
        Ok(data)
    }
}

impl Drop for VoiceRecorder {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

/// Живые параметры воспроизведения Тестовой студии.
pub struct StudioLiveControl {
    pub rvc: Arc<RvcLiveParams>,
    pub gain_db_bits: AtomicU32,
    pub gate_enabled: AtomicBool,
    pub gate_threshold_bits: AtomicU32,
    pub bypass_ab: AtomicBool,
    pub loop_mode: AtomicBool,
    pub playhead_frac_bits: AtomicU32,
    pub output_db_bits: AtomicU32,
}

impl StudioLiveControl {
    pub fn new(
        rvc: Arc<RvcLiveParams>,
        gain_db: f32,
        gate_enabled: bool,
        gate_threshold_db: f32,
        loop_mode: bool,
    ) -> Self {
        Self {
            rvc,
            gain_db_bits: AtomicU32::new(gain_db.clamp(-12.0, 12.0).to_bits()),
            gate_enabled: AtomicBool::new(gate_enabled),
            gate_threshold_bits: AtomicU32::new(gate_threshold_db.clamp(-60.0, -10.0).to_bits()),
            bypass_ab: AtomicBool::new(false),
            loop_mode: AtomicBool::new(loop_mode),
            playhead_frac_bits: AtomicU32::new(0.0f32.to_bits()),
            output_db_bits: AtomicU32::new((-90.0f32).to_bits()),
        }
    }

    pub fn gain_db(&self) -> f32 {
        f32::from_bits(self.gain_db_bits.load(Ordering::Relaxed))
    }

    pub fn set_gain_db(&self, v: f32) {
        self.gain_db_bits
            .store(v.clamp(-12.0, 12.0).to_bits(), Ordering::Relaxed);
    }

    pub fn gate_threshold_db(&self) -> f32 {
        f32::from_bits(self.gate_threshold_bits.load(Ordering::Relaxed))
    }

    pub fn set_gate_threshold_db(&self, v: f32) {
        self.gate_threshold_bits
            .store(v.clamp(-60.0, -10.0).to_bits(), Ordering::Relaxed);
    }

    pub fn playhead_frac(&self) -> f32 {
        f32::from_bits(self.playhead_frac_bits.load(Ordering::Relaxed))
    }

    pub fn output_db(&self) -> f32 {
        f32::from_bits(self.output_db_bits.load(Ordering::Relaxed))
    }
}

/// Проигрыватель тестовой записи через выбранную модель:
/// поддерживает режим «1 раз и стоп» (по умолчанию после автокалибровки!) и «По кругу».
pub struct StudioPlayer {
    running: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    control: Arc<StudioLiveControl>,
    worker: Option<JoinHandle<()>>,
}

impl StudioPlayer {
    pub fn start(
        samples: Arc<Vec<f32>>,
        factory: &Arc<RvcProcessorFactory>,
        profile: &VoiceProfile,
        gate_cfg: NoiseGateConfig,
        loop_mode: bool,
    ) -> Result<Self, String> {
        if samples.len() < 4800 {
            return Err("Запись слишком короткая (нужно хотя бы 0.5 сек речи).".to_string());
        }
        let (processor, rvc_live) = factory.build_studio_processor(profile)?;
        let control = Arc::new(StudioLiveControl::new(
            rvc_live,
            profile.gain_db,
            gate_cfg.enabled,
            gate_cfg.threshold_db,
            loop_mode,
        ));
        let running = Arc::new(AtomicBool::new(true));
        let finished = Arc::new(AtomicBool::new(false));

        #[cfg(windows)]
        {
            let run_f = Arc::clone(&running);
            let fin_f = Arc::clone(&finished);
            let ctrl = Arc::clone(&control);
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), String>>();

            let worker = thread::Builder::new()
                .name("vc-studio-player".to_string())
                .spawn(move || {
                    winmm_studio::run_player(
                        run_f, fin_f, samples, processor, gate_cfg, ctrl, init_tx,
                    );
                })
                .map_err(|e| format!("Не удалось запустить воспроизведение: {}", e))?;

            match init_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    running,
                    finished,
                    control,
                    worker: Some(worker),
                }),
                Ok(Err(e)) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    vc_core::log_error(
                        "voice-studio",
                        "Ошибка воспроизведения в студии",
                        Some(e.clone()),
                    );
                    Err(e)
                }
                Err(_) => {
                    running.store(false, Ordering::Release);
                    let _ = worker.join();
                    let msg = "Устройство вывода звука не ответило вовремя.".to_string();
                    vc_core::log_error("voice-studio", &msg, None);
                    Err(msg)
                }
            }
        }

        #[cfg(not(windows))]
        {
            let _ = (processor, gate_cfg);
            Err("Прослушивание доступно только на Windows.".to_string())
        }
    }

    pub fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire)
    }

    pub fn control(&self) -> &Arc<StudioLiveControl> {
        &self.control
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for StudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Состояние многоступенчатой автокалибровки с живым прогрессом `0.0..=1.0`.
#[derive(Default, Clone)]
pub struct AutoTuneJobState {
    pub running: bool,
    pub progress: f32,
    pub stage_text: String,
    pub result: Option<Result<AutoTuneResult, String>>,
}

pub fn spawn_auto_calibrate_multi_job(
    factory: Arc<RvcProcessorFactory>,
    profile: VoiceProfile,
    takes: Vec<(String, Arc<Vec<f32>>)>,
    target: AutoTuneTarget,
    state: Arc<Mutex<AutoTuneJobState>>,
) {
    if let Ok(mut g) = state.lock() {
        g.running = true;
        g.progress = 0.02;
        g.stage_text = "Запуск автоматической калибровки...".to_string();
        g.result = None;
    }
    let _ = thread::Builder::new()
        .name("vc-studio-autocalibrate".to_string())
        .spawn(move || {
            let state_cb = Arc::clone(&state);
            let res = factory.auto_calibrate_voice_multi(&profile, &takes, target, move |p, txt| {
                if let Ok(mut g) = state_cb.lock() {
                    g.progress = p;
                    g.stage_text = txt;
                }
            });
            if let Ok(mut g) = state.lock() {
                g.running = false;
                g.progress = 1.0;
                g.result = Some(res);
            }
        });
}



/// Анализирует сохранённые в `config/studio_samples/` записи речи (без загрузки тяжёлых ONNX-моделей)
/// и настраивает `noise_gate.threshold_db` и физический микрофон под окружение пользователя.
/// Вызывается установщиком через `vc-ui.exe --calibrate-from-samples`.
pub fn calibrate_mic_from_saved_takes(root_dir: &Path) -> Result<String, String> {
    let takes = load_saved_takes(root_dir);
    if takes.is_empty() {
        return Err("В папке config/studio_samples не найдено записей речи.".to_string());
    }

    let win = 2400usize; // 50 мс @ 48 кГц
    let mut noise_floors: Vec<f32> = Vec::new();
    let mut speech_levels: Vec<f32> = Vec::new();

    for take in &takes {
        let mut frame_dbs = Vec::with_capacity(take.samples.len() / win + 1);
        for chunk in take.samples.chunks(win) {
            if chunk.len() < 480 {
                continue;
            }
            let rms = (chunk.iter().map(|&x| x * x).sum::<f32>() / (chunk.len() as f32)).sqrt();
            let db = if rms < 1e-5 {
                -90.0
            } else {
                (20.0 * rms.log10()).clamp(-90.0, 0.0)
            };
            frame_dbs.push(db);
        }
        if frame_dbs.len() < 4 {
            continue;
        }
        frame_dbs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p15 = ((frame_dbs.len() as f32) * 0.15) as usize;
        let p80 = ((frame_dbs.len() as f32) * 0.80) as usize;
        let nf = frame_dbs[p15.min(frame_dbs.len() - 1)].clamp(-70.0, -25.0);
        let sp = frame_dbs[p80.min(frame_dbs.len() - 1)].clamp(-50.0, -2.0);
        noise_floors.push(nf);
        if sp > nf + 4.0 {
            speech_levels.push(sp);
        }
    }

    if noise_floors.is_empty() {
        return Err("Записи слишком короткие для анализа микрофона.".to_string());
    }

    noise_floors.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median_noise = noise_floors[noise_floors.len() / 2];
    let worst_noise = *noise_floors.last().unwrap_or(&median_noise);
    let quietest_speech = if speech_levels.is_empty() {
        -22.0
    } else {
        speech_levels.iter().copied().fold(f32::INFINITY, f32::min)
    };

    let upper_safe = (quietest_speech - 11.0).clamp(-52.0, -36.0);
    let rec_gate_db = (worst_noise + 4.5).clamp(-52.0, upper_safe);

    let store = vc_core::ConfigStore::new(root_dir);
    let mut cfg = store.load_or_init()?;
    cfg.app.noise_gate.enabled = true;
    cfg.app.noise_gate.threshold_db = (rec_gate_db * 2.0).round() * 0.5;
    if let Some(real_mic) = vc_core::pick_real_microphone(cfg.app.selected_mic_id.as_deref()) {
        cfg.app.selected_mic_id = Some(real_mic.id);
    }
    store.save_app(&cfg.app)?;

    let summary = format!(
        "Проанализировано записей: {} | Уровень фонового шума: {:.0} дБ | Порог шумоподавления: {:.1} дБ",
        takes.len(),
        median_noise,
        cfg.app.noise_gate.threshold_db
    );
    let _ = fs::write(
        store.config_dir().join("calibration_summary.txt"),
        &summary,
    );
    vc_core::log_info("installer-calib", &summary);
    Ok(summary)
}

#[cfg(windows)]
fn run_wasapi_recorder(
    mic_id: &str,
    running: &Arc<AtomicBool>,
    finished: &Arc<AtomicBool>,
    level_db: &Arc<AtomicU32>,
    recorded_len: &Arc<AtomicU32>,
    samples: &Arc<Mutex<Vec<f32>>>,
    init_tx: &std::sync::mpsc::Sender<Result<(), String>>,
) -> bool {
    let mut cap = match vc_core::wasapi::WasapiCapture::open(mic_id) {
        Ok(c) => c,
        Err(_) => return false,
    };
    let _ = init_tx.send(Ok(()));

    let mut buf: Vec<f32> = Vec::with_capacity(2048);
    let mut smooth_db = -90.0f32;
    let mut total_recorded = 0usize;

    while running.load(Ordering::Acquire) {
        buf.clear();
        match cap.read_into(&mut buf) {
            Ok(n) if n > 0 => {
                let mut sq = 0.0f32;
                for &s in &buf {
                    sq += s * s;
                }
                let rms = (sq / (n as f32)).sqrt();
                let db = if rms < 3.2e-5 {
                    -90.0
                } else {
                    (20.0 * rms.log10()).clamp(-90.0, 0.0)
                };
                smooth_db = if db > smooth_db {
                    0.7 * db + 0.3 * smooth_db
                } else {
                    0.2 * db + 0.8 * smooth_db
                };
                level_db.store(smooth_db.to_bits(), Ordering::Relaxed);

                let remain = MAX_RECORD_SAMPLES.saturating_sub(total_recorded);
                let take = n.min(remain);
                if take > 0 {
                    if let Ok(mut out) = samples.lock() {
                        out.extend_from_slice(&buf[..take]);
                    }
                    total_recorded += take;
                    recorded_len.store(total_recorded as u32, Ordering::Relaxed);
                }
                if total_recorded >= MAX_RECORD_SAMPLES {
                    running.store(false, Ordering::Release);
                    break;
                }
            }
            Ok(_) => thread::sleep(Duration::from_millis(2)),
            Err(_) => {
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    finished.store(true, Ordering::Release);
    true
}

#[cfg(windows)]
mod winmm_studio {
    use super::*;
    use std::ptr;
    use vc_core::VoiceProcessor;

    const WAVE_MAPPER: u32 = u32::MAX;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_NULL: u32 = 0;
    const MMSYSERR_NOERROR: u32 = 0;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;
    const WHDR_INQUEUE: u32 = 0x0000_0010;

    const BUF_FRAMES: usize = 960; // 20 мс @ 48 кГц
    const BUF_BYTES: usize = BUF_FRAMES * 2;
    const NUM_BUFS: usize = 4;

    #[repr(C, packed)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    #[link(name = "winmm")]
    extern "system" {
        fn waveInOpen(
            phwi: *mut isize,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveInPrepareHeader(hwi: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInUnprepareHeader(hwi: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInAddBuffer(hwi: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveInStart(hwi: isize) -> u32;
        fn waveInStop(hwi: isize) -> u32;
        fn waveInReset(hwi: isize) -> u32;
        fn waveInClose(hwi: isize) -> u32;

        fn waveOutOpen(
            phwo: *mut isize,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveOutPrepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutUnprepareHeader(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutWrite(hwo: isize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutReset(hwo: isize) -> u32;
        fn waveOutClose(hwo: isize) -> u32;
    }

    fn make_fmt() -> WaveFormatEx {
        WaveFormatEx {
            w_format_tag: WAVE_FORMAT_PCM,
            n_channels: 1,
            n_samples_per_sec: STUDIO_SAMPLE_RATE,
            n_avg_bytes_per_sec: STUDIO_SAMPLE_RATE * 2,
            n_block_align: 2,
            w_bits_per_sample: 16,
            cb_size: 0,
        }
    }

    fn make_hdr(data: *mut u8, len: usize) -> Box<WaveHdr> {
        Box::new(WaveHdr {
            lp_data: data,
            dw_buffer_length: len as u32,
            dw_bytes_recorded: 0,
            dw_user: 0,
            dw_flags: 0,
            dw_loops: 0,
            lp_next: ptr::null_mut(),
            reserved: 0,
        })
    }

    pub fn run_record(
        running: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
        level_db: Arc<AtomicU32>,
        recorded_len: Arc<AtomicU32>,
        samples: Arc<Mutex<Vec<f32>>>,
        error_slot: Arc<Mutex<Option<String>>>,
        init_tx: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        let fmt = make_fmt();
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        let mut hwi: isize = 0;

        unsafe {
            if waveInOpen(&mut hwi, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) != MMSYSERR_NOERROR {
                let _ = init_tx.send(Err(
                    "Не удалось открыть микрофон для тестовой записи.".to_string(),
                ));
                finished.store(true, Ordering::Release);
                return;
            }

            let mut bufs: Vec<Box<[u8]>> = (0..NUM_BUFS)
                .map(|_| vec![0u8; BUF_BYTES].into_boxed_slice())
                .collect();
            let mut hdrs: Vec<Box<WaveHdr>> = bufs
                .iter_mut()
                .map(|b| make_hdr(b.as_mut_ptr(), b.len()))
                .collect();

            for h in &mut hdrs {
                waveInPrepareHeader(hwi, &mut **h, hdr_size);
                waveInAddBuffer(hwi, &mut **h, hdr_size);
            }

            if waveInStart(hwi) != MMSYSERR_NOERROR {
                waveInReset(hwi);
                for h in &mut hdrs {
                    waveInUnprepareHeader(hwi, &mut **h, hdr_size);
                }
                waveInClose(hwi);
                let _ = init_tx.send(Err("Не удалось начать запись с микрофона.".to_string()));
                finished.store(true, Ordering::Release);
                return;
            }

            let _ = init_tx.send(Ok(()));
            let mut smooth_db = -90.0f32;

            while running.load(Ordering::Acquire) {
                let mut got_any = false;
                let mut reached_limit = false;

                for i in 0..NUM_BUFS {
                    if (hdrs[i].dw_flags & WHDR_DONE) != 0 {
                        got_any = true;
                        let rec_bytes = (hdrs[i].dw_bytes_recorded as usize).min(BUF_BYTES);
                        if rec_bytes >= 2 {
                            let mut peak = 0.0f32;
                            if let Ok(mut out) = samples.lock() {
                                for pair in bufs[i][..rec_bytes].chunks_exact(2) {
                                    if out.len() >= MAX_RECORD_SAMPLES {
                                        reached_limit = true;
                                        break;
                                    }
                                    let s =
                                        i16::from_le_bytes([pair[0], pair[1]]) as f32 / 32768.0;
                                    peak = peak.max(s.abs());
                                    out.push(s);
                                }
                                recorded_len.store(out.len() as u32, Ordering::Relaxed);
                            }
                            let db = if peak < 3.2e-5 {
                                -90.0
                            } else {
                                (20.0 * peak.log10()).clamp(-90.0, 0.0)
                            };
                            smooth_db = if db > smooth_db {
                                0.7 * db + 0.3 * smooth_db
                            } else {
                                0.25 * db + 0.75 * smooth_db
                            };
                            level_db.store(smooth_db.to_bits(), Ordering::Relaxed);
                        }

                        if !reached_limit && running.load(Ordering::Acquire) {
                            if (hdrs[i].dw_flags & WHDR_PREPARED) != 0 {
                                waveInUnprepareHeader(hwi, &mut *hdrs[i], hdr_size);
                            }
                            hdrs[i].dw_bytes_recorded = 0;
                            hdrs[i].dw_flags = 0;
                            if waveInPrepareHeader(hwi, &mut *hdrs[i], hdr_size)
                                == MMSYSERR_NOERROR
                            {
                                waveInAddBuffer(hwi, &mut *hdrs[i], hdr_size);
                            }
                        }
                    }
                }

                if reached_limit {
                    break;
                }
                if !got_any {
                    thread::sleep(Duration::from_millis(5));
                }
            }

            waveInStop(hwi);
            waveInReset(hwi);
            thread::sleep(Duration::from_millis(25));
            for h in &mut hdrs {
                if (h.dw_flags & WHDR_PREPARED) != 0 {
                    waveInUnprepareHeader(hwi, &mut **h, hdr_size);
                }
            }
            waveInClose(hwi);
        }

        let _ = error_slot;
        finished.store(true, Ordering::Release);
    }

    pub fn run_player(
        running: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
        samples: Arc<Vec<f32>>,
        mut processor: Box<dyn VoiceProcessor>,
        mut gate_cfg: NoiseGateConfig,
        ctrl: Arc<StudioLiveControl>,
        init_tx: std::sync::mpsc::Sender<Result<(), String>>,
    ) {
        let fmt = make_fmt();
        let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
        let mut hwo: isize = 0;

        unsafe {
            if waveOutOpen(&mut hwo, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) != MMSYSERR_NOERROR {
                let _ = init_tx.send(Err(
                    "Не удалось открыть наушники или динамики для прослушивания.".to_string(),
                ));
                finished.store(true, Ordering::Release);
                return;
            }
            let _ = init_tx.send(Ok(()));

            let mut out_bufs: Vec<Box<[u8]>> = (0..NUM_BUFS)
                .map(|_| vec![0u8; BUF_BYTES].into_boxed_slice())
                .collect();
            let mut out_hdrs: Vec<Box<WaveHdr>> = out_bufs
                .iter_mut()
                .map(|b| make_hdr(b.as_mut_ptr(), b.len()))
                .collect();

            let mut gate = NoiseGate::new(gate_cfg.clone());
            let limiter = SoftLimiter::new(0.96);
            let mut chunk = vec![0.0f32; BUF_FRAMES];

            let total_len = samples.len();
            // В режиме «1 раз и стоп» добавляем 620 мс хвоста тишины, чтобы конвейер RVC доиграл концовку фразы
            let tail_pad_samples = ((STUDIO_SAMPLE_RATE as usize) * 760) / 1000;
            let mut cursor = 0usize;
            let mut tail_sent = 0usize;
            let mut done_feeding = false;

            let mut smooth_out_db = -90.0f32;
            let mut last_gate_on = gate_cfg.enabled;
            let mut last_gate_th = gate_cfg.threshold_db;

            while running.load(Ordering::Acquire) {
                let mut fed_any = false;
                let loop_on = ctrl.loop_mode.load(Ordering::Relaxed);

                for i in 0..NUM_BUFS {
                    if !running.load(Ordering::Acquire) || done_feeding {
                        break;
                    }
                    if (out_hdrs[i].dw_flags & WHDR_INQUEUE) != 0 {
                        continue;
                    }
                    fed_any = true;

                    for dst in chunk.iter_mut() {
                        if cursor < total_len {
                            *dst = samples[cursor];
                            cursor += 1;
                            if cursor >= total_len && loop_on {
                                cursor = 0;
                            }
                        } else if loop_on {
                            cursor = 0;
                            *dst = samples[cursor];
                            cursor += 1;
                        } else {
                            *dst = 0.0;
                            tail_sent += 1;
                        }
                    }

                    let ph = (cursor.min(total_len) as f32) / (total_len.max(1) as f32);
                    ctrl.playhead_frac_bits.store(ph.to_bits(), Ordering::Relaxed);

                    let cur_gate_on = ctrl.gate_enabled.load(Ordering::Relaxed);
                    let cur_gate_th = ctrl.gate_threshold_db();
                    if cur_gate_on != last_gate_on || (cur_gate_th - last_gate_th).abs() > 0.05 {
                        last_gate_on = cur_gate_on;
                        last_gate_th = cur_gate_th;
                        gate_cfg.enabled = cur_gate_on;
                        gate_cfg.threshold_db = cur_gate_th;
                        gate.update_config(gate_cfg.clone());
                    }

                    let bypass = ctrl.bypass_ab.load(Ordering::Relaxed);
                    if !bypass {
                        gate.process(&mut chunk, STUDIO_SAMPLE_RATE, 1);
                        processor.process(&mut chunk, STUDIO_SAMPLE_RATE, 1);
                        limiter.process(&mut chunk, ctrl.gain_db());
                    }

                    let mut peak = 0.0f32;
                    for (idx, &s) in chunk.iter().enumerate() {
                        peak = peak.max(s.abs());
                        let pcm = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        let bytes = pcm.to_le_bytes();
                        out_bufs[i][idx * 2] = bytes[0];
                        out_bufs[i][idx * 2 + 1] = bytes[1];
                    }
                    let db = if peak < 3.2e-5 {
                        -90.0
                    } else {
                        (20.0 * peak.log10()).clamp(-90.0, 0.0)
                    };
                    smooth_out_db = if db > smooth_out_db {
                        0.7 * db + 0.3 * smooth_out_db
                    } else {
                        0.25 * db + 0.75 * smooth_out_db
                    };
                    ctrl.output_db_bits
                        .store(smooth_out_db.to_bits(), Ordering::Relaxed);

                    if (out_hdrs[i].dw_flags & WHDR_PREPARED) != 0 {
                        waveOutUnprepareHeader(hwo, &mut *out_hdrs[i], hdr_size);
                    }
                    out_hdrs[i].dw_buffer_length = BUF_BYTES as u32;
                    out_hdrs[i].dw_flags = 0;
                    if waveOutPrepareHeader(hwo, &mut *out_hdrs[i], hdr_size) == MMSYSERR_NOERROR {
                        waveOutWrite(hwo, &mut *out_hdrs[i], hdr_size);
                    }

                    if !loop_on && cursor >= total_len && tail_sent >= tail_pad_samples {
                        done_feeding = true;
                        break;
                    }
                }

                if done_feeding {
                    // Дожидаемся доигрывания оставшихся в очереди буферов и мягко завершаемся
                    let any_queued = out_hdrs.iter().any(|h| (h.dw_flags & WHDR_INQUEUE) != 0);
                    if !any_queued {
                        break;
                    }
                    thread::sleep(Duration::from_millis(8));
                } else if !fed_any {
                    thread::sleep(Duration::from_millis(4));
                }
            }

            waveOutReset(hwo);
            thread::sleep(Duration::from_millis(25));
            for h in &mut out_hdrs {
                if (h.dw_flags & WHDR_PREPARED) != 0 {
                    waveOutUnprepareHeader(hwo, &mut **h, hdr_size);
                }
            }
            waveOutClose(hwo);
        }

        finished.store(true, Ordering::Release);
    }
}
