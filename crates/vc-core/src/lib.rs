pub mod config;
pub mod diag;
pub mod dsp;
pub mod engine;
pub mod hash;
pub mod pool;
pub mod processor;
pub mod telemetry;
pub mod wasapi;

pub use config::{
    AppConfig, AudioCueConfig, BuiltinDspKind, ConfigStore, HotkeyConfig, LoadedConfigs,
    NoiseGateConfig, PoolTemplate, RvcGlobalConfig, VoiceEngineConfig, VoiceProfile,
};
pub use diag::{
    clear_flight_recorder, clear_logs, error_and_warn_counts, flight_recorder_file_path,
    flight_sample_count, format_diagnostic_report, format_flight_recorder_report, init_diagnostics,
    install_panic_hook, log_error, log_file_path, log_info, log_warn, recent_logs,
    record_flight_sample, FlightSample, LogEntry, LogLevel, MAX_FLIGHT_SECONDS,
};
pub use engine::{AudioMeters, AudioMetersSnapshot, EngineSnapshot, VoiceEngine};
pub use hash::{normalize_sha256, sha256_file, sha256_hex};
pub use pool::{ActivePoolRuntime, SlotInfo, ACTIVE_POOL_SIZE};
pub use processor::{DefaultProcessorFactory, ProcessorFactory, VoiceProcessor};
pub use telemetry::{
    F0SubEvent, F0SubStage, F0SubStore, StageEvent, StageOutcome, StageStats, StageStatsSnapshot,
    TelemetryCollector, TelemetryScope, TelemetrySender, TelemetryStage, TelemetryStore,
    DEFAULT_EVENT_QUEUE_CAPACITY, DEFAULT_STAGE_CAPACITY,
};
pub use wasapi::{
    ensure_real_playback_default, explain_wasapi_hr, find_vbcable_endpoints,
    get_default_capture_id, get_default_communications_capture_id,
    get_default_multimedia_capture_id, get_default_render_id, is_virtual_cable_default_capture,
    list_capture_devices, list_physical_microphones, list_render_devices, pick_real_microphone,
    set_default_endpoint, set_default_endpoint_for_role, AudioEndpointInfo,
};
