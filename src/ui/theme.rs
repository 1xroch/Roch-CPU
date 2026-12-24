//! The Roch Studio look shared with Roch GPU and Roch Viewer, driven live by [`Prefs`].
//! No OS chrome on the main window; a drawn title bar; flat controls (with configurable
//! corner roundness, colours, contrast, fonts, row shading and scale).

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Margin, Rect,
    Response, Sense, Stroke, StrokeKind, Ui, Visuals, vec2,
};

use super::prefs::{self, Colors, Prefs};

static PREVIEW: AtomicBool = AtomicBool::new(false);

const fn hex(rgb: u32) -> Color32 {
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

#[derive(Clone, Copy)]
struct ThemeState {
    dark: bool,
    bg: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    disabled_fill: Color32,
    disabled_text: Color32,
    title_hover: Color32,
    accent: Color32,
    brand: Color32,
    brand_hover: Color32,
    shading: Color32,
    row_shading: bool,
    text_delta: f32,
    row_delta: f32,
    bold_headings: bool,
    corner_radius: f32,
}

impl ThemeState {
    const fn default_light() -> Self {
        let c = Colors::DEFAULT_LIGHT;
        Self {
            dark: false,
            bg: c.background,
            border: c.border,
            text: c.text,
            muted: c.dimmed,
            disabled_fill: hex(0xF0F0F0),
            disabled_text: hex(0x8A8A8A),
            title_hover: c.hover,
            accent: c.value,
            brand: c.accent,
            brand_hover: c.accent_hover,
            shading: c.shading,
            row_shading: false,
            text_delta: 0.0,
            row_delta: 0.0,
            bold_headings: true,
            corner_radius: 0.0,
        }
    }

    fn from_prefs(prefs: &Prefs, dark: bool) -> Self {
        let c = prefs.colors(dark);
        let text = prefs::apply_contrast(c.text, c.background, prefs.contrast);
        let muted = prefs::apply_contrast(c.dimmed, c.background, prefs.contrast);
        let accent = prefs::apply_contrast(c.value, c.background, prefs.contrast);
        Self {
            dark,
            bg: c.background,
            border: c.border,
            text,
            muted,
            disabled_fill: prefs::mix(c.background, c.shading, 0.9),
            disabled_text: prefs::mix(muted, c.background, 0.28),
            title_hover: c.hover,
            accent,
            brand: c.accent,
            brand_hover: c.accent_hover,
            shading: c.shading,
            row_shading: prefs.row_shading,
            text_delta: prefs.text_delta,
            row_delta: prefs.row_delta,
            bold_headings: prefs.bold_headings,
            corner_radius: prefs.corner_radius,
        }
    }
}

thread_local! {
    static STATE: Cell<ThemeState> = const { Cell::new(ThemeState::default_light()) };
}

fn state() -> ThemeState {
    STATE.with(Cell::get)
}

fn set_state(next: ThemeState) {
    STATE.with(|s| s.set(next));
}

pub fn is_dark() -> bool {
    state().dark
}

/// The explicit fixture mode changes colours only in memory, without saving user preferences.
pub fn configure_preview(dark: bool) {
    PREVIEW.store(true, Ordering::SeqCst);
    let prefs = Prefs {
        theme: if dark { prefs::ThemeMode::Dark } else { prefs::ThemeMode::Light },
        ..Prefs::default()
    };
    set_state(ThemeState::from_prefs(&prefs, dark));
}

/// Apply live appearance preferences and update egui's visuals.
pub fn apply_prefs(ctx: &egui::Context, prefs: &Prefs, dark: bool) {
    set_state(ThemeState::from_prefs(prefs, dark));
    apply_visuals(ctx);
}

// Semantic palette roles driven by active Prefs.
pub fn bg() -> Color32 {
    state().bg
}
pub fn panel() -> Color32 {
    state().bg
}
pub fn panel_alt() -> Color32 {
    state().bg
}
pub fn title_bar() -> Color32 {
    state().bg
}
pub fn border() -> Color32 {
    state().border
}
pub fn text() -> Color32 {
    state().text
}
pub fn muted() -> Color32 {
    state().muted
}
pub fn disabled_fill() -> Color32 {
    state().disabled_fill
}
pub fn disabled_text() -> Color32 {
    state().disabled_text
}
pub fn title_hover() -> Color32 {
    state().title_hover
}
pub const CLOSE_HOVER: Color32 = hex(0xC42B1C);
pub fn accent() -> Color32 {
    state().accent
}
pub fn brand() -> Color32 {
    state().brand
}
pub fn brand_hover() -> Color32 {
    state().brand_hover
}
pub fn shading() -> Color32 {
    state().shading
}
pub fn row_shading() -> bool {
    state().row_shading
}
pub fn warn() -> Color32 {
    accent()
}
pub fn danger() -> Color32 {
    accent()
}
pub fn ok() -> Color32 {
    text()
}

/// Scaled corner radius for cards, boxes and buttons. Returns 0 when corner roundness is 0.
pub fn radius(base: u8) -> CornerRadius {
    let r = state().corner_radius;
    if r <= 0.0 {
        return CornerRadius::ZERO;
    }
    CornerRadius::same((base as f32 * r / 8.0).round().clamp(0.0, 255.0) as u8)
}

/// Height of one setting row, following the text size and row-spacing preferences.
pub fn row_height(base: f32) -> f32 {
    let s = state();
    (base + s.text_delta + s.row_delta).max(18.0)
}

/// Text colour roles, resolved against the palette at paint time so a theme switch recolours
/// every label that was already shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Text,
    Muted,
    Accent,
    Warn,
    Danger,
    Ok,
}

