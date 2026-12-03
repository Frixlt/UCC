# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154
# ucc-rusted release; no private settings or kernel driver bundled.
pkgname=ucc-rusted
pkgver=1.0.1
_distver=1.0.1
pkgrel=1
epoch=1
pkgdesc='ucc-rusted: Rust system control daemon, CLI, tray, and Qt6 GUI for Uniwill/Clevo/TUXEDO laptops'
arch=('x86_64')
url='https://github.com/Frixlt/UCC'
license=('GPL-3.0-or-later')
depends=('qt6-base' 'qt6-charts' 'systemd-libs' 'dbus' 'polkit' 'hicolor-icon-theme' 'libxcb')
makedepends=('cmake' 'ninja' 'pkgconf' 'rust')
optdepends=('uwcc-dkms>=1.1.0pre.1: native Rust-for-Linux Uniwill EC/WMI/hwmon driver (/dev/uwcc, protected dead-man UAPI)'
            'tuxedo-drivers: legacy TUXEDO hardware interface'
            'bluez: Bluetooth water cooler'
            'kscreen: KDE refresh-rate offers'
            'qt6-wayland: native Wayland desktop clients')
provides=("uniwill-control-center=$epoch:$pkgver" "frixit-control-center=$epoch:$pkgver")
conflicts=('uniwill-control-center' 'uniwill-control-center-mechrevo' 'frixit-control-center')
replaces=('frixit-control-center')
options=('!debug')
install=ucc.install
# Settings are created/imported locally, never shipped in the public package.
# Release tarball checksum is populated by `cargo xtask release` (or overridden via UCC_TARBALL_SHA256).
# Local source-tree builds set UCC_SOURCE_DIR=/path/to/UCC and bypass tarball download.
_release_sha256='d7436630403bc4cf925316fd2fa9b14f98ec6fed0c4a0f5779a1743c9a512a83'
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

build() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  (cd "$source_root" || exit 1; unset RUSTFLAGS; CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" cargo build --workspace --bins --release --locked --offline --target-dir "$srcdir/rust")
  cmake -S "$source_root" -B "$srcdir/build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR=lib \
    -DBUILD_GUI=ON -DBUILD_CLI=OFF -DBUILD_DESKTOP_TRAY=OFF -DBUILD_SESSION_AGENT=OFF \
    -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_TESTS=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON
  cmake --build "$srcdir/build" -j"$(nproc)"
}

check() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  (cd "$source_root" || exit 1; unset RUSTFLAGS; CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" dbus-run-session -- cargo test --workspace --release --locked --offline --target-dir "$srcdir/rust")
  bash "$source_root/scripts/check_gui_ldd.sh" "$srcdir/build/bin/ucc-gui"
}

package() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  DESTDIR="$pkgdir" cmake --install "$srcdir/build"
  "$srcdir/rust/release/xtask" install-runtime "$pkgdir/usr" "$srcdir/rust/release"
  install -dm755 "$pkgdir/etc/ucc"
  install -Dm644 "$source_root/COPYING" \
    "$pkgdir/usr/share/licenses/$pkgname/COPYING"
}
