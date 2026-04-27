//! C-ABI surface for Flutter / Kotlin / Swift.
//!
//! The Flutter side talks to us via `dart:ffi`; Kotlin and Swift reuse the
//! same symbols.  We deliberately expose a tiny surface — strings in / JSON
//! out — so we never have to regenerate platform bindings when we change an
//! internal struct.

use std::ffi::{c_char, c_int, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

use once_cell::sync::OnceCell;

use crate::config::Profile;
use crate::logging;
use crate::orchestrator::{Orchestrator, SessionState, SessionStatus};
use crate::tun::TunConfig;
use crate::{init as core_init, InitOptions};

pub(crate) mod runtime;

#[cfg(feature = "android-jni")]
mod jni_android;

use runtime::runtime;

/// Process-wide orchestrator handle, populated once by [`firefly21_init`] (or
/// the JNI-equivalent `nativeInit`).  Both the C-ABI and the Android JNI
/// shim must read and write the *same* `OnceCell` so that, on Android,
/// the Dart-side `firefly21_status()` poll sees the session that
/// `Firefly21VpnService` started through JNI.
pub(crate) static ORCH: OnceCell<Arc<Orchestrator>> = OnceCell::new();

/// Process-wide IPC server slot, populated by [`firefly21_ipc_start`] and
/// emptied by [`firefly21_ipc_stop`].  We use `Mutex<Option<_>>` (instead of
/// the simpler `OnceCell`) so that stopping the listener and starting it
/// again — e.g. between integration test runs, or after the platform code
/// tears the network service down and back up — actually rebinds the
/// socket and rotates the auth token.  A `OnceCell` would silently retain
/// the old, cancelled handle and hand back stale paths to deleted files.
#[cfg(unix)]
pub(crate) static IPC: parking_lot::Mutex<Option<crate::ipc::IpcServer>> =
    parking_lot::Mutex::new(None);

#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_init(app_dir: *const c_char, verbose: c_int) -> c_int {
    let app_dir = match cstr_to_pathbuf(app_dir) {
        Ok(p) => p,
        Err(_) => return -1,
    };
    match core_init(InitOptions {
        app_dir: app_dir.clone(),
        verbose: verbose != 0,
    }) {
        Ok(()) => {
            let _ = ORCH.set(Orchestrator::new(app_dir));
            0
        }
        Err(e) => {
            tracing::error!(%e, "firefly21_init failed");
            -1
        }
    }
}

/// Parse a raw Xray-style profile JSON into a validated internal form.  The
/// result is returned as a JSON string to avoid multi-FFI-call boundaries.
///
/// Ownership: the returned C-string is allocated with [`CString`] and must
/// be freed with [`firefly21_string_free`].
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_profile_parse(
    id: *const c_char,
    label: *const c_char,
    json: *const c_char,
) -> *mut c_char {
    let id = cstr(id).unwrap_or_default();
    let label = cstr(label).unwrap_or_default();
    let raw = match cstr(json) {
        Ok(s) => s,
        Err(_) => return CString::new("").unwrap().into_raw(),
    };
    let response = match Profile::from_json(&id, &label, &raw) {
        Ok(p) => serde_json::json!({ "ok": true, "profile": p }),
        Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
    };
    CString::new(response.to_string())
        .unwrap_or_else(|_| CString::new("{}").unwrap())
        .into_raw()
}

