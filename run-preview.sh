#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
project_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
exec cargo run --manifest-path "$project_root/crates/ucc-ui/Cargo.toml" --locked -- "$@"
