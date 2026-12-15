#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."

echo "[Agora] Preparing macOS native Rust toolchain..."
# Remove Windows-GNU local toolchain pin if present
rm -f rust-toolchain.toml

echo "[Agora] Installing frontend dependencies..."
npm ci

echo "[Agora] Running core unit tests..."
cargo test -p agora-core

echo "[Agora] Building Agora macOS .app & .dmg..."
npx tauri build

echo "[Agora] Build complete! Artifacts:"
ls -lh target/release/bundle/dmg/*.dmg 2>/dev/null || true
ls -ld target/release/bundle/macos/*.app 2>/dev/null || true
