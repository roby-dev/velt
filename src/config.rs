use crate::safe_file::{read_if_exists, replace_user_text};
use crate::theme::Rgb;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;

pub const DEFAULT_FONT_SIZE: f32 = 15.0;
pub const MIN_FONT_SIZE: f32 = 11.0;
pub const MAX_FONT_SIZE: f32 = 26.0;

pub const DEFAULT_BG_TERMINAL: Rgb = Rgb::new(17, 19, 26);
pub const DEFAULT_SYNTAX_COMMAND: Rgb = Rgb::new(137, 220, 235);
pub const DEFAULT_SYNTAX_FLAG: Rgb = Rgb::new(250, 179, 135);

/// Full curated color theme preset selectable in 1 click from Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePreset {
    pub name: &'static str,
    pub accent: Rgb,
    pub bg_terminal: Rgb,
    pub syntax_command: Rgb,
    pub syntax_flag: Rgb,
}

pub const THEME_PRESETS: &[ThemePreset] = &[
    ThemePreset {
        name: "Velt Violet",
        accent: Rgb::new(0xA8, 0x8B, 0xD6),
        bg_terminal: Rgb::new(17, 19, 26),
        syntax_command: Rgb::new(137, 220, 235),
        syntax_flag: Rgb::new(250, 179, 135),
    },
    ThemePreset {
        name: "Tokyo Night",
        accent: Rgb::new(0x7A, 0xA2, 0xF7),
        bg_terminal: Rgb::new(26, 27, 38),
        syntax_command: Rgb::new(125, 207, 255),
        syntax_flag: Rgb::new(255, 158, 100),
    },
    ThemePreset {
        name: "Catppuccin",
        accent: Rgb::new(0xCB, 0xA6, 0xF7),
        bg_terminal: Rgb::new(30, 30, 46),
        syntax_command: Rgb::new(137, 220, 235),
        syntax_flag: Rgb::new(249, 226, 175),
    },
    ThemePreset {
        name: "Nord",
        accent: Rgb::new(0x88, 0xC0, 0xD0),
        bg_terminal: Rgb::new(46, 52, 64),
        syntax_command: Rgb::new(143, 188, 187),
        syntax_flag: Rgb::new(208, 135, 112),
    },
    ThemePreset {
        name: "Gruvbox",
        accent: Rgb::new(0xFA, 0xBD, 0x2F),
        bg_terminal: Rgb::new(29, 32, 33),
        syntax_command: Rgb::new(142, 192, 124),
        syntax_flag: Rgb::new(254, 128, 25),
    },
];

/// Curated accent swatches shown in the Settings panel (includes #A88BD6).
pub const PRESET_ACCENTS: &[(&str, Rgb)] = &[
    ("Violet", Rgb::new(0xA8, 0x8B, 0xD6)),
    ("Sky", Rgb::new(0x56, 0xB6, 0xF5)),
    ("Mint", Rgb::new(0xA6, 0xE3, 0xA1)),
    ("Peach", Rgb::new(0xFA, 0xB3, 0x87)),
    ("Rose", Rgb::new(0xF3, 0x8B, 0xA8)),
    ("Teal", Rgb::new(0x94, 0xE2, 0xD5)),
    ("Gold", Rgb::new(0xF9, 0xE2, 0xAF)),
    ("Indigo", Rgb::new(0x89, 0xB4, 0xFA)),
];

/// Parses `#RRGGBB`, `RRGGBB`, `#RGB`, or `RGB` into an `Rgb` color.
pub fn parse_hex_color(input: &str) -> Option<Rgb> {
    let s = input.trim().trim_start_matches('#');
    if !s.is_ascii() {
        return None;
    }
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some(Rgb::new(r, g, b))
        }
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&s[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&s[2..3], 16).ok()? * 17;
            Some(Rgb::new(r, g, b))
        }
        _ => None,
    }
}

pub fn format_hex_color(c: Rgb) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r, c.g, c.b)
}

/// Curated editor presets cycled in Settings (`None` = OS default folder open).
pub const EDITOR_PRESETS: &[(&str, Option<&str>)] = &[
    ("Folder (Default)", None),
    ("VS Code (code)", Some("code")),
    ("Cursor (cursor)", Some("cursor")),
    ("Windsurf", Some("windsurf")),
    ("Zed (zed)", Some("zed")),
    ("Sublime (subl)", Some("subl")),
];

