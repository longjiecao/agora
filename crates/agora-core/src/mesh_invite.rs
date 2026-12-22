//! Compact `agora://v1/` Invite Code codec & LAN interface discovery.

use crate::models::now_ms;
use anyhow::{anyhow, bail, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr};
use url::{Host, Url};

pub const INVITE_PREFIX: &str = "agora://v1/";
pub const MAX_INVITE_RAW_LEN: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InviteIrohInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InviteRelayInfo {
    pub url: String,
    /// Opaque SHA-256 derived channel identifier (never raw token/pair code).
    pub channel: String,
    /// High-entropy 256-bit secret used to authenticate E2EE DH against relay MITM.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InvitePayload {
    pub v: u8,
    /// Canonical persistent host `node_id` (prevents `home-pc` vs `home-pc-windows` mismatch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lan: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<InviteRelayInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iroh: Option<InviteIrohInfo>,
    /// 6-digit one-time pairing code (normalized without hyphen).
    pub code: String,
    /// Unix ms expiry timestamp (must be > 0).
    pub exp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InviteBundle {
    pub invite_code: String,
    pub pair_code: String,
    pub expires_at: i64,
    pub attempts_left: u32,
    pub lan_addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub iroh_endpoint_id: Option<String>,
    pub mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedInvitePreview {
    pub valid: bool,
    pub expired: bool,
    pub node_id: Option<String>,
    pub node_name: String,
    pub lan_addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub relay_channel: Option<String>,
    pub iroh_endpoint_id: Option<String>,
    pub iroh_relay: Option<String>,
    pub iroh_addrs: Vec<String>,
    pub pair_code: String,
    pub expires_at: i64,
    pub error: Option<String>,
}

impl InvitePayload {
    pub fn encode(&self) -> Result<String> {
        let json = serde_json::to_vec(self)?;
        let out = format!("{INVITE_PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
        if out.len() > MAX_INVITE_RAW_LEN {
            bail!("邀请口令超出长度上限");
        }
        Ok(out)
    }

    pub fn decode(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.len() > MAX_INVITE_RAW_LEN {
            bail!("口令长度超过安全上限（16KB）");
        }
        let b64 = trimmed
            .strip_prefix(INVITE_PREFIX)
            .ok_or_else(|| anyhow!("口令格式无效，应以 {INVITE_PREFIX} 开头"))?;
        let bytes = URL_SAFE_NO_PAD
            .decode(b64.trim())
            .map_err(|e| anyhow!("口令 Base64 解析失败: {e}"))?;
        let payload: InvitePayload =
            serde_json::from_slice(&bytes).map_err(|e| anyhow!("口令 JSON 解析失败: {e}"))?;
        if payload.v != 1 {
            bail!("不支持的口令版本: v{}", payload.v);
        }
        if payload.name.trim().is_empty() || payload.name.len() > 128 {
            bail!("口令节点名无效");
        }
        if payload.code.trim().is_empty() || payload.code.len() > 32 {
            bail!("口令缺少有效配对码");
        }
        if payload.exp <= 0 {
            bail!("口令缺少有效过期时间");
        }
        if payload.lan.len() > 16 {
            bail!("口令候选地址数量超限");
        }
        if let Some(ref r) = payload.relay {
            validate_relay_url(&r.url)?;
            if r.channel.len() < 16 || r.channel.len() > 128 {
                bail!("口令中继通道 ID 无效");
            }
        }
        if payload.lan.is_empty() && payload.relay.is_none() && payload.iroh.is_none() {
            bail!("口令不包含任何可用连接地址");
        }
        Ok(payload)
    }

    pub fn is_expired(&self) -> bool {
        self.exp <= 0 || now_ms() > self.exp
    }
}

pub fn preview_invite(raw: &str) -> ParsedInvitePreview {
    match InvitePayload::decode(raw) {
        Ok(p) => {
            let expired = p.is_expired();
            ParsedInvitePreview {
                valid: !expired,
                expired,
                node_id: p.node_id,
                node_name: p.name,
                lan_addrs: p.lan,
                relay_url: p.relay.as_ref().map(|r| r.url.clone()),
                relay_channel: p.relay.as_ref().map(|r| r.channel.clone()),
                iroh_endpoint_id: p.iroh.as_ref().map(|i| i.id.clone()),
                iroh_relay: p.iroh.as_ref().and_then(|i| i.relay.clone()),
                iroh_addrs: p.iroh.as_ref().map(|i| i.addrs.clone()).unwrap_or_default(),
                pair_code: p.code,
                expires_at: p.exp,
                error: if expired {
                    Some("该邀请口令已过期，请让对方重新生成".to_string())
                } else {
                    None
                },
            }
        }
        Err(e) => ParsedInvitePreview {
            valid: false,
            expired: false,
            node_id: None,
            node_name: String::new(),
            lan_addrs: Vec::new(),
            relay_url: None,
            relay_channel: None,
            iroh_endpoint_id: None,
            iroh_relay: None,
            iroh_addrs: Vec::new(),
            pair_code: String::new(),
            expires_at: 0,
            error: Some(e.to_string()),
        },
    }
}

/// Strip query string & userinfo from a URL before logging or returning error strings.
pub fn redact_url_for_log(raw: &str) -> String {
    if let Ok(mut u) = Url::parse(raw.trim()) {
        let _ = u.set_username("");
        let _ = u.set_password(None);
        u.set_query(None);
        u.set_fragment(None);
        u.to_string()
    } else {
        raw.split(['?', '#']).next().unwrap_or("").to_string()
    }
}

/// Returns true for RFC1918 private IPv4 / loopback / Tailscale CGNAT addresses.
pub fn is_private_or_lan_host(host: &str) -> bool {
    let clean = host.trim().trim_matches(['[', ']']);
    if clean.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if clean.len() > 6 && clean.to_ascii_lowercase().ends_with(".local") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || (v6.segments()[0] & 0xfe00) == 0xfc00
                    || (v6.segments()[0] & 0xffc0) == 0xfe80
            }
        };
    }
    false
}

