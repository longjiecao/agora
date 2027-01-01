//! agora-node — cross-platform headless remote worker node for Agora (v0.3).
//!
//! Features:
//! - Multi-endpoint failover (`--endpoints "ws://lan:19420,ws://100.x:19420,wss://relay/ws"`)
//! - 6-digit one-time pairing (`--pair-code 839-412`) with persistent local token cache
//! - Per-node proxy support (`--proxy "http://127.0.0.1:7890"` | `"socks5://127.0.0.1:1080"` | `"direct"`)
//! - Sequence-numbered event replay buffer (survives laptop sleep / Wi-Fi switch)
//! - Remote Git diff/patch capture back to primary Hub
//! - Local IDE MCP cascade: listens on this machine's local Named Pipe / Unix Socket and
//!   forwards Cursor / WorkBuddy / Antigravity MCP requests to the primary Agora Hub!

use agora_core::ipc;
use agora_core::mesh::MeshFrame;
use agora_core::models::adapter;
use agora_core::proc::hidden_command;
use agora_core::runner::{AgentEvent, AgentRunner, RunRequest};
use agora_core::runners::generic_cli::{
    detect_installed_harnesses, detect_installed_toolchains, GenericCliRunner,
};
use agora_core::runners::hermes::HermesCliRunner;
use agora_core::runners::http_openai::HttpOpenAiRunner;
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{error, info, warn};

struct Args {
    endpoints: Vec<String>,
    token: String,
    pair_code: Option<String>,
    name: String,
    workdir: Option<String>,
    proxy: Option<String>,
    cascade_ipc: bool,
}

fn node_token_cache_path() -> PathBuf {
    let base = std::env::var("APPDATA")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(base).join("agora").join("node_token.txt")
}

fn parse_args() -> Args {
    let argv: Vec<String> = std::env::args().collect();
    let mut endpoints_raw = std::env::var("AGORA_HUB_ENDPOINTS")
        .or_else(|_| std::env::var("AGORA_HUB_URL"))
        .unwrap_or_else(|_| "ws://127.0.0.1:19420".into());
    let mut token = std::env::var("AGORA_MESH_TOKEN")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::fs::read_to_string(node_token_cache_path()).ok())
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let mut pair_code = std::env::var("AGORA_PAIR_CODE").ok();
    let mut name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("{}-node", std::env::consts::OS));
    let mut workdir = std::env::var("AGORA_NODE_WORKDIR").ok();
    let mut proxy = std::env::var("AGORA_NODE_PROXY").ok();
    let mut cascade_ipc = true;

    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "--invite" => {
                if i + 1 >= argv.len() {
                    eprintln!("错误：--invite 缺少口令参数");
                    std::process::exit(2);
                }
                match agora_core::mesh_invite::InvitePayload::decode(&argv[i + 1]) {
                    Ok(inv) => {
                        if inv.is_expired() {
                            eprintln!("错误：--invite 口令已过期，请让对方重新生成");
                            std::process::exit(2);
                        }
                        if inv.lan.is_empty() {
                            eprintln!("错误：此邀请口令不含局域网直连地址（无头节点请使用 --endpoints 指定可达地址）");
                            std::process::exit(2);
                        }
                        endpoints_raw = inv.lan.join(",");
                        pair_code = Some(inv.code);
                    }
                    Err(e) => {
                        eprintln!("错误：无效的 --invite 口令: {e}");
                        std::process::exit(2);
                    }
                }
                i += 2;
            }
            "--hub" | "--endpoints" if i + 1 < argv.len() => {
                endpoints_raw = argv[i + 1].clone();
                i += 2;
            }
            "--token" if i + 1 < argv.len() => {
                token = argv[i + 1].clone();
                i += 2;
            }
            "--pair-code" if i + 1 < argv.len() => {
                pair_code = Some(argv[i + 1].clone());
                i += 2;
            }
            "--name" if i + 1 < argv.len() => {
                name = argv[i + 1].clone();
                i += 2;
            }
            "--workdir" if i + 1 < argv.len() => {
                workdir = Some(argv[i + 1].clone());
                i += 2;
            }
            "--proxy" if i + 1 < argv.len() => {
                proxy = Some(argv[i + 1].clone());
                i += 2;
            }
            "--no-cascade-ipc" => {
                cascade_ipc = false;
                i += 1;
            }
            _ => i += 1,
        }
    }

    let endpoints = endpoints_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    Args {
        endpoints,
        token,
        pair_code,
        name,
        workdir,
        proxy,
        cascade_ipc,
    }
}

