use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui;
use global_hotkey::{GlobalHotKeyEvent, HotKeyState};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use vc_core::{
    ConfigStore, EngineSnapshot, HotkeyConfig, LoadedConfigs, PoolTemplate, VoiceEngine,
    VoiceProfile,
};

use crate::audio_cue::AudioCuePlayer;
use crate::hotkeys::{HotkeyAction, HotkeyBindStatus, HotkeyRouter};
use crate::hud::HudController;
use crate::icons::{
    default_icon_for_profile, tray_icon_for_voice, window_icon_for_voice, BuiltinIcon,
};
use crate::win32;

/// События из фонового потока трея/хоткеев в GUI.
#[derive(Debug, Clone)]
pub enum TrayUiEvent {
    StateChanged(EngineSnapshot),
    TemplateApplied {
        template_id: String,
        snap: EngineSnapshot,
    },
    ToggleNoiseGate,
    ToggleAudioCue,
    ToggleHud,
    ShowWindow,
    QuitRequested,
    Log(String),
}

enum TrayCommand {
    Refresh {
        snap: EngineSnapshot,
        templates: Vec<PoolTemplate>,
        voices: HashMap<String, VoiceProfile>,
        audio_cue_enabled: bool,
        hud_enabled: bool,
        show_hud: bool,
        play_slot_cue: Option<usize>,
    },
    UpdateAudioCue {
        enabled: bool,
        volume: f32,
        test_slot: Option<usize>,
    },
    SetHudEnabled(bool),
    TestHud(EngineSnapshot),
    NotifyMinimized(String),
    ReloadHotkeys(HotkeyConfig),
    UpdateTemplates {
        templates: Vec<PoolTemplate>,
        voices: HashMap<String, VoiceProfile>,
    },
    Shutdown,
}

pub struct TrayRefreshState {
    pub snap: EngineSnapshot,
    pub templates: Vec<PoolTemplate>,
    pub voices: HashMap<String, VoiceProfile>,
    pub audio_cue_enabled: bool,
    pub hud_enabled: bool,
    pub show_hud: bool,
    pub play_slot_cue: Option<usize>,
}