/// **Native callers only (Kotlin / Swift).** Starts the VPN session with a
/// platform-provided TUN file descriptor.  Dart code MUST NOT call this —
/// crossing a raw fd through the Dart isolate is unsafe (the GC may close
/// the wrong end if the platform also retains a reference).  Dart should
/// instead call [`firefly21_start_desktop`] (which provisions its own TUN) on
/// desktop, and ask the platform code via MethodChannel on Android / iOS.
///
/// `profile_json` is a serialised [`Profile`] (the object returned by
/// [`firefly21_profile_parse`]).  `tun_fd`, `mtu`, `ipv4`, `mask`, `dns_port`
/// describe the already-opened TUN.
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_start_with_fd(
    profile_json: *const c_char,
    tun_fd: c_int,
    mtu: c_int,
    ipv4: *const c_char,
    mask: c_int,
    dns_port: c_int,
) -> *mut c_char {
    let Some(orch) = ORCH.get().cloned() else {
        return err("not initialised");
    };
    let profile_json = match cstr(profile_json) {
        Ok(s) => s,
        Err(_) => return err("bad profile_json"),
    };
    let profile: Profile = match serde_json::from_str(&profile_json) {
        Ok(p) => p,
        Err(e) => return err(&format!("profile parse: {e}")),
    };
    let ipv4 = match cstr(ipv4) {
        Ok(s) => match s.parse::<std::net::Ipv4Addr>() {
            Ok(v) => v,
            Err(e) => return err(&format!("ipv4: {e}")),
        },
        Err(_) => return err("ipv4 missing"),
    };
    let tun = TunConfig {
        fd: tun_fd,
        mtu: mtu as u16,
        ipv4,
        ipv4_mask: mask as u8,
        dns_listener_port: dns_port as u16,
    };
    let rt = runtime();
    let res = rt.block_on(async move { orch.start(profile, tun).await });
    match res {
        Ok(()) => ok("started"),
        Err(e) => err(&e.to_string()),
    }
}

/// **Legacy alias** for [`firefly21_start_with_fd`].  Pre-existing native code
/// linked against `firefly21_start` continues to work; the new Dart bridge
/// never calls this symbol.  We keep the alias to avoid an ABI break with
/// out-of-tree Kotlin/Swift code already shipping the old name.
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_start(
    profile_json: *const c_char,
    tun_fd: c_int,
    mtu: c_int,
    ipv4: *const c_char,
    mask: c_int,
    dns_port: c_int,
) -> *mut c_char {
    firefly21_start_with_fd(profile_json, tun_fd, mtu, ipv4, mask, dns_port)
}

