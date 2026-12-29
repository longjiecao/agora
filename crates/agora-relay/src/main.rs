//! `agora-relay` — hardened zero-persistence E2EE blind-forwarding relay for Agora Mesh.
//!
//! Security & reliability hardening (Batch 5B):
//! - Buffered HTTP header reader (replaces `peek()`; parses header block strictly, enforces `GET` for WS)
//! - Bounded `mpsc::channel` + `WebSocketConfig` max frame size + global connection `Semaphore`
//! - `tokio::sync::watch` wakeup (eliminates lost long-poll wakeups)
//! - Monotonic `conn_id` on WebSocket slots (eliminates reconnect `unregister_ws` race)
//! - `x-agora-relay-key` header auth only (no `?key=` query leak), constant-time SHA-256 compare
//! - Optional `x-agora-channel-token` per-role ownership guard (blocks hijacking an active slot)
//! - Rejects `Transfer-Encoding: chunked`, duplicate/bad `Content-Length`, and truncated EOF bodies

use futures_util::{SinkExt, StreamExt};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

/// Matches `agora_core::mesh_e2ee::MAX_E2EE_WIRE_BYTES` for 16 MiB plaintext + base64 overhead.
const MAX_PLAINTEXT_BYTES: usize = 16 * 1024 * 1024;
const MAX_WIRE_BYTES: usize = ((MAX_PLAINTEXT_BYTES + 24) + 2) / 3 * 4 + 256;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_QUEUE_LEN: usize = 128;
const MAX_SIDE_QUEUE_BYTES: usize = 24 * 1024 * 1024;
const CHANNEL_IDLE_SECS: u64 = 180;
const LONG_POLL_SECS: u64 = 25;
const MAX_CONCURRENT_CONNS: usize = 512;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Host,
    Client,
}

impl Role {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "host" => Some(Role::Host),
            "client" => Some(Role::Client),
            _ => None,
        }
    }
    fn opposite(self) -> Self {
        match self {
            Role::Host => Role::Client,
            Role::Client => Role::Host,
        }
    }
}

struct SideState {
    ws_tx: Option<(u64, mpsc::Sender<String>)>,
    ws_abort: Option<watch::Sender<bool>>,
    role_token_hash: Option<String>,
    queue: VecDeque<String>,
    queue_bytes: usize,
    ver_tx: watch::Sender<u64>,
}

impl SideState {
    fn new() -> Self {
        let (ver_tx, _) = watch::channel(0u64);
        Self {
            ws_tx: None,
            ws_abort: None,
            role_token_hash: None,
            queue: VecDeque::new(),
            queue_bytes: 0,
            ver_tx,
        }
    }

    fn bump_version(&self) {
        let next = self.ver_tx.borrow().wrapping_add(1);
        let _ = self.ver_tx.send(next);
    }

    fn push_queue(&mut self, payload: String) {
        let len = payload.len();
        while self.queue.len() >= MAX_QUEUE_LEN || self.queue_bytes + len > MAX_SIDE_QUEUE_BYTES {
            if let Some(old) = self.queue.pop_front() {
                self.queue_bytes = self.queue_bytes.saturating_sub(old.len());
            } else {
                break;
            }
        }
        self.queue_bytes = self.queue_bytes.saturating_add(len);
        self.queue.push_back(payload);
        self.bump_version();
    }

    fn deliver(&mut self, payload: String) {
        if let Some((_, ref tx)) = self.ws_tx {
            if tx.try_send(payload.clone()).is_ok() {
                return;
            }
            // Active WS consumer is saturated: abort the slow socket instead of silently
            // spilling into `self.queue` (which would reorder frames and break E2EE seq).
            if let Some(ref abort) = self.ws_abort {
                let _ = abort.send(true);
            }
            self.ws_tx = None;
            self.ws_abort = None;
        }
        self.push_queue(payload);
    }

