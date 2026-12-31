#!/usr/bin/env bash
# Current 0.3.1 CLI guards; historical v4->v5 tutorial is explicitly archived.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
BIN="${RENA_BIN:-${CARGO_TARGET_DIR:-$ROOT/target}/release/rena.exe}"
[ -x "$BIN" ] || { echo "FAIL: binary missing: $BIN"; exit 1; }
WORK="${RENA_DOC_SMOKE_WORK:-$ROOT/target/doc-smoke/migrate-v6-$$-${RANDOM}}"
"${PYTHON:-python}" "$ROOT/scripts/doc-smoke/migrate_guard.py" "$BIN" "$WORK"
