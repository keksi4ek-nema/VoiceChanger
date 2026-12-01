//! Базовые автономные структуры телеметрии и статистики этапов аудиоконвейера.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};

/// Контур исполнения, для которого собирается телеметрия.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelemetryScope {
    Live,
    Studio,
    Bench,
}

impl TelemetryScope {
    pub const COUNT: usize = 3;
    pub const ALL: [TelemetryScope; Self::COUNT] = [
        TelemetryScope::Live,
        TelemetryScope::Studio,
        TelemetryScope::Bench,
    ];

    #[inline]
    pub const fn as_index(self) -> usize {
        match self {
            TelemetryScope::Live => 0,
            TelemetryScope::Studio => 1,
            TelemetryScope::Bench => 2,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            TelemetryScope::Live => "live",
            TelemetryScope::Studio => "studio",
            TelemetryScope::Bench => "bench",
        }
    }
}

/// Этапы аудиоконвейера для поэтапного профилирования.
#[allow(clippy::upper_case_acronyms)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TelemetryStage {
    Capture,
    DSP,
    ResamplingIn,
    ContentVec,
    F0,
    VcIndex,
    Generator,
    ResamplingOut,
    SOLA,
    Limiter,
    FIFO,
    Render,
}

impl TelemetryStage {
    pub const COUNT: usize = 12;
    pub const ALL: [TelemetryStage; Self::COUNT] = [
        TelemetryStage::Capture,
        TelemetryStage::DSP,
        TelemetryStage::ResamplingIn,
        TelemetryStage::ContentVec,
        TelemetryStage::F0,
        TelemetryStage::VcIndex,
        TelemetryStage::Generator,
        TelemetryStage::ResamplingOut,
        TelemetryStage::SOLA,
        TelemetryStage::Limiter,
        TelemetryStage::FIFO,
        TelemetryStage::Render,
    ];

    #[inline]
    pub const fn as_index(self) -> usize {
        match self {
            TelemetryStage::Capture => 0,
            TelemetryStage::DSP => 1,
            TelemetryStage::ResamplingIn => 2,
            TelemetryStage::ContentVec => 3,
            TelemetryStage::F0 => 4,
            TelemetryStage::VcIndex => 5,
            TelemetryStage::Generator => 6,
            TelemetryStage::ResamplingOut => 7,
            TelemetryStage::SOLA => 8,
            TelemetryStage::Limiter => 9,
            TelemetryStage::FIFO => 10,
            TelemetryStage::Render => 11,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            TelemetryStage::Capture => "Capture",
            TelemetryStage::DSP => "DSP",
            TelemetryStage::ResamplingIn => "ResamplingIn",
            TelemetryStage::ContentVec => "ContentVec",
            TelemetryStage::F0 => "F0",
            TelemetryStage::VcIndex => "VcIndex",
            TelemetryStage::Generator => "Generator",
            TelemetryStage::ResamplingOut => "ResamplingOut",
            TelemetryStage::SOLA => "SOLA",
            TelemetryStage::Limiter => "Limiter",
            TelemetryStage::FIFO => "FIFO",
            TelemetryStage::Render => "Render",
        }
    }
}

/// Исход выполнения операции на этапе конвейера.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StageOutcome {
    Ok,
    Error,
    Skipped,
}

/// Компактное событие одного этапа обработки аудиоблока (без кучных аллокаций).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StageEvent {
    pub block_id: u64,
    pub scope: TelemetryScope,
    pub stage: TelemetryStage,
    pub duration_us: u64,
    pub outcome: StageOutcome,
}

impl StageEvent {
    #[inline]
    pub const fn new(
        block_id: u64,
        scope: TelemetryScope,
        stage: TelemetryStage,
        duration_us: u64,
        outcome: StageOutcome,
    ) -> Self {
        Self {
            block_id,
            scope,
            stage,
            duration_us,
            outcome,
        }
    }
}

/// Размер кольцевого буфера измерений одного этапа по умолчанию.
pub const DEFAULT_STAGE_CAPACITY: usize = 1024;

/// Снимок агрегированной статистики одного этапа.
/// При отсутствии измерений длительности (`count == 0`) временные поля равны `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StageStatsSnapshot {
    pub count: u64,
    pub window_len: usize,
    pub capacity: usize,
    pub evicted: u64,
    pub mean_us: Option<f64>,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
    pub p99_us: Option<u64>,
    pub max_us: Option<u64>,
    pub errors: u64,
    pub skipped: u64,
}

impl StageStatsSnapshot {
    #[inline]
    pub const fn total_events(&self) -> u64 {
        self.count
            .saturating_add(self.errors)
            .saturating_add(self.skipped)
    }
}

