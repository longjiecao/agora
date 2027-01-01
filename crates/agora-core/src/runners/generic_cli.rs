//! Generic CLI harness runner (`cli_generic`).
//!
//! Runs any agent CLI (Claude Code, Codex, Gemini CLI, OpenCode, Aider, or a
//! custom binary) as a subprocess: drains stdout+stderr concurrently so the OS
//! pipe buffers can never deadlock the child, enforces `run_budget_secs` + the
//! cancel watch channel, binds a Windows Job Object so Stop/Drop kills the whole
//! tree, and parses stream-json when the CLI emits it (plain text otherwise).

use crate::models::{adapter, parse_mentions, AgentStatus, WriteMode};
use crate::proc::hidden_tokio_command;
use crate::runner::{AgentEvent, AgentRunner, BoxFuture, RunRequest};
use crate::runners::hermes::{extract_escalation, parse_stream_json_events, StreamLine};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

/// Conservative fallback pricing ($/1K tokens) when the CLI emits no usage.
const FALLBACK_COST_PER_1K: f64 = 0.001;

/// A harness discovered on this machine, ready to be wired into a room.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DetectedHarness {
    pub id: String,
    pub display_name: String,
    pub bin_path: String,
    pub available: bool,
    /// Target Agora adapter (`cli_hermes` | `cli_acp` | `cli_generic`).
    #[serde(default)]
    pub adapter_type: String,
    /// Transport tag for UI badges (`acp` | `cli`).
    #[serde(default)]
    pub transport: String,
}

struct PresetDef {
    id: &'static str,
    bin: &'static str,
    display_name: &'static str,
    adapter_type: &'static str,
    transport: &'static str,
    known_paths: &'static [&'static str],
}

const PRESETS: &[PresetDef] = &[
    PresetDef {
        id: "hermes",
        bin: "hermes",
        display_name: "Hermes CLI",
        adapter_type: adapter::CLI_HERMES,
        transport: "cli",
        known_paths: &[],
    },
    PresetDef {
        id: "agy-acp",
        bin: "agy",
        display_name: "Antigravity (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "claude-acp",
        bin: "claude-agent-acp",
        display_name: "Claude Code (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "codex-acp",
        bin: "codex-acp",
        display_name: "Codex (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "gemini-acp",
        bin: "gemini",
        display_name: "Gemini CLI (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "opencode-acp",
        bin: "opencode",
        display_name: "OpenCode (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "kiro-acp",
        bin: "kiro-cli",
        display_name: "Kiro CLI (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "cursor-acp",
        bin: "cursor-agent",
        display_name: "Cursor Agent (ACP)",
        adapter_type: adapter::CLI_ACP,
        transport: "acp",
        known_paths: &[],
    },
    PresetDef {
        id: "claude",
        bin: "claude",
        display_name: "Claude Code",
        adapter_type: adapter::CLI_GENERIC,
        transport: "cli",
        known_paths: &[],
    },
    PresetDef {
        id: "codex",
        bin: "codex",
        display_name: "Codex CLI",
        adapter_type: adapter::CLI_GENERIC,
        transport: "cli",
        known_paths: &[],
    },
    PresetDef {
        id: "aider",
        bin: "aider",
        display_name: "Aider",
        adapter_type: adapter::CLI_GENERIC,
        transport: "cli",
        known_paths: &[],
    },
];

/// Candidate executable names for `name` on this platform.
/// On Windows, `.exe`/`.cmd`/`.bat` are probed BEFORE the bare name so npm's
/// extensionless POSIX shims (`claude`, `codex`, `gemini`) never shadow `.cmd`.
fn candidate_names(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".exe")
            || lower.ends_with(".cmd")
            || lower.ends_with(".bat")
            || lower.ends_with(".com")
        {
            vec![name.to_string()]
        } else {
            vec![
                format!("{name}.exe"),
                format!("{name}.cmd"),
                format!("{name}.bat"),
                name.to_string(),
            ]
        }
    }
    #[cfg(not(windows))]
    {
        vec![name.to_string()]
    }
}

/// Extract target `.js`/`.mjs`/`.cjs` script path relative to `%dp0%` from an
/// npm-generated `.cmd` wrapper so it can be launched directly via `node.exe`
/// (bypassing Windows `cmd.exe` newline-argument restrictions and 8KB limits).
pub(crate) fn parse_npm_cmd_target(cmd_contents: &str, cmd_dir: &Path) -> Option<(String, PathBuf)> {
    for line in cmd_contents.lines() {
        let trimmed = line.trim();
        let Some(pos) = trimmed.find("%dp0%\\") else {
            continue;
        };
        let rest = &trimmed[pos + "%dp0%\\".len()..];
        let rel = rest.split(['"', '\'', ' ']).next().unwrap_or("").trim();
        let lower = rel.to_ascii_lowercase();
        if (lower.ends_with(".js") || lower.ends_with(".mjs") || lower.ends_with(".cjs"))
            && !rel.is_empty()
        {
            let script = cmd_dir.join(rel.replace('/', "\\"));
            let local_node = cmd_dir.join("node.exe");
            let node_bin = if local_node.is_file() {
                local_node.to_string_lossy().into_owned()
            } else {
                find_on_path("node").unwrap_or_else(|| "node".to_string())
            };
            return Some((node_bin, script));
        }
    }
    None
}

/// Resolve Windows binary & arguments safely when `.cmd`/`.bat` wrappers encounter
/// multi-line prompts (`\r` / `\n` are rejected by Rust `Command::spawn` on `.cmd`/`.bat`).
fn resolve_windows_spawn(
    bin: &str,
    args: &[String],
    preset: &str,
    full_prompt: &str,
) -> (String, Vec<String>, Option<String>) {
    #[cfg(not(windows))]
    {
        let _ = (preset, full_prompt);
        return (bin.to_string(), args.to_vec(), None);
    }
    #[cfg(windows)]
    {
        let resolved_bin = if !bin.contains(['\\', '/']) {
            find_on_path(bin).unwrap_or_else(|| bin.to_string())
        } else {
            bin.to_string()
        };
        let lower = resolved_bin.to_ascii_lowercase();
        let is_batch = lower.ends_with(".cmd") || lower.ends_with(".bat");
        let has_newlines = args.iter().any(|a| a.contains(['\r', '\n']));
        if is_batch && has_newlines {
            let p = Path::new(&resolved_bin);
            if let (Some(dir), Ok(raw)) = (p.parent(), std::fs::read_to_string(p)) {
                if let Some((node_bin, script)) = parse_npm_cmd_target(&raw, dir) {
                    if script.is_file() {
                        let mut new_args = Vec::with_capacity(args.len() + 1);
                        new_args.push(script.to_string_lossy().into_owned());
                        new_args.extend(args.iter().cloned());
                        return (node_bin, new_args, None);
                    }
                }
            }
            // Fallback for non-npm batch wrappers on presets that accept stdin prompts.
            if matches!(preset, "agy-cli" | "agy" | "claude" | "codex" | "gemini") {
                let mut filtered = Vec::with_capacity(args.len());
                let mut idx = 0;
                while idx < args.len() {
                    if args[idx] == "-p"
                        && idx + 1 < args.len()
                        && args[idx + 1] == full_prompt
                        && matches!(preset, "agy-cli" | "agy" | "claude" | "gemini")
                    {
                        idx += 2;
                        continue;
                    }
                    if args[idx] == full_prompt {
                        if preset == "codex" {
                            filtered.push("-".to_string());
                        }
                    } else {
                        filtered.push(args[idx].clone());
                    }
                    idx += 1;
                }
                return (resolved_bin, filtered, Some(full_prompt.to_string()));
            }
        }
        (resolved_bin, args.to_vec(), None)
    }
}

