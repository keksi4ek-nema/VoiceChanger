use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use crate::win32;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Состояние фоновой установки VB-Audio Virtual Cable.
#[derive(Debug, Clone, Default)]
pub struct VbCableInstallState {
    pub running: bool,
    pub finished_ok: Option<bool>,
    pub status_text: String,
    pub last_error_detail: Option<String>,
}

/// Обновляет целевой ID физического микрофона в `config/watchdog_restore.txt`,
/// чтобы запущенный сторожок всегда возвращал именно актуальный выбранный микрофон.
pub fn save_watchdog_restore_target(root_dir: &Path, real_mic_id: &str) {
    let cfg_dir = root_dir.join("config");
    let _ = fs::create_dir_all(&cfg_dir);
    let _ = fs::write(cfg_dir.join("watchdog_restore.txt"), real_mic_id.trim());
}

/// Запускает лёгкий фоновый сторожок (`vc-ui.exe --watchdog-mic ...`) без окна и без нагрузки на CPU/RAM.
/// Как только основной процесс `vc-ui.exe` закроется (включая краш или снятие через Диспетчер задач),
/// сторожок мгновенно вернёт реальный физический микрофон устройством записи по умолчанию в Windows.
pub fn spawn_mic_watchdog(real_mic_id: &str, cable_out_id: &str) -> Result<u32, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("Не удалось определить путь к vc-ui.exe: {}", e))?;
    let my_pid = std::process::id().to_string();

    let mut cmd = Command::new(&exe);
    cmd.args([
        "--watchdog-mic",
        "--pid",
        &my_pid,
        "--restore-id",
        real_mic_id,
        "--cable-id",
        cable_out_id,
    ]);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("Не удалось запустить фоновый сторожок микрофона: {}", e))?;
    let wpid = child.id();
    vc_core::log_info(
        "watchdog",
        format!(
            "Фоновый сторожок микрофона запущен (PID={}): при аварийном закрытии вернёт реальный микрофон.",
            wpid
        ),
    );
    Ok(wpid)
}

