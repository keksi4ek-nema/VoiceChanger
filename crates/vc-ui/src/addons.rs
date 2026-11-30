use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use serde::{Deserialize, Serialize};
use vc_core::{ConfigStore, VoiceEngineConfig, VoiceProfile};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub const VBCABLE_OFFICIAL_URL: &str = "https://vb-audio.com/Cable/";
pub const VBCABLE_LICENSING_URL: &str = "https://vb-audio.com/Services/licensing.htm";
pub const PROJECT_GITHUB_URL: &str = "https://github.com/keksi4ek-nema/VoiceChanger";
pub const DEFAULT_CONVERTER_ZIP_URL: &str =
    "https://github.com/keksi4ek-nema/VoiceChanger/releases/download/v1.0.0/rvc-converter-addon-v1.zip";
pub const DEFAULT_CONVERTER_ZIP_SHA256: &str =
    "5f712d13e9f9260d0f7de662a78af66318bf6f7bbc2977d5335f3ac5a2b6f7f8";

/// Встроенные адреса базового движка реалистичных голосов (используются, даже если каталог ещё не обновлён).
pub fn default_base_models() -> Vec<CatalogBaseModel> {
    vec![
        CatalogBaseModel {
            filename: "vec-768-layer-12.onnx".to_string(),
            name: "Модуль распознавания речи (ContentVec)".to_string(),
            description: "Базовый компонент движка реалистичных голосов.".to_string(),
            size_mb: 360.0,
            url: "https://github.com/keksi4ek-nema/VoiceChanger/releases/download/v1.0.0/vec-768-layer-12.onnx".to_string(),
            sha256: Some("a374bb947901478d78d081a21dc5e033e8be9a68b0361d85fae58c283b4cf325".to_string()),
        },
        CatalogBaseModel {
            filename: "rmvpe.onnx".to_string(),
            name: "Модуль интонации (RMVPE)".to_string(),
            description: "Компонент точной передачи высоты и интонаций голоса.".to_string(),
            size_mb: 173.0,
            url: "https://github.com/keksi4ek-nema/VoiceChanger/releases/download/v1.0.0/rmvpe.onnx".to_string(),
            sha256: Some("5370e71ac80af8b4b7c793d27efd51fd8bf962de3a7ede0766dac0befa3660fd".to_string()),
        },
    ]
}

/// Открывает URL в браузере пользователя по умолчанию.
pub fn open_url_in_browser(url: &str) {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.args(["/C", "start", "", url]);
        cmd.creation_flags(CREATE_NO_WINDOW);
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("xdg-open").arg(url).spawn();
    }
}

/// Запись о базовой нейросети RVC (`ContentVec` / `RMVPE`) в каталоге.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogBaseModel {
    pub filename: String,
    pub name: String,
    #[allow(dead_code)]
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub size_mb: f32,
    pub url: String,
    /// SHA-256 файла (64 hex-символа). Скачанный файл с другой суммой удаляется.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Запись о готовом голосе в каталоге GitHub.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogVoiceItem {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub tech_details: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub size_mb: f32,
    /// Прямой URL на `.onnx` ИЛИ на `.zip`-архив (внутри `.onnx` + опционально `.vcidx` / `.meta.json`).
    pub model_url: String,
    /// SHA-256 файла по `model_url` (`.onnx` или `.zip`).
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub index_url: Option<String>,
    /// SHA-256 файла по `index_url`.
    #[serde(default)]
    pub index_sha256: Option<String>,
    #[serde(default)]
    pub meta_url: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub pitch_semitones: i32,
    #[serde(default = "default_cat_index_rate")]
    pub index_rate: f32,
    #[serde(default = "default_cat_protect")]
    pub protect: f32,
    #[serde(default = "default_cat_sr")]
    pub sample_rate: u32,
    #[serde(default = "default_cat_ver")]
    pub version: String,
    #[serde(default = "default_cat_true")]
    pub has_f0: bool,
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_cat_index_rate() -> f32 {
    0.55
}
fn default_cat_protect() -> f32 {
    0.35
}
fn default_cat_sr() -> u32 {
    48_000
}
fn default_cat_ver() -> String {
    "v2".to_string()
}
fn default_cat_true() -> bool {
    true
}

/// Корневой JSON-каталог дополнений (`catalog/voices_catalog.json`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct VoiceCatalog {
    #[allow(dead_code)]
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub repo_url: String,
    #[serde(default)]
    pub converter_zip_url: Option<String>,
    /// SHA-256 архива конвертера.
    #[serde(default)]
    pub converter_zip_sha256: Option<String>,
    #[serde(default)]
    pub base_models: Vec<CatalogBaseModel>,
    #[serde(default)]
    pub voices: Vec<CatalogVoiceItem>,
}

/// Статус опционального дополнения «Конвертер голосов (.pth -> .onnx)».
#[derive(Debug, Clone, Default)]
pub struct ConverterAddonStatus {
    pub scripts_present: bool,
    pub venv_present: bool,
    pub python_available: bool,
}

impl ConverterAddonStatus {
    pub fn is_ready(&self) -> bool {
        self.scripts_present && self.venv_present
    }
}

/// Мгновенная проверка статуса конвертера (< 0.1 мс, без запуска дочерних процессов на GUI-потоке!).
pub fn check_converter_status(root_dir: &Path, python_available: bool) -> ConverterAddonStatus {
    let conv_dir = root_dir.join("tools").join("rvc-converter");
    let scripts_present = conv_dir.join("convert.py").exists();
    let venv_dir = conv_dir.join("venv");
    let venv_py_exists = venv_dir.join("Scripts").join("python.exe").exists();
    let deps_present = venv_dir.join(".vc_deps_ok").is_file();
    let venv_present = venv_py_exists && deps_present;
    ConverterAddonStatus {
        scripts_present,
        venv_present,
        python_available,
    }
}

