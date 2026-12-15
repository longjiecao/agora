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
pub const DEFAULT_PIPE_NAME: &str = "/tmp/agora-hub.sock";

pub fn pipe_name() -> String {
    std::env::var("AGORA_IPC_PIPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_string())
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
        .create(&pipe)
        .with_context(|| format!("create first named pipe instance {pipe}"))?;

    loop {
        server
            .connect()
            .await
            .with_context(|| format!("accept named pipe client on {pipe}"))?;

        let connected = server;
        server = ServerOptions::new()
            .create(&pipe)
            .with_context(|| format!("create next named pipe instance {pipe}"))?;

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
    use tokio::net::UnixListener;
    let _ = std::fs::remove_file(&sock_path);
    let listener =
        UnixListener::bind(&sock_path).with_context(|| format!("bind unix socket {sock_path}"))?;
    loop {
        let (stream, _) = listener.accept().await?;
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

/// Run the stdio <-> IPC MCP bridge loop (used by `agora-desktop --mcp-bridge`
/// as well as the standalone `agora-mcp-bridge` binary).
pub async fn run_mcp_bridge_stdio(default_handle: String) -> Result<()> {
    let pipe = pipe_name();
    eprintln!("[agora-mcp-bridge] handle=@{default_handle}, connecting to {pipe}");

    let stdin = BufReader::new(io::stdin());
    let mut stdin_lines = stdin.lines();
    let mut stdout = io::stdout();

    match connect_named_pipe(&pipe).await {
        Ok(client) => {
            eprintln!("[agora-mcp-bridge] connected to Agora Hub");
            let (pipe_r, mut pipe_w) = io::split(client);
            let mut pipe_lines = BufReader::new(pipe_r).lines();

            let handle_for_in = default_handle.clone();
            let to_pipe = async move {
                while let Ok(Some(line)) = stdin_lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let rewritten = inject_default_handle(trimmed, &handle_for_in);
                    let mut buf = rewritten.into_bytes();
                    buf.push(b'\n');
                    if pipe_w.write_all(&buf).await.is_err() {
                        break;
                    }
                    let _ = pipe_w.flush().await;
                }
            };

            let to_stdout = async move {
                while let Ok(Some(line)) = pipe_lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut buf = trimmed.as_bytes().to_vec();
                    buf.push(b'\n');
                    if stdout.write_all(&buf).await.is_err() {
                        break;
                    }
                    let _ = stdout.flush().await;
                }
            };

            tokio::select! {
                _ = to_pipe => {},
                _ = to_stdout => {},
            }
            Ok(())
        }
        Err(err) => {
            eprintln!("[agora-mcp-bridge] Hub offline ({err}); entering degraded MCP mode");
            while let Ok(Some(line)) = stdin_lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                let Some(id) = msg.get("id").cloned() else {
                    continue;
                };
                if method.starts_with("notifications/") {
                    continue;
                }
                let resp = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "agora", "version": "0.2.0" }
                        }
                    }),
                    "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": [] } }),
                    "tools/call" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("Agora Hub desktop app is not running (ipc: {pipe}). Launch Agora and retry.")
                            }],
                            "isError": true
                        }
                    }),
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("Method not found: {method}") }
                    }),
                };
                let mut out = serde_json::to_string(&resp)?;
                out.push('\n');
                stdout.write_all(out.as_bytes()).await?;
                stdout.flush().await?;
            }
            Ok(())
        }
    }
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
