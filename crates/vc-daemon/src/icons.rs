use std::path::Path;

use image::imageops::FilterType;
use tray_icon::Icon;

/// Загружает пользовательскую иконку голоса (PNG/JPG/BMP/ICO) или генерирует
/// чёткий цветной значок 32x32 с номером активного слота (1..5).
pub fn icon_for_slot(slot_number: usize, custom_path: Option<&Path>) -> Icon {
    if let Some(path) = custom_path {
        if let Ok(img) = image::open(path) {
            let resized = img.resize_exact(32, 32, FilterType::Lanczos3).to_rgba8();
            if let Ok(icon) = Icon::from_rgba(resized.into_raw(), 32, 32) {
                return icon;
            }
        }
    }
    procedural_slot_icon(slot_number)
}

fn procedural_slot_icon(slot_number: usize) -> Icon {
    let bg: [u8; 4] = match slot_number {
        1 => [90, 98, 110, 255],   // Слот 1: серый (Оригинал / Bypass)
        2 => [0, 168, 232, 255],   // Слот 2: голубой
        3 => [34, 197, 94, 255],   // Слот 3: зелёный
        4 => [245, 158, 11, 255],  // Слот 4: янтарный
        5 => [192, 38, 211, 255],  // Слот 5: пурпурный
        _ => [90, 98, 110, 255],
    };
    let fg: [u8; 4] = [255, 255, 255, 255];

    let mut rgba = vec![0u8; 32 * 32 * 4];
    for y in 0..32i32 {
        for x in 0..32i32 {
            let dx = x as f32 - 15.5;
            let dy = y as f32 - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 14.5 {
                let idx = ((y * 32 + x) * 4) as usize;
                rgba[idx..idx + 4].copy_from_slice(&bg);
            }
        }
    }

    let glyph = digit_glyph_5x7(slot_number);
    let scale = 3i32;
    let start_x = 9i32;
    let start_y = 6i32;

    for (row, bits) in glyph.iter().enumerate() {
        for col in 0..5 {
            if (bits & (1 << (4 - col))) != 0 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let px = start_x + (col as i32) * scale + sx;
                        let py = start_y + (row as i32) * scale + sy;
                        if (0..32).contains(&px) && (0..32).contains(&py) {
                            let idx = ((py * 32 + px) * 4) as usize;
                            rgba[idx..idx + 4].copy_from_slice(&fg);
                        }
                    }
                }
            }
        }
    }

    Icon::from_rgba(rgba, 32, 32).expect("valid 32x32 RGBA icon")
}

fn digit_glyph_5x7(digit: usize) -> [u8; 7] {
    match digit {
        1 => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        2 => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
        3 => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        4 => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        5 => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        _ => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
    }
}