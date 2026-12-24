//! Customizable appearance preferences for Roch CPU, matching Roch GPU and Roch Viewer.
//!
//! Defaults reproduce Roch CPU's original look (Consolas 12 px, crisp flat borders, brand red
//! accent, 100% scale). Saved as `%LOCALAPPDATA%\Roch CPU\settings.json` on Windows and
//! `~/.config/RochCPU/settings.json` on Linux; if no `settings.json` exists yet, the legacy
//! `theme.txt` choice is carried over automatically.

use std::path::{Path, PathBuf};

use eframe::egui::Color32;

/// Light, Dark, or whatever the OS is set to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeMode {
    Light,
    Dark,
    System,
}

impl ThemeMode {
    pub const ALL: [ThemeMode; 3] = [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System];

    pub fn name(self) -> &'static str {
        match self {
            ThemeMode::Light => "Light",
            ThemeMode::Dark => "Dark",
            ThemeMode::System => {
                if cfg!(windows) {
                    "Follow Windows"
                } else {
                    "Follow system"
                }
            }
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
            ThemeMode::System => "system",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key.trim().to_ascii_lowercase().as_str() {
            "light" => Some(ThemeMode::Light),
            "dark" => Some(ThemeMode::Dark),
            "system" => Some(ThemeMode::System),
            _ => None,
        }
    }

    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
            ThemeMode::System => system_dark,
        }
    }
}

/// The colours one mode (light or dark) is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Colors {
    pub background: Color32,
    pub text: Color32,
    pub value: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub border: Color32,
    pub dimmed: Color32,
    pub shading: Color32,
    pub hover: Color32,
}

/// Editable colour roles in the order the Settings window lists them.
pub const COLOR_ROLES: &[(&str, &str)] = &[
    ("background", "Background"),
    ("text", "Text"),
    ("value", "Values"),
    ("accent", "Accent"),
    ("accent_hover", "Accent (hover)"),
    ("border", "Borders"),
    ("dimmed", "Dimmed text"),
    ("shading", "Row shading"),
    ("hover", "Hover"),
];

const fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

impl Colors {
    pub const DEFAULT_LIGHT: Colors = Colors {
        background: rgb(0xFFFFFF),
        text: rgb(0x000000),
        value: rgb(0xB91C1C),
        accent: rgb(0xD0343A),
        accent_hover: rgb(0xE0383E),
        border: rgb(0xD0D0D0),
        dimmed: rgb(0x62666D),
        shading: rgb(0xF0F0F0),
        hover: rgb(0xE6E6E6),
    };

    pub const DEFAULT_DARK: Colors = Colors {
        background: rgb(0x000000),
        text: rgb(0xFFFFFF),
        value: rgb(0xFF5A5F),
        accent: rgb(0xD0343A),
        accent_hover: rgb(0xE0383E),
        border: rgb(0x383838),
        dimmed: rgb(0xA0A0A0),
        shading: rgb(0x161616),
        hover: rgb(0x222222),
    };

    pub fn get(&self, role: &str) -> Color32 {
        match role {
            "background" => self.background,
            "text" => self.text,
            "value" => self.value,
            "accent" => self.accent,
            "accent_hover" => self.accent_hover,
            "border" => self.border,
            "dimmed" => self.dimmed,
            "shading" => self.shading,
            _ => self.hover,
        }
    }

    pub fn set(&mut self, role: &str, color: Color32) {
        let slot = match role {
            "background" => &mut self.background,
            "text" => &mut self.text,
            "value" => &mut self.value,
            "accent" => &mut self.accent,
            "accent_hover" => &mut self.accent_hover,
            "border" => &mut self.border,
            "dimmed" => &mut self.dimmed,
            "shading" => &mut self.shading,
            _ => &mut self.hover,
        };
        *slot = color;
    }
}

/// `#RRGGBB`.
pub fn hex(color: Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", color.r(), color.g(), color.b())
}

/// `#RRGGBB` or `RRGGBB`, any case.
pub fn parse_hex(text: &str) -> Option<Color32> {
    let digits = text.trim().trim_start_matches('#');
    if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok().map(rgb)
}