/// Read live User & Machine `Path` entries from the Windows Registry (zero subprocesses)
/// so newly installed CLIs (e.g. `agy`, `claude`, `codex`) are discovered on Refresh
/// even when Agora was launched from an older process environment.
#[cfg(windows)]
fn windows_registry_path_dirs() -> Vec<PathBuf> {
    use windows_sys::Win32::System::Registry::{
        RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_EXPAND_SZ,
        RRF_RT_REG_SZ,
    };

    fn read_reg_path(root: HKEY, subkey: &str, value_name: &str) -> Option<String> {
        let sub_w: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
        let val_w: Vec<u16> = value_name.encode_utf16().chain(std::iter::once(0)).collect();
        let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
        let mut size_bytes: u32 = 0;
        let status = unsafe {
            RegGetValueW(
                root,
                sub_w.as_ptr(),
                val_w.as_ptr(),
                flags,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size_bytes,
            )
        };
        if status != 0 || size_bytes < 2 {
            return None;
        }
        let mut buf: Vec<u16> = vec![0u16; (size_bytes as usize / 2) + 2];
        let mut actual_bytes = (buf.len() * 2) as u32;
        let status2 = unsafe {
            RegGetValueW(
                root,
                sub_w.as_ptr(),
                val_w.as_ptr(),
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut core::ffi::c_void,
                &mut actual_bytes,
            )
        };
        if status2 != 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    let mut dirs = Vec::new();
    for (root, subkey) in [
        (HKEY_CURRENT_USER, "Environment"),
        (
            HKEY_LOCAL_MACHINE,
            r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        ),
    ] {
        if let Some(raw) = read_reg_path(root, subkey, "Path") {
            for part in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                dirs.push(PathBuf::from(part));
            }
        }
    }
    dirs
}

/// Search PATH (plus live Windows Registry PATH fallback) for `name`.
/// Pure OS/FS probing — no shell spawning, identical behaviour on Windows / macOS / Linux.
pub(crate) fn find_on_path(name: &str) -> Option<String> {
    let cands = candidate_names(name);
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for cand in &cands {
                let full = dir.join(cand);
                if full.is_file() {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }
    }
    #[cfg(windows)]
    {
        for dir in windows_registry_path_dirs() {
            for cand in &cands {
                let full = dir.join(cand);
                if full.is_file() {
                    return Some(full.to_string_lossy().into_owned());
                }
            }
        }
    }
    None
}

