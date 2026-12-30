use std::collections::HashMap;
use std::path::PathBuf;

/// Linear/sRGB 8-bit RGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl Rgb {
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    pub fn parse_hex(s: &str) -> Result<Self, String> {
        let hex = s.strip_prefix('#').unwrap_or(s);
        if hex.len() != 6 {
            return Err(format!("invalid hex color '{s}' (expected #RRGGBB)"));
        }
        let r =
            u8::from_str_radix(&hex[0..2], 16).map_err(|_| format!("invalid hex color '{s}'"))?;
        let g =
            u8::from_str_radix(&hex[2..4], 16).map_err(|_| format!("invalid hex color '{s}'"))?;
        let b =
            u8::from_str_radix(&hex[4..6], 16).map_err(|_| format!("invalid hex color '{s}'"))?;
        Ok(Self { r, g, b })
    }

    pub fn to_hex(self) -> String {
        format!("#{:02x}{:02x}{:02x}", self.r, self.g, self.b)
    }

    pub fn to_f32_rgba(self, alpha: f32) -> [f32; 4] {
        [
            self.r as f32 / 255.0,
            self.g as f32 / 255.0,
            self.b as f32 / 255.0,
            alpha,
        ]
    }
}

/// Route a Unicode codepoint range (inclusive) to a specific font family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolMapRule {
    pub start: u32,
    pub end: u32,
    pub family: String,
}

impl SymbolMapRule {
    pub fn contains(&self, ch: char) -> bool {
        let cp = ch as u32;
        cp >= self.start && cp <= self.end
    }

    /// Parse `"U+E000-U+F8FF"` or `"0xE000-0xF8FF"` or single `"U+2192"`.
    pub fn parse_range(spec: &str, family: String) -> Result<Self, String> {
        let parse_cp = |s: &str| -> Result<u32, String> {
            let trimmed = s.trim();
            let hex = trimmed
                .strip_prefix("U+")
                .or_else(|| trimmed.strip_prefix("u+"))
                .or_else(|| trimmed.strip_prefix("0x"))
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            u32::from_str_radix(hex, 16)
                .map_err(|_| format!("invalid Unicode codepoint '{trimmed}'"))
        };
        if let Some((a, b)) = spec.split_once('-') {
            let start = parse_cp(a)?;
            let end = parse_cp(b)?;
            if start > end {
                return Err(format!("invalid symbol_map range '{spec}': start > end"));
            }
            Ok(Self { start, end, family })
        } else {
            let cp = parse_cp(spec)?;
            Ok(Self {
                start: cp,
                end: cp,
                family,
            })
        }
    }
}

#[derive(Debug, Clone)]
pub struct FontConfig {
    pub family: String,
    pub fallback: Vec<String>,
    pub size: f32,
    pub line_height: f32,
    /// Subtle stem thickening in logical pixels via swash `embolden` (0.0 = raw outlines).
    pub thicken: f32,
    /// Alpha gamma adjustment for monochrome text masks (~1.7 matches Kitty's default).
    pub gamma: f32,
    /// Procedurally render Unicode box drawing, block elements, and Powerline glyphs
    /// to exact integer cell bounds for seamless borders.
    pub box_drawing: bool,
    /// Enable OpenType programming ligatures (`calt`, `liga`, `clig`) via `swash::shape`.
    pub ligatures: bool,
    /// Per-Unicode-range font overrides (e.g. Nerd Font icons, CJK, math).
    pub symbol_map: Vec<SymbolMapRule>,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: "monospace".to_string(),
            fallback: vec![
                "JetBrains Mono".to_string(),
                "DejaVu Sans Mono".to_string(),
                "Noto Color Emoji".to_string(),
            ],
            size: 13.0,
            line_height: 1.15,
            thicken: 0.25,
            gamma: 1.7,
            box_drawing: true,
            ligatures: true,
            symbol_map: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct IpcConfig {
    pub enabled: bool,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Debug, Clone)]
pub struct ColorConfig {
    pub foreground: Rgb,
    pub background: Rgb,
    pub cursor: Rgb,
    pub cursor_text: Rgb,
    pub selection_bg: Rgb,
    pub selection_fg: Option<Rgb>,
    pub palette: [Rgb; 16],
}

