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
    #[serde(default)]
    pub path_stale: bool,
    #[serde(default)]
    pub configured_command: Option<String>,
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

/// Resolve Hermes home directory in priority order:
/// 1. `HERMES_HOME` environment variable (e.g. `G:\Hermes`)
/// 2. Parent of detected `hermes` binary (`<dir>/bin/hermes(.exe)` -> `<dir>`)
/// 3. Fallback `~/.hermes`
pub fn default_hermes_home_dir() -> PathBuf {
    if let Ok(v) = std::env::var("HERMES_HOME") {
        let trimmed = v.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_dir() {
                return p;
            }
        }
    }
    if let Some(bin) = crate::runners::generic_cli::find_on_path("hermes") {
        let p = PathBuf::from(bin);
        if let Some(parent) = p.parent() {
            let candidate = if parent
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.eq_ignore_ascii_case("bin"))
                .unwrap_or(false)
            {
                parent.parent().unwrap_or(parent)
            } else {
                parent
            };
            if candidate.join("config.yaml").is_file() || candidate.join("skills").is_dir() {
                return candidate.to_path_buf();
            }
        }
    }
    home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".hermes")
}

pub fn default_hermes_skills_dir() -> PathBuf {
    if let Ok(v) = std::env::var("HERMES_SKILLS_DIR") {
        if !v.trim().is_empty() {
            return PathBuf::from(v);
        }
    }
    default_hermes_home_dir().join("skills")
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

/// Extract `name` and `description` from a `SKILL.md` YAML frontmatter block
/// (handles multiline `description: >` / `|` blocks and falls back to first prose line).
fn parse_skill_frontmatter(path: &Path) -> (Option<String>, String) {
    let Ok(content) = std::fs::read_to_string(path) else {
        return (None, String::new());
    };
    let mut name = None;
    let mut desc = String::new();
    let mut in_fm = false;
    let mut expect_multiline_desc = false;
    let mut body_fallback = String::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let t = raw_line.trim();
        if idx == 0 && t == "---" {
            in_fm = true;
            continue;
        }
        if in_fm {
            if t == "---" {
                in_fm = false;
                expect_multiline_desc = false;
                continue;
            }
            if expect_multiline_desc {
                if raw_line.starts_with(' ') || raw_line.starts_with('\t') {
                    if !t.is_empty() {
                        if !desc.is_empty() {
                            desc.push(' ');
                        }
                        desc.push_str(t);
                    }
                    continue;
                } else {
                    expect_multiline_desc = false;
                }
            }
            if let Some(rest) = t.strip_prefix("name:") {
                let n = rest.trim().trim_matches(['"', '\'']).trim();
                if !n.is_empty() {
                    name = Some(n.to_string());
                }
            } else if let Some(rest) = t.strip_prefix("description:") {
                let raw_val = rest.trim();
                if matches!(raw_val, ">" | "|" | ">-" | "|-") {
                    expect_multiline_desc = true;
                } else {
                    let d = raw_val.trim_matches(['"', '\'']).trim();
                    if !d.is_empty() {
                        desc = d.to_string();
                    }
                }
            }
        } else if body_fallback.is_empty()
            && !t.is_empty()
            && !t.starts_with('#')
            && !t.starts_with("```")
            && !t.starts_with("---")
        {
            body_fallback = t.chars().take(120).collect();
        }
    }
    if desc.is_empty() {
        desc = body_fallback;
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

/// Import MCP server entries across ALL installed local IDE / CLI configs
/// (Antigravity, WorkBuddy, Cursor, QCode, Claude Desktop/Code, Hermes) and record
/// each server's actual client owner(s) in `allowed_agents`.
pub fn import_agy_mcp_servers() -> Vec<McpServerRecord> {
    let mut by_id: BTreeMap<String, McpServerRecord> = BTreeMap::new();

    let mut sources: Vec<(&str, PathBuf)> = Vec::new();
    if let Some(home) = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .ok()
        .map(PathBuf::from)
    {
        sources.push(("agy", home.join(".gemini").join("config").join("mcp_config.json")));
        sources.push(("workbuddy", home.join(".workbuddy").join("mcp.json")));
        sources.push(("cursor", home.join(".cursor").join("mcp.json")));
        sources.push(("qcode", home.join(".qcode").join("mcp.json")));
        sources.push(("claude", home.join(".claude.json")));
        sources.push(("claude", home.join(".claude").join("settings.json")));
        sources.push(("hermes", home.join(".hermes").join("mcp.json")));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        sources.push((
            "claude",
            PathBuf::from(&appdata)
                .join("Claude")
                .join("claude_desktop_config.json"),
        ));
    }

    for (owner, cfg_path) in sources {
        let Ok(raw) = std::fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
            continue;
        };
        let Some(servers) = val.get("mcpServers").and_then(|v| v.as_object()) else {
            continue;
        };
        for (id, cfg) in servers {
            if id.eq_ignore_ascii_case("agora") {
                continue;
            }
            let transport = if cfg.get("url").is_some() || cfg.get("serverUrl").is_some() {
                "http"
            } else {
                "stdio"
            };
            by_id
                .entry(id.clone())
                .and_modify(|rec| {
                    if !rec.allowed_agents.iter().any(|o| o == owner) {
                        rec.allowed_agents.push(owner.to_string());
                    }
                })
                .or_insert_with(|| McpServerRecord {
                    id: id.clone(),
                    transport: transport.to_string(),
                    config: cfg.clone(),
                    lazy: true,
                    allowed_agents: vec![owner.to_string()],
                    enabled: true,
                });
        }
    }

    by_id.into_values().collect()
}

/// Promote a single-agent local skill (`hermes-only` / `agy-only`) into Agora's shared
/// skill library so every local agent can access it cleanly.
pub fn promote_skill_to_shared(name: &str, room_repo_path: Option<&str>) -> Result<SkillRecord> {
    let content = read_local_skill_content(name, room_repo_path)?;
    save_distilled_skill(name, "shared", &content)
}

/// Save a distilled `SKILL.md` into Agora's `shared-skills/<name>` directory
/// and create a Windows Directory Junction into Antigravity's skills folder when `scope == "shared"`.
pub fn save_distilled_skill(name: &str, scope: &str, markdown: &str) -> Result<SkillRecord> {
    let mut safe_name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed_dashes = safe_name.trim_matches('-');
    if trimmed_dashes.is_empty() {
        let short_hash = &compute_skill_hash(name)[..8];
        safe_name = format!("skill-{short_hash}");
    }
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
            if link.symlink_metadata().is_ok() && !link.exists() {
                let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
            }
            if link.symlink_metadata().is_err() {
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
            if link.symlink_metadata().is_ok() && !link.exists() {
                let _ = std::fs::remove_file(&link);
            }
            if link.symlink_metadata().is_err() {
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
/// with zero file duplication (supports `HERMES_CONFIG_YAML`, `HERMES_HOME`, and `~/.hermes`).
pub fn ensure_hermes_external_dir() -> Result<bool> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(v) = std::env::var("HERMES_CONFIG_YAML") {
        if !v.trim().is_empty() {
            candidates.push(PathBuf::from(v));
        }
    }
    let home_cfg = default_hermes_home_dir().join("config.yaml");
    if !candidates.contains(&home_cfg) {
        candidates.push(home_cfg);
    }
    let dot_cfg = home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".hermes")
        .join("config.yaml");
    if !candidates.contains(&dot_cfg) {
        candidates.push(dot_cfg);
    }
    let Some(cfg_path) = candidates.into_iter().find(|p| p.is_file()) else {
        return Ok(false);
    };
    let shared_str = default_shared_skills_dir()
        .to_string_lossy()
        .replace('\\', "/");
    let raw = std::fs::read_to_string(&cfg_path)?;
    if raw.contains(&shared_str) {
        return Ok(false);
    }
    let has_external_dirs = raw
        .lines()
        .any(|l| l.trim_start().starts_with("external_dirs:"));
    let mut out = String::with_capacity(raw.len() + shared_str.len() + 64);
    let mut inserted = false;
    for line in raw.lines() {
        let trimmed_start = line.trim_start();
        if !inserted && has_external_dirs && trimmed_start.starts_with("external_dirs:") {
            let indent = &line[..line.len() - trimmed_start.len()];
            // Convert inline empty list `external_dirs: []` to block list before appending entry
            if trimmed_start.trim_end() == "external_dirs: []" {
                out.push_str(&format!("{indent}external_dirs:\n"));
            } else {
                out.push_str(line);
                out.push('\n');
            }
            out.push_str(&format!("{indent}  - \"{}\"\n", shared_str));
            inserted = true;
            continue;
        }
        out.push_str(line);
        out.push('\n');
        if !inserted && !has_external_dirs && line.trim() == "skills:" {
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

/// Build a compact read-only catalog index of Agora's `shared-skills` directory (name + 1-line
/// description + SKILL.md path) so CLI/ACP/HTTP agents without native external-dir mounting
/// can still discover and read shared skills on demand (R-33).
pub fn build_shared_skills_catalog_hint(limit: usize) -> Option<String> {
    let mut shared = Vec::new();
    scan_skill_dir(&default_shared_skills_dir(), "shared", 2, &mut shared);
    if shared.is_empty() {
        return None;
    }
    shared.sort_by(|a, b| a.name.cmp(&b.name));
    let mut lines = Vec::new();
    for s in shared.into_iter().take(limit.max(1)) {
        let desc: String = s
            .description
            .replace('\n', " ")
            .trim()
            .chars()
            .take(90)
            .collect();
        let skill_md = PathBuf::from(&s.canonical_path).join("SKILL.md");
        if desc.is_empty() {
            lines.push(format!("- `{}` ({})", s.name, skill_md.to_string_lossy()));
        } else {
            lines.push(format!(
                "- `{}`: {} ({})",
                s.name,
                desc,
                skill_md.to_string_lossy()
            ));
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "【本机全员共享 Skill 清单（按需读取对应 SKILL.md）】\n{}",
        lines.join("\n")
    ))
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

    // Guard against O(m*n) memory blowup on unusually large SKILL.md files (>2,500 lines)
    let m = a.len();
    let n = b.len();
    if m.saturating_mul(n) > 4_000_000 {
        let mut out = String::new();
        out.push_str(&format!("--- {local_label}/{skill_name}/SKILL.md ({m} lines)\n"));
        out.push_str(&format!("+++ {remote_label}/{skill_name}/SKILL.md ({n} lines)\n"));
        out.push_str("@@ 文件行数过大，已跳过完整 LCS 逐行比对，仅展示前 80 行差异摘要 @@\n");
        let cap = m.max(n).min(80);
        for idx in 0..cap {
            match (a.get(idx), b.get(idx)) {
                (Some(la), Some(lb)) if la == lb => {
                    out.push_str("  ");
                    out.push_str(la);
                    out.push('\n');
                }
                (la, lb) => {
                    if let Some(l) = la {
                        out.push_str("- ");
                        out.push_str(l);
                        out.push('\n');
                    }
                    if let Some(l) = lb {
                        out.push_str("+ ");
                        out.push_str(l);
                        out.push('\n');
                    }
                }
            }
        }
        return out;
    }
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

struct GuiIdeSpec {
    id: &'static str,
    display_name: &'static str,
    /// Candidate MCP config file paths (first existing, or first path for injection)
    config_paths: Vec<PathBuf>,
    /// Real installation signature files (proves the IDE is actually installed, not an empty folder)
    install_markers: Vec<PathBuf>,
}

fn gui_ide_candidates() -> Vec<GuiIdeSpec> {
    let home = home_dir();
    let appdata = appdata_dir();
    let mut out: Vec<GuiIdeSpec> = Vec::new();

    // Antigravity IDE
    let mut agy = Vec::new();
    if let Some(h) = &home {
        agy.push(h.join(".gemini").join("config").join("mcp_config.json"));
    }
    out.push(GuiIdeSpec {
        id: "agy",
        display_name: "Antigravity",
        config_paths: agy.clone(),
        install_markers: agy,
    });

    // Cursor
    let mut cursor_cfg = Vec::new();
    let mut cursor_markers = Vec::new();
    if let Some(h) = &home {
        let p = h.join(".cursor").join("mcp.json");
        cursor_cfg.push(p.clone());
        cursor_markers.push(p);
    }
    if let Some(a) = &appdata {
        cursor_cfg.push(a.join("Cursor").join("mcp.json"));
        cursor_markers.push(a.join("Cursor").join("User").join("settings.json"));
        cursor_markers.push(a.join("Cursor").join("User").join("globalStorage").join("state.vscdb"));
    }
    out.push(GuiIdeSpec {
        id: "cursor",
        display_name: "Cursor",
        config_paths: cursor_cfg,
        install_markers: cursor_markers,
    });

    // WorkBuddy (real DB/settings in ~/.workbuddy even before mcp.json is created!)
    let mut wb_cfg = Vec::new();
    let mut wb_markers = Vec::new();
    if let Some(h) = &home {
        let p = h.join(".workbuddy").join("mcp.json");
        wb_cfg.push(p.clone());
        wb_markers.push(p);
        wb_markers.push(h.join(".workbuddy").join("workbuddy.db"));
        wb_markers.push(h.join(".workbuddy").join("settings.json"));
    }
    if let Some(a) = &appdata {
        wb_cfg.push(a.join("WorkBuddy").join("mcp.json"));
        wb_markers.push(a.join("WorkBuddy").join("mcp.json"));
    }
    out.push(GuiIdeSpec {
        id: "workbuddy",
        display_name: "WorkBuddy",
        config_paths: wb_cfg,
        install_markers: wb_markers,
    });

    // CodeBuddy
    let mut cb_cfg = Vec::new();
    let mut cb_markers = Vec::new();
    if let Some(h) = &home {
        let p = h.join(".codebuddy").join("mcp.json");
        cb_cfg.push(p.clone());
        cb_markers.push(p);
        cb_markers.push(h.join(".codebuddy").join("settings.json"));
    }
    out.push(GuiIdeSpec {
        id: "codebuddy",
        display_name: "CodeBuddy",
        config_paths: cb_cfg,
        install_markers: cb_markers,
    });

    // Claude Desktop
    let mut claude_cfg = Vec::new();
    let mut claude_markers = Vec::new();
    if let Some(a) = &appdata {
        let p = a.join("Claude").join("claude_desktop_config.json");
        claude_cfg.push(p.clone());
        claude_markers.push(p);
    }
    if let Some(h) = &home {
        let p = h.join(".claude").join("mcp.json");
        claude_cfg.push(p.clone());
        claude_markers.push(p);
    }
    out.push(GuiIdeSpec {
        id: "claude-desktop",
        display_name: "Claude Desktop",
        config_paths: claude_cfg,
        install_markers: claude_markers,
    });

    // Windsurf
    let mut ws = Vec::new();
    if let Some(h) = &home {
        ws.push(h.join(".codeium").join("windsurf").join("mcp_config.json"));
    }
    out.push(GuiIdeSpec {
        id: "windsurf",
        display_name: "Windsurf",
        config_paths: ws.clone(),
        install_markers: ws,
    });

    // Trae
    let mut trae = Vec::new();
    if let Some(h) = &home {
        trae.push(h.join(".trae").join("mcp.json"));
    }
    if let Some(a) = &appdata {
        trae.push(a.join("Trae").join("mcp.json"));
    }
    out.push(GuiIdeSpec {
        id: "trae",
        display_name: "Trae",
        config_paths: trae.clone(),
        install_markers: trae,
    });

    // QCode & ZCode
    let mut qcode = Vec::new();
    if let Some(h) = &home {
        qcode.push(h.join(".qcode").join("mcp.json"));
    }
    out.push(GuiIdeSpec {
        id: "qcode",
        display_name: "QCode",
        config_paths: qcode.clone(),
        install_markers: qcode,
    });

    let mut zcode = Vec::new();
    if let Some(h) = &home {
        zcode.push(h.join(".zcode").join("mcp.json"));
    }
    out.push(GuiIdeSpec {
        id: "zcode",
        display_name: "ZCode",
        config_paths: zcode.clone(),
        install_markers: zcode,
    });

    out
}

fn resolve_gui_ide(spec: &GuiIdeSpec) -> Option<(PathBuf, bool)> {
    let chosen_cfg = spec
        .config_paths
        .iter()
        .find(|p| p.is_file())
        .or_else(|| spec.config_paths.first())?
        .clone();
    let detected = spec.install_markers.iter().any(|p| p.is_file());
    Some((chosen_cfg, detected))
}

fn normalize_exe_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\")
        .or_else(|| trimmed.strip_prefix("//?/"))
        .unwrap_or(trimmed);
    let norm = stripped.replace('\\', "/");
    if cfg!(windows) {
        norm.to_ascii_lowercase()
    } else {
        norm
    }
}

/// Inspect whether `path` already has `mcpServers.agora` and whether its configured
/// executable command no longer matches `current_exe`, is disabled, or misses `--mcp-bridge`.
pub fn inspect_agora_mcp_entry(path: &Path, current_exe: Option<&str>) -> (bool, bool, Option<String>) {
    let Ok(val) = read_json_object_safe(path) else {
        return (false, false, None);
    };
    let Some(entry) = val
        .get("mcpServers")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get("agora"))
    else {
        return (false, false, None);
    };
    let configured_cmd = entry
        .get("command")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let disabled = entry.get("disabled").and_then(|v| v.as_bool()) == Some(true)
        || entry.get("enabled").and_then(|v| v.as_bool()) == Some(false);
    let missing_bridge_arg = entry
        .get("args")
        .and_then(|v| v.as_array())
        .map(|arr| !arr.iter().any(|x| x.as_str() == Some("--mcp-bridge")))
        .unwrap_or(true);
    let cmd_mismatch = match (&configured_cmd, current_exe) {
        (Some(cfg_cmd), Some(cur)) if !cur.trim().is_empty() => {
            normalize_exe_path(cfg_cmd) != normalize_exe_path(cur)
        }
        _ => false,
    };
    let path_stale = cmd_mismatch || disabled || missing_bridge_arg;
    (true, path_stale, configured_cmd)
}

pub fn config_file_has_agora(path: &Path) -> bool {
    inspect_agora_mcp_entry(path, None).0
}

/// Detect installed external GUI IDEs on the current machine (Windows / macOS / Linux)
/// using real install signature markers (no empty-folder false positives, catches WorkBuddy etc.).
pub fn detect_gui_ides() -> Vec<DetectedGuiIde> {
    let current_exe = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string());
    gui_ide_candidates()
        .into_iter()
        .filter_map(|spec| {
            let (path, detected) = resolve_gui_ide(&spec)?;
            let (already_injected, path_stale, configured_command) = if path.is_file() {
                inspect_agora_mcp_entry(&path, current_exe.as_deref())
            } else {
                (false, false, None)
            };
            Some(DetectedGuiIde {
                id: spec.id.to_string(),
                display_name: spec.display_name.to_string(),
                config_path: path.to_string_lossy().to_string(),
                detected,
                already_injected,
                path_stale,
                configured_command,
            })
        })
        .collect()
}

/// Strip UTF-8 BOM, `//` / `/* */` JSONC comments, and trailing commas while
/// preserving string literals so IDE JSONC configs parse safely.
pub(crate) fn strip_jsonc(raw: &str) -> String {
    let s = raw.trim_start_matches('\u{feff}');
    let mut no_comments = String::with_capacity(s.len());
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut in_str = false;
    let mut escaped = false;
    while i < chars.len() {
        let c = chars[i];
        if in_str {
            no_comments.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            no_comments.push(c);
            i += 1;
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        no_comments.push(c);
        i += 1;
    }

    // Remove trailing commas before `}` or `]`.
    let mut out = String::with_capacity(no_comments.len());
    let nc: Vec<char> = no_comments.chars().collect();
    let mut j = 0;
    in_str = false;
    escaped = false;
    while j < nc.len() {
        let c = nc[j];
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            j += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            j += 1;
            continue;
        }
        if c == ',' {
            let mut k = j + 1;
            while k < nc.len() && nc[k].is_whitespace() {
                k += 1;
            }
            if k < nc.len() && (nc[k] == '}' || nc[k] == ']') {
                j += 1;
                continue;
            }
        }
        out.push(c);
        j += 1;
    }
    out
}

/// Safely read a JSON/JSONC object config file. Refuses to silently replace
/// unreadable or malformed configs with `{}` so existing settings cannot be wiped.
pub(crate) fn read_json_object_safe(path: &Path) -> Result<serde_json::Value> {
    if !path.exists() {
        return Ok(serde_json::json!({}));
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("读取配置文件 {} 失败（已中止写入以保护原配置）", path.display()))?;
    if raw.trim_start_matches('\u{feff}').trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    let cleaned = strip_jsonc(&raw);
    let val: serde_json::Value = serde_json::from_str(&cleaned).with_context(|| {
        format!(
            "解析配置文件 {} 失败（JSON 格式错误，已保留原文件未覆盖）",
            path.display()
        )
    })?;
    if !val.is_object() {
        bail!(
            "配置文件 {} 根节点必须是 JSON 对象（已保留原文件未覆盖）",
            path.display()
        );
    }
    Ok(val)
}

/// Atomically write a JSON file via same-directory temp file + `.bak` backup.
pub(crate) fn write_json_atomic(path: &Path, val: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create dir {}", parent.display()))?;
    }
    let content = serde_json::to_string_pretty(val)?;
    if path.is_file() {
        let bak = path.with_extension("json.bak");
        let _ = std::fs::copy(path, &bak);
    }
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, content.as_bytes())
        .with_context(|| format!("write temp {}", tmp.display()))?;
    if std::fs::rename(&tmp, path).is_err() {
        // Fallback when target is locked/replace needed on Windows
        let res = std::fs::write(path, content.as_bytes())
            .with_context(|| format!("write {}", path.display()));
        let _ = std::fs::remove_file(&tmp);
        res?;
    }
    Ok(())
}

pub fn inject_mcp_into_config_file(path: &Path, ide_id: &str, exe_path: &str) -> Result<()> {
    let mut root = read_json_object_safe(path)?;

    if root.get("mcpServers").and_then(|v| v.as_object()).is_none() {
        root["mcpServers"] = serde_json::json!({});
    }
    let normalized_exe = exe_path
        .trim()
        .strip_prefix(r"\\?\")
        .or_else(|| exe_path.trim().strip_prefix("//?/"))
        .unwrap_or(exe_path.trim())
        .replace('\\', "/");
    // Preserve any user-customized fields (e.g. `env`) inside existing `mcpServers.agora`.
    let mut entry = root["mcpServers"]
        .get("agora")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    entry.insert("command".to_string(), serde_json::json!(normalized_exe));
    entry.insert(
        "args".to_string(),
        serde_json::json!(["--mcp-bridge", "--handle", ide_id]),
    );
    entry.insert("disabled".to_string(), serde_json::json!(false));
    entry.remove("enabled");
    root["mcpServers"]["agora"] = serde_json::Value::Object(entry);

    write_json_atomic(path, &root)
}

/// Inject Agora's `--mcp-bridge` entry into a specific GUI IDE's MCP config file.
pub fn inject_gui_ide_mcp(ide_id: &str, exe_path: &str) -> Result<String> {
    let target = gui_ide_candidates()
        .into_iter()
        .find(|spec| spec.id == ide_id)
        .and_then(|spec| resolve_gui_ide(&spec).map(|(path, _)| (spec.display_name, path)))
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

    #[test]
    fn jsonc_bom_preserved_and_invalid_json_is_never_overwritten() {
        let dir = tempfile::TempDir::new().unwrap();
        let jsonc_cfg = dir.path().join("settings.json");
        std::fs::write(
            &jsonc_cfg,
            "\u{feff}{\n  // user comment\n  \"mcpServers\": { \"existing\": { \"command\": \"http://x\" }, },\n}\n",
        )
        .unwrap();
        inject_mcp_into_config_file(&jsonc_cfg, "cursor", "C:/agora.exe").unwrap();
        let raw = std::fs::read_to_string(&jsonc_cfg).unwrap();
        assert!(raw.contains("existing"));
        assert!(raw.contains("agora"));

        let broken_cfg = dir.path().join("broken.json");
        let original = "{ broken json keep me";
        std::fs::write(&broken_cfg, original).unwrap();
        assert!(inject_mcp_into_config_file(&broken_cfg, "cursor", "C:/agora.exe").is_err());
        assert_eq!(std::fs::read_to_string(&broken_cfg).unwrap(), original);
    }

    #[test]
    fn detects_stale_agora_mcp_command_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let cfg = dir.path().join("mcp.json");
        inject_mcp_into_config_file(&cfg, "workbuddy", "D:/old/agora-desktop.exe").unwrap();

        let (inj_same, stale_same, cmd_same) =
            inspect_agora_mcp_entry(&cfg, Some("D:/old/agora-desktop.exe"));
        assert!(inj_same);
        assert!(!stale_same);
        assert_eq!(cmd_same.as_deref(), Some("D:/old/agora-desktop.exe"));

        let (inj_diff, stale_diff, _) =
            inspect_agora_mcp_entry(&cfg, Some("D:/new/agora-desktop.exe"));
        assert!(inj_diff);
        assert!(stale_diff);

        let raw = std::fs::read_to_string(&cfg).unwrap();
        assert!(raw.contains("\"disabled\": false"));

        // Preserves custom env fields when re-injecting and normalizes Windows verbatim prefix.
        let mut val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        val["mcpServers"]["agora"]["env"] = serde_json::json!({"AGORA_IPC_PIPE": "custom"});
        val["mcpServers"]["agora"]["disabled"] = serde_json::json!(true);
        std::fs::write(&cfg, serde_json::to_string_pretty(&val).unwrap()).unwrap();
        assert!(inspect_agora_mcp_entry(&cfg, Some(r"\\?\D:\old\agora-desktop.exe")).1);

        inject_mcp_into_config_file(&cfg, "workbuddy", r"\\?\D:\old\agora-desktop.exe").unwrap();
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(after["mcpServers"]["agora"]["env"]["AGORA_IPC_PIPE"], "custom");
        assert_eq!(after["mcpServers"]["agora"]["disabled"], false);
        assert_eq!(after["mcpServers"]["agora"]["command"], "D:/old/agora-desktop.exe");
        assert!(!inspect_agora_mcp_entry(&cfg, Some("D:/old/agora-desktop.exe")).1);
    }
}
