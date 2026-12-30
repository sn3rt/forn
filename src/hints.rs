//! Keyboard hint mode (URLs, file paths with `:line`, git commit SHAs) and
//! helper utilities for opening links and shell-escaping dropped paths.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use crate::config::{Action, KeyCombo};

// ------------------------------------------------------------ GPU Drop Picker

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropActionKind {
    Copy,
    Move,
    Symlink,
    PastePath,
    Cd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DropActionItem {
    pub kind: DropActionKind,
    pub key: char,
    pub label: &'static str,
    pub detail: &'static str,
}

/// Resulting action produced when the user picks an item from the GPU drop modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropExecution {
    /// Send via bracketed paste (`encode_paste`) so shells & TUIs like `fex` detect a drop.
    Paste { payload: String, count: usize },
    /// Insert a command for review without submitting it.
    Command { cmd: String },
}

const DROP_ACTIONS: [DropActionItem; 5] = [
    DropActionItem {
        kind: DropActionKind::Copy,
        key: 'c',
        label: "Copy here",
        detail: "cp -ri ... .",
    },
    DropActionItem {
        kind: DropActionKind::Move,
        key: 'm',
        label: "Move here",
        detail: "mv -i ... .",
    },
    DropActionItem {
        kind: DropActionKind::Symlink,
        key: 'l',
        label: "Symlink here",
        detail: "ln -s ... .",
    },
    DropActionItem {
        kind: DropActionKind::PastePath,
        key: 'p',
        label: "Paste path(s)",
        detail: "insert / forward",
    },
    DropActionItem {
        kind: DropActionKind::Cd,
        key: 'd',
        label: "cd to folder",
        detail: "change dir",
    },
];

/// Lightweight modal state for the GPU drag-and-drop action picker.
#[derive(Debug, Default)]
pub struct DropPicker {
    pub active: bool,
    pub paths: Vec<String>,
    pub selected: usize,
}

impl DropPicker {
    pub fn open(&mut self, paths: Vec<String>) {
        if paths.is_empty() {
            return;
        }
        self.paths = paths;
        self.selected = 0;
        self.active = true;
    }

    pub fn cancel(&mut self) {
        self.active = false;
    }

    /// Drop cached paths once any fade-out animation has completed.
    pub fn clear_paths(&mut self) {
        self.paths.clear();
        self.selected = 0;
    }

    pub fn actions(&self) -> &'static [DropActionItem] {
        &DROP_ACTIONS
    }

    pub fn header(&self) -> String {
        if self.paths.len() == 1 {
            let p = Path::new(&self.paths[0]);
            let name = p
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.paths[0]);
            let mut clipped: String = name.chars().take(28).collect();
            if name.chars().count() > 28 {
                clipped.push('…');
            }
            format!("Drop: {clipped}")
        } else {
            format!("Drop: {} items", self.paths.len())
        }
    }

    pub fn move_up(&mut self) {
        let len = DROP_ACTIONS.len();
        self.selected = if self.selected == 0 {
            len - 1
        } else {
            self.selected - 1
        };
    }

    pub fn move_down(&mut self) {
        self.selected = (self.selected + 1) % DROP_ACTIONS.len();
    }

    pub fn confirm(&mut self) -> Option<DropExecution> {
        self.execute_index(self.selected)
    }

    pub fn select_key(&mut self, ch: char) -> Option<DropExecution> {
        let lower = ch.to_ascii_lowercase();
        let idx = DROP_ACTIONS.iter().position(|a| a.key == lower)?;
        self.execute_index(idx)
    }

    pub fn execute_index(&mut self, idx: usize) -> Option<DropExecution> {
        let action = *DROP_ACTIONS.get(idx)?;
        if !self.active || self.paths.is_empty() {
            return None;
        }
        let paths = self.paths.clone();
        self.active = false;

        let count = paths.len();
        let escaped_list = paths
            .iter()
            .map(|p| shell_escape_path(p))
            .collect::<Vec<_>>()
            .join(" ");

        match action.kind {
            DropActionKind::Copy => Some(DropExecution::Command {
                cmd: format!("cp -ri -- {escaped_list} ."),
            }),
            DropActionKind::Move => Some(DropExecution::Command {
                cmd: format!("mv -i -- {escaped_list} ."),
            }),
            DropActionKind::Symlink => Some(DropExecution::Command {
                cmd: format!("ln -s -- {escaped_list} ."),
            }),
            DropActionKind::PastePath => Some(DropExecution::Paste {
                payload: format!("{escaped_list} "),
                count,
            }),
            DropActionKind::Cd => {
                let first = Path::new(&paths[0]);
                let target = if first.is_dir() {
                    first.to_string_lossy().into_owned()
                } else {
                    first
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| paths[0].clone())
                };
                let esc = shell_escape_path(&target);
                Some(DropExecution::Command {
                    cmd: format!("cd -- {esc}"),
                })
            }
        }
    }
}