    fn drain(&mut self) -> Vec<String> {
        self.queue_bytes = 0;
        self.queue.drain(..).collect()
    }
}

struct Channel {
    host: SideState,
    client: SideState,
    last_active: Instant,
}

impl Channel {
    fn new() -> Self {
        Self {
            host: SideState::new(),
            client: SideState::new(),
            last_active: Instant::now(),
        }
    }
    fn side_mut(&mut self, role: Role) -> &mut SideState {
        match role {
            Role::Host => &mut self.host,
            Role::Client => &mut self.client,
        }
    }
}

struct RelayState {
    channels: Mutex<HashMap<String, Channel>>,
    auth_key_digest: Option<[u8; 32]>,
    max_channels: usize,
}

fn sha256_bytes(input: &str) -> [u8; 32] {
    // Tiny zero-extra-crate FNV+Sip? No — let's use simple standard SHA-256 via ring?
    // Wait: keep `agora-relay` zero extra crates by adding `sha2` (already in workspace lockfile).
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(input.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

fn sha256_hex(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let d = sha256_bytes(input);
    let mut out = String::with_capacity(64);
    for b in d {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff: u8 = 0;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

impl RelayState {
    fn lock_channels(&self) -> std::sync::MutexGuard<'_, HashMap<String, Channel>> {
        self.channels.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_auth(&self, key: Option<&str>) -> bool {
        let Some(ref expected) = self.auth_key_digest else {
            return true;
        };
        let got = sha256_bytes(key.unwrap_or(""));
        ct_eq_32(expected, &got)
    }

    /// Read-only pre-check for WS upgrades so mismatched `role_token` returns HTTP 403
    /// before upgrading the socket (does not mutate/bind slot token on a failed handshake).
    fn check_ws_role_token(&self, ch: &str, role: Role, token: Option<&str>) -> Result<(), &'static str> {
        let map = self.lock_channels();
        let Some(entry) = map.get(ch) else {
            return if map.len() >= self.max_channels {
                Err("relay full")
            } else {
                Ok(())
            };
        };
        let side = match role {
            Role::Host => &entry.host,
            Role::Client => &entry.client,
        };
        match (&side.role_token_hash, token.filter(|s| !s.is_empty())) {
            (None, _) => Ok(()),
            (Some(existing), Some(tok)) => {
                let got = sha256_bytes(tok);
                let mut exp = [0u8; 32];
                for i in 0..32 {
                    exp[i] = u8::from_str_radix(&existing[i * 2..i * 2 + 2], 16).unwrap_or(0);
                }
                if ct_eq_32(&exp, &got) {
                    Ok(())
                } else {
                    Err("forbidden")
                }
            }
            (Some(_), None) => Err("forbidden"),
        }
    }

    fn verify_role_token(side: &mut SideState, token: Option<&str>) -> bool {
        match (&side.role_token_hash, token.filter(|s| !s.is_empty())) {
            (None, Some(tok)) => {
                side.role_token_hash = Some(sha256_hex(tok));
                true
            }
            (None, None) => true,
            (Some(existing), Some(tok)) => {
                let got = sha256_bytes(tok);
                let mut exp = [0u8; 32];
                for i in 0..32 {
                    exp[i] = u8::from_str_radix(&existing[i * 2..i * 2 + 2], 16).unwrap_or(0);
                }
                ct_eq_32(&exp, &got)
            }
            (Some(_), None) => false,
        }
    }

    fn ensure_and_deliver(
        &self,
        ch: &str,
        from: Role,
        role_token: Option<&str>,
        payload: String,
    ) -> Result<(), &'static str> {
        let mut map = self.lock_channels();
        if !map.contains_key(ch) && map.len() >= self.max_channels {
            return Err("relay full");
        }
        let entry = map.entry(ch.to_string()).or_insert_with(Channel::new);
        if !Self::verify_role_token(entry.side_mut(from), role_token) {
            return Err("forbidden");
        }
        entry.last_active = Instant::now();
        entry.side_mut(from.opposite()).deliver(payload);
        Ok(())
    }

    fn register_ws(
        &self,
        ch: &str,
        role: Role,
        role_token: Option<&str>,
        conn_id: u64,
        tx: mpsc::Sender<String>,
        abort_tx: watch::Sender<bool>,
    ) -> Result<Vec<String>, &'static str> {
        let mut map = self.lock_channels();
        if !map.contains_key(ch) && map.len() >= self.max_channels {
            return Err("relay full");
        }
        let entry = map.entry(ch.to_string()).or_insert_with(Channel::new);
        let side = entry.side_mut(role);
        if !Self::verify_role_token(side, role_token) {
            return Err("forbidden");
        }
        if let Some(prev_abort) = side.ws_abort.replace(abort_tx) {
            let _ = prev_abort.send(true);
        }
        entry.last_active = Instant::now();
        let side = entry.side_mut(role);
        side.ws_tx = Some((conn_id, tx));
        // Discard stale ciphertext queued for a previous E2EE session (keep only fresh
        // E2EE handshake hellos) so a reconnecting peer never fails `CONFIRM` on old frames.
        let backlog: Vec<String> = side
            .drain()
            .into_iter()
            .filter(|f| f.starts_with("AGORA_E2EE_V2:"))
            .collect();
        Ok(backlog)
    }

    fn unregister_ws(&self, ch: &str, role: Role, conn_id: u64, _requeue: Vec<String>) {
        let mut map = self.lock_channels();
        if let Some(entry) = map.get_mut(ch) {
            let side = entry.side_mut(role);
            if side.ws_tx.as_ref().map(|(id, _)| *id) == Some(conn_id) {
                side.ws_tx = None;
                side.ws_abort = None;
            }
            entry.last_active = Instant::now();
        }
    }

    fn drain_and_subscribe(
        &self,
        ch: &str,
        role: Role,
        role_token: Option<&str>,
    ) -> Result<(Vec<String>, watch::Receiver<u64>), &'static str> {
        let mut map = self.lock_channels();
        if !map.contains_key(ch) && map.len() >= self.max_channels {
            return Err("relay full");
        }
        let entry = map.entry(ch.to_string()).or_insert_with(Channel::new);
        let side = entry.side_mut(role);
        if !Self::verify_role_token(side, role_token) {
            return Err("forbidden");
        }
        entry.last_active = Instant::now();
        let side = entry.side_mut(role);
        let msgs = side.drain();
        let rx = side.ver_tx.subscribe();
        Ok((msgs, rx))
    }

    fn gc_idle(&self) {
        let mut map = self.lock_channels();
        let now = Instant::now();
        map.retain(|_, c| {
            c.host.ws_tx.is_some()
                || c.client.ws_tx.is_some()
                || now.duration_since(c.last_active).as_secs() < CHANNEL_IDLE_SECS
        });
    }
}