impl Default for ColorConfig {
    fn default() -> Self {
        // Clean dark palette (Tokyo Night inspired).
        Self {
            foreground: Rgb::new(0xc0, 0xca, 0xf5),
            background: Rgb::new(0x1a, 0x1b, 0x26),
            cursor: Rgb::new(0xc0, 0xca, 0xf5),
            cursor_text: Rgb::new(0x1a, 0x1b, 0x26),
            selection_bg: Rgb::new(0x33, 0x46, 0x7c),
            selection_fg: None,
            palette: [
                Rgb::new(0x15, 0x16, 0x1e), // 0 black
                Rgb::new(0xf7, 0x76, 0x8e), // 1 red
                Rgb::new(0x9e, 0xce, 0x6a), // 2 green
                Rgb::new(0xe0, 0xaf, 0x68), // 3 yellow
                Rgb::new(0x7a, 0xa2, 0xf7), // 4 blue
                Rgb::new(0xbb, 0x9a, 0xf7), // 5 magenta
                Rgb::new(0x7d, 0xcf, 0xff), // 6 cyan
                Rgb::new(0xa9, 0xb1, 0xd6), // 7 white
                Rgb::new(0x41, 0x48, 0x68), // 8 bright black
                Rgb::new(0xf7, 0x76, 0x8e), // 9 bright red
                Rgb::new(0x9e, 0xce, 0x6a), // 10 bright green
                Rgb::new(0xe0, 0xaf, 0x68), // 11 bright yellow
                Rgb::new(0x7a, 0xa2, 0xf7), // 12 bright blue
                Rgb::new(0xbb, 0x9a, 0xf7), // 13 bright magenta
                Rgb::new(0x7d, 0xcf, 0xff), // 14 bright cyan
                Rgb::new(0xc0, 0xca, 0xf5), // 15 bright white
            ],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Bar,
    Underline,
}

#[derive(Debug, Clone)]
pub struct CursorConfig {
    pub style: CursorShape,
    pub blink: bool,
}

impl Default for CursorConfig {
    fn default() -> Self {
        Self {
            style: CursorShape::Block,
            blink: false,
        }
    }
}

/// Optional Wayland `zwlr_layer_shell_v1` configuration (Quake drop-down / overlay mode).
#[derive(Debug, Clone)]
pub struct LayerConfig {
    pub anchor: LayerAnchor,
    pub width: u32,
    pub height: u32,
    pub margin: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerAnchor {
    Top,
    Bottom,
    Left,
    Right,
    Center,
}

impl LayerAnchor {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "top" => Ok(Self::Top),
            "bottom" => Ok(Self::Bottom),
            "left" => Ok(Self::Left),
            "right" => Ok(Self::Right),
            "center" | "overlay" => Ok(Self::Center),
            other => Err(format!(
                "invalid layer anchor '{other}' (expected top, bottom, left, right, or center)"
            )),
        }
    }
}

impl Default for LayerConfig {
    fn default() -> Self {
        Self {
            anchor: LayerAnchor::Top,
            width: 0,
            height: 420,
            margin: 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DropPickerMode {
    /// Always show the GPU drop-action picker (Copy / Move / Symlink / Paste / cd).
    #[default]
    Always,
    /// Show the picker only on the normal screen; pass straight through on alt-screen TUIs.
    Shell,
    /// Never show the picker; always insert dropped paths via bracketed paste.
    Never,
}

impl DropPickerMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.to_ascii_lowercase().as_str() {
            "always" | "on" | "true" => Ok(Self::Always),
            "shell" | "normal" => Ok(Self::Shell),
            "never" | "off" | "false" => Ok(Self::Never),
            other => Err(format!(
                "invalid drop_picker '{other}' (expected always, shell, or never)"
            )),
        }
    }
}

#[derive(Debug, Clone)]
pub struct WindowConfig {
    pub title: String,
    pub app_id: String,
    pub cols: u16,
    pub rows: u16,
    pub padding_x: u32,
    pub padding_y: u32,
    pub opacity: f32,
    /// Optional path to a custom WGSL post-process fragment shader.
    pub shader: Option<PathBuf>,
    /// When set, attach as a `zwlr_layer_shell_v1` surface instead of `xdg_toplevel`.
    pub layer: Option<LayerConfig>,
    /// Controls the built-in GPU drop-action picker (`always` | `shell` | `never`).
    pub drop_picker: DropPickerMode,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            title: "forn".to_string(),
            app_id: "forn".to_string(),
            cols: 100,
            rows: 30,
            padding_x: 8,
            padding_y: 8,
            opacity: 1.0,
            shader: None,
            layer: None,
            drop_picker: DropPickerMode::Always,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ShellConfig {
    pub program: Option<String>,
    pub args: Vec<String>,
    pub env: HashMap<String, String>,
    pub working_directory: Option<PathBuf>,
}

/// Built-in terminal actions bindable from Lua (`forn.action.*`) or custom Lua functions.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Copy,
    Paste,
    ReloadConfig,
    Quit,
    FontSizeDelta(f32),
    FontSizeReset,
    ScrollLines(isize),
    ScrollPageUp,
    ScrollPageDown,
    ScrollBottom,
    Search,
    JumpPrevPrompt,
    JumpNextPrompt,
    CopyLastOutput,
    OpenScrollback,
    HintMode,
    ToggleHelp,
    SendText(String),
    LuaCallback(String),
}

impl Action {
    /// Human-readable description shown in the interactive Help overlay.
    pub fn label(&self) -> String {
        match self {
            Self::HintMode => "Hint mode (URLs, paths, git SHAs)".to_string(),
            Self::Search => "Search scrollback".to_string(),
            Self::CopyLastOutput => "Copy last command output".to_string(),
            Self::OpenScrollback => "Open scrollback in $EDITOR".to_string(),
            Self::JumpPrevPrompt => "Jump to previous prompt".to_string(),
            Self::JumpNextPrompt => "Jump to next prompt".to_string(),
            Self::ScrollPageUp => "Scroll page up".to_string(),
            Self::ScrollPageDown => "Scroll page down".to_string(),
            Self::ScrollBottom => "Scroll to bottom".to_string(),
            Self::ScrollLines(n) if *n < 0 => format!("Scroll up {} line(s)", n.unsigned_abs()),
            Self::ScrollLines(n) => format!("Scroll down {n} line(s)"),
            Self::Copy => "Copy selection".to_string(),
            Self::Paste => "Paste clipboard".to_string(),
            Self::FontSizeDelta(d) if *d > 0.0 => "Increase font size".to_string(),
            Self::FontSizeDelta(_) => "Decrease font size".to_string(),
            Self::FontSizeReset => "Reset font size".to_string(),
            Self::ReloadConfig => "Reload Lua config".to_string(),
            Self::ToggleHelp => "Toggle shortcuts help".to_string(),
            Self::Quit => "Quit forn".to_string(),
            Self::SendText(t) => {
                let preview: String = t.chars().take(18).collect();
                format!("Send text: {preview:?}")
            }
            Self::LuaCallback(_) => "Custom Lua callback".to_string(),
        }
    }

