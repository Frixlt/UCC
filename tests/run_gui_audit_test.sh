#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

# shellcheck source=tests/lib_test_env.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib_test_env.sh"

ucc_require_private_bus
ucc_setup_isolated_home
export QT_QPA_PLATFORM=offscreen
"$@"
