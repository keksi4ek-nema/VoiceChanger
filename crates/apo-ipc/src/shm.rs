use std::fs::{self, File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{fence, Ordering};

use windows::core::{Error, Result, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

use crate::layout::{
    ApoMode, SharedAudioRegion, DEFAULT_SHM_FILE_PATH, RING_CAPACITY_SAMPLES, SHM_MAGIC,
    SHM_VERSION,
};
use crate::ring::SpscRingView;

/// FILE_SHARE_READ (1) | FILE_SHARE_WRITE (2) | FILE_SHARE_DELETE (4)
const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;

struct MappedRegion {
    _file: File,
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl MappedRegion {
    unsafe fn region_mut(&self) -> &mut SharedAudioRegion {
        &mut *(self.view.Value as *mut SharedAudioRegion)
    }

    unsafe fn region(&self) -> &SharedAudioRegion {
        &*(self.view.Value as *const SharedAudioRegion)
    }
}

impl Drop for MappedRegion {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

unsafe impl Send for MappedRegion {}
unsafe impl Sync for MappedRegion {}

/// Сводка диагностики обмена между audiodg.exe (APO) и основным процессом.
#[derive(Debug, Clone, Copy)]
pub struct ShmDiagnostics {
    pub sample_rate: u32,
    pub channels: u32,
    pub mode: ApoMode,
    pub apo_callbacks: u64,
    pub overruns: u64,
    pub underruns: u64,
}

/// Серверная сторона Shared Memory (основное приложение VoIceChange Manager).
pub struct ShmServer {
    mapped: MappedRegion,
}

impl ShmServer {
    pub fn create_default() -> Result<Self> {
        Self::create_at(DEFAULT_SHM_FILE_PATH)
    }

    pub fn create_at<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        let size = std::mem::size_of::<SharedAudioRegion>();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .share_mode(FILE_SHARE_ALL)
            .open(path)
            .map_err(|e| Error::new(E_FAIL, format!("Не удалось открыть {}: {}", path.display(), e)))?;

        if file.metadata().map(|m| m.len()).unwrap_or(0) < size as u64 {
            file.set_len(size as u64).map_err(|e| {
                Error::new(
                    E_FAIL,
                    format!("Не удалось задать размер {}: {}", path.display(), e),
                )
            })?;
        }

        let size_high = ((size as u64) >> 32) as u32;
        let size_low = (size as u64 & 0xFFFF_FFFF) as u32;

        unsafe {
            let handle = CreateFileMappingW(
                HANDLE(file.as_raw_handle()),
                None,
                PAGE_READWRITE,
                size_high,
                size_low,
                PCWSTR::null(),
            )?;

            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size);
            if view.Value.is_null() {
                let err = Error::from_win32();
                let _ = CloseHandle(handle);
                return Err(err);
            }

            ptr::write_bytes(view.Value, 0, size);

            let mapped = MappedRegion {
                _file: file,
                handle,
                view,
            };
            let reg = mapped.region_mut();
            reg.header.version = SHM_VERSION;
            reg.header.capacity_samples = RING_CAPACITY_SAMPLES as u32;
            reg.header.sample_rate.store(48_000, Ordering::Relaxed);
            reg.header.channels.store(2, Ordering::Relaxed);
            reg.header.mode.store(ApoMode::Bypass as u32, Ordering::Relaxed);
            reg.header.engine_heartbeat.store(1, Ordering::Relaxed);

            fence(Ordering::Release);
            reg.header.magic.store(SHM_MAGIC, Ordering::Release);

            Ok(Self { mapped })
        }
    }

    #[inline]
    pub fn set_mode(&self, mode: ApoMode) {
        unsafe {
            self.mapped
                .region()
                .header
                .mode
                .store(mode as u32, Ordering::Release);
        }
    }

    #[inline]
    pub fn tick_heartbeat(&self) -> u64 {
        unsafe {
            self.mapped
                .region()
                .header
                .engine_heartbeat
                .fetch_add(1, Ordering::AcqRel)
                + 1
        }
    }

    #[inline]
    pub fn audio_format(&self) -> (u32, u32) {
        unsafe {
            let hdr = &self.mapped.region().header;
            (
                hdr.sample_rate.load(Ordering::Acquire),
                hdr.channels.load(Ordering::Acquire),
            )
        }
    }

    #[inline]
    pub fn read_mic_samples(&self, dst: &mut [f32]) -> usize {
        unsafe {
            let reg = self.mapped.region_mut();
            let ring = SpscRingView::new(
                &reg.mic_to_engine_cursors,
                &mut reg.mic_to_engine_data,
            );
            ring.pop(dst)
        }
    }

    #[inline]
    pub fn write_processed_samples(&self, src: &[f32]) -> usize {
        unsafe {
            let reg = self.mapped.region_mut();
            let mut ring = SpscRingView::new(
                &reg.engine_to_mic_cursors,
                &mut reg.engine_to_mic_data,
            );
            ring.push(src)
        }
    }

    pub fn diagnostics(&self) -> ShmDiagnostics {
        unsafe {
            let hdr = &self.mapped.region().header;
            ShmDiagnostics {
                sample_rate: hdr.sample_rate.load(Ordering::Acquire),
                channels: hdr.channels.load(Ordering::Acquire),
                mode: ApoMode::from_u32(hdr.mode.load(Ordering::Acquire)),
                apo_callbacks: hdr.apo_callbacks.load(Ordering::Relaxed),
                overruns: hdr.overrun_count.load(Ordering::Relaxed),
                underruns: hdr.underrun_count.load(Ordering::Relaxed),
            }
        }
    }
}

impl Drop for ShmServer {
    fn drop(&mut self) {
        unsafe {
            self.mapped.region().header.magic.store(0, Ordering::Release);
        }
    }
}

/// Клиентская сторона Shared Memory (внутри voicechange-apo.dll в audiodg.exe).
pub struct ShmClient {
    mapped: MappedRegion,
}

impl ShmClient {
    pub fn try_open_default() -> Option<Self> {
        Self::try_open_at(DEFAULT_SHM_FILE_PATH).ok()
    }

    pub fn try_open_at<P: AsRef<Path>>(path: P) -> std::result::Result<Self, String> {
        let path = path.as_ref();
        let size = std::mem::size_of::<SharedAudioRegion>();

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(false)
            .share_mode(FILE_SHARE_ALL)
            .open(path)
            .map_err(|e| format!("open failed ({}): {}", path.display(), e))?;

        let file_len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if file_len < size as u64 {
            return Err(format!("file too small: {} < {}", file_len, size));
        }

        let size_high = ((size as u64) >> 32) as u32;
        let size_low = (size as u64 & 0xFFFF_FFFF) as u32;

        unsafe {
            let handle = CreateFileMappingW(
                HANDLE(file.as_raw_handle()),
                None,
                PAGE_READWRITE,
                size_high,
                size_low,
                PCWSTR::null(),
            )
            .map_err(|e| format!("CreateFileMappingW failed: {}", e))?;

            let view = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size);
            if view.Value.is_null() {
                let err = Error::from_win32();
                let _ = CloseHandle(handle);
                return Err(format!("MapViewOfFile failed: {}", err));
            }

            let mapped = MappedRegion {
                _file: file,
                handle,
                view,
            };
            let reg = mapped.region();

            let magic = reg.header.magic.load(Ordering::Acquire);
            if magic != SHM_MAGIC
                || reg.header.version != SHM_VERSION
                || reg.header.capacity_samples != RING_CAPACITY_SAMPLES as u32
            {
                return Err(format!(
                    "header not active (magic=0x{:08X}, ver={})",
                    magic, reg.header.version
                ));
            }

            Ok(Self { mapped })
        }
    }

    #[inline]
    pub fn is_valid(&self) -> bool {
        unsafe {
            self.mapped.region().header.magic.load(Ordering::Acquire) == SHM_MAGIC
        }
    }

    #[inline]
    pub fn mode(&self) -> ApoMode {
        unsafe {
            let raw = self.mapped.region().header.mode.load(Ordering::Acquire);
            ApoMode::from_u32(raw)
        }
    }

    #[inline]
    pub fn heartbeat(&self) -> u64 {
        unsafe {
            self.mapped
                .region()
                .header
                .engine_heartbeat
                .load(Ordering::Acquire)
        }
    }

    #[inline]
    pub fn note_apo_callback(&self) {
        unsafe {
            self.mapped
                .region()
                .header
                .apo_callbacks
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn publish_format(&self, sample_rate: u32, channels: u32) {
        unsafe {
            let hdr = &self.mapped.region().header;
            hdr.sample_rate.store(sample_rate, Ordering::Release);
            hdr.channels.store(channels, Ordering::Release);
        }
    }

    #[inline]
    pub fn push_mic_samples(&self, src: &[f32]) -> usize {
        unsafe {
            let reg = self.mapped.region_mut();
            let mut ring = SpscRingView::new(
                &reg.mic_to_engine_cursors,
                &mut reg.mic_to_engine_data,
            );
            let written = ring.push(src);
            if written < src.len() {
                reg.header.overrun_count.fetch_add(1, Ordering::Relaxed);
            }
            written
        }
    }

    #[inline]
    pub fn pop_processed_samples(&self, dst: &mut [f32]) -> usize {
        unsafe {
            let reg = self.mapped.region_mut();
            let ring = SpscRingView::new(
                &reg.engine_to_mic_cursors,
                &mut reg.engine_to_mic_data,
            );
            let read = ring.pop(dst);
            if read < dst.len() {
                reg.header.underrun_count.fetch_add(1, Ordering::Relaxed);
            }
            read
        }
    }

    #[inline]
    pub fn available_processed_samples(&self) -> usize {
        unsafe {
            let reg = self.mapped.region_mut();
            let ring = SpscRingView::new(
                &reg.engine_to_mic_cursors,
                &mut reg.engine_to_mic_data,
            );
            ring.available_read()
        }
    }

    #[inline]
    pub fn clear_buffers(&self) {
        unsafe {
            let reg = self.mapped.region_mut();
            let in_ring = SpscRingView::new(
                &reg.mic_to_engine_cursors,
                &mut reg.mic_to_engine_data,
            );
            let out_ring = SpscRingView::new(
                &reg.engine_to_mic_cursors,
                &mut reg.engine_to_mic_data,
            );
            in_ring.reset();
            out_ring.reset();
        }
    }
}
