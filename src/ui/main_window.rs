//! The main window (the .NET `MainForm`): borderless, a drawn title bar, the hardware header,
//! one compact line per setting grouped into sections, Apply / Reset and the social footer.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Id, IconData, Margin, Pos2, Rect, ResizeDirection, Sense, Stroke,
    StrokeKind, TextureHandle, Ui, UiBuilder, Vec2, ViewportCommand, pos2, vec2,
};

use super::curve_optimizer::CurveOptimizerDialog;
use super::log_window::{self, LogBuffer, LogWindow};
use super::model::UiModel;
use super::per_core::PerCoreDialog;
use super::prefs::{Prefs, ThemeMode};
use super::preview::PreviewOptions;
use super::settings_window::SettingsWindow;
use super::text::{self, APP_NAME, APP_VERSION};
use super::theme::{self, Caption, Tone};
use super::win::{self, Prompt};
use crate::model::memory_voltage_link::{Drafts, MemoryVoltageLink, is_edited};
use crate::model::setting::{Setting, SettingGroup};

const RESIZE_BORDER: f32 = 6.0;
const TITLE_HEIGHT: f32 = 30.0;
const FOOTER_HEIGHT: f32 = 24.0;
/// Low rate on purpose: the BCLK row needs a measurement and the Vcore annotation a sample,
/// and nothing on this window justifies hammering the hardware.
const SLOW_REFRESH: Duration = Duration::from_millis(3000);
/// An apply result stays readable this long before the live reading takes the label back.
const RESULT_HOLD: Duration = Duration::from_secs(10);
const RAILS: [&str; 3] = ["VDD", "VDDQ", "VPP"];

/// Work dispatched to the single persistent background polling thread (avoids spawning a new OS
/// thread every second).
enum PollReq {
    Live,
    Slow(Vec<String>),
    Bclk,
}

fn spawn_poll_worker(
    model: Arc<dyn UiModel>,
    applying: Arc<AtomicBool>,
    live_busy: Arc<AtomicBool>,
    bclk_busy: Arc<AtomicBool>,
    tx: Sender<Event>,
    ctx: egui::Context,
) -> Option<Sender<PollReq>> {
    let (req_tx, req_rx) = channel::<PollReq>();
    let _ = std::thread::Builder::new()
        .name("RochCPU poll".into())
        .stack_size(256 * 1024)
        .spawn(move || {
            let mut last_live: Option<(Option<i32>, Option<i32>, Option<i32>, bool)> = None;
            while let Ok(req) = req_rx.recv() {
                if model.access_lost() {
                    let _ = tx.send(Event::AccessLost);
                    ctx.request_repaint();
                    live_busy.store(false, Ordering::SeqCst);
                    bclk_busy.store(false, Ordering::SeqCst);
                    break;
                }
                match req {
                    PollReq::Live => {
                        let mut changed = false;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !applying.load(Ordering::SeqCst) {
                                let (temp_c, power_w, vcore_v, vid) = model.read_cpu_telemetry();
                                let key = (
                                    temp_c,
                                    power_w.map(|w| (w * 10.0).round() as i32),
                                    vcore_v.map(|v| (v * 1000.0).round() as i32),
                                    vid,
                                );
                                if last_live != Some(key) {
                                    last_live = Some(key);
                                    changed = true;
                                    let _ = tx.send(Event::LiveTelemetry { temp_c, power_w, vcore_v, vid });
                                }
                            }
                        }));
                        live_busy.store(false, Ordering::SeqCst);
                        if changed {
                            ctx.request_repaint_after(Duration::from_millis(1));
                        }
                    }
                    PollReq::Slow(ids) => {
                        let mut sent = false;
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let mut refreshed = Vec::with_capacity(ids.len());
                            for id in &ids {
                                if applying.load(Ordering::SeqCst) {
                                    break;
                                }
                                model.refresh(id);
                                if let Some(fresh) = model.setting(id) {
                                    refreshed.push(fresh);
                                }
                            }
                            if !applying.load(Ordering::SeqCst) && !refreshed.is_empty() {
                                sent = true;
                                let _ = tx.send(Event::SlowRefreshed { rows: refreshed });
                            }
                        }));
                        bclk_busy.store(false, Ordering::SeqCst);
                        if sent {
                            ctx.request_repaint_after(Duration::from_millis(1));
                        }
                    }
                    PollReq::Bclk => {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !applying.load(Ordering::SeqCst) {
                                model.measure_bclk();
                            }
                        }));
                        bclk_busy.store(false, Ordering::SeqCst);
                        ctx.request_repaint_after(Duration::from_millis(1));
                    }
                }
            }
        });
    Some(req_tx)
}

/// Downscale the 256 px mark icon to 48 px with a simple box average so the title-bar texture uses
/// 9 KiB of VRAM instead of 341 KiB (with mipmaps), while staying sharp at up to 200% DPI.
fn make_mark_image(icon: &IconData) -> egui::ColorImage {
    let (sw, sh) = (icon.width as usize, icon.height as usize);
    if sw <= 48 || sh <= 48 || icon.rgba.len() < sw * sh * 4 {
        return egui::ColorImage::from_rgba_unmultiplied([sw, sh], &icon.rgba);
    }
    let (dw, dh) = (48usize, 48usize);
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut sum = [0u32; 4];
            let mut count = 0u32;
            for y in y0..y1 {
                for x in x0..x1 {
                    let off = (y * sw + x) * 4;
                    for c in 0..4 {
                        sum[c] += icon.rgba[off + c] as u32;
                    }
                    count += 1;
                }
            }
            let dst = (dy * dw + dx) * 4;
            for c in 0..4 {
                out[dst + c] = (sum[c] / count.max(1)) as u8;
            }
        }
    }
    egui::ColorImage::from_rgba_unmultiplied([dw, dh], &out)
}

/// Messages from worker threads back to the window.
enum Event {
    Initialized,
    RowApplied { id: String, ok: bool, ignored: bool },
    RestoreReadback,
    SlowRefreshed { rows: Vec<Setting> },
    LiveTelemetry { temp_c: Option<i32>, power_w: Option<f64>, vcore_v: Option<f64>, vid: bool },
    HardwareDone { status: String, error: bool },
    AccessLost,
}

/// Which text box has focus: a setting row or a shared DIMM rail editor.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum BoxKey {
    Row(String),
    Shared(String),
}

/// What Apply would do with the boxes as they stand.
#[derive(Default)]
struct ApplyPlan {
    work: Vec<(String, f64)>,
    rejected: i32,
    /// Rows left out, and what to say beside them.
    notes: Vec<(String, &'static str, Tone)>,
    log: Vec<String>,
}

/// A Yes/No question, and what hangs on it.
struct Question {
    text: String,
    kind: Prompt,
    about: About,
}

enum About {
    Reset,
    /// A value above the usual range for this row.
    Risky { id: String, value: f64 },
}

/// The right-hand column of a row: live reading, idle text or the last apply result.
#[derive(Clone, Debug)]
struct RowLabel {
    text: String,
    tone: Tone,
    tip: Option<String>,
}

#[derive(Default)]
struct Header {
    cpu: String,
    cores: String,
    microcode: String,
    board: String,
    agesa: Option<String>,
    bios: String,
    live: Option<String>,
    warn: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Starting,
    Initializing,
    Ready,
}

/// One section card: a group heading and the rows under it, in model order.
struct Section {
    group: SettingGroup,
    ids: Vec<String>,
}

/// Background work started before `eframe::run_native` creates the Win32/OpenGL window so
/// driver open, CPU/SMBus/Super I/O probing and font loading overlap with GL initialization.
pub(crate) struct PreBoot {
    prefs: Prefs,
    log: Arc<LogBuffer>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    fonts_thread: Option<std::thread::JoinHandle<()>>,
    started_init: bool,
}

impl PreBoot {
    pub(crate) fn start(model: Arc<dyn UiModel>, preview: Option<&PreviewOptions>) -> Self {
        let prefs = match preview {
            Some(opts) => Prefs {
                theme: if opts.dark { ThemeMode::Dark } else { ThemeMode::Light },
                ..Prefs::default()
            },
            None => Prefs::load(),
        };
        let font_family = prefs.font_family.clone();
        let fonts_thread = std::thread::Builder::new()
            .name("RochCPU fonts".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                let _ = theme::build_fonts_for(&font_family);
            })
            .ok();

        let (tx, rx) = channel();
        let log = Arc::new(LogBuffer::default());
        let repaint_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));
        let started_init = preview.is_none();

        if started_init {
            let dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| format!("{}{}", d.display(), std::path::MAIN_SEPARATOR)))
                .unwrap_or_default();
            log.append(&format!("{APP_NAME} {APP_VERSION} starting from {dir}"));
            {
                let (log_cb, repaint) = (log.clone(), repaint_ctx.clone());
                model.subscribe_log(Arc::new(move |m: &str| {
                    log_cb.append(m);
                    if let Ok(guard) = repaint.lock()
                        && let Some(ctx) = guard.as_ref()
                    {
                        ctx.request_repaint_after(Duration::from_millis(1));
                    }
                }));
            }
            let (tx_init, log_init, repaint_init) = (tx.clone(), log.clone(), repaint_ctx.clone());
            let _ = std::thread::Builder::new()
                .name("RochCPU init".into())
                .spawn(move || {
                    // A panic here must still finish start-up: without Initialized the window would
                    // stay blank with every control disabled and no explanation.
                    if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| model.initialize())) {
                        let msg = panic
                            .downcast_ref::<String>()
                            .cloned()
                            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                            .unwrap_or_else(|| "unknown error".into());
                        log_init.append(&format!(
                            "Start-up failed: {msg}. Hardware detected before the failure is shown."
                        ));
                    }
                    let _ = tx_init.send(Event::Initialized);
                    if let Ok(guard) = repaint_init.lock()
                        && let Some(ctx) = guard.as_ref()
                    {
                        ctx.request_repaint();
                    }
                });
        }

        Self { prefs, log, tx, rx, repaint_ctx, fonts_thread, started_init }
    }

    pub(crate) fn always_on_top(&self) -> bool {
        self.prefs.always_on_top
    }

    pub(crate) fn scale(&self) -> f32 {
        self.prefs.ui_scale
    }

    /// Where the window was closed, if it is to open there.
    pub(crate) fn position(&self) -> Option<(i32, i32)> {
        self.prefs.window_position.filter(|_| self.prefs.remember_position)
    }
}

pub struct MainWindow {
    model: Arc<dyn UiModel>,
    ctx: egui::Context,
    preview: Option<PreviewOptions>,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    log: Arc<LogBuffer>,
    log_window: LogWindow,
    icon: Arc<IconData>,
    mark: Option<TextureHandle>,
    phase: Phase,
    title: String,
    header: Header,

    // rows
    settings: Vec<Setting>,
    /// The rows that have a box, in build order (the .NET `_boxes` keys).
    rows: Vec<String>,
    sections: Vec<Section>,
    /// What each box shows; survives a rebuild (the .NET `_settingDrafts`).
    drafts: HashMap<String, String>,
    /// Rows typed in (or staged) since their text last came from the hardware. A row whose write
    /// failed is written again only if it is one of these, never as a side effect of the next Apply.
    typed: HashSet<String>,
    labels: HashMap<String, RowLabel>,
    /// When each row last showed an apply result in its range label, so the live reading leaves it up for a while.
    row_results: HashMap<String, Instant>,
    /// Hover text for the name and box of each row.
    row_tips: HashMap<String, String>,
    /// Cached display labels and DIMM-rail classification built once per `build_rows()`.
    display_names: HashMap<String, String>,
    dimm_rows: HashSet<String>,
    rail_sources: HashMap<&'static str, String>,
    /// Why the core target is unavailable, when it is.
    core_detail: Option<String>,
    pawnio_missing: bool,
    link: Option<MemoryVoltageLink>,
    shared_drafts: HashMap<String, String>,
    pending_shared: HashSet<String>,
    pending_memory: HashSet<String>,
    has_memory_section: bool,

