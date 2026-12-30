use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value as JsonValue, json};

const MAX_CONNECTIONS: usize = 8;
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const IDLE_TIMEOUT: Duration = Duration::from_secs(2);
pub const MAX_JSON_DEPTH: usize = 24;

/// Exposed cross-process verb allowlist (safe query + display control only;
/// no command-execution / `run`-shaped verbs).
pub const REMOTE_VERBS: &[&str] = &[
    "screen_text",
    "window",
    "title",
    "cwd",
    "colors",
    "set_colors",
    "set_opacity",
    "set_font_size",
    "reload",
    "verbs",
    "client",
];

struct ClientConn {
    stream: UnixStream,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    last_activity: Instant,
}

/// Non-blocking cross-process Unix socket server following the `lua-config-api`
/// family wire protocol (4-byte big-endian length prefix + JSON body).
pub struct IpcServer {
    listener: UnixListener,
    inode: u64,
    path: PathBuf,
    clients: Vec<ClientConn>,
}

impl IpcServer {
    /// Bind `$XDG_RUNTIME_DIR/forn/forn-<pid>.sock` (dir mode 0700).
    pub fn bind_default() -> io::Result<Self> {
        let dir = runtime_socket_dir();
        let path = dir.join(format!("forn-{}.sock", std::process::id()));
        Self::bind(&path)
    }

