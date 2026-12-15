//! Zero-duplication Skill & MCP asset discovery and syncing.
//!
//! Scans Antigravity (`~/.gemini/config/skills`, `~/.gemini/config/mcp_config.json`)
//! and Hermes (`G:/Hermes/skills`) so Agora can display, unify, and distill skills
//! without duplicate installation.

use crate::db::{McpServerRecord, SkillRecord};
use crate::models::now_ms;
use crate::proc::hidden_command;
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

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
