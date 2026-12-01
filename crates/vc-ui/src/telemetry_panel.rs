//! Секция поэтапной телеметрии RVC для вкладки «Для опытных».

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Rounding, Stroke};
use rvc_engine::RvcProcessorFactory;
use vc_core::{
    F0SubStage, StageStatsSnapshot, TelemetryScope, TelemetryStage, DEFAULT_STAGE_CAPACITY,
};

use crate::gfx::{
    badge_pill, ACCENT, BG_CARD_ELEVATED, BG_INPUT, BORDER_SUBTLE, STATUS_ERR, STATUS_OK,
    STATUS_WARN, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};

/// Интервал обновления кэша телеметрии на GUI-потоке (не чаще ~3.3 Гц).
pub const TELEMETRY_REFRESH_INTERVAL: Duration = Duration::from_millis(300);

/// Этапы аудиоконвейера, фактически инструментированные на текущем этапе.
pub const INSTRUMENTED_STAGES: [TelemetryStage; 4] = [
    TelemetryStage::ContentVec,
    TelemetryStage::F0,
    TelemetryStage::VcIndex,
    TelemetryStage::Generator,
];

/// Этапы аудиоконвейера, для которых сбор телеметрии ещё не подключён.
pub const UNINSTRUMENTED_STAGES: [TelemetryStage; 8] = [
    TelemetryStage::Capture,
    TelemetryStage::DSP,
    TelemetryStage::ResamplingIn,
    TelemetryStage::ResamplingOut,
    TelemetryStage::SOLA,
    TelemetryStage::Limiter,
    TelemetryStage::FIFO,
    TelemetryStage::Render,
];

trait TelemetrySource {
    fn stage_snapshot(&self, scope: TelemetryScope, stage: TelemetryStage) -> StageStatsSnapshot;
    fn f0_sub_snapshot(&self, scope: TelemetryScope, sub_stage: F0SubStage) -> StageStatsSnapshot;
    fn f0_profile_summary(&self) -> String;
    fn dropped_events(&self, scope: TelemetryScope) -> u64;
    fn is_enabled(&self) -> bool;
    fn has_runtime(&self) -> bool;
    fn set_enabled(&self, enabled: bool);
    fn reset_scope(&self, scope: TelemetryScope);
}

impl TelemetrySource for RvcProcessorFactory {
    fn stage_snapshot(&self, scope: TelemetryScope, stage: TelemetryStage) -> StageStatsSnapshot {
        self.telemetry_stage_snapshot(scope, stage)
    }

    fn f0_sub_snapshot(&self, scope: TelemetryScope, sub_stage: F0SubStage) -> StageStatsSnapshot {
        self.telemetry_f0_sub_snapshot(scope, sub_stage)
    }

    fn f0_profile_summary(&self) -> String {
        self.f0_profile_summary()
    }

    fn dropped_events(&self, scope: TelemetryScope) -> u64 {
        self.telemetry_dropped_events(scope)
    }

    fn is_enabled(&self) -> bool {
        self.is_telemetry_enabled()
    }

    fn has_runtime(&self) -> bool {
        self.has_runtime()
    }

    fn set_enabled(&self, enabled: bool) {
        self.set_telemetry_enabled(enabled);
    }

    fn reset_scope(&self, scope: TelemetryScope) {
        self.reset_telemetry(scope);
    }
}

#[derive(Debug, Clone, PartialEq)]
enum F0MeanComparison {
    Unavailable,
    Exact {
        mode: &'static str,
        sub_sum_us: f64,
        f0_mean_us: f64,
        residual_us: f64,
    },
    Approximate {
        mode: &'static str,
        sub_sum_us: f64,
        f0_mean_us: f64,
        reason: &'static str,
    },
}

fn samples_match_exactly(a: &StageStatsSnapshot, b: &StageStatsSnapshot) -> bool {
    a.count == b.count
        && a.window_len == b.window_len
        && a.capacity == b.capacity
        && a.evicted == b.evicted
}

