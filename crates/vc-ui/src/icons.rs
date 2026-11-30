use std::path::Path;

use eframe::egui;
use image::imageops::FilterType;
use tray_icon::Icon as TrayIconImg;
use vc_core::{BuiltinDspKind, VoiceEngineConfig, VoiceProfile};

/// Встроенные растровые иконки (128×128 RGBA PNG, отрендерены 1-в-1 из приложенных SVG).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinIcon {
    App,
    OriginalMic,
    Robot,
    Radio,
    Alien,
    Demon,
    Chipmunk,
    Ghost,
    Cat,
    Announcer,
    EmptySlot,
}

impl BuiltinIcon {
    /// Список иконок для галереи выбора в редакторе голоса.
    pub const GALLERY: &'static [(BuiltinIcon, &'static str)] = &[
        (BuiltinIcon::Announcer, "Диктор"),
        (BuiltinIcon::Robot, "Робот"),
        (BuiltinIcon::Radio, "Рация"),
        (BuiltinIcon::Alien, "Пришелец"),
        (BuiltinIcon::Demon, "Демон"),
        (BuiltinIcon::Chipmunk, "Бурундук"),
        (BuiltinIcon::Ghost, "Призрак"),
        (BuiltinIcon::Cat, "Котик"),
        (BuiltinIcon::OriginalMic, "Микрофон"),
    ];

    pub fn key(self) -> &'static str {
        match self {
            BuiltinIcon::App => "app_voicechange",
            BuiltinIcon::OriginalMic => "original_mic",
            BuiltinIcon::Robot => "robot",
            BuiltinIcon::Radio => "radio",
            BuiltinIcon::Alien => "alien",
            BuiltinIcon::Demon => "demon",
            BuiltinIcon::Chipmunk => "chipmunk",
            BuiltinIcon::Ghost => "ghost",
            BuiltinIcon::Cat => "cat",
            BuiltinIcon::Announcer => "announcer",
            BuiltinIcon::EmptySlot => "empty_slot",
        }
    }

    pub fn as_icon_path(self) -> String {
        format!("builtin:{}", self.key())
    }

    pub fn from_icon_path(path: &str) -> Option<Self> {
        let k = path.strip_prefix("builtin:")?;
        match k {
            "app_voicechange" => Some(BuiltinIcon::App),
            "original_mic" => Some(BuiltinIcon::OriginalMic),
            "robot" => Some(BuiltinIcon::Robot),
            "radio" => Some(BuiltinIcon::Radio),
            "alien" => Some(BuiltinIcon::Alien),
            "demon" => Some(BuiltinIcon::Demon),
            "chipmunk" => Some(BuiltinIcon::Chipmunk),
            "ghost" => Some(BuiltinIcon::Ghost),
            "cat" => Some(BuiltinIcon::Cat),
            "announcer" => Some(BuiltinIcon::Announcer),
            "empty_slot" => Some(BuiltinIcon::EmptySlot),
            _ => None,
        }
    }

    pub fn png_bytes(self) -> &'static [u8] {
        match self {
            BuiltinIcon::App => include_bytes!("../assets/icons/app_voicechange.png"),
            BuiltinIcon::OriginalMic => include_bytes!("../assets/icons/voice_original_mic.png"),
            BuiltinIcon::Robot => include_bytes!("../assets/icons/voice_robot.png"),
            BuiltinIcon::Radio => include_bytes!("../assets/icons/voice_radio.png"),
            BuiltinIcon::Alien => include_bytes!("../assets/icons/voice_alien.png"),
            BuiltinIcon::Demon => include_bytes!("../assets/icons/voice_demon.png"),
            BuiltinIcon::Chipmunk => include_bytes!("../assets/icons/voice_chipmunk.png"),
            BuiltinIcon::Ghost => include_bytes!("../assets/icons/voice_ghost.png"),
            BuiltinIcon::Cat => include_bytes!("../assets/icons/voice_cat.png"),
            BuiltinIcon::Announcer => include_bytes!("../assets/icons/voice_announcer.png"),
            BuiltinIcon::EmptySlot => include_bytes!("../assets/icons/voice_empty_slot.png"),
        }
    }

    pub fn decode_rgba(self, size: u32) -> Vec<u8> {
        let img = image::load_from_memory(self.png_bytes()).expect("valid embedded png");
        if img.width() == size && img.height() == size {
            img.to_rgba8().into_raw()
        } else {
            img.resize_exact(size, size, FilterType::Lanczos3)
                .to_rgba8()
                .into_raw()
        }
    }

    pub fn to_color_image(self) -> egui::ColorImage {
        let img = image::load_from_memory(self.png_bytes()).expect("valid embedded png");
        let rgba = img.to_rgba8();
        let (w, h) = rgba.dimensions();
        egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw())
    }
}

