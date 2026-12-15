//! agora-mcp-bridge — ultra-lightweight stdio <-> Windows Named Pipe MCP relay.
//!
//! Configured in Antigravity's `mcp_config.json`. It connects to the single-instance
//! Agora Desktop Hub over `\\.\pipe\agora-hub` (override with `AGORA_IPC_PIPE`) and
//! forwards newline-delimited JSON-RPC 2.0 frames in both directions.
//!
//! Keeping stdout strictly reserved for JSON-RPC frames; all logs go to stderr.

use agora_core::ipc::{connect_named_pipe, pipe_name};
use serde_json::{json, Value};
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("[agora-mcp-bridge] fatal: {e:#}");
        std::process::exit(1);
    }
}

async fn run() -> anyhow::Result<()> {
    let pipe = pipe_name();
    eprintln!("[agora-mcp-bridge] connecting to {pipe}");

    let stdin = BufReader::new(io::stdin());
    let mut stdin_lines = stdin.lines();
    let mut stdout = io::stdout();

    match connect_named_pipe(&pipe).await {
        Ok(client) => {
            eprintln!("[agora-mcp-bridge] connected to Agora Hub");
            let (pipe_r, mut pipe_w) = io::split(client);
            let mut pipe_lines = BufReader::new(pipe_r).lines();

            // Two-way async relay: stdin -> pipe AND pipe -> stdout.
            let to_pipe = async move {
                while let Ok(Some(line)) = stdin_lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let mut buf = trimmed.as_bytes().to_vec();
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
            // Graceful degraded mode: still speak MCP handshake so Antigravity
            // doesn't mark the server broken, and clearly tell the caller to launch Agora.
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
                if method == "notifications/initialized" {
                    continue;
                }
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                let resp = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": "2025-03-26",
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "agora", "version": "0.1.0" }
                        }
                    }),
                    "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": [] }
                    }),
                    "tools/call" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{
                                "type": "text",
                                "text": format!("Agora Hub desktop app is not running (pipe: {pipe}). Launch Agora and retry.")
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
