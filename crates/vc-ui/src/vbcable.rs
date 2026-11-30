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

#[cfg(windows)]
const RUNONCE_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\RunOnce";
#[cfg(windows)]
const RUNONCE_VALUE: &str = "VoIceChangeRestoreMic";

/// Регистрирует одноразовый возврат микрофона в `HKCU\...\RunOnce` на случай перезагрузки или сбоя ПК.
#[cfg(windows)]
pub fn register_restore_mic_runonce() {
    use std::ffi::c_void;

    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    const REG_SZ: u32 = 1;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegSetKeyValueW(
            hkey: isize,
            lp_sub_key: *const u16,
            lp_value_name: *const u16,
            dw_type: u32,
            lp_data: *const c_void,
            cb_data: u32,
        ) -> i32;
    }

    let Ok(exe) = std::env::current_exe() else { return };
    let cmd = format!("\"{}\" --restore-mic", exe.display());
    let sub_w: Vec<u16> = RUNONCE_SUBKEY.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = RUNONCE_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
    let data_w: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            sub_w.as_ptr(),
            val_w.as_ptr(),
            REG_SZ,
            data_w.as_ptr().cast(),
            (data_w.len() * 2) as u32,
        );
    }
}

#[cfg(not(windows))]
pub fn register_restore_mic_runonce() {}

/// Удаляет ключ `RunOnce` после штатного восстановления микрофона.
#[cfg(windows)]
pub fn clear_restore_mic_runonce() {
    const HKEY_CURRENT_USER: isize = -2147483647; // 0x80000001
    #[link(name = "advapi32")]
    extern "system" {
        fn RegDeleteKeyValueW(hkey: isize, lp_sub_key: *const u16, lp_value_name: *const u16) -> i32;
    }
    let sub_w: Vec<u16> = RUNONCE_SUBKEY.encode_utf16().chain(std::iter::once(0)).collect();
    let val_w: Vec<u16> = RUNONCE_VALUE.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, sub_w.as_ptr(), val_w.as_ptr());
    }
}

#[cfg(not(windows))]
pub fn clear_restore_mic_runonce() {}

fn is_cable_id(id: &str) -> bool {
    vc_core::list_capture_devices()
        .into_iter()
        .any(|d| d.id == id && d.is_virtual_cable)
}