pub struct TrayServiceHandle {
    cmd_tx: Sender<TrayCommand>,
    ui_rx: Receiver<TrayUiEvent>,
    hotkey_statuses: Arc<Mutex<Vec<HotkeyBindStatus>>>,
    running: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl TrayServiceHandle {
    pub fn start(
        egui_ctx: egui::Context,
        store_root: std::path::PathBuf,
        engine: Arc<VoiceEngine>,
        initial_configs: LoadedConfigs,
        main_hwnd: Arc<AtomicIsize>,
        allow_quit: Arc<AtomicBool>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<TrayCommand>();
        let (ui_tx, ui_rx) = mpsc::channel::<TrayUiEvent>();
        let hotkey_statuses = Arc::new(Mutex::new(Vec::new()));
        let hk_statuses_worker = Arc::clone(&hotkey_statuses);
        let running = Arc::new(AtomicBool::new(true));
        let running_worker = Arc::clone(&running);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_worker = Arc::clone(&exited);

        let worker = thread::Builder::new()
            .name("vc-tray-hotkeys".to_string())
            .spawn(move || {
                let store = ConfigStore::new(&store_root);
                let root_for_shutdown = store_root.clone();
                let _session_end_guard = win32::SessionEndGuard::install(move || {
                    crate::vbcable::run_restore_mic_mode(&root_for_shutdown);
                });
                let hud = HudController::start();
                let mut templates = initial_configs.templates.clone();
                let mut voices_map = initial_configs.voice_map();
                let mut hud_enabled = initial_configs.app.hud_overlay;
                let mut cue = AudioCuePlayer::new(
                    initial_configs.app.audio_cue.enabled,
                    initial_configs.app.audio_cue.volume,
                );

                let mut hotkey_router = match HotkeyRouter::new(&initial_configs.app.hotkeys) {
                    Ok(router) => {
                        if let Ok(mut guard) = hk_statuses_worker.lock() {
                            *guard = router.statuses();
                        }
                        Some(router)
                    }
                    Err(err) => {
                        let _ = ui_tx.send(TrayUiEvent::Log(format!("Ошибка клавиш: {}", err)));
                        None
                    }
                };

                let init_snap = engine.snapshot();
                let tray = match create_tray(
                    &store,
                    &init_snap,
                    &templates,
                    &voices_map,
                    cue.is_enabled(),
                    hud_enabled,
                ) {
                    Ok(t) => Some(t),
                    Err(err) => {
                        let _ = ui_tx.send(TrayUiEvent::Log(format!("Значок в панели управления недоступен: {}", err)));
                        None
                    }
                };
                sync_window_chrome(&egui_ctx, &store, &init_snap, &voices_map);

                let hk_rx = GlobalHotKeyEvent::receiver();
                let menu_rx = MenuEvent::receiver();
                let tray_ev_rx = TrayIconEvent::receiver();

                while running_worker.load(Ordering::Acquire) {
                    if !win32::pump_thread_messages() {
                        break;
                    }

                    // 1. Команды от GUI
                    let mut should_exit = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            TrayCommand::Refresh {
                                snap,
                                templates: new_tpls,
                                voices: new_voices,
                                audio_cue_enabled,
                                hud_enabled: new_hud,
                                show_hud,
                                play_slot_cue,
                            } => {
                                templates = new_tpls;
                                voices_map = new_voices;
                                hud_enabled = new_hud;
                                cue.update(audio_cue_enabled, cue.volume());
                                if let Some(slot) = play_slot_cue {
                                    cue.play_slot(slot);
                                }
                                if let Some(ref t) = tray {
                                    refresh_tray(
                                        t,
                                        &store,
                                        &snap,
                                        &templates,
                                        &voices_map,
                                        cue.is_enabled(),
                                        hud_enabled,
                                    );
                                }
                                sync_window_chrome(&egui_ctx, &store, &snap, &voices_map);
                                if show_hud && hud_enabled {
                                    show_hud_snapshot(&hud, &snap);
                                }
                            }
                            TrayCommand::UpdateAudioCue {
                                enabled,
                                volume,
                                test_slot,
                            } => {
                                cue.update(enabled, volume);
                                if let Some(slot) = test_slot {
                                    cue.play_slot(slot);
                                }
                                let snap = engine.snapshot();
                                if let Some(ref t) = tray {
                                    refresh_tray(
                                        t,
                                        &store,
                                        &snap,
                                        &templates,
                                        &voices_map,
                                        cue.is_enabled(),
                                        hud_enabled,
                                    );
                                }
                            }
                            TrayCommand::SetHudEnabled(enabled) => {
                                hud_enabled = enabled;
                                let snap = engine.snapshot();
                                if let Some(ref t) = tray {
                                    refresh_tray(
                                        t,
                                        &store,
                                        &snap,
                                        &templates,
                                        &voices_map,
                                        cue.is_enabled(),
                                        hud_enabled,
                                    );
                                }
                            }
                            TrayCommand::TestHud(snap) => {
                                show_hud_snapshot(&hud, &snap);
                            }
                            TrayCommand::NotifyMinimized(msg) => {
                                hud.show_notice(msg);
                            }
                            TrayCommand::ReloadHotkeys(cfg) => {
                                if let Some(ref mut router) = hotkey_router {
                                    let st = router.reload(&cfg);
                                    if let Ok(mut guard) = hk_statuses_worker.lock() {
                                        *guard = st;
                                    }
                                }
                            }
                            TrayCommand::UpdateTemplates {
                                templates: new_tpls,
                                voices: new_voices,
                            } => {
                                templates = new_tpls;
                                voices_map = new_voices;
                                let snap = engine.snapshot();
                                if let Some(ref t) = tray {
                                    refresh_tray(
                                        t,
                                        &store,
                                        &snap,
                                        &templates,
                                        &voices_map,
                                        cue.is_enabled(),
                                        hud_enabled,
                                    );
                                }
                            }
                            TrayCommand::Shutdown => {
                                should_exit = true;
                                break;
                            }
                        }
                    }
                    if should_exit {
                        break;
                    }

                    // 2. Глобальные хоткеи (работают даже когда окно скрыто в трее)
                    while let Ok(event) = hk_rx.try_recv() {
                        if event.state != HotKeyState::Pressed {
                            continue;
                        }
                        let Some(action) = hotkey_router
                            .as_ref()
                            .and_then(|r| r.action_for_id(event.id))
                        else {
                            continue;
                        };
                        let switched_slot = match action {
                            HotkeyAction::VoiceModOnNext => Some(engine.trigger_voice_mod_next()),
                            HotkeyAction::VoiceModOff => Some(engine.trigger_voice_mod_off()),
                            HotkeyAction::DirectSlot(target) => engine.select_slot(target),
                        };
                        if let Some(slot) = switched_slot {
                            let snap = engine.snapshot();
                            cue.play_slot(slot);
                            if let Some(ref t) = tray {
                                refresh_tray(
                                    t,
                                    &store,
                                    &snap,
                                    &templates,
                                    &voices_map,
                                    cue.is_enabled(),
                                    hud_enabled,
                                );
                            }
                            sync_window_chrome(&egui_ctx, &store, &snap, &voices_map);
                            if hud_enabled {
                                show_hud_snapshot(&hud, &snap);
                            }
                            let _ = ui_tx.send(TrayUiEvent::StateChanged(snap));
                            egui_ctx.request_repaint();
                        } else if let HotkeyAction::DirectSlot(target) = action {
                            if hud_enabled
                                && engine
                                    .snapshot()
                                    .slots
                                    .get(target.saturating_sub(1))
                                    .and_then(|s| s.load_error.as_ref())
                                    .is_some()
                            {
                                hud.show_notice("Слот недоступен (ошибка модели)".to_string());
                            }
                        }
                    }

                    // 3. ЛКМ / двойной клик по иконке в трее -> открыть окно
                    while let Ok(ev) = tray_ev_rx.try_recv() {
                        let open = matches!(
                            ev,
                            TrayIconEvent::Click {
                                button: MouseButton::Left,
                                button_state: MouseButtonState::Up,
                                ..
                            } | TrayIconEvent::DoubleClick {
                                button: MouseButton::Left,
                                ..
                            }
                        );
                        if open {
                            wake_window(&egui_ctx, &main_hwnd);
                            let _ = ui_tx.send(TrayUiEvent::ShowWindow);
                        }
                    }

                    // 4. Меню ПКМ в трее
                    while let Ok(event) = menu_rx.try_recv() {
                        let id = event.id.0.as_str();
                        if id == "action:show_window" {
                            wake_window(&egui_ctx, &main_hwnd);
                            let _ = ui_tx.send(TrayUiEvent::ShowWindow);
                        } else if let Some(slot_str) = id.strip_prefix("slot:") {
                            if let Ok(slot_num) = slot_str.parse::<usize>() {
                                if let Some(slot) = engine.select_slot(slot_num) {
                                    let snap = engine.snapshot();
                                    cue.play_slot(slot);
                                    if let Some(ref t) = tray {
                                        refresh_tray(
                                            t,
                                            &store,
                                            &snap,
                                            &templates,
                                            &voices_map,
                                            cue.is_enabled(),
                                            hud_enabled,
                                        );
                                    }
                                    sync_window_chrome(&egui_ctx, &store, &snap, &voices_map);
                                    if hud_enabled {
                                        show_hud_snapshot(&hud, &snap);
                                    }
                                    let _ = ui_tx.send(TrayUiEvent::StateChanged(snap));
                                    egui_ctx.request_repaint();
                                }
                            }
                        } else if let Some(tpl_id) = id.strip_prefix("tpl:") {
                            if let Some(tpl) = templates.iter().find(|t| t.id == tpl_id).cloned() {
                                if let Ok(loaded) = store.load_or_init() {
                                    voices_map = loaded.voice_map();
                                }
                                let snap = engine.apply_template(tpl.clone(), voices_map.clone());
                                cue.play_template_switched();
                                if let Some(ref t) = tray {
                                    refresh_tray(
                                        t,
                                        &store,
                                        &snap,
                                        &templates,
                                        &voices_map,
                                        cue.is_enabled(),
                                        hud_enabled,
                                    );
                                }
                                sync_window_chrome(&egui_ctx, &store, &snap, &voices_map);
                                if hud_enabled {
                                    show_hud_snapshot(&hud, &snap);
                                }
                                let _ = ui_tx.send(TrayUiEvent::TemplateApplied {
                                    template_id: tpl.id,
                                    snap,
                                });
                                egui_ctx.request_repaint();
                            }
                        } else if id == "toggle:noise_gate" {
                            let _ = ui_tx.send(TrayUiEvent::ToggleNoiseGate);
                            egui_ctx.request_repaint();
                        } else if id == "toggle:audio_cue" {
                            let _ = ui_tx.send(TrayUiEvent::ToggleAudioCue);
                            egui_ctx.request_repaint();
                        } else if id == "toggle:hud" {
                            let _ = ui_tx.send(TrayUiEvent::ToggleHud);
                            egui_ctx.request_repaint();
                        } else if id == "action:quit" {
                            // 100% асинхронный выход без синхронных Win32-вызовов в главный поток (исключает deadlock).
                            allow_quit.store(true, Ordering::Release);
                            let _ = ui_tx.send(TrayUiEvent::QuitRequested);
                            let hwnd = main_hwnd.load(Ordering::Acquire);
                            if hwnd != 0 {
                                win32::request_window_close(hwnd);
                            }
                            egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            egui_ctx.request_repaint();
                            should_exit = true;
                            break;
                        }
                    }
                    if should_exit {
                        break;
                    }

                    thread::sleep(Duration::from_millis(12));
                }

                hud.shutdown();
                drop(tray);
                exited_worker.store(true, Ordering::Release);
            })
            .ok();

