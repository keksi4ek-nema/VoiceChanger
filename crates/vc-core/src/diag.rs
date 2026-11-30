use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;

const MAX_MEM_LOGS: usize = 500;
const MAX_LOG_FILE_BYTES: u64 = 1_048_576; // 1 МБ

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn tag(self) -> &'static str {
        match self {
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub id: u64,
    pub timestamp: String,
    pub level: LogLevel,
    pub module: String,
    pub message: String,
    pub details: Option<String>,
}

struct DiagState {
    next_id: u64,
    entries: VecDeque<LogEntry>,
    root_dir: Option<PathBuf>,
    log_file: Option<PathBuf>,
    writer_tx: Option<Sender<String>>,
}

impl DiagState {
    fn new() -> Self {
        Self {
            next_id: 1,
            entries: VecDeque::with_capacity(MAX_MEM_LOGS),
            root_dir: None,
            log_file: None,
            writer_tx: None,
        }
    }
}

fn state() -> &'static Mutex<DiagState> {
    static INSTANCE: OnceLock<Mutex<DiagState>> = OnceLock::new();
    INSTANCE.get_or_init(|| Mutex::new(DiagState::new()))
}

#[cfg(windows)]
fn current_timestamp() -> String {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        millis: u16,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetLocalTime(lp_system_time: *mut SystemTime);
    }
    let mut st = SystemTime::default();
    unsafe {
        GetLocalTime(&mut st);
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.year, st.month, st.day, st.hour, st.minute, st.second
    )
}

#[cfg(not(windows))]
fn current_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("t+{}", secs)
}

/// Инициализирует файловое логирование в `<root_dir>/logs/vc_app.log`.
pub fn init_diagnostics(root_dir: &Path) {
    let logs_dir = root_dir.join("logs");
    let _ = fs::create_dir_all(&logs_dir);
    let log_path = logs_dir.join("vc_app.log");

    // Ротация при превышении 1 МБ
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > MAX_LOG_FILE_BYTES {
            let backup = logs_dir.join("vc_app.prev.log");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(&log_path, &backup);
        }
    }

    let (tx, rx) = mpsc::channel::<String>();
    let writer_path = log_path.clone();
    let _ = thread::Builder::new()
        .name("vc-log-writer".to_string())
        .spawn(move || {
            while let Ok(line) = rx.recv() {
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&writer_path) {
                    let _ = f.write_all(line.as_bytes());
                    while let Ok(more) = rx.try_recv() {
                        let _ = f.write_all(more.as_bytes());
                    }
                }
            }
        });

    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.root_dir = Some(root_dir.to_path_buf());
    guard.log_file = Some(log_path);
    guard.writer_tx = Some(tx);
    drop(guard);
    log_info("app", "Запуск VoIceChange — система диагностики инициализирована.");
}

/// Устанавливает глобальный перехватчик паник, чтобы любая неожиданная ошибка попала в журнал.
pub fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Неизвестная паника".to_string()
        };
        log_error("panic", &payload, Some(format!("Расположение: {}", loc)));
        prev(info);
    }));
}

fn push_entry(level: LogLevel, module: &str, message: impl Into<String>, details: Option<String>) {
    let msg = message.into();
    let ts = current_timestamp();
    let writer_tx = {
        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
        let id = guard.next_id;
        guard.next_id = guard.next_id.wrapping_add(1);
        if guard.entries.len() >= MAX_MEM_LOGS {
            guard.entries.pop_front();
        }
        guard.entries.push_back(LogEntry {
            id,
            timestamp: ts.clone(),
            level,
            module: module.to_string(),
            message: msg.clone(),
            details: details.clone(),
        });
        guard.writer_tx.clone()
    };

    if let Some(tx) = writer_tx {
        let line = if let Some(ref det) = details {
            format!("[{}][{}][{}] {} | {}\n", ts, level.tag(), module, msg, det)
        } else {
            format!("[{}][{}][{}] {}\n", ts, level.tag(), module, msg)
        };
        let _ = tx.send(line);
    }
}

pub fn log_info(module: &str, message: impl Into<String>) {
    push_entry(LogLevel::Info, module, message, None);
}

pub fn log_warn(module: &str, message: impl Into<String>) {
    push_entry(LogLevel::Warn, module, message, None);
}

pub fn log_error(module: &str, message: impl Into<String>, details: Option<String>) {
    push_entry(LogLevel::Error, module, message, details);
}

pub fn recent_logs() -> Vec<LogEntry> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.entries.iter().cloned().collect()
}

pub fn error_and_warn_counts() -> (usize, usize) {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    let errs = guard
        .entries
        .iter()
        .filter(|e| e.level == LogLevel::Error)
        .count();
    let warns = guard
        .entries
        .iter()
        .filter(|e| e.level == LogLevel::Warn)
        .count();
    (errs, warns)
}

