use std::cell::UnsafeCell;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::atomic::{fence, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use apo_ipc::{ApoMode, ShmClient, DEFAULT_SHM_FILE_PATH};
use windows::core::{Error, IUnknown, Interface, Result, GUID, HRESULT};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOINTERFACE, E_OUTOFMEMORY, E_POINTER, HANDLE, S_OK,
};
use windows::Win32::Media::Audio::Apo::{
    IAudioMediaType, IAudioProcessingObject, IAudioProcessingObjectConfiguration,
    IAudioProcessingObjectRT, IAudioSystemEffects, IAudioSystemEffects2,
    APO_CONNECTION_DESCRIPTOR, APO_CONNECTION_PROPERTY, APO_FLAG,
    APO_FLAG_BITSPERSAMPLE_MUST_MATCH, APO_FLAG_FRAMESPERSECOND_MUST_MATCH, APO_FLAG_INPLACE,
    APO_FLAG_SAMPLESPERFRAME_MUST_MATCH, APO_REG_PROPERTIES, BUFFER_SILENT, BUFFER_VALID,
    UNCOMPRESSEDAUDIOFORMAT,
};
use windows::Win32::System::Com::CoTaskMemAlloc;
use std::sync::OnceLock;

/// Уникальный CLSID нашего APO-фильтра: {8F4B9A12-3D6E-4C81-9E2B-71A5C0D4E890}
pub const CLSID_VOICECHANGE_APO: GUID =
    GUID::from_u128(0x8F4B9A12_3D6E_4C81_9E2B_71A5C0D4E890);

const KSDATAFORMAT_SUBTYPE_PCM: GUID =
    GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

const APOERR_FORMAT_NOT_SUPPORTED: HRESULT = HRESULT(0x887D_0003_u32 as i32);
const MAX_STALE_CALLBACKS: u32 = 5;
const MAX_RT_SCRATCH_SAMPLES: usize = 48_000 * 8;
const DEBUG_LOG_PATH: &str = r"C:\ProgramData\VoIceChange\logs\apo_debug.log";

pub static ACTIVE_OBJECTS: AtomicU32 = AtomicU32::new(0);

