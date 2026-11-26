use std::collections::HashMap;

use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::GlobalHotKeyManager;
use vc_core::HotkeyConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    VoiceModOnNext,
    VoiceModOff,
    DirectSlot(usize),
}

pub struct HotkeyRouter {
    manager: GlobalHotKeyManager,
    registered: Vec<HotKey>,
    actions: HashMap<u32, HotkeyAction>,
}

impl HotkeyRouter {
    pub fn new(cfg: &HotkeyConfig) -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new()
            .map_err(|e| format!("Не удалось инициализировать GlobalHotKeyManager: {}", e))?;

        let mut router = Self {
            manager,
            registered: Vec::new(),
            actions: HashMap::new(),
        };
        router.reload(cfg)?;
        Ok(router)
    }

    pub fn reload(&mut self, cfg: &HotkeyConfig) -> Result<(), String> {
        for hk in self.registered.drain(..) {
            let _ = self.manager.unregister(hk);
        }
        self.actions.clear();

        if let Err(err) = self.bind(&cfg.voice_mod_on, HotkeyAction::VoiceModOnNext) {
            eprintln!("[hotkeys] Предупреждение (voice_mod_on): {}", err);
        }
        if let Err(err) = self.bind(&cfg.voice_mod_off, HotkeyAction::VoiceModOff) {
            eprintln!("[hotkeys] Предупреждение (voice_mod_off): {}", err);
        }

        for (idx, maybe_spec) in cfg.direct_slots.iter().enumerate() {
            if let Some(spec) = maybe_spec {
                if !spec.trim().is_empty() {
                    if let Err(err) = self.bind(spec, HotkeyAction::DirectSlot(idx + 1)) {
                        eprintln!(
                            "[hotkeys] Предупреждение: не удалось назначить слот {} ({}): {}",
                            idx + 1,
                            spec,
                            err
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub fn action_for_id(&self, id: u32) -> Option<HotkeyAction> {
        self.actions.get(&id).copied()
    }

    fn bind(&mut self, spec: &str, action: HotkeyAction) -> Result<(), String> {
        let hk = parse_hotkey(spec)?;
        self.manager
            .register(hk)
            .map_err(|e| format!("Не удалось зарегистрировать хоткей '{}': {}", spec, e))?;
        self.actions.insert(hk.id(), action);
        self.registered.push(hk);
        Ok(())
    }
}

pub fn parse_hotkey(spec: &str) -> Result<HotKey, String> {
    let mut mods = Modifiers::empty();
    let mut key_code: Option<Code> = None;

    for raw_part in spec.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "alt" => mods |= Modifiers::ALT,
            "shift" => mods |= Modifiers::SHIFT,
            "win" | "super" | "meta" => mods |= Modifiers::SUPER,
            other => {
                if key_code.is_some() {
                    return Err(format!("Лишняя клавиша '{}' в '{}'", part, spec));
                }
                key_code = Some(parse_key_code(other)?);
            }
        }
    }

    let code = key_code.ok_or_else(|| format!("Не указана основная клавиша в '{}'", spec))?;
    let opt_mods = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(opt_mods, code))
}

fn parse_key_code(token: &str) -> Result<Code, String> {
    let code = match token {
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" | "digit0" => Code::Digit0,
        "1" | "digit1" => Code::Digit1,
        "2" | "digit2" => Code::Digit2,
        "3" | "digit3" => Code::Digit3,
        "4" | "digit4" => Code::Digit4,
        "5" | "digit5" => Code::Digit5,
        "6" | "digit6" => Code::Digit6,
        "7" | "digit7" => Code::Digit7,
        "8" | "digit8" => Code::Digit8,
        "9" | "digit9" => Code::Digit9,
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "numpad0" | "num0" => Code::Numpad0,
        "numpad1" | "num1" => Code::Numpad1,
        "numpad2" | "num2" => Code::Numpad2,
        "numpad3" | "num3" => Code::Numpad3,
        "numpad4" | "num4" => Code::Numpad4,
        "numpad5" | "num5" => Code::Numpad5,
        "numpad6" | "num6" => Code::Numpad6,
        "numpad7" | "num7" => Code::Numpad7,
        "numpad8" | "num8" => Code::Numpad8,
        "numpad9" | "num9" => Code::Numpad9,
        "space" => Code::Space,
        "insert" => Code::Insert,
        "delete" => Code::Delete,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" => Code::PageUp,
        "pagedown" => Code::PageDown,
        _ => return Err(format!("Неизвестная клавиша '{}'", token)),
    };
    Ok(code)
}
