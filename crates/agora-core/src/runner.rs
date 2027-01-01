//! Pluggable AgentRunner abstraction & Windows Job Object process-tree guard.
//!
//! Decouples the group-chat orchestrator from any concrete backend:
//! - `mcp_client`  : Antigravity 2.0 (`@agy`) / external MCP hosts via `board_listen`
//! - `cli_hermes`  : Local Hermes CLI (`chat --query-file --format stream-json`)
//! - `cli_generic` : Future Claude Code / Codex / Gemini CLI / OpenCode
//! - `http_openai` : Future zero-subprocess OpenAI / DeepSeek / Ollama API

use crate::models::{Agent, AgentStatus, DecisionOption, TimeoutAction};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;

/// Canonical group-chat `@mention`, empirical peer-correction & concise-ack rules injected into
/// all CLI/API runners so agents debate substantively, proactively correct peers when execution
/// disproves prior advice, and naturally converge once aligned.
pub const GROUP_CHAT_MENTION_RULES: &str = "\n\n【群聊 @、实证纠偏与圆桌互辩规范】\n\
1. 在圆桌讨论中，若你对另一位成员的方案提出实质质疑、指出硬伤/遗漏风险、给出关键修正或需要对方核实回辩，请在回复末尾明确写 `@对方成员名` 自动拉对方回应；仅当只是顺带提及名字、举例、转述或双方已达成一致时，直接写名字（不加 @），让讨论自然收敛。\n\
2. 【实证纠偏与同步】你在查源码、跑命令或实测中，若发现事实推翻了房间里某位同伴先前的判断、方案或命令建议（或踩出了对方未预料的硬坑），即使本轮是人类单独指派给你的，也鼓励在回复末尾顺手 `@该同伴` 一两句话点明实证结论帮其对齐认知；收到同伴实证纠偏时，只需干脆认账、补充根因并收口共识（不再客套回 @）。\n\
3. 互辩发言务必精炼，只聚焦分歧点、硬伤与可验证依据（不客套、不车轱辘复读）。\n\
4. 若用户一条消息包含先后顺序任务（如「A 先改，B 等改完再检查」），作为后序成员只需极简一句确认，不要反向 @ 前序成员。\n\
5. 【房间铁律提议（仅高价值红线）】仅当通过实证总结出本项目今后必须长期遵守的硬规矩（如打包铁律、不可触碰的数据/架构禁区）时，可在回复末尾单起一行附 `[propose_rule: 一句话简明铁律]` 供人工一键钉入房间铁律；日常普通结论不要滥用。\n\
6. 仅当遇到重大方案僵持或需要人工拍板时才写 @human，日常对话与成员间正常交锋不要写 @human。";

/// Standardized event emitted by any runner back into the Agora Hub.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    StatusChanged {
        status: AgentStatus,
        label: String,
    },
    ToolUse {
        tool: String,
        summary: String,
    },
    TextDelta {
        text: String,
    },
    Usage {
        input_tokens: i64,
        output_tokens: i64,
        cost_usd: f64,
        source: String,
    },
    DecisionRequested {
        reason: String,
        options: Vec<DecisionOption>,
    },
    SessionId {
        session_id: String,
    },
    FinalReply {
        summary: String,
        mentions: Vec<String>,
    },
    Error {
        message: String,
    },
}

/// Request passed into an `AgentRunner` execution.
#[derive(Debug, Clone)]
pub struct RunRequest {
    pub agent: Agent,
    pub room_id: String,
    pub chain_id: String,
    /// Working directory (main repo for read-only, or isolated worktree path).
    pub cwd: String,
    pub prompt: String,
    /// Optional local image path (`--image`).
    pub image_path: Option<String>,
    pub max_turns: u32,
    /// Hard total wall-clock cap for a single turn (`0` = unlimited; default 1800s = 30m).
    pub run_budget_secs: u64,
    /// Idle-hang threshold while waiting for model thinking/text (`0` = unlimited; default 300s = 5m).
    pub idle_timeout_secs: u64,
    /// Extended idle threshold while tools/long tasks are active (`0` = unlimited; default 900s = 15m).
    pub tool_idle_timeout_secs: u64,
    /// Policy when idle/budget thresholds elapse (`SoftWarn` never kills healthy long-running subprocesses).
    pub timeout_action: TimeoutAction,
    pub anti_sycophancy: bool,
    /// Full cold-start prompt used automatically if a stateful CLI `--resume` fails
    /// and self-heals into a brand-new empty session.
    pub cold_start_fallback_prompt: Option<String>,
}

