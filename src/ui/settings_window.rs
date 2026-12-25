//! Live appearance settings window, matching Roch GPU and Roch Viewer.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::{self, Context, IconData, Pos2, Rect, RichText, Stroke, Ui, ViewportBuilder, ViewportCommand, ViewportId, vec2};

use super::fonts::{self, Family};
use super::prefs::{
    self, COLOR_ROLES, Colors, DEFAULT_FONT, OPACITY_RANGE, Prefs, RADIUS_RANGE, REFRESH_RANGE, ROW_DELTA_RANGE,
    SCALE_RANGE, TEXT_DELTA_RANGE, ThemeMode,
};
use super::text::APP_NAME;
use super::theme;
use super::win;

pub const VIEWPORT: &str = "roch-cpu-settings";
const NAV_WIDTH: f32 = 130.0;
const WINDOW_SIZE: [f32; 2] = [640.0, 560.0];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Appearance,
    Colors,
    Text,
    Layout,
    Window,
    Behavior,
}

impl Page {
    const ALL: [(Self, &'static str); 6] = [
        (Self::Appearance, "Appearance"),
        (Self::Colors, "Colours"),
        (Self::Text, "Text"),
        (Self::Layout, "Layout"),
        (Self::Window, "Window"),
        (Self::Behavior, "Behaviour"),
    ];

    fn title(self) -> &'static str {
        Self::ALL.iter().find(|(p, _)| *p == self).map_or("Settings", |(_, name)| *name)
    }
}

pub struct SettingsWindow {
    pub open: bool,
    pub position: Option<Pos2>,
    page: Page,
    fonts: Option<Vec<Family>>,
    font_filter: String,
    editing_dark: Option<bool>,
    hex: BTreeMap<String, String>,
    /// The scale picked while its slider is still held.
    scale: Option<f32>,
    confirm_reset: bool,
    theme_sent: theme::TitleTheme,
}

impl Default for SettingsWindow {
    fn default() -> Self {
        Self {
            open: false,
            position: None,
            page: Page::Appearance,
            fonts: None,
            font_filter: String::new(),
            editing_dark: None,
            hex: BTreeMap::new(),
            scale: None,
            confirm_reset: false,
            theme_sent: theme::TitleTheme::default(),
        }
    }
}

