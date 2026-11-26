mod backup;
mod constants;
mod system;

use std::fs;
use std::path::{Path, PathBuf};

use apo_ipc::ShmClient;
use windows::core::{Interface, GUID};
use windows::Win32::Media::Audio::Apo::{
    IAudioProcessingObject, IAudioProcessingObjectConfiguration, IAudioProcessingObjectRT,
    IAudioSystemEffects, IAudioSystemEffects2,
};
use winreg::enums::*;
use winreg::RegKey;

use crate::backup::{
    backup_path_for, capture_fx_values, list_backups, load_backup, restore_fx_values,
    save_backup_if_missing, DeviceBackup,
};
use crate::constants::*;

#[derive(Debug, Clone)]
struct CaptureDevice {
    guid: String,
    state: u32,
    friendly_name: String,
    installed: bool,
    existing_sfx: Vec<String>,
}

fn format_guid_braced(g: GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7],
    )
}

fn ensure_admin() -> Result<(), String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    match hklm.open_subkey_with_flags(r"SOFTWARE\Classes\CLSID", KEY_WRITE) {
        Ok(_) => Ok(()),
        Err(_) => Err(
            "Требуются права Администратора! Запусти команду через UAC или терминал от имени Администратора."
                .to_string(),
        ),
    }
}

fn enumerate_capture_devices() -> Result<Vec<CaptureDevice>, String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let capture_root = hklm
        .open_subkey_with_flags(CAPTURE_DEVICES_KEY, KEY_READ)
        .map_err(|e| format!("Не удалось открыть ветку микрофонов в реестре: {}", e))?;

    let mut devices = Vec::new();
    for guid in capture_root.enum_keys().flatten() {
        let Ok(dev_key) = capture_root.open_subkey_with_flags(&guid, KEY_READ) else {
            continue;
        };
        let state: u32 = dev_key.get_value("DeviceState").unwrap_or(0);

        let friendly_name = if let Ok(props) = dev_key.open_subkey_with_flags("Properties", KEY_READ)
        {
            let desc: String = props.get_value(PKEY_DEVICE_DESC).unwrap_or_default();
            let adapter: String = props.get_value(PKEY_ADAPTER_NAME).unwrap_or_default();
            match (desc.is_empty(), adapter.is_empty()) {
                (false, false) => format!("{} ({})", desc, adapter),
                (false, true) => desc,
                (true, false) => adapter,
                (true, true) => "(Неизвестное устройство)".to_string(),
            }
        } else {
            "(Нет свойств)".to_string()
        };

        let mut existing_sfx = Vec::new();
        let mut installed = false;
        if let Ok(fx) = dev_key.open_subkey_with_flags("FxProperties", KEY_READ) {
            if let Ok(multi) = fx.get_value::<Vec<String>, _>(PKEY_COMPOSITE_FX_SFX_CLSID) {
                for id in multi {
                    if id.eq_ignore_ascii_case(APO_CLSID) {
                        installed = true;
                    }
                    existing_sfx.push(id);
                }
            }
            if let Ok(single) = fx.get_value::<String, _>(PKEY_FX_SFX_CLSID) {
                if single.eq_ignore_ascii_case(APO_CLSID) {
                    installed = true;
                }
                if !existing_sfx.iter().any(|x| x.eq_ignore_ascii_case(&single)) {
                    existing_sfx.push(single);
                }
            }
        }

        devices.push(CaptureDevice {
            guid,
            state,
            friendly_name,
            installed,
            existing_sfx,
        });
    }

    devices.sort_by_key(|d| (if d.state == 1 { 0 } else { 1 }, d.friendly_name.clone()));
    Ok(devices)
}

fn state_label(state: u32) -> &'static str {
    match state {
        1 => "ACTIVE",
        2 => "DISABLED",
        4 => "NOT_PRESENT",
        8 => "UNPLUGGED",
        _ => "OTHER",
    }
}