/// Фоновая проверка наличия Python 3 в PATH — никогда не тормозит интерфейс!
pub fn spawn_detect_system_python(flag: Arc<AtomicBool>) {
    let _ = thread::Builder::new()
        .name("vc-detect-python".to_string())
        .spawn(move || {
            let found = detect_system_python().is_some();
            flag.store(found, Ordering::Release);
        });
}

/// Проверяет, установлены ли базовые нейросети RVC (`vec-768-layer-12.onnx` и `rmvpe.onnx`).
pub fn check_base_models_present(root_dir: &Path) -> (bool, bool) {
    let base = root_dir.join("models").join("base");
    let exe_base = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("models").join("base")));
    let has_file = |name: &str| -> bool {
        base.join(name).is_file()
            || exe_base.as_ref().is_some_and(|d| d.join(name).is_file())
    };
    (has_file("vec-768-layer-12.onnx"), has_file("rmvpe.onnx"))
}

fn detect_system_python() -> Option<(&'static str, Vec<&'static str>)> {
    for (exe, args) in [("py", vec!["-3"]), ("python", vec![]), ("python3", vec![])] {
        let mut cmd = Command::new(exe);
        cmd.args(&args).arg("--version");
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(st) = cmd.status() {
            if st.success() {
                return Some((exe, args));
            }
        }
    }
    None
}

/// Общее состояние фоновой задачи на вкладке «Дополнения».
#[derive(Debug, Clone, Default)]
pub struct AddonJobState {
    pub running: bool,
    pub title: String,
    pub progress_text: String,
    pub progress: Option<f32>,
    pub logs: Vec<String>,
    pub finished_ok: Option<bool>,
    pub reload_voices_needed: bool,
    pub restart_hint: bool,
}

/// Состояние загрузки каталога голосов с GitHub.
#[derive(Debug, Clone, Default)]
pub struct CatalogFetchState {
    pub loading: bool,
    pub loaded_from_remote: bool,
    pub error: Option<String>,
    pub catalog: Option<VoiceCatalog>,
}

fn push_job_log(state: &Arc<Mutex<AddonJobState>>, line: impl Into<String>) {
    let msg = line.into();
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.progress_text = msg.clone();
    g.logs.push(msg);
    if g.logs.len() > 250 {
        let drain_n = g.logs.len() - 250;
        g.logs.drain(..drain_n);
    }
}

fn push_job_log_silent(state: &Arc<Mutex<AddonJobState>>, line: impl Into<String>) {
    let msg = line.into();
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.logs.push(msg);
    if g.logs.len() > 250 {
        let drain_n = g.logs.len() - 250;
        g.logs.drain(..drain_n);
    }
}

fn set_job_progress(state: &Arc<Mutex<AddonJobState>>, value: Option<f32>) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.progress = value.map(|v| v.clamp(0.0, 1.0));
}

fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

/// ID голоса из каталога приходит из сети (и адрес каталога можно заменить в настройках),
/// поэтому в пути файловой системы допускаем только безопасные символы —
/// иначе запись вроде `../../x` выведет файлы за пределы `models/voices`.
fn is_safe_voice_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Проверка имени, введённого пользователем вручную: оно становится именем папки,
/// поэтому запрещаем разделители пути, `..` и символы, недопустимые в Windows.
fn is_safe_path_component(name: &str) -> bool {
    let t = name.trim();
    !t.is_empty()
        && t.chars().count() <= 64
        && t != "."
        && t != ".."
        && !t.ends_with('.')
        && !t
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
}

/// `true` — устанавливать файлы без контрольной суммы в каталоге запрещено.
/// Включите, когда во всех записях каталога проставлены sha256 (см. `tools/update_catalog_hashes.py`).
const REQUIRE_CHECKSUMS: bool = true;

/// Сверяет SHA-256 скачанного файла с суммой из каталога. При несовпадении файл удаляется.
fn verify_download(
    path: &Path,
    expected: Option<&str>,
    label: &str,
    state: &Arc<Mutex<AddonJobState>>,
) -> Result<(), String> {
    let declared = expected.map(|s| s.trim()).filter(|s| !s.is_empty());
    let Some(declared) = declared else {
        if REQUIRE_CHECKSUMS {
            let _ = fs::remove_file(path);
            return Err(format!(
                "Для «{}» в каталоге не указана контрольная сумма SHA-256 — установка запрещена.",
                label
            ));
        }
        push_job_log(
            state,
            format!("Внимание: для «{}» не указана контрольная сумма — целостность не проверена.", label),
        );
        vc_core::log_warn("addons", format!("Нет SHA-256 для «{}» — файл не проверен.", label));
        return Ok(());
    };
    let Some(exp) = vc_core::normalize_sha256(declared) else {
        let _ = fs::remove_file(path);
        return Err(format!("Некорректная контрольная сумма SHA-256 в каталоге для «{}».", label));
    };
    push_job_log(state, format!("Проверка контрольной суммы: {}...", label));
    let actual = vc_core::sha256_file(path)?;
    if actual != exp {
        let _ = fs::remove_file(path);
        vc_core::log_error(
            "addons",
            format!("Контрольная сумма не совпала: {}", label),
            Some(format!("ожидалось {}, получено {}", exp, actual)),
        );
        return Err(format!(
            "Контрольная сумма файла «{}» не совпала — файл повреждён или подменён и был удалён.",
            label
        ));
    }
    Ok(())
}

/// Скачивать разрешаем только по HTTPS (и не принимаем строки, похожие на ключи командной строки).
fn ensure_https(url: &str) -> Result<(), String> {
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        Ok(())
    } else {
        Err(format!("Разрешены только HTTPS-ссылки, получено: {}", url))
    }
}

/// Надёжно скачивает файл по HTTPS: сначала через встроенный в Windows `curl.exe`,
/// при неудаче — через PowerShell `System.Net.WebClient` (TLS 1.2/1.3).
fn download_url_to_file(url: &str, dest: &Path) -> Result<(), String> {
    download_url_to_file_progress(url, dest, None, None, (0.0, 1.0))
}

