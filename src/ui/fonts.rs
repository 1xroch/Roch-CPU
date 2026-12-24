//! Installed system fonts, for the Settings window's font picker.
//!
//! On Windows, enumerates HKLM and HKCU `SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts`
//! directly through Win32 (`windows-sys`) with no extra crate dependencies. On Linux, queries
//! `fc-list`. Monospace families are sorted first to match Roch GPU and Roch Viewer.

#[cfg(any(windows, test))]
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Family {
    pub name: String,
    pub regular: PathBuf,
    pub bold: Option<PathBuf>,
    pub monospace: bool,
}

const MONOSPACE: &[&str] = &[
    "Consolas",
    "Cascadia Mono",
    "Cascadia Code",
    "Courier New",
    "Lucida Console",
    "Lucida Sans Typewriter",
    "JetBrains Mono",
    "Fira Code",
    "Fira Mono",
    "Source Code Pro",
    "Hack",
    "DejaVu Sans Mono",
    "Roboto Mono",
    "Ubuntu Mono",
    "Inconsolata",
    "IBM Plex Mono",
    "Noto Sans Mono",
    "Liberation Mono",
    "SimSun-ExtB",
    "MS Gothic",
];

pub const DEFAULT_FONT_LABEL: &str = if cfg!(windows) {
    "Consolas (default)"
} else {
    "System monospace (default)"
};

#[cfg(any(windows, test))]
const STYLE_WORDS: &[&str] = &[
    "Regular",
    "Bold",
    "Italic",
    "Oblique",
    "Light",
    "Semilight",
    "SemiLight",
    "Semibold",
    "SemiBold",
    "Medium",
    "Black",
    "Thin",
    "ExtraLight",
    "ExtraBold",
    "Heavy",
    "Condensed",
    "Narrow",
];

#[cfg(any(windows, test))]
const TWO_WORD_STYLES: &[(&str, &str)] = &[
    ("Extra", "Light"),
    ("Extra", "Bold"),
    ("Semi", "Light"),
    ("Semi", "Bold"),
    ("Ultra", "Light"),
    ("Ultra", "Bold"),
];

#[cfg(any(windows, test))]
fn split_name(entry: &str) -> (String, String) {
    let base = entry.split(" (").next().unwrap_or(entry).trim();
    let mut family: Vec<&str> = base.split(' ').collect();
    let mut style: Vec<&str> = Vec::new();
    while family.len() > 1 {
        if family.len() > 2
            && let [.., a, b] = family.as_slice()
            && TWO_WORD_STYLES.iter().any(|(x, y)| x.eq_ignore_ascii_case(a) && y.eq_ignore_ascii_case(b))
        {
            let b = family.pop().unwrap();
            let a = family.pop().unwrap();
            style.insert(0, b);
            style.insert(0, a);
        } else if STYLE_WORDS.iter().any(|w| w.eq_ignore_ascii_case(family[family.len() - 1])) {
            style.insert(0, family.pop().unwrap());
        } else {
            break;
        }
    }
    (family.join(" "), style.join(" "))
}

#[cfg(any(windows, test))]
fn font_path(value: &str, fonts_dir: &Path) -> PathBuf {
    let path = PathBuf::from(value);
    if path.is_absolute() { path } else { fonts_dir.join(path) }
}

fn is_font_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref(),
        Some("ttf") | Some("otf") | Some("ttc")
    )
}

#[cfg(any(windows, test))]
pub fn families_from_entries(entries: &[(String, String)], fonts_dir: &Path) -> Vec<Family> {
    let mut regular: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut bold: BTreeMap<String, PathBuf> = BTreeMap::new();
    for (name, value) in entries {
        let name = name.split(" & ").next().unwrap_or(name);
        let path = font_path(value, fonts_dir);
        if !is_font_file(&path) {
            continue;
        }
        let (family, style) = split_name(name);
        if family.is_empty() {
            continue;
        }
        match style.as_str() {
            "" | "Regular" => {
                regular.entry(family).or_insert(path);
            }
            "Bold" => {
                bold.entry(family).or_insert(path);
            }
            _ => {}
        }
    }
    let mut families: Vec<Family> = regular
        .into_iter()
        .map(|(name, path)| Family {
            monospace: MONOSPACE.iter().any(|m| m.eq_ignore_ascii_case(&name)),
            bold: bold.get(&name).cloned(),
            regular: path,
            name,
        })
        .collect();
    families.sort_by(|a, b| {
        b.monospace
            .cmp(&a.monospace)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    families
}

#[cfg(windows)]
fn read_registry_fonts(root: windows_sys::Win32::System::Registry::HKEY, fonts_dir: &Path) -> Vec<(String, String)> {
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegEnumValueW, RegOpenKeyExW,
    };

    let subkey: Vec<u16> = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Fonts"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut hkey: HKEY = std::ptr::null_mut();
    // SAFETY: NUL-terminated UTF-16 subkey; hkey receives an open registry handle on success.
    if unsafe { RegOpenKeyExW(root, subkey.as_ptr(), 0, KEY_READ, &mut hkey) } != ERROR_SUCCESS {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut index = 0u32;
    let mut name_buf = vec![0u16; 512];
    let mut data_buf = vec![0u8; 1024];
    loop {
        let mut name_len = name_buf.len() as u32;
        let mut data_len = data_buf.len() as u32;
        let mut val_type = 0u32;
        // SAFETY: buffers are valid and sized according to name_len / data_len.
        let status = unsafe {
            RegEnumValueW(
                hkey,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null_mut(),
                &mut val_type,
                data_buf.as_mut_ptr(),
                &mut data_len,
            )
        };
        index += 1;
        if status == ERROR_NO_MORE_ITEMS {
            break;
        }
        if status == ERROR_MORE_DATA {
            continue;
        }
        if status != ERROR_SUCCESS || (val_type != REG_SZ && val_type != REG_EXPAND_SZ) {
            continue;
        }
        let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
        let wide_len = (data_len as usize) / 2;
        let mut wide = Vec::with_capacity(wide_len);
        for chunk in data_buf[..wide_len * 2].chunks_exact(2) {
            wide.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        while wide.last() == Some(&0) {
            wide.pop();
        }
        let value = String::from_utf16_lossy(&wide);
        if !value.is_empty() {
            out.push((name, font_path(&value, fonts_dir).to_string_lossy().into_owned()));
        }
    }
    // SAFETY: closing the handle opened by RegOpenKeyExW above.
    unsafe { RegCloseKey(hkey) };
    out
}

#[cfg(windows)]
pub fn installed_families() -> Vec<Family> {
    static CACHE: std::sync::OnceLock<Vec<Family>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
            let system_dir =
                PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into())).join("Fonts");
            let user_dir =
                PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Fonts");
            let mut entries = read_registry_fonts(HKEY_LOCAL_MACHINE, &system_dir);
            entries.extend(read_registry_fonts(HKEY_CURRENT_USER, &user_dir));
            families_from_entries(&entries, &system_dir)
        })
        .clone()
}

