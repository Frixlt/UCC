#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

# Run on a fresh source export before creating a distribution archive.
cd -- "${1:?expected a source export directory}"
mkdir -p .cargo
if [[ -f .cargo/config.toml ]] && grep -Eq '^[[:space:]]*\[source\.(crates-io|vendored-sources)\]' .cargo/config.toml; then
  echo "ERROR: .cargo/config.toml already contains [source.crates-io] or [source.vendored-sources]; refusing to append duplicate TOML tables." >&2
  exit 1
fi
config=$(mktemp)
trap 'rm -f "$config"' EXIT
cargo vendor --locked --sync crates/ucc-ui/Cargo.toml --versioned-dirs vendor > "$config"
if [[ -s .cargo/config.toml ]]; then
  printf '\n' >> .cargo/config.toml
fi
cat "$config" >> .cargo/config.toml