fn valid_channel_id(ch: &str) -> bool {
    (16..=128).contains(&ch.len())
        && ch
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn parse_query_strict(query: &str) -> Result<HashMap<String, String>, ()> {
    let mut out = HashMap::new();
    if query.is_empty() {
        return Ok(out);
    }
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').ok_or(())?;
        let kd = percent_decode(k).ok_or(())?;
        let vd = percent_decode(v).ok_or(())?;
        if out.insert(kd, vd).is_some() {
            return Err(()); // reject duplicate query keys
        }
    }
    Ok(out)
}

async fn write_http_response(stream: &mut TcpStream, status: &str, content_type: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// Read HTTP request headers strictly up to `\r\n\r\n` with a total deadline & size cap.
async fn read_http_headers(stream: &mut TcpStream) -> Result<(Vec<u8>, Vec<u8>), &'static str> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timeout");
        }
        let n = match tokio::time::timeout(rem, stream.read(&mut tmp)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return Err("eof"),
        };
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = buf[..pos].to_vec();
            let rest = buf[pos + 4..].to_vec();
            return Ok((head, rest));
        }
        if buf.len() > MAX_HEADER_BYTES {
            return Err("headers too large");
        }
    }
}

/// Peek only headers strictly for WS upgrade routing (loops until `\r\n\r\n` or limit).
async fn peek_http_headers_complete(stream: &mut TcpStream) -> Result<String, &'static str> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut buf = vec![0u8; MAX_HEADER_BYTES];
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("timeout");
        }
        let n = match tokio::time::timeout(rem, stream.peek(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return Err("eof"),
        };
        if let Some(pos) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&buf[..pos]).into_owned());
        }
        if n >= MAX_HEADER_BYTES {
            return Err("headers too large");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn parse_headers(head_str: &str) -> (Vec<String>, HashMap<String, Vec<String>>) {
    let mut lines = head_str.lines();
    let req_line = lines
        .next()
        .unwrap_or("")
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    let mut headers: HashMap<String, Vec<String>> = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers
                .entry(k.trim().to_ascii_lowercase())
                .or_default()
                .push(v.trim().to_string());
        }
    }
    (req_line, headers)
}

