//! Zero-duplication Skill & MCP asset discovery and syncing.
//!
//! Scans Antigravity (`~/.gemini/config/skills`, `~/.gemini/config/mcp_config.json`)
//! and Hermes (`G:/Hermes/skills`) so Agora can display, unify, and distill skills
//! without duplicate installation.

use crate::db::{McpServerRecord, SkillRecord};
use crate::models::now_ms;
use crate::proc::hidden_command;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillManifestEntry {
    pub name: String,
    pub scope: String,
    #[serde(default)]
    pub node_scope: Option<String>,
    pub content_hash: String,
    pub description: String,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillDiffItem {
    pub name: String,
    pub remote_node_id: String,
    pub remote_node_name: String,
    /// "synced" | "remote_only" | "local_only" | "conflict" | "node_exclusive"
    pub status: String,
    pub local_hash: Option<String>,
    pub remote_hash: Option<String>,
    pub local_node_scope: Option<String>,
    pub remote_node_scope: Option<String>,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillCompareResult {
    pub name: String,
    pub remote_node_id: String,
    pub remote_node_name: String,
    pub local_content: String,
    pub remote_content: String,
    pub unified_diff: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetectedGuiIde {
    pub id: String,
    pub display_name: String,
    pub config_path: String,
    pub detected: bool,
    pub already_injected: bool,
}

pub fn default_agy_skills_dir() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|h| PathBuf::from(h).join(".gemini").join("config").join("skills"))
}

pub fn default_agy_mcp_config() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(|h| {
            PathBuf::from(h)
                .join(".gemini")
                .join("config")
                .join("mcp_config.json")
        })
}

pub fn default_hermes_skills_dir() -> PathBuf {
    std::env::var("HERMES_SKILLS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"G:\Hermes\skills"))
}

pub fn default_shared_skills_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("agora")
            .join("shared-skills")
    }
    #[cfg(windows)]
    {
        let base = std::env::var("APPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_else(|_| ".".to_string());
        PathBuf::from(base).join("agora").join("shared-skills")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("agora")
            .join("shared-skills")
    }
}

/// Extract `name` and `description` from a `SKILL.md` YAML frontmatter block.
fn parse_skill_frontmatter(path: &Path) -> (Option<String>, String) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return (None, String::new());
    };
    let mut name = None;
    let mut desc = String::new();
    let mut lines = content.lines();
    if lines.next().map(|l| l.trim()) == Some("---") {
        for line in lines {
            let t = line.trim();
            if t == "---" {
                break;
            }
            if let Some(rest) = t.strip_prefix("name:") {
                name = Some(rest.trim().trim_matches(['"', '\'']).to_string());
            } else if let Some(rest) = t.strip_prefix("description:") {
                let d = rest.trim().trim_matches(['"', '\'', '>', '-']).trim();
                if !d.is_empty() {
                    desc = d.to_string();
                }
            }
        }
    }
    (name, desc)
}

fn scan_skill_dir(root: &Path, scope: &str, max_depth: usize, out: &mut Vec<SkillRecord>) {
    if !root.is_dir() {
        return;
    }
    fn walk(dir: &Path, depth: usize, max_depth: usize, scope: &str, out: &mut Vec<SkillRecord>) {
        if depth > max_depth {
            return;
        }
        let skill_md = dir.join("SKILL.md");
        if skill_md.is_file() {
            let (fm_name, desc) = parse_skill_frontmatter(&skill_md);
            let name = fm_name.unwrap_or_else(|| {
                dir.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("unnamed")
                    .to_string()
            });
            out.push(SkillRecord {
                name,
                scope: scope.to_string(),
                canonical_path: dir.to_string_lossy().to_string(),
                description: desc,
                updated_at: now_ms(),
            });
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let fname = entry.file_name();
            let s = fname.to_string_lossy();
            if s.starts_with('.') {
                continue;
            }
            if p.is_dir() {
                walk(&p, depth + 1, max_depth, scope, out);
            }
        }
    }
    walk(root, 0, max_depth, scope, out);
}

