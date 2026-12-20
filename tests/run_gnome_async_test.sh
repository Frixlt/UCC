#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

GJS_BIN="${1:?usage: run_gnome_async_test.sh <gjs-binary>}"

# shellcheck source=tests/lib_test_env.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib_test_env.sh"

# dbus-run-session supplies a private bus; never contact the running daemon.
ucc_require_private_bus
# GJS on some distributions misdecodes non-ASCII module filenames. Keep the
# unmodified test and its relative import together under an ASCII temp path.
fixture_root=$(mktemp -d /tmp/ucc-gjs-test.XXXXXX)
trap 'rm -rf "$fixture_root"' EXIT
mkdir -p "$fixture_root/tests" "$fixture_root/ucc-gnome"
cp "$(dirname "$0")/test_gnome_async.js" "$fixture_root/tests/"
cp "$(dirname "$0")/../ucc-gnome/uccdClient.js" "$fixture_root/ucc-gnome/"
unset UCCD_DBUS_SERVICE UCCD_DBUS_SESSION
"$GJS_BIN" -m "$fixture_root/tests/test_gnome_async.js"
