//! Symmetric Peer-to-Peer WebSocket Mesh (Every Agora is BOTH Hub & Peer Node).
//!
//! v0.4 (P0) capabilities:
//! - Symmetric bidirectional control: once Computer B connects outbound to Computer A,
//!   BOTH sides exchange `RemoteNodeInfo` (including detected `toolchains` & `harnesses`)
//!   and can dispatch tasks, stream `seq` events, return `TaskDiff` patches, and cascade
//!   local IDE MCP calls in EITHER direction over that single connection!
//! - Real per-node proxy tunneling for WebSocket (`ws://` and `wss://`):
//!   - `None` / `"direct"`: direct TCP/TLS
//!   - `"system"`: honors `HTTPS_PROXY` / `HTTP_PROXY` / `ALL_PROXY`
//!   - `"http://[user:pass@]host:port"`: RFC 7231 HTTP `CONNECT` tunnel + TLS upgrade
//!   - `"socks5://host:port"` / `"socks5h://host:port"`: RFC 1928 SOCKS5 tunnel + TLS upgrade
//! - 6-digit one-time pairing codes (5-minute TTL) + multi-endpoint failover
//! - Sequence-numbered `TaskEvent` deduplication & replay

use crate::assets::{self, SkillManifestEntry};
use crate::db::Db;
use crate::mcp_gateway::{McpGateway, RemoteMcpCatalogEntry, StatelessMcpTemplate};
use crate::mesh_e2ee::{ct_eq_digest, sha256_hex};
use crate::mesh_invite::redact_url_for_log;
pub use crate::mesh_transport::build_http_client_with_proxy;
use crate::mesh_transport::LinkMode;
use crate::models::{now_ms, Agent, RemoteNodeProfile};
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
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};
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
    /// Detected local dev toolchains (`rust`, `node`, `python`, `go`, `docker`, `java`, `xcode`, `git`).
    #[serde(default)]
    pub toolchains: Vec<String>,
    pub default_workdir: Option<String>,
    pub connected_at: i64,
    pub online: bool,
    // R-14 A+B live link diagnostics
    #[serde(default = "default_link_mode")]
    pub link_mode: LinkMode,
    #[serde(default)]
    pub rtt_ms: Option<u64>,
    #[serde(default)]
    pub active_endpoint: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub proxy_mode: String,
    #[serde(default)]
    pub iroh_endpoint_id: Option<String>,
    #[serde(default)]
    pub paired_at: Option<i64>,
    #[serde(default)]
    pub last_seen_at: i64,
}

fn default_link_mode() -> LinkMode {
    LinkMode::Lan
}

/// Live outbound connection/dial progress pushed to the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialStateInfo {
    pub node_id: String,
    pub node_name: String,
    /// "idle" | "probing_lan" | "hole_punching" | "relaying" | "waiting_backoff" | "rejected" | "cancelled" | "connected"
    pub phase: String,
    pub detail: String,
    pub attempt: u32,
    pub updated_at: i64,
}

pub(crate) struct OutboundHandle {
    pub dial_gen: u64,
    pub cancel_tx: tokio::sync::watch::Sender<bool>,
    pub reconnect_notify: Arc<tokio::sync::Notify>,
    pub resolved_node_id: Arc<Mutex<Option<String>>>,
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

fn default_mesh_idle_timeout_secs() -> u64 {
    crate::models::DEFAULT_IDLE_TIMEOUT_SECS
}

/// Wire frames exchanged symmetrically between two Agora peers.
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
        #[serde(default)]
        toolchains: Vec<String>,
        default_workdir: Option<String>,
    },
    AuthAck {
        ok: bool,
        message: String,
        /// Server's own identity so the outbound connector can also dispatch tasks back!
        #[serde(default)]
        peer_info: Option<RemoteNodeInfo>,
    },
    PairRequest {
        code: String,
        node_id: String,
        node_name: String,
        os: String,
        arch: String,
        harnesses: Vec<String>,
        #[serde(default)]
        toolchains: Vec<String>,
        default_workdir: Option<String>,
    },
    PairAck {
        ok: bool,
        issued_token: Option<String>,
        message: String,
        #[serde(default)]
        peer_info: Option<RemoteNodeInfo>,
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
        #[serde(default)]
        expected_base_commit: Option<String>,
        anti_sycophancy: bool,
        max_turns: u32,
        run_budget_secs: u64,
        #[serde(default = "default_mesh_idle_timeout_secs")]
        idle_timeout_secs: u64,
    },
    CancelTask {
        task_id: String,
    },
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
    TaskDiff {
        task_id: String,
        room_id: String,
        agent_handle: String,
        branch_name: String,
        unified_diff: String,
        patch_bundle: String,
    },
    McpForward {
        req_id: String,
        payload: Value,
    },
    McpReply {
        req_id: String,
        payload: Option<Value>,
    },
    /// Peer broadcasts its local deduplicated Skill manifest (name + hash + node_scope).
    SkillManifest {
        node_id: String,
        node_name: String,
        skills: Vec<SkillManifestEntry>,
    },
    /// Request full `SKILL.md` content for a specific skill from a peer (for diff/pull).
    SkillFetchRequest {
        request_id: String,
        skill_name: String,
    },
    /// Response carrying `SKILL.md` content and hash.
    SkillFetchResponse {
        request_id: String,
        skill_name: String,
        content: Option<String>,
        content_hash: Option<String>,
        error: Option<String>,
    },
    /// Push a shared skill directly to a peer's `shared-skills` directory.
    SkillPush {
        skill_name: String,
        content: String,
        content_hash: String,
        scope: String,
    },
    /// P2: Peer reports its whitelisted local MCP tool catalog & secret-free stateless templates.
    McpCatalogReport {
        node_id: String,
        node_name: String,
        entries: Vec<RemoteMcpCatalogEntry>,
        #[serde(default)]
        templates: Vec<StatelessMcpTemplate>,
    },
    /// P2: Location-transparent remote MCP `tools/call` executed in-place on the owning machine.
    McpToolCallRequest {
        request_id: String,
        server_id: String,
        tool_name: String,
        arguments: Value,
        caller_node: String,
    },
    /// P2: Result of an in-place remote MCP `tools/call`.
    McpToolCallResponse {
        request_id: String,
        result: Option<Value>,
        error: Option<String>,
    },
}

pub(crate) struct ConnectedNode {
    pub conn_gen: u64,
    pub info: RemoteNodeInfo,
    pub tx: mpsc::UnboundedSender<MeshFrame>,
    pub abort_tx: tokio::sync::watch::Sender<bool>,
}

// ---------------------------------------------------------------------------
// Per-node HTTP CONNECT & SOCKS5 WebSocket Proxy Dialer
// ---------------------------------------------------------------------------

fn parse_host_port(url_str: &str, default_port: u16) -> Result<(String, u16)> {
    let without_scheme = url_str
        .split_once("://")
        .map(|(_, r)| r)
        .unwrap_or(url_str);
    let authority = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if let Some((h, p)) = host_port.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.trim_matches(['[', ']']).to_string(), port));
        }
    }
    Ok((host_port.trim_matches(['[', ']']).to_string(), default_port))
}

