use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use apo_ipc::{ApoMode, ShmDiagnostics, ShmServer};

use crate::config::{NoiseGateConfig, PoolTemplate, VoiceProfile};
use crate::dsp::{NoiseGate, SoftLimiter};
use crate::pool::{ActivePoolRuntime, SlotInfo};
use crate::processor::ProcessorFactory;
#[cfg(windows)]
use crate::wasapi::{WasapiCapture, WasapiRender};

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(uPeriod: u32) -> u32;
    fn timeEndPeriod(uPeriod: u32) -> u32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(hThread: isize, nPriority: i32) -> i32;
}

/// RAII-обёртка над системным таймером Windows 1 мс (вместо стандартных 15.625 мс).
struct HighResTimerGuard;

impl HighResTimerGuard {
    fn acquire() -> Self {
        #[cfg(windows)]
        unsafe {
            timeBeginPeriod(1);
        }
        Self
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            timeEndPeriod(1);
        }
    }
}

/// Lock-free телеметрия микрофона и аудиопотока для живого отображения в GUI.
pub struct AudioMeters {
    input_rms_db: AtomicU32,
    output_rms_db: AtomicU32,
    gate_open: AtomicBool,
    stream_active: AtomicBool,
    sample_rate: AtomicU32,
    channels: AtomicU32,
    apo_callbacks: AtomicU64,
    shm_overruns: AtomicU64,
    shm_underruns: AtomicU64,
    wasapi_connected: AtomicBool,
    render_pad_ms_bits: AtomicU32,
    last_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioMetersSnapshot {
    pub input_db: f32,
    pub output_db: f32,
    pub gate_open: bool,
    pub stream_active: bool,
    pub sample_rate: u32,
    pub channels: u32,
    pub apo_callbacks: u64,
    pub shm_overruns: u64,
    pub shm_underruns: u64,
    pub wasapi_connected: bool,
    pub render_pad_ms: f32,
}

impl AudioMeters {
    pub fn new() -> Self {
        Self {
            input_rms_db: AtomicU32::new((-90.0f32).to_bits()),
            output_rms_db: AtomicU32::new((-90.0f32).to_bits()),
            gate_open: AtomicBool::new(false),
            stream_active: AtomicBool::new(false),
            sample_rate: AtomicU32::new(48_000),
            channels: AtomicU32::new(1),
            apo_callbacks: AtomicU64::new(0),
            shm_overruns: AtomicU64::new(0),
            shm_underruns: AtomicU64::new(0),
            wasapi_connected: AtomicBool::new(false),
            render_pad_ms_bits: AtomicU32::new(0.0f32.to_bits()),
            last_error: Mutex::new(None),
        }
    }

    pub fn snapshot(&self) -> AudioMetersSnapshot {
        AudioMetersSnapshot {
            input_db: f32::from_bits(self.input_rms_db.load(Ordering::Relaxed)),
            output_db: f32::from_bits(self.output_rms_db.load(Ordering::Relaxed)),
            gate_open: self.gate_open.load(Ordering::Relaxed),
            stream_active: self.stream_active.load(Ordering::Relaxed),
            sample_rate: self.sample_rate.load(Ordering::Relaxed),
            channels: self.channels.load(Ordering::Relaxed),
            apo_callbacks: self.apo_callbacks.load(Ordering::Relaxed),
            shm_overruns: self.shm_overruns.load(Ordering::Relaxed),
            shm_underruns: self.shm_underruns.load(Ordering::Relaxed),
            wasapi_connected: self.wasapi_connected.load(Ordering::Relaxed),
            render_pad_ms: f32::from_bits(self.render_pad_ms_bits.load(Ordering::Relaxed)),
        }
    }

