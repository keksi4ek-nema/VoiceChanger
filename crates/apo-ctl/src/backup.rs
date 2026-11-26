use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use winreg::enums::RegType;
use winreg::{RegKey, RegValue};

use crate::constants::BACKUP_DIR;

#[derive(Debug, Serialize, Deserialize)]
pub struct SavedRegValue {
    pub name: String,
    pub reg_type: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceBackup {
    pub device_guid: String,
    pub friendly_name: String,
    pub fx_key_existed: bool,
    pub fx_values: Vec<SavedRegValue>,
    pub prev_disable_protected_audiodg: Option<u32>,
}

pub fn reg_type_to_u32(rt: &RegType) -> u32 {
    match rt {
        RegType::REG_NONE => 0,
        RegType::REG_SZ => 1,
        RegType::REG_EXPAND_SZ => 2,
        RegType::REG_BINARY => 3,
        RegType::REG_DWORD => 4,
        RegType::REG_DWORD_BIG_ENDIAN => 5,
        RegType::REG_LINK => 6,
        RegType::REG_MULTI_SZ => 7,
        RegType::REG_RESOURCE_LIST => 8,
        RegType::REG_FULL_RESOURCE_DESCRIPTOR => 9,
        RegType::REG_RESOURCE_REQUIREMENTS_LIST => 10,
        RegType::REG_QWORD => 11,
    }
}

pub fn u32_to_reg_type(code: u32) -> RegType {
    match code {
        0 => RegType::REG_NONE,
        1 => RegType::REG_SZ,
        2 => RegType::REG_EXPAND_SZ,
        3 => RegType::REG_BINARY,
        4 => RegType::REG_DWORD,
        5 => RegType::REG_DWORD_BIG_ENDIAN,
        6 => RegType::REG_LINK,
        7 => RegType::REG_MULTI_SZ,
        8 => RegType::REG_RESOURCE_LIST,
        9 => RegType::REG_FULL_RESOURCE_DESCRIPTOR,
        10 => RegType::REG_RESOURCE_REQUIREMENTS_LIST,
        11 => RegType::REG_QWORD,
        _ => RegType::REG_BINARY,
    }
}

pub fn backup_path_for(device_guid: &str) -> PathBuf {
    let clean = device_guid.trim_matches(|c| c == '{' || c == '}');
    Path::new(BACKUP_DIR).join(format!("{}.json", clean))
}

pub fn capture_fx_values(fx_key: &RegKey) -> Vec<SavedRegValue> {
    let mut values = Vec::new();
    for item in fx_key.enum_values().flatten() {
        let (name, val) = item;
        values.push(SavedRegValue {
            name,
            reg_type: reg_type_to_u32(&val.vtype),
            bytes: val.bytes,
        });
    }
    values
}

pub fn save_backup_if_missing(backup: &DeviceBackup) -> Result<(PathBuf, bool), String> {
    fs::create_dir_all(BACKUP_DIR)
        .map_err(|e| format!("Не удалось создать папку бэкапов {}: {}", BACKUP_DIR, e))?;
    let path = backup_path_for(&backup.device_guid);
    if path.exists() {
        return Ok((path, false));
    }
    let json = serde_json::to_string_pretty(backup)
        .map_err(|e| format!("Ошибка сериализации бэкапа: {}", e))?;
    fs::write(&path, json)
        .map_err(|e| format!("Не удалось записать бэкап {}: {}", path.display(), e))?;
    Ok((path, true))
}

pub fn load_backup(path: &Path) -> Result<DeviceBackup, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("Не удалось прочитать бэкап {}: {}", path.display(), e))?;
    serde_json::from_str(&content)
        .map_err(|e| format!("Повреждён JSON бэкапа {}: {}", path.display(), e))
}

pub fn list_backups() -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(BACKUP_DIR) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect()
}

pub fn restore_fx_values(fx_key: &RegKey, saved: &[SavedRegValue]) -> Result<(), String> {
    let existing_names: Vec<String> = fx_key
        .enum_values()
        .flatten()
        .map(|(name, _)| name)
        .collect();

    for name in existing_names {
        let _ = fx_key.delete_value(&name);
    }

    for entry in saved {
        let raw = RegValue {
            bytes: entry.bytes.clone(),
            vtype: u32_to_reg_type(entry.reg_type),
        };
        fx_key
            .set_raw_value(&entry.name, &raw)
            .map_err(|e| format!("Не удалось восстановить значение '{}': {}", entry.name, e))?;
    }

    Ok(())
}
