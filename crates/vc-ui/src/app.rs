use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CursorIcon, Order, Pos2, Rect, Rounding, Sense, Stroke, Vec2};
use rvc_engine::{AutoTuneTarget, RvcProcessorFactory};
use vc_core::{
    AudioEndpointInfo, AudioMeters, ConfigStore, EngineSnapshot, LoadedConfigs, PoolTemplate,
    RvcGlobalConfig, VoiceEngine, VoiceEngineConfig, VoiceProfile,
};

use crate::addons::{
    check_base_models_present, check_converter_status, default_base_models,
    import_ready_onnx_voice, load_local_catalog_into, open_url_in_browser,
    spawn_detect_system_python, spawn_fetch_catalog,
    spawn_install_base_models, spawn_install_catalog_voice, spawn_install_converter_addon,
    uninstall_converter_venv, AddonJobState, CatalogFetchState, ConverterAddonStatus,
    DEFAULT_CONVERTER_ZIP_SHA256, DEFAULT_CONVERTER_ZIP_URL, PROJECT_GITHUB_URL, VBCABLE_LICENSING_URL, VBCABLE_OFFICIAL_URL,
};
use crate::converter::{spawn_rvc_converter, ConverterJobState, ConverterRequest};
use crate::gfx::{
    accent_card_frame, apply_studio_theme, badge_pill, card_frame, draw_level_bar, draw_nav_icon,
    draw_pipeline_bar, draw_waveform_preview, NavIconKind, ACCENT, BG_APP, BG_CARD_ELEVATED,
    BG_INPUT, BG_SIDEBAR, BORDER_SUBTLE, STATUS_ERR, STATUS_OK, STATUS_WARN, TEXT_MUTED,
    TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::icons::{default_icon_for_profile, BuiltinIcon};
use crate::self_test::SelfMonitor;
use crate::telemetry_panel::TelemetryPanelState;
use crate::voice_studio::{
    delete_studio_take_files, load_saved_takes, persist_studio_take,
    spawn_auto_calibrate_multi_job, AutoTuneJobState, SavedStudioTake, StudioPlayer, VoiceRecorder,
    MAX_RECORD_SECS, MAX_SAVED_TAKES, SITUATION_PRESETS,
};
use crate::tray_service::{TrayRefreshState, TrayServiceHandle, TrayUiEvent};
use crate::vbcable::{
    save_watchdog_restore_target, spawn_mic_watchdog, spawn_vbcable_installer,
    spawn_vbcable_installer_from_file, VbCableInstallState,
};
use crate::win32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Home,
    Voices,
    Addons,
    Settings,
    Expert,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ImportMode {
    #[default]
    ReadyOnnx,
    ConvertPth,
}

#[derive(Default)]
struct ImportFormState {
    open: bool,
    mode: ImportMode,
    pth_path: Option<PathBuf>,
    index_path: Option<PathBuf>,
    onnx_path: Option<PathBuf>,
    vcidx_path: Option<PathBuf>,
    voice_id: String,
    voice_name: String,
    pitch_semitones: i32,
    allow_unsafe_pickle: bool,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DebugFilter {
    All,
    WarningsAndErrors,
    ErrorsOnly,
}

struct VoiceStudioState {
    open: bool,
    voice_id: Option<String>,
    recorder: Option<VoiceRecorder>,
    takes: Vec<SavedStudioTake>,
    selected_take_id: Option<String>,
    new_take_label: String,
    player: Option<StudioPlayer>,
    auto_target: AutoTuneTarget,
    auto_job: Arc<Mutex<AutoTuneJobState>>,
    auto_job_handled: bool,
    auto_save_on_complete: bool,
    auto_preview_on_complete: bool,
    // Итоговые/ручные параметры студии
    pitch_semitones: i32,
    index_rate: f32,
    protect: f32,
    rms_mix_rate: f32,
    gain_db: f32,
    gate_enabled: bool,
    gate_threshold_db: f32,
    last_summary: String,
    last_quality_score: Option<u8>,
    last_takes_used: usize,
    calibrated_and_saved: bool,
    prev_slot_before_studio: Option<usize>,
}

impl Default for VoiceStudioState {
    fn default() -> Self {
        Self {
            open: false,
            voice_id: None,
            recorder: None,
            takes: Vec::new(),
            selected_take_id: None,
            new_take_label: SITUATION_PRESETS[0].to_string(),
            player: None,
            auto_target: AutoTuneTarget::Auto,
            auto_job: Arc::new(Mutex::new(AutoTuneJobState::default())),
            auto_job_handled: true,
            auto_save_on_complete: true,
            auto_preview_on_complete: true,
            pitch_semitones: 0,
            index_rate: 0.5,
            protect: 0.35,
            rms_mix_rate: 0.68,
            gain_db: 0.0,
            gate_enabled: true,
            gate_threshold_db: -40.0,
            last_summary: String::new(),
            last_quality_score: None,
            last_takes_used: 0,
            calibrated_and_saved: false,
            prev_slot_before_studio: None,
        }
    }
}

#[derive(Debug, Clone)]
enum DragPayload {
    FromLibrary {
        voice_id: String,
        name: String,
        icon_path: Option<String>,
        fallback_icon: BuiltinIcon,
    },
    FromPoolSlot {
        slot_idx: usize, // 0..4 (соответствует слотам 2..5)
        name: String,
        icon_path: Option<String>,
        fallback_icon: BuiltinIcon,
    },
}

impl DragPayload {
    fn label(&self) -> &str {
        match self {
            DragPayload::FromLibrary { name, .. } | DragPayload::FromPoolSlot { name, .. } => name,
        }
    }

    fn icon_spec(&self) -> (Option<&str>, BuiltinIcon) {
        match self {
            DragPayload::FromLibrary {
                icon_path,
                fallback_icon,
                ..
            }
            | DragPayload::FromPoolSlot {
                icon_path,
                fallback_icon,
                ..
            } => (icon_path.as_deref(), *fallback_icon),
        }
    }
}

enum EngineLoadTask {
    SetSlot {
        slot_number: usize,
        profile: Option<VoiceProfile>,
        activate_after: bool,
        show_hud: bool,
        notice_ok: Option<(String, Color32)>,
    },
    ApplyTemplate {
        template: PoolTemplate,
        voices: HashMap<String, VoiceProfile>,
        notice_ok: Option<(String, Color32)>,
    },
    SelectSlot {
        slot_number: usize,
        show_hud: bool,
    },
}

struct EngineLoadResult {
    snap: Result<EngineSnapshot, String>,
    activated_slot: Option<usize>,
    show_hud: bool,
    notice_ok: Option<(String, Color32)>,
    notice_err: Option<String>,
}

/// Очередь фоновой загрузки RVC-моделей и переключения наборов (строго FIFO, без фриза UI).
struct EngineLoader {
    tx: Option<mpsc::Sender<EngineLoadTask>>,
    rx: mpsc::Receiver<EngineLoadResult>,
    pending: Arc<AtomicUsize>,
    active_label: Arc<Mutex<String>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl EngineLoader {
    fn start(engine: Arc<VoiceEngine>, ctx: egui::Context) -> Self {
        let (task_tx, task_rx) = mpsc::channel::<EngineLoadTask>();
        let (res_tx, res_rx) = mpsc::channel::<EngineLoadResult>();
        let pending = Arc::new(AtomicUsize::new(0));
        let active_label = Arc::new(Mutex::new(String::new()));
        let pending_bg = Arc::clone(&pending);
        let label_bg = Arc::clone(&active_label);

        let worker = std::thread::Builder::new()
            .name("vc-model-loader".to_string())
            .spawn(move || {
                while let Ok(task) = task_rx.recv() {
                    let result = match task {
                        EngineLoadTask::SetSlot {
                            slot_number,
                            profile,
                            activate_after,
                            show_hud,
                            notice_ok,
                        } => match engine.set_slot(slot_number, profile) {
                            Ok(mut snap) => {
                                let activated_slot = if activate_after {
                                    let s = engine.select_slot(slot_number);
                                    if s.is_some() {
                                        snap = engine.snapshot();
                                    }
                                    s
                                } else {
                                    None
                                };
                                let slot_err = snap
                                    .slots
                                    .get(slot_number.saturating_sub(1))
                                    .and_then(|s| s.load_error.clone())
                                    .map(|e| format!("Голос недоступен: {}", e));
                                EngineLoadResult {
                                    snap: Ok(snap),
                                    activated_slot,
                                    show_hud,
                                    notice_ok,
                                    notice_err: slot_err,
                                }
                            }
                            Err(err) => EngineLoadResult {
                                snap: Err(err.to_string()),
                                activated_slot: None,
                                show_hud: false,
                                notice_ok: None,
                                notice_err: Some("Не удалось обновить голос.".to_string()),
                            },
                        },
                        EngineLoadTask::ApplyTemplate {
                            template,
                            voices,
                            notice_ok,
                        } => {
                            let snap = engine.apply_template(template, voices);
                            EngineLoadResult {
                                snap: Ok(snap),
                                activated_slot: None,
                                show_hud: false,
                                notice_ok,
                                notice_err: None,
                            }
                        }
                        EngineLoadTask::SelectSlot {
                            slot_number,
                            show_hud,
                        } => {
                            let activated_slot = engine.select_slot(slot_number);
                            EngineLoadResult {
                                snap: Ok(engine.snapshot()),
                                activated_slot,
                                show_hud,
                                notice_ok: None,
                                notice_err: None,
                            }
                        }
                    };
                    let _ = res_tx.send(result);
                    let rem = pending_bg.fetch_sub(1, Ordering::AcqRel).saturating_sub(1);
                    if rem == 0 {
                        let _ = label_bg.lock().map(|mut g| g.clear());
                    }
                    ctx.request_repaint();
                }
            })
            .ok();

        Self {
            tx: Some(task_tx),
            rx: res_rx,
            pending,
            active_label,
            worker,
        }
    }

    fn enqueue(&self, label: impl Into<String>, task: EngineLoadTask) {
        if let Some(tx) = &self.tx {
            let _ = self.active_label.lock().map(|mut g| *g = label.into());
            self.pending.fetch_add(1, Ordering::AcqRel);
            if tx.send(task).is_err() {
                self.pending.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn is_busy(&self) -> bool {
        self.pending.load(Ordering::Acquire) > 0
    }

    fn current_label(&self) -> String {
        self.active_label
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    fn try_recv(&self) -> Option<EngineLoadResult> {
        self.rx.try_recv().ok()
    }

    fn shutdown(&mut self) {
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for EngineLoader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct VoiceChangeApp {
    store: ConfigStore,
    configs: LoadedConfigs,
    initial_rvc_cfg: RvcGlobalConfig,
    factory: Arc<RvcProcessorFactory>,
    engine: Arc<VoiceEngine>,
    meters: Arc<AudioMeters>,
    tray_service: TrayServiceHandle,
    snapshot: EngineSnapshot,

    tab: ActiveTab,
    last_voice_slot: usize,
    editing_voice_id: Option<String>,
    new_template_name: String,
    creating_pool: bool,
    renaming_pool: bool,
    rename_pool_text: String,

    drag_payload: Option<DragPayload>,
    onboarding_open: bool,
    onboarding_step: usize,

    self_monitor: Option<SelfMonitor>,
    studio: VoiceStudioState,
    debug_filter: DebugFilter,
    telemetry_panel: TelemetryPanelState,

    import_form: ImportFormState,
    converter_state: Arc<Mutex<ConverterJobState>>,
    converter_handled_finish: bool,
    python_available: Arc<AtomicBool>,
    converter_addon_status: ConverterAddonStatus,
    base_models_present: (bool, bool),
    catalog_state: Arc<Mutex<CatalogFetchState>>,
    catalog_auto_fetched: bool,
    addon_job: Arc<Mutex<AddonJobState>>,
    addon_job_handled: bool,

    physical_mics: Vec<AudioEndpointInfo>,
    cable_endpoints: Option<(AudioEndpointInfo, AudioEndpointInfo)>,
    vbcable_install: Arc<Mutex<VbCableInstallState>>,
    vbcable_install_handled: bool,
    watchdog_pid: Option<u32>,
    default_mic_switched: bool,
    file_textures: HashMap<String, Option<egui::TextureHandle>>,
    builtin_textures: HashMap<BuiltinIcon, egui::TextureHandle>,

    model_loader: EngineLoader,
    flight_stop: Arc<AtomicBool>,
    flight_worker: Option<std::thread::JoinHandle<()>>,
    status_banner: Option<(String, Color32, Instant)>,
    main_hwnd: Arc<AtomicIsize>,
    allow_quit: Arc<AtomicBool>,
    window_visible: bool,
}

impl VoiceChangeApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        store: ConfigStore,
        configs: LoadedConfigs,
        factory: Arc<RvcProcessorFactory>,
        engine: Arc<VoiceEngine>,
    ) -> Self {
        apply_studio_theme(&cc.egui_ctx);

        let initial_rvc_cfg = configs.app.rvc.clone();
        let meters = engine.meters();
        let snapshot = engine.snapshot();
        let main_hwnd = Arc::new(AtomicIsize::new(0));
        let allow_quit = Arc::new(AtomicBool::new(false));
        let tray_service = TrayServiceHandle::start(
            cc.egui_ctx.clone(),
            store.root_dir().to_path_buf(),
            Arc::clone(&engine),
            configs.clone(),
            Arc::clone(&main_hwnd),
            Arc::clone(&allow_quit),
        );

        let last_voice_slot = snapshot
            .slots
            .iter()
            .find(|s| !s.is_original && s.voice_id.is_some())
            .map(|s| s.slot_number)
            .unwrap_or(2);

        let onboarding_open = !configs.app.onboarding_completed;
        let saved_takes = load_saved_takes(store.root_dir());
        let first_take_id = saved_takes.first().map(|t| t.id.clone());
        let init_studio = VoiceStudioState {
            takes: saved_takes,
            selected_take_id: first_take_id,
            ..Default::default()
        };

        let physical_mics = vc_core::list_physical_microphones();
        let cable_endpoints = vc_core::find_vbcable_endpoints();

        let python_available = Arc::new(AtomicBool::new(false));
        spawn_detect_system_python(Arc::clone(&python_available));
        let converter_addon_status = check_converter_status(store.root_dir(), false);
        let base_models_present = check_base_models_present(store.root_dir());

        let model_loader = EngineLoader::start(Arc::clone(&engine), cc.egui_ctx.clone());
        let flight_stop = Arc::new(AtomicBool::new(false));
        let flight_worker = spawn_flight_recorder_thread(
            Arc::clone(&engine),
            Arc::clone(&meters),
            Arc::clone(&factory),
            Arc::clone(&flight_stop),
        );
        let telemetry_panel =
            TelemetryPanelState::new(factory.is_telemetry_enabled(), factory.has_runtime());

        let mut app = Self {
            store,
            configs,
            initial_rvc_cfg,
            factory,
            engine,
            meters,
            tray_service,
            snapshot,
            tab: ActiveTab::Home,
            last_voice_slot,
            editing_voice_id: None,
            new_template_name: String::new(),
            creating_pool: false,
            renaming_pool: false,
            rename_pool_text: String::new(),
            drag_payload: None,
            onboarding_open,
            onboarding_step: 1,
            self_monitor: None,
            studio: init_studio,
            debug_filter: DebugFilter::All,
            telemetry_panel,
            import_form: ImportFormState::default(),
            converter_state: Arc::new(Mutex::new(ConverterJobState::default())),
            converter_handled_finish: false,
            python_available,
            converter_addon_status,
            base_models_present,
            catalog_state: Arc::new(Mutex::new(CatalogFetchState::default())),
            catalog_auto_fetched: false,
            addon_job: Arc::new(Mutex::new(AddonJobState::default())),
            addon_job_handled: true,
            physical_mics,
            cable_endpoints,
            vbcable_install: Arc::new(Mutex::new(VbCableInstallState::default())),
            vbcable_install_handled: true,
            watchdog_pid: None,
            default_mic_switched: false,
            file_textures: HashMap::new(),
            builtin_textures: HashMap::new(),
            model_loader,
            flight_stop,
            flight_worker,
            status_banner: None,
            main_hwnd,
            allow_quit,
            window_visible: true,
        };
        app.activate_virtual_cable_routing(false);
        app
    }

    /// Точная проверка: реально ли изменились параметры RVC относительно запуска.
    /// Если пользователь поменял значение и вернул его обратно — перезапуск НЕ требуется.
    fn rvc_restart_needed(&self) -> bool {
        self.configs.app.rvc != self.initial_rvc_cfg
    }

    fn is_audio_ready(&self) -> bool {
        self.cable_endpoints.is_some() && !self.physical_mics.is_empty()
    }

    fn current_physical_mic_name(&self) -> String {
        if let Some(ref sid) = self.configs.app.selected_mic_id {
            if let Some(m) = self.physical_mics.iter().find(|m| &m.id == sid) {
                return m.name.clone();
            }
        }
        self.physical_mics
            .first()
            .map(|m| m.name.clone())
            .unwrap_or_else(|| "Микрофон не найден".to_string())
    }

    /// Подключает прямой WASAPI-маршрут (физический микрофон -> CABLE Input),
    /// переключает микрофон Windows по умолчанию на CABLE Output и запускает фоновый сторожок.
    fn activate_virtual_cable_routing(&mut self, show_notice: bool) {
        if let Some(restored_out) = vc_core::ensure_real_playback_default() {
            vc_core::log_info(
                "wasapi",
                format!(
                    "Наушники/вывод звука были на CABLE Input — автоматически возвращено «{}».",
                    restored_out
                ),
            );
        }
        self.physical_mics = vc_core::list_physical_microphones();
        self.cable_endpoints = vc_core::find_vbcable_endpoints();

        let real_mic = vc_core::pick_real_microphone(self.configs.app.selected_mic_id.as_deref());
        if let Some(ref mic) = real_mic {
            if self.configs.app.selected_mic_id.as_deref() != Some(mic.id.as_str()) {
                self.configs.app.selected_mic_id = Some(mic.id.clone());
                self.save_app_logged();
            }
        }

        let Some((ref cable_in, ref cable_out)) = self.cable_endpoints.clone() else {
            self.engine.reconfigure_wasapi(real_mic.map(|m| m.id), None);
            return;
        };

        let Some(mic) = real_mic else {
            self.engine.reconfigure_wasapi(None, Some(cable_in.id.clone()));
            return;
        };

        // Переключаем прямой WASAPI-движок на выбранный микрофон -> CABLE Input
        self.engine
            .reconfigure_wasapi(Some(mic.id.clone()), Some(cable_in.id.clone()));

        // Автоматически переключаем микрофон по умолчанию в Windows на CABLE Output + запускаем сторожок
        if self.configs.app.auto_switch_default_mic {
            match vc_core::set_default_endpoint(&cable_out.id) {
                Ok(()) => {
                    self.default_mic_switched = true;
                    vc_core::log_info(
                        "wasapi",
                        format!(
                            "Микрофон Windows переключён на «{}» (источник: «{}»).",
                            cable_out.name, mic.name
                        ),
                    );
                    save_watchdog_restore_target(self.store.root_dir(), &mic.id);
                    if self.watchdog_pid.is_none() {
                        match spawn_mic_watchdog(&mic.id, &cable_out.id) {
                            Ok(pid) => self.watchdog_pid = Some(pid),
                            Err(e) => vc_core::log_warn("watchdog", e),
                        }
                    }
                    if show_notice {
                        self.notify(
                            "Виртуальный микрофон подключён и выбран по умолчанию в Windows!",
                            STATUS_OK,
                        );
                    }
                }
                Err(e) => {
                    vc_core::log_warn(
                        "wasapi",
                        format!("Не удалось автопереключить микрофон Windows: {}", e),
                    );
                }
            }
        }
    }

    /// Надёжный возврат физического микрофона по умолчанию (Console + Multimedia + Communications).
    /// Срабатывает всегда, если `force == true`, если мы переключали микрофон, ИЛИ если CABLE Output
    /// сейчас стоит устройством записи по умолчанию в Windows (включая роль связи для Discord).
    fn restore_real_mic_default(&mut self, force: bool) {
        let cable_is_default = vc_core::is_virtual_cable_default_capture();
        if !force && !self.default_mic_switched && !cable_is_default {
            return;
        }
        if let Some(real_mic) =
            vc_core::pick_real_microphone(self.configs.app.selected_mic_id.as_deref())
        {
            for attempt in 0..2 {
                if vc_core::set_default_endpoint(&real_mic.id).is_ok() {
                    self.default_mic_switched = false;
                    if attempt == 0 {
                        vc_core::log_info(
                            "wasapi",
                            format!(
                                "Реальный микрофон «{}» возвращён устройством записи по умолчанию (Console + Communications).",
                                real_mic.name
                            ),
                        );
                    }
                }
                if !vc_core::is_virtual_cable_default_capture() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(90));
            }
        }
        let _ = vc_core::ensure_real_playback_default();
    }

    /// Полная чистая остановка аудио и возврат реального микрофона перед закрытием/перезапуском.
    fn prepare_clean_audio_shutdown(&mut self) {
        self.stop_self_monitor();
        self.stop_studio_audio();
        // Сначала синхронно закрываем WASAPI-потоки на физическом микрофоне и CABLE Input,
        // чтобы Windows и Discord сразу чисто подхватили реальный микрофон без задержки и сбоев!
        self.engine.stop_streams();
        std::thread::sleep(Duration::from_millis(45));
        self.restore_real_mic_default(true);
    }

    fn start_vbcable_auto_install(&mut self) {
        self.vbcable_install_handled = false;
        spawn_vbcable_installer(
            self.store.root_dir().to_path_buf(),
            Arc::clone(&self.vbcable_install),
        );
    }

    fn pick_and_install_vbcable_manual(&mut self) {
        if let Some(file) = rfd::FileDialog::new()
            .add_filter("VB-Cable архив или установщик", &["zip", "exe"])
            .pick_file()
        {
            self.vbcable_install_handled = false;
            spawn_vbcable_installer_from_file(
                self.store.root_dir().to_path_buf(),
                file,
                Arc::clone(&self.vbcable_install),
            );
        }
    }

    fn refresh_all_audio_devices(&mut self) {
        self.activate_virtual_cable_routing(false);
    }

    fn restart_app(&mut self, ctx: &egui::Context) {
        self.save_app_logged();
        self.prepare_clean_audio_shutdown();

        let Ok(exe) = std::env::current_exe() else {
            self.notify("Не удалось определить путь к программе для перезапуска.", STATUS_ERR);
            return;
        };
        let pid = std::process::id().to_string();
        match std::process::Command::new(&exe)
            .current_dir(self.store.root_dir())
            .args(["--wait-pid", &pid])
            .spawn()
        {
            Ok(_) => {
                self.allow_quit.store(true, Ordering::Release);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Err(_) => {
                self.notify("Не удалось перезапустить программу автоматически.", STATUS_ERR);
            }
        }
    }


    fn save_app_logged(&mut self) {
        if let Err(e) = self.store.save_app(&self.configs.app) {
            vc_core::log_error("config", "Не удалось сохранить config/app.yaml", Some(e.clone()));
            self.notify("Ошибка сохранения настроек (подробности в разделе «Настройки → Диагностика»).", STATUS_ERR);
        }
    }

    fn save_voices_logged(&mut self) {
        if let Err(e) = self.store.save_voices(&self.configs.voices) {
            vc_core::log_error("config", "Не удалось сохранить config/voices.yaml", Some(e.clone()));
            self.notify("Ошибка сохранения профилей голосов (подробности в разделе «Настройки → Диагностика»).", STATUS_ERR);
        }
    }

    fn save_templates_logged(&mut self) {
        if let Err(e) = self.store.save_templates(&self.configs.templates) {
            vc_core::log_error("config", "Не удалось сохранить config/templates.yaml", Some(e.clone()));
            self.notify("Ошибка сохранения наборов голосов (подробности в разделе «Настройки → Диагностика»).", STATUS_ERR);
        }
    }

    fn stop_studio_audio(&mut self) {
        if let Some(mut pl) = self.studio.player.take() {
            pl.stop();
        }
        if let Some(rec) = self.studio.recorder.take() {
            let _ = rec.stop_and_take();
        }
    }

    /// Временно отключает изменение голоса на время работы студии, чтобы живой движок
    /// не конкурировал со студией за ONNX/DirectML и запись шла с чистого микрофона.
    fn pause_live_mod_for_studio(&mut self) {
        if self.snapshot.voice_mod_active {
            if self.studio.prev_slot_before_studio.is_none() {
                self.studio.prev_slot_before_studio = Some(self.snapshot.active_slot);
            }
            self.engine.trigger_voice_mod_off();
            self.snapshot = self.engine.snapshot();
            self.sync_tray(false, None);
        }
    }

    fn restore_live_mod_after_studio(&mut self) {
        if let Some(prev_slot) = self.studio.prev_slot_before_studio.take() {
            self.activate_slot(prev_slot, false);
        }
    }

    fn selected_take(&self) -> Option<&SavedStudioTake> {
        if let Some(ref sid) = self.studio.selected_take_id {
            if let Some(t) = self.studio.takes.iter().find(|t| &t.id == sid) {
                return Some(t);
            }
        }
        self.studio.takes.first()
    }

    fn suggest_next_take_label(&mut self) {
        for &preset in SITUATION_PRESETS {
            if !self.studio.takes.iter().any(|t| t.label == preset) {
                self.studio.new_take_label = preset.to_string();
                return;
            }
        }
        self.studio.new_take_label = format!("Запись #{}", self.studio.takes.len() + 1);
    }

    fn open_voice_studio(&mut self, voice_id: Option<String>) {
        self.studio.open = true;
        self.suggest_next_take_label();
        let chosen = voice_id
            .or_else(|| self.studio.voice_id.clone())
            .or_else(|| self.active_voice_id())
            .or_else(|| {
                self.configs
                    .voices
                    .iter()
                    .find(|v| matches!(v.engine, VoiceEngineConfig::RvcOnnx { .. }))
                    .map(|v| v.id.clone())
            })
            .or_else(|| self.configs.voices.first().map(|v| v.id.clone()));
        if let Some(vid) = chosen {
            self.load_voice_into_studio(&vid);
        }
    }

    fn load_voice_into_studio(&mut self, voice_id: &str) {
        if let Some(mut pl) = self.studio.player.take() {
            pl.stop();
        }
        self.studio.voice_id = Some(voice_id.to_string());
        self.studio.calibrated_and_saved = false;
        self.studio.last_quality_score = None;
        self.studio.last_summary.clear();
        if let Some(v) = self.configs.voices.iter().find(|v| v.id == voice_id) {
            self.studio.gain_db = v.gain_db;
            if let VoiceEngineConfig::RvcOnnx {
                pitch_semitones,
                index_rate,
                protect,
                ..
            } = v.engine
            {
                self.studio.pitch_semitones = pitch_semitones;
                self.studio.index_rate = index_rate;
                self.studio.protect = protect;
            }
            self.studio.gate_enabled = self.configs.app.noise_gate.enabled;
            self.studio.gate_threshold_db = self.configs.app.noise_gate.threshold_db;
        }
    }

    fn start_studio_recording(&mut self) {
        if self.studio.takes.len() >= MAX_SAVED_TAKES {
            self.notify(
                format!(
                    "Сохранено уже {} записей (максимум). Удалите ненужную запись перед новой.",
                    MAX_SAVED_TAKES
                ),
                STATUS_WARN,
            );
            return;
        }
        self.stop_self_monitor();
        self.stop_studio_audio();
        self.pause_live_mod_for_studio();

        match VoiceRecorder::start(self.configs.app.selected_mic_id.clone()) {
            Ok(rec) => {
                self.studio.recorder = Some(rec);
                vc_core::log_info(
                    "voice-studio",
                    format!(
                        "Начата запись тестового образца «{}» (до 30 сек).",
                        self.studio.new_take_label
                    ),
                );
            }
            Err(e) => {
                self.notify(e, STATUS_ERR);
            }
        }
    }

    fn finish_studio_recording(&mut self) {
        if let Some(rec) = self.studio.recorder.take() {
            match rec.stop_and_take() {
                Ok(samples) => {
                    if samples.len() < 12_000 {
                        self.notify(
                            "Запись слишком короткая — скажите фразу хотя бы на 2–3 секунды.",
                            STATUS_WARN,
                        );
                    } else {
                        let label = self.studio.new_take_label.clone();
                        match persist_studio_take(self.store.root_dir(), &label, samples) {
                            Ok(take) => {
                                let dur = take.duration_sec;
                                let tid = take.id.clone();
                                self.studio.takes.push(take);
                                self.studio.selected_take_id = Some(tid);
                                self.suggest_next_take_label();
                                vc_core::log_info(
                                    "voice-studio",
                                    format!(
                                        "Сохранён образец «{}» ({:.1} сек). Всего записей: {}.",
                                        label,
                                        dur,
                                        self.studio.takes.len()
                                    ),
                                );
                                self.notify(
                                    format!(
                                        "Запись «{}» ({:.1} сек) добавлена! Можно записать ещё ситуацию или запустить автонастройку.",
                                        label, dur
                                    ),
                                    STATUS_OK,
                                );
                            }
                            Err(e) => {
                                vc_core::log_error("voice-studio", "Ошибка сохранения WAV", Some(e.clone()));
                                self.notify(e, STATUS_ERR);
                            }
                        }
                    }
                }
                Err(e) => {
                    vc_core::log_error("voice-studio", "Ошибка завершения записи", Some(e.clone()));
                    self.notify(e, STATUS_ERR);
                }
            }
        }
    }

    fn delete_studio_take(&mut self, take_id: &str) {
        if let Some(mut pl) = self.studio.player.take() {
            pl.stop();
        }
        delete_studio_take_files(self.store.root_dir(), take_id);
        self.studio.takes.retain(|t| t.id != take_id);
        if self.studio.selected_take_id.as_deref() == Some(take_id) {
            self.studio.selected_take_id = self.studio.takes.first().map(|t| t.id.clone());
        }
        self.suggest_next_take_label();
    }

    fn start_studio_playback(&mut self, loop_mode: bool) {
        self.stop_self_monitor();
        self.pause_live_mod_for_studio();
        if let Some(mut pl) = self.studio.player.take() {
            pl.stop();
        }
        let Some(samples) = self.selected_take().map(|t| Arc::clone(&t.samples)) else {
            self.notify("Сначала запишите хотя бы один тестовый образец.", STATUS_WARN);
            return;
        };
        let Some(vid) = self.studio.voice_id.clone() else {
            self.notify("Выберите модель голоса для настройки.", STATUS_WARN);
            return;
        };
        let Some(mut profile) = self
            .configs
            .voices
            .iter()
            .find(|v| v.id == vid)
            .cloned()
        else {
            return;
        };

        profile.gain_db = self.studio.gain_db;
        if let VoiceEngineConfig::RvcOnnx {
            pitch_semitones,
            index_rate,
            protect,
            ..
        } = &mut profile.engine
        {
            *pitch_semitones = self.studio.pitch_semitones;
            *index_rate = self.studio.index_rate;
            *protect = self.studio.protect;
        }
        let mut gate_cfg = self.configs.app.noise_gate.clone();
        gate_cfg.enabled = self.studio.gate_enabled;
        gate_cfg.threshold_db = self.studio.gate_threshold_db;

        match StudioPlayer::start(samples, &self.factory, &profile, gate_cfg, loop_mode) {
            Ok(pl) => {
                pl.control().rvc.set_rms_mix_rate(self.studio.rms_mix_rate);
                self.studio.player = Some(pl);
            }
            Err(e) => {
                self.notify(e, STATUS_ERR);
            }
        }
    }

    fn trigger_studio_auto_calibrate(&mut self) {
        let selected_takes: Vec<(String, Arc<Vec<f32>>)> = self
            .studio
            .takes
            .iter()
            .filter(|t| t.included)
            .map(|t| (t.label.clone(), Arc::clone(&t.samples)))
            .collect();
        if selected_takes.is_empty() {
            self.notify(
                "Отметьте галочкой хотя бы одну тестовую запись для автонастройки.",
                STATUS_WARN,
            );
            return;
        }
        let Some(vid) = self.studio.voice_id.clone() else {
            self.notify("Выберите модель голоса для автонастройки.", STATUS_WARN);
            return;
        };
        let Some(profile) = self.configs.voices.iter().find(|v| v.id == vid).cloned() else {
            return;
        };
        self.stop_self_monitor();
        self.stop_studio_audio();
        self.pause_live_mod_for_studio();

        self.studio.calibrated_and_saved = false;
        self.studio.auto_job_handled = false;
        spawn_auto_calibrate_multi_job(
            Arc::clone(&self.factory),
            profile,
            selected_takes,
            self.studio.auto_target,
            Arc::clone(&self.studio.auto_job),
        );
    }

    fn apply_studio_settings_to_profile(&mut self, silent_notice: bool) {
        let Some(vid) = self.studio.voice_id.clone() else {
            return;
        };
        if let Some(v) = self.configs.voices.iter_mut().find(|v| v.id == vid) {
            v.gain_db = self.studio.gain_db;
            if let VoiceEngineConfig::RvcOnnx {
                pitch_semitones,
                index_rate,
                protect,
                ..
            } = &mut v.engine
            {
                *pitch_semitones = self.studio.pitch_semitones;
                *index_rate = self.studio.index_rate;
                *protect = self.studio.protect;
            }
        }
        self.configs.app.noise_gate.enabled = self.studio.gate_enabled;
        self.configs.app.noise_gate.threshold_db = self.studio.gate_threshold_db;

        self.save_voices_logged();
        self.save_app_logged();
        self.engine
            .update_noise_gate(self.configs.app.noise_gate.clone());
        let active_tpl = self.configs.active_template();
        let notice = (!silent_notice)
            .then(|| ("Настройки модели сохранены и применены!".to_string(), STATUS_OK));
        self.enqueue_apply_template(active_tpl, "Применяются настройки голоса...", notice);
        vc_core::log_info(
            "voice-studio",
            format!("Идеальные настройки студии сохранены в профиль '{}'.", vid),
        );
    }
    fn hide_to_tray(&mut self) {
        self.stop_self_monitor();
        self.stop_studio_audio();
        self.drag_payload = None;
        let mut h = self.main_hwnd.load(Ordering::Acquire);
        if h == 0 {
            h = win32::find_main_app_hwnd();
            if h != 0 {
                self.main_hwnd.store(h, Ordering::Release);
            }
        }
        if h != 0 {
            win32::hide_window(h);
            self.window_visible = false;
            self.tray_service
                .notify_minimized("Свёрнуто в панели управления");
        }
    }

    fn notify(&mut self, msg: impl Into<String>, color: Color32) {
        self.status_banner = Some((msg.into(), color, Instant::now()));
    }

    fn sync_tray(&self, show_hud: bool, play_slot_cue: Option<usize>) {
        self.tray_service.refresh_state(TrayRefreshState {
            snap: self.snapshot.clone(),
            templates: self.configs.templates.clone(),
            voices: self.configs.voice_map(),
            audio_cue_enabled: self.configs.app.audio_cue.enabled,
            hud_enabled: self.configs.app.hud_overlay,
            show_hud,
            play_slot_cue,
        });
    }

    fn active_voice_name(&self) -> String {
        if !self.snapshot.voice_mod_active {
            return "Обычный голос".to_string();
        }
        self.snapshot
            .slots
            .get(self.snapshot.active_slot.saturating_sub(1))
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Обычный голос".to_string())
    }

    fn active_voice_id(&self) -> Option<String> {
        if !self.snapshot.voice_mod_active {
            return None;
        }
        self.snapshot
            .slots
            .get(self.snapshot.active_slot.saturating_sub(1))
            .and_then(|s| s.voice_id.clone())
    }

    fn activate_slot(&mut self, slot_number: usize, show_hud: bool) {
        if self.model_loader.is_busy() {
            self.model_loader.enqueue(
                "Переключение голоса...",
                EngineLoadTask::SelectSlot {
                    slot_number,
                    show_hud,
                },
            );
            return;
        }
        if let Some(err) = self
            .snapshot
            .slots
            .get(slot_number.saturating_sub(1))
            .and_then(|s| s.load_error.clone())
        {
            self.notify(format!("Слот недоступен: {}", err), STATUS_ERR);
            return;
        }
        if let Some(slot) = self.engine.select_slot(slot_number) {
            if slot > 1 {
                self.last_voice_slot = slot;
            }
            self.snapshot = self.engine.snapshot();
            self.sync_tray(show_hud, Some(slot));
        }
    }

    fn select_voice_by_id(&mut self, voice_id: &str, show_hud: bool) {
        if let Some(idx) = self
            .configs
            .active_template()
            .slots
            .iter()
            .position(|s| s.as_deref() == Some(voice_id))
        {
            self.activate_slot(idx + 2, show_hud);
            return;
        }

        let target_slot = self
            .configs
            .active_template()
            .slots
            .iter()
            .position(|s| s.is_none())
            .map(|idx| idx + 2)
            .unwrap_or(5);
        self.set_active_template_slot_inner(
            target_slot,
            Some(voice_id.to_string()),
            false,
            true,
            show_hud,
        );
    }

    fn toggle_power(&mut self) {
        if self.snapshot.voice_mod_active {
            let slot = self.engine.trigger_voice_mod_off();
            self.snapshot = self.engine.snapshot();
            self.sync_tray(true, Some(slot));
        } else {
            let target = self
                .snapshot
                .slots
                .get(self.last_voice_slot.saturating_sub(1))
                .filter(|s| !s.is_original && s.voice_id.is_some())
                .map(|s| s.slot_number);
            if let Some(slot) = target {
                self.activate_slot(slot, true);
            } else {
                let slot = self.engine.trigger_voice_mod_next();
                if slot == 1 {
                    if let Some(first_vid) = self.configs.voices.first().map(|v| v.id.clone()) {
                        self.select_voice_by_id(&first_vid, true);
                        return;
                    }
                    self.notify(
                        "Сначала добавьте хотя бы один голос во вкладке «Голоса».",
                        STATUS_WARN,
                    );
                    return;
                }
                self.last_voice_slot = slot;
                self.snapshot = self.engine.snapshot();
                self.sync_tray(true, Some(slot));
            }
        }
    }

    fn toggle_self_monitor(&mut self) {
        if self.self_monitor.is_some() {
            self.stop_self_monitor();
        } else {
            match SelfMonitor::start() {
                Ok(mon) => {
                    self.self_monitor = Some(mon);
                }
                Err(err) => {
                    vc_core::log_error("self-test", "Ошибка проверки голоса", Some(err.clone()));
                    self.notify(err, STATUS_ERR);
                }
            }
        }
    }

    fn stop_self_monitor(&mut self) {
        if let Some(mut mon) = self.self_monitor.take() {
            mon.stop();
        }
    }

    fn set_expert_mode(&mut self, enabled: bool) {
        self.configs.app.expert_mode = enabled;
        self.save_app_logged();
        if !enabled && self.tab == ActiveTab::Expert {
            self.tab = ActiveTab::Settings;
        }
    }

    fn enqueue_apply_template(
        &self,
        tpl: PoolTemplate,
        label: impl Into<String>,
        notice_ok: Option<(String, Color32)>,
    ) {
        self.model_loader.enqueue(
            label,
            EngineLoadTask::ApplyTemplate {
                template: tpl,
                voices: self.configs.voice_map(),
                notice_ok,
            },
        );
    }

    fn apply_template_by_id(&mut self, tpl_id: &str) {
        if let Some(tpl) = self
            .configs
            .templates
            .iter()
            .find(|t| t.id == tpl_id)
            .cloned()
        {
            self.configs.app.active_template_id = tpl.id.clone();
            self.save_app_logged();
            let tpl_name = tpl.name.clone();
            self.enqueue_apply_template(
                tpl,
                format!("Загружается набор «{}»...", tpl_name),
                Some((format!("Выбран набор «{}»", tpl_name), ACCENT)),
            );
        }
    }

    fn set_active_template_slot(
        &mut self,
        slot_number: usize,
        voice_id: Option<String>,
        show_notice: bool,
    ) {
        self.set_active_template_slot_inner(slot_number, voice_id, show_notice, false, false);
    }

    fn set_active_template_slot_inner(
        &mut self,
        slot_number: usize,
        voice_id: Option<String>,
        show_notice: bool,
        activate_after: bool,
        show_hud: bool,
    ) {
        if !(2..=5).contains(&slot_number) {
            return;
        }
        let idx = slot_number - 2;
        if let Some(tpl) = self
            .configs
            .templates
            .iter_mut()
            .find(|t| t.id == self.configs.app.active_template_id)
        {
            tpl.slots[idx] = voice_id.clone();
        }
        if self.store.save_templates(&self.configs.templates).is_err() {
            self.notify("Не удалось сохранить изменения набора голосов.", STATUS_ERR);
            return;
        }
        let profile = voice_id.and_then(|id| {
            self.configs
                .voices
                .iter()
                .find(|v| v.id == id)
                .cloned()
        });
        let label = match &profile {
            Some(p) => format!("Загружается голос «{}»...", p.name),
            None => "Освобождается слот голоса...".to_string(),
        };
        let notice_ok = show_notice.then(|| ("Активный набор обновлён.".to_string(), STATUS_OK));
        self.model_loader.enqueue(
            label,
            EngineLoadTask::SetSlot {
                slot_number,
                profile,
                activate_after,
                show_hud,
                notice_ok,
            },
        );
    }

    /// Перетаскивание голоса из библиотеки в слот `target_idx` (0..4):
    /// если голос уже был в другом слоте — просто меняем местами без дублей.
    fn assign_voice_to_pool_slot(&mut self, target_idx: usize, voice_id: String) {
        if target_idx >= 4 {
            return;
        }
        let existing_pos = self
            .configs
            .active_template()
            .slots
            .iter()
            .position(|s| s.as_deref() == Some(voice_id.as_str()));
        if let Some(old_idx) = existing_pos {
            if old_idx != target_idx {
                self.swap_quick_slots(old_idx, target_idx);
            }
        } else {
            self.set_active_template_slot(target_idx + 2, Some(voice_id), true);
        }
    }

    fn swap_quick_slots(&mut self, idx_a: usize, idx_b: usize) {
        if idx_a >= 4 || idx_b >= 4 || idx_a == idx_b {
            return;
        }
        if let Some(tpl) = self
            .configs
            .templates
            .iter_mut()
            .find(|t| t.id == self.configs.app.active_template_id)
        {
            tpl.slots.swap(idx_a, idx_b);
        }
        self.save_templates_logged();
        self.snapshot = self.engine.swap_slots(idx_a, idx_b);
        self.sync_tray(false, None);
    }

    fn create_new_pool(&mut self, raw_name: &str) {
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let id = format!(
            "tpl_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(1)
        );
        self.configs.templates.push(PoolTemplate {
            id: id.clone(),
            name,
            slots: [None, None, None, None],
        });
        self.save_templates_logged();
        self.tray_service
            .update_templates(self.configs.templates.clone(), self.configs.voice_map());
        self.apply_template_by_id(&id);
    }

    fn rename_active_pool(&mut self, raw_name: &str) {
        let name = raw_name.trim().to_string();
        if name.is_empty() {
            return;
        }
        if let Some(tpl) = self
            .configs
            .templates
            .iter_mut()
            .find(|t| t.id == self.configs.app.active_template_id)
        {
            tpl.name = name.clone();
        }
        self.save_templates_logged();
        self.snapshot = self.engine.rename_template(name.clone());
        self.sync_tray(false, None);
        self.notify(format!("Набор переименован в «{}»", name), STATUS_OK);
    }

    fn delete_active_pool(&mut self) {
        if self.configs.templates.len() <= 1 {
            return;
        }
        let active_id = self.configs.app.active_template_id.clone();
        self.configs.templates.retain(|t| t.id != active_id);
        self.save_templates_logged();
        if let Some(first_id) = self.configs.templates.first().map(|t| t.id.clone()) {
            self.apply_template_by_id(&first_id);
        }
        self.tray_service
            .update_templates(self.configs.templates.clone(), self.configs.voice_map());
    }

    fn get_builtin_texture(&mut self, ctx: &egui::Context, icon: BuiltinIcon) -> egui::TextureHandle {
        if let Some(tex) = self.builtin_textures.get(&icon) {
            return tex.clone();
        }
        let color_img = icon.to_color_image();
        let tex = ctx.load_texture(
            format!("builtin_icon:{}", icon.key()),
            color_img,
            egui::TextureOptions::LINEAR,
        );
        self.builtin_textures.insert(icon, tex.clone());
        tex
    }

    fn get_file_texture(
        &mut self,
        ctx: &egui::Context,
        icon_path: &str,
    ) -> Option<egui::TextureHandle> {
        if let Some(cached) = self.file_textures.get(icon_path) {
            return cached.clone();
        }
        let full = self.store.resolve_asset_path(icon_path);
        let handle = image::open(&full).ok().map(|img| {
            let rgba = img
                .resize_to_fill(128, 128, image::imageops::FilterType::Lanczos3)
                .to_rgba8();
            let color_img = egui::ColorImage::from_rgba_unmultiplied([128, 128], rgba.as_raw());
            ctx.load_texture(
                format!("avatar:{}", icon_path),
                color_img,
                egui::TextureOptions::LINEAR,
            )
        });
        self.file_textures.insert(icon_path.to_string(), handle.clone());
        handle
    }

    fn draw_builtin_icon(&mut self, ui: &mut egui::Ui, icon: BuiltinIcon, size: f32) -> egui::Response {
        let ctx = ui.ctx().clone();
        let tex = self.get_builtin_texture(&ctx, icon);
        ui.add(egui::Image::new((tex.id(), Vec2::splat(size))).rounding(Rounding::same(size * 0.22)))
    }

    fn draw_voice_icon(
        &mut self,
        ui: &mut egui::Ui,
        icon_path: Option<&str>,
        fallback: BuiltinIcon,
        active: bool,
        size: f32,
    ) {
        let ctx = ui.ctx().clone();
        let tex = if let Some(path) = icon_path {
            if let Some(bi) = BuiltinIcon::from_icon_path(path) {
                self.get_builtin_texture(&ctx, bi)
            } else if !path.trim().is_empty() {
                self.get_file_texture(&ctx, path)
                    .unwrap_or_else(|| self.get_builtin_texture(&ctx, fallback))
            } else {
                self.get_builtin_texture(&ctx, fallback)
            }
        } else {
            self.get_builtin_texture(&ctx, fallback)
        };

        let img = egui::Image::new((tex.id(), Vec2::splat(size)))
            .rounding(Rounding::same(size * 0.22));
        let resp = ui.add(img);
        if active {
            ui.painter().rect_stroke(
                resp.rect.expand(1.5),
                Rounding::same(size * 0.24),
                Stroke::new(2.0_f32, ACCENT),
            );
        }
    }

    fn poll_background_events(&mut self, ctx: &egui::Context) {
        while let Some(res) = self.model_loader.try_recv() {
            match res.snap {
                Ok(snap) => {
                    self.snapshot = snap;
                    if let Some(slot) = res.activated_slot {
                        if slot > 1 {
                            self.last_voice_slot = slot;
                        }
                        self.sync_tray(res.show_hud, Some(slot));
                    } else {
                        self.sync_tray(false, None);
                    }
                    if let Some(err_msg) = res.notice_err {
                        self.notify(err_msg, STATUS_ERR);
                    } else if let Some((msg, col)) = res.notice_ok {
                        self.notify(msg, col);
                    }
                }
                Err(err) => {
                    vc_core::log_error("engine", "Ошибка фоновой загрузки голоса", Some(err));
                    let msg = res
                        .notice_err
                        .unwrap_or_else(|| "Не удалось обновить голос.".to_string());
                    self.notify(msg, STATUS_ERR);
                }
            }
        }

        for ev in self.tray_service.poll_events() {
            match ev {
                TrayUiEvent::StateChanged(snap) => {
                    if snap.active_slot > 1 {
                        self.last_voice_slot = snap.active_slot;
                    }
                    self.snapshot = snap;
                }
                TrayUiEvent::TemplateApplied { template_id, snap } => {
                    self.configs.app.active_template_id = template_id;
                    self.save_app_logged();
                    self.snapshot = snap;
                }
                TrayUiEvent::ToggleNoiseGate => {
                    self.configs.app.noise_gate.enabled = !self.configs.app.noise_gate.enabled;
                    self.save_app_logged();
                    self.engine
                        .update_noise_gate(self.configs.app.noise_gate.clone());
                    self.snapshot = self.engine.snapshot();
                    self.sync_tray(false, None);
                }
                TrayUiEvent::ToggleAudioCue => {
                    self.configs.app.audio_cue.enabled = !self.configs.app.audio_cue.enabled;
                    self.save_app_logged();
                    self.tray_service.update_audio_cue(
                        self.configs.app.audio_cue.enabled,
                        self.configs.app.audio_cue.volume,
                        None,
                    );
                }
                TrayUiEvent::ToggleHud => {
                    self.configs.app.hud_overlay = !self.configs.app.hud_overlay;
                    self.save_app_logged();
                    self.tray_service
                        .set_hud_enabled(self.configs.app.hud_overlay);
                }
                TrayUiEvent::ShowWindow => {
                    self.window_visible = true;
                    let h = self.main_hwnd.load(Ordering::Acquire);
                    win32::focus_window_main_thread(h);
                }
                TrayUiEvent::QuitRequested => {
                    self.prepare_clean_audio_shutdown();
                    self.allow_quit.store(true, Ordering::Release);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                TrayUiEvent::Log(msg) => {
                    vc_core::log_warn("tray", msg.clone());
                    self.notify(msg, STATUS_WARN);
                }
            }
        }



        // Завершение автоустановки VB-Audio Virtual Cable
        let vb_done = {
            let st = self.vbcable_install.lock().unwrap_or_else(|e| e.into_inner());
            if !st.running && st.finished_ok.is_some() && !self.vbcable_install_handled {
                Some((
                    st.finished_ok.unwrap_or(false),
                    st.status_text.clone(),
                    st.last_error_detail.clone(),
                ))
            } else {
                None
            }
        };
        if let Some((ok, msg, detail)) = vb_done {
            self.vbcable_install_handled = true;
            if ok {
                self.activate_virtual_cable_routing(true);
            } else {
                let full_msg = match detail {
                    Some(d) if !d.is_empty() => format!("{} ({})", msg, d),
                    _ => msg,
                };
                self.notify(full_msg, STATUS_ERR);
            }
        }

        // Автозавершение записи студии при достижении 30.0 сек
        let rec_done = self
            .studio
            .recorder
            .as_ref()
            .map(|r| r.is_finished())
            .unwrap_or(false);
        if rec_done {
            self.finish_studio_recording();
        }

        // Автоостановка однократного прослушивания, когда запись доиграла до конца!
        let player_done = self
            .studio
            .player
            .as_ref()
            .map(|p| p.is_finished())
            .unwrap_or(false);
        if player_done {
            if let Some(mut pl) = self.studio.player.take() {
                pl.stop();
            }
        }

        // Завершение многоступенчатой автокалибровки
        let auto_done = {
            let st = self.studio.auto_job.lock().unwrap_or_else(|e| e.into_inner());
            if !st.running && st.result.is_some() && !self.studio.auto_job_handled {
                st.result.clone()
            } else {
                None
            }
        };
        if let Some(res) = auto_done {
            self.studio.auto_job_handled = true;
            match res {
                Ok(tuned) => {
                    self.studio.pitch_semitones = tuned.pitch_semitones;
                    self.studio.index_rate = tuned.index_rate;
                    self.studio.protect = tuned.protect;
                    self.studio.rms_mix_rate = tuned.rms_mix_rate;
                    self.studio.gain_db = tuned.gain_db;
                    self.studio.gate_enabled = true;
                    self.studio.gate_threshold_db = tuned.recommended_gate_db;
                    self.studio.last_summary = tuned.summary.clone();
                    self.studio.last_quality_score = Some(tuned.quality_score);
                    self.studio.last_takes_used = tuned.takes_used;

                    if self.studio.auto_save_on_complete {
                        self.apply_studio_settings_to_profile(true);
                        self.studio.calibrated_and_saved = true;
                        self.notify(
                            format!(
                                "Готово! Идеальные настройки найдены (оценка {}/100) и автоматически сохранены в модель.",
                                tuned.quality_score
                            ),
                            STATUS_OK,
                        );
                    } else {
                        self.notify(
                            format!(
                                "Идеальные настройки подобраны (оценка {}/100)! Нажмите «Сохранить настройки в модель», чтобы закрепить.",
                                tuned.quality_score
                            ),
                            STATUS_OK,
                        );
                    }

                    // Проигрываем результат 1 раз от начала до конца и автоматически останавливаемся!
                    if self.studio.auto_preview_on_complete {
                        self.start_studio_playback(false);
                    }
                }
                Err(e) => {
                    self.notify(e, STATUS_WARN);
                }
            }
        }

        let conv_done = {
            let st = self.converter_state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.running && st.finished_ok.is_some() && !self.converter_handled_finish {
                Some((st.finished_ok.unwrap_or(false), st.output_voice_id.clone()))
            } else {
                None
            }
        };
        if let Some((ok, new_id)) = conv_done {
            self.converter_handled_finish = true;
            if ok {
                if let Ok(reloaded) = self.store.load_or_init() {
                    self.configs.voices = reloaded.voices;
                    if let Some(id) = new_id {
                        self.editing_voice_id = Some(id.clone());
                        if !self.studio.takes.is_empty() {
                            self.load_voice_into_studio(&id);
                        }
                    }
                    self.import_form.open = false;
                    self.sync_tray(false, None);
                    if !self.studio.takes.is_empty() {
                        self.notify(
                            "Новый голос добавлен! Нажмите «Тест 30 сек + автонастройка» — ваши сохранённые записи уже готовы для него.",
                            STATUS_OK,
                        );
                    } else {
                        self.notify("Новый голос успешно добавлен!", STATUS_OK);
                    }
                }
            } else {
                self.notify(
                    "Не удалось добавить голос. Проверьте, что выбран корректный файл модели.",
                    STATUS_ERR,
                );
            }
        }

        // Завершение фоновой задачи на вкладке «Дополнения» (голос / конвертер / базовые модели)
        let addon_done = {
            let st = self.addon_job.lock().unwrap_or_else(|e| e.into_inner());
            if !st.running && st.finished_ok.is_some() && !self.addon_job_handled {
                Some((
                    st.finished_ok.unwrap_or(false),
                    st.progress_text.clone(),
                    st.reload_voices_needed,
                    st.restart_hint,
                ))
            } else {
                None
            }
        };
        if let Some((ok, msg, reload_voices, restart_hint)) = addon_done {
            self.addon_job_handled = true;
            self.converter_addon_status = check_converter_status(self.store.root_dir(), self.python_available.load(Ordering::Relaxed));
            self.base_models_present = check_base_models_present(self.store.root_dir());
            if ok {
                if reload_voices {
                    if let Ok(reloaded) = self.store.load_or_init() {
                        self.configs.voices = reloaded.voices;
                        self.sync_tray(false, None);
                    }
                }
                self.notify(msg, if restart_hint { STATUS_WARN } else { STATUS_OK });
            } else {
                self.notify(msg, STATUS_ERR);
            }
        }
    }

    fn current_mic_level(&self) -> (f32, bool) {
        if let Some(ref mon) = self.self_monitor {
            return (mon.level_db(), true);
        }
        let m = self.meters.snapshot();
        (m.input_db, m.stream_active)
    }

    // =========================================================================
    // ЛЕВАЯ НАВИГАЦИЯ (с новой иконкой приложения!)
    // =========================================================================
    fn render_sidebar(&mut self, ctx: &egui::Context) {
        egui::SidePanel::left("main_nav")
            .exact_width(210.0)
            .resizable(false)
            .frame(
                egui::Frame::none()
                    .fill(BG_SIDEBAR)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .inner_margin(egui::Margin::same(16.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    self.draw_builtin_icon(ui, BuiltinIcon::App, 38.0);
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("VoIceChange")
                            .size(18.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                });

                ui.add_space(22.0);

                let mut nav_items = vec![
                    (ActiveTab::Home, NavIconKind::Home, "Главная"),
                    (ActiveTab::Voices, NavIconKind::Voices, "Голоса"),
                    (ActiveTab::Addons, NavIconKind::Addons, "Дополнения"),
                    (ActiveTab::Settings, NavIconKind::Settings, "Настройки"),
                ];
                if self.configs.app.expert_mode {
                    nav_items.push((ActiveTab::Expert, NavIconKind::Expert, "Для опытных"));
                }

                for (tab_id, icon_kind, label) in nav_items {
                    let selected = self.tab == tab_id && !self.onboarding_open;
                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 44.0),
                        Sense::click(),
                    );
                    let hovered = resp.hovered();
                    let p = ui.painter();

                    if selected {
                        p.rect_filled(
                            rect,
                            Rounding::same(10.0),
                            Color32::from_rgba_unmultiplied(56, 189, 248, 28),
                        );
                        p.rect_stroke(
                            rect,
                            Rounding::same(10.0),
                            Stroke::new(
                                1.2_f32,
                                Color32::from_rgba_unmultiplied(56, 189, 248, 125),
                            ),
                        );
                    } else if hovered {
                        p.rect_filled(rect, Rounding::same(10.0), BG_CARD_ELEVATED);
                    }

                    let icon_rect = Rect::from_center_size(
                        Pos2::new(rect.left() + 24.0, rect.center().y),
                        Vec2::splat(20.0),
                    );
                    let col = if selected {
                        ACCENT
                    } else if hovered {
                        TEXT_PRIMARY
                    } else {
                        TEXT_SECONDARY
                    };
                    draw_nav_icon(p, icon_rect, icon_kind, col);

                    p.text(
                        Pos2::new(rect.left() + 46.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        label,
                        egui::FontId::proportional(15.0),
                        if selected { TEXT_PRIMARY } else { col },
                    );

                    if resp.clicked() {
                        self.onboarding_open = false;
                        self.tab = tab_id;
                        if tab_id == ActiveTab::Addons {
                            self.converter_addon_status =
                                check_converter_status(self.store.root_dir(), self.python_available.load(Ordering::Relaxed));
                            self.base_models_present =
                                check_base_models_present(self.store.root_dir());
                            if !self.catalog_auto_fetched {
                                self.catalog_auto_fetched = true;
                                // Автоматически — только встроенный каталог (без интернета).
                                load_local_catalog_into(self.store.root_dir(), &self.catalog_state);
                            }
                        }
                    }
                    ui.add_space(4.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let quit_btn = egui::Button::new(
                        egui::RichText::new("Выйти")
                            .size(14.0)
                            .color(STATUS_ERR),
                    )
                    .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 18))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(248, 113, 113, 120)))
                    .rounding(Rounding::same(10.0))
                    .min_size(egui::vec2(ui.available_width(), 36.0));
                    if ui
                        .add(quit_btn)
                        .on_hover_text("Полностью закрыть программу и вернуть обычный микрофон Windows")
                        .clicked()
                    {
                        self.allow_quit.store(true, Ordering::Release);
                        self.prepare_clean_audio_shutdown();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }

                    ui.add_space(6.0);

                    let hide_btn = egui::Button::new(
                        egui::RichText::new("Свернуть в фон")
                            .size(14.0)
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CARD_ELEVATED)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(10.0))
                    .min_size(egui::vec2(ui.available_width(), 36.0));
                    if ui
                        .add(hide_btn)
                        .on_hover_text("Скрыть окно в панель управления (голос и быстрые клавиши продолжат работать)")
                        .clicked()
                    {
                        self.hide_to_tray();
                    }

                    ui.add_space(10.0);

                    let mut exp = self.configs.app.expert_mode;
                    if ui
                        .checkbox(
                            &mut exp,
                            egui::RichText::new("Для опытных")
                                .size(13.5)
                                .color(TEXT_SECONDARY),
                        )
                        .changed()
                    {
                        self.set_expert_mode(exp);
                    }
                });
            });
    }

    // =========================================================================
    // МАСТЕР ПЕРВОГО ЗАПУСКА (3 простых шага)
    // =========================================================================
    fn render_onboarding(&mut self, ui: &mut egui::Ui) {
        let max_w = ui.available_width().min(720.0);
        let pad_x = ((ui.available_width() - max_w) * 0.5).max(0.0);
        ui.horizontal(|ui| {
            ui.add_space(pad_x);
            ui.vertical(|ui| {
                ui.set_width(max_w);
                ui.add_space(12.0);

                card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());

                    ui.horizontal(|ui| {
                        badge_pill(
                            ui,
                            &format!("Шаг {} из 3", self.onboarding_step),
                            ACCENT,
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Пропустить").clicked() {
                                self.finish_onboarding();
                            }
                        });
                    });

                    ui.add_space(14.0);

                    match self.onboarding_step {
                        1 => {
                            ui.label(
                                egui::RichText::new("Подключите микрофон и виртуальный кабель")
                                    .size(22.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "VoIceChange обрабатывает звук с вашего микрофона и передаёт его в игры, Discord, Telegram и любые другие программы.",
                                )
                                .size(14.5)
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(14.0);

                            // Выбор физического микрофона
                            let mics = self.physical_mics.clone();
                            let cur_mic_id = self
                                .configs
                                .app
                                .selected_mic_id
                                .clone()
                                .or_else(|| mics.first().map(|m| m.id.clone()))
                                .unwrap_or_default();

                            if mics.is_empty() {
                                egui::Frame::none()
                                    .fill(BG_CARD_ELEVATED)
                                    .stroke(Stroke::new(1.0_f32, STATUS_WARN))
                                    .rounding(Rounding::same(10.0))
                                    .inner_margin(egui::Margin::same(14.0))
                                    .show(ui, |ui| {
                                        ui.label(
                                            egui::RichText::new(
                                                "Физический микрофон не найден. Подключите микрофон и нажмите «Обновить».",
                                            )
                                            .color(TEXT_PRIMARY),
                                        );
                                        ui.add_space(8.0);
                                        if ui.button("Обновить список").clicked() {
                                            self.refresh_all_audio_devices();
                                        }
                                    });
                            } else {
                                let mut picked_mic: Option<String> = None;
                                for dev in &mics {
                                    let selected = cur_mic_id == dev.id;
                                    accent_card_frame(ACCENT, selected).show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            if ui
                                                .radio(
                                                    selected,
                                                    egui::RichText::new(&dev.name)
                                                        .size(15.0)
                                                        .strong(),
                                                )
                                                .clicked()
                                            {
                                                picked_mic = Some(dev.id.clone());
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if selected {
                                                        badge_pill(ui, "Выбран", STATUS_OK);
                                                    }
                                                },
                                            );
                                        });
                                    });
                                    ui.add_space(6.0);
                                }
                                if let Some(mid) = picked_mic {
                                    self.configs.app.selected_mic_id = Some(mid);
                                    self.save_app_logged();
                                    self.activate_virtual_cable_routing(false);
                                }
                            }

                            ui.add_space(10.0);
                            // Статус и 1-клик установка VB-Cable
                            let vb_snap = self.vbcable_install.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            let mut click_auto = false;
                            let mut click_manual = false;
                            accent_card_frame(
                                if self.cable_endpoints.is_some() { STATUS_OK } else { STATUS_WARN },
                                true,
                            )
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        egui::RichText::new("Виртуальный кабель (VB-Audio Virtual Cable)")
                                            .size(15.0)
                                            .strong()
                                            .color(TEXT_PRIMARY),
                                    );
                                    if self.cable_endpoints.is_some() {
                                        badge_pill(ui, "Установлен и готов", STATUS_OK);
                                    } else if vb_snap.running {
                                        ui.spinner();
                                    } else {
                                        badge_pill(ui, "Требуется установка", STATUS_WARN);
                                    }
                                });
                                if vb_snap.running {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(&vb_snap.status_text)
                                            .size(13.5)
                                            .color(ACCENT),
                                    );
                                } else if self.cable_endpoints.is_none() {
                                    if vb_snap.finished_ok == Some(false) && !vb_snap.status_text.is_empty() {
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new(&vb_snap.status_text)
                                                .size(13.0)
                                                .color(STATUS_ERR),
                                        );
                                    }
                                    ui.add_space(6.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "VB-CABLE — сторонний драйвер от VB-Audio Software (Vincent Burel, лицензия Donationware). Он не входит в состав VoIceChange: при нажатии кнопки ниже скачивается официальный пакет напрямую с download.vb-audio.com.",
                                        )
                                        .size(12.5)
                                        .color(TEXT_MUTED),
                                    );
                                    ui.add_space(8.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new("Скачать с vb-audio.com и установить")
                                                        .strong()
                                                        .color(Color32::from_rgb(10, 18, 28)),
                                                )
                                                .fill(ACCENT)
                                                .min_size(egui::vec2(255.0, 36.0)),
                                            )
                                            .clicked()
                                        {
                                            click_auto = true;
                                        }
                                        if ui
                                            .add(
                                                egui::Button::new("Выбрать .zip / .exe вручную...")
                                                    .min_size(egui::vec2(200.0, 36.0)),
                                            )
                                            .clicked()
                                        {
                                            click_manual = true;
                                        }
                                        if ui.button("Сайт vb-audio.com").clicked() {
                                            open_url_in_browser(VBCABLE_OFFICIAL_URL);
                                        }
                                        if ui.button("Обновить").clicked() {
                                            self.refresh_all_audio_devices();
                                        }
                                    });
                                }
                            });
                            if click_auto {
                                self.start_vbcable_auto_install();
                            }
                            if click_manual {
                                self.pick_and_install_vbcable_manual();
                            }
                        }
                        2 => {
                            ui.label(
                                egui::RichText::new("Выберите голос и проверьте себя")
                                    .size(22.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "Нажмите на любую карточку — голос можно сразу услышать в наушниках.",
                                )
                                .size(14.5)
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(14.0);

                            let voices = self.configs.voices.clone();
                            let active_vid = self.active_voice_id();
                            let mut picked: Option<String> = None;

                            let cols = 2usize;
                            let gap = 12.0_f32;
                            let card_outer =
                                ((ui.available_width() - gap) / cols as f32).floor().max(180.0);
                            let card_inner = (card_outer - 34.0).max(140.0);

                            for chunk in voices.chunks(cols) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = gap;
                                    for v in chunk {
                                        let is_sel = active_vid.as_deref() == Some(v.id.as_str());
                                        let fallback = default_icon_for_profile(Some(v), false);
                                        let resp = accent_card_frame(ACCENT, is_sel)
                                            .show(ui, |ui| {
                                                ui.vertical(|ui| {
                                                    ui.set_width(card_inner);
                                                    ui.horizontal(|ui| {
                                                        self.draw_voice_icon(
                                                            ui,
                                                            v.icon_path.as_deref(),
                                                            fallback,
                                                            is_sel,
                                                            46.0,
                                                        );
                                                        ui.add_space(6.0);
                                                        ui.vertical(|ui| {
                                                            ui.set_max_width(
                                                                (card_inner - 64.0).max(60.0),
                                                            );
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(&v.name)
                                                                        .size(15.0)
                                                                        .strong()
                                                                        .color(TEXT_PRIMARY),
                                                                )
                                                                .truncate(),
                                                            );
                                                            let kind_txt = match v.engine {
                                                                VoiceEngineConfig::RvcOnnx {
                                                                    ..
                                                                } => "Реалистичный голос",
                                                                VoiceEngineConfig::BuiltinDsp {
                                                                    ..
                                                                } => "Встроенный эффект",
                                                            };
                                                            ui.add(
                                                                egui::Label::new(
                                                                    egui::RichText::new(kind_txt)
                                                                        .size(13.0)
                                                                        .color(TEXT_MUTED),
                                                                )
                                                                .truncate(),
                                                            );
                                                        });
                                                    });
                                                });
                                            })
                                            .response
                                            .interact(Sense::click());
                                        if resp.clicked() {
                                            picked = Some(v.id.clone());
                                        }
                                    }
                                });
                                ui.add_space(8.0);
                            }
                            if let Some(vid) = picked {
                                self.select_voice_by_id(&vid, false);
                            }

                            ui.add_space(10.0);
                            let (lvl, active) = self.current_mic_level();
                            draw_level_bar(ui, ui.available_width(), 14.0, lvl, None, active);
                            ui.add_space(8.0);
                            let testing = self.self_monitor.is_some();
                            let test_btn = egui::Button::new(
                                egui::RichText::new(if testing {
                                    "Остановить проверку"
                                } else {
                                    "Проверить свой голос в наушниках"
                                })
                                .strong(),
                            )
                            .min_size(egui::vec2(260.0, 38.0));
                            if ui.add(test_btn).clicked() {
                                self.toggle_self_monitor();
                            }
                        }
                        _ => {
                            ui.label(
                                egui::RichText::new("Всё готово к общению!")
                                    .size(22.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            ui.label(
                                egui::RichText::new(
                                    "Как пользоваться VoIceChange в играх, Discord и Telegram:",
                                )
                                .size(14.5)
                                .color(TEXT_SECONDARY),
                            );
                            ui.add_space(14.0);

                            let tips = [
                                (
                                    "1. Выберите микрофон «По умолчанию» в играх и мессенджерах",
                                    "VoIceChange автоматически подключается как основной микрофон Windows, а при закрытии возвращает ваш обычный микрофон.".to_string(),
                                ),
                                (
                                    "2. Настройки Discord и игр",
                                    "В Discord оставьте стандартный профиль ввода (с включённым шумоподавлением Krisp / «Голосовая изоляция») — ничего отключать не нужно. При закрытии VoIceChange ваш обычный микрофон вернётся автоматически.".to_string(),
                                ),
                                (
                                    "3. Переключайте голос на ходу",
                                    format!(
                                        "По умолчанию назначены клавиши {} (включить или сменить голос) и {} (вернуть свой обычный голос). Поменять горячие клавиши всегда можно в разделе «Настройки».",
                                        self.configs.app.hotkeys.voice_mod_on,
                                        self.configs.app.hotkeys.voice_mod_off
                                    ),
                                ),
                            ];

                            for (title, body) in tips {
                                egui::Frame::none()
                                    .fill(BG_CARD_ELEVATED)
                                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                    .rounding(Rounding::same(10.0))
                                    .inner_margin(egui::Margin::same(14.0))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(
                                            egui::RichText::new(title)
                                                .size(15.0)
                                                .strong()
                                                .color(TEXT_PRIMARY),
                                        );
                                        ui.add_space(3.0);
                                        ui.label(
                                            egui::RichText::new(body)
                                                .size(14.0)
                                                .color(TEXT_SECONDARY),
                                        );
                                    });
                                ui.add_space(8.0);
                            }
                        }
                    }

                    ui.add_space(16.0);
                    ui.separator();
                    ui.add_space(10.0);

                    ui.horizontal(|ui| {
                        if self.onboarding_step > 1
                            && ui
                                .add(egui::Button::new("Назад").min_size(egui::vec2(100.0, 38.0)))
                                .clicked()
                        {
                            self.onboarding_step -= 1;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if self.onboarding_step < 3 {
                                let next_btn = egui::Button::new(
                                    egui::RichText::new("Далее")
                                        .size(15.0)
                                        .strong()
                                        .color(Color32::from_rgb(10, 18, 28)),
                                )
                                .fill(ACCENT)
                                .rounding(Rounding::same(10.0))
                                .min_size(egui::vec2(140.0, 40.0));
                                if ui.add(next_btn).clicked() {
                                    self.stop_self_monitor();
                                    self.onboarding_step += 1;
                                }
                            } else {
                                let done_btn = egui::Button::new(
                                    egui::RichText::new("Начать пользоваться")
                                        .size(15.0)
                                        .strong()
                                        .color(Color32::from_rgb(10, 18, 28)),
                                )
                                .fill(ACCENT)
                                .rounding(Rounding::same(10.0))
                                .min_size(egui::vec2(210.0, 42.0));
                                if ui.add(done_btn).clicked() {
                                    self.finish_onboarding();
                                }
                            }
                        });
                    });
                });
            });
        });
    }

    fn finish_onboarding(&mut self) {
        self.stop_self_monitor();
        self.onboarding_open = false;
        self.configs.app.onboarding_completed = true;
        self.save_app_logged();
    }

    // =========================================================================
    // ЭКРАН 1: «ГЛАВНАЯ» (на всю ширину без пустых полей справа!)
    // =========================================================================
    fn render_tab_home(&mut self, ui: &mut egui::Ui) {
        if !self.is_audio_ready() {
            let vb_snap = self.vbcable_install.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let mut click_install_vb = false;
            let mut click_manual_vb = false;
            let mut click_refresh = false;
            let missing_cable = self.cable_endpoints.is_none();

            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(251, 191, 36, 22))
                .stroke(Stroke::new(1.2_f32, STATUS_WARN))
                .rounding(Rounding::same(12.0))
                .inner_margin(egui::Margin::same(16.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if missing_cable {
                        ui.label(
                            egui::RichText::new(if vb_snap.running {
                                "Загрузка и установка VB-Audio Virtual Cable..."
                            } else {
                                "Требуется сторонний драйвер VB-Audio Virtual Cable (Donationware)"
                            })
                            .size(15.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(if vb_snap.running {
                                vb_snap.status_text.as_str()
                            } else {
                                "VB-CABLE (© VB-Audio Software / Vincent Burel) не входит в состав VoIceChange и распространяется по лицензии Donationware. Нажав кнопку ниже, вы соглашаетесь с условиями VB-Audio и скачиваете оригинальный установщик напрямую с download.vb-audio.com."
                            })
                            .size(13.0)
                            .color(TEXT_SECONDARY),
                        );
                        if !vb_snap.running && vb_snap.finished_ok == Some(false) {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(format!("Ошибка: {}", vb_snap.status_text))
                                    .size(13.0)
                                    .color(STATUS_ERR),
                            );
                            if let Some(ref det) = vb_snap.last_error_detail {
                                ui.label(
                                    egui::RichText::new(det)
                                        .size(12.5)
                                        .color(TEXT_SECONDARY),
                                );
                            }
                        }
                        ui.add_space(10.0);
                        ui.horizontal_wrapped(|ui| {
                            if vb_snap.running {
                                ui.spinner();
                            } else {
                                let btn = egui::Button::new(
                                    egui::RichText::new("Скачать с vb-audio.com и установить")
                                        .size(14.0)
                                        .strong()
                                        .color(Color32::from_rgb(15, 20, 30)),
                                )
                                .fill(STATUS_WARN)
                                .rounding(Rounding::same(10.0))
                                .min_size(egui::vec2(265.0, 38.0));
                                if ui.add(btn).clicked() {
                                    click_install_vb = true;
                                }

                                if ui
                                    .add(
                                        egui::Button::new("Выбрать .zip / .exe вручную...")
                                            .rounding(Rounding::same(10.0))
                                            .min_size(egui::vec2(210.0, 38.0)),
                                    )
                                    .clicked()
                                {
                                    click_manual_vb = true;
                                }

                                if ui
                                    .add(
                                        egui::Button::new("Сайт vb-audio.com")
                                            .rounding(Rounding::same(10.0))
                                            .min_size(egui::vec2(145.0, 38.0)),
                                    )
                                    .clicked()
                                {
                                    open_url_in_browser(VBCABLE_OFFICIAL_URL);
                                }
                                if ui
                                    .add(
                                        egui::Button::new("Обновить")
                                            .rounding(Rounding::same(10.0))
                                            .min_size(egui::vec2(105.0, 38.0)),
                                    )
                                    .clicked()
                                {
                                    click_refresh = true;
                                }
                            }
                        });
                    } else {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    egui::RichText::new("Физический микрофон не обнаружен")
                                        .size(15.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    egui::RichText::new(
                                        "Подключите USB-микрофон или проверьте доступ к микрофону в параметрах Windows.",
                                    )
                                    .size(13.5)
                                    .color(TEXT_SECONDARY),
                                );
                            });
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Обновить").clicked() {
                                    click_refresh = true;
                                }
                            });
                        });
                    }
                });
            if click_install_vb {
                self.start_vbcable_auto_install();
            }
            if click_manual_vb {
                self.pick_and_install_vbcable_manual();
            }
            if click_refresh {
                self.refresh_all_audio_devices();
            }
            ui.add_space(14.0);
        } else if let Some(wasapi_err) = self.meters.last_error() {
            let mut click_reconnect = false;
            egui::Frame::none()
                .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 24))
                .stroke(Stroke::new(1.2_f32, STATUS_ERR))
                .rounding(Rounding::same(12.0))
                .inner_margin(egui::Margin::same(14.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label(
                                egui::RichText::new("Проблема с аудиопотоком")
                                    .size(15.0)
                                    .strong()
                                    .color(STATUS_ERR),
                            );
                            ui.label(
                                egui::RichText::new(&wasapi_err)
                                    .size(13.5)
                                    .color(TEXT_PRIMARY),
                            );
                        });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Переподключить").clicked() {
                                click_reconnect = true;
                            }
                        });
                    });
                });
            if click_reconnect {
                self.refresh_all_audio_devices();
            }
            ui.add_space(14.0);
        }

        // 1. Главная карточка «Включить / Выключить» на всю ширину
        let is_on = self.snapshot.voice_mod_active;
        let active_name = self.active_voice_name();
        let active_vid = self.active_voice_id();
        let active_profile = active_vid
            .as_deref()
            .and_then(|id| self.configs.voices.iter().find(|v| v.id == id))
            .cloned();
        let active_fallback = default_icon_for_profile(active_profile.as_ref(), !is_on);
        let active_icon = active_profile.as_ref().and_then(|p| p.icon_path.clone());

        accent_card_frame(ACCENT, is_on).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let text_w = (ui.available_width() - 270.0).max(160.0);
            ui.horizontal(|ui| {
                self.draw_voice_icon(ui, active_icon.as_deref(), active_fallback, is_on, 64.0);
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.set_max_width(text_w);
                    ui.spacing_mut().item_spacing.y = 4.0;
                    if is_on {
                        ui.label(
                            egui::RichText::new(format!("Ваш голос изменён: {}", active_name))
                                .size(22.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new(format!(
                                "Смена голоса: {}  •  Выключить: {}",
                                self.configs.app.hotkeys.voice_mod_on,
                                self.configs.app.hotkeys.voice_mod_off
                            ))
                            .size(14.5)
                            .color(TEXT_SECONDARY),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("Выключено")
                                .size(22.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new("Собеседники слышат ваш обычный голос без изменений.")
                                .size(14.5)
                                .color(TEXT_SECONDARY),
                        );
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let btn = if is_on {
                        egui::Button::new(
                            egui::RichText::new("Выключить")
                                .size(16.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 46))
                        .stroke(Stroke::new(1.6_f32, STATUS_ERR))
                        .rounding(Rounding::same(12.0))
                        .min_size(egui::vec2(184.0, 52.0))
                    } else {
                        egui::Button::new(
                            egui::RichText::new("Включить")
                                .size(16.5)
                                .strong()
                                .color(Color32::from_rgb(10, 18, 28)),
                        )
                        .fill(ACCENT)
                        .stroke(Stroke::new(1.5_f32, ACCENT))
                        .rounding(Rounding::same(12.0))
                        .min_size(egui::vec2(184.0, 52.0))
                    };
                    if ui.add(btn).clicked() {
                        self.toggle_power();
                    }
                });
            });
        });

        ui.add_space(18.0);

        // 2. Быстрый выбор голоса (подстраивает число колонок так, чтобы не было пустой «дыры»)
        let mut home_switch_tpl: Option<String> = None;
        let home_tpls = self.configs.templates.clone();
        let home_active_tpl = self.configs.app.active_template_id.clone();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Быстрый выбор голоса")
                    .size(18.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Настроить голоса ->").clicked() {
                    self.tab = ActiveTab::Voices;
                }
            });
        });
        if home_tpls.len() > 1 {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                for t in &home_tpls {
                    let sel = t.id == home_active_tpl;
                    let btn = egui::Button::new(
                        egui::RichText::new(&t.name)
                            .size(13.0)
                            .color(if sel { Color32::from_rgb(10, 18, 28) } else { TEXT_SECONDARY }),
                    )
                    .fill(if sel { ACCENT } else { BG_CARD_ELEVATED })
                    .rounding(Rounding::same(8.0))
                    .min_size(egui::vec2(0.0, 26.0));
                    if ui.add(btn).clicked() && !sel {
                        home_switch_tpl = Some(t.id.clone());
                    }
                }
            });
        }
        if let Some(tid) = home_switch_tpl {
            self.apply_template_by_id(&tid);
        }
        ui.add_space(8.0);

        let quick_slots: Vec<_> = self
            .snapshot
            .slots
            .iter()
            .filter(|s| s.is_original || s.voice_id.is_some())
            .cloned()
            .collect();
        let active_slot = self.snapshot.active_slot;
        let voices_copy = self.configs.voices.clone();

        let avail_w = ui.available_width();
        let gap = 12.0_f32;
        let max_cols = if avail_w >= 1220.0 {
            5
        } else if avail_w >= 900.0 {
            4
        } else if avail_w >= 620.0 {
            3
        } else if avail_w >= 420.0 {
            2
        } else {
            1
        };
        let cols = max_cols.min(quick_slots.len().max(1));
        let card_outer = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_inner = (card_outer - 34.0).max(140.0);

        let mut click_slot: Option<usize> = None;
        for row in quick_slots.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for slot in row {
                    let is_sel = slot.slot_number == active_slot;
                    let load_err = slot.load_error.as_deref();
                    let is_failed = load_err.is_some();
                    let profile = slot
                        .voice_id
                        .as_deref()
                        .and_then(|id| voices_copy.iter().find(|v| v.id == id));
                    let fallback = default_icon_for_profile(profile, slot.is_original);
                    let display_name = if slot.is_original {
                        "Обычный голос".to_string()
                    } else {
                        slot.name.clone()
                    };
                    let subtitle = if is_failed {
                        "Недоступен (ошибка модели)"
                    } else if slot.is_original {
                        "Без изменений"
                    } else if matches!(
                        profile.map(|p| &p.engine),
                        Some(VoiceEngineConfig::RvcOnnx { .. })
                    ) {
                        "Реалистичный голос"
                    } else {
                        "Встроенный эффект"
                    };
                    let status_line = if is_sel && !is_failed {
                        "Сейчас активен"
                    } else {
                        subtitle
                    };

                    let mut resp = accent_card_frame(
                        if is_failed { STATUS_ERR } else { ACCENT },
                        is_sel || is_failed,
                    )
                        .show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width(card_inner);
                                ui.set_min_height(64.0);
                                ui.horizontal(|ui| {
                                    self.draw_voice_icon(
                                        ui,
                                        slot.icon_path.as_deref(),
                                        fallback,
                                        is_sel && !is_failed,
                                        52.0,
                                    );
                                    ui.add_space(6.0);
                                    ui.vertical(|ui| {
                                        ui.set_max_width((card_inner - 70.0).max(60.0));
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(display_name)
                                                    .size(15.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(status_line)
                                                    .size(13.0)
                                                    .color(if is_failed {
                                                        STATUS_ERR
                                                    } else if is_sel {
                                                        ACCENT
                                                    } else {
                                                        TEXT_MUTED
                                                    }),
                                            )
                                            .truncate(),
                                        );
                                    });
                                });
                            });
                        })
                        .response
                        .interact(Sense::click());
                    if let Some(err) = load_err {
                        resp = resp.on_hover_text(err);
                    }

                    if resp.clicked() {
                        click_slot = Some(slot.slot_number);
                    }
                }
            });
            ui.add_space(10.0);
        }
        if let Some(s) = click_slot {
            self.activate_slot(s, true);
        }

        ui.add_space(8.0);

        // 3. Проверка микрофона на всю ширину
        let (lvl_db, stream_live) = self.current_mic_level();
        let monitoring = self.self_monitor.is_some();
        let gate_marker = self
            .configs
            .app
            .noise_gate
            .enabled
            .then_some(self.configs.app.noise_gate.threshold_db);

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let left_w = (ui.available_width() - 220.0).max(160.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_max_width(left_w);
                    ui.label(
                        egui::RichText::new("Микрофон — проверка звука")
                            .size(17.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    let mic_label = if self.configs.app.expert_mode {
                        format!("{} -> Виртуальный кабель (CABLE Output)", self.current_physical_mic_name())
                    } else {
                        format!("{} -> Виртуальный микрофон", self.current_physical_mic_name())
                    };
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(mic_label)
                                .size(14.0)
                                .color(TEXT_SECONDARY),
                        )
                        .truncate(),
                    );
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let test_btn = egui::Button::new(
                        egui::RichText::new(if monitoring {
                            "Остановить проверку"
                        } else {
                            "Проверить свой голос"
                        })
                        .size(14.5)
                        .strong()
                        .color(if monitoring { Color32::WHITE } else { TEXT_PRIMARY }),
                    )
                    .fill(if monitoring {
                        Color32::from_rgba_unmultiplied(56, 189, 248, 52)
                    } else {
                        BG_CARD_ELEVATED
                    })
                    .stroke(Stroke::new(
                        1.2_f32,
                        if monitoring { ACCENT } else { BORDER_SUBTLE },
                    ))
                    .rounding(Rounding::same(10.0))
                    .min_size(egui::vec2(205.0, 42.0));
                    if ui.add(test_btn).clicked() {
                        self.toggle_self_monitor();
                    }
                });
            });

            ui.add_space(12.0);
            draw_level_bar(ui, ui.available_width(), 18.0, lvl_db, gate_marker, stream_live);
            ui.add_space(6.0);

            let (status_txt, status_col) = if monitoring {
                (
                    "Проверка активна — говорите в наушниках (отключите прослушивание себя в играх и мессенджерах, чтобы не было эха).",
                    ACCENT,
                )
            } else if stream_live && lvl_db > -48.0 {
                ("Микрофон работает — вас хорошо слышно.", STATUS_OK)
            } else if stream_live {
                ("Микрофон подключён (сейчас тихо).", TEXT_SECONDARY)
            } else {
                (
                    "Нажмите «Проверить свой голос», чтобы услышать, как вы звучите в Discord и Telegram.",
                    TEXT_MUTED,
                )
            };
            ui.label(egui::RichText::new(status_txt).size(13.5).color(status_col));
        });
    }

    // =========================================================================
    // ЭКРАН 2: «ГОЛОСА» — Drag-and-Drop пул + «Мои голоса» + «Встроенные голоса»
    // =========================================================================
    fn render_tab_voices(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let pointer_pos = ctx.input(|i| i.pointer.interact_pos());
        let pointer_down = ctx.input(|i| i.pointer.any_down());
        let dragging_now = self.drag_payload.is_some();

        if dragging_now {
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        }

        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Голоса")
                    .size(21.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let add_btn = egui::Button::new(
                    egui::RichText::new(if self.import_form.open {
                        "Скрыть"
                    } else {
                        "+ Добавить голос"
                    })
                    .size(14.5)
                    .strong()
                    .color(Color32::from_rgb(10, 18, 28)),
                )
                .fill(ACCENT)
                .rounding(Rounding::same(10.0))
                .min_size(egui::vec2(165.0, 38.0));
                if ui.add(add_btn).clicked() {
                    self.import_form.open = !self.import_form.open;
                }

                let studio_btn = egui::Button::new(
                    egui::RichText::new(if self.studio.open {
                        "Скрыть тест (30 сек)"
                    } else {
                        "Тестовая студия (30 сек)"
                    })
                    .size(14.5)
                    .strong()
                    .color(if self.studio.open { Color32::WHITE } else { ACCENT }),
                )
                .fill(if self.studio.open {
                    Color32::from_rgba_unmultiplied(56, 189, 248, 48)
                } else {
                    BG_CARD_ELEVATED
                })
                .stroke(Stroke::new(1.2_f32, ACCENT))
                .rounding(Rounding::same(10.0))
                .min_size(egui::vec2(215.0, 38.0));
                if ui.add(studio_btn).clicked() {
                    if self.studio.open {
                        self.stop_studio_audio();
                        self.studio.open = false;
                        self.restore_live_mod_after_studio();
                    } else {
                        self.open_voice_studio(None);
                    }
                }
            });
        });

        ui.add_space(12.0);

        if self.import_form.open {
            self.render_add_voice_card(ui);
            ui.add_space(14.0);
        }

        if self.studio.open {
            self.render_voice_studio_card(ui);
            ui.add_space(14.0);
        }

        // --- 1. АКТИВНЫЙ НАБОР (4 слота с Drag-and-Drop для добавления и перестановки) ---
        let active_tpl = self.configs.active_template();
        let voices_copy = self.configs.voices.clone();
        let active_slot = self.snapshot.active_slot;

        let mut slot_rects: [Option<Rect>; 4] = [None; 4];
        let mut remove_slot: Option<usize> = None;
        let mut activate_pool_slot: Option<usize> = None;

        let mut switch_pool_id: Option<String> = None;
        let mut do_delete_pool = false;
        let templates_copy = self.configs.templates.clone();
        let active_tpl_id = self.configs.app.active_template_id.clone();

        let pool_frame_resp = card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Панель переключения и настройки пулов (наборов голосов) прямо во вкладке «Голоса»
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Наборы голосов:")
                        .size(15.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );

                for tpl in &templates_copy {
                    let sel = tpl.id == active_tpl_id;
                    let btn = egui::Button::new(
                        egui::RichText::new(&tpl.name)
                            .size(14.0)
                            .strong()
                            .color(if sel {
                                Color32::from_rgb(10, 18, 28)
                            } else {
                                TEXT_PRIMARY
                            }),
                    )
                    .fill(if sel { ACCENT } else { BG_CARD_ELEVATED })
                    .stroke(Stroke::new(
                        1.0_f32,
                        if sel { ACCENT } else { BORDER_SUBTLE },
                    ))
                    .rounding(Rounding::same(9.0))
                    .min_size(egui::vec2(0.0, 32.0));
                    if ui.add(btn).clicked() && !sel {
                        switch_pool_id = Some(tpl.id.clone());
                    }
                }

                let new_btn = egui::Button::new(
                    egui::RichText::new("+ Новый набор")
                        .size(13.5)
                        .color(ACCENT),
                )
                .fill(Color32::from_rgba_unmultiplied(56, 189, 248, 20))
                .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(56, 189, 248, 120)))
                .rounding(Rounding::same(9.0))
                .min_size(egui::vec2(0.0, 32.0));
                if ui.add(new_btn).clicked() {
                    self.creating_pool = !self.creating_pool;
                    self.renaming_pool = false;
                }

                if ui
                    .add(egui::Button::new("Переименовать").min_size(egui::vec2(0.0, 32.0)))
                    .clicked()
                {
                    self.renaming_pool = !self.renaming_pool;
                    self.creating_pool = false;
                    self.rename_pool_text = active_tpl.name.clone();
                }

                if templates_copy.len() > 1 {
                    let del_btn = egui::Button::new(
                        egui::RichText::new("Удалить").color(STATUS_ERR),
                    )
                    .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 18))
                    .stroke(Stroke::new(1.0_f32, STATUS_ERR))
                    .min_size(egui::vec2(0.0, 32.0));
                    if ui.add(del_btn).clicked() {
                        do_delete_pool = true;
                    }
                }
            });

            if self.creating_pool {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Название нового набора:");
                    let resp = ui.add_sized(
                        [240.0, 30.0],
                        egui::TextEdit::singleline(&mut self.new_template_name)
                            .hint_text("Например: Игровой или Для общения"),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Создать")
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(ACCENT),
                        )
                        .clicked()
                        || enter)
                        && !self.new_template_name.trim().is_empty()
                    {
                        let name = self.new_template_name.clone();
                        self.new_template_name.clear();
                        self.creating_pool = false;
                        self.create_new_pool(&name);
                    }
                    if ui.button("Отмена").clicked() {
                        self.creating_pool = false;
                    }
                });
            }

            if self.renaming_pool {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Новое название:");
                    let resp = ui.add_sized(
                        [240.0, 30.0],
                        egui::TextEdit::singleline(&mut self.rename_pool_text),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Сохранить")
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(ACCENT),
                        )
                        .clicked()
                        || enter)
                        && !self.rename_pool_text.trim().is_empty()
                    {
                        let name = self.rename_pool_text.clone();
                        self.renaming_pool = false;
                        self.rename_active_pool(&name);
                    }
                    if ui.button("Отмена").clicked() {
                        self.renaming_pool = false;
                    }
                });
            }

            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!(
                    "Быстрая клавиша {} переключает голоса в этом наборе по порядку. Зажмите голос ниже и перетащите в ячейку (или меняйте ячейки местами).",
                    self.configs.app.hotkeys.voice_mod_on
                ))
                .size(13.5)
                .color(TEXT_MUTED),
            );
            ui.add_space(10.0);

            let avail_w = ui.available_width();
            let gap = 12.0_f32;
            let cols = if avail_w >= 760.0 { 4 } else { 2 };
            let slot_outer = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
            let slot_inner = (slot_outer - 26.0).max(120.0);

            for row_start in (0..4).step_by(cols) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for slot_idx in row_start..(row_start + cols).min(4) {
                        let slot_num = slot_idx + 2;
                        let is_active_now = active_slot == slot_num;
                        let slot_load_err = self
                            .snapshot
                            .slots
                            .get(slot_idx + 1)
                            .and_then(|s| s.load_error.clone());
                        let is_failed = slot_load_err.is_some();
                        let assigned_id = active_tpl.slots[slot_idx].clone();
                        let profile = assigned_id
                            .as_deref()
                            .and_then(|id| voices_copy.iter().find(|v| v.id == id));

                        // Оценим подсветку при наведении во время перетаскивания
                        let is_drag_source = matches!(
                            self.drag_payload,
                            Some(DragPayload::FromPoolSlot { slot_idx: src, .. }) if src == slot_idx
                        );

                        let frame = egui::Frame::none()
                            .fill(if is_active_now {
                                Color32::from_rgb(27, 41, 60)
                            } else {
                                BG_CARD_ELEVATED
                            })
                            .stroke(Stroke::new(
                                if is_active_now || is_failed || dragging_now {
                                    1.6_f32
                                } else {
                                    1.0_f32
                                },
                                if is_drag_source {
                                    TEXT_MUTED
                                } else if dragging_now {
                                    Color32::from_rgba_unmultiplied(56, 189, 248, 175)
                                } else if is_failed {
                                    STATUS_ERR
                                } else if is_active_now {
                                    ACCENT
                                } else {
                                    BORDER_SUBTLE
                                },
                            ))
                            .rounding(Rounding::same(12.0))
                            .inner_margin(egui::Margin::same(12.0));

                        let inner_resp = frame.show(ui, |ui| {
                            ui.vertical(|ui| {
                                ui.set_width(slot_inner);
                                ui.set_min_height(58.0);
                                ui.horizontal(|ui| {
                                    if let Some(p) = profile {
                                        let fallback = default_icon_for_profile(Some(p), false);
                                        self.draw_voice_icon(
                                            ui,
                                            p.icon_path.as_deref(),
                                            fallback,
                                            is_active_now,
                                            46.0,
                                        );
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.set_max_width((slot_inner - 86.0).max(50.0));
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(format!(
                                                        "{}. {}",
                                                        slot_idx + 1,
                                                        p.name
                                                    ))
                                                    .size(14.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                                )
                                                .truncate(),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(if is_failed {
                                                        "Недоступен"
                                                    } else if is_active_now {
                                                        "Активен"
                                                    } else {
                                                        "Зажмите для переноса"
                                                    })
                                                    .size(12.0)
                                                    .color(if is_failed {
                                                        STATUS_ERR
                                                    } else if is_active_now {
                                                        ACCENT
                                                    } else {
                                                        TEXT_MUTED
                                                    }),
                                                )
                                                .truncate(),
                                            );
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::TOP),
                                            |ui| {
                                                if ui
                                                    .small_button("×")
                                                    .on_hover_text("Убрать из набора")
                                                    .clicked()
                                                {
                                                    remove_slot = Some(slot_num);
                                                }
                                            },
                                        );
                                    } else {
                                        self.draw_builtin_icon(ui, BuiltinIcon::EmptySlot, 46.0);
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.set_max_width((slot_inner - 60.0).max(50.0));
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.label(
                                                egui::RichText::new(format!("Место {}", slot_idx + 1))
                                                    .size(14.5)
                                                    .strong()
                                                    .color(TEXT_SECONDARY),
                                            );
                                            ui.label(
                                                egui::RichText::new("Перетащите сюда")
                                                    .size(12.5)
                                                    .color(TEXT_MUTED),
                                            );
                                        });
                                    }
                                });
                            });
                        });

                        let rect = inner_resp.response.rect;
                        slot_rects[slot_idx] = Some(rect);

                        // Подсветка ячейки под курсором во время перетаскивания
                        if dragging_now {
                            if let Some(pos) = pointer_pos {
                                if rect.contains(pos) {
                                    ui.painter().rect_filled(
                                        rect,
                                        Rounding::same(12.0),
                                        Color32::from_rgba_unmultiplied(56, 189, 248, 38),
                                    );
                                    ui.painter().rect_stroke(
                                        rect,
                                        Rounding::same(12.0),
                                        Stroke::new(2.2_f32, ACCENT),
                                    );
                                }
                            }
                        }

                        // Взаимодействие с заполненной ячейкой: клик включает, зажатие тянет!
                        if let Some(p) = profile {
                            let interact_rect = Rect::from_min_max(
                                rect.min,
                                Pos2::new((rect.right() - 28.0).max(rect.left() + 40.0), rect.bottom()),
                            );
                            let drag_resp = ui.interact(
                                interact_rect,
                                ui.id().with(("pool_slot_drag", slot_idx)),
                                Sense::click_and_drag(),
                            );
                            let drag_resp = if let Some(ref err) = slot_load_err {
                                drag_resp.on_hover_text(err)
                            } else {
                                drag_resp
                            };
                            if drag_resp.hovered() && !dragging_now {
                                ctx.set_cursor_icon(CursorIcon::Grab);
                            }
                            if drag_resp.drag_started() {
                                self.drag_payload = Some(DragPayload::FromPoolSlot {
                                    slot_idx,
                                    name: p.name.clone(),
                                    icon_path: p.icon_path.clone(),
                                    fallback_icon: default_icon_for_profile(Some(p), false),
                                });
                            } else if drag_resp.clicked() {
                                activate_pool_slot = Some(slot_num);
                            }
                        }
                    }
                });
                if row_start + cols < 4 {
                    ui.add_space(10.0);
                }
            }
        });
        let pool_outer_rect = pool_frame_resp.response.rect;

        if let Some(tid) = switch_pool_id {
            self.apply_template_by_id(&tid);
        }
        if do_delete_pool {
            self.delete_active_pool();
        }
        if let Some(s) = remove_slot {
            self.set_active_template_slot(s, None, true);
        }
        if let Some(s) = activate_pool_slot {
            self.activate_slot(s, true);
        }

        ui.add_space(14.0);

        if self.editing_voice_id.is_some() {
            self.render_simple_voice_editor(ui);
            ui.add_space(14.0);
        }

        // Разделяем голоса на «Мои голоса» (RVC) и «Встроенные голоса» (DSP)
        let my_voices: Vec<VoiceProfile> = voices_copy
            .iter()
            .filter(|v| matches!(v.engine, VoiceEngineConfig::RvcOnnx { .. }))
            .cloned()
            .collect();
        let builtin_voices: Vec<VoiceProfile> = voices_copy
            .iter()
            .filter(|v| matches!(v.engine, VoiceEngineConfig::BuiltinDsp { .. }))
            .cloned()
            .collect();

        let mut pick_voice: Option<String> = None;
        let mut edit_voice: Option<String> = None;

        // --- 2. МОИ ГОЛОСА (пользовательские реалистичные модели) ---
        ui.label(
            egui::RichText::new("Мои голоса")
                .size(18.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);
        if my_voices.is_empty() {
            card_frame().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    egui::RichText::new(
                        "Здесь появятся ваши реалистичные голоса. Нажмите «+ Добавить голос» вверху справа.",
                    )
                    .color(TEXT_MUTED),
                );
            });
        } else {
            self.render_voice_cards_grid(
                ui,
                &my_voices,
                "my_voices",
                &mut pick_voice,
                &mut edit_voice,
            );
        }

        ui.add_space(16.0);

        // --- 3. ВСТРОЕННЫЕ ГОЛОСА (отдельный раздел!) ---
        ui.label(
            egui::RichText::new("Встроенные голоса")
                .size(18.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(6.0);
        if !builtin_voices.is_empty() {
            self.render_voice_cards_grid(
                ui,
                &builtin_voices,
                "builtin_voices",
                &mut pick_voice,
                &mut edit_voice,
            );
        }

        if let Some(vid) = pick_voice {
            self.select_voice_by_id(&vid, true);
        }
        if let Some(vid) = edit_voice {
            self.editing_voice_id = Some(vid);
        }

        // --- 4. ПЛАВАЮЩАЯ КАРТОЧКА ПЕРЕТАСКИВАНИЯ И ОБРАБОТКА DROP ---
        if let Some(payload) = self.drag_payload.clone() {
            if pointer_down {
                if let Some(pos) = pointer_pos {
                    let drop_outside = matches!(payload, DragPayload::FromPoolSlot { .. })
                        && !pool_outer_rect.contains(pos);
                    egui::Area::new(egui::Id::new("vc_drag_ghost"))
                        .order(Order::Tooltip)
                        .interactable(false)
                        .fixed_pos(pos + egui::vec2(14.0, 14.0))
                        .show(&ctx, |ui| {
                            let border_col = if drop_outside { STATUS_ERR } else { ACCENT };
                            egui::Frame::none()
                                .fill(Color32::from_rgba_unmultiplied(24, 30, 43, 240))
                                .stroke(Stroke::new(1.6_f32, border_col))
                                .rounding(Rounding::same(12.0))
                                .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let (ip, fb) = payload.icon_spec();
                                        self.draw_voice_icon(ui, ip, fb, true, 32.0);
                                        ui.add_space(4.0);
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 1.0;
                                            ui.label(
                                                egui::RichText::new(payload.label())
                                                    .size(14.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            if drop_outside {
                                                ui.label(
                                                    egui::RichText::new("Отпустите, чтобы убрать из набора")
                                                        .size(12.0)
                                                        .color(STATUS_ERR),
                                                );
                                            }
                                        });
                                    });
                                });
                        });
                }
            } else {
                // Кнопка мыши отпущена — применяем Drop!
                let target_slot = pointer_pos.and_then(|pos| {
                    slot_rects
                        .iter()
                        .position(|r| r.map(|rect| rect.contains(pos)).unwrap_or(false))
                });

                match payload {
                    DragPayload::FromLibrary { voice_id, .. } => {
                        if let Some(t_idx) = target_slot {
                            self.assign_voice_to_pool_slot(t_idx, voice_id);
                        }
                    }
                    DragPayload::FromPoolSlot { slot_idx, .. } => {
                        if let Some(t_idx) = target_slot {
                            if t_idx != slot_idx {
                                self.swap_quick_slots(slot_idx, t_idx);
                            }
                        } else if let Some(pos) = pointer_pos {
                            if !pool_outer_rect.contains(pos) {
                                self.set_active_template_slot(slot_idx + 2, None, true);
                            }
                        }
                    }
                }
                self.drag_payload = None;
            }
        }
    }

    fn render_voice_cards_grid(
        &mut self,
        ui: &mut egui::Ui,
        voices: &[VoiceProfile],
        salt: &str,
        pick_voice: &mut Option<String>,
        edit_voice: &mut Option<String>,
    ) {
        let ctx = ui.ctx().clone();
        let active_vid = self.active_voice_id();
        let active_tpl = self.configs.active_template();
        let active_slots = active_tpl.slots;
        let active_pool_name = active_tpl.name;
        let dragging_now = self.drag_payload.is_some();

        let avail_w = ui.available_width();
        let gap = 12.0_f32;
        let cols = if avail_w >= 1240.0 {
            4
        } else if avail_w >= 860.0 {
            3
        } else if avail_w >= 500.0 {
            2
        } else {
            1
        };
        let card_outer = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let card_inner = (card_outer - 34.0).max(170.0);

        for row in voices.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for v in row {
                    let is_active = active_vid.as_deref() == Some(v.id.as_str());
                    let pool_pos = active_slots
                        .iter()
                        .position(|s| s.as_deref() == Some(v.id.as_str()));
                    let fallback = default_icon_for_profile(Some(v), false);

                    accent_card_frame(ACCENT, is_active).show(ui, |ui| {
                        ui.vertical(|ui| {
                            ui.set_width(card_inner);

                            // Вся верхняя зона карточки: клик включает, зажатие тянет в активный набор!
                            let body_resp = ui
                                .horizontal(|ui| {
                                    self.draw_voice_icon(
                                        ui,
                                        v.icon_path.as_deref(),
                                        fallback,
                                        is_active,
                                        52.0,
                                    );
                                    ui.add_space(6.0);
                                    ui.vertical(|ui| {
                                        ui.set_max_width((card_inner - 70.0).max(70.0));
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&v.name)
                                                    .size(15.5)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            )
                                            .truncate(),
                                        );
                                        let sub = if is_active {
                                            if let Some(idx) = pool_pos {
                                                format!("Активен • Голос №{} ({})", idx + 1, active_pool_name)
                                            } else {
                                                "Сейчас активен".to_string()
                                            }
                                        } else if let Some(idx) = pool_pos {
                                            format!("В наборе «{}» • Голос №{}", active_pool_name, idx + 1)
                                        } else {
                                            "Перетащите в набор выше".to_string()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(sub).size(13.0).color(
                                                    if is_active {
                                                        ACCENT
                                                    } else if pool_pos.is_some() {
                                                        TEXT_SECONDARY
                                                    } else {
                                                        TEXT_MUTED
                                                    },
                                                ),
                                            )
                                            .truncate(),
                                        );
                                    });
                                })
                                .response;

                            let drag_resp = ui.interact(
                                body_resp.rect,
                                ui.id().with((salt, &v.id)),
                                Sense::click_and_drag(),
                            );
                            if drag_resp.hovered() && !dragging_now {
                                ctx.set_cursor_icon(CursorIcon::Grab);
                            }
                            if drag_resp.drag_started() {
                                self.drag_payload = Some(DragPayload::FromLibrary {
                                    voice_id: v.id.clone(),
                                    name: v.name.clone(),
                                    icon_path: v.icon_path.clone(),
                                    fallback_icon: fallback,
                                });
                            } else if drag_resp.clicked() {
                                *pick_voice = Some(v.id.clone());
                            }

                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if let Some(idx) = pool_pos {
                                    badge_pill(ui, &format!("Голос №{}", idx + 1), ACCENT);
                                }
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    egui::RichText::new("Настроить")
                                                        .size(13.5)
                                                        .color(TEXT_SECONDARY),
                                                )
                                                .min_size(egui::vec2(92.0, 30.0)),
                                            )
                                            .clicked()
                                        {
                                            *edit_voice = Some(v.id.clone());
                                        }
                                    },
                                );
                            });
                        });
                    });
                }
            });
            ui.add_space(12.0);
        }
    }

    fn render_simple_voice_editor(&mut self, ui: &mut egui::Ui) {
        let Some(sel_id) = self.editing_voice_id.clone() else {
            return;
        };
        let Some(idx) = self.configs.voices.iter().position(|v| v.id == sel_id) else {
            self.editing_voice_id = None;
            return;
        };

        let snap_v = self.configs.voices[idx].clone();
        let fallback = default_icon_for_profile(Some(&snap_v), false);
        let expert = self.configs.app.expert_mode;
        let mut do_save = false;
        let mut do_close = false;
        let mut do_delete = false;
        let mut pick_icon = false;
        let mut clear_icon = false;
        let mut picked_builtin: Option<BuiltinIcon> = None;
        let mut open_studio_for_this = false;

        accent_card_frame(ACCENT, true).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                self.draw_voice_icon(ui, snap_v.icon_path.as_deref(), fallback, true, 58.0);
                ui.add_space(8.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(format!("Настройка голоса: {}", snap_v.name))
                            .size(17.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Своя картинка (PNG/JPG)...").clicked() {
                            pick_icon = true;
                        }
                        if snap_v.icon_path.is_some() && ui.button("Иконка по умолчанию").clicked() {
                            clear_icon = true;
                        }
                    });
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    if ui.button("Закрыть").clicked() {
                        do_close = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Тест 30 сек + автонастройка").color(ACCENT),
                            )
                            .stroke(Stroke::new(1.0_f32, ACCENT)),
                        )
                        .clicked()
                    {
                        open_studio_for_this = true;
                    }
                });
            });

            // Встроенная галерея всех приложенных иконок (в 1 клик!)
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new("Готовые иконки:")
                    .size(13.5)
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                let current_builtin = snap_v
                    .icon_path
                    .as_deref()
                    .and_then(BuiltinIcon::from_icon_path);
                for &(bi, title) in BuiltinIcon::GALLERY {
                    let is_cur = current_builtin == Some(bi);
                    let resp = self
                        .draw_builtin_icon(ui, bi, 38.0)
                        .interact(Sense::click())
                        .on_hover_text(title);
                    if is_cur {
                        ui.painter().rect_stroke(
                            resp.rect.expand(2.0),
                            Rounding::same(10.0),
                            Stroke::new(2.0_f32, ACCENT),
                        );
                    }
                    if resp.clicked() {
                        picked_builtin = Some(bi);
                    }
                }
            });

            ui.add_space(12.0);
            let v = &mut self.configs.voices[idx];
            egui::Grid::new("simple_voice_edit_grid")
                .num_columns(2)
                .spacing([18.0, 12.0])
                .show(ui, |ui| {
                    ui.label("Название:");
                    ui.add_sized([260.0, 30.0], egui::TextEdit::singleline(&mut v.name));
                    ui.end_row();

                    ui.label("Громкость голоса:");
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Тише").size(13.0).color(TEXT_MUTED));
                        ui.add(egui::Slider::new(&mut v.gain_db, -12.0..=12.0).show_value(expert));
                        ui.label(egui::RichText::new("Громче").size(13.0).color(TEXT_MUTED));
                    });
                    ui.end_row();

                    if let VoiceEngineConfig::RvcOnnx {
                        pitch_semitones,
                        index_rate,
                        protect,
                        model_path,
                        ..
                    } = &mut v.engine
                    {
                        ui.label("Тон голоса:");
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Ниже").size(13.0).color(TEXT_MUTED));
                            ui.add(egui::Slider::new(pitch_semitones, -12..=12));
                            ui.label(egui::RichText::new("Выше").size(13.0).color(TEXT_MUTED));
                        });
                        ui.end_row();

                        ui.label("Похожесть тембра:");
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Мягче").size(13.0).color(TEXT_MUTED));
                            let mut pct = (*index_rate * 100.0).round() as i32;
                            if ui
                                .add(egui::Slider::new(&mut pct, 0..=100).suffix("%"))
                                .changed()
                            {
                                *index_rate = (pct as f32) / 100.0;
                            }
                            ui.label(egui::RichText::new("Точнее").size(13.0).color(TEXT_MUTED));
                        });
                        ui.end_row();

                        if expert {
                            ui.label("Защита согласных (protect):");
                            ui.add(egui::Slider::new(protect, 0.0..=0.5).fixed_decimals(2));
                            ui.end_row();

                            ui.label("Файл модели:");
                            ui.label(
                                egui::RichText::new(model_path.as_str())
                                    .size(12.5)
                                    .monospace()
                                    .color(TEXT_MUTED),
                            );
                            ui.end_row();
                        }
                    }
                });

            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let save_btn = egui::Button::new(
                    egui::RichText::new("Сохранить")
                        .strong()
                        .color(Color32::from_rgb(10, 18, 28)),
                )
                .fill(ACCENT)
                .min_size(egui::vec2(140.0, 36.0));
                if ui.add(save_btn).clicked() {
                    do_save = true;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let del_btn = egui::Button::new(
                        egui::RichText::new("Удалить голос").color(STATUS_ERR),
                    )
                    .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 22))
                    .stroke(Stroke::new(1.0_f32, STATUS_ERR));
                    if ui.add(del_btn).clicked() {
                        do_delete = true;
                    }
                });
            });
        });

        if let Some(bi) = picked_builtin {
            self.configs.voices[idx].icon_path = Some(bi.as_icon_path());
            do_save = true;
        }
        if pick_icon {
            if let Some(src_path) = rfd::FileDialog::new()
                .add_filter("Картинка", &["png", "jpg", "jpeg", "bmp", "ico"])
                .pick_file()
            {
                let ext = src_path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("png");
                let file_name = format!("{}.{}", sel_id, ext);
                let dst = self.store.assets_icons_dir().join(&file_name);
                if std::fs::copy(&src_path, &dst).is_ok() {
                    let rel = format!("assets/icons/{}", file_name);
                    self.file_textures.remove(&rel);
                    self.configs.voices[idx].icon_path = Some(rel);
                    do_save = true;
                }
            }
        }
        if clear_icon {
            self.configs.voices[idx].icon_path = None;
            do_save = true;
        }
        if do_delete {
            let removed = self.configs.voices.remove(idx);
            if matches!(removed.engine, VoiceEngineConfig::RvcOnnx { .. }) {
                let voice_dir = self.store.root_dir().join("models").join("voices").join(&sel_id);
                let _ = std::fs::remove_dir_all(&voice_dir);
            }
            if self.studio.voice_id.as_deref() == Some(sel_id.as_str()) {
                if let Some(mut pl) = self.studio.player.take() {
                    pl.stop();
                }
                self.studio.voice_id = self.configs.voices.first().map(|v| v.id.clone());
            }
            for tpl in &mut self.configs.templates {
                for slot in &mut tpl.slots {
                    if slot.as_deref() == Some(sel_id.as_str()) {
                        *slot = None;
                    }
                }
            }
            self.save_voices_logged();
            self.save_templates_logged();
            self.editing_voice_id = None;
            let active_tpl = self.configs.active_template();
            self.enqueue_apply_template(
                active_tpl,
                "Обновляется активный набор...",
                Some(("Голос удалён.".to_string(), STATUS_WARN)),
            );
            return;
        }
        if do_save {
            self.save_voices_logged();
            let active_tpl = self.configs.active_template();
            self.enqueue_apply_template(
                active_tpl,
                "Применяются настройки голоса...",
                Some(("Настройки голоса сохранены!".to_string(), STATUS_OK)),
            );
        }
        if open_studio_for_this {
            self.open_voice_studio(Some(sel_id));
        }
        if do_close {
            self.editing_voice_id = None;
        }
    }

    fn render_add_voice_card(&mut self, ui: &mut egui::Ui) {
        let conv_snap = self.converter_state.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.converter_addon_status.python_available = self.python_available.load(Ordering::Relaxed);
        let conv_ready = self.converter_addon_status.is_ready();
        let expert = self.configs.app.expert_mode;
        let mut go_to_addons = false;

        accent_card_frame(ACCENT, true).show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Строка 1: заголовок слева и переход к готовым голосам справа (без перекрытия!)
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Добавить новый голос")
                        .size(16.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new("Готовые голоса в «Дополнениях» ->")
                                .min_size(egui::vec2(0.0, 30.0)),
                        )
                        .clicked()
                    {
                        go_to_addons = true;
                    }
                });
            });

            ui.add_space(8.0);

            // Строка 2: переключатель режима добавления (переносится аккуратно на любой ширине окна)
            ui.horizontal_wrapped(|ui| {
                let modes = if expert {
                    [
                        (ImportMode::ReadyOnnx, "Готовый голос (.onnx)"),
                        (ImportMode::ConvertPth, "Своя модель из интернета (.pth, Конвертер)"),
                    ]
                } else {
                    [
                        (ImportMode::ReadyOnnx, "Готовый файл голоса"),
                        (ImportMode::ConvertPth, "Сторонняя модель голоса (Конвертер)"),
                    ]
                };
                for (mode, lbl) in modes {
                    let sel = self.import_form.mode == mode;
                    let btn = egui::Button::new(
                        egui::RichText::new(lbl).color(if sel {
                            Color32::from_rgb(10, 18, 28)
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if sel { ACCENT } else { BG_CARD_ELEVATED })
                    .min_size(egui::vec2(0.0, 30.0));
                    if ui.add(btn).clicked() {
                        self.import_form.mode = mode;
                    }
                }
            });

            ui.add_space(10.0);

            match self.import_form.mode {
                ImportMode::ReadyOnnx => {
                    ui.label(
                        egui::RichText::new(if expert {
                            "Выберите уже подготовленный файл модели (.onnx) и при наличии индекс тембра (.vcidx). Python и конвертер не требуются."
                        } else {
                            "Выберите готовый файл голоса для нашей программы (например, скачанный заранее или переданный другом). Ничего дополнительно устанавливать не нужно."
                        })
                        .size(13.5)
                        .color(TEXT_SECONDARY),
                    );
                    ui.add_space(8.0);
                    egui::Grid::new("add_ready_onnx_grid")
                        .num_columns(3)
                        .spacing([12.0, 10.0])
                        .show(ui, |ui| {
                            ui.label(if expert {
                                "Файл модели (.onnx):"
                            } else {
                                "Файл голоса:"
                            });
                            let onnx_txt = self
                                .import_form
                                .onnx_path
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "Не выбран".to_string());
                            ui.label(egui::RichText::new(onnx_txt).color(TEXT_SECONDARY));
                            if ui.button("Выбрать файл...").clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("Готовый голос (.onnx)", &["onnx"])
                                    .pick_file()
                                {
                                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                        let clean_id: String = stem
                                            .chars()
                                            .map(|c| {
                                                if c.is_ascii_alphanumeric() {
                                                    c.to_ascii_lowercase()
                                                } else {
                                                    '_'
                                                }
                                            })
                                            .collect();
                                        if self.import_form.voice_name.is_empty() {
                                            self.import_form.voice_name = stem.to_string();
                                        }
                                        self.import_form.voice_id =
                                            if clean_id.trim_matches('_').is_empty() {
                                                format!(
                                                    "voice_{}",
                                                    std::time::SystemTime::now()
                                                        .duration_since(std::time::UNIX_EPOCH)
                                                        .map(|d| d.as_secs())
                                                        .unwrap_or(1)
                                                )
                                            } else {
                                                clean_id
                                            };
                                    }
                                    self.import_form.onnx_path = Some(p);
                                }
                            }
                            ui.end_row();

                            ui.label(if expert {
                                "Индекс тембра (.vcidx):"
                            } else {
                                "Файл точности тембра:"
                            });
                            let idx_txt = self
                                .import_form
                                .vcidx_path
                                .as_ref()
                                .and_then(|p| p.file_name())
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| "Не обязательно".to_string());
                            ui.label(egui::RichText::new(idx_txt).color(TEXT_MUTED));
                            if ui.button("Выбрать файл...").clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("Файл точности тембра (.vcidx)", &["vcidx"])
                                    .pick_file()
                                {
                                    self.import_form.vcidx_path = Some(p);
                                }
                            }
                            ui.end_row();

                            ui.label("Название голоса:");
                            ui.add_sized(
                                [220.0, 30.0],
                                egui::TextEdit::singleline(&mut self.import_form.voice_name)
                                    .hint_text("Например: Мой голос"),
                            );
                            let ready = self.import_form.onnx_path.is_some()
                                && !self.import_form.voice_name.trim().is_empty();
                            if ui
                                .add_enabled(
                                    ready,
                                    egui::Button::new(
                                        egui::RichText::new("Добавить голос")
                                            .strong()
                                            .color(Color32::from_rgb(10, 18, 28)),
                                    )
                                    .fill(ACCENT)
                                    .min_size(egui::vec2(145.0, 34.0)),
                                )
                                .clicked()
                            {
                                let vid = if self.import_form.voice_id.trim().is_empty() {
                                    format!(
                                        "voice_{}",
                                        std::time::SystemTime::now()
                                            .duration_since(std::time::UNIX_EPOCH)
                                            .map(|d| d.as_secs())
                                            .unwrap_or(1)
                                    )
                                } else {
                                    self.import_form.voice_id.trim().to_string()
                                };
                                if let Some(onnx_p) = self.import_form.onnx_path.clone() {
                                    match import_ready_onnx_voice(
                                        self.store.root_dir(),
                                        &onnx_p,
                                        self.import_form.vcidx_path.as_deref(),
                                        &vid,
                                        &self.import_form.voice_name,
                                        self.import_form.pitch_semitones,
                                    ) {
                                        Ok(profile) => {
                                            if let Some(ex) = self
                                                .configs
                                                .voices
                                                .iter_mut()
                                                .find(|v| v.id == profile.id)
                                            {
                                                *ex = profile.clone();
                                            } else {
                                                self.configs.voices.push(profile.clone());
                                            }
                                            self.save_voices_logged();
                                            self.editing_voice_id = Some(profile.id);
                                            self.import_form = ImportFormState::default();
                                            self.sync_tray(false, None);
                                            self.notify("Новый голос успешно добавлен!", STATUS_OK);
                                        }
                                        Err(e) => {
                                            self.notify(e, STATUS_ERR);
                                        }
                                    }
                                }
                            }
                            ui.end_row();
                        });
                }
                ImportMode::ConvertPth => {
                    if !conv_ready {
                        egui::Frame::none()
                            .fill(BG_CARD_ELEVATED)
                            .stroke(Stroke::new(1.0_f32, STATUS_WARN))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(egui::Margin::same(14.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(
                                    egui::RichText::new(if expert {
                                        "Конвертер моделей (.pth -> .onnx) не установлен"
                                    } else {
                                        "Для добавления сторонних моделей нужен модуль «Конвертер»"
                                    })
                                    .size(15.0)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(
                                        "Он переводит готовые обученные модели голосов из интернета (файлы .pth) в формат нашей программы. Обычные аудиозаписи речи (MP3/WAV) для этого не подходят — нужна именно готовая обученная модель. Установить модуль можно в 1 клик во вкладке «Дополнения», либо просто скачать оттуда уже готовые голоса.",
                                    )
                                    .size(13.5)
                                    .color(TEXT_SECONDARY),
                                );
                                ui.add_space(10.0);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Открыть «Дополнения»")
                                                .strong()
                                                .color(Color32::from_rgb(10, 18, 28)),
                                        )
                                        .fill(ACCENT)
                                        .min_size(egui::vec2(215.0, 36.0)),
                                    )
                                    .clicked()
                                {
                                    go_to_addons = true;
                                }
                            });
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "Выберите скачанную готовую модель голоса (.pth) и при наличии дополнительный файл точности тембра (.index). Обычные аудиозаписи речи (MP3/WAV) не подходят.",
                            )
                            .size(13.5)
                            .color(TEXT_SECONDARY),
                        );
                        ui.add_space(8.0);

                        egui::Grid::new("add_voice_grid")
                            .num_columns(3)
                            .spacing([12.0, 10.0])
                            .show(ui, |ui| {
                                ui.label(if expert {
                                    "Файл модели (.pth):"
                                } else {
                                    "Файл модели голоса:"
                                });
                                let pth_txt = self
                                    .import_form
                                    .pth_path
                                    .as_ref()
                                    .and_then(|p| p.file_name())
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_else(|| "Не выбран".to_string());
                                ui.label(egui::RichText::new(pth_txt).color(TEXT_SECONDARY));
                                if ui
                                    .add_enabled(!conv_snap.running, egui::Button::new("Выбрать файл..."))
                                    .clicked()
                                {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .add_filter("Обученная модель голоса (.pth)", &["pth"])
                                        .pick_file()
                                    {
                                        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                            let clean_id: String = stem
                                                .chars()
                                                .map(|c| {
                                                    if c.is_ascii_alphanumeric() {
                                                        c.to_ascii_lowercase()
                                                    } else {
                                                        '_'
                                                    }
                                                })
                                                .collect();
                                            if self.import_form.voice_name.is_empty() {
                                                self.import_form.voice_name = stem.to_string();
                                            }
                                            self.import_form.voice_id =
                                                if clean_id.trim_matches('_').is_empty() {
                                                    format!(
                                                        "voice_{}",
                                                        std::time::SystemTime::now()
                                                            .duration_since(std::time::UNIX_EPOCH)
                                                            .map(|d| d.as_secs())
                                                            .unwrap_or(1)
                                                    )
                                                } else {
                                                    clean_id
                                                };
                                        }
                                        self.import_form.pth_path = Some(p);
                                    }
                                }
                                ui.end_row();

                                ui.label(if expert {
                                    "Файл оттенков (.index):"
                                } else {
                                    "Файл точности тембра:"
                                });
                                let idx_txt = self
                                    .import_form
                                    .index_path
                                    .as_ref()
                                    .and_then(|p| p.file_name())
                                    .map(|n| n.to_string_lossy().to_string())
                                    .unwrap_or_else(|| "Не обязательно".to_string());
                                ui.label(egui::RichText::new(idx_txt).color(TEXT_MUTED));
                                if ui
                                    .add_enabled(!conv_snap.running, egui::Button::new("Выбрать файл..."))
                                    .clicked()
                                {
                                    if let Some(p) = rfd::FileDialog::new()
                                        .add_filter("Файл точности тембра (.index)", &["index"])
                                        .pick_file()
                                    {
                                        self.import_form.index_path = Some(p);
                                    }
                                }
                                ui.end_row();

                                ui.label("Название голоса:");
                                ui.add_sized(
                                    [220.0, 30.0],
                                    egui::TextEdit::singleline(&mut self.import_form.voice_name)
                                        .hint_text("Например: Мой персонаж"),
                                );
                                let ready = !conv_snap.running
                                    && self.import_form.pth_path.is_some()
                                    && !self.import_form.voice_name.trim().is_empty();
                                if ui
                                    .add_enabled(
                                        ready,
                                        egui::Button::new(
                                            egui::RichText::new(if conv_snap.running {
                                                "Подготовка..."
                                            } else {
                                                "Подготовить и добавить"
                                            })
                                            .strong()
                                            .color(Color32::from_rgb(10, 18, 28)),
                                        )
                                        .fill(ACCENT)
                                        .min_size(egui::vec2(185.0, 34.0)),
                                    )
                                    .clicked()
                                {
                                    self.converter_handled_finish = false;
                                    let vid = if self.import_form.voice_id.trim().is_empty() {
                                        format!(
                                            "voice_{}",
                                            std::time::SystemTime::now()
                                                .duration_since(std::time::UNIX_EPOCH)
                                                .map(|d| d.as_secs())
                                                .unwrap_or(1)
                                        )
                                    } else {
                                        let raw = self.import_form.voice_id.trim().to_string();
                                        if raw.starts_with("dsp_") { format!("custom_{}", raw) } else { raw }
                                    };
                                    if let Some(pth) = self.import_form.pth_path.clone() {
                                        spawn_rvc_converter(
                                            ConverterRequest {
                                                root_dir: self.store.root_dir().to_path_buf(),
                                                pth_path: pth,
                                                index_path: self.import_form.index_path.clone(),
                                                voice_id: vid,
                                                voice_name: self.import_form.voice_name.trim().to_string(),
                                                pitch_semitones: self.import_form.pitch_semitones,
                                                use_fp16: true,
                                                allow_unsafe_pickle: self.import_form.allow_unsafe_pickle,
                                            },
                                            Arc::clone(&self.converter_state),
                                        );
                                    }
                                }
                                ui.end_row();
                            });

                        ui.add_space(6.0);
                        let unsafe_col = if self.import_form.allow_unsafe_pickle { STATUS_WARN } else { TEXT_MUTED };
                        ui.checkbox(
                            &mut self.import_form.allow_unsafe_pickle,
                            egui::RichText::new(
                                "Разрешить загрузку старых чекпоинтов (.pth) в небезопасном режиме pickle (включайте только для проверенных файлов)",
                            )
                            .size(12.5)
                            .color(unsafe_col),
                        );

                        if conv_snap.running {
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(
                                        "Идёт подготовка голоса, обычно это занимает 20–40 секунд...",
                                    )
                                    .color(ACCENT),
                                );
                            });
                        }

                        if !conv_snap.logs.is_empty() {
                            ui.add_space(6.0);
                            egui::CollapsingHeader::new("Подробности процесса")
                                .default_open(false)
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("conv_details_scroll")
                                        .max_height(100.0)
                                        .stick_to_bottom(true)
                                        .show(ui, |ui| {
                                            for line in &conv_snap.logs {
                                                ui.label(
                                                    egui::RichText::new(line)
                                                        .size(12.0)
                                                        .monospace()
                                                        .color(TEXT_MUTED),
                                                );
                                            }
                                        });
                                });
                        }
                    }
                }
            }
        });

        if go_to_addons {
            self.tab = ActiveTab::Addons;
            self.converter_addon_status = check_converter_status(self.store.root_dir(), self.python_available.load(Ordering::Relaxed));
            self.base_models_present = check_base_models_present(self.store.root_dir());
            if !self.catalog_auto_fetched {
                self.catalog_auto_fetched = true;
                // Автоматически — только встроенный каталог (без интернета).
                load_local_catalog_into(self.store.root_dir(), &self.catalog_state);
            }
        }
    }

    // =========================================================================
    // ТЕСТОВАЯ СТУДИЯ ГОЛОСА (ЗАПИСЬ 30 СЕК + ПРОСЛУШИВАНИЕ + ЖИВАЯ НАСТРОЙКА)
    // =========================================================================
    fn render_voice_studio_card(&mut self, ui: &mut egui::Ui) {
        let is_recording = self.studio.recorder.is_some();
        let is_playing = self.studio.player.is_some();
        let is_looping = self
            .studio
            .player
            .as_ref()
            .map(|p| p.control().loop_mode.load(Ordering::Relaxed))
            .unwrap_or(false);
        let (auto_running, auto_progress, auto_stage_text) = self
            .studio
            .auto_job
            .lock()
            .map(|g| (g.running, g.progress, g.stage_text.clone()))
            .unwrap_or((false, 0.0, String::new()));

        let voices_copy = self.configs.voices.clone();
        let selected_vid = self.studio.voice_id.clone().unwrap_or_default();
        let selected_voice = voices_copy.iter().find(|v| v.id == selected_vid).cloned();
        let is_rvc = matches!(
            selected_voice.as_ref().map(|v| &v.engine),
            Some(VoiceEngineConfig::RvcOnnx { .. })
        );
        let has_takes = !self.studio.takes.is_empty();
        let included_count = self.studio.takes.iter().filter(|t| t.included).count();

        let mut want_start_rec = false;
        let mut want_stop_rec = false;
        let mut want_auto_calibrate = false;
        let mut want_play_once = false;
        let mut want_play_loop = false;
        let mut want_stop_play = false;
        let mut want_save_profile = false;
        let mut want_close_studio = false;
        let mut switch_studio_vid: Option<String> = None;
        let mut select_take_id: Option<String> = None;
        let mut delete_take_id: Option<String> = None;

        accent_card_frame(ACCENT, true).show(ui, |ui| {
            ui.set_width(ui.available_width());

            // Шапка студии (без перекрытия кнопок на узком окне)
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("Автонастройка модели голоса")
                        .size(17.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Закрыть студию").clicked() {
                        want_close_studio = true;
                    }
                });
            });
            if is_recording || auto_running || self.studio.calibrated_and_saved || is_playing {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if is_recording {
                        badge_pill(ui, "Идёт запись", STATUS_ERR);
                    } else if auto_running {
                        badge_pill(
                            ui,
                            &format!("Калибровка {}%", (auto_progress * 100.0).round() as i32),
                            STATUS_WARN,
                        );
                    } else if self.studio.calibrated_and_saved {
                        badge_pill(ui, "Настройки идеальны и сохранены", STATUS_OK);
                    } else if is_playing {
                        badge_pill(
                            ui,
                            if is_looping { "По кругу" } else { "Прослушивание" },
                            ACCENT,
                        );
                    }
                });
            }

            ui.label(
                egui::RichText::new(
                    "Запишите от 1 до 5 коротких примеров вашей речи в разных ситуациях (обычная, быстрая, громкая, тихая) — программа сама проанализирует их все, подберёт и сохранит идеальные параметры для выбранной модели.",
                )
                .size(13.5)
                .color(TEXT_SECONDARY),
            );
            ui.add_space(12.0);

            // --- ШАГ 1: БАНК ТЕСТОВЫХ ЗАПИСЕЙ ---
            egui::Frame::none()
                .fill(BG_CARD_ELEVATED)
                .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                .rounding(Rounding::same(10.0))
                .inner_margin(egui::Margin::same(12.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(format!(
                                "Шаг 1. Банк ваших записей ({} / {})",
                                self.studio.takes.len(),
                                MAX_SAVED_TAKES
                            ))
                            .size(15.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                        );
                        ui.label(
                            egui::RichText::new("• Сохраняются на диске и переиспользуются для всех моделей")
                                .size(12.5)
                                .color(TEXT_MUTED),
                        );
                    });
                    ui.add_space(8.0);

                    // Быстрый выбор ситуации + кнопка записи
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Ситуация:");
                        for &preset in SITUATION_PRESETS {
                            let sel = self.studio.new_take_label == preset;
                            let btn = egui::Button::new(
                                egui::RichText::new(preset).size(13.0).color(if sel {
                                    Color32::from_rgb(10, 18, 28)
                                } else {
                                    TEXT_PRIMARY
                                }),
                            )
                            .fill(if sel { ACCENT } else { BG_INPUT })
                            .rounding(Rounding::same(8.0));
                            if ui.add_enabled(!is_recording, btn).clicked() {
                                self.studio.new_take_label = preset.to_string();
                            }
                        }
                    });

                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_sized(
                            [210.0, 32.0],
                            egui::TextEdit::singleline(&mut self.studio.new_take_label)
                                .hint_text("Название ситуации..."),
                        );
                        if is_recording {
                            let elapsed = self
                                .studio
                                .recorder
                                .as_ref()
                                .map(|r| r.elapsed_sec())
                                .unwrap_or(0.0);
                            let stop_btn = egui::Button::new(
                                egui::RichText::new(format!(
                                    "Остановить запись ({:.1} / {:.0} сек)",
                                    elapsed, MAX_RECORD_SECS
                                ))
                                .strong()
                                .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 78))
                            .stroke(Stroke::new(1.5_f32, STATUS_ERR))
                            .min_size(egui::vec2(250.0, 36.0));
                            if ui.add(stop_btn).clicked() {
                                want_stop_rec = true;
                            }
                        } else {
                            let can_rec =
                                !auto_running && self.studio.takes.len() < MAX_SAVED_TAKES;
                            let rec_btn = egui::Button::new(
                                egui::RichText::new("+ Записать пример (до 30 сек)")
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(ACCENT)
                            .min_size(egui::vec2(230.0, 36.0));
                            if ui.add_enabled(can_rec, rec_btn).clicked() {
                                want_start_rec = true;
                            }
                        }
                    });

                    // Живая полоса записи
                    if let Some(ref rec) = self.studio.recorder {
                        ui.add_space(8.0);
                        let frac = (rec.elapsed_sec() / MAX_RECORD_SECS).clamp(0.0, 1.0);
                        draw_waveform_preview(ui, ui.available_width(), 38.0, &[], None, Some(frac));
                        ui.add_space(4.0);
                        draw_level_bar(ui, ui.available_width(), 10.0, rec.level_db(), None, true);
                    }

                    // Список сохранённых записей
                    if !self.studio.takes.is_empty() {
                        ui.add_space(10.0);
                        let sel_tid = self
                            .selected_take()
                            .map(|t| t.id.clone())
                            .unwrap_or_default();

                        ui.horizontal_wrapped(|ui| {
                            for take in &mut self.studio.takes {
                                let is_cur = take.id == sel_tid;
                                egui::Frame::none()
                                    .fill(if is_cur {
                                        Color32::from_rgba_unmultiplied(56, 189, 248, 26)
                                    } else {
                                        BG_INPUT
                                    })
                                    .stroke(Stroke::new(
                                        if is_cur { 1.4_f32 } else { 1.0_f32 },
                                        if is_cur { ACCENT } else { BORDER_SUBTLE },
                                    ))
                                    .rounding(Rounding::same(10.0))
                                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.checkbox(&mut take.included, "")
                                                .on_hover_text("Учитывать в автонастройке");
                                            if ui
                                                .selectable_label(
                                                    is_cur,
                                                    egui::RichText::new(format!(
                                                        "{} ({:.1}с)",
                                                        take.label, take.duration_sec
                                                    ))
                                                    .size(13.5)
                                                    .strong(),
                                                )
                                                .on_hover_text("Выбрать для прослушивания")
                                                .clicked()
                                            {
                                                select_take_id = Some(take.id.clone());
                                            }
                                            if ui
                                                .small_button("×")
                                                .on_hover_text("Удалить запись")
                                                .clicked()
                                            {
                                                delete_take_id = Some(take.id.clone());
                                            }
                                        });
                                    });
                            }
                        });
                    }
                });

            ui.add_space(12.0);

            // --- ШАГ 2: ВЫБОР МОДЕЛИ И 1 КНОПКА ПОЛНОЙ АВТОНАСТРОЙКИ ---
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Шаг 2. Модель:")
                        .size(15.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                let sel_name = selected_voice
                    .as_ref()
                    .map(|v| v.name.clone())
                    .unwrap_or_else(|| "Выберите модель".to_string());
                let mut chosen = selected_vid.clone();
                egui::ComboBox::from_id_salt("studio_voice_combo")
                    .width(205.0)
                    .selected_text(sel_name)
                    .show_ui(ui, |ui| {
                        for v in &voices_copy {
                            ui.selectable_value(&mut chosen, v.id.clone(), &v.name);
                        }
                    });
                if chosen != selected_vid {
                    switch_studio_vid = Some(chosen);
                }

                ui.label("Характер:");
                egui::ComboBox::from_id_salt("studio_target_combo")
                    .width(205.0)
                    .selected_text(self.studio.auto_target.label())
                    .show_ui(ui, |ui| {
                        for t in [
                            AutoTuneTarget::Auto,
                            AutoTuneTarget::DeepMale,
                            AutoTuneTarget::MidMale,
                            AutoTuneTarget::FemaleHigh,
                            AutoTuneTarget::Cartoon,
                        ] {
                            ui.selectable_value(&mut self.studio.auto_target, t, t.label());
                        }
                    });

                let can_calibrate = !is_recording && !auto_running && included_count > 0;
                let auto_btn = egui::Button::new(
                    egui::RichText::new(if auto_running {
                        "Идёт автокалибровка..."
                    } else {
                        "Автоматически настроить модель"
                    })
                    .size(15.0)
                    .strong()
                    .color(Color32::from_rgb(10, 18, 28)),
                )
                .fill(STATUS_OK)
                .rounding(Rounding::same(10.0))
                .min_size(egui::vec2(265.0, 40.0));
                if ui.add_enabled(can_calibrate, auto_btn).clicked() {
                    want_auto_calibrate = true;
                }
            });

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    &mut self.studio.auto_save_on_complete,
                    "Автоматически сохранить идеальные настройки в модель",
                );
                ui.checkbox(
                    &mut self.studio.auto_preview_on_complete,
                    "Проиграть результат 1 раз и остановиться",
                );
            });

            // Прогресс-бар автокалибровки (0% -> 100%)
            if auto_running {
                ui.add_space(10.0);
                ui.add(
                    egui::ProgressBar::new(auto_progress)
                        .show_percentage()
                        .text(auto_stage_text),
                );
            }

            // Ясная карточка итогов после завершения автокалибровки!
            if let Some(score) = self.studio.last_quality_score {
                if !auto_running {
                    ui.add_space(10.0);
                    egui::Frame::none()
                        .fill(BG_CARD_ELEVATED)
                        .stroke(Stroke::new(1.5_f32, STATUS_OK))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::same(12.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(if self.studio.calibrated_and_saved {
                                        "Готово! Идеальные настройки найдены и уже сохранены в модель."
                                    } else {
                                        "Идеальные настройки подобраны!"
                                    })
                                    .size(15.0)
                                    .strong()
                                    .color(STATUS_OK),
                                );
                                badge_pill(
                                    ui,
                                    &format!("Оценка качества: {}/100", score),
                                    STATUS_OK,
                                );
                                badge_pill(
                                    ui,
                                    &format!("Записей: {}", self.studio.last_takes_used),
                                    ACCENT,
                                );
                            });
                            if !self.studio.last_summary.is_empty() {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(&self.studio.last_summary)
                                        .size(13.5)
                                        .color(TEXT_PRIMARY),
                                );
                            }
                            if !self.studio.calibrated_and_saved {
                                ui.add_space(6.0);
                                if ui
                                    .add(
                                        egui::Button::new(
                                            egui::RichText::new("Сохранить настройки в модель")
                                                .strong()
                                                .color(Color32::from_rgb(10, 18, 28)),
                                        )
                                        .fill(ACCENT),
                                    )
                                    .clicked()
                                {
                                    want_save_profile = true;
                                }
                            }
                        });
                }
            }

            // Волна выбранной записи + управление прослушиванием
            if has_takes && !is_recording {
                ui.add_space(10.0);
                if let Some(take) = self.selected_take() {
                    let ph = self
                        .studio
                        .player
                        .as_ref()
                        .map(|p| p.control().playhead_frac());
                    draw_waveform_preview(
                        ui,
                        ui.available_width(),
                        48.0,
                        &take.waveform_bars,
                        ph,
                        None,
                    );
                }
                if let Some(ref pl) = self.studio.player {
                    ui.add_space(4.0);
                    draw_level_bar(
                        ui,
                        ui.available_width(),
                        10.0,
                        pl.control().output_db(),
                        None,
                        true,
                    );
                }

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    if is_playing {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Остановить").strong().color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgba_unmultiplied(248, 113, 113, 56))
                                .stroke(Stroke::new(1.2_f32, STATUS_ERR))
                                .min_size(egui::vec2(140.0, 34.0)),
                            )
                            .clicked()
                        {
                            want_stop_play = true;
                        }
                    } else {
                        if ui
                            .add_enabled(
                                !auto_running,
                                egui::Button::new("Прослушать результат (1 раз)")
                                    .min_size(egui::vec2(215.0, 34.0)),
                            )
                            .clicked()
                        {
                            want_play_once = true;
                        }
                        if ui
                            .add_enabled(
                                !auto_running,
                                egui::Button::new("Слушать по кругу")
                                    .min_size(egui::vec2(150.0, 34.0)),
                            )
                            .clicked()
                        {
                            want_play_loop = true;
                        }
                    }

                    if let Some(ref pl) = self.studio.player {
                        let ctrl = pl.control();
                        let mut bypass = ctrl.bypass_ab.load(Ordering::Relaxed);
                        if ui
                            .add(
                                egui::Button::new(if bypass {
                                    "Сейчас: Оригинал (включить модель)"
                                } else {
                                    "Сейчас: Модель (сравнить с оригиналом)"
                                })
                                .min_size(egui::vec2(0.0, 34.0)),
                            )
                            .clicked()
                        {
                            bypass = !bypass;
                            ctrl.bypass_ab.store(bypass, Ordering::Relaxed);
                        }
                    }
                });

                // Необязательная ручная тонкая подстройка (свёрнута, чтобы не перегружать!)
                ui.add_space(8.0);
                egui::CollapsingHeader::new("Ручная тонкая подстройка (не обязательно — всё уже настроено автоматически)")
                    .default_open(false)
                    .show(ui, |ui| {
                        ui.add_space(8.0);
                        let mut sliders_changed = false;
                        egui::Grid::new("studio_live_sliders_grid")
                            .num_columns(2)
                            .spacing([18.0, 10.0])
                            .show(ui, |ui| {
                                if is_rvc {
                                    ui.label("Тон голоса (полутона):");
                                    sliders_changed |= ui
                                        .add(
                                            egui::Slider::new(
                                                &mut self.studio.pitch_semitones,
                                                -12..=12,
                                            )
                                            .suffix(" полут."),
                                        )
                                        .changed();
                                    ui.end_row();

                                    ui.label(if self.configs.app.expert_mode { "Похожесть тембра (index):" } else { "Похожесть тембра:" });
                                    let mut idx_pct = (self.studio.index_rate * 100.0).round() as i32;
                                    if ui
                                        .add(egui::Slider::new(&mut idx_pct, 0..=100).suffix("%"))
                                        .changed()
                                    {
                                        self.studio.index_rate = idx_pct as f32 / 100.0;
                                        sliders_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("Чёткость дикции (защита согласных):");
                                    sliders_changed |= ui
                                        .add(
                                            egui::Slider::new(&mut self.studio.protect, 0.0..=0.5)
                                                .fixed_decimals(2),
                                        )
                                        .changed();
                                    ui.end_row();

                                    ui.label(if self.configs.app.expert_mode { "Сохранение динамики (RMS mix):" } else { "Естественность громкости:" });
                                    let mut rms_pct =
                                        (self.studio.rms_mix_rate * 100.0).round() as i32;
                                    if ui
                                        .add(egui::Slider::new(&mut rms_pct, 0..=100).suffix("%"))
                                        .changed()
                                    {
                                        self.studio.rms_mix_rate = rms_pct as f32 / 100.0;
                                        sliders_changed = true;
                                    }
                                    ui.end_row();
                                }

                                ui.label("Громкость голоса:");
                                sliders_changed |= ui
                                    .add(
                                        egui::Slider::new(&mut self.studio.gain_db, -12.0..=12.0)
                                            .suffix(" дБ")
                                            .fixed_decimals(1),
                                    )
                                    .changed();
                                ui.end_row();

                                ui.label("Убрать фоновый шум:");
                                ui.horizontal_wrapped(|ui| {
                                    sliders_changed |= ui
                                        .checkbox(&mut self.studio.gate_enabled, "Вкл.")
                                        .changed();
                                    if self.studio.gate_enabled {
                                        sliders_changed |= ui
                                            .add(
                                                egui::Slider::new(
                                                    &mut self.studio.gate_threshold_db,
                                                    -55.0..=-15.0,
                                                )
                                                .suffix(" дБ")
                                                .fixed_decimals(0),
                                            )
                                            .changed();
                                    }
                                });
                                ui.end_row();
                            });

                        if sliders_changed {
                            self.studio.calibrated_and_saved = false;
                            if let Some(ref pl) = self.studio.player {
                                let c = pl.control();
                                c.rvc.set_pitch_semitones(self.studio.pitch_semitones);
                                c.rvc.set_index_rate(self.studio.index_rate);
                                c.rvc.set_protect(self.studio.protect);
                                c.rvc.set_rms_mix_rate(self.studio.rms_mix_rate);
                                c.set_gain_db(self.studio.gain_db);
                                c.gate_enabled
                                    .store(self.studio.gate_enabled, Ordering::Relaxed);
                                c.set_gate_threshold_db(self.studio.gate_threshold_db);
                            }
                        }

                        ui.add_space(10.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Сохранить ручные изменения в модель")
                                        .strong()
                                        .color(Color32::from_rgb(10, 18, 28)),
                                )
                                .fill(ACCENT)
                                .min_size(egui::vec2(250.0, 36.0)),
                            )
                            .clicked()
                        {
                            want_save_profile = true;
                        }
                    });
            }
        });

        if let Some(vid) = switch_studio_vid {
            self.load_voice_into_studio(&vid);
        }
        if let Some(tid) = select_take_id {
            self.studio.selected_take_id = Some(tid);
            if is_playing {
                self.start_studio_playback(is_looping);
            }
        }
        if let Some(tid) = delete_take_id {
            self.delete_studio_take(&tid);
        }
        if want_start_rec {
            self.start_studio_recording();
        }
        if want_stop_rec {
            self.finish_studio_recording();
        }
        if want_auto_calibrate {
            self.trigger_studio_auto_calibrate();
        }
        if want_play_once {
            self.start_studio_playback(false);
        }
        if want_play_loop {
            self.start_studio_playback(true);
        }
        if want_stop_play {
            if let Some(mut pl) = self.studio.player.take() {
                pl.stop();
            }
        }
        if want_save_profile {
            self.apply_studio_settings_to_profile(false);
            self.studio.calibrated_and_saved = true;
        }
        if want_close_studio {
            self.stop_studio_audio();
            self.studio.open = false;
            self.restore_live_mod_after_studio();
        }
    }

    // =========================================================================
    // ОТЛАДКА И ЖУРНАЛ ОШИБОК В НАСТРОЙКАХ
    // =========================================================================
    fn render_settings_debug_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (err_cnt, warn_cnt) = vc_core::error_and_warn_counts();
        let flight_secs = vc_core::flight_sample_count();

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Диагностика и журнал работы (последние 5 минут)")
                        .size(16.5)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                if err_cnt > 0 {
                    badge_pill(ui, &format!("Ошибок: {}", err_cnt), STATUS_ERR);
                } else if warn_cnt > 0 {
                    badge_pill(ui, &format!("Предупреждений: {}", warn_cnt), STATUS_WARN);
                } else {
                    badge_pill(ui, "Ошибок нет", STATUS_OK);
                }
                badge_pill(
                    ui,
                    &format!("Записано: {} / {} сек", flight_secs, vc_core::MAX_FLIGHT_SECONDS),
                    ACCENT,
                );
            });

            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "Полный отчёт включает в себя сразу всё: журнал событий и ошибок, настройки и посекундную работу звука за последние 5 минут (старые записи перезаписываются без нагрузки на ПК).",
                )
                .size(13.0)
                .color(TEXT_SECONDARY),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add(
                        egui::Button::new(
                            egui::RichText::new("Скачать полный отчёт (5 мин + события)...")
                                .strong()
                                .color(Color32::from_rgb(10, 18, 28)),
                        )
                        .fill(ACCENT)
                        .rounding(Rounding::same(9.0))
                        .min_size(egui::vec2(290.0, 34.0)),
                    )
                    .clicked()
                {
                    if let Some(path) = rfd::FileDialog::new()
                        .set_file_name("voicechange_5min_trace.txt")
                        .add_filter("Текстовый файл", &["txt", "log"])
                        .save_file()
                    {
                        let summary = self.build_diag_summary();
                        let report = vc_core::format_flight_recorder_report(&summary);
                        match std::fs::write(&path, report) {
                            Ok(_) => self.notify("Подробный отчёт за 5 минут сохранён!", STATUS_OK),
                            Err(e) => {
                                vc_core::log_error("diag", "Не удалось сохранить 5-мин отчёт", Some(e.to_string()));
                                self.notify("Не удалось сохранить файл отчёта.", STATUS_ERR);
                            }
                        }
                    }
                }
                if ui
                    .add(
                        egui::Button::new("Копировать отчёт (5 мин)")
                            .min_size(egui::vec2(175.0, 34.0)),
                    )
                    .clicked()
                {
                    let summary = self.build_diag_summary();
                    let report = vc_core::format_flight_recorder_report(&summary);
                    ctx.copy_text(report);
                    self.notify("Подробный отчёт за 5 минут скопирован в буфер обмена.", STATUS_OK);
                }
            });

            ui.add_space(8.0);
            egui::CollapsingHeader::new("Открыть журнал событий и очистку")
                .default_open(err_cnt > 0)
                .show(ui, |ui| {
                    ui.add_space(8.0);

                    // Фильтры + кнопки очистки
                    ui.horizontal_wrapped(|ui| {
                        for (flt, lbl) in [
                            (DebugFilter::All, "Все события"),
                            (DebugFilter::WarningsAndErrors, "Предупреждения и ошибки"),
                            (DebugFilter::ErrorsOnly, "Только ошибки"),
                        ] {
                            let sel = self.debug_filter == flt;
                            let btn = egui::Button::new(
                                egui::RichText::new(lbl).color(if sel {
                                    Color32::from_rgb(10, 18, 28)
                                } else {
                                    TEXT_PRIMARY
                                }),
                            )
                            .fill(if sel { ACCENT } else { BG_CARD_ELEVATED });
                            if ui.add(btn).clicked() {
                                self.debug_filter = flt;
                            }
                        }
                        if ui.button("Сохранить события в файл...").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_file_name("voicechange_events_report.txt")
                                .add_filter("Текстовый файл", &["txt", "log"])
                                .save_file()
                            {
                                let summary = self.build_diag_summary();
                                let report = vc_core::format_diagnostic_report(&summary);
                                match std::fs::write(&path, report) {
                                    Ok(_) => self.notify("Отчёт с событиями сохранён!", STATUS_OK),
                                    Err(e) => {
                                        vc_core::log_error("diag", "Не удалось сохранить отчёт с событиями", Some(e.to_string()));
                                        self.notify("Не удалось сохранить файл отчёта.", STATUS_ERR);
                                    }
                                }
                            }
                        }
                        if ui.button("Копировать события").clicked() {
                            let summary = self.build_diag_summary();
                            let report = vc_core::format_diagnostic_report(&summary);
                            ctx.copy_text(report);
                            self.notify("Отчёт с событиями скопирован в буфер обмена.", STATUS_OK);
                        }
                        if ui.button("Очистить").clicked() {
                            vc_core::clear_logs();
                            vc_core::clear_flight_recorder();
                        }
                    });

                    if let Some(p) = vc_core::log_file_path() {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!("Файл журнала: {}", p.display()))
                                .size(12.0)
                                .monospace()
                                .color(TEXT_MUTED),
                        );
                    }
                    if let Some(fp) = vc_core::flight_recorder_file_path() {
                        ui.label(
                            egui::RichText::new(format!("Файл диагностики (5 мин): {}", fp.display()))
                                .size(12.0)
                                .monospace()
                                .color(TEXT_MUTED),
                        );
                    }

                    ui.add_space(8.0);
                    let entries: Vec<_> = vc_core::recent_logs()
                        .into_iter()
                        .filter(|e| match self.debug_filter {
                            DebugFilter::All => true,
                            DebugFilter::WarningsAndErrors => {
                                matches!(e.level, vc_core::LogLevel::Warn | vc_core::LogLevel::Error)
                            }
                            DebugFilter::ErrorsOnly => e.level == vc_core::LogLevel::Error,
                        })
                        .collect();

                    egui::Frame::none()
                        .fill(BG_INPUT)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::same(10.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if entries.is_empty() {
                                ui.label(
                                    egui::RichText::new("Записей по выбранному фильтру нет.")
                                        .size(13.5)
                                        .color(TEXT_MUTED),
                                );
                            } else {
                                egui::ScrollArea::vertical()
                                    .id_salt("debug_logs_scroll")
                                    .max_height(210.0)
                                    .stick_to_bottom(true)
                                    .show(ui, |ui| {
                                        for e in &entries {
                                            let col = match e.level {
                                                vc_core::LogLevel::Error => STATUS_ERR,
                                                vc_core::LogLevel::Warn => STATUS_WARN,
                                                vc_core::LogLevel::Info => TEXT_SECONDARY,
                                            };
                                            ui.horizontal_wrapped(|ui| {
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "[{}][{}][{}]",
                                                        e.timestamp,
                                                        e.level.tag(),
                                                        e.module
                                                    ))
                                                    .size(12.0)
                                                    .monospace()
                                                    .color(col),
                                                );
                                                ui.label(
                                                    egui::RichText::new(&e.message)
                                                        .size(13.0)
                                                        .color(TEXT_PRIMARY),
                                                );
                                            });
                                            if let Some(ref det) = e.details {
                                                ui.label(
                                                    egui::RichText::new(format!("    {}", det))
                                                        .size(12.0)
                                                        .monospace()
                                                        .color(TEXT_MUTED),
                                                );
                                            }
                                        }
                                    });
                            }
                        });

                });
        });
    }

    fn build_diag_summary(&self) -> String {
        let stats = self.factory.live_stats();
        let meters = self.meters.snapshot();
        let last_err = self
            .meters
            .last_error()
            .unwrap_or_else(|| "none".to_string());
        format!(
            "AudioEngine='Direct WASAPI + VB-Cable' (connected={}, vbcable={}, watchdog_pid={:?}, last_err='{}')\nMic='{}' | Gate(on={}, thr={:.1}dB, hold={:.0}ms, rel={:.0}ms)\nActiveSlot={} ({}), Template='{}', RVC_Backends='{}'\nConfig: block={}ms extra_ctx={}ms rmvpe={} fp16={} threads={} nprobe={}\nPipeline: S1={:.1}ms S2={:.1}ms E2E={:.1}ms FIFO={:.0}/{:.0}ms pipe_RTF={:.2} underruns={}\nAudioIO: packets={} sr={}Hz ch={} pad={:.1}ms drift_trims={} glitches={}",
            meters.wasapi_connected,
            self.cable_endpoints.is_some(),
            self.watchdog_pid,
            last_err,
            self.current_physical_mic_name(),
            self.configs.app.noise_gate.enabled,
            self.configs.app.noise_gate.threshold_db,
            self.configs.app.noise_gate.hold_ms,
            self.configs.app.noise_gate.release_ms,
            self.snapshot.active_slot,
            self.active_voice_name(),
            self.snapshot.template_name,
            self.factory.backend_summary(),
            self.configs.app.rvc.block_ms,
            self.configs.app.rvc.extra_context_ms,
            self.configs.app.rvc.use_rmvpe,
            self.configs.app.rvc.use_fp16,
            self.configs.app.rvc.cpu_threads,
            self.configs.app.rvc.index_nprobe,
            stats.stage1_ms,
            stats.stage2_ms,
            stats.e2e_ms,
            stats.fifo_ms,
            stats.target_fifo_ms,
            stats.pipe_rtf,
            stats.underruns,
            meters.packets,
            meters.sample_rate,
            meters.channels,
            meters.render_pad_ms,
            meters.drift_trims,
            meters.glitches
        )
    }

    // =========================================================================
    // ЭКРАН: «ДОПОЛНЕНИЯ» (Простой режим для всех + технические детали для опытных)
    // =========================================================================
    fn render_tab_addons(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let expert = self.configs.app.expert_mode;
        let job_snap = self.addon_job.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let cat_snap = self.catalog_state.lock().unwrap_or_else(|e| e.into_inner()).clone();

        let mut want_refresh_catalog = false;
        let mut want_install_voice: Option<crate::addons::CatalogVoiceItem> = None;
        let mut want_activate_voice_id: Option<String> = None;
        let mut want_edit_voice_id: Option<String> = None;
        let mut want_remove_voice_id: Option<String> = None;
        let mut want_install_converter = false;
        let mut want_uninstall_converter = false;
        let mut want_open_converter = false;
        let mut want_install_base = false;
        let mut want_restart_app = false;

        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Дополнения")
                    .size(21.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            badge_pill(
                ui,
                if cat_snap.loading {
                    "Обновление..."
                } else if cat_snap.loaded_from_remote {
                    "Каталог обновлён"
                } else if cat_snap.catalog.is_some() {
                    "Встроенный каталог"
                } else {
                    "Нет связи"
                },
                if cat_snap.loaded_from_remote {
                    STATUS_OK
                } else if cat_snap.catalog.is_some() {
                    ACCENT
                } else {
                    STATUS_WARN
                },
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !cat_snap.loading,
                        egui::Button::new("Обновить каталог").min_size(egui::vec2(142.0, 34.0)),
                    )
                    .clicked()
                {
                    want_refresh_catalog = true;
                }
                if ui
                    .add(egui::Button::new("Страница проекта").min_size(egui::vec2(138.0, 34.0)))
                    .clicked()
                {
                    let url = cat_snap
                        .catalog
                        .as_ref()
                        .map(|c| c.repo_url.as_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or(PROJECT_GITHUB_URL);
                    open_url_in_browser(url);
                }
            });
        });
        ui.label(
            egui::RichText::new(
                "По умолчанию доступны встроенные эффекты. Здесь можно скачать дополнительные реалистичные голоса, установить движок или подключить конвертер готовых моделей.",
            )
            .size(13.5)
            .color(TEXT_SECONDARY),
        );
        ui.add_space(12.0);

        // Активная фоновая задача (прогресс + журнал в опытном режиме или при ошибке)
        if job_snap.running || job_snap.finished_ok.is_some() {
            let border = if job_snap.running {
                ACCENT
            } else if job_snap.finished_ok == Some(true) {
                STATUS_OK
            } else {
                STATUS_ERR
            };
            accent_card_frame(border, true).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    if job_snap.running {
                        ui.spinner();
                    }
                    ui.label(
                        egui::RichText::new(&job_snap.title)
                            .size(15.5)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    if job_snap.restart_hint
                        && !job_snap.running
                        && ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Перезапустить сейчас")
                                        .strong()
                                        .color(Color32::from_rgb(15, 20, 30)),
                                )
                                .fill(STATUS_WARN),
                            )
                            .clicked()
                    {
                        want_restart_app = true;
                    }
                });
                ui.label(
                    egui::RichText::new(&job_snap.progress_text)
                        .size(13.5)
                        .color(if job_snap.finished_ok == Some(false) {
                            STATUS_ERR
                        } else {
                            TEXT_SECONDARY
                        }),
                );
                if job_snap.running || job_snap.progress.is_some() {
                    ui.add_space(6.0);
                    let p = job_snap.progress.unwrap_or(0.0).clamp(0.0, 1.0);
                    ui.add(
                        egui::ProgressBar::new(p)
                            .show_percentage()
                            .animate(job_snap.running),
                    );
                }
                if (expert || job_snap.finished_ok == Some(false)) && !job_snap.logs.is_empty() {
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new("Подробности установки")
                        .default_open(job_snap.finished_ok == Some(false))
                        .show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .id_salt("addon_job_logs_scroll")
                                .max_height(130.0)
                                .stick_to_bottom(true)
                                .show(ui, |ui| {
                                    for line in &job_snap.logs {
                                        ui.label(
                                            egui::RichText::new(line)
                                                .size(12.0)
                                                .monospace()
                                                .color(TEXT_MUTED),
                                        );
                                    }
                                });
                        });
                }
            });
            ui.add_space(12.0);
        }

        // --- 1. КАТАЛОГ ГОТОВЫХ ГОЛОСОВ ---
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Готовые голоса от разработчика")
                        .size(17.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                if cat_snap.loading {
                    ui.spinner();
                }
            });
            if let Some(ref err) = cat_snap.error {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(err).size(12.5).color(STATUS_WARN));
            }
            ui.add_space(10.0);

            if let Some(ref cat) = cat_snap.catalog {
                if cat.voices.is_empty() {
                    ui.label(
                        egui::RichText::new("В каталоге пока нет опубликованных голосов.")
                            .color(TEXT_MUTED),
                    );
                } else {
                    for item in &cat.voices {
                        let installed = self.configs.voices.iter().any(|v| v.id == item.id);
                        let is_active_now = self.active_voice_id().as_deref() == Some(item.id.as_str());
                        egui::Frame::none()
                            .fill(BG_CARD_ELEVATED)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if is_active_now {
                                    ACCENT
                                } else if installed {
                                    STATUS_OK
                                } else {
                                    BORDER_SUBTLE
                                },
                            ))
                            .rounding(Rounding::same(11.0))
                            .inner_margin(egui::Margin::same(14.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal_wrapped(|ui| {
                                    ui.vertical(|ui| {
                                        ui.set_max_width((ui.available_width() - 250.0).max(200.0));
                                        ui.horizontal_wrapped(|ui| {
                                            ui.label(
                                                egui::RichText::new(&item.name)
                                                    .size(16.0)
                                                    .strong()
                                                    .color(TEXT_PRIMARY),
                                            );
                                            if is_active_now {
                                                badge_pill(ui, "Сейчас активен", ACCENT);
                                            } else if installed {
                                                badge_pill(ui, "Установлен", STATUS_OK);
                                            }
                                            if item.size_mb > 0.5 {
                                                badge_pill(
                                                    ui,
                                                    &format!("{:.0} МБ", item.size_mb),
                                                    TEXT_SECONDARY,
                                                );
                                            }
                                        });
                                        if !item.description.is_empty() {
                                            ui.add_space(3.0);
                                            ui.label(
                                                egui::RichText::new(&item.description)
                                                    .size(13.5)
                                                    .color(TEXT_SECONDARY),
                                            );
                                        }
                                        if installed {
                                            let base_ready = self.base_models_present.0 && self.base_models_present.1;
                                            ui.add_space(3.0);
                                            ui.label(
                                                egui::RichText::new(if base_ready {
                                                    "Готов к работе: включите сразу кнопкой справа или перетащите в свой набор во вкладке «Голоса»."
                                                } else {
                                                    "Голос скачан, но для его работы установите «Движок реалистичных голосов» ниже."
                                                })
                                                .size(12.5)
                                                .color(if base_ready { STATUS_OK } else { STATUS_WARN }),
                                            );
                                        }
                                        if expert {
                                            let mut tech = Vec::new();
                                            if !item.tech_details.is_empty() {
                                                tech.push(item.tech_details.clone());
                                            }
                                            if !item.author.is_empty() {
                                                tech.push(format!("Автор: {}", item.author));
                                            }
                                            if !item.tags.is_empty() {
                                                tech.push(format!("#{}", item.tags.join(" #")));
                                            }
                                            if !tech.is_empty() {
                                                ui.add_space(3.0);
                                                ui.label(
                                                    egui::RichText::new(tech.join("  •  "))
                                                        .size(12.0)
                                                        .monospace()
                                                        .color(TEXT_MUTED),
                                                );
                                            }
                                        }
                                    });

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if installed {
                                                if ui
                                                    .add_enabled(
                                                        !job_snap.running,
                                                        egui::Button::new(
                                                            egui::RichText::new("Удалить")
                                                                .color(STATUS_ERR),
                                                        )
                                                        .fill(Color32::from_rgba_unmultiplied(
                                                            248, 113, 113, 20,
                                                        ))
                                                        .stroke(Stroke::new(1.0_f32, STATUS_ERR))
                                                        .min_size(egui::vec2(92.0, 34.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    want_remove_voice_id = Some(item.id.clone());
                                                }
                                                if ui
                                                    .add(
                                                        egui::Button::new("Настроить")
                                                            .min_size(egui::vec2(102.0, 34.0)),
                                                    )
                                                    .clicked()
                                                {
                                                    want_edit_voice_id = Some(item.id.clone());
                                                }
                                                if !is_active_now
                                                    && ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("Включить")
                                                                    .strong()
                                                                    .color(Color32::from_rgb(10, 18, 28)),
                                                            )
                                                            .fill(ACCENT)
                                                            .min_size(egui::vec2(105.0, 34.0)),
                                                        )
                                                        .clicked()
                                                {
                                                    want_activate_voice_id = Some(item.id.clone());
                                                }
                                            } else if ui
                                                .add_enabled(
                                                    !job_snap.running,
                                                    egui::Button::new(
                                                        egui::RichText::new("Скачать и установить")
                                                            .strong()
                                                            .color(Color32::from_rgb(10, 18, 28)),
                                                    )
                                                    .fill(ACCENT)
                                                    .rounding(Rounding::same(9.0))
                                                    .min_size(egui::vec2(185.0, 36.0)),
                                                )
                                                .clicked()
                                            {
                                                want_install_voice = Some(item.clone());
                                            }
                                        },
                                    );
                                });
                            });
                        ui.add_space(8.0);
                    }
                }
            } else if !cat_snap.loading && cat_snap.error.is_none() {
                ui.label(
                    egui::RichText::new(
                        "Нажмите «Обновить каталог», чтобы загрузить список доступных голосов.",
                    )
                    .color(TEXT_MUTED),
                );
            }
        });

        ui.add_space(12.0);

        // --- 2. ОПЦИОНАЛЬНЫЙ МОДУЛЬ: КОНВЕРТЕР СВОИХ ГОЛОСОВ ---
        self.converter_addon_status.python_available = self.python_available.load(Ordering::Relaxed);
        let conv_ready = self.converter_addon_status.is_ready();
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(if expert {
                        "Модуль: Конвертер моделей RVC (.pth -> .onnx)"
                    } else {
                        "Конвертер готовых моделей голосов"
                    })
                    .size(16.5)
                    .strong()
                    .color(TEXT_PRIMARY),
                );
                badge_pill(
                    ui,
                    if conv_ready {
                        "Установлен"
                    } else {
                        "По желанию"
                    },
                    if conv_ready { STATUS_OK } else { TEXT_MUTED },
                );
            });
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(if conv_ready {
                    "Модуль установлен и готов. Нажмите «Подключить модель голоса» ниже (или перейдите во вкладку «Голоса» → «+ Добавить голос»), чтобы выбрать скачанную готовую модель голоса (.pth) и подготовить её для программы."
                } else {
                    "Позволяет подключать готовые обученные голосовые модели (нейросети голосов в формате .pth из тематических сообществ) и переводить их в формат программы. Обычные аудиозаписи речи (MP3/WAV) для этого не подходят — нужна именно готовая обученная модель. Занимает около 2.5 ГБ на диске."
                })
                .size(13.5)
                .color(TEXT_SECONDARY),
            );
            if expert {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Технически: переводит модели RVC v2 (.pth + .index) в локальный формат .onnx + .vcidx. Ставится в изолированный tools/rvc-converter/venv (требуется Python 3.10–3.12, системный Python не изменяется).",
                    )
                    .size(12.5)
                    .monospace()
                    .color(TEXT_MUTED),
                );
            }
            if !conv_ready && !self.converter_addon_status.python_available {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Для работы этого дополнения на компьютере нужен Python 3 (можно бесплатно скачать на python.org).",
                    )
                    .size(12.5)
                    .color(STATUS_WARN),
                );
            }
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if conv_ready {
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Подключить модель голоса")
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(ACCENT)
                            .min_size(egui::vec2(205.0, 36.0)),
                        )
                        .clicked()
                    {
                        want_open_converter = true;
                    }
                    if ui
                        .add_enabled(
                            !job_snap.running,
                            egui::Button::new(
                                egui::RichText::new("Удалить дополнение (освободить ~2.5 ГБ)")
                                    .color(STATUS_ERR),
                            )
                            .stroke(Stroke::new(1.0_f32, STATUS_ERR))
                            .min_size(egui::vec2(280.0, 36.0)),
                        )
                        .clicked()
                    {
                        want_uninstall_converter = true;
                    }
                } else if ui
                    .add_enabled(
                        !job_snap.running,
                        egui::Button::new(
                            egui::RichText::new("Установить дополнение")
                                .strong()
                                .color(Color32::from_rgb(10, 18, 28)),
                        )
                        .fill(ACCENT)
                        .min_size(egui::vec2(215.0, 36.0)),
                    )
                    .clicked()
                {
                    want_install_converter = true;
                }
            });
        });

        ui.add_space(12.0);

        // --- 3. ДВИЖОК РЕАЛИСТИЧНЫХ ГОЛОСОВ (БАЗОВЫЕ МОДЕЛИ) ---
        let (has_vec, has_rmvpe) = self.base_models_present;
        let base_ok = has_vec && has_rmvpe;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(if expert {
                        "Базовые нейросети RVC (ContentVec + RMVPE)"
                    } else {
                        "Движок реалистичных голосов"
                    })
                    .size(16.0)
                    .strong()
                    .color(TEXT_PRIMARY),
                );
                badge_pill(
                    ui,
                    if base_ok {
                        "Установлен"
                    } else {
                        "Требуется для реалистичных голосов"
                    },
                    if base_ok { STATUS_OK } else { STATUS_WARN },
                );
            });
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new(if base_ok {
                    "Основной модуль обработки речи установлен — все скачанные голоса будут работать сразу."
                } else {
                    "Необходим для работы скачанных реалистичных голосов. Устанавливается один раз (~530 МБ)."
                })
                .size(13.5)
                .color(TEXT_SECONDARY),
            );
            if expert {
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(format!(
                        "models/base/vec-768-layer-12.onnx: {}  •  models/base/rmvpe.onnx: {}",
                        if has_vec { "OK" } else { "нет" },
                        if has_rmvpe { "OK" } else { "нет" }
                    ))
                    .size(12.5)
                    .monospace()
                    .color(TEXT_MUTED),
                );
            }
            if !base_ok {
                ui.add_space(10.0);
                if ui
                    .add_enabled(
                        !job_snap.running,
                        egui::Button::new(
                            egui::RichText::new("Установить движок")
                                .strong()
                                .color(Color32::from_rgb(10, 18, 28)),
                        )
                        .fill(ACCENT)
                        .min_size(egui::vec2(215.0, 36.0)),
                    )
                    .clicked()
                {
                    want_install_base = true;
                }
            }
        });

        ui.add_space(12.0);

        // --- 4. СТОРОННИЕ КОМПОНЕНТЫ И ЛИЦЕНЗИИ (VB-AUDIO COMPLIANCE!) ---
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("О программе и сторонних компонентах")
                    .size(16.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(
                    "• VoIceChange Manager — бесплатная программа с открытым исходным кодом (автор: keksi4ek-nema).\n\
                     • VB-Audio Virtual Cable — независимый сторонний драйвер от VB-Audio Software (© Vincent Burel), распространяемый по модели Donationware (бесплатно для личного использования). Он не входит в состав VoIceChange.",
                )
                .size(13.0)
                .color(TEXT_SECONDARY),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Сайт VB-CABLE (vb-audio.com)").clicked() {
                    open_url_in_browser(VBCABLE_OFFICIAL_URL);
                }
                if ui.button("Лицензия и донат VB-Audio").clicked() {
                    open_url_in_browser(VBCABLE_LICENSING_URL);
                }
            });
        });

        if want_refresh_catalog {
            // Единственный путь к сети для каталога — явное нажатие «Обновить каталог».
            spawn_fetch_catalog(
                self.store.root_dir().to_path_buf(),
                self.configs.app.catalog_url.clone(),
                Arc::clone(&self.catalog_state),
            );
        }
        if let Some(item) = want_install_voice {
            self.addon_job_handled = false;
            spawn_install_catalog_voice(
                self.store.root_dir().to_path_buf(),
                item,
                Arc::clone(&self.addon_job),
            );
        }
        if let Some(vid) = want_activate_voice_id {
            self.select_voice_by_id(&vid, true);
        }
        if let Some(vid) = want_edit_voice_id {
            self.editing_voice_id = Some(vid);
            self.tab = ActiveTab::Voices;
        }
        if let Some(vid) = want_remove_voice_id {
            let voice_dir = self.store.root_dir().join("models").join("voices").join(&vid);
            let _ = std::fs::remove_dir_all(&voice_dir);
            self.configs.voices.retain(|v| v.id != vid);
            if self.editing_voice_id.as_deref() == Some(vid.as_str()) {
                self.editing_voice_id = None;
            }
            if self.studio.voice_id.as_deref() == Some(vid.as_str()) {
                if let Some(mut pl) = self.studio.player.take() {
                    pl.stop();
                }
                self.studio.voice_id = self.configs.voices.first().map(|v| v.id.clone());
            }
            for tpl in &mut self.configs.templates {
                for slot in &mut tpl.slots {
                    if slot.as_deref() == Some(vid.as_str()) {
                        *slot = None;
                    }
                }
            }
            self.save_voices_logged();
            self.save_templates_logged();
            let active_tpl = self.configs.active_template();
            self.enqueue_apply_template(
                active_tpl,
                "Обновляется активный набор...",
                Some(("Голос удалён.".to_string(), STATUS_WARN)),
            );
        }
        if want_install_converter {
            let (zip_url, zip_sha) = match cat_snap
                .catalog
                .as_ref()
                .and_then(|c| {
                    c.converter_zip_url
                        .as_ref()
                        .map(|u| (u.clone(), c.converter_zip_sha256.clone()))
                }) {
                Some((u, s)) => (Some(u), s),
                None => (
                    Some(DEFAULT_CONVERTER_ZIP_URL.to_string()),
                    Some(DEFAULT_CONVERTER_ZIP_SHA256.to_string()),
                ),
            };
            self.addon_job_handled = false;
            spawn_install_converter_addon(
                self.store.root_dir().to_path_buf(),
                zip_url,
                zip_sha,
                Arc::clone(&self.addon_job),
            );
        }
        if want_uninstall_converter {
            match uninstall_converter_venv(self.store.root_dir()) {
                Ok(()) => {
                    self.converter_addon_status = check_converter_status(
                        self.store.root_dir(),
                        self.python_available.load(Ordering::Relaxed),
                    );
                    self.notify("Дополнение удалено, место на диске освобождено.", STATUS_OK);
                }
                Err(e) => self.notify(e, STATUS_ERR),
            }
        }
        if want_open_converter {
            self.tab = ActiveTab::Voices;
            self.import_form.open = true;
            self.import_form.mode = ImportMode::ConvertPth;
        }
        if want_install_base {
            let models = cat_snap
                .catalog
                .map(|c| c.base_models)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(default_base_models);
            self.addon_job_handled = false;
            spawn_install_base_models(
                self.store.root_dir().to_path_buf(),
                models,
                Arc::clone(&self.addon_job),
            );
        }
        if want_restart_app {
            self.restart_app(&ctx);
        }
    }

    // =========================================================================
    // ЭКРАН 3: «НАСТРОЙКИ» (2 колонки на широком экране, 1 на узком + кнопка перезапуска)
    // =========================================================================
    fn render_restart_notice(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.rvc_restart_needed() {
            return;
        }
        ui.add_space(8.0);
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(251, 191, 36, 22))
            .stroke(Stroke::new(1.1_f32, STATUS_WARN))
            .rounding(Rounding::same(10.0))
            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("Чтобы новые настройки вступили в силу, перезапустите приложение.")
                            .size(13.5)
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(
                            egui::RichText::new("Перезапустить")
                                .size(13.5)
                                .strong()
                                .color(Color32::from_rgb(15, 20, 30)),
                        )
                        .fill(STATUS_WARN)
                        .rounding(Rounding::same(8.0))
                        .min_size(egui::vec2(132.0, 30.0));
                        if ui.add(btn).clicked() {
                            self.restart_app(ctx);
                        }
                    });
                });
            });
    }

    fn render_tab_settings(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.label(
            egui::RichText::new("Настройки")
                .size(21.0)
                .strong()
                .color(TEXT_PRIMARY),
        );
        ui.add_space(12.0);

        let avail_w = ui.available_width();
        let two_cols = avail_w >= 1040.0;

        if two_cols {
            let gap = 16.0_f32;
            let col_w = ((avail_w - gap) * 0.5).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    self.render_settings_audio_card(ui, &ctx);
                    ui.add_space(12.0);
                    self.render_settings_notifications_card(ui);
                });
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    self.render_settings_hotkeys_card(ui);
                    ui.add_space(12.0);
                    self.render_settings_expert_toggle_card(ui);
                });
            });
            ui.add_space(12.0);
            self.render_settings_debug_card(ui, &ctx);
        } else {
            self.render_settings_audio_card(ui, &ctx);
            ui.add_space(12.0);
            self.render_settings_notifications_card(ui);
            ui.add_space(12.0);
            self.render_settings_hotkeys_card(ui);
            ui.add_space(12.0);
            self.render_settings_expert_toggle_card(ui);
            ui.add_space(12.0);
            self.render_settings_debug_card(ui, &ctx);
        }
    }

    fn render_settings_audio_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let (lvl_db, stream_live) = self.current_mic_level();
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Микрофон и звук")
                    .size(16.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(10.0);

            let mics = self.physical_mics.clone();
            let mut cur_id = self
                .configs
                .app
                .selected_mic_id
                .clone()
                .or_else(|| mics.first().map(|m| m.id.clone()))
                .unwrap_or_default();
            let sel_name = mics
                .iter()
                .find(|m| m.id == cur_id)
                .map(|m| m.name.clone())
                .unwrap_or_else(|| "Не найден".to_string());

            let mut mic_changed = false;
            ui.horizontal_wrapped(|ui| {
                ui.label("Ваш микрофон:");
                egui::ComboBox::from_id_salt("settings_wasapi_mic_combo")
                    .width(250.0)
                    .selected_text(sel_name)
                    .show_ui(ui, |ui| {
                        for m in &mics {
                            if ui.selectable_value(&mut cur_id, m.id.clone(), &m.name).changed() {
                                mic_changed = true;
                            }
                        }
                    });
                if ui.button("Обновить").clicked() {
                    self.refresh_all_audio_devices();
                }
            });
            if mic_changed {
                self.configs.app.selected_mic_id = Some(cur_id);
                self.save_app_logged();
                self.activate_virtual_cable_routing(true);
            }

            ui.add_space(8.0);
            let vb_snap = self.vbcable_install.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let wasapi_ok = self.meters.snapshot().wasapi_connected;
            let mut click_auto_vb = false;
            let mut click_manual_vb = false;
            ui.horizontal_wrapped(|ui| {
                if self.cable_endpoints.is_some() {
                    badge_pill(
                        ui,
                        if wasapi_ok {
                            "Виртуальный микрофон: Работает"
                        } else {
                            "Виртуальный кабель: Подключение..."
                        },
                        if wasapi_ok { STATUS_OK } else { STATUS_WARN },
                    );

                } else if vb_snap.running {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new(&vb_snap.status_text)
                            .size(13.0)
                            .color(ACCENT),
                    );
                } else {
                    badge_pill(ui, "VB-Cable не установлен", STATUS_WARN);
                    if ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Скачать с vb-audio.com и установить")
                                    .strong()
                                    .color(Color32::from_rgb(10, 18, 28)),
                            )
                            .fill(ACCENT),
                        )
                        .clicked()
                    {
                        click_auto_vb = true;
                    }
                    if ui.button("Выбрать .zip / .exe...").clicked() {
                        click_manual_vb = true;
                    }
                    if ui.button("vb-audio.com").clicked() {
                        open_url_in_browser(VBCABLE_OFFICIAL_URL);
                    }
                }
            });
            if click_auto_vb {
                self.start_vbcable_auto_install();
            }
            if click_manual_vb {
                self.pick_and_install_vbcable_manual();
            }
            if !vb_snap.running && vb_snap.finished_ok == Some(false) && !vb_snap.status_text.is_empty() {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(&vb_snap.status_text)
                        .size(12.5)
                        .color(STATUS_ERR),
                );
            }
            if let Some(err) = self.meters.last_error() {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(err).size(12.5).color(STATUS_ERR));
            }

            ui.add_space(6.0);
            if ui
                .checkbox(
                    &mut self.configs.app.auto_switch_default_mic,
                    "Автоматически переключать микрофон Windows на виртуальный (и возвращать при выходе/сбое)",
                )
                .changed()
            {
                self.save_app_logged();
                if self.configs.app.auto_switch_default_mic {
                    self.activate_virtual_cable_routing(true);
                } else {
                    self.restore_real_mic_default(true);
                }
            }
            ui.label(
                egui::RichText::new(
                    "Совет: в играх, Discord и Telegram выберите микрофон «По умолчанию» (шумоподавление Krisp можно оставить включённым). При закрытии программы обычный микрофон возвращается сразу.",
                )
                .size(12.5)
                .color(TEXT_MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut self.configs.app.minimize_to_tray_on_close,
                        "При нажатии на крестик (×) сворачивать в фон вместо выхода",
                    )
                    .changed()
                {
                    self.save_app_logged();
                }
                if ui
                    .button("Вернуть обычный микрофон")
                    .on_hover_text("Принудительно вернуть ваш физический микрофон по умолчанию в Windows")
                    .clicked()
                {
                    self.restore_real_mic_default(true);
                    self.notify("Ваш обычный микрофон возвращён по умолчанию в Windows!", STATUS_OK);
                }
            });

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);

            let mut ng_changed = false;
            ng_changed |= ui
                .checkbox(
                    &mut self.configs.app.noise_gate.enabled,
                    "Убрать фоновый шум (вентилятор, музыка, клавиатура)",
                )
                .changed();

            if self.configs.app.noise_gate.enabled {
                ui.add_space(6.0);
                draw_level_bar(
                    ui,
                    ui.available_width(),
                    14.0,
                    lvl_db,
                    Some(self.configs.app.noise_gate.threshold_db),
                    stream_live,
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Сила подавления шума:");
                    ui.label(egui::RichText::new("Слабее").size(13.0).color(TEXT_MUTED));
                    let mut strength = (((self.configs.app.noise_gate.threshold_db + 55.0) / 40.0)
                        * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as i32;
                    if ui
                        .add(egui::Slider::new(&mut strength, 0..=100).suffix("%"))
                        .changed()
                    {
                        self.configs.app.noise_gate.threshold_db =
                            -55.0 + (strength as f32 / 100.0) * 40.0;
                        ng_changed = true;
                    }
                    ui.label(egui::RichText::new("Сильнее").size(13.0).color(TEXT_MUTED));
                });
            }

            if ng_changed {
                self.engine
                    .update_noise_gate(self.configs.app.noise_gate.clone());
                self.save_app_logged();
                self.snapshot = self.engine.snapshot();
                self.sync_tray(false, None);
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(10.0);

            ui.horizontal_wrapped(|ui| {
                ui.label("Скорость отклика голоса:");
                let mut changed_resp = false;
                for (ms, ctx_ms, label) in [
                    (80u32, 100u32, "Быстрый для игр (~240 мс)"),
                    (120u32, 120u32, "Сбалансировано (~310 мс) ★"),
                    (180u32, 160u32, "Макс. качество (~400 мс)"),
                ] {
                    let sel = self.configs.app.rvc.block_ms == ms && self.configs.app.rvc.use_rmvpe;
                    let btn = egui::Button::new(
                        egui::RichText::new(label).color(if sel {
                            Color32::from_rgb(10, 18, 28)
                        } else {
                            TEXT_PRIMARY
                        }),
                    )
                    .fill(if sel { ACCENT } else { BG_CARD_ELEVATED });
                    if ui.add(btn).clicked() && !sel {
                        self.configs.app.rvc.block_ms = ms;
                        self.configs.app.rvc.extra_context_ms = ctx_ms;
                        self.configs.app.rvc.use_rmvpe = true;
                        changed_resp = true;
                    }
                }
                if ui
                    .button("Сбросить к рекомендуемым")
                    .on_hover_text(if self.configs.app.expert_mode { "Вернуть оптимальные настройки качества и задержки (120 мс, RMVPE, FP16)" } else { "Вернуть оптимальные настройки качества и скорости отклика" })
                    .clicked()
                {
                    self.configs.app.rvc = RvcGlobalConfig::default();
                    changed_resp = true;
                    self.notify(
                        "Восстановлены рекомендуемые настройки — нажмите «Перезапустить» для применения.",
                        STATUS_OK,
                    );
                }
                if changed_resp {
                    self.save_app_logged();
                }
            });
            self.render_restart_notice(ui, ctx);
        });
    }

    fn render_settings_notifications_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Уведомления при смене голоса")
                    .size(16.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(10.0);

            let mut cue_changed = false;
            ui.horizontal_wrapped(|ui| {
                cue_changed |= ui
                    .checkbox(
                        &mut self.configs.app.audio_cue.enabled,
                        "Звук переключения в наушниках",
                    )
                    .changed();
                if self.configs.app.audio_cue.enabled {
                    let mut vol_pct = (self.configs.app.audio_cue.volume * 100.0).round() as i32;
                    if ui
                        .add(egui::Slider::new(&mut vol_pct, 5..=100).suffix("%"))
                        .changed()
                    {
                        self.configs.app.audio_cue.volume = vol_pct as f32 / 100.0;
                        cue_changed = true;
                    }
                    if ui.button("Проверить").clicked() {
                        self.tray_service.update_audio_cue(
                            true,
                            self.configs.app.audio_cue.volume,
                            Some(2),
                        );
                    }
                }
            });
            if cue_changed {
                self.save_app_logged();
                self.tray_service.update_audio_cue(
                    self.configs.app.audio_cue.enabled,
                    self.configs.app.audio_cue.volume,
                    None,
                );
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .checkbox(
                        &mut self.configs.app.hud_overlay,
                        "Маленькое уведомление в углу экрана (поверх игр)",
                    )
                    .changed()
                {
                    self.save_app_logged();
                    self.tray_service
                        .set_hud_enabled(self.configs.app.hud_overlay);
                }
                if ui.button("Показать пример").clicked() {
                    self.tray_service.test_hud(self.snapshot.clone());
                }
            });
        });
    }

    fn render_settings_hotkeys_card(&mut self, ui: &mut egui::Ui) {
        let statuses = self.tray_service.hotkey_statuses();
        let status_for = |key_id: &str| -> (bool, String) {
            statuses
                .iter()
                .find(|s| s.key_id == key_id)
                .map(|s| {
                    let friendly = match s.message.as_str() {
                        "Активен" => "Работает".to_string(),
                        "Не назначен" => "Не задано".to_string(),
                        other => other.to_string(),
                    };
                    (s.ok, friendly)
                })
                .unwrap_or((true, "—".to_string()))
        };

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Быстрые клавиши")
                    .size(16.5)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.label(
                egui::RichText::new("Работают поверх игр и даже когда окно свёрнуто в панель управления.")
                    .size(13.5)
                    .color(TEXT_SECONDARY),
            );
            ui.add_space(10.0);

            egui::Grid::new("simple_hotkeys_grid")
                .num_columns(3)
                .min_col_width(110.0)
                .spacing([12.0, 10.0])
                .show(ui, |ui| {
                    ui.label("Включить / следующий голос:");
                    ui.add_sized(
                        [180.0, 30.0],
                        egui::TextEdit::singleline(&mut self.configs.app.hotkeys.voice_mod_on),
                    );
                    let (ok, msg) = status_for("voice_mod_on");
                    badge_pill(ui, &msg, if ok { STATUS_OK } else { STATUS_ERR });
                    ui.end_row();

                    ui.label("Выключить (обычный голос):");
                    ui.add_sized(
                        [180.0, 30.0],
                        egui::TextEdit::singleline(&mut self.configs.app.hotkeys.voice_mod_off),
                    );
                    let (ok, msg) = status_for("voice_mod_off");
                    badge_pill(ui, &msg, if ok { STATUS_OK } else { STATUS_ERR });
                    ui.end_row();
                });

            ui.add_space(10.0);
            egui::CollapsingHeader::new("Отдельные клавиши для каждого голоса (не обязательно)")
                .default_open(false)
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    egui::Grid::new("direct_slot_hk_grid")
                        .num_columns(3)
                        .min_col_width(110.0)
                        .spacing([12.0, 8.0])
                        .show(ui, |ui| {
                            for (i, slot_hk) in
                                self.configs.app.hotkeys.direct_slots.iter_mut().enumerate()
                            {
                                let label = if i == 0 {
                                    "Обычный голос:".to_string()
                                } else {
                                    format!("Голос №{} в наборе:", i)
                                };
                                ui.label(label);
                                let mut val = slot_hk.clone().unwrap_or_default();
                                if ui
                                    .add_sized(
                                        [180.0, 28.0],
                                        egui::TextEdit::singleline(&mut val)
                                            .hint_text("Не задано"),
                                    )
                                    .changed()
                                {
                                    let t = val.trim();
                                    *slot_hk = if t.is_empty()
                                        || t.eq_ignore_ascii_case("none")
                                        || t == "-"
                                    {
                                        None
                                    } else {
                                        Some(val)
                                    };
                                }
                                let (ok, msg) = status_for(&format!("slot_{}", i + 1));
                                let col = if !ok {
                                    STATUS_ERR
                                } else if msg == "Не задано" {
                                    TEXT_MUTED
                                } else {
                                    STATUS_OK
                                };
                                badge_pill(ui, &msg, col);
                                ui.end_row();
                            }
                        });
                    ui.add_space(6.0);
                    if ui.button("Очистить отдельные клавиши").clicked() {
                        self.configs.app.hotkeys.direct_slots = [None, None, None, None, None];
                        self.save_app_logged();
                        self.tray_service
                            .reload_hotkeys(self.configs.app.hotkeys.clone());
                        self.notify("Отдельные клавиши очищены.", ACCENT);
                    }
                });

            ui.add_space(12.0);
            ui.horizontal_wrapped(|ui| {
                let save_hk = egui::Button::new(
                    egui::RichText::new("Сохранить клавиши")
                        .strong()
                        .color(Color32::from_rgb(10, 18, 28)),
                )
                .fill(ACCENT)
                .min_size(egui::vec2(170.0, 36.0));
                if ui.add(save_hk).clicked() {
                    self.save_app_logged();
                    self.tray_service
                        .reload_hotkeys(self.configs.app.hotkeys.clone());
                    self.notify("Быстрые клавиши сохранены!", STATUS_OK);
                }

                if ui.button("Повторить мастер настройки").clicked() {
                    self.onboarding_step = 1;
                    self.onboarding_open = true;
                }
            });
        });
    }

    fn render_settings_expert_toggle_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let left_w = (ui.available_width() - 168.0).max(150.0);
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_max_width(left_w);
                    ui.label(
                        egui::RichText::new("Режим для опытных пользователей")
                            .size(16.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.label(
                        egui::RichText::new(
                            "Открывает отдельную вкладку с телеметрией нейросети, потоками CPU, FP16, DirectML, шаблонами и диагностикой виртуального микрофона.",
                        )
                        .size(13.5)
                        .color(TEXT_SECONDARY),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let is_exp = self.configs.app.expert_mode;
                    let btn = egui::Button::new(
                        egui::RichText::new(if is_exp {
                            "Выключить"
                        } else {
                            "Включить режим"
                        })
                        .strong()
                        .color(if is_exp {
                            Color32::WHITE
                        } else {
                            Color32::from_rgb(10, 18, 28)
                        }),
                    )
                    .fill(if is_exp { BG_CARD_ELEVATED } else { ACCENT })
                    .min_size(egui::vec2(148.0, 38.0));
                    if ui.add(btn).clicked() {
                        let next = !is_exp;
                        self.set_expert_mode(next);
                        if next {
                            self.tab = ActiveTab::Expert;
                        }
                    }
                });
            });
        });
    }

    // =========================================================================
    // ЭКРАН 4: «ДЛЯ ОПЫТНЫХ» (2 колонки на широком экране)
    // =========================================================================
    fn render_tab_expert(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Для опытных")
                    .size(21.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            badge_pill(ui, "Технические параметры", ACCENT);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Скрыть режим для опытных").clicked() {
                    self.set_expert_mode(false);
                }
            });
        });
        ui.add_space(12.0);

        let avail_w = ui.available_width();
        if avail_w >= 1080.0 {
            let gap = 16.0_f32;
            let col_w = ((avail_w - gap) * 0.5).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    self.render_expert_telemetry_card(ui);
                    ui.add_space(12.0);
                    self.render_expert_engine_card(ui, &ctx);
                });
                ui.vertical(|ui| {
                    ui.set_width(col_w);
                    self.render_expert_templates_card(ui);
                    ui.add_space(12.0);
                    self.render_expert_vbcable_card(ui);
                });
            });
        } else {
            self.render_expert_telemetry_card(ui);
            ui.add_space(12.0);
            self.render_expert_engine_card(ui, &ctx);
            ui.add_space(12.0);
            self.render_expert_templates_card(ui);
            ui.add_space(12.0);
            self.render_expert_vbcable_card(ui);
        }
    }

    fn render_expert_telemetry_card(&mut self, ui: &mut egui::Ui) {
        let stats = self.factory.live_stats();
        let meters = self.meters.snapshot();
        let window_visible = self.window_visible;
        let factory = &self.factory;
        let telemetry_panel = &mut self.telemetry_panel;

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Телеметрия 2-ступенчатого конвейера (CPU || GPU)")
                        .size(16.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                badge_pill(
                    ui,
                    &format!("pipe_RTF = {:.2}", stats.pipe_rtf),
                    if stats.pipe_rtf <= 0.65 {
                        STATUS_OK
                    } else if stats.pipe_rtf <= 0.90 {
                        STATUS_WARN
                    } else {
                        STATUS_ERR
                    },
                );
                badge_pill(
                    ui,
                    &format!("underruns = {}", stats.underruns),
                    if stats.underruns == 0 {
                        STATUS_OK
                    } else {
                        STATUS_ERR
                    },
                );
            });
            ui.add_space(10.0);

            let budget = stats.block_ms.max(80) as f32;
            draw_pipeline_bar(
                ui,
                &format!("S1 ({})   ", stats.vec_backend),
                stats.stage1_ms,
                budget,
                STATUS_OK,
            );
            ui.add_space(4.0);
            draw_pipeline_bar(
                ui,
                &format!("S2 ({})", stats.gen_backend),
                stats.stage2_ms,
                budget,
                ACCENT,
            );
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!(
                    "ContentVec={:.1} мс | RMVPE={:.1} мс | Index={:.1} мс | block={} мс | chunks={}",
                    stats.vec_ms, stats.f0_ms, stats.index_ms, stats.block_ms, stats.chunks_processed
                ))
                .size(13.0)
                .monospace()
                .color(TEXT_SECONDARY),
            );
            ui.label(
                egui::RichText::new(format!(
                    "WASAPI пакеты={} | {} Гц / {} ch | подстройки дрейфа={} | сбои потока={}",
                    meters.packets,
                    meters.sample_rate,
                    meters.channels,
                    meters.drift_trims,
                    meters.glitches
                ))
                .size(13.0)
                .monospace()
                .color(TEXT_MUTED),
            );
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(8.0);
            telemetry_panel.render_section(ui, factory, window_visible);
        });
    }

    fn render_expert_engine_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Параметры RVC Engine и Noise Gate")
                    .size(16.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(10.0);

            let mut rvc_dirty = false;
            let mut ng_dirty = false;
            egui::Grid::new("expert_rvc_grid")
                .num_columns(2)
                .spacing([14.0, 10.0])
                .show(ui, |ui| {
                    ui.label("block_ms:");
                    ui.horizontal(|ui| {
                        for b in [60u32, 80, 120, 180, 240] {
                            rvc_dirty |= ui
                                .selectable_value(
                                    &mut self.configs.app.rvc.block_ms,
                                    b,
                                    format!("{} мс", b),
                                )
                                .changed();
                        }
                    });
                    ui.end_row();

                    ui.label("extra_context_ms:");
                    rvc_dirty |= ui
                        .add(
                            egui::Slider::new(
                                &mut self.configs.app.rvc.extra_context_ms,
                                80..=480,
                            )
                            .suffix(" мс"),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("cpu_threads / nprobe:");
                    ui.horizontal_wrapped(|ui| {
                        rvc_dirty |= ui
                            .add(egui::Slider::new(&mut self.configs.app.rvc.cpu_threads, 2..=16))
                            .changed();
                        rvc_dirty |= ui
                            .add(
                                egui::Slider::new(&mut self.configs.app.rvc.index_nprobe, 1..=16)
                                    .text("nprobe"),
                            )
                            .changed();
                    });
                    ui.end_row();

                    ui.label("ContentVec / RMVPE / Gen:");
                    ui.horizontal_wrapped(|ui| {
                        egui::ComboBox::from_id_salt("exp_vec_bk")
                            .width(105.0)
                            .selected_text(&self.configs.app.rvc.contentvec_backend)
                            .show_ui(ui, |ui| {
                                rvc_dirty |= ui
                                    .selectable_value(
                                        &mut self.configs.app.rvc.contentvec_backend,
                                        "cpu".to_string(),
                                        "cpu",
                                    )
                                    .changed();
                                rvc_dirty |= ui
                                    .selectable_value(
                                        &mut self.configs.app.rvc.contentvec_backend,
                                        "directml".to_string(),
                                        "directml",
                                    )
                                    .changed();
                            });
                        egui::ComboBox::from_id_salt("exp_f0_bk")
                            .width(105.0)
                            .selected_text(&self.configs.app.rvc.f0_backend)
                            .show_ui(ui, |ui| {
                                rvc_dirty |= ui
                                    .selectable_value(
                                        &mut self.configs.app.rvc.f0_backend,
                                        "cpu".to_string(),
                                        "cpu",
                                    )
                                    .changed();
                                rvc_dirty |= ui
                                    .selectable_value(
                                        &mut self.configs.app.rvc.f0_backend,
                                        "directml".to_string(),
                                        "directml",
                                    )
                                    .changed();
                            });
                        rvc_dirty |= ui
                            .checkbox(&mut self.configs.app.rvc.use_fp16, "FP16")
                            .changed();
                        rvc_dirty |= ui
                            .checkbox(&mut self.configs.app.rvc.use_rmvpe, "RMVPE (выкл = быстрый YIN)")
                            .changed();
                    });
                    ui.end_row();

                    ui.label("Noise Gate threshold_db:");
                    ng_dirty |= ui
                        .add(
                            egui::Slider::new(
                                &mut self.configs.app.noise_gate.threshold_db,
                                -60.0..=-10.0,
                            )
                            .suffix(" дБ")
                            .fixed_decimals(1),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("Noise Gate hold / release:");
                    ui.horizontal_wrapped(|ui| {
                        ng_dirty |= ui
                            .add(
                                egui::Slider::new(
                                    &mut self.configs.app.noise_gate.hold_ms,
                                    20.0..=400.0,
                                )
                                .suffix(" мс")
                                .fixed_decimals(0),
                            )
                            .changed();
                        ng_dirty |= ui
                            .add(
                                egui::Slider::new(
                                    &mut self.configs.app.noise_gate.release_ms,
                                    20.0..=350.0,
                                )
                                .suffix(" мс")
                                .fixed_decimals(0),
                            )
                            .changed();
                    });
                    ui.end_row();
                });

            if rvc_dirty {
                self.save_app_logged();
            }
            if ng_dirty {
                self.engine
                    .update_noise_gate(self.configs.app.noise_gate.clone());
                self.save_app_logged();
            }
            self.render_restart_notice(ui, ctx);
        });
    }

    fn render_expert_templates_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Шаблоны активного пула (templates.yaml)")
                    .size(16.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let mut chosen_tpl = self.configs.app.active_template_id.clone();
                let active_tpl_name = self
                    .configs
                    .templates
                    .iter()
                    .find(|t| t.id == chosen_tpl)
                    .map(|t| t.name.clone())
                    .unwrap_or_else(|| "Основной".to_string());
                egui::ComboBox::from_id_salt("exp_tpl_combo")
                    .width(200.0)
                    .selected_text(active_tpl_name)
                    .show_ui(ui, |ui| {
                        for t in &self.configs.templates {
                            ui.selectable_value(&mut chosen_tpl, t.id.clone(), &t.name);
                        }
                    });
                if chosen_tpl != self.configs.app.active_template_id {
                    self.apply_template_by_id(&chosen_tpl);
                }

                ui.add_sized(
                    [155.0, 28.0],
                    egui::TextEdit::singleline(&mut self.new_template_name)
                        .hint_text("Новый шаблон..."),
                );
                if ui.button("Создать").clicked() && !self.new_template_name.trim().is_empty() {
                    let id = format!(
                        "tpl_{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(1)
                    );
                    self.configs.templates.push(PoolTemplate {
                        id: id.clone(),
                        name: self.new_template_name.trim().to_string(),
                        slots: [None, None, None, None],
                    });
                    self.save_templates_logged();
                    self.tray_service
                        .update_templates(self.configs.templates.clone(), self.configs.voice_map());
                    self.apply_template_by_id(&id);
                    self.new_template_name.clear();
                }

                if self.configs.templates.len() > 1 && ui.button("Удалить текущий").clicked() {
                    let active_id = self.configs.app.active_template_id.clone();
                    self.configs.templates.retain(|t| t.id != active_id);
                    self.save_templates_logged();
                    if let Some(first_id) = self.configs.templates.first().map(|t| t.id.clone()) {
                        self.apply_template_by_id(&first_id);
                    }
                    self.tray_service
                        .update_templates(self.configs.templates.clone(), self.configs.voice_map());
                }
            });
        });
    }

    fn render_expert_vbcable_card(&mut self, ui: &mut egui::Ui) {
        let vb_snap = self
            .vbcable_install
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let wasapi_ok = self.meters.snapshot().wasapi_connected;
        let mut click_auto = false;
        let mut click_manual = false;
        let mut click_refresh = false;
        let mut click_restore = false;

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Виртуальный микрофон (VB-Cable) и автовозврат")
                        .size(16.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                badge_pill(
                    ui,
                    if wasapi_ok {
                        "WASAPI: Активен"
                    } else if self.cable_endpoints.is_some() {
                        "WASAPI: Ожидание"
                    } else {
                        "VB-Cable не установлен"
                    },
                    if wasapi_ok { STATUS_OK } else { STATUS_WARN },
                );
                if let Some(wpid) = self.watchdog_pid {
                    badge_pill(ui, &format!("Watchdog PID={}", wpid), ACCENT);
                }
            });

            ui.add_space(10.0);
            egui::Grid::new("expert_vbcable_status_grid")
                .num_columns(2)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Физический микрофон:");
                    ui.label(
                        egui::RichText::new(self.current_physical_mic_name())
                            .color(TEXT_PRIMARY),
                    );
                    ui.end_row();

                    ui.label("Выход движка (CABLE Input):");
                    let cin_txt = self
                        .cable_endpoints
                        .as_ref()
                        .map(|(cin, _)| cin.name.as_str())
                        .unwrap_or("Не найден");
                    ui.label(
                        egui::RichText::new(cin_txt).color(if self.cable_endpoints.is_some() {
                            STATUS_OK
                        } else {
                            STATUS_WARN
                        }),
                    );
                    ui.end_row();

                    ui.label("Виртуальный микрофон (CABLE Output):");
                    let cout_txt = self
                        .cable_endpoints
                        .as_ref()
                        .map(|(_, cout)| cout.name.as_str())
                        .unwrap_or("Не найден");
                    ui.label(
                        egui::RichText::new(cout_txt).color(if self.cable_endpoints.is_some() {
                            STATUS_OK
                        } else {
                            STATUS_WARN
                        }),
                    );
                    ui.end_row();
                });

            if let Some(err) = self.meters.last_error() {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!("Последняя ошибка WASAPI: {}", err))
                        .size(13.0)
                        .color(STATUS_ERR),
                );
            }

            if vb_snap.running {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(egui::RichText::new(&vb_snap.status_text).color(ACCENT));
                });
            } else {
                if vb_snap.finished_ok == Some(false) && !vb_snap.status_text.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(&vb_snap.status_text)
                            .size(13.0)
                            .color(STATUS_ERR),
                    );
                }
                ui.add_space(10.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Обновить устройства").clicked() {
                        click_refresh = true;
                    }
                    if ui
                        .button(if self.cable_endpoints.is_some() {
                            "Переустановить VB-Cable"
                        } else {
                            "Скачать с vb-audio.com и установить"
                        })
                        .clicked()
                    {
                        click_auto = true;
                    }
                    if ui.button("Выбрать .zip / .exe вручную...").clicked() {
                        click_manual = true;
                    }
                    if ui.button("Вернуть реальный микрофон").clicked() {
                        click_restore = true;
                    }
                    if ui.button("Лицензия VB-Audio").clicked() {
                        open_url_in_browser(VBCABLE_LICENSING_URL);
                    }
                });
            }
            ui.add_space(10.0);
            ui.separator();
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("URL каталога дополнений (GitHub JSON):");
                if ui
                    .add_sized(
                        [340.0, 26.0],
                        egui::TextEdit::singleline(&mut self.configs.app.catalog_url),
                    )
                    .lost_focus()
                {
                    self.save_app_logged();
                }
            });
        });

        if click_refresh {
            self.refresh_all_audio_devices();
        }
        if click_auto {
            self.start_vbcable_auto_install();
        }
        if click_manual {
            self.pick_and_install_vbcable_manual();
        }
        if click_restore {
            self.restore_real_mic_default(true);
            self.notify("Реальный микрофон возвращён по умолчанию в Windows.", STATUS_OK);
        }
    }
}