/// **Dart-callable, desktop only.** Provisions a host TUN interface and
/// starts the pipeline against it — the entire packet path stays inside
/// Rust.  On Android / iOS this returns an error: there the platform owns
/// the fd and must call [`firefly21_start_with_fd`] (Kotlin via JNI, Swift
/// directly) so we never have to ferry a raw fd through Dart.
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_start_desktop(profile_json: *const c_char) -> *mut c_char {
    let Some(orch) = ORCH.get().cloned() else {
        return err("not initialised");
    };
    let profile_json = match cstr(profile_json) {
        Ok(s) => s,
        Err(_) => return err("bad profile_json"),
    };
    let profile: Profile = match serde_json::from_str(&profile_json) {
        Ok(p) => p,
        Err(e) => return err(&format!("profile parse: {e}")),
    };
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        let tun = match crate::tun::platform::provision() {
            Ok(t) => t,
            Err(e) => return err(&format!("tun provision: {e}")),
        };
        let rt = runtime();
        match rt.block_on(async move { orch.start(profile, tun).await }) {
            Ok(()) => ok("started"),
            Err(e) => err(&e.to_string()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        let _ = (orch, profile);
        err("firefly21_start_desktop is desktop-only; mobile callers must use firefly21_start_with_fd")
    }
}

#[no_mangle]
pub extern "C" fn firefly21_stop() -> *mut c_char {
    let Some(orch) = ORCH.get().cloned() else {
        return err("not initialised");
    };
    let rt = runtime();
    match rt.block_on(async move { orch.stop().await }) {
        Ok(()) => ok("stopped"),
        Err(e) => err(&e.to_string()),
    }
}

#[no_mangle]
pub extern "C" fn firefly21_status() -> *mut c_char {
    let Some(orch) = ORCH.get().cloned() else {
        return err("not initialised");
    };
    let s: SessionStatus = orch.status();
    let payload = serde_json::json!({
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
    });
    cstr_out(payload.to_string())
}

#[no_mangle]
pub extern "C" fn firefly21_logs(limit: c_int) -> *mut c_char {
    let lim = limit.max(1) as usize;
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
    cstr_out(serde_json::json!({ "entries": v }).to_string())
}

#[no_mangle]
pub extern "C" fn firefly21_logs_clear() {
    logging::clear();
}

/// Desktop-only: provision a TUN interface on the host OS and return a
/// JSON descriptor (`{ "ok": true, "tun": { "fd": ..., "mtu": ..., ...} }`)
/// that Flutter can feed back into [`firefly21_start`].  On mobile this is a
/// no-op that returns `{"ok": false, "error": "unsupported"}`.
#[no_mangle]
pub extern "C" fn firefly21_tun_provision() -> *mut c_char {
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    {
        match crate::tun::platform::provision() {
            Ok(cfg) => cstr_out(
                serde_json::json!({
                    "ok": true,
                    // Field names match the Android/iOS platform channel
                    // (camelCase) so the Dart `requestTun` consumer can use
                    // a single code path across every platform.
                    "tun": {
                        "fd": cfg.fd,
                        "mtu": cfg.mtu,
                        "ipv4": cfg.ipv4.to_string(),
                        "mask": cfg.ipv4_mask,
                        "dnsPort": cfg.dns_listener_port,
                    }
                })
                .to_string(),
            ),
            Err(e) => err(&e.to_string()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        err("unsupported on this platform")
    }
}

// ---------------- iOS packet pump -----------------------------------------
//
// Thin FFI around [`crate::ios_pump::IosPump`] so the Swift packet-tunnel
// extension can push packets read from `NEPacketTunnelFlow` into the core
// and drain outbound packets that the core produced.  Memory ownership:
// for `push_inbound` the buffer is copied out of the C pointer and owned
// by Rust; for `drain_outbound` Rust writes at most `cap` bytes into the
// caller-supplied buffer and returns the number of bytes written, with the
// exact packet boundary encoded as a single leading length-prefixed TLV:
//
//   [u16 big-endian length][packet bytes]...
//
// so Swift can re-assemble the original packet boundaries without a second
// FFI call per packet.  The `max_packets` argument bounds how many packets
// we will encode in one batch.
//
// These functions are cheap and lock-free *except* for a single mutex
// held for the duration of the copy; that is fine because iOS always
// calls us from the single packet-tunnel thread.

#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ios_pump_start() {
    crate::ios_pump::global().start();
}

#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ios_pump_stop() {
    crate::ios_pump::global().stop();
}

#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ios_pump_push_inbound(data: *const u8, len: usize) -> c_int {
    if data.is_null() || len == 0 {
        return -1;
    }
    let slice = std::slice::from_raw_parts(data, len);
    if crate::ios_pump::global().push_inbound(slice.to_vec()) {
        0
    } else {
        -1
    }
}

/// Drains up to `max_packets` packets out of the pump's outbound queue into
/// `buf` (capacity `cap` bytes) using the TLV framing described above.
/// Returns the number of bytes written (>= 0) or -1 if `buf` is null / the
/// batch would not fit.  Swift uses the returned length to slice the buffer
/// into individual packets before handing them to `writePackets`.
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ios_pump_drain_outbound(
    buf: *mut u8,
    cap: usize,
    max_packets: usize,
) -> isize {
    if buf.is_null() || cap == 0 {
        return -1;
    }
    let mut pkts = crate::ios_pump::global().drain_outbound(max_packets);
    let out = std::slice::from_raw_parts_mut(buf, cap);
    let mut written: usize = 0;
    let mut first_unwritten: Option<usize> = None;
    for (idx, p) in pkts.iter().enumerate() {
        // A single packet larger than u16::MAX cannot be framed with our
        // TLV length field; spill it back rather than silently truncate.
        if p.len() > u16::MAX as usize {
            first_unwritten = Some(idx);
            break;
        }
        let need = 2 + p.len();
        if written + need > cap {
            first_unwritten = Some(idx);
            break;
        }
        let len = p.len() as u16;
        out[written..written + 2].copy_from_slice(&len.to_be_bytes());
        out[written + 2..written + need].copy_from_slice(p);
        written += need;
    }
    // Spill anything we could not fit back to the *front* of the queue in
    // original FIFO order, without re-counting tx_packets or touching the
    // running flag.  See `IosPump::restore_outbound_front`.
    if let Some(idx) = first_unwritten {
        let tail: Vec<Vec<u8>> = pkts.drain(idx..).collect();
        crate::ios_pump::global().restore_outbound_front(tail);
    }
    written as isize
}

