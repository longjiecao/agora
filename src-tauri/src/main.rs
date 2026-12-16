#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();

    // Mode 1: Single-exe multi-IDE MCP bridge (`--mcp-bridge --handle <agy|cursor|workbuddy|qcode>`)
    if args.iter().any(|a| a == "--mcp-bridge") {
        let mut handle = "agy".to_string();
        for w in args.windows(2) {
            if w[0] == "--handle" && !w[1].trim().is_empty() {
                handle = w[1].trim().to_ascii_lowercase();
            }
        }
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        if let Err(e) = rt.block_on(agora_core::ipc::run_mcp_bridge_stdio(handle)) {
            eprintln!("[agora --mcp-bridge] fatal: {e:#}");
            std::process::exit(1);
        }
        return;
    }

    // Mode 2: Headless server/node mode (`--headless`) for Linux servers / background peers
    if args.iter().any(|a| a == "--headless") {
        agora_desktop_lib::run_headless();
        return;
    }

    // Mode 3: Unified Symmetric Desktop GUI (Windows / macOS / Linux)
    // GPU acceleration stays enabled via tauri.conf.json `additionalBrowserArgs`
    // for future animated flow canvases; users with broken GPU drivers can opt into
    // software rendering via `AGORA_SOFTWARE_RENDER=1`.
    #[cfg(windows)]
    if std::env::var("AGORA_SOFTWARE_RENDER").as_deref() == Ok("1") {
        std::env::set_var(
            "WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS",
            "--disable-gpu --disable-gpu-compositing --proxy-bypass-list=<-loopback>;tauri.localhost;*.localhost",
        );
    }

    agora_desktop_lib::run()
}