fn evaluate_f0_mean_comparison(
    f0_snap: &StageStatsSnapshot,
    sub_snaps: &[(F0SubStage, StageStatsSnapshot); F0SubStage::COUNT],
    dropped_events: u64,
) -> F0MeanComparison {
    let Some(f0_mean_us) = f0_snap.mean_us else {
        return F0MeanComparison::Unavailable;
    };

    let get_sub = |st: F0SubStage| &sub_snaps[st.as_index()].1;
    let rmvpe_only = [
        F0SubStage::Mel,
        F0SubStage::LockWait,
        F0SubStage::OrtInference,
        F0SubStage::Extraction,
        F0SubStage::Decode,
    ];
    let has_rmvpe = rmvpe_only.iter().any(|&st| get_sub(st).count > 0);
    let has_yin = get_sub(F0SubStage::Yin).count > 0;
    let has_quant = get_sub(F0SubStage::Quantize).count > 0;

    if !has_rmvpe && !has_yin && !has_quant {
        return F0MeanComparison::Unavailable;
    }

    if has_rmvpe && has_yin {
        let sub_sum_us: f64 = sub_snaps.iter().filter_map(|(_, s)| s.mean_us).sum();
        return F0MeanComparison::Approximate {
            mode: "RMVPE+YIN",
            sub_sum_us,
            f0_mean_us,
            reason: "в одном контуре смешаны замеры RMVPE и YIN",
        };
    }

    let (mode, expected_stages): (&'static str, &[F0SubStage]) = if has_rmvpe {
        ("RMVPE", &F0SubStage::RMVPE_STAGES)
    } else if has_yin {
        ("YIN", &F0SubStage::YIN_STAGES)
    } else {
        let sub_sum_us = get_sub(F0SubStage::Quantize).mean_us.unwrap_or(0.0);
        return F0MeanComparison::Approximate {
            mode: "F0",
            sub_sum_us,
            f0_mean_us,
            reason: "присутствуют только частичные измерения подэтапов",
        };
    };

    let mut sub_sum_us = 0.0f64;
    let mut all_present = true;
    let mut all_match = true;
    for &st in expected_stages {
        let s = get_sub(st);
        match s.mean_us {
            Some(m) => sub_sum_us += m,
            None => all_present = false,
        }
        if !samples_match_exactly(s, f0_snap) {
            all_match = false;
        }
    }

    if !all_present {
        return F0MeanComparison::Approximate {
            mode,
            sub_sum_us,
            f0_mean_us,
            reason: "не все подэтапы имеют успешные измерения",
        };
    }
    if dropped_events > 0 {
        return F0MeanComparison::Approximate {
            mode,
            sub_sum_us,
            f0_mean_us,
            reason: "были потери событий в очереди телеметрии",
        };
    }
    if !all_match {
        return F0MeanComparison::Approximate {
            mode,
            sub_sum_us,
            f0_mean_us,
            reason: "отличается число успешных измерений или окно выборки",
        };
    }

    F0MeanComparison::Exact {
        mode,
        sub_sum_us,
        f0_mean_us,
        residual_us: f0_mean_us - sub_sum_us,
    }
}

fn empty_stage_snapshot() -> StageStatsSnapshot {
    StageStatsSnapshot {
        count: 0,
        window_len: 0,
        capacity: DEFAULT_STAGE_CAPACITY,
        evicted: 0,
        mean_us: None,
        p50_us: None,
        p95_us: None,
        p99_us: None,
        max_us: None,
        errors: 0,
        skipped: 0,
    }
}

/// Кэшированное состояние панели поэтапной телеметрии (живёт строго на GUI-потоке).
pub struct TelemetryPanelState {
    selected_scope: TelemetryScope,
    cached_scope: TelemetryScope,
    cached_stages: [(TelemetryStage, StageStatsSnapshot); INSTRUMENTED_STAGES.len()],
    cached_f0_sub: [(F0SubStage, StageStatsSnapshot); F0SubStage::COUNT],
    cached_f0_summary: String,
    cached_dropped: u64,
    telemetry_enabled: bool,
    has_runtime: bool,
    last_refresh: Option<Instant>,
}

impl TelemetryPanelState {
    pub fn new(initial_enabled: bool, initial_has_runtime: bool) -> Self {
        let cached_stages = INSTRUMENTED_STAGES.map(|stage| (stage, empty_stage_snapshot()));
        let cached_f0_sub = F0SubStage::ALL.map(|sub| (sub, empty_stage_snapshot()));
        Self {
            selected_scope: TelemetryScope::Live,
            cached_scope: TelemetryScope::Live,
            cached_stages,
            cached_f0_sub,
            cached_f0_summary: String::new(),
            cached_dropped: 0,
            telemetry_enabled: initial_enabled,
            has_runtime: initial_has_runtime,
            last_refresh: None,
        }
    }

    fn should_refresh(&self, now: Instant, force: bool) -> bool {
        if force || self.cached_scope != self.selected_scope {
            return true;
        }
        match self.last_refresh {
            None => true,
            Some(prev) => now.saturating_duration_since(prev) >= TELEMETRY_REFRESH_INTERVAL,
        }
    }

