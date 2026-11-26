#!/usr/bin/env python3
"""Точечный патч crates/voicechange-apo/src/apo.rs (Этап 4.6):
1. Исправляет is_format_supported: возвращает S_FALSE + *pp_supported = p_opposite при
   несовпадении форматов (чтобы Discord WASAPI подключался через системный конвертер Windows,
   а не обходил наш APO).
2. Добавляет в BroadcastHub 20-мс джиттер-подушку для каждого читателя, мягкий спад при
   редких underrun и автоочистку закрытых приложений (Discord/Telegram/OBS).
"""

from pathlib import Path
import sys

apo_path = Path("crates/voicechange-apo/src/apo.rs")
if not apo_path.exists():
    sys.exit(f"ОШИБКА: не найден {apo_path}")

src = apo_path.read_text(encoding="utf-8")
changed = False

# --- Патч 1: S_FALSE в is_format_supported ---
old_fmt_block = """        if !p_opposite.is_null() {
            let opp = ManuallyDrop::new(IAudioMediaType::from_raw(p_opposite));
            let mut opp_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
            if let Err(e) = opp.GetUncompressedAudioFormat(&mut opp_fmt) {
                return e.code();
            }
            if opp_fmt.dwSamplesPerFrame != req_fmt.dwSamplesPerFrame
                || opp_fmt.dwBytesPerSampleContainer != req_fmt.dwBytesPerSampleContainer
                || (opp_fmt.fFramesPerSecond - req_fmt.fFramesPerSecond).abs() > 0.5
            {
                return APOERR_FORMAT_NOT_SUPPORTED;
            }
        }"""

new_fmt_block = """        if !p_opposite.is_null() {
            let opp = ManuallyDrop::new(IAudioMediaType::from_raw(p_opposite));
            let mut opp_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
            if let Err(e) = opp.GetUncompressedAudioFormat(&mut opp_fmt) {
                return e.code();
            }
            if opp_fmt.dwSamplesPerFrame != req_fmt.dwSamplesPerFrame
                || opp_fmt.dwBytesPerSampleContainer != req_fmt.dwBytesPerSampleContainer
                || (opp_fmt.fFramesPerSecond - req_fmt.fFramesPerSecond).abs() > 0.5
            {
                if let Some(opp_det) = Self::detect_sample_format(&opp_fmt) {
                    debug_log(&format!(
                        "{} SUGGESTED_OPPOSITE (S_FALSE): req={} Hz/{} ch -> opp={:?} {} Hz/{} ch",
                        label,
                        req_fmt.fFramesPerSecond,
                        req_fmt.dwSamplesPerFrame,
                        opp_det,
                        opp_fmt.fFramesPerSecond,
                        opp_fmt.dwSamplesPerFrame
                    ));
                    let owned_opp: IAudioMediaType = (*opp).clone();
                    *pp_supported = owned_opp.into_raw();
                    return HRESULT(1); // S_FALSE: audiodg вставит системный конвертер
                }
                debug_log(&format!(
                    "{} REJECTED_MISMATCH: req={} Hz/{} ch, opp={} Hz/{} ch",
                    label,
                    req_fmt.fFramesPerSecond,
                    req_fmt.dwSamplesPerFrame,
                    opp_fmt.fFramesPerSecond,
                    opp_fmt.dwSamplesPerFrame
                ));
                return APOERR_FORMAT_NOT_SUPPORTED;
            }
        }"""

if "SUGGESTED_OPPOSITE (S_FALSE)" in src:
    print("[1/3] is_format_supported уже пропатчен.")
elif old_fmt_block in src:
    src = src.replace(old_fmt_block, new_fmt_block, 1)
    changed = True
    print("[1/3] is_format_supported обновлён (S_FALSE + p_opposite для Discord).")
else:
    sys.exit("ОШИБКА: не найден блок is_format_supported в apo.rs!")

# Also handle case where req is unsupported (e.g. 24-bit int) while opposite IS supported (F32/I16)
old_reject_block = """        let Some(detected) = Self::detect_sample_format(&req_fmt) else {
            debug_log(&format!(
                "{} REJECTED: sr={}, ch={}, bytes={}, bits={}",
                label,
                req_fmt.fFramesPerSecond,
                req_fmt.dwSamplesPerFrame,
                req_fmt.dwBytesPerSampleContainer,
                req_fmt.dwValidBitsPerSample
            ));
            return APOERR_FORMAT_NOT_SUPPORTED;
        };"""

