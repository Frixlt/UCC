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

export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
export GIO_USE_VFS=local
exec "$@"
