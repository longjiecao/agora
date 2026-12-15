//! agora-node — lightweight cross-platform headless worker node for Agora.
//!
//! Runs on any secondary machine (Windows, macOS, or Linux) and connects to the
//! primary Agora Hub over LAN (`ws://192.168.x.x:19420`), Tailscale/ZeroTier
//! (`ws://100.x.y.z:19420`), or a public TLS relay (`wss://your-domain/ws`).
//!
//! Usage:
//!   agora-node --hub ws://100.64.0.10:19420 --token agora_xxx --name macbook --workdir ~/code

use agora_core::mesh::MeshFrame;
use agora_core::models::adapter;
use agora_core::runner::{AgentEvent, AgentRunner, RunRequest};
use agora_core::runners::generic_cli::{detect_installed_harnesses, GenericCliRunner};
use agora_core::runners::hermes::HermesCliRunner;
use agora_core::runners::http_openai::HttpOpenAiRunner;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{error, info, warn};

struct Args {
    hub_url: String,
    token: String,
    name: String,
    workdir: Option<String>,
}

fn parse_args() -> Args {
    let argv: Vec<String> = std::env::args().collect();
    let mut hub_url = std::env::var("AGORA_HUB_URL").unwrap_or_else(|_| "ws://127.0.0.1:19420".into());
    let mut token = std::env::var("AGORA_MESH_TOKEN").unwrap_or_default();
    let mut name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("{}-node", std::env::consts::OS));
    let mut workdir = std::env::var("AGORA_NODE_WORKDIR").ok();

    let mut i = 1;
    while i < argv.len() {
        match argv[i].as_str() {
            "--hub" if i + 1 < argv.len() => {
                hub_url = argv[i + 1].clone();
                i += 2;
            }
            "--token" if i + 1 < argv.len() => {
                token = argv[i + 1].clone();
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
            _ => i += 1,
        }
    }

    Args {
        hub_url,
        token,
        name,
        workdir,
    }
}

#[tokio::main]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("info,agora_node=debug")
        .try_init();

    let args = parse_args();
    if args.token.trim().is_empty() {
        eprintln!("Usage: agora-node --hub ws://<HUB_IP>:19420 --token <PAIRING_TOKEN> [--name <NODE_NAME>] [--workdir <DIR>]");
        std::process::exit(2);
    }

    let node_id = format!(
        "{}-{}",
        args.name.to_ascii_lowercase().replace(' ', "-"),
        std::env::consts::OS
    );
    let hermes = Arc::new(HermesCliRunner::default());
    let generic = Arc::new(GenericCliRunner);
    let http_api = Arc::new(HttpOpenAiRunner::default());
    let cancels: Arc<Mutex<HashMap<String, watch::Sender<bool>>>> =
        Arc::new(Mutex::new(HashMap::new()));

    let mut backoff_secs = 2u64;
    loop {
        let detected = detect_installed_harnesses();
        let harnesses: Vec<String> = detected
            .into_iter()
            .filter(|h| h.available)
            .map(|h| h.id)
            .collect();

        info!(
            "connecting node '{}' ({}/{}) to {} with harnesses {:?}",
            args.name,
            std::env::consts::OS,
            std::env::consts::ARCH,
            args.hub_url,
            harnesses
        );

        match tokio_tungstenite::connect_async(&args.hub_url).await {
            Ok((ws_stream, _)) => {
                backoff_secs = 2;
                let (mut ws_write, mut ws_read) = ws_stream.split();

                let auth = MeshFrame::Auth {
                    token: args.token.clone(),
                    node_id: node_id.clone(),
                    node_name: args.name.clone(),
                    os: std::env::consts::OS.to_string(),
                    arch: std::env::consts::ARCH.to_string(),
                    harnesses,
                    default_workdir: args.workdir.clone(),
                };
                if let Ok(txt) = serde_json::to_string(&auth) {
                    if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                        continue;
                    }
                }

                // Wait for AuthAck
                match ws_read.next().await {
                    Some(Ok(WsMessage::Text(ack_txt))) => {
                        if let Ok(MeshFrame::AuthAck { ok, message }) =
                            serde_json::from_str::<MeshFrame>(&ack_txt)
                        {
                            if !ok {
                                error!("authentication failed: {message}");
                                std::process::exit(1);
                            }
                            info!("authenticated with Agora Hub: {message}");
                        }
                    }
                    _ => {
                        warn!("hub closed before auth ack");
                        continue;
                    }
                }

                let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MeshFrame>();
                let writer = tokio::spawn(async move {
                    while let Some(frame) = out_rx.recv().await {
                        if let Ok(txt) = serde_json::to_string(&frame) {
                            if ws_write.send(WsMessage::Text(txt.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                });

                while let Some(Ok(msg)) = ws_read.next().await {
                    if let WsMessage::Text(txt) = msg {
                        let Ok(frame) = serde_json::from_str::<MeshFrame>(&txt) else {
                            continue;
                        };
                        match frame {
                            MeshFrame::DispatchTask {
                                task_id,
                                room_id,
                                chain_id,
                                agent,
                                prompt,
                                cwd,
                                anti_sycophancy,
                                max_turns,
                                run_budget_secs,
                            } => {
                                let effective_cwd = cwd
                                    .or_else(|| args.workdir.clone())
                                    .unwrap_or_else(|| {
                                        std::env::current_dir()
                                            .map(|p| p.to_string_lossy().to_string())
                                            .unwrap_or_else(|_| ".".into())
                                    });
                                let (cancel_tx, cancel_rx) = watch::channel(false);
                                cancels
                                    .lock()
                                    .unwrap()
                                    .insert(task_id.clone(), cancel_tx);

                                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
                                let out_fwd = out_tx.clone();
                                let tid_fwd = task_id.clone();
                                let rid_fwd = room_id.clone();
                                let handle_fwd = agent.handle.clone();
                                tokio::spawn(async move {
                                    while let Some(ev) = ev_rx.recv().await {
                                        let _ = out_fwd.send(MeshFrame::TaskEvent {
                                            task_id: tid_fwd.clone(),
                                            room_id: rid_fwd.clone(),
                                            agent_handle: handle_fwd.clone(),
                                            event: ev,
                                        });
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
                                    anti_sycophancy,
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
                            MeshFrame::CancelTask { task_id } => {
                                if let Some(tx) = cancels.lock().unwrap().get(&task_id) {
                                    let _ = tx.send(true);
                                }
                            }
                            _ => {}
                        }
                    }
                }

                writer.abort();
                warn!("disconnected from Hub; reconnecting in {backoff_secs}s...");
            }
            Err(e) => {
                warn!("connect failed ({e}); retrying in {backoff_secs}s...");
            }
        }

        tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(30);
    }
}