/// Persistent user preferences stored locally in `config.ini` (zero dependencies).
#[derive(Debug, Clone, PartialEq)]
pub struct UserConfig {
    pub path: Option<PathBuf>,
    pub accent: Option<Rgb>,
    pub bg_terminal: Rgb,
    pub syntax_command: Rgb,
    pub syntax_flag: Rgb,
    pub font_name: Option<String>,
    pub font_size: f32,
    pub editor: Option<String>,
    pub plugin_agy: bool,
    pub plugin_claude: bool,
    pub plugin_codex: bool,
    /// Each setting as last loaded or saved here. The ones that differ were changed in this
    /// window; a missing one is always written.
    known: HashMap<&'static str, String>,
    unreadable: Option<String>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            path: None,
            accent: None,
            bg_terminal: DEFAULT_BG_TERMINAL,
            syntax_command: DEFAULT_SYNTAX_COMMAND,
            syntax_flag: DEFAULT_SYNTAX_FLAG,
            font_name: None,
            font_size: DEFAULT_FONT_SIZE,
            editor: None,
            plugin_agy: false,
            plugin_claude: false,
            plugin_codex: false,
            known: HashMap::new(),
            unreadable: None,
        }
    }
}

impl UserConfig {
    pub fn load_default() -> Self {
        match default_config_path() {
            Some(path) => Self::load_from_path(path),
            None => Self::default(),
        }
    }

    /// Loads `path`. If it exists but cannot be read the defaults apply, and
    /// [`Self::take_unreadable`] tells why.
    pub fn load_from_path(path: PathBuf) -> Self {
        let mut cfg = Self::default();
        match read_if_exists(&path) {
            Ok(bytes) => cfg.parse(&bytes.unwrap_or_default()),
            Err(e) => cfg.unreadable = Some(e.to_string()),
        }
        cfg.path = Some(path);
        cfg.known = cfg.entries().into_iter().collect();
        cfg
    }

    /// Why the saved settings could not be read at launch, once.
    pub fn take_unreadable(&mut self) -> Option<String> {
        self.unreadable.take()
    }

    fn parse(&mut self, bytes: &[u8]) {
        for raw_line in String::from_utf8_lossy(bytes).lines() {
            let line = raw_line.trim();
            let damaged = line.contains(char::REPLACEMENT_CHARACTER);
            if line.is_empty() || line.starts_with('#') || damaged {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                self.set(key.trim(), value.trim());
            }
        }
    }

