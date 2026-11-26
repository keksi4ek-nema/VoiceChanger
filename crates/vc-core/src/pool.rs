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
}

/// Предзагруженный в память слот 2..5.
pub struct LoadedSlot {
    pub profile: VoiceProfile,
    pub processor: Box<dyn VoiceProcessor>,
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

    /// Мгновенная замена всего активного пула выбранным шаблоном.
    pub fn apply_template(
        &mut self,
        template: &PoolTemplate,
        voices: &HashMap<String, VoiceProfile>,
        factory: &dyn ProcessorFactory,
    ) {
        self.template_id = template.id.clone();
        self.template_name = template.name.clone();

        for (i, slot_voice_id) in template.slots.iter().enumerate() {
            self.mod_slots[i] = slot_voice_id
                .as_ref()
                .and_then(|id| voices.get(id))
                .map(|profile| LoadedSlot {
                    profile: profile.clone(),
                    processor: factory.build(profile),
                });
        }

        if self.active_index > 0 && self.mod_slots[self.active_index - 1].is_none() {
            self.active_index = 0;
        }
    }

    /// Заменяет один слот активного пула (разрешены только слоты 2..=5).
    pub fn set_slot(
        &mut self,
        slot_number: usize,
        profile: Option<VoiceProfile>,
        factory: &dyn ProcessorFactory,
    ) -> Result<(), String> {
        if slot_number == 1 {
            return Err("Слот 1 (Оригинал) изменять нельзя.".to_string());
        }
        if !(2..=ACTIVE_POOL_SIZE).contains(&slot_number) {
            return Err(format!("Недопустимый номер слота: {}.", slot_number));
        }
        let idx = slot_number - 2;
        self.mod_slots[idx] = profile.map(|p| {
            let processor = factory.build(&p);
            LoadedSlot {
                profile: p,
                processor,
            }
        });

        if self.active_index == slot_number - 1 && self.mod_slots[idx].is_none() {
            self.active_index = 0;
        }
        Ok(())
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
        let start = if self.active_index == 0 {
            0
        } else {
            self.active_index % 4
        };

        for offset in 0..4 {
            let candidate = (start + offset) % 4;
            if let Some(slot) = self.mod_slots[candidate].as_mut() {
                slot.processor.reset();
                self.active_index = candidate + 1;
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
        if slot_number == 1 {
            self.active_index = 0;
            return Some(1);
        }
        if (2..=ACTIVE_POOL_SIZE).contains(&slot_number) {
            if let Some(slot) = self.mod_slots[slot_number - 2].as_mut() {
                slot.processor.reset();
                self.active_index = slot_number - 1;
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
                }),
                None => out.push(SlotInfo {
                    slot_number: i + 2,
                    is_original: false,
                    voice_id: None,
                    name: "(Пустой слот)".to_string(),
                    icon_path: None,
                    backend: "none",
                }),
            }
        }
        out
    }
}