/// Кольцевой буфер фиксированной ёмкости для статистики одного этапа.
#[derive(Debug, Clone)]
pub struct StageStats {
    samples: Vec<u64>,
    capacity: usize,
    len: usize,
    head: usize,
    count: u64,
    evicted: u64,
    errors: u64,
    skipped: u64,
}

impl StageStats {
    /// Создаёт хранилище статистики с фиксированной ёмкостью `capacity` (минимум 1).
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            samples: vec![0; cap],
            capacity: cap,
            len: 0,
            head: 0,
            count: 0,
            evicted: 0,
            errors: 0,
            skipped: 0,
        }
    }

    /// Фиксирует исход и продолжительность (в микросекундах) одного вызова этапа.
    /// Только `StageOutcome::Ok` добавляется в окно временных измерений.
    pub fn record(&mut self, duration_us: u64, outcome: StageOutcome) {
        match outcome {
            StageOutcome::Ok => {
                self.count = self.count.saturating_add(1);
                if self.len < self.capacity {
                    self.samples[self.len] = duration_us;
                    self.len += 1;
                } else {
                    self.samples[self.head] = duration_us;
                    self.head = (self.head + 1) % self.capacity;
                    self.evicted = self.evicted.saturating_add(1);
                }
            }
            StageOutcome::Error => {
                self.errors = self.errors.saturating_add(1);
            }
            StageOutcome::Skipped => {
                self.skipped = self.skipped.saturating_add(1);
            }
        }
    }

    /// Фиксирует `StageEvent` в хранилище.
    #[inline]
    pub fn record_event(&mut self, event: StageEvent) {
        self.record(event.duration_us, event.outcome);
    }

    /// Очищает накопленные измерения и счётчики без освобождения буфера.
    pub fn reset(&mut self) {
        self.len = 0;
        self.head = 0;
        self.count = 0;
        self.evicted = 0;
        self.errors = 0;
        self.skipped = 0;
    }

    /// Возвращает текущее содержимое кольцевого буфера от самого старого к самому новому.
    pub fn samples_in_order(&self) -> Vec<u64> {
        if self.len < self.capacity {
            self.samples[..self.len].to_vec()
        } else {
            let mut ordered = Vec::with_capacity(self.capacity);
            ordered.extend_from_slice(&self.samples[self.head..]);
            ordered.extend_from_slice(&self.samples[..self.head]);
            ordered
        }
    }

    /// Вычисляет агрегированный снимок статистики по текущему окну кольцевого буфера.
    pub fn snapshot(&self) -> StageStatsSnapshot {
        if self.len == 0 {
            return StageStatsSnapshot {
                count: self.count,
                window_len: 0,
                capacity: self.capacity,
                evicted: self.evicted,
                mean_us: None,
                p50_us: None,
                p95_us: None,
                p99_us: None,
                max_us: None,
                errors: self.errors,
                skipped: self.skipped,
            };
        }

        let active = &self.samples[..self.len];
        let sum: u128 = active.iter().map(|&v| v as u128).sum();
        let mean_us = (sum as f64) / (self.len as f64);

        let mut sorted = active.to_vec();
        sorted.sort_unstable();

        StageStatsSnapshot {
            count: self.count,
            window_len: self.len,
            capacity: self.capacity,
            evicted: self.evicted,
            mean_us: Some(mean_us),
            p50_us: Some(nearest_rank_percentile(&sorted, 50)),
            p95_us: Some(nearest_rank_percentile(&sorted, 95)),
            p99_us: Some(nearest_rank_percentile(&sorted, 99)),
            max_us: sorted.last().copied(),
            errors: self.errors,
            skipped: self.skipped,
        }
    }
}

impl Default for StageStats {
    fn default() -> Self {
        Self::new(DEFAULT_STAGE_CAPACITY)
    }
}

#[inline]
fn nearest_rank_percentile(sorted: &[u64], pct: u8) -> u64 {
    let n = sorted.len();
    let rank = ((n as u128) * (pct as u128)).div_ceil(100) as usize;
    let idx = rank.saturating_sub(1).min(n - 1);
    sorted[idx]
}

/// Автономное хранилище статистики по всем контурам (`TelemetryScope`) и этапам (`TelemetryStage`).
#[derive(Debug, Clone)]
pub struct TelemetryStore {
    scopes: [[StageStats; TelemetryStage::COUNT]; TelemetryScope::COUNT],
}

impl TelemetryStore {
    pub fn new(capacity_per_stage: usize) -> Self {
        let scopes =
            std::array::from_fn(|_| std::array::from_fn(|_| StageStats::new(capacity_per_stage)));
        Self { scopes }
    }