/// Dynamically locate `~/.hermes/bin/hermes(.exe)` if installed outside PATH (no hardcoded user paths).
pub(crate) fn default_hermes_home_bin() -> Option<String> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    let base = PathBuf::from(home).join(".hermes").join("bin");
    for cand in candidate_names("hermes") {
        let p = base.join(cand);
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

/// Whether a `cli_generic` preset natively passes session resume flags (`--resume`/`exec resume`/`--session`).
pub fn preset_supports_resume(preset: &str) -> bool {
    matches!(preset, "agy-cli" | "agy" | "claude" | "codex" | "gemini" | "opencode")
}

/// Probe known paths + PATH for all supported harnesses. Never spawns a shell.
pub fn detect_installed_harnesses() -> Vec<DetectedHarness> {
    PRESETS
        .iter()
        .map(|p| {
            let mut bin_path = p.bin.to_string();
            let mut available = false;

            if p.id == "hermes" {
                if let Some(env_bin) = std::env::var("HERMES_BIN")
                    .ok()
                    .filter(|s| !s.trim().is_empty() && Path::new(s.trim()).is_file())
                {
                    bin_path = env_bin.trim().to_string();
                    available = true;
                } else if let Some(home_bin) = default_hermes_home_bin() {
                    bin_path = home_bin;
                    available = true;
                }
            }
            if !available {
                for kp in p.known_paths {
                    if Path::new(kp).exists() {
                        bin_path = (*kp).to_string();
                        available = true;
                        break;
                    }
                }
            }
            if !available {
                if let Some(found) = find_on_path(p.bin) {
                    bin_path = found;
                    available = true;
                }
            }

            DetectedHarness {
                id: p.id.to_string(),
                display_name: p.display_name.to_string(),
                bin_path,
                available,
                adapter_type: p.adapter_type.to_string(),
                transport: p.transport.to_string(),
            }
        })
        .collect()
}

/// Probe PATH for installed dev toolchains. Pure `std::env` + `Path::is_file()`
/// probing — no shell spawning, identical behaviour on Windows / macOS / Linux.
/// Returns deduplicated lowercase names in a fixed canonical order.
pub fn detect_installed_toolchains() -> Vec<String> {
    // `xcodebuild` only exists on macOS, so the `xcode` entry is conditionally
    // included; every other toolchain is cross-platform.
    #[cfg(target_os = "macos")]
    let probes: &[(&str, &[&str])] = &[
        ("rust", &["cargo"]),
        ("node", &["node"]),
        ("python", &["python3", "python"]),
        ("go", &["go"]),
        ("docker", &["docker"]),
        ("java", &["java"]),
        ("xcode", &["xcodebuild"]),
        ("git", &["git"]),
    ];
    #[cfg(not(target_os = "macos"))]
    let probes: &[(&str, &[&str])] = &[
        ("rust", &["cargo"]),
        ("node", &["node"]),
        ("python", &["python3", "python"]),
        ("go", &["go"]),
        ("docker", &["docker"]),
        ("java", &["java"]),
        ("git", &["git"]),
    ];

    probes
        .iter()
        .filter(|(_, bins)| bins.iter().any(|b| find_on_path(b).is_some()))
        .map(|(name, _)| (*name).to_string())
        .collect()
}

/// Best-effort deletion of a transient or cleared Antigravity (`agy` / `agy-acp`)
/// conversation via `agy conversations clean --yes <id>` so side-channel tasks and
/// cleared rooms do not leave stale conversations on disk.
pub async fn delete_agy_session(bin_override: Option<&str>, session_id: &str) {
    let sid = session_id.trim();
    if sid.is_empty() || sid.starts_with('-') {
        return;
    }
    let bin = bin_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("agy");
    let mut cmd = hidden_tokio_command(bin);
    cmd.args(["conversations", "clean", "--yes", sid])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    match tokio::time::timeout(std::time::Duration::from_secs(10), cmd.status()).await {
        Ok(Ok(status)) if status.success() => {
            tracing::debug!(session_id = %sid, "已自动清理 Antigravity 会话");
        }
        Ok(Ok(status)) => {
            tracing::debug!(session_id = %sid, code = ?status.code(), "清理 Antigravity 会话未成功（可能不存在）");
        }
        Ok(Err(e)) => {
            tracing::debug!(session_id = %sid, error = %e, "启动 agy conversations clean 失败");
        }
        Err(_) => {
            tracing::debug!(session_id = %sid, "清理 Antigravity 会话超时（10s）");
        }
    }
}

/// Built-in preset argument templates (`<prompt>` substituted with the prompt).
/// Backwards-compatible wrapper with default flags (no model/resume/sandbox overrides).
pub fn build_preset_args(preset: &str, prompt: &str) -> Vec<String> {
    match preset {
        "agy-cli" | "agy" => vec![
            "-p".to_string(),
            prompt.to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
        ],
        "claude" => vec![
            "-p".to_string(),
            prompt.to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ],
        "codex" => vec!["exec".to_string(), "--json".to_string(), prompt.to_string()],
        "gemini" => vec![
            "-p".to_string(),
            prompt.to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
        ],
        "opencode" => vec![
            "run".to_string(),
            prompt.to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        "aider" => vec![
            "--yes".to_string(),
            "--message".to_string(),
            prompt.to_string(),
        ],
        _ => Vec::new(),
    }
}

/// R-22A: Rich preset argument builder wiring structured streaming, native session resume,
/// `--model` / reasoning effort pass-through, and true CLI read-only sandboxing aligned with `write_mode`.
pub fn build_preset_args_for_req(
    preset: &str,
    prompt: &str,
    model: Option<&str>,
    reasoning: Option<&str>,
    write_mode: WriteMode,
    resume_session_id: Option<&str>,
) -> Vec<String> {
    let model = model.map(str::trim).filter(|s| !s.is_empty());
    let reasoning = reasoning.map(str::trim).filter(|s| !s.is_empty());
    let resume = resume_session_id.map(str::trim).filter(|s| !s.is_empty());

    match preset {
        "agy-cli" | "agy" => {
            let mut args = vec![
                "-p".to_string(),
                prompt.to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
            ];
            if let Some(sid) = resume {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            if let Some(r) = reasoning {
                args.push("--effort".to_string());
                args.push(r.to_string());
            }
            match write_mode {
                WriteMode::ReadOnly => {
                    args.push("--mode".to_string());
                    args.push("plan".to_string());
                }
                WriteMode::Direct | WriteMode::Worktree => {
                    // Non-interactive `-p` mode has no TTY to answer `request-review` prompts for
                    // `run_command` / tools; `--dangerously-skip-permissions` prevents silent aborts.
                    args.push("--mode".to_string());
                    args.push("accept-edits".to_string());
                    args.push("--dangerously-skip-permissions".to_string());
                }
            }
            args
        }
        "claude" => {
            let mut args = vec![
                "-p".to_string(),
                prompt.to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
            ];
            if let Some(sid) = resume {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            if let Some(r) = reasoning {
                args.push("--effort".to_string());
                args.push(r.to_string());
            }
            // In non-interactive `-p` mode, `acceptEdits` blocks Bash commands because there is
            // no TTY for confirmation; `bypassPermissions` enables unattended execution in
            // Direct/Worktree while `plan` enforces true read-only analysis.
            let perm = match write_mode {
                WriteMode::ReadOnly => "plan",
                WriteMode::Direct | WriteMode::Worktree => "bypassPermissions",
            };
            args.push("--permission-mode".to_string());
            args.push(perm.to_string());
            args
        }
        "codex" => {
            // Codex CLI requires `exec` flags (`--json`, `--sandbox`, `-c`, `-m`) BEFORE `resume <sid>`.
            let mut args = vec!["exec".to_string(), "--json".to_string()];
            let sandbox = match write_mode {
                WriteMode::ReadOnly => "read-only",
                WriteMode::Direct | WriteMode::Worktree => "workspace-write",
            };
            args.push("--sandbox".to_string());
            args.push(sandbox.to_string());
            // Prevent non-interactive stalls/rejections when user's `~/.codex/config.toml`
            // has `approval_policy = "on-request"` or `"untrusted"`.
            args.push("-c".to_string());
            args.push("approval_policy=never".to_string());
            if let Some(m) = model {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            if let Some(r) = reasoning {
                args.push("-c".to_string());
                args.push(format!("model_reasoning_effort={r}"));
            }
            if let Some(sid) = resume {
                args.push("resume".to_string());
                args.push(sid.to_string());
            }
            args.push(prompt.to_string());
            args
        }
        "gemini" => {
            let mut args = vec![
                "-p".to_string(),
                prompt.to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
            ];
            if let Some(sid) = resume {
                args.push("--resume".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            // Headless Gemini CLI defaults to interactive confirmation (blocking tools/writes when
            // stdin is closed); pass `yolo` in Direct/Worktree and `plan` in ReadOnly.
            let approval = match write_mode {
                WriteMode::ReadOnly => "plan",
                WriteMode::Direct | WriteMode::Worktree => "yolo",
            };
            args.push("--approval-mode".to_string());
            args.push(approval.to_string());
            args
        }
        "opencode" => {
            let mut args = vec![
                "run".to_string(),
                prompt.to_string(),
                "--format".to_string(),
                "json".to_string(),
            ];
            if let Some(sid) = resume {
                args.push("--session".to_string());
                args.push(sid.to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args
        }
        "aider" => {
            let mut args = vec!["--yes".to_string()];
            if write_mode == WriteMode::ReadOnly {
                args.push("--chat-mode".to_string());
                args.push("ask".to_string());
            }
            if let Some(m) = model {
                args.push("--model".to_string());
                args.push(m.to_string());
            }
            args.push("--message".to_string());
            args.push(prompt.to_string());
            args
        }
        _ => Vec::new(),
    }
}

/// Substitute `{prompt}` / `{prompt_file}` placeholders in a user-supplied
/// argument template.
pub fn render_args_template(template: &[String], prompt: &str, prompt_file: &str) -> Vec<String> {
    template
        .iter()
        .map(|arg| {
            arg.replace("{prompt_file}", prompt_file)
                .replace("{prompt}", prompt)
        })
        .collect()
}

/// Default executable name for a known preset (`None` for `custom`/unknown).
fn default_bin_for_preset(preset: &str) -> Option<String> {
    match preset {
        "agy-cli" | "agy" => Some("agy".to_string()),
        "claude" | "codex" | "gemini" | "opencode" | "aider" => Some(preset.to_string()),
        _ => None,
    }
}

pub struct GenericCliRunner;

impl AgentRunner for GenericCliRunner {
    fn adapter_type(&self) -> &'static str {
        adapter::CLI_GENERIC
    }

    fn run<'a>(
        &'a self,
        req: RunRequest,
        tx: mpsc::UnboundedSender<AgentEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let cfg = &req.agent.adapter_config;
            let preset = cfg
                .get("preset")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("custom");

            let bin = cfg
                .get("bin_path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .or_else(|| default_bin_for_preset(preset));
            let Some(bin) = bin else {
                let _ = tx.send(AgentEvent::Error {
                    message: format!("cli_generic 预设 `{preset}` 未提供 `bin_path`"),
                });
                return Ok(());
            };

            let args_template: Option<Vec<String>> = cfg.get("args_template").and_then(|v| v.as_array()).map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect()
            });

            let compose_prompt = |body: &str| -> String {
                let mut p = String::new();
                if !req.agent.system_prompt.trim().is_empty() {
                    p.push_str("【角色定位】\n");
                    p.push_str(req.agent.system_prompt.trim());
                    p.push_str("\n\n");
                }
                if req.agent.write_mode == WriteMode::ReadOnly {
                    p.push_str(
                        "【权限约束：只读审查模式】仅可读取与分析代码，禁止修改文件或执行写操作命令。\n\n",
                    );
                }
                if req.anti_sycophancy {
                    p.push_str(
                        "【严格审查约束】禁止空泛赞美；若发现边界条件、并发、性能或安全风险，必须明确指出至少 2 点具体问题。\n\n",
                    );
                }
                p.push_str(body);
                p.push_str(crate::runner::GROUP_CHAT_MENTION_RULES);
                p
            };

            let mut active_resume: Option<String> = if args_template.is_none()
                && preset_supports_resume(preset)
            {
                req.agent
                    .external_session_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
            } else {
                None
            };
            let mut active_body = req.prompt.clone();

            for attempt in 0..2u8 {
                let full_prompt = compose_prompt(&active_body);
                let _ = tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Thinking,
                    label: if attempt == 0 {
                        format!("正在通过 {preset} 构建任务上下文")
                    } else {
                        format!("{preset} 会话续接失败，自动切换冷启动重试...")
                    },
                });

                // Materialize a temp prompt file only when the template references it.
                let mut prompt_path: Option<PathBuf> = None;
                let args: Vec<String> = match &args_template {
                    Some(tpl) => {
                        if tpl.iter().any(|a| a.contains("{prompt_file}")) {
                            let p = std::env::temp_dir().join(format!(
                                "agora_generic_prompt_{}.txt",
                                uuid::Uuid::new_v4()
                            ));
                            tokio::fs::write(&p, full_prompt.as_bytes())
                                .await
                                .with_context(|| format!("write temp prompt file {}", p.display()))?;
                            prompt_path = Some(p.clone());
                            render_args_template(tpl, &full_prompt, &p.to_string_lossy())
                        } else {
                            render_args_template(tpl, &full_prompt, "")
                        }
                    }
                    None => {
                        let mut a = build_preset_args_for_req(
                            preset,
                            &full_prompt,
                            req.agent.model.as_deref(),
                            req.agent.reasoning.as_deref(),
                            req.agent.write_mode,
                            active_resume.as_deref(),
                        );
                        let is_ephemeral = active_resume.is_none()
                            && req
                                .agent
                                .adapter_config
                                .get("ephemeral")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                        if is_ephemeral {
                            if preset.eq_ignore_ascii_case("codex")
                                && a.first().map(String::as_str) == Some("exec")
                            {
                                // Keep isolated side-channel runs (auto-summary, /compact, skill distillation)
                                // from persisting Codex session files to disk.
                                a.insert(1, "--ephemeral".to_string());
                            } else if preset.eq_ignore_ascii_case("claude") {
                                // Keep isolated side-channel Claude CLI runs from persisting sessions.
                                a.push("--no-session-persistence".to_string());
                            }
                        }
                        a
                    }
                };

                let (spawn_bin, spawn_args, stdin_prompt) =
                    resolve_windows_spawn(&bin, &args, preset, &full_prompt);

                let mut cmd = hidden_tokio_command(&spawn_bin);
                cmd.args(&spawn_args)
                    .current_dir(&req.cwd)
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());
                if stdin_prompt.is_some() {
                    cmd.stdin(std::process::Stdio::piped());
                } else {
                    cmd.stdin(std::process::Stdio::null());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = remove_prompt(prompt_path.as_ref()).await;
                        let _ = tx.send(AgentEvent::Error {
                            message: format!("无法启动 {preset} ({spawn_bin}): {e}"),
                        });
                        return Err(e.into());
                    }
                };
                if let Some(prompt_text) = stdin_prompt {
                    if let Some(mut child_stdin) = child.stdin.take() {
                        tokio::spawn(async move {
                            let _ = child_stdin.write_all(prompt_text.as_bytes()).await;
                            let _ = child_stdin.shutdown().await;
                        });
                    }
                }

                // Bind the tree to a Windows Job Object / Unix Process Group so Stop kills descendants.
                #[cfg(windows)]
                let _job_guard = match crate::runner::WindowsJobGuard::new() {
                    Ok(g) => {
                        if let Some(pid) = child.id() {
                            if let Err(e) = g.assign_pid(pid) {
                                tracing::warn!("CLI 子进程绑定 Job Object 失败 (pid={pid}): {e}");
                            }
                        }
                        Some(g)
                    }
                    Err(e) => {
                        tracing::warn!("创建 Windows Job Object 失败: {e}");
                        None
                    }
                };
                #[cfg(unix)]
                let _pgid_guard = child.id().map(crate::runner::UnixProcessGroupGuard::new);

                let _ = tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Working,
                    label: format!("{preset} 正在执行任务"),
                });

                let stdout = child.stdout.take().expect("piped stdout");
                // Drain stderr concurrently, keeping a rolling tail of the last 4096 bytes.
                let stderr_task = child.stderr.take().map(|stderr| {
                    tokio::spawn(async move {
                        let mut lines = BufReader::new(stderr).lines();
                        let mut buf = String::new();
                        while let Ok(Some(l)) = lines.next_line().await {
                            crate::runner::append_rolling_tail(&mut buf, &l, 4096);
                        }
                        buf
                    })
                });
                let mut lines = BufReader::new(stdout).lines();

                let mut accumulated = String::new();
                let mut final_text: Option<String> = None;
                let mut exact_usage = false;

                let hard_budget_secs = req.run_budget_secs;
                let idle_limit_secs = req.idle_timeout_secs;
                let tool_idle_limit_secs = req.tool_idle_timeout_secs;
                let started_at = tokio::time::Instant::now();
                let mut last_activity_at = started_at;
                let mut tool_steps: usize = 0;
                let mut last_activity_label: Option<String> = None;
                let mut in_tool_call = false;
                let mut warned_idle = false;
                let mut warned_budget = false;
                let mut stuck_tracker = crate::runner::StuckLoopTracker::default();
                let mut stuck_tripped = false;
                let far_future = std::time::Duration::from_secs(86400 * 365);

                let hard_deadline = tokio::time::sleep(if hard_budget_secs > 0 {
                    std::time::Duration::from_secs(hard_budget_secs)
                } else {
                    far_future
                });
                tokio::pin!(hard_deadline);
                let idle_deadline = tokio::time::sleep(if idle_limit_secs > 0 {
                    std::time::Duration::from_secs(idle_limit_secs)
                } else {
                    far_future
                });
                tokio::pin!(idle_deadline);

                loop {
                    tokio::select! {
                        biased;
                        _ = &mut hard_deadline => {
                            if hard_budget_secs == 0 {
                                hard_deadline.as_mut().reset(tokio::time::Instant::now() + far_future);
                                continue;
                            }
                            if req.timeout_action == crate::models::TimeoutAction::HardAbort {
                                if let Some(h) = stderr_task.as_ref() { h.abort(); }
                                let _ = child.kill().await;
                                let msg = crate::runner::format_timeout_error(
                                    false,
                                    hard_budget_secs,
                                    started_at.elapsed().as_secs(),
                                    tool_steps,
                                    last_activity_label.as_deref(),
                                    last_activity_at.elapsed().as_secs(),
                                );
                                tracing::error!(
                                    agent = %req.agent.handle,
                                    preset,
                                    hard_budget_secs,
                                    tool_steps,
                                    last_activity = %last_activity_label.as_deref().unwrap_or("等待模型首个响应"),
                                    "{msg}"
                                );
                                let _ = tx.send(AgentEvent::Error { message: msg });
                                let _ = remove_prompt(prompt_path.as_ref()).await;
                                return Ok(());
                            }
                            if !warned_budget {
                                warned_budget = true;
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    preset,
                                    hard_budget_secs,
                                    "CLI 长任务超过参考预算（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已运行超过 {} 分钟（软提醒 · 未中止，可随时手动停止）",
                                        hard_budget_secs / 60
                                    ),
                                });
                            }
                            hard_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(600));
                        }
                        _ = &mut idle_deadline => {
                            let in_work = in_tool_call || tool_steps > 0;
                            let active_idle_limit = if in_work {
                                tool_idle_limit_secs
                            } else {
                                idle_limit_secs
                            };
                            if active_idle_limit == 0 {
                                idle_deadline.as_mut().reset(tokio::time::Instant::now() + far_future);
                                continue;
                            }
                            let should_hard_abort = match req.timeout_action {
                                crate::models::TimeoutAction::HardAbort => true,
                                crate::models::TimeoutAction::FirstTokenOnly => !in_work,
                                crate::models::TimeoutAction::SoftWarn => false,
                            };
                            if should_hard_abort {
                                if let Some(h) = stderr_task.as_ref() { h.abort(); }
                                let _ = child.kill().await;
                                let is_idle = hard_budget_secs == 0
                                    || started_at.elapsed() < std::time::Duration::from_secs(hard_budget_secs);
                                let msg = crate::runner::format_timeout_error(
                                    is_idle,
                                    if is_idle { active_idle_limit } else { hard_budget_secs },
                                    started_at.elapsed().as_secs(),
                                    tool_steps,
                                    last_activity_label.as_deref(),
                                    last_activity_at.elapsed().as_secs(),
                                );
                                tracing::error!(
                                    agent = %req.agent.handle,
                                    preset,
                                    idle_limit_secs = active_idle_limit,
                                    in_tool_call,
                                    hard_budget_secs,
                                    tool_steps,
                                    last_activity = %last_activity_label.as_deref().unwrap_or("等待模型首个响应"),
                                    "{msg}"
                                );
                                let _ = tx.send(AgentEvent::Error { message: msg });
                                let _ = remove_prompt(prompt_path.as_ref()).await;
                                return Ok(());
                            }
                            if !warned_idle {
                                warned_idle = true;
                                let silent = last_activity_at.elapsed().as_secs();
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    preset,
                                    silent,
                                    active_idle_limit,
                                    "CLI 任务静默等待中（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已静默 {}s · 可能正在等待后台任务（未中止）",
                                        silent
                                    ),
                                });
                            }
                            idle_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(300));
                        }
                        _ = crate::runner::wait_for_cancel(&mut cancel) => {
                            if let Some(h) = stderr_task.as_ref() { h.abort(); }
                            let _ = child.kill().await;
                            let _ = tx.send(AgentEvent::Error {
                                message: "任务已被用户中止".to_string(),
                            });
                            let _ = remove_prompt(prompt_path.as_ref()).await;
                            return Ok(());
                        }
                        next = lines.next_line() => {
                            match next {
                                Ok(Some(line)) => {
                                    if !line.trim().is_empty() {
                                        last_activity_at = tokio::time::Instant::now();
                                        warned_idle = false;
                                        let active_limit = if in_tool_call || tool_steps > 0 {
                                            tool_idle_limit_secs
                                        } else {
                                            idle_limit_secs
                                        };
                                        idle_deadline.as_mut().reset(
                                            last_activity_at
                                                + if active_limit > 0 {
                                                    std::time::Duration::from_secs(active_limit)
                                                } else {
                                                    far_future
                                                },
                                        );
                                    }
                                    let is_plain_text = !line.trim_start().starts_with('{');
                                    for ev in parse_stream_json_events(&line) {
                                        match ev {
                                            StreamLine::SessionId(sid) => {
                                                let _ = tx.send(AgentEvent::SessionId { session_id: sid });
                                            }
                                            StreamLine::ToolUse { tool, summary } => {
                                                tool_steps += 1;
                                                in_tool_call = true;
                                                idle_deadline.as_mut().reset(
                                                    last_activity_at
                                                        + if tool_idle_limit_secs > 0 {
                                                            std::time::Duration::from_secs(tool_idle_limit_secs)
                                                        } else {
                                                            far_future
                                                        },
                                                );
                                                let short: String = summary.chars().take(60).collect();
                                                last_activity_label = Some(format!("[{tool}] {short}"));
                                                let stuck_hit = stuck_tracker.record(&tool, &summary);
                                                let _ = tx.send(AgentEvent::ToolUse { tool, summary });
                                                if let Some((streak, desc)) = stuck_hit {
                                                    stuck_tripped = true;
                                                    let _ = child.kill().await;
                                                    let _ = tx.send(AgentEvent::DecisionRequested {
                                                        reason: format!(
                                                            "检测到 @{} 连续 {streak} 次重复执行相同工具操作，已暂停防空转：{desc}",
                                                            req.agent.handle
                                                        ),
                                                        options: vec![
                                                            crate::models::DecisionOption {
                                                                id: "retry".to_string(),
                                                                label: "人工补充提示后继续".to_string(),
                                                                detail: "在下方输入框给出新方向或约束".to_string(),
                                                                recommended: true,
                                                            },
                                                            crate::models::DecisionOption {
                                                                id: "stop".to_string(),
                                                                label: "中止当前任务".to_string(),
                                                                detail: "保持现状交由人工接管".to_string(),
                                                                recommended: false,
                                                            },
                                                        ],
                                                    });
                                                    break;
                                                }
                                            }
                                            StreamLine::ToolError { message, .. } => {
                                                tool_steps += 1;
                                                in_tool_call = false;
                                                let short: String = message.chars().take(60).collect();
                                                last_activity_label = Some(format!("[error] {short}"));
                                                let _ = tx.send(AgentEvent::ToolUse {
                                                    tool: "error".to_string(),
                                                    summary: message.chars().take(120).collect(),
                                                });
                                            }
                                            StreamLine::TextDelta(t) => {
                                                if last_activity_label.is_none() {
                                                    last_activity_label = Some("流式输出文本中".to_string());
                                                }
                                                if is_plain_text {
                                                    if !accumulated.is_empty() && !accumulated.ends_with('\n') {
                                                        accumulated.push('\n');
                                                    }
                                                    accumulated.push_str(&line);
                                                    accumulated.push('\n');
                                                    let _ = tx.send(AgentEvent::TextDelta {
                                                        text: format!("{line}\n"),
                                                    });
                                                } else {
                                                    accumulated.push_str(&t);
                                                    let _ = tx.send(AgentEvent::TextDelta { text: t });
                                                }
                                            }
                                            StreamLine::FinalText(t) => {
                                                final_text = Some(t);
                                            }
                                            StreamLine::Usage { input, output, cost_usd } => {
                                                exact_usage = true;
                                                let cost = cost_usd.unwrap_or_else(|| {
                                                    ((input + output) as f64 / 1000.0) * FALLBACK_COST_PER_1K
                                                });
                                                let _ = tx.send(AgentEvent::Usage {
                                                    input_tokens: input,
                                                    output_tokens: output,
                                                    cost_usd: cost,
                                                    source: "stream_json".to_string(),
                                                });
                                            }
                                            StreamLine::Ignored => {}
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    let _ = tx.send(AgentEvent::Error {
                                        message: format!("读取输出流失败: {e}"),
                                    });
                                    break;
                                }
                            }
                        }
                    }
                }

                let status = child.wait().await;
                let stderr_tail = match stderr_task {
                    Some(h) => tokio::time::timeout(std::time::Duration::from_secs(3), h)
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or_default(),
                    None => String::new(),
                };
                let _ = remove_prompt(prompt_path.as_ref()).await;

                if stuck_tripped {
                    return Ok(());
                }

                let has_structured_final = final_text.is_some();
                let reply = final_text.unwrap_or(accumulated).trim().to_string();

                // Self-healing `--resume` fallback: if a resumed turn failed cleanly with no reply,
                // clear stored session_id and retry once with full cold-start context.
                let failed_resume = attempt == 0
                    && active_resume.is_some()
                    && reply.is_empty()
                    && status.as_ref().map(|s| !s.success()).unwrap_or(false);
                if failed_resume {
                    tracing::warn!(
                        agent = %req.agent.handle,
                        preset,
                        "CLI --resume 失败，清除会话 ID 并切换完整冷启动上下文重试: {}",
                        stderr_tail.trim()
                    );
                    let _ = tx.send(AgentEvent::SessionId {
                        session_id: String::new(),
                    });
                    active_resume = None;
                    if let Some(ref fallback) = req.cold_start_fallback_prompt {
                        active_body = fallback.clone();
                    }
                    continue;
                }

                if !exact_usage {
                    let est_in = (full_prompt.chars().count() as i64 / 3).max(1);
                    let est_out = (reply.chars().count() as i64 / 3).max(1);
                    let cost = ((est_in + est_out) as f64 / 1000.0) * FALLBACK_COST_PER_1K;
                    let _ = tx.send(AgentEvent::Usage {
                        input_tokens: est_in,
                        output_tokens: est_out,
                        cost_usd: cost,
                        source: "estimate".to_string(),
                    });
                }

                if let Ok(st) = status {
                    if !st.success() && (!has_structured_final || reply.is_empty()) {
                        let detail = if !stderr_tail.trim().is_empty() {
                            stderr_tail.trim().to_string()
                        } else {
                            reply
                        };
                        let msg = if detail.is_empty() {
                            format!("{preset} 异常退出 (code: {:?})", st.code())
                        } else {
                            format!("{preset} 异常退出 (code: {:?}): {}", st.code(), detail)
                        };
                        tracing::error!("@{} {msg}", req.agent.handle);
                        let _ = tx.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }
                }

                if reply.is_empty() {
                    let detail = stderr_tail.trim();
                    let msg = if !detail.is_empty() {
                        format!(
                            "{preset} 结束但未输出回复（已执行 {tool_steps} 步）：{detail}"
                        )
                    } else if tool_steps > 0 {
                        format!(
                            "{preset} 在执行 {tool_steps} 步工具后提前结束且未输出正文（可能是权限校验或工具被拒绝；建议切换为 ACP 长连接）"
                        )
                    } else {
                        format!(
                            "{preset} 正常退出但未输出任何回复内容（建议检查登录态或切换为 ACP 长连接）"
                        )
                    };
                    tracing::warn!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                    let _ = tx.send(AgentEvent::StatusChanged {
                        status: AgentStatus::Idle,
                        label: "空闲".to_string(),
                    });
                    return Ok(());
                }

                // Avoid duplicate double-posting: emit EITHER a DecisionCard OR a normal FinalReply.
                if let Some((reason, options)) = extract_escalation(&reply) {
                    let _ = tx.send(AgentEvent::DecisionRequested {
                        reason: if reply.len() > reason.len() {
                            reply.clone()
                        } else {
                            reason
                        },
                        options,
                    });
                } else {
                    let mentions = parse_mentions(&reply);
                    let _ = tx.send(AgentEvent::FinalReply {
                        summary: reply,
                        mentions,
                    });
                }
                let _ = tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Idle,
                    label: "空闲".to_string(),
                });
                return Ok(());
            }
            Ok(())
        })
    }
}

