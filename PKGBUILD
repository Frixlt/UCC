# SPDX-License-Identifier: GPL-3.0-or-later
# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154
# ucc-rusted release; no private settings or kernel driver bundled.
pkgname=ucc-rusted
pkgver=1.1.3
_distver=1.1.3
pkgrel=1
epoch=1
pkgdesc='ucc-rusted: Rust system control daemon, CLI, tray, and Qt6 GUI for Uniwill/Clevo/TUXEDO laptops'
arch=('x86_64')
url='https://github.com/Frixlt/UCC'
license=('GPL-3.0-or-later')
depends=('qt6-base' 'qt6-charts' 'qt6-svg' 'systemd-libs' 'dbus' 'polkit' 'hicolor-icon-theme' 'libxcb')
makedepends=('cmake' 'ninja' 'pkgconf' 'rust')
optdepends=('uwcc-dkms>=1.1.3: native Rust-for-Linux Uniwill EC/WMI/hwmon driver (/dev/uwcc, protected dead-man UAPI)'
            'tuxedo-drivers: legacy TUXEDO hardware interface'
            'bluez: Bluetooth water cooler'
            'kscreen: KDE refresh-rate offers'
            'qt6-wayland: native Wayland desktop clients')
provides=("uniwill-control-center=$epoch:$pkgver" "frixit-control-center=$epoch:$pkgver")
conflicts=('uniwill-control-center' 'uniwill-control-center-mechrevo' 'frixit-control-center')
replaces=('frixit-control-center')
options=('!debug')
backup=('etc/xdg/autostart/ucc-desktop-tray.desktop' 'etc/xdg/autostart/ucc-session-agent.desktop')
install=ucc.install
# Settings are created/imported locally, never shipped in the public package.
# Release tarball checksum is populated by `cargo xtask release` (or overridden via UCC_TARBALL_SHA256).
# Local source-tree builds set UCC_SOURCE_DIR=/path/to/UCC and bypass tarball download.
# Low-impact local build (limits both Cargo and CMake/Ninja stages):
#   UCC_SOURCE_DIR=/path/to/UCC MAKEFLAGS=-j2 makepkg -sf
#   (or set CARGO_BUILD_JOBS=2 / CMAKE_BUILD_PARALLEL_LEVEL=2)
_release_sha256='99c96d98ea1ecd3c3f864145612ec965a20b8e648767506425975f21cf7268a6'
[[ -z ${UCC_SOURCE_DIR:-} || $UCC_SOURCE_DIR = /* ]] || UCC_SOURCE_DIR="$startdir/$UCC_SOURCE_DIR"
if [[ -n ${UCC_SOURCE_DIR:-} ]]; then
  source=()
  sha256sums=()
else
  source=("ucc-$_distver.tar.gz::$url/releases/download/v$_distver/ucc-$_distver.tar.gz")
  sha256sums=("${UCC_TARBALL_SHA256:-$_release_sha256}")
fi

_encoded_rustflags() {
  local source_root=$1
  local -a flags=()
  if [[ -n ${CARGO_ENCODED_RUSTFLAGS:-} ]]; then
    IFS=$'\x1f' read -r -a flags <<< "$CARGO_ENCODED_RUSTFLAGS"
  elif [[ -n ${RUSTFLAGS:-} ]]; then
    read -r -a flags <<< "$RUSTFLAGS"
  fi
  flags+=(
    "--remap-path-prefix=${source_root}=."
    "--remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
  )
  local IFS=$'\x1f'
  printf '%s' "${flags[*]}"
}

prepare() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  (cd "$source_root" || exit 1; cargo fetch --locked --target "$(rustc --print host-tuple)")
}

_extract_makeflags_jobs() {
  local raw="${1:-}"
  local token expect_val=0 jobs=""
  local -a tokens=()
  read -r -a tokens <<< "$raw"
  for token in "${tokens[@]}"; do
    if (( expect_val )); then
      expect_val=0
      if [[ "$token" =~ ^[1-9][0-9]*$ ]]; then
        jobs="$token"
        continue
      fi
    fi
    case "$token" in
      -j|--jobs)
        expect_val=1
        ;;
      -j[1-9]*)
        if [[ "${token#-j}" =~ ^[1-9][0-9]*$ ]]; then
          jobs="${token#-j}"
        fi
        ;;
      --jobs=*)
        if [[ "${token#--jobs=}" =~ ^[1-9][0-9]*$ ]]; then
          jobs="${token#--jobs=}"
        fi
        ;;
    esac
  done
  printf '%s' "$jobs"
}

_cmake_build_jobs() {
  if [[ "${CMAKE_BUILD_PARALLEL_LEVEL:-}" =~ ^[1-9][0-9]*$ ]]; then
    printf '%s' "$CMAKE_BUILD_PARALLEL_LEVEL"
    return 0
  fi
  local mf_jobs
  mf_jobs=$(_extract_makeflags_jobs "${MAKEFLAGS:-}")
  if [[ -n "$mf_jobs" ]]; then
    printf '%s' "$mf_jobs"
    return 0
  fi
  if [[ "${CARGO_BUILD_JOBS:-}" =~ ^[1-9][0-9]*$ ]]; then
    printf '%s' "$CARGO_BUILD_JOBS"
    return 0
  fi
  nproc
}

_cargo_build_jobs() {
  if [[ "${CARGO_BUILD_JOBS:-}" =~ ^[1-9][0-9]*$ ]]; then
    printf '%s' "$CARGO_BUILD_JOBS"
    return 0
  fi
  _cmake_build_jobs
}

build() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags cargo_jobs cmake_jobs
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  cargo_jobs=$(_cargo_build_jobs)
  cmake_jobs=$(_cmake_build_jobs)
  (cd "$source_root" || exit 1; unset RUSTFLAGS; CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" cargo build --workspace --bins --release --locked --offline --target-dir "$srcdir/rust")
  cmake -S "$source_root" -B "$srcdir/build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR=lib \
    -DBUILD_GUI=ON -DBUILD_CLI=OFF -DBUILD_DESKTOP_TRAY=OFF -DBUILD_SESSION_AGENT=OFF \
    -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_TESTS=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON
  cmake --build "$srcdir/build" --parallel "$cmake_jobs"
}

check() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags cargo_jobs
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  cargo_jobs=$(_cargo_build_jobs)
  (cd "$source_root" || exit 1; unset RUSTFLAGS; CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" dbus-run-session -- cargo test --workspace --release --locked --offline --target-dir "$srcdir/rust")
  bash "$source_root/scripts/check_gui_ldd.sh" "$srcdir/build/bin/ucc-gui"
}

package() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  DESTDIR="$pkgdir" cmake --install "$srcdir/build"
  "$srcdir/rust/release/xtask" install-runtime "$pkgdir/usr" "$srcdir/rust/release"
  (
    cli_stage="$(mktemp -d)"
    trap 'rm -rf "$cli_stage"' EXIT
    "$srcdir/rust/release/xtask" manpages "$cli_stage/man"
    "$srcdir/rust/release/xtask" completions "$cli_stage/completions"
    install -Dm644 "$cli_stage/man/ucc-cli.1" \
      "$pkgdir/usr/share/man/man1/ucc-cli.1"
    install -Dm644 "$cli_stage/completions/ucc-cli.bash" \
      "$pkgdir/usr/share/bash-completion/completions/ucc-cli"
    install -Dm644 "$cli_stage/completions/_ucc-cli" \
      "$pkgdir/usr/share/zsh/site-functions/_ucc-cli"
    install -Dm644 "$cli_stage/completions/ucc-cli.fish" \
      "$pkgdir/usr/share/fish/vendor_completions.d/ucc-cli.fish"
  )
  install -dm755 "$pkgdir/etc/ucc"
  install -Dm644 "$source_root/COPYING" \
    "$pkgdir/usr/share/licenses/$pkgname/COPYING"
}