fn download_url_to_file_progress(
    url: &str,
    dest: &Path,
    expected_bytes: Option<u64>,
    state: Option<&Arc<Mutex<AddonJobState>>>,
    progress_range: (f32, f32),
) -> Result<(), String> {
    ensure_https(url)?;
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("Не удалось создать папку {}: {}", parent.display(), e))?;
    }
    let tmp = dest.with_extension("download.tmp");
    let _ = fs::remove_file(&tmp);

    // Попытка 1: системный curl.exe (есть в Windows 10 1803+ и Windows 11)
    let mut curl = Command::new("curl.exe");
    curl.args([
        "-fL",
        "--retry",
        "2",
        "--connect-timeout",
        "12",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "-A",
        "VoIceChange-Manager/1.0",
        "-o",
    ])
    .arg(&tmp)
    .arg(url)
    .stdout(Stdio::null())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        curl.creation_flags(CREATE_NO_WINDOW);
    }

    if let Ok(mut child) = curl.spawn() {
        let (p0, p1) = progress_range;
        loop {
            if let (Some(st), Some(total)) = (state, expected_bytes.filter(|&b| b > 0)) {
                let cur = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
                let frac = (cur as f32 / total as f32).clamp(0.0, 0.99);
                set_job_progress(st, Some(p0 + (p1 - p0) * frac));
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    if status.success()
                        && tmp.exists()
                        && fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0) > 0
                    {
                        if let Some(st) = state {
                            set_job_progress(st, Some(p1));
                        }
                        let _ = fs::remove_file(dest);
                        fs::rename(&tmp, dest).map_err(|e| {
                            format!("Не удалось сохранить файл {}: {}", dest.display(), e)
                        })?;
                        return Ok(());
                    }
                    break;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(150)),
                Err(_) => break,
            }
        }
    }
    let _ = fs::remove_file(&tmp);

    // Попытка 2: PowerShell WebClient (резервный канал)
    let ps_cmd = format!(
        "$ErrorActionPreference='Stop'; \
         try {{ [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor 12288 }} catch {{ [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 }}; \
         $wc = New-Object System.Net.WebClient; \
         $wc.Headers.Add('User-Agent','VoIceChange-Manager/1.0'); \
         $wc.DownloadFile('{}', '{}')",
        ps_single_quote(url),
        ps_single_quote(&tmp.display().to_string()),
    );
    let mut ps = Command::new("powershell.exe");
    ps.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        ps.creation_flags(CREATE_NO_WINDOW);
    }

    let out = ps
        .output()
        .map_err(|e| format!("Не удалось запустить загрузчик: {}", e))?;
    if !out.status.success() || !tmp.exists() {
        let stderr = compact_single_line(&String::from_utf8_lossy(&out.stderr));
        let _ = fs::remove_file(&tmp);
        return Err(if stderr.is_empty() {
            format!("Ошибка скачивания {}", url)
        } else {
            format!("Ошибка скачивания {}: {}", url, stderr)
        });
    }
    let _ = fs::remove_file(dest);
    fs::rename(&tmp, dest)
        .map_err(|e| format!("Не удалось переместить загруженный файл: {}", e))?;
    Ok(())
}

fn compact_single_line(raw: &str) -> String {
    raw.lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("нет ответа сервера")
        .chars()
        .take(180)
        .collect()
}

fn download_url_to_string(url: &str) -> Result<String, String> {
    ensure_https(url)?;
    let mut curl = Command::new("curl.exe");
    curl.args([
        "-fsSL",
        "--connect-timeout",
        "6",
        "--max-time",
        "10",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "-A",
        "VoIceChange-Manager/1.0",
        url,
    ])
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        curl.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(out) = curl.output() {
        if out.status.success() {
            return String::from_utf8(out.stdout)
                .map_err(|e| format!("Некорректная кодировка UTF-8: {}", e));
        }
        let curl_err = compact_single_line(&String::from_utf8_lossy(&out.stderr));
        // Если сервер уже ответил HTTP 404/403 — нет смысла тратить время на повторный PowerShell
        if curl_err.contains("404") || curl_err.contains("403") {
            return Err(curl_err);
        }
    }

    let ps_cmd = format!(
        "$ErrorActionPreference='Stop'; \
         [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         try {{ [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor 12288 }} catch {{ [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 }}; \
         try {{ \
           $wc = New-Object System.Net.WebClient; \
           $wc.Encoding = [System.Text.Encoding]::UTF8; \
           $wc.Headers.Add('User-Agent','VoIceChange-Manager/1.0'); \
           Write-Output ($wc.DownloadString('{}')); \
         }} catch {{ \
           [Console]::Error.WriteLine($_.Exception.Message); exit 1; \
         }}",
        ps_single_quote(url),
    );
    let mut ps = Command::new("powershell.exe");
    ps.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        ps.creation_flags(CREATE_NO_WINDOW);
    }
    let out = ps
        .output()
        .map_err(|e| format!("Не удалось запустить сетевой загрузчик: {}", e))?;
    if !out.status.success() {
        let stderr = compact_single_line(&String::from_utf8_lossy(&out.stderr));
        return Err(stderr);
    }
    String::from_utf8(out.stdout).map_err(|e| format!("Некорректная кодировка каталога: {}", e))
}

