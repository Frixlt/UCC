#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

TEST_BIN="${1:?usage: run_rust_interop_test.sh <test-binary> <source-dir>}"
SOURCE_DIR="${2:?usage: run_rust_interop_test.sh <test-binary> <source-dir>}"
shift 2

if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
  echo "ERROR: DBUS_SESSION_BUS_ADDRESS is unset; run under dbus-run-session." >&2
  exit 1
fi
if [[ "${UCC_ALLOW_LIVE_SESSION_BUS:-0}" != "1" && "${DBUS_SESSION_BUS_ADDRESS}" == *"/run/user/"* ]]; then
  echo "ERROR: refusing to attach tests to live desktop session bus (${DBUS_SESSION_BUS_ADDRESS}); run under dbus-run-session." >&2
  exit 1
fi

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

test_home=$(mktemp -d)
trap 'rm -rf "$test_home"' EXIT
export HOME="$test_home" \
  XDG_CONFIG_HOME="$test_home/.config" \
  XDG_DATA_HOME="$test_home/.local/share" \
  XDG_STATE_HOME="$test_home/.local/state" \
  XDG_CACHE_HOME="$test_home/.cache"
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
export GIO_USE_VFS=local

TARGET_DIR="${CARGO_TARGET_DIR:-$SOURCE_DIR/target}"
if [[ "${TARGET_DIR}" != /* ]]; then
  TARGET_DIR="${SOURCE_DIR}/${TARGET_DIR}"
fi
TRIPLE_SUB=""
if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
  TRIPLE_SUB="/${CARGO_BUILD_TARGET}"
fi

if [[ -n "${UCC_INTEROP_DAEMON_BIN:-}" ]]; then
  if [[ ! -x "$UCC_INTEROP_DAEMON_BIN" ]]; then
    echo "ERROR: UCC_INTEROP_DAEMON_BIN is set to '$UCC_INTEROP_DAEMON_BIN', which is not an executable file." >&2
    exit 1
  fi
  DAEMON_BIN="$UCC_INTEROP_DAEMON_BIN"
else
  DAEMON_BIN="$TARGET_DIR${TRIPLE_SUB}/debug/examples/interop_daemon"
  if [[ ! -x "$DAEMON_BIN" ]]; then
    if command -v cargo >/dev/null 2>&1; then
      mkdir -p "$TARGET_DIR"
      build_daemon() {
        if [[ ! -x "$DAEMON_BIN" ]]; then
          (cd "$SOURCE_DIR" && cargo build --manifest-path "$SOURCE_DIR/Cargo.toml" --target-dir "$TARGET_DIR" -p uccd --example interop_daemon --locked --offline)
        fi
      }
      if command -v flock >/dev/null 2>&1; then
        if ! (
          flock -x 9
          build_daemon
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

if [[ ! -x "$DAEMON_BIN" ]]; then
  echo "Missing executable interop_daemon at: $DAEMON_BIN" >&2
  exit 1
fi

export UCC_INTEROP_DAEMON_BIN="$DAEMON_BIN"
status=0
"$TEST_BIN" "$@" || status=$?
exit "$status"