pub fn debug_log(msg: &str) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(DEBUG_LOG_PATH)
    {
        let _ = writeln!(f, "[{}][pid={}] {}", ts, pid, msg);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SampleFormat {
    F32,
    I16,
}

#[derive(Clone, Copy)]
struct LockedFormat {
    sample_rate: u32,
    channels: u32,
    sample_fmt: SampleFormat,
}

struct RtState {
    shm: Option<ShmClient>,
    reconnect_backoff: u32,
    last_heartbeat: u64,
    stale_callbacks: u32,
    was_active: bool,
    primed: bool,
    mix: f32,
    scratch_input: Vec<f32>,
    scratch_processed: Vec<f32>,
}

impl RtState {
    fn new() -> Self {
        Self {
            shm: None,
            reconnect_backoff: 0,
            last_heartbeat: 0,
            stale_callbacks: 0,
            was_active: false,
            primed: false,
            mix: 0.0,
            scratch_input: Vec::new(),
            scratch_processed: Vec::new(),
        }
    }

    fn prepare_for_frames(&mut self, max_samples: usize) {
        let target = max_samples.max(4096).min(MAX_RT_SCRATCH_SAMPLES);
        if self.scratch_input.len() < target {
            self.scratch_input.resize(target, 0.0);
        }
        if self.scratch_processed.len() < target {
            self.scratch_processed.resize(target, 0.0);
        }
        self.reconnect_backoff = 0;
        self.stale_callbacks = 0;
        self.was_active = false;
        self.primed = false;
        self.mix = 0.0;
    }
}

struct VoIceChangeApoState {
    locked_format: Mutex<Option<LockedFormat>>,
    rt: UnsafeCell<RtState>,
}

impl VoIceChangeApoState {
    fn new() -> Self {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::SeqCst);
        Self {
            locked_format: Mutex::new(None),
            rt: UnsafeCell::new(RtState::new()),
        }
    }

    fn detect_sample_format(fmt: &UNCOMPRESSEDAUDIOFORMAT) -> Option<SampleFormat> {
        if fmt.dwSamplesPerFrame < 1
            || fmt.dwSamplesPerFrame > 8
            || fmt.fFramesPerSecond < 8_000.0
            || fmt.fFramesPerSecond > 192_000.0
        {
            return None;
        }
        if fmt.guidFormatType == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            && fmt.dwBytesPerSampleContainer == 4
            && fmt.dwValidBitsPerSample == 32
        {
            return Some(SampleFormat::F32);
        }
        if fmt.guidFormatType == KSDATAFORMAT_SUBTYPE_PCM
            && fmt.dwBytesPerSampleContainer == 2
            && fmt.dwValidBitsPerSample == 16
        {
            return Some(SampleFormat::I16);
        }
        None
    }

    fn reset(&self) -> Result<()> {
        unsafe {
            let rt = &mut *self.rt.get();
            rt.was_active = false;
            rt.primed = false;
            rt.stale_callbacks = 0;
            rt.mix = 0.0;
            if let Some(ref shm) = rt.shm {
                shm.clear_buffers();
            }
        }
        Ok(())
    }

    fn get_registration_properties(&self) -> Result<*mut APO_REG_PROPERTIES> {
        let interfaces = [
            IAudioProcessingObject::IID,
            IAudioProcessingObjectRT::IID,
            IAudioProcessingObjectConfiguration::IID,
            IAudioSystemEffects::IID,
            IAudioSystemEffects2::IID,
        ];

        let extra_guids = interfaces.len().saturating_sub(1);
        let total_size =
            std::mem::size_of::<APO_REG_PROPERTIES>() + extra_guids * std::mem::size_of::<GUID>();

        unsafe {
            let raw = CoTaskMemAlloc(total_size);
            if raw.is_null() {
                return Err(Error::from(E_OUTOFMEMORY));
            }
            ptr::write_bytes(raw, 0, total_size);

            let props = raw as *mut APO_REG_PROPERTIES;
            (*props).clsid = CLSID_VOICECHANGE_APO;
            (*props).Flags = APO_FLAG(
                APO_FLAG_INPLACE.0
                    | APO_FLAG_SAMPLESPERFRAME_MUST_MATCH.0
                    | APO_FLAG_FRAMESPERSECOND_MUST_MATCH.0
                    | APO_FLAG_BITSPERSAMPLE_MUST_MATCH.0,
            );

            write_wide_fixed(&mut (*props).szFriendlyName, "VoIceChange Audio Filter APO");
            write_wide_fixed(&mut (*props).szCopyrightInfo, "VoIceChange Manager");

            (*props).u32MajorVersion = 1;
            (*props).u32MinorVersion = 0;
            (*props).u32MinInputConnections = 1;
            (*props).u32MaxInputConnections = 1;
            (*props).u32MinOutputConnections = 1;
            (*props).u32MaxOutputConnections = 1;
            (*props).u32MaxInstances = 16;
            (*props).u32NumAPOInterfaces = interfaces.len() as u32;

            let list_ptr = &raw mut (*props).iidAPOInterfaceList[0];
            for (idx, guid) in interfaces.iter().enumerate() {
                ptr::write(list_ptr.add(idx), *guid);
            }

            Ok(props)
        }
    }

    unsafe fn is_format_supported(
        &self,
        label: &str,
        p_opposite: *mut c_void,
        p_requested: *mut c_void,
        pp_supported: *mut *mut c_void,
    ) -> HRESULT {
        if p_requested.is_null() || pp_supported.is_null() {
            return E_POINTER;
        }
        *pp_supported = ptr::null_mut();

        let req = ManuallyDrop::new(IAudioMediaType::from_raw(p_requested));
        let mut req_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
        if let Err(e) = req.GetUncompressedAudioFormat(&mut req_fmt) {
            return e.code();
        }

        let Some(detected) = Self::detect_sample_format(&req_fmt) else {
            if !p_opposite.is_null() {
                let opp = ManuallyDrop::new(IAudioMediaType::from_raw(p_opposite));
                let mut opp_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
                if opp.GetUncompressedAudioFormat(&mut opp_fmt).is_ok() {
                    if let Some(opp_det) = Self::detect_sample_format(&opp_fmt) {
                        let _ = opp_det;
                        let owned_opp: IAudioMediaType = (*opp).clone();
                        *pp_supported = owned_opp.into_raw();
                        return HRESULT(1); // S_FALSE
                    }
                }
            }
            debug_log(&format!(
                "{} REJECTED: sr={}, ch={}, bytes={}, bits={}",
                label,
                req_fmt.fFramesPerSecond,
                req_fmt.dwSamplesPerFrame,
                req_fmt.dwBytesPerSampleContainer,
                req_fmt.dwValidBitsPerSample
            ));
            return APOERR_FORMAT_NOT_SUPPORTED;
        };

        if !p_opposite.is_null() {
            let opp = ManuallyDrop::new(IAudioMediaType::from_raw(p_opposite));
            let mut opp_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
            if let Err(e) = opp.GetUncompressedAudioFormat(&mut opp_fmt) {
                return e.code();
            }
            if opp_fmt.dwSamplesPerFrame != req_fmt.dwSamplesPerFrame
                || opp_fmt.dwBytesPerSampleContainer != req_fmt.dwBytesPerSampleContainer
                || (opp_fmt.fFramesPerSecond - req_fmt.fFramesPerSecond).abs() > 0.5
            {
                if let Some(opp_det) = Self::detect_sample_format(&opp_fmt) {
                    debug_log(&format!(
                        "{} SUGGESTED_OPPOSITE (S_FALSE): req={} Hz/{} ch -> opp={:?} {} Hz/{} ch",
                        label,
                        req_fmt.fFramesPerSecond,
                        req_fmt.dwSamplesPerFrame,
                        opp_det,
                        opp_fmt.fFramesPerSecond,
                        opp_fmt.dwSamplesPerFrame
                    ));
                    let owned_opp: IAudioMediaType = (*opp).clone();
                    *pp_supported = owned_opp.into_raw();
                    return HRESULT(1); // S_FALSE: audiodg вставит системный конвертер
                }
                debug_log(&format!(
                    "{} REJECTED_MISMATCH: req={} Hz/{} ch, opp={} Hz/{} ch",
                    label,
                    req_fmt.fFramesPerSecond,
                    req_fmt.dwSamplesPerFrame,
                    opp_fmt.fFramesPerSecond,
                    opp_fmt.dwSamplesPerFrame
                ));
                return APOERR_FORMAT_NOT_SUPPORTED;
            }
        }

        debug_log(&format!(
            "{} OK: {:?} {} Hz / {} ch",
            label, detected, req_fmt.fFramesPerSecond, req_fmt.dwSamplesPerFrame
        ));

        let owned_clone: IAudioMediaType = (*req).clone();
        *pp_supported = owned_clone.into_raw();
        S_OK
    }

    unsafe fn lock_for_process(
        &self,
        u32numinputconnections: u32,
        ppinputconnections: *const *const APO_CONNECTION_DESCRIPTOR,
        u32numoutputconnections: u32,
        ppoutputconnections: *const *const APO_CONNECTION_DESCRIPTOR,
    ) -> Result<()> {
        if u32numinputconnections != 1 || u32numoutputconnections != 1 {
            return Err(Error::from(E_INVALIDARG));
        }
        if ppinputconnections.is_null() || ppoutputconnections.is_null() {
            return Err(Error::from(E_POINTER));
        }

        let in_desc = *ppinputconnections;
        let out_desc = *ppoutputconnections;
        if in_desc.is_null() || out_desc.is_null() {
            return Err(Error::from(E_POINTER));
        }

        let Some(in_media) = (*in_desc).pFormat.as_ref() else {
            return Err(Error::from(E_POINTER));
        };
        let Some(out_media) = (*out_desc).pFormat.as_ref() else {
            return Err(Error::from(E_POINTER));
        };

        let mut in_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
        let mut out_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
        in_media.GetUncompressedAudioFormat(&mut in_fmt)?;
        out_media.GetUncompressedAudioFormat(&mut out_fmt)?;

        let Some(sample_fmt) = Self::detect_sample_format(&in_fmt) else {
            debug_log("LockForProcess REJECTED unsupported format");
            return Err(Error::from(APOERR_FORMAT_NOT_SUPPORTED));
        };

        if in_fmt.dwSamplesPerFrame != out_fmt.dwSamplesPerFrame
            || in_fmt.dwBytesPerSampleContainer != out_fmt.dwBytesPerSampleContainer
            || (in_fmt.fFramesPerSecond - out_fmt.fFramesPerSecond).abs() > 0.5
        {
            return Err(Error::from(APOERR_FORMAT_NOT_SUPPORTED));
        }

        let channels = in_fmt.dwSamplesPerFrame;
        let sample_rate = in_fmt.fFramesPerSecond.round() as u32;
        let max_frames = (*in_desc).u32MaxFrameCount.min((*out_desc).u32MaxFrameCount);
        let max_samples = (max_frames as usize).saturating_mul(channels as usize);

        let rt = &mut *self.rt.get();
        rt.prepare_for_frames(max_samples);
        match ShmClient::try_open_at(DEFAULT_SHM_FILE_PATH) {
            Ok(shm) => {
                shm.publish_format(sample_rate, channels);
                rt.last_heartbeat = shm.heartbeat();
                rt.shm = Some(shm);
                debug_log(&format!(
                    "LockForProcess OK: {:?} {} Hz / {} ch, max_frames={}, SHM=CONNECTED",
                    sample_fmt, sample_rate, channels, max_frames
                ));
            }
            Err(reason) => {
                rt.shm = None;
                debug_log(&format!(
                    "LockForProcess OK: {:?} {} Hz / {} ch, max_frames={}, SHM=NOT_READY ({})",
                    sample_fmt, sample_rate, channels, max_frames, reason
                ));
            }
        }

        let mut guard = self.locked_format.lock().unwrap();
        *guard = Some(LockedFormat {
            sample_rate,
            channels,
            sample_fmt,
        });
        Ok(())
    }

    fn unlock_for_process(&self) -> Result<()> {
        debug_log("UnlockForProcess");
        let mut guard = self.locked_format.lock().unwrap();
        *guard = None;
        unsafe {
            let rt = &mut *self.rt.get();
            rt.shm = None;
        }
        Ok(())
    }

    fn apo_process(
        &self,
        u32numinputconnections: u32,
        ppinputconnections: *const *const APO_CONNECTION_PROPERTY,
        u32numoutputconnections: u32,
        ppoutputconnections: *mut *mut APO_CONNECTION_PROPERTY,
    ) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if u32numinputconnections == 0
                || u32numoutputconnections == 0
                || ppinputconnections.is_null()
                || ppoutputconnections.is_null()
            {
                return;
            }

            unsafe {
                let in_prop_ptr = *ppinputconnections;
                let out_prop_ptr = *ppoutputconnections;
                if in_prop_ptr.is_null() || out_prop_ptr.is_null() {
                    return;
                }

                let in_prop = &*in_prop_ptr;
                let out_prop = &mut *out_prop_ptr;

                let frames = in_prop.u32ValidFrameCount;
                out_prop.u32ValidFrameCount = frames;

                if frames == 0 || in_prop.pBuffer == 0 || out_prop.pBuffer == 0 {
                    out_prop.u32BufferFlags = BUFFER_SILENT;
                    return;
                }

                let locked = match self.locked_format.try_lock() {
                    Ok(guard) => match *guard {
                        Some(fmt) => fmt,
                        None => return,
                    },
                    Err(_) => return,
                };

                let channels = locked.channels as usize;
                let sample_rate = locked.sample_rate;
                let sample_count = (frames as usize).saturating_mul(channels);
                let in_place = in_prop.pBuffer == out_prop.pBuffer;
                let is_silent = in_prop.u32BufferFlags == BUFFER_SILENT;

                let rt = &mut *self.rt.get();

                if rt.shm.is_none() {
                    if rt.reconnect_backoff == 0 {
                        if let Some(shm) = ShmClient::try_open_default() {
                            shm.publish_format(sample_rate, channels as u32);
                            rt.last_heartbeat = shm.heartbeat();
                            rt.stale_callbacks = 0;
                            rt.shm = Some(shm);
                        }
                        rt.reconnect_backoff = 30;
                    } else {
                        rt.reconnect_backoff -= 1;
                    }
                }

                let mut active_mode = false;
                if let Some(ref shm) = rt.shm {
                    if !shm.is_valid() {
                        rt.shm = None;
                    } else {
                        shm.note_apo_callback();
                        let hb = shm.heartbeat();
                        if hb != rt.last_heartbeat {
                            rt.last_heartbeat = hb;
                            rt.stale_callbacks = 0;
                        } else {
                            rt.stale_callbacks = rt.stale_callbacks.saturating_add(1);
                        }

                        if rt.stale_callbacks < MAX_STALE_CALLBACKS
                            && shm.mode() == ApoMode::Active
                        {
                            active_mode = true;
                        }
                    }
                }

                let fits_scratch = sample_count <= rt.scratch_input.len()
                    && sample_count <= rt.scratch_processed.len();

                if (!active_mode && rt.mix <= 0.0) || !fits_scratch {
                    match locked.sample_fmt {
                        SampleFormat::F32 => {
                            let in_ptr = in_prop.pBuffer as *const f32;
                            let out_ptr = out_prop.pBuffer as *mut f32;
                            if is_silent {
                                std::slice::from_raw_parts_mut(out_ptr, sample_count).fill(0.0);
                                out_prop.u32BufferFlags = BUFFER_SILENT;
                            } else if !in_place {
                                ptr::copy_nonoverlapping(in_ptr, out_ptr, sample_count);
                                out_prop.u32BufferFlags = BUFFER_VALID;
                            } else {
                                out_prop.u32BufferFlags = BUFFER_VALID;
                            }
                        }
                        SampleFormat::I16 => {
                            let in_ptr = in_prop.pBuffer as *const i16;
                            let out_ptr = out_prop.pBuffer as *mut i16;
                            if is_silent {
                                std::slice::from_raw_parts_mut(out_ptr, sample_count).fill(0);
                                out_prop.u32BufferFlags = BUFFER_SILENT;
                            } else if !in_place {
                                ptr::copy_nonoverlapping(in_ptr, out_ptr, sample_count);
                                out_prop.u32BufferFlags = BUFFER_VALID;
                            } else {
                                out_prop.u32BufferFlags = BUFFER_VALID;
                            }
                        }
                    }
                    rt.was_active = false;
                    rt.primed = false;
                    rt.mix = 0.0;
                    return;
                }

                if is_silent {
                    rt.scratch_input[..sample_count].fill(0.0);
                } else {
                    match locked.sample_fmt {
                        SampleFormat::F32 => {
                            let in_slice = std::slice::from_raw_parts(
                                in_prop.pBuffer as *const f32,
                                sample_count,
                            );
                            rt.scratch_input[..sample_count].copy_from_slice(in_slice);
                        }
                        SampleFormat::I16 => {
                            let in_slice = std::slice::from_raw_parts(
                                in_prop.pBuffer as *const i16,
                                sample_count,
                            );
                            for (dst, &src) in
                                rt.scratch_input[..sample_count].iter_mut().zip(in_slice.iter())
                            {
                                *dst = (src as f32) / 32768.0;
                            }
                        }
                    }
                }

                let mut target_mix = 0.0f32;
                let mut have_processed = false;

                let instance_id = self as *const _ as usize;

                if active_mode {
                    if let Some(ref shm) = rt.shm {
                        rt.was_active = true;
                        let dst_buf = &mut rt.scratch_processed[..sample_count];
                        if let Ok(mut hub) = broadcast_hub().lock() {
                            hub.process_active(
                                instance_id,
                                shm,
                                &rt.scratch_input[..sample_count],
                                dst_buf,
                                sample_rate,
                                channels as u32,
                            );
                        } else {
                            dst_buf.fill(0.0);
                        }
                        have_processed = true;
                        target_mix = 1.0;
                    }
                } else {
                    if rt.was_active {
                        if let Ok(mut hub) = broadcast_hub().lock() {
                            hub.on_bypass(instance_id);
                        }
                    }
                    rt.was_active = false;
                    rt.primed = false;
                    rt.scratch_processed[..sample_count]
                        .copy_from_slice(&rt.scratch_input[..sample_count]);
                }

                let fade_frames = (sample_rate as f32 * 0.010).max(64.0);
                let mix_step = 1.0 / fade_frames;

                if !have_processed && rt.mix <= 0.0 {
                    write_output_samples(
                        out_prop.pBuffer,
                        locked.sample_fmt,
                        &rt.scratch_input[..sample_count],
                    );
                    out_prop.u32BufferFlags = if is_silent {
                        BUFFER_SILENT
                    } else {
                        BUFFER_VALID
                    };
                    return;
                }

                for frame in 0..(frames as usize) {
                    if rt.mix < target_mix {
                        rt.mix = (rt.mix + mix_step).min(target_mix);
                    } else if rt.mix > target_mix {
                        rt.mix = (rt.mix - mix_step).max(target_mix);
                    }
                    let m = rt.mix;
                    let inv = 1.0 - m;
                    let base = frame * channels;
                    for ch in 0..channels {
                        let idx = base + ch;
                        rt.scratch_processed[idx] =
                            rt.scratch_input[idx] * inv + rt.scratch_processed[idx] * m;
                    }
                }

                write_output_samples(
                    out_prop.pBuffer,
                    locked.sample_fmt,
                    &rt.scratch_processed[..sample_count],
                );
                out_prop.u32BufferFlags = BUFFER_VALID;
            }
        }));
    }
}