fn extract_zip_archive(zip_path: &Path, dst_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_dir)
        .map_err(|e| format!("Не удалось создать папку {}: {}", dst_dir.display(), e))?;
    // Распаковка с проверкой каждого пути: запись в архиве вида `..\..\x` не должна выйти за пределы папки назначения.
    let ps_cmd = format!(
        r#"$ErrorActionPreference='Stop'; Add-Type -AssemblyName System.IO.Compression.FileSystem; $dst=[IO.Path]::GetFullPath('{dst}'); if(-not $dst.EndsWith('\')){{ $dst+='\' }}; $zip=[IO.Compression.ZipFile]::OpenRead('{zip}'); try {{ foreach($e in $zip.Entries){{ $t=[IO.Path]::GetFullPath([IO.Path]::Combine($dst,$e.FullName)); if(-not $t.StartsWith($dst,[StringComparison]::OrdinalIgnoreCase)){{ throw ('Unsafe path in archive: '+$e.FullName) }}; if($e.FullName.EndsWith('/')){{ [IO.Directory]::CreateDirectory($t) | Out-Null }} else {{ [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($t)) | Out-Null; [IO.Compression.ZipFileExtensions]::ExtractToFile($e,$t,$true) }} }} }} finally {{ $zip.Dispose() }}"#,
        zip = ps_single_quote(&zip_path.display().to_string()),
        dst = ps_single_quote(&dst_dir.display().to_string()),
    );
    let mut ps = Command::new("powershell.exe");
    ps.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        ps.creation_flags(CREATE_NO_WINDOW);
    }
    let out = ps
        .output()
        .map_err(|e| format!("Не удалось запустить распаковку архива: {}", e))?;
    if !out.status.success() {
        let stderr = compact_single_line(&String::from_utf8_lossy(&out.stderr));
        return Err(format!("Ошибка распаковки ZIP: {}", stderr));
    }
    Ok(())
}

/// Читает каталог, поставляемый вместе с программой (`catalog/voices_catalog.json`). Сеть не используется.
pub fn load_local_catalog(root_dir: &Path) -> Result<VoiceCatalog, String> {
    let path = root_dir.join("catalog").join("voices_catalog.json");
    let text = fs::read_to_string(&path)
        .map_err(|e| format!("Не удалось прочитать {}: {}", path.display(), e))?;
    serde_json::from_str::<VoiceCatalog>(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Ошибка формата {}: {}", path.display(), e))
}

/// Показывает встроенный каталог без обращения к интернету (файл крошечный — читается мгновенно).
pub fn load_local_catalog_into(root_dir: &Path, state: &Arc<Mutex<CatalogFetchState>>) {
    let res = load_local_catalog(root_dir);
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.loading = false;
    g.loaded_from_remote = false;
    match res {
        Ok(cat) => {
            g.error = None;
            g.catalog = Some(cat);
        }
        Err(e) => {
            vc_core::log_warn("addons", format!("Встроенный каталог недоступен: {}", e));
            g.catalog = None;
            g.error = Some(
                "Встроенный каталог не найден. Нажмите «Обновить каталог», чтобы загрузить список из интернета."
                    .to_string(),
            );
        }
    }
}

/// Обновляет каталог из интернета — ТОЛЬКО по нажатию пользователя «Обновить каталог» (в фоне).
/// Если сеть недоступна, остаётся встроенный каталог.
pub fn spawn_fetch_catalog(
    root_dir: PathBuf,
    catalog_url: String,
    state: Arc<Mutex<CatalogFetchState>>,
) {
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.loading = true;
        g.error = None;
    }

    let _ = thread::Builder::new()
        .name("vc-catalog-fetch".to_string())
        .spawn(move || {
            let remote_res = if !catalog_url.trim().is_empty() {
                download_url_to_string(catalog_url.trim()).and_then(|json| {
                    serde_json::from_str::<VoiceCatalog>(&json)
                        .map_err(|e| format!("Ошибка формата voices_catalog.json: {}", e))
                })
            } else {
                Err("URL каталога пуст".to_string())
            };

            match remote_res {
                Ok(cat) => {
                    vc_core::log_info(
                        "addons",
                        format!(
                            "Каталог голосов загружен с GitHub ({} моделей).",
                            cat.voices.len()
                        ),
                    );
                    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                    g.loading = false;
                    g.loaded_from_remote = true;
                    g.error = None;
                    g.catalog = Some(cat);
                }
                Err(remote_err) => {
                    vc_core::log_warn(
                        "addons",
                        format!("Онлайн-каталог недоступен: {}", remote_err),
                    );
                    // Сеть недоступна — не оставляем пользователя без списка: показываем встроенный каталог.
                    match load_local_catalog(&root_dir) {
                        Ok(local) => {
                            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                            g.loading = false;
                            g.loaded_from_remote = false;
                            g.catalog = Some(local);
                            g.error = None;
                        }
                        Err(_) => {
                            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                            g.loading = false;
                            g.loaded_from_remote = false;
                            g.catalog = None;
                            g.error = Some(
                                "Не можем связаться с сервером каталога. Проверьте подключение к интернету и нажмите «Обновить каталог»."
                                    .to_string(),
                            );
                        }
                    }
                }
            }
        });
}

/// Скачивает и устанавливает готовый голос из GitHub-каталога в `models/voices/<id>/`
/// и автоматически регистрирует его в `config/voices.yaml`.
pub fn spawn_install_catalog_voice(
    root_dir: PathBuf,
    item: CatalogVoiceItem,
    state: Arc<Mutex<AddonJobState>>,
) {
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.title = format!("Установка голоса «{}»", item.name);
        g.progress_text = "Подготовка к загрузке...".to_string();
        g.logs.clear();
        g.finished_ok = None;
        g.reload_voices_needed = false;
        g.restart_hint = false;
    }

    let state_err = Arc::clone(&state);
    let spawn_res = thread::Builder::new()
        .name(format!("vc-install-voice-{}", item.id))
        .spawn(move || {
            let res = install_catalog_voice_blocking(&root_dir, &item, &state);
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
            match res {
                Ok(()) => {
                    g.finished_ok = Some(true);
                    g.reload_voices_needed = true;
                    g.progress_text =
                        format!("Голос «{}» успешно установлен и готов к работе!", item.name);
                    vc_core::log_info(
                        "addons",
                        format!("Установлен голос '{}' из каталога GitHub.", item.name),
                    );
                }
                Err(err) => {
                    g.finished_ok = Some(false);
                    g.progress_text = format!("Ошибка: {}", err);
                    g.logs.push(format!("ОШИБКА: {}", err));
                    vc_core::log_error(
                        "addons",
                        format!("Не удалось установить голос '{}'", item.name),
                        Some(err),
                    );
                }
            }
        });

    if let Err(e) = spawn_res {
        let mut g = state_err.lock().unwrap_or_else(|e| e.into_inner());
        g.running = false;
        g.finished_ok = Some(false);
        g.progress_text = format!("Не удалось запустить поток загрузки: {}", e);
    }
}