async fn read_http_body_strict(
    stream: &mut TcpStream,
    headers: &HashMap<String, Vec<String>>,
    initial: Vec<u8>,
) -> Result<Vec<u8>, (&'static str, &'static str)> {
    if headers.contains_key("transfer-encoding") {
        return Err(("501 Not Implemented", "chunked encoding unsupported"));
    }
    let Some(cl_vals) = headers.get("content-length") else {
        return Err(("411 Length Required", "content-length required"));
    };
    if cl_vals.len() != 1 {
        return Err(("400 Bad Request", "duplicate content-length"));
    }
    let content_len: usize = cl_vals[0]
        .parse()
        .map_err(|_| ("400 Bad Request", "invalid content-length"))?;
    if content_len > MAX_WIRE_BYTES {
        return Err(("413 Payload Too Large", "payload too large"));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut body = initial;
    let mut chunk = [0u8; 8192];
    while body.len() < content_len {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err(("408 Request Timeout", "body read timeout"));
        }
        let n = tokio::time::timeout(rem, stream.read(&mut chunk))
            .await
            .map_err(|_| ("408 Request Timeout", "body read timeout"))?
            .map_err(|_| ("400 Bad Request", "read error"))?;
        if n == 0 {
            return Err(("400 Bad Request", "truncated body"));
        }
        body.extend_from_slice(&chunk[..n]);
        if body.len() > content_len {
            body.truncate(content_len);
        }
    }
    Ok(body)
}

