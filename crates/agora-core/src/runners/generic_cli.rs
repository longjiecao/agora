//! Generic CLI harness runner (`cli_generic`).
//!
//! Runs any agent CLI (Claude Code, Codex, Gemini CLI, OpenCode, Aider, or a
//! custom binary) as a subprocess: drains stdout+stderr concurrently so the OS
//! pipe buffers can never deadlock the child, enforces `run_budget_secs` + the
//! cancel watch channel, binds a Windows Job Object so Stop/Drop kills the whole
//! tree, and parses stream-json when the CLI emits it (plain text otherwise).

use crate::models::{adapter, parse_mentions, AgentStatus};
use crate::proc::hidden_tokio_command;
use crate::runner::{AgentEvent, AgentRunner, BoxFuture, RunRequest};
use crate::runners::hermes::{extract_escalation, parse_stream_json_line, StreamLine};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, BufReader};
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
}

struct PresetDef {
    id: &'static str,
    bin: &'static str,
    display_name: &'static str,
    known_paths: &'static [&'static str],
}

const PRESETS: &[PresetDef] = &[
    PresetDef {
        id: "hermes",
        bin: "hermes",
        display_name: "Hermes CLI",
        known_paths: &[r"G:\Hermes\hermes-agent\.hermes\bin\hermes"],
    },
    PresetDef {
        id: "claude",
        bin: "claude",
        display_name: "Claude Code",
        known_paths: &[],
    },
    PresetDef {
        id: "codex",
        bin: "codex",
        display_name: "Codex CLI",
        known_paths: &[],
    },
    PresetDef {
        id: "gemini",
        bin: "gemini",
        display_name: "Gemini CLI",
        known_paths: &[],
    },
    PresetDef {
        id: "opencode",
        bin: "opencode",
        display_name: "OpenCode",
        known_paths: &[],
    },
    PresetDef {
        id: "aider",
        bin: "aider",
        display_name: "Aider",
        known_paths: &[],
    },
];

