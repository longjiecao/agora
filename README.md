# Agora

Local multi-agent group-chat & Git Worktree orchestrator built with **Rust + Tauri v2 + React/TypeScript**.

## Architecture

- `crates/agora-core`: Core library (SQLite WAL storage + crash recovery, Git Worktree engine with `.env` auto-copy & `git merge-tree` conflict precheck, Windows Named Pipe IPC, pluggable `AgentRunner` trait + `CliHermesRunner` with `stream-json` parsing & Windows Job Object process-tree cleanup, unified Skill/MCP asset discovery, and the `AgoraHub` orchestrator + MCP JSON-RPC 2.0 server).
- `crates/agora-mcp-bridge`: Ultra-lightweight `stdio <-> \\.\pipe\agora-hub` relay for Antigravity 2.0 (`@agy`) and external MCP clients.
- `src-tauri` + `src`: Tauri v2 three-pane desktop UI (Workspaces & Roster, Group Chat with Lead dispatch-plan approval / configurable auto-hop limit / Mid-Task Steering / A/B/C Decision Cards, and Worktree Diff with inline line comments & one-click safe merge).

## Development

```powershell
# Run core unit tests
cargo test -p agora-core

# Build MCP bridge binary
cargo build -p agora-mcp-bridge

# Launch Agora desktop app in dev mode
npm run tauri dev
```

## Connecting Antigravity 2.0 (`@agy`) via MCP

Add the following entry to `C:\Users\17662\.gemini\config\mcp_config.json`:

```json
{
  "mcpServers": {
    "agora": {
      "command": "H:/agora/target/debug/agora-mcp-bridge.exe",
      "env": {
        "AGORA_IPC_PIPE": "\\\\.\\pipe\\agora-hub"
      }
    }
  }
}
```

Then in Antigravity 2.0, ask `@agy` to call `board_register` and `board_listen` to join the live Agora group chat.