/// Minimal RFC 4648 base64 encoder (used for HTTP Proxy Basic Auth, zero extra crates).
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

fn extract_proxy_userinfo(proxy_url: &str) -> Option<String> {
    let rest = proxy_url.split_once("://").map(|(_, r)| r).unwrap_or(proxy_url);
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.rsplit_once('@').map(|(u, _)| u.to_string())
}

/// Build an RFC 7231 HTTP `CONNECT` request with optional `Proxy-Authorization: Basic`.
pub fn build_http_connect_request(
    target_host: &str,
    target_port: u16,
    userinfo: Option<&str>,
) -> String {
    let clean_host: String = target_host
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    let auth_hdr = match userinfo.filter(|s| !s.is_empty()) {
        Some(u) => format!("Proxy-Authorization: Basic {}\r\n", base64_encode(u.as_bytes())),
        None => String::new(),
    };
    format!(
        "CONNECT {clean_host}:{target_port} HTTP/1.1\r\nHost: {clean_host}:{target_port}\r\n{auth_hdr}Proxy-Connection: Keep-Alive\r\n\r\n"
    )
}

/// Pure HTTPS POST fallback frame sender (for strict corporate proxies that strip `Upgrade: websocket`).
pub async fn send_frame_https_fallback(
    http_endpoint: &str,
    proxy_url: Option<&str>,
    token: &str,
    frame: &MeshFrame,
) -> Result<Option<MeshFrame>> {
    let client = build_http_client_with_proxy(proxy_url)?;
    let resp = client
        .post(http_endpoint)
        .header("Authorization", format!("Bearer {token}"))
        .json(frame)
        .send()
        .await
        .with_context(|| format!("https fallback POST to {http_endpoint}"))?;
    if !resp.status().is_success() {
        bail!("https fallback rejected with HTTP {}", resp.status());
    }
    let text = resp.text().await.unwrap_or_default();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(serde_json::from_str::<MeshFrame>(&text).ok())
}

/// Build an RFC 1928 SOCKS5 domain-name CONNECT request packet (pure function for unit tests).
pub fn build_socks5_connect_packet(target_host: &str, target_port: u16) -> Result<Vec<u8>> {
    let host_bytes = target_host.as_bytes();
    if host_bytes.len() > 255 {
        bail!("SOCKS5 target hostname exceeds 255 bytes");
    }
    let mut pkt = Vec::with_capacity(7 + host_bytes.len());
    pkt.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    pkt.extend_from_slice(host_bytes);
    pkt.extend_from_slice(&target_port.to_be_bytes());
    Ok(pkt)
}

fn resolve_effective_proxy(proxy_url: Option<&str>) -> Option<String> {
    match proxy_url.map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None | Some("direct") => None,
        Some("system") => std::env::var("HTTPS_PROXY")
            .or_else(|_| std::env::var("https_proxy"))
            .or_else(|_| std::env::var("HTTP_PROXY"))
            .or_else(|_| std::env::var("http_proxy"))
            .or_else(|_| std::env::var("ALL_PROXY"))
            .ok()
            .filter(|s| !s.trim().is_empty()),
        Some(explicit) => Some(explicit.to_string()),
    }
}

/// Connect a `ws://` or `wss://` WebSocket honoring per-node HTTP CONNECT or SOCKS5 proxy.
pub async fn dial_ws_with_proxy(
    ws_url: &str,
    proxy_url: Option<&str>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>> {
    dial_ws_request_with_proxy(ws_url.to_string(), ws_url, proxy_url).await
}

/// Connect a custom WebSocket HTTP request (e.g. carrying `x-agora-relay-key` header)
/// honoring per-node HTTP CONNECT or SOCKS5 proxy, with query-redacted error messages.
pub async fn dial_ws_request_with_proxy<R>(
    req: R,
    ws_url: &str,
    proxy_url: Option<&str>,
) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>>
where
    R: tokio_tungstenite::tungstenite::client::IntoClientRequest + Unpin,
{
    let safe_url = redact_url_for_log(ws_url);
    let Some(proxy) = resolve_effective_proxy(proxy_url) else {
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .with_context(|| format!("direct ws connect to {safe_url}"))?;
        return Ok(ws);
    };

    let default_target_port = if ws_url.to_ascii_lowercase().starts_with("wss://") {
        443
    } else {
        80
    };
    let (target_host, target_port) = parse_host_port(ws_url, default_target_port)?;
    if target_host.is_empty()
        || target_host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace())
    {
        bail!("invalid target host in ws URL");
    }

    let stream = if proxy.starts_with("socks5://") || proxy.starts_with("socks5h://") {
        let (ph, pp) = parse_host_port(&proxy, 1080)?;
        let userinfo = extract_proxy_userinfo(&proxy);
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut s = TcpStream::connect((ph.as_str(), pp))
                .await
                .with_context(|| format!("connect SOCKS5 proxy {ph}:{pp}"))?;
            if let Some(ref ui) = userinfo {
                let (user, pass) = ui.split_once(':').unwrap_or((ui.as_str(), ""));
                s.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
                let mut resp = [0u8; 2];
                s.read_exact(&mut resp).await?;
                if resp[0] != 0x05 {
                    bail!("SOCKS5 invalid version: {:?}", resp);
                }
                if resp[1] == 0x02 {
                    let ub = user.as_bytes();
                    let pb = pass.as_bytes();
                    if ub.len() > 255 || pb.len() > 255 {
                        bail!("SOCKS5 credentials exceed 255 bytes");
                    }
                    let mut auth = Vec::with_capacity(3 + ub.len() + pb.len());
                    auth.push(0x01);
                    auth.push(ub.len() as u8);
                    auth.extend_from_slice(ub);
                    auth.push(pb.len() as u8);
                    auth.extend_from_slice(pb);
                    s.write_all(&auth).await?;
                    let mut aresp = [0u8; 2];
                    s.read_exact(&mut aresp).await?;
                    if aresp[1] != 0x00 {
                        bail!("SOCKS5 username/password authentication rejected");
                    }
                } else if resp[1] != 0x00 {
                    bail!("SOCKS5 proxy rejected auth methods: {:?}", resp);
                }
            } else {
                s.write_all(&[0x05, 0x01, 0x00]).await?;
                let mut resp = [0u8; 2];
                s.read_exact(&mut resp).await?;
                if resp[0] != 0x05 || resp[1] != 0x00 {
                    bail!("SOCKS5 proxy rejected no-auth handshake: {:?}", resp);
                }
            }
            let pkt = build_socks5_connect_packet(&target_host, target_port)?;
            s.write_all(&pkt).await?;
            let mut hdr = [0u8; 4];
            s.read_exact(&mut hdr).await?;
            if hdr[0] != 0x05 || hdr[1] != 0x00 {
                bail!("SOCKS5 CONNECT failed with code {}", hdr[1]);
            }
            match hdr[3] {
                0x01 => {
                    let mut skip = [0u8; 6];
                    s.read_exact(&mut skip).await?;
                }
                0x03 => {
                    let mut len = [0u8; 1];
                    s.read_exact(&mut len).await?;
                    let mut skip = vec![0u8; len[0] as usize + 2];
                    s.read_exact(&mut skip).await?;
                }
                0x04 => {
                    let mut skip = [0u8; 18];
                    s.read_exact(&mut skip).await?;
                }
                _ => {}
            }
            Ok::<TcpStream, anyhow::Error>(s)
        })
        .await
        .map_err(|_| anyhow!("SOCKS5 proxy handshake timed out"))??
    } else {
        let (ph, pp) = parse_host_port(&proxy, 8080)?;
        let mut s = TcpStream::connect((ph.as_str(), pp))
            .await
            .with_context(|| format!("connect HTTP proxy {ph}:{pp}"))?;
        let userinfo = extract_proxy_userinfo(&proxy);
        let req = build_http_connect_request(&target_host, target_port, userinfo.as_deref());
        s.write_all(req.as_bytes()).await?;
        let mut buf = Vec::with_capacity(256);
        let mut byte = [0u8; 1];
        let mut got_headers = false;
        while buf.len() < 4096 {
            match tokio::time::timeout(
                std::time::Duration::from_secs(15),
                s.read_exact(&mut byte),
            )
            .await
            {
                Ok(Ok(_)) => {
                    buf.push(byte[0]);
                    if buf.ends_with(b"\r\n\r\n") {
                        got_headers = true;
                        break;
                    }
                }
                Ok(Err(e)) => return Err(e).context("read HTTP proxy CONNECT response"),
                Err(_) => bail!("HTTP proxy CONNECT response timed out (15s)"),
            }
        }
        if !got_headers {
            bail!("HTTP proxy CONNECT headers exceeded 4096 bytes");
        }
        let resp_text = String::from_utf8_lossy(&buf);
        let first_line = resp_text.lines().next().unwrap_or("");
        let status_code = first_line.split_whitespace().nth(1).unwrap_or("");
        if !first_line.starts_with("HTTP/") || status_code != "200" {
            bail!("HTTP proxy CONNECT rejected: {}", first_line);
        }
        s
    };

    let _ = stream.set_nodelay(true);
    let (ws, _) = tokio_tungstenite::client_async_tls(req, stream)
        .await
        .with_context(|| format!("ws tls upgrade over proxy -> {safe_url}"))?;
    Ok(ws)
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Apply a remote `git format-patch` / unified patch bundle into a local repo cleanly.
pub fn apply_remote_patch(repo_path: impl AsRef<Path>, patch_bundle: &str) -> Result<String> {
    if patch_bundle.trim().is_empty() {
        bail!("empty patch bundle");
    }
    let tmp = std::env::temp_dir().join(format!("agora_remote_{}.patch", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, patch_bundle.as_bytes())?;
    let _guard = TempFileGuard(tmp.clone());

    let check = hidden_command("git")
        .current_dir(repo_path.as_ref())
        .args(["apply", "--check", &tmp.to_string_lossy()])
        .output()?;
    if !check.status.success() {
        bail!(
            "补丁预检冲突，未修改本地仓库: {}",
            String::from_utf8_lossy(&check.stderr).trim()
        );
    }

    let apply = hidden_command("git")
        .current_dir(repo_path.as_ref())
        .args(["apply", "--3way", &tmp.to_string_lossy()])
        .output()?;
    if !apply.status.success() {
        bail!(
            "应用远端补丁失败: {}",
            String::from_utf8_lossy(&apply.stderr).trim()
        );
    }
    Ok("已将远端节点补丁安全应用至本地工作区".to_string())
}

pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    ct_eq_digest(a, b)
}