impl Tone {
    pub fn color(self) -> Color32 {
        match self {
            Tone::Text => text(),
            Tone::Muted => muted(),
            Tone::Accent => accent(),
            Tone::Warn => warn(),
            Tone::Danger => danger(),
            Tone::Ok => ok(),
        }
    }
}

// ---------------------------------------------------------------------- fonts
pub const SIZE: f32 = 12.0;
pub const GLYPH_SIZE: f32 = 18.0;
pub const CLOSE_GLYPH_SIZE: f32 = 20.0;

pub fn base() -> FontId {
    FontId::new((SIZE + state().text_delta).max(8.0), FontFamily::Monospace)
}
pub fn bold() -> FontId {
    static BOLD: OnceLock<FontFamily> = OnceLock::new();
    let s = state();
    let family = if s.bold_headings {
        BOLD.get_or_init(|| FontFamily::Name("bold".into())).clone()
    } else {
        FontFamily::Monospace
    };
    FontId::new((SIZE + s.text_delta).max(8.0), family)
}
pub fn glyph(size: f32) -> FontId {
    static GLYPH: OnceLock<FontFamily> = OnceLock::new();
    FontId::new(size, GLYPH.get_or_init(|| FontFamily::Name("glyph".into())).clone())
}

#[cfg(windows)]
fn system_font(file: &str) -> Option<Vec<u8>> {
    let dir = std::env::var_os("WINDIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    std::fs::read(dir.join("Fonts").join(file)).ok()
}

#[cfg(not(windows))]
fn system_font(file: &str) -> Option<Vec<u8>> {
    let patterns: &[&str] = match file {
        "consola.ttf" => &["Consolas", "monospace"],
        "consolab.ttf" => &["Consolas:bold", "monospace:bold"],
        "seguisym.ttf" => &["Noto Sans Symbols 2", "DejaVu Sans"],
        _ => &[],
    };
    for pattern in patterns {
        let out = std::process::Command::new("fc-match").args(["--format", "%{file}", pattern]).output().ok()?;
        let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
        let family = pattern.split(':').next().unwrap_or_default();
        if family == "Consolas" && !path.to_string_lossy().to_lowercase().contains("consola") {
            continue;
        }
        let loadable = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
        if loadable && let Ok(bytes) = std::fs::read(&path) {
            return Some(bytes);
        }
    }
    None
}

/// Build (and cache) Consolas or a chosen installed family without compiling in egui's ~680 KB
/// default fonts or loading the 2.4 MiB Segoe UI Symbol font on Windows (the gear icon is
/// vector-painted and Consolas natively covers − and ×). Safe to call from a pre-boot thread
/// before the egui context exists so disk I/O overlaps with OpenGL/window creation.
pub fn build_fonts_for(family: &str) -> FontDefinitions {
    static CACHE: Mutex<Option<(String, FontDefinitions)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock()
        && let Some((cached, defs)) = guard.as_ref()
        && cached.eq_ignore_ascii_case(family)
    {
        return defs.clone();
    }

    #[cfg(windows)]
    let mut fonts = FontDefinitions::empty();
    #[cfg(not(windows))]
    let mut fonts = FontDefinitions::default();
    let defaults_mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let defaults_prop = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut add = |name: &str, file: &str| -> bool {
        match system_font(file) {
            Some(bytes) => {
                fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            None => false,
        }
    };
    let consolas = add("consolas", "consola.ttf");
    let consolas_bold = add("consolas-bold", "consolab.ttf");
    #[cfg(windows)]
    let stand_in: Option<&str> = if consolas {
        None
    } else {
        [("segoe-ui", "segoeui.ttf"), ("tahoma", "tahoma.ttf"), ("arial", "arial.ttf")]
            .into_iter()
            .find_map(|(k, f)| add(k, f).then_some(k))
    };
    #[cfg(not(windows))]
    let stand_in: Option<&str> = None;
    #[cfg(not(windows))]
    let symbol = add("segoe-symbol", "seguisym.ttf");
    #[cfg(windows)]
    let symbol = false;

    let custom = if family.eq_ignore_ascii_case(prefs::DEFAULT_FONT) {
        None
    } else {
        super::fonts::find_family(family)
    };
    let custom_regular = custom.as_ref().and_then(|f| std::fs::read(&f.regular).ok()).map(|bytes| {
        fonts.font_data.insert("selected".into(), Arc::new(FontData::from_owned(bytes)));
        "selected"
    });
    let custom_bold = custom
        .as_ref()
        .and_then(|f| f.bold.as_ref())
        .and_then(|p| std::fs::read(p).ok())
        .map(|bytes| {
            fonts.font_data.insert("selected-bold".into(), Arc::new(FontData::from_owned(bytes)));
            "selected-bold"
        });

    let chain = |first: Option<&str>, fallback: Option<&str>, rest: &[String]| -> Vec<String> {
        let mut v: Vec<String> = Vec::new();
        if let Some(f) = first {
            v.push(f.to_string());
        }
        if let Some(fb) = fallback
            && first != Some(fb)
        {
            v.push(fb.to_string());
        }
        if let Some(si) = stand_in
            && !v.iter().any(|s| s == si)
        {
            v.push(si.to_string());
        }
        rest.iter().for_each(|r| v.push(r.clone()));
        if symbol {
            v.push("segoe-symbol".into());
        }
        v
    };

    let regular = chain(custom_regular.or(consolas.then_some("consolas")), consolas.then_some("consolas"), &defaults_mono);
    let bold_first = custom_bold
        .or(custom_regular)
        .or(consolas_bold.then_some("consolas-bold"))
        .or(consolas.then_some("consolas"));
    let bold_chain = chain(bold_first, consolas.then_some("consolas"), &defaults_mono);
    let glyphs = {
        let mut v: Vec<String> = if symbol { vec!["segoe-symbol".into()] } else { Vec::new() };
        if consolas {
            v.push("consolas".into());
        } else if let Some(si) = stand_in {
            v.push(si.into());
        }
        v.extend(defaults_prop.iter().cloned());
        v
    };

    fonts.families.insert(FontFamily::Monospace, regular.clone());
    fonts.families.insert(FontFamily::Proportional, regular);
    fonts.families.insert(FontFamily::Name("bold".into()), bold_chain);
    fonts.families.insert(FontFamily::Name("glyph".into()), glyphs);
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((family.to_string(), fonts.clone()));
    }
    fonts
}

pub fn install_fonts_for(ctx: &egui::Context, family: &str) {
    ctx.set_fonts(build_fonts_for(family));
}

/// egui's own widgets (scroll bars, tooltips, text selection) in the current palette.
pub fn apply_visuals(ctx: &egui::Context) {
    let mut v = if is_dark() { Visuals::dark() } else { Visuals::light() };
    v.panel_fill = bg();
    v.window_fill = bg();
    v.faint_bg_color = bg();
    v.extreme_bg_color = panel_alt();
    v.window_stroke = Stroke::new(1.0, border());
    v.override_text_color = None;
    v.hyperlink_color = accent();
    v.selection.bg_fill = brand().gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, text());
    v.text_cursor.stroke = Stroke::new(1.0, text());
    v.window_corner_radius = radius(4);
    v.menu_corner_radius = radius(4);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = radius(4);
        w.fg_stroke.color = text();
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border());
    v.widgets.inactive.bg_fill = border();
    v.widgets.inactive.weak_bg_fill = panel_alt();
    v.widgets.hovered.bg_fill = muted();
    v.widgets.active.bg_fill = accent();
    ctx.set_visuals_of(egui::Theme::Light, v.clone());
    ctx.set_visuals_of(egui::Theme::Dark, v);
    ctx.global_style_mut(|s| {
        s.interaction.selectable_labels = false;
        s.spacing.tooltip_width = 380.0;
        s.spacing.scroll = egui::style::ScrollStyle::solid();
        s.override_font_id = Some(base());
    });
}

