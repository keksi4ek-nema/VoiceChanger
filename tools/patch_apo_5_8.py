#!/usr/bin/env python3
"""Точечный патч crates/voicechange-apo/src/apo.rs (Этап 5.8 — Игровой режим без прерываний):
1. Убирает ложный двойной pop в BroadcastHub (ранее вторая итерация цикла всегда возвращала 0
   и накручивала тысячи ложных shm_underruns!).
2. Увеличивает джиттер-подушку читателей BroadcastHub с 20 мс до 30 мс (3 коллбэка) и порог
   передачи Master-роли с 20 до 45 тиков, чтобы CS2 + Discord не сбрасывали буфер посреди слова.
3. Убирает спам однотипных строк `SUGGESTED_OPPOSITE_FMT` при переборе форматов игрой/Windows.
"""

from pathlib import Path
import sys

apo_path = Path("crates/voicechange-apo/src/apo.rs")
if not apo_path.exists():
    sys.exit(f"ОШИБКА: не найден {apo_path}")

src = apo_path.read_text(encoding="utf-8")

# 1. Тихий возврат S_FALSE при переборе нестандартных форматов (без спама в apo_debug.log)
spam_block = """                        debug_log(&format!(
                            "{} SUGGESTED_OPPOSITE_FMT (S_FALSE): req={}Hz/{}ch/{}b -> opp={:?} {}Hz/{}ch",
                            label,
                            req_fmt.fFramesPerSecond,
                            req_fmt.dwSamplesPerFrame,
                            req_fmt.dwBytesPerSampleContainer * 8,
                            opp_det,
                            opp_fmt.fFramesPerSecond,
                            opp_fmt.dwSamplesPerFrame
                        ));"""
if spam_block in src:
    src = src.replace(spam_block, "                        let _ = opp_det;", 1)
    print("[1/2] Убран спам SUGGESTED_OPPOSITE_FMT в apo_debug.log.")
else:
    print("[1/2] Блок лога SUGGESTED_OPPOSITE_FMT уже очищен или отличается.")

# 2. Обновлённый BroadcastHub (без ложного двойного pop + 30-мс подушка + стабильный Master)
new_hub = r"""const BROADCAST_RING_CAP: usize = 48_000 * 2; // ~2 сек @ 48 кГц моно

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
        // Увеличен запас stale до 45 тиков (~450 мс), чтобы CS2 + Discord не отбирали Master посреди фразы.
        let master_stale = self.global_tick.wrapping_sub(self.master_last_tick) > 45;
        if self.master_id == 0 || self.master_id == instance_id || master_stale {
            if self.master_id != instance_id {
                self.master_id = instance_id;
                shm.clear_buffers();
                shm.publish_format(sample_rate, channels);
            }
            self.master_last_tick = self.global_tick;

            shm.push_mic_samples(input);

            // Одиночный неблокирующий pop (без лишней второй итерации, которая накручивала shm_underruns!)
            let popped = shm.pop_processed_samples(&mut self.tmp_pop);
            for &s in &self.tmp_pop[..popped] {
                let idx = (self.write_pos as usize) % BROADCAST_RING_CAP;
                self.ring[idx] = s;
                self.write_pos = self.write_pos.wrapping_add(1);
            }
        }

        // Очищаем слоты давно закрытых приложений (> 120 тиков без активности).
        for slot in &mut self.readers {
            if slot.id != 0 && self.global_tick.wrapping_sub(slot.last_tick) > 120 {
                *slot = ReaderSlot::EMPTY;
            }
        }

        // 2. Каждый экземпляр (CS2, Discord, Telegram, OBS) читает по личному курсору с 30-мс подушкой.
        let need = output.len() as u64;
        let cushion = need.saturating_mul(3); // ~30 мс запас под активной игровой нагрузкой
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
        // Если буфер уплыл больше чем на ~150 мс — мягко подтягиваем к актуальной 30-мс подушке.
        if avail > need.saturating_mul(15) {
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
            // При редком underrun плавно затухаем без щелчка и не сбрасываем primed на одиночном промахе
            let mut last = slot.last_sample;
            for s in output.iter_mut() {
                last *= 0.94;
                *s = last;
            }
            slot.last_sample = last;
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
assert src.count("{") == src.count("}"), "Ошибка баланса скобок после патча apo.rs!"
apo_path.write_text(src, encoding="utf-8", newline="\n")
print("[2/2] BroadcastHub обновлён (30-мс подушка, 0 ложных shm_underruns, стабильный Master).")
