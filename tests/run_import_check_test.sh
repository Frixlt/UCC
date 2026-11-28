#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <python3> <source_dir>" >&2
    exit 2
fi

PYTHON_BIN="$1"
SOURCE_DIR="$2"

if [[ -d "${HOME:-}/.cargo/bin" ]]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

resolve_bin() {
    local target_dir="${CARGO_TARGET_DIR:-${SOURCE_DIR}/target}"
    if [[ "${target_dir}" != /* ]]; then
        target_dir="${SOURCE_DIR}/${target_dir}"
    fi
    local triple_sub=""
    if [[ -n "${CARGO_BUILD_TARGET:-}" ]]; then
        triple_sub="/${CARGO_BUILD_TARGET}"
    fi
    if [[ -x "${target_dir}${triple_sub}/debug/ucc-import-check" ]]; then
        printf '%s\n' "${target_dir}${triple_sub}/debug/ucc-import-check"
        return 0
    fi
    if [[ -x "${target_dir}${triple_sub}/release/ucc-import-check" ]]; then
        printf '%s\n' "${target_dir}${triple_sub}/release/ucc-import-check"
        return 0
    fi
    return 1
}

BIN=""
if [[ -n "${UCC_IMPORT_CHECK_BIN:-}" ]]; then
    if [[ ! -x "${UCC_IMPORT_CHECK_BIN}" ]]; then
        echo "ERROR: UCC_IMPORT_CHECK_BIN is set to '${UCC_IMPORT_CHECK_BIN}', which is not an executable file." >&2
        exit 1
    fi
    BIN="${UCC_IMPORT_CHECK_BIN}"
else
    if ! BIN="$(resolve_bin)"; then
        if ! command -v cargo >/dev/null 2>&1; then
            echo "ERROR: ucc-import-check binary not found and 'cargo' is not in PATH." >&2
            echo "Hint: pre-build 'cargo build -p uccd --bin ucc-import-check' or pass UCC_IMPORT_CHECK_BIN=/path/to/ucc-import-check." >&2
            exit 1
        fi
        cargo_args=(build --manifest-path "${SOURCE_DIR}/Cargo.toml" -p uccd --bin ucc-import-check --locked)
        if [[ "${UCC_CARGO_OFFLINE:-0}" == "1" ]]; then
            cargo_args+=(--offline)
        fi
        (cd "${SOURCE_DIR}" && cargo "${cargo_args[@]}")
        BIN="$(resolve_bin)"
    fi
fi

if [[ ! -x "${BIN}" ]]; then
    echo "ERROR: resolved ucc-import-check binary '${BIN}' is not executable." >&2
    exit 1
fi

exec "${PYTHON_BIN}" "${SOURCE_DIR}/tests/test_import_check.py" "${BIN}"
