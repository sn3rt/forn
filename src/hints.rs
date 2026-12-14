//! Keyboard hint mode (URLs, file paths with `:line`, git commit SHAs) and
//! helper utilities for opening links and shell-escaping dropped paths.

use std::process::{Command, Stdio};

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
            let col_end = col_start.saturating_add(trimmed.chars().count().saturating_sub(1) as u16);

            if let Some(kind) = classify_token(trimmed) {
                raw.push((row_idx as u16, col_start, col_end, trimmed.to_string(), kind));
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
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+' | b':'))
    {
        return path.to_string();
    }
    let escaped = path.replace('\'', "'\\''");
    format!("'{escaped}'")
}

/// Parse a `text/uri-list` payload dropped via Wayland DnD into local file paths / URIs.
pub fn parse_uri_list(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(|line| {
            if let Some(rest) = line.strip_prefix("file://") {
                // Strip optional `localhost` hostname prefix (`file://localhost/path` or `file:///path`).
                let path = if let Some(stripped) = rest.strip_prefix("localhost/") {
                    format!("/{stripped}")
                } else {
                    rest.to_string()
                };
                percent_decode(&path)
            } else {
                line.to_string()
            }
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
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
        let uris = parse_uri_list("# comment\r\nfile:///home/user/my%20file.png\r\nfile:///tmp/a.txt\r\n");
        assert_eq!(uris, vec!["/home/user/my file.png", "/tmp/a.txt"]);
        assert_eq!(shell_escape_path("/tmp/a.txt"), "/tmp/a.txt");
        assert_eq!(
            shell_escape_path("/home/user/my file.png"),
            "'/home/user/my file.png'"
        );
    }
}