        Self {
            cmd_tx,
            ui_rx,
            hotkey_statuses,
            running,
            exited,
            worker,
        }
    }

    pub fn poll_events(&self) -> Vec<TrayUiEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ui_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn hotkey_statuses(&self) -> Vec<HotkeyBindStatus> {
        self.hotkey_statuses
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn refresh_state(&self, state: TrayRefreshState) {
        let _ = self.cmd_tx.send(TrayCommand::Refresh {
            snap: state.snap,
            templates: state.templates,
            voices: state.voices,
            audio_cue_enabled: state.audio_cue_enabled,
            hud_enabled: state.hud_enabled,
            show_hud: state.show_hud,
            play_slot_cue: state.play_slot_cue,
        });
    }

    pub fn update_audio_cue(&self, enabled: bool, volume: f32, test_slot: Option<usize>) {
        let _ = self.cmd_tx.send(TrayCommand::UpdateAudioCue {
            enabled,
            volume,
            test_slot,
        });
    }

    pub fn set_hud_enabled(&self, enabled: bool) {
        let _ = self.cmd_tx.send(TrayCommand::SetHudEnabled(enabled));
    }

    pub fn test_hud(&self, snap: EngineSnapshot) {
        let _ = self.cmd_tx.send(TrayCommand::TestHud(snap));
    }

    pub fn notify_minimized(&self, msg: impl Into<String>) {
        let _ = self.cmd_tx.send(TrayCommand::NotifyMinimized(msg.into()));
    }

    pub fn reload_hotkeys(&self, cfg: HotkeyConfig) {
        let _ = self.cmd_tx.send(TrayCommand::ReloadHotkeys(cfg));
    }

    pub fn update_templates(
        &self,
        templates: Vec<PoolTemplate>,
        voices: HashMap<String, VoiceProfile>,
    ) {
        let _ = self.cmd_tx.send(TrayCommand::UpdateTemplates { templates, voices });
    }

    pub fn shutdown(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(TrayCommand::Shutdown);
        if let Some(h) = self.worker.take() {
            let start = std::time::Instant::now();
            while !self.exited.load(Ordering::Acquire)
                && start.elapsed() < Duration::from_millis(500)
            {
                thread::sleep(Duration::from_millis(5));
            }
            if self.exited.load(Ordering::Acquire) {
                let _ = h.join();
            }
        }
    }
}

