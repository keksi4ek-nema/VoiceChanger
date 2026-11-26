mod audio_cue;
mod hotkeys;
mod icons;
mod tray;

use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use rvc_engine::RvcProcessorFactory;
use tray_icon::menu::MenuEvent;
use vc_core::{ConfigStore, VoiceEngine};

use crate::audio_cue::AudioCuePlayer;
use crate::hotkeys::{HotkeyAction, HotkeyRouter};
use crate::tray::{create_tray, refresh_tray};

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt: Point,
}

#[link(name = "user32")]
extern "system" {
    fn PeekMessageW(
        lp_msg: *mut Msg,
        hwnd: *mut c_void,
        w_msg_filter_min: u32,
        w_msg_filter_max: u32,
        w_remove_msg: u32,
    ) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> isize;
}

const PM_REMOVE: u32 = 0x0001;
const WM_QUIT: u32 = 0x0012;

fn pump_win32_messages() -> bool {
    let mut msg = Msg {
        hwnd: ptr::null_mut(),
        message: 0,
        wparam: 0,
        lparam: 0,
        time: 0,
        pt: Point { x: 0, y: 0 },
    };

    unsafe {
        while PeekMessageW(&mut msg, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                return false;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    true
}

fn main() {
    if let Err(err) = run() {
        eprintln!("ОШИБКА ЗАПУСКА: {}", err);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let root_dir = std::env::current_dir().map_err(|e| e.to_string())?;
    let store = ConfigStore::new(&root_dir);
    let mut configs = store.load_or_init()?;

    println!("=============================================================");
    println!(" VoIceChange Manager (Этап 4.2 — RVC ONNX + DirectML + Пул)");
    println!("=============================================================");
    println!("Конфиги загружены из: {}", store.config_dir().display());
    println!(
        "Хоткеи: [Войс мод ON / след.] = {} | [OFF / Оригинал] = {}",
        configs.app.hotkeys.voice_mod_on, configs.app.hotkeys.voice_mod_off
    );

    println!("Инициализация RVC-движка (предзагрузка общих моделей и активного пула)...");
    let factory = Arc::new(RvcProcessorFactory::new(&root_dir, configs.app.rvc.clone()));
    println!("Статус RVC: {}", factory.backend_summary());

    let active_tpl = configs.active_template();
    let engine = VoiceEngine::start(
        active_tpl,
        configs.voice_map(),
        configs.app.noise_gate.clone(),
        factory,
    )?;

    let mut cue = AudioCuePlayer::new(configs.app.audio_cue.enabled, configs.app.audio_cue.volume);
    let mut hotkey_router = HotkeyRouter::new(&configs.app.hotkeys)?;
    let initial_snap = engine.snapshot();
    let tray = create_tray(&store, &initial_snap, &configs.templates, cue.is_enabled())?;

    println!("Активный шаблон: {}", initial_snap.template_name);
    for s in &initial_snap.slots {
        println!("  Слот {}: {} [{}]", s.slot_number, s.name, s.backend);
    }
    println!("\nИконка в системном трее активна. Сверни окно и тестируй хоткеи в Discord!");
    println!("Для выхода: ПКМ по иконке в трее -> Выход.");

    let hk_rx = GlobalHotKeyEvent::receiver();
    let menu_rx = MenuEvent::receiver();

    loop {
        if !pump_win32_messages() {
            break;
        }

        // 1. Обработка глобальных хоткеев
        while let Ok(event) = hk_rx.try_recv() {
            if event.state != HotKeyState::Pressed {
                continue;
            }
            let Some(action) = hotkey_router.action_for_id(event.id) else {
                continue;
            };
            match action {
                HotkeyAction::VoiceModOnNext => {
                    let slot = engine.trigger_voice_mod_next();
                    let snap = engine.snapshot();
                    cue.play_slot(slot);
                    refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                    println!(
                        "[hotkey] Войс мод -> Слот {}: {} [{}]",
                        slot,
                        snap.slots[slot - 1].name,
                        snap.slots[slot - 1].backend
                    );
                }
                HotkeyAction::VoiceModOff => {
                    let slot = engine.trigger_voice_mod_off();
                    let snap = engine.snapshot();
                    cue.play_slot(slot);
                    refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                    println!("[hotkey] Войс мод ВЫКЛ -> Слот 1: Оригинал (Bypass)");
                }
                HotkeyAction::DirectSlot(target) => {
                    if let Some(slot) = engine.select_slot(target) {
                        let snap = engine.snapshot();
                        cue.play_slot(slot);
                        refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                        println!(
                            "[hotkey] Прямой выбор -> Слот {}: {} [{}]",
                            slot,
                            snap.slots[slot - 1].name,
                            snap.slots[slot - 1].backend
                        );
                    }
                }
            }
        }

        // 2. Обработка кликов по меню в трее
        let mut quit_requested = false;
        while let Ok(event) = menu_rx.try_recv() {
            let id = event.id.0.as_str();
            if let Some(slot_str) = id.strip_prefix("slot:") {
                if let Ok(slot_num) = slot_str.parse::<usize>() {
                    if let Some(slot) = engine.select_slot(slot_num) {
                        let snap = engine.snapshot();
                        cue.play_slot(slot);
                        refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                        println!("[tray] Слот {}: {}", slot, snap.slots[slot - 1].name);
                    }
                }
            } else if let Some(tpl_id) = id.strip_prefix("tpl:") {
                if let Some(tpl) = configs.templates.iter().find(|t| t.id == tpl_id).cloned() {
                    configs.app.active_template_id = tpl.id.clone();
                    let _ = store.save_app(&configs.app);
                    let snap = engine.apply_template(tpl, configs.voice_map());
                    cue.play_template_switched();
                    refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                    println!("[tray] Применён шаблон пула: {}", snap.template_name);
                }
            } else if id == "toggle:noise_gate" {
                configs.app.noise_gate.enabled = !configs.app.noise_gate.enabled;
                let _ = store.save_app(&configs.app);
                engine.update_noise_gate(configs.app.noise_gate.clone());
                let snap = engine.snapshot();
                refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                println!(
                    "[tray] Noise Gate: {}",
                    if configs.app.noise_gate.enabled {
                        "ВКЛ"
                    } else {
                        "ВЫКЛ"
                    }
                );
            } else if id == "toggle:audio_cue" {
                configs.app.audio_cue.enabled = !configs.app.audio_cue.enabled;
                cue.set_enabled(configs.app.audio_cue.enabled);
                let _ = store.save_app(&configs.app);
                let snap = engine.snapshot();
                refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                println!(
                    "[tray] Audio Cue в наушники: {}",
                    if cue.is_enabled() { "ВКЛ" } else { "ВЫКЛ" }
                );
            } else if id == "action:reload" {
                match store.load_or_init() {
                    Ok(reloaded) => {
                        configs = reloaded;
                        if let Err(e) = hotkey_router.reload(&configs.app.hotkeys) {
                            eprintln!("[reload] Ошибка хоткеев: {}", e);
                        }
                        cue = AudioCuePlayer::new(
                            configs.app.audio_cue.enabled,
                            configs.app.audio_cue.volume,
                        );
                        engine.update_noise_gate(configs.app.noise_gate.clone());
                        let snap =
                            engine.apply_template(configs.active_template(), configs.voice_map());
                        refresh_tray(&tray, &store, &snap, &configs.templates, cue.is_enabled());
                        println!("[tray] YAML-конфиги успешно перечитаны.");
                    }
                    Err(e) => eprintln!("[reload] Ошибка чтения конфигов: {}", e),
                }
            } else if id == "action:quit" {
                quit_requested = true;
                break;
            }
        }

        if quit_requested {
            break;
        }

        thread::sleep(Duration::from_millis(12));
    }

    drop(tray);
    drop(engine);
    println!("VoIceChange Manager остановлен. Микрофон возвращён в оригинал.");
    Ok(())
}