pub fn clear_logs() {
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.entries.clear();
}

pub fn log_file_path() -> Option<PathBuf> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard.log_file.clone()
}

fn read_vbcable_installer_log_tail(max_lines: usize) -> Option<String> {
    let root = {
        let guard = state().lock().unwrap_or_else(|e| e.into_inner());
        guard.root_dir.clone()
    }?;
    let path = root.join("tools").join("vbcable").join("install_vbcable.log");
    let text = fs::read_to_string(path).ok()?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let start = lines.len().saturating_sub(max_lines);
    Some(lines[start..].join("\n"))
}

/// Формирует готовый диагностический отчёт для копирования или сохранения в файл.
pub fn format_diagnostic_report(extra_summary: &str) -> String {
    let mut out = String::new();
    out.push_str("=== VoIceChange Diagnostic Report ===\n");
    out.push_str(&format!("Generated: {}\n", current_timestamp()));
    if !extra_summary.trim().is_empty() {
        out.push_str(extra_summary.trim());
        out.push('\n');
    }
    out.push_str("\n--- Application Events ---\n");
    for e in recent_logs() {
        if let Some(ref det) = e.details {
            out.push_str(&format!(
                "[{}][{}][{}] {} | {}\n",
                e.timestamp,
                e.level.tag(),
                e.module,
                e.message,
                det
            ));
        } else {
            out.push_str(&format!(
                "[{}][{}][{}] {}\n",
                e.timestamp,
                e.level.tag(),
                e.module,
                e.message
            ));
        }
    }
    if let Some(vb_tail) = read_vbcable_installer_log_tail(50) {
        out.push_str("\n--- VB-Cable Installer Log ---\n");
        out.push_str(&vb_tail);
        out.push('\n');
    }
    out
}

// =============================================================================
// 5-МИНУТНЫЙ КОЛЬЦЕВОЙ ЧЁРНЫЙ ЯЩИК (FLIGHT RECORDER — МАКС. 300 СЕК)
// =============================================================================

pub const MAX_FLIGHT_SECONDS: usize = 300; // Ровно 5 минут при шаге 1 сек

#[derive(Debug, Clone)]
pub struct FlightSample {
    pub timestamp: String,
    pub active_slot: usize,
    pub voice_name: String,
    pub voice_mod_active: bool,
    pub in_db: f32,
    pub out_db: f32,
    pub gate_open: bool,
    pub wasapi_ok: bool,
    pub delta_packets: u64,
    pub render_pad_ms: f32,
    pub drift_trims: u64,
    pub glitches: u64,
    pub block_ms: u32,
    pub s1_ms: f32,
    pub vec_ms: f32,
    pub f0_ms: f32,
    pub idx_ms: f32,
    pub s2_ms: f32,
    pub e2e_ms: f32,
    pub fifo_ms: f32,
    pub target_fifo_ms: f32,
    pub delta_underruns: u64,
    pub total_underruns: u64,
}

struct FlightState {
    samples: VecDeque<FlightSample>,
    ticks_since_flush: usize,
}

impl FlightState {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_FLIGHT_SECONDS + 2),
            ticks_since_flush: 0,
        }
    }
}

fn flight_state() -> &'static Mutex<FlightState> {
    static FLIGHT: OnceLock<Mutex<FlightState>> = OnceLock::new();
    FLIGHT.get_or_init(|| Mutex::new(FlightState::new()))
}

/// Записывает 1-секундный срез телеметрии в кольцевой буфер (макс. 5 минут = 300 записей).
/// Раз в 5 секунд (или сразу при underrun/glitch) перезаписывает компактный файл
/// `logs/flight_recorder_5min.txt` (~35 КБ, никогда не разрастается!).
pub fn record_flight_sample(mut sample: FlightSample) {
    if sample.timestamp.is_empty() {
        sample.timestamp = current_timestamp();
    }
    let urgent = sample.delta_underruns > 0 || !sample.wasapi_ok;
    let snapshot_for_disk: Option<Vec<FlightSample>> = {
        let mut g = flight_state().lock().unwrap_or_else(|e| e.into_inner());
        if g.samples.len() >= MAX_FLIGHT_SECONDS {
            g.samples.pop_front();
        }
        g.samples.push_back(sample);
        g.ticks_since_flush += 1;
        if urgent || g.ticks_since_flush >= 5 {
            g.ticks_since_flush = 0;
            Some(g.samples.iter().cloned().collect())
        } else {
            None
        }
    };

    if let Some(samples) = snapshot_for_disk {
        let root_opt = {
            let guard = state().lock().unwrap_or_else(|e| e.into_inner());
            guard.root_dir.clone()
        };
        if let Some(root) = root_opt {
            let logs_dir = root.join("logs");
            let _ = fs::create_dir_all(&logs_dir);
            let tmp_path = logs_dir.join("flight_recorder_5min.tmp");
            let dst_path = logs_dir.join("flight_recorder_5min.txt");
            let body = format_flight_samples_table(&samples);
            if fs::write(&tmp_path, body).is_ok() {
                let _ = fs::rename(&tmp_path, &dst_path);
            }
        }
    }
}