    /// Grouping/ordering key for the Help overlay.
    pub fn sort_order(&self) -> u8 {
        match self {
            Self::HintMode => 1,
            Self::Search => 2,
            Self::CopyLastOutput => 3,
            Self::OpenScrollback => 4,
            Self::JumpPrevPrompt => 5,
            Self::JumpNextPrompt => 6,
            Self::ScrollPageUp => 7,
            Self::ScrollPageDown => 8,
            Self::ScrollBottom => 9,
            Self::ScrollLines(_) => 10,
            Self::Copy => 20,
            Self::Paste => 21,
            Self::FontSizeDelta(d) if *d > 0.0 => 30,
            Self::FontSizeDelta(_) => 31,
            Self::FontSizeReset => 32,
            Self::ReloadConfig => 40,
            Self::ToggleHelp => 41,
            Self::Quit => 42,
            Self::SendText(_) => 50,
            Self::LuaCallback(_) => 51,
        }
    }
}

/// Canonical modifier flags for keybinding lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KeyMods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct KeyCombo {
    pub mods: KeyMods,
    /// Lowercase canonical key name (e.g. "c", "v", "equal", "minus", "pageup", "f5").
    pub key: String,
}

impl KeyCombo {
    /// Parse a human-readable keybinding like `"ctrl+shift+c"` or `"super+equal"`.
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut mods = KeyMods::default();
        let mut key: Option<String> = None;

