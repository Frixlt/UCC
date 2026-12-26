#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail
project_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

export UCC_READ_ONLY_PREVIEW=1

has_mock_flag=0
for arg in "$@"; do
  case "$arg" in
    --mock-window|--mock-battery)
      has_mock_flag=1
      ;;
  esac
done

extra_cargo_args=()
if [[ "$has_mock_flag" -eq 1 ]]; then
  extra_cargo_args+=(--features render-png)
else
  echo "WARNING: run-preview.sh sets UCC_READ_ONLY_PREVIEW=1, but no mock flag (--mock-window / --mock-battery) was passed." >&2
  echo "WARNING: Launching without '--features render-png' and a mock flag connects to the live uccd daemon in read-only mode." >&2
fi

exec cargo run --manifest-path "$project_root/crates/ucc-ui/Cargo.toml" --locked "${extra_cargo_args[@]}" -- "$@"