fn find_file_with_ext(dir: &Path, ext: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() {
            if p.extension()
                .and_then(|e| e.to_str())
                .map(|s| s.eq_ignore_ascii_case(ext))
                .unwrap_or(false)
            {
                return Some(p);
            }
        } else if p.is_dir() {
            if let Some(found) = find_file_with_ext(&p, ext) {
                return Some(found);
            }
        }
    }
    None
}

fn install_catalog_voice_blocking(
    root_dir: &Path,
    item: &CatalogVoiceItem,
    state: &Arc<Mutex<AddonJobState>>,
) -> Result<(), String> {
    if !is_safe_voice_id(&item.id) {
        return Err(format!(
            "Недопустимый идентификатор голоса в каталоге: «{}» (разрешены латинские буквы, цифры, «_» и «-»).",
            item.id
        ));
    }
    let voice_dir = root_dir.join("models").join("voices").join(&item.id);
    fs::create_dir_all(&voice_dir)
        .map_err(|e| format!("Не удалось создать папку модели: {}", e))?;
    set_job_progress(state, Some(0.02));
    let expected_bytes = (item.size_mb > 0.1).then_some((item.size_mb * 1024.0 * 1024.0) as u64);

    let (final_onnx_path, final_idx_path) =
        if item.model_url.to_ascii_lowercase().ends_with(".zip") {
            let zip_dst = voice_dir.join("voice_pack.zip");
            push_job_log(
                state,
                format!("Скачивание архива модели ({:.0} МБ)...", item.size_mb),
            );
            download_url_to_file_progress(&item.model_url, &zip_dst, expected_bytes, Some(state), (0.05, 0.85))?;
            verify_download(&zip_dst, item.sha256.as_deref(), &item.name, state)?;
            push_job_log(state, "Распаковка архива модели...");
            extract_zip_archive(&zip_dst, &voice_dir)?;
            let _ = fs::remove_file(&zip_dst);

            let onnx = find_file_with_ext(&voice_dir, "onnx")
                .ok_or_else(|| "В скачанном архиве не найден файл модели .onnx".to_string())?;
            let idx = find_file_with_ext(&voice_dir, "vcidx");
            (Some(onnx), idx)
        } else {
            let onnx_dst = voice_dir.join(format!("{}.onnx", item.id));
            push_job_log(
                state,
                format!("Скачивание нейросети ({:.0} МБ)...", item.size_mb),
            );
            download_url_to_file_progress(&item.model_url, &onnx_dst, expected_bytes, Some(state), (0.05, 0.82))?;
            verify_download(&onnx_dst, item.sha256.as_deref(), &item.name, state)?;

            if let Some(ref meta_url) = item.meta_url {
                if !meta_url.trim().is_empty() {
                    push_job_log(state, "Скачивание метаданных модели (.meta.json)...");
                    let meta_dst = voice_dir.join(format!("{}.meta.json", item.id));
                    let _ = download_url_to_file(meta_url, &meta_dst);
                }
            }
            let mut idx_opt = None;
            if let Some(ref idx_url) = item.index_url {
                if !idx_url.trim().is_empty() {
                    push_job_log(state, "Скачивание файла оттенков тембра (.vcidx)...");
                    let idx_dst = voice_dir.join(format!("{}.vcidx", item.id));
                    download_url_to_file_progress(idx_url, &idx_dst, None, Some(state), (0.82, 0.92))?;
                    verify_download(&idx_dst, item.index_sha256.as_deref(), "индекс тембра (.vcidx)", state)?;
                    idx_opt = Some(idx_dst);
                }
            }
            (Some(onnx_dst), idx_opt)
        };

    let mut rel_icon_path: Option<String> = None;
    if let Some(ref icon_url) = item.icon_url {
        if !icon_url.trim().is_empty() {
            let icons_dir = root_dir.join("assets").join("icons");
            let _ = fs::create_dir_all(&icons_dir);
            let icon_dst = icons_dir.join(format!("{}.png", item.id));
            if download_url_to_file(icon_url, &icon_dst).is_ok() {
                rel_icon_path = Some(format!("assets/icons/{}.png", item.id));
            }
        }
    }

    let onnx_full = final_onnx_path.ok_or_else(|| "Файл модели .onnx не найден".to_string())?;
    let rel_model = onnx_full
        .strip_prefix(root_dir)
        .unwrap_or(&onnx_full)
        .to_string_lossy()
        .replace('\\', "/");
    let rel_index = final_idx_path.map(|p| {
        p.strip_prefix(root_dir)
            .unwrap_or(&p)
            .to_string_lossy()
            .replace('\\', "/")
    });

    push_job_log(state, "Регистрация голоса в config/voices.yaml...");
    set_job_progress(state, Some(0.96));
    let store = ConfigStore::new(root_dir);
    let mut cfg = store.load_or_init()?;
    let profile = VoiceProfile {
        id: item.id.clone(),
        name: item.name.clone(),
        icon_path: rel_icon_path,
        gain_db: 0.0,
        engine: VoiceEngineConfig::RvcOnnx {
            model_path: rel_model,
            index_path: rel_index,
            pitch_semitones: item.pitch_semitones,
            index_rate: item.index_rate,
            protect: item.protect,
            sample_rate: item.sample_rate,
            version: item.version.clone(),
            has_f0: item.has_f0,
        },
    };
    if let Some(existing) = cfg.voices.iter_mut().find(|v| v.id == item.id) {
        *existing = profile;
    } else {
        cfg.voices.push(profile);
    }
    store.save_voices(&cfg.voices)?;
    set_job_progress(state, Some(1.0));
    Ok(())
}

