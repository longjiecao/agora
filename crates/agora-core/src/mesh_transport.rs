//! Unified Mesh transport adapters (`Ws`, `RelayWs`, `RelayHttp`, and optional `Iroh`).
//!
//! Batch 5B hardening:
//! - Header-only `x-agora-relay-key` & `x-agora-channel-token` auth (no `?key=` URL query leak)
//! - `reqwest` redirect policy `Policy::none()` (prevents cross-origin custom header leak)
//! - Authenticated E2EE V2 handshake (`AGORA_E2EE_V2:<attempt>:<pub>` + PSK-bound HKDF + confirmation)
//! - Preserves post-hello ciphertext frames received in the same HTTPS long-poll batch
//! - Breaks on invalid JSON responses (no 100% CPU spin on captive portals)
//! - Implements `Drop` to abort background reader/writer tasks cleanly
//! - Single unified `build_http_client_with_proxy` (`None | Some("system")` uses system proxy)

use crate::mesh_e2ee::{
    compute_confirm_tag, ct_eq_digest, derive_e2ee_psk, random_hex_256, EphemeralKeypair,
    HANDSHAKE_PREFIX, MAX_E2EE_WIRE_BYTES,
};
use crate::mesh_invite::redact_url_for_log;
use anyhow::{anyhow, bail, Result};
use futures_util::{SinkExt, StreamExt};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::warn;
use url::Url;

const MAX_HTTP_POLL_BODY_BYTES: usize = MAX_E2EE_WIRE_BYTES * 4;
const MAX_HELLO_DUPLICATES: usize = 4;

/// Active physical/overlay path label reported to the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkMode {
    Lan,
    DirectWan,
    P2p,
    Relay,
}

impl LinkMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            LinkMode::Lan => "lan",
            LinkMode::DirectWan => "direct_wan",
            LinkMode::P2p => "p2p",
            LinkMode::Relay => "relay",
        }
    }
}

/// Build `wss://relay.example.com/relay?ch=...&role=...` strictly via `url::Url` (NO `key=` in query!).
pub fn relay_ws_url(base_url: &str, channel: &str, role: &str) -> Result<String> {
    let mut u = Url::parse(base_url.trim())?;
    let scheme = u.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "https" | "wss" => {
            let _ = u.set_scheme("wss");
        }
        "http" | "ws" => {
            let _ = u.set_scheme("ws");
        }
        other => bail!("unsupported relay scheme: {other}"),
    }
    u.set_path("/relay");
    u.query_pairs_mut()
        .clear()
        .append_pair("ch", channel)
        .append_pair("role", role);
    Ok(u.to_string())
}

fn relay_http_url(base_url: &str, endpoint: &str, channel: &str, role: &str) -> Result<String> {
    let mut u = Url::parse(base_url.trim())?;
    let scheme = u.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "https" | "wss" => {
            let _ = u.set_scheme("https");
        }
        "http" | "ws" => {
            let _ = u.set_scheme("http");
        }
        other => bail!("unsupported relay scheme: {other}"),
    }
    u.set_path(endpoint);
    u.query_pairs_mut()
        .clear()
        .append_pair("ch", channel)
        .append_pair("role", role);
    Ok(u.to_string())
}

/// Build a `reqwest::Client` honoring per-node proxy semantics (`None | Some("system")` uses system proxy)
/// and disabling HTTP redirects so custom auth headers (`x-agora-relay-key`) never leak cross-origin.
pub fn build_http_client_with_proxy(proxy_url: Option<&str>) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(35))
        .redirect(reqwest::redirect::Policy::none());
    match proxy_url.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None | Some("system") => {}
        Some("direct") => {
            builder = builder.no_proxy();
        }
        Some(p) => {
            builder = builder.proxy(reqwest::Proxy::all(p)?);
        }
    }
    Ok(builder.build()?)
}