/// Capture git unified diff from a remote workdir to stream back to the Hub.
fn capture_git_diff(cwd: &str) -> Option<(String, String)> {
    let branch_out = hidden_command("git")
        .current_dir(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !branch_out.status.success() {
        return None;
    }
    let branch = String::from_utf8_lossy(&branch_out.stdout).trim().to_string();
    let diff_out = hidden_command("git")
        .current_dir(cwd)
        .args(["diff", "HEAD"])
        .output()
        .ok()?;
    let diff = String::from_utf8_lossy(&diff_out.stdout).to_string();
    if diff.trim().is_empty() {
        return None;
    }
    Some((branch, diff))
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,agora_node=debug")
        .try_init();

    let mut args = parse_args();
    if args.endpoints.is_empty() {
        eprintln!("Error: --endpoints must contain at least one valid ws:// or wss:// URL.");
        std::process::exit(2);
    }
    if args.token.trim().is_empty() && args.pair_code.is_none() {
        eprintln!(
            "Usage: agora-node --endpoints ws://<LAN>:19420,ws://<TAILSCALE>:19420 [--pair-code 123-456 | --token agora_xxx] [--proxy http://127.0.0.1:7890|socks5://...|direct] [--name <NAME>] [--workdir <DIR>]"
        );
        std::process::exit(2);
    }

    // Apply per-node proxy environment variables for child CLI harnesses too.
    if let Some(p) = args.proxy.as_deref() {
        if p == "direct" {
            std::env::remove_var("HTTP_PROXY");
            std::env::remove_var("HTTPS_PROXY");
            std::env::remove_var("ALL_PROXY");
        } else if p != "system" && !p.is_empty() {
            std::env::set_var("HTTP_PROXY", p);
            std::env::set_var("HTTPS_PROXY", p);
            std::env::set_var("ALL_PROXY", p);
            info!(
                "per-node proxy configured: {}",
                agora_core::log_bus::redact_sensitive(p)
            );
        }
    }

    let node_id = agora_core::mesh::persistent_node_id(&args.name);
    let hermes = Arc::new(HermesCliRunner::default());
    let generic = Arc::new(GenericCliRunner);
    let http_api = Arc::new(HttpOpenAiRunner::default());
    let cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    // Sequence-numbered event replay buffer per task_id (survives reconnect/sleep)
    let event_cache: Arc<Mutex<HashMap<String, Vec<(u64, MeshFrame)>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    // Live outbound channel to Hub (swapped on each reconnect)
    let live_hub_tx: Arc<Mutex<Option<mpsc::UnboundedSender<MeshFrame>>>> =
        Arc::new(Mutex::new(None));
    // Pending cascaded local IDE MCP calls awaiting Hub replies
    let mcp_pending: Arc<Mutex<HashMap<String, oneshot::Sender<Option<Value>>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    // Start secondary-machine local IPC listener so Cursor/WorkBuddy/Antigravity on
    // THIS computer can cascade straight into the primary Hub's group chat!
    if args.cascade_ipc {
        let pipe = ipc::pipe_name();
        let hub_tx_ref = Arc::clone(&live_hub_tx);
        let pending_ref = Arc::clone(&mcp_pending);
        tokio::spawn(async move {
            info!("starting local IDE cascade IPC listener on {pipe}");
            let handler = Arc::new(move |msg: Value| {
                let hub_tx_ref = Arc::clone(&hub_tx_ref);
                let pending_ref = Arc::clone(&pending_ref);
                async move {
                    let msg_id = msg.get("id").cloned();
                    let make_err = |text: &str| {
                        msg_id.clone().map(|id| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": -32000, "message": text }
                            })
                        })
                    };
                    let Some(tx) = hub_tx_ref.lock().unwrap().clone() else {
                        return make_err("Agora Hub 未连接，请稍后重试");
                    };
                    let req_id = uuid::Uuid::new_v4().to_string();
                    let (resp_tx, resp_rx) = oneshot::channel();
                    pending_ref.lock().unwrap().insert(req_id.clone(), resp_tx);
                    if tx
                        .send(MeshFrame::McpForward {
                            req_id: req_id.clone(),
                            payload: msg,
                        })
                        .is_err()
                    {
                        pending_ref.lock().unwrap().remove(&req_id);
                        return make_err("发送 MCP 请求到 Agora Hub 失败");
                    }
                    match tokio::time::timeout(std::time::Duration::from_secs(180), resp_rx).await {
                        Ok(Ok(Some(reply))) => Some(reply),
                        Ok(Ok(None)) => {
                            if msg_id.is_some() {
                                make_err("Agora Hub 未返回响应")
                            } else {
                                None
                            }
                        }
                        _ => {
                            pending_ref.lock().unwrap().remove(&req_id);
                            make_err("等待 Agora Hub 响应超时 (180s)")
                        }
                    }
                }
            });
            if let Err(e) = ipc::serve_named_pipe(pipe, handler).await {
                warn!("local IDE cascade IPC stopped: {e:#}");
            }
        });
    }

    let mut endpoint_idx = 0usize;
    let mut backoff_secs = 2u64;

    loop {
        let hub_url = args.endpoints[endpoint_idx % args.endpoints.len()].clone();
        endpoint_idx = endpoint_idx.wrapping_add(1);

        let harnesses: Vec<String> = detect_installed_harnesses()
            .into_iter()
            .filter(|h| h.available)
            .map(|h| h.id)
            .collect();
        let toolchains = detect_installed_toolchains();

        info!(
            "connecting '{}' ({}/{}) -> {} (harnesses: {:?})",
            args.name,
            std::env::consts::OS,
            std::env::consts::ARCH,
            hub_url,
            harnesses
        );

        match agora_core::mesh::dial_ws_with_proxy(&hub_url, args.proxy.as_deref()).await {
            Ok(ws_stream) => {
                backoff_secs = 2;
                let (mut ws_write, mut ws_read) = ws_stream.split();

                // Handshake: explicit `--pair-code` takes precedence over cached token; else persistent token
                let first_frame = if args.pair_code.is_some() || args.token.is_empty() {
                    MeshFrame::PairRequest {
                        code: args.pair_code.clone().unwrap_or_default(),
                        node_id: node_id.clone(),
                        node_name: args.name.clone(),
                        os: std::env::consts::OS.to_string(),
                        arch: std::env::consts::ARCH.to_string(),
                        harnesses,
                        toolchains,
                        default_workdir: args.workdir.clone(),
                    }
                } else {
                    MeshFrame::Auth {
                        token: args.token.clone(),
                        node_id: node_id.clone(),
                        node_name: args.name.clone(),
                        os: std::env::consts::OS.to_string(),
                        arch: std::env::consts::ARCH.to_string(),
                        harnesses,
                        toolchains,
                        default_workdir: args.workdir.clone(),
                    }
                };

                let mut handshake_ok = false;
                if let Ok(txt) = serde_json::to_string(&first_frame) {
                    if ws_write.send(WsMessage::Text(txt.into())).await.is_ok() {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(10),
                            ws_read.next(),
                        )
                        .await
                        {
                            Ok(Some(Ok(WsMessage::Text(ack_txt)))) => {
                                match serde_json::from_str::<MeshFrame>(&ack_txt) {
                                    Ok(MeshFrame::AuthAck { ok: true, message, .. }) => {
                                        info!("authenticated: {message}");
                                        handshake_ok = true;
                                    }
                                    Ok(MeshFrame::PairAck {
                                        ok: true,
                                        issued_token: Some(tok),
                                        message,
                                        ..
                                    }) => {
                                        info!("paired successfully: {message}");
                                        args.token = tok.clone();
                                        args.pair_code = None;
                                        let cache_path = node_token_cache_path();
                                        if let Some(p) = cache_path.parent() {
                                            let _ = std::fs::create_dir_all(p);
                                        }
                                        let tmp_path = cache_path.with_extension("txt.tmp");
                                        #[cfg(unix)]
                                        let write_ok = {
                                            use std::io::Write;
                                            use std::os::unix::fs::OpenOptionsExt;
                                            std::fs::OpenOptions::new()
                                                .create(true)
                                                .truncate(true)
                                                .write(true)
                                                .mode(0o600)
                                                .open(&tmp_path)
                                                .and_then(|mut f| {
                                                    f.write_all(tok.as_bytes())?;
                                                    f.sync_all()
                                                })
                                                .is_ok()
                                        };
                                        #[cfg(not(unix))]
                                        let write_ok = std::fs::write(&tmp_path, &tok).is_ok();
                                        if write_ok {
                                            let _ = std::fs::rename(&tmp_path, &cache_path);
                                        }
                                        handshake_ok = true;
                                    }
                                    Ok(MeshFrame::AuthAck { ok: false, message, .. })
                                    | Ok(MeshFrame::PairAck { ok: false, message, .. }) => {
                                        error!("auth/pairing rejected: {message}");
                                        std::process::exit(1);
                                    }
                                    _ => {}
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if !handshake_ok {
                    warn!("handshake with {hub_url} incomplete; retrying in {backoff_secs}s...");
                    tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
                    backoff_secs = (backoff_secs * 2).min(20);
                    continue;
                }

                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MeshFrame>();
                *live_hub_tx.lock().unwrap() = Some(out_tx.clone());

                let writer = tokio::spawn(async move {
                    while let Some(frame) = out_rx.recv().await {
                        if let Ok(txt) = serde_json::to_string(&frame) {
                            if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                });

                let mut hb_iv = tokio::time::interval(std::time::Duration::from_secs(25));
                hb_iv.tick().await;
                let mut last_rx = tokio::time::Instant::now();
                loop {
                    let msg = tokio::select! {
                        _ = hb_iv.tick() => {
                            if last_rx.elapsed() > std::time::Duration::from_secs(65) {
                                warn!("hub connection idle > 65s, reconnecting...");
                                break;
                            }
                            let _ = out_tx.send(MeshFrame::Ping {
                                ts: agora_core::models::now_ms(),
                            });
                            continue;
                        }
                        m = ws_read.next() => match m {
                            Some(Ok(msg)) => {
                                last_rx = tokio::time::Instant::now();
                                msg
                            }
                            _ => break,
                        }
                    };
                    if let WsMessage::Text(txt) = msg {
                        let Ok(frame) = serde_json::from_str::<MeshFrame>(&txt) else {
                            continue;
                        };
                        match frame {
                            MeshFrame::ResumeTask { task_id, last_seq } => {
                                if let Some(cached) = event_cache.lock().unwrap().get(&task_id) {
                                    for (seq, f) in cached {
                                        if *seq > last_seq {
                                            let _ = out_tx.send(f.clone());
                                        }
                                    }
                                }
                            }
                            MeshFrame::McpReply { req_id, payload } => {
                                if let Some(tx) = mcp_pending.lock().unwrap().remove(&req_id) {
                                    let _ = tx.send(payload);
                                }
                            }
                            MeshFrame::DispatchTask {
                                task_id,
                                room_id,
                                chain_id,
                                agent,
                                prompt,
                                cwd,
                                expected_base_commit: _,
                                anti_sycophancy,
                                max_turns,
                                run_budget_secs,
                                idle_timeout_secs,
                            } => {
                                let effective_cwd = cwd
                                    .or_else(|| args.workdir.clone())
                                    .unwrap_or_else(|| {
                                        std::env::current_dir()
                                            .map(|p| p.to_string_lossy().to_string())
                                            .unwrap_or_else(|_| ".".into())
                                    });
                                let (cancel_tx, cancel_rx) = watch::channel(false);
                                if let Some(prev_tx) = cancels
                                    .lock()
                                    .unwrap()
                                    .insert(task_id.clone(), cancel_tx)
                                {
                                    let _ = prev_tx.send(true);
                                }

                                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
                                let hub_tx_live = Arc::clone(&live_hub_tx);
                                let cache_ref = Arc::clone(&event_cache);
                                let tid_fwd = task_id.clone();
                                let rid_fwd = room_id.clone();
                                let handle_fwd = agent.handle.clone();
                                let cwd_for_diff = effective_cwd.clone();

                                tokio::spawn(async move {
                                    let mut seq = 0u64;
                                    while let Some(ev) = ev_rx.recv().await {
                                        seq += 1;
                                        let is_final = matches!(ev, AgentEvent::FinalReply { .. });
                                        let wrapped = MeshFrame::TaskEvent {
                                            task_id: tid_fwd.clone(),
                                            seq,
                                            room_id: rid_fwd.clone(),
                                            agent_handle: handle_fwd.clone(),
                                            event: ev,
                                        };
                                        {
                                            let mut c = cache_ref.lock().unwrap();
                                            // Bound cached task entries so long-lived nodes never leak memory.
                                            if c.len() >= 100 && !c.contains_key(&tid_fwd) {
                                                if let Some(evict_key) = c.keys().next().cloned() {
                                                    c.remove(&evict_key);
                                                }
                                            }
                                            let entry = c.entry(tid_fwd.clone()).or_default();
                                            if entry.len() >= 200 {
                                                entry.remove(0);
                                            }
                                            entry.push((seq, wrapped.clone()));
                                        }
                                        if let Some(tx) = hub_tx_live.lock().unwrap().clone() {
                                            let _ = tx.send(wrapped);
                                        }
                                        if is_final {
                                            let cwd_clone = cwd_for_diff.clone();
                                            if let Ok(Some((branch, diff))) =
                                                tokio::task::spawn_blocking(move || capture_git_diff(&cwd_clone)).await
                                            {
                                                let diff_frame = MeshFrame::TaskDiff {
                                                    task_id: tid_fwd.clone(),
                                                    room_id: rid_fwd.clone(),
                                                    agent_handle: handle_fwd.clone(),
                                                    branch_name: branch,
                                                    unified_diff: diff.clone(),
                                                    patch_bundle: diff,
                                                };
                                                {
                                                    let mut c = cache_ref.lock().unwrap();
                                                    let entry = c.entry(tid_fwd.clone()).or_default();
                                                    if entry.len() >= 200 {
                                                        entry.remove(0);
                                                    }
                                                    entry.push((seq + 1, diff_frame.clone()));
                                                }
                                                if let Some(tx) =
                                                    hub_tx_live.lock().unwrap().clone()
                                                {
                                                    let _ = tx.send(diff_frame);
                                                }
                                            }
                                        }
                                    }
                                });

                                let req = RunRequest {
                                    agent: agent.clone(),
                                    room_id,
                                    chain_id,
                                    cwd: effective_cwd,
                                    prompt,
                                    image_path: None,
                                    max_turns,
                                    run_budget_secs,
                                    idle_timeout_secs,
                                    tool_idle_timeout_secs: agora_core::models::DEFAULT_TOOL_IDLE_TIMEOUT_SECS,
                                    timeout_action: agora_core::models::TimeoutAction::SoftWarn,
                                    anti_sycophancy,
                                    cold_start_fallback_prompt: None,
                                };
                                let h = Arc::clone(&hermes);
                                let g = Arc::clone(&generic);
                                let api = Arc::clone(&http_api);
                                let cancels_ref = Arc::clone(&cancels);
                                let tid_done = task_id.clone();
                                tokio::spawn(async move {
                                    let _ = match req.agent.adapter_type.as_str() {
                                        adapter::CLI_HERMES => h.run(req, ev_tx, cancel_rx).await,
                                        adapter::HTTP_OPENAI => api.run(req, ev_tx, cancel_rx).await,
                                        _ => g.run(req, ev_tx, cancel_rx).await,
                                    };
                                    cancels_ref.lock().unwrap().remove(&tid_done);
                                });
                            }
                            MeshFrame::Ping { ts } => {
                                let _ = out_tx.send(MeshFrame::Pong { ts });
                            }
                            MeshFrame::Pong { .. } => {}
                            MeshFrame::CancelTask { task_id } => {
                                if let Some(tx) = cancels.lock().unwrap().get(&task_id) {
                                    let _ = tx.send(true);
                                }
                            }
                            MeshFrame::SkillFetchRequest { request_id, skill_name } => {
                                let _ = out_tx.send(MeshFrame::SkillFetchResponse {
                                    request_id,
                                    skill_name,
                                    content: None,
                                    content_hash: None,
                                    error: Some("headless agora-node 暂不支持远程拉取 Skill".into()),
                                });
                            }
                            MeshFrame::McpToolCallRequest { request_id, .. } => {
                                let _ = out_tx.send(MeshFrame::McpToolCallResponse {
                                    request_id,
                                    result: None,
                                    error: Some("headless agora-node 暂不支持远程代理 MCP 工具".into()),
                                });
                            }
                            _ => {}
                        }
                    }
                }

                *live_hub_tx.lock().unwrap() = None;
                // Fail all pending cascaded MCP requests immediately instead of waiting 180s
                for (_, tx) in mcp_pending.lock().unwrap().drain() {
                    let _ = tx.send(Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "error": { "code": -32000, "message": "headless node disconnected from Hub" }
                    })));
                }
                writer.abort();
                warn!("disconnected from {hub_url}; trying next endpoint in {backoff_secs}s...");
            }
            Err(e) => {
                warn!("connect to {hub_url} failed ({e}); trying next endpoint in {backoff_secs}s...");
            }
        }

        tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(20);
    }
}
