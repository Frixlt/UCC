#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <python3> <source_dir>" >&2
    exit 2
fi

PYTHON_BIN="$1"
SOURCE_DIR="$2"
SOURCE_DIR="$(cd "$SOURCE_DIR" && pwd)"

# shellcheck source=tests/lib_test_env.sh
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib_test_env.sh"

if [[ -d "${HOME:-}/.cargo/bin" ]]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi

resolve_bin() {
    local target_dir
    local triple_sub
    target_dir="$(ucc_resolve_cargo_target_dir "${SOURCE_DIR}")"
    triple_sub="$(ucc_cargo_triple_sub)"
    local dbg="${target_dir}${triple_sub}/debug/ucc-import-check"
    local rel="${target_dir}${triple_sub}/release/ucc-import-check"
    if [[ -f "${rel}" && -x "${rel}" && -f "${dbg}" && -x "${dbg}" ]]; then
        if [[ "${UCC_TEST_PROFILE:-}" == "release" ]]; then
            printf '%s\n' "${rel}"
            return 0
        elif [[ "${UCC_TEST_PROFILE:-}" == "debug" ]]; then
            printf '%s\n' "${dbg}"
            return 0
        fi
        if [[ -n "${CI:-}" && "${CI,,}" != "0" && "${CI,,}" != "false" && "${CI,,}" != "no" ]]; then
            echo "ERROR: Both release and debug ucc-import-check exist in CI. Set UCC_IMPORT_CHECK_BIN or UCC_TEST_PROFILE=release|debug." >&2
            return 1
        fi
        echo "WARNING: Both release and debug ucc-import-check exist; defaulting to debug (set UCC_TEST_PROFILE=release|debug to override)." >&2
        printf '%s\n' "${dbg}"
        return 0
    fi
    if [[ -f "${rel}" && -x "${rel}" ]]; then
        printf '%s\n' "${rel}"
        return 0
    fi
    if [[ -f "${dbg}" && -x "${dbg}" ]]; then
        printf '%s\n' "${dbg}"
        return 0
    fi
    return 1
}

BIN=""
if [[ -n "${UCC_IMPORT_CHECK_BIN:-}" ]]; then
    if [[ ! -f "${UCC_IMPORT_CHECK_BIN}" || ! -x "${UCC_IMPORT_CHECK_BIN}" ]]; then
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
        target_dir="$(ucc_resolve_cargo_target_dir "${SOURCE_DIR}")"
        mkdir -p "${target_dir}"
        cargo_args=(build --manifest-path "${SOURCE_DIR}/Cargo.toml" -p uccd --bin ucc-import-check --locked)
        if [[ "${UCC_CARGO_OFFLINE:-1}" == "1" ]]; then
            cargo_args+=(--offline)
        fi
        if command -v flock >/dev/null 2>&1; then
            (
                flock -x 9
                if ! resolve_bin >/dev/null; then
                    (cd "${SOURCE_DIR}" && cargo "${cargo_args[@]}")
                fi
            ) 9>"${target_dir}/.ucc-cargo-build.lock"
        else
            (cd "${SOURCE_DIR}" && cargo "${cargo_args[@]}")
        fi
        BIN="$(resolve_bin)"
    fi
fi

if [[ ! -f "${BIN}" || ! -x "${BIN}" ]]; then
    echo "ERROR: resolved ucc-import-check binary '${BIN}' is not executable." >&2
    exit 1
fi

exec "${PYTHON_BIN}" "${SOURCE_DIR}/tests/test_import_check.py" "${BIN}"
