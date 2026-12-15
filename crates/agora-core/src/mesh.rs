//! Cross-machine WebSocket Mesh (Hub <-> Remote `agora-node`).
//!
//! v0.3 capabilities:
//! - Multi-endpoint failover (LAN, Tailscale/ZeroTier, WSS 443 relay)
//! - Per-node proxy configuration (`direct` / `system` / `http://` / `socks5://`)
//! - 6-digit one-time pairing codes (5-minute TTL) that issue a persistent token
//! - Sequence-numbered `TaskEvent` frames + `ResumeTask` replay after sleep/reconnect
//! - Remote `TaskDiff` (unified diff + `git format-patch` bundle) return & apply
//! - Secondary-machine IDE cascade (`McpForward` / `McpReply`) so Cursor/WorkBuddy/Antigravity
//!   on Computer B join Computer A's Agora group chat directly.

use crate::models::{now_ms, Agent};
use crate::proc::hidden_command;
use crate::runner::AgentEvent;
use anyhow::{anyhow, bail, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

pub const DEFAULT_MESH_BIND: &str = "0.0.0.0:19420";
const PAIRING_TTL_MS: i64 = 5 * 60 * 1000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteNodeInfo {
    pub node_id: String,
    pub node_name: String,
    pub os: String,
    pub arch: String,
    pub harnesses: Vec<String>,
    pub default_workdir: Option<String>,
    pub connected_at: i64,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairingCodeInfo {
    pub code: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDiffRecord {
    pub task_id: String,
    pub room_id: String,
    pub node_id: String,
    pub agent_handle: String,
    pub branch_name: String,
    pub unified_diff: String,
    pub patch_bundle: String,
    pub received_at: i64,
}

/// Wire frames exchanged over WebSocket between Agora Hub and `agora-node`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MeshFrame {
    Auth {
        token: String,
        node_id: String,
        node_name: String,
        os: String,
        arch: String,
        harnesses: Vec<String>,
        default_workdir: Option<String>,
    },
    AuthAck {
        ok: bool,
        message: String,
    },
    /// First-time pairing with 6-digit code (no manual long token copy).
    PairRequest {
        code: String,
        node_id: String,
        node_name: String,
        os: String,
        arch: String,
        harnesses: Vec<String>,
        default_workdir: Option<String>,
    },
    PairAck {
        ok: bool,
        issued_token: Option<String>,
        message: String,
    },
    Ping {
        ts: i64,
    },
    Pong {
        ts: i64,
    },
    DispatchTask {
        task_id: String,
        room_id: String,
        chain_id: String,
        agent: Agent,
        prompt: String,
        cwd: Option<String>,
        anti_sycophancy: bool,
        max_turns: u32,
        run_budget_secs: u64,
    },
    CancelTask {
        task_id: String,
    },
    /// Request replay of buffered events after reconnect/sleep.
    ResumeTask {
        task_id: String,
        last_seq: u64,
    },
    TaskEvent {
        task_id: String,
        #[serde(default)]
        seq: u64,
        room_id: String,
        agent_handle: String,
        event: AgentEvent,
    },
    /// Remote worktree diff + git patch returned to Hub for visual review & one-click apply.
    TaskDiff {
        task_id: String,
        room_id: String,
        agent_handle: String,
        branch_name: String,
        unified_diff: String,
        patch_bundle: String,
    },
    /// Secondary-machine local IDE MCP cascade -> Primary Hub MCP server.
    McpForward {
        req_id: String,
        payload: Value,
    },
    McpReply {
        req_id: String,
        payload: Option<Value>,
    },
}

struct ConnectedNode {
    info: RemoteNodeInfo,
    tx: mpsc::UnboundedSender<MeshFrame>,
}

/// Build a `reqwest::Client` honoring per-node proxy configuration:
/// - `None` or `"system"` -> system/env proxy (`HTTPS_PROXY` / `HTTP_PROXY`)
/// - `"direct"` -> bypass all proxies
/// - `"http://..."` / `"https://..."` / `"socks5://..."` -> explicit per-node proxy
pub fn build_http_client_with_proxy(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    match proxy_url.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None | Some("system") => {}
        Some("direct") => {
            builder = builder.no_proxy();
        }
        Some(url) => {
            let proxy =
                reqwest::Proxy::all(url).with_context(|| format!("invalid proxy URL '{url}'"))?;
            builder = builder.proxy(proxy);
        }
    }
    builder.build().context("build reqwest client")
}

/// Apply a remote `git format-patch` / unified patch bundle into a local repo cleanly.
pub fn apply_remote_patch(repo_path: impl AsRef<Path>, patch_bundle: &str) -> Result<String> {
    if patch_bundle.trim().is_empty() {
        bail!("empty patch bundle");
    }
    let tmp = std::env::temp_dir().join(format!("agora_remote_{}.patch", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, patch_bundle.as_bytes())?;

    // Check first without mutating working tree
    let check = hidden_command("git")
        .current_dir(repo_path.as_ref())
        .args(["apply", "--check", &tmp.to_string_lossy()])
        .output()?;
    if !check.status.success() {
        let _ = std::fs::remove_file(&tmp);
        bail!(
            "补丁预检冲突，未修改本地仓库: {}",
            String::from_utf8_lossy(&check.stderr).trim()
        );
    }

    let apply = hidden_command("git")
        .current_dir(repo_path.as_ref())
        .args(["apply", "--3way", &tmp.to_string_lossy()])
        .output()?;
    let _ = std::fs::remove_file(&tmp);
    if !apply.status.success() {
        bail!(
            "应用远端补丁失败: {}",
            String::from_utf8_lossy(&apply.stderr).trim()
        );
    }
    Ok("已将远端节点补丁安全应用至本地工作区".to_string())
}

pub fn load_or_create_mesh_token() -> String {
    if let Ok(tok) = std::env::var("AGORA_MESH_TOKEN") {
        if !tok.trim().is_empty() {
            return tok.trim().to_string();
        }
    }
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    let path: PathBuf = PathBuf::from(base).join("agora").join("mesh_token.txt");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let t = existing.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    let token = format!(
        "agora_{}",
        uuid::Uuid::new_v4().to_string().replace('-', "")
    );
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, &token);
    token
}

pub fn mesh_bind_addr() -> String {
    std::env::var("AGORA_MESH_BIND")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_MESH_BIND.to_string())
}