/// Discover skills across Shared, Antigravity, and Hermes directories.
pub fn discover_local_skills() -> Vec<SkillRecord> {
    let mut all = Vec::new();
    let shared = default_shared_skills_dir();
    scan_skill_dir(&shared, "shared", 2, &mut all);
    if let Some(agy) = default_agy_skills_dir() {
        scan_skill_dir(&agy, "agy-only", 2, &mut all);
    }
    let hermes = default_hermes_skills_dir();
    scan_skill_dir(&hermes, "hermes-only", 3, &mut all);
    all
}

/// Import MCP server entries from Antigravity's `mcp_config.json`.
pub fn import_agy_mcp_servers() -> Vec<McpServerRecord> {
    let mut out = Vec::new();
    let Some(cfg_path) = default_agy_mcp_config() else {
        return out;
    };
    let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return out;
    };
    if let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) {
        for (id, cfg) in servers {
            let transport = if cfg.get("url").is_some() {
                "http"
            } else {
                "stdio"
            };
            out.push(McpServerRecord {
                id: id.clone(),
                transport: transport.to_string(),
                config: cfg.clone(),
                lazy: true,
                allowed_agents: vec!["*".to_string()],
                enabled: true,
            });
        }
    }
    out
}

/// Save a distilled `SKILL.md` into Agora's `shared-skills/<name>` directory
/// and create a Windows Directory Junction into Antigravity's skills folder when `scope == "shared"`.
pub fn save_distilled_skill(name: &str, scope: &str, markdown: &str) -> Result<SkillRecord> {
    let safe_name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let dir = default_shared_skills_dir().join(&safe_name);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create skill dir {}", dir.display()))?;
    std::fs::write(dir.join("SKILL.md"), markdown.as_bytes())
        .with_context(|| format!("write SKILL.md in {}", dir.display()))?;

    // On Windows, link into Antigravity's user skills dir via Junction (no admin needed).
    #[cfg(windows)]
    if scope == "shared" || scope == "agy-only" {
        if let Some(agy_root) = default_agy_skills_dir() {
            let _ = std::fs::create_dir_all(&agy_root);
            let link = agy_root.join(&safe_name);
            if !link.exists() {
                let _ = hidden_command("cmd")
                    .args([
                        "/C",
                        "mklink",
                        "/J",
                        &link.to_string_lossy(),
                        &dir.to_string_lossy(),
                    ])
                    .output();
            }
        }
    }

    // On Unix, mirror the Junction with a symlink into Antigravity's skills dir.
    #[cfg(unix)]
    if scope == "shared" || scope == "agy-only" {
        if let Some(agy_root) = default_agy_skills_dir() {
            let _ = std::fs::create_dir_all(&agy_root);
            let link = agy_root.join(&safe_name);
            if !link.exists() {
                let _ = std::os::unix::fs::symlink(&dir, &link);
            }
        }
    }

    let (_, desc) = parse_skill_frontmatter(&dir.join("SKILL.md"));
    let _ = ensure_hermes_external_dir();
    Ok(SkillRecord {
        name: safe_name,
        scope: scope.to_string(),
        canonical_path: dir.to_string_lossy().to_string(),
        description: desc,
        updated_at: now_ms(),
    })
}

/// Idempotently ensure Agora's `shared-skills` directory is listed under
/// `skills.external_dirs` in Hermes's `config.yaml` so Hermes sees shared skills
/// with zero file duplication.
pub fn ensure_hermes_external_dir() -> Result<bool> {
    let cfg_path = std::env::var("HERMES_CONFIG_YAML")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(r"G:\Hermes\config.yaml"));
    if !cfg_path.is_file() {
        return Ok(false);
    }
    let shared_str = default_shared_skills_dir()
        .to_string_lossy()
        .replace('\\', "/");
    let raw = std::fs::read_to_string(&cfg_path)?;
    if raw.contains(&shared_str) {
        return Ok(false);
    }
    // Insert right after the `skills:` key if present
    let mut out = String::with_capacity(raw.len() + shared_str.len() + 64);
    let mut inserted = false;
    for line in raw.lines() {
        out.push_str(line);
        out.push('\n');
        if !inserted && line.trim() == "skills:" {
            out.push_str("  external_dirs:\n");
            out.push_str(&format!("    - \"{}\"\n", shared_str));
            inserted = true;
        }
    }
    if inserted {
        std::fs::write(&cfg_path, out)?;
        return Ok(true);
    }
    Ok(false)
}

