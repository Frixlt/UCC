#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

TEST_BIN="${1:?usage: run_rust_interop_test.sh <test-binary> <source-dir>}"
SOURCE_DIR="${2:?usage: run_rust_interop_test.sh <test-binary> <source-dir>}"
shift 2
SOURCE_DIR="$(cd "$SOURCE_DIR" && pwd)"

# shellcheck source=tests/lib_test_env.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib_test_env.sh"

ucc_require_private_bus

ORIG_HOME="${HOME:-}"
if [[ -z "${CARGO_HOME:-}" && -n "$ORIG_HOME" ]]; then
  export CARGO_HOME="$ORIG_HOME/.cargo"
fi
if [[ -z "${RUSTUP_HOME:-}" && -n "$ORIG_HOME" ]]; then
  export RUSTUP_HOME="$ORIG_HOME/.rustup"
fi
if [[ -n "$ORIG_HOME" && -d "$ORIG_HOME/.cargo/bin" ]]; then
  export PATH="$ORIG_HOME/.cargo/bin:$PATH"
fi

ucc_setup_isolated_home

TARGET_DIR="$(ucc_resolve_cargo_target_dir "$SOURCE_DIR")"
TRIPLE_SUB="$(ucc_cargo_triple_sub)"

if [[ -n "${UCC_INTEROP_DAEMON_BIN:-}" ]]; then
  if [[ ! -f "$UCC_INTEROP_DAEMON_BIN" || ! -x "$UCC_INTEROP_DAEMON_BIN" ]]; then
    echo "ERROR: UCC_INTEROP_DAEMON_BIN is set to '$UCC_INTEROP_DAEMON_BIN', which is not an executable file." >&2
    exit 1
  fi
  DAEMON_BIN="$UCC_INTEROP_DAEMON_BIN"
else
  DAEMON_BIN="$TARGET_DIR${TRIPLE_SUB}/debug/examples/interop_daemon"
  if [[ ! -f "$DAEMON_BIN" || ! -x "$DAEMON_BIN" ]]; then
    if [[ -f "$TARGET_DIR${TRIPLE_SUB}/release/examples/interop_daemon" && -x "$TARGET_DIR${TRIPLE_SUB}/release/examples/interop_daemon" ]]; then
      DAEMON_BIN="$TARGET_DIR${TRIPLE_SUB}/release/examples/interop_daemon"
    fi
  fi
  if [[ ! -f "$DAEMON_BIN" || ! -x "$DAEMON_BIN" ]]; then
    if command -v cargo >/dev/null 2>&1; then
      mkdir -p "$TARGET_DIR"
      build_daemon() {
        if [[ ! -f "$DAEMON_BIN" || ! -x "$DAEMON_BIN" ]]; then
          local cargo_args=(build --manifest-path "$SOURCE_DIR/Cargo.toml" --target-dir "$TARGET_DIR" -p uccd --example interop_daemon --locked)
          if [[ "${UCC_CARGO_OFFLINE:-1}" == "1" ]]; then
            cargo_args+=(--offline)
          fi
          (cd "$SOURCE_DIR" && cargo "${cargo_args[@]}")
        fi
      }
      if command -v flock >/dev/null 2>&1; then
        if ! (
          flock -x 9 && build_daemon
        ) 9>"$TARGET_DIR/.ucc-cargo-build.lock"; then
          echo "Offline cargo build of interop_daemon failed (possibly an empty CARGO_HOME cache)." >&2
          echo "Provide a prebuilt binary via UCC_INTEROP_DAEMON_BIN=/path/to/interop_daemon or pre-populate Cargo cache." >&2
          exit 1
        fi
      elif ! build_daemon; then
        echo "Offline cargo build of interop_daemon failed (possibly an empty CARGO_HOME cache)." >&2
        echo "Provide a prebuilt binary via UCC_INTEROP_DAEMON_BIN=/path/to/interop_daemon or pre-populate Cargo cache." >&2
        exit 1
      fi
    else
      echo "Cargo not found and no prebuilt UCC_INTEROP_DAEMON_BIN provided." >&2
      exit 1
    fi
  fi
fi

if [[ ! -f "$DAEMON_BIN" || ! -x "$DAEMON_BIN" ]]; then
  echo "Missing executable interop_daemon at: $DAEMON_BIN" >&2
  exit 1
fi

export UCC_INTEROP_DAEMON_BIN="$DAEMON_BIN"
unset UCC_READ_ONLY_PREVIEW
status=0
"$TEST_BIN" "$@" || status=$?
exit "$status"
