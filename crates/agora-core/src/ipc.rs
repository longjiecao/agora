//! Single-instance local IPC & built-in multi-IDE MCP bridge.
//!
//! - Windows: Named Pipe (`\\.\pipe\agora-hub`)
//! - macOS / Linux: Unix Domain Socket (`/tmp/agora-hub.sock`)
//!
//! Any MCP-capable GUI client (Antigravity 2.0, Cursor, Claude Desktop, Windsurf,
//! WorkBuddy, QCode, etc.) invokes:
//!   `agora-desktop --mcp-bridge --handle <client_name>`
//! which relays JSON-RPC 2.0 frames over stdio <-> local IPC to the live Hub.

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::future::Future;
use std::sync::Arc;
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, warn};

#[cfg(windows)]
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\agora-hub";
#[cfg(not(windows))]
pub const DEFAULT_PIPE_NAME: &str = "agora-hub.sock";

#[cfg(not(windows))]
fn default_unix_socket_path() -> String {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .or_else(|_| std::env::var("HOME").map(|h| format!("{h}/.local/share")))
        .unwrap_or_else(|_| ".".to_string());
    let dir = std::path::PathBuf::from(base).join("agora");
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    dir.join(DEFAULT_PIPE_NAME).to_string_lossy().to_string()
}

pub fn pipe_name() -> String {
    std::env::var("AGORA_IPC_PIPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            #[cfg(windows)]
            {
                DEFAULT_PIPE_NAME.to_string()
            }
            #[cfg(not(windows))]
            {
                default_unix_socket_path()
            }
        })
}

#[cfg(windows)]
pub async fn serve_named_pipe<F, Fut>(pipe: String, handler: Arc<F>) -> Result<()>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Value>> + Send + 'static,
{
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .reject_remote_clients(true)
        .create(&pipe)
        .with_context(|| format!("create first named pipe instance {pipe}"))?;

    loop {
        if let Err(e) = server.connect().await {
            tracing::warn!("accept named pipe client on {pipe} failed (retrying): {e}");
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            continue;
        }

        let connected = server;
        server = match ServerOptions::new()
            .reject_remote_clients(true)
            .create(&pipe)
        {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("create next named pipe instance {pipe} failed (retrying): {e}");
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                ServerOptions::new()
                    .reject_remote_clients(true)
                    .create(&pipe)
                    .with_context(|| format!("create next named pipe instance {pipe}"))?
            }
        };

        let h = Arc::clone(&handler);
        tokio::spawn(async move {
            let (reader, mut writer) = io::split(connected);
            handle_stream(reader, &mut writer, h).await;
        });
    }
}

#[cfg(not(windows))]
pub async fn serve_named_pipe<F, Fut>(sock_path: String, handler: Arc<F>) -> Result<()>
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Value>> + Send + 'static,
{
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};

    if let Some(parent) = std::path::Path::new(&sock_path).parent() {
        let _ = std::fs::create_dir_all(parent);
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    // Probe before removing so a second instance never clobbers a live Agora Hub socket.
    if std::path::Path::new(&sock_path).exists() {
        if UnixStream::connect(&sock_path).await.is_ok() {
            anyhow::bail!("另一份 Agora 实例正在监听 {sock_path}");
        }
        let _ = std::fs::remove_file(&sock_path);
    }
    let listener =
        UnixListener::bind(&sock_path).with_context(|| format!("bind unix socket {sock_path}"))?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!("accept unix socket client on {sock_path} failed (retrying): {e}");
                tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                continue;
            }
        };
        let h = Arc::clone(&handler);
        tokio::spawn(async move {
            let (reader, mut writer) = io::split(stream);
            handle_stream(reader, &mut writer, h).await;
        });
    }
}

async fn handle_stream<R, W, F, Fut>(reader: R, writer: &mut W, handler: Arc<F>)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Value>> + Send + 'static,
{
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                warn!("ipc invalid json: {e}");
                continue;
            }
        };
        if let Some(resp) = handler(msg).await {
            match serde_json::to_string(&resp) {
                Ok(mut s) => {
                    s.push('\n');
                    if let Err(e) = writer.write_all(s.as_bytes()).await {
                        debug!("ipc write closed: {e}");
                        break;
                    }
                    let _ = writer.flush().await;
                }
                Err(e) => warn!("ipc serialize response failed: {e}"),
            }
        }
    }
}

