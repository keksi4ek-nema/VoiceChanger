use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::config::{NoiseGateConfig, PoolTemplate, VoiceProfile};
use crate::dsp::{NoiseGate, SoftLimiter};
use crate::pool::{
    build_slot, build_template_slots, ActivePoolRuntime, LoadedSlot, SlotInfo,
};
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
    fn GetCurrentProcess() -> isize;
    fn SetProcessInformation(
        h_process: isize,
        process_information_class: u32,
        process_information: *const std::ffi::c_void,
        process_information_size: u32,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "avrt")]
extern "system" {
    fn AvSetMmThreadCharacteristicsW(task_name: *const u16, task_index: *mut u32) -> isize;
    fn AvSetMmThreadPriority(avrt_handle: isize, priority: i32) -> i32;
    fn AvRevertMmThreadCharacteristics(avrt_handle: isize) -> i32;
}

#[cfg(windows)]
#[repr(C)]
struct ProcessPowerThrottlingState {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

/// Отключает фоновое энергосбережение EcoQoS и сброс разрешения таймеров при сворачивании в трей (Win10/11).
#[cfg(windows)]
fn disable_background_power_throttling() {
    const PROCESS_POWER_THROTTLING: u32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    let proc_handle = unsafe { GetCurrentProcess() };
    let size = std::mem::size_of::<ProcessPowerThrottlingState>() as u32;

    // 1. Запрещаем перевод процесса в EcoQoS (Win10 1709+ / Win11)
    let eco = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        state_mask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(
            proc_handle,
            PROCESS_POWER_THROTTLING,
            (&eco as *const ProcessPowerThrottlingState).cast(),
            size,
        );
    }

    // 2. Запрещаем Win11 игнорировать таймеры 1 мс при свёрнутом/скрытом окне
    let timer = ProcessPowerThrottlingState {
        version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        control_mask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        state_mask: 0,
    };
    unsafe {
        let _ = SetProcessInformation(
            proc_handle,
            PROCESS_POWER_THROTTLING,
            (&timer as *const ProcessPowerThrottlingState).cast(),
            size,
        );
    }
}

/// RAII-регистрация аудиопотока в системном планировщике MMCSS (`Pro Audio`).
struct MmcssGuard {
    #[cfg(windows)]
    handle: isize,
}

impl MmcssGuard {
    fn acquire() -> Self {
        #[cfg(windows)]
        {
            const AVRT_PRIORITY_HIGH: i32 = 1;
            let task_name: Vec<u16> = "Pro Audio\0".encode_utf16().collect();
            let mut task_index: u32 = 0;
            let handle =
                unsafe { AvSetMmThreadCharacteristicsW(task_name.as_ptr(), &mut task_index) };
            if handle != 0 {
                unsafe {
                    let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH);
                }
                crate::diag::log_info(
                    "wasapi",
                    format!("Аудиопоток зарегистрирован в MMCSS (Pro Audio, task={task_index})."),
                );
                return Self { handle };
            }
            // Резерв, если системная служба MMCSS отключена
            unsafe {
                SetThreadPriority(GetCurrentThread(), 2);
            }
            crate::diag::log_warn(
                "wasapi",
                "MMCSS (Pro Audio) недоступен — используется THREAD_PRIORITY_HIGHEST.",
            );
            Self { handle: 0 }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.handle != 0 {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(self.handle);
            }
            self.handle = 0;
        }
    }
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
    packets: AtomicU64,
    drift_trims: AtomicU64,
    glitches: AtomicU64,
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
    /// Число обработанных аудиопакетов.
    pub packets: u64,
    /// Сколько раз сработала подстройка дрейфа тактовых частот.
    pub drift_trims: u64,
    /// Сколько раз поток микрофона/кабеля прерывался и переоткрывался.
    pub glitches: u64,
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
            packets: AtomicU64::new(0),
            drift_trims: AtomicU64::new(0),
            glitches: AtomicU64::new(0),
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
            packets: self.packets.load(Ordering::Relaxed),
            drift_trims: self.drift_trims.load(Ordering::Relaxed),
            glitches: self.glitches.load(Ordering::Relaxed),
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
}

