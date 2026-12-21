# SPDX-License-Identifier: GPL-3.0-or-later
# shellcheck shell=bash
# shellcheck disable=SC2034,SC2154
# ucc-rusted v1.3 release; pure Rust + Slint stack (no Qt6/CMake dependencies).
pkgname=ucc-rusted
pkgver=1.3.0rc1
_distver=1.3.0-rc.1
pkgrel=1
epoch=1
pkgdesc='ucc-rusted: Rust system control daemon, CLI, tray, and Slint GUI for Uniwill/Clevo/TUXEDO laptops'
arch=('x86_64')
url='https://github.com/Frixlt/UCC'
license=('GPL-3.0-or-later')
depends=('systemd-libs' 'dbus' 'polkit' 'hicolor-icon-theme' 'libxcb' 'libxkbcommon' 'wayland' 'fontconfig' 'libglvnd')
makedepends=('pkgconf' 'rust>=1.95')
optdepends=('uwcc-dkms>=1.1.3: freestanding Rust Uniwill EC/WMI/hwmon driver (/dev/uwcc, protected dead-man UAPI)'
            'tuxedo-drivers: legacy TUXEDO hardware interface'
            'mesa: hardware OpenGL/EGL acceleration for ucc-ui'
            'bluez: Bluetooth water cooler'
            'kscreen: KDE refresh-rate offers')
provides=("uniwill-control-center=$epoch:$pkgver" "frixit-control-center=$epoch:$pkgver")
conflicts=('uniwill-control-center' 'uniwill-control-center-mechrevo' 'frixit-control-center')
replaces=('frixit-control-center')
options=('!debug')
backup=('etc/xdg/autostart/ucc-desktop-tray.desktop' 'etc/xdg/autostart/ucc-session-agent.desktop')
install=ucc.install
# Settings are created/imported locally, never shipped in the public package.
# Release tarball checksum is populated by `cargo xtask release` (or overridden via UCC_TARBALL_SHA256).
# Local source-tree builds set UCC_SOURCE_DIR=/path/to/UCC and bypass tarball download.
# Low-impact local build:
#   UCC_SOURCE_DIR=/path/to/UCC CARGO_BUILD_JOBS=2 makepkg -sf
_release_sha256='0000000000000000000000000000000000000000000000000000000000000000'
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
  local target
  target=$(rustc --print host-tuple)
  (cd "$source_root" || exit 1
    cargo fetch --locked --target "$target"
    cargo fetch --manifest-path crates/ucc-ui/Cargo.toml --locked --target "$target")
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

_cargo_build_jobs() {
  if [[ "${CARGO_BUILD_JOBS:-}" =~ ^[1-9][0-9]*$ ]]; then
    printf '%s' "$CARGO_BUILD_JOBS"
    return 0
  fi
  local mf_jobs
  mf_jobs=$(_extract_makeflags_jobs "${MAKEFLAGS:-}")
  if [[ -n "$mf_jobs" ]]; then
    printf '%s' "$mf_jobs"
    return 0
  fi
  nproc
}

build() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags cargo_jobs
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  cargo_jobs=$(_cargo_build_jobs)
  (cd "$source_root" || exit 1
    unset RUSTFLAGS
    CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" \
      cargo build --workspace --bins --release --locked --offline --target-dir "$srcdir/rust"
    CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" \
      cargo build --manifest-path crates/ucc-ui/Cargo.toml --release --locked --offline --target-dir "$srcdir/rust-ui")
}

check() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  local encoded_rustflags cargo_jobs
  encoded_rustflags=$(_encoded_rustflags "$source_root")
  cargo_jobs=$(_cargo_build_jobs)
  (cd "$source_root" || exit 1
    unset RUSTFLAGS
    CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" CARGO_PROFILE_RELEASE_LTO=off \
      dbus-run-session -- cargo test --workspace --exclude xtask --release --locked --offline --target-dir "$srcdir/rust"
    CARGO_BUILD_JOBS="$cargo_jobs" CARGO_ENCODED_RUSTFLAGS="$encoded_rustflags" CARGO_PROFILE_RELEASE_LTO=off \
      cargo test --manifest-path crates/ucc-ui/Cargo.toml --release --locked --offline --bin ucc-ui --target-dir "$srcdir/rust-ui"
    bash scripts/check_gui_ldd.sh "$srcdir/rust-ui/release/ucc-ui")
}

