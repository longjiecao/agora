//! Route B: Built-in `iroh` 1.7 QUIC P2P NAT-traversal transport (feature = `iroh-mesh`).
//!
//! Provides:
//! - Persistent Ed25519 identity (`iroh_secret.key`, Unix `0600`) so `EndpointId` never changes across restarts
//! - Length-prefixed (4-byte BE, 64 MiB cap) JSON framing over QUIC bidirectional streams
//! - Honest `LinkMode::P2p` vs `LinkMode::Relay` classification from `Connection` metadata
//! - Full integration with `MeshRegistry::run_connected_session` (shared Pair/Auth/Heartbeat/RPC-drain)

use crate::mesh::{MeshFrame, MeshRegistry, RemoteNodeInfo};
use crate::mesh_e2ee::MAX_E2EE_FRAME_BYTES;
use crate::mesh_invite::InviteIrohInfo;
use crate::mesh_transport::{LinkMode, TextTransport};
use crate::models::now_ms;
use anyhow::{anyhow, bail, Result};
use iroh::endpoint::{presets, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey, TransportAddr};
use serde_json::Value;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::{info, warn};

pub const AGORA_IROH_ALPN: &[u8] = b"agora/mesh/1";

fn iroh_secret_key_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("agora").join("iroh_secret.key")
}

fn load_or_create_secret_key() -> SecretKey {
    let path = iroh_secret_key_path();
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() == 32 {
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&bytes);
            return SecretKey::from_bytes(&arr);
        }
    }
    let key = SecretKey::generate();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
        {
            let _ = f.write_all(&key.to_bytes());
        }
    }
    #[cfg(not(unix))]
    {
        if let Err(e) = std::fs::write(&path, key.to_bytes()) {
            warn!("写入 iroh_secret.key 失败: {e}");
        }
    }
    key
}

async fn write_framed(send: &mut SendStream, text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    if bytes.len() > MAX_E2EE_FRAME_BYTES {
        bail!("iroh frame exceeds {} byte cap", MAX_E2EE_FRAME_BYTES);
    }
    let len = (bytes.len() as u32).to_be_bytes();
    send.write_all(&len).await?;
    send.write_all(bytes).await?;
    Ok(())
}

