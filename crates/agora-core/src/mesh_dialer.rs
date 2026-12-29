//! R-14 A+B Mesh Dialer, Invite Manager, Persistent Peer Tokens, Heartbeat & Revocation.
//!
//! Batch 5A/5B hardening:
//! - Atomic `peer_tokens.json` writes under process mutex (backup on corrupt JSON, Unix `0600`)
//! - Persistent host `relay_secret.txt` (256-bit CSPRNG, `0600`) so relay channels & E2EE PSKs
//!   survive pairing-code expiry & host restarts and resist offline 6-digit MITM guessing
//! - Per-source rate limiting for `Auth` and `PairRequest` (no shared `0.0.0.0` DoS bucket)
//! - `revocation_epoch` bump + cancel `host_relay_cancels` + `auto_connect = false` on revoke
//! - Monotonic `dial_gen` & `resolved_node_id` on `OutboundHandle` (eliminates split ID bugs
//!   and old-task-removes-new-handle race)
//! - Symmetric guarded `mcp_handler` passed into outbound peer sessions
//! - `LinkMode::DirectWan` distinguishes non-LAN direct WS from actual relay links

use crate::assets;
use crate::mesh::{
    dial_ws_with_proxy, ConnectedNode, DialStateInfo, MeshFrame, MeshRegistry, OutboundHandle,
    RemoteDiffRecord, RemoteNodeInfo,
};
use crate::mesh_e2ee::{derive_rendezvous_id, random_hex_256};
use crate::mesh_invite::{
    detect_lan_ws_endpoints, extract_port_from_bind, is_private_or_lan_host, redact_url_for_log,
    InviteBundle, InviteIrohInfo, InvitePayload, InviteRelayInfo,
};
use crate::mesh_transport::{dial_relay_auto_e2ee, LinkMode, TextTransport};
use crate::models::{now_ms, AuthorizedPeerInfo, MeshSettings, RemoteNodeProfile};
use anyhow::{anyhow, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Notify};
use tracing::{info, warn};

const HEARTBEAT_INTERVAL_SECS: u64 = 10;
const IDLE_TIMEOUT_SECS: u64 = 30;
const LAN_PROBE_TIMEOUT_MS: u64 = 1500;
const RATE_WINDOW_MS: i64 = 60_000;

fn peer_tokens_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn agora_data_dir() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("agora")
}

fn peer_tokens_file_path() -> PathBuf {
    agora_data_dir().join("peer_tokens.json")
}

fn host_relay_secret_path() -> PathBuf {
    agora_data_dir().join("relay_secret.txt")
}