/// Keeps the OS title bar of a secondary window (log, settings, dialogs) in the palette.
#[derive(Default)]
pub struct TitleTheme {
    sent: Option<bool>,
    frames: u8,
}

impl TitleTheme {
    pub fn sync(&mut self, ctx: &egui::Context) {
        self.frames = self.frames.saturating_add(1);
        if self.sent != Some(is_dark()) || self.frames <= 4 {
            self.sent = Some(is_dark());
            ctx.send_viewport_cmd(egui::ViewportCommand::SetTheme(system_theme()));
            ctx.request_repaint();
        }
    }
}

pub fn system_theme() -> egui::SystemTheme {
    if is_dark() { egui::SystemTheme::Dark } else { egui::SystemTheme::Light }
}

// ---------------------------------------------------------------------- painting helpers
pub fn paint_text(
    ui: &Ui,
    pos: egui::Pos2,
    align: Align2,
    text: &str,
    font: FontId,
    color: Color32,
    wrap: Option<f32>,
) -> Rect {
    let galley = match wrap {
        Some(w) => ui.painter().layout(text.to_owned(), font, color, w),
        None => ui.painter().layout_no_wrap(text.to_owned(), font, color),
    };
    let rect = align.anchor_size(pos, galley.size());
    ui.painter().galley(rect.min, galley, color);
    rect
}