    fn refresh_from_source(
        &mut self,
        source: &impl TelemetrySource,
        now: Instant,
        force: bool,
    ) -> bool {
        if !self.should_refresh(now, force) {
            return false;
        }
        let scope = self.selected_scope;
        for (stage, slot) in &mut self.cached_stages {
            *slot = source.stage_snapshot(scope, *stage);
        }
        for (sub, slot) in &mut self.cached_f0_sub {
            *slot = source.f0_sub_snapshot(scope, *sub);
        }
        self.cached_f0_summary = source.f0_profile_summary();
        self.cached_dropped = source.dropped_events(scope);
        self.telemetry_enabled = source.is_enabled();
        self.has_runtime = source.has_runtime();
        self.cached_scope = scope;
        self.last_refresh = Some(now);
        true
    }

    fn sync_periodic(
        &mut self,
        source: &impl TelemetrySource,
        now: Instant,
        window_visible: bool,
    ) -> bool {
        if !window_visible {
            return false;
        }
        self.refresh_from_source(source, now, false)
    }

    fn select_scope_and_refresh(
        &mut self,
        source: &impl TelemetrySource,
        scope: TelemetryScope,
        now: Instant,
    ) -> bool {
        if self.selected_scope == scope {
            return false;
        }
        self.selected_scope = scope;
        self.last_refresh = None;
        self.refresh_from_source(source, now, true)
    }

    fn reset_selected_scope(&mut self, source: &impl TelemetrySource, now: Instant) -> bool {
        if !source.has_runtime() {
            self.has_runtime = false;
            return false;
        }
        source.reset_scope(self.selected_scope);
        self.refresh_from_source(source, now, true)
    }

    fn set_global_enabled(
        &mut self,
        source: &impl TelemetrySource,
        enabled: bool,
        now: Instant,
    ) -> bool {
        if !source.has_runtime() {
            self.has_runtime = false;
            self.telemetry_enabled = false;
            return false;
        }
        source.set_enabled(enabled);
        self.refresh_from_source(source, now, true)
    }

    /// Отрисовывает секцию поэтапной телеметрии внутри карточки «Для опытных».
    pub fn render_section(
        &mut self,
        ui: &mut egui::Ui,
        factory: &RvcProcessorFactory,
        window_visible: bool,
    ) {
        self.sync_periodic(factory, Instant::now(), window_visible);

        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("Поэтапная телеметрия RVC (скользящее окно)")
                    .size(15.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            if !self.has_runtime {
                badge_pill(ui, "RVC не инициализирован", STATUS_WARN);
            } else if !self.telemetry_enabled {
                badge_pill(ui, "Сбор отключён", TEXT_MUTED);
            }
            let drop_label = format!("Потеряно событий (очередь): {}", self.cached_dropped);
            let drop_color = if self.cached_dropped == 0 {
                STATUS_OK
            } else {
                STATUS_ERR
            };
            badge_pill(ui, &drop_label, drop_color);
        });

        ui.add_space(6.0);

