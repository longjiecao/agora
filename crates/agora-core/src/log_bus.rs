//! Centralized observability bus for Agora:
//! - Thread-safe bounded ring buffer (1,000 entries)
//! - Unified secret redaction pipeline (API keys, Bearer tokens, pairing codes, KV secrets)
//! - Daily rotating JSONL disk persistence (`agora-YYYY-MM-DD.jsonl`, 10 MB cap, 7-day retention)
//! - Custom `tracing_subscriber::Layer` capturing `agora_*` backend events into `HubEvent::LogEntry`
//! - Redacted diagnostic bundle export for fast troubleshooting

use crate::hub::HubEvent;
use crate::models::{local_tz_offset_secs, new_id, now_ms};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context as LayerContext;
use tracing_subscriber::Layer;

pub const MAX_RING_ENTRIES: usize = 1000;
pub const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MB per daily file
pub const LOG_RETENTION_DAYS: i64 = 7;
const MAX_TITLE_CHARS: usize = 320;
const MAX_DETAIL_CHARS: usize = 8000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: String,
    pub ts: i64,
    /// `"debug" | "info" | "warn" | "error"`
    pub level: String,
    /// `"action" | "system" | "error" | "debug"`
    pub category: String,
    /// Module tag: `"UI" | "Hub" | "MCP" | "CLI" | "Git" | "Mesh" | "DB" | "Assets" | "System"`
    pub source: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// Convert UNIX days (since 1970-01-01) to Gregorian (year, month, day) via Howard Hinnant's algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

/// Convert Gregorian (year, month, day) to UNIX days (since 1970-01-01).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

/// Current local date string (`YYYY-MM-DD`, local-timezone aligned with `AgoraHub::today_str`)
/// and day number. Offset defaults to UTC+8 and is configurable via `AGORA_TZ_OFFSET_SECONDS`.
fn current_local_date_parts() -> (String, String, i64) {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + local_tz_offset_secs();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    let (y, m, d) = civil_from_days(days);
    (
        format!("{y:04}-{m:02}-{d:02}"),
        format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}"),
        days,
    )
}

fn parse_log_file_days(file_name: &str) -> Option<i64> {
    // Matches `agora-YYYY-MM-DD.jsonl` or `agora-YYYY-MM-DD.prev.jsonl` without slicing UTF-8 boundaries.
    let rest = file_name.strip_prefix("agora-")?;
    if !file_name.ends_with(".jsonl") {
        return None;
    }
    let bytes = rest.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let digit_indices = [0usize, 1, 2, 3, 5, 6, 8, 9];
    if !digit_indices.iter().all(|&idx| bytes[idx].is_ascii_digit()) {
        return None;
    }
    let date_part = std::str::from_utf8(&bytes[..10]).ok()?;
    let y: i64 = date_part[0..4].parse().ok()?;
    let m: u32 = date_part[5..7].parse().ok()?;
    let d: u32 = date_part[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    Some(days_from_civil(y, m, d))
}

fn clamp_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{collected}…[truncated]")
    } else {
        collected
    }
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'+' | b'/' | b'=')
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// Redact API keys, Bearer/Basic headers, pairing codes, and sensitive key=value / JSON fields.
pub fn redact_sensitive(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let s0 = redact_url_query_and_invites(input);
    let s1 = redact_prefixed_tokens(&s0);
    let s2 = redact_auth_schemes(&s1);
    let s3 = redact_cli_flags(&s2);
    redact_kv_secrets(&s3)
}

