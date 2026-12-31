#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Parallel local test runner using cargo-nextest (when installed) across independent workspaces.
set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"
REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

LOG_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ucc-test-fast.XXXXXX")"
trap 'rm -rf "$LOG_DIR"' EXIT

START_TS=$(date +%s)
USE_NEXTEST=0
if command -v cargo-nextest >/dev/null 2>&1; then
  USE_NEXTEST=1
fi

echo "==> ucc test-fast (nextest=${USE_NEXTEST}, jobs=$(nproc))"

run_lane() {
  local name="$1"
  shift
  local t0 t1 rc=0
  t0=$(date +%s)
  if "$@" >"$LOG_DIR/$name.log" 2>&1; then
    rc=0
  else
    rc=$?
  fi
  t1=$(date +%s)
  printf '%s %d %d\n' "$name" "$rc" "$((t1 - t0))" >"$LOG_DIR/$name.status"
  return "$rc"
}

ws_cmd() {
  if (( USE_NEXTEST )); then
    dbus-run-session -- cargo nextest run --workspace --locked --offline --no-fail-fast --status-level slow
  else
    dbus-run-session -- cargo test -q --workspace --locked --offline --no-fail-fast
  fi
}

ui_cmd() {
  if (( USE_NEXTEST )); then
    cargo nextest run --manifest-path crates/ucc-ui/Cargo.toml --locked --offline --no-fail-fast
  else
    cargo test -q --manifest-path crates/ucc-ui/Cargo.toml --locked --offline
  fi
}

tools_cmd() {
  if (( USE_NEXTEST )); then
    cargo nextest run --manifest-path tools/Cargo.toml --workspace --cargo-profile sim-mode-a --locked --offline --no-fail-fast
  else
    cargo test -q --manifest-path tools/Cargo.toml --workspace --profile sim-mode-a --locked --offline
  fi
}

xtask_cmd() {
  cargo run -q -p xtask --locked --offline -- arch-check >/dev/null && \
  cargo run -q -p xtask --locked --offline -- check-versions >/dev/null && \
  cargo run -q -p xtask --locked --offline -- test-hygiene >/dev/null && \
  cargo run -q -p xtask --locked --offline -- formal-check >/dev/null && \
  cargo run -q -p xtask --locked --offline -- layer-freeze >/dev/null
}

ws_and_xtask_cmd() {
  ws_cmd && xtask_cmd
}

pids=()
run_lane ws-and-xtask ws_and_xtask_cmd & pids+=($!)
run_lane ucc-ui ui_cmd & pids+=($!)
run_lane tools-sim tools_cmd & pids+=($!)
run_lane sleep-py python3 -m unittest tests/test_sleep_install.py -v & pids+=($!)

FAILED=0
for pid in "${pids[@]}"; do
  if ! wait "$pid"; then
    FAILED=1
  fi
done

END_TS=$(date +%s)
echo "==> Summary (wall-clock: $((END_TS - START_TS))s)"
for name in ws-and-xtask ucc-ui tools-sim sleep-py; do
  read -r _ rc elapsed <"$LOG_DIR/$name.status"
  if (( rc == 0 )); then
    printf '  [PASS] %-14s %3ss\n' "$name" "$elapsed"
  else
    printf '  [FAIL] %-14s %3ss (exit %d)\n' "$name" "$elapsed" "$rc"
    echo "--- tail $name.log ---"
    tail -n 60 "$LOG_DIR/$name.log"
  fi
done

exit "$FAILED"