        for raw in spec.split('+') {
            let part = raw.trim().to_ascii_lowercase();
            if part.is_empty() {
                continue;
            }
            match part.as_str() {
                "ctrl" | "control" => mods.ctrl = true,
                "alt" | "meta" => mods.alt = true,
                "shift" => mods.shift = true,
                "super" | "logo" | "win" | "cmd" => mods.super_key = true,
                other => {
                    if key.is_some() {
                        return Err(format!("invalid key combo '{spec}': multiple keys"));
                    }
                    key = Some(normalize_key_name(other));
                }
            }
        }

        let key = key.ok_or_else(|| format!("invalid key combo '{spec}': missing key"))?;
        Ok(Self { mods, key })
    }

    /// Pretty-printed shortcut label for the Help overlay (e.g. `"Ctrl+Shift+G"`).
    pub fn display(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(5);
        if self.mods.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.mods.alt {
            parts.push("Alt".to_string());
        }
        if self.mods.shift {
            parts.push("Shift".to_string());
        }
        if self.mods.super_key {
            parts.push("Super".to_string());
        }
        let key_str = match self.key.as_str() {
            "question" => "?".to_string(),
            "slash" => "/".to_string(),
            "plus" => "+".to_string(),
            "equal" => "=".to_string(),
            "minus" => "-".to_string(),
            "pageup" => "PgUp".to_string(),
            "pagedown" => "PgDn".to_string(),
            "up" => "Up".to_string(),
            "down" => "Down".to_string(),
            "left" => "Left".to_string(),
            "right" => "Right".to_string(),
            "enter" => "Enter".to_string(),
            "escape" => "Esc".to_string(),
            "space" => "Space".to_string(),
            "backspace" => "Bksp".to_string(),
            k if k.len() == 1 => k.to_ascii_uppercase(),
            k => {
                let mut chs = k.chars();
                match chs.next() {
                    Some(first) => format!("{}{}", first.to_ascii_uppercase(), chs.as_str()),
                    None => String::new(),
                }
            }
        };
        parts.push(key_str);
        parts.join("+")
    }
}

pub fn normalize_key_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "?" | "question" => "question".to_string(),
        "/" | "slash" => "slash".to_string(),
        "+" | "plus" => "plus".to_string(),
        "=" | "equal" => "equal".to_string(),
        "-" | "minus" => "minus".to_string(),
        "page_up" | "pageup" | "prior" => "pageup".to_string(),
        "page_down" | "pagedown" | "next" => "pagedown".to_string(),
        "return" | "enter" => "enter".to_string(),
        "esc" | "escape" => "escape".to_string(),
        "space" | " " => "space".to_string(),
        "bs" | "backspace" => "backspace".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct SelectionConfig {
    /// Automatically copy selected text to the Wayland clipboard when finishing a mouse selection.
    pub copy_on_select: bool,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self {
            copy_on_select: true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CursorAnimConfig {
    pub enabled: bool,
    pub preset: kine::config::SpringPreset,
    pub duration_ms: u32,
    pub smear: bool,
    pub max_stretch: f32,
    pub velocity_scale: f32,
}

impl Default for CursorAnimConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            preset: kine::config::SpringPreset::Cursor,
            duration_ms: 140,
            smear: true,
            max_stretch: 3.5,
            velocity_scale: 0.014,
        }
    }
}

impl CursorAnimConfig {
    pub fn spring_params(&self) -> kine::spring::SpringParams {
        self.preset.to_params(self.duration_ms)
    }