    status: (String, bool),
    applying: bool,
    /// See [`UiModel::access_lost`]. Nothing brings it back but starting again.
    access_lost: bool,
    applying_flag: Arc<AtomicBool>,
    close_when_done: bool,
    controls_enabled: bool,
    /// Shared DIMM text typed while an Apply runs: shown (as the .NET box kept it) but never
    /// staged, and dropped when the Apply finishes.
    typed_while_applying: HashMap<String, String>,
    apply_enabled: bool,
    reset_enabled: bool,
    per_core_enabled: bool,
    per_core_text: String,
    bclk_busy: Arc<AtomicBool>,
    live_busy: Arc<AtomicBool>,
    poll_tx: Option<Sender<PollReq>>,
    live_temp_c: Option<i32>,
    live_power_w: Option<f64>,
    live_vcore_v: Option<f64>,
    /// The figure above is the CPU's VID: this board has no sensor for Vcore that can be read.
    live_vcore_is_vid: bool,
    minimized: bool,
    startup_trimmed: bool,
    ready_at: Option<Instant>,
    /// When the slow refresh last ran; `None` while it is stopped.
    last_tick: Option<Instant>,
    /// When the 1 s CPU temp/power/Vcore refresh last ran; `None` while stopped.
    last_live_tick: Option<Instant>,
    focused: Option<BoxKey>,
    focused_now: Option<BoxKey>,
    box_ids: HashSet<Id>,

    per_core: Option<PerCoreDialog>,
    curve: Option<CurveOptimizerDialog>,
    /// The question drawn over the window, where the system has no message box for it.
    question: Option<Question>,
    /// Risky values this Apply has already asked about: row, value, whether to go ahead.
    answers: Vec<(String, f64, bool)>,
    prefs: Prefs,
    applied_font: String,
    applied_dark: bool,
    applied_on_top: bool,
    applied_opacity: f32,
    settings_window: SettingsWindow,
    save_due: Option<Instant>,
    last_system_check: Instant,
    window_style_dirty: bool,
    window_style_settle: u8,
    last_children_mask: u8,
    /// Where the window was on the last frame; a change is what saves its position.
    last_outer: Option<Rect>,
    fit_pending: u8,
    /// The size in points to give the window back after a scale change, when that change was made, and
    /// until it is done the pass it was made in.
    rescaled: Option<(Option<u64>, Instant, Vec2)>,
    /// Theme, minimise and close buttons; kept out of the resize border, as WinForms' child
    /// buttons were never part of the form's WM_NCHITTEST area.
    caption_rect: Option<Rect>,
    scroll_pending: u8,
}

impl MainWindow {
    pub(crate) fn new(
        cc: &eframe::CreationContext<'_>,
        model: Arc<dyn UiModel>,
        preview: Option<PreviewOptions>,
        icon: Arc<IconData>,
        mut preboot: PreBoot,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        if let Some(handle) = preboot.fonts_thread.take() {
            let _ = handle.join();
        }
        let prefs = preboot.prefs;
        let dark = prefs.theme.is_dark(prefs.theme == ThemeMode::System && win::system_dark());
        theme::install_fonts_for(&ctx, &prefs.font_family);
        ctx.set_theme(egui::ThemePreference::Light);
        theme::apply_prefs(&ctx, &prefs, dark);
        ctx.set_zoom_factor(prefs.ui_scale);
        let mark = {
            let image = make_mark_image(&icon);
            Some(ctx.load_texture("mark", image, egui::TextureOptions::LINEAR))
        };
        let (tx, rx, log) = (preboot.tx, preboot.rx, preboot.log);
        let applying_flag = Arc::new(AtomicBool::new(false));
        let bclk_busy = Arc::new(AtomicBool::new(false));
        let live_busy = Arc::new(AtomicBool::new(false));
        let poll_tx = if preview.is_none() {
            spawn_poll_worker(
                model.clone(),
                applying_flag.clone(),
                live_busy.clone(),
                bclk_busy.clone(),
                tx.clone(),
                ctx.clone(),
            )
        } else {
            None
        };
        if let Ok(mut guard) = preboot.repaint_ctx.lock() {
            *guard = Some(ctx.clone());
        }
        let phase = if preboot.started_init { Phase::Initializing } else { Phase::Starting };
        let mut win = Self {
            model,
            ctx,
            preview,
            tx,
            rx,
            log,
            log_window: LogWindow::default(),
            icon,
            mark,
            phase,
            title: APP_NAME.into(),
            header: Header::default(),
            settings: Vec::new(),
            rows: Vec::new(),
            sections: Vec::new(),
            drafts: HashMap::new(),
            typed: HashSet::new(),
            labels: HashMap::new(),
            row_results: HashMap::new(),
            row_tips: HashMap::new(),
            display_names: HashMap::new(),
            dimm_rows: HashSet::new(),
            rail_sources: HashMap::new(),
            core_detail: None,
            pawnio_missing: false,
            link: None,
            shared_drafts: HashMap::new(),
            pending_shared: HashSet::new(),
            pending_memory: HashSet::new(),
            has_memory_section: false,
            status: (String::new(), false),
            applying: false,
            access_lost: false,
            applying_flag,
            close_when_done: false,
            controls_enabled: true,
            typed_while_applying: HashMap::new(),
            apply_enabled: false,
            reset_enabled: false,
            per_core_enabled: false,
            per_core_text: "Per-Core Ratio Table".into(),
            bclk_busy,
            live_busy,
            poll_tx,
            live_temp_c: None,
            live_power_w: None,
            live_vcore_v: None,
            live_vcore_is_vid: false,
            minimized: false,
            startup_trimmed: false,
            ready_at: None,
            last_tick: None,
            last_live_tick: None,
            focused: None,
            focused_now: None,
            box_ids: HashSet::new(),
            per_core: None,
            curve: None,
            question: None,
            answers: Vec::new(),
            applied_font: prefs.font_family.clone(),
            applied_dark: dark,
            applied_on_top: prefs.always_on_top,
            applied_opacity: prefs.opacity,
            prefs,
            settings_window: SettingsWindow::default(),
            save_due: None,
            last_system_check: Instant::now(),
            window_style_dirty: true,
            window_style_settle: 0,
            last_children_mask: 0,
            last_outer: None,
            fit_pending: 0,
            rescaled: None,
            caption_rect: None,
            scroll_pending: 0,
        };
        // If background initialization already finished while the GL context was being created,
        // populate the rows right now so the very first frame renders ready.
        win.drain_events();
        win
    }

    fn is_preview(&self) -> bool {
        self.preview.is_some()
    }

    fn append_log(&self, msg: &str) {
        self.log.append(msg);
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status = (text.into(), error);
    }

    fn setting(&self, id: &str) -> Option<&Setting> {
        self.settings.iter().find(|s| s.id == id)
    }

    fn core_read_failed(&self) -> bool {
        self.model.core_voltage_target_read_failed()
    }

    fn core_display_text(&self, s: &Setting) -> String {
        text::core_display_text(s, self.core_read_failed())
    }

    fn is_untouched_core_placeholder(&self, s: &Setting, t: &str) -> bool {
        text::is_untouched_core_placeholder(s, t, self.core_read_failed())
    }

    fn synced(&self) -> bool {
        self.link.as_ref().is_some_and(|l| l.is_synced())
    }

    // ------------------------------------------------------------------ lifecycle
    fn on_preview_load(&mut self) {
        let opts = self.preview.clone().unwrap_or_default();
        self.title = format!("{APP_NAME} - UI preview");
        self.ctx.send_viewport_cmd(ViewportCommand::Title(self.title.clone()));
        self.header = Header {
            cpu: "CPU: Fixture - Intel Core i5-14600KF".into(),
            cores: "Cores / Threads: 6 / 12".into(),
            microcode: "Microcode: 0x11F (fixture)".into(),
            board: "Motherboard: Z790MPOWER (fixture)".into(),
            agesa: None,
            bios: "BIOS: P.A0 (fixture)".into(),
            live: Some(format!(
                "Fixture: P x54 E x? Ring x50 | VID 1.270 V | {}",
                if opts.voltage_readings.as_deref() == Some("error") { "Vcore unavailable" } else { "Vcore 1.276 V" }
            )),
            warn: Some("UI PREVIEW - fixed fixture values; no hardware access or changes.".into()),
        };
        self.apply_enabled = false;
        self.reset_enabled = false;
        self.per_core_enabled = false;
        let (temp_c, power_w, vcore_v, vid) = self.model.read_cpu_telemetry();
        self.live_temp_c = temp_c;
        self.live_power_w = power_w;
        self.live_vcore_v = vcore_v;
        self.live_vcore_is_vid = vid;
        self.build_rows();
        self.set_status("UI preview - no hardware access", false);
        self.append_log("UI preview: hardware model, drivers and refresh timers are not initialized.");
        self.phase = Phase::Ready;
        self.fit_pending = 2;
        // Fixture-only layout aid: expose the final memory row without changing values,
        // starting refresh timers, invoking hardware callbacks or saving preferences.
        if opts.scroll_bottom {
            self.scroll_pending = 4;
        }
    }

