//! Zero-dependency XDG Desktop Portal color-scheme watcher (`dark` / `light`).
//!
//! Spawns `gdbus monitor` (if present on `$PATH`) on a lightweight background
//! thread and forwards `org.freedesktop.appearance` `color-scheme` changes into
//! `calloop` so `forn.on.color_scheme(mode)` reacts live to desktop theme flips.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;

use calloop::channel::{self, Channel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopColorScheme {
    Dark,
    Light,
}

impl DesktopColorScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// Spawn the portal watcher thread and return a `calloop` channel receiver.
/// Silently does nothing if `gdbus` or the XDG Desktop Portal is unavailable.
pub fn spawn_color_scheme_watcher() -> Channel<DesktopColorScheme> {
    let (tx, rx) = channel::channel::<DesktopColorScheme>();

    let _ = thread::Builder::new()
        .name("forn-portal".to_string())
        .spawn(move || {
            // 1. Read initial color-scheme once on startup.
            if let Ok(out) = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.freedesktop.portal.Desktop",
                    "--object-path",
                    "/org/freedesktop/portal/desktop",
                    "--method",
                    "org.freedesktop.portal.Settings.Read",
                    "org.freedesktop.appearance",
                    "color-scheme",
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                && out.status.success()
                && let Some(scheme) = parse_portal_scheme(&String::from_utf8_lossy(&out.stdout))
            {
                let _ = tx.send(scheme);
            }

            // 2. Monitor SettingChanged signals live.
            let parent = std::process::id();
            let mut monitor = Command::new("gdbus");
            // SAFETY: only Linux syscalls and allocation-free error construction
            // between fork and exec. Check for parent exit before prctl took effect.
            unsafe {
                monitor.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    if libc::getppid() as u32 != parent {
                        return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                    }
                    Ok(())
                });
            }
            let Ok(mut child) = monitor
                .args([
                    "monitor",
                    "--session",
                    "--dest",
                    "org.freedesktop.portal.Desktop",
                    "--object-path",
                    "/org/freedesktop/portal/desktop",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };

            let Some(stdout) = child.stdout.take() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };

            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if line.contains("org.freedesktop.appearance")
                    && line.contains("color-scheme")
                    && let Some(scheme) = parse_portal_scheme(&line)
                    && tx.send(scheme).is_err()
                {
                    break;
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });

    rx
}

/// Parse XDG Desktop Portal `color-scheme` uint32 value (`1` = prefer dark, `2` = prefer light).
pub fn parse_portal_scheme(text: &str) -> Option<DesktopColorScheme> {
    if text.contains("uint32 1") {
        Some(DesktopColorScheme::Dark)
    } else if text.contains("uint32 2") {
        Some(DesktopColorScheme::Light)
    } else {
        None
    }
}

/// Send a desktop notification via `notify-send` (used as fallback when unfocused
/// and no Lua handler suppresses it, or callable from Lua).
pub fn send_desktop_notification(title: &str, body: &str) {
    let summary = if title.is_empty() { "forn" } else { title };
    let mut cmd = Command::new("notify-send");
    cmd.args(["-a", "forn", "--", summary]);
    if !body.is_empty() {
        cmd.arg(body);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = thread::Builder::new()
        .name("forn-notify".into())
        .spawn(move || {
            let _ = cmd.status();
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_portal_color_scheme_values() {
        assert_eq!(
            parse_portal_scheme("(<<uint32 1>>,)"),
            Some(DesktopColorScheme::Dark)
        );
        assert_eq!(
            parse_portal_scheme(
                "SettingChanged ('org.freedesktop.appearance', 'color-scheme', <uint32 2>)"
            ),
            Some(DesktopColorScheme::Light)
        );
        assert_eq!(parse_portal_scheme("(<uint32 0>,)"), None);
    }
}