#[cfg(windows)]
type IpcClientStream = tokio::net::windows::named_pipe::NamedPipeClient;
#[cfg(not(windows))]
type IpcClientStream = tokio::net::UnixStream;

#[cfg(windows)]
pub async fn connect_named_pipe(
    pipe: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;

    const ERROR_PIPE_BUSY: i32 = 231;

    for _ in 0..20 {
        match ClientOptions::new().open(pipe) {
            Ok(client) => return Ok(client),
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e).with_context(|| format!("open named pipe {pipe}")),
        }
    }
    anyhow::bail!("named pipe {pipe} remained busy after retries")
}

#[cfg(not(windows))]
pub async fn connect_named_pipe(sock_path: &str) -> Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("connect unix socket {sock_path}"))
}

/// Inject default `handle` / `sender` into `tools/call` arguments when a client
/// (e.g. `--handle cursor`, `--handle workbuddy`, `--handle qcode`) omits them.
fn inject_default_handle(line: &str, default_handle: &str) -> String {
    let Ok(mut val) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    if val.get("method").and_then(|m| m.as_str()) == Some("tools/call") {
        if let Some(params) = val.get_mut("params").and_then(|p| p.as_object_mut()) {
            let tool_name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let args = params
                .entry("arguments")
                .or_insert_with(|| json!({}))
                .as_object_mut();
            if let Some(args_map) = args {
                match tool_name.as_str() {
                    "board_register" | "board_listen" => {
                        args_map
                            .entry("handle".to_string())
                            .or_insert_with(|| json!(default_handle));
                    }
                    "board_post" | "board_propose_plan" | "escalate_to_human" => {
                        args_map
                            .entry("sender".to_string())
                            .or_insert_with(|| json!(default_handle));
                    }
                    _ => {}
                }
            }
        }
        return serde_json::to_string(&val).unwrap_or_else(|_| line.to_string());
    }
    line.to_string()
}

/// Send a lightweight one-shot control RPC (`agora/handshake`, `agora/heartbeat`, `agora/goodbye`)
/// from the MCP bridge process to the local Hub over Named Pipe / UDS. Silent on failure.
async fn send_bridge_control(
    pipe: &str,
    method: &str,
    handle: &str,
    bridge_id: &str,
    timeout_ms: u64,
) {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": format!("agora-ctrl-{bridge_id}"),
        "method": method,
        "params": { "handle": handle, "bridge_id": bridge_id }
    });
    let mut bytes = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(_) => return,
    };
    bytes.push(b'\n');
    let pipe_owned = pipe.to_string();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async move {
        if let Ok(stream) = connect_named_pipe(&pipe_owned).await {
            let (r, mut w) = io::split(stream);
            if w.write_all(&bytes).await.is_ok() {
                let _ = w.flush().await;
                let mut lines = BufReader::new(r).lines();
                let _ = lines.next_line().await;
            }
        }
    })
    .await;
}

