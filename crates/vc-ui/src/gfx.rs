use eframe::egui::{
    self, Color32, FontData, FontDefinitions, FontFamily, FontId, Pos2, Rect, Rounding, Sense,
    Stroke, TextStyle, Vec2,
};

// --- Чистая тёмная тема с высоким контрастом и единым акцентом ---
pub const BG_APP: Color32 = Color32::from_rgb(15, 18, 25);
pub const BG_SIDEBAR: Color32 = Color32::from_rgb(19, 23, 33);
pub const BG_CARD: Color32 = Color32::from_rgb(24, 30, 43);
pub const BG_CARD_ELEVATED: Color32 = Color32::from_rgb(31, 39, 56);
pub const BG_INPUT: Color32 = Color32::from_rgb(17, 21, 31);
pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(42, 52, 74);

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(244, 247, 251);
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(174, 186, 206);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(132, 146, 170);

pub const ACCENT: Color32 = Color32::from_rgb(56, 189, 248);
pub const STATUS_OK: Color32 = Color32::from_rgb(52, 211, 153);
pub const STATUS_WARN: Color32 = Color32::from_rgb(251, 191, 36);
pub const STATUS_ERR: Color32 = Color32::from_rgb(248, 113, 113);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavIconKind {
    Home,
    Voices,
    Addons,
    Settings,
    Expert,
}

/// Устанавливает комфортную тёмную тему с крупными читаемыми шрифтами (>= 14 px)
/// и одинаковым стилем для обеих системных веток (Dark/Light).
pub fn apply_studio_theme(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") {
        fonts
            .font_data
            .insert("segoe_ui".to_owned(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_owned());
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts
            .font_data
            .insert("consolas".to_owned(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_owned());
    }
    ctx.set_fonts(fonts);

    let mut style = (*ctx.style()).clone();
    style.text_styles.insert(TextStyle::Body, FontId::proportional(14.5));
    style.text_styles.insert(TextStyle::Button, FontId::proportional(14.5));
    style.text_styles.insert(TextStyle::Heading, FontId::proportional(21.0));
    style.text_styles.insert(TextStyle::Small, FontId::proportional(13.0));
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.5));

    style.spacing.item_spacing = egui::vec2(12.0, 10.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    style.spacing.slider_width = 210.0;
    style.spacing.interact_size.y = 32.0;

    let mut v = egui::Visuals::dark();
    v.window_fill = BG_APP;
    v.panel_fill = BG_APP;
    v.faint_bg_color = BG_CARD;
    v.extreme_bg_color = BG_INPUT;
    v.code_bg_color = BG_INPUT;
    v.override_text_color = Some(TEXT_PRIMARY);
    v.selection.bg_fill = Color32::from_rgba_unmultiplied(56, 189, 248, 72);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.window_rounding = Rounding::same(14.0);
    v.menu_rounding = Rounding::same(10.0);

    v.widgets.noninteractive.bg_fill = BG_CARD;
    v.widgets.noninteractive.weak_bg_fill = BG_CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.noninteractive.rounding = Rounding::same(10.0);

    v.widgets.inactive.bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.weak_bg_fill = BG_CARD_ELEVATED;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
    v.widgets.inactive.rounding = Rounding::same(10.0);

    v.widgets.hovered.bg_fill = Color32::from_rgb(41, 52, 74);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(41, 52, 74);
    v.widgets.hovered.bg_stroke = Stroke::new(1.2_f32, ACCENT);
    v.widgets.hovered.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.hovered.rounding = Rounding::same(10.0);

    v.widgets.active.bg_fill = Color32::from_rgb(28, 134, 182);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(28, 134, 182);
    v.widgets.active.bg_stroke = Stroke::new(1.4_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
    v.widgets.active.rounding = Rounding::same(10.0);

    v.widgets.open.bg_fill = Color32::from_rgb(38, 48, 69);
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.rounding = Rounding::same(10.0);

    style.visuals = v;
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_style_of(egui::Theme::Dark, style.clone());
    ctx.set_style_of(egui::Theme::Light, style);
}

pub fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
        .rounding(Rounding::same(14.0))
        .inner_margin(egui::Margin::same(20.0))
}

pub fn accent_card_frame(accent: Color32, active: bool) -> egui::Frame {
    let fill = if active {
        Color32::from_rgb(
            (BG_CARD.r() as u16 + accent.r() as u16 / 10).min(255) as u8,
            (BG_CARD.g() as u16 + accent.g() as u16 / 10).min(255) as u8,
            (BG_CARD.b() as u16 + accent.b() as u16 / 10).min(255) as u8,
        )
    } else {
        BG_CARD
    };
    let stroke = if active {
        Stroke::new(2.0_f32, accent)
    } else {
        Stroke::new(1.0_f32, BORDER_SUBTLE)
    };
    egui::Frame::none()
        .fill(fill)
        .stroke(stroke)
        .rounding(Rounding::same(14.0))
        .inner_margin(egui::Margin::same(16.0))
}

