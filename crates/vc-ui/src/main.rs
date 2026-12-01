#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod addons;
mod app;
mod audio_cue;
mod converter;
mod gfx;
mod hotkeys;
mod hud;
mod icons;
mod self_test;
mod telemetry_panel;
mod tray_service;
mod vbcable;
mod voice_studio;
mod win32;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use rvc_engine::RvcProcessorFactory;
use vc_core::{ConfigStore, VoiceEngine};

use crate::app::VoiceChangeApp;
use crate::icons::app_window_icon;

fn is_dir_writable(dir: &std::path::Path) -> bool {
    let probe = dir.join(format!(".vc_write_probe_{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn seed_bundled_assets(exe_dir: &std::path::Path, data_dir: &std::path::Path) {
    if exe_dir == data_dir {
        return;
    }
    let src_cat = exe_dir.join("catalog").join("voices_catalog.json");
    let dst_cat = data_dir.join("catalog").join("voices_catalog.json");
    if src_cat.is_file() && !dst_cat.is_file() {
        if let Some(parent) = dst_cat.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::copy(&src_cat, &dst_cat);
    }
    let src_conv = exe_dir.join("tools").join("rvc-converter");
    if src_conv.is_dir() {
        let dst_conv = data_dir.join("tools").join("rvc-converter");
        if let Ok(entries) = std::fs::read_dir(&src_conv) {
            for entry in entries.flatten() {
                let src_file = entry.path();
                if src_file.is_file() {
                    let dst_file = dst_conv.join(entry.file_name());
                    if !dst_file.is_file() {
                        let _ = std::fs::create_dir_all(&dst_conv);
                        let _ = std::fs::copy(&src_file, &dst_file);
                    }
                }
            }
        }
    }
}

/// Определяет рабочий каталог данных приложения строго от расположения `.exe` (без опоры на CWD):
/// 1. В debug-сборке — корень репозитория (по `Cargo.toml`).
/// 2. При наличии `portable.txt` или существующей `config/` рядом с `.exe` (если папка доступна на запись) — папка `.exe`.
/// 3. В остальных случаях (включая установку в `Program Files`) — `%LOCALAPPDATA%\VoIceChange`.
fn detect_root_dir() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()));

    if let Some(ref dir) = exe_dir {
        #[cfg(debug_assertions)]
        for ancestor in dir.ancestors() {
            if ancestor.join("Cargo.toml").is_file()
                && (ancestor.join("config").exists() || ancestor.join("crates").is_dir())
            {
                return ancestor.to_path_buf();
            }
        }

        let want_portable = dir.join("portable.txt").is_file() || dir.join("config").is_dir();
        if want_portable && is_dir_writable(dir) {
            return dir.clone();
        }
    }

    let data_dir = if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        PathBuf::from(local_app_data).join("VoIceChange")
    } else if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("VoIceChange")
    } else {
        exe_dir.clone().unwrap_or_else(|| PathBuf::from("."))
    };

    let _ = std::fs::create_dir_all(&data_dir);
    if let Some(ref dir) = exe_dir {
        seed_bundled_assets(dir, &data_dir);
    }
    data_dir
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].clone())
}

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let root_dir = detect_root_dir();

    // --- Режим быстрой автонастройки микрофона из установщика (без GUI и без ONNX) ---
    if args.iter().any(|a| a == "--calibrate-from-samples") {
        vc_core::init_diagnostics(&root_dir);
        let _ = voice_studio::calibrate_mic_from_saved_takes(&root_dir);
        return Ok(());
    }

    // --- Режим принудительного возврата микрофона (RunOnce, установщик, деинсталлятор) ---
    if args.iter().any(|a| a == "--restore-mic") {
        vc_core::init_diagnostics(&root_dir);
        vbcable::run_restore_mic_mode(&root_dir);
        return Ok(());
    }

    // --- Режим фонового сторожка микрофона (0% CPU, < 2 МБ ОЗУ, без GUI и без ONNX!) ---
    if args.iter().any(|a| a == "--watchdog-mic") {
        let parent_pid = arg_value(&args, "--pid")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let restore_id = arg_value(&args, "--restore-id").unwrap_or_default();
        let cable_id = arg_value(&args, "--cable-id").unwrap_or_default();
        if parent_pid != 0 && !restore_id.is_empty() {
            vbcable::run_mic_watchdog_mode(&root_dir, parent_pid, &restore_id, &cable_id);
        }
        return Ok(());
    }

    // При перезапуске ждём выхода предыдущего процесса
    if let Some(old_pid) = arg_value(&args, "--wait-pid").and_then(|s| s.parse::<u32>().ok()) {
        win32::wait_for_pid_exit(old_pid, 6_000);
        std::thread::sleep(Duration::from_millis(180));
    }

    // Вторая копия запустила бы второй аудиодвижок: оба борются за микрофон и CABLE Input.
    if !win32::acquire_single_instance() {
        win32::show_error_dialog(
            "VoIceChange",
            "Программа уже запущена. Найдите значок VoIceChange в области уведомлений (трей) или закройте старую копию.",
        );
        return Ok(());
    }

    vc_core::init_diagnostics(&root_dir);
    vc_core::install_panic_hook();

    let store = ConfigStore::new(&root_dir);
    let mut configs = match store.load_or_init() {
        Ok(c) => c,
        Err(err) => {
            vc_core::log_error(
                "startup",
                "Не удалось загрузить настройки config/*.yaml",
                Some(err.clone()),
            );
            win32::show_error_dialog(
                "VoIceChange — Ошибка конфигурации",
                &format!(
                    "Не удалось прочитать файлы настроек.\n\nДетали: {}\n\nПодробный журнал сохранён в папке logs/vc_app.log.",
                    err
                ),
            );
            return Ok(());
        }
    };

    let factory = Arc::new(RvcProcessorFactory::new(&root_dir, configs.app.rvc.clone()));
    let active_tpl = configs.active_template();

    // Автоподбор реального физического микрофона и виртуального кабеля (CABLE Input)
    let real_mic = vc_core::pick_real_microphone(configs.app.selected_mic_id.as_deref());
    if let Some(ref mic) = real_mic {
        if configs.app.selected_mic_id.as_deref() != Some(mic.id.as_str()) {
            configs.app.selected_mic_id = Some(mic.id.clone());
            let _ = store.save_app(&configs.app);
        }
    } else {
        vc_core::log_warn(
            "startup",
            "Физический микрофон не обнаружен при запуске — проверьте подключение микрофона.",
        );
    }

    let cable_in_id = vc_core::find_vbcable_endpoints().map(|(cin, _)| cin.id);
    if cable_in_id.is_none() {
        vc_core::log_info(
            "startup",
            "Виртуальный кабель VB-Cable пока не установлен — доступна установка в 1 клик.",
        );
    }

    let engine = match VoiceEngine::start_wasapi(
        active_tpl,
        configs.voice_map(),
        configs.app.noise_gate.clone(),
        Arc::clone(&factory) as Arc<dyn vc_core::ProcessorFactory>,
        real_mic.map(|m| m.id),
        cable_in_id,
    ) {
        Ok(e) => Arc::new(e),
        Err(err) => {
            vc_core::log_error(
                "startup",
                "Не удалось запустить аудиодвижок WASAPI",
                Some(err.clone()),
            );
            win32::show_error_dialog(
                "VoIceChange — Ошибка запуска движка",
                &format!(
                    "Не удалось запустить аудиодвижок VoIceChange.\n\nДетали: {}\n\nЖурнал: logs/vc_app.log",
                    err
                ),
            );
            return Ok(());
        }
    };

    let init_icon = app_window_icon();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("VoIceChange — Выключено")
            .with_inner_size([1020.0, 680.0])
            .with_min_inner_size([740.0, 520.0])
            .with_icon(Arc::new(init_icon)),
        ..Default::default()
    };

    eframe::run_native(
        "VoIceChange",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(VoiceChangeApp::new(
                cc, store, configs, factory, engine,
            )))
        }),
    )
}
