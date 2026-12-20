#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-2.0-only
# Stage exactly the PKGBUILD payload. Never install a package or load a module.
set -euo pipefail
export LC_ALL=C
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
[[ $# -gt 0 ]] || { echo "usage: $0 /path/to/kernel/build [...]" >&2; exit 2; }
(
    export UCC_SOURCE_DIR=$root
    export pkgdir=$tmp/pkg
    # shellcheck source=/dev/null
    source "$root/packaging/arch/PKGBUILD"
    package
)
for headers in "$@"; do
    (
        kernel_source_dir=$(realpath "$headers")
        kernelver=$(<"$kernel_source_dir/include/config/kernel.release")
        mkdir "$tmp/$kernelver"
        cd "$tmp/$kernelver"
        cp -a "$tmp"/pkg/usr/src/uwcc-rs-*/. .
        # shellcheck source=/dev/null
        source ./dkms.conf
        [[ $AUTOINSTALL == yes && -z ${BUILD_EXCLUSIVE_CONFIG:-} ]]
        [[ ${BUILT_MODULE_NAME[0]} == uwcc_rs ]]
        bash -ec "${MAKE[0]/#make/make -j2 KERNELRELEASE=$kernelver}" 2>&1 | tee build.log
        if grep -Ei 'objtool:|error\[E0514\]' build.log; then exit 1; fi
        [[ $(modinfo -F vermagic uwcc_rs.ko) == "$kernelver "* ]]
        [[ $(modinfo -F uwcc_core uwcc_rs.ko) == rust-no-std ]]
        objdump -dr src/uwcc_rs.o > rust.asm
        grep -q '<uwcc_rs_ioctl_ec_write>:' rust.asm
        if grep -E '%([xyz]mm[0-9]+|mm[0-7]|st\()' rust.asm; then exit 1; fi
        config="$kernel_source_dir/include/config/auto.conf"
        if grep -qx CONFIG_X86_KERNEL_IBT=y "$config"; then grep -q endbr64 rust.asm; fi
        if grep -qx CONFIG_MITIGATION_RETHUNK=y "$config"; then
            grep -q __x86_return_thunk rust.asm
            if grep -E '[[:space:]]ret[q]?[[:space:]]*$' rust.asm; then exit 1; fi
        fi
        echo "PASS: $kernelver (no_std Rust)"
    )
done
