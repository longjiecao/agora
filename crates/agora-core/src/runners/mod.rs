//! Concrete AgentRunner implementations.
//!
//! - [`hermes`]      : Local Hermes CLI runner (`--query-file` + `--format stream-json`)
//! - [`generic_cli`] : Universal CLI harness runner (Antigravity / Claude Code / Codex / Gemini / OpenCode / Aider)
//! - [`acp`]         : Universal ACP (Agent Client Protocol) persistent long-connection runner
//! - [`http_openai`] : Zero-subprocess OpenAI-compatible HTTP runner (DeepSeek / Ollama / etc.)

pub mod acp;
pub mod generic_cli;
pub mod hermes;
pub mod http_openai;
pub mod models_probe;