impl eframe::App for VoiceChangeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.main_hwnd.load(Ordering::Acquire) == 0 {
            let h = win32::find_main_app_hwnd();
            if h != 0 {
                self.main_hwnd.store(h, Ordering::Release);
            }
        }
        let h = self.main_hwnd.load(Ordering::Acquire);
        if h != 0 {
            self.window_visible = win32::is_window_visible(h);
        }

        self.poll_background_events(ctx);

        // По умолчанию красный крестик (×) полностью закрывает приложение и возвращает обычный микрофон.
        // Сворачивание в фон по крестику включается отдельной галочкой в «Настройках» (или кнопкой «Свернуть в фон»).
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_quit.load(Ordering::Acquire)
        {
            if self.configs.app.minimize_to_tray_on_close {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.hide_to_tray();
                return;
            }
            self.allow_quit.store(true, Ordering::Release);
            self.prepare_clean_audio_shutdown();
        }

        self.render_sidebar(ctx);

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(BG_APP)
                    .inner_margin(egui::Margin::same(22.0)),
            )
            .show(ctx, |ui| {
                if self.model_loader.is_busy() {
                    let lbl = self.model_loader.current_label();
                    let text = if lbl.is_empty() {
                        "Загрузка моделей голоса...".to_string()
                    } else {
                        lbl
                    };
                    egui::Frame::none()
                        .fill(Color32::from_rgba_unmultiplied(
                            ACCENT.r(),
                            ACCENT.g(),
                            ACCENT.b(),
                            22,
                        ))
                        .stroke(Stroke::new(1.0_f32, ACCENT))
                        .rounding(Rounding::same(10.0))
                        .inner_margin(egui::Margin::symmetric(14.0, 9.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.add_space(6.0);
                                ui.label(egui::RichText::new(text).size(14.0).color(TEXT_PRIMARY));
                            });
                        });
                    ui.add_space(10.0);
                }

                if let Some((ref msg, col, at)) = self.status_banner.clone() {
                    if at.elapsed() < Duration::from_millis(4500) {
                        egui::Frame::none()
                            .fill(Color32::from_rgba_unmultiplied(col.r(), col.g(), col.b(), 26))
                            .stroke(Stroke::new(1.0_f32, col))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(egui::RichText::new(msg).size(14.0).color(TEXT_PRIMARY));
                            });
                        ui.add_space(12.0);
                    } else {
                        self.status_banner = None;
                    }
                }

                egui::ScrollArea::vertical()
                    .id_salt("main_content_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if self.onboarding_open {
                            self.render_onboarding(ui);
                        } else {
                            match self.tab {
                                ActiveTab::Home => self.render_tab_home(ui),
                                ActiveTab::Voices => self.render_tab_voices(ui),
                                ActiveTab::Addons => self.render_tab_addons(ui),
                                ActiveTab::Settings => self.render_tab_settings(ui),
                                ActiveTab::Expert => self.render_tab_expert(ui),
                            }
                        }
                    });
            });

        if self.window_visible {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flight_stop.store(true, Ordering::Release);
        if let Some(h) = self.flight_worker.take() {
            let _ = h.join();
        }
        self.model_loader.shutdown();
        self.prepare_clean_audio_shutdown();
        self.tray_service.shutdown();
    }
}