/// Количество накопленных секунд в чёрном ящике (`0..=300`).
pub fn flight_sample_count() -> usize {
    let g = flight_state().lock().unwrap_or_else(|e| e.into_inner());
    g.samples.len()
}

pub fn clear_flight_recorder() {
    let mut g = flight_state().lock().unwrap_or_else(|e| e.into_inner());
    g.samples.clear();
    g.ticks_since_flush = 0;
}

pub fn flight_recorder_file_path() -> Option<PathBuf> {
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .root_dir
        .as_ref()
        .map(|r| r.join("logs").join("flight_recorder_5min.txt"))
}

fn format_flight_samples_table(samples: &[FlightSample]) -> String {
    let mut out = String::with_capacity(samples.len() * 140 + 512);
    out.push_str(&format!(
        "=== VoIceChange 5-Min Flight Recorder ({} / {} sec) ===\n",
        samples.len(),
        MAX_FLIGHT_SECONDS
    ));
    out.push_str(&format!("Updated: {}\n", current_timestamp()));

    if !samples.is_empty() {
        let voiced: Vec<&FlightSample> = samples
            .iter()
            .filter(|s| s.voice_mod_active && s.s1_ms > 0.1)
            .collect();
        let sum_ur: u64 = samples.iter().map(|s| s.delta_underruns).sum();
        if !voiced.is_empty() {
            let n = voiced.len() as f32;
            let avg_s1 = voiced.iter().map(|s| s.s1_ms).sum::<f32>() / n;
            let avg_s2 = voiced.iter().map(|s| s.s2_ms).sum::<f32>() / n;
            let avg_e2e = voiced.iter().map(|s| s.e2e_ms).sum::<f32>() / n;
            let max_e2e = voiced.iter().map(|s| s.e2e_ms).fold(0.0f32, f32::max);
            let min_fifo = voiced
                .iter()
                .map(|s| s.fifo_ms)
                .fold(f32::INFINITY, f32::min);
            out.push_str(&format!(
                "Summary(5m): active_sec={} avg_S1={:.1}ms avg_S2={:.1}ms avg_E2E={:.1}ms max_E2E={:.1}ms min_FIFO={:.0}ms underruns_in_5m={}\n",
                voiced.len(), avg_s1, avg_s2, avg_e2e, max_e2e, min_fifo, sum_ur
            ));
        } else {
            out.push_str(&format!(
                "Summary(5m): active_sec=0 underruns_in_5m={}\n",
                sum_ur
            ));
        }
    }

    out.push_str("TIME | MODE/VOICE | IN/OUT dB GATE | S1(vec/f0/idx) S2 E2E | FIFO/TGT | UR(+d/tot) | WASAPI(pkt/pad/drf/gl)\n");
    for s in samples {
        let mode_tag = if s.voice_mod_active {
            format!("S{}:{}", s.active_slot, s.voice_name)
        } else {
            "BYPASS".to_string()
        };
        let gate_tag = if s.gate_open { "ON " } else { "OFF" };
        let w_tag = if s.wasapi_ok { "OK" } else { "NO" };
        let time_short = s.timestamp.split_whitespace().last().unwrap_or(&s.timestamp);
        out.push_str(&format!(
            "{} | {:<18} | {:>5.1}/{:>5.1} {} | S1={:>5.1}({:>4.0}/{:>4.0}/{:>3.0}) S2={:>4.1} E2E={:>5.1} | {:>3.0}/{:>3.0}ms | +{:>3}/{:<5} | {} p+{} pad={:.0}ms d={} g={}\n",
            time_short,
            mode_tag,
            s.in_db,
            s.out_db,
            gate_tag,
            s.s1_ms,
            s.vec_ms,
            s.f0_ms,
            s.idx_ms,
            s.s2_ms,
            s.e2e_ms,
            s.fifo_ms,
            s.target_fifo_ms,
            s.delta_underruns,
            s.total_underruns,
            w_tag,
            s.delta_packets,
            s.render_pad_ms,
            s.drift_trims,
            s.glitches
        ));
    }
    out
}

/// Формирует полный диагностический файл за последние 5 минут работы приложения
/// (конфигурация + 5-минутная посекундная телеметрия + события приложения + лог VB-Cable).
pub fn format_flight_recorder_report(extra_summary: &str) -> String {
    let mut out = format_diagnostic_report(extra_summary);
    let samples: Vec<FlightSample> = {
        let g = flight_state().lock().unwrap_or_else(|e| e.into_inner());
        g.samples.iter().cloned().collect()
    };
    out.push('\n');
    out.push_str(&format_flight_samples_table(&samples));
    out
}
