//! Client for pool-core's local control channel (named pipe on Windows, Unix socket elsewhere).
//! Mirrors `pool_core::control` (endpoint name, data dir, token file); kept separate so the app links
//! none of the agent's code.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

/// The bundle identifier: dev builds use their own, so a dev build never shares a data dir with a
/// release. Must match `pool_proto::BUNDLE_ID` of the agent built alongside (same dev/release channel).
/// The e2e test build (T-337) pairs a non-release shell with an agent that keeps the release bundle id.
pub const BUNDLE_ID: &str = if cfg!(app_e2e) {
    "com.vouchcompute.app"
} else {
    match crate::updater::CHANNEL {
        crate::updater::Channel::Dev => "com.vouchcompute.app.dev",
        crate::updater::Channel::Release => "com.vouchcompute.app",
    }
};

/// `<local data dir>/<bundle id>` (Windows `%LOCALAPPDATA%\com.vouchcompute.app`), mirroring pool-core: dev builds
/// honour `POOL_DATA_DIR`, release builds ignore it.
pub fn data_dir() -> PathBuf {
    if crate::updater::CHANNEL == crate::updater::Channel::Dev && !cfg!(app_e2e) {
        if let Some(d) = std::env::var_os("POOL_DATA_DIR").filter(|v| !v.is_empty()) {
            return d.into();
        }
    }
    directories::BaseDirs::new()
        .map(|b| b.data_local_dir().join(BUNDLE_ID))
        .unwrap_or_else(|| std::env::temp_dir().join(BUNDLE_ID))
}

fn endpoint_name() -> String {
    use sha2::Digest;
    let user = std::env::var("USERNAME").or_else(|_| std::env::var("USER")).unwrap_or_else(|_| "user".into());
    let digest = sha2::Sha256::digest(user.as_bytes());
    let tag: String = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
    if cfg!(windows) {
        format!(r"\\.\pipe\vouch-core-{tag}")
    } else {
        format!("vouch-core-{tag}.sock")
    }
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Methods the UI may call (everything read-only or a local setting; no wallet write exists).
pub const ALLOWED: &[&str] = &[
    "status", "settings.get", "settings.set", "pause", "resume", "benchmark.now", "signin.start", "signin.status",
    "signout", "estimate", "wallets", "earnings", "device", "reconnect",
    // 2.1.0 (M9-C): hardware-identifier consent, enrollment choice, device actions, recovery, identity repair
    "hw_consent.get", "hw_consent.set", "enroll", "device.control", "recovery.prove", "identity.repair",
    // T-225: cancel a running enrollment, and "Start over" (refused by the agent once the computer is registered)
    "enroll.cancel", "signin.reset",
];

async fn roundtrip<S>(stream: S, line: String) -> Result<Value, String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (r, mut w) = tokio::io::split(stream);
    w.write_all(line.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut lines = BufReader::new(r).lines();
    let resp = lines.next_line().await.map_err(|e| e.to_string())?.ok_or_else(|| crate::i18n::t("error.agentClosed"))?;
    let v: Value = serde_json::from_str(&resp).map_err(|e| e.to_string())?;
    if v.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(v.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(v.get("error").and_then(Value::as_str).map(String::from).unwrap_or_else(|| crate::i18n::t("error.agentError")))
    }
}

pub async fn call(method: &str, params: Value) -> Result<Value, String> {
    let token = std::fs::read_to_string(data_dir().join("control.token")).map_err(|_| crate::i18n::t("error.agentNotRunning"))?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let line = format!("{}\n", json!({ "id": id, "token": token.trim(), "method": method, "params": params }));
    #[cfg(windows)]
    {
        let pipe = open_pipe(&endpoint_name()).await.map_err(|_| crate::i18n::t("error.agentNotRunning"))?;
        roundtrip(pipe, line).await
    }
    #[cfg(unix)]
    {
        let s = tokio::net::UnixStream::connect(data_dir().join(endpoint_name()))
            .await
            .map_err(|_| crate::i18n::t("error.agentNotRunning"))?;
        roundtrip(s, line).await
    }
}

/// `ERROR_PIPE_BUSY`: the pipe exists (so the agent is running) but no instance is waiting for a client.
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

/// How long a busy pipe is retried before the call fails.
#[cfg(windows)]
const PIPE_BUSY_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Open the agent's control pipe. The agent keeps one instance listening and creates the next one right after a
/// client connects, so two calls that start together (the page's status poll and a view load share one timer tick)
/// can find the pipe busy for a moment. That is a running agent, not a missing one: retry for a short while instead
/// of reporting "not running". A pipe that does not exist (no agent) still fails at once.
#[cfg(windows)]
async fn open_pipe(name: &str) -> std::io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    let deadline = tokio::time::Instant::now() + PIPE_BUSY_WAIT;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(name) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            r => return r,
        }
    }
}