        let mut next_scope: Option<TelemetryScope> = None;
        let mut want_reset = false;
        let mut enabled_draft = self.telemetry_enabled;
        let has_runtime = self.has_runtime;

        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new("Контур:")
                    .size(13.0)
                    .color(TEXT_SECONDARY),
            );
            for scope in TelemetryScope::ALL {
                let selected = self.selected_scope == scope;
                let text_col = if selected {
                    Color32::from_rgb(10, 18, 28)
                } else {
                    TEXT_PRIMARY
                };
                let fill_col = if selected { ACCENT } else { BG_CARD_ELEVATED };
                let btn = egui::Button::new(
                    egui::RichText::new(scope_display_name(scope))
                        .size(13.0)
                        .color(text_col),
                )
                .fill(fill_col)
                .rounding(Rounding::same(8.0));
                if ui.add(btn).clicked() && !selected {
                    next_scope = Some(scope);
                }
            }

            let reset_text = format!("Сбросить ({})", scope_display_name(self.selected_scope));
            if ui
                .add_enabled(has_runtime, egui::Button::new(reset_text))
                .on_hover_text(
                    "Очищает накопленные счётчики, окно измерений и очередь только выбранного контура.",
                )
                .clicked()
            {
                want_reset = true;
            }
        });

        ui.add_space(4.0);

        let toggle_resp = ui.add_enabled(
            has_runtime,
            egui::Checkbox::new(
                &mut enabled_draft,
                egui::RichText::new("Сбор телеметрии (глобально для Live, Studio и Bench)")
                    .size(13.0)
                    .color(TEXT_SECONDARY),
            ),
        );
        if toggle_resp.changed() {
            self.set_global_enabled(factory, enabled_draft, Instant::now());
        }

        if let Some(scope) = next_scope {
            self.select_scope_and_refresh(factory, scope, Instant::now());
        } else if want_reset {
            self.reset_selected_scope(factory, Instant::now());
        }

        match self.selected_scope {
            TelemetryScope::Bench => {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Примечание: контур Bench в GUI отражает только внутрипроцессные вызовы Bench. Данные отдельного CLI-процесса rvc-bench.exe сюда не передаются.",
                    )
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
            }
            TelemetryScope::Studio => {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Примечание: контур Studio объединяет потоковое воспроизведение и автокалибровку — их длительности блоков различаются. При необходимости сбросьте статистику Studio перед отдельным замером.",
                    )
                    .size(12.5)
                    .color(TEXT_MUTED),
                );
            }
            TelemetryScope::Live => {}
        }

        ui.add_space(6.0);
        ui.label(
            egui::RichText::new(
                "«Успешных», «Ошибки» и «Пропуски» — накопительные счётчики; «Окно» — текущее заполнение кольцевого буфера (window_len/capacity), по которому считаются mean/p50/p95/p99/max.",
            )
            .size(12.0)
            .color(TEXT_MUTED),
        );
        ui.add_space(6.0);

        egui::Frame::none()
            .fill(BG_INPUT)
            .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
            .rounding(Rounding::same(8.0))
            .inner_margin(egui::Margin::same(8.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::horizontal()
                    .id_salt("expert_stage_telemetry_hscroll")
                    .show(ui, |ui| {
                        egui::Grid::new("expert_stage_telemetry_grid")
                            .num_columns(10)
                            .striped(true)
                            .spacing([12.0, 5.0])
                            .show(ui, |ui| {
                                for header in [
                                    "Этап",
                                    "Успешных",
                                    "Окно",
                                    "mean",
                                    "p50",
                                    "p95",
                                    "p99",
                                    "max",
                                    "Ошибки",
                                    "Пропуски",
                                ] {
                                    ui.label(header_text(header));
                                }
                                ui.end_row();

                                for &(stage, snap) in &self.cached_stages {
                                    ui.label(mono_text(stage.label(), TEXT_PRIMARY));
                                    ui.label(mono_text(snap.count.to_string(), TEXT_PRIMARY));

                                    let win_txt = format_window_len(&snap);
                                    let win_tip = format!(
                                        "Вытеснено из окна: {} | Всего событий: {}",
                                        snap.evicted,
                                        snap.total_events()
                                    );
                                    ui.label(mono_text(win_txt, TEXT_SECONDARY))
                                        .on_hover_text(win_tip);

                                    ui.label(opt_metric_text(format_mean_us(snap.mean_us)));
                                    ui.label(opt_metric_text(format_u64_us(snap.p50_us)));
                                    ui.label(opt_metric_text(format_u64_us(snap.p95_us)));
                                    ui.label(opt_metric_text(format_u64_us(snap.p99_us)));
                                    ui.label(opt_metric_text(format_u64_us(snap.max_us)));

                                    let err_col = if snap.errors > 0 {
                                        STATUS_ERR
                                    } else {
                                        TEXT_MUTED
                                    };
                                    ui.label(mono_text(snap.errors.to_string(), err_col));

                                    let skip_col = if snap.skipped > 0 {
                                        TEXT_SECONDARY
                                    } else {
                                        TEXT_MUTED
                                    };
                                    ui.label(mono_text(snap.skipped.to_string(), skip_col));
                                    ui.end_row();
                                }
                            });
                    });
            });

        ui.add_space(6.0);
        egui::CollapsingHeader::new("Детализация F0 (RMVPE / YIN)")
            .id_salt("expert_f0_sub_telemetry_hdr")
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                if !self.cached_f0_summary.is_empty() {
                    ui.label(mono_text(self.cached_f0_summary.as_str(), TEXT_SECONDARY));
                }

                debug_assert_eq!(self.cached_stages[1].0, TelemetryStage::F0);
                let f0_snap = &self.cached_stages[1].1;
                match evaluate_f0_mean_comparison(
                    f0_snap,
                    &self.cached_f0_sub,
                    self.cached_dropped,
                ) {
                    F0MeanComparison::Unavailable => {
                        ui.label(note_text("Сверка суммы средних подэтапов с F0: —", TEXT_MUTED));
                    }
                    F0MeanComparison::Exact {
                        mode,
                        sub_sum_us,
                        f0_mean_us,
                        residual_us,
                    } => {
                        let line = format!(
                            "Сверка ({}, выборки совпадают): сумма mean подэтапов = {} | F0 mean = {} | дельта = {}",
                            mode,
                            format_mean_us(Some(sub_sum_us)),
                            format_mean_us(Some(f0_mean_us)),
                            format_residual_us(residual_us),
                        );
                        ui.label(note_text(line, TEXT_SECONDARY));
                    }
                    F0MeanComparison::Approximate {
                        mode,
                        sub_sum_us,
                        f0_mean_us,
                        reason,
                    } => {
                        let line = format!(
                            "Сверка ({}, приблизительно — {}): сумма mean подэтапов ≈ {} | F0 mean = {}",
                            mode,
                            reason,
                            format_mean_us(Some(sub_sum_us)),
                            format_mean_us(Some(f0_mean_us)),
                        );
                        ui.label(note_text(line, STATUS_WARN));
                    }
                }

                ui.add_space(4.0);
                egui::Frame::none()
                    .fill(BG_INPUT)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(egui::Margin::same(8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        egui::ScrollArea::horizontal()
                            .id_salt("expert_f0_sub_telemetry_hscroll")
                            .show(ui, |ui| {
                                egui::Grid::new("expert_f0_sub_telemetry_grid")
                                    .num_columns(10)
                                    .striped(true)
                                    .spacing([12.0, 5.0])
                                    .show(ui, |ui| {
                                        for header in [
                                            "Подэтап F0",
                                            "Успешных",
                                            "Окно",
                                            "mean",
                                            "p50",
                                            "p95",
                                            "p99",
                                            "max",
                                            "Ошибки",
                                            "Пропуски",
                                        ] {
                                            ui.label(header_text(header));
                                        }
                                        ui.end_row();

                                        for &(sub, snap) in &self.cached_f0_sub {
                                            ui.label(mono_text(sub.label(), TEXT_PRIMARY));
                                            ui.label(mono_text(
                                                snap.count.to_string(),
                                                TEXT_PRIMARY,
                                            ));

                                            let win_txt = format_window_len(&snap);
                                            let win_tip = format!(
                                                "Вытеснено из окна: {} | Всего событий: {}",
                                                snap.evicted,
                                                snap.total_events()
                                            );
                                            ui.label(mono_text(win_txt, TEXT_SECONDARY))
                                                .on_hover_text(win_tip);

                                            ui.label(opt_metric_text(format_mean_us(snap.mean_us)));
                                            ui.label(opt_metric_text(format_u64_us(snap.p50_us)));
                                            ui.label(opt_metric_text(format_u64_us(snap.p95_us)));
                                            ui.label(opt_metric_text(format_u64_us(snap.p99_us)));
                                            ui.label(opt_metric_text(format_u64_us(snap.max_us)));

                                            let err_col = if snap.errors > 0 {
                                                STATUS_ERR
                                            } else {
                                                TEXT_MUTED
                                            };
                                            ui.label(mono_text(snap.errors.to_string(), err_col));

                                            let skip_col = if snap.skipped > 0 {
                                                TEXT_SECONDARY
                                            } else {
                                                TEXT_MUTED
                                            };
                                            ui.label(mono_text(
                                                snap.skipped.to_string(),
                                                skip_col,
                                            ));
                                            ui.end_row();
                                        }
                                    });
                            });
                    });
            });

        ui.add_space(6.0);
        egui::CollapsingHeader::new(format!(
            "Неинструментированные этапы ({}) — Сбор не подключён",
            UNINSTRUMENTED_STAGES.len()
        ))
        .id_salt("expert_uninstrumented_stages_hdr")
        .default_open(false)
        .show(ui, |ui| {
            ui.add_space(4.0);
            egui::Grid::new("expert_uninstrumented_stages_grid")
                .num_columns(2)
                .spacing([18.0, 4.0])
                .show(ui, |ui| {
                    for stage in UNINSTRUMENTED_STAGES {
                        ui.label(mono_text(stage.label(), TEXT_SECONDARY));
                        ui.label(
                            egui::RichText::new("Сбор не подключён")
                                .size(12.5)
                                .color(TEXT_MUTED),
                        );
                        ui.end_row();
                    }
                });
        });
    }
}