    fn on_load_begin(&mut self) {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| format!("{}{}", d.display(), std::path::MAIN_SEPARATOR)))
            .unwrap_or_default();
        self.append_log(&format!("{APP_NAME} {APP_VERSION} starting from {dir}"));
        self.phase = Phase::Initializing;
        let (model, tx, ctx, log) = (self.model.clone(), self.tx.clone(), self.ctx.clone(), self.log.clone());
        std::thread::spawn(move || {
            // A panic here must still finish start-up: without Initialized the window would stay
            // blank with every control disabled and no explanation. Whatever was detected before
            // the panic is shown, and the Log says what went wrong.
            if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| model.initialize())) {
                let msg = panic
                    .downcast_ref::<String>()
                    .cloned()
                    .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .unwrap_or_else(|| "unknown error".into());
                log.append(&format!("Start-up failed: {msg}. Hardware detected before the failure is shown."));
            }
            let _ = tx.send(Event::Initialized);
            ctx.request_repaint();
        });
    }

    fn on_load_finish(&mut self) {
        let m = self.model.clone();
        let h = m.header();
        let intel = m.intel();
        let amd = m.amd();
        if intel.is_some() || amd.is_some() {
            // Vendor-neutral summary from the model (Intel and AMD both feed it). The generation
            // string is deliberately not shown: it is still detected and still drives the
            // platform warning, it just does not earn a line in the header.
            self.header.cpu = format!("CPU: {}", h.cpu_name);
            self.header.cores = format!("Cores / Threads: {}", h.core_summary);
            self.header.microcode =
                if h.microcode_revision > 0 { format!("Microcode: 0x{:X}", h.microcode_revision) } else { "Microcode: Unknown".into() };
        } else {
            self.header.cpu = "CPU: No CPU access".into();
            self.header.cores = format!("Driver: {}", m.driver_status());
            self.header.microcode = "Microcode: Unknown".into();
        }
        self.header.board = format!("Motherboard: {}", h.board);
        self.header.agesa = (!h.agesa.is_empty()).then(|| format!("AGESA: {}", h.agesa));
        self.header.bios = format!("BIOS: {}", h.bios_version);

        let warns = text::warnings(&text::WarningInputs {
            driver_loaded: m.driver_loaded(),
            oc_locked: m.oc_locked(),
            voltage_access_restricted: m.voltage_access_restriction().is_some(),
            mailbox_available: m.mailbox_available(),
            intel,
            amd,
            smu_available: m.smu_available(),
            pbo_allowed: m.pbo_allowed(),
        });
        self.header.warn = (!warns.is_empty()).then(|| text::join_warnings(&warns));

        self.build_rows();
        if let Some(a) = amd {
            self.per_core_text = "Curve Optimizer (per core)".into();
            self.per_core_enabled = m.smu_available() && a.has_curve_optimizer;
            // The live line reports Intel P/E/ring ratios and VID; on AMD it would only hold an empty row.
            self.header.live = None;
        } else {
            self.per_core_enabled = intel.is_some();
            self.header.live = Some(String::new());
        }
        self.apply_enabled = true;
        self.reset_enabled = true;
        self.set_status(format!("Ready  \u{00B7}  {}", m.driver_status()), false);
        self.phase = Phase::Ready;
        self.ready_at = Some(Instant::now());
        // ROCHCPU_OPEN_PER_CORE=1 opens the per-core table once ready: for checking that window
        // on a machine without a mouse to drive, and for screenshots.
        if std::env::var_os("ROCHCPU_OPEN_PER_CORE").is_some() && self.per_core_enabled {
            self.open_per_core();
        }

        self.last_tick = Some(Instant::now());
        self.last_live_tick = Some(Instant::now());
        // Boards with a clock generator this can reach have already read it. On every other one the
        // row is read-only and said "Auto" for good on Intel.
        if self.model.last_bclk().is_none() {
            // Measured once at start-up instead of repeating a busy-spin every 3 s.
            self.refresh_bclk();
        }
        self.slow_tick();
        self.live_tick();
        self.fit_pending = 1;
    }

    /// One compact line per available setting; every row remains accessible through the viewport.
    fn build_rows(&mut self) {
        let synced = self.link.as_ref().map(|l| l.is_synced()).unwrap_or(!self.preview.as_ref().is_some_and(|p| p.split_dimms));
        let pending_ids: HashSet<String> = self.pending_memory.iter().map(|s| s.to_lowercase()).collect();
        self.rows.clear();
        self.sections.clear();
        self.labels.clear();
        self.row_results.clear();
        self.row_tips.clear();
        self.display_names.clear();
        self.dimm_rows.clear();
        self.rail_sources.clear();
        self.pending_memory.clear();
        self.has_memory_section = false;
        self.core_detail = None;
        self.settings = self.model.settings();
        let mut link = MemoryVoltageLink::new(&self.settings, &self.model.memory_grids());
        link.set_synced(synced);
        self.link = Some(link);
        self.pawnio_missing = cfg!(windows) && !self.is_preview() && self.model.is_amd() && !self.model.pawnio_installed();

        let settings = self.settings.clone();
        let mut last: Option<SettingGroup> = None;
        for s in &settings {
            // Keep the core target visible when its existing verification gate refuses access.
            // Its target is not the measured Vcore or VID, and no value is read through that gate.
            let unavailable_core = s.id == "core_v" && !s.available;
            if !s.available && !unavailable_core {
                continue;
            }
            if last != Some(s.group) {
                last = Some(s.group);
                self.sections.push(Section { group: s.group, ids: Vec::new() });
                if s.group == SettingGroup::Memory {
                    self.has_memory_section = true;
                }
            }
            self.sections.last_mut().unwrap().ids.push(s.id.clone());
            self.rows.push(s.id.clone());
            self.display_names.insert(s.id.clone(), text::display_name(s));
            if let Some(rail) = MemoryVoltageLink::try_get_rail(s) {
                self.dimm_rows.insert(s.id.clone());
                for &known in &RAILS {
                    if rail == known {
                        self.rail_sources.entry(known).or_insert_with(|| s.id.clone());
                    }
                }
            }

            let tip = text::row_tip(s);
            let mut label = RowLabel {
                text: if unavailable_core { "unavailable".into() } else { text::idle_text(s).into() },
                tone: if s.read_only() || unavailable_core { Tone::Muted } else { Tone::Text },
                tip: tip.clone(),
            };
            if let Some(t) = tip {
                self.row_tips.insert(s.id.clone(), t);
            }
            if unavailable_core {
                let detail = if self.is_preview() {
                    "Fixture: automatic startup core-page check failed; no voltage or mode target changed.".to_string()
                } else {
                    self.model.voltage_access_restriction().unwrap_or_else(|| {
                        let status = self.model.core_voltage_status();
                        if status != "not probed" {
                            status
                        } else {
                            s.note.clone().unwrap_or_else(|| "Core target is unavailable; see Log for the existing access checks.".into())
                        }
                    })
                };
                label.tip = Some(detail.clone());
                self.row_tips.insert(s.id.clone(), detail.clone());
                self.core_detail = Some(detail);
                self.drafts.insert(s.id.clone(), "Not read".into());
            } else {
                let shown = self.drafts.get(&s.id).cloned().unwrap_or_else(|| self.core_display_text(s));
                self.drafts.insert(s.id.clone(), shown);
            }
            self.labels.insert(s.id.clone(), label);
            if MemoryVoltageLink::try_get_rail(s).is_some() && pending_ids.contains(&s.id.to_lowercase()) {
                self.pending_memory.insert(s.id.clone());
            }
        }
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Initialized => self.on_load_finish(),
                Event::RowApplied { id, ok, ignored } => {
                    let fresh = self.model.setting(&id);
                    if let Some(f) = fresh.clone() {
                        if let Some(row) = self.settings.iter_mut().find(|s| s.id == id) {
                            *row = f;
                        }
                    }
                    let Some(s) = fresh.or_else(|| self.setting(&id).cloned()) else { continue };
                    let status = if ignored {
                        "board ignored it".to_string()
                    } else if ok {
                        s.last_result.clone().unwrap_or_else(|| "applied".into())
                    } else {
                        "failed - see Log".into()
                    };
                    self.set_row_status(&id, status, if ok && !ignored { Tone::Ok } else { Tone::Danger });
                    let shown = self.core_display_text(&s);
                    self.drafts.insert(id.clone(), shown);
                    self.typed.remove(&id);
                    self.pending_memory.remove(&id);
                }
                Event::RestoreReadback => {
                    self.row_results.clear();
                    self.settings = self.model.settings();
                    self.show_readback_texts();
                    self.reset_labels();
                }
                Event::SlowRefreshed { rows } => {
                    if !self.applying {
                        self.apply_slow_refresh(rows);
                    }
                }
                Event::LiveTelemetry { temp_c, power_w, vcore_v, vid } => {
                    self.live_temp_c = temp_c;
                    if let Some(w) = power_w {
                        self.live_power_w = Some(w);
                    }
                    if let Some(v) = vcore_v {
                        self.live_vcore_v = Some(v);
                        self.live_vcore_is_vid = vid;
                    }
                }
                Event::AccessLost => {
                    self.access_lost = true;
                    self.append_log(text::ACCESS_LOST);
                    self.header.warn = Some(text::ACCESS_LOST.into());
                    self.set_status("No access to the hardware", true);
                    self.set_controls_enabled(self.controls_enabled);
                    self.per_core_enabled = false;
                    // No figure is live any more.
                    self.live_temp_c = None;
                    self.live_power_w = None;
                    self.live_vcore_v = None;
                    self.last_tick = None;
                    self.last_live_tick = None;
                }
                Event::HardwareDone { status, error } => {
                    self.set_status(status, error);
                    self.set_controls_enabled(true);
                    self.typed_while_applying.clear();
                    self.applying = false;
                    self.applying_flag.store(false, Ordering::SeqCst);
                    if !self.access_lost {
                        self.last_tick = Some(Instant::now());
                        self.last_live_tick = Some(Instant::now());
                    }
                    if self.close_when_done {
                        self.close_when_done = false;
                        self.ctx.send_viewport_cmd(ViewportCommand::Close);
                    } else {
                        if self.settings.iter().any(|s| s.id == "bclk" && s.available && !s.read_only()) {
                            self.refresh_bclk();
                        }
                        self.live_tick();
                    }
                }
            }
        }
    }

    fn reset_labels(&mut self) {
        for id in self.rows.clone() {
            let Some(s) = self.setting(&id).cloned() else { continue };
            if let Some(l) = self.labels.get_mut(&id) {
                l.text = if !s.available { "unavailable".into() } else { text::idle_text(&s).into() };
                l.tone = if s.read_only() || !s.available { Tone::Muted } else { Tone::Text };
            }
        }
    }

    /// Reads CPU package temperature, power draw, and Vcore off the UI thread.
    fn live_tick(&mut self) {
        if self.is_preview()
            || self.applying
            || self.minimized
            || !self.prefs.show_cpu_telemetry
            || (self.model.intel().is_none() && self.model.amd().is_none())
        {
            return;
        }
        if let Some(poll_tx) = &self.poll_tx
            && !self.live_busy.swap(true, Ordering::SeqCst)
        {
            if poll_tx.send(PollReq::Live).is_err() {
                self.live_busy.store(false, Ordering::SeqCst);
            }
        }
    }

    // ------------------------------------------------------------------ slow refresh
    fn slow_tick(&mut self) {
        if self.is_preview() || self.applying || self.minimized {
            return;
        }
        if self.model.is_amd() {
            self.amd_tick();
            return;
        }
        if self.model.intel().is_none() {
            return;
        }
        self.apply_bclk_reading();

        // Collect board and untouched voltage rows to re-read off the UI thread so slow Super I/O
        // or Linux helper round-trips never stall rendering. BCLK is measured on startup and after
        // Apply/Reset rather than busy-spinning P-core 0 at THREAD_PRIORITY_HIGHEST every 3 s.
        let mut ids: Vec<String> = Vec::new();
        for s in &self.settings {
            if !s.available || !self.rows.contains(&s.id) {
                continue;
            }
            match s.group {
                SettingGroup::Board => {
                    if self.drafts.contains_key(&s.id) {
                        ids.push(s.id.clone());
                    }
                }
                SettingGroup::Voltages => {
                    if self.focused == Some(BoxKey::Row(s.id.clone())) {
                        continue;
                    }
                    let shown = self.drafts.get(&s.id).map(String::as_str).unwrap_or("");
                    if shown == s.current_text() || self.is_untouched_core_placeholder(s, shown) {
                        ids.push(s.id.clone());
                    }
                }
                _ => {}
            }
        }
        if ids.is_empty() {
            return;
        }
        if let Some(poll_tx) = &self.poll_tx
            && !self.bclk_busy.swap(true, Ordering::SeqCst)
        {
            if poll_tx.send(PollReq::Slow(ids)).is_err() {
                self.bclk_busy.store(false, Ordering::SeqCst);
            }
        }
    }

    fn apply_slow_refresh(&mut self, rows: Vec<Setting>) {
        self.apply_bclk_reading();
        for fresh in rows {
            let Some(old) = self.setting(&fresh.id).cloned() else { continue };
            let is_focused = self.focused == Some(BoxKey::Row(fresh.id.clone()));
            match fresh.group {
                SettingGroup::Board => {
                    if let Some(shown) = self.drafts.get(&fresh.id).cloned() {
                        let untouched = !is_focused && shown == old.current_text();
                        if fresh.read_only() || untouched {
                            self.drafts.insert(fresh.id.clone(), fresh.current_text());
                        }
                    }
                }
                SettingGroup::Voltages => {
                    if !is_focused {
                        let shown = self.drafts.get(&fresh.id).cloned().unwrap_or_default();
                        if shown == old.current_text() || self.is_untouched_core_placeholder(&old, &shown) {
                            let display = self.core_display_text(&fresh);
                            if shown != display {
                                self.drafts.insert(fresh.id.clone(), display);
                            }
                        }
                    }
                }
                _ => {}
            }
            self.store_snapshot(fresh);
        }
    }

    fn store_snapshot(&mut self, fresh: Setting) {
        if let Some(row) = self.settings.iter_mut().find(|s| s.id == fresh.id) {
            *row = fresh;
        }
    }

    /// Starts a one-shot base-clock measurement on the poll worker and shows the last finished one.
    fn refresh_bclk(&mut self) {
        if self.is_preview() {
            return;
        }
        if let Some(poll_tx) = &self.poll_tx
            && !self.bclk_busy.swap(true, Ordering::SeqCst)
        {
            if poll_tx.send(PollReq::Bclk).is_err() {
                self.bclk_busy.store(false, Ordering::SeqCst);
            }
        }
        self.apply_bclk_reading();
    }

    fn apply_bclk_reading(&mut self) {
        if let Some(lb) = self.model.last_bclk() {
            // The measurement wanders by a few hundredths of a MHz every refresh (99.96, 100.02...),
            // which made the box change on its own. Show a new reading only when it moves by more
            // than that noise: a real change (an Apply, the BIOS, another tool) still shows.
            const BCLK_DISPLAY_NOISE_MHZ: f64 = 0.25;
            let shown = self.settings.iter().find(|s| s.id == "bclk").and_then(|s| s.current);
            if shown.is_some_and(|s| (s - lb).abs() <= BCLK_DISPLAY_NOISE_MHZ) {
                return;
            }
            if self.rows.iter().any(|r| r == "bclk") && self.focused != Some(BoxKey::Row("bclk".into())) {
                self.model.set_current("bclk", Some(lb));
                if let Some(row) = self.settings.iter_mut().find(|s| s.id == "bclk") {
                    row.current = Some(lb);
                    let shown = row.format(lb);
                    self.drafts.insert("bclk".into(), shown);
                }
            }
        }
    }

    /// AMD: display the last measured base clock (measured at start-up and after Apply/Reset).
    fn amd_tick(&mut self) {
        if self.is_preview() {
            return;
        }
        self.apply_bclk_reading();
        // No row to re-read: this is for the poll thread to see whether the way to the hardware is
        // still there, which with the live line off nothing else would ask.
        if let Some(poll_tx) = &self.poll_tx
            && !self.bclk_busy.swap(true, Ordering::SeqCst)
            && poll_tx.send(PollReq::Slow(Vec::new())).is_err()
        {
            self.bclk_busy.store(false, Ordering::SeqCst);
        }
    }

    // ------------------------------------------------------------------ apply
    /// Re-reads every row, and leaves what was typed and not applied yet in its box.
    fn refresh_rows(&mut self) {
        if self.is_preview() {
            return;
        }
        self.row_results.clear();
        self.model.refresh_all();
        let before = std::mem::replace(&mut self.settings, self.model.settings());
        for id in self.rows.clone() {
            let (Some(old), Some(fresh)) = (before.iter().find(|s| s.id == id), self.setting(&id)) else { continue };
            let waiting = self.typed.contains(&id) && self.drafts.get(&id).is_some_and(|t| *t != old.current_text());
            if !waiting {
                let shown = self.core_display_text(fresh);
                self.drafts.insert(id.clone(), shown);
                self.typed.remove(&id);
            }
        }
        self.reset_labels();
    }

    fn show_readback_texts(&mut self) {
        for id in self.rows.clone() {
            if let Some(s) = self.setting(&id).cloned() {
                let shown = self.core_display_text(&s);
                self.drafts.insert(id, shown);
            }
        }
        self.typed.clear();
        self.pending_memory.clear();
        self.pending_shared.clear();
        self.shared_drafts.clear();
    }

    /// Runs hardware work on a worker thread so the window stays live, and puts the controls back
    /// when it finishes. Anything that writes hardware from the buttons goes through here.
    ///
    /// A base-clock or VDD2 change measures the result after every step, so it takes a second or
    /// more; doing that inline froze the window for the whole operation. The slow refresh is
    /// stopped for the duration, and not only so its repaint does not fight the row updates: it
    /// measures the base clock on its own worker, and two overlapping measurements share the same
    /// fixed counters, which would make a step look like it had missed and trigger a restore that
    /// was never needed.
    fn run_on_hardware<F>(&mut self, busy_text: &str, work: F)
    where
        F: FnOnce(&dyn UiModel, &Sender<Event>, &LogBuffer, &egui::Context) -> (String, bool) + Send + 'static,
    {
        if self.is_preview() || self.applying {
            return;
        }
        self.applying = true;
        self.applying_flag.store(true, Ordering::SeqCst);
        self.last_tick = None;
        self.set_controls_enabled(false);
        self.set_status(busy_text, false);
        let (model, tx, log, ctx, busy, live_busy) = (
            self.model.clone(),
            self.tx.clone(),
            self.log.clone(),
            self.ctx.clone(),
            self.bclk_busy.clone(),
            self.live_busy.clone(),
        );
        std::thread::spawn(move || {
            // A base-clock measurement or live Vcore read started by the last refresh may still
            // be in flight; let it finish so it never overlaps with hardware writes/verification.
            for _ in 0..40 {
                if !busy.load(Ordering::SeqCst) && !live_busy.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(&*model, &tx, &log, &ctx)))
                .unwrap_or_else(|panic| {
                    let msg = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
                        .unwrap_or_else(|| "Unexpected error.".into());
                    (msg, true)
                });
            let _ = tx.send(Event::HardwareDone { status: result.0, error: result.1 });
            ctx.request_repaint();
        });
    }

    fn draft_text(&self, s: &Setting) -> String {
        self.drafts.get(&s.id).cloned().unwrap_or_else(|| s.current_text())
    }

    fn draft_targets(&self) -> Drafts {
        self.rows
            .iter()
            .filter_map(|id| self.setting(id))
            .map(|s| (s.id.clone(), self.draft_text(s)))
            .collect()
    }

    fn apply_all(&mut self) {
        self.answers.clear();
        self.continue_apply();
    }

    /// Applies the edited rows, or stops to ask about the first risky value nobody has answered for.
    /// Nothing is written, logged or shown beside a row before every such question has its answer.
    fn continue_apply(&mut self) {
        if self.is_preview() || self.applying || self.access_lost {
            return;
        }
        self.settings = self.model.settings();
        if let Err(memory_error) = self.prepare_memory_for_apply() {
            let shown = memory_error.clone().unwrap_or_else(|| "DIMM targets are invalid.".into());
            self.set_status(shown, true);
            self.append_log(&format!("Apply refused: {}", memory_error.unwrap_or_default()));
            return;
        }
        let ApplyPlan { work, rejected, notes, log } = match self.plan_apply() {
            Ok(plan) => plan,
            Err(question) => return self.ask(question),
        };
        for line in log {
            self.append_log(&line);
        }
        for (id, status, tone) in notes {
            self.set_row_status(&id, status, tone);
        }

        if work.is_empty() {
            if rejected == 0 {
                self.set_status("No edits to apply; displayed values are register readings.", false);
            } else {
                self.set_status(format!("Applied at {}  \u{00B7}  0 ok, {rejected} failed", text::clock()), true);
            }
            return;
        }

        self.run_on_hardware("Applying...", move |model, tx, log, ctx| {
            let (mut applied, mut failed) = (0, rejected);
            for (id, value) in work {
                let ok = model.apply(&id, value);
                let ignored = ok && (id == "core_v" || id == "core_off") && model.core_voltage_ignored();
                if ok && !ignored {
                    applied += 1;
                } else {
                    failed += 1;
                }
                let _ = tx.send(Event::RowApplied { id, ok, ignored });
                ctx.request_repaint();
            }
            log.append(&format!("Apply: {applied} applied, {failed} failed."));
            (format!("Applied at {}  \u{00B7}  {applied} ok, {failed} failed", text::clock()), failed > 0)
        });
    }

    /// Reads the boxes into the writes they ask for. The error is a question to put first.
    fn plan_apply(&self) -> Result<ApplyPlan, Question> {
        let mut plan = ApplyPlan::default();
        let mut linked_rails: HashSet<String> = HashSet::new();
        let synced = self.synced();
        for s in self.rows.iter().filter_map(|id| self.setting(id)) {
            if !s.available || s.read_only() {
                continue;
            }
            let retyped = |s: &Setting| self.typed.contains(&s.id);
            if synced && let Some(rail) = MemoryVoltageLink::try_get_rail(s) {
                if !linked_rails.insert(rail) {
                    continue;
                }
                let Some(group) = self.link.as_ref().and_then(|l| l.get_group(&self.settings, &s.id)) else { continue };
                if !group.members.iter().any(|m| is_edited(m, &self.draft_text(m), retyped(m))) {
                    continue;
                }
                if !group.can_sync {
                    plan.rejected += 1; // Defensive: preflight must already have rejected this group.
                    continue;
                }
                let mut linked_work = Vec::new();
                let mut confirmed = true;
                for member in &group.members {
                    if !self.rows.contains(&member.id) {
                        continue;
                    }
                    let target = self.draft_text(member).trim().to_string();
                    if !is_edited(member, &target, retyped(member)) {
                        continue;
                    }
                    // The complete group was validated before any work was queued.
                    let Some(linked_value) = member.try_parse(&target) else {
                        confirmed = false;
                        plan.rejected += 1;
                        break;
                    };
                    if !self.approved(member, linked_value)? {
                        confirmed = false;
                        break;
                    }
                    linked_work.push((member.id.clone(), linked_value));
                }
                if confirmed {
                    plan.work.extend(linked_work);
                } else {
                    plan.notes.extend(group.members.iter().map(|m| (m.id.clone(), "group skipped", Tone::Muted)));
                }
                continue;
            }
            let t = self.draft_text(s).trim().to_string();
            if t.is_empty() || self.is_untouched_core_placeholder(s, &t) {
                continue;
            }
            if text::is_unchanged(s, &t, retyped(s)) {
                continue;
            }
            let Some(value) = s.try_parse(&t) else {
                plan.log.push(format!("{}: '{t}' is not a number.", s.name));
                plan.rejected += 1;
                plan.notes.push((s.id.clone(), "invalid", Tone::Danger));
                continue;
            };
            if value != 0.0 && !self.approved(s, value)? {
                plan.notes.push((s.id.clone(), "skipped", Tone::Muted));
                continue;
            }
            plan.work.push((s.id.clone(), value));
        }
        Ok(plan)
    }

    fn set_controls_enabled(&mut self, on: bool) {
        self.controls_enabled = on;
        self.apply_enabled = on && !self.access_lost;
        self.reset_enabled = on && !self.access_lost;
    }

    /// Whether `value` may go to this row: it is in the usual range, or was answered for.
    fn approved(&self, s: &Setting, value: f64) -> Result<bool, Question> {
        if !text::is_risky(&s.id, value) {
            return Ok(true);
        }
        match self.answers.iter().find(|(id, v, _)| *id == s.id && *v == value) {
            Some((_, _, yes)) => Ok(*yes),
            None => Err(Question {
                text: text::danger_prompt(s, value),
                kind: Prompt::Warning,
                about: About::Risky { id: s.id.clone(), value },
            }),
        }
    }

    /// Puts a question to the user. Windows has a message box, which answers before this returns.
    /// Elsewhere it is drawn over the window and answered on a later frame: waiting for it here
    /// would stop the window, and the desktop then offers to end the program.
    fn ask(&mut self, question: Question) {
        #[cfg(windows)]
        {
            let yes = win::confirm(&question.text, APP_NAME, question.kind);
            self.answer(question, yes);
        }
        #[cfg(not(windows))]
        {
            self.question = Some(question);
        }
    }

    fn answer(&mut self, question: Question, yes: bool) {
        match question.about {
            About::Reset if yes => self.run_restore(),
            About::Reset => {}
            About::Risky { id, value } => {
                self.answers.push((id, value, yes));
                self.continue_apply();
            }
        }
    }

    /// The question over the window, if there is one. The default button has the focus, Enter and
    /// Space press the focused one, and Escape is No, as in a message box.
    fn question_ui(&mut self, ctx: &egui::Context) {
        let Some(question) = &self.question else { return };
        let width = (ctx.content_rect().width() - 80.0).clamp(200.0, 380.0);
        let frame = egui::Frame::new()
            .fill(theme::bg())
            .stroke(Stroke::new(1.0, theme::border()))
            .corner_radius(theme::radius(8))
            .inner_margin(Margin::same(16));
        let mut answer = None;
        egui::Modal::new(Id::unique("question")).frame(frame).show(ctx, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            ui.set_width(width);
            theme::wrapped_label(ui, &question.text, theme::base(), theme::text(), width, Margin::ZERO);
            ui.add_space(16.0);
            let (row, _) = ui.allocate_exact_size(vec2(width, 30.0), Sense::hover());
            let no_rect = Rect::from_min_size(pos2(row.max.x - 90.0, row.min.y), vec2(90.0, 30.0));
            let yes_rect = no_rect.translate(vec2(-98.0, 0.0));
            let yes = theme::answer_button(ui, yes_rect, "Yes");
            let no = theme::answer_button(ui, no_rect, "No");
            // Not while the key that brought the question up is still held: its repeats would answer.
            let held = ui.input(|i| i.key_down(egui::Key::Enter) || i.key_down(egui::Key::Space));
            if !yes.has_focus() && !no.has_focus() && !held {
                if question.kind == Prompt::Warning { no.request_focus() } else { yes.request_focus() }
            }
            if yes.clicked() {
                answer = Some(true);
            } else if no.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                answer = Some(false);
            }
        });
        if let Some(yes) = answer
            && let Some(question) = self.question.take()
        {
            self.answer(question, yes);
            ctx.request_repaint();
        }
    }

    fn set_row_status(&mut self, id: &str, status: impl Into<String>, tone: Tone) {
        let Some(s) = self.setting(id).cloned() else { return };
        if let Some(l) = self.labels.get_mut(id) {
            l.text = status.into();
            l.tone = tone;
            l.tip = s.last_error.clone().or_else(|| text::row_tip(&s));
            self.row_results.insert(id.to_string(), Instant::now());
        }
    }

    fn restore_defaults(&mut self) {
        if self.is_preview() || self.applying {
            return;
        }
        self.ask(Question { text: text::RESET_PROMPT.into(), kind: Prompt::Question, about: About::Reset });
    }

    fn run_restore(&mut self) {
        // On a worker for the same reason as Apply: putting the base clock and VDD2 back walks
        // them a step at a time, measuring each, which is seconds of work.
        self.run_on_hardware("Restoring...", |model, tx, log, ctx| {
            let failures = model.restore_all_defaults();
            model.refresh_all();
            let _ = tx.send(Event::RestoreReadback);
            ctx.request_repaint();
            let result = if failures == 0 {
                "Reset to Default: defaults/Auto restored.".to_string()
            } else {
                format!("Reset to Default: {failures} setting(s) failed; see Log.")
            };
            log.append(&result);
            (result, failures > 0)
        });
    }

    // ------------------------------------------------------------------ DIMM linking
    fn rail_source(&self, rail: &str) -> Option<String> {
        self.rail_sources.get(rail).cloned()
    }

    /// What the shared editor of a rail shows and whether it can be edited.
    fn shared_projection(&self, rail: &str) -> SharedProjection {
        let group = self.rail_source(rail).and_then(|id| self.link.as_ref()?.get_group(&self.settings, &id));
        let Some(group) = group else {
            return SharedProjection {
                text: self.shared_drafts.get(rail).cloned().unwrap_or_default(),
                enabled: false,
                tone: Tone::Muted,
                label: Some(("No detected rail".into(), Tone::Muted, None)),
                box_tip: None,
            };
        };
        let display = self.link.as_ref().unwrap().get_display(&group, &self.draft_targets());
        let drafted = self.shared_drafts.contains_key(rail);
        let enabled = display.can_edit;
        let tone = if display.is_mixed && !drafted {
            Tone::Muted
        } else if enabled {
            Tone::Accent
        } else {
            Tone::Muted
        };
        let text = self.shared_drafts.get(rail).cloned().unwrap_or(display.text);
        if !group.can_sync {
            return SharedProjection {
                text,
                enabled,
                tone,
                label: Some(("Sync unavailable - use Split DIMMs".into(), Tone::Warn, group.reason.clone())),
                box_tip: group.reason.clone(),
            };
        }
        // Hide the allowed range/step hint and its layout space; validation still uses
        // the exact same capability intersection and PMIC grids before staging/Apply.
        SharedProjection { text, enabled, tone, label: None, box_tip: Some(text::SHARED_BOX_TIP.into()) }
    }

    /// What the last Apply or staging said of the modules a shared editor writes, a failure first.
    fn shared_result(&self, rail: &str) -> Option<RowLabel> {
        let id = self.rail_source(rail)?;
        let group = self.link.as_ref()?.get_group(&self.settings, &id)?;
        let results: Vec<&RowLabel> =
            group.members.iter().filter(|m| self.row_results.contains_key(&m.id)).filter_map(|m| self.labels.get(&m.id)).collect();
        results.iter().find(|l| l.tone == Tone::Danger).or(results.first()).map(|l| (*l).clone())
    }

    fn stage_shared_memory_draft(&mut self, rail: &str) -> bool {
        if !self.synced() || !self.has_memory_section {
            return true;
        }
        let Some(source) = self.rail_source(rail) else { return false };
        let shown = self.shared_projection(rail).text;
        let staged = self.link.as_ref().unwrap().try_stage(&self.settings, &source, &shown);
        match staged {
            Err(error) => {
                self.shared_drafts.insert(rail.into(), shown);
                self.pending_shared.insert(rail.into());
                self.set_status(error.unwrap_or_else(|| "DIMM targets could not be linked.".into()), true);
                false
            }
            Ok(updates) => {
                for (id, t) in updates {
                    self.pending_memory.remove(&id);
                    self.typed.insert(id.clone());
                    self.drafts.insert(id, t);
                }
                self.shared_drafts.remove(rail);
                self.pending_shared.remove(rail);
                true
            }
        }
    }

    fn stage_memory_draft(&mut self, source: &str) -> bool {
        if !self.synced() || !self.rows.iter().any(|r| r == source) {
            return true;
        }
        let shown = self.drafts.get(source).cloned().unwrap_or_default();
        let staged = self.link.as_ref().unwrap().try_stage(&self.settings, source, &shown);
        match staged {
            Err(error) => {
                self.set_row_status(source, "invalid Sync target", Tone::Danger);
                self.set_status(error.unwrap_or_else(|| "DIMM targets could not be linked.".into()), true);
                false
            }
            Ok(updates) => {
                for (id, t) in updates {
                    if self.rows.contains(&id) {
                        self.typed.insert(id.clone());
                        self.drafts.insert(id.clone(), t);
                    }
                    self.pending_memory.remove(&id);
                    self.set_row_status(&id, "staged", Tone::Text);
                }
                true
            }
        }
    }

    fn prepare_memory_for_apply(&mut self) -> Result<(), Option<String>> {
        if !self.synced() {
            return Ok(());
        }
        let mut pending: Vec<String> = self.pending_shared.iter().cloned().collect();
        pending.sort_by_key(|r| RAILS.iter().position(|x| x == r));
        for rail in pending {
            if !self.stage_shared_memory_draft(&rail) {
                return Err(Some(self.status.0.clone()));
            }
        }
        // Enter can request Apply while the edited textbox still has focus.
        if let Some(BoxKey::Row(id)) = self.focused.clone() {
            if self.pending_memory.contains(&id) && !self.stage_memory_draft(&id) {
                return Err(Some(self.status.0.clone()));
            }
        }
        let targets = self.draft_targets();
        self.link.as_ref().unwrap().validate_for_apply(&self.settings, &targets, &self.typed)
    }

    // ------------------------------------------------------------------ dialogs
    fn open_per_core(&mut self) {
        if self.is_preview() {
            return;
        }
        // A dialog that is a window of its own goes over the centre of the main window, in screen
        // coordinates. Where the backend draws it inside the main window instead (Wayland, which
        // gives a program no screen positions), centre it in the main window's own area.
        let parent = if self.ctx.embed_viewports() {
            Some(self.ctx.content_rect())
        } else {
            self.ctx.input(|i| i.viewport().outer_rect)
        };
        let centre = |size: Vec2| parent.map(|r| (r.center() - size / 2.0).max(r.min));
        if self.model.is_amd() {
            let mut d = CurveOptimizerDialog::new(self.model.clone());
            d.position = centre(d.size());
            self.curve = Some(d);
            return;
        }
        if let Some(intel) = self.model.intel() {
            let mut d = PerCoreDialog::new(self.model.clone(), intel);
            d.position = centre(d.size());
            self.per_core = Some(d);
        }
    }

    fn toggle_log(&mut self) {
        if self.log_window.open {
            // The .NET log was an owned window, always above the main one, so "Log" only ever
            // hid it. This one is a separate top-level window: if it overlaps the main window,
            // clicking here just raised the main window over it, so bring it forward instead.
            let log_id = egui::ViewportId::from_hash_of(log_window::VIEWPORT);
            let log_rect = self.ctx.input_for(log_id, |i| i.viewport().outer_rect);
            let main_rect = self.ctx.input(|i| i.viewport().outer_rect);
            if let (Some(l), Some(m)) = (log_rect, main_rect)
                && l.intersects(m)
            {
                self.ctx.send_viewport_cmd_to(log_id, ViewportCommand::Focus);
            } else {
                self.log_window.open = false;
            }
        } else {
            let outer = self.ctx.input(|i| i.viewport().outer_rect);
            self.log_window.position = outer.map(|r| pos2(r.max.x + 6.0, r.min.y));
            self.log_window.open = true;
        }
    }

    fn open_settings(&mut self) {
        let outer = self.ctx.input(|i| i.viewport().outer_rect);
        self.settings_window.open_or_focus(&self.ctx, outer);
        self.window_style_dirty = true;
    }

    fn apply_prefs(&mut self, ctx: &egui::Context, schedule_save: bool) {
        let dark = self.prefs.theme.is_dark(self.prefs.theme == ThemeMode::System && win::system_dark());
        if !self.applied_font.eq_ignore_ascii_case(&self.prefs.font_family) {
            theme::install_fonts_for(ctx, &self.prefs.font_family);
            self.applied_font = self.prefs.font_family.clone();
        }
        theme::apply_prefs(ctx, &self.prefs, dark);
        if (ctx.zoom_factor() - self.prefs.ui_scale).abs() > 0.001 {
            // The window keeps its size in pixels, which would cut a larger layout off. Dragging the
            // slider makes many of these changes: the size to keep is the one before the first.
            let size = match self.rescaled {
                Some((_, at, size)) if at.elapsed() < Duration::from_secs(1) => Some(size),
                _ => window_size(ctx),
            };
            ctx.set_zoom_factor(self.prefs.ui_scale);
            self.rescaled = size.map(|size| (Some(ctx.cumulative_pass_nr()), Instant::now(), size));
        }
        if self.applied_on_top != self.prefs.always_on_top {
            self.applied_on_top = self.prefs.always_on_top;
            let level = if self.prefs.always_on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal };
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(level));
        }
        if self.applied_dark != dark || (self.applied_opacity - self.prefs.opacity).abs() > 0.001 {
            self.applied_dark = dark;
            self.applied_opacity = self.prefs.opacity;
            self.window_style_dirty = true;
        }
        if schedule_save && !self.is_preview() {
            self.save_due = Some(Instant::now() + Duration::from_millis(400));
        }
        ctx.request_repaint();
    }

    /// Notes where the window is once it has been fitted to its rows, and saves it with the
    /// preferences shortly after it stops moving.
    fn remember_position(&mut self, ctx: &egui::Context) {
        if self.is_preview() || self.minimized || self.fit_pending > 0 || !self.prefs.remember_position {
            return;
        }
        let (outer, maximized, ppp) = ctx.input(|i| (i.viewport().outer_rect, i.viewport().maximized, i.pixels_per_point()));
        let saved = self.prefs.window_position.is_some();
        if (outer == self.last_outer && saved) || maximized == Some(true) {
            return;
        }
        self.last_outer = outer;
        if let Some(rect) = outer {
            let at = ((rect.min.x * ppp).round() as i32, (rect.min.y * ppp).round() as i32);
            if self.prefs.window_position != Some(at) {
                self.prefs.window_position = Some(at);
                self.save_due = Some(Instant::now() + Duration::from_millis(400));
            }
        }
    }

    fn flush_prefs_save(&mut self) {
        if self.is_preview() || self.save_due.is_none() {
            return;
        }
        self.save_due = None;
        if let Err(e) = self.prefs.save() {
            self.append_log(&format!("Settings could not be saved: {e}"));
        }
    }

    // ------------------------------------------------------------------ drawing
    fn window_ui(&mut self, ui: &mut Ui) {
        let full = ui.max_rect();
        ui.painter().rect_filled(full, CornerRadius::ZERO, theme::bg());
        let inner = full.shrink(1.0);

        let title_rect = Rect::from_min_size(inner.min, vec2(inner.width(), TITLE_HEIGHT));
        self.title_bar_ui(ui, title_rect);

        let footer_rect = Rect::from_min_max(pos2(inner.min.x, inner.max.y - FOOTER_HEIGHT), inner.max);
        let body_rect = Rect::from_min_max(pos2(inner.min.x + 10.0, title_rect.max.y + 2.0), pos2(inner.max.x - 10.0, footer_rect.min.y - 6.0));
        ui.scope_builder(UiBuilder::new().max_rect(body_rect).layout(egui::Layout::top_down(Align::Min)), |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            self.body_ui(ui);
        });
        self.footer_ui(ui, footer_rect);

        // The 1 px window outline the borderless form drew in OnPaint.
        ui.painter().rect_stroke(full, CornerRadius::ZERO, Stroke::new(1.0, theme::border()), StrokeKind::Inside);
    }

    fn title_bar_ui(&mut self, ui: &mut Ui, rect: Rect) {
        let drag = ui.interact(rect, Id::unique("title-drag"), Sense::click_and_drag());
        if drag.drag_started() {
            ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag);
        }
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::ZERO, theme::title_bar());
        let mut x = rect.min.x + 8.0;
        if let Some(mark) = &self.mark {
            let r = Rect::from_min_size(pos2(x, rect.min.y + 3.0), vec2(24.0, 24.0));
            painter.image(mark.id(), r, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            x += 30.0;
        }
        theme::paint_text(
            ui,
            pos2(x, rect.min.y + 7.0),
            Align2::LEFT_TOP,
            &format!("{APP_NAME} {APP_VERSION}"),
            theme::bold(),
            theme::text(),
            None,
        );

        let close_rect = Rect::from_min_size(pos2(rect.max.x - 44.0, rect.min.y), vec2(44.0, TITLE_HEIGHT));
        let min_rect = close_rect.translate(vec2(-44.0, 0.0));
        let settings_rect = Rect::from_min_size(pos2(min_rect.min.x - 36.0, rect.min.y), vec2(36.0, TITLE_HEIGHT));
        self.caption_rect = Some(settings_rect.union(close_rect));
        if theme::title_button(ui, close_rect, Caption::Close).clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Close);
        }
        if theme::title_button(ui, min_rect, Caption::Minimise).clicked() {
            ui.ctx().send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if theme::title_button(ui, settings_rect, Caption::Settings).on_hover_text(text::SETTINGS_TIP).clicked() {
            self.open_settings();
        }
    }

    fn body_ui(&mut self, ui: &mut Ui) {
        let width = ui.available_width();
        self.header_ui(ui, width);
        if self.prefs.show_cpu_telemetry {
            self.cpu_telemetry_ui(ui, width);
        }

        // Manual per-core controls remain; automatic ratio stepping has been removed.
        ui.add_space(4.0);
        let (row, _) = ui.allocate_exact_size(vec2(width, 36.0), Sense::hover());
        let button_rect = Rect::from_min_size(row.min, vec2(width, 30.0));
        let label = self.per_core_text.clone();
        if theme::button_at(ui, button_rect, &label, false, self.per_core_enabled, theme::bold()).clicked() {
            self.open_per_core();
        }
        ui.add_space(4.0);

        // Only the setting rows scroll; header, actions and footer remain reachable on smaller displays.
        let apply_height = 36.0;
        let rows_height = (ui.available_height() - apply_height).max(40.0);
        let output = egui::ScrollArea::vertical()
            .id_salt("rows")
            .auto_shrink([false, false])
            .max_height(rows_height)
            .min_scrolled_height(rows_height)
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.set_width(ui.available_width());
                self.rows_ui(ui);
            });
        let content_height = output.content_size.y;
        let viewport_height = output.inner_rect.height();

        // Apply / reset. Refresh-from-hardware remains automatic for live read-only rows.
        ui.add_space(4.0);
        let (row, _) = ui.allocate_exact_size(vec2(width, 32.0), Sense::hover());
        let half = (width / 2.0).floor();
        let apply_rect = Rect::from_min_size(row.min, vec2(half - 6.0, 32.0));
        let reset_rect = Rect::from_min_max(pos2(row.min.x + half, row.min.y), row.max);
        let apply_label = if self.controls_enabled || self.is_preview() { "Apply" } else { "Working..." };
        if theme::button_at(ui, apply_rect, apply_label, true, self.apply_enabled, theme::bold()).clicked() {
            self.apply_all();
        }
        if theme::button_at(ui, reset_rect, "Reset to Default", false, self.reset_enabled, theme::base())
            .on_hover_text(text::RESET_TIP)
            .clicked()
        {
            self.restore_defaults();
        }

        // Use natural content height within the work area; overflow stays in the settings viewport.
        if self.fit_pending > 0 && self.phase == Phase::Ready {
            self.fit_pending -= 1;
            if self.fit_pending == 0 {
                self.fit_to_content(content_height, viewport_height);
            }
        }
    }

    /// The work area (taskbar excluded) of the monitor the window is on, in points, as
    /// `Screen.FromControl(this).WorkingArea`; the whole monitor where only its size is known.
    fn work_area(&self) -> Option<Rect> {
        let (outer, monitor, ppp) =
            self.ctx.input(|i| (i.viewport().outer_rect, i.viewport().monitor_size, i.pixels_per_point()));
        outer
            .and_then(|o| win::work_area_at((o.center().x * ppp) as i32, (o.center().y * ppp) as i32))
            .map(|(l, t, r, b)| Rect::from_min_max(pos2(l as f32 / ppp, t as f32 / ppp), pos2(r as f32 / ppp, b as f32 / ppp)))
            .or_else(|| monitor.map(|m| Rect::from_min_size(pos2(0.0, 0.0), m)))
    }

    fn fit_to_content(&mut self, content_height: f32, viewport_height: f32) {
        let Some(size) = window_size(&self.ctx) else { return };
        self.resize_window(vec2(size.x, size.y - viewport_height + content_height + 2.0));
    }

    /// Sizes the window, in points, no taller than its monitor leaves room for, and moves it up if it
    /// would then hang over the bottom edge.
    fn resize_window(&self, size: Vec2) {
        let work = self.work_area();
        let mut height = size.y;
        if let Some(w) = work {
            height = height.min(w.height() - 40.0);
        }
        let height = height.max(400.0).round();
        self.ctx.send_viewport_cmd(ViewportCommand::InnerSize(vec2(size.x, height)));
        let (inner, outer) = self.ctx.input(|i| (i.viewport().inner_rect, i.viewport().outer_rect));
        if let (Some(inner), Some(outer), Some(w)) = (inner, outer, work) {
            // Outer height after the resize: the frame around the inner area stays the same.
            let outer_height = height + (outer.height() - inner.height()).max(0.0);
            if outer.min.y + outer_height > w.max.y {
                let top = (w.max.y - outer_height - 10.0).max(w.min.y);
                self.ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos2(outer.min.x, top)));
            }
        }
    }

    /// Gives the window its size back in points after a scale change, once egui works in the new
    /// scale: it takes that up on the next pass, and would convert a size sent before then with the
    /// old one.
    fn finish_rescale(&mut self, ctx: &egui::Context) {
        let Some((Some(pass), at, size)) = self.rescaled else { return };
        if pass == ctx.cumulative_pass_nr() {
            ctx.request_repaint();
            return;
        }
        self.rescaled = Some((None, at, size));
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(super::MIN_SIZE));
        if ctx.input(|i| i.viewport().maximized) != Some(true) {
            self.resize_window(size);
        }
    }

    fn header_ui(&mut self, ui: &mut Ui, width: f32) {
        let wrap = (width - 60.0).max(100.0);
        let top = ui.cursor().min;
        // Log button top right.
        let log_rect = Rect::from_min_size(pos2(top.x + width - 64.0, top.y + 2.0), vec2(64.0, 24.0));
        let cpu = self.header.cpu.clone();
        // Header lines are `Label: value`; the values are drawn in the accent red.
        let galley = theme::key_value_galley(ui, &cpu, theme::bold(), theme::text(), theme::accent(), wrap);
        let h = galley.size().y;
        ui.painter().galley(top, galley, theme::text());
        ui.allocate_exact_size(vec2(width - 70.0, h.max(14.0)), Sense::hover());
        if theme::button_at(ui, log_rect, "Log", false, true, theme::base()).clicked() {
            self.toggle_log();
        }
        let mut lines: Vec<String> = vec![self.header.cores.clone(), self.header.microcode.clone(), self.header.board.clone()];
        if let Some(a) = &self.header.agesa {
            lines.push(a.clone());
        }
        lines.push(self.header.bios.clone());
        // No live readout line: it was removed from the header on request.
        for line in lines {
            ui.add_space(1.0);
            theme::key_value_label(ui, &line, theme::base(), theme::text(), theme::accent(), wrap);
        }
        if let Some(w) = self.header.warn.clone() {
            ui.add_space(4.0);
            theme::wrapped_label(ui, &w, theme::base(), theme::warn(), wrap.max(width - 20.0).min(width), Margin::ZERO);
        }
        ui.add_space(2.0);
    }

    fn cpu_telemetry_ui(&self, ui: &mut Ui, width: f32) {
        ui.add_space(4.0);
        let bar_h = theme::row_height(24.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, bar_h), Sense::hover());
        let r = theme::radius(6);
        let painter = ui.painter();
        painter.rect_filled(rect, r, theme::panel());
        painter.rect_stroke(rect, r, Stroke::new(1.0, theme::border()), StrokeKind::Inside);

        let x1 = (width / 3.0).floor();
        let x2 = (width * 2.0 / 3.0).floor();
        let temp_text = format!("CPU Temp: {}", text::format_cpu_temp(self.live_temp_c));
        let power_text = format!("CPU Power: {}", text::format_cpu_power(self.live_power_w));
        let vcore_text = text::cpu_vcore_line(self.live_vcore_v, self.live_vcore_is_vid);

        let temp_galley = theme::key_value_galley(ui, &temp_text, theme::base(), theme::text(), theme::accent(), (x1 - 12.0).max(40.0));
        let power_galley = theme::key_value_galley(
            ui,
            &power_text,
            theme::base(),
            theme::text(),
            theme::accent(),
            (x2 - x1 - 12.0).max(40.0),
        );
        let vcore_galley = theme::key_value_galley(
            ui,
            &vcore_text,
            theme::base(),
            theme::text(),
            theme::accent(),
            (width - x2 - 12.0).max(40.0),
        );

        painter.galley(pos2(rect.min.x + 8.0, rect.center().y - temp_galley.size().y / 2.0), temp_galley, theme::text());
        painter.line_segment(
            [pos2(rect.min.x + x1, rect.min.y + 4.0), pos2(rect.min.x + x1, rect.max.y - 4.0)],
            Stroke::new(1.0, theme::border()),
        );
        painter.galley(pos2(rect.min.x + x1 + 8.0, rect.center().y - power_galley.size().y / 2.0), power_galley, theme::text());
        painter.line_segment(
            [pos2(rect.min.x + x2, rect.min.y + 4.0), pos2(rect.min.x + x2, rect.max.y - 4.0)],
            Stroke::new(1.0, theme::border()),
        );
        painter.galley(pos2(rect.min.x + x2 + 8.0, rect.center().y - vcore_galley.size().y / 2.0), vcore_galley, theme::text());
    }

    fn rows_ui(&mut self, ui: &mut Ui) {
        ui.add_space(2.0);
        let sections: Vec<(SettingGroup, Vec<String>)> = self.sections.iter().map(|s| (s.group, s.ids.clone())).collect();
        let synced = self.synced();
        for (group, ids) in sections {
            theme::section_frame().show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                ui.set_width(ui.available_width());
                theme::paint_text(ui, ui.cursor().min, Align2::LEFT_TOP, &text::section_title(group), theme::bold(), theme::text(), None);
                ui.allocate_exact_size(vec2(ui.available_width(), 16.0), Sense::hover());
                theme::rule(ui);
                if group == SettingGroup::Memory {
                    self.memory_link_ui(ui);
                }
                if group == SettingGroup::Power && self.pawnio_missing {
                    pawnio_note_ui(ui);
                }
                let mut row_idx = 0usize;
                for id in &ids {
                    if synced && self.dimm_rows.contains(id) {
                        continue;
                    }
                    self.row_ui(ui, id, row_idx % 2 == 1);
                    row_idx += 1;
                }
            });
            ui.add_space(6.0);
        }
    }

    fn row_ui(&mut self, ui: &mut Ui, id: &str, shaded: bool) {
        let Some(s) = self.setting(id).cloned() else { return };
        let unavailable_core = s.id == "core_v" && !s.available;
        let disabled = s.is_disabled();
        let width = ui.available_width();
        let name = self.display_names.get(id).cloned().unwrap_or_else(|| text::display_name(&s));
        let name_color = if disabled { theme::disabled_text() } else { theme::text() };
        let name_galley = ui.painter().layout(name, theme::base(), name_color, 175.0);
        let base_h = theme::row_height(26.0);
        let height = (name_galley.size().y + 7.0).max(base_h);
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        if shaded && theme::row_shading() {
            ui.painter().rect_filled(rect, CornerRadius::ZERO, theme::shading());
        }
        let x = rect.min.x;

        // name
        let name_rect = Rect::from_min_size(rect.min, vec2(180.0, height));
        let name_y = rect.center().y - name_galley.size().y / 2.0;
        ui.painter().galley(pos2(x + 6.0, name_y), name_galley, name_color);
        let tip = self.row_tips.get(id).cloned();
        let name_resp = ui.interact(name_rect, Id::unique(("row-name", id)), Sense::hover());
        if let Some(t) = &tip {
            name_resp.on_hover_text(t.as_str());
        }

        // box
        let box_h = (height - 2.0).clamp(20.0, 34.0);
        let box_rect = Rect::from_min_size(pos2(x + 180.0, rect.center().y - box_h / 2.0), vec2(76.0, box_h));
        let enabled = s.available && !s.read_only() && !disabled;
        let color = if disabled {
            theme::disabled_text()
        } else if enabled {
            theme::accent()
        } else {
            theme::muted()
        };
        let fill = if disabled { theme::disabled_fill() } else { theme::panel_alt() };
        let box_id = Id::unique(("row-box", id));
        self.box_ids.insert(box_id);
        let mut shown = self.drafts.get(id).cloned().unwrap_or_default();
        let before = shown.clone();
        let response = theme::value_box_filled(ui, box_rect, box_id, &mut shown, enabled, self.is_preview(), color, fill);
        let changed = shown != before;
        if changed {
            self.drafts.insert(id.to_string(), shown);
            self.typed.insert(id.to_string());
        }
        if response.has_focus() {
            self.focused_now = Some(BoxKey::Row(id.to_string()));
        }
        let lost = response.lost_focus();
        if let Some(t) = &tip {
            response.on_hover_text(t.as_str());
        }
        if self.dimm_rows.contains(id) {
            if changed && !self.applying && self.synced() {
                self.pending_memory.insert(id.to_string());
            }
            if lost && !self.applying && self.synced() && self.pending_memory.contains(id) {
                self.stage_memory_draft(id);
            }
        }

        // unit
        theme::paint_text(ui, pos2(x + 180.0 + 84.0 + 4.0, rect.center().y), Align2::LEFT_CENTER, &s.unit, theme::base(), name_color, None);

        // range / live / result
        let range_rect = Rect::from_min_max(pos2(x + 180.0 + 84.0 + 40.0 + 8.0, rect.min.y), pos2(rect.max.x - 8.0, rect.max.y));
        if range_rect.width() > 4.0 {
            if let Some(label) = self.labels.get(id).cloned() {
                theme::paint_truncated(ui, range_rect, true, &label.text, theme::base(), label.tone.color());
                let resp = ui.interact(range_rect, Id::unique(("row-range", id)), Sense::hover());
                if let Some(t) = label.tip.as_ref().or(tip.as_ref()) {
                    resp.on_hover_text(t.as_str());
                }
            }
        }

        if unavailable_core {
            let reason = theme::wrapped_label(
                ui,
                "Core voltage unavailable - see Log",
                theme::base(),
                theme::warn(),
                420.0,
                Margin { left: 6, right: 6, top: 0, bottom: 4 },
            );
            if let Some(d) = &self.core_detail {
                reason.on_hover_text(d.as_str());
            }
        }
        if self.scroll_pending > 0 {
            let target_last = self
                .preview
                .as_ref()
                .is_some_and(|_| !self.synced() && self.settings.last().is_some_and(|l| l.id == id));
            if target_last {
                ui.scroll_to_rect(rect, Some(Align::BOTTOM));
            }
        }
    }

    fn memory_link_ui(&mut self, ui: &mut Ui) {
        let synced = self.synced();
        let enabled = self.controls_enabled;
        ui.add_space(2.0);
        let mut set_synced: Option<bool> = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            ui.add_space(6.0);
            if theme::radio(ui, "Split DIMMs", !synced, enabled).clicked() {
                set_synced = Some(false);
            }
            ui.add_space(18.0);
            if theme::radio(ui, "Sync DIMMs", synced, enabled).clicked() {
                set_synced = Some(true);
            }
        });
        if let Some(on) = set_synced {
            // Changing mode only changes the projection; drafts and pending shared text survive.
            if let Some(link) = self.link.as_mut() {
                link.set_synced(on);
            }
        }
        ui.add_space(2.0);
        theme::wrapped_label(ui, text::MEMORY_HINT, theme::base(), theme::text(), 420.0, Margin { left: 6, right: 0, top: 0, bottom: 3 });
        if !self.synced() {
            return;
        }
        for (i, rail) in RAILS.iter().enumerate() {
            self.shared_row_ui(ui, rail, i % 2 == 1);
        }
    }

    fn shared_row_ui(&mut self, ui: &mut Ui, rail: &str, shaded: bool) {
        let projection = self.shared_projection(rail);
        let width = ui.available_width();
        let height = theme::row_height(26.0);
        let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
        if shaded && theme::row_shading() {
            ui.painter().rect_filled(rect, CornerRadius::ZERO, theme::shading());
        }
        let x = rect.min.x;
        theme::paint_text(ui, pos2(x + 6.0, rect.center().y), Align2::LEFT_CENTER, rail, theme::base(), theme::text(), None);
        let box_h = (height - 2.0).clamp(20.0, 34.0);
        let box_rect = Rect::from_min_size(pos2(x + 180.0, rect.center().y - box_h / 2.0), vec2(76.0, box_h));
        let box_id = Id::unique(("shared-box", rail));
        self.box_ids.insert(box_id);
        let mut shown = match self.typed_while_applying.get(rail) {
            Some(t) if self.applying => t.clone(),
            _ => projection.text.clone(),
        };
        let response = theme::value_box(ui, box_rect, box_id, &mut shown, projection.enabled, self.is_preview(), projection.tone.color());
        if self.applying && shown != projection.text {
            self.typed_while_applying.insert(rail.into(), shown.clone());
        }
        if shown != projection.text && !self.applying && response.has_focus() {
            self.shared_drafts.insert(rail.into(), shown);
            self.pending_shared.insert(rail.into());
        }
        if response.has_focus() {
            self.focused_now = Some(BoxKey::Shared(rail.into()));
        }
        let lost = response.lost_focus();
        if let Some(t) = &projection.box_tip {
            response.on_hover_text(t.as_str());
        }
        theme::paint_text(ui, pos2(x + 180.0 + 84.0 + 4.0, rect.min.y + 5.0), Align2::LEFT_TOP, "V", theme::base(), theme::text(), None);
        if let Some(result) = self.shared_result(rail) {
            let result_rect = Rect::from_min_max(pos2(x + 180.0 + 84.0 + 40.0 + 8.0, rect.min.y), pos2(rect.max.x - 8.0, rect.max.y));
            theme::paint_truncated(ui, result_rect, true, &result.text, theme::base(), result.tone.color());
            if let Some(tip) = &result.tip {
                ui.interact(result_rect, Id::unique(("shared-result", rail)), Sense::hover()).on_hover_text(tip.as_str());
            }
        }
        if let Some((label, tone, tip)) = &projection.label {
            let r = theme::wrapped_label(ui, label, theme::base(), tone.color(), 420.0, Margin { left: 6, right: 0, top: 0, bottom: 2 });
            if let Some(t) = tip {
                r.on_hover_text(t.as_str());
            }
        }
        if lost && !self.applying && self.synced() && self.pending_shared.contains(rail) {
            self.stage_shared_memory_draft(rail);
        }
        if self.scroll_pending > 0 && rail == "VPP" && self.preview.is_some() {
            ui.scroll_to_rect(rect, Some(Align::BOTTOM));
        }
    }

    fn footer_ui(&mut self, ui: &mut Ui, rect: Rect) {
        let inner = rect.shrink2(vec2(10.0, 0.0));
        // Roch Viewer's footer handle: brand red, bold, no underline, and colour is the whole
        // affordance - there is no button edge, so it lifts a shade under the pointer.
        let parts: [(&str, Option<&str>); 5] = [
            ("YouTube", Some(text::YOUTUBE_URL)),
            (" | ", None),
            ("X", Some(text::AUTHOR_URL)),
            (" | ", None),
            ("Discord", Some(text::DISCORD_URL)),
        ];
        let font = theme::bold();
        let y = inner.min.y + 5.0;
        let mut x = inner.min.x;
        let total = Rect::from_min_size(pos2(x, y), vec2(150.0, 16.0));
        let hovered_any = ui.rect_contains_pointer(total);
        let mut link_rects = Vec::new();
        if self.prefs.show_footer_links {
            for (part, url) in parts {
                let color = match url {
                    Some(_) => {
                        if hovered_any { theme::brand_hover() } else { theme::brand() }
                    }
                    None => theme::text(),
                };
                let r = theme::paint_text(ui, pos2(x, y), Align2::LEFT_TOP, part, font.clone(), color, None);
                if let Some(u) = url {
                    link_rects.push((r, u));
                }
                x = r.max.x;
            }
        }
        for (r, url) in link_rects {
            let resp = ui.interact(r, Id::unique(("footer-link", url)), Sense::click());
            if self.is_preview() {
                continue;
            }
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
            if resp.clicked() {
                win::open_url(url);
            }
        }
        let status_rect = Rect::from_min_max(pos2(x + 6.0, inner.min.y), inner.max);
        let (status, error) = self.status.clone();
        if status_rect.width() > 4.0 {
            theme::paint_truncated(ui, status_rect, true, &status, theme::base(), if error { theme::danger() } else { theme::text() });
            if !status.is_empty() {
                ui.interact(status_rect, Id::unique("status"), Sense::hover()).on_hover_text(status);
            }
        }
    }

    /// Borderless window: resize from the 6 px edges (WM_NCHITTEST in .NET).
    fn resize_edges(&self, ctx: &egui::Context) {
        let (maximized, rect, pointer, pressed) = ctx.input(|i| {
            (
                i.viewport().maximized.unwrap_or(false),
                i.viewport_rect(),
                i.pointer.hover_pos(),
                i.pointer.primary_pressed(),
            )
        });
        if maximized {
            return;
        }
        let Some(p) = pointer else { return };
        if self.caption_rect.is_some_and(|c| c.contains(p)) {
            return;
        }
        let (l, r) = (p.x < rect.min.x + RESIZE_BORDER, p.x >= rect.max.x - RESIZE_BORDER);
        let (t, b) = (p.y < rect.min.y + RESIZE_BORDER, p.y >= rect.max.y - RESIZE_BORDER);
        let dir = match (t, b, l, r) {
            (true, _, true, _) => Some((ResizeDirection::NorthWest, CursorIcon::ResizeNorthWest)),
            (true, _, _, true) => Some((ResizeDirection::NorthEast, CursorIcon::ResizeNorthEast)),
            (_, true, true, _) => Some((ResizeDirection::SouthWest, CursorIcon::ResizeSouthWest)),
            (_, true, _, true) => Some((ResizeDirection::SouthEast, CursorIcon::ResizeSouthEast)),
            (_, _, true, _) => Some((ResizeDirection::West, CursorIcon::ResizeWest)),
            (_, _, _, true) => Some((ResizeDirection::East, CursorIcon::ResizeEast)),
            (true, _, _, _) => Some((ResizeDirection::North, CursorIcon::ResizeNorth)),
            (_, true, _, _) => Some((ResizeDirection::South, CursorIcon::ResizeSouth)),
            _ => None,
        };
        if let Some((direction, cursor)) = dir {
            ctx.set_cursor_icon(cursor);
            if pressed {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(direction));
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let mut closed = false;
        if let Some(d) = self.per_core.as_mut() {
            if !d.show(ctx, &self.icon) {
                closed = true;
                self.per_core = None;
            }
        }
        if let Some(d) = self.curve.as_mut() {
            if !d.show(ctx, &self.icon) {
                closed = true;
                self.curve = None;
            }
        }
        if closed {
            self.refresh_rows();
        }
    }

    /// While a dialog is open the main window takes no input, as with `ShowDialog`.
    fn block_main_input(&self, ctx: &egui::Context) {
        let target = if self.per_core.is_some() {
            Some(super::per_core::VIEWPORT)
        } else if self.curve.is_some() {
            Some(super::curve_optimizer::VIEWPORT)
        } else {
            None
        };
        let Some(viewport) = target else { return };
        let rect = ctx.content_rect();
        egui::Area::new(Id::unique("modal-block")).order(egui::Order::Foreground).fixed_pos(rect.min).show(ctx, |ui| {
            let r = ui.allocate_rect(rect, Sense::click_and_drag());
            if r.clicked() || r.drag_started() {
                ctx.send_viewport_cmd_to(egui::ViewportId::from_hash_of(viewport), ViewportCommand::Focus);
            }
        });
    }
}