impl Drop for TrayServiceHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn wake_window(ctx: &egui::Context, main_hwnd: &Arc<AtomicIsize>) {
    let hwnd = main_hwnd.load(Ordering::Acquire);
    win32::show_window_async(hwnd);
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

fn friendly_slot_name(snap: &EngineSnapshot) -> String {
    if snap.active_slot == 1 {
        return "Обычный голос".to_string();
    }
    snap.slots
        .get(snap.active_slot.saturating_sub(1))
        .map(|s| s.name.clone())
        .unwrap_or_else(|| "Обычный голос".to_string())
}

fn resolve_icon_spec(
    store: &ConfigStore,
    snap: &EngineSnapshot,
    voices: &HashMap<String, VoiceProfile>,
) -> (BuiltinIcon, Option<String>, Option<std::path::PathBuf>) {
    if !snap.voice_mod_active || snap.active_slot == 1 {
        return (BuiltinIcon::App, None, None);
    }
    let slot = snap.slots.get(snap.active_slot.saturating_sub(1));
    let profile = slot
        .and_then(|s| s.voice_id.as_deref())
        .and_then(|id| voices.get(id));
    let fallback = default_icon_for_profile(profile, false);
    let raw_path = slot.and_then(|s| s.icon_path.clone());
    let disk_path = raw_path
        .as_deref()
        .filter(|p| !p.starts_with("builtin:"))
        .map(|p| store.resolve_asset_path(p));
    (fallback, raw_path, disk_path)
}

fn sync_window_chrome(
    ctx: &egui::Context,
    store: &ConfigStore,
    snap: &EngineSnapshot,
    voices: &HashMap<String, VoiceProfile>,
) {
    static LAST_ICON_KEY: std::sync::OnceLock<Mutex<String>> = std::sync::OnceLock::new();
    let name = friendly_slot_name(snap);
    let title = if snap.voice_mod_active {
        format!("VoIceChange — {}", name)
    } else {
        "VoIceChange — Выключено".to_string()
    };
    ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));

    let (fallback, raw_path, disk_path) = resolve_icon_spec(store, snap, voices);
    let icon_key = format!(
        "{:?}|{}",
        fallback,
        raw_path.as_deref().unwrap_or("")
    );
    let key_lock = LAST_ICON_KEY.get_or_init(|| Mutex::new(String::new()));
    let mut prev = key_lock.lock().unwrap_or_else(|e| e.into_inner());
    if *prev != icon_key {
        *prev = icon_key;
        let icon = window_icon_for_voice(fallback, raw_path.as_deref(), disk_path.as_deref());
        ctx.send_viewport_cmd(egui::ViewportCommand::Icon(Some(Arc::new(icon))));
    }
}