/// Persistent unique machine `node_id` so two hosts with similar/non-ASCII names never collide.
pub fn persistent_node_id(name: &str) -> String {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    let path = PathBuf::from(base).join("agora").join("node_id.txt");
    if let Ok(existing) = std::fs::read_to_string(&path) {
        let t = existing.trim();
        if !t.is_empty() && t.len() <= 96 {
            return t.to_string();
        }
    }
    let slug: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' })
        .collect::<String>()
        .trim_matches('-')
        .to_string();
    let suffix = &uuid::Uuid::new_v4().to_string().replace('-', "")[..8];
    let id = if slug.is_empty() {
        format!("node-{suffix}")
    } else {
        format!("{slug}-{suffix}")
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, &id);
    id
}

pub fn local_machine_name() -> String {
    std::env::var("AGORA_NODE_NAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("{}-agora", std::env::consts::OS))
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
    #[cfg(unix)]
    let write_res = {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut f| f.write_all(token.as_bytes()))
    };
    #[cfg(not(unix))]
    let write_res = std::fs::write(&path, &token);
    if let Err(e) = write_res {
        warn!("写入 mesh_token.txt 失败 ({}): {e}", path.display());
    }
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
    pub mcp_gateway: Arc<McpGateway>,
    pub(crate) db: Mutex<Option<Arc<Db>>>,
    pub(crate) next_conn_gen: std::sync::atomic::AtomicU64,
    pub(crate) next_dial_gen: std::sync::atomic::AtomicU64,
    pub(crate) revocation_epoch: std::sync::atomic::AtomicU64,
    pub(crate) self_node_id: String,
    pub(crate) nodes: Mutex<HashMap<String, ConnectedNode>>,
    pub(crate) outbound_tasks: Mutex<HashMap<String, OutboundHandle>>,
    pub(crate) dial_states: Mutex<HashMap<String, DialStateInfo>>,
    pub(crate) task_sinks: Mutex<HashMap<String, (mpsc::UnboundedSender<AgentEvent>, u64)>>,
    pub(crate) pairing_codes: Mutex<HashMap<String, i64>>,
    /// Failed pairing attempts: `(consecutive_global_fails, per_ip: Ip -> (fails, window_start_ms))`
    pub(crate) pairing_guard: Mutex<(u32, HashMap<std::net::IpAddr, (u32, i64)>)>,
    /// Per-source failed pairing & auth rate limits (`source_key -> (fails, window_start_ms)`).
    pub(crate) source_rate_guard: Mutex<HashMap<String, (u32, i64)>>,
    /// Fallback in-memory per-peer revocable tokens when DB is not attached (unit tests).
    pub(crate) issued_tokens: Mutex<HashMap<String, String>>,
    /// Active host-side ephemeral relay invite listeners (`channel -> cancel_tx`).
    pub(crate) host_relay_cancels: Mutex<HashMap<String, tokio::sync::watch::Sender<bool>>>,
    /// Persistent host-side custom `agora-relay` listener (`(gen, config_sig, cancel_tx)`).
    pub(crate) persistent_relay_cancel:
        Mutex<Option<(u64, String, tokio::sync::watch::Sender<bool>)>>,
    #[cfg(feature = "iroh-mesh")]
    pub(crate) iroh_endpoint: Mutex<Option<iroh::Endpoint>>,
    #[cfg(feature = "iroh-mesh")]
    pub(crate) iroh_accept_abort: Mutex<Option<tokio::task::AbortHandle>>,
    #[cfg(feature = "iroh-mesh")]
    pub(crate) iroh_init_lock: tokio::sync::Mutex<()>,
    pub(crate) remote_diffs: Mutex<HashMap<String, Vec<RemoteDiffRecord>>>,
    /// Remote peer skill manifests keyed by `node_id` -> `(node_name, skills)`.
    pub(crate) remote_skills: Mutex<HashMap<String, (String, Vec<SkillManifestEntry>)>>,
    /// `(node_id, sender)` so disconnect immediately fails only that node's pending RPCs.
    pub(crate) pending_skill_fetches:
        Mutex<HashMap<String, (String, oneshot::Sender<Result<(String, String)>>)>>,
    /// P2: Remote peer MCP catalogs keyed by `node_id` -> `(node_name, entries, templates)`.
    pub(crate) remote_mcp_catalogs:
        Mutex<HashMap<String, (String, Vec<RemoteMcpCatalogEntry>, Vec<StatelessMcpTemplate>)>>,
    pub(crate) pending_mcp_calls: Mutex<HashMap<String, (String, oneshot::Sender<Result<Value>>)>>,
}