/// Strict URL parser check: returns `true` when `url` is plaintext `ws://` targeting a non-LAN host.
pub fn is_insecure_public_ws(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return trimmed.to_ascii_lowercase().starts_with("ws://");
    };
    if !parsed.scheme().eq_ignore_ascii_case("ws") {
        return false;
    }
    match parsed.host() {
        Some(Host::Ipv4(v4)) => !is_private_or_lan_host(&v4.to_string()),
        Some(Host::Ipv6(v6)) => !is_private_or_lan_host(&v6.to_string()),
        Some(Host::Domain(d)) => !is_private_or_lan_host(d),
        None => true,
    }
}

/// Strictly validate custom relay server base URL using `url::Url`.
/// Allows `https://` / `wss://` everywhere; allows `http://` / `ws://` ONLY on exact loopback hosts.
pub fn validate_relay_url(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("中继地址不能为空");
    }
    let mut parsed = Url::parse(trimmed).map_err(|e| anyhow!("中继 URL 格式无效: {e}"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("中继地址不允许包含用户名或密码");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("中继基础地址不允许包含查询参数或 # 片段");
    }
    let host = parsed.host().ok_or_else(|| anyhow!("中继地址缺少主机名"))?;
    let is_exact_loopback = match host {
        Host::Ipv4(v4) => v4.is_loopback(),
        Host::Ipv6(v6) => v6.is_loopback(),
        Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
    };

    let scheme = parsed.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "https" | "wss" => {
            let _ = parsed.set_scheme("https");
        }
        "http" | "ws" if is_exact_loopback => {
            let _ = parsed.set_scheme("http");
        }
        _ => {
            bail!("自定义中继地址必须使用 https://（仅本机测试允许 http://127.0.0.1 / [::1] / localhost）");
        }
    }

    Ok(parsed.to_string().trim_end_matches('/').to_string())
}

fn is_virtual_nic_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.contains("wsl")
        || l.contains("hyper-v")
        || l.contains("vethernet")
        || l.contains("docker")
        || l.starts_with("br-")
        || l.contains("vbox")
        || l.contains("vmware")
        || l.contains("virtual")
        || l.contains("teredo")
}