    #[inline]
    pub fn record(&mut self, event: StageEvent) {
        self.scopes[event.scope.as_index()][event.stage.as_index()].record_event(event);
    }

    #[inline]
    pub fn stage_stats(&self, scope: TelemetryScope, stage: TelemetryStage) -> &StageStats {
        &self.scopes[scope.as_index()][stage.as_index()]
    }

    #[inline]
    pub fn stage_snapshot(
        &self,
        scope: TelemetryScope,
        stage: TelemetryStage,
    ) -> StageStatsSnapshot {
        self.stage_stats(scope, stage).snapshot()
    }

    pub fn reset_scope(&mut self, scope: TelemetryScope) {
        for stage in &mut self.scopes[scope.as_index()] {
            stage.reset();
        }
    }
}

impl Default for TelemetryStore {
    fn default() -> Self {
        Self::new(DEFAULT_STAGE_CAPACITY)
    }
}

/// Детализированные подэтапы внутри измерения `TelemetryStage::F0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum F0SubStage {
    Mel,
    LockWait,
    OrtInference,
    Extraction,
    Decode,
    Quantize,
    Yin,
}

impl F0SubStage {
    pub const COUNT: usize = 7;
    pub const ALL: [F0SubStage; Self::COUNT] = [
        F0SubStage::Mel,
        F0SubStage::LockWait,
        F0SubStage::OrtInference,
        F0SubStage::Extraction,
        F0SubStage::Decode,
        F0SubStage::Quantize,
        F0SubStage::Yin,
    ];
    pub const RMVPE_STAGES: [F0SubStage; 6] = [
        F0SubStage::Mel,
        F0SubStage::LockWait,
        F0SubStage::OrtInference,
        F0SubStage::Extraction,
        F0SubStage::Decode,
        F0SubStage::Quantize,
    ];
    pub const YIN_STAGES: [F0SubStage; 2] = [F0SubStage::Yin, F0SubStage::Quantize];

    #[inline]
    pub const fn as_index(self) -> usize {
        match self {
            F0SubStage::Mel => 0,
            F0SubStage::LockWait => 1,
            F0SubStage::OrtInference => 2,
            F0SubStage::Extraction => 3,
            F0SubStage::Decode => 4,
            F0SubStage::Quantize => 5,
            F0SubStage::Yin => 6,
        }
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            F0SubStage::Mel => "Mel",
            F0SubStage::LockWait => "Lock wait",
            F0SubStage::OrtInference => "ORT inference",
            F0SubStage::Extraction => "Extraction",
            F0SubStage::Decode => "Decode",
            F0SubStage::Quantize => "Quantize",
            F0SubStage::Yin => "YIN (fallback)",
        }
    }
}

/// Компактное событие одного подэтапа F0 (без кучных аллокаций).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct F0SubEvent {
    pub block_id: u64,
    pub scope: TelemetryScope,
    pub sub_stage: F0SubStage,
    pub duration_us: u64,
    pub outcome: StageOutcome,
}

impl F0SubEvent {
    #[inline]
    pub const fn new(
        block_id: u64,
        scope: TelemetryScope,
        sub_stage: F0SubStage,
        duration_us: u64,
        outcome: StageOutcome,
    ) -> Self {
        Self {
            block_id,
            scope,
            sub_stage,
            duration_us,
            outcome,
        }
    }
}

/// Автономное хранилище статистики подэтапов F0 по контурам (`TelemetryScope`).
#[derive(Debug, Clone)]
pub struct F0SubStore {
    scopes: [[StageStats; F0SubStage::COUNT]; TelemetryScope::COUNT],
}

impl F0SubStore {
    pub fn new(capacity_per_stage: usize) -> Self {
        let scopes =
            std::array::from_fn(|_| std::array::from_fn(|_| StageStats::new(capacity_per_stage)));
        Self { scopes }
    }

    #[inline]
    pub fn record(&mut self, event: F0SubEvent) {
        self.scopes[event.scope.as_index()][event.sub_stage.as_index()]
            .record(event.duration_us, event.outcome);
    }

    #[inline]
    pub fn sub_snapshot(&self, scope: TelemetryScope, sub_stage: F0SubStage) -> StageStatsSnapshot {
        self.scopes[scope.as_index()][sub_stage.as_index()].snapshot()
    }

    pub fn reset_scope(&mut self, scope: TelemetryScope) {
        for sub in &mut self.scopes[scope.as_index()] {
            sub.reset();
        }
    }
}

impl Default for F0SubStore {
    fn default() -> Self {
        Self::new(DEFAULT_STAGE_CAPACITY)
    }
}

/// Ёмкость ограниченного канала событий телеметрии на один контур (`TelemetryScope`).
pub const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 2048;