new_reject_block = """        let Some(detected) = Self::detect_sample_format(&req_fmt) else {
            if !p_opposite.is_null() {
                let opp = ManuallyDrop::new(IAudioMediaType::from_raw(p_opposite));
                let mut opp_fmt = UNCOMPRESSEDAUDIOFORMAT::default();
                if opp.GetUncompressedAudioFormat(&mut opp_fmt).is_ok() {
                    if let Some(opp_det) = Self::detect_sample_format(&opp_fmt) {
                        debug_log(&format!(
                            "{} SUGGESTED_OPPOSITE_FMT (S_FALSE): req={}Hz/{}ch/{}b -> opp={:?} {}Hz/{}ch",
                            label,
                            req_fmt.fFramesPerSecond,
                            req_fmt.dwSamplesPerFrame,
                            req_fmt.dwBytesPerSampleContainer * 8,
                            opp_det,
                            opp_fmt.fFramesPerSecond,
                            opp_fmt.dwSamplesPerFrame
                        ));
                        let owned_opp: IAudioMediaType = (*opp).clone();
                        *pp_supported = owned_opp.into_raw();
                        return HRESULT(1); // S_FALSE
                    }
                }
            }
            debug_log(&format!(
                "{} REJECTED: sr={}, ch={}, bytes={}, bits={}",
                label,
                req_fmt.fFramesPerSecond,
                req_fmt.dwSamplesPerFrame,
                req_fmt.dwBytesPerSampleContainer,
                req_fmt.dwValidBitsPerSample
            ));
            return APOERR_FORMAT_NOT_SUPPORTED;
        };"""

if "SUGGESTED_OPPOSITE_FMT (S_FALSE)" in src:
    print("[2/3] detect_sample_format fallback уже пропатчен.")
elif old_reject_block in src:
    src = src.replace(old_reject_block, new_reject_block, 1)
    changed = True
    print("[2/3] detect_sample_format fallback обновлён (S_FALSE при 24-bit/нестандартном формате).")
else:
    print("[2/3] Предупреждение: блок detect_sample_format не совпал, пропущен.")