/// A named pair of colour sets, one per mode.
pub struct Preset {
    pub name: &'static str,
    pub light: Colors,
    pub dark: Colors,
}

/// Starting points for the colours; every role can be customised afterwards.
pub fn presets() -> Vec<Preset> {
    let tint = |base: Colors, accent: u32, hover: u32, value: u32| Colors {
        accent: rgb(accent),
        accent_hover: rgb(hover),
        value: rgb(value),
        ..base
    };
    vec![
        Preset { name: "Roch (default)", light: Colors::DEFAULT_LIGHT, dark: Colors::DEFAULT_DARK },
        Preset {
            name: "High contrast",
            light: Colors {
                background: rgb(0xFFFFFF),
                text: rgb(0x000000),
                value: rgb(0x8B0000),
                accent: rgb(0x0000C0),
                accent_hover: rgb(0x0000FF),
                border: rgb(0x000000),
                dimmed: rgb(0x404040),
                shading: rgb(0xE8E8E8),
                hover: rgb(0xD0D0D0),
            },
            dark: Colors {
                background: rgb(0x000000),
                text: rgb(0xFFFFFF),
                value: rgb(0xFFFF00),
                accent: rgb(0x00FFFF),
                accent_hover: rgb(0x80FFFF),
                border: rgb(0xFFFFFF),
                dimmed: rgb(0xC0C0C0),
                shading: rgb(0x202020),
                hover: rgb(0x303030),
            },
        },
        Preset {
            name: "Graphite",
            light: Colors {
                background: rgb(0xF3F3F3),
                text: rgb(0x1E1E1E),
                value: rgb(0x9E2A2B),
                accent: rgb(0x4A4A4A),
                accent_hover: rgb(0x5E5E5E),
                border: rgb(0xC8C8C8),
                dimmed: rgb(0x6E6E6E),
                shading: rgb(0xE9E9E9),
                hover: rgb(0xDDDDDD),
            },
            dark: Colors {
                background: rgb(0x1E1E1E),
                text: rgb(0xE6E6E6),
                value: rgb(0xFF7B72),
                accent: rgb(0x5A5A5A),
                accent_hover: rgb(0x6E6E6E),
                border: rgb(0x3C3C3C),
                dimmed: rgb(0x9A9A9A),
                shading: rgb(0x262626),
                hover: rgb(0x2E2E2E),
            },
        },
        Preset {
            name: "Ocean",
            light: tint(Colors::DEFAULT_LIGHT, 0x1F6FEB, 0x388BFD, 0x0B5CAD),
            dark: Colors {
                background: rgb(0x0D1117),
                shading: rgb(0x161B22),
                hover: rgb(0x21262D),
                border: rgb(0x30363D),
                ..tint(Colors::DEFAULT_DARK, 0x1F6FEB, 0x388BFD, 0x58A6FF)
            },
        },
        Preset {
            name: "Forest",
            light: tint(Colors::DEFAULT_LIGHT, 0x2E7D32, 0x388E3C, 0x1B5E20),
            dark: Colors {
                background: rgb(0x0B140D),
                shading: rgb(0x122016),
                hover: rgb(0x1B2C1F),
                border: rgb(0x2A3D2E),
                ..tint(Colors::DEFAULT_DARK, 0x2E7D32, 0x43A047, 0x7EE787)
            },
        },
        Preset {
            name: "Amber",
            light: tint(Colors::DEFAULT_LIGHT, 0xB45309, 0xD97706, 0x92400E),
            dark: Colors {
                background: rgb(0x120D05),
                shading: rgb(0x1C140A),
                hover: rgb(0x2A1E0E),
                border: rgb(0x3A2A14),
                ..tint(Colors::DEFAULT_DARK, 0xB45309, 0xD97706, 0xFFB000)
            },
        },
        Preset {
            name: "Purple",
            light: tint(Colors::DEFAULT_LIGHT, 0x7C3AED, 0x8B5CF6, 0x6D28D9),
            dark: Colors {
                background: rgb(0x0F0B16),
                shading: rgb(0x17111F),
                hover: rgb(0x221A2E),
                border: rgb(0x32284A),
                ..tint(Colors::DEFAULT_DARK, 0x7C3AED, 0x8B5CF6, 0xC4B5FD)
            },
        },
    ]
}