pub fn paint_truncated(ui: &Ui, rect: Rect, right: bool, text: &str, font: FontId, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width().max(1.0));
    let galley = ui.painter().layout_job(job);
    let size = galley.size();
    let x = if right { rect.max.x - size.x } else { rect.min.x };
    let y = rect.center().y - size.y / 2.0;
    ui.painter().galley(egui::pos2(x, y), galley, color);
}

pub fn wrapped_label(ui: &mut Ui, text: &str, font: FontId, color: Color32, max_width: f32, margin: Margin) -> Response {
    let width = (ui.available_width() - margin.left as f32 - margin.right as f32).min(max_width).max(10.0);
    let galley = ui.painter().layout(text.to_owned(), font, color, width);
    let size = vec2(
        ui.available_width().max(galley.size().x + margin.left as f32),
        galley.size().y + margin.top as f32 + margin.bottom as f32,
    );
    let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().galley(rect.min + vec2(margin.left as f32, margin.top as f32), galley, color);
    response
}

pub fn key_value_label(
    ui: &mut Ui,
    line: &str,
    font: FontId,
    label_color: Color32,
    value_color: Color32,
    max_width: f32,
) -> Response {
    let width = ui.available_width().min(max_width).max(10.0);
    let galley = key_value_galley(ui, line, font, label_color, value_color, width);
    let (rect, response) = ui.allocate_exact_size(vec2(ui.available_width().max(galley.size().x), galley.size().y), Sense::hover());
    ui.painter().galley(rect.min, galley, label_color);
    response
}