fn cmd_list() -> Result<(), String> {
    let devices = enumerate_capture_devices()?;
    if devices.is_empty() {
        println!("Устройства записи (микрофоны) не найдены.");
        return Ok(());
    }

    println!("Доступные микрофоны (Capture Endpoints):");
    println!("--------------------------------------------------------------------------");
    for (idx, dev) in devices.iter().enumerate() {
        let marker = if dev.installed { " [APO УСТАНОВЛЕН]" } else { "" };
        println!(
            "[{}] [{:9}] {}{}",
            idx + 1,
            state_label(dev.state),
            dev.friendly_name,
            marker
        );
        println!("    GUID: {}", dev.guid);
        if !dev.existing_sfx.is_empty() {
            println!("    SFX : {}", dev.existing_sfx.join(", "));
        }
    }
    println!("--------------------------------------------------------------------------");
    println!("Для установки: apo-ctl install <номер_или_GUID>");
    Ok(())
}

fn resolve_target_device(selector: &str, devices: &[CaptureDevice]) -> Result<CaptureDevice, String> {
    if let Ok(num) = selector.parse::<usize>() {
        if num >= 1 && num <= devices.len() {
            return Ok(devices[num - 1].clone());
        }
        return Err(format!(
            "Неверный номер микрофона: {}. Доступно от 1 до {}.",
            num,
            devices.len()
        ));
    }

    let norm = selector.trim().trim_matches(|c| c == '{' || c == '}');
    devices
        .iter()
        .find(|d| d.guid.trim_matches(|c| c == '{' || c == '}').eq_ignore_ascii_case(norm))
        .cloned()
        .ok_or_else(|| {
            format!(
                "Микрофон '{}' не найден. Проверь список через `apo-ctl list`.",
                selector
            )
        })
}

fn find_source_dll(explicit: Option<&str>) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        let path = PathBuf::from(p);
        if path.exists() {
            return Ok(path);
        }
        return Err(format!("Указанная DLL не найдена: {}", path.display()));
    }

    let mut exe_dir = std::env::current_exe().map_err(|e| e.to_string())?;
    exe_dir.pop();
    let beside = exe_dir.join("voicechange_apo.dll");
    if beside.exists() {
        return Ok(beside);
    }

    for candidate in [
        r"target\release\voicechange_apo.dll",
        r"target\debug\voicechange_apo.dll",
    ] {
        let p = PathBuf::from(candidate);
        if p.exists() {
            return Ok(p);
        }
    }

    Err("Не найден voicechange_apo.dll! Сначала выполни `cargo build --workspace`.".to_string())
}

