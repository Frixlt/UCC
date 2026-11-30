#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

GJS_BIN="${1:?usage: run_gnome_async_test.sh <gjs-binary>}"

if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
  echo "ERROR: DBUS_SESSION_BUS_ADDRESS is unset; run under dbus-run-session." >&2
  exit 1
fi
if [[ "${UCC_ALLOW_LIVE_SESSION_BUS:-0}" != "1" && "${DBUS_SESSION_BUS_ADDRESS}" == *"/run/user/"* ]]; then
  echo "ERROR: refusing to attach tests to live desktop session bus (${DBUS_SESSION_BUS_ADDRESS}); run under dbus-run-session." >&2
  exit 1
fi

# dbus-run-session supplies a private bus; never contact the running daemon.
export DBUS_SYSTEM_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS"
export GIO_USE_VFS=local
# GJS on some distributions misdecodes non-ASCII module filenames. Keep the
# unmodified test and its relative import together under an ASCII temp path.
fixture_root=$(mktemp -d /tmp/ucc-gjs-test.XXXXXX)
trap 'rm -rf "$fixture_root"' EXIT
mkdir -p "$fixture_root/tests" "$fixture_root/ucc-gnome"
cp "$(dirname "$0")/test_gnome_async.js" "$fixture_root/tests/"
cp "$(dirname "$0")/../ucc-gnome/uccdClient.js" "$fixture_root/ucc-gnome/"
"$GJS_BIN" -m "$fixture_root/tests/test_gnome_async.js"