fn show_hud_snapshot(hud: &HudController, snap: &EngineSnapshot) {
    let name = friendly_slot_name(snap);
    hud.show(snap.active_slot, snap.voice_mod_active, name);
}

fn build_tray_menu(
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    audio_cue_enabled: bool,
    hud_enabled: bool,
) -> Menu {
    let menu = Menu::new();

    let open_item = MenuItem::with_id("action:show_window", "Открыть VoIceChange", true, None);
    let _ = menu.append(&open_item);
    let _ = menu.append(&PredefinedMenuItem::separator());

    for slot in &snap.slots {
        if !slot.is_original && slot.voice_id.is_none() {
            continue;
        }
        let failed = slot.load_error.is_some();
        let checked = !failed && snap.active_slot == slot.slot_number;
        let label = if slot.is_original {
            "Обычный голос (выкл.)".to_string()
        } else if failed {
            format!("{} (недоступен)", slot.name)
        } else {
            slot.name.clone()
        };
        let item = CheckMenuItem::with_id(
            format!("slot:{}", slot.slot_number),
            label,
            !failed,
            checked,
            None,
        );
        let _ = menu.append(&item);
    }

    if templates.len() > 1 {
        let _ = menu.append(&PredefinedMenuItem::separator());
        let tpl_submenu = Submenu::new("Наборы голосов", true);
        for tpl in templates {
            let checked = tpl.id == snap.template_id;
            let item = CheckMenuItem::with_id(
                format!("tpl:{}", tpl.id),
                &tpl.name,
                true,
                checked,
                None,
            );
            let _ = tpl_submenu.append(&item);
        }
        let _ = menu.append(&tpl_submenu);
    }

    let _ = menu.append(&PredefinedMenuItem::separator());

    let gate_item = CheckMenuItem::with_id(
        "toggle:noise_gate",
        "Убрать фоновый шум",
        true,
        snap.noise_gate_enabled,
        None,
    );
    let cue_item = CheckMenuItem::with_id(
        "toggle:audio_cue",
        "Звук переключения",
        true,
        audio_cue_enabled,
        None,
    );
    let hud_item = CheckMenuItem::with_id(
        "toggle:hud",
        "Уведомление на экране",
        true,
        hud_enabled,
        None,
    );
    let quit_item = MenuItem::with_id("action:quit", "Выйти", true, None);

    let _ = menu.append(&gate_item);
    let _ = menu.append(&cue_item);
    let _ = menu.append(&hud_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&quit_item);

    menu
}

