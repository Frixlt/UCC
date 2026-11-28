# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154
# ucc-rusted release; no private settings or kernel driver bundled.
pkgname=ucc-rusted
pkgver=0.0.1
pkgrel=1
epoch=1
pkgdesc='ucc-rusted: Rust system control daemon, CLI, tray, and Qt6 GUI for Uniwill/Clevo/TUXEDO laptops'
arch=('x86_64')
url='https://github.com/Frixlt/UCC'
license=('GPL-3.0-or-later')
depends=('qt6-base' 'qt6-charts' 'systemd-libs' 'dbus' 'polkit' 'hicolor-icon-theme' 'libxcb')
makedepends=('cmake' 'ninja' 'git' 'pkgconf' 'rust')
checkdepends=('python' 'gjs' 'nodejs')
optdepends=('uwcc-dkms: native Rust-for-Linux Uniwill EC/WMI/hwmon driver (/dev/uwcc)'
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
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
if [[ -n ${UCC_SOURCE_DIR:-} ]]; then
  source=()
  sha256sums=()
else
  source=("$pkgname-$pkgver.tar.gz::$url/archive/refs/tags/v$pkgver.tar.gz")
  sha256sums=("${UCC_TARBALL_SHA256:-$_release_sha256}")
fi

prepare() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/UCC-$pkgver}
  (cd "$source_root" || exit 1; cargo fetch --locked)
}

build() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/UCC-$pkgver}
  (cd "$source_root" || exit 1; cargo build --workspace --bins --release --locked --offline --target-dir "$srcdir/rust")
  cmake -S "$source_root" -B "$srcdir/build" -G Ninja \
    -DCMAKE_BUILD_TYPE=Release -DCMAKE_INSTALL_PREFIX=/usr -DCMAKE_INSTALL_LIBDIR=lib \
    -DBUILD_GUI=ON -DBUILD_CLI=OFF -DBUILD_DESKTOP_TRAY=OFF -DBUILD_SESSION_AGENT=OFF \
    -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_TESTS=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON
  cmake --build "$srcdir/build" -j"$(nproc)"
}

check() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/UCC-$pkgver}
  (cd "$source_root" || exit 1; dbus-run-session -- cargo test --workspace --locked --offline --target-dir "$srcdir/rust")
  bash "$source_root/scripts/check_gui_ldd.sh" "$srcdir/build/bin/ucc-gui"
  python3 "$source_root/contrib/mechrevo/tests/test_migration.py"
}

package() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/UCC-$pkgver}
  DESTDIR="$pkgdir" cmake --install "$srcdir/build"
  "$srcdir/rust/release/xtask" install-runtime "$pkgdir/usr" "$srcdir/rust/release"
  install -Dm644 "$source_root/packaging/systemd/ucc-desktop-tray.service" \
    "$pkgdir/usr/lib/systemd/user/ucc-desktop-tray.service"
  install -Dm644 "$source_root/packaging/systemd/ucc-session-agent.service" \
    "$pkgdir/usr/lib/systemd/user/ucc-session-agent.service"
  install -dm755 "$pkgdir/usr/lib/systemd/system"
  ln -sfn uccd-sleep.service "$pkgdir/usr/lib/systemd/system/uccd-pre-sleep.service"
  install -dm755 "$pkgdir/etc/ucc"
  install -Dm644 "$source_root/COPYING" \
    "$pkgdir/usr/share/licenses/$pkgname/COPYING"
}
