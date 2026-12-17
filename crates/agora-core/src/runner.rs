//! Pluggable AgentRunner abstraction & Windows Job Object process-tree guard.
//!
//! Decouples the group-chat orchestrator from any concrete backend:
//! - `mcp_client`  : Antigravity 2.0 (`@agy`) / external MCP hosts via `board_listen`
//! - `cli_hermes`  : Local Hermes CLI (`chat --query-file --format stream-json`)
//! - `cli_generic` : Future Claude Code / Codex / Gemini CLI / OpenCode
//! - `http_openai` : Future zero-subprocess OpenAI / DeepSeek / Ollama API

use crate::models::{Agent, AgentStatus, DecisionOption};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::pin::Pin;
use tokio::sync::mpsc;

/// Canonical group-chat `@mention` & concise-ack rules injected into all CLI/API runners
/// so agents never trigger accidental ping-pong handoffs when merely naming or acknowledging peers.
pub const GROUP_CHAT_MENTION_RULES: &str = "\n\n【群聊 @ 与回复规范】\n\
1. 只有在明确需要某成员立刻接手干活或回复时，才在正文里写 @成员名；仅仅提及名字、举例、转述或表示收到/待命时，直接写名字（不要加 @），避免误触发无意义的自动接力。\n\
2. 若用户一条消息包含先后顺序任务（如「A 先改，B 等改完再检查」），作为后序成员只需极简一句确认（如「收到，等 A 改完后我来复检」），不要啰嗦也不要反向 @ 前序成员。\n\
3. 回答直接、清晰、简洁；仅当真正遇到无法自行推进的严重阻塞或重大方案分歧时，才写 @human 请用户拍板，日常对话不要写 @human。";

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
    pub run_budget_secs: u64,
    pub anti_sycophancy: bool,
    /// Full cold-start prompt used automatically if a stateful CLI `--resume` fails
    /// and self-heals into a brand-new empty session.
    pub cold_start_fallback_prompt: Option<String>,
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
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                anyhow::bail!("CreateJobObjectW failed: {}", std::io::Error::last_os_error());
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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