    /// Bind a specific socket path (used in tests and explicit configurations).
    pub fn bind(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        match fs::DirBuilder::new().mode(0o700).create(parent) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        let dir = parent.symlink_metadata()?;
        // Never follow a symlink or change permissions on a pre-existing directory.
        let uid = unsafe { libc::geteuid() };
        if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "IPC directory must be private and owned by this user",
            ));
        }
        match path.symlink_metadata() {
            Ok(meta) if meta.file_type().is_socket() && meta.uid() == uid => {
                match UnixStream::connect(path) {
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        fs::remove_file(path)?
                    }
                    Err(e) => return Err(e),
                    Ok(_) => return Err(io::ErrorKind::AddrInUse.into()),
                }
            }
            Ok(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        let inode = path.symlink_metadata()?.ino();
        Ok(Self {
            listener,
            inode,
            path: path.to_path_buf(),
            clients: Vec::new(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.listener.as_fd()
    }

    /// Accept any pending non-blocking connections, enforcing `SO_PEERCRED` same-UID
    /// check and `MAX_CONNECTIONS`.
    pub fn accept_pending(&mut self) {
        let my_uid = unsafe { libc::geteuid() };
        for _ in 0..MAX_CONNECTIONS {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if self.clients.len() >= MAX_CONNECTIONS {
                        drop(stream);
                        continue;
                    }
                    if !verify_peer_uid(&stream, my_uid) {
                        drop(stream);
                        continue;
                    }
                    if stream.set_nonblocking(true).is_err() {
                        drop(stream);
                        continue;
                    }
                    self.clients.push(ClientConn {
                        stream,
                        read_buf: Vec::new(),
                        write_buf: Vec::new(),
                        last_activity: Instant::now(),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    /// Drive all active client connections without blocking the main event loop.
    /// `dispatch` runs the requested verb against `forn.live` and returns the list
    /// of return values on success or an error string on failure.
    pub fn poll_clients<F>(&mut self, mut dispatch: F)
    where
        F: FnMut(&str, &[JsonValue]) -> Result<Vec<JsonValue>, String>,
    {
        self.accept_pending();
        let now = Instant::now();
        let mut i = 0;

        while i < self.clients.len() {
            let mut drop_client = false;
            let client = &mut self.clients[i];

            let mut eof = false;
            // 1. Read available bytes (non-blocking).
            let mut tmp = [0u8; 8192];
            while client.write_buf.is_empty() {
                match client.stream.read(&mut tmp) {
                    Ok(0) => {
                        eof = true;
                        // Peer closed write side; keep only if we still have bytes to flush.
                        if client.write_buf.is_empty() && client.read_buf.len() < 4 {
                            drop_client = true;
                        }
                        break;
                    }
                    Ok(n) => {
                        client.last_activity = now;
                        if client.read_buf.len() + n > MAX_REQUEST_BYTES + 4 {
                            enqueue_reply(
                                &mut client.write_buf,
                                Err("request exceeds maximum size".to_string()),
                            );
                            client.read_buf.clear();
                            break;
                        }
                        client.read_buf.extend_from_slice(&tmp[..n]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        drop_client = true;
                        break;
                    }
                }
            }

            // 2. Process every complete length-prefixed frame in `read_buf`.
            let mut requests = 0;
            while !drop_client && client.read_buf.len() >= 4 {
                // Bound work per dispatch, even with many pipelined small requests.
                requests += 1;
                if requests > 64 {
                    drop_client = true;
                    break;
                }
                let frame_len = u32::from_be_bytes([
                    client.read_buf[0],
                    client.read_buf[1],
                    client.read_buf[2],
                    client.read_buf[3],
                ]) as usize;

                if frame_len == 0 || frame_len > MAX_REQUEST_BYTES {
                    drop_client = !enqueue_reply(
                        &mut client.write_buf,
                        Err(format!("invalid request frame length: {frame_len}")),
                    );
                    client.read_buf.clear();
                    break;
                }
                if client.read_buf.len() < 4 + frame_len {
                    break;
                }

                let body = client.read_buf[4..4 + frame_len].to_vec();
                client.read_buf.drain(..4 + frame_len);
                let result = handle_request_body(&body, &mut dispatch);
                if !enqueue_reply(&mut client.write_buf, result) {
                    drop_client = true;
                }
            }

            // 3. Flush queued replies (non-blocking).
            while !drop_client && !client.write_buf.is_empty() {
                match client.stream.write(&client.write_buf) {
                    Ok(0) => {
                        drop_client = true;
                        break;
                    }
                    Ok(n) => {
                        client.last_activity = now;
                        client.write_buf.drain(..n);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        drop_client = true;
                        break;
                    }
                }
            }

            if eof && client.write_buf.is_empty() {
                drop_client = true;
            }
            // 4. Enforce idle timeout.
            if now.duration_since(client.last_activity) >= IDLE_TIMEOUT {
                drop_client = true;
            }

            if drop_client {
                self.clients.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }

    pub fn timeout(&self) -> Option<Duration> {
        self.clients
            .iter()
            .map(|c| IDLE_TIMEOUT.saturating_sub(c.last_activity.elapsed()))
            .min()
    }

    pub fn interests(&self) -> impl Iterator<Item = (BorrowedFd<'_>, bool)> {
        self.clients
            .iter()
            .map(|c| (c.stream.as_fd(), !c.write_buf.is_empty()))
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_socket() && m.ino() == self.inode)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn handle_request_body<F>(body: &[u8], dispatch: &mut F) -> Result<Vec<JsonValue>, String>
where
    F: FnMut(&str, &[JsonValue]) -> Result<Vec<JsonValue>, String>,
{
    let req: JsonValue =
        serde_json::from_slice(body).map_err(|e| format!("invalid JSON request: {e}"))?;
    check_json_depth(&req, 0)?;

    let obj = req
        .as_object()
        .ok_or_else(|| "request must be a JSON object".to_string())?;
    let call = obj
        .get("call")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "missing string 'call' field".to_string())?;

    if !REMOTE_VERBS.contains(&call) {
        return Err(format!("no such call: {call}"));
    }

    // Accept both `"args": [...]` (hexe.lua / family stub) and `"arg": {...}` (buff/hexe.rs).
    let args: Vec<JsonValue> = if let Some(arr) = obj.get("args").and_then(JsonValue::as_array) {
        arr.clone()
    } else if let Some(single) = obj.get("arg") {
        vec![single.clone()]
    } else {
        Vec::new()
    };

    dispatch(call, &args)
}

fn enqueue_reply(write_buf: &mut Vec<u8>, res: Result<Vec<JsonValue>, String>) -> bool {
    let payload_val = match res {
        Ok(values) => json!({
            "ok": true,
            "n": values.len(),
            "result": values,
        }),
        Err(msg) => json!({
            "ok": false,
            "error": msg,
        }),
    };

    let bytes = match serde_json::to_vec(&payload_val) {
        Ok(b) if b.len() <= MAX_RESPONSE_BYTES => b,
        Ok(_) => serde_json::to_vec(&json!({
            "ok": false,
            "error": "response exceeds maximum size",
        }))
        .unwrap_or_default(),
        Err(e) => serde_json::to_vec(&json!({
            "ok": false,
            "error": format!("encode reply failed: {e}"),
        }))
        .unwrap_or_default(),
    };

    if write_buf.len() + bytes.len() > MAX_RESPONSE_BYTES {
        return false;
    }
    write_buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    write_buf.extend_from_slice(&bytes);
    true
}

pub fn check_json_depth(val: &JsonValue, depth: usize) -> Result<(), String> {
    if depth > MAX_JSON_DEPTH {
        return Err("JSON nesting depth exceeded".to_string());
    }
    match val {
        JsonValue::Array(items) => {
            for item in items {
                check_json_depth(item, depth + 1)?;
            }
        }
        JsonValue::Object(map) => {
            for v in map.values() {
                check_json_depth(v, depth + 1)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn verify_peer_uid(stream: &UnixStream, expected_uid: libc::uid_t) -> bool {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    rc == 0 && cred.uid == expected_uid
}

fn runtime_socket_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("forn");
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/forn-{uid}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn send_recv(stream: &mut UnixStream, req: &JsonValue) -> JsonValue {
        let body = serde_json::to_vec(req).unwrap();
        stream
            .write_all(&(body.len() as u32).to_be_bytes())
            .unwrap();
        stream.write_all(&body).unwrap();
        stream.flush().unwrap();

        let mut hdr = [0u8; 4];
        stream.read_exact(&mut hdr).unwrap();
        let len = u32::from_be_bytes(hdr) as usize;
        let mut resp = vec![0u8; len];
        stream.read_exact(&mut resp).unwrap();
        serde_json::from_slice(&resp).unwrap()
    }

    #[test]
    fn refuses_unsafe_socket_paths_and_oversized_queues() {
        let tmp = tempfile::tempdir().unwrap();
        let private = tmp.path().join("private");
        let sock = private.join("test.sock");
        let srv = IpcServer::bind(&sock).unwrap();
        assert_eq!(sock.metadata().unwrap().mode() & 0o777, 0o600);
        drop(srv);
        fs::write(&sock, "keep").unwrap();
        assert!(IpcServer::bind(&sock).is_err());
        assert_eq!(fs::read(&sock).unwrap(), b"keep");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&private, &link).unwrap();
        assert!(IpcServer::bind(&link.join("other.sock")).is_err());
        fs::set_permissions(&private, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(IpcServer::bind(&private.join("other.sock")).is_err());
        let mut buf = vec![0; MAX_RESPONSE_BYTES];
        assert!(!enqueue_reply(&mut buf, Ok(vec![])));
        assert_eq!(buf.len(), MAX_RESPONSE_BYTES);
    }

    #[test]
    fn persistent_connection_roundtrip_handles_arg_args_and_refused_verbs() {
        let tmp = std::env::temp_dir().join(format!("forn-ipc-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sock = tmp.join("test.sock");
        let mut server = IpcServer::bind(&sock).unwrap();

        let sock_client = sock.clone();
        let client_thread = thread::spawn(move || {
            let mut stream = UnixStream::connect(&sock_client).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            // 1. Call using `arg` (buff / hexe.rs style)
            let r1 = send_recv(
                &mut stream,
                &json!({"call": "screen_text", "arg": {"format": "vt", "max_bytes": 4096}}),
            );
            assert_eq!(r1["ok"], true);
            assert_eq!(r1["n"], 1);
            assert_eq!(r1["result"][0], "\x1b[32mhello\x1b[0m");

            // 2. Second call on the SAME persistent connection using `args`
            let r2 = send_recv(&mut stream, &json!({"call": "title", "args": []}));
            assert_eq!(r2["ok"], true);
            assert_eq!(r2["result"][0], "forn-win");

            // 3. Unknown/refused verb returns ok=false without dropping connection
            let r3 = send_recv(&mut stream, &json!({"call": "run_shell"}));
            assert_eq!(r3["ok"], false);
            assert!(r3["error"].as_str().unwrap().contains("no such call"));
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        while !client_thread.is_finished() && Instant::now() < deadline {
            server.poll_clients(|verb, args| match verb {
                "screen_text" => {
                    assert_eq!(args[0]["format"], "vt");
                    Ok(vec![JsonValue::String("\x1b[32mhello\x1b[0m".to_string())])
                }
                "title" => Ok(vec![JsonValue::String("forn-win".to_string())]),
                _ => Err(format!("unexpected: {verb}")),
            });
            thread::sleep(Duration::from_millis(5));
        }

        client_thread.join().unwrap();
        drop(server);
        assert!(!sock.exists(), "socket file should be cleaned up on drop");
        let _ = fs::remove_dir_all(&tmp);
    }
}
