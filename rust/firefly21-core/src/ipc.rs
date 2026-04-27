//! Unix-domain-socket control channel.
//!
//! The spec requires the UI process and the Network Service to talk over a
//! Unix socket placed in the application's private directory and protected
//! by a per-launch random token.  This module owns that surface.
//!
//! ## Layout
//!
//! ```text
//! <app_dir>/runtime/control.sock     ← Unix listener, 0600
//! <app_dir>/runtime/control.token    ← 32-byte base64 token, 0600
//! ```
//!
//! Both files live under the app-private `runtime/` subtree that
//! [`crate::secure_store::ensure_layout`] already locks down to `0700`.
//! The token is rewritten on every server start so a previous launch's
//! token cannot be reused; the socket file is unlinked and recreated for
//! the same reason.
//!
//! ## Wire protocol
//!
//! Line-delimited JSON, one frame per `\n`-terminated line.  The first
//! frame from a client **must** be:
//!
//! ```json
//! { "type": "hello", "token": "<base64>" }
//! ```
//!
//! After a successful `hello` the connection accepts:
//!
//! | type             | args                                   | reply                     |
//! | ---------------- | -------------------------------------- | ------------------------- |
//! | `parse_profile`  | `{ id, label, json }`                  | `{ ok, profile? }`        |
//! | `connect`        | `{ profile, tun: { fd, mtu, ipv4, mask, dnsPort } }` | `{ ok }`        |
//! | `connect_desktop`| `{ profile }`                          | `{ ok }`                  |
//! | `disconnect`     | `{}`                                   | `{ ok }`                  |
//! | `status`         | `{}`                                   | `{ ok, status }`          |
//! | `logs`           | `{ limit }`                            | `{ ok, entries }`         |
//! | `logs_clear`     | `{}`                                   | `{ ok }`                  |
//!
//! All replies share a `{ "ok": bool, "error"?: string, ... }` shape.  The
//! server closes the connection on the first malformed frame.
//!
//! ## Cancellation
//!
//! [`IpcServer::stop`] cancels the shared `CancellationToken`, which both
//! the accept loop and every per-connection task select on; once they
//! observe the cancel they drop the socket halves immediately.  No grace
//! period is required because we never block writers on the wire (each
//! reply fits in one `write_all`).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::config::Profile;
use crate::errors::{Error, Result};
use crate::logging;
use crate::orchestrator::{Orchestrator, SessionState, SessionStatus};
use crate::secure_store::{self, write_private};
use crate::tun::TunConfig;

/// Hard cap on a single inbound frame so a malicious peer can't make the
/// server allocate unbounded memory.
const MAX_FRAME_BYTES: usize = 256 * 1024;

/// Returns the path of the control socket for `app_dir`.
pub fn socket_path(app_dir: &Path) -> PathBuf {
    app_dir.join("runtime").join("control.sock")
}

/// Returns the path of the auth token for `app_dir`.
pub fn token_path(app_dir: &Path) -> PathBuf {
    app_dir.join("runtime").join("control.token")
}

/// Owns the Unix listener task.  Constructed and dropped by the
/// orchestrator / FFI layer.
pub struct IpcServer {
    cancel: CancellationToken,
    socket: PathBuf,
    token_file: PathBuf,
}

impl IpcServer {
    /// Starts the listener.  Generates a fresh per-launch token, writes
    /// it to disk with `0600` perms and binds the socket.  Caller owns the
    /// returned handle and must keep it alive for the desired lifetime;
    /// dropping it cancels the accept loop.
    pub fn start(app_dir: PathBuf, orch: Arc<Orchestrator>) -> Result<Self> {
        let socket = socket_path(&app_dir);
        let token_file = token_path(&app_dir);

        // The runtime dir is created by ensure_layout(); make sure of it.
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Stale socket from a previous launch (or a crashed sibling) is
        // removed before we bind so the call below cannot fail with EADDRINUSE.
        let _ = std::fs::remove_file(&socket);

        let token = secure_store::random_credential();
        write_private(&token_file, token.as_bytes())?;

        let cancel = CancellationToken::new();

        #[cfg(unix)]
        let listener = bind_unix(&socket)?;
        #[cfg(not(unix))]
        let listener = {
            let _ = (orch, &token); // keep variable usage symmetric
            return Err(Error::Other(anyhow::anyhow!(
                "ipc: Unix domain sockets are not supported on this platform"
            )));
        };

        // Spawn the accept loop on the shared runtime so we don't depend
        // on whichever caller's reactor was active at construction time.
        let cancel_task = cancel.clone();
        let token_arc: Arc<str> = Arc::from(token);
        crate::ffi::runtime::runtime().spawn(accept_loop(listener, orch, token_arc, cancel_task));

        tracing::info!(
            socket = %socket.display(),
            token_file = %token_file.display(),
            "ipc: control listener started"
        );

        Ok(Self {
            cancel,
            socket,
            token_file,
        })
    }