/// Точка входа фонового сторожка (вызывается в `main()` до создания GUI и без загрузки ONNX).
/// Занимает < 2 МБ ОЗУ и 0% CPU — просто ждёт завершения `parent_pid` через ядро Windows.
pub fn run_mic_watchdog_mode(root_dir: &Path, parent_pid: u32, restore_id: &str, cable_id: &str) {
    vc_core::init_diagnostics(root_dir);

    // Блокирующее ожидание ядра ОС до момента выхода родительского процесса (INFINITE = u32::MAX)
    win32::wait_for_pid_exit(parent_pid, u32::MAX);

    // Небольшая пауза 140 мс, чтобы штатный on_exit успел освободить WASAPI и вернуть микрофон
    thread::sleep(Duration::from_millis(140));

    // Читаем актуальный ID физического микрофона (если пользователь переключил микрофон во время сессии)
    let dynamic_id = fs::read_to_string(root_dir.join("config").join("watchdog_restore.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| restore_id.to_string());

    let cur_console = vc_core::get_default_capture_id();
    let cur_comm = vc_core::get_default_communications_capture_id();
    let cable_still_default = vc_core::is_virtual_cable_default_capture()
        || cur_console.as_deref() == Some(cable_id)
        || cur_comm.as_deref() == Some(cable_id);

    if cable_still_default && !dynamic_id.trim().is_empty() {
        let fallback_id = vc_core::pick_real_microphone(Some(&dynamic_id))
            .map(|m| m.id)
            .unwrap_or(dynamic_id);

        for attempt in 0..2 {
            match vc_core::set_default_endpoint(&fallback_id) {
                Ok(()) => {
                    if attempt == 0 {
                        vc_core::log_info(
                            "watchdog",
                            "Сторожок автоматически восстановил реальный микрофон Windows по умолчанию (Console + Communications).",
                        );
                    }
                }
                Err(e) => {
                    vc_core::log_error(
                        "watchdog",
                        "Сторожку не удалось восстановить микрофон Windows",
                        Some(e),
                    );
                }
            }
            thread::sleep(Duration::from_millis(160));
            if !vc_core::is_virtual_cable_default_capture() {
                break;
            }
        }
    }

    // Дополнительно следим, чтобы наушники/колонки не остались на CABLE Input
    let _ = vc_core::ensure_real_playback_default();
}

/// Запускает 1-клик автоустановку VB-Audio Virtual Cable (скачивание + тихая установка).
pub fn spawn_vbcable_installer(root_dir: PathBuf, state: Arc<Mutex<VbCableInstallState>>) {
    spawn_vbcable_installer_inner(root_dir, None, state);
}

/// Запускает установку VB-Audio Virtual Cable из локального файла, выбранного пользователем
/// (`VBCABLE_Driver_Pack*.zip` или `VBCABLE_Setup_x64.exe`).
pub fn spawn_vbcable_installer_from_file(
    root_dir: PathBuf,
    local_file: PathBuf,
    state: Arc<Mutex<VbCableInstallState>>,
) {
    spawn_vbcable_installer_inner(root_dir, Some(local_file), state);
}

fn spawn_vbcable_installer_inner(
    root_dir: PathBuf,
    local_file: Option<PathBuf>,
    state: Arc<Mutex<VbCableInstallState>>,
) {
    let saved_playback_id = vc_core::get_default_render_id();
    {
        let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
        g.running = true;
        g.finished_ok = None;
        g.last_error_detail = None;
        g.status_text = "Подготовка установки VB-Audio Virtual Cable (подтвердите окно UAC)...".to_string();
    }

    let state_err = Arc::clone(&state);
    let spawn_res = thread::Builder::new()
        .name("vc-vbcable-installer".to_string())
        .spawn(move || {
            let res = run_install_blocking(
                &root_dir,
                local_file.as_deref(),
                &state,
                saved_playback_id.as_deref(),
            );
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            g.running = false;
            match res {
                Ok(msg) => {
                    g.finished_ok = Some(true);
                    g.status_text = msg;
                    g.last_error_detail = None;
                }
                Err((short_msg, detail)) => {
                    g.finished_ok = Some(false);
                    g.status_text = short_msg.clone();
                    g.last_error_detail = detail.clone();
                    vc_core::log_error("vbcable", &short_msg, detail);
                }
            }
        });

    if let Err(e) = spawn_res {
        let msg = format!("Не удалось запустить поток установки: {}", e);
        vc_core::log_error("vbcable", &msg, None);
        let mut g = state_err.lock().unwrap_or_else(|e| e.into_inner());
        g.running = false;
        g.finished_ok = Some(false);
        g.status_text = msg;
    }
}

fn set_status(state: &Arc<Mutex<VbCableInstallState>>, msg: impl Into<String>) {
    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    g.status_text = msg.into();
}

/// Если на микрофоне остался старый системный драйвер из прошлых версий, собираем его GUID в Rust
/// (чтобы передать в PowerShell только чистый ASCII без кириллицы!).
fn detect_legacy_guids_to_clean(root_dir: &Path) -> (Option<PathBuf>, Vec<String>) {
    let ctl = [
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("apo-ctl.exe"))),
        Some(root_dir.join("target/release/apo-ctl.exe")),
        Some(root_dir.join("target/debug/apo-ctl.exe")),
        Some(root_dir.join("apo-ctl.exe")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.exists());

    let Some(ctl_path) = ctl else {
        return (None, Vec::new());
    };

    let mut cmd = Command::new(&ctl_path);
    cmd.arg("list");
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(out) = cmd.output() else {
        return (Some(ctl_path), Vec::new());
    };

    let txt = String::from_utf8_lossy(&out.stdout);
    let mut guids = Vec::new();
    let mut marked = false;
    for line in txt.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            marked = t.contains("УСТАНОВЛЕН");
        } else if marked {
            if let Some(rest) = t.strip_prefix("GUID:") {
                let clean = rest
                    .trim()
                    .trim_matches(|c| c == '{' || c == '}')
                    .to_string();
                if !clean.is_empty() && clean.is_ascii() {
                    guids.push(clean);
                }
                marked = false;
            }
        }
    }
    (Some(ctl_path), guids)
}

fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

fn run_install_blocking(
    root_dir: &Path,
    local_file: Option<&Path>,
    state: &Arc<Mutex<VbCableInstallState>>,
    saved_playback_id: Option<&str>,
) -> Result<String, (String, Option<String>)> {
    let vb_dir = root_dir.join("tools").join("vbcable");
    fs::create_dir_all(&vb_dir).map_err(|e| {
        (
            "Не удалось создать папку tools/vbcable".to_string(),
            Some(e.to_string()),
        )
    })?;

    let log_path = vb_dir.join("install_vbcable.log");
    let _ = fs::remove_file(&log_path);

    // Если пользователь выбрал локальный .zip или .exe вручную — копируем в tools/vbcable
    let mut local_zip_to_extract: Option<PathBuf> = None;
    let mut local_exe_path: Option<PathBuf> = None;
    if let Some(src) = local_file {
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "zip" {
            let dst = vb_dir.join("VBCABLE_Driver_Pack.zip");
            fs::copy(src, &dst).map_err(|e| {
                (
                    "Не удалось скопировать выбранный ZIP-архив".to_string(),
                    Some(format!("{} -> {}: {}", src.display(), dst.display(), e)),
                )
            })?;
            local_zip_to_extract = Some(dst);
        } else if ext == "exe" {
            local_exe_path = Some(src.to_path_buf());
        } else {
            return Err((
                "Выберите архив VBCABLE_Driver_Pack*.zip или файл VBCABLE_Setup_x64.exe".to_string(),
                Some(format!("Выбран неподдерживаемый файл: {}", src.display())),
            ));
        }
    }

    let (legacy_ctl, legacy_guids) = detect_legacy_guids_to_clean(root_dir);
    let legacy_ctl_str = legacy_ctl
        .as_ref()
        .map(|p| ps_single_quote(&p.display().to_string()))
        .unwrap_or_default();
    let legacy_guids_ps = if legacy_guids.is_empty() {
        "@()".to_string()
    } else {
        let quoted: Vec<String> = legacy_guids
            .iter()
            .map(|g| format!("'{}'", ps_single_quote(g)))
            .collect();
        format!("@({})", quoted.join(", "))
    };

    let force_extract = if local_zip_to_extract.is_some() { "$true" } else { "$false" };
    let direct_exe = local_exe_path
        .as_ref()
        .map(|p| ps_single_quote(&p.display().to_string()))
        .unwrap_or_default();

    // ВАЖНО: 100% чистый ASCII в .ps1, чтобы Windows PowerShell 5.1 гарантированно
    // парсил скрипт без ошибок кодировки (UTF-8 vs Win-1251)!
    let script_path = vb_dir.join("install_vbcable.ps1");
    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
$vbDir = '{vb_dir}'
$logFile = '{log_file}'
$zipPath = Join-Path $vbDir 'VBCABLE_Driver_Pack.zip'
$directExe = '{direct_exe}'
$forceExtract = {force_extract}
$legacyCtl = '{legacy_ctl}'
$legacyGuids = {legacy_guids}

function Write-Log([string]$msg) {{
    $ts = (Get-Date).ToString('yyyy-MM-dd HH:mm:ss')
    Add-Content -Path $logFile -Value "[$ts] $msg" -Encoding UTF8
}}

try {{
    Write-Log "START VB-Cable installer (PS $($PSVersionTable.PSVersion))"
    New-Item -ItemType Directory -Force -Path $vbDir | Out-Null

    $setupExe = $null
    if ($directExe -and (Test-Path $directExe)) {{
        $setupExe = $directExe
        Write-Log "Using user-selected installer: $setupExe"
    }} else {{
        if (-not $forceExtract) {{
            $found = Get-ChildItem -Path $vbDir -Filter 'VBCABLE_Setup_x64.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($found) {{
                $setupExe = $found.FullName
                Write-Log "Found cached installer: $setupExe"
            }}
        }}

        if (-not $setupExe) {{
            if (-not $forceExtract -or -not (Test-Path $zipPath)) {{
                try {{
                    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 -bor 12288
                }} catch {{
                    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
                }}

                $urls = @(
                    'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip',
                    'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip',
                    'https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip'
                )
                $downloaded = $false
                $lastErr = ''
                foreach ($u in $urls) {{
                    Write-Log "Downloading $u ..."
                    try {{
                        $wc = New-Object System.Net.WebClient
                        $wc.Headers.Add('User-Agent', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64)')
                        $wc.DownloadFile($u, $zipPath)
                        if ((Test-Path $zipPath) -and ((Get-Item $zipPath).Length -gt 200000)) {{
                            $size = (Get-Item $zipPath).Length
                            Write-Log "Downloaded OK ($size bytes) from $u"
                            $downloaded = $true
                            break
                        }}
                    }} catch {{
                        $lastErr = $_.Exception.Message
                        Write-Log "Download failed from $u : $lastErr"
                    }}
                }}
                if (-not $downloaded) {{
                    throw "DOWNLOAD_FAILED: $lastErr"
                }}
            }}

            Write-Log "Extracting $zipPath to $vbDir ..."
            Expand-Archive -Path $zipPath -DestinationPath $vbDir -Force
            $found = Get-ChildItem -Path $vbDir -Filter 'VBCABLE_Setup_x64.exe' -Recurse -ErrorAction SilentlyContinue | Select-Object -First 1
            if (-not $found) {{
                throw "SETUP_EXE_NOT_FOUND in $vbDir"
            }}
            $setupExe = $found.FullName
            Write-Log "Extracted installer: $setupExe"
        }}
    }}

    $workDir = Split-Path -Parent $setupExe
    Write-Log "Running silent install: $setupExe -i -h (cwd=$workDir)"
    $p = Start-Process -FilePath $setupExe -ArgumentList @('-i', '-h') -WorkingDirectory $workDir -Wait -PassThru
    Write-Log "VBCABLE_Setup_x64.exe finished with ExitCode=$($p.ExitCode)"

    if ($legacyCtl -and (Test-Path $legacyCtl) -and ($legacyGuids.Count -gt 0)) {{
        foreach ($g in $legacyGuids) {{
            Write-Log "Cleaning legacy audio hook for GUID $g ..."
            try {{
                & $legacyCtl restore --guid $g | Out-Null
                Write-Log "Cleaned GUID $g OK"
            }} catch {{
                Write-Log "Cleanup warning for GUID $g : $($_.Exception.Message)"
            }}
        }}
    }}

    Write-Log "DONE OK"
    exit 0
}} catch {{
    $errMsg = $_.Exception.Message
    $lineNo = $_.InvocationInfo.ScriptLineNumber
    Write-Log "FATAL ERROR at line $lineNo : $errMsg"
    exit 1
}}
"#,
        vb_dir = ps_single_quote(&vb_dir.display().to_string()),
        log_file = ps_single_quote(&log_path.display().to_string()),
        direct_exe = direct_exe,
        force_extract = force_extract,
        legacy_ctl = legacy_ctl_str,
        legacy_guids = legacy_guids_ps,
    );

    fs::write(&script_path, script.as_bytes()).map_err(|e| {
        (
            "Не удалось создать скрипт установки VB-Cable".to_string(),
            Some(e.to_string()),
        )
    })?;

    set_status(
        state,
        "Подтвердите окно администратора Windows — скачивается и устанавливается VB-Cable...",
    );

    // Запускаем повышенный PowerShell и честно возвращаем его ExitCode (1223 = отмена UAC)
    let launcher_ps = format!(
        "try {{ $p = Start-Process -FilePath 'powershell.exe' -Verb RunAs -Wait -PassThru -WindowStyle Hidden -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File','{}'); exit $p.ExitCode }} catch {{ exit 1223 }}",
        ps_single_quote(&script_path.display().to_string())
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-Command", &launcher_ps]);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let exit_code = match cmd.status() {
        Ok(st) => st.code().unwrap_or(-1),
        Err(e) => {
            return Err((
                "Не удалось запустить PowerShell для установки драйвера".to_string(),
                Some(e.to_string()),
            ));
        }
    };

    // Считываем подробный лог установщика и заносим его в журнал приложения
    let install_log = fs::read_to_string(&log_path).unwrap_or_default();
    if !install_log.trim().is_empty() {
        for line in install_log.lines() {
            if line.contains("FATAL ERROR") || line.contains("failed") {
                vc_core::log_warn("vbcable-ps", line);
            } else {
                vc_core::log_info("vbcable-ps", line);
            }
        }
    }

    if exit_code == 1223 {
        return Err((
            "Установка отменена в окне администратора (UAC).".to_string(),
            Some("Нажмите «Установить в 1 клик» и выберите «Да» в запросе Windows.".to_string()),
        ));
    }

    if exit_code != 0 {
        let fatal_line = install_log
            .lines()
            .rev()
            .find(|l| l.contains("FATAL ERROR") || l.contains("DOWNLOAD_FAILED"))
            .map(|s| s.to_string());

        if install_log.contains("DOWNLOAD_FAILED") {
            return Err((
                "Не удалось скачать VB-Cable с сайта vb-audio.com (нет доступа к серверу).".to_string(),
                Some(
                    fatal_line.unwrap_or_else(|| {
                        "Скачайте актуальный VBCABLE_Driver_Pack*.zip вручную с https://vb-audio.com/Cable/ и нажмите «Выбрать .zip / .exe вручную».".to_string()
                    }),
                ),
            ));
        }

        return Err((
            format!("Установщик VB-Cable завершился с ошибкой (код {}).", exit_code),
            fatal_line.or_else(|| {
                Some(format!("Подробности смотрите в {}", log_path.display()))
            }),
        ));
    }

    // Ждём до 14 сек, пока Windows зарегистрирует CABLE Input / CABLE Output
    set_status(state, "Ожидаем появления виртуального кабеля в Windows...");
    let deadline = Instant::now() + Duration::from_secs(14);
    let mut found = false;
    while Instant::now() < deadline {
        if vc_core::find_vbcable_endpoints().is_some() {
            found = true;
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }

    // Надёжно возвращаем пользователю его исходные наушники/колонки по умолчанию (Windows 11 PnP может переключать с задержкой)
    if let Some(prev_out) = saved_playback_id {
        for _ in 0..3 {
            let _ = vc_core::set_default_endpoint(prev_out);
            thread::sleep(Duration::from_millis(450));
        }
    } else {
        let _ = vc_core::ensure_real_playback_default();
    }

    if found {
        vc_core::log_info(
            "vbcable",
            "VB-Audio Virtual Cable установлен, вывод звука возвращён на исходные наушники.",
        );
        Ok("Виртуальный микрофон установлен! Наушники сохранены, подключаемся...".to_string())
    } else {
        Err((
            "Драйвер VB-Cable установлен, но Windows требует перезагрузку ПК для активации устройства.".to_string(),
            Some("Перезагрузите компьютер — после перезапуска VoIceChange подключится автоматически.".to_string()),
        ))
    }
}