// ------------------------------------------------------------ GPU Help Overlay

#[derive(Debug, Clone)]
pub struct HelpEntry {
    pub shortcut: String,
    pub label: String,
    /// `Some(action)` for interactive keybindings (Enter/click runs it); `None` for mouse tips.
    pub action: Option<Action>,
}

/// Interactive GPU shortcuts & command cheatsheet modal (`Ctrl+Shift+?`).
#[derive(Debug, Default)]
pub struct HelpOverlay {
    pub active: bool,
    pub entries: Vec<HelpEntry>,
    pub selected: usize,
    pub scroll: usize,
}

impl HelpOverlay {
    pub fn open(&mut self, keys: &HashMap<KeyCombo, Action>) {
        // Group duplicate bindings that map to the exact same built-in action
        // (e.g. `ctrl+shift+?` + `ctrl+shift+/` or `ctrl+shift+=` + `ctrl+shift++`).
        let mut grouped: Vec<(u8, String, String, Action)> = Vec::new();

        for (combo, action) in keys {
            let shortcut = combo.display();
            let prefer_rank = |s: &str| -> u8 {
                if s.ends_with("+?") || s == "?" || s.ends_with("+=") || s == "=" {
                    0
                } else {
                    1
                }
            };
            if let Some(existing) = grouped.iter_mut().find(|(_, _, _, a)| a == action) {
                let new_r = prefer_rank(&shortcut);
                let old_r = prefer_rank(&existing.1);
                if new_r < old_r || (new_r == old_r && shortcut < existing.1) {
                    existing.1 = shortcut;
                }
            } else {
                grouped.push((
                    action.sort_order(),
                    shortcut,
                    action.label(),
                    action.clone(),
                ));
            }
        }

        grouped.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

        let mut entries: Vec<HelpEntry> = grouped
            .into_iter()
            .map(|(_, shortcut, label, action)| HelpEntry {
                shortcut,
                label,
                action: Some(action),
            })
            .collect();

        for (shortcut, label) in [
            ("Shift+Drag", "Select text inside multiplexers"),
            ("Shift+Alt+Drag", "Rectangular / block selection"),
            ("Drag edge", "Auto-scroll selection into history"),
            ("Ctrl+Click", "Open OSC 8 link or URL"),
            ("Drop file(s)", "Open Copy / Move / Symlink / cd picker"),
        ] {
            entries.push(HelpEntry {
                shortcut: shortcut.to_string(),
                label: label.to_string(),
                action: None,
            });
        }

        self.entries = entries;
        self.selected = 0;
        self.scroll = 0;
        self.active = true;
    }

    pub fn close(&mut self) {
        self.active = false;
    }

    /// Free cached entries once the close fade-out animation finishes.
    pub fn clear_entries(&mut self) {
        self.entries.clear();
        self.selected = 0;
        self.scroll = 0;
    }

    pub fn clamp_scroll(&mut self, max_visible: usize) {
        let vis = max_visible.max(1);
        let max_scroll = self.entries.len().saturating_sub(vis);
        self.scroll = self.scroll.min(max_scroll);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + vis {
            self.scroll = self.selected + 1 - vis;
        }
    }