impl SettingsWindow {
    pub fn open_or_focus(&mut self, ctx: &Context, main_outer: Option<Rect>) {
        if self.open {
            let id = ViewportId::from_hash_of(VIEWPORT);
            ctx.send_viewport_cmd_to(id, ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd_to(id, ViewportCommand::Focus);
            return;
        }
        self.position = main_outer.map(|r| {
            let size = vec2(WINDOW_SIZE[0], WINDOW_SIZE[1]);
            (r.center() - size / 2.0).max(egui::pos2(20.0, 20.0))
        });
        self.confirm_reset = false;
        self.theme_sent = theme::TitleTheme::default();
        self.open = true;
    }

    /// Shows the Settings pop-out when open; returns `true` when `prefs` was edited this frame.
    pub fn show(&mut self, ctx: &Context, prefs: &mut Prefs, icon: &Arc<IconData>, on_top: bool) -> bool {
        if !self.open {
            self.theme_sent = theme::TitleTheme::default();
            return false;
        }
        let before = prefs.clone();
        let mut builder = ViewportBuilder::default()
            .with_title(format!("{APP_NAME} - Settings"))
            .with_inner_size(WINDOW_SIZE)
            .with_min_inner_size([520.0, 420.0])
            .with_resizable(true)
            .with_icon(icon.clone())
            .with_window_level(if on_top { egui::WindowLevel::AlwaysOnTop } else { egui::WindowLevel::Normal });
        if let Some(pos) = self.position {
            builder = builder.with_position(pos);
        }

        let mut close_now = false;
        ctx.show_viewport_immediate(ViewportId::from_hash_of(VIEWPORT), builder, |ui, _class| {
            self.theme_sent.sync(ui.ctx());
            // Escape first closes a colour picker left open, which looks after itself.
            let escape =
                ui.input(|i| i.key_pressed(egui::Key::Escape)) && !egui::Popup::is_any_open(ui.ctx());
            if escape || ui.input(|i| i.viewport().close_requested()) {
                close_now = true;
            }
            settings_style(ui);

            egui::Panel::bottom("cpu-settings-footer")
                .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(12, 8)))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        if self.confirm_reset {
                            ui.label(RichText::new("Reset every setting?").color(theme::brand()));
                            if ui.button("Reset").clicked() {
                                *prefs = Prefs::default();
                                self.hex.clear();
                                self.confirm_reset = false;
                            }
                            if ui.button("Cancel").clicked() {
                                self.confirm_reset = false;
                            }
                        } else if ui
                            .button("Reset all")
                            .on_hover_text("Reset every appearance and behaviour setting back to defaults")
                            .clicked()
                        {
                            self.confirm_reset = true;
                        }
                        if ui
                            .button("Settings file")
                            .on_hover_text("Open the folder that holds settings.json")
                            .clicked()
                        {
                            if let Some(dir) = Prefs::config_dir() {
                                let _ = std::fs::create_dir_all(&dir);
                                win::open_url(&dir.display().to_string());
                            }
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Close").clicked() {
                                close_now = true;
                            }
                        });
                    });
                });

            egui::Panel::left("cpu-settings-nav")
                .exact_size(NAV_WIDTH)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(8, 12)))
                .show(ui, |ui| {
                    for (page, name) in Page::ALL {
                        let selected = self.page == page;
                        let button = egui::Button::new(
                            RichText::new(name).color(if selected {
                                prefs::text_on(theme::brand())
                            } else {
                                theme::text()
                            }),
                        )
                        .fill(if selected { theme::brand() } else { theme::bg() })
                        .stroke(Stroke::NONE)
                        .corner_radius(14)
                        .min_size(vec2(NAV_WIDTH - 16.0, 26.0));
                        if ui.add(button).clicked() {
                            self.page = page;
                        }
                    }
                });

            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin {
                    left: 14,
                    right: 14,
                    top: 12,
                    bottom: 4,
                }))
                .show(ui, |ui| {
                    egui::ScrollArea::both().id_salt(self.page as u8).auto_shrink([false, false]).show(ui, |ui| {
                        ui.heading(RichText::new(self.page.title()).color(theme::brand()));
                        ui.add_space(6.0);
                        match self.page {
                            Page::Appearance => self.appearance(ui, prefs),
                            Page::Colors => self.colors(ui, prefs),
                            Page::Text => self.text(ui, prefs),
                            Page::Layout => self.layout(ui, prefs),
                            Page::Window => Self::window(ui, prefs),
                            Page::Behavior => Self::behavior(ui, prefs),
                        }
                    });
                });
        });

        if close_now {
            self.open = false;
        }
        *prefs != before
    }

    fn appearance(&mut self, ui: &mut Ui, prefs: &mut Prefs) {
        section(ui, "Theme");
        ui.horizontal(|ui| {
            for mode in ThemeMode::ALL {
                ui.radio_value(&mut prefs.theme, mode, mode.name());
            }
        });

        section(ui, "Colour scheme");
        ui.horizontal_wrapped(|ui| {
            for preset in prefs::presets() {
                let active = prefs.light == preset.light && prefs.dark == preset.dark;
                if ui.selectable_label(active, preset.name).clicked() {
                    prefs.light = preset.light;
                    prefs.dark = preset.dark;
                    self.hex.clear();
                }
            }
        });
        hint(ui, "A starting point: every colour can be changed on the Colours page.");

        section(ui, "Contrast");
        let mut percent = (prefs.contrast * 100.0).round();
        if ui
            .add(egui::Slider::new(&mut percent, -100.0..=100.0).step_by(5.0).fixed_decimals(0).suffix("%"))
            .changed()
        {
            prefs.contrast = percent / 100.0;
        }
        hint(ui, "Above 0 pushes text and readings further from the background; below 0 softens them.");

        section(ui, "Rows");
        ui.checkbox(&mut prefs.row_shading, "Shade every other row");
        ui.horizontal(|ui| {
            ui.label("Corner roundness");
            ui.add(
                egui::Slider::new(&mut prefs.corner_radius, RADIUS_RANGE.0..=RADIUS_RANGE.1)
                    .step_by(1.0)
                    .fixed_decimals(0)
                    .suffix(" px"),
            );
        });
    }

    fn colors(&mut self, ui: &mut Ui, prefs: &mut Prefs) {
        let editing_dark = self.editing_dark.unwrap_or_else(theme::is_dark);
        ui.horizontal(|ui| {
            ui.label("Editing");
            let mut dark = editing_dark;
            ui.selectable_value(&mut dark, false, "Light mode");
            ui.selectable_value(&mut dark, true, "Dark mode");
            if dark != editing_dark {
                self.editing_dark = Some(dark);
                self.hex.clear();
            }
        });
        hint(ui, "Each mode keeps its own colours. Click a swatch to pick, or type a #RRGGBB value.");
        ui.add_space(6.0);
        let defaults = if editing_dark { Colors::DEFAULT_DARK } else { Colors::DEFAULT_LIGHT };
        egui::Grid::new("cpu-colour-roles").num_columns(4).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
            for (role, label) in COLOR_ROLES {
                let key = hex_key(editing_dark, role);
                let colors = prefs.colors_mut(editing_dark);
                let mut color = colors.get(role);
                ui.label(*label);
                if egui::color_picker::color_edit_button_srgba(ui, &mut color, egui::color_picker::Alpha::Opaque)
                    .changed()
                {
                    colors.set(role, color);
                    self.hex.remove(&key);
                }
                let text = self.hex.entry(key.clone()).or_insert_with(|| prefs::hex(color));
                let response = ui.add_sized(
                    [96.0, 22.0],
                    egui::TextEdit::singleline(text).font(egui::TextStyle::Monospace).char_limit(7),
                );
                if response.changed()
                    && let Some(parsed) = prefs::parse_hex(text)
                {
                    prefs.colors_mut(editing_dark).set(role, parsed);
                }
                if response.lost_focus() {
                    *text = prefs::hex(prefs.colors(editing_dark).get(role));
                }
                let default = defaults.get(role);
                if ui.add_enabled(color != default, egui::Button::new("Default")).clicked() {
                    prefs.colors_mut(editing_dark).set(role, default);
                    self.hex.remove(&key);
                }
                ui.end_row();
            }
        });
        ui.add_space(8.0);
        if ui.button(format!("Reset all {} colours", if editing_dark { "dark" } else { "light" })).clicked() {
            *prefs.colors_mut(editing_dark) = defaults;
            self.hex.clear();
        }
        if !prefs.row_shading {
            hint(ui, "Row shading is off: turn it on under Appearance to see the shading colour.");
        }
    }

    fn text(&mut self, ui: &mut Ui, prefs: &mut Prefs) {
        section(ui, "Font");
        let families = self.fonts.get_or_insert_with(fonts::installed_families);
        ui.horizontal(|ui| {
            ui.label("Search");
            ui.add(egui::TextEdit::singleline(&mut self.font_filter).desired_width(200.0).hint_text("font name"));
            if ui
                .add_enabled(
                    !prefs.font_family.eq_ignore_ascii_case(DEFAULT_FONT),
                    egui::Button::new(fonts::DEFAULT_FONT_LABEL),
                )
                .clicked()
            {
                prefs.font_family = DEFAULT_FONT.into();
            }
        });
        let filter = self.font_filter.to_lowercase();
        egui::Frame::new()
            .stroke(Stroke::new(1.0, theme::border()))
            .corner_radius(theme::radius(6))
            .inner_margin(egui::Margin::same(4))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("cpu-font-list").max_height(190.0).auto_shrink([false, true]).show(
                    ui,
                    |ui| {
                        for family in
                            families.iter().filter(|f| filter.is_empty() || f.name.to_lowercase().contains(&filter))
                        {
                            let selected = family.name.eq_ignore_ascii_case(&prefs.font_family);
                            let label = if family.monospace {
                                format!("{}  \u{00B7} fixed width", family.name)
                            } else {
                                family.name.clone()
                            };
                            if ui.selectable_label(selected, label).clicked() {
                                prefs.font_family = family.name.clone();
                            }
                        }
                    },
                );
            });
        hint(
            ui,
            if cfg!(windows) {
                "Fixed-width fonts keep the columns most even. Consolas matches Roch GPU and Roch Viewer."
            } else {
                "Fixed-width fonts keep the columns most even."
            },
        );

        section(ui, "Size");
        ui.horizontal(|ui| {
            ui.label("Text size");
            let base = theme::SIZE;
            let mut size = base + prefs.text_delta;
            if ui
                .add(
                    egui::Slider::new(&mut size, base + TEXT_DELTA_RANGE.0..=base + TEXT_DELTA_RANGE.1)
                        .step_by(0.5)
                        .fixed_decimals(1)
                        .suffix(" px"),
                )
                .changed()
            {
                prefs.text_delta = size - base;
            }
        });
        hint(ui, "Rows grow automatically with the text size so labels stay clear.");
        ui.checkbox(&mut prefs.bold_headings, "Bold headings and buttons");
    }

    fn layout(&mut self, ui: &mut Ui, prefs: &mut Prefs) {
        section(ui, "Scale");
        let mut percent = (self.scale.unwrap_or(prefs.ui_scale) * 100.0).round();
        let slider = ui.add(
            egui::Slider::new(&mut percent, SCALE_RANGE.0 * 100.0..=SCALE_RANGE.1 * 100.0)
                .step_by(5.0)
                .fixed_decimals(0)
                .suffix("%"),
        );
        if slider.changed() {
            self.scale = Some(percent / 100.0);
        }
        // Taken up when the slider is let go: scaling the window mid-drag moves the slider
        // under the pointer.
        if !slider.dragged() {
            if let Some(scale) = self.scale.take() {
                prefs.ui_scale = scale;
            }
        }
        hint(ui, "Everything at once: text, buttons, spacing and the main window.");

        section(ui, "Row spacing");
        ui.add(
            egui::Slider::new(&mut prefs.row_delta, ROW_DELTA_RANGE.0..=ROW_DELTA_RANGE.1)
                .step_by(1.0)
                .fixed_decimals(0)
                .suffix(" px"),
        );
        hint(ui, "Extra height for every setting row; below 0 packs them tighter.");

        section(ui, "Main window");
        ui.checkbox(&mut prefs.show_cpu_telemetry, "Show CPU Temp, Power and Vcore bar");

        section(ui, "Footer");
        ui.checkbox(&mut prefs.show_footer_links, "Show the YouTube | X | Discord links");
    }

    fn window(ui: &mut Ui, prefs: &mut Prefs) {
        section(ui, "On screen");
        ui.add_enabled(
            win::can_stay_on_top(),
            egui::Checkbox::new(&mut prefs.always_on_top, "Keep the windows above other programs"),
        );
        if !win::can_stay_on_top() {
            hint(ui, "On Wayland a program cannot do this itself. Your desktop's own window rules can.");
        }
        if cfg!(windows) {
            if ui.checkbox(&mut prefs.remember_position, "Open the window where it was closed").changed() {
                prefs.window_position = None;
            }
            ui.horizontal(|ui| {
                ui.label("Opacity");
                let mut percent = (prefs.opacity * 100.0).round();
                if ui
                    .add(
                        egui::Slider::new(&mut percent, OPACITY_RANGE.0 * 100.0..=OPACITY_RANGE.1 * 100.0)
                            .step_by(5.0)
                            .fixed_decimals(0)
                            .suffix("%"),
                    )
                    .changed()
                {
                    prefs.opacity = percent / 100.0;
                }
            });
        } else {
            hint(ui, "Window opacity is controlled by your compositor on this platform.");
        }
    }

    fn behavior(ui: &mut Ui, prefs: &mut Prefs) {
        section(ui, "Live readings");
        ui.horizontal(|ui| {
            ui.label("Update every");
            let mut seconds = prefs.refresh_ms as f32 / 1000.0;
            if ui
                .add(
                    egui::Slider::new(
                        &mut seconds,
                        REFRESH_RANGE.0 as f32 / 1000.0..=REFRESH_RANGE.1 as f32 / 1000.0,
                    )
                    .step_by(0.25)
                    .fixed_decimals(2)
                    .suffix(" s"),
                )
                .changed()
            {
                prefs.refresh_ms = (seconds * 1000.0).round() as u32;
            }
        });
        hint(ui, "How often CPU temperature, power and Vcore refresh. Faster uses slightly more CPU.");
    }
}

