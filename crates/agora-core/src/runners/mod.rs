//! Concrete AgentRunner implementations.
//!
//! - [`hermes`] : Local Hermes CLI runner (`--query-file` + `--format stream-json`)
//! - Future     : `claude`, `codex`, `http_openai`

pub mod hermes;