impl Drop for VoIceChangeApoState {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::SeqCst);
    }
}

// ============================================================================
// Стандартная COM-агрегация (обязательное требование audiodg.exe)
// ============================================================================

#[repr(C)]
struct UnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct ApoVtbl {
    base: UnknownVtbl,
    reset: unsafe extern "system" fn(*mut c_void) -> HRESULT,
    get_latency: unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
    get_registration_properties:
        unsafe extern "system" fn(*mut c_void, *mut *mut APO_REG_PROPERTIES) -> HRESULT,
    initialize: unsafe extern "system" fn(*mut c_void, u32, *const u8) -> HRESULT,
    is_input_format_supported:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    is_output_format_supported:
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut *mut c_void) -> HRESULT,
    get_input_channel_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> HRESULT,
}

#[repr(C)]
struct ApoCfgVtbl {
    base: UnknownVtbl,
    lock_for_process: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const *const APO_CONNECTION_DESCRIPTOR,
        u32,
        *const *const APO_CONNECTION_DESCRIPTOR,
    ) -> HRESULT,
    unlock_for_process: unsafe extern "system" fn(*mut c_void) -> HRESULT,
}

#[repr(C)]
struct ApoRtVtbl {
    base: UnknownVtbl,
    apo_process: unsafe extern "system" fn(
        *mut c_void,
        u32,
        *const *const APO_CONNECTION_PROPERTY,
        u32,
        *mut *mut APO_CONNECTION_PROPERTY,
    ),
    calc_input_frames: unsafe extern "system" fn(*mut c_void, u32) -> u32,
    calc_output_frames: unsafe extern "system" fn(*mut c_void, u32) -> u32,
}

