use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoiseGateConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub attack_ms: f32,
    pub hold_ms: f32,
    pub release_ms: f32,
}

impl Default for NoiseGateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: -40.0,
            attack_ms: 4.0,
            hold_ms: 220.0,
            release_ms: 160.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioCueConfig {
    pub enabled: bool,
    pub volume: f32,
}

impl Default for AudioCueConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            volume: 0.25,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub voice_mod_on: String,
    pub voice_mod_off: String,
    #[serde(default)]
    pub direct_slots: [Option<String>; 5],
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            voice_mod_on: "Ctrl+Alt+V".to_string(),
            voice_mod_off: "Ctrl+Alt+B".to_string(),
            direct_slots: [None, None, None, None, None],
        }
    }
}

/// Глобальные параметры RVC ONNX движка (DirectML, FP16, гибрид CPU/GPU, окно и SOLA).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RvcGlobalConfig {
    #[serde(default = "default_true")]
    pub use_gpu_directml: bool,
    #[serde(default = "default_true")]
    pub use_fp16: bool,
    #[serde(default = "default_contentvec_backend")]
    pub contentvec_backend: String,
    /// Где запускать RMVPE (F0): "cpu" (по умолчанию, не грузит GPU) или "directml".
    #[serde(default = "default_f0_backend")]
    pub f0_backend: String,
    #[serde(default = "default_cpu_threads")]
    pub cpu_threads: usize,
    #[serde(default)]
    pub gpu_device_id: i32,
    #[serde(default = "default_true")]
    pub use_rmvpe: bool,
    #[serde(default = "default_block_ms")]
    pub block_ms: u32,
    #[serde(default = "default_extra_context_ms")]
    pub extra_context_ms: u32,
    #[serde(default = "default_right_pad_ms")]
    pub right_pad_ms: u32,
    #[serde(default = "default_sola_fade_ms")]
    pub sola_fade_ms: u32,
    #[serde(default = "default_sola_search_ms")]
    pub sola_search_ms: u32,
    #[serde(default = "default_index_nprobe")]
    pub index_nprobe: usize,
    #[serde(default = "default_base_models_dir")]
    pub base_models_dir: String,
}

fn default_true() -> bool { true }
fn default_contentvec_backend() -> String { "cpu".to_string() }
fn default_f0_backend() -> String { "cpu".to_string() }
fn default_cpu_threads() -> usize { 8 }
fn default_block_ms() -> u32 { 120 }
fn default_extra_context_ms() -> u32 { 120 }
fn default_right_pad_ms() -> u32 { 20 }
fn default_sola_fade_ms() -> u32 { 20 }
fn default_sola_search_ms() -> u32 { 10 }
fn default_index_nprobe() -> usize { 4 }
fn default_base_models_dir() -> String { "models/base".to_string() }