/// Candidate executable names for `name` on this platform (`.exe`/`.cmd`/`.bat`
/// are probed on Windows, mirroring `CreateProcess`'s own resolution order).
fn candidate_names(name: &str) -> Vec<String> {
    #[cfg(windows)]
    {
        vec![
            name.to_string(),
            format!("{name}.exe"),
            format!("{name}.cmd"),
            format!("{name}.bat"),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![name.to_string()]
    }
}

/// Search PATH for `name`. Pure `std::env` + `Path::is_file()` — no `where`/`which`
/// shell spawning, identical behaviour on Windows / macOS / Linux.
fn find_on_path(name: &str) -> Option<String> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        for cand in candidate_names(name) {
            let full = dir.join(&cand);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Probe known paths + PATH for all supported harnesses. Never spawns a shell.
pub fn detect_installed_harnesses() -> Vec<DetectedHarness> {
    PRESETS
        .iter()
        .map(|p| {
            let mut bin_path = p.bin.to_string();
            let mut available = false;

            for kp in p.known_paths {
                if Path::new(kp).exists() {
                    bin_path = (*kp).to_string();
                    available = true;
                    break;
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

/// Built-in preset argument templates (`<prompt>` substituted with the prompt).
pub fn build_preset_args(preset: &str, prompt: &str) -> Vec<String> {
    match preset {
        "claude" => vec![
            "-p".to_string(),
            prompt.to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
        ],
        "codex" => vec!["exec".to_string(), prompt.to_string()],
        "gemini" => vec!["-p".to_string(), prompt.to_string()],
        "opencode" => vec!["run".to_string(), prompt.to_string()],
        "aider" => vec![
            "--yes".to_string(),
            "--message".to_string(),
            prompt.to_string(),
        ],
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

            // Full prompt: role + anti-sycophancy + task + collaboration guardrails.
            let mut full_prompt = String::new();
            if !req.agent.system_prompt.trim().is_empty() {
                full_prompt.push_str("【角色定位】\n");
                full_prompt.push_str(req.agent.system_prompt.trim());
                full_prompt.push_str("\n\n");
            }
            if req.anti_sycophancy {
                full_prompt.push_str(
                    "【严格审查约束】禁止空泛赞美；若发现边界条件、并发、性能或安全风险，必须明确指出至少 2 点具体问题。\n\n",
                );
            }
            full_prompt.push_str(&req.prompt);
            full_prompt.push_str(
                "\n\n【协作规范】若遇到根本性需求歧义、权限受限或无法独立解决的阻塞，请在回复中明确 @human 说明卡点与可选方案。最终回复控制在 500 字以内。",
            );

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Thinking,
                label: format!("正在通过 {preset} 构建任务上下文"),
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
                None => build_preset_args(preset, &full_prompt),
            };

            let mut cmd = hidden_tokio_command(&bin);
            cmd.args(&args)
                .current_dir(&req.cwd)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());

            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    let _ = remove_prompt(prompt_path.as_ref()).await;
                    let _ = tx.send(AgentEvent::Error {
                        message: format!("无法启动 {preset} ({bin}): {e}"),
                    });
                    return Err(e.into());
                }
            };

            // Bind the tree to a Windows Job Object / Unix Process Group so Stop kills descendants.
            #[cfg(windows)]
            let _job_guard = match crate::runner::WindowsJobGuard::new() {
                Ok(g) => {
                    if let Some(pid) = child.id() {
                        let _ = g.assign_pid(pid);
                    }
                    Some(g)
                }
                Err(_) => None,
            };
            #[cfg(unix)]
            let _pgid_guard = child.id().map(crate::runner::UnixProcessGroupGuard::new);

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Working,
                label: format!("{preset} 正在执行任务"),
            });

            let stdout = child.stdout.take().expect("piped stdout");
            // Drain stderr concurrently so the OS pipe buffer can never fill and deadlock.
            let stderr_task = child.stderr.take().map(|stderr| {
                tokio::spawn(async move {
                    let mut lines = BufReader::new(stderr).lines();
                    let mut buf = String::new();
                    while let Ok(Some(l)) = lines.next_line().await {
                        if buf.len() < 2048 {
                            buf.push_str(&l);
                            buf.push('\n');
                        }
                    }
                    buf
                })
            });
            let mut lines = BufReader::new(stdout).lines();

            let mut accumulated = String::new();
            let mut final_text: Option<String> = None;
            let mut exact_usage = false;

            let deadline =
                tokio::time::sleep(std::time::Duration::from_secs(req.run_budget_secs.max(1)));
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    _ = &mut deadline => {
                        let _ = child.kill().await;
                        let _ = tx.send(AgentEvent::Error {
                            message: format!("任务超过预算时长 ({}s)，已自动熔断", req.run_budget_secs),
                        });
                        let _ = remove_prompt(prompt_path.as_ref()).await;
                        return Ok(());
                    }
                    _ = cancel.changed() => {
                        if *cancel.borrow() {
                            let _ = child.kill().await;
                            let _ = tx.send(AgentEvent::Error {
                                message: "任务已被用户中止".to_string(),
                            });
                            let _ = remove_prompt(prompt_path.as_ref()).await;
                            return Ok(());
                        }
                    }
                    next = lines.next_line() => {
                        match next {
                            Ok(Some(line)) => {
                                match parse_stream_json_line(&line) {
                                    StreamLine::SessionId(sid) => {
                                        let _ = tx.send(AgentEvent::SessionId { session_id: sid });
                                    }
                                    StreamLine::ToolUse { tool, summary } => {
                                        let _ = tx.send(AgentEvent::ToolUse { tool, summary });
                                    }
                                    StreamLine::ToolError { message, .. } => {
                                        let _ = tx.send(AgentEvent::ToolUse {
                                            tool: "error".to_string(),
                                            summary: message.chars().take(120).collect(),
                                        });
                                    }
                                    StreamLine::TextDelta(t) => {
                                        if !accumulated.is_empty() {
                                            accumulated.push('\n');
                                        }
                                        accumulated.push_str(&t);
                                        let _ = tx.send(AgentEvent::TextDelta { text: t });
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
                Some(h) => h.await.unwrap_or_default(),
                None => String::new(),
            };
            let _ = remove_prompt(prompt_path.as_ref()).await;

            let reply = final_text.unwrap_or(accumulated).trim().to_string();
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

            if reply.is_empty() {
                if let Ok(st) = status {
                    if !st.success() {
                        let detail = stderr_tail.trim();
                        let msg = if detail.is_empty() {
                            format!("{preset} 异常退出 (code: {:?})", st.code())
                        } else {
                            format!("{preset} 异常退出 (code: {:?}): {}", st.code(), detail)
                        };
                        let _ = tx.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }
                }
            }

            if let Some((reason, options)) = extract_escalation(&reply) {
                let _ = tx.send(AgentEvent::DecisionRequested { reason, options });
            }

            let mentions = parse_mentions(&reply);
            let _ = tx.send(AgentEvent::FinalReply {
                summary: reply,
                mentions,
            });
            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Idle,
                label: "空闲".to_string(),
            });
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
            vec!["hermes", "claude", "codex", "gemini", "opencode", "aider"]
        );
        for h in &found {
            assert!(!h.display_name.is_empty());
            assert!(!h.bin_path.is_empty());
            // When unavailable, bin_path must fall back to the bare name.
            if !h.available {
                assert_eq!(h.bin_path, h.id);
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
        assert_eq!(build_preset_args("codex", p), vec!["exec", "hello world"]);
        assert_eq!(build_preset_args("gemini", p), vec!["-p", "hello world"]);
        assert_eq!(build_preset_args("opencode", p), vec!["run", "hello world"]);
        assert_eq!(
            build_preset_args("aider", p),
            vec!["--yes", "--message", "hello world"]
        );
        assert!(build_preset_args("custom", p).is_empty());
        assert!(build_preset_args("unknown", p).is_empty());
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
}
