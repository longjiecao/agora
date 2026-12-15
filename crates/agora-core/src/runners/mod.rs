//! Concrete AgentRunner implementations.
//!
//! - [`hermes`]      : Local Hermes CLI runner (`--query-file` + `--format stream-json`)
//! - [`generic_cli`] : Universal CLI harness runner (Claude Code / Codex / Gemini / OpenCode / Aider)
//! - [`http_openai`] : Zero-subprocess OpenAI-compatible HTTP runner (DeepSeek / Ollama / etc.)

pub mod generic_cli;
pub mod hermes;
pub mod http_openai;