# --- Патч 3: улучшенный BroadcastHub (20-мс джиттер-подушка + плавный underrun + очистка читателей) ---
new_hub = """const BROADCAST_RING_CAP: usize = 48_000 * 2; // ~2 сек @ 48 кГц моно

#[derive(Clone, Copy)]
struct ReaderSlot {
    id: usize,
    read_pos: u64,
    last_tick: u64,
    primed: bool,
    last_sample: f32,
}

impl ReaderSlot {
    const EMPTY: Self = Self {
        id: 0,
        read_pos: 0,
        last_tick: 0,
        primed: false,
        last_sample: 0.0,
    };
}

struct BroadcastHub {
    master_id: usize,
    master_last_tick: u64,
    global_tick: u64,
    write_pos: u64,
    ring: Vec<f32>,
    tmp_pop: Vec<f32>,
    readers: [ReaderSlot; 16],
}

impl BroadcastHub {
    fn new() -> Self {
        Self {
            master_id: 0,
            master_last_tick: 0,
            global_tick: 0,
            write_pos: 0,
            ring: vec![0.0; BROADCAST_RING_CAP],
            tmp_pop: vec![0.0; 4096],
            readers: [ReaderSlot::EMPTY; 16],
        }
    }

    fn process_active(
        &mut self,
        instance_id: usize,
        shm: &apo_ipc::ShmClient,
        input: &[f32],
        output: &mut [f32],
        sample_rate: u32,
        channels: u32,
    ) {
        self.global_tick = self.global_tick.wrapping_add(1);

        // 1. Только один экземпляр APO (Master) пишет в mic_ring и забирает выход из proc_ring.
        let master_stale = self.global_tick.wrapping_sub(self.master_last_tick) > 20;
        if self.master_id == 0 || self.master_id == instance_id || master_stale {
            if self.master_id != instance_id {
                self.master_id = instance_id;
                shm.clear_buffers();
                shm.publish_format(sample_rate, channels);
            }
            self.master_last_tick = self.global_tick;

            shm.push_mic_samples(input);

            loop {
                let popped = shm.pop_processed_samples(&mut self.tmp_pop);
                if popped == 0 {
                    break;
                }
                for &s in &self.tmp_pop[..popped] {
                    let idx = (self.write_pos as usize) % BROADCAST_RING_CAP;
                    self.ring[idx] = s;
                    self.write_pos = self.write_pos.wrapping_add(1);
                }
                if popped < self.tmp_pop.len() {
                    break;
                }
            }
        }

        // Очищаем слоты давно закрытых приложений (> 80 тиков без активности).
        for slot in &mut self.readers {
            if slot.id != 0 && self.global_tick.wrapping_sub(slot.last_tick) > 80 {
                *slot = ReaderSlot::EMPTY;
            }
        }

        // 2. Каждый экземпляр (Discord, Telegram, OBS) читает по личному курсору с 20-мс подушкой.
        let need = output.len() as u64;
        let cushion = need.saturating_mul(2); // ~20 мс запас против джиттера ОС
        let slot_idx = self
            .readers
            .iter()
            .position(|s| s.id == instance_id)
            .or_else(|| self.readers.iter().position(|s| s.id == 0))
            .unwrap_or(0);

        let slot = &mut self.readers[slot_idx];
        if slot.id != instance_id {
            *slot = ReaderSlot {
                id: instance_id,
                read_pos: self.write_pos,
                last_tick: self.global_tick,
                primed: false,
                last_sample: 0.0,
            };
        }
        slot.last_tick = self.global_tick;

        if !slot.primed {
            if self.write_pos.saturating_sub(slot.read_pos) >= cushion {
                slot.read_pos = self.write_pos.saturating_sub(cushion);
                slot.primed = true;
            } else {
                output.fill(0.0);
                return;
            }
        }

        let avail = self.write_pos.saturating_sub(slot.read_pos);
        // Если буфер уплыл больше чем на ~200 мс — мягко подтягиваем к актуальной 20-мс подушке.
        if avail > need.saturating_mul(20) {
            slot.read_pos = self.write_pos.saturating_sub(cushion);
        }

        let avail = self.write_pos.saturating_sub(slot.read_pos);
        if avail >= need {
            let mut last = slot.last_sample;
            for s in output.iter_mut() {
                let idx = (slot.read_pos as usize) % BROADCAST_RING_CAP;
                let v = self.ring[idx];
                *s = v;
                last = v;
                slot.read_pos = slot.read_pos.wrapping_add(1);
            }
            slot.last_sample = last;
        } else {
            // При редком underrun плавно затухаем вместо резкого обрыва в 0.0 (без щелчка)
            let mut last = slot.last_sample;
            for s in output.iter_mut() {
                last *= 0.92;
                *s = last;
            }
            slot.last_sample = last;
            slot.primed = false;
            slot.read_pos = self.write_pos;
        }
    }

    fn on_bypass(&mut self, instance_id: usize) {
        if self.master_id == instance_id {
            self.master_id = 0;
        }
        for slot in &mut self.readers {
            if slot.id == instance_id {
                *slot = ReaderSlot::EMPTY;
            }
        }
    }
}

fn broadcast_hub() -> &'static std::sync::Mutex<BroadcastHub> {
    static HUB: OnceLock<std::sync::Mutex<BroadcastHub>> = OnceLock::new();
    HUB.get_or_init(|| std::sync::Mutex::new(BroadcastHub::new()))
}
"""

hub_marker = "const BROADCAST_RING_CAP: usize = 48_000 * 2;"
idx = src.find(hub_marker)
if idx == -1:
    sys.exit("ОШИБКА: не найден BroadcastHub в конце apo.rs!")

src = src[:idx] + new_hub
changed = True
print("[3/3] BroadcastHub обновлён (20-мс подушка + плавный underrun + автоочистка слотов).")

assert src.count("{") == src.count("}"), "Ошибка баланса скобок после патча apo.rs!"
apo_path.write_text(src, encoding="utf-8", newline="\n")
print("Готово: crates/voicechange-apo/src/apo.rs успешно обновлён!")