pub const DEFAULT_FONT: &str = "Consolas";
pub const TEXT_DELTA_RANGE: (f32, f32) = (-3.0, 8.0);
pub const ROW_DELTA_RANGE: (f32, f32) = (-3.0, 10.0);
pub const SCALE_RANGE: (f32, f32) = (0.75, 2.0);
pub const RADIUS_RANGE: (f32, f32) = (0.0, 14.0);
pub const OPACITY_RANGE: (f32, f32) = (0.3, 1.0);
pub const REFRESH_RANGE: (u32, u32) = (250, 5000);

#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub theme: ThemeMode,
    pub light: Colors,
    pub dark: Colors,
    pub contrast: f32,
    pub row_shading: bool,
    pub font_family: String,
    pub text_delta: f32,
    pub row_delta: f32,
    pub bold_headings: bool,
    pub ui_scale: f32,
    pub corner_radius: f32,
    pub always_on_top: bool,
    pub opacity: f32,
    pub refresh_ms: u32,
    pub show_footer_links: bool,
    pub show_cpu_telemetry: bool,
    /// Open the window where it was closed.
    pub remember_position: bool,
    /// The window's top-left corner, in screen pixels.
    pub window_position: Option<(i32, i32)>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Light,
            light: Colors::DEFAULT_LIGHT,
            dark: Colors::DEFAULT_DARK,
            contrast: 0.0,
            row_shading: false,
            font_family: DEFAULT_FONT.into(),
            text_delta: 0.0,
            row_delta: 0.0,
            bold_headings: true,
            ui_scale: 1.0,
            corner_radius: 0.0,
            always_on_top: false,
            opacity: 1.0,
            refresh_ms: 1000,
            show_footer_links: true,
            show_cpu_telemetry: true,
            remember_position: true,
            window_position: None,
        }
    }
}

impl Prefs {
    pub fn colors(&self, dark: bool) -> &Colors {
        if dark { &self.dark } else { &self.light }
    }

    pub fn colors_mut(&mut self, dark: bool) -> &mut Colors {
        if dark { &mut self.dark } else { &mut self.light }
    }

    /// `%LOCALAPPDATA%\Roch CPU` on Windows; `~/.config/RochCPU` on Linux.
    pub fn config_dir() -> Option<PathBuf> {
        #[cfg(windows)]
        let base = std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Roch CPU"));
        #[cfg(not(windows))]
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .map(|config| config.join("RochCPU"));
        base
    }

