//! Agora core library.
//!
//! Layering (zero Tauri dependency so every module is unit-testable):
//! - [`models`]   shared domain types
//! - [`proc`]     Windows hidden-console process helpers
//! - [`db`]       SQLite (WAL) storage + crash recovery
//! - [`worktree`] git worktree engine (create w/ .env copy, diff, precheck, merge)
//! - [`ipc`]      single-instance Windows Named Pipe JSON-RPC IPC
//! - [`runner`]   pluggable AgentRunner trait + Windows Job Object guard
//! - [`runners`]  concrete engine adapters (Hermes CLI, extensible to Claude/Codex/HTTP)
//! - [`assets`]   zero-duplication Skill & MCP discovery/distillation
//! - [`hub`]      group-chat orchestrator + MCP JSON-RPC 2.0 server

pub mod assets;
pub mod db;
pub mod hub;
pub mod ipc;
pub mod log_bus;
pub mod mcp_gateway;
pub mod mesh;
pub mod mesh_dialer;
pub mod mesh_e2ee;
pub mod mesh_invite;
#[cfg(feature = "iroh-mesh")]
pub mod mesh_iroh;
pub mod mesh_transport;
pub mod models;
pub mod proc;
pub mod runner;
pub mod runners;
pub mod turn_classifier;
pub mod worktree;

pub use models::*;

/// Sniff the real image format from magic bytes instead of trusting the file
/// extension. Returns `None` for formats that must not be embedded into a prompt
/// as an `image` block — BMP and anything unrecognized — because many ACP/vision
/// models reject `image/bmp` with `-32602` (the same failure mode as a JPEG file
/// mislabeled `.png`).
pub fn image_mime_from_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}