pub fn key_value_galley(
    ui: &Ui,
    line: &str,
    font: FontId,
    label_color: Color32,
    value_color: Color32,
    width: f32,
) -> Arc<egui::Galley> {
    use egui::text::{LayoutJob, TextFormat};
    let mut job = LayoutJob::default();
    job.wrap.max_width = width;
    match line.split_once(": ") {
        Some((label, value)) => {
            job.append(&format!("{label}: "), 0.0, TextFormat::simple(font.clone(), label_color));
            job.append(value, 0.0, TextFormat::simple(font, value_color));
        }
        None => job.append(line, 0.0, TextFormat::simple(font, label_color)),
    }
    ui.painter().layout_job(job)
}

/// Flat button in an exact rectangle: plate in the panel colour, border, accent border on hover.
pub fn button_at(ui: &mut Ui, rect: Rect, label: &str, primary: bool, enabled: bool, font: FontId) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let response = ui.interact(rect, ui.scope_id().with(("button", label)), sense);
    paint_button(ui, rect, &response, label, primary, enabled, font);
    if enabled { response.on_hover_cursor(CursorIcon::PointingHand) } else { response }
}

/// A button of a question drawn over the window: the one with the keyboard focus is filled in.
pub fn answer_button(ui: &mut Ui, rect: Rect, label: &str) -> Response {
    let response = ui.interact(rect, ui.scope_id().with(("answer", label)), Sense::click());
    paint_button(ui, rect, &response, label, response.has_focus(), true, bold());
    response.on_hover_cursor(CursorIcon::PointingHand)
}

fn paint_button(ui: &Ui, rect: Rect, response: &Response, label: &str, primary: bool, enabled: bool, font: FontId) {
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let brand_c = brand();
    let (fill, border_color, fg) = if !enabled {
        (panel_alt(), border(), muted())
    } else if primary {
        (
            if pressed { brand_c } else if hovered { brand_hover() } else { brand_c },
            brand_c,
            prefs::text_on(brand_c),
        )
    } else {
        (if pressed { title_hover() } else { panel_alt() }, if hovered { brand_hover() } else { border() }, text())
    };
    let r = radius(6);
    let painter = ui.painter();
    painter.rect_filled(rect, r, fill);
    painter.rect_stroke(rect, r, Stroke::new(1.0, border_color), StrokeKind::Inside);
    let galley = painter.layout_no_wrap(label.to_owned(), font, fg);
    let pos = rect.center() - galley.size() / 2.0;
    painter.galley(pos, galley, fg);
}

/// What a title-bar glyph button shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caption {
    Minimise,
    Close,
    Settings,
}

pub const GLYPH_MINIMISE: &str = "\u{2212}";
pub const GLYPH_CLOSE: &str = "\u{00D7}";
pub const GLYPH_SETTINGS: &str = "\u{2699}";

pub fn title_button(ui: &mut Ui, rect: Rect, caption: Caption) -> Response {
    let response = ui.interact(rect, ui.scope_id().with(("caption", caption as u8)), Sense::click());
    let hovered = response.hovered();
    let close = caption == Caption::Close;
    let fill = if hovered { if close { CLOSE_HOVER } else { title_hover() } } else { title_bar() };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::ZERO, fill);
    let fg = if hovered && close { Color32::WHITE } else { text() };
    match caption {
        Caption::Settings => {
            paint_gear(painter, rect.center(), fg);
        }
        Caption::Minimise => {
            paint_text(ui, rect.center(), Align2::CENTER_CENTER, GLYPH_MINIMISE, glyph(GLYPH_SIZE), fg, None);
        }
        Caption::Close => {
            paint_text(ui, rect.center(), Align2::CENTER_CENTER, GLYPH_CLOSE, glyph(CLOSE_GLYPH_SIZE), fg, None);
        }
    }
    response
}

fn paint_gear(painter: &egui::Painter, center: egui::Pos2, color: Color32) {
    painter.circle_stroke(center, 3.4, Stroke::new(1.4, color));
    for tooth in 0..8 {
        let angle = tooth as f32 * std::f32::consts::TAU / 8.0;
        let dir = vec2(angle.cos(), angle.sin());
        painter.line_segment([center + dir * 4.0, center + dir * 6.2], Stroke::new(1.8, color));
    }
}

