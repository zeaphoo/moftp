#!/usr/bin/env bash
# One-command real-server integration runner (T12.2 + T12.3).
# Starts the server matrix, builds moftp, runs contract + e2e tests,
# then stops all servers and removes /tmp/moftp via trap cleanup.

set -Eeuo pipefail
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR/.."

cargo build --workspace
exec "$SCRIPT_DIR/server_matrix.sh" run \
  cargo test --workspace --test contract --test e2e -- --nocapture
