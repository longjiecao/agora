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