#[cfg(any(not(windows), test))]
pub fn families_from_fc_list(listing: &str) -> Vec<Family> {
    use std::collections::BTreeMap as Map;
    let mut found: Map<String, (Option<PathBuf>, Option<PathBuf>, bool)> = Map::new();
    for line in listing.lines() {
        let mut fields = line.split('\t');
        let (Some(family), Some(style), Some(spacing), Some(file)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = PathBuf::from(file);
        if family.is_empty() || !is_font_file(&path) {
            continue;
        }
        let entry = found.entry(family.to_string()).or_default();
        // An emoji font is fixed width too, and has no letters to set a table in.
        let has_letters = fields.next().is_some_and(|languages| languages.split('|').any(|l| l == "en"));
        entry.2 |= has_letters && spacing.parse::<i32>().is_ok_and(|s| s >= 90);
        if style.is_empty()
            || style.eq_ignore_ascii_case("Regular")
            || style.eq_ignore_ascii_case("Book")
            || style.eq_ignore_ascii_case("Normal")
            || style.eq_ignore_ascii_case("Roman")
        {
            entry.0.get_or_insert(path);
        } else if style.eq_ignore_ascii_case("Bold") {
            entry.1.get_or_insert(path);
        }
    }
    let mut families: Vec<Family> = found
        .into_iter()
        .filter_map(|(name, (regular, bold, fixed))| {
            let monospace = fixed || MONOSPACE.iter().any(|m| m.eq_ignore_ascii_case(&name));
            Some(Family { regular: regular?, bold, monospace, name })
        })
        .collect();
    families.sort_by(|a, b| {
        b.monospace
            .cmp(&a.monospace)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    families
}

#[cfg(not(windows))]
pub fn installed_families() -> Vec<Family> {
    static CACHE: std::sync::OnceLock<Vec<Family>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let listing = std::process::Command::new("fc-list")
                .env("LC_ALL", "C")
                .args(["--format", "%{family[0]}\t%{style[0]}\t%{spacing}\t%{file}\t%{lang}\n"])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                .unwrap_or_default();
            families_from_fc_list(&listing)
        })
        .clone()
}

pub fn find_family(name: &str) -> Option<Family> {
    installed_families()
        .into_iter()
        .find(|f| f.name.eq_ignore_ascii_case(name) && f.regular.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_split_and_monospace_sorts_first() {
        assert_eq!(split_name("Consolas Bold (TrueType)"), ("Consolas".into(), "Bold".into()));
        assert_eq!(split_name("Cascadia Code SemiBold (TrueType)"), ("Cascadia Code".into(), "SemiBold".into()));
        let dir = Path::new(r"C:\Windows\Fonts");
        let entries = vec![
            ("Arial (TrueType)".into(), "arial.ttf".into()),
            ("Consolas (TrueType)".into(), "consola.ttf".into()),
            ("Consolas Bold (TrueType)".into(), "consolab.ttf".into()),
        ];
        let families = families_from_entries(&entries, dir);
        assert_eq!(families.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(), vec!["Consolas", "Arial"]);
        assert_eq!(families[0].bold.as_deref(), Some(dir.join("consolab.ttf").as_path()));
    }

    #[test]
    fn only_a_font_with_letters_counts_as_fixed_width() {
        let families = families_from_fc_list(
            "Adwaita Mono\tRegular\t100\t/f/AdwaitaMono-Regular.ttf\tde|en|fr\n\
             Adwaita Mono\tBold\t100\t/f/AdwaitaMono-Bold.ttf\tde|en|fr\n\
             Noto Color Emoji\tRegular\t100\t/f/NotoColorEmoji.ttf\tund-zsye\n\
             Liberation Sans\tRegular\t\t/f/LiberationSans-Regular.ttf\ten\n",
        );
        let shown: Vec<(&str, bool)> = families.iter().map(|f| (f.name.as_str(), f.monospace)).collect();
        assert_eq!(shown, [("Adwaita Mono", true), ("Liberation Sans", false), ("Noto Color Emoji", false)]);
        assert_eq!(families[0].bold.as_deref(), Some(Path::new("/f/AdwaitaMono-Bold.ttf")));
    }
}
