use std::collections::HashMap;

use crate::config::{PoolTemplate, VoiceProfile};
use crate::processor::{ProcessorFactory, VoiceProcessor};

/// Общее количество слотов в активном пуле: 1 (Оригинал) + 4 настраиваемых голоса.
pub const ACTIVE_POOL_SIZE: usize = 5;

/// Снимок состояния одного слота для отображения в трее / UI.
#[derive(Debug, Clone)]
pub struct SlotInfo {
    /// Номер слота для пользователя (1..=5).
    pub slot_number: usize,
    pub is_original: bool,
    pub voice_id: Option<String>,
    pub name: String,
    pub icon_path: Option<String>,
    pub backend: &'static str,
    /// Причина недоступности слота (если `Some`, слот в режиме fail-closed и выдаёт тишину).
    pub load_error: Option<String>,
}

/// Предзагруженный в память слот 2..5.
pub struct LoadedSlot {
    pub profile: VoiceProfile,
    pub processor: Box<dyn VoiceProcessor>,
}

impl LoadedSlot {
    #[inline]
    pub fn is_available(&self) -> bool {
        self.processor.load_error().is_none()
    }
}

/// Собирает один слот: загружает нейросеть / создаёт DSP-процессор. Операция может быть долгой —
/// вызывайте её НЕ из аудиопотока.
pub fn build_slot(profile: VoiceProfile, factory: &dyn ProcessorFactory) -> LoadedSlot {
    let processor = factory.build(&profile);
    LoadedSlot { profile, processor }
}

/// Собирает все слоты шаблона (слоты 2..5) заранее, в вызывающем потоке.
pub fn build_template_slots(
    template: &PoolTemplate,
    voices: &HashMap<String, VoiceProfile>,
    factory: &dyn ProcessorFactory,
) -> [Option<LoadedSlot>; 4] {
    let mut out: [Option<LoadedSlot>; 4] = [None, None, None, None];
    for (i, slot_voice_id) in template.slots.iter().enumerate().take(4) {
        out[i] = slot_voice_id
            .as_ref()
            .and_then(|id| voices.get(id))
            .map(|profile| build_slot(profile.clone(), factory));
    }
    out
}

/// Среда выполнения активного пула голосов.
/// Инвариант: индекс 0 (Слот 1) — всегда неизменяемый оригинал.
pub struct ActivePoolRuntime {
    template_id: String,
    template_name: String,
    /// Индекс активного слота: 0 = Слот 1 (Оригинал), 1..=4 = Слоты 2..5.
    active_index: usize,
    /// Четыре предзагруженных слота (соответствуют слотам 2, 3, 4, 5).
    mod_slots: [Option<LoadedSlot>; 4],
}

impl ActivePoolRuntime {
    pub fn from_template(
        template: &PoolTemplate,
        voices: &HashMap<String, VoiceProfile>,
        factory: &dyn ProcessorFactory,
    ) -> Self {
        let mut runtime = Self {
            template_id: template.id.clone(),
            template_name: template.name.clone(),
            active_index: 0,
            mod_slots: [None, None, None, None],
        };
        runtime.apply_template(template, voices, factory);
        runtime
    }

    /// Замена всего активного пула выбранным шаблоном.
    /// Сборка процессоров (загрузка нейросетей) выполняется здесь, в вызывающем потоке.
    /// Для аудиопотока используйте `build_template_slots` + `apply_template_prebuilt`.
    pub fn apply_template(
        &mut self,
        template: &PoolTemplate,
        voices: &HashMap<String, VoiceProfile>,
        factory: &dyn ProcessorFactory,
    ) {
        let slots = build_template_slots(template, voices, factory);
        let _old = self.apply_template_prebuilt(template, slots);
    }

    /// Мгновенно подставляет уже собранные слоты шаблона (без загрузки моделей).
    /// Возвращает вытесненные слоты: их `Drop` может быть долгим (остановка рабочих потоков нейросети),
    /// поэтому вызывающий код должен уничтожать их вне аудиопотока.
    pub fn apply_template_prebuilt(
        &mut self,
        template: &PoolTemplate,
        slots: [Option<LoadedSlot>; 4],
    ) -> Vec<LoadedSlot> {
        self.template_id = template.id.clone();
        self.template_name = template.name.clone();

        let mut displaced = Vec::new();
        for (i, new_slot) in slots.into_iter().enumerate() {
            if let Some(old) = std::mem::replace(&mut self.mod_slots[i], new_slot) {
                displaced.push(old);
            }
        }

        if self.active_index > 0 && self.mod_slots[self.active_index - 1].is_none() {
            self.active_index = 0;
        }
        displaced
    }