#[repr(C)]
struct ApoFx2Vtbl {
    base: UnknownVtbl,
    get_effects_list:
        unsafe extern "system" fn(*mut c_void, *mut *mut GUID, *mut u32, HANDLE) -> HRESULT,
}

#[repr(C)]
pub struct AggregatedApo {
    vtbl_nd_unk: *const UnknownVtbl, // слот 0 (non-delegating IUnknown)
    vtbl_apo: *const ApoVtbl,        // слот 1 (IAudioProcessingObject)
    vtbl_cfg: *const ApoCfgVtbl,     // слот 2 (IAudioProcessingObjectConfiguration)
    vtbl_rt: *const ApoRtVtbl,       // слот 3 (IAudioProcessingObjectRT)
    vtbl_fx2: *const ApoFx2Vtbl,     // слот 4 (IAudioSystemEffects / IAudioSystemEffects2)
    ref_count: AtomicU32,
    controlling_unk: *mut c_void,
    inner: VoIceChangeApoState,
}

impl AggregatedApo {
    /// Создаёт COM-объект с поддержкой агрегации (punk_outer = Some) и автономного режима (None).
    pub unsafe fn create_com_instance(
        punk_outer: Option<&IUnknown>,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> HRESULT {
        if ppv.is_null() || riid.is_null() {
            return E_POINTER;
        }
        *ppv = ptr::null_mut();

        if punk_outer.is_some() && *riid != IUnknown::IID {
            return windows::Win32::Foundation::CLASS_E_NOAGGREGATION;
        }

        let boxed = Box::new(Self {
            vtbl_nd_unk: &ND_UNK_VTBL,
            vtbl_apo: &APO_VTBL,
            vtbl_cfg: &APO_CFG_VTBL,
            vtbl_rt: &APO_RT_VTBL,
            vtbl_fx2: &APO_FX2_VTBL,
            ref_count: AtomicU32::new(1),
            controlling_unk: ptr::null_mut(),
            inner: VoIceChangeApoState::new(),
        });

        let raw = Box::into_raw(boxed);
        let nd_ptr = raw as *mut c_void;

        (*raw).controlling_unk = match punk_outer {
            Some(outer) => outer.as_raw(),
            None => nd_ptr,
        };

        if punk_outer.is_some() {
            // При агрегации возвращаем non-delegating IUnknown с ref_count = 1.
            *ppv = nd_ptr;
            S_OK
        } else {
            // Без агрегации запрашиваем нужный интерфейс и отпускаем временную ссылку создания.
            let hr = nd_query_interface(nd_ptr, riid, ppv);
            nd_release(nd_ptr);
            hr
        }
    }
}

#[inline]
unsafe fn obj_from_slot<const SLOT: usize>(this: *mut c_void) -> &'static AggregatedApo {
    &*((this as *mut *const c_void).sub(SLOT) as *const AggregatedApo)
}