pub struct MeshRegistry {
    pub token: String,
    pub bind_addr: String,
    nodes: Mutex<HashMap<String, ConnectedNode>>,
    task_sinks: Mutex<HashMap<String, (mpsc::UnboundedSender<AgentEvent>, u64)>>,
    /// Active 6-digit pairing codes: `code -> expires_at_ms`.
    pairing_codes: Mutex<HashMap<String, i64>>,
    /// Remote diffs received per room (`room_id -> Vec<RemoteDiffRecord>`).
    remote_diffs: Mutex<HashMap<String, Vec<RemoteDiffRecord>>>,
}

impl MeshRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            token: load_or_create_mesh_token(),
            bind_addr: mesh_bind_addr(),
            nodes: Mutex::new(HashMap::new()),
            task_sinks: Mutex::new(HashMap::new()),
            pairing_codes: Mutex::new(HashMap::new()),
            remote_diffs: Mutex::new(HashMap::new()),
        })
    }

    /// Generate a 6-digit one-time pairing code valid for 5 minutes (e.g. `482-915`).
    pub fn create_pairing_code(&self) -> PairingCodeInfo {
        let bytes = uuid::Uuid::new_v4();
        let b = bytes.as_bytes();
        let n = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) % 1_000_000;
        let code = format!("{:03}-{:03}", n / 1000, n % 1000);
        let expires_at = now_ms() + PAIRING_TTL_MS;
        let mut map = self.pairing_codes.lock().unwrap();
        let now = now_ms();
        map.retain(|_, exp| *exp > now);
        map.insert(code.replace('-', ""), expires_at);
        PairingCodeInfo { code, expires_at }
    }

    fn consume_pairing_code(&self, raw: &str) -> bool {
        let normalized = raw.trim().replace('-', "");
        let mut map = self.pairing_codes.lock().unwrap();
        let now = now_ms();
        map.retain(|_, exp| *exp > now);
        map.remove(&normalized).is_some()
    }

    pub fn list_nodes(&self) -> Vec<RemoteNodeInfo> {
        self.nodes
            .lock()
            .unwrap()
            .values()
            .map(|n| n.info.clone())
            .collect()
    }

    pub fn list_remote_diffs(&self, room_id: &str) -> Vec<RemoteDiffRecord> {
        self.remote_diffs
            .lock()
            .unwrap()
            .get(room_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn send_to_node(&self, node_id: &str, frame: MeshFrame) -> Result<()> {
        let map = self.nodes.lock().unwrap();
        let node = map
            .get(node_id)
            .ok_or_else(|| anyhow!("remote node '{node_id}' is offline"))?;
        node.tx
            .send(frame)
            .map_err(|_| anyhow!("remote node '{node_id}' channel closed"))
    }

    pub fn register_task_sink(&self, task_id: &str, tx: mpsc::UnboundedSender<AgentEvent>) {
        self.task_sinks
            .lock()
            .unwrap()
            .insert(task_id.to_string(), (tx, 0));
    }

    pub fn remove_task_sink(&self, task_id: &str) {
        self.task_sinks.lock().unwrap().remove(task_id);
    }

    fn forward_task_event(&self, task_id: &str, seq: u64, event: AgentEvent) {
        let mut map = self.task_sinks.lock().unwrap();
        if let Some((tx, last_seq)) = map.get_mut(task_id) {
            // Deduplicate replayed events on reconnect
            if seq == 0 || seq > *last_seq {
                if seq > *last_seq {
                    *last_seq = seq;
                }
                let _ = tx.send(event);
            }
        }
    }

    /// Start the Hub WebSocket listener accepting remote `agora-node` workers
    /// and cascading remote IDE MCP requests through `mcp_handler`.
    pub async fn serve<F, M, MFut>(
        self: Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
    ) -> Result<()>
    where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
    {
        let on_change = Arc::new(on_nodes_changed);
        let listener = TcpListener::bind(&self.bind_addr)
            .await
            .with_context(|| format!("bind mesh WebSocket server on {}", self.bind_addr))?;
        info!("Agora Mesh WebSocket server listening on ws://{}", self.bind_addr);

        loop {
            let (stream, peer) = listener.accept().await?;
            let reg = Arc::clone(&self);
            let notify = Arc::clone(&on_change);
            let mcp_h = Arc::clone(&mcp_handler);
            tokio::spawn(async move {
                let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await else {
                    warn!("mesh ws handshake failed from {peer}");
                    return;
                };
                let (mut ws_write, mut ws_read) = ws_stream.split();

                let Some(Ok(WsMessage::Text(first_txt))) = ws_read.next().await else {
                    return;
                };

                // Accept either persistent Auth or 6-digit one-time PairRequest
                let (node_id, node_name, os, arch, harnesses, default_workdir) =
                    match serde_json::from_str::<MeshFrame>(&first_txt) {
                        Ok(MeshFrame::Auth {
                            token,
                            node_id,
                            node_name,
                            os,
                            arch,
                            harnesses,
                            default_workdir,
                        }) => {
                            if token != reg.token {
                                let ack = serde_json::to_string(&MeshFrame::AuthAck {
                                    ok: false,
                                    message: "invalid pairing token".into(),
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            let ack = serde_json::to_string(&MeshFrame::AuthAck {
                                ok: true,
                                message: format!("welcome {node_name}"),
                            })
                            .unwrap_or_default();
                            if ws_write.send(WsMessage::Text(ack.into())).await.is_err() {
                                return;
                            }
                            (node_id, node_name, os, arch, harnesses, default_workdir)
                        }
                        Ok(MeshFrame::PairRequest {
                            code,
                            node_id,
                            node_name,
                            os,
                            arch,
                            harnesses,
                            default_workdir,
                        }) => {
                            if !reg.consume_pairing_code(&code) {
                                let ack = serde_json::to_string(&MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "配对码无效或已过期".into(),
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            let ack = serde_json::to_string(&MeshFrame::PairAck {
                                ok: true,
                                issued_token: Some(reg.token.clone()),
                                message: format!("配对成功：{node_name}"),
                            })
                            .unwrap_or_default();
                            if ws_write.send(WsMessage::Text(ack.into())).await.is_err() {
                                return;
                            }
                            (node_id, node_name, os, arch, harnesses, default_workdir)
                        }
                        _ => return,
                    };

                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MeshFrame>();
                let info = RemoteNodeInfo {
                    node_id: node_id.clone(),
                    node_name: node_name.clone(),
                    os,
                    arch,
                    harnesses,
                    default_workdir,
                    connected_at: now_ms(),
                    online: true,
                };
                reg.nodes
                    .lock()
                    .unwrap()
                    .insert(node_id.clone(), ConnectedNode { info, tx: out_tx.clone() });
                info!("remote node connected: {node_name} ({node_id}) from {peer}");
                notify();

                let write_task = tokio::spawn(async move {
                    while let Some(frame) = out_rx.recv().await {
                        if let Ok(txt) = serde_json::to_string(&frame) {
                            if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                });

                while let Some(Ok(msg)) = ws_read.next().await {
                    if let WsMessage::Text(txt) = msg {
                        if let Ok(frame) = serde_json::from_str::<MeshFrame>(&txt) {
                            match frame {
                                MeshFrame::Ping { ts } => {
                                    let _ = out_tx.send(MeshFrame::Pong { ts });
                                }
                                MeshFrame::TaskEvent {
                                    task_id,
                                    seq,
                                    event,
                                    ..
                                } => {
                                    reg.forward_task_event(&task_id, seq, event);
                                }
                                MeshFrame::TaskDiff {
                                    task_id,
                                    room_id,
                                    agent_handle,
                                    branch_name,
                                    unified_diff,
                                    patch_bundle,
                                } => {
                                    let rec = RemoteDiffRecord {
                                        task_id,
                                        room_id: room_id.clone(),
                                        node_id: node_id.clone(),
                                        agent_handle,
                                        branch_name,
                                        unified_diff,
                                        patch_bundle,
                                        received_at: now_ms(),
                                    };
                                    reg.remote_diffs
                                        .lock()
                                        .unwrap()
                                        .entry(room_id)
                                        .or_default()
                                        .push(rec);
                                    notify();
                                }
                                MeshFrame::McpForward { req_id, payload } => {
                                    let h = Arc::clone(&mcp_h);
                                    let tx_reply = out_tx.clone();
                                    tokio::spawn(async move {
                                        let resp = h(payload).await;
                                        let _ = tx_reply.send(MeshFrame::McpReply {
                                            req_id,
                                            payload: resp,
                                        });
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }

                write_task.abort();
                reg.nodes.lock().unwrap().remove(&node_id);
                info!("remote node disconnected: {node_name} ({node_id})");
                notify();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_code_is_one_time_and_format_tolerant() {
        let reg = MeshRegistry::new();
        let info = reg.create_pairing_code();
        assert_eq!(info.code.len(), 7);
        assert!(reg.consume_pairing_code(&info.code.replace('-', "")));
        // Second use must fail
        assert!(!reg.consume_pairing_code(&info.code));
    }

    #[test]
    fn per_node_proxy_client_builder_accepts_direct_http_and_socks5() {
        assert!(build_http_client_with_proxy(None).is_ok());
        assert!(build_http_client_with_proxy(Some("direct")).is_ok());
        assert!(build_http_client_with_proxy(Some("http://127.0.0.1:7890")).is_ok());
        assert!(build_http_client_with_proxy(Some("socks5://127.0.0.1:1080")).is_ok());
    }

    #[test]
    fn mesh_frame_serde_roundtrip() {
        let f = MeshFrame::PairRequest {
            code: "123-456".into(),
            node_id: "n1".into(),
            node_name: "macbook".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            harnesses: vec!["claude".into(), "hermes".into()],
            default_workdir: Some("/Users/dev/work".into()),
        };
        let s = serde_json::to_string(&f).unwrap();
        let back: MeshFrame = serde_json::from_str(&s).unwrap();
        match back {
            MeshFrame::PairRequest { code, node_name, .. } => {
                assert_eq!(code, "123-456");
                assert_eq!(node_name, "macbook");
            }
            _ => panic!("unexpected frame"),
        }
    }
}