/// Лёгкий фоновый поток 5-минутного чёрного ящика (просыпается 1 раз в секунду, < 0.01% CPU).
/// Работает непрерывно, даже когда окно свёрнуто в трей во время игры.
fn spawn_flight_recorder_thread(
    engine: Arc<VoiceEngine>,
    meters: Arc<AudioMeters>,
    factory: Arc<RvcProcessorFactory>,
    stop_flag: Arc<AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("vc-flight-recorder".to_string())
        .spawn(move || {
            let mut prev_packets: u64 = 0;
            let mut prev_underruns: u64 = 0;

            while !stop_flag.load(Ordering::Acquire) {
                for _ in 0..10 {
                    if stop_flag.load(Ordering::Acquire) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }

                let snap = engine.snapshot();
                let m = meters.snapshot();
                let stats = factory.live_stats();

                let voice_name = if snap.voice_mod_active {
                    snap.slots
                        .get(snap.active_slot.saturating_sub(1))
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| "Модель".to_string())
                } else {
                    "Обычный".to_string()
                };

                let delta_packets = m.packets.saturating_sub(prev_packets);
                prev_packets = m.packets;

                let delta_underruns = stats.underruns.saturating_sub(prev_underruns);
                prev_underruns = stats.underruns;

                vc_core::record_flight_sample(vc_core::FlightSample {
                    timestamp: String::new(),
                    active_slot: snap.active_slot,
                    voice_name,
                    voice_mod_active: snap.voice_mod_active,
                    in_db: m.input_db,
                    out_db: m.output_db,
                    gate_open: m.gate_open,
                    wasapi_ok: m.wasapi_connected,
                    delta_packets,
                    render_pad_ms: m.render_pad_ms,
                    drift_trims: m.drift_trims,
                    glitches: m.glitches,
                    block_ms: stats.block_ms,
                    s1_ms: stats.stage1_ms,
                    vec_ms: stats.vec_ms,
                    f0_ms: stats.f0_ms,
                    idx_ms: stats.index_ms,
                    s2_ms: stats.stage2_ms,
                    e2e_ms: stats.e2e_ms,
                    fifo_ms: stats.fifo_ms,
                    target_fifo_ms: stats.target_fifo_ms,
                    delta_underruns,
                    total_underruns: stats.underruns,
                });
            }
        })
        .ok()
}
