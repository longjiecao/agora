//! Single-instance local IPC over Windows Named Pipe (`\\.\pipe\agora-hub`).
//!
//! `agora-desktop` (Tauri main process) runs the single Hub and hosts this pipe.
//! `agora-mcp-bridge` connects to the pipe and transparently relays newline-delimited
//! JSON-RPC 2.0 MCP frames between Antigravity's `stdio` and the live Hub.

use anyhow::{Context, Result};
use serde_json::Value;
use std::future::Future;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{debug, warn};

/// Default Windows Named Pipe path. Override with `AGORA_IPC_PIPE` for tests.
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\agora-hub";

pub fn pipe_name() -> String {
    std::env::var("AGORA_IPC_PIPE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_PIPE_NAME.to_string())
}

/// Start the Named Pipe JSON-RPC server. Each incoming line is parsed as JSON
/// and dispatched to `handler`; if `handler` returns `Some(val)` it is written
/// back as a single UTF-8 JSON line.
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
        // Immediately create the next instance so concurrent bridges never miss.
        server = ServerOptions::new()
            .create(&pipe)
            .with_context(|| format!("create next named pipe instance {pipe}"))?;

        let h = Arc::clone(&handler);
        tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(connected);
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
                if let Some(resp) = h(msg).await {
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
        });
    }
}

/// Connect to a running Agora Hub Named Pipe (used by `agora-mcp-bridge`).
#[cfg(windows)]
pub async fn connect_named_pipe(
    pipe: &str,
) -> Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;

    // ERROR_PIPE_BUSY = 231; retry briefly while server swaps instances.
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

#[cfg(all(test, windows))]
mod tests {
    use super::*;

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
        let (r, mut w) = tokio::io::split(client);
        w.write_all(b"{\"ping\":\"pong\"}\n").await.unwrap();
        w.flush().await.unwrap();

        let mut lines = BufReader::new(r).lines();
        let line = lines.next_line().await.unwrap().unwrap();
        let val: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(val["echo"], "pong");
        srv.abort();
    }
}
