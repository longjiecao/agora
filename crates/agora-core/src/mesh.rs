//! Cross-machine WebSocket Mesh (Hub <-> Remote `agora-node`).
//!
//! Works identically across:
//! - LAN (`ws://192.168.x.x:19420`)
//! - Tailscale / ZeroTier (`ws://100.x.y.z:19420`)
//! - Public / Corporate NAT via TLS reverse proxy or relay (`wss://your-domain/ws`)
//!
//! Authenticated via a shared Bearer/Pairing Token persisted in `%APPDATA%/agora/mesh_token.txt`
//! (or overridden via `AGORA_MESH_TOKEN`).

use crate::models::{now_ms, Agent};
use crate::runner::AgentEvent;
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

pub const DEFAULT_MESH_BIND: &str = "0.0.0.0:19420";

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
    TaskEvent {
        task_id: String,
        room_id: String,
        agent_handle: String,
        event: AgentEvent,
    },
    TaskDiff {
        task_id: String,
        room_id: String,
        branch_name: String,
        unified_diff: String,
    },
}

struct ConnectedNode {
    info: RemoteNodeInfo,
    tx: mpsc::UnboundedSender<MeshFrame>,
}

/// Load or generate a persistent pairing token for `agora-node` authentication.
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
    /// Per-task event receivers keyed by `task_id`.
    task_sinks: Mutex<HashMap<String, mpsc::UnboundedSender<AgentEvent>>>,
}

impl MeshRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            token: load_or_create_mesh_token(),
            bind_addr: mesh_bind_addr(),
            nodes: Mutex::new(HashMap::new()),
            task_sinks: Mutex::new(HashMap::new()),
        })
    }

    pub fn list_nodes(&self) -> Vec<RemoteNodeInfo> {
        self.nodes
            .lock()
            .unwrap()
            .values()
            .map(|n| n.info.clone())
            .collect()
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

    pub fn register_task_sink(
        &self,
        task_id: &str,
        tx: mpsc::UnboundedSender<AgentEvent>,
    ) {
        self.task_sinks
            .lock()
            .unwrap()
            .insert(task_id.to_string(), tx);
    }

    pub fn remove_task_sink(&self, task_id: &str) {
        self.task_sinks.lock().unwrap().remove(task_id);
    }

    fn forward_task_event(&self, task_id: &str, event: AgentEvent) {
        if let Some(tx) = self.task_sinks.lock().unwrap().get(task_id) {
            let _ = tx.send(event);
        }
    }

    /// Start the Hub WebSocket listener accepting remote `agora-node` workers.
    pub async fn serve<F>(self: Arc<Self>, on_nodes_changed: F) -> Result<()>
    where
        F: Fn() + Send + Sync + 'static,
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
            tokio::spawn(async move {
                let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await else {
                    warn!("mesh ws handshake failed from {peer}");
                    return;
                };
                let (mut ws_write, mut ws_read) = ws_stream.split();

                // First frame MUST be Auth
                let Some(Ok(WsMessage::Text(first_txt))) = ws_read.next().await else {
                    return;
                };
                let Ok(MeshFrame::Auth {
                    token,
                    node_id,
                    node_name,
                    os,
                    arch,
                    harnesses,
                    default_workdir,
                }) = serde_json::from_str::<MeshFrame>(&first_txt)
                else {
                    return;
                };

                if token != reg.token {
                    let ack = serde_json::to_string(&MeshFrame::AuthAck {
                        ok: false,
                        message: "invalid pairing token".into(),
                    })
                    .unwrap_or_default();
                    let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                    warn!("mesh auth rejected from {peer} (node={node_name})");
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
                    .insert(node_id.clone(), ConnectedNode { info, tx: out_tx });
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
                                    let _ = reg.send_to_node(&node_id, MeshFrame::Pong { ts });
                                }
                                MeshFrame::TaskEvent { task_id, event, .. } => {
                                    reg.forward_task_event(&task_id, event);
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
    fn mesh_frame_serde_roundtrip() {
        let f = MeshFrame::Auth {
            token: "tok".into(),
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
            MeshFrame::Auth { node_name, harnesses, .. } => {
                assert_eq!(node_name, "macbook");
                assert_eq!(harnesses.len(), 2);
            }
            _ => panic!("unexpected frame"),
        }
    }
}
