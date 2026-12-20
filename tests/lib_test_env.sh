#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later

ucc_require_private_bus() {
  if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
    echo "ERROR: DBUS_SESSION_BUS_ADDRESS is unset; run under dbus-run-session." >&2
    exit 1
  fi
  if [[ "${UCC_ALLOW_LIVE_SESSION_BUS:-0}" != "1" && "${DBUS_SESSION_BUS_ADDRESS}" == *"/run/user/"* ]]; then
    echo "ERROR: refusing to attach tests to live desktop session bus (${DBUS_SESSION_BUS_ADDRESS}); run under dbus-run-session." >&2
    exit 1
  fi
  export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
  export GIO_USE_VFS=local
  unset UCCD_DBUS_SERVICE UCCD_DBUS_SESSION
}

ucc_setup_isolated_home() {
  UCC_TEST_HOME="$(mktemp -d)"
  trap 'rm -rf "$UCC_TEST_HOME"' EXIT
  export HOME="$UCC_TEST_HOME" \
    XDG_CONFIG_HOME="$UCC_TEST_HOME/.config" \
    XDG_DATA_HOME="$UCC_TEST_HOME/.local/share" \
    XDG_STATE_HOME="$UCC_TEST_HOME/.local/state" \
    XDG_CACHE_HOME="$UCC_TEST_HOME/.cache"
}

ucc_resolve_cargo_target_dir() {
  local source_dir="$1"
  local target_dir="${CARGO_TARGET_DIR:-${source_dir}/target}"
  if [[ "${target_dir}" != /* ]]; then
    target_dir="${source_dir}/${target_dir}"
  fi
  printf '%s\n' "${target_dir}"
}

ucc_cargo_triple_sub() {
  if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
    printf '/%s\n' "${CARGO_BUILD_TARGET}"
  else
    printf '\n'
  fi
}
