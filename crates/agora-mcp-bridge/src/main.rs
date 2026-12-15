//! Thin wrapper delegating to `agora_core::ipc::run_mcp_bridge_stdio`.
//! You can also invoke `agora-desktop.exe --mcp-bridge --handle <name>` directly.

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut handle = "agy".to_string();
    for w in args.windows(2) {
        if w[0] == "--handle" && !w[1].trim().is_empty() {
            handle = w[1].trim().to_ascii_lowercase();
        }
    }
    if let Err(e) = agora_core::ipc::run_mcp_bridge_stdio(handle).await {
        eprintln!("[agora-mcp-bridge] fatal: {e:#}");
        std::process::exit(1);
    }
}