async fn remove_prompt(path: Option<&PathBuf>) {
    if let Some(p) = path {
        let _ = tokio::fs::remove_file(p).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_all_six_harnesses_in_order() {
        let found = detect_installed_harnesses();
        assert_eq!(found.len(), PRESETS.len());
        let ids: Vec<&str> = found.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "hermes",
                "agy-acp",
                "claude-acp",
                "codex-acp",
                "gemini-acp",
                "opencode-acp",
                "kiro-acp",
                "cursor-acp",
                "claude",
                "codex",
                "aider"
            ]
        );
        for (h, p) in found.iter().zip(PRESETS.iter()) {
            assert!(!h.display_name.is_empty());
            assert!(!h.bin_path.is_empty());
            assert_eq!(h.adapter_type, p.adapter_type);
            assert_eq!(h.transport, p.transport);
            // When unavailable, bin_path must fall back to the preset binary name.
            if !h.available {
                assert_eq!(h.bin_path, p.bin);
            }
        }
    }

    #[test]
    fn detects_toolchains_deduped_lowercase_no_panic() {
        let found = detect_installed_toolchains();
        // No panics; every name is lowercase and unique.
        let mut seen = std::collections::HashSet::new();
        for name in &found {
            assert_eq!(*name, name.to_ascii_lowercase(), "name must be lowercase");
            assert!(seen.insert(name.clone()), "duplicate toolchain name: {name}");
        }
        // Names must come from the canonical whitelist, in order.
        #[cfg(target_os = "macos")]
        let expected = vec![
            "rust", "node", "python", "go", "docker", "java", "xcode", "git",
        ];
        #[cfg(not(target_os = "macos"))]
        let expected = vec![
            "rust", "node", "python", "go", "docker", "java", "git",
        ];
        for name in &found {
            assert!(expected.contains(&name.as_str()), "unexpected toolchain: {name}");
        }
        let order: Vec<usize> = found
            .iter()
            .map(|n| expected.iter().position(|e| *e == n.as_str()).unwrap())
            .collect();
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "toolchains must preserve canonical order"
        );
    }

    #[test]
    fn builds_preset_args() {
        let p = "hello world";
        assert_eq!(
            build_preset_args("claude", p),
            vec!["-p", "hello world", "--output-format", "stream-json", "--verbose"]
        );
        assert_eq!(build_preset_args("codex", p), vec!["exec", "--json", "hello world"]);
        assert_eq!(
            build_preset_args("gemini", p),
            vec!["-p", "hello world", "--output-format", "stream-json"]
        );
        assert_eq!(
            build_preset_args("opencode", p),
            vec!["run", "hello world", "--format", "json"]
        );
        assert_eq!(
            build_preset_args("aider", p),
            vec!["--yes", "--message", "hello world"]
        );
        assert!(build_preset_args("custom", p).is_empty());
        assert!(build_preset_args("unknown", p).is_empty());
    }

    #[test]
    fn builds_rich_preset_args_with_resume_model_and_readonly_sandbox() {
        let claude = build_preset_args_for_req(
            "claude",
            "audit",
            Some("claude-sonnet-4-5"),
            None,
            WriteMode::ReadOnly,
            Some("sess-123"),
        );
        assert_eq!(
            claude,
            vec![
                "-p",
                "audit",
                "--output-format",
                "stream-json",
                "--verbose",
                "--resume",
                "sess-123",
                "--model",
                "claude-sonnet-4-5",
                "--permission-mode",
                "plan"
            ]
        );

        let claude_rw = build_preset_args_for_req(
            "claude",
            "fix",
            None,
            Some("high"),
            WriteMode::Direct,
            None,
        );
        assert!(claude_rw.contains(&"--effort".to_string()));
        assert!(claude_rw.contains(&"high".to_string()));
        assert!(claude_rw.contains(&"--permission-mode".to_string()));
        assert!(claude_rw.contains(&"bypassPermissions".to_string()));

        let codex = build_preset_args_for_req(
            "codex",
            "fix bug",
            Some("o3"),
            Some("high"),
            WriteMode::Direct,
            Some("thr-9"),
        );
        assert_eq!(
            codex,
            vec![
                "exec",
                "--json",
                "--sandbox",
                "workspace-write",
                "-c",
                "approval_policy=never",
                "-m",
                "o3",
                "-c",
                "model_reasoning_effort=high",
                "resume",
                "thr-9",
                "fix bug"
            ]
        );

        let gemini_ro = build_preset_args_for_req(
            "gemini",
            "review",
            Some("gemini-2.5-pro"),
            None,
            WriteMode::ReadOnly,
            Some("gem-1"),
        );
        assert!(gemini_ro.contains(&"--resume".to_string()));
        assert!(gemini_ro.contains(&"--approval-mode".to_string()));
        assert!(gemini_ro.contains(&"plan".to_string()));

        let gemini_rw = build_preset_args_for_req(
            "gemini",
            "fix",
            None,
            None,
            WriteMode::Direct,
            None,
        );
        assert!(gemini_rw.contains(&"--approval-mode".to_string()));
        assert!(gemini_rw.contains(&"yolo".to_string()));

        assert!(preset_supports_resume("agy-cli"));
        assert!(preset_supports_resume("claude"));
        assert!(preset_supports_resume("codex"));
        assert!(preset_supports_resume("gemini"));
        assert!(preset_supports_resume("opencode"));
        assert!(!preset_supports_resume("aider"));

        let agy_ro = build_preset_args_for_req(
            "agy-cli",
            "audit",
            Some("gemini-neon"),
            Some("high"),
            WriteMode::ReadOnly,
            Some("conv-9"),
        );
        assert_eq!(
            agy_ro,
            vec![
                "-p",
                "audit",
                "--output-format",
                "stream-json",
                "--resume",
                "conv-9",
                "--model",
                "gemini-neon",
                "--effort",
                "high",
                "--mode",
                "plan"
            ]
        );
        let agy_rw = build_preset_args_for_req(
            "agy-cli",
            "fix",
            None,
            None,
            WriteMode::Direct,
            None,
        );
        assert!(agy_rw.contains(&"--dangerously-skip-permissions".to_string()));
        assert!(agy_rw.contains(&"accept-edits".to_string()));
    }

    #[test]
    fn parses_claude_codex_and_gemini_stream_json_events() {
        let claude_init = r#"{"type":"system","subtype":"init","session_id":"c-sess-1"}"#;
        assert_eq!(
            parse_stream_json_events(claude_init),
            vec![StreamLine::SessionId("c-sess-1".into())]
        );

        let claude_asst = r#"{"type":"assistant","session_id":"c-sess-1","message":{"content":[{"type":"tool_use","name":"Read","input":{"path":"src/main.rs"}},{"type":"text","text":"checked"}]}}"#;
        let evs = parse_stream_json_events(claude_asst);
        assert!(evs.iter().any(|e| matches!(e, StreamLine::ToolUse { tool, .. } if tool == "Read")));
        assert!(evs.iter().any(|e| matches!(e, StreamLine::TextDelta(t) if t == "checked")));

        let codex_thr = r#"{"type":"thread.started","thread_id":"codex-thr-7"}"#;
        assert_eq!(
            parse_stream_json_events(codex_thr),
            vec![StreamLine::SessionId("codex-thr-7".into())]
        );
        let codex_msg = r#"{"type":"item.completed","item":{"type":"agent_message","text":"All green"}}"#;
        assert_eq!(
            parse_stream_json_events(codex_msg),
            vec![StreamLine::FinalText("All green".into())]
        );
        let codex_usage = r#"{"type":"turn.completed","usage":{"input_tokens":120,"output_tokens":45}}"#;
        assert_eq!(
            parse_stream_json_events(codex_usage),
            vec![StreamLine::Usage { input: 120, output: 45, cost_usd: None }]
        );

        let gem_msg = r#"{"type":"message","role":"assistant","content":"hi from gemini","delta":true}"#;
        assert_eq!(
            parse_stream_json_events(gem_msg),
            vec![StreamLine::TextDelta("hi from gemini".into())]
        );

        // OpenCode `opencode run --format json` nested `part` + camelCase `sessionID` envelopes
        let oc_text = r#"{"type":"text","sessionID":"ses_oc_1","part":{"type":"text","text":"hello from opencode"}}"#;
        let oc_evs = parse_stream_json_events(oc_text);
        assert!(oc_evs.contains(&StreamLine::SessionId("ses_oc_1".into())));
        assert!(oc_evs.contains(&StreamLine::TextDelta("hello from opencode".into())));

        let oc_tool = r#"{"type":"tool_use","sessionID":"ses_oc_1","part":{"tool":"bash","state":{"title":"Run tests","input":{"command":"cargo test"}}}}"#;
        let oc_tool_evs = parse_stream_json_events(oc_tool);
        assert!(oc_tool_evs.iter().any(|e| matches!(e, StreamLine::ToolUse { tool, summary } if tool == "bash" && summary == "Run tests")));

        let oc_finish = r#"{"type":"step_finish","sessionID":"ses_oc_1","part":{"cost":0.012,"tokens":{"input":500,"output":120}}}"#;
        let oc_fin_evs = parse_stream_json_events(oc_finish);
        assert!(oc_fin_evs.contains(&StreamLine::Usage {
            input: 500,
            output: 120,
            cost_usd: Some(0.012)
        }));

        // Real Antigravity CLI (`agy -p ... --output-format stream-json`) envelopes
        let agy_init = r#"{"event":"init","conversation_id":"conv-agy-1","init":{"cwd":"H:\\agora"}}"#;
        assert_eq!(
            parse_stream_json_events(agy_init),
            vec![StreamLine::SessionId("conv-agy-1".into())]
        );
        let agy_delta = r#"{"event":"step_update","step_update":{"conversation_id":"conv-agy-1","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"OK"}}"#;
        let agy_delta_evs = parse_stream_json_events(agy_delta);
        assert!(agy_delta_evs.iter().any(|e| matches!(e, StreamLine::TextDelta(t) if t == "OK")));
        let agy_res = r#"{"event":"result","result":{"conversation_id":"conv-agy-1","status":"SUCCESS","response":"OK\n","usage":{"input_tokens":15949,"output_tokens":23}}}"#;
        let agy_res_evs = parse_stream_json_events(agy_res);
        assert!(agy_res_evs.iter().any(|e| matches!(e, StreamLine::SessionId(s) if s == "conv-agy-1")));
        assert!(agy_res_evs.iter().any(|e| matches!(e, StreamLine::Usage { input: 15949, output: 23, .. })));
        assert!(agy_res_evs.iter().any(|e| matches!(e, StreamLine::FinalText(t) if t == "OK\n")));
    }

    #[test]
    fn renders_arg_template_placeholders() {
        let tpl = vec![
            "-p".to_string(),
            "{prompt}".to_string(),
            "--file".to_string(),
            "{prompt_file}".to_string(),
        ];
        let out = render_args_template(&tpl, "hi there", r"C:\tmp\p.txt");
        assert_eq!(
            out,
            vec!["-p", "hi there", "--file", r"C:\tmp\p.txt"]
        );
    }

    #[test]
    fn parses_npm_cmd_wrapper_target() {
        let cmd = r#"@ECHO off
"%_prog%"  "%dp0%\node_modules\@anthropic-ai\claude-code\cli.js" %*
"#;
        let parsed = parse_npm_cmd_target(cmd, Path::new(r"C:\npm"));
        let (_, script) = parsed.expect("should parse npm .cmd js target");
        assert!(script
            .to_string_lossy()
            .ends_with(r"node_modules\@anthropic-ai\claude-code\cli.js"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_candidates_prefer_exe_and_cmd_before_bare_shim() {
        let cands = candidate_names("claude");
        assert_eq!(cands, vec!["claude.exe", "claude.cmd", "claude.bat", "claude"]);
    }
}