    pub fn move_up(&mut self, max_visible: usize) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = if self.selected == 0 {
            self.entries.len() - 1
        } else {
            self.selected - 1
        };
        self.clamp_scroll(max_visible);
    }

    pub fn move_down(&mut self, max_visible: usize) {
        if self.entries.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.entries.len();
        self.clamp_scroll(max_visible);
    }

    pub fn scroll_by(&mut self, delta: isize, max_visible: usize) {
        if self.entries.is_empty() {
            return;
        }
        let vis = max_visible.max(1);
        let max_scroll = self.entries.len().saturating_sub(vis);
        self.scroll = if delta < 0 {
            self.scroll.saturating_sub(delta.unsigned_abs())
        } else {
            (self.scroll + delta as usize).min(max_scroll)
        };
        // Keep selected row within visible window when scrolling with mouse wheel.
        if self.selected < self.scroll {
            self.selected = self.scroll;
        } else if self.selected >= self.scroll + vis {
            self.selected = (self.scroll + vis - 1).min(self.entries.len() - 1);
        }
    }

    pub fn confirm(&mut self) -> Option<Action> {
        self.select_index(self.selected)
    }

    pub fn select_index(&mut self, idx: usize) -> Option<Action> {
        let action = self.entries.get(idx)?.action.clone()?;
        self.active = false;
        Some(action)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintKind {
    Url,
    Path,
    GitSha,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hint {
    pub label: String,
    pub row: u16,
    pub start_col: u16,
    pub end_col: u16,
    pub text: String,
    pub kind: HintKind,
}

#[derive(Debug, Default)]
pub struct HintMode {
    pub active: bool,
    pub typed: String,
    pub hints: Vec<Hint>,
}

impl HintMode {
    pub fn activate(&mut self, lines: &[String]) {
        self.active = true;
        self.typed.clear();
        self.hints = extract_hints(lines);
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.typed.clear();
        self.hints.clear();
    }

    /// Feed a typed lowercase ASCII letter. Returns `Some(Hint)` when a unique
    /// hint label is matched, or `None` while still disambiguating.
    pub fn push_char(&mut self, ch: char) -> Option<Hint> {
        let lower = ch.to_ascii_lowercase();
        if !lower.is_ascii_alphabetic() {
            return None;
        }
        self.typed.push(lower);
        if let Some(exact) = self.hints.iter().find(|h| h.label == self.typed).cloned() {
            self.cancel();
            return Some(exact);
        }
        // If no hint starts with `typed`, cancel cleanly.
        if !self.hints.iter().any(|h| h.label.starts_with(&self.typed)) {
            self.cancel();
        }
        None
    }

    pub fn pop_char(&mut self) {
        self.typed.pop();
    }

    pub fn visible_hints(&self) -> Vec<&Hint> {
        self.hints
            .iter()
            .filter(|h| h.label.starts_with(&self.typed))
            .collect()
    }
}

const HINT_ALPHABET: &[u8] = b"asdfghjklqwertyuiopzxcvbnm";

fn make_labels(count: usize) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let n = HINT_ALPHABET.len();
    if count <= n {
        return HINT_ALPHABET[..count]
            .iter()
            .map(|&b| (b as char).to_string())
            .collect();
    }
    // Use 2-letter prefix-free codes when more than 26 hints are visible.
    let mut labels = Vec::with_capacity(count);
    'outer: for &a in HINT_ALPHABET {
        for &b in HINT_ALPHABET {
            labels.push(format!("{}{}", a as char, b as char));
            if labels.len() == count {
                break 'outer;
            }
        }
    }
    labels
}

