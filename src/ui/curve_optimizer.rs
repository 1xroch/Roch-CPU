//! Per-core Curve Optimizer editor: the voltage/frequency curve offset the SMU applies to each
//! core, in counts (one count is roughly 3 to 5 mV). Negative undervolts. The core numbering
//! follows the SMU's physical map (CCD, core-in-CCD), which is what the BIOS shows too.

use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align2, Id, IconData, Rect, Sense, Ui, ViewportBuilder, ViewportId, pos2, vec2};

use super::model::{AmdInfo, CoreInfo, UiModel};
use super::text;
use super::theme::{self, Tone};

pub const VIEWPORT: &str = "roch-cpu-curve-optimizer";
const ROW_HEIGHT: f32 = 30.0;
const MAX_DIALOG_HEIGHT: f32 = 680.0;

struct Row {
    core: CoreInfo,
    text: String,
    status: String,
    tone: Tone,
}

enum WorkerOutcome {
    Filled { readings: Vec<Option<i32>> },
    Applied {
        row_updates: Vec<(String, Tone, Option<Option<i32>>)>,
        ok: usize,
        failed: usize,
    },
}

pub struct CurveOptimizerDialog {
    model: Arc<dyn UiModel>,
    amd: AmdInfo,
    rows: Vec<Row>,
    status: String,
    status_tone: Tone,
    pending: Option<Receiver<WorkerOutcome>>,
    name_width: Option<f32>,
    theme_sent: theme::TitleTheme,
    /// Centred on the main window when opened (`CenterParent`).
    pub position: Option<egui::Pos2>,
}

impl CurveOptimizerDialog {
    pub fn new(model: Arc<dyn UiModel>) -> Self {
        let amd = model.amd().unwrap_or_default();
        let rows = model
            .amd_cores()
            .into_iter()
            .map(|core| Row { status: core.location.clone(), core, text: String::new(), tone: Tone::Text })
            .collect();
        let mut d = Self {
            model,
            amd,
            rows,
            status: String::new(),
            status_tone: Tone::Text,
            pending: None,
            name_width: None,
            theme_sent: theme::TitleTheme::default(),
            position: None,
        };
        d.fill();
        d
    }

    pub fn size(&self) -> egui::Vec2 {
        let cols = self.columns();
        let height = (100.0 + ROW_HEIGHT * self.per_column() as f32).min(MAX_DIALOG_HEIGHT);
        vec2(if cols == 2 { 620.0 } else { 440.0 }, height)
    }

    fn columns(&self) -> usize {
        if self.rows.len() > 8 { 2 } else { 1 }
    }

    fn per_column(&self) -> usize {
        self.rows.len().div_ceil(self.columns()).max(1)
    }

    fn apply_fill_readings(&mut self, readings: Vec<Option<i32>>) {
        let mut unread = 0;
        for (row, reading) in self.rows.iter_mut().zip(readings) {
            match reading {
                Some(v) => row.text = v.to_string(),
                None => {
                    unread += 1;
                    if row.text.is_empty() {
                        row.text = "0".into();
                    }
                }
            }
        }
        self.status_tone = Tone::Text;
        self.status = text::co_fill_status(unread, self.amd.has_curve_optimizer_readback);
    }

    fn fill(&mut self) {
        let readings: Vec<Option<i32>> = self.rows.iter().map(|r| self.model.read_curve_optimizer(&r.core)).collect();
        self.apply_fill_readings(readings);
    }