enum EngineCommand {
    VoiceModNext(Sender<usize>),
    VoiceModOff(Sender<usize>),
    SelectSlot(usize, Sender<Option<usize>>),
    /// Слот уже собран вызывающим потоком — аудиопоток только подставляет его.
    SetSlot {
        slot_number: usize,
        slot: Option<LoadedSlot>,
        reply: Sender<Result<EngineSnapshot, String>>,
    },
    /// Слоты шаблона уже собраны вызывающим потоком.
    ApplyTemplate {
        template: PoolTemplate,
        slots: Box<[Option<LoadedSlot>; 4]>,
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

/// Основной аудиодвижок VoIceChange Manager: прямой непрерывный поток WASAPI
/// `Физический микрофон -> Noise Gate -> RVC -> CABLE Input` (`start_wasapi`).
pub struct VoiceEngine {
    cmd_tx: Sender<EngineCommand>,
    snapshot: Arc<Mutex<EngineSnapshot>>,
    meters: Arc<AudioMeters>,
    /// Фабрика процессоров: сборка голосов (загрузка нейросетей) идёт в вызывающем потоке, а не в аудиопотоке.
    factory: Arc<dyn ProcessorFactory>,
    worker: Option<JoinHandle<()>>,
}

/// Уничтожает вытесненные процессоры в отдельном потоке: их `Drop` ждёт остановки рабочих потоков нейросети
/// и не должен задерживать аудиоцикл.
fn drop_in_background(old: Vec<LoadedSlot>) {
    if old.is_empty() {
        return;
    }
    let _ = thread::Builder::new()
        .name("vc-slot-drop".to_string())
        .spawn(move || drop(old));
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
        let factory_for_engine = Arc::clone(&factory);
        let initial_snapshot = EngineSnapshot {
            active_slot: initial_pool.active_slot_number(),
            voice_mod_active: initial_pool.is_voice_mod_active(),
            template_id: initial_pool.template_id().to_string(),
            template_name: initial_pool.template_name().to_string(),
            slots: initial_pool.slots_info(),
            noise_gate_enabled: noise_gate_cfg.enabled,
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
                disable_background_power_throttling();
                let _mmcss_guard = MmcssGuard::acquire();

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
                // Кольцевой буфер последних ~450 мс микрофона (48 кГц) для тёплого старта нового голоса (L8)
                const MIC_HISTORY_CAP: usize = 21_600;
                let mut mic_history: VecDeque<f32> = VecDeque::with_capacity(MIC_HISTORY_CAP + 1024);
                let mut mic_history_scratch: Vec<f32> = Vec::with_capacity(MIC_HISTORY_CAP);
                let mut switch_fade_rem: usize = 0;
                let mut switch_fade_from: f32 = 0.0;
                let mut last_emitted_sample: f32 = 0.0;

                let mut smooth_in_db = -90.0f32;
                let mut smooth_out_db = -90.0f32;
                let mut last_audio_at = Instant::now() - Duration::from_secs(5);
                let mut packet_count: u64 = 0;
                let mut drift_trims: u64 = 0;
                let mut glitches: u64 = 0;

                let sync_wasapi_state = |pool: &ActivePoolRuntime,
                                         gate_on: bool,
                                         snap: &Arc<Mutex<EngineSnapshot>>,
                                         _m: &Arc<AudioMeters>| {
                    let updated = EngineSnapshot {
                        active_slot: pool.active_slot_number(),
                        voice_mod_active: pool.is_voice_mod_active(),
                        template_id: pool.template_id().to_string(),
                        template_name: pool.template_name().to_string(),
                        slots: pool.slots_info(),
                        noise_gate_enabled: gate_on,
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
                                mic_history_scratch.clear();
                                let (h1, h2) = mic_history.as_slices();
                                mic_history_scratch.extend_from_slice(h1);
                                mic_history_scratch.extend_from_slice(h2);
                                let prev_slot = pool.active_slot_number();
                                let slot = pool.trigger_voice_mod_next_with_context(
                                    &mic_history_scratch,
                                    48_000,
                                );
                                if slot != prev_slot {
                                    switch_fade_from = last_emitted_sample;
                                    switch_fade_rem = 480; // 10 мс плавный стык без щелчка
                                }
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(slot);
                            }
                            EngineCommand::VoiceModOff(reply) => {
                                let prev_slot = pool.active_slot_number();
                                let slot = pool.trigger_voice_mod_off();
                                if slot != prev_slot {
                                    switch_fade_from = last_emitted_sample;
                                    switch_fade_rem = 480;
                                }
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(slot);
                            }
                            EngineCommand::SelectSlot(target, reply) => {
                                mic_history_scratch.clear();
                                let (h1, h2) = mic_history.as_slices();
                                mic_history_scratch.extend_from_slice(h1);
                                mic_history_scratch.extend_from_slice(h2);
                                let prev_slot = pool.active_slot_number();
                                let res = pool.select_slot_with_context(
                                    target,
                                    &mic_history_scratch,
                                    48_000,
                                );
                                if res.is_some() && res != Some(prev_slot) {
                                    switch_fade_from = last_emitted_sample;
                                    switch_fade_rem = 480;
                                }
                                sync_wasapi_state(&pool, gate_enabled, &snapshot_worker, &meters_worker);
                                let _ = reply.send(res);
                            }
                            EngineCommand::SetSlot {
                                slot_number,
                                slot,
                                reply,
                            } => {
                                let res = match pool.set_slot_prebuilt(slot_number, slot) {
                                    Ok(old) => {
                                        drop_in_background(old);
                                        Ok(())
                                    }
                                    Err(e) => Err(e),
                                };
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
                                slots,
                                reply,
                            } => {
                                let old = pool.apply_template_prebuilt(&template, *slots);
                                drop_in_background(old);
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
                            if let (Some(mid), Some(cid)) =
                                (target_mic_id.as_ref(), target_cable_id.as_ref())
                            {
                                cap_stream = None;
                                ren_stream = None;
                                match (WasapiCapture::open(mid), WasapiRender::open(cid)) {
                                    (Ok(c), Ok(r)) => {
                                        let event_mode = c.is_event_driven();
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
                                            format!(
                                                "Прямой WASAPI-поток запущен ({}, Физический микрофон -> CABLE Input, 48 кГц).",
                                                if event_mode {
                                                    "Event-Driven"
                                                } else {
                                                    "Polling fallback"
                                                }
                                            ),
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
                                    // Сохраняем очищенный сигнал микрофона в кольцевой буфер для L8
                                    mic_history.extend(buf.iter().copied());
                                    if mic_history.len() > MIC_HISTORY_CAP {
                                        let excess = mic_history.len() - MIC_HISTORY_CAP;
                                        mic_history.drain(..excess);
                                    }
                                    if let Some(active) = pool.active_loaded_slot_mut() {
                                        active.processor.process(&mut buf, 48_000, 1);
                                        limiter.process(&mut buf, active.profile.gain_db);
                                    }
                                    if switch_fade_rem > 0 {
                                        for s in buf.iter_mut() {
                                            if switch_fade_rem == 0 {
                                                break;
                                            }
                                            let t = 1.0 - (switch_fade_rem as f32 / 480.0);
                                            *s = switch_fade_from * (1.0 - t) + *s * t;
                                            switch_fade_rem -= 1;
                                        }
                                    }
                                    if let Some(&last) = buf.last() {
                                        last_emitted_sample = last;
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
                                        .packets
                                        .store(packet_count, Ordering::Relaxed);
                                    meters_worker
                                        .drift_trims
                                        .store(drift_trims, Ordering::Relaxed);
                                    meters_worker
                                        .glitches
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
                                    cap.wait_for_data(12);
                                }
                                Err(hr) => {
                                    glitches = glitches.saturating_add(1);
                                    meters_worker.glitches.store(glitches, Ordering::Relaxed);
                                    let msg = format!(
                                        "Потеряна связь с микрофоном: {} (0x{:08X}) — переподключение...",
                                        crate::wasapi::explain_wasapi_hr(hr),
                                        hr as u32
                                    );
                                    meters_worker.set_error(msg.clone());
                                    crate::diag::log_warn("wasapi", msg);
                                    need_reopen = true;
                                    meters_worker.wasapi_connected.store(false, Ordering::Relaxed);
                                }
                            }
                            if need_reopen {
                                cap_stream = None;
                                ren_stream = None;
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
                            &mut mic_history,
                            &mut mic_history_scratch,
                            &mut switch_fade_rem,
                            &mut switch_fade_from,
                            &mut last_emitted_sample,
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
            factory: factory_for_engine,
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
        rx.recv_timeout(Duration::from_millis(2_500))
            .unwrap_or_else(|_| self.snapshot().active_slot)
    }

    pub fn trigger_voice_mod_off(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::VoiceModOff(tx));
        rx.recv_timeout(Duration::from_millis(2_500))
            .unwrap_or_else(|_| self.snapshot().active_slot)
    }

    pub fn select_slot(&self, slot_number: usize) -> Option<usize> {
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::SelectSlot(slot_number, tx));
        rx.recv_timeout(Duration::from_millis(2_500)).ok().flatten()
    }

    pub fn set_slot(
        &self,
        slot_number: usize,
        profile: Option<VoiceProfile>,
    ) -> Result<EngineSnapshot, String> {
        // Проверяем номер заранее, чтобы не загружать нейросеть зря.
        ActivePoolRuntime::validate_slot_number(slot_number)?;
        // Тяжёлая сборка (загрузка модели) — здесь, в вызывающем потоке; аудиопоток получает готовый слот.
        let slot = profile.map(|p| build_slot(p, self.factory.as_ref()));
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::SetSlot {
            slot_number,
            slot,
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
        let slots = build_template_slots(&template, &voices, self.factory.as_ref());
        let (tx, rx) = mpsc::channel();
        let _ = self.cmd_tx.send(EngineCommand::ApplyTemplate {
            template,
            slots: Box::new(slots),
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