pub fn scope_display_name(scope: TelemetryScope) -> &'static str {
    match scope {
        TelemetryScope::Live => "Live",
        TelemetryScope::Studio => "Studio",
        TelemetryScope::Bench => "Bench",
    }
}

pub fn format_mean_us(value: Option<f64>) -> String {
    match value {
        Some(us) => format!("{:.2} мс", us / 1000.0),
        None => "—".to_string(),
    }
}

pub fn format_u64_us(value: Option<u64>) -> String {
    match value {
        Some(us) => format!("{:.2} мс", (us as f64) / 1000.0),
        None => "—".to_string(),
    }
}

pub fn format_residual_us(residual_us: f64) -> String {
    format!("{:+.2} мс", residual_us / 1000.0)
}

pub fn format_window_len(snap: &StageStatsSnapshot) -> String {
    format!("{}/{}", snap.window_len, snap.capacity)
}

fn note_text(text: impl Into<String>, color: Color32) -> egui::RichText {
    egui::RichText::new(text.into()).size(12.5).color(color)
}

fn header_text(text: &str) -> egui::RichText {
    egui::RichText::new(text)
        .size(12.5)
        .strong()
        .color(TEXT_SECONDARY)
}

fn mono_text(text: impl Into<String>, color: Color32) -> egui::RichText {
    egui::RichText::new(text.into())
        .size(12.5)
        .monospace()
        .color(color)
}