/// Единый стиль векторных иконок навигации.
pub fn draw_nav_icon(painter: &egui::Painter, rect: Rect, kind: NavIconKind, color: Color32) {
    let stroke = Stroke::new(1.8_f32, color);
    let c = rect.center();
    let r = rect.width().min(rect.height()) * 0.42;

    match kind {
        NavIconKind::Home => {
            painter.circle_stroke(c, r * 0.85, stroke);
            painter.line_segment(
                [Pos2::new(c.x, c.y - r * 0.48), Pos2::new(c.x, c.y + r * 0.48)],
                Stroke::new(2.0_f32, color),
            );
        }
        NavIconKind::Voices => {
            for (i, frac) in [0.45_f32, 0.95, 0.65, 0.85].iter().enumerate() {
                let x = c.x - r * 0.78 + (i as f32) * (r * 0.52);
                let hh = r * frac * 0.82;
                painter.line_segment(
                    [Pos2::new(x, c.y - hh), Pos2::new(x, c.y + hh)],
                    Stroke::new(2.1_f32, color),
                );
            }
        }
        NavIconKind::Addons => {
            let s = r * 0.68;
            let gap = r * 0.16;
            let r1 = Rect::from_min_size(Pos2::new(c.x - s - gap, c.y - s - gap), Vec2::splat(s));
            let r2 = Rect::from_min_size(Pos2::new(c.x + gap, c.y - s - gap), Vec2::splat(s));
            let r3 = Rect::from_min_size(Pos2::new(c.x - s - gap, c.y + gap), Vec2::splat(s));
            let r4 = Rect::from_min_size(Pos2::new(c.x + gap, c.y + gap), Vec2::splat(s));
            painter.rect_stroke(r1, Rounding::same(2.0), stroke);
            painter.rect_stroke(r2, Rounding::same(2.0), stroke);
            painter.rect_stroke(r3, Rounding::same(2.0), stroke);
            painter.rect_filled(r4, Rounding::same(2.0), color);
        }
        NavIconKind::Settings => {
            let y1 = c.y - r * 0.42;
            let y2 = c.y + r * 0.42;
            painter.line_segment([Pos2::new(c.x - r * 0.85, y1), Pos2::new(c.x + r * 0.85, y1)], stroke);
            painter.line_segment([Pos2::new(c.x - r * 0.85, y2), Pos2::new(c.x + r * 0.85, y2)], stroke);
            painter.circle_filled(Pos2::new(c.x - r * 0.25, y1), 3.0, color);
            painter.circle_filled(Pos2::new(c.x + r * 0.30, y2), 3.0, color);
        }
        NavIconKind::Expert => {
            let box_r = Rect::from_center_size(c, egui::vec2(r * 1.9, r * 1.5));
            painter.rect_stroke(box_r, Rounding::same(3.0), stroke);
            painter.line_segment(
                [Pos2::new(c.x - r * 0.55, c.y - r * 0.32), Pos2::new(c.x - r * 0.15, c.y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x - r * 0.55, c.y + r * 0.32), Pos2::new(c.x - r * 0.15, c.y)],
                stroke,
            );
            painter.line_segment(
                [Pos2::new(c.x + r * 0.05, c.y + r * 0.32), Pos2::new(c.x + r * 0.55, c.y + r * 0.32)],
                stroke,
            );
        }
    }
}

/// Плавная полоса громкости микрофона с опциональной риской шумоподавления.
pub fn draw_level_bar(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    level_db: f32,
    gate_threshold_db: Option<f32>,
    active: bool,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let p = ui.painter();

    p.rect_filled(rect, Rounding::same(height * 0.5), BG_INPUT);
    p.rect_stroke(rect, Rounding::same(height * 0.5), Stroke::new(1.0_f32, BORDER_SUBTLE));

    let min_db = -60.0f32;
    let max_db = 0.0f32;
    let norm = ((level_db - min_db) / (max_db - min_db)).clamp(0.0, 1.0);
    let inner = rect.shrink(2.0);

    let segs = 32usize;
    let gap = 2.0f32;
    let seg_w = ((inner.width() - gap * (segs as f32 - 1.0)) / segs as f32).max(2.0);

    for i in 0..segs {
        let frac = (i as f32 + 0.5) / segs as f32;
        let x0 = inner.left() + (i as f32) * (seg_w + gap);
        let seg_rect = Rect::from_min_max(
            Pos2::new(x0, inner.top()),
            Pos2::new((x0 + seg_w).min(inner.right()), inner.bottom()),
        );
        let lit = active && norm >= frac;
        let base_col = if frac > 0.88 {
            STATUS_ERR
        } else if frac > 0.70 {
            STATUS_WARN
        } else {
            STATUS_OK
        };
        let col = if lit {
            base_col
        } else {
            Color32::from_rgba_unmultiplied(base_col.r(), base_col.g(), base_col.b(), 24)
        };
        p.rect_filled(seg_rect, Rounding::same(2.5), col);
    }

    if let Some(th_db) = gate_threshold_db {
        let th_norm = ((th_db - min_db) / (max_db - min_db)).clamp(0.0, 1.0);
        let gx = inner.left() + th_norm * inner.width();
        p.line_segment(
            [Pos2::new(gx, rect.top() - 2.0), Pos2::new(gx, rect.bottom() + 2.0)],
            Stroke::new(2.2_f32, STATUS_WARN),
        );
    }
}

