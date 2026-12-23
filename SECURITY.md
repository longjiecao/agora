# Security Policy

## Local-First & Zero-Trust Design

Agora is designed as a **local-first, Bring-Your-Own-Subscription (BYOS)** desktop application:

- **No central Agora cloud server** stores your prompts, source code, or API keys.
- **Room-level `local_only` compliance lock**: When enabled, cross-machine task dispatch, Skill sync, and remote MCP forwarding are blocked at both inbound and outbound boundaries.
- **End-to-End Encrypted Mesh**: Cross-machine communication over `agora-relay` uses application-layer **X25519 + HKDF-SHA256 + ChaCha20-Poly1305** with monotonic anti-replay nonces; `iroh` P2P channels use QUIC with mutual Ed25519 public-key authentication.
- **Secret Redaction**: Logs, diagnostic bundles, and stateless MCP templates automatically redact API keys, Bearer/Basic tokens, pairing codes, and CLI secret flags.
- **Third-Party IDE Trust Boundaries**: Agora never bypasses or forges security/approval files of external IDEs.

## Reporting a Vulnerability

If you discover a security vulnerability in Agora, **please do not open a public GitHub issue**.

Instead, please report it privately via **GitHub Security Advisories** (`Security` → `Advisories` → `Report a vulnerability` in this repository) with:
- A clear description of the vulnerability and impact
- Steps to reproduce or a minimal proof of concept
- Affected version / commit hash

We will acknowledge receipt promptly and work with you on a coordinated fix.
