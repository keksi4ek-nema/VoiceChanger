use std::sync::atomic::{AtomicU32, AtomicU64};

/// Сигнатура инициализированной области Shared Memory ("VCAP").
pub const SHM_MAGIC: u32 = 0x5041_4356;
pub const SHM_VERSION: u32 = 3;

/// Файл для file-backed Shared Memory.
/// Работает напрямую через общие физические страницы RAM в Windows Memory Manager,
/// обходя изоляцию пространства имён Session 0 (audiodg.exe / LOCAL SERVICE) и Session 1 (User).
pub const DEFAULT_SHM_FILE_PATH: &str = r"C:\ProgramData\VoIceChange\ipc\audio_shm.bin";

/// Размер каждого кольцевого буфера в f32-сэмплах (должен быть степенью двойки).
/// 16384 сэмпла ≈ 170 мс для стерео 48 кГц.
pub const RING_CAPACITY_SAMPLES: usize = 16_384;
pub const RING_CAPACITY_MASK: u32 = (RING_CAPACITY_SAMPLES as u32) - 1;

/// Режим работы APO-моста.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApoMode {
    /// Слот 1: прозрачный проброс оригинального микрофона.
    Bypass = 0,
    /// Слоты 2–5: пересылка звука в VoIceChange Engine и приём обработанного потока.
    Active = 1,
}

impl ApoMode {
    #[inline]
    pub fn from_u32(val: u32) -> Self {
        match val {
            1 => Self::Active,
            _ => Self::Bypass,
        }
    }
}

/// Заголовок Shared Memory, выровненный по границе кэш-линии (64 байта).
#[repr(C, align(64))]
pub struct ShmHeader {
    /// Записывается последним с Ordering::Release после полной инициализации.
    pub magic: AtomicU32,
    pub version: u32,
    pub capacity_samples: u32,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU32,
    /// Текущий режим (ApoMode).
    pub mode: AtomicU32,
    /// Монотонно растущий счётчик жизни основного процесса (обновляется каждые ~5–20 мс).
    pub engine_heartbeat: AtomicU64,
    /// Счётчик вызовов APOProcess со стороны audiodg.exe.
    pub apo_callbacks: AtomicU64,
    /// Счётчик потерянных фреймов из-за переполнения буфера (диагностика).
    pub overrun_count: AtomicU64,
    /// Счётчик недогрузов обработанного буфера (диагностика).
    pub underrun_count: AtomicU64,
}

/// Указатели SPSC-кольца, разнесённые по отдельным кэш-линиям во избежание false sharing.
#[repr(C, align(64))]
pub struct RingCursors {
    pub write_idx: AtomicU32,
    _pad_write: [u8; 60],
    pub read_idx: AtomicU32,
    _pad_read: [u8; 60],
}

impl RingCursors {
    pub const fn new(write: u32, read: u32) -> Self {
        Self {
            write_idx: AtomicU32::new(write),
            _pad_write: [0; 60],
            read_idx: AtomicU32::new(read),
            _pad_read: [0; 60],
        }
    }
}

/// Полная разметка разделяемой памяти между audiodg.exe (APO) и VoIceChange Engine.
#[repr(C, align(64))]
pub struct SharedAudioRegion {
    pub header: ShmHeader,
    /// Направление: APO (микрофон) -> VoIceChange Engine.
    pub mic_to_engine_cursors: RingCursors,
    pub mic_to_engine_data: [f32; RING_CAPACITY_SAMPLES],
    /// Направление: VoIceChange Engine -> APO (выход в приложения).
    pub engine_to_mic_cursors: RingCursors,
    pub engine_to_mic_data: [f32; RING_CAPACITY_SAMPLES],
}