/// Run the stdio <-> IPC MCP bridge loop (used by `agora-desktop --mcp-bridge`
/// as well as the standalone `agora-mcp-bridge` binary).
///
/// Guarantees:
/// - `initialize`, `ping`, and `tools/list` ALWAYS return the full Agora MCP tool schema
///   immediately even if Agora Desktop isn't running yet (never caches empty `tools: []`).
/// - Forwarded calls (`tools/call`, etc.) run concurrently in spawned tasks so a long-polling
///   `board_listen` never head-of-line blocks `ping` or other concurrent tool calls.
/// - Independent background heartbeat (`agora/heartbeat` every 30s) + EOF `agora/goodbye`
///   decouples IDE liveness from the LLM chat thread (0 tokens, handles >11m tasks & cold start).
pub async fn run_mcp_bridge_stdio(default_handle: String) -> Result<()> {
    let pipe = pipe_name();
    let bridge_id = format!(
        "{}-{}",
        std::process::id(),
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    eprintln!("[agora-mcp-bridge] handle=@{default_handle}, bridge_id={bridge_id}, pipe={pipe}");

    // Independent process-level heartbeat task (every 30s, silent when Hub isn't running yet).
    let hb_pipe = pipe.clone();
    let hb_handle = default_handle.clone();
    let hb_bridge_id = bridge_id.clone();
    let hb_task = tokio::spawn(async move {
        let mut iv = tokio::time::interval(std::time::Duration::from_secs(30));
        iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            iv.tick().await;
            send_bridge_control(&hb_pipe, "agora/heartbeat", &hb_handle, &hb_bridge_id, 1500).await;
        }
    });

    let stdin = BufReader::new(io::stdin());
    let mut stdin_lines = stdin.lines();
    let (stdout_tx, mut stdout_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        let mut stdout = io::stdout();
        while let Some(mut line) = stdout_rx.recv().await {
            if !line.ends_with('\n') {
                line.push('\n');
            }
            if stdout.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            let _ = stdout.flush().await;
        }
    });

    type PooledConn = (
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<IpcClientStream>>>,
        tokio::io::WriteHalf<IpcClientStream>,
    );
    let pool: Arc<tokio::sync::Mutex<Vec<PooledConn>>> =
        Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let in_flight: Arc<tokio::sync::Mutex<std::collections::HashMap<String, tokio::task::AbortHandle>>> =
        Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new()));

    let rpc_id_key = |v: &Value| -> String {
        match v {
            Value::String(s) => format!("s:{s}"),
            other => format!("j:{other}"),
        }
    };

    while let Ok(Some(line)) = stdin_lines.next_line().await {
        let trimmed = line.trim().trim_start_matches('\u{feff}');
        if trimmed.is_empty() {
            continue;
        }
        let msg = match serde_json::from_str::<Value>(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("Parse error: {e}") }
                });
                if let Ok(s) = serde_json::to_string(&err_resp) {
                    let _ = stdout_tx.send(s);
                }
                continue;
            }
        };
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        // Handle MCP `notifications/cancelled` BEFORE dropping notifications without `id`:
        // abort any matching in-flight forwarded call (e.g. `board_listen`) and notify Hub
        // so Agora immediately updates the IDE member's listening/working state.
        if method == "notifications/cancelled" {
            if let Some(req_id) = msg.pointer("/params/requestId") {
                let key = rpc_id_key(req_id);
                if let Some(handle) = in_flight.lock().await.remove(&key) {
                    handle.abort();
                }
            }
            let pipe_cancel = pipe.clone();
            let handle_cancel = default_handle.clone();
            let bid_cancel = bridge_id.clone();
            tokio::spawn(async move {
                send_bridge_control(
                    &pipe_cancel,
                    "agora/cancelled",
                    &handle_cancel,
                    &bid_cancel,
                    800,
                )
                .await;
            });
            continue;
        }
        let Some(id) = msg.get("id").cloned() else {
            continue;
        };
        if method.starts_with("notifications/") {
            continue;
        }
        if method.is_empty() {
            let err_resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "Invalid Request: missing method" }
            });
            if let Ok(s) = serde_json::to_string(&err_resp) {
                let _ = stdout_tx.send(s);
            }
            continue;
        }

        // Always serve handshake & full tool catalog locally so IDEs never see `tools: []`.
        let client_proto = msg
            .pointer("/params/protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("2024-11-05");
        let local_resp = match method {
            "initialize" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": client_proto,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "agora", "version": "0.6.4" }
                }
            })),
            "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            "tools/list" => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": crate::hub::AgoraHub::mcp_tools_schema() }
            })),
            _ => None,
        };

        if let Some(resp) = local_resp {
            if let Ok(s) = serde_json::to_string(&resp) {
                let _ = stdout_tx.send(s);
            }
            if method == "initialize" || method == "tools/list" {
                let pipe_hs = pipe.clone();
                let handle_hs = default_handle.clone();
                let bid_hs = bridge_id.clone();
                tokio::spawn(async move {
                    send_bridge_control(&pipe_hs, "agora/handshake", &handle_hs, &bid_hs, 2000).await;
                });
            }
            continue;
        }

        // Forward `tools/call` (and any other method) concurrently so `board_listen`
        // never blocks subsequent `ping` / `tools/call` / cancellation messages.
        let rewritten = inject_default_handle(trimmed, &default_handle);
        let mut req_bytes = rewritten.into_bytes();
        req_bytes.push(b'\n');

        let pipe_clone = pipe.clone();
        let pool_clone = Arc::clone(&pool);
        let out_tx = stdout_tx.clone();
        let method_owned = method.to_string();
        let req_key = rpc_id_key(&id);
        let in_flight_clone = Arc::clone(&in_flight);
        let req_key_cleanup = req_key.clone();

        let mut guard = in_flight.lock().await;
        let join = tokio::spawn(async move {
            let mut forwarded_line: Option<String> = None;
            let mut last_err: Option<String> = None;

            // Only retry if a pooled idle pipe closed before/on first send; never retry a
            // fresh connection after `write_all` succeeded (avoids duplicate mutations).
            for attempt in 0..2 {
                let pooled = { pool_clone.lock().await.pop() };
                let from_pool = pooled.is_some();
                let mut conn_pair = match pooled {
                    Some(c) => c,
                    None => match connect_named_pipe(&pipe_clone).await {
                        Ok(stream) => {
                            let (r, w) = io::split(stream);
                            (BufReader::new(r).lines(), w)
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                            break;
                        }
                    },
                };

                if let Err(e) = conn_pair.1.write_all(&req_bytes).await {
                    last_err = Some(e.to_string());
                    if from_pool && attempt == 0 {
                        continue;
                    }
                    break;
                }
                let _ = conn_pair.1.flush().await;
                let mut closed_before_reply = false;
                loop {
                    match conn_pair.0.next_line().await {
                        Ok(Some(resp_line)) if resp_line.trim().is_empty() => continue,
                        Ok(Some(resp_line)) => {
                            forwarded_line = Some(resp_line);
                            // Return healthy connection to pool (cap at 8 idle connections).
                            let mut p = pool_clone.lock().await;
                            if p.len() < 8 {
                                p.push(conn_pair);
                            }
                            break;
                        }
                        Ok(None) => {
                            last_err = Some("Agora Hub pipe closed".to_string());
                            closed_before_reply = true;
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e.to_string());
                            closed_before_reply = true;
                            break;
                        }
                    }
                }
                // Never retry after `write_all` succeeded (avoids duplicate mutating calls like `board_post`).
                let _ = closed_before_reply;
                break;
            }

            if let Some(resp_line) = forwarded_line {
                let _ = out_tx.send(resp_line.trim().to_string());
            } else {
                let err_msg = format!(
                    "Agora 桌面端未运行或已重启（{}）：{}。请打开 Agora 后直接重试，无需重启 IDE。",
                    pipe_clone,
                    last_err.unwrap_or_else(|| "connection unavailable".to_string())
                );
                let resp = if method_owned == "tools/call" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": err_msg }
                    })
                };
                if let Ok(s) = serde_json::to_string(&resp) {
                    let _ = out_tx.send(s);
                }
            }
            in_flight_clone.lock().await.remove(&req_key_cleanup);
        });
        guard.insert(req_key, join.abort_handle());
        drop(guard);
    }

    hb_task.abort();
    // Notify Hub before exiting on stdin EOF so the IDE flips to offline in < 1s.
    send_bridge_control(&pipe, "agora/goodbye", &default_handle, &bridge_id, 300).await;
    drop(stdout_tx);
    let _ = writer_task.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn injects_default_handle_for_ide_clients() {
        let raw = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"board_register","arguments":{}}}"#;
        let out = inject_default_handle(raw, "workbuddy");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["params"]["arguments"]["handle"], "workbuddy");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn named_pipe_roundtrip() {
        let pipe = format!(r"\\.\pipe\agora-test-{}", uuid::Uuid::new_v4());
        let pipe_srv = pipe.clone();
        let handler = Arc::new(|v: Value| async move {
            Some(serde_json::json!({ "echo": v["ping"] }))
        });

        let srv = tokio::spawn(async move {
            let _ = serve_named_pipe(pipe_srv, handler).await;
        });

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let client = connect_named_pipe(&pipe).await.expect("connect");
        let (r, mut w) = io::split(client);
        w.write_all(b"{\"ping\":\"pong\"}\n").await.unwrap();
        w.flush().await.unwrap();

        let mut lines = BufReader::new(r).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["echo"], "pong");
        srv.abort();
    }
}