// --- Non-delegating IUnknown (слот 0) ---

unsafe extern "system" fn nd_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    if ppv.is_null() || riid.is_null() {
        return E_POINTER;
    }
    *ppv = ptr::null_mut();

    let obj = this as *mut AggregatedApo;
    let id = *riid;

    if id == IUnknown::IID {
        *ppv = (&raw mut (*obj).vtbl_nd_unk) as *mut c_void;
        nd_add_ref(this);
        return S_OK;
    }

    let iface_ptr = if id == IAudioProcessingObject::IID {
        (&raw mut (*obj).vtbl_apo) as *mut c_void
    } else if id == IAudioProcessingObjectConfiguration::IID {
        (&raw mut (*obj).vtbl_cfg) as *mut c_void
    } else if id == IAudioProcessingObjectRT::IID {
        (&raw mut (*obj).vtbl_rt) as *mut c_void
    } else if id == IAudioSystemEffects::IID || id == IAudioSystemEffects2::IID {
        (&raw mut (*obj).vtbl_fx2) as *mut c_void
    } else {
        return E_NOINTERFACE;
    };

    *ppv = iface_ptr;
    // По спецификации COM-агрегации возвращённые интерфейсы делегируют Release внешнему unknown,
    // поэтому AddRef вызывается через controlling_unk.
    let ctrl = (*obj).controlling_unk;
    let vtbl = *(ctrl as *const *const UnknownVtbl);
    ((*vtbl).add_ref)(ctrl);
    S_OK
}