/// Returns a JSON-encoded [`IosPumpStats`] snapshot; Swift uses this to
/// surface queue pressure in the Logs tab.  Caller must free with
/// [`firefly21_string_free`].
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ios_pump_stats() -> *mut c_char {
    let s = crate::ios_pump::global().stats();
    cstr_out(serde_json::to_string(&s).unwrap_or_else(|_| "{}".into()))
}

// ---------------- Unix-domain-socket IPC ---------------------------------
//
// Spec-mandated control surface: a Unix listener inside the app-private
// directory, gated by a per-launch random token.  The C-ABI only needs to
// expose three things:
//   * start the listener
//   * advertise the socket path so platform UI code can connect
//   * advertise the token path so that same UI code can read it
//
// The actual wire protocol lives entirely in [`crate::ipc`] — the FFI is a
// thin lifecycle handle.

/// Starts the IPC listener.  Returns a JSON object with the socket path
/// and the token path on success, an error otherwise.  Idempotent: if a
/// previous call already started the listener, returns the same paths.
/// Caller must free the returned C string with [`firefly21_string_free`].
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_ipc_start() -> *mut c_char {
    #[cfg(unix)]
    {
        let Some(orch) = ORCH.get().cloned() else {
            return err("not initialised");
        };
        let mut slot = IPC.lock();
        if let Some(server) = slot.as_ref() {
            return cstr_out(
                serde_json::json!({
                    "ok": true,
                    "socket": server.socket_path().to_string_lossy(),
                    "token_path": server.token_path().to_string_lossy(),
                })
                .to_string(),
            );
        }
        let app_dir = orch.app_dir().to_path_buf();
        match crate::ipc::IpcServer::start(app_dir, orch) {
            Ok(server) => {
                let payload = serde_json::json!({
                    "ok": true,
                    "socket": server.socket_path().to_string_lossy(),
                    "token_path": server.token_path().to_string_lossy(),
                });
                *slot = Some(server);
                cstr_out(payload.to_string())
            }
            Err(e) => err(&e.to_string()),
        }
    }
    #[cfg(not(unix))]
    {
        err("ipc: Unix domain sockets are not supported on this platform")
    }
}

/// Stops the IPC listener and removes the socket / token files.  No-op if
/// the listener was never started.  Mostly used in tests / clean shutdown.
#[no_mangle]
pub extern "C" fn firefly21_ipc_stop() {
    #[cfg(unix)]
    {
        let server = IPC.lock().take();
        if let Some(server) = server {
            server.stop();
            // `server` (the IpcServer) is dropped here, releasing the
            // `Drop` impl which is idempotent.
        }
    }
}

/// Frees a C string previously returned by a `firefly21_*` function.
#[allow(clippy::missing_safety_doc)]
#[no_mangle]
pub unsafe extern "C" fn firefly21_string_free(s: *mut c_char) {
    if s.is_null() {
        return;
    }
    let _ = CString::from_raw(s);
}

// --- helpers -------------------------------------------------------------

unsafe fn cstr(p: *const c_char) -> Result<String, ()> {
    if p.is_null() {
        return Err(());
    }
    CStr::from_ptr(p)
        .to_str()
        .map(|s| s.to_owned())
        .map_err(|_| ())
}

unsafe fn cstr_to_pathbuf(p: *const c_char) -> Result<PathBuf, ()> {
    cstr(p).map(PathBuf::from)
}

fn cstr_out(s: String) -> *mut c_char {
    CString::new(s).unwrap_or_default().into_raw()
}

fn ok(msg: &str) -> *mut c_char {
    cstr_out(serde_json::json!({ "ok": true, "detail": msg }).to_string())
}

fn err(msg: &str) -> *mut c_char {
    cstr_out(serde_json::json!({ "ok": false, "error": msg }).to_string())
}
