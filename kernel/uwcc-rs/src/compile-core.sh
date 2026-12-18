#!/bin/sh
# SPDX-License-Identifier: GPL-2.0-only
# Compile one freestanding ELF object. Never link the userspace Rust runtime,
# import Linux .rmeta files, fetch dependencies, or modify the system sysroot.
set -eu
export LC_ALL=C
src=$1
obj=$2
shift 2
if [ "$CONFIG_X86_64" != y ]; then
	echo "uwcc-rs: only x86_64 kernel targets are supported" >&2
	exit 1
fi
: "${RUSTC:=rustc}"
: "${RUST_LIB_SRC:=$("$RUSTC" --print sysroot)/lib/rustlib/src/rust/library}"
core="$RUST_LIB_SRC/core/src/lib.rs"
if [ ! -f "$core" ]; then
	echo "uwcc-rs: missing $core (install rust-src matching $RUSTC)" >&2
	exit 1
fi

work=$(mktemp -d "$(dirname "$obj")/.uwcc-rust.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
trap 'exit 1' HUP INT TERM
# Scope unstable flags to these rustc invocations, as in Linux Kbuild.
export RUSTC_BOOTSTRAP=1
features=
if [ "$CONFIG_MITIGATION_RETPOLINE" = y ]; then
	features="+retpoline-external-thunk,+retpoline-indirect-branches,+retpoline-indirect-calls,"
fi
if [ "$CONFIG_MITIGATION_SLS" = y ]; then
	features="${features}+harden-sls-ijmp,+harden-sls-ret,"
fi
# Use this rustc's own target schema, soft-float ABI and data layout.
"$RUSTC" -Zunstable-options --print target-spec-json --target x86_64-unknown-none > "$work/base.json"
sed 's/"features": "/"features": "'"$features"'/' "$work/base.json" > "$work/uwcc.json"
if ! grep -Fq "\"features\": \"${features}" "$work/uwcc.json"; then
	echo "uwcc-rs: unrecognized rustc target format" >&2
	exit 1
fi
set -- -Zunstable-options --target "$work/uwcc.json" --crate-type rlib "$@"
"$RUSTC" "$@" --edition=2024 -Zalways-encode-mir=yes --emit=metadata --crate-name core "$core" -o "$work/libcore.rmeta"
set -- "$@" --edition=2021 --extern "core=$work/libcore.rmeta"
# Metadata only. Like the kernel, provide no userspace compiler runtime.
# Any operation requiring an out-of-line Rust helper must fail the build.
printf '%s\n' '#![no_std]' '#![allow(internal_features)]' '#![feature(compiler_builtins)]' '#![compiler_builtins]' |
	"$RUSTC" "$@" --emit=metadata --crate-name compiler_builtins - -o "$work/libcompiler_builtins.rmeta"
"$RUSTC" "$@" --extern "compiler_builtins=$work/libcompiler_builtins.rmeta" \
	--emit=obj --crate-name uwcc_rs "$src" -o "$work/core.o"
nm -u "$work/core.o" > "$work/undefined"
if ! awk '/ U (uwcc_[a-z0-9_]+|__x86_return_thunk|__x86_indirect_thunk_[a-z0-9]+|memcpy|memset|memmove)$/ {next}
	{print; failed=1} END {exit failed}' "$work/undefined" >&2; then
	echo "uwcc-rs: unexpected runtime dependency in Rust object" >&2
	exit 1
fi
mv "$work/core.o" "$obj"