unsafe extern "system" fn nd_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const AggregatedApo);
    obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn nd_release(this: *mut c_void) -> u32 {
    let obj = this as *mut AggregatedApo;
    let prev = (*obj).ref_count.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        fence(Ordering::Acquire);
        drop(Box::from_raw(obj));
        0
    } else {
        prev - 1
    }
}

// --- Delegating IUnknown (слоты 1..4) ---

unsafe extern "system" fn del_query_interface<const SLOT: usize>(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    let ctrl = obj_from_slot::<SLOT>(this).controlling_unk;
    let vtbl = *(ctrl as *const *const UnknownVtbl);
    ((*vtbl).query_interface)(ctrl, riid, ppv)
}

unsafe extern "system" fn del_add_ref<const SLOT: usize>(this: *mut c_void) -> u32 {
    let ctrl = obj_from_slot::<SLOT>(this).controlling_unk;
    let vtbl = *(ctrl as *const *const UnknownVtbl);
    ((*vtbl).add_ref)(ctrl)
}

unsafe extern "system" fn del_release<const SLOT: usize>(this: *mut c_void) -> u32 {
    let ctrl = obj_from_slot::<SLOT>(this).controlling_unk;
    let vtbl = *(ctrl as *const *const UnknownVtbl);
    ((*vtbl).release)(ctrl)
}

// --- Thunks IAudioProcessingObject (слот 1) ---

