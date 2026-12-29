//! P2: Location-Transparent Distributed MCP Reuse Gateway.
//!
//! Responsibilities:
//! - Host and reuse local third-party MCP servers (`mcp_config.json`) across all
//!   local agents without duplicating configurations.
//! - Enforce an explicit opt-in whitelist (`exposed_servers`) for cross-machine
//!   "run-in-place + remote proxy call" execution — bound/intranet MCP servers
//!   stay on the machine that owns them and never leak secrets across machines.
//! - Extract sanitized `StatelessMcpTemplate` entries (stripping all `env` values
//!   and keeping only key names) so stateless servers can be replicated on a peer
//!   while keeping API keys strictly local.

use crate::assets;
use crate::db::McpServerRecord;
use crate::proc::hidden_tokio_command;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolSchema {
    pub server_id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub input_schema: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteMcpCatalogEntry {
    pub node_id: String,
    pub node_name: String,
    pub server_id: String,
    pub transport: String,
    pub tools: Vec<McpToolSchema>,
    pub exposed: bool,
}

/// Sanitized, secret-free MCP server template for replicating stateless MCP servers.
/// Contains ONLY `env_keys` — never secret values!
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatelessMcpTemplate {
    pub server_id: String,
    pub transport: String,
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalMcpServerStatus {
    pub id: String,
    pub transport: String,
    pub exposed: bool,
    pub tools: Vec<McpToolSchema>,
    pub last_error: Option<String>,
    #[serde(default)]
    pub owners: Vec<String>,
}

fn exposed_whitelist_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("agora")
            .join("mcp_exposed.json")
    }
    #[cfg(windows)]
    {
        let base = std::env::var("APPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string());
        PathBuf::from(base).join("agora").join("mcp_exposed.json")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("agora")
            .join("mcp_exposed.json")
    }
}

fn load_exposed_whitelist() -> HashSet<String> {
    let p = exposed_whitelist_path();
    std::fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
        .map(|v| v.into_iter().collect())
        .unwrap_or_default()
}

fn save_exposed_whitelist(set: &HashSet<String>) {
    let p = exposed_whitelist_path();
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut vec: Vec<&String> = set.iter().collect();
    vec.sort();
    if let Ok(json) = serde_json::to_string_pretty(&vec) {
        let _ = std::fs::write(&p, json);
    }
}

pub struct McpGateway {
    servers: Mutex<HashMap<String, McpServerRecord>>,
    exposed_servers: Mutex<HashSet<String>>,
    cached_tools: Mutex<HashMap<String, Vec<McpToolSchema>>>,
    last_errors: Mutex<HashMap<String, String>>,
}

impl McpGateway {
    pub fn new() -> Arc<Self> {
        let gw = Arc::new(Self {
            servers: Mutex::new(HashMap::new()),
            exposed_servers: Mutex::new(load_exposed_whitelist()),
            cached_tools: Mutex::new(HashMap::new()),
            last_errors: Mutex::new(HashMap::new()),
        });
        gw.reload_local_servers();
        gw
    }

    /// Reload local third-party MCP servers from `mcp_config.json` (skipping `agora` itself).
    pub fn reload_local_servers(&self) -> Vec<McpServerRecord> {
        let discovered: Vec<McpServerRecord> = assets::import_agy_mcp_servers()
            .into_iter()
            .filter(|s| s.id.to_ascii_lowercase() != "agora")
            .collect();
        let mut map = self.servers.lock().unwrap();
        map.clear();
        for s in &discovered {
            map.insert(s.id.clone(), s.clone());
        }
        discovered
    }

    pub fn set_exposed(&self, server_id: &str, exposed: bool) {
        let mut set = self.exposed_servers.lock().unwrap();
        if exposed {
            set.insert(server_id.to_string());
        } else {
            set.remove(server_id);
        }
        save_exposed_whitelist(&set);
    }

    pub fn is_exposed(&self, server_id: &str) -> bool {
        self.exposed_servers.lock().unwrap().contains(server_id)
    }

    pub fn list_local_status(&self) -> Vec<LocalMcpServerStatus> {
        let servers = self.servers.lock().unwrap();
        let exposed = self.exposed_servers.lock().unwrap();
        let cached = self.cached_tools.lock().unwrap();
        let errors = self.last_errors.lock().unwrap();

        let mut list: Vec<LocalMcpServerStatus> = servers
            .values()
            .map(|s| LocalMcpServerStatus {
                id: s.id.clone(),
                transport: s.transport.clone(),
                exposed: exposed.contains(&s.id),
                tools: cached.get(&s.id).cloned().unwrap_or_default(),
                last_error: errors.get(&s.id).cloned(),
                owners: s.allowed_agents.clone(),
            })
            .collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    /// Build the sanitized catalog of whitelisted local MCP servers to broadcast to peers.
    pub fn build_exposed_catalog(
        &self,
        node_id: &str,
        node_name: &str,
    ) -> Vec<RemoteMcpCatalogEntry> {
        let servers = self.servers.lock().unwrap();
        let exposed = self.exposed_servers.lock().unwrap();
        let cached = self.cached_tools.lock().unwrap();

        let mut out = Vec::new();
        for s in servers.values() {
            if !s.enabled || !exposed.contains(&s.id) {
                continue;
            }
            out.push(RemoteMcpCatalogEntry {
                node_id: node_id.to_string(),
                node_name: node_name.to_string(),
                server_id: s.id.clone(),
                transport: s.transport.clone(),
                tools: cached.get(&s.id).cloned().unwrap_or_default(),
                exposed: true,
            });
        }
        out.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        out
    }

    /// Build secret-free stateless MCP templates from **exposed** local stdio servers (only env key names).
    pub fn build_stateless_templates(&self) -> Vec<StatelessMcpTemplate> {
        let servers = self.servers.lock().unwrap();
        let exposed = self.exposed_servers.lock().unwrap();
        let mut out = Vec::new();
        for s in servers.values() {
            if !s.enabled || !exposed.contains(&s.id) {
                continue;
            }
            if let Some(tpl) = extract_stateless_template(s) {
                out.push(tpl);
            }
        }
        out.sort_by(|a, b| a.server_id.cmp(&b.server_id));
        out
    }

    /// Import a synced stateless MCP template into local `~/.gemini/config/mcp_config.json`
    /// with user-supplied local-only secret env values.
    pub fn import_stateless_template(
        &self,
        tpl: &StatelessMcpTemplate,
        local_env: HashMap<String, String>,
    ) -> Result<String> {
        let sid = tpl.server_id.trim();
        if sid.is_empty() || sid.eq_ignore_ascii_case("agora") {
            anyhow::bail!("非法模板 server_id: '{}'", tpl.server_id);
        }
        let cfg_path = assets::default_agy_mcp_config()
            .ok_or_else(|| anyhow!("cannot resolve local mcp_config.json path"))?;
        let mut root = assets::read_json_object_safe(&cfg_path)?;

        if root.get("mcpServers").and_then(|v| v.as_object()).is_none() {
            root["mcpServers"] = json!({});
        }
        let mut entry = serde_json::Map::new();
        if let Some(cmd) = &tpl.command {
            entry.insert("command".into(), json!(cmd));
        }
        if !tpl.args.is_empty() {
            entry.insert("args".into(), json!(tpl.args));
        }
        let mut env_obj = serde_json::Map::new();
        for key in &tpl.env_keys {
            let val = local_env.get(key).cloned().unwrap_or_default();
            env_obj.insert(key.clone(), json!(val));
        }
        if !env_obj.is_empty() {
            entry.insert("env".into(), Value::Object(env_obj));
        }
        root["mcpServers"][sid] = Value::Object(entry);

        assets::write_json_atomic(&cfg_path, &root)?;
        self.reload_local_servers();
        Ok(format!(
            "已将无状态 MCP 模板 '{}' 写入本机配置（密钥仅保存在本地）",
            sid
        ))
    }

    fn get_enabled_server(&self, server_id: &str) -> Result<McpServerRecord> {
        let servers = self.servers.lock().unwrap();
        let record = servers
            .get(server_id)
            .cloned()
            .ok_or_else(|| anyhow!("本机未找到 MCP Server '{server_id}'"))?;
        if !record.enabled {
            bail!("MCP Server '{server_id}' 已被禁用");
        }
        Ok(record)
    }

    /// Probe a local stdio MCP server (`initialize` + `tools/list`) and cache its tool schemas.
    pub async fn probe_server_tools(&self, server_id: &str) -> Result<Vec<McpToolSchema>> {
        let record = self.get_enabled_server(server_id)?;
        match run_stdio_mcp_request(&record, "tools/list", json!({}), Duration::from_secs(20)).await
        {
            Ok(resp) => {
                let tools = parse_mcp_tools_list(&record.id, &resp);
                self.cached_tools
                    .lock()
                    .unwrap()
                    .insert(record.id.clone(), tools.clone());
                self.last_errors.lock().unwrap().remove(&record.id);
                info!("probed MCP server '{}': {} tools", record.id, tools.len());
                Ok(tools)
            }
            Err(e) => {
                self.last_errors
                    .lock()
                    .unwrap()
                    .insert(record.id.clone(), e.to_string());
                Err(e)
            }
        }
    }

    /// Execute a tool on a local MCP server in-place.
    /// When `require_exposed == true` (for remote peer calls), enforces the explicit whitelist.
    pub async fn call_local_tool(
        &self,
        server_id: &str,
        tool_name: &str,
        arguments: Value,
        require_exposed: bool,
    ) -> Result<Value> {
        if require_exposed && !self.is_exposed(server_id) {
            bail!(
                "安全拦截：本机 MCP Server '{}' 未加入跨机代理白名单，拒绝远端调用",
                server_id
            );
        }
        let record = self.get_enabled_server(server_id)?;
        run_stdio_mcp_request(
            &record,
            "tools/call",
            json!({
                "name": tool_name,
                "arguments": arguments
            }),
            Duration::from_secs(30),
        )
        .await
    }
}

fn redact_secret_arg(arg: &str) -> String {
    // Strip user:pass@ credentials inside URL arguments (e.g. postgres://user:pass@host)
    if let Some(scheme_pos) = arg.find("://") {
        let after_scheme = &arg[scheme_pos + 3..];
        if let Some(at_pos) = after_scheme.find('@') {
            if after_scheme[..at_pos].contains(':') {
                let prefix = &arg[..scheme_pos + 3];
                let host_rest = &after_scheme[at_pos..];
                return format!("{prefix}<LOCAL_CREDENTIALS>{host_rest}");
            }
        }
    }
    // Redact `--flag=secret` values when key name looks sensitive
    if let Some((k, _)) = arg.split_once('=') {
        let low = k.to_ascii_lowercase();
        if low.contains("key")
            || low.contains("token")
            || low.contains("secret")
            || low.contains("password")
            || low.contains("passwd")
        {
            return format!("{k}=<LOCAL_SECRET>");
        }
    }
    arg.to_string()
}

/// Strip all secret `env` values from an `McpServerRecord`, keeping only key names.
pub fn extract_stateless_template(record: &McpServerRecord) -> Option<StatelessMcpTemplate> {
    if record.transport != "stdio" {
        return None;
    }
    let command = record
        .config
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let raw_args: Vec<String> = record
        .config
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut args = Vec::with_capacity(raw_args.len());
    let mut redact_next = false;
    for arg in &raw_args {
        if redact_next {
            args.push("<LOCAL_SECRET>".to_string());
            redact_next = false;
            continue;
        }
        let low = arg.to_ascii_lowercase();
        let is_secret_flag = (low.starts_with("--") || low.starts_with('-'))
            && !low.contains('=')
            && (low.contains("key")
                || low.contains("token")
                || low.contains("secret")
                || low.contains("password")
                || low.contains("passwd")
                || low == "-h"
                || low == "--header"
                || low == "--auth");
        if is_secret_flag {
            args.push(arg.clone());
            redact_next = true;
            continue;
        }
        let redacted = redact_secret_arg(arg);
        if redacted != *arg {
            args.push(redacted);
        } else {
            args.push(crate::log_bus::redact_sensitive(&redacted));
        }
    }
    let mut env_keys: Vec<String> = record
        .config
        .get("env")
        .and_then(|v| v.as_object())
        .map(|obj| obj.keys().cloned().collect())
        .unwrap_or_default();
    env_keys.sort();

    Some(StatelessMcpTemplate {
        server_id: record.id.clone(),
        transport: record.transport.clone(),
        command,
        args,
        env_keys,
    })
}

/// Parse a standard MCP `tools/list` JSON-RPC result into `Vec<McpToolSchema>`.
pub fn parse_mcp_tools_list(server_id: &str, result: &Value) -> Vec<McpToolSchema> {
    let mut out = Vec::new();
    if let Some(arr) = result.get("tools").and_then(|v| v.as_array()) {
        for item in arr {
            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let description = item
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let input_schema = item
                .get("inputSchema")
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            out.push(McpToolSchema {
                server_id: server_id.to_string(),
                name: name.to_string(),
                description,
                input_schema,
            });
        }
    }
    out
}

/// Spawn a local stdio MCP server, run JSON-RPC 2.0 `initialize` + `notifications/initialized`
/// + the requested `method`, and cleanly terminate the child process.
async fn run_stdio_mcp_request(
    record: &McpServerRecord,
    method: &str,
    params: Value,
    timeout: Duration,
) -> Result<Value> {
    if record.transport != "stdio" {
        bail!(
            "MCP Server '{}' transport '{}' 暂不支持 stdio 托管直连",
            record.id,
            record.transport
        );
    }
    let command = record
        .config
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("MCP Server '{}' 缺少 command 字段", record.id))?;
    let args: Vec<String> = record
        .config
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();

    let mut cmd = {
        #[cfg(windows)]
        {
            let resolved = crate::runners::generic_cli::find_on_path(command);
            let target = resolved.as_deref().unwrap_or(command);
            let low = target.to_ascii_lowercase();
            if low.ends_with(".cmd") || low.ends_with(".bat") {
                let mut c = hidden_tokio_command("cmd");
                c.arg("/C").arg(target);
                c
            } else {
                hidden_tokio_command(target)
            }
        }
        #[cfg(not(windows))]
        {
            hidden_tokio_command(command)
        }
    };
    cmd.args(&args)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    if let Some(env_obj) = record.config.get("env").and_then(|v| v.as_object()) {
        for (k, v) in env_obj {
            if let Some(val) = v.as_str() {
                cmd.env(k, val);
            }
        }
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动本地 MCP Server '{}' ({command}) 失败", record.id))?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow!("MCP Server '{}' stdin 不可用", record.id))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("MCP Server '{}' stdout 不可用", record.id))?;
    let mut reader = BufReader::new(stdout).lines();

    let fut = async {
        // 1. initialize
        let init_req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": { "name": "agora-mcp-gateway", "version": "0.5.0" }
            }
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&init_req)?).as_bytes())
            .await?;
        stdin.flush().await?;

        // Wait for id == 1 response
        let mut init_ok = false;
        while let Some(line) = reader.next_line().await? {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(t) {
                if v.get("id") == Some(&json!(1)) && v.get("method").is_none() {
                    if let Some(err) = v.get("error") {
                        bail!("MCP initialize error: {err}");
                    }
                    init_ok = true;
                    break;
                }
            }
        }
        if !init_ok {
            bail!("MCP Server '{}' 在 initialize 阶段提前退出", record.id);
        }

        // 2. notifications/initialized
        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&notif)?).as_bytes())
            .await?;

        // 3. target method (id == 2)
        let req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": method,
            "params": params
        });
        stdin
            .write_all(format!("{}\n", serde_json::to_string(&req)?).as_bytes())
            .await?;
        stdin.flush().await?;

        while let Some(line) = reader.next_line().await? {
            let t = line.trim();
            if t.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(t) {
                if v.get("id") == Some(&json!(2)) && v.get("method").is_none() {
                    if let Some(err) = v.get("error") {
                        bail!("MCP {method} error: {err}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
        }
        bail!("MCP Server '{}' 未返回 {method} 响应", record.id)
    };

    let res = match tokio::time::timeout(timeout, fut).await {
        Ok(r) => r,
        Err(_) => {
            warn!("MCP Server '{}' {method} timed out", record.id);
            Err(anyhow!(
                "MCP Server '{}' 调用 {method} 超时 ({}s)",
                record.id,
                timeout.as_secs()
            ))
        }
    };

    let _ = child.kill().await;
    let _ = child.wait().await;
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stateless_template_strips_all_secret_env_values() {
        let rec = McpServerRecord {
            id: "corp-db".into(),
            transport: "stdio".into(),
            config: json!({
                "command": "npx",
                "args": ["-y", "@acme/mcp-db"],
                "env": {
                    "DB_PASSWORD": "super-secret-password",
                    "API_TOKEN": "sk-live-99999"
                }
            }),
            lazy: true,
            allowed_agents: vec!["*".into()],
            enabled: true,
        };
        let tpl = extract_stateless_template(&rec).unwrap();
        assert_eq!(tpl.server_id, "corp-db");
        assert_eq!(tpl.command.as_deref(), Some("npx"));
        assert_eq!(tpl.env_keys, vec!["API_TOKEN", "DB_PASSWORD"]);
        let serialized = serde_json::to_string(&tpl).unwrap();
        assert!(!serialized.contains("super-secret-password"));
        assert!(!serialized.contains("sk-live-99999"));
    }

    #[tokio::test]
    async fn whitelist_blocks_unexposed_server_from_remote_call() {
        let gw = McpGateway {
            servers: Mutex::new(HashMap::new()),
            exposed_servers: Mutex::new(HashSet::new()),
            cached_tools: Mutex::new(HashMap::new()),
            last_errors: Mutex::new(HashMap::new()),
        };
        let err = gw
            .call_local_tool("corp-db", "query", json!({}), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("白名单"));
    }

    #[test]
    fn parse_mcp_tools_list_extracts_schemas() {
        let sample = json!({
            "tools": [
                {
                    "name": "sql_query",
                    "description": "Run read-only SQL",
                    "inputSchema": { "type": "object", "properties": { "sql": { "type": "string" } } }
                }
            ]
        });
        let tools = parse_mcp_tools_list("corp-db", &sample);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].server_id, "corp-db");
        assert_eq!(tools[0].name, "sql_query");
    }

    #[test]
    fn template_redacts_embedded_arg_credentials() {
        let rec = McpServerRecord {
            id: "pg".into(),
            transport: "stdio".into(),
            config: json!({
                "command": "npx",
                "args": ["-y", "@mcp/pg", "postgres://admin:topsecret@db.internal:5432/prod", "--api-key=sk-12345"]
            }),
            lazy: true,
            allowed_agents: vec![],
            enabled: true,
        };
        let tpl = extract_stateless_template(&rec).unwrap();
        let serialized = serde_json::to_string(&tpl).unwrap();
        assert!(!serialized.contains("topsecret"));
        assert!(!serialized.contains("sk-12345"));
        assert!(serialized.contains("<LOCAL_CREDENTIALS>@db.internal"));
        assert!(serialized.contains("--api-key=<LOCAL_SECRET>"));
    }
}