impl MeshRegistry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            token: load_or_create_mesh_token(),
            bind_addr: mesh_bind_addr(),
            mcp_gateway: McpGateway::new(),
            db: Mutex::new(None),
            next_conn_gen: std::sync::atomic::AtomicU64::new(1),
            next_dial_gen: std::sync::atomic::AtomicU64::new(1),
            revocation_epoch: std::sync::atomic::AtomicU64::new(0),
            self_node_id: persistent_node_id(&local_machine_name()),
            nodes: Mutex::new(HashMap::new()),
            outbound_tasks: Mutex::new(HashMap::new()),
            dial_states: Mutex::new(HashMap::new()),
            task_sinks: Mutex::new(HashMap::new()),
            pairing_codes: Mutex::new(HashMap::new()),
            pairing_guard: Mutex::new((0, HashMap::new())),
            source_rate_guard: Mutex::new(HashMap::new()),
            issued_tokens: Mutex::new(HashMap::new()),
            host_relay_cancels: Mutex::new(HashMap::new()),
            persistent_relay_cancel: Mutex::new(None),
            #[cfg(feature = "iroh-mesh")]
            iroh_endpoint: Mutex::new(None),
            #[cfg(feature = "iroh-mesh")]
            iroh_accept_abort: Mutex::new(None),
            #[cfg(feature = "iroh-mesh")]
            iroh_init_lock: tokio::sync::Mutex::new(()),
            remote_diffs: Mutex::new(HashMap::new()),
            remote_skills: Mutex::new(HashMap::new()),
            pending_skill_fetches: Mutex::new(HashMap::new()),
            remote_mcp_catalogs: Mutex::new(HashMap::new()),
            pending_mcp_calls: Mutex::new(HashMap::new()),
        })
    }

    pub fn attach_db(&self, db: Arc<Db>) {
        *self.db.lock().unwrap() = Some(db);
    }

    /// Immediately fail all in-flight MCP/Skill RPCs targeting a disconnected node.
    pub(crate) fn fail_pending_for_node(&self, node_id: &str) {
        let mcp_to_fail: Vec<_> = {
            let mut map = self.pending_mcp_calls.lock().unwrap();
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, (nid, _))| nid == node_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for (_, tx) in mcp_to_fail {
            let _ = tx.send(Err(anyhow!("远端节点 {node_id} 已断开连接")));
        }

        let skill_to_fail: Vec<_> = {
            let mut map = self.pending_skill_fetches.lock().unwrap();
            let keys: Vec<String> = map
                .iter()
                .filter(|(_, (nid, _))| nid == node_id)
                .map(|(k, _)| k.clone())
                .collect();
            keys.into_iter().filter_map(|k| map.remove(&k)).collect()
        };
        for (_, tx) in skill_to_fail {
            let _ = tx.send(Err(anyhow!("远端节点 {node_id} 已断开连接")));
        }
    }

    /// P2: Return all connected remote peers' exposed MCP catalogs & stateless templates.
    pub fn list_remote_mcp_catalogs(
        &self,
    ) -> Vec<(String, String, Vec<RemoteMcpCatalogEntry>, Vec<StatelessMcpTemplate>)> {
        self.remote_mcp_catalogs
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (name, entries, tpls))| {
                (id.clone(), name.clone(), entries.clone(), tpls.clone())
            })
            .collect()
    }

    /// P2: Broadcast this machine's whitelisted MCP catalog & secret-free templates to all peers.
    pub fn broadcast_mcp_catalog(&self) {
        let self_info = self.self_node_info();
        let entries = self
            .mcp_gateway
            .build_exposed_catalog(&self_info.node_id, &self_info.node_name);
        let templates = self.mcp_gateway.build_stateless_templates();
        let frame = MeshFrame::McpCatalogReport {
            node_id: self_info.node_id,
            node_name: self_info.node_name,
            entries,
            templates,
        };
        let nodes = self.nodes.lock().unwrap();
        for conn in nodes.values() {
            let _ = conn.tx.send(frame.clone());
        }
    }

    /// P2: Proxy an MCP `tools/call` to a remote peer for in-place execution.
    pub async fn call_remote_mcp_tool(
        &self,
        node_id: &str,
        server_id: &str,
        tool_name: &str,
        arguments: Value,
    ) -> Result<Value> {
        let req_id = uuid::Uuid::new_v4().to_string();
        let caller_node = self.self_node_info().node_name;
        let (tx, rx) = oneshot::channel();
        self.pending_mcp_calls
            .lock()
            .unwrap()
            .insert(req_id.clone(), (node_id.to_string(), tx));

        let send_res = {
            let nodes = self.nodes.lock().unwrap();
            nodes.get(node_id).map(|conn| {
                conn.tx.send(MeshFrame::McpToolCallRequest {
                    request_id: req_id.clone(),
                    server_id: server_id.to_string(),
                    tool_name: tool_name.to_string(),
                    arguments,
                    caller_node,
                })
            })
        };
        match send_res {
            None => {
                self.pending_mcp_calls.lock().unwrap().remove(&req_id);
                bail!("远端节点 {node_id} 当前未在线");
            }
            Some(Err(_)) => {
                self.pending_mcp_calls.lock().unwrap().remove(&req_id);
                bail!("发送远程 MCP 调用失败：连接已断开");
            }
            Some(Ok(())) => {}
        }

        match tokio::time::timeout(std::time::Duration::from_secs(35), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("远端节点取消了 MCP 工具调用"),
            Err(_) => {
                self.pending_mcp_calls.lock().unwrap().remove(&req_id);
                bail!("远端节点执行 MCP 工具 '{server_id}:{tool_name}' 超时（35s）");
            }
        }
    }

    /// Return all remote peers' reported Skill manifests: `(node_id, node_name, skills)`.
    pub fn list_remote_skills(&self) -> Vec<(String, String, Vec<SkillManifestEntry>)> {
        self.remote_skills
            .lock()
            .unwrap()
            .iter()
            .map(|(id, (name, skills))| (id.clone(), name.clone(), skills.clone()))
            .collect()
    }

    /// Broadcast this machine's local Skill manifest to all currently connected peers.
    pub fn broadcast_local_skills(&self, repo_path: Option<&str>) {
        let self_info = self.self_node_info();
        let skills = assets::build_local_skill_manifest(repo_path, &self_info.node_name);
        let frame = MeshFrame::SkillManifest {
            node_id: self_info.node_id,
            node_name: self_info.node_name,
            skills,
        };
        let nodes = self.nodes.lock().unwrap();
        for conn in nodes.values() {
            let _ = conn.tx.send(frame.clone());
        }
    }

    /// Fetch the full `SKILL.md` content + hash of a specific skill from a connected remote peer.
    pub async fn fetch_remote_skill(
        &self,
        node_id: &str,
        skill_name: &str,
    ) -> Result<(String, String)> {
        let req_id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        self.pending_skill_fetches
            .lock()
            .unwrap()
            .insert(req_id.clone(), (node_id.to_string(), tx));

        let send_res = {
            let nodes = self.nodes.lock().unwrap();
            nodes.get(node_id).map(|conn| {
                conn.tx.send(MeshFrame::SkillFetchRequest {
                    request_id: req_id.clone(),
                    skill_name: skill_name.to_string(),
                })
            })
        };
        match send_res {
            None => {
                self.pending_skill_fetches.lock().unwrap().remove(&req_id);
                bail!("远端节点 {node_id} 当前未在线");
            }
            Some(Err(_)) => {
                self.pending_skill_fetches.lock().unwrap().remove(&req_id);
                bail!("发送 SkillFetchRequest 失败：连接已断开");
            }
            Some(Ok(())) => {}
        }

        match tokio::time::timeout(std::time::Duration::from_secs(15), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => bail!("远端节点取消了 Skill 拉取请求"),
            Err(_) => {
                self.pending_skill_fetches.lock().unwrap().remove(&req_id);
                bail!("拉取远端 Skill '{skill_name}' 超时（15s）");
            }
        }
    }

    /// Push a local `shared` skill directly to a connected remote peer.
    pub fn push_skill_to_peer(
        &self,
        node_id: &str,
        skill_name: &str,
        content: &str,
        scope: &str,
    ) -> Result<()> {
        let content_hash = assets::compute_skill_hash(content);
        let nodes = self.nodes.lock().unwrap();
        let conn = nodes
            .get(node_id)
            .ok_or_else(|| anyhow!("远端节点 {node_id} 当前未在线"))?;
        conn.tx
            .send(MeshFrame::SkillPush {
                skill_name: skill_name.to_string(),
                content: content.to_string(),
                content_hash,
                scope: scope.to_string(),
            })
            .map_err(|_| anyhow!("推送 Skill 失败：连接已断开"))?;
        Ok(())
    }

    /// Shared handler for Skill sync frames (used identically on both inbound and outbound links).
    pub(crate) fn handle_skill_frame(
        &self,
        peer_node_id: &str,
        peer_node_name: &str,
        frame: MeshFrame,
        out_tx: &mpsc::UnboundedSender<MeshFrame>,
        notify: &(dyn Fn() + Send + Sync),
    ) -> bool {
        match frame {
            MeshFrame::SkillManifest {
                node_id: _,
                node_name,
                skills,
            } => {
                // Always key by authenticated connection's peer_node_id so a peer cannot spoof another node.
                let effective_id = peer_node_id.to_string();
                let effective_name = if node_name.is_empty() {
                    peer_node_name.to_string()
                } else {
                    node_name
                };
                self.remote_skills
                    .lock()
                    .unwrap()
                    .insert(effective_id, (effective_name, skills));
                notify();
                true
            }
            MeshFrame::SkillFetchRequest {
                request_id,
                skill_name,
            } => {
                let resp = match assets::read_local_skill_content(&skill_name, None) {
                    Ok(content) => {
                        if let Some(scope) = assets::parse_skill_node_scope(&content) {
                            MeshFrame::SkillFetchResponse {
                                request_id,
                                skill_name: skill_name.clone(),
                                content: None,
                                content_hash: None,
                                error: Some(format!(
                                    "Skill '{skill_name}' 已标记为本机专属 (node_scope={scope})，拒绝跨机拉取"
                                )),
                            }
                        } else {
                            let hash = assets::compute_skill_hash(&content);
                            MeshFrame::SkillFetchResponse {
                                request_id,
                                skill_name,
                                content: Some(content),
                                content_hash: Some(hash),
                                error: None,
                            }
                        }
                    }
                    Err(e) => MeshFrame::SkillFetchResponse {
                        request_id,
                        skill_name,
                        content: None,
                        content_hash: None,
                        error: Some(e.to_string()),
                    },
                };
                let _ = out_tx.send(resp);
                true
            }
            MeshFrame::SkillFetchResponse {
                request_id,
                content,
                content_hash,
                error,
                ..
            } => {
                if let Some((_, tx)) = self.pending_skill_fetches.lock().unwrap().remove(&request_id) {
                    if let Some(err) = error {
                        let _ = tx.send(Err(anyhow!(err)));
                    } else if let (Some(c), Some(h)) = (content, content_hash) {
                        let _ = tx.send(Ok((c, h)));
                    } else {
                        let _ = tx.send(Err(anyhow!("empty skill response")));
                    }
                }
                true
            }
            MeshFrame::SkillPush {
                skill_name,
                content,
                content_hash,
                scope,
            } => {
                if content.len() > 2 * 1024 * 1024 {
                    warn!("rejected pushed skill '{skill_name}': exceeds 2 MiB limit");
                    return true;
                }
                let computed = assets::compute_skill_hash(&content);
                if content_hash.trim().is_empty() || computed != content_hash {
                    warn!("rejected pushed skill '{skill_name}': missing or mismatched content_hash");
                    return true;
                }
                // Normalize `skill_name` identically to `save_distilled_skill` and check both
                // exact & case-insensitive matches so uppercase names cannot bypass `node_scope`.
                let normalized_name: String = skill_name
                    .trim()
                    .to_ascii_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
                    .collect();
                for candidate in [skill_name.as_str(), normalized_name.as_str()] {
                    if let Ok(existing) = assets::read_local_skill_content(candidate, None) {
                        if assets::parse_skill_node_scope(&existing).is_some() {
                            warn!(
                                "rejected pushed skill '{skill_name}': local skill '{candidate}' is marked node_scope exclusive"
                            );
                            return true;
                        }
                    }
                }
                let shared_skill_file = assets::default_shared_skills_dir()
                    .join(&normalized_name)
                    .join("SKILL.md");
                if let Ok(existing) = std::fs::read_to_string(&shared_skill_file) {
                    if assets::parse_skill_node_scope(&existing).is_some() {
                        warn!(
                            "rejected pushed skill '{skill_name}': shared skill is marked node_scope exclusive"
                        );
                        return true;
                    }
                }
                let effective_scope = if scope.is_empty() { "shared" } else { &scope };
                if let Err(e) = assets::save_distilled_skill(&skill_name, effective_scope, &content)
                {
                    warn!("failed to save pushed skill {skill_name}: {e:#}");
                } else {
                    info!("received & mounted pushed skill '{skill_name}' from {peer_node_name}");
                    // Broadcast refreshed local skill manifest back so both peers stay in sync
                    let self_info = self.self_node_info();
                    let skills = assets::build_local_skill_manifest(None, &self_info.node_name);
                    let _ = out_tx.send(MeshFrame::SkillManifest {
                        node_id: self_info.node_id,
                        node_name: self_info.node_name,
                        skills,
                    });
                    notify();
                }
                true
            }
            MeshFrame::McpCatalogReport {
                node_id: _,
                node_name,
                entries,
                templates,
            } => {
                // Always key by authenticated connection's peer_node_id so a peer cannot spoof another node.
                let effective_id = peer_node_id.to_string();
                let effective_name = if node_name.is_empty() {
                    peer_node_name.to_string()
                } else {
                    node_name
                };
                self.remote_mcp_catalogs
                    .lock()
                    .unwrap()
                    .insert(effective_id, (effective_name, entries, templates));
                notify();
                true
            }
            MeshFrame::McpToolCallRequest {
                request_id,
                server_id,
                tool_name,
                arguments,
                caller_node,
            } => {
                let gw = Arc::clone(&self.mcp_gateway);
                let reply_tx = out_tx.clone();
                tokio::spawn(async move {
                    info!(
                        "executing remote MCP call from '{caller_node}' in-place: {server_id}:{tool_name}"
                    );
                    let resp = match gw
                        .call_local_tool(&server_id, &tool_name, arguments, true)
                        .await
                    {
                        Ok(val) => MeshFrame::McpToolCallResponse {
                            request_id,
                            result: Some(val),
                            error: None,
                        },
                        Err(e) => MeshFrame::McpToolCallResponse {
                            request_id,
                            result: None,
                            error: Some(e.to_string()),
                        },
                    };
                    let _ = reply_tx.send(resp);
                });
                true
            }
            MeshFrame::McpToolCallResponse {
                request_id,
                result,
                error,
            } => {
                if let Some((_, tx)) = self.pending_mcp_calls.lock().unwrap().remove(&request_id) {
                    if let Some(err) = error {
                        let _ = tx.send(Err(anyhow!(err)));
                    } else {
                        let _ = tx.send(Ok(result.unwrap_or(Value::Null)));
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Build this machine's own `RemoteNodeInfo` capability profile (toolchains + harnesses).
    pub fn self_node_info(&self) -> RemoteNodeInfo {
        let name = local_machine_name();
        let node_id = self.self_node_id.clone();
        let harnesses = crate::runners::generic_cli::detect_installed_harnesses()
            .into_iter()
            .filter(|h| h.available)
            .map(|h| h.id)
            .collect();
        let toolchains = crate::runners::generic_cli::detect_installed_toolchains();
        let now = now_ms();
        RemoteNodeInfo {
            node_id,
            node_name: name,
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            harnesses,
            toolchains,
            default_workdir: None,
            connected_at: now,
            online: true,
            link_mode: LinkMode::Lan,
            rtt_ms: None,
            active_endpoint: format!("ws://{}", self.bind_addr),
            relay_url: None,
            proxy_mode: "direct".to_string(),
            iroh_endpoint_id: None,
            paired_at: None,
            last_seen_at: now,
        }
    }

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

    /// Verify an inbound auth token and return the authenticated identity.
    /// Per-peer tokens return `Some(Some(bound_node_id))` so callers MUST enforce that the
    /// peer cannot impersonate another node or evade revocation by sending a forged `node_id`.
    /// The master hub token returns `Some(None)`.
    pub(crate) fn authenticate_token(&self, token: &str) -> Option<Option<String>> {
        if ct_eq(token, &self.token) {
            return Some(None);
        }
        {
            let issued = self.issued_tokens.lock().unwrap();
            for (k, bound_id) in issued.iter() {
                if ct_eq(token, k) {
                    return Some(Some(bound_id.clone()));
                }
            }
        }
        if let Some(db) = self.db.lock().unwrap().clone() {
            let hash = sha256_hex(token);
            if let Ok(Some(peer)) = db.verify_and_touch_peer_token_hash(&hash) {
                return Some(Some(peer.peer_node_id));
            }
        }
        None
    }

    pub(crate) fn is_valid_auth_token_for_node(&self, token: &str, claimed_node_id: &str) -> bool {
        match self.authenticate_token(token) {
            Some(None) => true,
            Some(Some(bound_id)) => bound_id == claimed_node_id,
            None => false,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_valid_auth_token(&self, token: &str) -> bool {
        self.authenticate_token(token).is_some()
    }

    #[cfg(test)]
    pub(crate) fn issue_peer_token(&self, peer_node_id: &str) -> String {
        self.issue_peer_token_named(peer_node_id, peer_node_id)
    }

    pub(crate) fn issue_peer_token_named(&self, peer_node_id: &str, peer_name: &str) -> String {
        let tok = format!(
            "agora_peer_{}",
            uuid::Uuid::new_v4().to_string().replace('-', "")
        );
        if let Some(db) = self.db.lock().unwrap().clone() {
            let token_id = uuid::Uuid::new_v4().to_string();
            let hash = sha256_hex(&tok);
            if let Err(e) = db.insert_peer_token_hash(&token_id, peer_node_id, peer_name, &hash) {
                warn!("持久化 peer token 哈希失败，回退内存态: {e}");
                self.issued_tokens
                    .lock()
                    .unwrap()
                    .insert(tok.clone(), peer_node_id.to_string());
            }
        } else {
            self.issued_tokens
                .lock()
                .unwrap()
                .insert(tok.clone(), peer_node_id.to_string());
        }
        tok
    }

    pub(crate) fn check_pair_rate_limit(&self, ip: std::net::IpAddr) -> bool {
        let now = now_ms();
        let mut g = self.pairing_guard.lock().unwrap();
        g.1.retain(|_, (_, start)| now - *start < 60_000);
        if let Some((fails, _)) = g.1.get(&ip) {
            if *fails >= 5 {
                return false;
            }
        }
        true
    }

    pub(crate) fn record_pair_failure(&self, ip: std::net::IpAddr) {
        let now = now_ms();
        let mut g = self.pairing_guard.lock().unwrap();
        g.0 = g.0.saturating_add(1);
        let entry = g.1.entry(ip).or_insert((0, now));
        if now - entry.1 >= 60_000 {
            *entry = (1, now);
        } else {
            entry.0 = entry.0.saturating_add(1);
        }
        if g.0 >= 5 {
            g.0 = 0;
            self.pairing_codes.lock().unwrap().clear();
            warn!("配对码连续失败 5 次，已自动作废当前所有配对码防止爆破");
        }
    }

    /// Increment the global consecutive pairing failure counter across all transports
    /// (WS / Relay / Iroh). After 5 consecutive failures, all active 6-digit pairing codes
    /// are immediately invalidated to prevent key-rotation brute-force on Iroh/Relay.
    pub(crate) fn record_global_pair_failure(&self) {
        let mut g = self.pairing_guard.lock().unwrap();
        g.0 = g.0.saturating_add(1);
        if g.0 >= 5 {
            g.0 = 0;
            self.pairing_codes.lock().unwrap().clear();
            warn!("配对码连续失败 5 次，已自动作废当前所有配对码防止爆破");
        }
    }

    pub(crate) fn record_pair_success_global(&self) {
        self.pairing_guard.lock().unwrap().0 = 0;
    }

    pub(crate) fn record_pair_success(&self, ip: std::net::IpAddr) {
        let mut g = self.pairing_guard.lock().unwrap();
        g.0 = 0;
        g.1.remove(&ip);
    }

    pub(crate) fn consume_pairing_code(&self, raw: &str) -> bool {
        let normalized = raw.trim().replace('-', "");
        let mut map = self.pairing_codes.lock().unwrap();
        let now = now_ms();
        map.retain(|_, exp| *exp > now);
        let matched = map.keys().find(|k| ct_eq(k, &normalized)).cloned();
        if let Some(k) = matched {
            map.remove(&k);
            true
        } else {
            false
        }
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

    #[cfg(test)]
    pub fn register_test_node(&self, info: RemoteNodeInfo, tx: mpsc::UnboundedSender<MeshFrame>) {
        let conn_gen = self
            .next_conn_gen
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (abort_tx, _abort_rx) = tokio::sync::watch::channel(false);
        self.nodes.lock().unwrap().insert(
            info.node_id.clone(),
            ConnectedNode {
                conn_gen,
                info,
                tx,
                abort_tx,
            },
        );
    }

    #[cfg(test)]
    pub fn forward_test_task_event(&self, task_id: &str, event: AgentEvent) {
        self.forward_task_event(task_id, 1, event);
    }

    pub(crate) fn forward_task_event(&self, task_id: &str, seq: u64, event: AgentEvent) {
        let mut map = self.task_sinks.lock().unwrap();
        if let Some((tx, last_seq)) = map.get_mut(task_id) {
            if seq == 0 || seq > *last_seq {
                if seq > *last_seq {
                    *last_seq = seq;
                }
                let _ = tx.send(event);
            }
        }
    }

    /// Outbound symmetric peer connection: connects from THIS Agora Desktop to another
    /// Agora instance using `profile.endpoints` failover + `profile.proxy_url` (HTTP/SOCKS5),
    /// registers the remote peer into `self.nodes`, AND handles incoming `DispatchTask` frames
    /// from the remote peer via `on_incoming_task`!
    pub fn connect_outbound_peer<F, D>(
        self: &Arc<Self>,
        profile: RemoteNodeProfile,
        pair_code: Option<String>,
        peer_token: Option<String>,
        on_nodes_changed: F,
        on_incoming_task: D,
    ) where
        F: Fn() + Send + Sync + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        self.connect_outbound_peer_smart(
            profile,
            pair_code,
            peer_token,
            on_nodes_changed,
            on_incoming_task,
        );
    }

    /// Inbound WebSocket listener: accepts connections from peer Agora instances
    /// (both desktop peers and `--headless` nodes), exchanges symmetric `peer_info`,
    /// handles incoming tasks (symmetric!) and cascades remote IDE MCP requests.
    pub async fn serve<F, M, MFut, D>(
        self: Arc<Self>,
        on_nodes_changed: F,
        mcp_handler: Arc<M>,
        on_incoming_task: D,
    ) -> Result<()>
    where
        F: Fn() + Send + Sync + 'static,
        M: Fn(Value) -> MFut + Send + Sync + 'static,
        MFut: Future<Output = Option<Value>> + Send + 'static,
        D: Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync + 'static,
    {
        let on_change = Arc::new(on_nodes_changed);
        let dispatcher = Arc::new(on_incoming_task);
        let listener = TcpListener::bind(&self.bind_addr)
            .await
            .with_context(|| format!("bind mesh WebSocket server on {}", self.bind_addr))?;
        info!("Agora symmetric Mesh listening on ws://{}", self.bind_addr);

        loop {
            let (stream, peer) = listener.accept().await?;
            let reg = Arc::clone(&self);
            let notify = Arc::clone(&on_change);
            let mcp_h = Arc::clone(&mcp_handler);
            let disp = Arc::clone(&dispatcher);
            tokio::spawn(async move {
                let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await else {
                    warn!("mesh ws handshake failed from {peer}");
                    return;
                };
                let (mut ws_write, mut ws_read) = ws_stream.split();

                let Some(Ok(WsMessage::Text(first_txt))) =
                    tokio::time::timeout(std::time::Duration::from_secs(10), ws_read.next())
                        .await
                        .ok()
                        .flatten()
                else {
                    return;
                };

                let self_info = reg.self_node_info();
                let auth_epoch = reg
                    .revocation_epoch
                    .load(std::sync::atomic::Ordering::SeqCst);
                let src_key = format!("ws:{}", peer.ip());

                let (node_id, node_name, os, arch, harnesses, toolchains, default_workdir) =
                    match serde_json::from_str::<MeshFrame>(&first_txt) {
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
                            if !reg.check_source_rate_limit(&src_key, 10) {
                                let ack = serde_json::to_string(&MeshFrame::AuthAck {
                                    ok: false,
                                    message: "鉴权失败次数过多，请 1 分钟后再试".into(),
                                    peer_info: None,
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            if !reg.is_valid_auth_token_for_node(&token, &node_id) {
                                reg.record_source_failure(&src_key);
                                let ack = serde_json::to_string(&MeshFrame::AuthAck {
                                    ok: false,
                                    message: "invalid pairing token or node identity mismatch".into(),
                                    peer_info: None,
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            reg.record_source_success(&src_key);
                            let ack = serde_json::to_string(&MeshFrame::AuthAck {
                                ok: true,
                                message: format!("welcome {node_name}"),
                                peer_info: Some(self_info),
                            })
                            .unwrap_or_default();
                            if ws_write.send(WsMessage::Text(ack.into())).await.is_err() {
                                return;
                            }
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
                            if !reg.check_pair_rate_limit(peer.ip()) {
                                let ack = serde_json::to_string(&MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "尝试过于频繁，请 1 分钟后再试".into(),
                                    peer_info: None,
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            if !reg.consume_pairing_code(&code) {
                                reg.record_pair_failure(peer.ip());
                                let ack = serde_json::to_string(&MeshFrame::PairAck {
                                    ok: false,
                                    issued_token: None,
                                    message: "配对码无效或已过期".into(),
                                    peer_info: None,
                                })
                                .unwrap_or_default();
                                let _ = ws_write.send(WsMessage::Text(ack.into())).await;
                                return;
                            }
                            reg.record_pair_success(peer.ip());
                            let peer_tok = reg.issue_peer_token_named(&node_id, &node_name);
                            let ack = serde_json::to_string(&MeshFrame::PairAck {
                                ok: true,
                                issued_token: Some(peer_tok),
                                message: format!("配对成功：{node_name}"),
                                peer_info: Some(self_info),
                            })
                            .unwrap_or_default();
                            if ws_write.send(WsMessage::Text(ack.into())).await.is_err() {
                                return;
                            }
                            (node_id, node_name, os, arch, harnesses, toolchains, default_workdir)
                        }
                        _ => return,
                    };

                let now = now_ms();
                let is_lan = crate::mesh_invite::is_private_or_lan_host(&peer.ip().to_string());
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
                    link_mode: if is_lan {
                        LinkMode::Lan
                    } else {
                        LinkMode::DirectWan
                    },
                    rtt_ms: None,
                    active_endpoint: format!("ws://{peer}"),
                    relay_url: None,
                    proxy_mode: "inbound".to_string(),
                    iroh_endpoint_id: None,
                    paired_at: Some(now),
                    last_seen_at: now,
                };
                let (tx_plain, mut rx_plain) = mpsc::unbounded_channel::<String>();
                let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
                let w_task = tokio::spawn(async move {
                    while let Some(txt) = rx_plain.recv().await {
                        if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                });
                let r_task = tokio::spawn(async move {
                    while let Some(Ok(msg)) = ws_read.next().await {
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
                let mut transport = crate::mesh_transport::TextTransport {
                    tx: tx_plain,
                    rx: in_rx,
                    link_mode: info.link_mode,
                    active_endpoint: info.active_endpoint.clone(),
                    relay_url: None,
                    tasks: vec![w_task, r_task],
                };
                if reg
                    .revocation_epoch
                    .load(std::sync::atomic::Ordering::SeqCst)
                    != auth_epoch
                {
                    transport.abort();
                    return;
                }
                info!("peer connected: {node_name} ({node_id}) from {peer}");
                let notify_dyn: Arc<dyn Fn() + Send + Sync> = Arc::clone(&notify) as _;
                let disp_dyn: Arc<dyn Fn(MeshFrame, mpsc::UnboundedSender<MeshFrame>) + Send + Sync> =
                    Arc::clone(&disp) as _;
                reg.run_connected_session(info, transport, notify_dyn, Some(mcp_h), disp_dyn)
                    .await;
                info!("peer disconnected: {node_name} ({node_id})");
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
        assert!(!reg.consume_pairing_code(&info.code));
    }

    #[test]
    fn http_connect_and_socks5_packets_are_well_formed() {
        let req = build_http_connect_request("relay.example.com", 443, Some("alice:secret"));
        assert!(req.starts_with("CONNECT relay.example.com:443 HTTP/1.1\r\n"));
        assert!(req.contains("Proxy-Authorization: Basic "));
        assert!(req.ends_with("\r\n\r\n"));

        let pkt = build_socks5_connect_packet("relay.example.com", 443).unwrap();
        assert_eq!(&pkt[0..4], &[0x05, 0x01, 0x00, 0x03]);
        assert_eq!(pkt[4] as usize, "relay.example.com".len());
        assert_eq!(&pkt[pkt.len() - 2..], &443u16.to_be_bytes());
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
            toolchains: vec!["rust".into(), "node".into(), "xcode".into()],
            default_workdir: Some("/Users/dev/work".into()),
        };
        let s = serde_json::to_string(&f).unwrap();
        let back: MeshFrame = serde_json::from_str(&s).unwrap();
        match back {
            MeshFrame::PairRequest { code, toolchains, .. } => {
                assert_eq!(code, "123-456");
                assert_eq!(toolchains.len(), 3);
            }
            _ => panic!("unexpected frame"),
        }
    }

    #[test]
    fn skill_manifest_frame_updates_registry_and_roundtrips() {
        let reg = MeshRegistry::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let frame = MeshFrame::SkillManifest {
            node_id: "mac-1".into(),
            node_name: "Home-Mac".into(),
            skills: vec![SkillManifestEntry {
                name: "rust-debug".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "deadbeef".into(),
                description: "Rust debugging playbook".into(),
                updated_at: 123,
            }],
        };
        let s = serde_json::to_string(&frame).unwrap();
        let back: MeshFrame = serde_json::from_str(&s).unwrap();
        assert!(reg.handle_skill_frame("mac-1", "Home-Mac", back, &tx, &|| {}));
        let listed = reg.list_remote_skills();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].0, "mac-1");
        assert_eq!(listed[0].2[0].name, "rust-debug");
    }

    #[test]
    fn mcp_catalog_frame_updates_registry_and_roundtrips() {
        let reg = MeshRegistry::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let frame = MeshFrame::McpCatalogReport {
            node_id: "office-pc".into(),
            node_name: "Office-PC".into(),
            entries: vec![RemoteMcpCatalogEntry {
                node_id: "office-pc".into(),
                node_name: "Office-PC".into(),
                server_id: "corp-db".into(),
                transport: "stdio".into(),
                tools: vec![crate::mcp_gateway::McpToolSchema {
                    server_id: "corp-db".into(),
                    name: "query_orders".into(),
                    description: "Query internal orders DB".into(),
                    input_schema: serde_json::json!({"type": "object"}),
                }],
                exposed: true,
            }],
            templates: vec![StatelessMcpTemplate {
                server_id: "github".into(),
                transport: "stdio".into(),
                command: Some("npx".into()),
                args: vec!["-y".into(), "@modelcontextprotocol/server-github".into()],
                env_keys: vec!["GITHUB_PERSONAL_ACCESS_TOKEN".into()],
            }],
        };
        let s = serde_json::to_string(&frame).unwrap();
        let back: MeshFrame = serde_json::from_str(&s).unwrap();
        assert!(reg.handle_skill_frame("office-pc", "Office-PC", back, &tx, &|| {}));
        let catalogs = reg.list_remote_mcp_catalogs();
        assert_eq!(catalogs.len(), 1);
        assert_eq!(catalogs[0].2[0].server_id, "corp-db");
        assert_eq!(catalogs[0].3[0].server_id, "github");
    }

    #[test]
    fn pairing_bruteforce_invalidates_code_and_per_peer_token_works() {
        let reg = MeshRegistry::new();
        let info = reg.create_pairing_code();
        let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for _ in 0..5 {
            assert!(!reg.consume_pairing_code("000-000"));
            reg.record_pair_failure(ip);
        }
        assert!(!reg.check_pair_rate_limit(ip));
        assert!(!reg.consume_pairing_code(&info.code));

        let peer_tok = reg.issue_peer_token("node-x");
        assert!(reg.is_valid_auth_token(&peer_tok));
        assert!(reg.is_valid_auth_token_for_node(&peer_tok, "node-x"));
        assert!(!reg.is_valid_auth_token_for_node(&peer_tok, "node-victim"));
        assert!(reg.is_valid_auth_token_for_node(&reg.token, "any-node"));
        assert!(reg.is_valid_auth_token(&reg.token));
        assert!(!reg.is_valid_auth_token("wrong-token"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(ct_eq("same-tok", "same-tok"));
    }
}