    pub fn settings_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("settings.json"))
    }

    fn legacy_theme_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("theme.txt"))
    }

    /// Loads saved preferences, falling back to legacy `theme.txt` when `settings.json` is absent.
    pub fn load() -> Self {
        let legacy_dark = Self::legacy_theme_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("dark"));
        let fallback = if legacy_dark {
            Self { theme: ThemeMode::Dark, ..Self::default() }
        } else {
            Self::default()
        };
        let Some(path) = Self::settings_path() else {
            return fallback;
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return fallback;
        };
        Self::from_json_str(&raw, fallback)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        let path = Self::settings_path().ok_or_else(|| {
            anyhow::anyhow!("No settings folder: LOCALAPPDATA (Windows) or HOME (Linux) is not set.")
        })?;
        replace_file(&path, &self.to_json_string())?;
        // Keep legacy theme.txt updated too so downgrading keeps light/dark mode.
        if let Some(legacy) = Self::legacy_theme_path() {
            let dark = self.theme.is_dark(super::win::system_dark());
            let _ = std::fs::write(legacy, if dark { "dark" } else { "light" });
        }
        Ok(())
    }

    pub fn to_json_string(&self) -> String {
        let mut out = String::from("{\n");
        out.push_str(&format!("  \"theme\": \"{}\",\n", self.theme.key()));
        out.push_str(&format!("  \"contrast\": {:.3},\n", self.contrast));
        out.push_str(&format!("  \"row_shading\": {},\n", self.row_shading));
        out.push_str(&format!("  \"font_family\": \"{}\",\n", escape_json(&self.font_family)));
        out.push_str(&format!("  \"text_delta\": {:.2},\n", self.text_delta));
        out.push_str(&format!("  \"row_delta\": {:.2},\n", self.row_delta));
        out.push_str(&format!("  \"bold_headings\": {},\n", self.bold_headings));
        out.push_str(&format!("  \"ui_scale\": {:.3},\n", self.ui_scale));
        out.push_str(&format!("  \"corner_radius\": {:.2},\n", self.corner_radius));
        out.push_str(&format!("  \"always_on_top\": {},\n", self.always_on_top));
        out.push_str(&format!("  \"opacity\": {:.3},\n", self.opacity));
        out.push_str(&format!("  \"refresh_ms\": {},\n", self.refresh_ms));
        out.push_str(&format!("  \"show_footer_links\": {},\n", self.show_footer_links));
        out.push_str(&format!("  \"show_cpu_telemetry\": {},\n", self.show_cpu_telemetry));
        out.push_str(&format!("  \"remember_position\": {},\n", self.remember_position));
        if let Some((x, y)) = self.window_position {
            out.push_str(&format!("  \"window_x\": {x},\n  \"window_y\": {y},\n"));
        }
        out.push_str("  \"light\": {\n");
        write_colors_json(&mut out, &self.light);
        out.push_str("  },\n");
        out.push_str("  \"dark\": {\n");
        write_colors_json(&mut out, &self.dark);
        out.push_str("  }\n");
        out.push_str("}\n");
        out
    }

    pub fn from_json_str(raw: &str, fallback: Self) -> Self {
        let mut p = fallback;
        let Ok(JsonVal::Obj(root)) = parse_json(raw) else {
            return p;
        };
        if let Some(t) = json_str(&root, "theme").and_then(ThemeMode::from_key) {
            p.theme = t;
        }
        if let Some(v) = json_f32(&root, "contrast") {
            p.contrast = v.clamp(-1.0, 1.0);
        }
        if let Some(v) = json_bool(&root, "row_shading") {
            p.row_shading = v;
        }
        if let Some(v) = json_str(&root, "font_family")
            && !v.trim().is_empty()
        {
            p.font_family = v.chars().take(128).collect();
        }
        if let Some(v) = json_f32(&root, "text_delta") {
            p.text_delta = v.clamp(TEXT_DELTA_RANGE.0, TEXT_DELTA_RANGE.1);
        }
        if let Some(v) = json_f32(&root, "row_delta") {
            p.row_delta = v.clamp(ROW_DELTA_RANGE.0, ROW_DELTA_RANGE.1);
        }
        if let Some(v) = json_bool(&root, "bold_headings") {
            p.bold_headings = v;
        }
        if let Some(v) = json_f32(&root, "ui_scale") {
            p.ui_scale = v.clamp(SCALE_RANGE.0, SCALE_RANGE.1);
        }
        if let Some(v) = json_f32(&root, "corner_radius") {
            p.corner_radius = v.clamp(RADIUS_RANGE.0, RADIUS_RANGE.1);
        }
        if let Some(v) = json_bool(&root, "always_on_top") {
            p.always_on_top = v;
        }
        if let Some(v) = json_f32(&root, "opacity") {
            p.opacity = v.clamp(OPACITY_RANGE.0, OPACITY_RANGE.1);
        }
        if let Some(v) = json_f32(&root, "refresh_ms") {
            p.refresh_ms = (v.round() as i64).clamp(REFRESH_RANGE.0 as i64, REFRESH_RANGE.1 as i64) as u32;
        }
        if let Some(v) = json_bool(&root, "show_footer_links") {
            p.show_footer_links = v;
        }
        if let Some(v) = json_bool(&root, "show_cpu_telemetry") {
            p.show_cpu_telemetry = v;
        }
        if let Some(v) = json_bool(&root, "remember_position") {
            p.remember_position = v;
        }
        if let (Some(x), Some(y)) = (json_f32(&root, "window_x"), json_f32(&root, "window_y")) {
            p.window_position = Some((x.round() as i32, y.round() as i32));
        }
        if let Some(JsonVal::Obj(map)) = root.iter().find(|(k, _)| k == "light").map(|(_, v)| v) {
            apply_colors_json(&mut p.light, map);
        }
        if let Some(JsonVal::Obj(map)) = root.iter().find(|(k, _)| k == "dark").map(|(_, v)| v) {
            apply_colors_json(&mut p.dark, map);
        }
        p
    }
}