/// Полоса конвейера (используется ТОЛЬКО внутри вкладки «Для опытных»).
pub fn draw_pipeline_bar(ui: &mut egui::Ui, label: &str, ms: f32, budget_ms: f32, accent: Color32) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(label)
                .size(13.0)
                .color(TEXT_SECONDARY)
                .monospace(),
        );
        let bar_w = (ui.available_width() - 84.0).max(80.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, 12.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, Rounding::same(6.0), BG_INPUT);
        let ratio = (ms / budget_ms.max(1.0)).clamp(0.0, 1.0);
        let fill_col = if ratio > 0.88 {
            STATUS_ERR
        } else if ratio > 0.70 {
            STATUS_WARN
        } else {
            accent
        };
        if ratio > 0.01 {
            let fill_rect = Rect::from_min_max(
                rect.min,
                Pos2::new(rect.left() + rect.width() * ratio, rect.bottom()),
            );
            p.rect_filled(fill_rect, Rounding::same(6.0), fill_col);
        }
        p.rect_stroke(rect, Rounding::same(6.0), Stroke::new(1.0_f32, BORDER_SUBTLE));
        ui.label(
            egui::RichText::new(format!("{:5.1} мс", ms))
                .size(13.0)
                .color(TEXT_PRIMARY)
                .monospace(),
        );
    });
}

pub fn badge_pill(ui: &mut egui::Ui, text: &str, color: Color32) {
    egui::Frame::none()
        .fill(Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28))
        .stroke(Stroke::new(
            1.0_f32,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 120),
        ))
        .rounding(Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(9.0, 3.0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(13.0).color(color).strong());
        });
}


/// Рисует мини-волну записанного 30-сек образца с бегущей линией воспроизведения.
pub fn draw_waveform_preview(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    bars: &[f32],
    playhead_frac: Option<f32>,
    recording_frac: Option<f32>,
) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(10.0), BG_INPUT);
    p.rect_stroke(rect, Rounding::same(10.0), Stroke::new(1.0_f32, BORDER_SUBTLE));

    let inner = rect.shrink2(egui::vec2(8.0, 6.0));
    let cy = inner.center().y;
    let half_h = inner.height() * 0.48;

    if let Some(rec_f) = recording_frac {
        let fill_w = inner.width() * rec_f.clamp(0.0, 1.0);
        if fill_w > 1.0 {
            let r = Rect::from_min_max(
                inner.min,
                Pos2::new(inner.left() + fill_w, inner.bottom()),
            );
            p.rect_filled(
                r,
                Rounding::same(4.0),
                Color32::from_rgba_unmultiplied(248, 113, 113, 38),
            );
        }
    }

    if !bars.is_empty() {
        let n = bars.len();
        let gap = 2.0f32;
        let bar_w = ((inner.width() - gap * (n as f32 - 1.0)) / n as f32).max(1.5);
        for (i, &amp) in bars.iter().enumerate() {
            let x = inner.left() + (i as f32) * (bar_w + gap);
            if x + bar_w > inner.right() + 1.0 {
                break;
            }
            let frac = (i as f32 + 0.5) / n as f32;
            let passed = playhead_frac.map(|ph| frac <= ph).unwrap_or(false);
            let h = (amp.sqrt() * half_h).max(2.0);
            let col = if passed {
                ACCENT
            } else {
                Color32::from_rgba_unmultiplied(148, 163, 184, 150)
            };
            let br = Rect::from_min_max(
                Pos2::new(x, cy - h),
                Pos2::new(x + bar_w, cy + h),
            );
            p.rect_filled(br, Rounding::same(bar_w * 0.45), col);
        }
    } else {
        p.line_segment(
            [Pos2::new(inner.left(), cy), Pos2::new(inner.right(), cy)],
            Stroke::new(1.0_f32, BORDER_SUBTLE),
        );
    }

    if let Some(ph) = playhead_frac {
        let px = inner.left() + ph.clamp(0.0, 1.0) * inner.width();
        p.line_segment(
            [Pos2::new(px, rect.top() + 3.0), Pos2::new(px, rect.bottom() - 3.0)],
            Stroke::new(2.0_f32, STATUS_OK),
        );
    }
}