fn redact_url_query_and_invites(input: &str) -> String {
    let mut s = input.to_string();
    // Redact inline `agora://v1/<base64url>` invite payloads (contain pair codes & E2EE secrets)
    let mut cursor = 0;
    while let Some(rel) = s[cursor..].find("agora://v1/") {
        let start = cursor + rel + "agora://v1/".len();
        let rest = &s[start..];
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        if len >= 4 {
            s.replace_range(start..start + len, "***");
            cursor = start + 3;
        } else {
            cursor = start + len;
        }
    }
    // Redact embedded URL credentials (`scheme://user:pass@host`)
    let mut u_cur = 0;
    while let Some(rel) = s[u_cur..].find("://") {
        let cred_start = u_cur + rel + 3;
        let rest = &s[cred_start..];
        let seg_end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\'' | ')' | ']'))
            .unwrap_or(rest.len());
        let authority = &rest[..seg_end];
        if let Some(at_pos) = authority.rfind('@') {
            if authority[..at_pos].contains(':') {
                s.replace_range(cred_start..cred_start + at_pos, "***:***");
                u_cur = cred_start + 7;
                continue;
            }
        }
        u_cur = cred_start;
    }
    // Redact sensitive URL query params (?key=..., &token=..., &psk=..., etc.)
    const QKEYS: &[&str] = &["key=", "token=", "pair_code=", "psk=", "secret=", "auth_key="];
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'?' || bytes[i] == b'&' {
            let mut matched = false;
            for &qk in QKEYS {
                if bytes.len() - (i + 1) >= qk.len()
                    && bytes[i + 1..i + 1 + qk.len()].eq_ignore_ascii_case(qk.as_bytes())
                {
                    let val_start = i + 1 + qk.len();
                    let mut end = val_start;
                    while end < bytes.len()
                        && !bytes[end].is_ascii_whitespace()
                        && !matches!(bytes[end], b'&' | b'#' | b'"' | b'\'' | b')' | b']' | b',')
                    {
                        end += 1;
                    }
                    out.push_str(&s[i..val_start]);
                    out.push_str("***");
                    i = end;
                    matched = true;
                    break;
                }
            }
            if matched {
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &[
        "agora_peer_",
        "agora_",
        "sk-proj-",
        "sk-ant-",
        "github_pat_",
        "sk-",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "xoxb-",
        "xoxp-",
        "AIza",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched = false;
        let boundary_ok = i == 0 || !is_key_char(bytes[i - 1]);
        if boundary_ok {
            for &prefix in PREFIXES {
                if bytes[i..].starts_with(prefix.as_bytes()) {
                    let start_val = i + prefix.len();
                    let mut end = start_val;
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    if end - start_val >= 12 {
                        out.push_str(prefix);
                        out.push_str("***");
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_auth_schemes(input: &str) -> String {
    const SCHEMES: &[&str] = &["Bearer", "Basic"];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched = false;
        let boundary_ok = i == 0 || !bytes[i - 1].is_ascii_alphabetic();
        if boundary_ok {
            for &scheme in SCHEMES {
                if bytes.len() - i > scheme.len()
                    && bytes[i..i + scheme.len()].eq_ignore_ascii_case(scheme.as_bytes())
                    && matches!(bytes[i + scheme.len()], b' ' | b'\t')
                {
                    let mut val_start = i + scheme.len();
                    while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                        val_start += 1;
                    }
                    let mut end = val_start;
                    while end < bytes.len() && is_token_char(bytes[end]) {
                        end += 1;
                    }
                    if end - val_start >= 4 {
                        out.push_str(&input[i..val_start]);
                        out.push_str("***");
                        i = end;
                        matched = true;
                        break;
                    }
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn redact_cli_flags(input: &str) -> String {
    const FLAGS: &[&str] = &[
        "--pair-code",
        "--token",
        "--api-key",
        "--peer-token",
        "--invite",
        "--auth-key",
    ];
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        let mut matched = false;
        for &flag in FLAGS {
            if bytes.len() - i > flag.len()
                && bytes[i..i + flag.len()].eq_ignore_ascii_case(flag.as_bytes())
                && matches!(bytes[i + flag.len()], b' ' | b'\t' | b'=')
            {
                let mut val_start = i + flag.len();
                while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t' | b'=') {
                    val_start += 1;
                }
                let quote = if val_start < bytes.len() && matches!(bytes[val_start], b'"' | b'\'') {
                    let q = bytes[val_start];
                    val_start += 1;
                    Some(q)
                } else {
                    None
                };
                let mut end = val_start;
                while end < bytes.len() {
                    if let Some(q) = quote {
                        if bytes[end] == q {
                            break;
                        }
                    } else if bytes[end].is_ascii_whitespace()
                        || matches!(bytes[end], b'"' | b'\'' | b',' | b')' | b']')
                    {
                        break;
                    }
                    end += 1;
                }
                if end > val_start {
                    out.push_str(&input[i..val_start]);
                    out.push_str("***");
                    if let Some(q) = quote {
                        if end < bytes.len() && bytes[end] == q {
                            out.push(q as char);
                            i = end + 1;
                        } else {
                            i = end;
                        }
                    } else {
                        i = end;
                    }
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn is_sensitive_key(key_raw_lower: &str) -> bool {
    let key_norm = key_raw_lower.replace('-', "_");
    let key_lower = key_norm.as_str();
    matches!(
        key_lower,
        "token"
            | "peer_token"
            | "auth_token"
            | "access_token"
            | "refresh_token"
            | "pair_code"
            | "pairing_code"
            | "relay_auth_key"
            | "x_agora_relay_key"
            | "x_agora_channel_token"
            | "auth_key"
            | "relay_psk"
            | "relay_secret"
            | "api_key"
            | "apikey"
            | "x_api_key"
            | "openai_api_key"
            | "anthropic_api_key"
            | "deepseek_api_key"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "authorization"
            | "access_key"
            | "private_key"
    ) || key_lower.ends_with("_api_key")
        || key_lower.ends_with("_token")
        || key_lower.ends_with("_secret")
        || key_lower.ends_with("_password")
}

fn redact_kv_secrets(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        // Detect an identifier token potentially followed by optional quote (or escaped `\"`), `=` or `:`
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let key_start = i;
            let boundary_ok = key_start == 0 || !is_key_char(bytes[key_start - 1]);
            let mut key_end = key_start;
            while key_end < bytes.len() && is_key_char(bytes[key_end]) {
                key_end += 1;
            }
            if boundary_ok && key_end > key_start {
                let key_lower = input[key_start..key_end].to_ascii_lowercase();
                if is_sensitive_key(&key_lower) {
                    let mut p = key_end;
                    if p + 1 < bytes.len()
                        && bytes[p] == b'\\'
                        && matches!(bytes[p + 1], b'"' | b'\'')
                    {
                        p += 2;
                    } else if p < bytes.len() && matches!(bytes[p], b'"' | b'\'') {
                        p += 1;
                    }
                    while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                        p += 1;
                    }
                    if p < bytes.len() && (bytes[p] == b'=' || bytes[p] == b':') {
                        p += 1;
                        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                            p += 1;
                        }
                        let escaped_quote = p + 1 < bytes.len()
                            && bytes[p] == b'\\'
                            && matches!(bytes[p + 1], b'"' | b'\'');
                        if escaped_quote {
                            let quote = bytes[p + 1];
                            let val_start = p + 2;
                            let mut val_end = val_start;
                            while val_end < bytes.len() {
                                if val_end + 1 < bytes.len()
                                    && bytes[val_end] == b'\\'
                                    && bytes[val_end + 1] == quote
                                {
                                    break;
                                }
                                val_end += 1;
                            }
                            if val_end > val_start {
                                out.push_str(&input[key_start..val_start]);
                                out.push_str("***");
                                if val_end + 1 < bytes.len() {
                                    out.push('\\');
                                    out.push(quote as char);
                                    i = val_end + 2;
                                } else {
                                    i = val_end;
                                }
                                continue;
                            }
                        } else if p < bytes.len() && (bytes[p] == b'"' || bytes[p] == b'\'') {
                            let quote = bytes[p];
                            let val_start = p + 1;
                            let mut val_end = val_start;
                            while val_end < bytes.len() && bytes[val_end] != quote {
                                if bytes[val_end] == b'\\' && val_end + 1 < bytes.len() {
                                    val_end += 2;
                                } else {
                                    val_end += 1;
                                }
                            }
                            if val_end > val_start {
                                out.push_str(&input[key_start..val_start]);
                                out.push_str("***");
                                if val_end < bytes.len() {
                                    out.push(quote as char);
                                    i = val_end + 1;
                                } else {
                                    i = val_end;
                                }
                                continue;
                            }
                        } else {
                            let val_start = p;
                            let mut val_end = val_start;
                            while val_end < bytes.len()
                                && !bytes[val_end].is_ascii_whitespace()
                                && !matches!(
                                    bytes[val_end],
                                    b'&' | b',' | b';' | b')' | b']' | b'}' | b'"' | b'\''
                                )
                            {
                                val_end += 1;
                            }
                            if val_end > val_start {
                                let raw_val = &input[val_start..val_end];
                                // Don't clobber JSON literals or auth scheme keywords already redacted
                                if !matches!(raw_val, "null" | "true" | "false" | "None" | "***")
                                    && !raw_val.eq_ignore_ascii_case("bearer")
                                    && !raw_val.eq_ignore_ascii_case("basic")
                                {
                                    out.push_str(&input[key_start..val_start]);
                                    out.push_str("***");
                                    i = val_end;
                                    continue;
                                }
                            }
                        }
                    }
                }
            }
            out.push_str(&input[key_start..key_end]);
            i = key_end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_json_value(v: &serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::String(s) => serde_json::Value::String(redact_sensitive(s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(redact_json_value).collect())
        }
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, val) in map {
                if is_sensitive_key(&k.to_ascii_lowercase()) {
                    out.insert(k.clone(), serde_json::Value::String("***".into()));
                } else {
                    out.insert(k.clone(), redact_json_value(val));
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

struct DailyJsonlWriter {
    dir: PathBuf,
    max_file_bytes: u64,
    retention_days: i64,
    current_date: String,
    current_size: u64,
    file: Option<File>,
    rotate_backoff_until: Option<std::time::Instant>,
}

impl DailyJsonlWriter {
    fn new(dir: PathBuf, max_file_bytes: u64, retention_days: i64) -> Self {
        let _ = fs::create_dir_all(&dir);
        let (date, _, today_days) = current_local_date_parts();
        let mut w = Self {
            dir,
            max_file_bytes,
            retention_days,
            current_date: date,
            current_size: 0,
            file: None,
            rotate_backoff_until: None,
        };
        w.prune_old_files(today_days);
        w.open_current();
        w
    }

    fn current_path(&self) -> PathBuf {
        self.dir.join(format!("agora-{}.jsonl", self.current_date))
    }

    fn prev_path(&self) -> PathBuf {
        self.dir.join(format!("agora-{}.prev.jsonl", self.current_date))
    }

    fn open_current(&mut self) {
        let path = self.current_path();
        self.current_size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        self.file = OpenOptions::new().create(true).append(true).open(&path).ok();
    }

    fn prune_old_files(&self, today_days: i64) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if let Some(file_days) = parse_log_file_days(name_str) {
                if today_days - file_days >= self.retention_days {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    fn write_entry(&mut self, entry: &LogEntry) {
        let (today, _, today_days) = current_local_date_parts();
        if today != self.current_date {
            self.file = None;
            self.current_date = today;
            self.prune_old_files(today_days);
            self.open_current();
        }
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        let bytes_needed = line.len() as u64 + 1;
        if self.current_size + bytes_needed > self.max_file_bytes {
            let can_rotate = self
                .rotate_backoff_until
                .map(|t| std::time::Instant::now() >= t)
                .unwrap_or(true);
            if can_rotate {
                // Rotate current file -> .prev.jsonl (bounded disk cap per day)
                self.file = None;
                let cur = self.current_path();
                let prev = self.prev_path();
                let _ = fs::remove_file(&prev);
                match fs::rename(&cur, &prev) {
                    Ok(()) => {
                        self.rotate_backoff_until = None;
                        self.open_current();
                    }
                    Err(_) => {
                        // Windows file lock / AV scan: back off 60s instead of thrashing every write
                        self.rotate_backoff_until =
                            Some(std::time::Instant::now() + std::time::Duration::from_secs(60));
                        self.open_current();
                    }
                }
            }
        }
        if let Some(f) = self.file.as_mut() {
            if f.write_all(line.as_bytes()).is_ok() && f.write_all(b"\n").is_ok() {
                self.current_size += bytes_needed;
            }
        }
    }
}

pub struct LogBus {
    log_dir: PathBuf,
    ring_cap: usize,
    ring: Mutex<VecDeque<LogEntry>>,
    writer: Mutex<DailyJsonlWriter>,
    events_tx: Mutex<Option<broadcast::Sender<HubEvent>>>,
}

impl LogBus {
    pub fn new(log_dir: PathBuf) -> Arc<Self> {
        Self::with_limits(log_dir, MAX_RING_ENTRIES, MAX_LOG_FILE_BYTES, LOG_RETENTION_DAYS)
    }

    pub fn with_limits(
        log_dir: PathBuf,
        ring_cap: usize,
        max_file_bytes: u64,
        retention_days: i64,
    ) -> Arc<Self> {
        let writer = DailyJsonlWriter::new(log_dir.clone(), max_file_bytes, retention_days);
        let initial_ring = Self::load_today_tail(&writer.current_path(), ring_cap.min(200));
        Arc::new(Self {
            log_dir,
            ring_cap: ring_cap.max(16),
            ring: Mutex::new(initial_ring),
            writer: Mutex::new(writer),
            events_tx: Mutex::new(None),
        })
    }

    fn load_today_tail(path: &Path, max_items: usize) -> VecDeque<LogEntry> {
        let mut out = VecDeque::with_capacity(max_items);
        let Ok(file) = File::open(path) else {
            return out;
        };
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(entry) = serde_json::from_str::<LogEntry>(&line) {
                if out.len() >= max_items {
                    out.pop_front();
                }
                out.push_back(entry);
            }
        }
        out
    }

    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    pub fn attach_events(&self, tx: broadcast::Sender<HubEvent>) {
        if let Ok(mut guard) = self.events_tx.lock() {
            *guard = Some(tx);
        }
    }

    /// Record a log entry (redacted + bounded), persist to daily JSONL, and optionally broadcast to UI.
    pub fn record(&self, mut entry: LogEntry, emit: bool) -> LogEntry {
        if entry.id.trim().is_empty() {
            entry.id = new_id();
        }
        if entry.ts <= 0 {
            entry.ts = now_ms();
        }
        entry.title = clamp_chars(&redact_sensitive(&entry.title), MAX_TITLE_CHARS);
        entry.detail = entry
            .detail
            .as_deref()
            .map(redact_sensitive)
            .map(|d| clamp_chars(&d, MAX_DETAIL_CHARS))
            .filter(|d| !d.trim().is_empty());

        if let Ok(mut ring) = self.ring.lock() {
            while ring.len() >= self.ring_cap {
                ring.pop_front();
            }
            ring.push_back(entry.clone());
        }

        if let Ok(mut writer) = self.writer.lock() {
            writer.write_entry(&entry);
        }

        if emit {
            let tx = self.events_tx.lock().ok().and_then(|g| g.clone());
            if let Some(tx) = tx {
                let _ = tx.send(HubEvent::LogEntry {
                    entry: entry.clone(),
                });
            }
        }

        entry
    }

    pub fn list(&self, limit: usize) -> Vec<LogEntry> {
        let cap = limit.clamp(1, self.ring_cap);
        let Ok(ring) = self.ring.lock() else {
            return Vec::new();
        };
        let skip = ring.len().saturating_sub(cap);
        ring.iter().skip(skip).cloned().collect()
    }

    pub fn clear(&self) {
        if let Ok(mut ring) = self.ring.lock() {
            ring.clear();
        }
    }

    /// Write a redacted JSON diagnostic bundle into `log_dir` and return its file path.
    pub fn export_diagnostic_bundle(&self, meta: serde_json::Value) -> Result<PathBuf> {
        fs::create_dir_all(&self.log_dir).context("create log dir")?;
        let (_, stamp, _) = current_local_date_parts();
        let out_path = self
            .log_dir
            .join(format!("agora-diagnostic-{stamp}.json"));
        let recent_logs = self.list(500);
        let bundle = serde_json::json!({
            "exported_at_ms": now_ms(),
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "log_dir": self.log_dir.to_string_lossy(),
            "meta": redact_json_value(&meta),
            "log_count": recent_logs.len(),
            "recent_logs": recent_logs,
        });
        let pretty = serde_json::to_string_pretty(&bundle).context("serialize diagnostic bundle")?;
        fs::write(&out_path, pretty).context("write diagnostic bundle")?;
        Ok(out_path)
    }
}

/// Visitor extracting message and structured fields from a `tracing::Event`.
#[derive(Default)]
struct EventFieldVisitor {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for EventFieldVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let val = format!("{value:?}");
        let trimmed = val
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&val)
            .to_string();
        if field.name() == "message" {
            self.message = trimmed;
        } else {
            self.fields.push((field.name().to_string(), trimmed));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), value.to_string()));
        }
    }
}

fn source_from_target(target: &str) -> &'static str {
    if target.contains("::ipc") || target.contains("mcp_gateway") {
        "MCP"
    } else if target.contains("::runners") || target.contains("::runner") {
        "CLI"
    } else if target.contains("::worktree") {
        "Git"
    } else if target.contains("::mesh") {
        "Mesh"
    } else if target.contains("::db") {
        "DB"
    } else if target.contains("::assets") {
        "Assets"
    } else if target.contains("::hub") {
        "Hub"
    } else {
        "System"
    }
}

/// Custom `tracing_subscriber::Layer` forwarding `agora_*` events (and third-party WARN/ERROR)
/// into [`LogBus`] without ever re-entering `tracing`.
pub struct LogBusLayer {
    bus: Arc<LogBus>,
}

impl LogBusLayer {
    pub fn new(bus: Arc<LogBus>) -> Self {
        Self { bus }
    }
}

impl<S: Subscriber> Layer<S> for LogBusLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let meta = event.metadata();
        let level = *meta.level();
        if level == Level::TRACE {
            return;
        }
        let target = meta.target();
        let is_agora = target.starts_with("agora_core")
            || target.starts_with("agora_desktop")
            || target.starts_with("agora_node");
        if !is_agora && level > Level::WARN {
            return;
        }

        let mut visitor = EventFieldVisitor::default();
        event.record(&mut visitor);

        let title = if !visitor.message.is_empty() {
            visitor.message
        } else if !visitor.fields.is_empty() {
            visitor
                .fields
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            meta.name().to_string()
        };

        let detail = if visitor.fields.is_empty() {
            Some(format!("target={target}"))
        } else {
            let kv = visitor
                .fields
                .iter()
                .map(|(k, v)| format!("{k}: {v}"))
                .collect::<Vec<_>>()
                .join("\n");
            Some(format!("target={target}\n{kv}"))
        };

        let (level_str, category_str) = match level {
            Level::ERROR => ("error", "error"),
            Level::WARN => ("warn", "system"),
            Level::DEBUG => ("debug", "debug"),
            _ => ("info", "system"),
        };

        let entry = LogEntry {
            id: new_id(),
            ts: now_ms(),
            level: level_str.to_string(),
            category: category_str.to_string(),
            source: source_from_target(target).to_string(),
            title,
            detail,
            room_id: None,
            duration_ms: None,
        };
        let _ = self.bus.record(entry, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn redact_sensitive_masks_keys_bearers_kv_and_flags() {
        let raw = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.abc.def | \
                   OPENAI_API_KEY=sk-proj-1234567890abcdefXYZ | \
                   {\"peer_token\": \"secret_tok_999\", \"pair_code\": \"AB12CD\"} | \
                   agora-node --pair-code 9F8E7D --token my-node-tok | \
                   normal text: 120 tokens used";
        let clean = redact_sensitive(raw);
        assert!(clean.contains("Bearer ***"), "clean={clean}");
        assert!(clean.contains("OPENAI_API_KEY=***"), "clean={clean}");
        assert!(clean.contains("\"peer_token\": \"***\""), "clean={clean}");
        assert!(clean.contains("\"pair_code\": \"***\""), "clean={clean}");
        assert!(clean.contains("--pair-code ***"), "clean={clean}");
        assert!(clean.contains("--token ***"), "clean={clean}");
        assert!(
            clean.contains("normal text: 120 tokens used"),
            "prose must not be corrupted: {clean}"
        );
        assert!(!clean.contains("eyJhbGciOiJIUzI1NiJ9"));
        assert!(!clean.contains("1234567890abcdefXYZ"));
        assert!(!clean.contains("secret_tok_999"));
        assert!(!clean.contains("AB12CD"));
        assert!(!clean.contains("9F8E7D"));
    }

    #[test]
    fn ring_buffer_enforces_capacity_and_emits_event() {
        let dir = tempfile::tempdir().unwrap();
        let bus = LogBus::with_limits(dir.path().to_path_buf(), 20, MAX_LOG_FILE_BYTES, 7);
        let (tx, mut rx) = broadcast::channel(64);
        bus.attach_events(tx);

        for idx in 0..30 {
            bus.record(
                LogEntry {
                    id: String::new(),
                    ts: 0,
                    level: "info".into(),
                    category: "system".into(),
                    source: "Hub".into(),
                    title: format!("msg-{idx}"),
                    detail: None,
                    room_id: None,
                    duration_ms: None,
                },
                true,
            );
        }

        let entries = bus.list(100);
        assert_eq!(entries.len(), 20);
        assert_eq!(entries.first().unwrap().title, "msg-10");
        assert_eq!(entries.last().unwrap().title, "msg-29");

        // Verify broadcast received events
        let ev = rx.try_recv().unwrap();
        match ev {
            HubEvent::LogEntry { entry } => assert_eq!(entry.title, "msg-0"),
            other => panic!("expected LogEntry, got {other:?}"),
        }
    }

    #[test]
    fn daily_jsonl_writer_rotates_on_size_and_prunes_old_files() {
        let dir = tempfile::tempdir().unwrap();
        // Plant an old file (> 7 days ago) and a recent file (1 day ago)
        let (_, _, today_days) = current_local_date_parts();
        let (oy, om, od) = civil_from_days(today_days - 10);
        let old_path = dir.path().join(format!("agora-{oy:04}-{om:02}-{od:02}.jsonl"));
        fs::write(&old_path, "{}\n").unwrap();

        let (ry, rm, rd) = civil_from_days(today_days - 1);
        let recent_path = dir.path().join(format!("agora-{ry:04}-{rm:02}-{rd:02}.jsonl"));
        fs::write(&recent_path, "{}\n").unwrap();

        // Tiny 400-byte size limit to force rotation
        let bus = LogBus::with_limits(dir.path().to_path_buf(), 100, 400, 7);
        assert!(!old_path.exists(), "10-day-old log file should be pruned");
        assert!(recent_path.exists(), "1-day-old log file should remain");

        for i in 0..8 {
            bus.record(
                LogEntry {
                    id: String::new(),
                    ts: 0,
                    level: "info".into(),
                    category: "action".into(),
                    source: "UI".into(),
                    title: format!("action-{i}-padding-to-trigger-size-rotation"),
                    detail: Some("payload-0123456789-abcdef".into()),
                    room_id: None,
                    duration_ms: Some(12),
                },
                false,
            );
        }

        let (today_str, _, _) = current_local_date_parts();
        let cur = dir.path().join(format!("agora-{today_str}.jsonl"));
        let prev = dir.path().join(format!("agora-{today_str}.prev.jsonl"));
        assert!(cur.exists(), "current daily jsonl must exist");
        assert!(prev.exists(), "rotated .prev.jsonl must exist after exceeding 400 bytes");
    }

    #[test]
    fn export_diagnostic_bundle_redacts_meta_and_writes_json() {
        let dir = tempfile::tempdir().unwrap();
        let bus = LogBus::new(dir.path().to_path_buf());
        bus.record(
            LogEntry {
                id: String::new(),
                ts: 0,
                level: "error".into(),
                category: "error".into(),
                source: "CLI".into(),
                title: "failed with sk-ant-1234567890abcdef".into(),
                detail: None,
                room_id: Some("room-1".into()),
                duration_ms: Some(500),
            },
            false,
        );
        let bundle_path = bus
            .export_diagnostic_bundle(serde_json::json!({
                "mesh_token": "super-secret-mesh-token",
                "rooms_count": 2,
                "note": "Bearer raw-bearer-token-1234"
            }))
            .unwrap();
        let text = fs::read_to_string(&bundle_path).unwrap();
        assert!(!text.contains("super-secret-mesh-token"));
        assert!(!text.contains("1234567890abcdef"));
        assert!(!text.contains("raw-bearer-token-1234"));
        assert!(text.contains("\"rooms_count\": 2"));
    }

    #[test]
    fn tracing_layer_captures_and_classifies_agora_events() {
        let dir = tempfile::tempdir().unwrap();
        let bus = LogBus::new(dir.path().to_path_buf());
        let subscriber = tracing_subscriber::registry().with(LogBusLayer::new(Arc::clone(&bus)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "agora_core::hub", "hub ready");
            tracing::error!(target: "agora_core::worktree", "git merge failed");
        });
        let entries = bus.list(10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].source, "Hub");
        assert_eq!(entries[0].category, "system");
        assert_eq!(entries[0].title, "hub ready");
        assert_eq!(entries[1].source, "Git");
        assert_eq!(entries[1].category, "error");
        assert_eq!(entries[1].title, "git merge failed");
    }

    #[test]
    fn redact_handles_eq_flags_hyphens_escaped_json_and_utf8_filename() {
        assert_eq!(parse_log_file_days("agora-a测b测试.jsonl"), None);
        assert!(parse_log_file_days("agora-2026-12-19.jsonl").is_some());

        let r1 = redact_sensitive("--token=SECRET_TOK --pair-code=123456 --api-key=\"abc123\"");
        assert!(!r1.contains("SECRET_TOK"));
        assert!(!r1.contains("123456"));
        assert!(!r1.contains("abc123"));

        let r2 = redact_sensitive("x-api-key:\tMY_HYPHEN_KEY");
        assert!(!r2.contains("MY_HYPHEN_KEY"));

        let r3 = redact_sensitive(r#"{\"peer_token\": \"ESC_SECRET_99\"}"#);
        assert!(!r3.contains("ESC_SECRET_99"));

        let r4 = redact_sensitive("api_key=\"UNCLOSED_SECRET");
        assert!(!r4.contains("UNCLOSED_SECRET"));

        let r5 = redact_sensitive("Bearer  MULTI_SPACE_JWT");
        assert!(!r5.contains("MULTI_SPACE_JWT"));
    }
}