unsafe extern "system" fn apo_reset(this: *mut c_void) -> HRESULT {
    match obj_from_slot::<1>(this).inner.reset() {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn apo_get_latency(_this: *mut c_void, ptime: *mut i64) -> HRESULT {
    if ptime.is_null() {
        return E_POINTER;
    }
    *ptime = 0;
    S_OK
}

unsafe extern "system" fn apo_get_reg_props(
    this: *mut c_void,
    pp_props: *mut *mut APO_REG_PROPERTIES,
) -> HRESULT {
    if pp_props.is_null() {
        return E_POINTER;
    }
    *pp_props = ptr::null_mut();
    match obj_from_slot::<1>(this).inner.get_registration_properties() {
        Ok(p) => {
            *pp_props = p;
            S_OK
        }
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn apo_initialize(
    _this: *mut c_void,
    cb_data_size: u32,
    _pby_data: *const u8,
) -> HRESULT {
    debug_log(&format!("Initialize(cb_data_size={})", cb_data_size));
    S_OK
}

unsafe extern "system" fn apo_is_input_format_supported(
    this: *mut c_void,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    obj_from_slot::<1>(this).inner.is_format_supported(
        "IsInputFormatSupported",
        p_opposite,
        p_requested,
        pp_supported,
    )
}

unsafe extern "system" fn apo_is_output_format_supported(
    this: *mut c_void,
    p_opposite: *mut c_void,
    p_requested: *mut c_void,
    pp_supported: *mut *mut c_void,
) -> HRESULT {
    obj_from_slot::<1>(this).inner.is_format_supported(
        "IsOutputFormatSupported",
        p_opposite,
        p_requested,
        pp_supported,
    )
}

unsafe extern "system" fn apo_get_input_channel_count(
    this: *mut c_void,
    pu32_channels: *mut u32,
) -> HRESULT {
    if pu32_channels.is_null() {
        return E_POINTER;
    }
    let guard = obj_from_slot::<1>(this).inner.locked_format.lock().unwrap();
    *pu32_channels = guard.map(|f| f.channels).unwrap_or(1);
    S_OK
}

// --- Thunks IAudioProcessingObjectConfiguration (слот 2) ---

unsafe extern "system" fn cfg_lock_for_process(
    this: *mut c_void,
    u32_in: u32,
    pp_in: *const *const APO_CONNECTION_DESCRIPTOR,
    u32_out: u32,
    pp_out: *const *const APO_CONNECTION_DESCRIPTOR,
) -> HRESULT {
    match obj_from_slot::<2>(this)
        .inner
        .lock_for_process(u32_in, pp_in, u32_out, pp_out)
    {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

unsafe extern "system" fn cfg_unlock_for_process(this: *mut c_void) -> HRESULT {
    match obj_from_slot::<2>(this).inner.unlock_for_process() {
        Ok(()) => S_OK,
        Err(e) => e.code(),
    }
}

// --- Thunks IAudioProcessingObjectRT (слот 3) ---

unsafe extern "system" fn rt_apo_process(
    this: *mut c_void,
    u32_in: u32,
    pp_in: *const *const APO_CONNECTION_PROPERTY,
    u32_out: u32,
    pp_out: *mut *mut APO_CONNECTION_PROPERTY,
) {
    obj_from_slot::<3>(this)
        .inner
        .apo_process(u32_in, pp_in, u32_out, pp_out);
}

unsafe extern "system" fn rt_calc_input_frames(_this: *mut c_void, out_frames: u32) -> u32 {
    out_frames
}

unsafe extern "system" fn rt_calc_output_frames(_this: *mut c_void, in_frames: u32) -> u32 {
    in_frames
}

// --- Thunks IAudioSystemEffects2 (слот 4) ---

unsafe extern "system" fn fx2_get_effects_list(
    _this: *mut c_void,
    pp_effects_ids: *mut *mut GUID,
    pc_effects: *mut u32,
    _event: HANDLE,
) -> HRESULT {
    if pp_effects_ids.is_null() || pc_effects.is_null() {
        return E_POINTER;
    }
    *pp_effects_ids = ptr::null_mut();
    *pc_effects = 0;
    S_OK
}

// --- Статические vtable ---

static ND_UNK_VTBL: UnknownVtbl = UnknownVtbl {
    query_interface: nd_query_interface,
    add_ref: nd_add_ref,
    release: nd_release,
};

static APO_VTBL: ApoVtbl = ApoVtbl {
    base: UnknownVtbl {
        query_interface: del_query_interface::<1>,
        add_ref: del_add_ref::<1>,
        release: del_release::<1>,
    },
    reset: apo_reset,
    get_latency: apo_get_latency,
    get_registration_properties: apo_get_reg_props,
    initialize: apo_initialize,
    is_input_format_supported: apo_is_input_format_supported,
    is_output_format_supported: apo_is_output_format_supported,
    get_input_channel_count: apo_get_input_channel_count,
};

static APO_CFG_VTBL: ApoCfgVtbl = ApoCfgVtbl {
    base: UnknownVtbl {
        query_interface: del_query_interface::<2>,
        add_ref: del_add_ref::<2>,
        release: del_release::<2>,
    },
    lock_for_process: cfg_lock_for_process,
    unlock_for_process: cfg_unlock_for_process,
};

static APO_RT_VTBL: ApoRtVtbl = ApoRtVtbl {
    base: UnknownVtbl {
        query_interface: del_query_interface::<3>,
        add_ref: del_add_ref::<3>,
        release: del_release::<3>,
    },
    apo_process: rt_apo_process,
    calc_input_frames: rt_calc_input_frames,
    calc_output_frames: rt_calc_output_frames,
};

static APO_FX2_VTBL: ApoFx2Vtbl = ApoFx2Vtbl {
    base: UnknownVtbl {
        query_interface: del_query_interface::<4>,
        add_ref: del_add_ref::<4>,
        release: del_release::<4>,
    },
    get_effects_list: fx2_get_effects_list,
};

unsafe fn write_output_samples(out_buf: usize, fmt: SampleFormat, src: &[f32]) {
    match fmt {
        SampleFormat::F32 => {
            let out_slice = std::slice::from_raw_parts_mut(out_buf as *mut f32, src.len());
            out_slice.copy_from_slice(src);
        }
        SampleFormat::I16 => {
            let out_slice = std::slice::from_raw_parts_mut(out_buf as *mut i16, src.len());
            for (dst, &v) in out_slice.iter_mut().zip(src.iter()) {
                *dst = (v.clamp(-1.0, 1.0) * 32767.0) as i16;
            }
        }
    }
}

fn write_wide_fixed<const N: usize>(dst: &mut [u16; N], text: &str) {
    for (i, code_unit) in text.encode_utf16().take(N.saturating_sub(1)).enumerate() {
        dst[i] = code_unit;
    }
    dst[N - 1] = 0;
}

const BROADCAST_RING_CAP: usize = 48_000 * 2; // ~2 сек @ 48 кГц моно

#[derive(Clone, Copy)]
struct ReaderSlot {
    id: usize,
    read_pos: u64,
    last_tick: u64,
    primed: bool,
    last_sample: f32,
}

impl ReaderSlot {
    const EMPTY: Self = Self {
        id: 0,
        read_pos: 0,
        last_tick: 0,
        primed: false,
        last_sample: 0.0,
    };
}

struct BroadcastHub {
    master_id: usize,
    master_last_tick: u64,
    global_tick: u64,
    write_pos: u64,
    ring: Vec<f32>,
    tmp_pop: Vec<f32>,
    readers: [ReaderSlot; 16],
}

impl BroadcastHub {
    fn new() -> Self {
        Self {
            master_id: 0,
            master_last_tick: 0,
            global_tick: 0,
            write_pos: 0,
            ring: vec![0.0; BROADCAST_RING_CAP],
            tmp_pop: vec![0.0; 4096],
            readers: [ReaderSlot::EMPTY; 16],
        }
    }

    fn process_active(
        &mut self,
        instance_id: usize,
        shm: &apo_ipc::ShmClient,
        input: &[f32],
        output: &mut [f32],
        sample_rate: u32,
        channels: u32,
    ) {
        self.global_tick = self.global_tick.wrapping_add(1);

        // 1. Только один экземпляр APO (Master) пишет в mic_ring и забирает выход из proc_ring.
        // Увеличен запас stale до 45 тиков (~450 мс), чтобы CS2 + Discord не отбирали Master посреди фразы.
        let master_stale = self.global_tick.wrapping_sub(self.master_last_tick) > 45;
        if self.master_id == 0 || self.master_id == instance_id || master_stale {
            if self.master_id != instance_id {
                self.master_id = instance_id;
                shm.clear_buffers();
                shm.publish_format(sample_rate, channels);
            }
            self.master_last_tick = self.global_tick;

            shm.push_mic_samples(input);

            // Одиночный неблокирующий pop (без лишней второй итерации, которая накручивала shm_underruns!)
            let popped = shm.pop_processed_samples(&mut self.tmp_pop);
            for &s in &self.tmp_pop[..popped] {
                let idx = (self.write_pos as usize) % BROADCAST_RING_CAP;
                self.ring[idx] = s;
                self.write_pos = self.write_pos.wrapping_add(1);
            }
        }

        // Очищаем слоты давно закрытых приложений (> 120 тиков без активности).
        for slot in &mut self.readers {
            if slot.id != 0 && self.global_tick.wrapping_sub(slot.last_tick) > 120 {
                *slot = ReaderSlot::EMPTY;
            }
        }

        // 2. Каждый экземпляр (CS2, Discord, Telegram, OBS) читает по личному курсору с 30-мс подушкой.
        let need = output.len() as u64;
        let cushion = need.saturating_mul(3); // ~30 мс запас под активной игровой нагрузкой
        let slot_idx = self
            .readers
            .iter()
            .position(|s| s.id == instance_id)
            .or_else(|| self.readers.iter().position(|s| s.id == 0))
            .unwrap_or(0);

        let slot = &mut self.readers[slot_idx];
        if slot.id != instance_id {
            *slot = ReaderSlot {
                id: instance_id,
                read_pos: self.write_pos,
                last_tick: self.global_tick,
                primed: false,
                last_sample: 0.0,
            };
        }
        slot.last_tick = self.global_tick;

        if !slot.primed {
            if self.write_pos.saturating_sub(slot.read_pos) >= cushion {
                slot.read_pos = self.write_pos.saturating_sub(cushion);
                slot.primed = true;
            } else {
                output.fill(0.0);
                return;
            }
        }

        let avail = self.write_pos.saturating_sub(slot.read_pos);
        // Если буфер уплыл больше чем на ~150 мс — мягко подтягиваем к актуальной 30-мс подушке.
        if avail > need.saturating_mul(15) {
            slot.read_pos = self.write_pos.saturating_sub(cushion);
        }

        let avail = self.write_pos.saturating_sub(slot.read_pos);
        if avail >= need {
            let mut last = slot.last_sample;
            for s in output.iter_mut() {
                let idx = (slot.read_pos as usize) % BROADCAST_RING_CAP;
                let v = self.ring[idx];
                *s = v;
                last = v;
                slot.read_pos = slot.read_pos.wrapping_add(1);
            }
            slot.last_sample = last;
        } else {
            // При редком underrun плавно затухаем без щелчка и не сбрасываем primed на одиночном промахе
            let mut last = slot.last_sample;
            for s in output.iter_mut() {
                last *= 0.94;
                *s = last;
            }
            slot.last_sample = last;
            slot.read_pos = self.write_pos;
        }
    }

    fn on_bypass(&mut self, instance_id: usize) {
        if self.master_id == instance_id {
            self.master_id = 0;
        }
        for slot in &mut self.readers {
            if slot.id == instance_id {
                *slot = ReaderSlot::EMPTY;
            }
        }
    }
}

fn broadcast_hub() -> &'static std::sync::Mutex<BroadcastHub> {
    static HUB: OnceLock<std::sync::Mutex<BroadcastHub>> = OnceLock::new();
    HUB.get_or_init(|| std::sync::Mutex::new(BroadcastHub::new()))
}
