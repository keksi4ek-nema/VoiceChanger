use tray_icon::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{TrayIcon, TrayIconBuilder};
use vc_core::{ConfigStore, EngineSnapshot, PoolTemplate};

use crate::icons::icon_for_slot;

pub fn build_tray_menu(
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    audio_cue_enabled: bool,
) -> Menu {
    let menu = Menu::new();

    let header = MenuItem::with_id(
        "header",
        format!(
            "VoIceChange | Шаблон: {} | Слот {}",
            snap.template_name, snap.active_slot
        ),
        false,
        None,
    );
    let _ = menu.append(&header);
    let _ = menu.append(&PredefinedMenuItem::separator());

    for slot in &snap.slots {
        let enabled = slot.is_original || slot.voice_id.is_some();
        let checked = snap.active_slot == slot.slot_number;
        let label = format!("[{}] {}", slot.slot_number, slot.name);
        let item = CheckMenuItem::with_id(
            format!("slot:{}", slot.slot_number),
            label,
            enabled,
            checked,
            None,
        );
        let _ = menu.append(&item);
    }

    let _ = menu.append(&PredefinedMenuItem::separator());

    let tpl_submenu = Submenu::new("Шаблоны активного пула", true);
    for tpl in templates {
        let checked = tpl.id == snap.template_id;
        let item = CheckMenuItem::with_id(
            format!("tpl:{}", tpl.id),
            &tpl.name,
            true,
            checked,
            None,
        );
        let _ = tpl_submenu.append(&item);
    }
    let _ = menu.append(&tpl_submenu);

    let _ = menu.append(&PredefinedMenuItem::separator());

    let gate_item = CheckMenuItem::with_id(
        "toggle:noise_gate",
        "Noise Gate (шумодав до голоса)",
        true,
        snap.noise_gate_enabled,
        None,
    );
    let cue_item = CheckMenuItem::with_id(
        "toggle:audio_cue",
        "Звуковые сигналы в наушники",
        true,
        audio_cue_enabled,
        None,
    );
    let reload_item = MenuItem::with_id("action:reload", "Перечитать YAML-конфиги", true, None);
    let quit_item = MenuItem::with_id("action:quit", "Выход (вернуть оригинал)", true, None);

    let _ = menu.append(&gate_item);
    let _ = menu.append(&cue_item);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&reload_item);
    let _ = menu.append(&quit_item);

    menu
}

pub fn create_tray(
    store: &ConfigStore,
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    audio_cue_enabled: bool,
) -> Result<TrayIcon, String> {
    let icon = resolve_active_icon(store, snap);
    let menu = build_tray_menu(snap, templates, audio_cue_enabled);
    let tooltip = make_tooltip(snap);

    TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip(tooltip)
        .with_icon(icon)
        .build()
        .map_err(|e| format!("Не удалось создать иконку в трее: {}", e))
}

pub fn refresh_tray(
    tray: &TrayIcon,
    store: &ConfigStore,
    snap: &EngineSnapshot,
    templates: &[PoolTemplate],
    audio_cue_enabled: bool,
) {
    let icon = resolve_active_icon(store, snap);
    let menu = build_tray_menu(snap, templates, audio_cue_enabled);
    let tip = make_tooltip(snap);
    let _ = tray.set_tooltip(Some(""));
    let _ = tray.set_icon(Some(icon));
    let _ = tray.set_tooltip(Some(tip));
    tray.set_menu(Some(Box::new(menu)));
}

fn resolve_active_icon(store: &ConfigStore, snap: &EngineSnapshot) -> tray_icon::Icon {
    let custom_path = snap
        .slots
        .get(snap.active_slot.saturating_sub(1))
        .and_then(|s| s.icon_path.as_deref())
        .map(|p| store.resolve_asset_path(p));

    icon_for_slot(snap.active_slot, custom_path.as_deref())
}

fn make_tooltip(snap: &EngineSnapshot) -> String {
    let slot_name = snap
        .slots
        .get(snap.active_slot.saturating_sub(1))
        .map(|s| s.name.as_str())
        .unwrap_or("Оригинал");

    format!(
        "VoIceChange — [{}] {}\nШаблон: {}",
        snap.active_slot, slot_name, snap.template_name
    )
}