fn opt_metric_text(formatted: String) -> egui::RichText {
    let color = if formatted == "—" {
        TEXT_MUTED
    } else {
        TEXT_PRIMARY
    };
    mono_text(formatted, color)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use vc_core::{StageOutcome, TelemetryCollector};

    struct CollectorTestSource {
        collector: TelemetryCollector,
        has_rt: bool,
    }

    impl TelemetrySource for CollectorTestSource {
        fn stage_snapshot(
            &self,
            scope: TelemetryScope,
            stage: TelemetryStage,
        ) -> StageStatsSnapshot {
            self.collector.stage_snapshot(scope, stage)
        }

        fn f0_sub_snapshot(
            &self,
            scope: TelemetryScope,
            sub_stage: F0SubStage,
        ) -> StageStatsSnapshot {
            self.collector.f0_sub_snapshot(scope, sub_stage)
        }

        fn f0_profile_summary(&self) -> String {
            "RMVPE (CPU) | block=80 мс, extra=100 мс, окно=240 мс (mel=25→32 кадров)".to_string()
        }

        fn dropped_events(&self, scope: TelemetryScope) -> u64 {
            self.collector.dropped_events(scope)
        }

        fn is_enabled(&self) -> bool {
            self.collector.is_enabled()
        }

        fn has_runtime(&self) -> bool {
            self.has_rt
        }

        fn set_enabled(&self, enabled: bool) {
            self.collector.set_enabled(enabled);
        }

        fn reset_scope(&self, scope: TelemetryScope) {
            self.collector.reset_scope(scope);
        }
    }

    #[test]
    fn test_stage_lists_partition_all_telemetry_stages() {
        assert_eq!(
            INSTRUMENTED_STAGES.len() + UNINSTRUMENTED_STAGES.len(),
            TelemetryStage::COUNT
        );
        let mut seen = HashSet::new();
        for stage in INSTRUMENTED_STAGES
            .iter()
            .chain(UNINSTRUMENTED_STAGES.iter())
        {
            assert!(seen.insert(*stage), "duplicate stage: {:?}", stage);
        }
        for stage in TelemetryStage::ALL {
            assert!(seen.contains(&stage), "missing stage: {:?}", stage);
        }
    }

    #[test]
    fn test_format_none_renders_dash_never_zero() {
        assert_eq!(format_mean_us(None), "—");
        assert_eq!(format_u64_us(None), "—");
        assert_eq!(format_mean_us(Some(0.0)), "0.00 мс");
        assert_eq!(format_u64_us(Some(0)), "0.00 мс");
        assert_eq!(format_mean_us(Some(1_500.0)), "1.50 мс");
        assert_eq!(format_u64_us(Some(12_345)), "12.35 мс");
    }

    #[test]
    fn test_count_and_window_len_remain_distinct() {
        let collector = TelemetryCollector::new(16, 4);
        let sender = collector.sender(TelemetryScope::Live);
        for i in 1u64..=6 {
            sender.record_stage(i, TelemetryStage::Generator, i * 1_000, StageOutcome::Ok);
        }
        let snap = collector.stage_snapshot(TelemetryScope::Live, TelemetryStage::Generator);
        assert_eq!(snap.count, 6);
        assert_eq!(snap.window_len, 4);
        assert_eq!(snap.evicted, 2);
        assert_eq!(format_window_len(&snap), "4/4");
    }

    #[test]
    fn test_refresh_throttled_hidden_window_and_immediate_on_scope_switch() {
        let source = CollectorTestSource {
            collector: TelemetryCollector::new(16, 16),
            has_rt: true,
        };
        let live_tx = source.collector.sender(TelemetryScope::Live);
        let studio_tx = source.collector.sender(TelemetryScope::Studio);

        live_tx.record_stage(1, TelemetryStage::ContentVec, 10_000, StageOutcome::Ok);
        studio_tx.record_stage(2, TelemetryStage::ContentVec, 50_000, StageOutcome::Ok);

        let mut panel = TelemetryPanelState::new(true, true);
        let t0 = Instant::now();

        // При скрытом окне периодическое обновление не выполняется.
        assert!(!panel.sync_periodic(&source, t0, false));
        assert_eq!(panel.cached_stages[0].1.count, 0);

        // При видимом окне первый снимок снимается немедленно.
        assert!(panel.sync_periodic(&source, t0, true));
        assert_eq!(panel.cached_stages[0].1.count, 1);
        assert_eq!(panel.cached_stages[0].1.p50_us, Some(10_000));

        // До истечения 300 мс повторное обновление пропускается.
        live_tx.record_stage(3, TelemetryStage::ContentVec, 20_000, StageOutcome::Ok);
        assert!(!panel.sync_periodic(&source, t0 + Duration::from_millis(299), true));
        assert_eq!(panel.cached_stages[0].1.count, 1);

        // Даже спустя 600 мс при невидимом окне кэш не обновляется.
        assert!(!panel.sync_periodic(&source, t0 + Duration::from_millis(600), false));
        assert_eq!(panel.cached_stages[0].1.count, 1);

        // При видимом окне по истечении >= 300 мс кэш обновляется.
        assert!(panel.sync_periodic(&source, t0 + Duration::from_millis(600), true));
        assert_eq!(panel.cached_stages[0].1.count, 2);

        // Переключение контура обновляет кэш немедленно и не смешивает данные Live и Studio.
        assert!(panel.select_scope_and_refresh(
            &source,
            TelemetryScope::Studio,
            t0 + Duration::from_millis(610),
        ));
        assert_eq!(panel.selected_scope, TelemetryScope::Studio);
        assert_eq!(panel.cached_stages[0].1.count, 1);
        assert_eq!(panel.cached_stages[0].1.p50_us, Some(50_000));
    }

    #[test]
    fn test_panel_reset_selected_scope_isolates_other_scopes() {
        let source = CollectorTestSource {
            collector: TelemetryCollector::new(2, 16),
            has_rt: true,
        };
        source.collector.sender(TelemetryScope::Live).record_stage(
            1,
            TelemetryStage::Generator,
            8_000,
            StageOutcome::Ok,
        );
        let studio_tx = source.collector.sender(TelemetryScope::Studio);
        for i in 1u64..=5 {
            studio_tx.record_stage(i, TelemetryStage::Generator, 18_000, StageOutcome::Ok);
        }

        let mut panel = TelemetryPanelState::new(true, true);
        let now = Instant::now();
        assert!(panel.select_scope_and_refresh(&source, TelemetryScope::Studio, now));
        assert_eq!(panel.cached_stages[3].1.count, 2);
        assert_eq!(panel.cached_dropped, 3);

        // Вызываем непосредственно действие сброса панели.
        assert!(panel.reset_selected_scope(&source, now));
        assert_eq!(panel.cached_stages[3].1.count, 0);
        assert_eq!(panel.cached_stages[3].1.p50_us, None);
        assert_eq!(panel.cached_dropped, 0);

        // Контур Live остался полностью нетронутым.
        assert!(panel.select_scope_and_refresh(&source, TelemetryScope::Live, now));
        assert_eq!(panel.cached_stages[3].1.count, 1);
        assert_eq!(panel.cached_stages[3].1.p50_us, Some(8_000));
    }

    #[test]
    fn test_panel_global_toggle_and_missing_runtime_guard() {
        let source = CollectorTestSource {
            collector: TelemetryCollector::new(16, 16),
            has_rt: true,
        };
        let mut panel = TelemetryPanelState::new(true, true);
        let now = Instant::now();

        assert!(panel.set_global_enabled(&source, false, now));
        assert!(!panel.telemetry_enabled);
        assert!(!source.collector.is_enabled());

        // При выключенном глобальном флаге события не записываются ни в Live, ни в Bench.
        source.collector.sender(TelemetryScope::Live).record_stage(
            1,
            TelemetryStage::F0,
            3_000,
            StageOutcome::Ok,
        );
        source.collector.sender(TelemetryScope::Bench).record_stage(
            2,
            TelemetryStage::F0,
            4_000,
            StageOutcome::Ok,
        );
        assert_eq!(
            source
                .collector
                .stage_snapshot(TelemetryScope::Live, TelemetryStage::F0)
                .total_events(),
            0
        );
        assert_eq!(
            source
                .collector
                .stage_snapshot(TelemetryScope::Bench, TelemetryStage::F0)
                .total_events(),
            0
        );

        // При отсутствии runtime действия панели безопасно отклоняются.
        let no_rt = CollectorTestSource {
            collector: TelemetryCollector::new(16, 16),
            has_rt: false,
        };
        assert!(!panel.set_global_enabled(&no_rt, true, now));
        assert!(!panel.reset_selected_scope(&no_rt, now));
        assert!(!panel.has_runtime);
    }

    #[test]
    fn test_f0_mean_comparison_exact_vs_approximate() {
        let make_snap = |count: u64, window_len: usize, mean: Option<f64>| StageStatsSnapshot {
            count,
            window_len,
            capacity: 16,
            evicted: 0,
            mean_us: mean,
            p50_us: None,
            p95_us: None,
            p99_us: None,
            max_us: None,
            errors: 0,
            skipped: 0,
        };

        // 1. Нет данных F0 -> Unavailable.
        let empty_subs = F0SubStage::ALL.map(|st| (st, empty_stage_snapshot()));
        assert_eq!(
            evaluate_f0_mean_comparison(&empty_stage_snapshot(), &empty_subs, 0),
            F0MeanComparison::Unavailable
        );

        // 2. Совпадающие count/window_len и dropped == 0 -> Exact (RMVPE).
        let f0_ok = make_snap(10, 10, Some(92_000.0));
        let mut rmvpe_subs = F0SubStage::ALL.map(|st| (st, empty_stage_snapshot()));
        rmvpe_subs[F0SubStage::Mel.as_index()].1 = make_snap(10, 10, Some(2_500.0));
        rmvpe_subs[F0SubStage::LockWait.as_index()].1 = make_snap(10, 10, Some(50.0));
        rmvpe_subs[F0SubStage::OrtInference.as_index()].1 = make_snap(10, 10, Some(87_000.0));
        rmvpe_subs[F0SubStage::Extraction.as_index()].1 = make_snap(10, 10, Some(450.0));
        rmvpe_subs[F0SubStage::Decode.as_index()].1 = make_snap(10, 10, Some(1_100.0));
        rmvpe_subs[F0SubStage::Quantize.as_index()].1 = make_snap(10, 10, Some(100.0));

        match evaluate_f0_mean_comparison(&f0_ok, &rmvpe_subs, 0) {
            F0MeanComparison::Exact {
                mode,
                sub_sum_us,
                f0_mean_us,
                residual_us,
            } => {
                assert_eq!(mode, "RMVPE");
                assert!((sub_sum_us - 91_200.0).abs() < 1e-6);
                assert!((f0_mean_us - 92_000.0).abs() < 1e-6);
                assert!((residual_us - 800.0).abs() < 1e-6);
            }
            other => panic!("expected Exact, got {:?}", other),
        }

        // 3. Потери событий -> Approximate.
        assert!(matches!(
            evaluate_f0_mean_comparison(&f0_ok, &rmvpe_subs, 1),
            F0MeanComparison::Approximate { mode: "RMVPE", .. }
        ));

        // 4. Несовпадающее число успешных измерений (частичная ошибка) -> Approximate.
        rmvpe_subs[F0SubStage::Mel.as_index()].1 = make_snap(11, 11, Some(2_500.0));
        assert!(matches!(
            evaluate_f0_mean_comparison(&f0_ok, &rmvpe_subs, 0),
            F0MeanComparison::Approximate { mode: "RMVPE", .. }
        ));

        // 5. Режим YIN с совпадающей выборкой -> Exact (YIN).
        let f0_yin = make_snap(5, 5, Some(3_200.0));
        let mut yin_subs = F0SubStage::ALL.map(|st| (st, empty_stage_snapshot()));
        yin_subs[F0SubStage::Yin.as_index()].1 = make_snap(5, 5, Some(3_050.0));
        yin_subs[F0SubStage::Quantize.as_index()].1 = make_snap(5, 5, Some(120.0));
        assert!(matches!(
            evaluate_f0_mean_comparison(&f0_yin, &yin_subs, 0),
            F0MeanComparison::Exact { mode: "YIN", .. }
        ));
    }

    #[test]
    fn test_panel_caches_and_resets_f0_substages_per_scope() {
        let source = CollectorTestSource {
            collector: TelemetryCollector::new(16, 16),
            has_rt: true,
        };
        let live_tx = source.collector.sender(TelemetryScope::Live);
        let studio_tx = source.collector.sender(TelemetryScope::Studio);
        live_tx.record_f0_sub(1, F0SubStage::OrtInference, 85_000, StageOutcome::Ok);
        studio_tx.record_f0_sub(2, F0SubStage::OrtInference, 250_000, StageOutcome::Ok);

        let ort_idx = F0SubStage::OrtInference.as_index();
        let mut panel = TelemetryPanelState::new(true, true);
        let t0 = Instant::now();
        assert!(panel.sync_periodic(&source, t0, true));
        assert_eq!(panel.cached_f0_sub[ort_idx].1.p50_us, Some(85_000));
        assert!(panel.cached_f0_summary.contains("окно=240 мс"));

        assert!(panel.select_scope_and_refresh(&source, TelemetryScope::Studio, t0));
        assert_eq!(panel.cached_f0_sub[ort_idx].1.p50_us, Some(250_000));

        assert!(panel.reset_selected_scope(&source, t0));
        assert_eq!(panel.cached_f0_sub[ort_idx].1.p50_us, None);

        assert!(panel.select_scope_and_refresh(&source, TelemetryScope::Live, t0));
        assert_eq!(panel.cached_f0_sub[ort_idx].1.p50_us, Some(85_000));
    }
}