fn write_colors_json(out: &mut String, colors: &Colors) {
    for (i, (role, _)) in COLOR_ROLES.iter().enumerate() {
        let comma = if i + 1 < COLOR_ROLES.len() { "," } else { "" };
        out.push_str(&format!("    \"{role}\": \"{}\"{comma}\n", hex(colors.get(role))));
    }
}

fn apply_colors_json(colors: &mut Colors, map: &[(String, JsonVal)]) {
    for (role, _) in COLOR_ROLES {
        if let Some(c) = json_str(map, role).and_then(parse_hex) {
            colors.set(role, c);
        }
    }
}

/// Puts `text` at `path` whole or not at all: a full disk or a lost process halfway through the
/// file would take every setting with it.
fn replace_file(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    // Through a symlink, as a dotfiles folder leaves one, to the file itself.
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = target.with_file_name(name);
    let written = std::fs::write(&temporary, text).and_then(|()| std::fs::rename(&temporary, &target));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

// ------------------------------------------------------------------ contrast math (shared with Roch GPU / Viewer)
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let blend = |x: u8, y: u8| ((x as f32) + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(blend(a.r(), b.r()), blend(a.g(), b.g()), blend(a.b(), b.b()))
}

pub fn luminance(color: Color32) -> f32 {
    let channel = |v: u8| {
        let c = v as f32 / 255.0;
        if c <= 0.03928 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

pub fn apply_contrast(foreground: Color32, background: Color32, amount: f32) -> Color32 {
    if amount > 0.0 {
        let target = if luminance(background) > 0.5 { Color32::BLACK } else { Color32::WHITE };
        mix(foreground, target, amount * 0.85)
    } else if amount < 0.0 {
        mix(foreground, background, -amount * 0.6)
    } else {
        foreground
    }
}

pub fn text_on(background: Color32) -> Color32 {
    if luminance(background) > 0.45 { Color32::BLACK } else { Color32::WHITE }
}

// ------------------------------------------------------------------ minimal JSON parser (no extra deps)
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr,
    Obj(Vec<(String, JsonVal)>),
}

fn json_str<'a>(obj: &'a [(String, JsonVal)], key: &str) -> Option<&'a str> {
    obj.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
        JsonVal::Str(s) => Some(s.as_str()),
        _ => None,
    })
}

fn json_bool(obj: &[(String, JsonVal)], key: &str) -> Option<bool> {
    obj.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
        JsonVal::Bool(b) => Some(*b),
        _ => None,
    })
}