    fn update_levels(&self, in_db: f32, out_db: f32, gate_open: bool, active: bool) {
        self.input_rms_db.store(in_db.to_bits(), Ordering::Relaxed);
        self.output_rms_db.store(out_db.to_bits(), Ordering::Relaxed);
        self.gate_open.store(gate_open, Ordering::Relaxed);
        self.stream_active.store(active, Ordering::Relaxed);
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_error(&self, msg: String) {
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(msg);
    }

    fn clear_error(&self) {
        let mut g = self.last_error.lock().unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    fn update_shm(&self, diag: ShmDiagnostics) {
        self.sample_rate.store(diag.sample_rate, Ordering::Relaxed);
        self.channels.store(diag.channels, Ordering::Relaxed);
        self.apo_callbacks.store(diag.apo_callbacks, Ordering::Relaxed);
        self.shm_overruns.store(diag.overruns, Ordering::Relaxed);
        self.shm_underruns.store(diag.underruns, Ordering::Relaxed);
    }
}

impl Default for AudioMeters {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct EngineSnapshot {
    pub active_slot: usize,
    pub voice_mod_active: bool,
    pub template_id: String,
    pub template_name: String,
    pub slots: Vec<SlotInfo>,
    pub noise_gate_enabled: bool,
    pub shm: ShmDiagnostics,
    pub is_wasapi_mode: bool,
}

enum EngineCommand {
    VoiceModNext(Sender<usize>),
    VoiceModOff(Sender<usize>),
    SelectSlot(usize, Sender<Option<usize>>),
    SetSlot {
        slot_number: usize,
        profile: Option<VoiceProfile>,
        reply: Sender<Result<EngineSnapshot, String>>,
    },
    ApplyTemplate {
        template: PoolTemplate,
        voices: HashMap<String, VoiceProfile>,
        reply: Sender<EngineSnapshot>,
    },
    SwapSlots(usize, usize, Sender<EngineSnapshot>),
    RenameTemplate(String, Sender<EngineSnapshot>),
    UpdateNoiseGate(NoiseGateConfig),
    ReconfigureWasapi {
        mic_id: Option<String>,
        cable_in_id: Option<String>,
    },
    StopStreams(Sender<()>),
    Shutdown,
}

/// Основной аудиодвижок VoIceChange Manager.
/// Поддерживает два режима:
/// 1. **Direct WASAPI -> VB-Cable** (рекомендуемый, `start_wasapi`): прямой непрерывный поток
///    `Физический микрофон -> Noise Gate -> RVC -> CABLE Input` без участия `audiodg.exe` и APO.
/// 2. **Legacy Windows APO** (`start`): обмен через lock-free Shared Memory (`apo-ipc`).
pub struct VoiceEngine {
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    meters: Arc<AudioMeters>,
    worker: Option<JoinHandle<()>>,
}

impl VoiceEngine {
    /// Запускает прямой непрерывный WASAPI-движок (`Физический микрофон -> RVC -> CABLE Input`).
    /// Если `mic_id` или `cable_in_id` пока `None` (например, до 1-клик установки VB-Cable),
    /// поток запускается в режиме ожидания и мгновенно активируется после вызова `reconfigure_wasapi()`.
    pub fn start_wasapi(
        template: PoolTemplate,
        voices: HashMap<String, VoiceProfile>,
        noise_gate_cfg: NoiseGateConfig,
        factory: Arc<dyn ProcessorFactory>,
        initial_mic_id: Option<String>,
        initial_cable_in_id: Option<String>,
    ) -> Result<Self, String> {
        let initial_pool = ActivePoolRuntime::from_template(&template, &voices, factory.as_ref());
        let empty_diag = ShmDiagnostics {
            sample_rate: 48_000,
            channels: 1,
            apo_callbacks: 0,
            overruns: 0,
            underruns: 0,
            mode: ApoMode::Bypass,
        };
        let initial_snapshot = EngineSnapshot {
            active_slot: initial_pool.active_slot_number(),
            voice_mod_active: initial_pool.is_voice_mod_active(),
            template_id: initial_pool.template_id().to_string(),
            template_name: initial_pool.template_name().to_string(),
            slots: initial_pool.slots_info(),
            noise_gate_enabled: noise_gate_cfg.enabled,
            shm: empty_diag,
            is_wasapi_mode: true,
        };

        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let snapshot_worker = Arc::clone(&snapshot);
        let meters = Arc::new(AudioMeters::new());
        let meters_worker = Arc::clone(&meters);
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();

        let worker = thread::Builder::new()
            .name("vc-wasapi-engine".to_string())
            .spawn(move || {
                let _timer_guard = HighResTimerGuard::acquire();
                #[cfg(windows)]
                unsafe {
                    // THREAD_PRIORITY_HIGHEST (2): защищает 10-мс аудиопоток от вытеснения CS2/играми
                    SetThreadPriority(GetCurrentThread(), 2);
                }

                let mut pool = initial_pool;
                let mut gate_enabled = noise_gate_cfg.enabled;
                let mut noise_gate = NoiseGate::new(noise_gate_cfg);
                let limiter = SoftLimiter::new(0.96);

                let mut target_mic_id = initial_mic_id;
                let mut target_cable_id = initial_cable_in_id;

                #[cfg(windows)]
                let mut cap_stream: Option<WasapiCapture> = None;
                #[cfg(windows)]
                let mut ren_stream: Option<WasapiRender> = None;

                let mut need_reopen = true;
                let mut last_reopen_try = Instant::now() - Duration::from_secs(5);
                let mut buf: Vec<f32> = Vec::with_capacity(4096);

                let mut smooth_in_db = -90.0f32;
                let mut smooth_out_db = -90.0f32;
                let mut last_audio_at = Instant::now() - Duration::from_secs(5);
                let mut packet_count: u64 = 0;
                let mut drift_trims: u64 = 0;
                let mut glitches: u64 = 0;

                let sync_wasapi_state = |pool: &ActivePoolRuntime,
                                         gate_on: bool,
                                         snap: &Arc<Mutex<EngineSnapshot>>,
                                         m: &Arc<AudioMeters>| {
                    let diag = ShmDiagnostics {
                        sample_rate: 48_000,
                        channels: 1,
                        apo_callbacks: m.apo_callbacks.load(Ordering::Relaxed),
                        overruns: m.shm_overruns.load(Ordering::Relaxed),
                        underruns: m.shm_underruns.load(Ordering::Relaxed),
                        mode: if pool.is_voice_mod_active() {
                            ApoMode::Active
                        } else {
                            ApoMode::Bypass
                        },
                    };
                    let updated = EngineSnapshot {
                        active_slot: pool.active_slot_number(),
                        voice_mod_active: pool.is_voice_mod_active(),
                        template_id: pool.template_id().to_string(),
                        template_name: pool.template_name().to_string(),
                        slots: pool.slots_info(),
                        noise_gate_enabled: gate_on,
                        shm: diag,
                        is_wasapi_mode: true,
                    };
                    if let Ok(mut guard) = snap.lock() {
                        *guard = updated.clone();
                    }
                    updated
                };

                loop {
                    let mut should_exit = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            EngineCommand::VoiceModNext(reply) => {
                                let slot = pool.trigger_voice_mod_next();
                                noise_gate.reset();
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(slot);
                            }
                            EngineCommand::VoiceModOff(reply) => {
                                let slot = pool.trigger_voice_mod_off();
                                noise_gate.reset();
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(slot);
                            }
                            EngineCommand::SelectSlot(target, reply) => {
                                let res = pool.select_slot(target);
                                noise_gate.reset();
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(res);
                            }
                            EngineCommand::SetSlot {
                                slot_number,
                                profile,
                                reply,
                            } => {
                                let res = pool.set_slot(slot_number, profile, factory.as_ref());
                                noise_gate.reset();
                                let snap = sync_wasapi_state(
                                    &pool,
                                    gate_enabled,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(res.map(|()| snap));
                            }
                            EngineCommand::ApplyTemplate {
                                template,
                                voices,
                                reply,
                            } => {
                                pool.apply_template(&template, &voices, factory.as_ref());
                                noise_gate.reset();
                                let snap = sync_wasapi_state(
                                    &pool,
                                    gate_enabled,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::SwapSlots(a, b, reply) => {
                                pool.swap_slots(a, b);
                                let snap = sync_wasapi_state(
                                    &pool,
                                    gate_enabled,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::RenameTemplate(new_name, reply) => {
                                pool.rename_template(new_name);
                                let snap = sync_wasapi_state(
                                    &pool,
                                    gate_enabled,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::UpdateNoiseGate(cfg) => {
                                gate_enabled = cfg.enabled;
                                noise_gate.update_config(cfg);
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                            }
                            EngineCommand::ReconfigureWasapi {
                                mic_id,
                                cable_in_id,
                            } => {
                                let same = target_mic_id == mic_id && target_cable_id == cable_in_id;
                                let already_ok = meters_worker.wasapi_connected.load(Ordering::Relaxed);
                                if !(same && already_ok && !need_reopen) {
                                    target_mic_id = mic_id;
                                    target_cable_id = cable_in_id;
                                    #[cfg(windows)]
                                    {
                                        cap_stream = None;
                                        ren_stream = None;
                                    }
                                    need_reopen = true;
                                    last_reopen_try = Instant::now() - Duration::from_secs(5);
                                    meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                }
                            }
                            EngineCommand::StopStreams(reply) => {
                                target_mic_id = None;
                                target_cable_id = None;
                                #[cfg(windows)]
                                {
                                    cap_stream = None;
                                    ren_stream = None;
                                }
                                need_reopen = false;
                                meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                let _ = reply.send(());
                            }
                            EngineCommand::Shutdown => {
                                should_exit = true;
                                break;
                            }
                        }
                    }

                    if should_exit {
                        break;
                    }

                    #[cfg(windows)]
                    {
                        // 1. Автооткрытие / автовосстановление WASAPI-потоков
                        if (need_reopen || cap_stream.is_none() || ren_stream.is_none())
                            && last_reopen_try.elapsed() >= Duration::from_millis(600)
                        {
                            last_reopen_try = Instant::now();
                            if let (Some(ref mid), Some(ref cid)) =
                                (target_mic_id.as_ref(), target_cable_id.as_ref())
                            {
                                cap_stream = None;
                                ren_stream = None;
                                match (WasapiCapture::open(mid), WasapiRender::open(cid)) {
                                    (Ok(c), Ok(r)) => {
                                        cap_stream = Some(c);
                                        ren_stream = Some(r);
                                        need_reopen = false;
                                        noise_gate.reset();
                                        if let Some(active) = pool.active_loaded_slot_mut() {
                                            active.processor.reset();
                                        }
                                        meters_worker.wasapi_connected.store(true, Ordering::Relaxed);
                                        meters_worker.clear_error();
                                        crate::diag::log_info(
                                            "wasapi",
                                            "Прямой WASAPI-поток запущен (Физический микрофон -> CABLE Input, 48 кГц).",
                                        );
                                    }
                                    (Err(e), _) => {
                                        let msg = format!("Не удалось открыть микрофон: {}", e);
                                        meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                        if meters_worker.last_error().as_deref() != Some(msg.as_str()) {
                                            meters_worker.set_error(msg.clone());
                                            crate::diag::log_error("wasapi", msg, None);
                                        }
                                    }
                                    (_, Err(e)) => {
                                        let msg = format!("Не удалось открыть виртуальный кабель (CABLE Input): {}", e);
                                        meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                        if meters_worker.last_error().as_deref() != Some(msg.as_str()) {
                                            meters_worker.set_error(msg.clone());
                                            crate::diag::log_error("wasapi", msg, None);
                                        }
                                    }
                                }
                            } else {
                                meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                            }
                        }

                        // 2. Прямой цикл: чтение физического микрофона -> RVC -> запись в CABLE Input
                        if let (Some(ref mut cap), Some(ref mut ren)) =
                            (cap_stream.as_mut(), ren_stream.as_mut())
                        {
                            buf.clear();
                            match cap.read_into(&mut buf) {
                                Ok(n) if n > 0 => {
                                    last_audio_at = Instant::now();
                                    packet_count = packet_count.saturating_add(1);

                                    let in_db = chunk_rms_db(&buf);
                                    smooth_in_db = if in_db > smooth_in_db {
                                        0.65 * in_db + 0.35 * smooth_in_db
                                    } else {
                                        0.18 * in_db + 0.82 * smooth_in_db
                                    };

                                    noise_gate.process(&mut buf, 48_000, 1);
                                    if let Some(active) = pool.active_loaded_slot_mut() {
                                        active.processor.process(&mut buf, 48_000, 1);
                                        limiter.process(&mut buf, active.profile.gain_db);
                                    }

                                    let out_db = chunk_rms_db(&buf);
                                    smooth_out_db = if out_db > smooth_out_db {
                                        0.65 * out_db + 0.35 * smooth_out_db
                                    } else {
                                        0.18 * out_db + 0.82 * smooth_out_db
                                    };

                                    meters_worker.update_levels(
                                        smooth_in_db,
                                        smooth_out_db,
                                        noise_gate.is_open(),
                                        true,
                                    );

                                    match ren.write_samples(&buf) {
                                        Ok(dropped) => {
                                            if dropped > 0 {
                                                drift_trims = drift_trims.saturating_add(1);
                                            }
                                            if let Ok(pad_f) = ren.padding_frames() {
                                                let pad_ms = (pad_f as f32) / 48.0;
                                                meters_worker
                                                    .render_pad_ms_bits
                                                    .store(pad_ms.to_bits(), Ordering::Relaxed);
                                            }
                                        }
                                        Err(hr) => {
                                            glitches = glitches.saturating_add(1);
                                            crate::diag::log_warn(
                                                "wasapi",
                                                format!(
                                                    "Разрыв вывода CABLE Input: {} (0x{:08X}) — переподключение...",
                                                    crate::wasapi::explain_wasapi_hr(hr),
                                                    hr as u32
                                                ),
                                            );
                                            need_reopen = true;
                                            meters_worker
                                                .wasapi_connected
                                                .store(false, Ordering::Relaxed);
                                        }
                                    }

                                    meters_worker
                                        .apo_callbacks
                                        .store(packet_count, Ordering::Relaxed);
                                    meters_worker
                                        .shm_overruns
                                        .store(drift_trims, Ordering::Relaxed);
                                    meters_worker
                                        .shm_underruns
                                        .store(glitches, Ordering::Relaxed);
                                }
                                Ok(_) => {
                                    if last_audio_at.elapsed() > Duration::from_millis(250) {
                                        smooth_in_db = (smooth_in_db - 2.5).max(-90.0);
                                        smooth_out_db = (smooth_out_db - 2.5).max(-90.0);
                                        meters_worker.update_levels(
                                            smooth_in_db,
                                            smooth_out_db,
                                            false,
                                            false,
                                        );
                                    }
                                    thread::sleep(Duration::from_millis(1));
                                }
                                Err(hr) => {
                                    glitches = glitches.saturating_add(1);
                                    crate::diag::log_warn(
                                        "wasapi",
                                        format!(
                                            "Потеряна связь с микрофоном: {} (0x{:08X}) — переподключение...",
                                            crate::wasapi::explain_wasapi_hr(hr),
                                            hr as u32
                                        ),
                                    );
                                    need_reopen = true;
                                    meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                    thread::sleep(Duration::from_millis(20));
                                }
                            }
                        } else {
                            let _ = (&mut buf, &mut smooth_in_db, &mut smooth_out_db, &mut last_audio_at);
                            thread::sleep(Duration::from_millis(25));
                        }
                    }

                    #[cfg(not(windows))]
                    {
                        let _ = (
                            &target_mic_id,
                            &target_cable_id,
                            &mut need_reopen,
                            &mut last_reopen_try,
                            &mut buf,
                            &mut smooth_in_db,
                            &mut smooth_out_db,
                            &mut last_audio_at,
                            &mut packet_count,
                            &mut drift_trims,
                            &mut glitches,
                            &limiter,
                        );
                        thread::sleep(Duration::from_millis(20));
                    }
                }

                #[cfg(windows)]
                {
                    drop(cap_stream);
                    drop(ren_stream);
                }
                meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
            })
            .map_err(|e| format!("Не удалось запустить WASAPI-движок: {}", e))?;

        Ok(Self {
            cmd_tx,
            snapshot,
            meters,
            worker: Some(worker),
        })
    }

    /// Запускает legacy-движок через Windows APO + Shared Memory (`apo-ipc`).
    pub fn start(
        template: PoolTemplate,
        voices: HashMap<String, VoiceProfile>,
        noise_gate_cfg: NoiseGateConfig,
        factory: Arc<dyn ProcessorFactory>,
    ) -> Result<Self, String> {
        let shm_server = ShmServer::create_default()
            .map_err(|e| format!("Не удалось открыть Shared Memory APO: {}", e))?;
        shm_server.set_mode(ApoMode::Bypass);

        let initial_pool = ActivePoolRuntime::from_template(&template, &voices, factory.as_ref());
        let initial_diag = shm_server.diagnostics();
        let initial_snapshot = EngineSnapshot {
            active_slot: initial_pool.active_slot_number(),
            voice_mod_active: initial_pool.is_voice_mod_active(),
            template_id: initial_pool.template_id().to_string(),
            template_name: initial_pool.template_name().to_string(),
            slots: initial_pool.slots_info(),
            noise_gate_enabled: noise_gate_cfg.enabled,
            shm: initial_diag,
            is_wasapi_mode: false,
        };

        let snapshot = Arc::new(Mutex::new(initial_snapshot));
        let snapshot_worker = Arc::clone(&snapshot);
        let meters = Arc::new(AudioMeters::new());
        meters.update_shm(initial_diag);
        let meters_worker = Arc::clone(&meters);
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCommand>();

        let worker = thread::Builder::new()
            .name("vc-audio-engine".to_string())
            .spawn(move || {
                let _timer_guard = HighResTimerGuard::acquire();
                #[cfg(windows)]
                unsafe {
                    SetThreadPriority(GetCurrentThread(), 2);
                }

                let mut pool = initial_pool;
                let mut gate_enabled = noise_gate_cfg.enabled;
                let mut noise_gate = NoiseGate::new(noise_gate_cfg);
                let limiter = SoftLimiter::new(0.96);
                let mut buf = vec![0.0f32; 4096];

                let mut smooth_in_db = -90.0f32;
                let mut smooth_out_db = -90.0f32;
                let mut last_audio_at = Instant::now() - Duration::from_secs(5);
                let mut last_diag_at = Instant::now();
                let mut prev_mode_active = false;
                let mut stream_was_idle = true;

                fn prefill_shm_cushion(shm: &ShmServer) {
                    let (sr, ch) = shm.audio_format();
                    let sr_u = sr.clamp(8_000, 192_000) as usize;
                    let ch_u = ch.clamp(1, 8) as usize;
                    let n_pad = ((sr_u * 30) / 1000) * ch_u;
                    if n_pad > 0 && n_pad <= 8192 {
                        let pad = vec![0.0f32; n_pad];
                        shm.write_processed_samples(&pad);
                    }
                }

                let mut sync_state = |pool: &ActivePoolRuntime,
                                      gate_on: bool,
                                      shm: &ShmServer,
                                      snap: &Arc<Mutex<EngineSnapshot>>,
                                      m: &Arc<AudioMeters>| {
                    let now_active = pool.is_voice_mod_active();
                    let mode = if now_active {
                        ApoMode::Active
                    } else {
                        ApoMode::Bypass
                    };
                    if now_active && !prev_mode_active {
                        prefill_shm_cushion(shm);
                    }
                    prev_mode_active = now_active;
                    shm.set_mode(mode);

                    let diag = shm.diagnostics();
                    m.update_shm(diag);

                    let updated = EngineSnapshot {
                        active_slot: pool.active_slot_number(),
                        voice_mod_active: pool.is_voice_mod_active(),
                        template_id: pool.template_id().to_string(),
                        template_name: pool.template_name().to_string(),
                        slots: pool.slots_info(),
                        noise_gate_enabled: gate_on,
                        shm: diag,
                        is_wasapi_mode: false,
                    };
                    if let Ok(mut guard) = snap.lock() {
                        *guard = updated.clone();
                    }
                    updated
                };

                loop {
                    let mut should_exit = false;
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            EngineCommand::VoiceModNext(reply) => {
                                let slot = pool.trigger_voice_mod_next();
                                noise_gate.reset();
                                sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(slot);
                            }
                            EngineCommand::VoiceModOff(reply) => {
                                let slot = pool.trigger_voice_mod_off();
                                noise_gate.reset();
                                sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(slot);
                            }
                            EngineCommand::SelectSlot(target, reply) => {
                                let res = pool.select_slot(target);
                                noise_gate.reset();
                                sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(res);
                            }
                            EngineCommand::SetSlot {
                                slot_number,
                                profile,
                                reply,
                            } => {
                                let res = pool.set_slot(slot_number, profile, factory.as_ref());
                                noise_gate.reset();
                                let snap = sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(res.map(|()| snap));
                            }
                            EngineCommand::ApplyTemplate {
                                template,
                                voices,
                                reply,
                            } => {
                                pool.apply_template(&template, &voices, factory.as_ref());
                                noise_gate.reset();
                                let snap = sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::SwapSlots(a, b, reply) => {
                                pool.swap_slots(a, b);
                                let snap = sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::RenameTemplate(new_name, reply) => {
                                pool.rename_template(new_name);
                                let snap = sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                                let _ = reply.send(snap);
                            }
                            EngineCommand::UpdateNoiseGate(cfg) => {
                                gate_enabled = cfg.enabled;
                                noise_gate.update_config(cfg);
                                sync_state(
                                    &pool,
                                    gate_enabled,
                                    &shm_server,
                                    &snapshot_worker,
                                    &meters_worker,
                                );
                            }
                            EngineCommand::ReconfigureWasapi { .. } => {}
                            EngineCommand::StopStreams(reply) => {
                                let _ = reply.send(());
                            }
                            EngineCommand::Shutdown => {
                                should_exit = true;
                                break;
                            }
                        }
                    }

                    if should_exit {
                        break;
                    }

                    shm_server.tick_heartbeat();

                    let n = shm_server.read_mic_samples(&mut buf);
                    if n > 0 {
                        let long_idle =
                            stream_was_idle || last_audio_at.elapsed() > Duration::from_millis(2000);
                        last_audio_at = Instant::now();
                        let (sr, ch) = shm_server.audio_format();
                        let channels = ch.clamp(1, 8) as usize;

                        if long_idle {
                            stream_was_idle = false;
                            noise_gate.reset();
                            if let Some(active) = pool.active_loaded_slot_mut() {
                                active.processor.reset();
                            }
                            if pool.is_voice_mod_active() {
                                prefill_shm_cushion(&shm_server);
                            }
                        }

                        let in_db = chunk_rms_db(&buf[..n]);
                        smooth_in_db = if in_db > smooth_in_db {
                            0.65 * in_db + 0.35 * smooth_in_db
                        } else {
                            0.18 * in_db + 0.82 * smooth_in_db
                        };

                        if let Some(active) = pool.active_loaded_slot_mut() {
                            noise_gate.process(&mut buf[..n], sr, channels);
                            active.processor.process(&mut buf[..n], sr, channels);
                            limiter.process(&mut buf[..n], active.profile.gain_db);
                        }

                        let out_db = chunk_rms_db(&buf[..n]);
                        smooth_out_db = if out_db > smooth_out_db {
                            0.65 * out_db + 0.35 * smooth_out_db
                        } else {
                            0.18 * out_db + 0.82 * smooth_out_db
                        };

                        meters_worker.update_levels(
                            smooth_in_db,
                            smooth_out_db,
                            noise_gate.is_open(),
                            true,
                        );

                        shm_server.write_processed_samples(&buf[..n]);
                    } else {
                        let idle_elapsed = last_audio_at.elapsed();
                        if idle_elapsed > Duration::from_millis(2000) {
                            stream_was_idle = true;
                        }
                        if idle_elapsed > Duration::from_millis(250) {
                            smooth_in_db = (smooth_in_db - 2.5).max(-90.0);
                            smooth_out_db = (smooth_out_db - 2.5).max(-90.0);
                            meters_worker.update_levels(smooth_in_db, smooth_out_db, false, false);
                        }
                        thread::sleep(Duration::from_millis(1));
                    }

                    if last_diag_at.elapsed() >= Duration::from_millis(120) {
                        last_diag_at = Instant::now();
                        meters_worker.update_shm(shm_server.diagnostics());
                    }
                }

                shm_server.set_mode(ApoMode::Bypass);
            })
            .map_err(|e| format!("Не удалось запустить поток аудиодвижка: {}", e))?;

        Ok(Self {
            cmd_tx,
            snapshot,
            meters,
            worker: Some(worker),
        })
    }

    pub fn meters(&self) -> Arc<AudioMeters> {
        Arc::clone(&self.meters)
    }

    pub fn reconfigure_wasapi(&self, mic_id: Option<String>, cable_in_id: Option<String>) {
        let _ = self.cmd_tx.send(EngineCommand::ReconfigureWasapi {
            mic_id,
            cable_in_id,
        });
    }

    /// Синхронно останавливает и освобождает потоки WASAPI (микрофон и CABLE Input)
    /// перед возвратом системного микрофона по умолчанию при выходе или отключении.
    pub fn stop_streams(&self) {
        let (tx, rx) = mpsc::channel();
        if self.cmd_tx.send(EngineCommand::StopStreams(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_millis(500));
        }
    }

    pub fn trigger_voice_mod_next(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::VoiceModNext(tx));
        rx.recv().unwrap_or(1)
    }

    pub fn trigger_voice_mod_off(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::VoiceModOff(tx));
        rx.recv().unwrap_or(1)
    }

    pub fn select_slot(&self, slot_number: usize) -> Option<usize> {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::SelectSlot(slot_number, tx));
        rx.recv().ok().flatten()
    }

    pub fn set_slot(
        &self,
        slot_number: usize,
        profile: Option<VoiceProfile>,
    ) -> Result<EngineSnapshot, String> {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::SetSlot {
            slot_number,
            profile,
            reply: tx,
        });
        rx.recv()
            .map_err(|_| "Поток аудиодвижка недоступен".to_string())?
    }

    pub fn apply_template(
        &self,
        template: PoolTemplate,
        voices: HashMap<String, VoiceProfile>,
    ) -> EngineSnapshot {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::ApplyTemplate {
            template,
            voices,
            reply: tx,
        });
        rx.recv().unwrap_or_else(|_| self.snapshot())
    }

    pub fn swap_slots(&self, idx_a: usize, idx_b: usize) -> EngineSnapshot {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::SwapSlots(idx_a, idx_b, tx));
        rx.recv().unwrap_or_else(|_| self.snapshot())
    }

    pub fn rename_template(&self, new_name: String) -> EngineSnapshot {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::RenameTemplate(new_name, tx));
        rx.recv().unwrap_or_else(|_| self.snapshot())
    }

    pub fn update_noise_gate(&self, cfg: NoiseGateConfig) {
        let _ = self.cmd_tx.send(EngineCommand::UpdateNoiseGate(cfg));
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for VoiceEngine {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[inline]
fn chunk_rms_db(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return -90.0;
    }
    let mut sq = 0.0f32;
    for &s in samples {
        sq += s * s;
    }
    let rms = (sq / (samples.len() as f32)).sqrt();
    if rms < 3.2e-5 {
        -90.0
    } else {
        (20.0 * rms.log10()).clamp(-90.0, 0.0)
    }
}