fn register_com_and_apo() -> Result<(), String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);

    let clsid_path = format!(r"SOFTWARE\Classes\CLSID\{}", APO_CLSID);
    let (clsid_key, _) = hklm
        .create_subkey(&clsid_path)
        .map_err(|e| format!("Не удалось создать CLSID в реестре: {}", e))?;
    clsid_key
        .set_value("", &"VoIceChange Audio Filter APO")
        .map_err(|e| e.to_string())?;

    let (inproc_key, _) = clsid_key
        .create_subkey("InprocServer32")
        .map_err(|e| e.to_string())?;
    inproc_key
        .set_value("", &INSTALLED_DLL_PATH)
        .map_err(|e| e.to_string())?;
    inproc_key
        .set_value("ThreadingModel", &"Both")
        .map_err(|e| e.to_string())?;

    let apo_path = format!(
        r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{}",
        APO_CLSID
    );
    let (apo_key, _) = hklm
        .create_subkey(&apo_path)
        .map_err(|e| format!("Не удалось зарегистрировать APO в AudioEngine: {}", e))?;

    let interfaces = [
        IAudioProcessingObject::IID,
        IAudioProcessingObjectRT::IID,
        IAudioProcessingObjectConfiguration::IID,
        IAudioSystemEffects::IID,
        IAudioSystemEffects2::IID,
    ];

    apo_key
        .set_value("FriendlyName", &"VoIceChange Audio Filter APO")
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("Copyright", &"VoIceChange Manager")
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MajorVersion", &1u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MinorVersion", &0u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("Flags", &APO_REG_FLAGS)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MinInputConnections", &1u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MaxInputConnections", &1u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MinOutputConnections", &1u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MaxOutputConnections", &1u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("MaxInstances", &16u32)
        .map_err(|e| e.to_string())?;
    apo_key
        .set_value("NumAPOInterfaces", &(interfaces.len() as u32))
        .map_err(|e| e.to_string())?;

    for (idx, iid) in interfaces.iter().enumerate() {
        let key_name = format!("APOInterface{}", idx);
        apo_key
            .set_value(&key_name, &format_guid_braced(*iid))
            .map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn cmd_install(selector: &str, dll_override: Option<&str>) -> Result<(), String> {
    ensure_admin()?;
    let devices = enumerate_capture_devices()?;
    let target = resolve_target_device(selector, &devices)?;
    let src_dll = find_source_dll(dll_override)?;

    println!("Выбран микрофон: {}", target.friendly_name);
    println!("GUID устройства: {}", target.guid);

    fs::create_dir_all(INSTALL_DIR)
        .map_err(|e| format!("Не удалось создать {}: {}", INSTALL_DIR, e))?;

    println!("[1/6] Копируем DLL в {}...", INSTALLED_DLL_PATH);
    if fs::copy(&src_dll, INSTALLED_DLL_PATH).is_err() {
        println!("      DLL занята службой Audiosrv — временно останавливаем службу...");
        system::stop_audio_services()?;
        fs::copy(&src_dll, INSTALLED_DLL_PATH).map_err(|e| {
            format!(
                "Не удалось скопировать DLL даже после остановки Audiosrv: {}",
                e
            )
        })?;
    }

    // Очищаем старый диагностический лог перед новой установкой
    let _ = fs::remove_file(DEBUG_LOG_PATH);

    println!("[2/6] Настраиваем права каталогов (LOCAL SERVICE + Users) и подписываем DLL...");
    system::configure_directory_permissions()?;
    let sig_status = system::sign_installed_dll()?;
    println!("      Подпись DLL: {}", sig_status);

    println!("[3/6] Регистрируем COM CLSID и AudioProcessingObjects...");
    register_com_and_apo()?;

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let (audio_key, _) = hklm
        .create_subkey(AUDIO_GLOBAL_KEY)
        .map_err(|e| format!("Не удалось открыть {}: {}", AUDIO_GLOBAL_KEY, e))?;
    let prev_disable_protected: Option<u32> = audio_key.get_value(DISABLE_PROTECTED_AUDIODG).ok();
    audio_key
        .set_value(DISABLE_PROTECTED_AUDIODG, &1u32)
        .map_err(|e| format!("Не удалось установить DisableProtectedAudioDG: {}", e))?;

    let dev_path = format!(r"{}\{}", CAPTURE_DEVICES_KEY, target.guid);
    let fx_path = format!(r"{}\FxProperties", dev_path);

    println!("[4/6] Проверяем права и сохраняем заводской бэкап FxProperties...");
    let fx_existed = hklm.open_subkey_with_flags(&fx_path, KEY_READ).is_ok();
    if fx_existed {
        if hklm.open_subkey_with_flags(&fx_path, KEY_WRITE).is_err() {
            system::take_registry_key_ownership(&fx_path)?;
        }
    } else {
        if hklm.open_subkey_with_flags(&dev_path, KEY_WRITE).is_err() {
            system::take_registry_key_ownership(&dev_path)?;
        }
        hklm.create_subkey(&fx_path)
            .map_err(|e| format!("Не удалось создать FxProperties: {}", e))?;
    }

    let fx_key = hklm
        .open_subkey_with_flags(&fx_path, KEY_READ | KEY_WRITE)
        .map_err(|e| format!("Нет доступа на запись в FxProperties: {}", e))?;

    let backup = DeviceBackup {
        device_guid: target.guid.clone(),
        friendly_name: target.friendly_name.clone(),
        fx_key_existed: fx_existed,
        fx_values: capture_fx_values(&fx_key),
        prev_disable_protected_audiodg: prev_disable_protected,
    };
    let (bpath, created) = save_backup_if_missing(&backup)?;
    if created {
        println!("      Заводской бэкап сохранён: {}", bpath.display());
    } else {
        println!(
            "      Используется ранее сохранённый заводской бэкап: {}",
            bpath.display()
        );
    }

    println!("[5/6] Прописываем PKEY_FX_Association + SFX (Default / Communications / Speech / Raw)...");

    // ОБЯЗАТЕЛЬНО: без PKEY_FX_Association Windows игнорирует FxProperties на USB-микрофонах без штатного APO.
    if fx_key.get_value::<String, _>(PKEY_FX_ASSOCIATION).is_err() {
        fx_key
            .set_value(PKEY_FX_ASSOCIATION, &KSNODETYPE_ANY)
            .map_err(|e| format!("Не удалось записать PKEY_FX_Association: {}", e))?;
    }

    // Собираем список сторонних (не наших) заводских SFX, если они есть.
    let mut external_sfx: Vec<String> = Vec::new();
    if let Ok(multi) = fx_key.get_value::<Vec<String>, _>(PKEY_COMPOSITE_FX_SFX_CLSID) {
        for item in multi {
            let trimmed = item.trim();
            if !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case(APO_CLSID)
                && !external_sfx.iter().any(|x| x.eq_ignore_ascii_case(trimmed))
            {
                external_sfx.push(trimmed.to_string());
            }
        }
    }
    if let Ok(single) = fx_key.get_value::<String, _>(PKEY_FX_SFX_CLSID) {
        let trimmed = single.trim();
        if !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case(APO_CLSID)
            && !external_sfx.iter().any(|x| x.eq_ignore_ascii_case(trimmed))
        {
            external_sfx.push(trimmed.to_string());
        }
    }

    if external_sfx.is_empty() {
        // Нет заводских эффектов -> используем классический PKEY_FX_StreamEffectClsid (,5),
        // который поддерживается во всех версиях Windows 10 и 11.
        let _ = fx_key.delete_value(PKEY_COMPOSITE_FX_SFX_CLSID);
        fx_key
            .set_value(PKEY_FX_SFX_CLSID, &APO_CLSID)
            .map_err(|e| format!("Не удалось записать PKEY_FX_StreamEffectClsid: {}", e))?;
        println!("      Режим привязки: одиночный SFX (PKEY_FX_StreamEffectClsid ,5)");
    } else {
        // Есть заводской эффект -> объединяем через CompositeFX (,13).
        let _ = fx_key.delete_value(PKEY_FX_SFX_CLSID);
        external_sfx.push(APO_CLSID.to_string());
        fx_key
            .set_value(PKEY_COMPOSITE_FX_SFX_CLSID, &external_sfx)
            .map_err(|e| format!("Не удалось записать PKEY_CompositeFX_StreamEffectClsid: {}", e))?;
        println!(
            "      Режим привязки: цепочка CompositeFX (,13) из {} эффектов",
            external_sfx.len()
        );
    }

    let mut modes: Vec<String> = fx_key
        .get_value::<Vec<String>, _>(PKEY_SFX_PROCESSING_MODES)
        .unwrap_or_default();
    for required_mode in [
        AUDIO_MODE_DEFAULT,
        AUDIO_MODE_COMMUNICATIONS,
        AUDIO_MODE_SPEECH,
        AUDIO_MODE_RAW,
    ] {
        if !modes.iter().any(|m| m.eq_ignore_ascii_case(required_mode)) {
            modes.push(required_mode.to_string());
        }
    }
    fx_key
        .set_value(PKEY_SFX_PROCESSING_MODES, &modes)
        .map_err(|e| format!("Не удалось записать PKEY_SFX_ProcessingModes: {}", e))?;

    fx_key
        .set_value(PKEY_DISABLE_SYSFX, &0u32)
        .map_err(|e| format!("Не удалось включить SysFx: {}", e))?;

    println!("[6/6] Перезапускаем службы AudioEndpointBuilder и Audiosrv...");
    system::restart_audio_services()?;

    println!(
        "\nГотово! VoIceChange APO подключён к микрофону '{}'.",
        target.friendly_name
    );
    println!("Теперь в ОБЫЧНОМ терминале (без админа) запусти живую проверку:");
    println!("  ./target/debug/apo-testhost.exe --live");
    Ok(())
}

fn restore_single_backup(path: &Path) -> Result<Option<u32>, String> {
    let backup = load_backup(path)?;
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let fx_path = format!(r"{}\{}\FxProperties", CAPTURE_DEVICES_KEY, backup.device_guid);

    if hklm.open_subkey_with_flags(&fx_path, KEY_WRITE).is_err() {
        let _ = system::take_registry_key_ownership(&fx_path);
    }

    let fx_key = hklm
        .open_subkey_with_flags(&fx_path, KEY_READ | KEY_WRITE)
        .map_err(|e| format!("Не удалось открыть {} для отката: {}", fx_path, e))?;

    restore_fx_values(&fx_key, &backup.fx_values)?;
    let _ = fs::remove_file(path);

    println!(
        "  Восстановлен микрофон: {} ({})",
        backup.friendly_name, backup.device_guid
    );
    Ok(backup.prev_disable_protected_audiodg)
}

fn cmd_restore(selector: &str) -> Result<(), String> {
    ensure_admin()?;
    let mut prev_protected_flag: Option<Option<u32>> = None;

    if selector == "--all" {
        let backups = list_backups();
        if backups.is_empty() {
            println!("Сохранённых бэкапов не найдено — восстанавливать нечего.");
            return Ok(());
        }
        println!(
            "Восстанавливаем все устройства из бэкапов ({}):",
            backups.len()
        );
        for path in backups {
            prev_protected_flag = Some(restore_single_backup(&path)?);
        }
    } else {
        let devices = enumerate_capture_devices()?;
        let target = resolve_target_device(selector, &devices)?;
        let path = backup_path_for(&target.guid);
        if !path.exists() {
            return Err(format!(
                "Бэкап для микрофона {} не найден ({}).",
                target.guid,
                path.display()
            ));
        }
        prev_protected_flag = Some(restore_single_backup(&path)?);
    }

    if list_backups().is_empty() {
        if let Some(prev) = prev_protected_flag {
            let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
            if let Ok(audio_key) = hklm.open_subkey_with_flags(AUDIO_GLOBAL_KEY, KEY_WRITE) {
                match prev {
                    Some(v) => {
                        let _ = audio_key.set_value(DISABLE_PROTECTED_AUDIODG, &v);
                    }
                    None => {
                        let _ = audio_key.delete_value(DISABLE_PROTECTED_AUDIODG);
                    }
                }
            }
        }
    }

    println!("Перезапускаем службы AudioEndpointBuilder и Audiosrv...");
    system::restart_audio_services()?;
    println!("Откат завершён. Микрофон возвращён в исходное заводское состояние.");
    Ok(())
}

fn cmd_status() -> Result<(), String> {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let com_ok = hklm
        .open_subkey_with_flags(format!(r"SOFTWARE\Classes\CLSID\{}", APO_CLSID), KEY_READ)
        .is_ok();
    let apo_ok = hklm
        .open_subkey_with_flags(
            format!(
                r"SOFTWARE\Classes\AudioEngine\AudioProcessingObjects\{}",
                APO_CLSID
            ),
            KEY_READ,
        )
        .is_ok();
    let disable_protected: Option<u32> = hklm
        .open_subkey_with_flags(AUDIO_GLOBAL_KEY, KEY_READ)
        .ok()
        .and_then(|k| k.get_value(DISABLE_PROTECTED_AUDIODG).ok());

    println!("Статус VoIceChange APO:");
    println!(
        "  DLL в ProgramData : {}",
        Path::new(INSTALLED_DLL_PATH).exists()
    );
    println!("  Подпись DLL       : {}", system::check_dll_signature());
    println!("  Регистрация COM   : {}", com_ok);
    println!("  Регистрация APO   : {}", apo_ok);
    println!("  DisableProtectedDG: {:?}", disable_protected);
    println!("  Файлов бэкапа     : {}", list_backups().len());
    println!(
        "  Shared Memory жив : {}",
        ShmClient::try_open_default().is_some()
    );

    let devices = enumerate_capture_devices()?;
    let installed: Vec<_> = devices.into_iter().filter(|d| d.installed).collect();
    if installed.is_empty() {
        println!("  Активных привязок : нет");
    } else {
        println!("  Подключённые микрофоны:");
        for d in installed {
            println!("    - {} ({})", d.friendly_name, d.guid);
        }
    }
    Ok(())
}

fn cmd_diag() -> Result<(), String> {
    cmd_status()?;
    println!("\n--- Проверка процесса audiodg.exe ---");
    println!("{}", system::check_audiodg_status());

    println!("\n--- Содержимое FxProperties подключённых микрофонов ---");
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let devices = enumerate_capture_devices()?;
    for dev in devices.into_iter().filter(|d| d.installed) {
        println!("Устройство: {} ({})", dev.friendly_name, dev.guid);
        let fx_path = format!(r"{}\{}\FxProperties", CAPTURE_DEVICES_KEY, dev.guid);
        if let Ok(fx) = hklm.open_subkey_with_flags(&fx_path, KEY_READ) {
            for (name, val) in fx.enum_values().flatten() {
                println!("  {} = {:?}", name, val);
            }
        }
    }

    println!("\n--- Лог {} (последние 30 строк) ---", DEBUG_LOG_PATH);
    match fs::read_to_string(DEBUG_LOG_PATH) {
        Ok(text) => {
            let lines: Vec<&str> = text.lines().collect();
            let start = lines.len().saturating_sub(30);
            for line in &lines[start..] {
                println!("  {}", line);
            }
        }
        Err(_) => {
            println!("  (лог пока пуст — либо audiodg.exe ещё не загружал DLL, либо микрофон не открывался)");
        }
    }
    Ok(())
}

fn print_usage() {
    println!("VoIceChange APO Control (apo-ctl)");
    println!("Использование:");
    println!("  apo-ctl list                                Показать все микрофоны и их номера/GUID");
    println!("  apo-ctl status                              Проверить статус установки и подписи DLL");
    println!("  apo-ctl diag                                Показать полную диагностику и лог audiodg.exe");
    println!("  apo-ctl install <номер|GUID> [--dll <путь>] Установить APO на микрофон (нужен Админ)");
    println!("  apo-ctl restore <номер|GUID|--all>          Вернуть заводские настройки (нужен Админ)");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        return;
    }

    let result = match args[0].as_str() {
        "list" => cmd_list(),
        "status" => cmd_status(),
        "diag" => cmd_diag(),
        "install" => {
            if args.len() < 2 {
                Err("Укажи номер или GUID микрофона. Посмотри список через `apo-ctl list`.".to_string())
            } else {
                let mut dll_opt = None;
                let mut i = 2;
                while i < args.len() {
                    if args[i] == "--dll" && i + 1 < args.len() {
                        dll_opt = Some(args[i + 1].as_str());
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                cmd_install(&args[1], dll_opt)
            }
        }
        "restore" => {
            if args.len() < 2 {
                Err("Укажи номер/GUID микрофона или `--all`.".to_string())
            } else {
                cmd_restore(&args[1])
            }
        }
        _ => {
            print_usage();
            Ok(())
        }
    };

    if let Err(err) = result {
        eprintln!("ОШИБКА: {}", err);
        std::process::exit(1);
    }
}