async fn read_framed(recv: &mut RecvStream) -> Result<String> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_E2EE_FRAME_BYTES {
        bail!("invalid iroh frame length: {len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await?;
    Ok(String::from_utf8(buf)?)
}

fn wrap_iroh_streams(
    mut send: SendStream,
    mut recv: RecvStream,
    link_mode: LinkMode,
    active_endpoint: String,
    relay_url: Option<String>,
) -> TextTransport {
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();

    let writer = tokio::spawn(async move {
        while let Some(txt) = rx.recv().await {
            if write_framed(&mut send, &txt).await.is_err() {
                break;
            }
        }
        let _ = send.finish();
    });
    let reader = tokio::spawn(async move {
        while let Ok(txt) = read_framed(&mut recv).await {
            if in_tx.send(txt).is_err() {
                break;
            }
        }
    });

    TextTransport {
        tx,
        rx: in_rx,
        link_mode,
        active_endpoint,
        relay_url,
        tasks: vec![writer, reader],
    }
}

pub(crate) async fn bind_iroh_endpoint() -> Result<Endpoint> {
    let secret = load_or_create_secret_key();
    let ep = Endpoint::builder(presets::N0)
        .secret_key(secret)
        .alpns(vec![AGORA_IROH_ALPN.to_vec()])
        .relay_mode(RelayMode::Default)
        .bind()
        .await
        .map_err(|e| anyhow!("bind iroh endpoint failed: {e}"))?;
    info!("iroh P2P endpoint bound: id={}", ep.id());
    Ok(ep)
}

pub(crate) fn build_invite_info(ep: &Endpoint) -> InviteIrohInfo {
    let addr = ep.addr();
    let relay = addr
        .addrs
        .iter()
        .find_map(|a| match a {
            TransportAddr::Relay(url) => Some(url.to_string()),
            _ => None,
        });
    let addrs = addr
        .addrs
        .iter()
        .filter_map(|a| match a {
            TransportAddr::Ip(sa) => Some(sa.to_string()),
            _ => None,
        })
        .take(4)
        .collect();
    InviteIrohInfo {
        id: ep.id().to_string(),
        relay,
        addrs,
    }
}

pub(crate) async fn dial_iroh_transport(
    ep: &Endpoint,
    remote_id_str: &str,
    relay_url_str: Option<&str>,
    direct_addrs: &[String],
) -> Result<TextTransport> {
    let remote_id = EndpointId::from_str(remote_id_str)
        .map_err(|e| anyhow!("invalid iroh EndpointId '{remote_id_str}': {e}"))?;
    let mut addr = EndpointAddr::new(remote_id);
    if let Some(ru) = relay_url_str.filter(|s| !s.trim().is_empty()) {
        if let Ok(parsed) = RelayUrl::from_str(ru) {
            addr = addr.with_relay_url(parsed);
        }
    }
    for s in direct_addrs {
        if let Ok(sa) = SocketAddr::from_str(s) {
            addr = addr.with_ip_addr(sa);
        }
    }

    let conn = tokio::time::timeout(
        Duration::from_secs(12),
        ep.connect(addr, AGORA_IROH_ALPN),
    )
    .await
    .map_err(|_| anyhow!("iroh connect timed out"))?
    .map_err(|e| anyhow!("iroh connect failed: {e}"))?;

    let (send, recv) = conn
        .open_bi()
        .await
        .map_err(|e| anyhow!("iroh open_bi failed: {e}"))?;

    let mut is_relay = true;
    let mut desc = format!("iroh {}", &remote_id_str[..8.min(remote_id_str.len())]);
    for p in conn.paths().iter() {
        if p.is_selected() && p.is_ip() {
            is_relay = false;
            desc = format!("iroh P2P ({})", p.remote_addr());
            break;
        }
    }
    let link_mode = if is_relay {
        LinkMode::Relay
    } else {
        LinkMode::P2p
    };
    let relay_used = if is_relay {
        relay_url_str.map(|s| s.to_string())
    } else {
        None
    };
    Ok(wrap_iroh_streams(send, recv, link_mode, desc, relay_used))
}

impl MeshRegistry {
    /// Lazily initialize the persistent `iroh` endpoint and start its accept loop.
    pub async fn ensure_iroh_started<F, M, MFut, D>(
        self: &Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) -> Result<()>
    where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: std::future::Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        let _init_guard = self.iroh_init_lock.lock().await;
        if self.iroh_endpoint.lock().unwrap().is_some() {
            return Ok(());
        }
        let ep = bind_iroh_endpoint().await?;
        *self.iroh_endpoint.lock().unwrap() = Some(ep.clone());

        let reg = Arc::clone(self);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(on_nodes_changed);
        let dispatcher: Arc<dyn Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync> =
            Arc::new(on_incoming_task);

        let handle = tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                let reg_c = Arc::clone(&reg);
                let notify_c = Arc::clone(&notify);
                let mcp_c = Arc::clone(&mcp_handler);
                let disp_c = Arc::clone(&dispatcher);
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else {
                        return;
                    };
                    let remote_ep_id = conn.remote_id().to_string();
                    let src_key = format!("iroh:{remote_ep_id}");
                    let Ok((send, recv)) = conn.accept_bi().await else {
                        return;
                    };
                    let mut is_relay = true;
                    let mut ep_desc = format!("iroh {}", &remote_ep_id[..8.min(remote_ep_id.len())]);
                    for p in conn.paths().iter() {
                        if p.is_selected() && p.is_ip() {
                            is_relay = false;
                            ep_desc = format!("iroh P2P ({})", p.remote_addr());
                            break;
                        }
                    }
                    let link_mode = if is_relay {
                        LinkMode::Relay
                    } else {
                        LinkMode::P2p
                    };
                    let mut transport = wrap_iroh_streams(send, recv, link_mode, ep_desc, None);

                    let first_txt =
                        match tokio::time::timeout(Duration::from_secs(10), transport.rx.recv())
                            .await
                        {
                            Ok(Some(t)) => t,
                            _ => {
                                transport.abort();
                                return;
                            }
                        };

                    let self_info = reg_c.self_node_info();
                    let auth_epoch = reg_c
                        .revocation_epoch
                        .load(std::sync::atomic::Ordering::SeqCst);
                    let authed = match serde_json::from_str::<MeshFrame>(&first_txt) {
                        Ok(MeshFrame::Auth {
                            token,
                            node_id,
                            node_name,
                            os,
                            arch,
                            harnesses,
                            toolchains,
                            default_workdir,
                        }) => {
                            if !reg_c.check_source_rate_limit(&src_key, 10) {
                                let ack = MeshFrame::AuthAck {
                                    ok: false,
                                    message: "鉴权失败次数过多，请 1 分钟后再试".into(),
                                    peer_info: None,
                                };
                                let _ = transport
                                    .tx
                                    .send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                return;
                            }
                            if !reg_c.is_valid_auth_token_for_node(&token, &node_id) {
                                reg_c.record_source_failure(&src_key);
                                let ack = MeshFrame::AuthAck {
                                    ok: false,
                                    message: "授权已失效、被吊销或节点身份不匹配".into(),
                                    peer_info: None,
                                };
                                let _ = transport
                                    .tx
                                    .send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                return;
                            }
                            reg_c.record_source_success(&src_key);
                            let ack = MeshFrame::AuthAck {
                                ok: true,
                                message: format!("welcome {node_name}"),
                                peer_info: Some(self_info),
                            };
                            let _ = transport
                                .tx
                                .send(serde_json::to_string(&ack).unwrap_or_default());
                            (node_id, node_name, os, arch, harnesses, toolchains, default_workdir)
                        }
                        Ok(MeshFrame::PairRequest {
                            code,
                            node_id,
                            node_name,
                            os,
                            arch,
                            harnesses,
                            toolchains,
                            default_workdir,
                        }) => {
                            if !reg_c.check_source_rate_limit(&src_key, 5) {
                                let ack = MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "尝试过于频繁，请 1 分钟后再试".into(),
                                    peer_info: None,
                                };
                                let _ = transport
                                    .tx
                                    .send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                return;
                            }
                            if !reg_c.consume_pairing_code(&code) {
                                reg_c.record_source_failure(&src_key);
                                reg_c.record_global_pair_failure();
                                let ack = MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "配对码无效或已过期".into(),
                                    peer_info: None,
                                };
                                let _ = transport
                                    .tx
                                    .send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                return;
                            }
                            reg_c.record_source_success(&src_key);
                            reg_c.record_pair_success_global();
                            let peer_tok = reg_c.issue_peer_token_named(&node_id, &node_name);
                            let ack = MeshFrame::PairAck {
                                ok: true,
                                issued_token: Some(peer_tok),
                                message: format!("配对成功：{node_name}"),
                                peer_info: Some(self_info),
                            };
                            let _ = transport
                                .tx
                                .send(serde_json::to_string(&ack).unwrap_or_default());
                            (node_id, node_name, os, arch, harnesses, toolchains, default_workdir)
                        }
                        _ => {
                            transport.abort();
                            return;
                        }
                    };

                    if reg_c
                        .revocation_epoch
                        .load(std::sync::atomic::Ordering::SeqCst)
                        != auth_epoch
                    {
                        transport.abort();
                        return;
                    }

                    let (node_id, node_name, os, arch, harnesses, toolchains, default_workdir) =
                        authed;
                    let now = now_ms();
                    let info = RemoteNodeInfo {
                        node_id,
                        node_name,
                        os,
                        arch,
                        harnesses,
                        toolchains,
                        default_workdir,
                        connected_at: now,
                        online: true,
                        link_mode: transport.link_mode,
                        rtt_ms: None,
                        active_endpoint: transport.active_endpoint.clone(),
                        relay_url: transport.relay_url.clone(),
                        proxy_mode: "iroh-quic".to_string(),
                        iroh_endpoint_id: Some(remote_ep_id),
                        paired_at: Some(now),
                        last_seen_at: now,
                    };
                    reg_c
                        .run_connected_session(
                            info,
                            transport,
                            notify_c,
                            Some(mcp_c),
                            disp_c,
                        )
                        .await;
                });
            }
        });
        *self.iroh_accept_abort.lock().unwrap() = Some(handle.abort_handle());
        Ok(())
    }

    pub async fn stop_iroh_endpoint(&self) {
        let _init_guard = self.iroh_init_lock.lock().await;
        if let Some(ah) = self.iroh_accept_abort.lock().unwrap().take() {
            ah.abort();
        }
        let ep = self.iroh_endpoint.lock().unwrap().take();
        if let Some(e) = ep {
            e.close().await;
            info!("iroh P2P endpoint closed");
        }
    }

    pub fn current_iroh_invite_info(&self) -> Option<InviteIrohInfo> {
        let ep = self.iroh_endpoint.lock().unwrap().clone()?;
        Some(build_invite_info(&ep))
    }

    pub async fn try_dial_iroh_peer(
        &self,
        remote_id: &str,
        relay_url: Option<&str>,
        direct_addrs: &[String],
    ) -> Result<TextTransport> {
        let ep = self
            .iroh_endpoint
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| anyhow!("iroh endpoint 尚未就绪"))?;
        dial_iroh_transport(&ep, remote_id, relay_url, direct_addrs).await
    }
}