/// Подбирает встроенную иконку по умолчанию для профиля голоса.
pub fn default_icon_for_profile(profile: Option<&VoiceProfile>, is_original: bool) -> BuiltinIcon {
    if is_original {
        return BuiltinIcon::OriginalMic;
    }
    let Some(p) = profile else {
        return BuiltinIcon::EmptySlot;
    };
    if let Some(ref raw_path) = p.icon_path {
        if let Some(bi) = BuiltinIcon::from_icon_path(raw_path) {
            return bi;
        }
    }
    match p.engine {
        VoiceEngineConfig::RvcOnnx { .. } => BuiltinIcon::Announcer,
        VoiceEngineConfig::BuiltinDsp { effect } => match effect {
            BuiltinDspKind::Robot => BuiltinIcon::Robot,
            BuiltinDspKind::Radio => BuiltinIcon::Radio,
            BuiltinDspKind::Echo => BuiltinIcon::Ghost,
            BuiltinDspKind::Quiet => BuiltinIcon::Cat,
            BuiltinDspKind::Tremolo => BuiltinIcon::Alien,
            BuiltinDspKind::OppositeGender => BuiltinIcon::Announcer,
        },
    }
}

/// Акцентный цвет для компактного HUD.
pub fn slot_accent_rgb(slot_number: usize) -> [u8; 3] {
    match slot_number {
        1 => [100, 116, 139],
        _ => [56, 189, 248],
    }
}

/// Готовит RGBA-буфер `size x size` для трея или панели задач:
/// 1. если задан файл-картинка (не `builtin:`) — открывает его с диска;
/// 2. если `builtin:*` или по умолчанию — декодирует встроенную иконку.
pub fn render_icon_rgba(
    fallback: BuiltinIcon,
    icon_path: Option<&str>,
    resolved_disk_path: Option<&Path>,
    size: u32,
) -> Vec<u8> {
    if let Some(raw) = icon_path {
        if let Some(bi) = BuiltinIcon::from_icon_path(raw) {
            return bi.decode_rgba(size);
        }
        if let Some(disk) = resolved_disk_path {
            if let Ok(img) = image::open(disk) {
                return img
                    .resize_to_fill(size, size, FilterType::Lanczos3)
                    .to_rgba8()
                    .into_raw();
            }
        }
    }
    fallback.decode_rgba(size)
}

pub fn app_window_icon() -> egui::IconData {
    egui::IconData {
        rgba: BuiltinIcon::App.decode_rgba(64),
        width: 64,
        height: 64,
    }
}

pub fn tray_icon_for_voice(
    fallback: BuiltinIcon,
    icon_path: Option<&str>,
    resolved_disk_path: Option<&Path>,
) -> TrayIconImg {
    let rgba = render_icon_rgba(fallback, icon_path, resolved_disk_path, 32);
    TrayIconImg::from_rgba(rgba, 32, 32).expect("valid 32x32 RGBA tray icon")
}

pub fn window_icon_for_voice(
    fallback: BuiltinIcon,
    icon_path: Option<&str>,
    resolved_disk_path: Option<&Path>,
) -> egui::IconData {
    let rgba = render_icon_rgba(fallback, icon_path, resolved_disk_path, 64);
    egui::IconData {
        rgba,
        width: 64,
        height: 64,
    }
}