/// Потокобезопасный неблокирующий отправитель событий телеметрии для одного `TelemetryScope`.
/// Реализует `Send + Sync + Clone` за счёт `std::sync::mpsc::SyncSender`,
/// не использует `Mutex` и никогда не блокируется при переполнении очереди.
#[derive(Debug, Clone)]
pub struct TelemetrySender {
    scope: TelemetryScope,
    tx: SyncSender<StageEvent>,
    f0_tx: SyncSender<F0SubEvent>,
    enabled: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
}

impl TelemetrySender {
    #[inline]
    pub const fn scope(&self) -> TelemetryScope {
        self.scope
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    /// Неблокирующая отправка события этапа. При переполнении очереди событие отбрасывается,
    /// а счётчик `dropped_events` контура увеличивается.
    #[inline]
    pub fn record_stage(
        &self,
        block_id: u64,
        stage: TelemetryStage,
        duration_us: u64,
        outcome: StageOutcome,
    ) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let event = StageEvent::new(block_id, self.scope, stage, duration_us, outcome);
        if self.tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Неблокирующая отправка события подэтапа F0. При переполнении очереди событие
    /// отбрасывается, а счётчик `dropped_events` контура увеличивается.
    #[inline]
    pub fn record_f0_sub(
        &self,
        block_id: u64,
        sub_stage: F0SubStage,
        duration_us: u64,
        outcome: StageOutcome,
    ) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let event = F0SubEvent::new(block_id, self.scope, sub_stage, duration_us, outcome);
        if self.f0_tx.try_send(event).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Потокобезопасный сборщик событий телеметрии без фоновых потоков.
/// Для каждого `TelemetryScope` используются отдельные ограниченные `mpsc::sync_channel`.
#[derive(Debug)]
pub struct TelemetryCollector {
    queue_capacity: usize,
    enabled: Arc<AtomicBool>,
    senders: [TelemetrySender; TelemetryScope::COUNT],
    receivers: [Mutex<Receiver<StageEvent>>; TelemetryScope::COUNT],
    f0_receivers: [Mutex<Receiver<F0SubEvent>>; TelemetryScope::COUNT],
    dropped: [Arc<AtomicU64>; TelemetryScope::COUNT],
    store: Mutex<TelemetryStore>,
    f0_store: Mutex<F0SubStore>,
}

impl TelemetryCollector {
    pub fn new(queue_capacity: usize, stage_capacity: usize) -> Self {
        let qcap = queue_capacity.max(1);
        let enabled = Arc::new(AtomicBool::new(true));

        let [(s0, r0, fr0, d0), (s1, r1, fr1, d1), (s2, r2, fr2, d2)] =
            TelemetryScope::ALL.map(|scope| {
                let (tx, rx) = mpsc::sync_channel::<StageEvent>(qcap);
                let (f0_tx, f0_rx) = mpsc::sync_channel::<F0SubEvent>(qcap);
                let dropped = Arc::new(AtomicU64::new(0));
                let sender = TelemetrySender {
                    scope,
                    tx,
                    f0_tx,
                    enabled: Arc::clone(&enabled),
                    dropped: Arc::clone(&dropped),
                };
                (sender, Mutex::new(rx), Mutex::new(f0_rx), dropped)
            });

        Self {
            queue_capacity: qcap,
            enabled,
            senders: [s0, s1, s2],
            receivers: [r0, r1, r2],
            f0_receivers: [fr0, fr1, fr2],
            dropped: [d0, d1, d2],
            store: Mutex::new(TelemetryStore::new(stage_capacity)),
            f0_store: Mutex::new(F0SubStore::new(stage_capacity)),
        }
    }

    #[inline]
    pub const fn queue_capacity(&self) -> usize {
        self.queue_capacity
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    pub fn sender(&self, scope: TelemetryScope) -> TelemetrySender {
        self.senders[scope.as_index()].clone()
    }

    #[inline]
    pub fn sender_ref(&self, scope: TelemetryScope) -> &TelemetrySender {
        &self.senders[scope.as_index()]
    }

    #[inline]
    pub fn dropped_events(&self, scope: TelemetryScope) -> u64 {
        self.dropped[scope.as_index()].load(Ordering::Relaxed)
    }

    fn try_drain_stage_scope(&self, scope: TelemetryScope) -> usize {
        let idx = scope.as_index();
        let Ok(rx) = self.receivers[idx].try_lock() else {
            return 0;
        };
        let Ok(mut store) = self.store.try_lock() else {
            return 0;
        };
        let mut drained = 0usize;
        while drained < self.queue_capacity {
            match rx.try_recv() {
                Ok(event) => {
                    store.record(event);
                    drained += 1;
                }
                Err(_) => break,
            }
        }
        drained
    }

    fn try_drain_f0_scope(&self, scope: TelemetryScope) -> usize {
        let idx = scope.as_index();
        let Ok(rx) = self.f0_receivers[idx].try_lock() else {
            return 0;
        };
        let Ok(mut store) = self.f0_store.try_lock() else {
            return 0;
        };
        let mut drained = 0usize;
        while drained < self.queue_capacity {
            match rx.try_recv() {
                Ok(event) => {
                    store.record(event);
                    drained += 1;
                }
                Err(_) => break,
            }
        }
        drained
    }

    /// Неблокирующий перенос накопленных событий контура в `TelemetryStore` и `F0SubStore`.
    /// Никогда не ждёт освобождения мьютексов; число итераций ограничено `queue_capacity`.
    pub fn try_drain_scope(&self, scope: TelemetryScope) -> usize {
        self.try_drain_stage_scope(scope) + self.try_drain_f0_scope(scope)
    }

    /// Дренирует накопленные события контура и возвращает снимок статистики этапа.
    /// НЕ вызывать с критического аудиопотока.
    pub fn stage_snapshot(
        &self,
        scope: TelemetryScope,
        stage: TelemetryStage,
    ) -> StageStatsSnapshot {
        let idx = scope.as_index();
        let rx = self.receivers[idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = 0usize;
        while drained < self.queue_capacity {
            match rx.try_recv() {
                Ok(event) => {
                    store.record(event);
                    drained += 1;
                }
                Err(_) => break,
            }
        }
        store.stage_snapshot(scope, stage)
    }

    /// Дренирует накопленные события подэтапов F0 контура и возвращает снимок статистики.
    /// НЕ вызывать с критического аудиопотока.
    pub fn f0_sub_snapshot(
        &self,
        scope: TelemetryScope,
        sub_stage: F0SubStage,
    ) -> StageStatsSnapshot {
        let idx = scope.as_index();
        let rx = self.f0_receivers[idx]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut store = self.f0_store.lock().unwrap_or_else(|e| e.into_inner());
        let mut drained = 0usize;
        while drained < self.queue_capacity {
            match rx.try_recv() {
                Ok(event) => {
                    store.record(event);
                    drained += 1;
                }
                Err(_) => break,
            }
        }
        store.sub_snapshot(scope, sub_stage)
    }

    /// Очищает накопленную статистику, очереди (этапов и подэтапов F0) и счётчик потерь контура.
    /// НЕ вызывать с критического аудиопотока.
    pub fn reset_scope(&self, scope: TelemetryScope) {
        let idx = scope.as_index();
        {
            let rx = self.receivers[idx]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
            let mut drained = 0usize;
            while drained < self.queue_capacity {
                if rx.try_recv().is_err() {
                    break;
                }
                drained += 1;
            }
            store.reset_scope(scope);
        }
        {
            let rx = self.f0_receivers[idx]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut store = self.f0_store.lock().unwrap_or_else(|e| e.into_inner());
            let mut drained = 0usize;
            while drained < self.queue_capacity {
                if rx.try_recv().is_err() {
                    break;
                }
                drained += 1;
            }
            store.reset_scope(scope);
        }
        self.dropped[idx].store(0, Ordering::Relaxed);
    }
}

impl Default for TelemetryCollector {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_QUEUE_CAPACITY, DEFAULT_STAGE_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_empty_stage_stats() {
        let stats = StageStats::new(16);
        let snap = stats.snapshot();

        assert_eq!(snap.count, 0);
        assert_eq!(snap.window_len, 0);
        assert_eq!(snap.capacity, 16);
        assert_eq!(snap.evicted, 0);
        assert_eq!(snap.mean_us, None);
        assert_eq!(snap.p50_us, None);
        assert_eq!(snap.p95_us, None);
        assert_eq!(snap.p99_us, None);
        assert_eq!(snap.max_us, None);
        assert_eq!(snap.errors, 0);
        assert_eq!(snap.skipped, 0);
        assert_eq!(snap.total_events(), 0);
    }

    #[test]
    fn test_single_measurement() {
        let mut stats = StageStats::new(8);
        let event = StageEvent::new(
            1,
            TelemetryScope::Live,
            TelemetryStage::ContentVec,
            1_250,
            StageOutcome::Ok,
        );
        stats.record_event(event);

        let snap = stats.snapshot();
        assert_eq!(snap.count, 1);
        assert_eq!(snap.window_len, 1);
        assert_eq!(snap.evicted, 0);
        assert_eq!(snap.mean_us, Some(1_250.0));
        assert_eq!(snap.p50_us, Some(1_250));
        assert_eq!(snap.p95_us, Some(1_250));
        assert_eq!(snap.p99_us, Some(1_250));
        assert_eq!(snap.max_us, Some(1_250));
        assert_eq!(snap.errors, 0);
        assert_eq!(snap.skipped, 0);
    }

    #[test]
    fn test_measurement_count() {
        let mut stats = StageStats::new(32);
        for d in [100, 200, 300, 400, 500] {
            stats.record(d, StageOutcome::Ok);
        }
        stats.record(0, StageOutcome::Error);
        stats.record(0, StageOutcome::Skipped);
        stats.record(0, StageOutcome::Skipped);

        let snap = stats.snapshot();
        assert_eq!(snap.count, 5);
        assert_eq!(snap.window_len, 5);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.skipped, 2);
        assert_eq!(snap.total_events(), 8);
    }

    #[test]
    fn test_mean_calculation() {
        let mut stats = StageStats::new(16);
        for d in [10, 20, 25] {
            stats.record(d, StageOutcome::Ok);
        }
        let snap = stats.snapshot();
        let mean = snap.mean_us.expect("mean must be present");
        assert!((mean - (55.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn test_percentiles_calculation() {
        let mut stats = StageStats::new(128);
        // Подаём 1..=100 в перемешанном порядке, чтобы проверить сортировку.
        for i in 0u64..100 {
            let val = ((i * 37) % 100) + 1;
            stats.record(val, StageOutcome::Ok);
        }

        let snap = stats.snapshot();
        assert_eq!(snap.count, 100);
        assert_eq!(snap.window_len, 100);
        assert!((snap.mean_us.unwrap() - 50.5).abs() < 1e-9);
        assert_eq!(snap.p50_us, Some(50));
        assert_eq!(snap.p95_us, Some(95));
        assert_eq!(snap.p99_us, Some(99));
        assert_eq!(snap.max_us, Some(100));
    }

    #[test]
    fn test_errors_and_skipped_counts() {
        let mut stats = StageStats::new(16);
        stats.record(9_999, StageOutcome::Error);
        stats.record(0, StageOutcome::Skipped);
        stats.record(0, StageOutcome::Skipped);

        // При отсутствии Ok-измерений длительности должны оставаться None (без подмены нулями).
        let snap_no_ok = stats.snapshot();
        assert_eq!(snap_no_ok.count, 0);
        assert_eq!(snap_no_ok.errors, 1);
        assert_eq!(snap_no_ok.skipped, 2);
        assert_eq!(snap_no_ok.mean_us, None);
        assert_eq!(snap_no_ok.p50_us, None);
        assert_eq!(snap_no_ok.max_us, None);

        // После добавления Ok-измерений статистика считается только по ним.
        stats.record(400, StageOutcome::Ok);
        stats.record(600, StageOutcome::Ok);
        let snap = stats.snapshot();
        assert_eq!(snap.count, 2);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.skipped, 2);
        assert_eq!(snap.mean_us, Some(500.0));
        assert_eq!(snap.p50_us, Some(400));
        assert_eq!(snap.max_us, Some(600));
    }

    #[test]
    fn test_ring_buffer_eviction() {
        let mut stats = StageStats::new(4);
        for d in [10_000, 20_000, 10, 20, 30, 40] {
            stats.record(d, StageOutcome::Ok);
        }

        assert_eq!(stats.samples_in_order(), vec![10, 20, 30, 40]);

        let snap = stats.snapshot();
        assert_eq!(snap.count, 6);
        assert_eq!(snap.window_len, 4);
        assert_eq!(snap.capacity, 4);
        assert_eq!(snap.evicted, 2);
        assert_eq!(snap.mean_us, Some(25.0));
        assert_eq!(snap.p50_us, Some(20));
        assert_eq!(snap.p95_us, Some(40));
        assert_eq!(snap.p99_us, Some(40));
        assert_eq!(snap.max_us, Some(40));
    }

    #[test]
    fn test_different_scopes_and_stages_isolated() {
        let mut store = TelemetryStore::new(16);

        for (s_idx, scope) in TelemetryScope::ALL.iter().copied().enumerate() {
            for (st_idx, stage) in TelemetryStage::ALL.iter().copied().enumerate() {
                let dur = ((s_idx + 1) * 1_000 + (st_idx + 1) * 10) as u64;
                store.record(StageEvent::new(
                    (s_idx * 100 + st_idx) as u64,
                    scope,
                    stage,
                    dur,
                    StageOutcome::Ok,
                ));
            }
        }

        // Дополнительная ошибка только в Studio::Generator не должна затронуть Live::Generator.
        store.record(StageEvent::new(
            999,
            TelemetryScope::Studio,
            TelemetryStage::Generator,
            500,
            StageOutcome::Error,
        ));

        for (s_idx, scope) in TelemetryScope::ALL.iter().copied().enumerate() {
            for (st_idx, stage) in TelemetryStage::ALL.iter().copied().enumerate() {
                let expected_dur = ((s_idx + 1) * 1_000 + (st_idx + 1) * 10) as u64;
                let snap = store.stage_snapshot(scope, stage);
                assert_eq!(snap.count, 1);
                assert_eq!(snap.p50_us, Some(expected_dur));
                let expected_err = u64::from(
                    scope == TelemetryScope::Studio && stage == TelemetryStage::Generator,
                );
                assert_eq!(snap.errors, expected_err);
                assert!(!scope.label().is_empty());
                assert!(!stage.label().is_empty());
            }
        }
    }
}

#[cfg(test)]
mod collector_tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_telemetry_sender_and_collector_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        fn assert_clone<T: Clone>() {}

        assert_send_sync::<TelemetrySender>();
        assert_clone::<TelemetrySender>();
        assert_send_sync::<TelemetryCollector>();
    }

    #[test]
    fn test_collector_records_drains_and_snapshots() {
        let collector = TelemetryCollector::new(16, 16);
        let sender = collector.sender(TelemetryScope::Live);

        for (i, &dur) in [100u64, 200, 300, 400].iter().enumerate() {
            let id = (i + 1) as u64;
            sender.record_stage(id, TelemetryStage::ContentVec, dur, StageOutcome::Ok);
        }
        sender.record_stage(5, TelemetryStage::ContentVec, 999, StageOutcome::Error);
        sender.record_stage(6, TelemetryStage::F0, 0, StageOutcome::Skipped);

        let drained = collector.try_drain_scope(TelemetryScope::Live);
        assert_eq!(drained, 6);
        assert_eq!(collector.dropped_events(TelemetryScope::Live), 0);

        let cv = collector.stage_snapshot(TelemetryScope::Live, TelemetryStage::ContentVec);
        assert_eq!(cv.count, 4);
        assert_eq!(cv.errors, 1);
        assert_eq!(cv.skipped, 0);
        assert_eq!(cv.total_events(), 5);
        assert_eq!(cv.mean_us, Some(250.0));
        assert_eq!(cv.p50_us, Some(200));
        assert_eq!(cv.p95_us, Some(400));
        assert_eq!(cv.p99_us, Some(400));
        assert_eq!(cv.max_us, Some(400));

        let f0 = collector.stage_snapshot(TelemetryScope::Live, TelemetryStage::F0);
        assert_eq!(f0.count, 0);
        assert_eq!(f0.skipped, 1);
        assert_eq!(f0.total_events(), 1);
        assert_eq!(f0.mean_us, None);
    }

    #[test]
    fn test_collector_bounded_overflow_counts_dropped() {
        let collector = TelemetryCollector::new(4, 16);
        let sender = collector.sender(TelemetryScope::Live);

        for i in 1u64..=10 {
            sender.record_stage(i, TelemetryStage::Generator, i * 100, StageOutcome::Ok);
        }

        assert_eq!(collector.dropped_events(TelemetryScope::Live), 6);
        let snap = collector.stage_snapshot(TelemetryScope::Live, TelemetryStage::Generator);
        assert_eq!(snap.count, 4);
        assert_eq!(snap.max_us, Some(400));
    }

    #[test]
    fn test_collector_disabled_skips_recording_and_drops() {
        let collector = TelemetryCollector::new(2, 16);
        collector.set_enabled(false);
        let sender = collector.sender(TelemetryScope::Bench);

        for i in 1u64..=8 {
            sender.record_stage(i, TelemetryStage::VcIndex, 150, StageOutcome::Ok);
        }

        assert_eq!(collector.dropped_events(TelemetryScope::Bench), 0);
        let snap = collector.stage_snapshot(TelemetryScope::Bench, TelemetryStage::VcIndex);
        assert_eq!(snap.count, 0);
        assert_eq!(snap.total_events(), 0);
    }

    #[test]
    fn test_collector_isolates_live_studio_bench_concurrently() {
        let collector = Arc::new(TelemetryCollector::new(4, 32));
        let s_live = collector.sender(TelemetryScope::Live);
        let s_studio = collector.sender(TelemetryScope::Studio);
        let s_bench = collector.sender(TelemetryScope::Bench);

        let h_live = thread::spawn(move || {
            for i in 1u64..=3 {
                s_live.record_stage(i, TelemetryStage::Generator, 1_000, StageOutcome::Ok);
            }
        });
        let h_studio = thread::spawn(move || {
            for i in 1u64..=20 {
                s_studio.record_stage(i, TelemetryStage::Generator, 2_000, StageOutcome::Ok);
            }
        });
        let h_bench = thread::spawn(move || {
            for i in 1u64..=3 {
                s_bench.record_stage(i, TelemetryStage::Generator, 3_000, StageOutcome::Ok);
            }
        });

        h_live.join().expect("live thread");
        h_studio.join().expect("studio thread");
        h_bench.join().expect("bench thread");

        assert_eq!(collector.dropped_events(TelemetryScope::Live), 0);
        assert_eq!(collector.dropped_events(TelemetryScope::Studio), 16);
        assert_eq!(collector.dropped_events(TelemetryScope::Bench), 0);

        let live = collector.stage_snapshot(TelemetryScope::Live, TelemetryStage::Generator);
        let studio = collector.stage_snapshot(TelemetryScope::Studio, TelemetryStage::Generator);
        let bench = collector.stage_snapshot(TelemetryScope::Bench, TelemetryStage::Generator);

        assert_eq!(live.count, 3);
        assert_eq!(live.p50_us, Some(1_000));
        assert_eq!(studio.count, 4);
        assert_eq!(studio.p50_us, Some(2_000));
        assert_eq!(bench.count, 3);
        assert_eq!(bench.p50_us, Some(3_000));
    }
}

#[cfg(test)]
mod f0_sub_tests {
    use super::*;

    #[test]
    fn test_f0_sub_records_drains_and_snapshots_all_variants() {
        let collector = TelemetryCollector::new(32, 16);
        let sender = collector.sender(TelemetryScope::Live);

        for (i, sub) in F0SubStage::ALL.iter().copied().enumerate() {
            let dur = ((i + 1) * 100) as u64;
            sender.record_f0_sub((i + 1) as u64, sub, dur, StageOutcome::Ok);
        }

        let drained = collector.try_drain_scope(TelemetryScope::Live);
        assert_eq!(drained, F0SubStage::COUNT);
        assert_eq!(collector.dropped_events(TelemetryScope::Live), 0);

        for (i, sub) in F0SubStage::ALL.iter().copied().enumerate() {
            let expected = ((i + 1) * 100) as u64;
            let snap = collector.f0_sub_snapshot(TelemetryScope::Live, sub);
            assert_eq!(snap.count, 1);
            assert_eq!(snap.p50_us, Some(expected));
            assert!(!sub.label().is_empty());
        }
    }

    #[test]
    fn test_f0_sub_scope_isolation_and_reset() {
        let collector = TelemetryCollector::new(16, 16);
        let live_tx = collector.sender(TelemetryScope::Live);
        let studio_tx = collector.sender(TelemetryScope::Studio);

        live_tx.record_f0_sub(1, F0SubStage::OrtInference, 70_000, StageOutcome::Ok);
        studio_tx.record_f0_sub(2, F0SubStage::OrtInference, 240_000, StageOutcome::Ok);

        collector.reset_scope(TelemetryScope::Studio);

        let studio = collector.f0_sub_snapshot(TelemetryScope::Studio, F0SubStage::OrtInference);
        let live = collector.f0_sub_snapshot(TelemetryScope::Live, F0SubStage::OrtInference);
        assert_eq!(studio.count, 0);
        assert_eq!(studio.mean_us, None);
        assert_eq!(live.count, 1);
        assert_eq!(live.p50_us, Some(70_000));
    }

    #[test]
    fn test_f0_sub_bounded_overflow_counts_dropped() {
        let collector = TelemetryCollector::new(3, 16);
        let sender = collector.sender(TelemetryScope::Live);

        for i in 1u64..=8 {
            sender.record_f0_sub(i, F0SubStage::Mel, i * 100, StageOutcome::Ok);
        }

        assert_eq!(collector.dropped_events(TelemetryScope::Live), 5);
        let mel = collector.f0_sub_snapshot(TelemetryScope::Live, F0SubStage::Mel);
        assert_eq!(mel.count, 3);
        assert_eq!(mel.max_us, Some(300));
    }

    #[test]
    fn test_f0_sub_disabled_skips_recording() {
        let collector = TelemetryCollector::new(2, 16);
        collector.set_enabled(false);
        let sender = collector.sender(TelemetryScope::Bench);

        for i in 1u64..=6 {
            sender.record_f0_sub(i, F0SubStage::Yin, 500, StageOutcome::Ok);
        }

        assert_eq!(collector.dropped_events(TelemetryScope::Bench), 0);
        let yin = collector.f0_sub_snapshot(TelemetryScope::Bench, F0SubStage::Yin);
        assert_eq!(yin.total_events(), 0);
    }
}