/// The size of the window's own area in points. Wayland tells a program that and nothing about where
/// the window is, so there is no rectangle for it there.
fn window_size(ctx: &egui::Context) -> Option<Vec2> {
    ctx.input(|i| i.viewport().inner_rect.or(i.raw.screen_rect)).map(|r| r.size())
}

struct SharedProjection {
    text: String,
    enabled: bool,
    tone: Tone,
    label: Option<(String, Tone, Option<String>)>,
    box_tip: Option<String>,
}

/// Without PawnIO the SMU power table cannot be read, so the AMD limit rows start as Auto.
fn pawnio_note_ui(ui: &mut Ui) {
    let note = text::pawnio_note();
    let at = note.find(text::PAWNIO_SITE).unwrap_or(note.len());
    let (before, rest) = note.split_at(at);
    let after = &rest[text::PAWNIO_SITE.len().min(rest.len())..];
    egui::Frame::new().inner_margin(Margin { left: 6, right: 6, top: 2, bottom: 6 }).show(ui, |ui| {
        ui.set_max_width(440.0f32.min(ui.available_width()));
        ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        ui.label(egui::RichText::new(before).font(theme::base()).color(theme::warn()));
        let link = ui
            .add(egui::Label::new(egui::RichText::new(text::PAWNIO_SITE).font(theme::base()).color(theme::accent())).sense(Sense::click()))
            .on_hover_cursor(CursorIcon::PointingHand);
        if link.clicked() {
            win::open_url(text::PAWNIO_URL);
        }
        ui.label(egui::RichText::new(after).font(theme::base()).color(theme::warn()));
        });
    });
}