    fn start_fill(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let cores: Vec<CoreInfo> = self.rows.iter().map(|r| r.core.clone()).collect();
        let model = self.model.clone();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let readings = cores.iter().map(|c| model.read_curve_optimizer(c)).collect();
            let _ = tx.send(WorkerOutcome::Filled { readings });
        });
        self.pending = Some(rx);
        self.status = "Refreshing...".into();
        self.status_tone = Tone::Text;
    }

    fn run_apply_work(
        model: &dyn UiModel,
        amd: AmdInfo,
        inputs: Vec<(CoreInfo, String)>,
    ) -> WorkerOutcome {
        let range = amd.co_range;
        let (mut ok, mut failed) = (0usize, 0usize);
        let mut row_updates = Vec::with_capacity(inputs.len());
        for (core, text_val) in &inputs {
            let margin = match text::validate_margin(text_val, range) {
                Ok(m) => m,
                Err(e) => {
                    row_updates.push((e, Tone::Danger, None));
                    failed += 1;
                    continue;
                }
            };
            match model.apply_curve_optimizer(core, margin) {
                Ok(()) => {
                    let readback = amd.has_curve_optimizer_readback.then(|| model.read_curve_optimizer(core));
                    row_updates.push((core.location.clone(), Tone::Text, readback));
                    ok += 1;
                }
                Err(e) => {
                    let readback = amd.has_curve_optimizer_readback.then(|| model.read_curve_optimizer(core));
                    row_updates.push((e.to_string(), Tone::Danger, readback));
                    failed += 1;
                }
            }
        }
        WorkerOutcome::Applied { row_updates, ok, failed }
    }

    fn finish_apply(&mut self, outcome: WorkerOutcome) {
        match outcome {
            WorkerOutcome::Filled { readings } => self.apply_fill_readings(readings),
            WorkerOutcome::Applied { row_updates, ok, failed } => {
                for (row, (status, tone, readback)) in self.rows.iter_mut().zip(row_updates) {
                    row.status = status;
                    row.tone = tone;
                    if let Some(Some(v)) = readback {
                        row.text = v.to_string();
                    }
                }
                self.status = if failed == 0 {
                    format!("Applied {ok} core(s) at {}.", text::clock())
                } else {
                    format!("{ok} applied, {failed} failed.")
                };
                self.status_tone = if failed == 0 { Tone::Text } else { Tone::Danger };
            }
        }
    }

    #[cfg(test)]
    fn apply(&mut self) {
        let inputs: Vec<(CoreInfo, String)> = self.rows.iter().map(|r| (r.core.clone(), r.text.clone())).collect();
        let outcome = Self::run_apply_work(self.model.as_ref(), self.amd, inputs);
        self.finish_apply(outcome);
    }

    fn start_apply(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let inputs: Vec<(CoreInfo, String)> = self.rows.iter().map(|r| (r.core.clone(), r.text.clone())).collect();
        let model = self.model.clone();
        let amd = self.amd;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let outcome = Self::run_apply_work(model.as_ref(), amd, inputs);
            let _ = tx.send(outcome);
        });
        self.pending = Some(rx);
        self.status = "Applying...".into();
        self.status_tone = Tone::Text;
    }

    /// Shows the dialog; returns false once it has been closed.
    pub fn show(&mut self, ctx: &egui::Context, icon: &Arc<IconData>) -> bool {
        let size = self.size();
        let mut builder = ViewportBuilder::default()
            .with_title("Curve Optimizer")
            .with_inner_size(size)
            .with_resizable(false)
            .with_minimize_button(false)
            .with_maximize_button(false)
            .with_taskbar(false)
            .with_icon(icon.clone());
        if let Some(p) = self.position {
            builder = builder.with_position(p);
        }
        ctx.show_viewport_immediate(ViewportId::from_hash_of(VIEWPORT), builder, |ui, _class| {
            self.theme_sent.sync(ui.ctx());
            self.contents(ui);
            // Escape as well: many Linux desktops draw no title bar to close it by, and the main
            // window takes no input until it is closed.
            !ui.input(|i| i.viewport().close_requested() || i.key_pressed(egui::Key::Escape))
        })
    }

    fn contents(&mut self, ui: &mut Ui) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.pending = None;
                    self.finish_apply(outcome);
                }
                Err(TryRecvError::Empty) => ui.ctx().request_repaint_after(Duration::from_millis(50)),
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.status = "Operation stopped unexpectedly.".into();
                    self.status_tone = Tone::Danger;
                }
            }
        }
        let idle = self.pending.is_none();
        let full = ui.max_rect();
        ui.painter().rect_filled(full, 0.0, theme::bg());
        let inner = full.shrink(14.0);
        let cols = self.columns();
        let per_col = self.per_column();
        let name_width = *self.name_width.get_or_insert_with(|| {
            self.rows
                .iter()
                .map(|r| ui.painter().layout_no_wrap(r.core.label.clone(), theme::base(), theme::text()).size().x)
                .fold(0.0, f32::max)
        });

        let buttons_top = inner.max.y - 30.0;
        let list_rect = Rect::from_min_max(inner.min, pos2(inner.max.x, (buttons_top - 30.0).max(inner.min.y + ROW_HEIGHT)));
        ui.scope_builder(egui::UiBuilder::new().max_rect(list_rect), |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let grid_h = ROW_HEIGHT * per_col as f32;
                let (grid_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), grid_h), Sense::hover());
                let col_width = grid_rect.width() / cols as f32;
                for (i, row) in self.rows.iter_mut().enumerate() {
                    let (col, line) = (i / per_col, i % per_col);
                    let x = grid_rect.min.x + col as f32 * col_width;
                    let y = grid_rect.min.y + line as f32 * ROW_HEIGHT;
                    theme::paint_text(ui, pos2(x, y + 6.0), Align2::LEFT_TOP, &row.core.label, theme::base(), theme::text(), None);
                    let box_rect = Rect::from_min_size(pos2(x + col_width - 12.0 - 64.0, y + 2.0), vec2(64.0, 24.0));
                    let status_rect = Rect::from_min_max(pos2(x + name_width + 8.0, y), pos2(box_rect.min.x - 8.0, y + 26.0));
                    theme::paint_truncated(ui, status_rect, false, &row.status, theme::base(), row.tone.color());
                    theme::value_box(ui, box_rect, Id::unique(("co", row.core.index)), &mut row.text, idle, false, theme::accent());
                }
            });
        });

        theme::paint_text(
            ui,
            pos2(inner.min.x, buttons_top - 24.0),
            Align2::LEFT_TOP,
            &self.status,
            theme::base(),
            self.status_tone.color(),
            Some(inner.width()),
        );
        // Right to left: Apply, then Refresh.
        let apply = Rect::from_min_size(pos2(inner.max.x - 90.0, buttons_top), vec2(90.0, 30.0));
        let refresh = Rect::from_min_size(pos2(apply.min.x - 4.0 - 80.0, buttons_top), vec2(80.0, 30.0));
        if theme::button_at(ui, apply, "Apply", true, idle, theme::bold()).clicked() {
            self.start_apply();
        }
        if theme::button_at(ui, refresh, "Refresh", false, idle, theme::base()).clicked() {
            self.start_fill();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use anyhow::{Result, bail};

    use super::super::model::{HeaderInfo, IntelInfo, LiveReadings, LogSink};
    use super::*;
    use crate::model::memory_voltage_link::MemoryVoltageGrid;
    use crate::model::setting::Setting;

    /// Two cores that read back and refuse every Curve Optimizer write, as with PBO off.
    struct Refusing;

    impl UiModel for Refusing {
        fn amd(&self) -> Option<AmdInfo> {
            Some(AmdInfo {
                is_supported: true,
                has_curve_optimizer: true,
                has_curve_optimizer_readback: true,
                co_range: 50,
            })
        }
        fn amd_cores(&self) -> Vec<CoreInfo> {
            (0..2)
                .map(|i| CoreInfo {
                    index: i,
                    ccd: 0,
                    core_in_ccd: i,
                    label: format!("Core {i}"),
                    location: format!("CCD 0 core {i}"),
                })
                .collect()
        }
        fn read_curve_optimizer(&self, _core: &CoreInfo) -> Option<i32> {
            Some(0)
        }
        fn apply_curve_optimizer(&self, _core: &CoreInfo, _margin: i32) -> Result<()> {
            bail!("rejected: prerequisite not met")
        }
        // The dialog reaches nothing else.
        fn subscribe_log(&self, _sink: LogSink) {}
        fn initialize(&self) {}
        fn settings(&self) -> Vec<Setting> {
            Vec::new()
        }
        fn apply(&self, _id: &str, _value: f64) -> bool {
            false
        }
        fn refresh(&self, _id: &str) {}
        fn refresh_all(&self) {}
        fn restore_all_defaults(&self) -> i32 {
            0
        }
        fn set_current(&self, _id: &str, _value: Option<f64>) {}
        fn read_live(&self) -> LiveReadings {
            LiveReadings::default()
        }
        fn measure_bclk(&self) -> Option<f64> {
            None
        }
        fn last_bclk(&self) -> Option<f64> {
            None
        }
        fn header(&self) -> HeaderInfo {
            HeaderInfo::default()
        }
        fn driver_status(&self) -> String {
            String::new()
        }
        fn driver_loaded(&self) -> bool {
            true
        }
        fn intel(&self) -> Option<IntelInfo> {
            None
        }
        fn oc_locked(&self) -> bool {
            false
        }
        fn mailbox_available(&self) -> bool {
            false
        }
        fn voltage_access_restriction(&self) -> Option<String> {
            None
        }
        fn core_voltage_status(&self) -> String {
            String::new()
        }
        fn core_voltage_ignored(&self) -> bool {
            false
        }
        fn core_voltage_target_read_failed(&self) -> bool {
            false
        }
        fn smu_available(&self) -> bool {
            true
        }
        fn pbo_allowed(&self) -> bool {
            true
        }
        fn pawnio_installed(&self) -> bool {
            true
        }
        fn memory_grids(&self) -> HashMap<String, MemoryVoltageGrid> {
            HashMap::new()
        }
        fn read_p_core_ratio_ceilings(&self) -> Result<Vec<i32>> {
            Ok(Vec::new())
        }
        fn write_p_core_ratio_ceilings(&self, _ratios: &[i32]) -> Result<()> {
            Ok(())
        }
        fn read_e_cluster_ratios(&self) -> Result<Vec<(String, i32)>> {
            Ok(Vec::new())
        }
        fn write_e_cluster_ratios(&self, _ratios: &[i32]) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_failed_apply_stays_on_screen_after_the_read_back() {
        let mut d = CurveOptimizerDialog::new(Arc::new(Refusing));
        d.apply();
        assert_eq!(d.status, "0 applied, 2 failed.");
        assert_eq!(d.status_tone, Tone::Danger);
        assert!(
            d.rows
                .iter()
                .all(|r| r.tone == Tone::Danger && r.status.contains("prerequisite"))
        );
    }
}