/// Scan visible terminal rows for URLs, file paths (`src/main.rs:42`), and git SHAs.
pub fn extract_hints(lines: &[String]) -> Vec<Hint> {
    let mut raw: Vec<(u16, u16, u16, String, HintKind)> = Vec::new();

    for (row_idx, line) in lines.iter().enumerate() {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut i = 0;
        while i < chars.len() {
            if chars[i].1.is_whitespace() {
                i += 1;
                continue;
            }
            let start_i = i;
            while i < chars.len() && !chars[i].1.is_whitespace() {
                i += 1;
            }
            let byte_start = chars[start_i].0;
            let byte_end = if i < chars.len() {
                chars[i].0
            } else {
                line.len()
            };
            let token = &line[byte_start..byte_end];
            let (trim_l, trimmed) = trim_surrounding(token);
            if trimmed.is_empty() {
                continue;
            }
            let col_start = (start_i + trim_l) as u16;
            let col_end =
                col_start.saturating_add(trimmed.chars().count().saturating_sub(1) as u16);

            if let Some(kind) = classify_token(trimmed) {
                raw.push((
                    row_idx as u16,
                    col_start,
                    col_end,
                    trimmed.to_string(),
                    kind,
                ));
            }
        }
    }

    let labels = make_labels(raw.len());
    raw.into_iter()
        .zip(labels)
        .map(|((row, start_col, end_col, text, kind), label)| Hint {
            label,
            row,
            start_col,
            end_col,
            text,
            kind,
        })
        .collect()
}

fn trim_surrounding(tok: &str) -> (usize, &str) {
    let mut s = tok;
    let mut trimmed_left = 0usize;
    while let Some(first) = s.chars().next() {
        if matches!(first, '(' | '[' | '{' | '<' | '"' | '\'' | '`') {
            s = &s[first.len_utf8()..];
            trimmed_left += 1;
        } else {
            break;
        }
    }
    while let Some(last) = s.chars().last() {
        if matches!(
            last,
            ')' | ']' | '}' | '>' | '"' | '\'' | '`' | ',' | ';' | '.' | '!' | '?'
        ) {
            s = &s[..s.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    (trimmed_left, s)
}

fn classify_token(s: &str) -> Option<HintKind> {
    if (s.starts_with("https://") || s.starts_with("http://") || s.starts_with("file://"))
        && s.len() > 10
    {
        return Some(HintKind::Url);
    }

    // File path with `/` and a reasonable filename or `:line` suffix (e.g. `src/main.rs:42`).
    if s.contains('/') && !s.starts_with("//") && s.len() >= 3 {
        let base = s.split(':').next().unwrap_or(s);
        let has_valid_chars = base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '~' | '+'));
        if has_valid_chars && base.chars().any(|c| c.is_ascii_alphanumeric()) {
            return Some(HintKind::Path);
        }
    }

    // Git commit SHA: 7..=40 lowercase hex chars with at least one digit and one a-f letter.
    if (7..=40).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b.is_ascii_digit())
        && s.bytes().any(|b| (b'a'..=b'f').contains(&b))
    {
        return Some(HintKind::GitSha);
    }

    None
}

/// Launch `xdg-open` detached to open a clicked or hinted URL.
pub fn open_url(url: &str) {
    let _ = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Shell-escape a dropped file path cleanly for insertion into the PTY.
pub fn shell_escape_path(path: &str) -> String {
    if !path.is_empty()
        && path.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b':')
        })
    {
        return path.to_string();
    }
    let escaped = path.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Only local absolute file paths may enter the shell command picker.