/// Start the agent (bundled sidecar next to the app binary) if it is not reachable, then wait for it.
pub async fn ensure_running() -> Result<(), String> {
    // the app's setup and the page both ask at start: one at a time, so only one agent is launched
    static STARTING: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    let _one = STARTING.get_or_init(|| tokio::sync::Mutex::new(())).lock().await;
    if call("status", Value::Null).await.is_ok() {
        return Ok(());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or_else(|| crate::i18n::t("error.noAppFolder"))?;
    let core = dir.join(if cfg!(windows) { "pool-core.exe" } else { "pool-core" });
    let mut cmd = std::process::Command::new(&core);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.spawn().map_err(|e| crate::i18n::tv("error.agentStartFailed", &[("path", &core.display().to_string()), ("detail", &e.to_string())]))?;
    for _ in 0..50 {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if call("status", Value::Null).await.is_ok() {
            return Ok(());
        }
    }
    Err(crate::i18n::t("error.agentDidNotStart"))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    /// A stand-in for pool-core's control loop (`pool_core::control::serve`): one listening instance, the next one
    /// created after each connect, each connection answered on its own task.
    fn spawn_server(name: String) {
        let mut server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
        tokio::spawn(async move {
            loop {
                server.connect().await.unwrap();
                let conn = server;
                server = ServerOptions::new().create(&name).unwrap();
                tokio::spawn(async move {
                    let (r, mut w) = tokio::io::split(conn);
                    let mut lines = BufReader::new(r).lines();
                    if let Ok(Some(_)) = lines.next_line().await {
                        let _ = w.write_all(b"{\"ok\":true,\"result\":\"up\"}\n").await;
                    }
                });
            }
        });
    }

    /// Calls that start together all reach a running agent: none is told the agent is not running.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_calls_reach_a_running_agent() {
        let name = format!(r"\\.\pipe\vouch-core-busy-test-{}", std::process::id());
        spawn_server(name.clone());
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let name = name.clone();
            tasks.push(tokio::spawn(async move {
                let mut failures = 0;
                for _ in 0..50 {
                    match open_pipe(&name).await {
                        Ok(pipe) => assert_eq!(roundtrip(pipe, "{}\n".into()).await.unwrap(), Value::from("up")),
                        Err(_) => failures += 1,
                    }
                }
                failures
            }));
        }
        let mut failures = 0;
        for t in tasks {
            failures += t.await.unwrap();
        }
        assert_eq!(failures, 0, "a busy pipe was reported as a missing agent");
    }

    /// With no agent at all the call fails at once, without waiting out the busy retry.
    #[tokio::test]
    async fn missing_agent_fails_fast() {
        let name = format!(r"\\.\pipe\vouch-core-missing-test-{}", std::process::id());
        let t0 = std::time::Instant::now();
        assert!(open_pipe(&name).await.is_err());
        assert!(t0.elapsed() < PIPE_BUSY_WAIT / 4, "{:?}", t0.elapsed());
    }
}
