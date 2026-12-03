#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")" && pwd)"
cd "$ROOT_DIR"

BIN="$ROOT_DIR/server/target/release/gdutnic-server"
if [ ! -x "$BIN" ] || [ "${REBUILD:-0}" = "1" ]; then
    echo "[start] 编译 Rust Release 服务端..."
    (cd "$ROOT_DIR/server" && cargo build --release)
fi

"$BIN" init-data
"$BIN" check-database
exec "$BIN" serve
