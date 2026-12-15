//! Agora core library.
//!
//! Layering (no Tauri dependency here so everything is unit-testable):
//! - [`models`]   shared domain types
//! - [`proc`]     Windows hidden-console process helpers
//! - [`db`]       SQLite (WAL) storage + crash recovery
//! - [`worktree`] git worktree engine (create w/ .env copy, diff, precheck, merge)

pub mod db;
pub mod models;
pub mod proc;
pub mod worktree;

pub use models::*;
