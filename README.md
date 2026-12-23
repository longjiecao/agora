<div align="center">

# Agora

**Cross-platform desktop war room where Claude Code, Codex, Hermes & GUI IDEs (Cursor / Antigravity / WorkBuddy) collaborate in one group chat — with Git Worktrees, Auto-Fix, Artifacts & E2EE P2P Mesh.**

[English](./README.md) | [简体中文](./README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/License-MIT-orange.svg)](./LICENSE)
[![Tauri v2](https://img.shields.io/badge/Tauri-v2-blue.svg)](https://v2.tauri.app/)
[![Rust](https://img.shields.io/badge/Rust-Core-dea584.svg)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/Platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey.svg)](#quick-start)

</div>

---

## Why Agora?

Most AI coding tools trap you inside a single vendor's chat window or run isolated single-agent threads. **Agora** turns your existing CLI agents, GUI IDEs, and even secondary computers into **teammates in the same room**:

| Capability | Single IDE Agent | Parallel Thread Apps (e.g. Raycast Agents) | **Agora** |
| :--- | :---: | :---: | :---: |
| Multi-vendor `@mention` group chat & `/blind` review | — | Isolated threads | **Native** |
| Bring GUI IDEs (Cursor / Antigravity / Claude Desktop / WorkBuddy) into the same room | — | CLI only | **Zero-port MCP Bridge** |
| Windows + macOS + Linux | Varies | macOS only | **All 3 platforms** |
| Bring Your Own Subscription (no proxy markup) | — | Yes | **Yes** |
| Git Worktrees + zero-pollution local Git-ref Checkpoints + Auto-Fix | Partial | Yes | **Yes** |
| Serverless E2EE cross-machine P2P Mesh (LAN + `iroh` + custom relay) | — | Cloud roadmap | **Built-in** |

---

## Core Highlights

### 1. Multi-Agent Group Chat & Precision Context Control
- **Universal Agent Harnesses**: Mix local CLIs (`Hermes`, `Claude Code`, `Codex`, `Gemini CLI`, `OpenCode`, `Aider`), GUI IDEs via `--mcp-bridge` (zero extra port), and OpenAI-compatible HTTP APIs (`DeepSeek`, `OpenRouter`, `Ollama`) in one workspace.
- **Lead vs. Peer Mode + Guardrails**: Switch live between Lead `DispatchPlan` approval and Peer `@mention` collaboration; configure `max_auto_hops`, per-agent Strict Review (`anti_sycophancy`), `/blind` independent blind review, and A/B/C `@human` Decision Cards.
- **Queue-to-Followup & Incremental Cursors**: Never force-kill a streaming agent when you add follow-ups; concurrent per-agent `delivered_seq` cursors feed only unread messages, while cold-start newcomers receive transparent editable room context + on-demand `chat_history.md` lookup.
- **Dual-Timeout Protection**: 5-minute idle hang circuit breaker + configurable total task budget (10 / 30 / 60 min) with partial output preservation (`Interrupted` badge).

### 2. Git Safety, Diff Review & Auto-Fix Loop
- **Direct Collaboration or Worktree Isolation**: Work directly on your main directory (with automatic Git-ref checkpoint snapshots before edits) or flip individual agents to isolated `.worktrees/` branches with automatic `.env` copy and side-effect-free `git merge-tree` conflict prechecks.
- **Batch Diff Review & Auto-Fix**: Click changed lines to collect batch review comments, run local verification (`cargo test`, `npm run build`, `pytest`, auto-detected per repo), and dispatch failures straight to any `@agent` with optional capped **Auto-Reverify** (1–3 rounds).
- **Cross-Agent Diff Review**: One click to ask another agent to independently audit uncommitted changes.

### 3. Persistent Room Artifacts & Rich Markdown
- **Independent Artifact Library**: Archive long specs, GFM tables, Mermaid architecture diagrams, and code snippets from any message into the room's persistent Artifact tab (survives chat history clears).
- **Versioned Revisions & Wide Reader**: Iterate on artifacts back in chat to append `v2/v3` revisions, switch versions, export `.md`, or pin an artifact directly to room context.

### 4. Zero-Config E2EE Cross-Machine P2P Mesh
- **Paste-One-Code Connection (`agora://v1/...`)**: Pair two computers across LAN or NAT without buying a cloud server or configuring port forwarding.
- **Dual-Track Routing (`auto` / `iroh` / `relay` / `lan`)**: Automatically prefers LAN `ws://`, then built-in Rust **`iroh` QUIC P2P hole-punching**, with fallback to optional self-hosted **`agora-relay`** (application-layer **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** E2EE over WSS or HTTPS long-polling).
- **Cross-Machine Skill Sync & Distributed MCP Gateway**: Compare and sync Skills by content hash across nodes, and invoke whitelisted remote MCP tools in place without moving API keys.

### 5. Local-First Compliance, Bilingual UI & Observability
- **Bilingual UI (English / 简体中文)** + 4 curated themes (Warm, Light, Dark, Vibrant) in **Settings (`Ctrl+,`)**.
- **Room-Level `local_only` Lock**: One click to block all cross-machine dispatch, Skill sync, and MCP forwarding for sensitive repositories.
- **In-App Log Drawer (`Ctrl+\``)**: Structured action/system/error timeline, daily rotating redacted JSONL logs, and one-click diagnostic bundle export.

---

## Architecture

```mermaid
flowchart LR
    UI["Desktop UI (React 19 + TypeScript + i18n)"]
    HUB["AgoraHub (Rust / SQLite WAL / State Machine)"]
    CLI["Local CLI Agents (Claude Code / Codex / Hermes / Gemini)"]
    MCP["Zero-Port MCP Bridge (Named Pipe / Unix Socket)"]
    IDE["GUI IDEs (Cursor / Antigravity / Claude Desktop / WorkBuddy)"]
    GIT["Git Worktree, Checkpoints & Local Verify Engine"]
    MESH["E2EE P2P Mesh (LAN WS + iroh QUIC + agora-relay)"]

    UI <--> HUB
    HUB <--> CLI
    HUB <--> MCP <--> IDE
    HUB <--> GIT
    HUB <--> MESH
```

---

## Quick Start

### Option 1: Download Prebuilt Binary
Download the latest release from [GitHub Releases](https://github.com/longjiecao/agora/releases):
- **Windows**: Run `agora-desktop.exe` directly.
- **macOS (Apple Silicon & Intel)**: Open the `.dmg`, drag `Agora.app` to `/Applications`, then clear Gatekeeper quarantine (until Apple Developer notarization is enabled):
  ```bash
  xattr -cr /Applications/Agora.app
  ```

### Option 2: Connect Your GUI IDE via Zero-Port MCP
Click the plug icon next to any detected IDE in Agora's left sidebar for one-click injection, or add manually to your IDE's MCP config:

```json
{
  "mcpServers": {
    "agora": {
      "command": "/path/to/agora-desktop",
      "args": ["--mcp-bridge", "--handle", "cursor"]
    }
  }
}
```

### Option 3: Build from Source

```bash
# Install frontend dependencies
npm ci

# Run Rust core unit tests (including iroh P2P & E2EE tests)
cargo test -p agora-core --features iroh-mesh

# Check full Rust workspace
cargo check --workspace

# Build production desktop app
npx tauri build --no-bundle
```

> **macOS / Linux builders**: If `rust-toolchain.toml` is present and pins a Windows GNU target, remove it or run `rustup override set stable` first.

---

## Single Executable — 3 Modes

1. **Desktop App (default)**: Launches the 3-pane desktop GUI, local IPC Hub, and symmetric P2P Mesh node.
2. **Zero-Port MCP Bridge (`--mcp-bridge --handle <name>`)**: Bridges any MCP-capable GUI IDE over local Named Pipe / Unix Domain Socket.
3. **Headless Server (`--headless`)**: Runs Agora on a Linux server or secondary workstation without a GUI.

---

## Security & License

- See [SECURITY.md](./SECURITY.md) for Agora's local-first threat model, E2EE protocol, and vulnerability reporting.
- See [CONTRIBUTING.md](./CONTRIBUTING.md) for development guidelines.
- Licensed under the [MIT License](./LICENSE).