impl eframe::App for MainWindow {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        match self.phase {
            Phase::Starting if self.is_preview() => self.on_preview_load(),
            Phase::Starting => self.on_load_begin(),
            _ => {}
        }
        self.drain_events();

        // Follow OS dark/light mode when ThemeMode::System is active.
        if self.prefs.theme == ThemeMode::System && self.last_system_check.elapsed() >= Duration::from_secs(2) {
            self.last_system_check = Instant::now();
            let sys_dark = win::system_dark();
            if sys_dark != self.applied_dark {
                self.apply_prefs(&ctx, false);
            }
        }

        // Ctrl+, opens Settings, matching Roch GPU.
        if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Comma)) {
            self.open_settings();
        }

        // Disposing the driver mid-apply could leave the base clock on an intermediate value with
        // nothing left to put it back. Defer the close until HardwareDone arrives.
        let closing = ctx.input(|i| i.viewport().close_requested());
        if closing && self.applying {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.close_when_done = true;
            self.set_status("Still applying - closing once it finishes.", false);
        } else if closing {
            self.flush_prefs_save();
        }

        let now_minimized = ctx.input(|i| i.viewport().minimized) == Some(true);
        if now_minimized != self.minimized {
            self.minimized = now_minimized;
            if now_minimized {
                win::trim_working_set();
            } else if self.phase == Phase::Ready && !self.access_lost {
                self.last_live_tick = Some(Instant::now());
                self.last_tick = Some(Instant::now());
                self.live_tick();
                self.slow_tick();
            }
        }
        if !self.startup_trimmed
            && self.phase == Phase::Ready
            && self.fit_pending == 0
            && self.ready_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(3))
        {
            self.startup_trimmed = true;
            win::trim_working_set();
        }

        self.finish_rescale(&ctx);
        self.remember_position(&ctx);
        let live_refresh = Duration::from_millis(self.prefs.refresh_ms as u64);
        let mut next_wake: Option<Duration> = None;
        if let Some(due) = self.save_due {
            let now = Instant::now();
            if now >= due {
                self.flush_prefs_save();
            } else {
                next_wake = Some(due - now);
            }
        }
        if !self.minimized {
            if self.prefs.show_cpu_telemetry
                && let Some(at) = self.last_live_tick
            {
                let elapsed = at.elapsed();
                let rem = if elapsed >= live_refresh {
                    self.last_live_tick = Some(Instant::now());
                    self.live_tick();
                    live_refresh
                } else {
                    live_refresh - elapsed
                };
                next_wake = Some(next_wake.map_or(rem, |w| w.min(rem)));
            }
            if let Some(at) = self.last_tick {
                let elapsed = at.elapsed();
                let rem = if elapsed >= SLOW_REFRESH {
                    self.last_tick = Some(Instant::now());
                    self.slow_tick();
                    SLOW_REFRESH
                } else {
                    SLOW_REFRESH - elapsed
                };
                next_wake = Some(next_wake.map_or(rem, |w| w.min(rem)));
            }
        }
        if let Some(wait) = next_wake {
            ctx.request_repaint_after(wait);
        }
        if self.phase == Phase::Initializing {
            ctx.set_cursor_icon(CursorIcon::Wait);
        }

        self.focused_now = None;
        self.box_ids.clear();
        self.window_ui(ui);
        self.focused = self.focused_now.clone();
        if self.scroll_pending > 0 && self.fit_pending == 0 {
            self.scroll_pending -= 1;
            ctx.request_repaint();
        }
        if self.fit_pending > 0 {
            ctx.request_repaint();
        }

        let dialog_open = self.per_core.is_some() || self.curve.is_some();
        if !self.is_preview() && !dialog_open && self.question.is_none() && self.phase == Phase::Ready {
            let enter = ctx.input(|i| i.key_pressed(egui::Key::Enter));
            let focus = ctx.memory(|m| m.focused());
            if enter && focus.is_none_or(|f| self.box_ids.contains(&f)) {
                self.apply_all();
            }
        }

        let on_top = self.prefs.always_on_top;
        if self.settings_window.show(&ctx, &mut self.prefs, &self.icon, on_top) {
            self.apply_prefs(&ctx, true);
        }
        self.log_window.show(&ctx, &self.log, &self.icon);
        self.dialogs(&ctx);
        self.block_main_input(&ctx);
        self.question_ui(&ctx);
        let children_mask = (u8::from(self.settings_window.open))
            | (u8::from(self.log_window.open) << 1)
            | (u8::from(self.per_core.is_some()) << 2)
            | (u8::from(self.curve.is_some()) << 3);
        if children_mask != self.last_children_mask {
            self.last_children_mask = children_mask;
            // New child HWNDs appear across the first 1-2 frames after opening.
            self.window_style_settle = 3;
        }
        if self.window_style_dirty || self.window_style_settle > 0 {
            win::apply_process_window_style(self.prefs.opacity, self.applied_dark);
            self.window_style_dirty = false;
            self.window_style_settle = self.window_style_settle.saturating_sub(1);
        }
        if !dialog_open {
            self.resize_edges(&ctx);
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::bg().to_normalized_gamma_f32()
    }

    fn persist_egui_memory(&self) -> bool {
        false
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.flush_prefs_save();
        // Let background hardware polls in flight finish before the model (and its driver) goes.
        for _ in 0..40 {
            if !self.bclk_busy.load(Ordering::SeqCst) && !self.live_busy.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