    /// Проверяет номер слота для замены (разрешены только слоты 2..=5).
    pub fn validate_slot_number(slot_number: usize) -> Result<(), String> {
        if slot_number == 1 {
            return Err("Слот 1 (Оригинал) изменять нельзя.".to_string());
        }
        if !(2..=ACTIVE_POOL_SIZE).contains(&slot_number) {
            return Err(format!("Недопустимый номер слота: {}.", slot_number));
        }
        Ok(())
    }

    /// Заменяет один слот активного пула (разрешены только слоты 2..=5).
    /// Сборка процессора выполняется здесь, в вызывающем потоке.
    pub fn set_slot(
        &mut self,
        slot_number: usize,
        profile: Option<VoiceProfile>,
        factory: &dyn ProcessorFactory,
    ) -> Result<(), String> {
        Self::validate_slot_number(slot_number)?;
        let slot = profile.map(|p| build_slot(p, factory));
        let _old = self.set_slot_prebuilt(slot_number, slot)?;
        Ok(())
    }

    /// Подставляет уже собранный слот. Возвращает вытесненный слот (его нужно уничтожить вне аудиопотока).
    pub fn set_slot_prebuilt(
        &mut self,
        slot_number: usize,
        slot: Option<LoadedSlot>,
    ) -> Result<Vec<LoadedSlot>, String> {
        Self::validate_slot_number(slot_number)?;
        let idx = slot_number - 2;
        let old = std::mem::replace(&mut self.mod_slots[idx], slot);

        if self.active_index == slot_number - 1 && self.mod_slots[idx].is_none() {
            self.active_index = 0;
        }
        Ok(old.into_iter().collect())
    }

    /// Мгновенно меняет местами два слота (0..4) в памяти без пересоздания нейросетей!
    pub fn swap_slots(&mut self, idx_a: usize, idx_b: usize) {
        if idx_a >= 4 || idx_b >= 4 || idx_a == idx_b {
            return;
        }
        self.mod_slots.swap(idx_a, idx_b);
        if self.active_index == idx_a + 1 {
            self.active_index = idx_b + 1;
        } else if self.active_index == idx_b + 1 {
            self.active_index = idx_a + 1;
        }
    }

    /// Обновляет отображаемое имя активного шаблона без пересборки слотов.
    pub fn rename_template(&mut self, new_name: String) {
        self.template_name = new_name;
    }

    /// Хоткей «Включить Войс мод»: переключает на следующий заполненный голос в слотах 2–5 по кругу.
    pub fn trigger_voice_mod_next(&mut self) -> usize {
        self.trigger_voice_mod_next_with_context(&[], 48_000)
    }

    /// Переключение на следующий голос по кругу с передачей живого контекста микрофона (L8).
    pub fn trigger_voice_mod_next_with_context(
        &mut self,
        recent_mono: &[f32],
        sample_rate: u32,
    ) -> usize {
        let start = if self.active_index == 0 {
            0
        } else {
            self.active_index % 4
        };

        for offset in 0..4 {
            let candidate = (start + offset) % 4;
            if let Some(slot) = self.mod_slots[candidate].as_mut() {
                if !slot.is_available() {
                    continue;
                }
                if self.active_index != candidate + 1 {
                    if recent_mono.is_empty() {
                        slot.processor.reset();
                    } else {
                        slot.processor.warm_start(recent_mono, sample_rate);
                    }
                    self.active_index = candidate + 1;
                }
                return self.active_slot_number();
            }
        }

        self.active_index = 0;
        1
    }

    /// Хоткей «Выключить Войс мод»: немедленный сброс на Слот 1 (Оригинал).
    pub fn trigger_voice_mod_off(&mut self) -> usize {
        self.active_index = 0;
        1
    }

    /// Прямой выбор слота 1..=5 (пустой слот не активируется).
    pub fn select_slot(&mut self, slot_number: usize) -> Option<usize> {
        self.select_slot_with_context(slot_number, &[], 48_000)
    }

    /// Прямой выбор слота 1..=5 с передачей живого контекста микрофона (L8).
    pub fn select_slot_with_context(
        &mut self,
        slot_number: usize,
        recent_mono: &[f32],
        sample_rate: u32,
    ) -> Option<usize> {
        if slot_number == 1 {
            self.active_index = 0;
            return Some(1);
        }
        if (2..=ACTIVE_POOL_SIZE).contains(&slot_number) {
            if let Some(slot) = self.mod_slots[slot_number - 2].as_mut() {
                if !slot.is_available() {
                    return None;
                }
                if self.active_index != slot_number - 1 {
                    if recent_mono.is_empty() {
                        slot.processor.reset();
                    } else {
                        slot.processor.warm_start(recent_mono, sample_rate);
                    }
                    self.active_index = slot_number - 1;
                }
                return Some(slot_number);
            }
        }
        None
    }

