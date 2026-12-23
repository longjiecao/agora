# Contributing to Agora

Thank you for your interest in contributing to **Agora**!

## Prerequisites

- **Rust** (stable toolchain, 1.82+)
- **Node.js** 20+ & `npm`
- **Tauri v2 system prerequisites**:
  - Windows: WebView2 Runtime (preinstalled on Windows 11)
  - macOS: Xcode Command Line Tools (`xcode-select --install`)
  - Linux: `libwebkit2gtk-4.1-dev`, `libappindicator3-dev`, `librsvg2-dev`, `patchelf`

> **Note for macOS / Linux contributors**: If `rust-toolchain.toml` pins a Windows GNU target locally, run `rustup override set stable` or remove `rust-toolchain.toml` before building.

## Local Development

```bash
# Install frontend dependencies
npm ci

# Run Rust core unit tests (including iroh P2P tests)
cargo test -p agora-core --features iroh-mesh

# Check all crates in the workspace
cargo check --workspace

# Typecheck and build the frontend
npm run build

# Start Tauri desktop app in dev mode
npx tauri dev
```

## Architecture Overview

- `crates/agora-core`: Core domain models, SQLite WAL storage (`db.rs`), multi-agent group-chat orchestrator (`hub.rs`), CLI/HTTP runners (`runners/`), Git Worktree & Checkpoint engine (`worktree.rs`), zero-port MCP bridge (`ipc.rs`), E2EE P2P Mesh & iroh transport (`mesh*.rs`), and observability (`log_bus.rs`).
- `crates/agora-relay`: Optional lightweight zero-storage blind relay server (WSS + HTTPS POST/SSE) for strict corporate firewalls.
- `crates/agora-node`: Headless worker node CLI for secondary machines or Linux servers.
- `src-tauri`: Tauri v2 desktop shell & typed IPC commands.
- `src`: React 19 + TypeScript + Tailwind v4 desktop UI with built-in Chinese/English i18n (`src/i18n/`).

## Pull Request Checklist

1. Keep changes focused and well-scoped.
2. Add or update unit tests in `crates/agora-core` for backend logic changes.
3. Wrap new user-visible UI strings with `tr("中文", "English")` from `src/i18n`.
4. Ensure all checks pass before opening a PR:
   - `cargo test -p agora-core --features iroh-mesh`
   - `cargo check --workspace`
   - `npm run build`
5. Never commit API keys, personal tokens, or machine-specific absolute paths.