fn value_frame_with_fill(focused: bool, fill: Color32) -> egui::Frame {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, if focused { accent() } else { border() }))
        .inner_margin(Margin { left: 5, right: 5, top: 4, bottom: 2 })
        .corner_radius(radius(4))
}

#[allow(clippy::too_many_arguments)]
pub fn value_box(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    text: &mut String,
    enabled: bool,
    read_only: bool,
    color: Color32,
) -> Response {
    value_box_filled(ui, rect, id, text, enabled, read_only, color, panel_alt())
}

#[allow(clippy::too_many_arguments)]
pub fn value_box_filled(
    ui: &mut Ui,
    rect: Rect,
    id: egui::Id,
    text: &mut String,
    enabled: bool,
    read_only: bool,
    color: Color32,
    fill: Color32,
) -> Response {
    let focused = enabled && ui.memory(|m| m.has_focus(id));
    let mut make = |buffer: &mut dyn egui::TextBuffer| -> Response {
        let edit = egui::TextEdit::singleline(buffer)
            .id(id)
            .frame(value_frame_with_fill(focused, fill))
            .font(base())
            .text_color(color)
            .align(Align2::RIGHT_CENTER)
            .desired_width(f32::INFINITY)
            .min_size(rect.size())
            .clip_text(true)
            .interactive(enabled);
        ui.put(rect, edit)
    };
    let response = if read_only || !enabled {
        let mut view: &str = text.as_str();
        make(&mut view)
    } else {
        make(text)
    };
    if response.gained_focus() {
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), id) {
            state.cursor.set_char_range(Some(egui::text::CCursorRange::select_all_str(text)));
            state.store(ui.ctx(), id);
        }
    }
    response
}

/// Flat radio button; the checked one reads in the brand accent.
pub fn radio(ui: &mut Ui, label: &str, checked: bool, enabled: bool) -> Response {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), base(), text());
    let size = vec2(16.0 + galley.size().x, galley.size().y.max(16.0));
    let (rect, response) = ui.allocate_exact_size(size, if enabled { Sense::click() } else { Sense::hover() });
    let brand_c = brand();
    let fg = if !enabled { muted() } else if checked { brand_c } else { text() };
    let center = egui::pos2(rect.min.x + 6.5, rect.center().y);
    let painter = ui.painter();
    painter.circle_stroke(center, 5.5, Stroke::new(1.0, if checked { brand_c } else { fg }));
    if checked {
        painter.circle_filled(center, 3.0, if enabled { brand_c } else { muted() });
    }
    let pos = egui::pos2(rect.min.x + 16.0, rect.center().y - galley.size().y / 2.0);
    painter.galley_with_override_text_color(pos, galley, fg);
    response
}

/// A section card: panel fill, 1 px border.
pub fn section_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(panel())
        .stroke(Stroke::new(1.0, border()))
        .inner_margin(Margin { left: 10, right: 10, top: 3, bottom: 4 })
        .corner_radius(radius(8))
}

/// A 1 px horizontal rule across the available width.
pub fn rule(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::ZERO, border());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_decodes_rgb() {
        assert_eq!(hex(0xD0343A), Color32::from_rgb(0xD0, 0x34, 0x3A));
        assert_eq!(CLOSE_HOVER, Color32::from_rgb(0xC4, 0x2B, 0x1C));
    }

    #[test]
    fn custom_prefs_update_palette_and_metrics() {
        let mut p = Prefs::default();
        p.light.accent = hex(0x1F6FEB);
        p.corner_radius = 8.0;
        p.row_delta = 4.0;
        set_state(ThemeState::from_prefs(&p, false));
        assert_eq!(brand(), hex(0x1F6FEB));
        assert_eq!(radius(6), CornerRadius::same(6));
        assert_eq!(row_height(26.0), 30.0);
        // Restore default so other tests see clean state.
        set_state(ThemeState::default_light());
    }
}