/// Enumerate private LAN / Tailscale IPv4 `ws://ip:port` candidates only (never leaks public IPs).
pub fn detect_lan_ws_endpoints(port: u16) -> Vec<String> {
    let mut ranked: Vec<(u8, String)> = Vec::new();
    if let Ok(ifaces) = local_ip_address::list_afinet_netifas() {
        for (name, ip) in ifaces {
            let IpAddr::V4(v4) = ip else { continue };
            let is_tailscale = v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]);
            let is_rfc1918 = v4.is_private();
            if (!is_rfc1918 && !is_tailscale)
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
            {
                continue;
            }
            let virtual_nic = is_virtual_nic_name(&name);
            let priority = match (virtual_nic, is_rfc1918, is_tailscale) {
                (false, true, _) => 0,
                (_, false, true) => 1,
                (true, true, _) => 2,
                _ => 3,
            };
            let url = format!("ws://{v4}:{port}");
            if !ranked.iter().any(|(_, u)| u == &url) {
                ranked.push((priority, url));
            }
        }
    }
    if ranked.is_empty() {
        if let Ok(IpAddr::V4(v4)) = local_ip_address::local_ip() {
            if v4.is_private() && v4 != Ipv4Addr::LOCALHOST && !v4.is_link_local() {
                ranked.push((0, format!("ws://{v4}:{port}")));
            }
        }
    }
    ranked.sort_by_key(|(p, _)| *p);
    ranked.into_iter().map(|(_, u)| u).take(4).collect()
}

pub fn extract_port_from_bind(bind_addr: &str) -> u16 {
    bind_addr
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok())
        .unwrap_or(19420)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invite_roundtrip_and_expiry_detection() {
        let p = InvitePayload {
            v: 1,
            node_id: Some("home-pc-a1b2c3d4".into()),
            name: "home-pc".into(),
            lan: vec!["ws://192.168.1.23:19420".into()],
            relay: Some(InviteRelayInfo {
                url: "https://relay.example.com".into(),
                channel: "0123456789abcdef".into(),
                secret: Some("fedcba9876543210".into()),
            }),
            iroh: Some(InviteIrohInfo {
                id: "9f1c82a4".into(),
                relay: Some("https://sgp1.relay.iroh.link-n-0.com/".into()),
                addrs: vec![],
            }),
            code: "482901".into(),
            exp: now_ms() + 60_000,
        };
        let encoded = p.encode().unwrap();
        assert!(encoded.starts_with(INVITE_PREFIX));
        let decoded = InvitePayload::decode(&encoded).unwrap();
        assert_eq!(decoded, p);
        assert!(preview_invite(&encoded).valid);

        let mut expired = p.clone();
        expired.exp = now_ms() - 1000;
        let preview = preview_invite(&expired.encode().unwrap());
        assert!(!preview.valid);
        assert!(preview.expired);

        let mut zero_exp = p;
        zero_exp.exp = 0;
        assert!(!preview_invite(&zero_exp.encode().unwrap()).valid);
    }

    #[test]
    fn blocks_url_parsing_and_prefix_bypasses() {
        assert!(!preview_invite("hello world").valid);
        assert!(is_insecure_public_ws("ws://123.45.67.89:19420"));
        assert!(is_insecure_public_ws("ws://evil.com?a=@localhost"));
        assert!(is_insecure_public_ws("ws://evil.com#x@127.0.0.1"));
        assert!(!is_insecure_public_ws("ws://192.168.1.10:19420"));
        assert!(!is_insecure_public_ws("ws://100.64.0.5:19420"));
        assert!(!is_insecure_public_ws("wss://relay.example.com/ws"));

        assert!(validate_relay_url("http://relay.example.com").is_err());
        assert!(validate_relay_url("http://127.0.0.1.evil.com").is_err());
        assert!(validate_relay_url("http://localhost@evil.com").is_err());
        assert!(validate_relay_url("http://[::1]@evil.com").is_err());
        assert!(validate_relay_url("https://relay.example.com?foo=bar").is_err());
        assert_eq!(
            validate_relay_url("WSS://relay.example.com/").unwrap(),
            "https://relay.example.com"
        );
        assert_eq!(
            validate_relay_url("http://127.0.0.1:19421/").unwrap(),
            "http://127.0.0.1:19421"
        );
    }
}
