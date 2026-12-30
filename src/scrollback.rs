//! Pass history over a private pipe. Only the editor window owns the temporary file.
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};

use tempfile::NamedTempFile;

pub fn open(text: String) -> io::Result<()> {
    let editor = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| "vi".to_string());
    let args = shlex::split(&editor)
        .filter(|args| !args.is_empty() && !args[0].is_empty())
        .ok_or_else(|| io::Error::other("invalid editor command"))?;
    let mut child = Command::new(std::env::current_exe()?)
        .args(["--edit-scrollback", "-e"])
        .args(args)
        .stdin(Stdio::piped())
        .spawn()?;
    std::thread::Builder::new()
        .name("forn-scrollback".into())
        .spawn(move || {
            if let Some(mut pipe) = child.stdin.take()
                && let Err(err) = pipe.write_all(text.as_bytes())
            {
                eprintln!("forn: failed to send scrollback: {err}");
            }
            let _ = child.wait();
        })?;
    Ok(())
}

pub fn prepare(mut input: impl Read, command: &mut Vec<String>) -> io::Result<NamedTempFile> {
    if command.is_empty() {
        return Err(io::Error::other("missing editor command"));
    }
    let mut file = tempfile::Builder::new()
        .prefix("forn-scrollback-")
        .suffix(".txt")
        .tempfile()?;
    io::copy(&mut input, &mut file)?;
    command.push(
        file.path()
            .to_str()
            .ok_or_else(|| io::Error::other("non-UTF8 temporary path"))?
            .into(),
    );
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn editor_owns_private_history_until_exit() {
        let mut args = vec!["nvim".into(), "-R".into()];
        let file = super::prepare(&b"history"[..], &mut args).unwrap();
        let path = file.path().to_owned();
        assert_eq!(args[2], path.to_str().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), b"history");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        drop(file);
        assert!(!path.exists());
    }
}