fn hex_key(dark: bool, role: &str) -> String {
    format!("{}-{role}", if dark { "dark" } else { "light" })
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(title).strong().color(theme::text()));
    // A pixel short: rounded up at a scale like 110 %, the full width asks for a sideways scroll bar.
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width() - 1.0, 1.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, theme::border());
    ui.add_space(4.0);
}

fn hint(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).small().color(theme::muted()));
}

/// Keep Settings' own egui widgets legible and consistent in every custom palette. The text colour is
/// set per widget state: an override would also paint a picked choice, which sits on the accent.
fn settings_style(ui: &mut Ui) {
    let style = ui.style_mut();
    style.spacing.item_spacing = vec2(8.0, 6.0);
    let bg = theme::bg();
    let text = theme::text();
    let border = theme::border();
    let brand = theme::brand();
    let hover = theme::title_hover();
    let v = &mut style.visuals;
    v.panel_fill = bg;
    v.window_fill = bg;
    v.extreme_bg_color = theme::disabled_fill();
    v.faint_bg_color = theme::shading();
    v.override_text_color = None;
    v.slider_trailing_fill = true;
    v.selection.bg_fill = brand;
    v.selection.stroke = Stroke::new(1.0, prefs::text_on(brand));
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.bg_fill = bg;
        w.weak_bg_fill = bg;
        w.bg_stroke = Stroke::new(1.0, border);
        w.fg_stroke = Stroke::new(1.0, text);
        w.corner_radius = egui::CornerRadius::same(4);
    }
    // egui draws a slider's track and a colour swatch's outline in this one.
    v.widgets.inactive.bg_fill = border;
    v.widgets.hovered.bg_fill = hover;
    v.widgets.hovered.weak_bg_fill = hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, brand);
    v.widgets.active.bg_fill = brand;
    v.widgets.active.weak_bg_fill = hover;
    v.widgets.active.bg_stroke = Stroke::new(1.0, brand);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_keys_stay_distinct_per_mode_and_role() {
        assert_ne!(hex_key(true, "accent"), hex_key(false, "accent"));
        for (role, _) in COLOR_ROLES {
            assert_ne!(hex_key(true, role), *role);
        }
    }
}