impl Default for RvcGlobalConfig {
    fn default() -> Self {
        Self {
            use_gpu_directml: true,
            use_fp16: true,
            contentvec_backend: default_contentvec_backend(),
            f0_backend: default_f0_backend(),
            cpu_threads: default_cpu_threads(),
            gpu_device_id: 0,
            use_rmvpe: true,
            block_ms: default_block_ms(),
            extra_context_ms: default_extra_context_ms(),
            right_pad_ms: default_right_pad_ms(),
            sola_fade_ms: default_sola_fade_ms(),
            sola_search_ms: default_sola_search_ms(),
            index_nprobe: default_index_nprobe(),
            base_models_dir: default_base_models_dir(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub active_template_id: String,
    pub noise_gate: NoiseGateConfig,
    pub audio_cue: AudioCueConfig,
    pub hotkeys: HotkeyConfig,
    #[serde(default)]
    pub rvc: RvcGlobalConfig,
    #[serde(default = "default_true")]
    pub hud_overlay: bool,
    #[serde(default)]
    pub onboarding_completed: bool,
    #[serde(default)]
    pub expert_mode: bool,
    /// Сохранённый Endpoint ID физического микрофона (чтобы всегда отличать его от CABLE Output).
    #[serde(default)]
    pub selected_mic_id: Option<String>,
    /// Автоматически переключать микрофон Windows по умолчанию на CABLE Output при запуске и возвращать при выходе/краше.
    #[serde(default = "default_true")]
    pub auto_switch_default_mic: bool,
    /// URL каталога голосов и дополнений на GitHub (можно изменить на свой форк/репозиторий).
    #[serde(default = "default_catalog_url")]
    pub catalog_url: String,
    /// Если true — красный крестик (×) сворачивает окно в фон; если false (по умолчанию) — полностью закрывает программу и возвращает обычный микрофон.
    #[serde(default)]
    pub minimize_to_tray_on_close: bool,
}

pub fn default_catalog_url() -> String {
    "https://raw.githubusercontent.com/keksi4ek-nema/VoiceChanger/main/catalog/voices_catalog.json"
        .to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            active_template_id: "default_demo".to_string(),
            noise_gate: NoiseGateConfig::default(),
            audio_cue: AudioCueConfig::default(),
            hotkeys: HotkeyConfig::default(),
            rvc: RvcGlobalConfig::default(),
            hud_overlay: true,
            onboarding_completed: false,
            expert_mode: false,
            selected_mic_id: None,
            auto_switch_default_mic: true,
            catalog_url: default_catalog_url(),
            minimize_to_tray_on_close: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinDspKind {
    Robot,
    Radio,
    Echo,
    Quiet,
    Tremolo,
    OppositeGender,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum VoiceEngineConfig {
    BuiltinDsp {
        effect: BuiltinDspKind,
    },
    RvcOnnx {
        model_path: String,
        #[serde(default)]
        index_path: Option<String>,
        #[serde(default)]
        pitch_semitones: i32,
        #[serde(default = "default_index_rate")]
        index_rate: f32,
        #[serde(default = "default_protect")]
        protect: f32,
        #[serde(default = "default_rvc_sample_rate")]
        sample_rate: u32,
        #[serde(default = "default_rvc_version")]
        version: String,
        #[serde(default = "default_true")]
        has_f0: bool,
    },
}

fn default_index_rate() -> f32 { 0.5 }
fn default_protect() -> f32 { 0.33 }
fn default_rvc_sample_rate() -> u32 { 48_000 }
fn default_rvc_version() -> String { "v2".to_string() }

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub icon_path: Option<String>,
    #[serde(default)]
    pub gain_db: f32,
    pub engine: VoiceEngineConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoicesFile {
    pub voices: Vec<VoiceProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolTemplate {
    pub id: String,
    pub name: String,
    pub slots: [Option<String>; 4],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TemplatesFile {
    pub templates: Vec<PoolTemplate>,
}

#[derive(Debug, Clone)]
pub struct LoadedConfigs {
    pub app: AppConfig,
    pub voices: Vec<VoiceProfile>,
    pub templates: Vec<PoolTemplate>,
}

impl LoadedConfigs {
    pub fn voice_map(&self) -> HashMap<String, VoiceProfile> {
        self.voices
            .iter()
            .cloned()
            .map(|v| (v.id.clone(), v))
            .collect()
    }

    pub fn active_template(&self) -> PoolTemplate {
        self.templates
            .iter()
            .find(|t| t.id == self.app.active_template_id)
            .cloned()
            .or_else(|| self.templates.first().cloned())
            .unwrap_or_else(|| PoolTemplate {
                id: "empty".to_string(),
                name: "Пустой набор".to_string(),
                slots: [None, None, None, None],
            })
    }
}

pub struct ConfigStore {
    root_dir: PathBuf,
}

impl ConfigStore {
    pub fn new<P: AsRef<Path>>(root_dir: P) -> Self {
        Self {
            root_dir: root_dir.as_ref().to_path_buf(),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn config_dir(&self) -> PathBuf {
        self.root_dir.join("config")
    }

    pub fn assets_icons_dir(&self) -> PathBuf {
        self.root_dir.join("assets").join("icons")
    }

    pub fn resolve_asset_path(&self, rel_or_abs: &str) -> PathBuf {
        let p = Path::new(rel_or_abs);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root_dir.join(p)
        }
    }

    pub fn load_or_init(&self) -> Result<LoadedConfigs, String> {
        fs::create_dir_all(self.config_dir())
            .map_err(|e| format!("Не удалось создать папку config: {}", e))?;
        fs::create_dir_all(self.assets_icons_dir())
            .map_err(|e| format!("Не удалось создать папку assets/icons: {}", e))?;

        let app_path = self.config_dir().join("app.yaml");
        let voices_path = self.config_dir().join("voices.yaml");
        let templates_path = self.config_dir().join("templates.yaml");

        let mut app: AppConfig = load_or_write_default(&app_path, AppConfig::default)?;
        // Автомиграция старого адреса каталога при обновлении с прошлых версий
        if app.catalog_url.contains("keksi4ek-nema/VoIceChange/") {
            app.catalog_url = app
                .catalog_url
                .replace("keksi4ek-nema/VoIceChange/", "keksi4ek-nema/VoiceChanger/");
            let _ = write_yaml(&app_path, &app);
        }
        let voices_file: VoicesFile = load_or_write_default(&voices_path, default_voices_file)?;
        let templates_file: TemplatesFile =
            load_or_write_default(&templates_path, default_templates_file)?;

        Ok(LoadedConfigs {
            app,
            voices: voices_file.voices,
            templates: templates_file.templates,
        })
    }

    pub fn save_app(&self, app: &AppConfig) -> Result<(), String> {
        write_yaml(&self.config_dir().join("app.yaml"), app)
    }

    pub fn save_voices(&self, voices: &[VoiceProfile]) -> Result<(), String> {
        let wrapper = VoicesFile {
            voices: voices.to_vec(),
        };
        write_yaml(&self.config_dir().join("voices.yaml"), &wrapper)
    }

    pub fn save_templates(&self, templates: &[PoolTemplate]) -> Result<(), String> {
        let wrapper = TemplatesFile {
            templates: templates.to_vec(),
        };
        write_yaml(&self.config_dir().join("templates.yaml"), &wrapper)
    }
}

fn load_or_write_default<T, F>(path: &Path, default_fn: F) -> Result<T, String>
where
    T: Serialize + for<'de> Deserialize<'de>,
    F: FnOnce() -> T,
{
    if !path.exists() {
        let val = default_fn();
        write_yaml(path, &val)?;
        return Ok(val);
    }

    let text = fs::read_to_string(path)
        .map_err(|e| format!("Не удалось прочитать {}: {}", path.display(), e))?;
    match serde_yaml::from_str::<T>(&text) {
        Ok(v) => Ok(v),
        Err(e) => {
            // Повреждённый YAML не должен навсегда блокировать запуск программы:
            // сохраняем копию рядом (`*.yaml.broken`) и пересоздаём настройки по умолчанию.
            let backup = path.with_extension("yaml.broken");
            let _ = fs::remove_file(&backup);
            if fs::rename(path, &backup).is_ok() {
                crate::diag::log_warn(
                    "config",
                    format!(
                        "Файл {} повреждён ({}). Копия сохранена как {}, созданы настройки по умолчанию.",
                        path.display(),
                        e,
                        backup.display()
                    ),
                );
                let val = default_fn();
                write_yaml(path, &val)?;
                Ok(val)
            } else {
                Err(format!("Ошибка синтаксиса YAML в {}: {}", path.display(), e))
            }
        }
    }
}

fn write_yaml<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let text = serde_yaml::to_string(value)
        .map_err(|e| format!("Ошибка сериализации {}: {}", path.display(), e))?;
    // Атомарная запись: сначала во временный файл, затем переименование — обрыв записи
    // (сбой питания, закрытие процесса) не оставит наполовину записанный YAML.
    let tmp = path.with_extension("yaml.tmp");
    fs::write(&tmp, &text)
        .map_err(|e| format!("Не удалось записать {}: {}", tmp.display(), e))?;
    if fs::rename(&tmp, path).is_err() {
        // Например, антивирус держит старый файл открытым — пробуем обычную перезапись.
        let _ = fs::remove_file(&tmp);
        fs::write(path, &text)
            .map_err(|e| format!("Не удалось записать {}: {}", path.display(), e))?;
    }
    Ok(())
}

fn default_voices_file() -> VoicesFile {
    VoicesFile {
        voices: vec![
            VoiceProfile {
                id: "dsp_robot".to_string(),
                name: "Робот".to_string(),
                icon_path: None,
                gain_db: 0.0,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::Robot },
            },
            VoiceProfile {
                id: "dsp_radio".to_string(),
                name: "Рация".to_string(),
                icon_path: None,
                gain_db: 1.5,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::Radio },
            },
            VoiceProfile {
                id: "dsp_echo".to_string(),
                name: "Эхо".to_string(),
                icon_path: None,
                gain_db: 0.0,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::Echo },
            },
            VoiceProfile {
                id: "dsp_quiet".to_string(),
                name: "Шёпот".to_string(),
                icon_path: None,
                gain_db: -6.0,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::Quiet },
            },
            VoiceProfile {
                id: "dsp_tremolo".to_string(),
                name: "Пришелец".to_string(),
                icon_path: None,
                gain_db: 0.0,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::Tremolo },
            },
            VoiceProfile {
                id: "dsp_opposite_gender".to_string(),
                name: "Противоположный пол".to_string(),
                icon_path: None,
                gain_db: 0.0,
                engine: VoiceEngineConfig::BuiltinDsp { effect: BuiltinDspKind::OppositeGender },
            },
        ],
    }
}

fn default_templates_file() -> TemplatesFile {
    TemplatesFile {
        templates: vec![PoolTemplate {
            id: "default_demo".to_string(),
            name: "Основной".to_string(),
            slots: [
                Some("dsp_robot".to_string()),
                Some("dsp_radio".to_string()),
                Some("dsp_echo".to_string()),
                Some("dsp_tremolo".to_string()),
            ],
        }],
    }
}