fn write_secret_file_atomic(path: &PathBuf, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Persistent high-entropy 256-bit host secret used to derive relay channel ID + E2EE PSK.
pub fn load_or_create_host_relay_secret() -> String {
    let path = host_relay_secret_path();
    if let Ok(raw) = std::fs::read_to_string(&path) {
        let t = raw.trim();
        if t.len() >= 32 {
            return t.to_string();
        }
    }
    let secret = random_hex_256();
    if let Err(e) = write_secret_file_atomic(&path, secret.as_bytes()) {
        warn!("写入 relay_secret.txt 失败: {e}");
    }
    secret
}

fn load_outbound_peer_tokens_locked() -> Result<HashMap<String, String>> {
    let path = peer_tokens_file_path();
    let raw = match std::fs::read_to_string(&path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(e) => return Err(e.into()),
    };
    if raw.trim().is_empty() {
        return Ok(HashMap::new());
    }
    match serde_json::from_str::<HashMap<String, String>>(&raw) {
        Ok(map) => Ok(map),
        Err(e) => {
            // Backup corrupt file instead of silently wiping all saved peer tokens!
            let bak = path.with_extension(format!("corrupt-{}.bak", now_ms()));
            let _ = std::fs::copy(&path, &bak);
            Err(anyhow!(
                "peer_tokens.json 解析失败（已备份至 {}）: {e}",
                bak.display()
            ))
        }
    }
}

pub fn load_saved_peer_token(node_id: &str) -> Option<String> {
    let _g = peer_tokens_lock().lock().unwrap_or_else(|e| e.into_inner());
    load_outbound_peer_tokens_locked()
        .ok()
        .and_then(|m| m.get(node_id).cloned())
}

pub fn save_outbound_peer_token(node_id: &str, token: &str) {
    let _g = peer_tokens_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut map = match load_outbound_peer_tokens_locked() {
        Ok(m) => m,
        Err(e) => {
            warn!("{e:#} — 拒绝覆盖损坏的 peer_tokens.json");
            return;
        }
    };
    map.insert(node_id.to_string(), token.to_string());
    if let Ok(data) = serde_json::to_vec_pretty(&map) {
        if let Err(e) = write_secret_file_atomic(&peer_tokens_file_path(), &data) {
            warn!("原子写入 peer_tokens.json 失败 ({node_id}): {e}");
        }
    }
}

pub fn remove_outbound_peer_token(node_id: &str) {
    let _g = peer_tokens_lock().lock().unwrap_or_else(|e| e.into_inner());
    let Ok(mut map) = load_outbound_peer_tokens_locked() else {
        return;
    };
    if map.remove(node_id).is_some() {
        if let Ok(data) = serde_json::to_vec_pretty(&map) {
            let _ = write_secret_file_atomic(&peer_tokens_file_path(), &data);
        }
    }
}

fn host_of_ws_url(url: &str) -> String {
    if let Ok(u) = url::Url::parse(url.trim()) {
        if let Some(h) = u.host_str() {
            return h.trim_matches(['[', ']']).to_string();
        }
    }
    url.to_string()
}

fn effective_routing_mode(profile: &RemoteNodeProfile, settings: &MeshSettings) -> String {
    match profile.transport_mode.trim().to_ascii_lowercase().as_str() {
        "relay_only" | "iroh_only" | "lan_only" => profile.transport_mode.to_ascii_lowercase(),
        _ => match settings.routing_policy.trim().to_ascii_lowercase().as_str() {
            "relay_only" | "iroh_only" | "lan_only" => settings.routing_policy.to_ascii_lowercase(),
            _ => "auto".to_string(),
        },
    }
}

fn wrap_ws_transport(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    link_mode: LinkMode,
    active_endpoint: String,
) -> TextTransport {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let (mut ws_write, mut ws_read) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();

    let writer = tokio::spawn(async move {
        while let Some(txt) = rx.recv().await {
            if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                break;
            }
        }
    });
    let reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_read.next().await {
            if in_tx.is_closed() {
                break;
            }
            match msg {
                WsMessage::Text(txt) => {
                    if in_tx.send(txt.to_string()).is_err() {
                        break;
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    TextTransport {
        tx,
        rx: in_rx,
        link_mode,
        active_endpoint,
        relay_url: None,
        tasks: vec![writer, reader],
    }
}

impl MeshRegistry {
    pub fn get_mesh_settings(&self) -> MeshSettings {
        self.db
            .lock()
            .unwrap()
            .clone()
            .and_then(|db| db.get_mesh_settings().ok())
            .unwrap_or_default()
    }

    pub fn invite_attempts_left(&self) -> u32 {
        let g = self.pairing_guard.lock().unwrap();
        5u32.saturating_sub(g.0)
    }

    pub fn check_source_rate_limit(&self, key: &str, max_fails: u32) -> bool {
        let now = now_ms();
        let mut map = self.source_rate_guard.lock().unwrap();
        map.retain(|_, (_, start)| now - *start < RATE_WINDOW_MS);
        map.get(key).map(|(fails, _)| *fails < max_fails).unwrap_or(true)
    }

    pub fn record_source_failure(&self, key: &str) {
        let now = now_ms();
        let mut map = self.source_rate_guard.lock().unwrap();
        let entry = map.entry(key.to_string()).or_insert((0, now));
        if now - entry.1 >= RATE_WINDOW_MS {
            *entry = (1, now);
        } else {
            entry.0 = entry.0.saturating_add(1);
        }
    }

    pub fn record_source_success(&self, key: &str) {
        self.source_rate_guard.lock().unwrap().remove(key);
    }

    pub fn list_dial_states(&self) -> Vec<DialStateInfo> {
        self.dial_states.lock().unwrap().values().cloned().collect()
    }

    pub(crate) fn set_dial_state(
        &self,
        node_id: &str,
        node_name: &str,
        phase: &str,
        detail: impl Into<String>,
        attempt: u32,
        notify: &(dyn Fn() + Send + Sync),
    ) {
        self.dial_states.lock().unwrap().insert(
            node_id.to_string(),
            DialStateInfo {
                node_id: node_id.to_string(),
                node_name: node_name.to_string(),
                phase: phase.to_string(),
                detail: detail.into(),
                attempt,
                updated_at: now_ms(),
            },
        );
        notify();
    }

    pub fn update_node_rtt(&self, node_id: &str, conn_gen: u64, sent_ts: i64) {
        let now = now_ms();
        let rtt = (now - sent_ts).max(0) as u64;
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(n) = nodes.get_mut(node_id) {
            if n.conn_gen == conn_gen {
                n.info.rtt_ms = Some(rtt);
                n.info.last_seen_at = now;
            }
        }
    }

    pub fn touch_node_seen(&self, node_id: &str, conn_gen: u64) {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(n) = nodes.get_mut(node_id) {
            if n.conn_gen == conn_gen {
                n.info.last_seen_at = now_ms();
            }
        }
    }

    pub fn list_authorized_peers(&self) -> Vec<AuthorizedPeerInfo> {
        let online_ids: std::collections::HashSet<String> = self
            .nodes
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        let Some(db) = self.db.lock().unwrap().clone() else {
            return Vec::new();
        };
        let mut rows = db.list_authorized_peers().unwrap_or_default();
        for r in &mut rows {
            r.online = r.revoked_at.is_none() && online_ids.contains(&r.peer_node_id);
        }
        rows
    }

    /// Revoke all active pairing codes and stop pending host-side relay invite listeners.
    pub fn revoke_invite_codes(&self) {
        self.pairing_codes.lock().unwrap().clear();
        let cancels: Vec<_> = self.host_relay_cancels.lock().unwrap().drain().collect();
        for (_, tx) in cancels {
            let _ = tx.send(true);
        }
    }

    fn find_outbound_keys_matching(&self, node_id: &str) -> Vec<String> {
        self.outbound_tasks
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, h)| {
                k.as_str() == node_id
                    || h.resolved_node_id
                        .lock()
                        .unwrap()
                        .as_deref()
                        == Some(node_id)
            })
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Cancel active outbound dial/reconnect loop(s) matching either `profile.node_id` or `resolved_node_id`.
    pub fn cancel_peer_dial(&self, node_id: &str) -> bool {
        let keys = self.find_outbound_keys_matching(node_id);
        let mut any = false;
        for k in keys {
            if let Some(handle) = self.outbound_tasks.lock().unwrap().remove(&k) {
                let _ = handle.cancel_tx.send(true);
                any = true;
            }
            if let Some(ds) = self.dial_states.lock().unwrap().get_mut(&k) {
                ds.phase = "cancelled".to_string();
                ds.detail = "已取消连接".to_string();
                ds.updated_at = now_ms();
            }
        }
        any
    }

    /// Disconnect a peer cleanly while KEEPING its persisted authorization token for future reconnect.
    pub fn disconnect_peer(&self, node_id: &str) -> bool {
        let mut target_ids = vec![node_id.to_string()];
        for k in self.find_outbound_keys_matching(node_id) {
            if let Some(h) = self.outbound_tasks.lock().unwrap().get(&k) {
                if let Some(rid) = h.resolved_node_id.lock().unwrap().clone() {
                    if !target_ids.contains(&rid) {
                        target_ids.push(rid);
                    }
                }
            }
            if !target_ids.contains(&k) {
                target_ids.push(k);
            }
        }

        let cancelled = self.cancel_peer_dial(node_id);
        let mut disconnected = cancelled;
        for tid in target_ids {
            if let Some(conn) = self.nodes.lock().unwrap().remove(&tid) {
                let _ = conn.abort_tx.send(true);
                self.remote_skills.lock().unwrap().remove(&tid);
                self.remote_mcp_catalogs.lock().unwrap().remove(&tid);
                self.fail_pending_for_node(&tid);
                disconnected = true;
            }
        }
        disconnected
    }

    /// Revoke a peer's long-term token permanently (host + client), bump epoch to close TOCTOU,
    /// disable `auto_connect`, drop live socket, and cancel active relay/outbound loops.
    pub fn revoke_peer_token(&self, node_id: &str) -> Result<usize> {
        self.revocation_epoch.fetch_add(1, Ordering::SeqCst);
        let mut count = 0usize;
        if let Some(db) = self.db.lock().unwrap().clone() {
            count = db.revoke_peer_token_by_node(node_id)?;
            let _ = db.set_remote_node_auto_connect(node_id, false);
        }
        {
            let mut mem = self.issued_tokens.lock().unwrap();
            let before = mem.len();
            mem.retain(|_, nid| nid != node_id);
            count += before - mem.len();
        }
        for k in self.find_outbound_keys_matching(node_id) {
            remove_outbound_peer_token(&k);
            if let Some(db) = self.db.lock().unwrap().clone() {
                let _ = db.set_remote_node_auto_connect(&k, false);
            }
        }
        remove_outbound_peer_token(node_id);
        self.disconnect_peer(node_id);
        Ok(count)
    }

    /// Wake up an active outbound dial loop immediately (skips backoff wait).
    pub fn trigger_reconnect_peer(&self, node_id: &str) -> bool {
        let keys = self.find_outbound_keys_matching(node_id);
        let mut woke = false;
        let map = self.outbound_tasks.lock().unwrap();
        for k in keys {
            if let Some(handle) = map.get(&k) {
                handle.reconnect_notify.notify_waiters();
                woke = true;
            }
        }
        woke
    }

    pub fn iroh_available(&self) -> bool {
        cfg!(feature = "iroh-mesh")
    }

    #[cfg(not(feature = "iroh-mesh"))]
    pub fn current_iroh_invite_info(&self) -> Option<InviteIrohInfo> {
        None
    }

    /// Start Route B (`iroh`) endpoint in the background if compiled with `iroh-mesh` and enabled.
    #[allow(unused_variables)]
    pub fn start_iroh_background<F, M, MFut, D>(
        self: &Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        #[cfg(feature = "iroh-mesh")]
        {
            let settings = self.get_mesh_settings();
            if !settings.iroh_enabled || matches!(settings.routing_policy.as_str(), "lan_only" | "relay_only") {
                return;
            }
            let reg = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(e) = reg
                    .ensure_iroh_started(on_nodes_changed, mcp_handler, on_incoming_task)
                    .await
                {
                    warn!("iroh P2P endpoint 启动失败（不影响 LAN 与自建中继）: {e:#}");
                }
            });
        }
    }

    pub fn stop_iroh_background(self: &Arc<Self>) {
        #[cfg(feature = "iroh-mesh")]
        {
            let reg = Arc::clone(self);
            tokio::spawn(async move {
                reg.stop_iroh_endpoint().await;
            });
        }
    }

    /// Stop the persistent host-side `agora-relay` listener (if running).
    pub fn stop_persistent_relay_host(&self) {
        if let Some((_, _, tx)) = self.persistent_relay_cancel.lock().unwrap().take() {
            let _ = tx.send(true);
        }
    }

    fn persistent_relay_sig(settings: &MeshSettings) -> String {
        let key_hash = settings
            .relay_auth_key
            .as_deref()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(crate::mesh_e2ee::sha256_hex)
            .unwrap_or_default();
        let url = settings.custom_relay_url.as_deref().unwrap_or("").trim();
        let proxy = settings.relay_proxy_url.as_deref().unwrap_or("").trim();
        format!("{url}|{key_hash}|{proxy}")
    }

    /// Ensure host-side persistent `agora-relay` listener is running when custom relay is configured.
    /// Restarts automatically if URL/key/proxy changed; stops if custom relay is disabled.
    pub fn ensure_persistent_relay_host<F, M, MFut, D>(
        self: &Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        let settings = self.get_mesh_settings();
        if !matches!(settings.routing_policy.as_str(), "auto" | "relay_only")
            || settings.relay_mode != "custom"
        {
            self.stop_persistent_relay_host();
            return;
        }
        let Some(url) = settings
            .custom_relay_url
            .clone()
            .filter(|s| !s.trim().is_empty())
        else {
            self.stop_persistent_relay_host();
            return;
        };
        let sig = Self::persistent_relay_sig(&settings);
        let (listener_gen, cancel_rx) = {
            let mut slot = self.persistent_relay_cancel.lock().unwrap();
            if let Some((_, existing_sig, existing_tx)) = slot.as_ref() {
                if existing_sig == &sig && !existing_tx.is_closed() {
                    return;
                }
            }
            if let Some((_, _, old_tx)) = slot.take() {
                let _ = old_tx.send(true);
            }
            let gen = self.next_dial_gen.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = watch::channel(false);
            *slot = Some((gen, sig, tx));
            (gen, rx)
        };
        let secret = load_or_create_host_relay_secret();
        let channel = derive_rendezvous_id(&secret);
        let reg = Arc::clone(self);
        tokio::spawn(async move {
            reg.serve_relay_channel(
                url,
                channel,
                secret,
                settings.relay_auth_key,
                settings.relay_proxy_url,
                i64::MAX, // persistent across restarts & >5min reconnects!
                listener_gen,
                cancel_rx,
                on_nodes_changed,
                mcp_handler,
                on_incoming_task,
            )
            .await;
        });
    }

    /// Create a compact `agora://v1/` invite bundle respecting current `MeshSettings`.
    pub fn create_invite_bundle<F, M, MFut, D>(
        self: &Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) -> Result<InviteBundle>
    where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        let settings = self.get_mesh_settings();
        let mode = settings.routing_policy.clone();

        if mode == "relay_only"
            && (settings.relay_mode != "custom"
                || settings
                    .custom_relay_url
                    .as_deref()
                    .map(|s| s.trim().is_empty())
                    .unwrap_or(true))
        {
            return Err(anyhow!(
                "当前选路策略为「仅自建中继」，请先在「设置」中选择「自建 agora-relay」并填写 https:// 地址"
            ));
        }

        let pair_info = self.create_pairing_code();
        let normalized_code = pair_info.code.replace('-', "");
        let port = extract_port_from_bind(&self.bind_addr);
        let lan_addrs = detect_lan_ws_endpoints(port);
        let self_info = self.self_node_info();

        let include_relay = matches!(mode.as_str(), "auto" | "relay_only")
            && settings.relay_mode == "custom"
            && settings
                .custom_relay_url
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);

        let relay_info = if include_relay {
            let url = settings.custom_relay_url.clone().unwrap();
            let secret = load_or_create_host_relay_secret();
            let channel = derive_rendezvous_id(&secret);
            self.ensure_persistent_relay_host(
                on_nodes_changed,
                mcp_handler,
                on_incoming_task,
            );
            Some(InviteRelayInfo {
                url,
                channel,
                secret: Some(secret),
            })
        } else {
            None
        };

        let include_iroh = matches!(mode.as_str(), "auto" | "iroh_only") && settings.iroh_enabled;
        let iroh_info: Option<InviteIrohInfo> = if include_iroh {
            self.current_iroh_invite_info()
        } else {
            None
        };

        let payload = InvitePayload {
            v: 1,
            node_id: Some(self_info.node_id),
            name: self_info.node_name,
            lan: lan_addrs.clone(),
            relay: relay_info.clone(),
            iroh: iroh_info.clone(),
            code: normalized_code,
            exp: pair_info.expires_at,
        };
        let invite_code = payload.encode()?;

        Ok(InviteBundle {
            invite_code,
            pair_code: pair_info.code,
            expires_at: pair_info.expires_at,
            attempts_left: self.invite_attempts_left(),
            lan_addrs,
            relay_url: relay_info.map(|r| r.url),
            iroh_endpoint_id: iroh_info.map(|i| i.id),
            mode,
        })
    }

    /// Host-side E2EE listener on a persistent `agora-relay` rendezvous channel.
    #[allow(clippy::too_many_arguments)]
    pub async fn serve_relay_channel<F, M, MFut, D>(
        self: Arc<Self>,
        relay_url: String,
        channel: String,
        channel_secret: String,
        auth_key: Option<String>,
        relay_proxy_url: Option<String>,
        expires_at_ms: i64,
        listener_gen: u64,
        mut cancel_rx: watch::Receiver<bool>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        // Derive a stable host role token so random clients cannot hijack the host slot!
        let host_role_token = derive_rendezvous_id(&format!("host-slot:{channel_secret}"));
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(on_nodes_changed);
        let dispatcher: Arc<dyn Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync> =
            Arc::new(on_incoming_task);

        info!(
            "relay host listening on {}... via {}",
            &channel[..8.min(channel.len())],
            redact_url_for_log(&relay_url)
        );

        loop {
            if *cancel_rx.borrow() || now_ms() > expires_at_ms {
                break;
            }
            let dial_res = tokio::select! {
                _ = cancel_rx.changed() => break,
                res = dial_relay_auto_e2ee(
                    &relay_url,
                    &channel,
                    &channel_secret,
                    "host",
                    false,
                    relay_proxy_url.as_deref(),
                    auth_key.as_deref(),
                    Some(&host_role_token),
                ) => res,
            };
            match dial_res {
                Ok(mut transport) => {
                    let first_txt = tokio::select! {
                        _ = cancel_rx.changed() => {
                            transport.abort();
                            break;
                        }
                        res = tokio::time::timeout(Duration::from_secs(10), transport.rx.recv()) => {
                            match res {
                                Ok(Some(t)) => t,
                                _ => {
                                    transport.abort();
                                    continue;
                                }
                            }
                        }
                    };

                    let self_info = self.self_node_info();
                    let auth_epoch = self.revocation_epoch.load(Ordering::SeqCst);
                    let src_key = format!("relay:{}", &channel[..12.min(channel.len())]);
                    let auth_res = match serde_json::from_str::<MeshFrame>(&first_txt) {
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
                            if !self.check_source_rate_limit(&src_key, 10) {
                                let ack = MeshFrame::AuthAck {
                                    ok: false,
                                    message: "鉴权失败次数过多，请 1 分钟后再试".into(),
                                    peer_info: None,
                                };
                                let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                continue;
                            }
                            if !self.is_valid_auth_token_for_node(&token, &node_id) {
                                self.record_source_failure(&src_key);
                                let ack = MeshFrame::AuthAck {
                                    ok: false,
                                    message: "授权已失效、被吊销或节点身份不匹配".into(),
                                    peer_info: None,
                                };
                                let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                continue;
                            }
                            self.record_source_success(&src_key);
                            let ack = MeshFrame::AuthAck {
                                ok: true,
                                message: format!("welcome {node_name}"),
                                peer_info: Some(self_info),
                            };
                            let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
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
                            if !self.check_source_rate_limit(&src_key, 5) {
                                let ack = MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "尝试过于频繁，请 1 分钟后再试".into(),
                                    peer_info: None,
                                };
                                let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                continue;
                            }
                            if !self.consume_pairing_code(&code) {
                                self.record_source_failure(&src_key);
                                self.record_global_pair_failure();
                                let ack = MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "配对码无效、已过期或尝试次数过多".into(),
                                    peer_info: None,
                                };
                                let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
                                transport.flush_and_abort(Duration::from_millis(200)).await;
                                continue;
                            }
                            self.record_source_success(&src_key);
                            self.record_pair_success_global();
                            let peer_tok = self.issue_peer_token_named(&node_id, &node_name);
                            let ack = MeshFrame::PairAck {
                                ok: true,
                                issued_token: Some(peer_tok),
                                message: format!("配对成功：{node_name}"),
                                peer_info: Some(self_info),
                            };
                            let _ = transport.tx.send(serde_json::to_string(&ack).unwrap_or_default());
                            (node_id, node_name, os, arch, harnesses, toolchains, default_workdir)
                        }
                        _ => {
                            transport.abort();
                            continue;
                        }
                    };

                    if self.revocation_epoch.load(Ordering::SeqCst) != auth_epoch {
                        transport.abort();
                        continue;
                    }

                    let (node_id, node_name, os, arch, harnesses, toolchains, default_workdir) = auth_res;
                    let now = now_ms();
                    let info = RemoteNodeInfo {
                        node_id: node_id.clone(),
                        node_name: node_name.clone(),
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
                        proxy_mode: "relay-e2ee".to_string(),
                        iroh_endpoint_id: None,
                        paired_at: Some(now),
                        last_seen_at: now,
                    };
                    self.run_connected_session(
                        info,
                        transport,
                        Arc::clone(&notify),
                        Some(Arc::clone(&mcp_handler)),
                        Arc::clone(&dispatcher),
                    )
                    .await;
                }
                Err(e) => {
                    warn!("relay host wait retry ({}): {e:#}", redact_url_for_log(&relay_url));
                    tokio::select! {
                        _ = cancel_rx.changed() => break,
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                }
            }
        }

        let mut slot = self.persistent_relay_cancel.lock().unwrap();
        if let Some((gen, _, _)) = slot.as_ref() {
            if *gen == listener_gen {
                *slot = None;
            }
        }
    }

    /// Unified session runner shared by inbound WS, inbound Relay E2EE, inbound Iroh, and outbound dialer.
    pub(crate) async fn run_connected_session<M, MFut>(
        self: &Arc<Self>,
        info: RemoteNodeInfo,
        mut transport: TextTransport,
        notify: Arc<dyn Fn() + Send + Sync>,
        mcp_handler: Option<Arc<M>>,
        dispatcher: Arc<dyn Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync>,
    ) where
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
    {
        let remote_id = info.node_id.clone();
        let remote_name = info.node_name.clone();
        let conn_gen = self.next_conn_gen.fetch_add(1, Ordering::SeqCst);
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MeshFrame>();
        let (abort_tx, mut abort_rx) = watch::channel(false);

        if let Some(prev) = self.nodes.lock().unwrap().insert(
            remote_id.clone(),
            ConnectedNode {
                conn_gen,
                info,
                tx: out_tx.clone(),
                abort_tx,
            },
        ) {
            let _ = prev.abort_tx.send(true);
        }

        let local_self = self.self_node_info();
        let _ = out_tx.send(MeshFrame::SkillManifest {
            node_id: local_self.node_id.clone(),
            node_name: local_self.node_name.clone(),
            skills: assets::build_local_skill_manifest(None, &local_self.node_name),
        });
        let _ = out_tx.send(MeshFrame::McpCatalogReport {
            node_id: local_self.node_id.clone(),
            node_name: local_self.node_name.clone(),
            entries: self
                .mcp_gateway
                .build_exposed_catalog(&local_self.node_id, &local_self.node_name),
            templates: self.mcp_gateway.build_stateless_templates(),
        });
        notify();

        let tx_raw = transport.tx.clone();
        let writer = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if let Ok(txt) = serde_json::to_string(&frame) {
                    if tx_raw.send(txt).is_err() {
                        break;
                    }
                }
            }
        });

        let mut hb = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
        let mut last_rx = tokio::time::Instant::now();

        loop {
            tokio::select! {
                _ = abort_rx.changed() => {
                    if *abort_rx.borrow() {
                        break;
                    }
                }
                _ = hb.tick() => {
                    if last_rx.elapsed() > Duration::from_secs(IDLE_TIMEOUT_SECS) {
                        warn!("peer {remote_name} ({remote_id}) idle > {IDLE_TIMEOUT_SECS}s, reconnecting");
                        break;
                    }
                    let _ = out_tx.send(MeshFrame::Ping { ts: now_ms() });
                }
                maybe_txt = transport.rx.recv() => {
                    let Some(txt) = maybe_txt else {
                        break;
                    };
                    last_rx = tokio::time::Instant::now();
                    if let Ok(frame) = serde_json::from_str::<MeshFrame>(&txt) {
                        match frame {
                            MeshFrame::Ping { ts } => {
                                let _ = out_tx.send(MeshFrame::Pong { ts });
                            }
                            MeshFrame::Pong { ts } => {
                                self.update_node_rtt(&remote_id, conn_gen, ts);
                                notify();
                            }
                            MeshFrame::TaskEvent { task_id, seq, event, .. } => {
                                self.touch_node_seen(&remote_id, conn_gen);
                                self.forward_task_event(&task_id, seq, event);
                            }
                            MeshFrame::TaskDiff {
                                task_id,
                                room_id,
                                agent_handle,
                                branch_name,
                                unified_diff,
                                patch_bundle,
                            } => {
                                const MAX_DIFF_BYTES: usize = 256 * 1024;
                                const MAX_DIFFS_PER_ROOM: usize = 30;
                                let mut diffs = self.remote_diffs.lock().unwrap();
                                let list = diffs.entry(room_id.clone()).or_default();
                                if list.len() >= MAX_DIFFS_PER_ROOM {
                                    let excess = list.len() + 1 - MAX_DIFFS_PER_ROOM;
                                    list.drain(0..excess);
                                }
                                list.push(RemoteDiffRecord {
                                    task_id,
                                    room_id,
                                    node_id: remote_id.clone(),
                                    agent_handle,
                                    branch_name,
                                    unified_diff: unified_diff.chars().take(MAX_DIFF_BYTES).collect(),
                                    patch_bundle: patch_bundle.chars().take(MAX_DIFF_BYTES).collect(),
                                    received_at: now_ms(),
                                });
                                notify();
                            }
                            MeshFrame::McpForward { req_id, payload } => {
                                if let Some(ref h_arc) = mcp_handler {
                                    let h = Arc::clone(h_arc);
                                    let tx_reply = out_tx.clone();
                                    tokio::spawn(async move {
                                        let resp = h(payload).await;
                                        let _ = tx_reply.send(MeshFrame::McpReply {
                                            req_id,
                                            payload: resp,
                                        });
                                    });
                                }
                            }
                            MeshFrame::DispatchTask { .. } | MeshFrame::CancelTask { .. } => {
                                dispatcher(frame, out_tx.clone());
                            }
                            other => {
                                self.handle_skill_frame(
                                    &remote_id,
                                    &remote_name,
                                    other,
                                    &out_tx,
                                    &*notify,
                                );
                            }
                        }
                    }
                }
            }
        }

        writer.abort();
        transport.abort();

        let should_cleanup = {
            let mut nodes = self.nodes.lock().unwrap();
            if nodes.get(&remote_id).map(|n| n.conn_gen) == Some(conn_gen) {
                nodes.remove(&remote_id);
                true
            } else {
                false
            }
        };
        if should_cleanup {
            self.remote_skills.lock().unwrap().remove(&remote_id);
            self.remote_mcp_catalogs.lock().unwrap().remove(&remote_id);
            self.fail_pending_for_node(&remote_id);
            notify();
        }
    }

    /// Smart cancelable outbound peer dialer supporting LAN `ws://` (1.5s), Route B `iroh`,
    /// and Route A `agora-relay` E2EE V2 (WSS -> HTTPS long-poll fallback).
    pub fn connect_outbound_peer_smart<F, D>(
        self: &Arc<Self>,
        profile: RemoteNodeProfile,
        pair_code: Option<String>,
        explicit_token: Option<String>,
        on_nodes_changed: F,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        self.connect_outbound_peer_with_mcp::<F, fn(Value) -> std::future::Ready<Option<Value>>, _, D>(
            profile,
            pair_code,
            explicit_token,
            on_nodes_changed,
            None,
            on_incoming_task,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_outbound_peer_with_mcp<F, M, MFut, D>(
        self: &Arc<Self>,
        profile: RemoteNodeProfile,
        pair_code: Option<String>,
        explicit_token: Option<String>,
        on_nodes_changed: F,
        mcp_handler: Option<Arc<M>>,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        self.cancel_peer_dial(&profile.node_id);

        let dial_gen = self.next_dial_gen.fetch_add(1, Ordering::SeqCst);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let reconnect_notify = Arc::new(Notify::new());
        let resolved_node_id = Arc::new(Mutex::new(None::<String>));
        self.outbound_tasks.lock().unwrap().insert(
            profile.node_id.clone(),
            OutboundHandle {
                dial_gen,
                cancel_tx,
                reconnect_notify: Arc::clone(&reconnect_notify),
                resolved_node_id: Arc::clone(&resolved_node_id),
            },
        );

        let reg = Arc::clone(self);
        let notify: Arc<dyn Fn() + Send + Sync> = Arc::new(on_nodes_changed);
        let dispatcher: Arc<dyn Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync> =
            Arc::new(on_incoming_task);

        tokio::spawn(async move {
            let mut token = explicit_token
                .filter(|s| !s.trim().is_empty())
                .or_else(|| load_saved_peer_token(&profile.node_id))
                .unwrap_or_default();
            let mut active_pair_code = pair_code.filter(|s| !s.trim().is_empty());
            let mut attempt: u32 = 0;
            let mut backoff_secs: u64 = 2;

            loop {
                if *cancel_rx.borrow() {
                    break;
                }
                attempt = attempt.saturating_add(1);
                let settings = reg.get_mesh_settings();
                let mode = effective_routing_mode(&profile, &settings);
                let proxy_label = profile
                    .proxy_url
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "direct".to_string());

                let mut dialed: Option<TextTransport> = None;

                // 1. LAN / direct WS candidates (skipped in relay_only mode)
                if mode != "relay_only" && !profile.endpoints.is_empty() {
                    reg.set_dial_state(
                        &profile.node_id,
                        &profile.node_name,
                        "probing_lan",
                        format!("探测局域网/直连地址（共 {} 个）", profile.endpoints.len()),
                        attempt,
                        &*notify,
                    );
                    for ep in &profile.endpoints {
                        if *cancel_rx.borrow() {
                            break;
                        }
                        let is_lan = is_private_or_lan_host(&host_of_ws_url(ep));
                        if mode == "lan_only" && !is_lan {
                            continue;
                        }
                        let timeout_dur = if is_lan {
                            Duration::from_millis(LAN_PROBE_TIMEOUT_MS)
                        } else {
                            Duration::from_secs(8)
                        };
                        let res = tokio::select! {
                            _ = cancel_rx.changed() => break,
                            r = tokio::time::timeout(
                                timeout_dur,
                                dial_ws_with_proxy(ep, profile.proxy_url.as_deref()),
                            ) => r,
                        };
                        if let Ok(Ok(ws)) = res {
                            let link_mode = if is_lan {
                                LinkMode::Lan
                            } else {
                                LinkMode::DirectWan
                            };
                            dialed = Some(wrap_ws_transport(ws, link_mode, ep.clone()));
                            break;
                        }
                    }
                }

                // 2. Route B (`iroh`): P2P hole-punching + public relay fallback
                #[cfg(feature = "iroh-mesh")]
                if dialed.is_none()
                    && settings.iroh_enabled
                    && matches!(mode.as_str(), "auto" | "iroh_only")
                {
                    if let Some(ref iroh_id) = profile.iroh_endpoint_id {
                        reg.set_dial_state(
                            &profile.node_id,
                            &profile.node_name,
                            "hole_punching",
                            "iroh QUIC NAT 打洞直连探测中…",
                            attempt,
                            &*notify,
                        );
                        // Wait briefly if `iroh` endpoint is still binding on startup
                        let iroh_ready_wait = tokio::time::Instant::now() + Duration::from_secs(5);
                        while reg.iroh_endpoint.lock().unwrap().is_none()
                            && tokio::time::Instant::now() < iroh_ready_wait
                        {
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                        let iroh_res = tokio::select! {
                            _ = cancel_rx.changed() => break,
                            r = reg.try_dial_iroh_peer(
                                iroh_id,
                                profile.iroh_relay_url.as_deref(),
                                &profile.iroh_addrs,
                            ) => r,
                        };
                        match iroh_res {
                            Ok(t) => dialed = Some(t),
                            Err(e) => warn!("iroh dial to {iroh_id} failed: {e:#}"),
                        }
                    }
                }

                // 3. Route A: Self-hosted `agora-relay` E2EE V2 (WSS -> HTTPS long-poll)
                if dialed.is_none() && matches!(mode.as_str(), "auto" | "relay_only") {
                    if let (Some(ref r_url), Some(ref r_ch), Some(ref r_sec)) =
                        (&profile.relay_url, &profile.relay_channel, &profile.relay_secret)
                    {
                        reg.set_dial_state(
                            &profile.node_id,
                            &profile.node_name,
                            "relaying",
                            format!("通过自建中继 E2EE 连接 {}", redact_url_for_log(r_url)),
                            attempt,
                            &*notify,
                        );
                        let relay_res = tokio::select! {
                            _ = cancel_rx.changed() => break,
                            r = dial_relay_auto_e2ee(
                                r_url,
                                r_ch,
                                r_sec,
                                "client",
                                true,
                                profile.proxy_url.as_deref(),
                                settings.relay_auth_key.as_deref(),
                                None,
                            ) => r,
                        };
                        match relay_res {
                            Ok(t) => dialed = Some(t),
                            Err(e) => warn!("relay connect to {} failed: {e:#}", redact_url_for_log(r_url)),
                        }
                    }
                }

                let Some(mut transport) = dialed else {
                    let msg = format!("所有候选链路暂不可达，{backoff_secs}s 后重试");
                    reg.set_dial_state(
                        &profile.node_id,
                        &profile.node_name,
                        "waiting_backoff",
                        msg.clone(),
                        attempt,
                        &*notify,
                    );
                    if let Some(db) = reg.db.lock().unwrap().clone() {
                        let _ = db.update_remote_node_status(&profile.node_id, None, Some(&msg));
                    }
                    tokio::select! {
                        _ = cancel_rx.changed() => break,
                        _ = reconnect_notify.notified() => {
                            backoff_secs = 2;
                            continue;
                        }
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(20);
                    continue;
                };

                let self_info = reg.self_node_info();
                let first_frame = if let Some(ref code) = active_pair_code {
                    MeshFrame::PairRequest {
                        code: code.clone(),
                        node_id: self_info.node_id.clone(),
                        node_name: self_info.node_name.clone(),
                        os: self_info.os.clone(),
                        arch: self_info.arch.clone(),
                        harnesses: self_info.harnesses.clone(),
                        toolchains: self_info.toolchains.clone(),
                        default_workdir: None,
                    }
                } else {
                    MeshFrame::Auth {
                        token: token.clone(),
                        node_id: self_info.node_id.clone(),
                        node_name: self_info.node_name.clone(),
                        os: self_info.os.clone(),
                        arch: self_info.arch.clone(),
                        harnesses: self_info.harnesses.clone(),
                        toolchains: self_info.toolchains.clone(),
                        default_workdir: None,
                    }
                };
                if let Ok(txt) = serde_json::to_string(&first_frame) {
                    let _ = transport.tx.send(txt);
                }

                let ack_txt = tokio::time::timeout(Duration::from_secs(10), transport.rx.recv())
                    .await
                    .ok()
                    .flatten();
                let mut handshake_peer: Option<RemoteNodeInfo> = None;
                let mut rejected_msg: Option<String> = None;
                if let Some(txt) = ack_txt {
                    match serde_json::from_str::<MeshFrame>(&txt) {
                        Ok(MeshFrame::AuthAck { ok: true, peer_info, .. }) => {
                            handshake_peer = peer_info;
                        }
                        Ok(MeshFrame::PairAck {
                            ok: true,
                            issued_token,
                            peer_info,
                            ..
                        }) => {
                            if let Some(t) = issued_token {
                                token = t.clone();
                                active_pair_code = None;
                                // Key ONLY by local `profile.node_id` so peer cannot overwrite another peer's token!
                                save_outbound_peer_token(&profile.node_id, &t);
                            }
                            handshake_peer = peer_info;
                        }
                        Ok(MeshFrame::AuthAck { ok: false, message, .. })
                        | Ok(MeshFrame::PairAck { ok: false, message, .. }) => {
                            rejected_msg = Some(message);
                        }
                        _ => {}
                    }
                }

                if let Some(msg) = rejected_msg {
                    transport.abort();
                    let err_text = if msg.is_empty() {
                        "鉴权被拒绝或已吊销，请重新生成口令配对".to_string()
                    } else {
                        msg
                    };
                    reg.set_dial_state(
                        &profile.node_id,
                        &profile.node_name,
                        "rejected",
                        err_text.clone(),
                        attempt,
                        &*notify,
                    );
                    if let Some(db) = reg.db.lock().unwrap().clone() {
                        let _ = db.update_remote_node_status(&profile.node_id, None, Some(&err_text));
                    }
                    break;
                }

                let Some(mut remote_info) = handshake_peer else {
                    transport.abort();
                    tokio::select! {
                        _ = cancel_rx.changed() => break,
                        _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
                    }
                    backoff_secs = (backoff_secs * 2).min(20);
                    continue;
                };

                backoff_secs = 2;
                let now = now_ms();
                // Always key `self.nodes` by `profile.node_id` so UI Edit / Disconnect / Revoke match 1:1!
                *resolved_node_id.lock().unwrap() = Some(remote_info.node_id.clone());
                remote_info.node_id = profile.node_id.clone();
                remote_info.link_mode = transport.link_mode;
                remote_info.active_endpoint = transport.active_endpoint.clone();
                remote_info.relay_url = transport.relay_url.clone();
                remote_info.proxy_mode = proxy_label;
                remote_info.iroh_endpoint_id = profile.iroh_endpoint_id.clone();
                remote_info.paired_at = Some(now);
                remote_info.last_seen_at = now;

                if let Some(db) = reg.db.lock().unwrap().clone() {
                    let _ = db.update_remote_node_status(&profile.node_id, Some(now), None);
                }
                reg.set_dial_state(
                    &profile.node_id,
                    &profile.node_name,
                    "connected",
                    transport.active_endpoint.clone(),
                    attempt,
                    &*notify,
                );

                reg.run_connected_session(
                    remote_info,
                    transport,
                    Arc::clone(&notify),
                    mcp_handler.clone(),
                    Arc::clone(&dispatcher),
                )
                .await;

                if *cancel_rx.borrow() {
                    break;
                }
                tokio::select! {
                    _ = cancel_rx.changed() => break,
                    _ = reconnect_notify.notified() => {
                        backoff_secs = 2;
                    }
                    _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {
                        backoff_secs = (backoff_secs * 2).min(20);
                    }
                }
            }

            // Only remove handle if it still belongs to THIS `dial_gen`!
            let mut map = reg.outbound_tasks.lock().unwrap();
            if map.get(&profile.node_id).map(|h| h.dial_gen) == Some(dial_gen) {
                map.remove(&profile.node_id);
            }
        });
    }
}

/// Convert `InvitePayload` into a persisted `RemoteNodeProfile` ready to dial.
pub fn profile_from_invite(
    invite: &InvitePayload,
    proxy_url: Option<String>,
) -> Result<RemoteNodeProfile> {
    if invite.is_expired() {
        return Err(anyhow!("邀请口令已过期，请让对方重新生成"));
    }
    let node_id = if let Some(ref canonical) = invite.node_id {
        let clean = canonical.trim();
        if !clean.is_empty() && clean.len() <= 96 {
            clean.to_string()
        } else {
            slug_with_suffix(&invite.name)
        }
    } else {
        slug_with_suffix(&invite.name)
    };
    Ok(RemoteNodeProfile {
        node_id,
        node_name: invite.name.trim().to_string(),
        endpoints: invite.lan.clone(),
        proxy_url: proxy_url.filter(|s| !s.trim().is_empty()),
        transport_mode: "auto".to_string(),
        enabled: true,
        updated_at: now_ms(),
        relay_url: invite.relay.as_ref().map(|r| r.url.clone()),
        relay_channel: invite.relay.as_ref().map(|r| r.channel.clone()),
        relay_secret: invite.relay.as_ref().and_then(|r| r.secret.clone()),
        iroh_endpoint_id: invite.iroh.as_ref().map(|i| i.id.clone()),
        iroh_relay_url: invite.iroh.as_ref().and_then(|i| i.relay.clone()),
        iroh_addrs: invite.iroh.as_ref().map(|i| i.addrs.clone()).unwrap_or_default(),
        auto_connect: true,
        last_connected_at: None,
        last_error: None,
    })
}

fn slug_with_suffix(name: &str) -> String {
    let slug: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let suffix = &uuid::Uuid::new_v4().to_string().replace('-', "")[..8];
    if slug.is_empty() {
        format!("peer-{suffix}")
    } else {
        format!("{slug}-{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use tokio::sync::oneshot;

    #[test]
    fn hashed_peer_token_persists_verifies_and_revokes() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let reg = MeshRegistry::new();
        reg.attach_db(Arc::clone(&db));

        let tok = reg.issue_peer_token_named("home-pc", "Home PC");
        assert!(reg.is_valid_auth_token(&tok));

        let peers = db.list_authorized_peers().unwrap();
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].peer_name, "Home PC");
        assert!(peers[0].revoked_at.is_none());

        let reg2 = MeshRegistry::new();
        reg2.attach_db(Arc::clone(&db));
        assert!(reg2.is_valid_auth_token(&tok));

        let revoked = reg2.revoke_peer_token("home-pc").unwrap();
        assert_eq!(revoked, 1);
        assert!(!reg2.is_valid_auth_token(&tok));
    }

    #[test]
    fn disconnect_fails_pending_rpcs_only_for_target_node() {
        let reg = MeshRegistry::new();
        let (tx_a, mut rx_a) = oneshot::channel();
        let (tx_b, mut rx_b) = oneshot::channel();
        reg.pending_mcp_calls
            .lock()
            .unwrap()
            .insert("r1".into(), ("node-a".into(), tx_a));
        reg.pending_mcp_calls
            .lock()
            .unwrap()
            .insert("r2".into(), ("node-b".into(), tx_b));

        reg.fail_pending_for_node("node-a");
        assert!(rx_a.try_recv().unwrap().is_err());
        assert!(matches!(
            rx_b.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }

    #[test]
    fn non_ascii_names_do_not_collide_and_settings_roundtrip() {
        let inv1 = InvitePayload {
            v: 1,
            node_id: None,
            name: "家里电脑".into(),
            lan: vec!["ws://192.168.10.5:19420".into()],
            relay: None,
            iroh: None,
            code: "123456".into(),
            exp: now_ms() + 60_000,
        };
        let inv2 = InvitePayload {
            name: "办公电脑".into(),
            ..inv1.clone()
        };
        let p1 = profile_from_invite(&inv1, None).unwrap();
        let p2 = profile_from_invite(&inv2, None).unwrap();
        assert_ne!(p1.node_id, p2.node_id);
        assert!(!p1.node_id.contains("----"));

        let db = Arc::new(Db::open_in_memory().unwrap());
        let s = MeshSettings {
            routing_policy: "relay_only".into(),
            relay_mode: "custom".into(),
            custom_relay_url: Some("https://relay.example.com".into()),
            relay_auth_key: Some("secret-k".into()),
            has_relay_auth_key: true,
            clear_relay_auth_key: false,
            relay_proxy_url: Some("http://127.0.0.1:7890".into()),
            iroh_enabled: false,
        };
        db.save_mesh_settings(&s).unwrap();
        let got = db.get_mesh_settings().unwrap();
        assert_eq!(got.routing_policy, "relay_only");
        assert_eq!(got.relay_proxy_url.as_deref(), Some("http://127.0.0.1:7890"));
        assert!(got.has_relay_auth_key);
    }
}