/// Скачивает отсутствующие базовые нейросети RVC (`vec-768-layer-12.onnx`, `rmvpe.onnx`).
pub fn spawn_install_base_models(
    root_dir: PathBuf,
    models: Vec<CatalogBaseModel>,
    state: Arc<Mutex<AddonJobState>>,
) {
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.title = "Установка движка реалистичных голосов".to_string();
        g.progress_text = "Подготовка...".to_string();
        g.progress = Some(0.0);
        g.logs.clear();
        g.finished_ok = None;
        g.reload_voices_needed = false;
        g.restart_hint = false;
    }

    let state_err = Arc::clone(&state);
    let spawn_res = thread::Builder::new()
        .name("vc-install-base-models".to_string())
        .spawn(move || {
            let base_dir = root_dir.join("models").join("base");
            let mut err_opt: Option<String> = None;
            let total_models = models.len().max(1) as f32;
            for (idx, m) in models.iter().enumerate() {
                let p0 = idx as f32 / total_models;
                let p1 = (idx + 1) as f32 / total_models;
                let dst = base_dir.join(&m.filename);
                if dst.exists() {
                    push_job_log(&state, format!("Уже установлено: {}", m.filename));
                    set_job_progress(&state, Some(p1));
                    continue;
                }
                push_job_log(
                    &state,
                    format!("Скачивание {} ({:.0} МБ)...", m.name, m.size_mb),
                );
                let exp_bytes = (m.size_mb > 0.1).then_some((m.size_mb * 1024.0 * 1024.0) as u64);
                if let Err(e) = download_url_to_file_progress(&m.url, &dst, exp_bytes, Some(&state), (p0, p1)) {
                    err_opt = Some(e);
                    break;
                }
                if let Err(e) = verify_download(&dst, m.sha256.as_deref(), &m.name, &state) {
                    err_opt = Some(e);
                    break;
                }
            }
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
            match err_opt {
                None => {
                    g.finished_ok = Some(true);
                    g.progress = Some(1.0);
                    g.restart_hint = true;
                    g.progress_text =
                        "Движок реалистичных голосов установлен! Перезапустите приложение для его активации."
                            .to_string();
                    vc_core::log_info("addons", "Базовые модели RVC успешно скачаны.");
                }
                Some(e) => {
                    g.finished_ok = Some(false);
                    g.progress = None;
                    g.progress_text = format!("Ошибка: {}", e);
                    g.logs.push(format!("ОШИБКА: {}", e));
                    vc_core::log_error("addons", "Ошибка скачивания базовых моделей RVC", Some(e));
                }
            }
        });

    if let Err(e) = spawn_res {
        let mut g = state_err.lock().unwrap_or_else(|e| e.into_inner());
        g.running = false;
        g.finished_ok = Some(false);
        g.progress = None;
        g.progress_text = format!("Не удалось запустить загрузку: {}", e);
    }
}

/// Устанавливает опциональный модуль «Конвертер голосов (.pth -> .onnx)»
/// в изолированное окружение `tools/rvc-converter/venv` (не затрагивая системный Python!).
pub fn spawn_install_converter_addon(
    root_dir: PathBuf,
    converter_zip_url: Option<String>,
    converter_zip_sha256: Option<String>,
    state: Arc<Mutex<AddonJobState>>,
) {
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.title = "Установка модуля «Конвертер готовых моделей голосов»".to_string();
        g.progress_text = "Проверка Python 3...".to_string();
        g.progress = Some(0.02);
        g.logs.clear();
        g.finished_ok = None;
        g.reload_voices_needed = false;
        g.restart_hint = false;
    }

    let state_err = Arc::clone(&state);
    let spawn_res = thread::Builder::new()
        .name("vc-install-converter".to_string())
        .spawn(move || {
            let res = install_converter_blocking(
                &root_dir,
                converter_zip_url.as_deref(),
                converter_zip_sha256.as_deref(),
                &state,
            );
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
            match res {
                Ok(()) => {
                    g.finished_ok = Some(true);
                    g.progress = Some(1.0);
                    g.progress_text =
                        "Модуль «Конвертер готовых моделей голосов» установлен! Теперь можно подключать сторонние обученные модели во вкладке «Голоса»."
                            .to_string();
                    vc_core::log_info("addons", "Опциональный конвертер RVC успешно установлен.");
                }
                Err(e) => {
                    g.finished_ok = Some(false);
                    g.progress = None;
                    g.progress_text = format!("Ошибка установки конвертера: {}", e);
                    g.logs.push(format!("ОШИБКА: {}", e));
                    vc_core::log_error("addons", "Не удалось установить конвертер RVC", Some(e));
                }
            }
        });

    if let Err(e) = spawn_res {
        let mut g = state_err.lock().unwrap_or_else(|e| e.into_inner());
        g.running = false;
        g.finished_ok = Some(false);
        g.progress = None;
        g.progress_text = format!("Не удалось запустить поток установки: {}", e);
    }
}

/// Построчно читает stdout/stderr дочернего процесса в байтах без обрыва канала на cp1251/не-UTF-8.
pub(crate) fn read_pipe_lines_lossy<R: std::io::Read, F: FnMut(String)>(reader: R, mut on_line: F) {
    let mut br = BufReader::new(reader);
    let mut buf = Vec::with_capacity(256);
    loop {
        buf.clear();
        match br.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let raw = String::from_utf8_lossy(&buf);
                let cleaned = raw.trim_end_matches(&['\r', '\n'][..]);
                let display = cleaned
                    .rsplit('\r')
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or(cleaned);
                on_line(display.to_string());
            }
            Err(_) => break,
        }
    }
}