fn create_tray(
    store: &ConfigStore,
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    voices: &HashMap<String, VoiceProfile>,
    audio_cue_enabled: bool,
    hud_enabled: bool,
) -> Result<TrayIcon, String> {
    let (fallback, raw_path, disk_path) = resolve_icon_spec(store, snap, voices);
    let icon = tray_icon_for_voice(fallback, raw_path.as_deref(), disk_path.as_deref());
    let menu = build_tray_menu(snap, templates, audio_cue_enabled, hud_enabled);
    let tooltip = make_tooltip(snap);

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(tooltip)
        .with_icon(icon)
        .build()
        .map_err(|e| format!("Не удалось создать значок в панели управления: {}", e))
}

fn refresh_tray(
    tray: &TrayIcon,
    store: &ConfigStore,
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    voices: &HashMap<String, VoiceProfile>,
    audio_cue_enabled: bool,
    hud_enabled: bool,
) {
    let (fallback, raw_path, disk_path) = resolve_icon_spec(store, snap, voices);
    let icon = tray_icon_for_voice(fallback, raw_path.as_deref(), disk_path.as_deref());
    let menu = build_tray_menu(snap, templates, audio_cue_enabled, hud_enabled);
    let tip = make_tooltip(snap);
    let _ = tray.set_tooltip(Some(""));
    let _ = tray.set_icon(Some(icon));
    let _ = tray.set_tooltip(Some(tip));
    tray.set_menu(Some(Box::new(menu)));
}

fn make_tooltip(snap: &EngineSnapshot) -> String {
    let name = friendly_slot_name(snap);
    if snap.voice_mod_active {
        format!("VoIceChange — {}", name)
    } else {
        "VoIceChange — Выключено".to_string()
    }
}