package() {
  local source_root=${UCC_SOURCE_DIR:-$srcdir/ucc-$_distver}
  "$srcdir/rust/release/xtask" install-runtime "$pkgdir/usr" "$srcdir/rust/release"
  install -Dm755 "$srcdir/rust-ui/release/ucc-ui" "$pkgdir/usr/bin/ucc-ui"

  # Systemd units
  install -Dm644 "$source_root/uccd/uccd.service" "$pkgdir/usr/lib/systemd/system/uccd.service"
  install -Dm644 "$source_root/uccd/uccd-sleep.service" "$pkgdir/usr/lib/systemd/system/uccd-sleep.service"
  ln -sfn uccd-sleep.service "$pkgdir/usr/lib/systemd/system/uccd-pre-sleep.service"
  install -Dm644 "$source_root/packaging/systemd/ucc-desktop-tray.service" \
    "$pkgdir/usr/lib/systemd/user/ucc-desktop-tray.service"
  install -Dm644 "$source_root/packaging/systemd/ucc-session-agent.service" \
    "$pkgdir/usr/lib/systemd/user/ucc-session-agent.service"

  # D-Bus and Polkit
  install -Dm644 "$source_root/uccd/com.uniwill.uccd.service" \
    "$pkgdir/usr/share/dbus-1/system-services/com.uniwill.uccd.service"
  install -Dm644 "$source_root/uccd/com.uniwill.uccd.conf" \
    "$pkgdir/usr/share/dbus-1/system.d/com.uniwill.uccd.conf"
  install -Dm644 "$source_root/uccd/com.uniwill.uccd.policy" \
    "$pkgdir/usr/share/polkit-1/actions/com.uniwill.uccd.policy"

  # Desktop entry & XDG autostart
  install -Dm644 "$source_root/packaging/desktop/ucc-ui.desktop" \
    "$pkgdir/usr/share/applications/ucc-ui.desktop"
  install -Dm644 "$source_root/packaging/xdg/autostart/ucc-desktop-tray.desktop" \
    "$pkgdir/etc/xdg/autostart/ucc-desktop-tray.desktop"
  install -Dm644 "$source_root/ucc-session/ucc-session-agent.desktop" \
    "$pkgdir/etc/xdg/autostart/ucc-session-agent.desktop"

  # Version marker & manpage
  install -dm755 "$pkgdir/usr/share/ucc"
  printf '%s\n' "$_distver" > "$pkgdir/usr/share/ucc/installed_version"
  install -Dm644 "$source_root/uccd/uccd.8" "$pkgdir/usr/share/man/man8/uccd.8"

  # GNOME Shell extension
  local gnome_dir="$pkgdir/usr/share/gnome-shell/extensions/ucc@uniwill.com"
  install -Dm644 "$source_root/ucc-gnome/metadata.json" "$gnome_dir/metadata.json"
  install -Dm644 "$source_root/ucc-gnome/extension.js" "$gnome_dir/extension.js"
  install -Dm644 "$source_root/ucc-gnome/uccdClient.js" "$gnome_dir/uccdClient.js"
  install -Dm644 "$source_root/ucc-gnome/stylesheet.css" "$gnome_dir/stylesheet.css"

  # Icons
  install -Dm644 "$source_root/icons/ucc-gui.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/ucc-gui.svg"
  install -Dm644 "$source_root/icons/ucc-tray.svg" "$pkgdir/usr/share/icons/hicolor/scalable/apps/ucc-tray.svg"
  local sz
  for sz in 16 24 32 48 64 128; do
    install -Dm644 "$source_root/icons/ucc-gui_${sz}.png" \
      "$pkgdir/usr/share/icons/hicolor/${sz}x${sz}/apps/ucc-gui.png"
  done
  for sz in 16 24 32 48 64 128; do
    install -Dm644 "$source_root/icons/ucc-tray_${sz}.png" \
      "$pkgdir/usr/share/icons/hicolor/${sz}x${sz}/apps/ucc-tray.png"
  done

  # Docs, state dir, and license
  local doc
  for doc in LICENSE COPYING THIRD_PARTY.md PROJECT_ORIGINS.md README.md README.ru.md CHANGELOG.md; do
    install -Dm644 "$source_root/$doc" "$pkgdir/usr/share/doc/ucc/$doc"
  done
  install -dm755 "$pkgdir/etc/ucc"
  install -Dm644 "$source_root/COPYING" "$pkgdir/usr/share/licenses/$pkgname/COPYING"
}