fn run_cmd_stream_logs(
    mut cmd: Command,
    state: &Arc<Mutex<AddonJobState>>,
    step_label: &str,
    progress_cap: Option<f32>,
) -> Result<(), String> {
    // Гарантируем UTF-8 и немедленный вывод для Python/pip даже при кириллице в пути профиля Windows
    cmd.env("PYTHONUTF8", "1")
        .env("PYTHONIOENCODING", "utf-8:replace")
        .env("PYTHONUNBUFFERED", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{}: не удалось запустить процесс ({})", step_label, e))?;

    let stderr_handle = child.stderr.take().map(|stderr| {
        let state_err = Arc::clone(state);
        std::thread::spawn(move || {
            let mut primary_err = String::new();
            let mut fallback_err = String::new();
            read_pipe_lines_lossy(stderr, |line| {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    return;
                }
                push_job_log_silent(&state_err, format!("[stderr] {}", line));
                let lower = trimmed.to_ascii_lowercase();
                let is_notice = lower.starts_with("[notice]")
                    || lower.starts_with("warning:")
                    || lower.contains("a new release of pip is available");
                if lower.starts_with("error:") || lower.contains("no matching distribution") {
                    primary_err = trimmed.to_string();
                } else if !is_notice {
                    fallback_err = trimmed.to_string();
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
                push_job_log_silent(state, line);
                if let Some(cap) = progress_cap {
                    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
                    let cur = g.progress.unwrap_or(0.0);
                    let next = (cur + 0.015).min(cap);
                    g.progress = Some(next);
                }
            }
        });
    }

    let last_err = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let ok = child.wait().map(|s| s.success()).unwrap_or(false);
    if !ok {
        return Err(if last_err.is_empty() {
            format!("{} завершился с ошибкой", step_label)
        } else {
            format!("{}: {}", step_label, last_err)
        });
    }
    Ok(())
}

fn is_legacy_converter_requirements(txt: &str) -> bool {
    txt.contains("<1.18")
        || txt.contains("<1.21")
        || txt.contains("<1.10")
        || txt.contains("<2.7")
        || txt.contains("<0.30")
        || txt.contains("onnxconverter-common")
}

fn install_converter_blocking(
    root_dir: &Path,
    converter_zip_url: Option<&str>,
    converter_zip_sha256: Option<&str>,
    state: &Arc<Mutex<AddonJobState>>,
) -> Result<(), String> {
    let conv_dir = root_dir.join("tools").join("rvc-converter");
    fs::create_dir_all(&conv_dir)
        .map_err(|e| format!("Не удалось создать папку tools/rvc-converter: {}", e))?;

    // 1. Если скриптов конвертера ещё нет — скачиваем архив дополнения с GitHub
    if !conv_dir.join("convert.py").exists() {
        if let Some(url) = converter_zip_url.filter(|u| !u.trim().is_empty()) {
            push_job_log(state, "Скачивание модуля конвертера с GitHub...");
            set_job_progress(state, Some(0.05));
            let zip_dst = conv_dir.join("rvc_converter_addon.zip");
            download_url_to_file_progress(url, &zip_dst, None, Some(state), (0.05, 0.15))?;
            verify_download(&zip_dst, converter_zip_sha256, "модуль конвертера", state)?;
            push_job_log(state, "Распаковка файлов конвертера...");
            extract_zip_archive(&zip_dst, &conv_dir)?;
            let _ = fs::remove_file(&zip_dst);
        }
        if !conv_dir.join("convert.py").exists() {
            return Err(
                "Не найден tools/rvc-converter/convert.py. Установите скрипты конвертера из релиза GitHub."
                    .to_string(),
            );
        }
    }

    // 2. Ищем системный Python 3 (3.10–3.13)
    let (py_exe, py_args) = detect_system_python().ok_or_else(|| {
        "На ПК не найден Python 3. Установите Python 3.10–3.13 с python.org (с галочкой «Add to PATH») и повторите установку."
            .to_string()
    })?;

    // 3. Создаём изолированное окружение venv (не затрагивает системные пакеты!)
    let venv_dir = conv_dir.join("venv");
    let venv_py = venv_dir.join("Scripts").join("python.exe");
    if !venv_py.exists() {
        push_job_log(state, "Создание изолированного Python venv...");
        set_job_progress(state, Some(0.18));
        let mut cmd = Command::new(py_exe);
        cmd.args(&py_args)
            .arg("-m")
            .arg("venv")
            .arg(&venv_dir)
            .current_dir(&conv_dir);
        run_cmd_stream_logs(cmd, state, "Создание venv", Some(0.28))?;
    }

    // 4. Устанавливаем зависимости внутрь venv
    let deps_marker = venv_dir.join(".vc_deps_ok");
    let _ = fs::remove_file(&deps_marker);
    let req_path = conv_dir.join("requirements.txt");
    set_job_progress(state, Some(0.30));
    push_job_log(
        state,
        "Установка модуля конвертера — может занять 2–5 минут...",
    );
    let mut pip_cmd = Command::new(&venv_py);
    pip_cmd
        .args([
            "-m",
            "pip",
            "install",
            "--disable-pip-version-check",
            "--upgrade",
            "pip",
        ])
        .current_dir(&conv_dir);
    let _ = run_cmd_stream_logs(pip_cmd, state, "Обновление pip", Some(0.38));

    const CONVERTER_PACKAGES: &[&str] = &[
        "torch>=2.6.0",
        "numpy>=1.26.4,<3.0.0",
        "onnx>=1.18.0",
        "onnxruntime>=1.20.0",
        "faiss-cpu>=1.8.0",
        "transformers>=4.40.0",
        "huggingface-hub>=0.23.0",
        "PyYAML>=6.0.1",
    ];

    // Старые архивы релиза содержали потолки версий под Python 3.10–3.12 (onnx>=1.16.0,<1.18.0 и т.д.),
    // из-за которых установка падала на Python 3.13+. Автоматически обновляем такой файл.
    let use_req_file = if req_path.exists() {
        match fs::read_to_string(&req_path) {
            Ok(txt) if is_legacy_converter_requirements(&txt) => {
                push_job_log(
                    state,
                    "Обновление устаревшего requirements.txt для совместимости с Python 3.10–3.13+...",
                );
                let updated = format!(
                    "# Автообновлено для совместимости с Python 3.10-3.13+\n{}\n",
                    CONVERTER_PACKAGES.join("\n")
                );
                let _ = fs::write(&req_path, updated);
                false
            }
            Ok(_) => true,
            Err(_) => false,
        }
    } else {
        false
    };

    let mut inst_cmd = Command::new(&venv_py);
    inst_cmd
        .args([
            "-m",
            "pip",
            "install",
            "--disable-pip-version-check",
            "--prefer-binary",
            "--only-binary=torch,numpy,onnx,onnxruntime,faiss-cpu",
        ])
        .current_dir(&conv_dir);
    if use_req_file {
        inst_cmd.arg("-r").arg(&req_path);
    } else {
        inst_cmd.args(CONVERTER_PACKAGES);
    }
    run_cmd_stream_logs(inst_cmd, state, "Установка зависимостей конвертера", Some(0.95))?;
    let _ = fs::write(&deps_marker, "ok\n");
    set_job_progress(state, Some(1.0));
    Ok(())
}

/// Удаляет изолированное окружение `tools/rvc-converter/venv`, освобождая ~2–3 ГБ на диске
/// (сами скрипты можно оставить или удалить полностью).
pub fn uninstall_converter_venv(root_dir: &Path) -> Result<(), String> {
    let venv_dir = root_dir.join("tools").join("rvc-converter").join("venv");
    if venv_dir.exists() {
        fs::remove_dir_all(&venv_dir)
            .map_err(|e| format!("Не удалось удалить venv конвертера: {}", e))?;
    }
    vc_core::log_info("addons", "Окружение конвертера (tools/rvc-converter/venv) удалено.");
    Ok(())
}

/// Импортирует уже готовый `.onnx` голос (и опционально `.vcidx` / `.meta.json`) БЕЗ Python и конвертера!
pub fn import_ready_onnx_voice(
    root_dir: &Path,
    onnx_src: &Path,
    vcidx_src: Option<&Path>,
    voice_id: &str,
    voice_name: &str,
    pitch_semitones: i32,
) -> Result<VoiceProfile, String> {
    let raw_id = voice_id.trim().to_string();
    let clean_id = if raw_id.starts_with("dsp_") {
        format!("custom_{}", raw_id)
    } else {
        raw_id
    };
    if clean_id.is_empty() {
        return Err("Укажите идентификатор голоса.".to_string());
    }
    if !is_safe_path_component(&clean_id) {
        return Err(
            "Идентификатор голоса не должен содержать символы \\ / : * ? \" < > | и не может быть «..»."
                .to_string(),
        );
    }
    let voice_dir = root_dir.join("models").join("voices").join(&clean_id);
    fs::create_dir_all(&voice_dir)
        .map_err(|e| format!("Не удалось создать папку модели: {}", e))?;

    let onnx_dst = voice_dir.join(format!("{}.onnx", clean_id));
    fs::copy(onnx_src, &onnx_dst)
        .map_err(|e| format!("Не удалось скопировать .onnx: {}", e))?;

    // Если рядом с исходным .onnx лежит .meta.json — тоже аккуратно копируем!
    let src_meta = onnx_src.with_extension("meta.json");
    if src_meta.exists() {
        let _ = fs::copy(&src_meta, voice_dir.join(format!("{}.meta.json", clean_id)));
    }

    let rel_index = if let Some(idx) = vcidx_src {
        let idx_dst = voice_dir.join(format!("{}.vcidx", clean_id));
        fs::copy(idx, &idx_dst)
            .map_err(|e| format!("Не удалось скопировать .vcidx: {}", e))?;
        Some(format!("models/voices/{}/{}.vcidx", clean_id, clean_id))
    } else {
        None
    };

    let profile = VoiceProfile {
        id: clean_id.clone(),
        name: voice_name.trim().to_string(),
        icon_path: None,
        gain_db: 0.0,
        engine: VoiceEngineConfig::RvcOnnx {
            model_path: format!("models/voices/{}/{}.onnx", clean_id, clean_id),
            index_path: rel_index,
            pitch_semitones,
            index_rate: 0.55,
            protect: 0.35,
            sample_rate: 48_000,
            version: "v2".to_string(),
            has_f0: true,
        },
    };
    vc_core::log_info(
        "addons",
        format!("Импортирован готовый ONNX-голос '{}' ({})", profile.name, clean_id),
    );
    Ok(profile)
}

#[cfg(test)]
mod pipe_reader_tests {
    use super::{is_legacy_converter_requirements, read_pipe_lines_lossy};

    #[test]
    fn test_is_legacy_converter_requirements_detects_old_release_pins() {
        let old_req = "torch>=2.2.2,<2.7.0\nnumpy>=1.26.4,<2.2.0\nonnx>=1.16.0,<1.18.0\n";
        assert!(is_legacy_converter_requirements(old_req));
        let new_req = "torch>=2.6.0\nnumpy>=1.26.4,<3.0.0\nonnx>=1.18.0\nonnxruntime>=1.20.0\n";
        assert!(!is_legacy_converter_requirements(new_req));
    }

    #[test]
    fn test_read_pipe_lines_lossy_handles_cp1251_without_stopping() {
        // Байты cp1251 слова «Стас» (0xD1 0xF2 0xE0 0xF1) не являются валидным UTF-8,
        // но чтение канала обязано продолжиться до конца без обрыва pipe.
        let mut raw = Vec::new();
        raw.extend_from_slice(b"Using C:\\Users\\");
        raw.extend_from_slice(&[0xD1, 0xF2, 0xE0, 0xF1]);
        raw.extend_from_slice(b"\\venv\r\n");
        raw.extend_from_slice(b"progress 10%\rprogress 100%\r\n");
        raw.extend_from_slice(b"Successfully installed torch\n");

        let mut lines = Vec::new();
        read_pipe_lines_lossy(raw.as_slice(), |l| lines.push(l));

        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("Using C:\\Users\\"));
        assert_eq!(lines[1], "progress 100%");
        assert_eq!(lines[2], "Successfully installed torch");
    }
}