    #[inline]
    pub fn active_slot_number(&self) -> usize {
        self.active_index + 1
    }

    #[inline]
    pub fn is_voice_mod_active(&self) -> bool {
        self.active_index > 0
    }

    pub fn active_loaded_slot_mut(&mut self) -> Option<&mut LoadedSlot> {
        if self.active_index == 0 {
            None
        } else {
            self.mod_slots[self.active_index - 1].as_mut()
        }
    }

    pub fn template_id(&self) -> &str {
        &self.template_id
    }

    pub fn template_name(&self) -> &str {
        &self.template_name
    }

    pub fn slots_info(&self) -> Vec<SlotInfo> {
        let mut out = Vec::with_capacity(ACTIVE_POOL_SIZE);
        out.push(SlotInfo {
            slot_number: 1,
            is_original: true,
            voice_id: None,
            name: "Оригинал (Bypass)".to_string(),
            icon_path: None,
            backend: "bypass",
            load_error: None,
        });

        for (i, slot) in self.mod_slots.iter().enumerate() {
            match slot {
                Some(loaded) => out.push(SlotInfo {
                    slot_number: i + 2,
                    is_original: false,
                    voice_id: Some(loaded.profile.id.clone()),
                    name: loaded.profile.name.clone(),
                    icon_path: loaded.profile.icon_path.clone(),
                    backend: loaded.processor.backend_label(),
                    load_error: loaded.processor.load_error().map(str::to_string),
                }),
                None => out.push(SlotInfo {
                    slot_number: i + 2,
                    is_original: false,
                    voice_id: None,
                    name: "(Пустой слот)".to_string(),
                    icon_path: None,
                    backend: "none",
                    load_error: None,
                }),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{BuiltinDspKind, VoiceEngineConfig};
    use crate::processor::DefaultProcessorFactory;

    fn sample_rvc_profile(id: &str) -> VoiceProfile {
        VoiceProfile {
            id: id.to_string(),
            name: "Broken RVC".to_string(),
            icon_path: None,
            gain_db: 0.0,
            engine: VoiceEngineConfig::RvcOnnx {
                model_path: "models/voices/missing/model.onnx".to_string(),
                index_path: None,
                index_rate: 0.5,
                pitch_semitones: 0,
                protect: 0.35,
                sample_rate: 48_000,
                version: "v2".to_string(),
                has_f0: true,
            },
        }
    }

    fn sample_dsp_profile(id: &str) -> VoiceProfile {
        VoiceProfile {
            id: id.to_string(),
            name: "Robot".to_string(),
            icon_path: None,
            gain_db: 0.0,
            engine: VoiceEngineConfig::BuiltinDsp {
                effect: BuiltinDspKind::Robot,
            },
        }
    }

    #[test]
    fn test_failed_rvc_placeholder_outputs_silence() {
        let factory = DefaultProcessorFactory;
        let mut proc = factory.build(&sample_rvc_profile("broken"));
        assert!(proc.load_error().is_some());
        let mut buf: Vec<f32> = (0..480).map(|i| (i as f32 * 0.1).sin()).collect();
        proc.process(&mut buf, 48_000, 1);
        assert!(buf.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn test_pool_skips_failed_slots_on_select_and_next() {
        let factory = DefaultProcessorFactory;
        let mut voices = HashMap::new();
        voices.insert("broken".to_string(), sample_rvc_profile("broken"));
        voices.insert("robot".to_string(), sample_dsp_profile("robot"));

        let tpl = PoolTemplate {
            id: "t1".to_string(),
            name: "Test".to_string(),
            slots: [
                Some("broken".to_string()),
                Some("robot".to_string()),
                None,
                None,
            ],
        };
        let mut pool = ActivePoolRuntime::from_template(&tpl, &voices, &factory);
        let info = pool.slots_info();
        assert!(info[1].load_error.is_some());
        assert!(info[2].load_error.is_none());

        assert_eq!(pool.select_slot(2), None);
        assert_eq!(pool.active_slot_number(), 1);

        assert_eq!(pool.trigger_voice_mod_next(), 3);
        assert_eq!(pool.active_slot_number(), 3);
    }
}