    fn set(&mut self, key: &str, val: &str) {
        match key {
            "accent" => {
                if val.is_empty() || val.eq_ignore_ascii_case("auto") {
                    self.accent = None;
                } else if let Some(c) = parse_hex_color(val) {
                    self.accent = Some(c);
                }
            }
            "bg_terminal" => {
                if let Some(c) = parse_hex_color(val) {
                    self.bg_terminal = c;
                }
            }
            "syntax_command" => {
                if let Some(c) = parse_hex_color(val) {
                    self.syntax_command = c;
                }
            }
            "syntax_flag" => {
                if let Some(c) = parse_hex_color(val) {
                    self.syntax_flag = c;
                }
            }
            "font_name" => {
                if val.is_empty() || val.eq_ignore_ascii_case("auto") {
                    self.font_name = None;
                } else {
                    self.font_name = Some(val.to_string());
                }
            }
            "font_size" => {
                if let Ok(sz) = val.parse::<f32>() {
                    if sz.is_finite() {
                        self.font_size = sz.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
                    }
                }
            }
            "editor" => {
                if val.is_empty() || val.eq_ignore_ascii_case("auto") {
                    self.editor = None;
                } else {
                    self.editor = Some(val.to_string());
                }
            }
            "plugin_agy" => self.plugin_agy = val.eq_ignore_ascii_case("true"),
            "plugin_claude" => self.plugin_claude = val.eq_ignore_ascii_case("true"),
            "plugin_codex" => self.plugin_codex = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    /// Every setting as written to the file, in order.
    fn entries(&self) -> [(&'static str, String); 10] {
        let or_auto = |value: Option<String>| value.unwrap_or_else(|| "auto".to_string());
        [
            ("accent", or_auto(self.accent.map(format_hex_color))),
            ("bg_terminal", format_hex_color(self.bg_terminal)),
            ("syntax_command", format_hex_color(self.syntax_command)),
            ("syntax_flag", format_hex_color(self.syntax_flag)),
            ("font_name", or_auto(self.font_name.clone())),
            (
                "font_size",
                format!("{:.1}", self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)),
            ),
            ("editor", or_auto(self.editor.clone())),
            ("plugin_agy", self.plugin_agy.to_string()),
            ("plugin_claude", self.plugin_claude.to_string()),
            ("plugin_codex", self.plugin_codex.to_string()),
        ]
    }

    pub fn apply_preset(&mut self, preset: &ThemePreset) {
        self.accent = Some(preset.accent);
        self.bg_terminal = preset.bg_terminal;
        self.syntax_command = preset.syntax_command;
        self.syntax_flag = preset.syntax_flag;
        // The whole theme was chosen, even the colors this window already had
        for key in ["accent", "bg_terminal", "syntax_command", "syntax_flag"] {
            self.known.remove(key);
        }
    }

    pub fn reset_to_defaults(&mut self) {
        let path = self.path.clone();
        *self = Self {
            path,
            ..Self::default()
        };
    }

    /// Saves the settings changed in this window and keeps the rest as they are on disk, where
    /// another window may have changed them. Nothing is written if the file cannot be read.
    pub fn save(&mut self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let on_disk = read_if_exists(path)?;
        let current = self.entries();
        let mut merged = current.clone();
        if let Some(bytes) = &on_disk {
            // A setting the file lacks, or that is not valid there, keeps the value in use
            let mut saved = self.clone();
            saved.parse(bytes);
            for ((key, value), (_, saved_value)) in merged.iter_mut().zip(saved.entries()) {
                if self.known.get(key) == Some(value) {
                    *value = saved_value;
                }
            }
        }
        let mut text = String::from("# Velt user preferences\n");
        for (key, value) in &merged {
            text.push_str(&format!("{key}={value}\n"));
        }
        replace_user_text(path, on_disk.as_deref(), &text)?;
        self.known = current.into_iter().collect();
        Ok(())
    }
}

pub fn default_config_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("my-warp").join("config.ini"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join(".my-warp").join("config.ini"))
            })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join("my-warp")
                .join("config.ini")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join(".config")
                .join("my-warp")
                .join("config.ini")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn parses_hex_colors_with_and_without_hash() {
        assert_eq!(parse_hex_color("#a88BD6"), Some(Rgb::new(0xA8, 0x8B, 0xD6)));
        assert_eq!(parse_hex_color("A88BD6"), Some(Rgb::new(0xA8, 0x8B, 0xD6)));
        assert_eq!(parse_hex_color("#f0a"), Some(Rgb::new(0xFF, 0x00, 0xAA)));
        assert_eq!(parse_hex_color("not-hex"), None);
        assert_eq!(format_hex_color(Rgb::new(0xA8, 0x8B, 0xD6)), "#A88BD6");
    }

    #[test]
    fn parse_hex_color_rejects_non_ascii_without_panic() {
        assert_eq!(parse_hex_color("ña"), None); // 3 bytes, non-ASCII
        assert_eq!(parse_hex_color("ééé"), None); // 6 bytes, non-ASCII
        assert_eq!(parse_hex_color("#ñññ"), None); // 6 bytes after '#'
    }

    #[test]
    fn saves_and_reloads_user_config() {
        let dir = std::env::temp_dir().join("my_warp_cfg_test");
        let path = dir.join("config.ini");
        let _ = fs::remove_file(&path);

        let mut cfg = UserConfig::load_from_path(path.clone());
        cfg.accent = parse_hex_color("#a88BD6");
        cfg.bg_terminal = Rgb::new(12, 14, 20);
        cfg.font_name = Some("Consolas".to_string());
        cfg.font_size = 17.0;
        cfg.save().expect("save config");

        let reloaded = UserConfig::load_from_path(path.clone());
        assert_eq!(reloaded.accent, Some(Rgb::new(0xA8, 0x8B, 0xD6)));
        assert_eq!(reloaded.bg_terminal, Rgb::new(12, 14, 20));
        assert_eq!(reloaded.font_name.as_deref(), Some("Consolas"));
        assert_eq!(reloaded.font_size, 17.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ignores_non_finite_font_size_in_config() {
        let dir = std::env::temp_dir().join("my_warp_cfg_nan_test");
        let path = dir.join("config.ini");
        let _ = fs::create_dir_all(&dir);
        fs::write(&path, "font_size=NaN\n").expect("write nan config");

        let cfg = UserConfig::load_from_path(path.clone());
        assert!(cfg.font_size.is_finite());
        assert_eq!(cfg.font_size, DEFAULT_FONT_SIZE);

        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_file(name: &str, content: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velt-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.ini");
        fs::write(&path, content).unwrap();
        path
    }

    const ACCENT: Option<Rgb> = Some(Rgb::new(0x11, 0x22, 0x33));

    #[test]
    fn damaged_line_only_costs_that_setting() {
        let original = b"accent=#112233\nfont_name=Caf\xe9 Mono\nfont_size=17.0\nplugin_agy=true\n";
        let path = temp_file("damaged", original);
        let mut cfg = UserConfig::load_from_path(path.clone());
        assert_eq!((cfg.accent, cfg.font_size, cfg.plugin_agy), (ACCENT, 17.0, true));
        assert_eq!(cfg.font_name, None);

        cfg.font_size = 18.0;
        cfg.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.accent, saved.font_size, saved.plugin_agy), (ACCENT, 18.0, true));
        assert_eq!(fs::read(path.with_extension("ini.damaged")).unwrap(), original);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn file_locked_at_startup_keeps_its_settings() {
        let path = temp_file("locked", b"accent=#112233\nplugin_agy=true\n");
        let held = fs::File::options().read(true).write(true).open(&path).unwrap();
        held.lock().unwrap();
        let mut cfg = UserConfig::load_from_path(path.clone());
        assert!(cfg.take_unreadable().is_some());
        cfg.font_size = 18.0;
        assert!(cfg.save().is_err());
        drop(held);
        cfg.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.accent, saved.font_size, saved.plugin_agy), (ACCENT, 18.0, true));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn windows_keep_each_others_changes() {
        let path = temp_file("windows", b"plugin_agy=true\n");
        let mut first = UserConfig::load_from_path(path.clone());
        let mut second = UserConfig::load_from_path(path.clone());
        first.font_size = 18.0;
        first.save().unwrap();
        second.accent = ACCENT;
        second.save().unwrap();
        second.editor = Some("zed".to_string());
        second.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.accent, saved.font_size, saved.plugin_agy), (ACCENT, 18.0, true));
        assert_eq!(saved.editor.as_deref(), Some("zed"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn presets_and_reset_replace_what_another_window_saved() {
        let path = temp_file("reset", b"");
        let mut first = UserConfig::load_from_path(path.clone());
        let mut second = UserConfig::load_from_path(path.clone());
        let preset = &THEME_PRESETS[1];
        second.apply_preset(preset);
        second.save().unwrap();
        first.accent = ACCENT;
        first.bg_terminal = Rgb::new(1, 2, 3);
        first.font_size = 18.0;
        first.save().unwrap();

        second.apply_preset(preset);
        second.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.accent, saved.bg_terminal), (Some(preset.accent), preset.bg_terminal));
        assert_eq!(saved.font_size, 18.0);

        second.reset_to_defaults();
        second.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.accent, saved.font_size), (None, DEFAULT_FONT_SIZE));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn failed_save_is_reported_and_can_be_repeated() {
        let path = temp_file("failed", b"plugin_agy=true\n");
        let mut cfg = UserConfig::load_from_path(path.clone());
        cfg.font_size = 18.0;
        let blocker = path.with_extension("ini.tmp");
        fs::create_dir(&blocker).unwrap();
        assert!(cfg.save().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"plugin_agy=true\n");
        fs::remove_dir(&blocker).unwrap();
        cfg.save().unwrap();
        let saved = UserConfig::load_from_path(path.clone());
        assert_eq!((saved.font_size, saved.plugin_agy), (18.0, true));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn settings_missing_on_disk_keep_the_values_in_use() {
        let full = b"accent=#112233\nfont_size=17.0\nplugin_agy=true\n";
        let utf16: Vec<u8> = "accent=#445566\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let contents: [&[u8]; 4] = [
            b"",
            b"accent=#112233\nfont_si",
            b"accent=oops\nfont_size=big\nplugin_agy=true\n",
            &utf16,
        ];
        for content in contents {
            let path = temp_file("missing", full);
            let mut cfg = UserConfig::load_from_path(path.clone());
            fs::write(&path, content).unwrap();
            cfg.editor = Some("zed".to_string());
            cfg.save().unwrap();
            let saved = UserConfig::load_from_path(path.clone());
            assert_eq!(
                (saved.accent, saved.font_size, saved.plugin_agy),
                (ACCENT, 17.0, true),
                "{content:?}"
            );
            assert_eq!(saved.editor.as_deref(), Some("zed"));
            let _ = fs::remove_dir_all(path.parent().unwrap());
        }
    }
}