/// Обновляет целевой ID физического микрофона в `config/watchdog_restore.txt`,
/// сохраняет исходные роли Windows (`Console`/`Multimedia`/`Communications`)
/// и регистрирует страховочный `RunOnce` на случай перезагрузки ПК.
pub fn save_watchdog_restore_target(root_dir: &Path, real_mic_id: &str) {
    let cfg_dir = root_dir.join("config");
    let _ = fs::create_dir_all(&cfg_dir);
    let _ = fs::write(cfg_dir.join("watchdog_restore.txt"), real_mic_id.trim());

    let roles_path = cfg_dir.join("mic_restore_roles.txt");
    if !roles_path.is_file() {
        let c0 = vc_core::get_default_capture_id().filter(|id| !is_cable_id(id));
        let c1 = vc_core::get_default_multimedia_capture_id().filter(|id| !is_cable_id(id));
        let c2 = vc_core::get_default_communications_capture_id().filter(|id| !is_cable_id(id));
        if c0.is_some() || c1.is_some() || c2.is_some() {
            let body = format!("{}\n{}\n{}\n", c0.unwrap_or_default(), c1.unwrap_or_default(), c2.unwrap_or_default());
            let _ = fs::write(&roles_path, body);
        }
    }
    register_restore_mic_runonce();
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

/// Восстанавливает исходный микрофон Windows (по сохранённым ролям или `watchdog_restore.txt`)
/// и снимает ключ `RunOnce`. Используется в `--restore-mic` и в сторожке.
pub fn run_restore_mic_mode(root_dir: &Path) {
    restore_mic_inner(root_dir, None, None);
    clear_restore_mic_runonce();
}

fn restore_mic_inner(root_dir: &Path, fallback_arg: Option<&str>, cable_arg: Option<&str>) {
    let cfg_dir = root_dir.join("config");
    let dynamic_id = fs::read_to_string(cfg_dir.join("watchdog_restore.txt"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| fallback_arg.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));

    let cur_console = vc_core::get_default_capture_id();
    let cur_comm = vc_core::get_default_communications_capture_id();
    let cable_still_default = vc_core::is_virtual_cable_default_capture()
        || cable_arg.is_some_and(|cid| {
            cur_console.as_deref() == Some(cid) || cur_comm.as_deref() == Some(cid)
        });

    if cable_still_default {
        let roles_path = cfg_dir.join("mic_restore_roles.txt");
        let mut restored_by_roles = false;
        if let Ok(raw) = fs::read_to_string(&roles_path) {
            let lines: Vec<&str> = raw.lines().collect();
            for (role, id) in lines.iter().take(3).enumerate() {
                let id = id.trim();
                if !id.is_empty() && !is_cable_id(id) && vc_core::set_default_endpoint_for_role(id, role as u32).is_ok() {
                    restored_by_roles = true;
                }
            }
        }
        if !restored_by_roles || vc_core::is_virtual_cable_default_capture() {
            if let Some(target) = vc_core::pick_real_microphone(dynamic_id.as_deref()).map(|m| m.id).or(dynamic_id) {
                for attempt in 0..2 {
                    if let Err(e) = vc_core::set_default_endpoint(&target) {
                        vc_core::log_error("watchdog", "Не удалось восстановить микрофон Windows", Some(e));
                    } else if attempt == 0 {
                        vc_core::log_info("watchdog", "Восстановлен реальный микрофон Windows по умолчанию.");
                    }
                    thread::sleep(Duration::from_millis(160));
                    if !vc_core::is_virtual_cable_default_capture() {
                        break;
                    }
                }
            }
        }
        let _ = fs::remove_file(&roles_path);
    }
    let _ = vc_core::ensure_real_playback_default();
}

/// Точка входа фонового сторожка (вызывается в `main()` до создания GUI и без загрузки ONNX).
/// Занимает < 2 МБ ОЗУ и 0% CPU — просто ждёт завершения `parent_pid` через ядро Windows.
pub fn run_mic_watchdog_mode(root_dir: &Path, parent_pid: u32, restore_id: &str, cable_id: &str) {
    vc_core::init_diagnostics(root_dir);

    // Блокирующее ожидание ядра ОС до момента выхода родительского процесса (INFINITE = u32::MAX)
    win32::wait_for_pid_exit(parent_pid, u32::MAX);

    // Небольшая пауза 140 мс, чтобы штатный on_exit успел освободить WASAPI и вернуть микрофон
    thread::sleep(Duration::from_millis(140));

    restore_mic_inner(root_dir, Some(restore_id), Some(cable_id));
    clear_restore_mic_runonce();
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

    // Удаляем устаревший временный .ps1, если остался от старой версии
    let _ = fs::remove_file(vb_dir.join("install_vbcable.ps1"));
    let _ = &log_path;

    // 1. Все сетевые операции и распаковка выполняются БЕЗ прав администратора
    let setup_exe = if let Some(exe) = local_exe_path {
        vc_core::log_info("vbcable", format!("Используется выбранный установщик: {}", exe.display()));
        exe
    } else {
        let zip_path = vb_dir.join("VBCABLE_Driver_Pack.zip");
        let cached_exe = if local_zip_to_extract.is_none() {
            find_file_recursive(&vb_dir, "VBCABLE_Setup_x64.exe")
        } else {
            None
        };

        if let Some(exe) = cached_exe {
            vc_core::log_info("vbcable", format!("Найден кэшированный установщик: {}", exe.display()));
            exe
        } else {
            if local_zip_to_extract.is_none() || !zip_path.is_file() {
                set_status(state, "Скачиваем официальный архив VB-Cable с vb-audio.com...");
                download_vbcable_zip(&zip_path)?;
            }
            set_status(state, "Распаковываем архив VB-Cable (с проверкой путей)...");
            safe_extract_zip_unprivileged(&zip_path, &vb_dir)?;
            find_file_recursive(&vb_dir, "VBCABLE_Setup_x64.exe").ok_or_else(|| {
                (
                    "В архиве VB-Cable не найден файл VBCABLE_Setup_x64.exe.".to_string(),
                    Some(format!("Проверьте содержимое архива в {}", vb_dir.display())),
                )
            })?
        }
    };

    // 2. Предварительная проверка Authenticode-подписи (строгое совпадение CN/O издателя)
    set_status(state, "Проверяем цифровую подпись установщика VB-Audio...");
    verify_vbcable_signature(&setup_exe)?;

    // 3. Прямой запуск подписанного VBCABLE_Setup_x64.exe через UAC (ShellExecuteExW "runas")
    // Никаких промежуточных .ps1-скриптов с правами администратора!
    set_status(
        state,
        "Подтвердите окно администратора Windows — устанавливается драйвер VB-Cable...",
    );
    let work_dir = setup_exe.parent().unwrap_or(&vb_dir);
    let exit_code = run_elevated_exe(&setup_exe, "-i -h", work_dir)?;

    if exit_code == 1223 {
        return Err((
            "Установка отменена в окне администратора (UAC).".to_string(),
            Some("Нажмите «Установить в 1 клик» и выберите «Да» в запросе Windows.".to_string()),
        ));
    }
    if exit_code != 0 {
        return Err((
            format!("Установщик VB-Cable завершился с ошибкой (код {}).", exit_code),
            Some("Попробуйте запустить установку повторно или установить VBCABLE_Setup_x64.exe вручную.".to_string()),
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

fn find_file_recursive(dir: &Path, target_name: &str) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(target_name))
            {
                return Some(path);
            }
        } else if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, target_name) {
                return Some(found);
            }
        }
    }
    None
}

