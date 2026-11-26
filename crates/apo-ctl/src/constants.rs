/// CLSID нашего APO-фильтра (должен совпадать с voicechange-apo).
pub const APO_CLSID: &str = "{8F4B9A12-3D6E-4C81-9E2B-71A5C0D4E890}";

/// Каталоги установки DLL, IPC, логов и резервных копий.
pub const INSTALL_DIR: &str = r"C:\ProgramData\VoIceChange";
pub const INSTALLED_DLL_PATH: &str = r"C:\ProgramData\VoIceChange\voicechange_apo.dll";
pub const BACKUP_DIR: &str = r"C:\ProgramData\VoIceChange\backups";
pub const IPC_DIR: &str = r"C:\ProgramData\VoIceChange\ipc";
pub const LOGS_DIR: &str = r"C:\ProgramData\VoIceChange\logs";
pub const DEBUG_LOG_PATH: &str = r"C:\ProgramData\VoIceChange\logs\apo_debug.log";
pub const CERT_EXPORT_PATH: &str = r"C:\ProgramData\VoIceChange\voicechange_apo.cer";

/// Ветки реестра Windows Audio.
pub const CAPTURE_DEVICES_KEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Capture";
pub const AUDIO_GLOBAL_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Audio";
pub const DISABLE_PROTECTED_AUDIODG: &str = "DisableProtectedAudioDG";

/// Ключи свойств микрофона в подветке Properties.
pub const PKEY_DEVICE_DESC: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
pub const PKEY_ADAPTER_NAME: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";

/// Ключи эффектов в подветке FxProperties.
pub const PKEY_FX_ASSOCIATION: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},0";
pub const PKEY_FX_SFX_CLSID: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},5";
pub const PKEY_COMPOSITE_FX_SFX_CLSID: &str = "{d04e05a6-594b-4fb6-a80d-01af5eed7d1d},13";
pub const PKEY_SFX_PROCESSING_MODES: &str = "{d3993a3f-99c2-4402-b5ec-a92a0367664b},5";
pub const PKEY_DISABLE_SYSFX: &str = "{1da5d803-d492-4edd-8c23-e0c0ffee7f0e},5";

/// KSNODETYPE_ANY — обязательная ассоциация FxProperties для устройств без заводского APO (USB-микрофоны).
pub const KSNODETYPE_ANY: &str = "{00000000-0000-0000-0000-000000000000}";

/// Режимы обработки звука Windows (Default, Communications для Discord, Speech, Raw).
pub const AUDIO_MODE_DEFAULT: &str = "{C18E2F7E-933D-4965-B7D1-1EEF228D2AF3}";
pub const AUDIO_MODE_COMMUNICATIONS: &str = "{98951333-B9CD-48B1-A0A3-FF40682D73F7}";
pub const AUDIO_MODE_SPEECH: &str = "{FC1CFC9B-B9D6-4CFA-B5E0-4BB2166878B2}";
pub const AUDIO_MODE_RAW: &str = "{9E90EA20-B493-4FD1-A1A8-7E1361A956CF}";

/// APO_FLAG_INPLACE (1) | SAMPLESPERFRAME (2) | FRAMESPERSECOND (4) | BITSPERSAMPLE (8).
pub const APO_REG_FLAGS: u32 = 0x0000_000F;
