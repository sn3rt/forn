use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

use crate::config::ShellConfig;

const MAX_PENDING_INPUT: usize = 16 * 1024 * 1024;

/// Non-blocking Linux PTY owning the master file descriptor and child PID.
pub struct Pty {
    master: OwnedFd,
    child_pid: libc::pid_t,
    write_buf: VecDeque<u8>,
}

impl Pty {
    pub fn spawn(
        shell: &ShellConfig,
        cols: u16,
        rows: u16,
        cell_w: u16,
        cell_h: u16,
        forn_socket: Option<&Path>,
    ) -> io::Result<Self> {
        let mut master_fd: RawFd = -1;
        let mut slave_fd: RawFd = -1;

        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols.saturating_mul(cell_w),
            ws_ypixel: rows.saturating_mul(cell_h),
        };

        // SAFETY: Valid pointers to stack locals; openpty allocates a PTY pair.
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }

        // Set CLOEXEC and NONBLOCK on master before fork so child never inherits master.
        set_cloexec(master_fd)?;
        set_nonblock(master_fd)?;

        let (program, argv) = resolve_command(shell)?;
        let c_program = CString::new(program.as_str())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in shell program"))?;
        let mut c_args: Vec<CString> = Vec::with_capacity(argv.len() + 1);
        c_args.push(c_program.clone());
        for arg in &argv {
            c_args.push(
                CString::new(arg.as_str())
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in shell arg"))?,
            );
        }
        let mut c_argv_ptrs: Vec<*const libc::c_char> =
            c_args.iter().map(|s| s.as_ptr()).collect();
        c_argv_ptrs.push(std::ptr::null());

        let c_cwd = shell
            .working_directory
            .as_deref()
            .and_then(|p| CString::new(p.as_os_str().as_encoded_bytes()).ok());

        let extra_env = build_env_pairs(&shell.env, forn_socket)?;

        // SAFETY: Single-threaded startup (or only safe async-signal-safe calls in child).
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            let err = io::Error::last_os_error();
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(err);
        }

        if pid == 0 {
            // Child process: detach from parent session, attach slave as controlling TTY.
            unsafe {
                libc::close(master_fd);
                if libc::setsid() < 0 {
                    libc::_exit(1);
                }
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                    libc::_exit(1);
                }
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }

                // Unblock all signals and reset default signal handlers inherited from parent.
                let mut empty_set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut empty_set);
                libc::sigprocmask(libc::SIG_SETMASK, &empty_set, std::ptr::null_mut());
                for sig in [
                    libc::SIGCHLD,
                    libc::SIGHUP,
                    libc::SIGINT,
                    libc::SIGQUIT,
                    libc::SIGTERM,
                    libc::SIGALRM,
                    libc::SIGPIPE,
                ] {
                    libc::signal(sig, libc::SIG_DFL);
                }

                if let Some(ref cwd) = c_cwd {
                    let _ = libc::chdir(cwd.as_ptr());
                }

                for (k, v) in &extra_env {
                    libc::setenv(k.as_ptr(), v.as_ptr(), 1);
                }

                libc::execvp(c_program.as_ptr(), c_argv_ptrs.as_ptr());
                libc::_exit(127);
            }
        }

        // Parent process: close slave side and wrap master in OwnedFd.
        unsafe {
            libc::close(slave_fd);
        }
        let master = unsafe { OwnedFd::from_raw_fd(master_fd) };

        Ok(Self {
            master,
            child_pid: pid,
            write_buf: VecDeque::new(),
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }

    pub fn has_foreground_job(&self) -> bool {
        // SAFETY: master is a live PTY fd. The shell owns its own process group.
        let foreground = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        foreground > 0 && foreground != self.child_pid
    }

    pub fn resize(&self, cols: u16, rows: u16, cell_w: u16, cell_h: u16) -> io::Result<()> {
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: cols.saturating_mul(cell_w),
            ws_ypixel: rows.saturating_mul(cell_h),
        };
        let rc = unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Non-blocking read from the PTY master into `buf`.
    /// Returns `Ok(0)` on `WouldBlock`, `Err(UnexpectedEof)` on hangup/EIO.
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe {
            libc::read(
                self.master.as_raw_fd(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n > 0 {
            Ok(n as usize)
        } else if n == 0 {
            Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pty eof"))
        } else {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EAGAIN | libc::EINTR) => Ok(0),
                Some(libc::EIO) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pty closed")),
                _ => Err(err),
            }
        }
    }

    /// Enqueue bytes to write to the PTY and attempt an immediate non-blocking flush.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if data.len() > MAX_PENDING_INPUT - self.write_buf.len() {
            return Err(io::Error::other("PTY input queue limit exceeded"));
        }
        self.write_buf.extend(data);
        self.flush()
    }

    /// Flush any queued output bytes without blocking the event loop.
    pub fn flush(&mut self) -> io::Result<()> {
        while !self.write_buf.is_empty() {
            let (front, _) = self.write_buf.as_slices();
            // SAFETY: front is a valid contiguous slice for the duration of write.
            let n = unsafe {
                libc::write(self.master.as_raw_fd(), front.as_ptr().cast(), front.len())
            };
            if n > 0 {
                self.write_buf.drain(..n as usize);
            } else {
                let err = io::Error::last_os_error();
                if n < 0 && matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EINTR)) {
                    return Ok(());
                }
                // A failed write must not keep the retry timer active forever.
                self.write_buf.clear();
                return Err(if n == 0 { io::ErrorKind::WriteZero.into() } else { err });
            }
        }
        Ok(())
    }

    pub fn has_pending_write(&self) -> bool {
        !self.write_buf.is_empty()
    }

    /// Non-blocking check for whether the child shell has exited.
    pub fn try_wait(&mut self) -> Option<i32> {
        if self.child_pid <= 0 {
            return Some(0);
        }
        let mut status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        if res == self.child_pid {
            self.child_pid = 0;
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                0
            };
            Some(code)
        } else {
            None
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.child_pid > 0 {
            unsafe {
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut status = 0;
                let _ = libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            }
        }
    }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn resolve_command(shell: &ShellConfig) -> io::Result<(String, Vec<String>)> {
    if let Some(ref prog) = shell.program {
        return Ok((prog.clone(), shell.args.clone()));
    }
    if let Ok(sh) = std::env::var("SHELL")
        && !sh.is_empty()
        && Path::new(&sh).exists()
    {
        return Ok((sh, shell.args.clone()));
    }
    Ok(("/bin/sh".to_string(), shell.args.clone()))
}