/// Result of establishing a bidirectional text-frame transport (already E2EE-wrapped for relay).
pub struct TextTransport {
    pub tx: mpsc::UnboundedSender<String>,
    pub rx: mpsc::UnboundedReceiver<String>,
    pub link_mode: LinkMode,
    pub active_endpoint: String,
    pub relay_url: Option<String>,
    pub tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TextTransport {
    pub fn abort(&mut self) {
        for t in self.tasks.drain(..) {
            t.abort();
        }
    }

    /// Close outbound sender so the writer task drains queued frames (e.g. rejection ACKs)
    /// up to `wait`, then abort remaining reader/writer tasks.
    pub async fn flush_and_abort(&mut self, wait: Duration) {
        let (dummy, _) = mpsc::unbounded_channel();
        let old_tx = std::mem::replace(&mut self.tx, dummy);
        drop(old_tx);
        if let Some(writer) = self.tasks.first_mut() {
            let _ = tokio::time::timeout(wait, writer).await;
        }
        self.abort();
    }
}

impl Drop for TextTransport {
    fn drop(&mut self) {
        self.abort();
    }
}

/// Connect to `agora-relay` in WebSocket mode with `x-agora-relay-key` header and
/// PSK-authenticated X25519 E2EE V2 handshake + key confirmation.
pub async fn dial_relay_ws_e2ee(
    relay_base_url: &str,
    channel: &str,
    channel_secret: &str,
    role: &str,
    is_initiator: bool,
    proxy_url: Option<&str>,
    auth_key: Option<&str>,
    role_token: Option<&str>,
) -> Result<TextTransport> {
    dial_relay_ws_e2ee_inner(
        relay_base_url,
        channel,
        channel_secret,
        role,
        is_initiator,
        proxy_url,
        auth_key,
        role_token,
    )
    .await
    .map_err(|(_, e)| e)
}

async fn dial_relay_ws_e2ee_inner(
    relay_base_url: &str,
    channel: &str,
    channel_secret: &str,
    role: &str,
    is_initiator: bool,
    proxy_url: Option<&str>,
    auth_key: Option<&str>,
    role_token: Option<&str>,
) -> std::result::Result<TextTransport, (bool, anyhow::Error)> {
    let url = relay_ws_url(relay_base_url, channel, role).map_err(|e| (false, e))?;
    let mut req = url
        .clone()
        .into_client_request()
        .map_err(|e| (false, e.into()))?;
    if let Some(k) = auth_key.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        req.headers_mut().insert(
            "x-agora-relay-key",
            HeaderValue::from_str(k).map_err(|e| (false, e.into()))?,
        );
    }
    if let Some(rt) = role_token.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        req.headers_mut().insert(
            "x-agora-channel-token",
            HeaderValue::from_str(rt).map_err(|e| (false, e.into()))?,
        );
    }

    let ws = crate::mesh::dial_ws_request_with_proxy(req, &url, proxy_url)
        .await
        .map_err(|e| (false, e))?;
    let (mut ws_write, mut ws_read) = ws.split();

    let psk = derive_e2ee_psk(channel_secret);
    let my_attempt = random_hex_256()[..16].to_string();
    let kp = EphemeralKeypair::generate();
    let hello = kp.handshake_message(&my_attempt);

    // Initiator (client) sends hello first and waits up to 12s.
    // Responder (host) MUST wait for client's hello FIRST before sending its own hello,
    // so an idle host never poisons `client.queue` with stale hellos or times out into HTTP.
    let peer_hello = if is_initiator {
        ws_write
            .send(WsMessage::Text(hello.into()))
            .await
            .map_err(|e| (true, anyhow!("relay E2EE hello send failed: {e}")))?;
        tokio::time::timeout(Duration::from_secs(12), async {
            while let Some(msg) = ws_read.next().await {
                match msg {
                    Ok(WsMessage::Text(txt)) => {
                        if txt.starts_with(HANDSHAKE_PREFIX) {
                            return Ok(txt.to_string());
                        }
                    }
                    Ok(WsMessage::Close(_)) => bail!("relay closed during E2EE handshake"),
                    Err(e) => bail!("relay read error during E2EE handshake: {e}"),
                    _ => {}
                }
            }
            bail!("relay ended before E2EE handshake completed")
        })
        .await
        .map_err(|_| {
            (
                true,
                anyhow!("relay E2EE handshake timed out (waiting for peer)"),
            )
        })?
        .map_err(|e| (true, e))?
    } else {
        // Host waits idly on the relay WSS for an incoming client hello.
        // Send periodic WebSocket Pings every 25s and fail if silent > 65s so half-open TCP
        // connections dropped by NAT/Nginx/Cloudflare recover automatically instead of hanging.
        let h = async {
            let mut ping_iv = tokio::time::interval(Duration::from_secs(25));
            ping_iv.tick().await;
            let mut last_activity = tokio::time::Instant::now();
            loop {
                tokio::select! {
                    _ = ping_iv.tick() => {
                        if last_activity.elapsed() > Duration::from_secs(65) {
                            bail!("relay idle host WSS timed out waiting for pong/client");
                        }
                        if ws_write.send(WsMessage::Ping(Vec::new().into())).await.is_err() {
                            bail!("relay idle host WSS ping send failed");
                        }
                    }
                    maybe_msg = ws_read.next() => {
                        match maybe_msg {
                            Some(Ok(WsMessage::Text(txt))) => {
                                last_activity = tokio::time::Instant::now();
                                if txt.starts_with(HANDSHAKE_PREFIX) {
                                    return Ok(txt.to_string());
                                }
                            }
                            Some(Ok(WsMessage::Pong(_))) => {
                                last_activity = tokio::time::Instant::now();
                            }
                            Some(Ok(WsMessage::Ping(data))) => {
                                last_activity = tokio::time::Instant::now();
                                let _ = ws_write.send(WsMessage::Pong(data)).await;
                            }
                            Some(Ok(WsMessage::Close(_))) => bail!("relay closed while waiting for client"),
                            Some(Err(e)) => bail!("relay read error while waiting for client: {e}"),
                            None => bail!("relay ended while waiting for client"),
                            _ => {}
                        }
                    }
                }
            }
        }
        .await
        .map_err(|e| (true, e))?;
        ws_write
            .send(WsMessage::Text(hello.into()))
            .await
            .map_err(|e| (true, anyhow!("relay E2EE hello send failed: {e}")))?;
        h
    };

    let (peer_attempt, peer_pub) =
        EphemeralKeypair::parse_peer_handshake(&peer_hello).map_err(|e| (true, e))?;
    let (session, confirm_key) = kp
        .into_cipher(peer_pub, is_initiator, &psk)
        .map_err(|e| (true, e))?;
    let (attempt_c, attempt_s) = if is_initiator {
        (my_attempt.as_str(), peer_attempt.as_str())
    } else {
        (peer_attempt.as_str(), my_attempt.as_str())
    };
    let my_role = if is_initiator { "client" } else { "host" };
    let peer_role = if is_initiator { "host" } else { "client" };
    let my_tag = compute_confirm_tag(&confirm_key, my_role, attempt_c, attempt_s);
    let expected_peer_tag = compute_confirm_tag(&confirm_key, peer_role, attempt_c, attempt_s);

    let tx_cipher = Arc::new(Mutex::new(session));
    let rx_cipher = Arc::clone(&tx_cipher);

    // Send encrypted key confirmation tag as frame #0
    let confirm_env = tx_cipher
        .lock()
        .await
        .encrypt_text(&format!("CONFIRM:{my_tag}"))
        .map_err(|e| (true, e))?;
    ws_write
        .send(WsMessage::Text(confirm_env.into()))
        .await
        .map_err(|e| (true, anyhow!("relay E2EE confirm send failed: {e}")))?;

    // Verify peer confirmation tag
    let peer_confirm_env = tokio::time::timeout(Duration::from_secs(10), async {
        let mut dup_hellos = 0usize;
        while let Some(msg) = ws_read.next().await {
            match msg {
                Ok(WsMessage::Text(txt)) => {
                    if txt.as_str() == peer_hello && dup_hellos < MAX_HELLO_DUPLICATES {
                        dup_hellos += 1;
                        continue;
                    }
                    return Ok(txt.to_string());
                }
                Ok(WsMessage::Close(_)) => bail!("relay closed before E2EE confirm"),
                Err(e) => bail!("relay read error before E2EE confirm: {e}"),
                _ => {}
            }
        }
        bail!("relay ended before E2EE confirm")
    })
    .await
    .map_err(|_| (true, anyhow!("relay E2EE confirm timed out")))?
    .map_err(|e| (true, e))?;

    let peer_confirm = rx_cipher
        .lock()
        .await
        .decrypt_text(&peer_confirm_env)
        .map_err(|e| (true, e))?;
    let Some(got_tag) = peer_confirm.strip_prefix("CONFIRM:") else {
        return Err((true, anyhow!("invalid E2EE confirmation payload")));
    };
    if !ct_eq_digest(got_tag, &expected_peer_tag) {
        return Err((
            true,
            anyhow!("E2EE key confirmation failed (possible relay MITM or wrong secret)"),
        ));
    }

    let (plain_tx, mut plain_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();

    let writer_task = tokio::spawn(async move {
        while let Some(plain) = plain_rx.recv().await {
            let encrypted = tx_cipher.lock().await.encrypt_text(&plain);
            match encrypted {
                Ok(env) => {
                    if ws_write.send(WsMessage::Text(env.into())).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    warn!("relay E2EE encrypt error: {e}");
                    break;
                }
            }
        }
    });

    let expected_dup = peer_hello;
    let reader_task = tokio::spawn(async move {
        let mut dup_hellos = 0usize;
        while let Some(Ok(msg)) = ws_read.next().await {
            if in_tx.is_closed() {
                break;
            }
            match msg {
                WsMessage::Text(txt) => {
                    if txt.as_str() == expected_dup && dup_hellos < MAX_HELLO_DUPLICATES {
                        dup_hellos += 1;
                        continue;
                    }
                    if txt.len() > MAX_E2EE_WIRE_BYTES + 128 {
                        warn!("relay frame exceeded wire size cap; closing");
                        break;
                    }
                    match rx_cipher.lock().await.decrypt_text(&txt) {
                        Ok(plain) => {
                            if in_tx.send(plain).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            warn!("relay E2EE decrypt failed; closing session: {e}");
                            break;
                        }
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    let clean_base = redact_url_for_log(relay_base_url);
    Ok(TextTransport {
        tx: plain_tx,
        rx: in_rx,
        link_mode: LinkMode::Relay,
        active_endpoint: format!("agora-relay (WSS) · {clean_base}"),
        relay_url: Some(clean_base),
        tasks: vec![writer_task, reader_task],
    })
}

async fn read_limited_poll_json(r: reqwest::Response) -> Result<Vec<String>> {
    let bytes = r.bytes().await?;
    if bytes.len() > MAX_HTTP_POLL_BODY_BYTES {
        bail!("relay poll response exceeded size limit");
    }
    let items: Vec<String> = serde_json::from_slice(&bytes)
        .map_err(|e| anyhow!("relay poll returned invalid JSON: {e}"))?;
    Ok(items)
}

/// Connect to `agora-relay` via pure HTTPS POST + long-poll fallback.
#[allow(clippy::too_many_arguments)]
pub async fn dial_relay_http_e2ee(
    relay_base_url: &str,
    channel: &str,
    channel_secret: &str,
    role: &str,
    is_initiator: bool,
    proxy_url: Option<&str>,
    auth_key: Option<&str>,
    role_token: Option<&str>,
) -> Result<TextTransport> {
    let client = build_http_client_with_proxy(proxy_url)?;
    let send_url = relay_http_url(relay_base_url, "/relay/send", channel, role)?;
    let poll_url = relay_http_url(relay_base_url, "/relay/poll", channel, role)?;
    let key_header = auth_key
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let role_header = role_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let psk = derive_e2ee_psk(channel_secret);
    let my_attempt = random_hex_256()[..16].to_string();
    let kp = EphemeralKeypair::generate();
    let hello = kp.handshake_message(&my_attempt);

    let mut pending_batch: Vec<String> = Vec::new();
    let peer_hello = if is_initiator {
        let mut post_req = client.post(&send_url).body(hello);
        if let Some(ref k) = key_header {
            post_req = post_req.header("x-agora-relay-key", k);
        }
        if let Some(ref rt) = role_header {
            post_req = post_req.header("x-agora-channel-token", rt);
        }
        let resp = post_req.send().await?;
        if !resp.status().is_success() {
            bail!("relay HTTPS send failed: HTTP {}", resp.status());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                bail!("relay HTTPS E2EE handshake timed out");
            }
            let mut req = client.get(&poll_url).timeout(rem);
            if let Some(ref k) = key_header {
                req = req.header("x-agora-relay-key", k);
            }
            if let Some(ref rt) = role_header {
                req = req.header("x-agora-channel-token", rt);
            }
            let r = req.send().await?;
            if !r.status().is_success() {
                bail!("relay HTTPS poll failed: HTTP {}", r.status());
            }
            let items = read_limited_poll_json(r).await?;
            if let Some(idx) = items.iter().position(|s| s.starts_with(HANDSHAKE_PREFIX)) {
                let h = items[idx].clone();
                // Preserve all frames AFTER the selected hello (never discard post-handshake frames!)
                pending_batch.extend(items.into_iter().skip(idx + 1));
                break h;
            }
        }
    } else {
        // Host waits for client hello BEFORE sending its own hello (prevents stale hello poisoning).
        let h = loop {
            let mut req = client.get(&poll_url).timeout(Duration::from_secs(35));
            if let Some(ref k) = key_header {
                req = req.header("x-agora-relay-key", k);
            }
            if let Some(ref rt) = role_header {
                req = req.header("x-agora-channel-token", rt);
            }
            let r = req.send().await?;
            if !r.status().is_success() {
                bail!("relay HTTPS poll failed: HTTP {}", r.status());
            }
            let items = read_limited_poll_json(r).await?;
            if let Some(idx) = items.iter().position(|s| s.starts_with(HANDSHAKE_PREFIX)) {
                let h = items[idx].clone();
                pending_batch.extend(items.into_iter().skip(idx + 1));
                break h;
            }
        };
        let mut post_req = client.post(&send_url).body(hello);
        if let Some(ref k) = key_header {
            post_req = post_req.header("x-agora-relay-key", k);
        }
        if let Some(ref rt) = role_header {
            post_req = post_req.header("x-agora-channel-token", rt);
        }
        let resp = post_req.send().await?;
        if !resp.status().is_success() {
            bail!("relay HTTPS send failed: HTTP {}", resp.status());
        }
        h
    };

    let (peer_attempt, peer_pub) = EphemeralKeypair::parse_peer_handshake(&peer_hello)?;
    let (session, confirm_key) = kp.into_cipher(peer_pub, is_initiator, &psk)?;
    let (attempt_c, attempt_s) = if is_initiator {
        (my_attempt.as_str(), peer_attempt.as_str())
    } else {
        (peer_attempt.as_str(), my_attempt.as_str())
    };
    let my_role = if is_initiator { "client" } else { "host" };
    let peer_role = if is_initiator { "host" } else { "client" };
    let my_tag = compute_confirm_tag(&confirm_key, my_role, attempt_c, attempt_s);
    let expected_peer_tag = compute_confirm_tag(&confirm_key, peer_role, attempt_c, attempt_s);

    let tx_cipher = Arc::new(Mutex::new(session));
    let rx_cipher = Arc::clone(&tx_cipher);

    let confirm_env = tx_cipher.lock().await.encrypt_text(&format!("CONFIRM:{my_tag}"))?;
    let mut creq = client.post(&send_url).body(confirm_env);
    if let Some(ref k) = key_header {
        creq = creq.header("x-agora-relay-key", k);
    }
    if let Some(ref rt) = role_header {
        creq = creq.header("x-agora-channel-token", rt);
    }
    let cr = creq.send().await?;
    if !cr.status().is_success() {
        bail!("relay HTTPS confirm send failed: HTTP {}", cr.status());
    }

    // Consume confirm from pending_batch or poll for it
    let confirm_deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let mut confirmed = false;
    let mut leftover: Vec<String> = Vec::new();
    let mut queue = pending_batch;
    while !confirmed {
        if queue.is_empty() {
            let rem = confirm_deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                bail!("relay HTTPS E2EE confirm timed out");
            }
            let mut req = client.get(&poll_url).timeout(rem);
            if let Some(ref k) = key_header {
                req = req.header("x-agora-relay-key", k);
            }
            if let Some(ref rt) = role_header {
                req = req.header("x-agora-channel-token", rt);
            }
            let r = req.send().await?;
            if !r.status().is_success() {
                bail!("relay HTTPS confirm poll failed: HTTP {}", r.status());
            }
            queue = read_limited_poll_json(r).await?;
        }
        let mut iter = queue.drain(..);
        while let Some(item) = iter.next() {
            if item == peer_hello {
                continue;
            }
            let plain = rx_cipher.lock().await.decrypt_text(&item)?;
            let Some(got_tag) = plain.strip_prefix("CONFIRM:") else {
                bail!("invalid E2EE confirmation payload");
            };
            if !ct_eq_digest(got_tag, &expected_peer_tag) {
                bail!("E2EE key confirmation failed (possible relay MITM or wrong secret)");
            }
            confirmed = true;
            leftover.extend(iter);
            break;
        }
    }

    let (plain_tx, mut plain_rx) = mpsc::unbounded_channel::<String>();
    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();

    let c_write = client.clone();
    let send_url_c = send_url.clone();
    let key_w = key_header.clone();
    let role_w = role_header.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(plain) = plain_rx.recv().await {
            let Ok(env) = tx_cipher.lock().await.encrypt_text(&plain) else {
                break;
            };
            let mut req = c_write.post(&send_url_c).body(env);
            if let Some(ref k) = key_w {
                req = req.header("x-agora-relay-key", k);
            }
            if let Some(ref rt) = role_w {
                req = req.header("x-agora-channel-token", rt);
            }
            match req.send().await {
                Ok(r) if r.status().is_success() => {}
                _ => break,
            }
        }
    });

    let c_read = client;
    let poll_url_c = poll_url;
    let key_r = key_header;
    let role_r = role_header;
    let expected_dup = peer_hello;
    let reader_task = tokio::spawn(async move {
        let mut initial_items = leftover;
        let mut dup_hellos = 0usize;
        loop {
            if in_tx.is_closed() {
                break;
            }
            let items = if !initial_items.is_empty() {
                std::mem::take(&mut initial_items)
            } else {
                let mut req = c_read.get(&poll_url_c);
                if let Some(ref k) = key_r {
                    req = req.header("x-agora-relay-key", k);
                }
                if let Some(ref rt) = role_r {
                    req = req.header("x-agora-channel-token", rt);
                }
                let Ok(r) = req.send().await else {
                    break;
                };
                if !r.status().is_success() {
                    break;
                }
                match read_limited_poll_json(r).await {
                    Ok(v) => v,
                    Err(e) => {
                        warn!("relay HTTPS poll error; closing: {e}");
                        break;
                    }
                }
            };
            for txt in items {
                if txt == expected_dup && dup_hellos < MAX_HELLO_DUPLICATES {
                    dup_hellos += 1;
                    continue;
                }
                match rx_cipher.lock().await.decrypt_text(&txt) {
                    Ok(plain) => {
                        if in_tx.send(plain).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        warn!("relay HTTPS E2EE decrypt failed; closing: {e}");
                        return;
                    }
                }
            }
        }
    });

    let clean_base = redact_url_for_log(relay_base_url);
    Ok(TextTransport {
        tx: plain_tx,
        rx: in_rx,
        link_mode: LinkMode::Relay,
        active_endpoint: format!("agora-relay (HTTPS 轮询) · {clean_base}"),
        relay_url: Some(clean_base),
        tasks: vec![writer_task, reader_task],
    })
}

/// Try `agora-relay` WebSocket first; if blocked by corporate firewall/proxy (NOT auth 401/403),
/// automatically downgrade to pure HTTPS POST + long-poll fallback.
#[allow(clippy::too_many_arguments)]
pub async fn dial_relay_auto_e2ee(
    relay_base_url: &str,
    channel: &str,
    channel_secret: &str,
    role: &str,
    is_initiator: bool,
    proxy_url: Option<&str>,
    auth_key: Option<&str>,
    role_token: Option<&str>,
) -> Result<TextTransport> {
    match dial_relay_ws_e2ee_inner(
        relay_base_url,
        channel,
        channel_secret,
        role,
        is_initiator,
        proxy_url,
        auth_key,
        role_token,
    )
    .await
    {
        Ok(t) => Ok(t),
        Err((ws_connected, ws_err)) => {
            let msg = ws_err.to_string();
            // Do not fall back to HTTPS long-poll after WSS already connected (or on auth/MITM errors).
            if ws_connected
                || msg.contains("401")
                || msg.contains("403")
                || msg.contains("E2EE key confirmation")
            {
                return Err(ws_err);
            }
            warn!(
                "agora-relay WSS upgrade failed ({}); falling back to pure HTTPS long-poll",
                msg
            );
            dial_relay_http_e2ee(
                relay_base_url,
                channel,
                channel_secret,
                role,
                is_initiator,
                proxy_url,
                auth_key,
                role_token,
            )
            .await
        }
    }
}