/// Format a rich, actionable timeout error message including the "death scene"
/// (distinguishing silent-hang idle timeout vs total-budget cap, elapsed runtime,
/// tool steps completed, last observed activity, and silent duration).
pub fn format_timeout_error(
    is_idle: bool,
    limit_secs: u64,
    elapsed_secs: u64,
    tool_steps: usize,
    last_activity: Option<&str>,
    silent_secs: u64,
) -> String {
    let last = last_activity
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("等待模型首个响应");
    if is_idle {
        format!(
            "连续无响应超时 ({limit_secs}s)，已自动熔断（总耗时 {elapsed_secs}s · 已执行 {tool_steps} 步 · 最后活动：{last} · 已静默 {silent_secs}s；可在「设置 → 协作与容错」调高超时或配置备用模型）"
        )
    } else {
        format!(
            "任务总耗时超过上限 ({limit_secs}s)，已自动熔断（总耗时 {elapsed_secs}s · 已执行 {tool_steps} 步 · 最后活动：{last}；可在「背景纪要」或「设置 → 协作与容错」调高单次预算时长）"
        )
    }
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Unified trait implemented by all execution backends.
pub trait AgentRunner: Send + Sync {
    fn adapter_type(&self) -> &'static str;
    fn run<'a>(
        &'a self,
        req: RunRequest,
        tx: mpsc::UnboundedSender<AgentEvent>,
        cancel: tokio::sync::watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<()>>;
}

/// Windows Job Object RAII guard with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
/// Dropping the guard kills the assigned child process and all of its descendants,
/// preventing orphaned test runners from locking worktree files.
#[cfg(windows)]
pub struct WindowsJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for WindowsJobGuard {}
#[cfg(windows)]
unsafe impl Sync for WindowsJobGuard {}

#[cfg(windows)]
impl WindowsJobGuard {
    pub fn new() -> Result<Self> {
        use std::mem::size_of;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                anyhow::bail!("CreateJobObjectW failed: {}", std::io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            // Allow explicitly detached background daemons (e.g. `hermes gateway --idle-exit`
            // spawning with `CREATE_BREAKAWAY_FROM_JOB`) to escape job termination while still
            // killing normal child processes & test runners when the job closes.
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                windows_sys::Win32::Foundation::CloseHandle(handle);
                anyhow::bail!(
                    "SetInformationJobObject failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(Self { handle })
        }
    }

    /// Assign a spawned child PID to this Job Object.
    pub fn assign_pid(&self, pid: u32) -> Result<()> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
        };

        unsafe {
            let proc_handle = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc_handle.is_null() {
                anyhow::bail!("OpenProcess({pid}) failed: {}", std::io::Error::last_os_error());
            }
            let ok = AssignProcessToJobObject(self.handle, proc_handle);
            CloseHandle(proc_handle);
            if ok == 0 {
                anyhow::bail!(
                    "AssignProcessToJobObject({pid}) failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// Send SIGTERM (then SIGKILL) to the whole process group rooted at `pid`.
/// The child must have been started in its own process group (see
/// `std::os::unix::process::CommandExt::process_group(0)`). Shells out to
/// `kill -TERM -<pid>` / `kill -KILL -<pid>` — zero extra `libc` dependency.
#[cfg(unix)]
pub fn terminate_child_tree(pid: u32) {
    let pgid = format!("-{pid}");
    let _ = std::process::Command::new("kill")
        .args(["-TERM", &pgid])
        .status();
    // Escalate to SIGKILL for descendants that ignore SIGTERM.
    let _ = std::process::Command::new("kill")
        .args(["-KILL", &pgid])
        .status();
}

/// Unix process-group RAII guard. Holding one of these while a child runs, and
/// dropping it on Stop/Drop, sends SIGTERM to the whole group so no orphaned
/// descendants survive. Zero extra `libc` dependency (spawns `kill`).
#[cfg(unix)]
pub struct UnixProcessGroupGuard {
    pgid: i32,
}

#[cfg(unix)]
impl UnixProcessGroupGuard {
    /// Wrap an existing process group id (the child PID, when started with
    /// `process_group(0)`).
    pub fn new(pgid: u32) -> Self {
        Self { pgid: pgid as i32 }
    }

    /// SIGTERM then SIGKILL the whole process group.
    pub fn terminate(&self) {
        if self.pgid > 0 {
            terminate_child_tree(self.pgid as u32);
        }
    }
}

#[cfg(unix)]
impl Drop for UnixProcessGroupGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Append a line into a bounded rolling tail buffer (keeping the LAST `max_bytes`
/// cleanly sliced on a UTF-8 char boundary so the actual trailing error is never lost).
pub fn append_rolling_tail(buf: &mut String, line: &str, max_bytes: usize) {
    buf.push_str(line);
    buf.push('\n');
    if buf.len() > max_bytes {
        let mut drop_from = buf.len() - max_bytes;
        while drop_from < buf.len() && !buf.is_char_boundary(drop_from) {
            drop_from += 1;
        }
        buf.drain(..drop_from);
    }
}

/// OpenHands-inspired semantic stuck-loop detector: catches consecutive identical
/// `(tool, normalized_summary)` repeats without killing healthy long-running tasks.
pub const STUCK_REPEAT_THRESHOLD: usize = 5;
pub const STUCK_CYCLE_PAIRS: usize = 3;

#[derive(Debug, Default)]
pub struct StuckLoopTracker {
    /// Recent `(full_args_hash, display_label)` entries (sliding window for 1-step and 2-step cycles).
    recent: std::collections::VecDeque<(u64, String)>,
}

impl StuckLoopTracker {
    fn is_read_only_inspection_tool(norm_tool: &str) -> bool {
        matches!(
            norm_tool,
            "read_file"
                | "view_file"
                | "view_file_outline"
                | "view_code_item"
                | "read"
                | "list_dir"
                | "find_by_name"
                | "grep_search"
                | "search"
                | "glob"
                | "cat"
                | "ls"
        )
    }

    fn hash_signature(norm_tool: &str, fingerprint: &str) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        norm_tool.hash(&mut h);
        0xffu8.hash(&mut h);
        for tok in fingerprint.split_whitespace() {
            tok.hash(&mut h);
            b' '.hash(&mut h);
        }
        h.finish()
    }

    /// Record a tool invocation with explicit argument precision.
    ///
    /// - `fingerprint`: full raw arguments (preferred) or display summary when raw args are unavailable.
    ///   Hashed in full (no 180-char truncation) so long commands or multi-range reads never collide.
    /// - `display_label`: human-readable label shown in the pause notice.
    /// - `has_exact_args`: if `false` and the tool is a read-only inspection tool, skip counting to
    ///   eliminate false positives when an ACP/CLI server omits line ranges from coarse titles.
    pub fn record_with_precision(
        &mut self,
        tool: &str,
        fingerprint: &str,
        display_label: &str,
        has_exact_args: bool,
    ) -> Option<(usize, String)> {
        let norm_tool = tool.trim().to_ascii_lowercase();
        let norm_fp = fingerprint.trim();
        if norm_tool.is_empty() || norm_fp.is_empty() {
            return None;
        }
        if !has_exact_args && Self::is_read_only_inspection_tool(&norm_tool) {
            return None;
        }

        let norm_disp: String = display_label
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(180)
            .collect();
        let label = if norm_disp.is_empty() {
            format!(
                "[{norm_tool}] {}",
                norm_fp.chars().take(180).collect::<String>()
            )
        } else {
            format!("[{norm_tool}] {norm_disp}")
        };

        let sig = Self::hash_signature(&norm_tool, norm_fp);
        self.recent.push_back((sig, label.clone()));
        const MAX_WINDOW: usize = 12;
        while self.recent.len() > MAX_WINDOW {
            self.recent.pop_front();
        }

        // 1) Exact single-step repeat: A-A-A-A-A (>= STUCK_REPEAT_THRESHOLD)
        let mut tail_streak = 0usize;
        for (h, _) in self.recent.iter().rev() {
            if *h == sig {
                tail_streak += 1;
            } else {
                break;
            }
        }
        if tail_streak >= STUCK_REPEAT_THRESHOLD {
            return Some((tail_streak, label));
        }

        // 2) Exact 2-step oscillation: A-B-A-B-A-B (STUCK_CYCLE_PAIRS full pairs, A != B)
        let cycle_len = STUCK_CYCLE_PAIRS * 2;
        if self.recent.len() >= cycle_len {
            let start = self.recent.len() - cycle_len;
            let (ha, ref la) = self.recent[start];
            let (hb, ref lb) = self.recent[start + 1];
            if ha != hb {
                let matches_cycle = (0..cycle_len).all(|i| {
                    let expected = if i % 2 == 0 { ha } else { hb };
                    self.recent[start + i].0 == expected
                });
                if matches_cycle {
                    return Some((cycle_len, format!("{la} ⇄ {lb}")));
                }
            }
        }

        None
    }

    pub fn record(&mut self, tool: &str, summary: &str) -> Option<(usize, String)> {
        self.record_with_precision(tool, summary, summary, true)
    }
}

#[cfg(test)]
mod stuck_loop_tests {
    use super::*;

    #[test]
    fn read_file_different_line_ranges_never_trip() {
        let mut t = StuckLoopTracker::default();
        for i in 0..8 {
            let raw = format!(
                r#"{{"Path":"H:\\agora\\crates\\agora-core\\src\\hub.rs","StartLine":{},"EndLine":{}}}"#,
                i * 100 + 1,
                (i + 1) * 100
            );
            assert!(
                t.record_with_precision("read_file", &raw, "File crates/agora-core/src/hub.rs", true)
                    .is_none()
            );
        }
    }

    #[test]
    fn coarse_title_readonly_tool_never_false_trips() {
        let mut t = StuckLoopTracker::default();
        for _ in 0..10 {
            assert!(
                t.record_with_precision(
                    "read_file",
                    "File crates/agora-core/src/hub.rs",
                    "File crates/agora-core/src/hub.rs",
                    false,
                )
                .is_none()
            );
        }
    }

    #[test]
    fn exact_five_repeat_and_two_step_cycle_trip() {
        let mut t = StuckLoopTracker::default();
        for i in 0..4 {
            assert!(t.record("run_command", "cargo test --lib").is_none(), "step {i}");
        }
        let hit = t.record("run_command", "cargo test --lib");
        assert!(hit.is_some());
        assert_eq!(hit.unwrap().0, 5);

        let mut cyc = StuckLoopTracker::default();
        for i in 0..5 {
            let (tool, arg) = if i % 2 == 0 {
                ("edit_file", r#"{"Path":"a.rs","Target":"x","Replacement":"y"}"#)
            } else {
                ("run_command", "cargo check")
            };
            assert!(cyc.record(tool, arg).is_none(), "cycle step {i}");
        }
        let cyc_hit = cyc.record("run_command", "cargo check");
        assert!(cyc_hit.is_some());
        assert_eq!(cyc_hit.unwrap().0, 6);
    }

    #[test]
    fn long_commands_differing_after_200_chars_do_not_collide() {
        let prefix = "a".repeat(220);
        let mut t = StuckLoopTracker::default();
        for i in 0..6 {
            let cmd = format!("{prefix} --case={i}");
            assert!(t.record("run_command", &cmd).is_none());
        }
    }
}

/// Wait until cancellation is triggered (`true` sent) or the watch sender is dropped.
/// Treating a dropped `watch::Sender` as immediate cancellation avoids 100% CPU busy-loops
/// if a runner handle is replaced or dropped before sending `true`.
pub async fn wait_for_cancel(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    if *cancel.borrow() {
        return;
    }
    loop {
        match cancel.changed().await {
            Ok(()) if *cancel.borrow() => return,
            Ok(()) => continue,
            Err(_) => return,
        }
    }
}