fn build_env_pairs(
    user_env: &HashMap<String, String>,
    forn_socket: Option<&Path>,
) -> io::Result<Vec<(CString, CString)>> {
    let mut env: HashMap<String, String> = HashMap::new();
    // Use xterm-ghostty if terminfo is present, otherwise xterm-256color for universal compat.
    let term = if terminfo_exists("xterm-ghostty") {
        "xterm-ghostty"
    } else {
        "xterm-256color"
    };
    env.insert("TERM".to_string(), term.to_string());
    env.insert("COLORTERM".to_string(), "truecolor".to_string());
    env.insert("TERM_PROGRAM".to_string(), "forn".to_string());
    env.insert(
        "TERM_PROGRAM_VERSION".to_string(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    if let Some(sock) = forn_socket {
        env.insert(
            "FORN_SOCKET".to_string(),
            sock.to_string_lossy().into_owned(),
        );
    }

    for (k, v) in user_env {
        env.insert(k.clone(), v.clone());
    }

    let mut out = Vec::with_capacity(env.len());
    for (k, v) in env {
        let ck = CString::new(k)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in env key"))?;
        let cv = CString::new(v)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in env value"))?;
        out.push((ck, cv));
    }
    Ok(out)
}

fn terminfo_exists(name: &str) -> bool {
    let Some(first) = name.chars().next() else {
        return false;
    };
    let hex = format!("{:x}", first as u32);
    let dirs = [
        "/usr/share/terminfo",
        "/lib/terminfo",
        "/etc/terminfo",
    ];
    for base in dirs {
        let p1 = Path::new(base).join(first.to_string()).join(name);
        let p2 = Path::new(base).join(&hex).join(name);
        if p1.is_file() || p2.is_file() {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Duration, Instant};

    #[test]
    fn oversized_input_is_rejected_without_partial_delivery() {
        let shell = ShellConfig {
            program: Some("/bin/sh".into()),
            args: vec!["-c".into(), "read line".into()],
            ..Default::default()
        };
        let mut pty = Pty::spawn(&shell, 80, 24, 8, 16, None).unwrap();
        assert!(pty.write(&vec![0; MAX_PENDING_INPUT + 1]).is_err());
        assert!(!pty.has_pending_write());
    }

    #[test]
    fn spawns_command_and_reads_output() {
        let shell = ShellConfig {
            program: Some("/bin/sh".to_string()),
            args: vec!["-c".to_string(), "printf 'hello-forn\\n'".to_string()],
            ..Default::default()
        };
        let mut pty = Pty::spawn(&shell, 80, 24, 8, 16, None).unwrap();
        let mut collected = Vec::new();
        let mut buf = [0u8; 256];
        let deadline = Instant::now() + Duration::from_secs(3);

        while Instant::now() < deadline {
            match pty.read(&mut buf) {
                Ok(0) => {
                    if pty.try_wait().is_some() && !collected.is_empty() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Ok(n) => collected.extend_from_slice(&buf[..n]),
                Err(_) => break,
            }
        }

        let text = String::from_utf8_lossy(&collected);
        assert!(text.contains("hello-forn"), "unexpected output: {text:?}");
    }

    #[test]
    fn ctrl_c_interrupts_cat_in_pty() {
        let shell = ShellConfig {
            program: Some("/bin/cat".to_string()),
            ..Default::default()
        };
        let mut pty = Pty::spawn(&shell, 80, 24, 8, 16, None).unwrap();
        thread::sleep(Duration::from_millis(80));
        pty.write(&[0x03]).unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited = None;
        while Instant::now() < deadline {
            if let Some(code) = pty.try_wait() {
                exited = Some(code);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(exited.is_some(), "cat did not exit after receiving 0x03 (Ctrl+C)");
    }
}