fn download_vbcable_zip(zip_path: &Path) -> Result<(), (String, Option<String>)> {
    const URLS: &[&str] = &[
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack46.zip",
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack45.zip",
        "https://download.vb-audio.com/Download_CABLE/VBCABLE_Driver_Pack43.zip",
    ];

    let tmp_path = zip_path.with_extension("zip.part");
    let mut last_err = String::new();

    for url in URLS {
        let _ = fs::remove_file(&tmp_path);
        vc_core::log_info("vbcable", format!("Скачивание {}", url));
        let mut cmd = Command::new("curl.exe");
        cmd.args([
            "--fail",
            "--location",
            "--silent",
            "--show-error",
            "--max-time",
            "60",
            "--user-agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64)",
            "--output",
        ])
        .arg(&tmp_path)
        .arg(url);
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        match cmd.output() {
            Ok(out) if out.status.success() => {
                let size = fs::metadata(&tmp_path).map(|m| m.len()).unwrap_or(0);
                if size > 200_000 {
                    fs::rename(&tmp_path, zip_path).map_err(|e| {
                        (
                            "Не удалось сохранить скачанный архив VB-Cable.".to_string(),
                            Some(e.to_string()),
                        )
                    })?;
                    vc_core::log_info("vbcable", format!("Архив VB-Cable скачан ({} байт)", size));
                    return Ok(());
                }
                last_err = format!("Слишком маленький файл ({} байт)", size);
            }
            Ok(out) => {
                last_err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                vc_core::log_warn("vbcable", format!("Не удалось скачать {}: {}", url, last_err));
            }
            Err(e) => {
                last_err = e.to_string();
                vc_core::log_warn("vbcable", format!("Ошибка запуска curl.exe: {}", last_err));
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err((
        "Не удалось скачать VB-Cable с сайта vb-audio.com (нет доступа к серверу).".to_string(),
        Some(if last_err.is_empty() {
            "Скачайте актуальный VBCABLE_Driver_Pack*.zip вручную с https://vb-audio.com/Cable/ и нажмите «Выбрать .zip / .exe вручную».".to_string()
        } else {
            last_err
        }),
    ))
}

fn safe_extract_zip_unprivileged(zip_path: &Path, dest_dir: &Path) -> Result<(), (String, Option<String>)> {
    let ps = format!(
        "$ErrorActionPreference = 'Stop'; \
         Add-Type -AssemblyName System.IO.Compression.FileSystem; \
         $destFull = [System.IO.Path]::GetFullPath('{dest}'); \
         if (-not $destFull.EndsWith([System.IO.Path]::DirectorySeparatorChar)) {{ $destFull += [System.IO.Path]::DirectorySeparatorChar }}; \
         $zip = [System.IO.Compression.ZipFile]::OpenRead('{zip}'); \
         try {{ \
           foreach ($e in $zip.Entries) {{ \
             if ([string]::IsNullOrEmpty($e.Name)) {{ continue }}; \
             $outPath = [System.IO.Path]::GetFullPath((Join-Path $destFull $e.FullName)); \
             if (-not $outPath.StartsWith($destFull, [System.StringComparison]::OrdinalIgnoreCase)) {{ \
               throw ('Zip-Slip blocked: ' + $e.FullName) \
             }}; \
             $parent = [System.IO.Path]::GetDirectoryName($outPath); \
             if ($parent) {{ [System.IO.Directory]::CreateDirectory($parent) | Out-Null }}; \
             [System.IO.Compression.ZipFileExtensions]::ExtractToFile($e, $outPath, $true) \
           }} \
         }} finally {{ $zip.Dispose() }}",
        dest = ps_single_quote(&dest_dir.display().to_string()),
        zip = ps_single_quote(&zip_path.display().to_string()),
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-Command", &ps]);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().map_err(|e| {
        (
            "Не удалось распаковать архив VB-Cable.".to_string(),
            Some(e.to_string()),
        )
    })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err((
            "Ошибка безопасной распаковки архива VB-Cable.".to_string(),
            Some(stderr),
        ));
    }
    Ok(())
}

fn verify_vbcable_signature(setup_exe: &Path) -> Result<(), (String, Option<String>)> {
    let ps = format!(
        "$ErrorActionPreference = 'Stop'; \
         $sig = Get-AuthenticodeSignature -FilePath '{exe}'; \
         $subj = if ($sig.SignerCertificate) {{ $sig.SignerCertificate.Subject }} else {{ '' }}; \
         $tp = if ($sig.SignerCertificate) {{ $sig.SignerCertificate.Thumbprint }} else {{ '' }}; \
         $okPub = ($subj -match '(^|,\\s*)CN=[^,]*BUREL VINCENT') -or ($subj -match '(^|,\\s*)O=[^,]*VB-Audio'); \
         if ($sig.Status -eq 'Valid' -and $okPub) {{ \
           Write-Output ('OK|' + $tp + '|' + $subj); exit 0 \
         }} else {{ \
           Write-Output ('BAD|' + $sig.Status + '|' + $subj); exit 1 \
         }}",
        exe = ps_single_quote(&setup_exe.display().to_string()),
    );

    let mut cmd = Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-Command", &ps]);
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let out = cmd.output().map_err(|e| {
        (
            "Не удалось проверить цифровую подпись установщика VB-Cable.".to_string(),
            Some(e.to_string()),
        )
    })?;
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if out.status.success() && stdout.starts_with("OK|") {
        vc_core::log_info("vbcable", format!("Authenticode OK: {}", stdout));
        Ok(())
    } else {
        vc_core::log_warn("vbcable", format!("Authenticode REJECTED: {}", stdout));
        Err((
            "Проверка цифровой подписи установщика VB-Cable не пройдена — запуск заблокирован.".to_string(),
            Some(format!(
                "Ожидается действительная подпись разработчика VB-Audio (BUREL VINCENT). Детали: {}",
                stdout
            )),
        ))
    }
}

#[cfg(windows)]
fn run_elevated_exe(exe: &Path, args: &str, work_dir: &Path) -> Result<i32, (String, Option<String>)> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    const SEE_MASK_NOCLOSEPROCESS: u32 = 0x0000_0040;
    const SW_HIDE: i32 = 0;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const ERROR_CANCELLED: u32 = 1223;

    #[repr(C)]
    struct ShellExecuteInfoW {
        cb_size: u32,
        f_mask: u32,
        hwnd: *mut c_void,
        lp_verb: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show: i32,
        h_inst_app: *mut c_void,
        lp_id_list: *mut c_void,
        lp_class: *const u16,
        hkey_class: *mut c_void,
        dw_hot_key: u32,
        h_icon_or_monitor: *mut c_void,
        h_process: isize,
    }

    #[link(name = "shell32")]
    extern "system" {
        fn ShellExecuteExW(p_exec_info: *mut ShellExecuteInfoW) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn WaitForSingleObject(h_handle: isize, dw_milliseconds: u32) -> u32;
        fn GetExitCodeProcess(h_process: isize, lp_exit_code: *mut u32) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
        fn GetLastError() -> u32;
    }

    fn to_wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    let verb_w = to_wide(std::ffi::OsStr::new("runas"));
    let file_w = to_wide(exe.as_os_str());
    let params_w = to_wide(std::ffi::OsStr::new(args));
    let dir_w = to_wide(work_dir.as_os_str());

    let mut info = ShellExecuteInfoW {
        cb_size: std::mem::size_of::<ShellExecuteInfoW>() as u32,
        f_mask: SEE_MASK_NOCLOSEPROCESS,
        hwnd: std::ptr::null_mut(),
        lp_verb: verb_w.as_ptr(),
        lp_file: file_w.as_ptr(),
        lp_parameters: params_w.as_ptr(),
        lp_directory: dir_w.as_ptr(),
        n_show: SW_HIDE,
        h_inst_app: std::ptr::null_mut(),
        lp_id_list: std::ptr::null_mut(),
        lp_class: std::ptr::null(),
        hkey_class: std::ptr::null_mut(),
        dw_hot_key: 0,
        h_icon_or_monitor: std::ptr::null_mut(),
        h_process: 0,
    };

    let ok = unsafe { ShellExecuteExW(&mut info) };
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            return Ok(1223);
        }
        return Err((
            "Не удалось запустить установщик VB-Cable от имени администратора.".to_string(),
            Some(format!("ShellExecuteExW Win32 error {}", err)),
        ));
    }

    let mut exit_code: u32 = 0;
    if info.h_process != 0 {
        unsafe {
            WaitForSingleObject(info.h_process, INFINITE);
            GetExitCodeProcess(info.h_process, &mut exit_code);
            CloseHandle(info.h_process);
        }
    }
    Ok(exit_code as i32)
}

#[cfg(not(windows))]
fn run_elevated_exe(_exe: &Path, _args: &str, _work_dir: &Path) -> Result<i32, (String, Option<String>)> {
    Err((
        "Установка VB-Cable поддерживается только на Windows.".to_string(),
        None,
    ))
}