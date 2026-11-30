#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
  echo "ERROR: DBUS_SESSION_BUS_ADDRESS is unset; run under dbus-run-session." >&2
  exit 1
fi
if [[ "${UCC_ALLOW_LIVE_SESSION_BUS:-0}" != "1" && "${DBUS_SESSION_BUS_ADDRESS}" == *"/run/user/"* ]]; then
  echo "ERROR: refusing to attach tests to live desktop session bus (${DBUS_SESSION_BUS_ADDRESS}); run under dbus-run-session." >&2
  exit 1
fi

test_home=$(mktemp -d)
trap 'rm -rf "$test_home"' EXIT
export HOME="$test_home" \
  XDG_CONFIG_HOME="$test_home/.config" \
  XDG_DATA_HOME="$test_home/.local/share" \
  XDG_STATE_HOME="$test_home/.local/state" \
  XDG_CACHE_HOME="$test_home/.cache" \
  QT_QPA_PLATFORM=offscreen GIO_USE_VFS=local
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
"$@"