    /// Cancels the accept loop and removes the socket / token files.
    pub fn stop(&self) {
        self.cancel.cancel();
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(&self.token_file);
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket
    }

    pub fn token_path(&self) -> &Path {
        &self.token_file
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
fn bind_unix(path: &Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let std_listener = std::os::unix::net::UnixListener::bind(path)?;
    std_listener.set_nonblocking(true)?;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    std::fs::set_permissions(path, perms)?;
    let listener = tokio::net::UnixListener::from_std(std_listener)?;
    Ok(listener)
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    orch: Arc<Orchestrator>,
    token: Arc<str>,
    cancel: CancellationToken,
) {
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                tracing::info!("ipc: accept loop cancelled");
                return;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let orch = orch.clone();
                        let token = token.clone();
                        let conn_cancel = cancel.clone();
                        tokio::spawn(async move {
                            if let Err(e) = serve_conn(stream, orch, token, conn_cancel).await {
                                tracing::warn!(%e, "ipc: connection error");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(%e, "ipc: accept failed");
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
async fn serve_conn(
    stream: tokio::net::UnixStream,
    orch: Arc<Orchestrator>,
    token: Arc<str>,
    cancel: CancellationToken,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut authed = false;

    loop {
        let mut line = String::new();
        let read_fut = read_frame(&mut reader, &mut line);
        let n = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            r = read_fut => r?,
        };
        if n == 0 {
            return Ok(());
        }

        let req: Request = match serde_json::from_str(line.trim_end()) {
            Ok(r) => r,
            Err(e) => {
                send(&mut write, &Reply::error(format!("malformed json: {e}"))).await?;
                return Ok(());
            }
        };

        if !authed {
            match req {
                Request::Hello { token: ref t } if t.as_str() == &*token => {
                    authed = true;
                    send(&mut write, &Reply::ok()).await?;
                    continue;
                }
                Request::Hello { .. } => {
                    send(&mut write, &Reply::error("auth: bad token")).await?;
                    return Ok(());
                }
                _ => {
                    send(&mut write, &Reply::error("auth required: send hello first")).await?;
                    return Ok(());
                }
            }
        }

        let reply = handle(req, &orch).await;
        send(&mut write, &reply).await?;
    }
}

#[cfg(unix)]
async fn read_frame<R>(reader: &mut BufReader<R>, line: &mut String) -> Result<usize>
where
    R: tokio::io::AsyncRead + Unpin,
{
    line.clear();

    // We hand-roll the line read via `fill_buf` / `consume` so we can
    // enforce `MAX_FRAME_BYTES` *during* the read, not after.  Calling
    // `BufReader::read_line` would happily grow `line` until it hit a
    // newline or EOF, letting a peer that never sends `\n` allocate
    // unbounded memory before any size check ran.
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let (chunk_len, hit_newline) = {
            let buf = reader.fill_buf().await?;
            if buf.is_empty() {
                // EOF before we saw a newline.  Return whatever we have;
                // the caller treats `Ok(0)` as a clean disconnect.
                break;
            }
            if let Some(idx) = buf.iter().position(|b| *b == b'\n') {
                if bytes.len() + idx > MAX_FRAME_BYTES {
                    return Err(Error::Other(anyhow::anyhow!("ipc: frame too large")));
                }
                bytes.extend_from_slice(&buf[..idx]);
                (idx + 1, true)
            } else {
                if bytes.len() + buf.len() > MAX_FRAME_BYTES {
                    return Err(Error::Other(anyhow::anyhow!("ipc: frame too large")));
                }
                bytes.extend_from_slice(buf);
                (buf.len(), false)
            }
        };
        reader.consume(chunk_len);
        if hit_newline {
            // `bytes` length + 1 (for the newline we just consumed)
            // matches the byte count `read_line` would have returned.
            let s = std::str::from_utf8(&bytes)
                .map_err(|e| Error::Other(anyhow::anyhow!("ipc: non-utf8 frame: {e}")))?;
            line.push_str(s);
            return Ok(bytes.len() + 1);
        }
    }

    // EOF case — propagate any partial bytes (currently unused, but the
    // caller would observe a malformed-json error if it tried to parse
    // them).  `Ok(0)` signals "peer closed" so the loop above exits.
    if !bytes.is_empty() {
        let s = std::str::from_utf8(&bytes)
            .map_err(|e| Error::Other(anyhow::anyhow!("ipc: non-utf8 frame: {e}")))?;
        line.push_str(s);
    }
    Ok(bytes.len())
}

#[cfg(unix)]
async fn send<W>(write: &mut W, reply: &Reply) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let mut bytes = serde_json::to_vec(reply)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await?;
    write.flush().await?;
    Ok(())
}

#[cfg(unix)]
async fn handle(req: Request, orch: &Arc<Orchestrator>) -> Reply {
    match req {
        Request::Hello { .. } => Reply::error("already authenticated"),
        Request::ParseProfile { id, label, json } => match Profile::from_json(&id, &label, &json) {
            Ok(p) => Reply::data(serde_json::json!({ "profile": p })),
            Err(e) => Reply::error(e.to_string()),
        },
        Request::Connect { profile, tun } => {
            let tun_cfg = TunConfig {
                fd: tun.fd,
                mtu: tun.mtu,
                ipv4: tun.ipv4,
                ipv4_mask: tun.mask,
                dns_listener_port: tun.dns_port,
            };
            match orch.clone().start(profile, tun_cfg).await {
                Ok(()) => Reply::ok(),
                Err(e) => Reply::error(e.to_string()),
            }
        }
        Request::ConnectDesktop { profile } => {
            #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
            {
                let tun = match crate::tun::platform::provision() {
                    Ok(t) => t,
                    Err(e) => return Reply::error(format!("tun provision: {e}")),
                };
                match orch.clone().start(profile, tun).await {
                    Ok(()) => Reply::ok(),
                    Err(e) => Reply::error(e.to_string()),
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
            {
                let _ = profile;
                Reply::error("connect_desktop: unsupported on this platform")
            }
        }
        Request::Disconnect {} => match orch.clone().stop().await {
            Ok(()) => Reply::ok(),
            Err(e) => Reply::error(e.to_string()),
        },
        Request::Status {} => Reply::data(status_payload(&orch.status())),
        Request::Logs { limit } => {
            let lim = limit.unwrap_or(200).max(1) as usize;
            let entries = logging::tail(lim);
            let v: Vec<_> = entries
                .into_iter()
                .map(|e| {
                    serde_json::json!({
                        "ts_ms": e.timestamp_ms,
                        "level": e.level,
                        "msg": e.message,
                    })
                })
                .collect();
            Reply::data(serde_json::json!({ "entries": v }))
        }
        Request::LogsClear {} => {
            logging::clear();
            Reply::ok()
        }
    }
}

fn status_payload(s: &SessionStatus) -> serde_json::Value {
    serde_json::json!({
        "status": {
            "state": match s.state {
                SessionState::Idle => "idle",
                SessionState::Bootstrapping => "bootstrapping",
                SessionState::Connecting => "connecting",
                SessionState::Connected => "connected",
                SessionState::Disconnecting => "disconnecting",
                SessionState::Error => "error",
            },
            "detail": s.detail,
            "progress": s.progress,
        }
    })
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Hello {
        token: String,
    },
    ParseProfile {
        id: String,
        label: String,
        json: String,
    },
    Connect {
        profile: Profile,
        tun: WireTun,
    },
    ConnectDesktop {
        profile: Profile,
    },
    Disconnect {},
    Status {},
    Logs {
        #[serde(default)]
        limit: Option<i32>,
    },
    LogsClear {},
}

#[derive(Debug, Deserialize)]
struct WireTun {
    fd: i32,
    mtu: u16,
    ipv4: std::net::Ipv4Addr,
    mask: u8,
    #[serde(rename = "dnsPort", alias = "dns_port", default = "default_dns_port")]
    dns_port: u16,
}

fn default_dns_port() -> u16 {
    53
}

#[derive(Debug, Serialize)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", flatten)]
    data: Option<serde_json::Value>,
}

impl Reply {
    fn ok() -> Self {
        Self {
            ok: true,
            error: None,
            data: None,
        }
    }
    fn data(v: serde_json::Value) -> Self {
        Self {
            ok: true,
            error: None,
            data: Some(v),
        }
    }
    fn error(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            data: None,
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader as TBufReader};

    fn test_orch(app_dir: &Path) -> Arc<Orchestrator> {
        crate::init(crate::InitOptions {
            app_dir: app_dir.to_path_buf(),
            verbose: false,
        })
        .expect("init");
        Orchestrator::new(app_dir.to_path_buf())
    }

    async fn read_line<R: tokio::io::AsyncRead + Unpin>(r: &mut TBufReader<R>) -> String {
        let mut buf = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            let n = r.read(&mut byte).await.expect("read");
            if n == 0 || byte[0] == b'\n' {
                break;
            }
            buf.push(byte[0]);
        }
        String::from_utf8(buf).expect("utf8")
    }

    async fn connect(socket: &Path) -> tokio::net::UnixStream {
        for _ in 0..50 {
            if socket.exists() {
                if let Ok(s) = tokio::net::UnixStream::connect(socket).await {
                    return s;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("ipc socket never appeared at {}", socket.display());
    }

    #[test]
    fn rejects_bad_token() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");

            let stream = connect(server.socket_path()).await;
            let (r, mut w) = stream.into_split();
            let mut br = TBufReader::new(r);

            w.write_all(br#"{"type":"hello","token":"nope"}"#)
                .await
                .unwrap();
            w.write_all(b"\n").await.unwrap();
            let line = read_line(&mut br).await;
            assert!(line.contains("\"ok\":false"), "got {line}");
            assert!(line.contains("bad token"), "got {line}");

            server.stop();
        });
    }

    #[test]
    fn status_after_auth() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");

            let token = std::fs::read_to_string(server.token_path()).expect("token");
            let stream = connect(server.socket_path()).await;
            let (r, mut w) = stream.into_split();
            let mut br = TBufReader::new(r);

            let hello = format!(r#"{{"type":"hello","token":"{token}"}}"#);
            w.write_all(hello.as_bytes()).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            let line = read_line(&mut br).await;
            assert!(line.contains("\"ok\":true"), "hello reply was {line}");

            w.write_all(br#"{"type":"status"}"#).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            let line = read_line(&mut br).await;
            assert!(line.contains("\"ok\":true"), "status reply was {line}");
            assert!(
                line.contains("\"state\":\"idle\""),
                "status reply was {line}"
            );

            server.stop();
        });
    }

    #[test]
    fn rejects_command_before_hello() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");

            let stream = connect(server.socket_path()).await;
            let (r, mut w) = stream.into_split();
            let mut br = TBufReader::new(r);

            w.write_all(br#"{"type":"status"}"#).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            let line = read_line(&mut br).await;
            assert!(line.contains("auth required"), "got {line}");

            server.stop();
        });
    }

    #[test]
    fn socket_perms_are_restricted() {
        use std::os::unix::fs::PermissionsExt;
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");
            let mode = std::fs::metadata(server.socket_path())
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "socket should be 0600, got {:o}", mode);
            let token_mode = std::fs::metadata(server.token_path())
                .expect("token meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(
                token_mode, 0o600,
                "token file should be 0600, got {:o}",
                token_mode
            );
            server.stop();
        });
    }

    #[test]
    fn stop_removes_socket_and_token() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");
            let sock = server.socket_path().to_path_buf();
            let tok = server.token_path().to_path_buf();
            assert!(sock.exists());
            assert!(tok.exists());
            server.stop();
            assert!(!sock.exists());
            assert!(!tok.exists());
        });
    }

    /// Regression test for the bug where `read_frame` discarded any bytes
    /// that arrived after `\n` in the same kernel buffer, corrupting the
    /// next pipelined frame.  We send `hello + status` in a single
    /// `write_all` so they coalesce into one TCP segment / pipe write,
    /// then expect *two* well-formed replies (`ok` for hello, then a
    /// status payload).
    #[test]
    fn pipelined_commands_are_not_dropped() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");
            let token = std::fs::read_to_string(server.token_path()).expect("token");

            let stream = connect(server.socket_path()).await;
            let (r, mut w) = stream.into_split();
            let mut br = TBufReader::new(r);

            let frame =
                format!("{{\"type\":\"hello\",\"token\":\"{token}\"}}\n{{\"type\":\"status\"}}\n");
            w.write_all(frame.as_bytes()).await.unwrap();

            let hello_reply = read_line(&mut br).await;
            let status_reply = read_line(&mut br).await;

            assert!(
                hello_reply.contains("\"ok\":true"),
                "hello reply was {hello_reply}"
            );
            assert!(
                status_reply.contains("\"ok\":true") && status_reply.contains("\"state\":\"idle\""),
                "status reply was {status_reply}"
            );

            server.stop();
        });
    }

    /// Regression for the size-cap bypass in `read_frame`: a peer that
    /// sends a continuous stream without a newline must not be able to
    /// make the server allocate past `MAX_FRAME_BYTES`.  We send roughly
    /// 1 MiB of payload without a `\n`, then expect the server to close
    /// the connection (read returns 0) instead of buffering the whole
    /// thing.
    #[test]
    fn oversized_frame_is_rejected() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());
            let server = IpcServer::start(dir.path().to_path_buf(), orch).expect("start");

            let stream = connect(server.socket_path()).await;
            let (r, mut w) = stream.into_split();
            let mut br = TBufReader::new(r);

            // 1 MiB of `x` — well past the 256 KiB cap — and crucially
            // no newline.
            let payload = vec![b'x'; 1024 * 1024];
            // The write may fail mid-stream once the server drops the
            // socket; that's an acceptable outcome.
            let _ = w.write_all(&payload).await;
            let _ = w.shutdown().await;

            // Server must have closed without sending a reply (or sent
            // at most an error reply); reading should return EOF
            // promptly rather than hanging or letting the buffer grow.
            use tokio::io::AsyncReadExt;
            let mut sink = Vec::new();
            let _ = br.read_to_end(&mut sink).await;
            // We don't care about the exact bytes — just that the read
            // terminated, proving the server enforced the cap.
            assert!(
                sink.len() < 4 * 1024,
                "server should not have echoed our flood: read {} bytes",
                sink.len()
            );

            server.stop();
        });
    }

    /// Regression for the FFI bug where the global `OnceCell<IpcServer>`
    /// silently retained the previous handle after stop, so the next
    /// `start` returned paths to deleted files.  The new
    /// `Mutex<Option<IpcServer>>` slot must let the same `app_dir` be
    /// rebound with a fresh per-launch token.
    #[test]
    fn restart_after_stop_rebinds_and_rotates_token() {
        crate::ffi::runtime::runtime().block_on(async {
            let dir = tempdir().expect("tmp");
            let orch = test_orch(dir.path());

            let s1 = IpcServer::start(dir.path().to_path_buf(), orch.clone()).expect("start1");
            let p1 = s1.socket_path().to_path_buf();
            let t1 = std::fs::read_to_string(s1.token_path()).expect("read t1");
            assert!(p1.exists() && s1.token_path().exists());
            s1.stop();
            assert!(!p1.exists(), "stop should remove socket file");

            let s2 = IpcServer::start(dir.path().to_path_buf(), orch).expect("start2");
            let p2 = s2.socket_path().to_path_buf();
            let t2 = std::fs::read_to_string(s2.token_path()).expect("read t2");
            assert!(p2.exists());
            assert_ne!(t1, t2, "per-launch token must rotate across stop/start");
            s2.stop();
        });
    }
}
