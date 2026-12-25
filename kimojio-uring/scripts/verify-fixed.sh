#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
CRATE_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
TARGET_FILE="${CRATE_DIR}/src/fixed_core.rs"

if [[ -n "${VERUS:-}" ]]; then
    VERUS_BIN="${VERUS}"
elif command -v verus >/dev/null 2>&1; then
    VERUS_BIN="$(command -v verus)"
elif [[ -x "${HOME}/.local/verus/verus-x86-linux/verus" ]]; then
    VERUS_BIN="${HOME}/.local/verus/verus-x86-linux/verus"
else
    echo "error: verus binary not found. Set VERUS=/path/to/verus or add verus to PATH." >&2
    exit 1
fi

exec "${VERUS_BIN}" \
    --crate-type=lib \
    --edition=2024 \
    --num-threads 4 \
    --time \
    --triggers-mode silent \
    "${TARGET_FILE}" \
    "$@"
