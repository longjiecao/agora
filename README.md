# Agora

Cross-platform (**Windows / macOS / Linux**) unified desktop app for **multi-agent group-chat collaboration, Git Worktree orchestration, and symmetric cross-machine P2P coordination**, built with **Rust + Tauri v2 + React/TypeScript**.

## Single Executable — 3 Modes

`agora-desktop.exe` (or `Agora.app` on macOS) bundles everything into one binary:

1. **Desktop GUI + Local Hub + Symmetric P2P Node (default)**: Double-click `agora-desktop.exe` to launch the 3-pane desktop UI, local IPC Hub (`\\.\pipe\agora-hub` on Windows, `/tmp/agora-hub.sock` on macOS/Linux), and P2P Mesh server/client.
2. **Zero-Port MCP Bridge (`--mcp-bridge`)**: Connect any MCP-capable GUI IDE directly to Agora without opening an extra port:
   ```json
   {
     "mcpServers": {
       "agora": {
         "command": "H:/agora/target/release/agora-desktop.exe",
         "args": ["--mcp-bridge", "--handle", "agy"]
       }
     }
   }
   ```
   Supported handles include `agy` (Antigravity 2.0), `cursor`, `claude-desktop`, `workbuddy`, `qcode`, or any custom handle.
3. **Headless Server (`--headless`)**: Run on a Linux server or secondary workstation without a GUI.

## Core Capabilities (P0 + P1)

- **Universal Agent Harnesses**: `mcp_client` (Antigravity / Cursor / Claude Desktop / WorkBuddy / QCode), `cli_hermes` (Hermes CLI), `cli_generic` (Claude Code / Codex / Gemini CLI / OpenCode / Aider with PATH auto-discovery), and `http_openai` (DeepSeek / OpenRouter / Ollama).
- **Group Chat & Guardrails**: Lead DispatchPlan approval vs Peer mode, live configurable `max_auto_hops` (`0..50`), Strict Review (`anti_sycophancy`), Mid-Task Steering, A/B/C Decision Cards (`@human`), single-agent loop circuit breaker, and Room-level `local_only` compliance lock.
- **Git Worktree Engine & Universal Local Checkpoints**: Auto-copy `.env` files, `git merge-tree --write-tree` side-effect-free conflict precheck, one-click safe `--no-ff` merge with auto-abort, one-click conflict Auto-Rebase dispatch, and **Universal Local Git-Ref Checkpoints** (`refs/agora/checkpoints/<wt_id>/<ts>`) with full Worktree rollback & single-file undo (zero git log pollution, works for all CLI & IDE agents).
- **Symmetric Cross-Machine P2P Mesh**: Inbound server + outbound client in every desktop instance, multi-endpoint failover (LAN / Tailscale / WSS 443), per-node proxy (`direct` / `system` / HTTP `CONNECT` with Basic Auth / `socks5`), HTTPS POST fallback, 6-digit one-time pairing codes, sequence-numbered event replay, remote `TaskDiff` + one-click `git apply`, secondary-machine IDE MCP cascade, and toolchain capability profiling (`rust/node/python/go/docker/java/xcode/git`) with missing-toolchain A/B/C decision gate.
- **Unified Skills & Context Continuity**: Cross-platform `shared-skills` hub (Windows Junction / Unix symlink + Hermes `skills.external_dirs` auto-mount), cross-machine Skill manifest reporting (`name` + CRLF-normalized `content_hash` + `node_scope` machine-exclusive isolation), same-name Skill unified Diff comparison & interactive merge, hash-delta Pull/Push sync over P2P Mesh, automatic rolling summary for long discussions, and one-click AI Skill distillation.
- **Distributed Location-Transparent MCP Reuse Gateway (P2)**: Local third-party MCP hosting (`mcp_config.json` probe & reuse across all local agents), explicit opt-in whitelist for cross-machine **run-in-place + remote proxy call** (`mcp_gateway_list` / `mcp_gateway_call` over P2P Mesh, zero secret movement), and secret-free stateless MCP template import (keeps API keys strictly local).

## Build & Test

```powershell
# Run all core unit tests
cargo test -p agora-core

# Check full Rust workspace
cargo check --workspace

# Build unified release executable (Windows)
npx tauri build --no-bundle
```

### Building on macOS (or via GitHub Actions)

macOS `.dmg` / `.app` packages require Apple's macOS SDK and cannot be natively cross-compiled from Windows. You have two zero-friction options:

1. **GitHub Actions (recommended, automatic Win + Mac builds)**: Push this repo to GitHub and trigger `.github/workflows/release.yml` (manual `workflow_dispatch` or push a tag like `v0.6.0`) to download both Windows `.exe` and macOS Apple Silicon (`aarch64`) + Intel (`x86_64`) `.dmg` artifacts.
2. **Direct build on Mac**: Copy `H:\agora` to your Mac, remove `rust-toolchain.toml` (which pins Windows GNU locally), and run:
   ```bash
   npm ci && npx tauri build
   ```