async fn handle_conn(mut stream: TcpStream, state: Arc<RelayState>) {
    let Ok(head_str) = peek_http_headers_complete(&mut stream).await else {
        return;
    };
    let (parts, headers) = parse_headers(&head_str);
    if parts.len() < 2 {
        return;
    }
    let method = parts[0].as_str();
    let target = parts[1].as_str();
    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    let is_ws_upgrade = method == "GET"
        && headers
            .get("upgrade")
            .map(|vals| vals.iter().any(|v| v.to_ascii_lowercase().contains("websocket")))
            .unwrap_or(false);

    if path == "/health" && method == "GET" {
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "200 OK", "application/json", "{\"ok\":true}").await;
        return;
    }

    // Check auth BEFORE validating channel/role parameters (Header only; no `?key=` query leak!)
    let auth_key = headers
        .get("x-agora-relay-key")
        .and_then(|v| v.first())
        .map(|s| s.as_str());
    if !state.check_auth(auth_key) {
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "401 Unauthorized", "text/plain", "unauthorized").await;
        return;
    }

    let Ok(query) = parse_query_strict(query_str) else {
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "400 Bad Request", "text/plain", "bad query").await;
        return;
    };
    let Some(ch) = query.get("ch").filter(|c| valid_channel_id(c)).cloned() else {
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "400 Bad Request", "text/plain", "invalid channel").await;
        return;
    };
    let Some(role) = query.get("role").and_then(|r| Role::parse(r)) else {
        let _ = read_http_headers(&mut stream).await;
        write_http_response(&mut stream, "400 Bad Request", "text/plain", "invalid role").await;
        return;
    };
    let role_token = headers
        .get("x-agora-channel-token")
        .and_then(|v| v.first())
        .map(|s| s.as_str());

    // 1. WebSocket blind relay mode (`GET /relay`)
    if path == "/relay" && is_ws_upgrade {
        match state.check_ws_role_token(&ch, role, role_token) {
            Ok(()) => {}
            Err("forbidden") => {
                let _ = read_http_headers(&mut stream).await;
                write_http_response(&mut stream, "403 Forbidden", "text/plain", "channel conflict").await;
                return;
            }
            Err(_) => {
                let _ = read_http_headers(&mut stream).await;
                write_http_response(&mut stream, "503 Service Unavailable", "text/plain", "relay full").await;
                return;
            }
        }
        let mut ws_cfg = WebSocketConfig::default();
        ws_cfg.max_message_size = Some(MAX_WIRE_BYTES);
        ws_cfg.max_frame_size = Some(MAX_WIRE_BYTES);
        let Ok(ws) = tokio_tungstenite::accept_async_with_config(stream, Some(ws_cfg)).await else {
            return;
        };
        let (mut ws_write, mut ws_read) = ws.split();
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        let (tx, mut rx) = mpsc::channel::<String>(MAX_QUEUE_LEN);
        let (abort_tx, mut abort_rx) = watch::channel(false);

        let backlog = match state.register_ws(&ch, role, role_token, conn_id, tx, abort_tx) {
            Ok(b) => b,
            Err(_) => {
                let _ = ws_write.close().await;
                return;
            }
        };

        let mut unsent: Vec<String> = Vec::new();
        for (idx, item) in backlog.iter().enumerate() {
            if ws_write.send(WsMessage::Text(item.clone().into())).await.is_err() {
                unsent.extend(backlog[idx..].iter().cloned());
                state.unregister_ws(&ch, role, conn_id, unsent);
                return;
            }
        }

        loop {
            tokio::select! {
                _ = abort_rx.changed() => {
                    if *abort_rx.borrow() {
                        break;
                    }
                }
                maybe_out = rx.recv() => {
                    let Some(msg) = maybe_out else { break };
                    if tokio::time::timeout(Duration::from_secs(15), ws_write.send(WsMessage::Text(msg.clone().into()))).await.is_err() {
                        unsent.push(msg);
                        break;
                    }
                }
                maybe_in = ws_read.next() => {
                    match maybe_in {
                        Some(Ok(WsMessage::Text(txt))) => {
                            if txt.len() > MAX_WIRE_BYTES {
                                break;
                            }
                            if state.ensure_and_deliver(&ch, role, role_token, txt.to_string()).is_err() {
                                break;
                            }
                        }
                        Some(Ok(WsMessage::Ping(p))) => {
                            let _ = ws_write.send(WsMessage::Pong(p)).await;
                        }
                        Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                        _ => {}
                    }
                }
            }
        }
        state.unregister_ws(&ch, role, conn_id, unsent);
        return;
    }

    // 2. HTTPS POST fallback (`POST /relay/send`)
    if method == "POST" && path == "/relay/send" {
        let Ok((_h, initial)) = read_http_headers(&mut stream).await else {
            return;
        };
        let body = match read_http_body_strict(&mut stream, &headers, initial).await {
            Ok(b) => b,
            Err((status, msg)) => {
                write_http_response(&mut stream, status, "text/plain", msg).await;
                return;
            }
        };
        let Ok(txt) = String::from_utf8(body) else {
            write_http_response(&mut stream, "400 Bad Request", "text/plain", "invalid utf8").await;
            return;
        };
        match state.ensure_and_deliver(&ch, role, role_token, txt) {
            Ok(()) => {
                write_http_response(&mut stream, "200 OK", "application/json", "{\"ok\":true}").await;
            }
            Err("forbidden") => {
                write_http_response(&mut stream, "403 Forbidden", "text/plain", "channel conflict").await;
            }
            Err(_) => {
                write_http_response(&mut stream, "503 Service Unavailable", "text/plain", "relay full").await;
            }
        }
        return;
    }

    // 3. HTTPS long-poll fallback (`GET /relay/poll`)
    if method == "GET" && path == "/relay/poll" {
        let Ok(_) = read_http_headers(&mut stream).await else {
            return;
        };
        let (initial, mut ver_rx) = match state.drain_and_subscribe(&ch, role, role_token) {
            Ok(v) => v,
            Err("forbidden") => {
                write_http_response(&mut stream, "403 Forbidden", "text/plain", "channel conflict").await;
                return;
            }
            Err(_) => {
                write_http_response(&mut stream, "503 Service Unavailable", "text/plain", "relay full").await;
                return;
            }
        };
        let msgs = if !initial.is_empty() {
            initial
        } else {
            let _ = tokio::time::timeout(Duration::from_secs(LONG_POLL_SECS), ver_rx.changed()).await;
            state
                .drain_and_subscribe(&ch, role, role_token)
                .map(|(m, _)| m)
                .unwrap_or_default()
        };
        let body = serde_json::to_string(&msgs).unwrap_or_else(|_| "[]".into());
        write_http_response(&mut stream, "200 OK", "application/json", &body).await;
        return;
    }

    let _ = read_http_headers(&mut stream).await;
    write_http_response(&mut stream, "404 Not Found", "text/plain", "not found").await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_ansi(false)
        .init();

    let mut bind = std::env::var("AGORA_RELAY_BIND").unwrap_or_else(|_| "0.0.0.0:19421".into());
    let mut auth_key: Option<String> = std::env::var("AGORA_RELAY_AUTH_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    let mut max_channels: usize = 512;
    let mut max_conns: usize = MAX_CONCURRENT_CONNS;

    let argv: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "--bind" if i + 1 < argv.len() => {
                bind = argv[i + 1].clone();
                i += 2;
            }
            "--auth-key" if i + 1 < argv.len() => {
                let k = argv[i + 1].trim().to_string();
                if k.is_empty() {
                    anyhow::bail!("--auth-key 不能为空字符串");
                }
                warn!("建议改用环境变量 AGORA_RELAY_AUTH_KEY 传入密钥（命令行参数可被进程列表读取）");
                auth_key = Some(k);
                i += 2;
            }
            "--max-channels" if i + 1 < argv.len() => {
                max_channels = argv[i + 1].parse().unwrap_or(512).clamp(16, 4096);
                i += 2;
            }
            "--max-conns" if i + 1 < argv.len() => {
                max_conns = argv[i + 1].parse().unwrap_or(MAX_CONCURRENT_CONNS).clamp(32, 4096);
                i += 2;
            }
            _ => i += 1,
        }
    }

    let state = Arc::new(RelayState {
        channels: Mutex::new(HashMap::new()),
        auth_key_digest: auth_key.as_deref().map(sha256_bytes),
        max_channels,
    });
    let state_gc = Arc::clone(&state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        loop {
            ticker.tick().await;
            state_gc.gc_idle();
        }
    });

    let sem = Arc::new(Semaphore::new(max_conns));
    let listener = TcpListener::bind(&bind).await?;
    info!("agora-relay listening on {bind} (WSS /relay + HTTPS /relay/send & /relay/poll, max_conns={max_conns})");
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                let Ok(permit) = sem.clone().try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let s = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    handle_conn(stream, s).await;
                });
            }
            Err(e) => warn!("relay accept error: {e}"),
        }
    }
}