/// Deterministic 128-bit FNV-1a hex hash of `SKILL.md` content with `\r\n` normalized
/// to `\n` so Windows and macOS/Linux produce identical hashes.
pub fn compute_skill_hash(content: &str) -> String {
    let normalized = content.replace("\r\n", "\n");
    let mut hash: u128 = 0x6c62272e07bb014262b821756295c58d;
    for b in normalized.as_bytes() {
        hash ^= *b as u128;
        hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
    format!("{hash:032x}")
}

/// Extract optional `node_scope:` from a `SKILL.md` YAML frontmatter block.
pub fn parse_skill_node_scope(content: &str) -> Option<String> {
    let mut lines = content.lines();
    if lines.next().map(|l| l.trim()) != Some("---") {
        return None;
    }
    for line in lines {
        let t = line.trim();
        if t == "---" {
            break;
        }
        if let Some(rest) = t.strip_prefix("node_scope:") {
            let val = rest.trim().trim_matches(['"', '\'']).trim();
            if !val.is_empty() && val != "null" && val != "shared" {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// Build the local machine's deduplicated Skill manifest (`name` + `content_hash` + `node_scope`)
/// for reporting over the cross-machine P2P Mesh.
pub fn build_local_skill_manifest(
    repo_path: Option<&str>,
    _local_node_name: &str,
) -> Vec<SkillManifestEntry> {
    let _ = repo_path;
    let records = discover_local_skills();
    let mut out = Vec::new();
    for rec in records {
        let skill_md = PathBuf::from(&rec.canonical_path).join("SKILL.md");
        let Ok(content) = std::fs::read_to_string(&skill_md) else {
            continue;
        };
        let node_scope = parse_skill_node_scope(&content);
        let scope = if node_scope.is_some() {
            "node_only".to_string()
        } else {
            rec.scope
        };
        out.push(SkillManifestEntry {
            name: rec.name,
            scope,
            node_scope,
            content_hash: compute_skill_hash(&content),
            description: rec.description,
            updated_at: rec.updated_at,
        });
    }
    out
}

/// Read the raw `SKILL.md` text for a discovered local skill by name.
pub fn read_local_skill_content(skill_name: &str, repo_path: Option<&str>) -> Result<String> {
    let _ = repo_path;
    let records = discover_local_skills();
    let rec = records
        .into_iter()
        .find(|r| r.name == skill_name)
        .with_context(|| format!("local skill '{skill_name}' not found"))?;
    let p = PathBuf::from(&rec.canonical_path).join("SKILL.md");
    std::fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))
}

/// Mark a local skill as machine-exclusive (`Some(node_name)`) or restore it to `shared` (`None`)
/// by updating `node_scope:` in its `SKILL.md` frontmatter.
pub fn set_skill_node_scope(
    skill_name: &str,
    repo_path: Option<&str>,
    node_scope: Option<&str>,
) -> Result<()> {
    let _ = repo_path;
    let records = discover_local_skills();
    let rec = records
        .into_iter()
        .find(|r| r.name == skill_name)
        .with_context(|| format!("local skill '{skill_name}' not found"))?;
    let p = PathBuf::from(&rec.canonical_path).join("SKILL.md");
    let raw = std::fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
    let normalized = raw.replace("\r\n", "\n");
    let mut lines: Vec<String> = normalized.lines().map(|l| l.to_string()).collect();

    let scope_val = node_scope.map(|s| s.trim()).filter(|s| !s.is_empty());

    if lines.first().map(|l| l.trim()) == Some("---") {
        // Find closing frontmatter delimiter
        if let Some(end_idx) = lines.iter().skip(1).position(|l| l.trim() == "---") {
            let end_idx = end_idx + 1;
            // Remove existing node_scope line(s)
            lines.retain(|l| !l.trim().starts_with("node_scope:"));
            // Recompute closing delimiter index
            if let Some(new_end) = lines.iter().skip(1).position(|l| l.trim() == "---") {
                if let Some(val) = scope_val {
                    lines.insert(new_end + 1, format!("node_scope: \"{}\"", val));
                }
            } else {
                bail!("malformed SKILL.md frontmatter in {}", p.display());
            }
            let _ = end_idx;
        }
    } else if let Some(val) = scope_val {
        // Prepend frontmatter if absent
        let mut header = vec![
            "---".to_string(),
            format!("name: {skill_name}"),
            format!("node_scope: \"{val}\""),
            "---".to_string(),
        ];
        header.extend(lines);
        lines = header;
    }

    let mut updated = lines.join("\n");
    if !updated.ends_with('\n') {
        updated.push('\n');
    }
    std::fs::write(&p, updated).with_context(|| format!("write {}", p.display()))?;
    Ok(())
}

/// Compare local skill manifest against a remote peer's manifest, honoring `node_scope`
/// isolation so machine-exclusive skills never pollute the other machine.
pub fn compute_skill_diff(
    local: &[SkillManifestEntry],
    remote_node_id: &str,
    remote_node_name: &str,
    remote: &[SkillManifestEntry],
) -> Vec<SkillDiffItem> {
    let local_map: HashMap<&str, &SkillManifestEntry> =
        local.iter().map(|s| (s.name.as_str(), s)).collect();
    let remote_map: HashMap<&str, &SkillManifestEntry> =
        remote.iter().map(|s| (s.name.as_str(), s)).collect();

    let mut all_names: BTreeMap<&str, ()> = BTreeMap::new();
    for s in local {
        all_names.insert(s.name.as_str(), ());
    }
    for s in remote {
        all_names.insert(s.name.as_str(), ());
    }

    let mut items = Vec::new();
    for name in all_names.keys() {
        let loc = local_map.get(name).copied();
        let rem = remote_map.get(name).copied();
        let loc_excl = loc.and_then(|s| s.node_scope.as_ref()).is_some();
        let rem_excl = rem.and_then(|s| s.node_scope.as_ref()).is_some();

        let status = if loc_excl || rem_excl {
            "node_exclusive"
        } else {
            match (loc, rem) {
                (Some(l), Some(r)) if l.content_hash == r.content_hash => "synced",
                (Some(_), Some(_)) => "conflict",
                (None, Some(_)) => "remote_only",
                (Some(_), None) => "local_only",
                (None, None) => continue,
            }
        };

        let description = rem
            .map(|r| r.description.clone())
            .filter(|d| !d.is_empty())
            .or_else(|| loc.map(|l| l.description.clone()))
            .unwrap_or_default();

        items.push(SkillDiffItem {
            name: (*name).to_string(),
            remote_node_id: remote_node_id.to_string(),
            remote_node_name: remote_node_name.to_string(),
            status: status.to_string(),
            local_hash: loc.map(|s| s.content_hash.clone()),
            remote_hash: rem.map(|s| s.content_hash.clone()),
            local_node_scope: loc.and_then(|s| s.node_scope.clone()),
            remote_node_scope: rem.and_then(|s| s.node_scope.clone()),
            description,
        });
    }
    // Sort conflicts & actionable diffs first, synced/exclusive last
    items.sort_by_key(|it| match it.status.as_str() {
        "conflict" => 0,
        "remote_only" => 1,
        "local_only" => 2,
        "node_exclusive" => 3,
        _ => 4,
    });
    items
}

/// Produce a clean line-by-line unified diff between local and remote `SKILL.md` contents
/// (pure Rust, zero external diff binary required).
pub fn generate_skill_unified_diff(
    skill_name: &str,
    local_label: &str,
    local_text: &str,
    remote_label: &str,
    remote_text: &str,
) -> String {
    let a_norm = local_text.replace("\r\n", "\n");
    let b_norm = remote_text.replace("\r\n", "\n");
    let a: Vec<&str> = a_norm.lines().collect();
    let b: Vec<&str> = b_norm.lines().collect();

    // LCS DP table (SKILL.md files are small markdown docs)
    let m = a.len();
    let n = b.len();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if a[i] == b[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    let mut out = String::new();
    out.push_str(&format!("--- {local_label}/{skill_name}/SKILL.md\n"));
    out.push_str(&format!("+++ {remote_label}/{skill_name}/SKILL.md\n"));

    let (mut i, mut j) = (0, 0);
    while i < m || j < n {
        if i < m && j < n && a[i] == b[j] {
            out.push_str("  ");
            out.push_str(a[i]);
            out.push('\n');
            i += 1;
            j += 1;
        } else if j < n && (i == m || dp[i][j + 1] >= dp[i + 1][j]) {
            out.push_str("+ ");
            out.push_str(b[j]);
            out.push('\n');
            j += 1;
        } else {
            out.push_str("- ");
            out.push_str(a[i]);
            out.push('\n');
            i += 1;
        }
    }
    out
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(PathBuf::from)
}

fn appdata_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var("APPDATA").ok().map(PathBuf::from)
    }
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|h| h.join("Library").join("Application Support"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        home_dir().map(|h| h.join(".config"))
    }
}

fn gui_ide_candidates() -> Vec<(&'static str, &'static str, Option<PathBuf>)> {
    let home = home_dir();
    let appdata = appdata_dir();
    vec![
        (
            "agy",
            "Antigravity IDE",
            home.as_ref()
                .map(|h| h.join(".gemini").join("config").join("mcp_config.json")),
        ),
        (
            "cursor",
            "Cursor",
            home.as_ref().map(|h| h.join(".cursor").join("mcp.json")),
        ),
        (
            "claude-desktop",
            "Claude Desktop",
            appdata
                .as_ref()
                .map(|a| a.join("Claude").join("claude_desktop_config.json")),
        ),
        (
            "workbuddy",
            "WorkBuddy",
            home.as_ref()
                .map(|h| h.join(".workbuddy").join("mcp.json")),
        ),
        (
            "qcode",
            "QCode",
            home.as_ref().map(|h| h.join(".qcode").join("mcp.json")),
        ),
    ]
}

pub fn config_file_has_agora(path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return false;
    };
    val.get("mcpServers")
        .and_then(|v| v.as_object())
        .map(|m| m.contains_key("agora"))
        .unwrap_or(false)
}

/// Detect installed external GUI IDEs on the current machine (Windows / macOS / Linux)
/// and report whether Agora's `--mcp-bridge` is already injected into their MCP config.
pub fn detect_gui_ides() -> Vec<DetectedGuiIde> {
    gui_ide_candidates()
        .into_iter()
        .filter_map(|(id, display_name, opt_path)| {
            let path = opt_path?;
            let detected = path.is_file() || path.parent().map(|p| p.is_dir()).unwrap_or(false);
            let already_injected = path.is_file() && config_file_has_agora(&path);
            Some(DetectedGuiIde {
                id: id.to_string(),
                display_name: display_name.to_string(),
                config_path: path.to_string_lossy().to_string(),
                detected,
                already_injected,
            })
        })
        .collect()
}

pub fn inject_mcp_into_config_file(path: &Path, ide_id: &str, exe_path: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create dir {}", parent.display()))?;
    }
    let mut root: serde_json::Value = if path.is_file() {
        let raw = std::fs::read_to_string(path).unwrap_or_else(|_| "{}".to_string());
        serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };

    if root.get("mcpServers").and_then(|v| v.as_object()).is_none() {
        root["mcpServers"] = serde_json::json!({});
    }
    let normalized_exe = exe_path.replace('\\', "/");
    root["mcpServers"]["agora"] = serde_json::json!({
        "command": normalized_exe,
        "args": ["--mcp-bridge", "--handle", ide_id]
    });

    std::fs::write(path, serde_json::to_string_pretty(&root)?)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Inject Agora's `--mcp-bridge` entry into a specific GUI IDE's MCP config file.
pub fn inject_gui_ide_mcp(ide_id: &str, exe_path: &str) -> Result<String> {
    let target = gui_ide_candidates()
        .into_iter()
        .find(|(id, _, _)| *id == ide_id)
        .and_then(|(_, name, p)| p.map(|path| (name, path)))
        .with_context(|| format!("unsupported GUI IDE id: {ide_id}"))?;
    inject_mcp_into_config_file(&target.1, ide_id, exe_path)?;
    Ok(format!(
        "已将 Agora MCP 注入 {}（{}），重启或刷新该 IDE 即可生效",
        target.0,
        target.1.display()
    ))
}

/// Inject Agora's `--mcp-bridge` into ALL detected GUI IDEs on this machine.
pub fn inject_all_detected_gui_ides(exe_path: &str) -> Result<Vec<String>> {
    let mut injected = Vec::new();
    for ide in detect_gui_ides() {
        if ide.detected {
            let p = PathBuf::from(&ide.config_path);
            inject_mcp_into_config_file(&p, &ide.id, exe_path)?;
            injected.push(ide.display_name);
        }
    }
    Ok(injected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gui_ide_injection_preserves_existing_servers_and_is_idempotent() {
        let dir = tempfile::TempDir::new().unwrap();
        let cfg = dir.path().join("mcp_config.json");
        std::fs::write(
            &cfg,
            r#"{"mcpServers":{"ask_hermes":{"command":"python","args":["a.py"]}}}"#,
        )
        .unwrap();
        inject_mcp_into_config_file(&cfg, "agy", "H:/agora/agora-desktop.exe").unwrap();
        assert!(config_file_has_agora(&cfg));
        let raw = std::fs::read_to_string(&cfg).unwrap();
        assert!(raw.contains("ask_hermes"));
        assert!(raw.contains("--mcp-bridge"));
        assert!(raw.contains("--handle"));
        assert!(raw.contains("agy"));
    }

    #[test]
    fn skill_hash_is_crlf_normalized_and_diff_respects_node_scope() {
        let h_lf = compute_skill_hash("---\nname: demo\n---\nhello\n");
        let h_crlf = compute_skill_hash("---\r\nname: demo\r\n---\r\nhello\r\n");
        assert_eq!(h_lf, h_crlf);

        assert_eq!(
            parse_skill_node_scope("---\nname: corp\nnode_scope: \"office-mac\"\n---\nbody"),
            Some("office-mac".to_string())
        );
        assert_eq!(
            parse_skill_node_scope("---\nname: pub\n---\nbody"),
            None
        );

        let local = vec![
            SkillManifestEntry {
                name: "same".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "aaa".into(),
                description: "synced".into(),
                updated_at: 1,
            },
            SkillManifestEntry {
                name: "clash".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "loc1".into(),
                description: "local ver".into(),
                updated_at: 1,
            },
            SkillManifestEntry {
                name: "office-only".into(),
                scope: "node_only".into(),
                node_scope: Some("office-pc".into()),
                content_hash: "corp1".into(),
                description: "internal".into(),
                updated_at: 1,
            },
        ];
        let remote = vec![
            SkillManifestEntry {
                name: "same".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "aaa".into(),
                description: "synced".into(),
                updated_at: 1,
            },
            SkillManifestEntry {
                name: "clash".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "rem2".into(),
                description: "remote ver".into(),
                updated_at: 2,
            },
            SkillManifestEntry {
                name: "mac-new".into(),
                scope: "shared".into(),
                node_scope: None,
                content_hash: "new1".into(),
                description: "from mac".into(),
                updated_at: 2,
            },
        ];

        let diffs = compute_skill_diff(&local, "node-b", "Home-Mac", &remote);
        assert_eq!(diffs[0].name, "clash");
        assert_eq!(diffs[0].status, "conflict");
        assert_eq!(diffs[1].name, "mac-new");
        assert_eq!(diffs[1].status, "remote_only");
        assert!(diffs.iter().any(|d| d.name == "office-only" && d.status == "node_exclusive"));
        assert!(diffs.iter().any(|d| d.name == "same" && d.status == "synced"));

        let ud = generate_skill_unified_diff("clash", "Local", "a\nb\n", "Home-Mac", "a\nc\n");
        assert!(ud.contains("- b"));
        assert!(ud.contains("+ c"));
    }
}