fn json_f32(obj: &[(String, JsonVal)], key: &str) -> Option<f32> {
    obj.iter().find(|(k, _)| k == key).and_then(|(_, v)| match v {
        JsonVal::Num(n) if n.is_finite() => Some(*n as f32),
        _ => None,
    })
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

fn parse_json(src: &str) -> Result<JsonVal, ()> {
    let mut p = Parser { bytes: src.as_bytes(), pos: 0 };
    p.skip_ws();
    p.value()
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn value(&mut self) -> Result<JsonVal, ()> {
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(JsonVal::Str),
            b't' => self.literal(b"true").map(|_| JsonVal::Bool(true)),
            b'f' => self.literal(b"false").map(|_| JsonVal::Bool(false)),
            b'n' => self.literal(b"null").map(|_| JsonVal::Null),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(()),
        }
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), ()> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn number(&mut self) -> Result<JsonVal, ()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        slice.parse::<f64>().map(JsonVal::Num).map_err(|_| ())
    }

    fn string(&mut self) -> Result<String, ()> {
        if self.peek() != Some(b'"') {
            return Err(());
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or(())?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            if self.pos + 4 > self.bytes.len() {
                                return Err(());
                            }
                            let hex_str = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4]).map_err(|_| ())?;
                            self.pos += 4;
                            let code = u32::from_str_radix(hex_str, 16).map_err(|_| ())?;
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                        _ => return Err(()),
                    }
                }
                _ => {
                    // Decode UTF-8 sequence starting at self.pos - 1.
                    let start = self.pos - 1;
                    let rest = std::str::from_utf8(&self.bytes[start..]).map_err(|_| ())?;
                    let ch = rest.chars().next().ok_or(())?;
                    out.push(ch);
                    self.pos = start + ch.len_utf8();
                }
            }
        }
        Err(())
    }

    fn array(&mut self) -> Result<JsonVal, ()> {
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Arr);
        }
        loop {
            let _ = self.value()?;
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr);
                }
                _ => return Err(()),
            }
        }
    }

    fn object(&mut self) -> Result<JsonVal, ()> {
        self.pos += 1;
        let mut map = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(());
            }
            self.pos += 1;
            let val = self.value()?;
            map.push((key, val));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_position_round_trips_and_an_older_file_has_none() {
        let old = Prefs::from_json_str("{\"opacity\": 1.0}", Prefs::default());
        assert!(old.remember_position);
        assert_eq!(old.window_position, None);
        let moved = Prefs { window_position: Some((-1800, 125)), remember_position: false, ..Prefs::default() };
        let back = Prefs::from_json_str(&moved.to_json_string(), Prefs::default());
        assert_eq!((back.window_position, back.remember_position), (Some((-1800, 125)), false));
    }

    #[test]
    fn round_trip_keeps_every_preference() {
        let mut prefs = Prefs {
            theme: ThemeMode::System,
            contrast: 0.45,
            row_shading: true,
            font_family: "Cascadia Mono".into(),
            text_delta: 2.5,
            row_delta: 4.0,
            bold_headings: false,
            ui_scale: 1.25,
            corner_radius: 6.0,
            always_on_top: true,
            opacity: 0.85,
            refresh_ms: 500,
            show_footer_links: false,
            show_cpu_telemetry: false,
            ..Prefs::default()
        };
        prefs.dark.accent = rgb(0x123456);
        prefs.light.value = rgb(0x0B5CAD);
        let json = prefs.to_json_string();
        let parsed = Prefs::from_json_str(&json, Prefs::default());
        assert_eq!(parsed, prefs);
    }

    #[test]
    fn bad_values_clamp_or_fall_back() {
        let raw = r##"{
            "theme": "invalid",
            "ui_scale": 9.0,
            "contrast": -5.0,
            "refresh_ms": 10,
            "opacity": 0.05,
            "font_family": "   ",
            "light": { "text": "#zzzzzz", "value": "00ff00" }
        }"##;
        let parsed = Prefs::from_json_str(raw, Prefs::default());
        assert_eq!(parsed.theme, ThemeMode::Light);
        assert_eq!(parsed.ui_scale, SCALE_RANGE.1);
        assert_eq!(parsed.contrast, -1.0);
        assert_eq!(parsed.refresh_ms, REFRESH_RANGE.0);
        assert_eq!(parsed.opacity, OPACITY_RANGE.0);
        assert_eq!(parsed.font_family, DEFAULT_FONT);
        assert_eq!(parsed.light.text, Color32::BLACK);
        assert_eq!(parsed.light.value, rgb(0x00FF00));
    }

    #[test]
    fn hex_and_contrast_helpers_work() {
        assert_eq!(hex(rgb(0xD0343A)), "#D0343A");
        assert_eq!(parse_hex("#d0343a"), Some(rgb(0xD0343A)));
        assert_eq!(parse_hex("12345"), None);
        let gray = rgb(0x808080);
        assert!(luminance(apply_contrast(gray, Color32::WHITE, 1.0)) < luminance(gray));
        assert!(luminance(apply_contrast(gray, Color32::BLACK, 1.0)) > luminance(gray));
    }
}