    pub fn trail(&self) -> kine::effects::cursor::CursorTrail {
        kine::effects::cursor::CursorTrail {
            max_stretch: self.max_stretch.max(0.0),
            velocity_scale: self.velocity_scale.max(0.0),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AnimationConfig {
    pub enabled: bool,
    pub cursor: CursorAnimConfig,
    /// Fade/slide duration (ms) for GPU overlays (drop picker, HUD toasts). `0` = instant.
    pub overlay_ms: u32,
    /// Subtle GPU visual-bell edge/tint pulse duration (ms). `0` = disabled.
    pub bell_ms: u32,
}

impl Default for AnimationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cursor: CursorAnimConfig::default(),
            overlay_ms: 140,
            bell_ms: 180,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SecurityConfig {
    pub confirm_paste: bool,
    pub confirm_close: bool,
    pub osc52_write: ClipboardPolicy,
    pub kitty_file: bool,
    pub kitty_shm: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardPolicy {
    Allow,
    Ask,
    Deny,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            confirm_paste: true,
            confirm_close: true,
            osc52_write: ClipboardPolicy::Ask,
            kitty_file: false,
            kitty_shm: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub security: SecurityConfig,
    pub font: FontConfig,
    pub colors: ColorConfig,
    pub cursor: CursorConfig,
    pub selection: SelectionConfig,
    pub animations: AnimationConfig,
    pub window: WindowConfig,
    pub shell: ShellConfig,
    pub ipc: IpcConfig,
    pub scrollback: usize,
    pub kitty_graphics_limit: usize,
    pub keys: HashMap<KeyCombo, Action>,
}

impl Default for Config {
    fn default() -> Self {
        let mut keys = HashMap::new();
        let defaults = [
            ("ctrl+shift+c", Action::Copy),
            ("ctrl+shift+v", Action::Paste),
            ("ctrl+shift+r", Action::ReloadConfig),
            ("ctrl+shift+equal", Action::FontSizeDelta(1.0)),
            ("ctrl+shift+plus", Action::FontSizeDelta(1.0)),
            ("ctrl+shift+minus", Action::FontSizeDelta(-1.0)),
            ("ctrl+shift+0", Action::FontSizeReset),
            ("shift+pageup", Action::ScrollPageUp),
            ("shift+pagedown", Action::ScrollPageDown),
            ("ctrl+shift+f", Action::Search),
            ("ctrl+shift+up", Action::JumpPrevPrompt),
            ("ctrl+shift+down", Action::JumpNextPrompt),
            ("ctrl+shift+g", Action::CopyLastOutput),
            ("ctrl+shift+e", Action::OpenScrollback),
            ("ctrl+shift+h", Action::HintMode),
            ("ctrl+shift+question", Action::ToggleHelp),
            ("ctrl+shift+slash", Action::ToggleHelp),
        ];
        for (spec, action) in defaults {
            if let Ok(combo) = KeyCombo::parse(spec) {
                keys.insert(combo, action);
            }
        }

        Self {
            security: SecurityConfig::default(),
            font: FontConfig::default(),
            colors: ColorConfig::default(),
            cursor: CursorConfig::default(),
            selection: SelectionConfig::default(),
            animations: AnimationConfig::default(),
            window: WindowConfig::default(),
            shell: ShellConfig::default(),
            ipc: IpcConfig::default(),
            scrollback: 10_000,
            kitty_graphics_limit: 64 * 1024 * 1024, // 64 MiB
            keys,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors() {
        assert_eq!(
            Rgb::parse_hex("#1a1b26").unwrap(),
            Rgb::new(0x1a, 0x1b, 0x26)
        );
        assert_eq!(Rgb::parse_hex("ff0080").unwrap(), Rgb::new(255, 0, 128));
        assert!(Rgb::parse_hex("#fff").is_err());
        assert!(Rgb::parse_hex("#zzzzzz").is_err());
    }

    #[test]
    fn parses_key_combos() {
        let c = KeyCombo::parse("Ctrl+Shift+C").unwrap();
        assert!(c.mods.ctrl && c.mods.shift && !c.mods.alt);
        assert_eq!(c.key, "c");

        let p = KeyCombo::parse("shift+page_up").unwrap();
        assert!(p.mods.shift);
        assert_eq!(p.key, "pageup");
        assert_eq!(p.display(), "Shift+PgUp");

        let q = KeyCombo::parse("ctrl+shift+?").unwrap();
        assert!(q.mods.ctrl && q.mods.shift);
        assert_eq!(q.key, "question");
        assert_eq!(q.display(), "Ctrl+Shift+?");
    }
}