/// Reject the entire drop if a filename cannot be represented safely.
pub fn parse_uri_list(raw: &str) -> Vec<String> {
    raw.lines()
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|line| {
            let rest = line.strip_prefix("file://")?;
            let path = rest
                .strip_prefix("localhost/")
                .map_or_else(|| rest.strip_prefix('/'), Some)?;
            let mut bytes = path.bytes();
            let mut out = vec![b'/'];
            while let Some(b) = bytes.next() {
                if b == b'%' {
                    let hi = char::from(bytes.next()?).to_digit(16)?;
                    let lo = char::from(bytes.next()?).to_digit(16)?;
                    out.push((hi * 16 + lo) as u8);
                } else {
                    out.push(b);
                }
            }
            let path = String::from_utf8(out).ok()?;
            (!path.chars().any(char::is_control)).then_some(path)
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_urls_paths_and_git_shas() {
        let lines = vec![
            "See https://github.com/termworks/hexe, and src/main.rs:42!".to_string(),
            "commit 573c4a21e02311ae87844af26b6a7a179f82858e ok".to_string(),
        ];
        let hints = extract_hints(&lines);
        assert_eq!(hints.len(), 3);
        assert_eq!(hints[0].kind, HintKind::Url);
        assert_eq!(hints[0].text, "https://github.com/termworks/hexe");
        assert_eq!(hints[1].kind, HintKind::Path);
        assert_eq!(hints[1].text, "src/main.rs:42");
        assert_eq!(hints[2].kind, HintKind::GitSha);
        assert_eq!(hints[2].text, "573c4a21e02311ae87844af26b6a7a179f82858e");
    }

    #[test]
    fn parses_uri_list_and_shell_escapes_paths() {
        let uris =
            parse_uri_list("# comment\r\nfile:///home/user/my%20file.png\r\nfile:///tmp/a.txt\r\n");
        assert_eq!(uris, vec!["/home/user/my file.png", "/tmp/a.txt"]);
        assert_eq!(shell_escape_path("/tmp/a.txt"), "/tmp/a.txt");
        assert_eq!(
            shell_escape_path("/home/user/my file.png"),
            "'/home/user/my file.png'"
        );
    }

    #[test]
    fn rejects_remote_malformed_and_control_character_drops() {
        for bad in [
            "file://other/tmp/a",
            "https://example.org",
            "file:///a%0Ab",
            "file:///a%1B",
            "file:///%FF",
            "file:///truncated%",
        ] {
            assert!(parse_uri_list(&format!("file:///ok\n{bad}")).is_empty());
        }
        assert_eq!(parse_uri_list("file://localhost/tmp/a%27b"), ["/tmp/a'b"]);
    }

    #[test]
    fn drop_picker_builds_copy_move_symlink_paste_and_cd_commands() {
        let mut picker = DropPicker::default();
        picker.open(vec!["/tmp/hello world.txt".into()]);
        assert!(picker.active);
        assert_eq!(picker.header(), "Drop: hello world.txt");

        assert_eq!(
            picker.select_key('c'),
            Some(DropExecution::Command {
                cmd: "cp -ri -- '/tmp/hello world.txt' .".into(),
            })
        );
        assert!(!picker.active);

        picker.open(vec!["/tmp/a".into(), "/tmp/b".into()]);
        assert_eq!(picker.header(), "Drop: 2 items");
        picker.move_down(); // Move
        assert_eq!(
            picker.confirm(),
            Some(DropExecution::Command {
                cmd: "mv -i -- /tmp/a /tmp/b .".into(),
            })
        );

        picker.open(vec!["/tmp/a".into()]);
        assert_eq!(
            picker.select_key('p'),
            Some(DropExecution::Paste {
                payload: "/tmp/a ".into(),
                count: 1,
            })
        );

        picker.open(vec!["/tmp/file.txt".into()]);
        assert_eq!(
            picker.select_key('d'),
            Some(DropExecution::Command {
                cmd: "cd -- /tmp".into(),
            })
        );
    }

    #[test]
    fn help_overlay_lists_deduplicated_shortcuts_and_mouse_tips() {
        let cfg = crate::config::Config::default();
        let mut help = HelpOverlay::default();
        help.open(&cfg.keys);
        assert!(help.active);

        // Aliases (`ctrl+shift+?` + `ctrl+shift+/`, `ctrl+shift+=` + `ctrl+shift++`) deduplicate cleanly.
        let help_rows: Vec<_> = help
            .entries
            .iter()
            .filter(|e| e.action == Some(Action::ToggleHelp))
            .collect();
        assert_eq!(help_rows.len(), 1);
        assert_eq!(help_rows[0].shortcut, "Ctrl+Shift+?");

        // Smart actions and mouse gesture tips are present.
        assert!(
            help.entries
                .iter()
                .any(|e| e.action == Some(Action::HintMode))
        );
        assert!(
            help.entries
                .iter()
                .any(|e| e.action == Some(Action::CopyLastOutput))
        );
        assert!(
            help.entries
                .iter()
                .any(|e| e.action.is_none() && e.shortcut == "Shift+Drag")
        );

        // Confirming an executable row closes the overlay and returns the action.
        let act = help.confirm();
        assert_eq!(act, Some(Action::HintMode));
        assert!(!help.active);
    }
}
