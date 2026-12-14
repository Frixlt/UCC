#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Verify dynamic linkage invariants for the Slint ucc-ui release binary:
#   - no unresolved libraries ("not found")
#   - no GPU / OpenGL / Vulkan / NVML / Qt6 dynamic linkage
#     (libGL, libEGL, libvulkan, libnvidia-ml, libQt6; case-insensitive)

set -euo pipefail
export LC_ALL=C LANG=C

usage() {
  cat <<'EOF'
Usage: check_ui_ldd.sh <path-to-ucc-ui>

Checks `ldd` output for the ucc-ui binary against linkage invariants
(no `not found` and no case-insensitive match against
`libGL|libEGL|libvulkan|libnvidia-ml|libQt6`).

Testing / mock environment variables:
  UCC_LDD_BIN          Override `ldd` executable (default: ldd)
  UCC_LDD_OUTPUT       Provide raw `ldd` output directly (skips running ldd)
  UCC_LDD_OUTPUT_FILE  Read raw `ldd` output from a file (skips running ldd)
EOF
}

bin=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      if [ "$#" -gt 0 ]; then
        if [ -n "$bin" ]; then
          echo "ERROR: unexpected extra argument: $1" >&2
          usage >&2
          exit 2
        fi
        bin="$1"
        shift
      fi
      if [ "$#" -gt 0 ]; then
        echo "ERROR: unexpected extra arguments: $*" >&2
        usage >&2
        exit 2
      fi
      ;;
    -*)
      echo "ERROR: unknown option: $1" >&2
      usage >&2
      exit 2
      ;;
    *)
      if [ -n "$bin" ]; then
        echo "ERROR: unexpected extra argument: $1" >&2
        usage >&2
        exit 2
      fi
      bin="$1"
      shift
      ;;
  esac
done

ldd_out=""
target_label="${bin:-<mock>}"

if [ -n "${UCC_LDD_OUTPUT+x}" ]; then
  ldd_out="$UCC_LDD_OUTPUT"
elif [ -n "${UCC_LDD_OUTPUT_FILE:-}" ]; then
  if [ ! -f "$UCC_LDD_OUTPUT_FILE" ]; then
    echo "ERROR: UCC_LDD_OUTPUT_FILE does not exist: $UCC_LDD_OUTPUT_FILE" >&2
    exit 2
  fi
  if [ ! -r "$UCC_LDD_OUTPUT_FILE" ]; then
    echo "ERROR: UCC_LDD_OUTPUT_FILE is not readable: $UCC_LDD_OUTPUT_FILE" >&2
    exit 2
  fi
  ldd_out="$(<"$UCC_LDD_OUTPUT_FILE")"
else
  if [ -z "$bin" ]; then
    echo "ERROR: missing path to ucc-ui binary" >&2
    usage >&2
    exit 2
  fi
  if [ ! -f "$bin" ]; then
    echo "ERROR: binary not found: $bin" >&2
    exit 2
  fi
  if [ ! -r "$bin" ]; then
    echo "ERROR: binary is not readable: $bin" >&2
    exit 2
  fi
  ldd_cmd="${UCC_LDD_BIN:-ldd}"
  if ! command -v -- "$ldd_cmd" >/dev/null 2>&1; then
    echo "ERROR: ldd command not found: $ldd_cmd" >&2
    exit 2
  fi
  ldd_out="$("$ldd_cmd" -- "$bin")"
fi

if [[ "$ldd_out" != *[^[:space:]]* ]]; then
  echo "ERROR: empty ldd output for $target_label" >&2
  exit 1
fi

violations=0

check_forbidden() {
  local label="$1"
  local pattern="$2"
  local rc=0
  local line=""
  set +e
  [[ "$ldd_out" =~ $pattern ]]
  rc=$?
  set -e
  if [ "$rc" -eq 2 ]; then
    echo "ERROR: invalid regex for [$label]: $pattern" >&2
    exit 2
  fi
  if [ "$rc" -eq 0 ]; then
    echo "FAIL [$label]: forbidden ldd dependency detected in $target_label:" >&2
    while IFS= read -r line || [ -n "$line" ]; do
      if [[ "$line" =~ $pattern ]]; then
        printf '  %s\n' "$line" >&2
      fi
    done <<< "$ldd_out"
    violations=$((violations + 1))
  fi
}

check_forbidden_ci() {
  local label="$1"
  local pattern="$2"
  local matches=""
  local line=""
  matches="$(printf '%s\n' "$ldd_out" | grep -iE -- "$pattern" || true)"
  if [ -n "$matches" ]; then
    echo "FAIL [$label]: forbidden ldd dependency detected in $target_label:" >&2
    while IFS= read -r line; do
      printf '  %s\n' "$line" >&2
    done <<< "$matches"
    violations=$((violations + 1))
  fi
}

check_forbidden "statically linked" '(^|[[:space:]])statically linked([[:space:]]|$)'
check_forbidden "not a dynamic executable" '(^|[[:space:]])not a dynamic executable([[:space:]]|$)'
check_forbidden "not found" '(^|[[:space:]])not found([[:space:]]|$)'
check_forbidden_ci "forbidden GPU/Qt6 library" '(^|[[:space:]/])(libGL(\.so|X|ES|U|dispatch|vnd|api)|libEGL(\.so|[_.-])|libvulkan|libnvidia-ml|libQt6)'

if [ "$violations" -gt 0 ]; then
  echo "ERROR: $violations ldd invariant violation(s) found for $target_label" >&2
  exit 1
fi

has_resolved_lib=0
resolved_pattern='=>[[:space:]]+/[^[:space:]]+\.so(\.[0-9]+)*([[:space:]]|$)'
while IFS= read -r line || [ -n "$line" ]; do
  if [[ "$line" =~ $resolved_pattern ]]; then
    has_resolved_lib=1
    break
  fi
done <<< "$ldd_out"

if [ "$has_resolved_lib" -eq 0 ]; then
  echo "ERROR: no resolved dynamic library entries found in ldd output for $target_label" >&2
  exit 1
fi

echo "OK: ucc-ui ldd invariants satisfied ($target_label)"
