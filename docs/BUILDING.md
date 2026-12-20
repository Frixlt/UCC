# Building, Packaging, and Installation (`ucc-rusted`)

[Testing and Verification](TESTING.md) · [Migration and Recovery](MIGRATION_AND_RECOVERY.md)

This document covers building the `ucc-rusted` Rust workspace, security and dependency auditing (`cargo-audit` / `cargo-deny`), the standalone `Qt6` client `ucc-gui`, `UCC_READ_ONLY_PREVIEW` builds, `cargo xtask` automation, and packaging for Arch Linux, Debian/Ubuntu, Fedora/RPM, and Nix/NixOS.

---

## 1. Build Prerequisites

### Base Dependencies (Rust Runtime + Standalone Qt6 GUI)

| Component | Minimum Version / Package | Purpose |
| --- | --- | --- |
| Rust / Cargo | MSRV `1.89` (`Cargo.toml`), pinned CI/dev toolchain `1.99.1` (`rust-toolchain.toml`, `profile = "minimal"`, components `rustfmt`, `clippy`); `uwcc-dkms` PKGBUILD requires `rust>=1:1.99.1` and `rust-src>=1:1.99.1` for freestanding `no_std` kernel core builds | Building all 12 workspace crates (`edition = "2021"`) and optional `uwcc-rs` DKMS module |
| C++ Compiler | C++20 (`g++ >= 9` or compatible Clang) | Building static `libucc-dbus`, `ucc-desktop-support`, and `ucc-gui` |
| CMake / Ninja | `cmake >= 3.20`, `ninja` | Configuring and building the Qt6 client |
| Build Tools | `git`, `pkg-config` (`pkgconf`) | Resolving short git commit hash and system libraries |
| Qt6 | `Qt6::Core`, `Qt6::DBus`, `Qt6::Gui`, `Qt6::Widgets`, `Qt6::Charts` (plus `Qt6::Test` when `-DBUILD_TESTS=ON`) | `ucc-gui` interface, telemetry charts, and CTest |
| System Libraries | `libxcb`, `systemd-libs`, `dbus`, `polkit`, `hicolor-icon-theme` | Optional X11 backdrop blur (`UCC_XCB`), D-Bus, Polkit, systemd integration |
| Optional (Runtime) | `uwcc-dkms`, `tuxedo-drivers`, `bluez`, `kscreen`, `qt6-wayland` | Freestanding `no_std` Rust `/dev/uwcc` driver, legacy `/dev/tuxedo_io` interface, BLE water cooler, KDE refresh-rate offers, native Wayland |

### GUI Dependency Boundary (`M12.7` / `ADR-01`)

Builds of the standalone Qt6 GUI (`ucc-gui`) **do not require** and **must not link**:

- **KF6 / Plasma / ECM**: `extra-cmake-modules`, `KF6Config`, `KF6CoreAddons`, `KF6WindowSystem`, `KF6StatusNotifierItem`, `Plasma`;
- **Qt6 QML / Quick**: `Qt6Qml`, `Qt6Quick` (`qt6-declarative`);
- **Qt6 Bluetooth**: `Qt6Bluetooth` (`qt6-connectivity`);
- **Shared `libucc-dbus.so`**: `libucc-dbus` (`libucc-dbus/CMakeLists.txt`) is built as a `STATIC` archive and linked statically into `ucc-gui`.

Legacy C++ components (`uccd`, C++ CLI, C++ desktop tray, C++ session agent, and the Plasma tray applet) were removed in `M13.7`–`M13.8` (`ADR-03`). `CMakeLists.txt` no longer searches for `KF6`, `Plasma`, `Qt6Bluetooth`, `libudev`, or `nlohmann-json`; setting `-DBUILD_TRAY=ON` is deprecated and ignored with a warning.

### Distribution Package Dependencies

**Arch Linux / CachyOS** (matches `PKGBUILD`):

```bash
# Runtime and build dependencies for Rust runtime + standalone Qt6 GUI
sudo pacman -S --needed base-devel rust cmake ninja git pkgconf \
  qt6-base qt6-charts qt6-svg systemd-libs dbus polkit hicolor-icon-theme libxcb

# Optional Wayland runtime and CTest (C++ / Python / GNOME tests)
sudo pacman -S --needed qt6-wayland python gjs nodejs
```

**Debian / Ubuntu** (matches `debian/control`):

```bash
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  debhelper cargo rustc cmake ninja-build g++ git pkgconf \
  qt6-base-dev qt6-charts-dev libxcb1-dev dbus polkitd systemd

# Additional packages for CTest (matches CI)
sudo apt-get install -y --no-install-recommends \
  qt6-base-dev-tools libgl1-mesa-dev gjs nodejs python3 fonts-dejavu-core
```

Note: `debian/control` requires `rustc (>= 1.89)`, `debhelper (>= 13)`, `cmake (>= 3.20)`, `g++ (>= 10)`, and `qt6-base-dev (>= 6.0)`. If your distribution ships an older `rustc`, use `rustup` with `rust-toolchain.toml` (`1.99.1`) or an MSRV `1.89.0` toolchain.

**Fedora / RHEL** (matches `ucc.spec`):

```bash
sudo dnf install -y \
  cmake make ninja-build cargo rust gcc-c++ git pkgconf-pkg-config \
  qt6-qtbase-devel qt6-qtcharts-devel libxcb-devel systemd-rpm-macros \
  dbus polkit hicolor-icon-theme
```

Note: `ucc.spec` requires `cargo >= 1.89`, `rust >= 1.89`, `cmake >= 3.20`, and `qt6-qtbase-devel >= 6.0`.

---

## 2. Building the Rust Workspace, Auditing, and Offline Tarball

The `Cargo.toml` workspace (current version `1.2.0-rc.2`, `edition = "2021"`, `rust-version = "1.89"`, `GPL-3.0-or-later`, `[profile.release]` with `lto = "thin"` and `strip = "symbols"`) contains 12 crates:

- `crates/ucc-core` — domain models, validation, DTOs;
- `crates/ucc-contracts` — canonical wire DTOs, `CoreCommand`, and `ActionEnvelope` contracts;
- `crates/ucc-daemon-core` — M16 transactional profile engine, `StateStore`, `LeaseManager`, `ActionExecutor`, and lifecycle;
- `crates/ucc-config` — loading, atomic writes, `.bak` recovery, offline TCC/legacy import;
- `crates/ucc-hardware` — `/dev/uwcc` and `/dev/tuxedo_io` backends, CPU/GPU sysfs, NVML (`libloading`), BlueZ GATT;
- `crates/ucc-dbus` — `com.uniwill.uccd` / `de.uniwill.uccd` D-Bus contracts, proxies, Polkit;
- `crates/uccd` — `uccd` daemon and root helpers `ucc-hardware`, `ucc-sleep`, `ucc-import-check`;
- `crates/ucc-cli` — `ucc-cli` command-line tool;
- `crates/ucc-desktop` — standalone StatusNotifierItem tray `ucc-desktop-tray`;
- `crates/ucc-session-agent` — user-session agent `ucc-session-agent`;
- `crates/ucc-lighting` — per-key keyboard RGB and Lightbar controllers;
- `crates/xtask` — build, packaging, release, and verification automation.

### Local Rust Build

With a populated Cargo cache (`cargo fetch --locked`) or vendored sources, prefer an out-of-tree target directory during development:

```bash
# Out-of-tree development / CI build
CARGO_TARGET_DIR=/tmp/ucc-cargo-target \
  cargo build --workspace --release --locked --offline

# Release runtime binaries only (matches Makefile / PKGBUILD / ucc.spec)
cargo build --workspace --bins --release --locked --offline --target-dir target
```

Compiled executables in `<target-dir>/release/`: `uccd`, `ucc-cli`, `ucc-desktop-tray`, `ucc-session-agent`, `ucc-hardware`, `ucc-sleep`, `ucc-import-check`, `xtask`.

Note: release binaries compile with `lto = "thin"` (`[profile.release]`), while `.github/workflows/release.yml` sets `CARGO_PROFILE_RELEASE_LTO=off` when running `cargo test --workspace --release --locked --no-fail-fast`.

To verify compatibility against the declared MSRV (`1.89.0`) when `rust-toolchain.toml` pins `1.99.1`:

```bash
RUSTUP_TOOLCHAIN=1.89.0 dbus-run-session -- cargo test --workspace --locked --no-fail-fast
```

### Security and Dependency Auditing (`cargo-audit` & `cargo-deny`)

Both CI (`.github/workflows/build.yml` and `.github/workflows/release.yml`) and local release checks run `cargo-audit` and `cargo-deny` against `deny.toml` (v0.16+ / v2 format):

```bash
cargo audit
cargo deny --locked check
```

Policy enforced by `deny.toml`:

- **`[graph]`**: evaluates `all-features = true` across `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`, and `x86_64-pc-windows-gnu`.
- **`[advisories]`**: `yanked = "deny"`; currently documents explicit ignores for `RUSTSEC-2026-0370`, `RUSTSEC-2026-0371`, and `RUSTSEC-2026-0372` (informational unmaintained advisories pulled in transitively by `zbus 5.x`, pending `zbus 6` migration).
- **`[licenses]`**: strict `GPL-3.0-or-later`-compatible SPDX allowlist (`confidence-threshold = 0.8`); unlisted, proprietary, or GPL-3.0-incompatible licenses are denied by default.
- **`[bans]`**: `wildcards = "deny"`, `multiple-versions = "warn"`.
- **`[sources]`**: `unknown-registry = "deny"`, `unknown-git = "deny"`; only `crates.io` is permitted.

### Preparing a Vendored Offline Source Archive

For reproducible offline package builds (`make deb`, `make rpm`, air-gapped builders, and release staging), run:

```bash
make dist
```

`make dist` performs:
1. Exports `HEAD` via `git archive --format=tar --prefix=ucc-<VERSION>/`.
2. Writes the short commit SHA into `.release-commit` (read by `xtask` when `.git` is absent).
3. Runs `bash contrib/package-rust-vendor.sh <export-dir>`:
   - invokes `cargo vendor --locked --versioned-dirs vendor`;
   - appends `[source.crates-io]` and `[source.vendored-sources]` to `.cargo/config.toml` inside the export directory.
4. Archives `dist/ucc-<VERSION>.tar.gz` and generates `dist/ucc-<VERSION>.tar.gz.sha256` (matching the canonical `Source0` / `source` filename in `ucc.spec` and `PKGBUILD`).

Direct invocation on an already extracted source tree:

```bash
bash contrib/package-rust-vendor.sh /path/to/exported/ucc-1.2.0-rc.2
```

---

## 3. Building Standalone Qt6 `ucc-gui` and Read-Only Preview

### Normal Build (`-DUCC_READ_ONLY_PREVIEW=OFF`)

Out-of-tree standalone release build for the Rust runtime:

```bash
cmake -S . -B /tmp/ucc-build-normal -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX=/usr \
  -DCMAKE_INSTALL_LIBDIR=lib \
  -DBUILD_GUI=ON \
  -DBUILD_TRAY=OFF \
  -DBUILD_CLI=OFF \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DUCC_READ_ONLY_PREVIEW=OFF
cmake --build /tmp/ucc-build-normal --parallel 2

# Verify zero unresolved libraries and zero forbidden links (M12.7 / ADR-01)
bash scripts/check_gui_ldd.sh /tmp/ucc-build-normal/bin/ucc-gui
```

The root `CMakeLists.txt` builds static `libucc-dbus`, static `ucc-desktop-support`, and `ucc-gui`, and installs system systemd units (`uccd.service`, `uccd-sleep.service`, and `uccd-pre-sleep.service` symlink), user systemd units (`ucc-desktop-tray.service`, `ucc-session-agent.service`), D-Bus and Polkit files, `uccd.8`, XDG autostart `.desktop` entries, icons, docs, and (when `BUILD_GNOME=ON`) the GNOME Shell extension.

Local convenience targets (build Rust binaries in `target/`, Qt6 GUI in `build/`, and verify `ldd` invariants):

```bash
make build
make check-gui-ldd
```

### CMake Options (`CMakeLists.txt`)

| Option | Default | Purpose |
| --- | --- | --- |
| `BUILD_GUI` | `ON` | Build the main `ucc-gui` application |
| `BUILD_CLI` | `OFF` | Legacy C++ CLI (removed in `M13.7`–`M13.8`; replaced by Rust `ucc-cli`) |
| `BUILD_DESKTOP_TRAY` | `OFF` | Legacy C++ desktop tray (removed in `M13.7`–`M13.8`; replaced by Rust `ucc-desktop-tray`) |
| `BUILD_TRAY` | `OFF` | Legacy Plasma applet (removed per `ADR-03`; deprecated and ignored with warning if `ON`) |
| `BUILD_SESSION_AGENT` | `OFF` | Legacy C++ session agent (removed in `M13.7`–`M13.8`; replaced by Rust `ucc-session-agent`) |
| `BUILD_GNOME` | `ON` | Install the GNOME Shell extension (`ucc@uniwill.com`) |
| `BUILD_TESTS` | `OFF` | Enable CTest (`Qt6::Test`, C++/Python/GNOME/interop suites) |
| `UCC_WERROR` | `OFF` | Treat C++ compiler warnings as errors (`-Werror`; enabled in CI) |
| `UCC_PACKAGE_RUST_RUNTIME` | `OFF` | Package Qt6 GUI and system integration files on top of the Rust runtime binaries |
| `UCC_READ_ONLY_PREVIEW` | `OFF` | Build preview clients with all hardware and configuration write paths blocked |
| `UCC_AUTOSTART_DIR` | `${CMAKE_INSTALL_FULL_SYSCONFDIR}/xdg/autostart` | Destination directory for XDG autostart `.desktop` files |

### Read-Only Preview Build (`-DUCC_READ_ONLY_PREVIEW=ON`)

Read-Only Preview allows inspecting the UI without mutating hardware registers or configuration files. Build it in a dedicated out-of-tree directory:

```bash
cmake -S . -B /tmp/ucc-build-preview -G Ninja \
  -DCMAKE_BUILD_TYPE=RelWithDebInfo \
  -DUCC_READ_ONLY_PREVIEW=ON \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DBUILD_TRAY=OFF \
  -DBUILD_CLI=OFF \
  -DBUILD_GNOME=OFF \
  -DBUILD_TESTS=ON
cmake --build /tmp/ucc-build-preview --target ucc-gui --parallel 2
/tmp/ucc-build-preview/bin/ucc-gui
```

For quick local execution, `./run-preview.sh` configures `build-preview/` with `CMAKE_BUILD_TYPE=Debug` and `-DUCC_READ_ONLY_PREVIEW=ON` and launches `ucc-gui`. Never install a preview build into `/usr` over a production package.

---

## 4. `cargo xtask` Automation

`.cargo/config.toml` defines the alias `xtask = "run --package xtask --"`. In offline environments, pass `--locked --offline` via `cargo run -p xtask --locked --offline -- <command>` or invoke the compiled `<target-dir>/release/xtask <command>` directly.

| Command | Purpose |
| --- | --- |
| `cargo run -p xtask -- dist [dest [bin-dir]]` | Stages the full Rust runtime into `dest` (default `<target-dir>/dist`): 7 binaries, man pages (`ucc-cli.1`, `uccd.8`), shell completions, system systemd units (`uccd.service`, `uccd-sleep.service`, `uccd-pre-sleep.service` symlink), user systemd units (`ucc-desktop-tray.service`, `ucc-session-agent.service`), D-Bus/Polkit files, `share/doc/ucc/RELEASE_MANIFEST.json` (SHA-256 checksums), and CycloneDX 1.5 `share/doc/ucc/SBOM.json` |
| `cargo run -p xtask -- install-runtime <dest> <bin-dir>` | Installs the 7 Rust binaries into `<dest>/bin` and `<dest>/lib/ucc`, plus `ucc-cli.1`, `uccd.8`, and bash/zsh/fish completions; used by `PKGBUILD`, `debian/rules`, and `ucc.spec` |
| `cargo run -p xtask -- check-versions` | Verifies exact SemVer parity across all 10 manifests: `Cargo.toml`, `tools/Cargo.toml`, `CMakeLists.txt`, `libucc-dbus/CMakeLists.txt`, `PKGBUILD`, `ucc.spec`, `package.nix`, `debian/changelog`, `kernel/uwcc-rs/dkms.conf`, and `kernel/uwcc-rs/packaging/arch/PKGBUILD` |
| `cargo run -p xtask -- parser-check` | Verifies 10-manifest version parity, JSON validity and duplicate-key absence across 11 repository metadata files, CycloneDX 1.5 SBOM validity, and in-memory offline-importer invariants |
| `cargo run -p xtask -- release <X.Y.Z[-pre]> [--dry-run] [--tarball <path> \| --sha256 <hex>]` | Updates the version across all 10 manifests (resetting `pkgrel=1` and `Release: 1%{?dist}`), optionally populates `_release_sha256` in `PKGBUILD` and `kernel/uwcc-rs/packaging/arch/PKGBUILD` from a tarball or 64-hex SHA-256 digest, and refreshes `CHANGELOG.md` if `git-cliff` is installed; `--dry-run` previews without modifying files |
| `cargo run -p xtask -- completions [out-dir]` | Generates `ucc-cli.bash`, `_ucc-cli`, and `ucc-cli.fish` (default `<target-dir>/completions`) |
| `cargo run -p xtask -- manpages [out-dir]` | Generates `ucc-cli.1` and stages `uccd.8` (default `<target-dir>/man`) |
| `cargo run -p xtask -- dist-cli` (alias `assets`) | Generates both shell completions (`<target-dir>/completions`) and man pages (`<target-dir>/man`) |
| `cargo run -p xtask -- build-fixtures` (alias `fixtures`) | Compiles `LD_PRELOAD` C fixtures (`stand-fixtures/`, `extra-fixtures/`) into `$UCC_FIXTURES_DIR` or `<target-dir>/fixtures` |
| `cargo run -p xtask -- import-offline ...` | Offline conversion of user `Data/` and TCC configurations without touching system paths |
| `cargo run -p xtask -- maintenance <prepare-deployment\|deploy\|desktop-transition>` | Deployment bundle preparation, install/rollback (`--install`/`--rollback`), and user-session transition (`quiesce`/`activate`/`restore`) |
| `cargo run -p xtask -- capture-gallery --build <dir> [--output <dir>]` | Captures and verifies the GUI screenshot gallery on an isolated D-Bus session (default output `screenshots/current`) |
| `cargo run -p xtask -- arch-check` | Runs architecture/contract compliance checks across workspace crates |
| `cargo run -p xtask -- baseline-check` | Verifies baseline parity and invariant checks |
| `cargo run -p xtask -- phase2-check` | Runs Phase 2 contract and architectural verification checks |
| `cargo run -p xtask -- phase3-check` | Runs Phase 3 verification checks (including `ucc-daemon-core` LOC limits and traceability checks) |
| `cargo run -p xtask -- wiring-check [--enforce]` | Audits production wiring of M16/Windows subsystems in `crates/uccd/src/` and `REQUIREMENTS_TRACEABILITY.toml` `1.2.0` closure (`--enforce` fails non-zero when blocked) |
| `cargo run -p xtask -- semantic-check [--inventory-only]` | Loads Cargo workspace inventories (`Cargo.toml` and `tools/Cargo.toml`) and runs `tools/` Clippy `sim-mode-a` semantic lints (`disallowed_types`, `disallowed_methods`); `--inventory-only` emits the JSON inventories and skips Clippy |

---

## 5. Distribution Packaging and Manual Installation

### Arch Linux (`PKGBUILD`)

Package: `ucc-rusted` (`epoch=1`, `pkgver=1.2.0rc2`, `_distver=1.2.0-rc.2`, `provides=("uniwill-control-center=$epoch:$pkgver" "frixit-control-center=$epoch:$pkgver")`, `conflicts=('uniwill-control-center' 'uniwill-control-center-mechrevo' 'frixit-control-center')`, `replaces=('frixit-control-center')`, `options=('!debug')`, install hook `ucc.install`).

Building from a local checkout (bypasses release tarball download via `UCC_SOURCE_DIR`):

```bash
make arch
# or directly:
UCC_SOURCE_DIR="$PWD" makepkg -sf --noconfirm
sudo pacman -U ./dist/arch/ucc-rusted-*.pkg.tar.zst
```

For tagged release tarball builds (without `UCC_SOURCE_DIR`), `PKGBUILD` downloads `ucc-$_distver.tar.gz` and verifies it against `_release_sha256` (populated by `cargo xtask release <ver> --tarball <path>` or overridden via `UCC_TARBALL_SHA256`).

- `prepare()` runs `cargo fetch --locked --target "$(rustc --print host-tuple)"`.
- `build()` sets `--remap-path-prefix` via `CARGO_ENCODED_RUSTFLAGS` (with `unset RUSTFLAGS`), compiles Rust binaries into `$srcdir/rust`, and configures CMake with `-DCMAKE_BUILD_TYPE=None -DBUILD_GUI=ON -DBUILD_CLI=OFF -DBUILD_DESKTOP_TRAY=OFF -DBUILD_SESSION_AGENT=OFF -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_TESTS=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON`.
- `check()` runs `dbus-run-session -- cargo test --workspace --exclude xtask --release --locked --offline --target-dir "$srcdir/rust"` and `bash "$source_root/scripts/check_gui_ldd.sh" "$srcdir/build/bin/ucc-gui"`.
- `package()` runs `cmake --install`, `xtask install-runtime "$pkgdir/usr" "$srcdir/rust/release"`, creates `/etc/ucc`, and installs `COPYING`.

#### Automated Binary Repository (`release.yml` + GitHub Pages)

`.github/workflows/release.yml` isolates Arch package compilation from signing secrets: the `arch-packages` job runs [`scripts/build_arch_repo.sh`](../scripts/build_arch_repo.sh) (`--mode build-only`) inside `archlinux:base-devel` with zero secrets to build unsigned `ucc-rusted` and `uwcc-dkms` `.pkg.tar.zst` packages. The `publish-arch-repo` job (gated by the `github-pages` environment, shared `arch-pacman-pages` concurrency, tag-push / `main`-dispatch triggers, and upstream `publish`, `arch-packages`, `gui-and-ctest`, `rust-msrv`, and `windows-msvc-check` jobs) signs packages on the `ubuntu-24.04` host using required secrets `ARCH_REPO_GPG_KEY` (ASCII-armored private key) and optional `ARCH_REPO_GPG_PASSPHRASE`, indexes `ucc-rusted.db` / `ucc-rusted.files` via `repo-add` inside a `--network=none` non-root `archlinux:base-devel` container, signs and verifies `.db` / `.files` (`.sig`), and attaches the 2 packages, 2 signatures, `arch-packages-manifest.sha256`, `ucc-rusted.gpg`, and `KEY_FINGERPRINT.txt` to the GitHub Release.

Channel policy in `release.yml`:
- **Canary / prerelease tags (`v*-rc.*`, any version containing `-`):** published as GitHub Release `--prerelease` assets only; `publish-arch-repo` skips GitHub Pages deployment (`deploy_pages=false`), and `publish` skips `main` `PKGBUILD` `_release_sha256` sync.
- **Stable tags (no `-` suffix):** enforce `--require-external-trust-floor`, open a PR syncing `_release_sha256` in `PKGBUILD` and `kernel/uwcc-rs/packaging/arch/PKGBUILD` on `main`, and deploy to `https://frixlt.github.io/UCC/arch/$arch` (`SigLevel = Required`) when the `VERSION.txt` freshness check prevents downgrades.

### Debian / Ubuntu (`debian/*`)

Package: `ucc` (`epoch 1`, prereleases use tilde `~` such as `1:1.0.0~rc2` so they sort before `1:1.0.0`). Builds from the vendored offline archive (`make dist` -> `debuild -uc -us`):

```bash
make deb
```

`debian/rules` sets `DEB_BUILD_MAINT_OPTIONS=hardening=+all` and `--remap-path-prefix` via `CARGO_ENCODED_RUSTFLAGS` (with `unset RUSTFLAGS`), runs `dh $@ -Scmake+ninja` (keeping `dh_auto_configure`'s default `-DCMAKE_BUILD_TYPE=None`) with `-DBUILD_GUI=ON -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_CLI=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON`, builds Rust binaries into `target/deb` (enabling `--offline` automatically when `vendor/` is present and honoring `parallel=N` in `DEB_BUILD_OPTIONS`), installs them via `xtask install-runtime debian/tmp/usr target/deb/release`, and registers `uccd.service`, `uccd-sleep.service` (`--no-start`), and user systemd units (`--no-enable --no-start`).

### Fedora / RPM (`ucc.spec`)

Package: `ucc` (`Epoch: 1`, `Version: 1.2.0` with `%global dist_version 1.2.0`, `Provides: ucc-rusted = %{epoch}:%{version}-%{release}`). Builds binary RPM and SRPM packages from the vendored archive:

```bash
make rpm    # outputs: dist/rpmbuild/RPMS/ and dist/rpmbuild/SRPMS/
make srpm   # SRPM only
```

`ucc.spec` enables `%global _hardened_build 1`, sets `--remap-path-prefix` via `CARGO_ENCODED_RUSTFLAGS` (with `unset RUSTFLAGS`), automatically passes `--offline` when `vendor/` is present, compiles Rust binaries into `target/rpm`, configures CMake with `-DCMAKE_BUILD_TYPE=None -DCMAKE_INSTALL_RPATH="" -DBUILD_GUI=ON -DBUILD_TRAY=OFF -DBUILD_GNOME=ON -DBUILD_CLI=OFF -DUCC_PACKAGE_RUST_RUNTIME=ON`, installs Rust binaries and CLI assets via `xtask install-runtime "%{buildroot}%{_prefix}" target/rpm/release`, and installs user systemd units (`ucc-desktop-tray.service`, `ucc-session-agent.service`) plus the `uccd-pre-sleep.service` symlink.

### Nix / NixOS (`flake.nix`, `package.nix`, `nix/nixos-module.nix`)

Supported systems: `x86_64-linux` and `aarch64-linux`. Flake outputs include `packages.ucc` / `packages.default`, `overlays.default`, `nixosModules.uccd` / `nixosModules.default`, `formatter` (`nix fmt`), `checks.{ucc,formatting}`, and `devShells.default`.

Local build, formatting, and flake checks:

```bash
nix build .#ucc                  # or: make nix
nix flake check --print-build-logs
nix fmt                          # formats Nix files via treefmt-nix
nix develop                      # devShell with ucc inputs + cmake, pkg-config, deadnix, nixfmt, statix, treefmt
```

`package.nix` imports `Cargo.lock` via `rustPlatform.importCargoLock`, patches NixOS store/system paths (`${systemdMinimal}/bin/systemctl`, `${iw}/bin/iw`, `/run/current-system/sw/bin`, `/run/current-system/sw/bin/modinfo`, and `run/current-system/sw/share/ucc/installed_version`) into the Rust daemon/hardware sources in `postPatch`, builds the Qt6 GUI with `-DUCC_AUTOSTART_DIR=etc/xdg/autostart`, compiles the workspace binaries with `cargo build --workspace --exclude xtask --bins --release --locked --offline`, installs all 7 Rust binaries directly (generating `ucc-cli.1` and shell completions via `ucc-cli` when host-executable), wraps `ucc-gui` (`wrapQtApp`) and `ucc-session-agent` (`wrapProgram` with `dbus` on `PATH`) while keeping `$out/bin/uccd` unwrapped so `/proc/<pid>/comm` remains `"uccd"`, and patches `/usr/bin/*` and `/usr/lib/ucc/*` paths in system, user, and D-Bus unit files to `$out/...`.

Using the NixOS module in a system `flake.nix`:

```nix
{
  inputs.ucc.url = "github:Frixlt/UCC";

  outputs = { nixpkgs, ucc, ... }: {
    nixosConfigurations.laptop = nixpkgs.lib.nixosSystem {
      modules = [
        ucc.nixosModules.default
        {
          services.uccd = {
            enable = true;
            enableSleepHandler = true;
            extraArgs = [ ]; # e.g., [ "--debug" ]
          };
        }
      ];
    };
  };
}
```

### Manual Installation (Without a Package Manager)

Do not mix manual installation into `/usr` with distribution-managed packages.

```bash
sudo cmake --install /tmp/ucc-build-normal
sudo target/release/xtask install-runtime /usr target/release
sudo install -d -m 0755 /etc/ucc
sudo systemctl daemon-reload
sudo systemctl reload dbus
sudo systemctl enable --now uccd.service
sudo systemctl enable uccd-sleep.service
```

---

## 6. Installed Filesystem Layout

| Path | Component / Purpose |
| --- | --- |
| `/usr/bin/uccd` | System daemon `com.uniwill.uccd` (Rust) |
| `/usr/bin/ucc-gui` | Main GUI application (C++20 / `Qt6::Widgets` + `Qt6::Charts`) |
| `/usr/bin/ucc-cli` | Command-line utility (Rust) |
| `/usr/bin/ucc-desktop-tray` | StatusNotifierItem system tray (Rust) |
| `/usr/bin/ucc-session-agent` | User-session notification, Lightbar, and refresh-rate agent (Rust) |
| `/usr/lib/ucc/ucc-hardware` | Root helper for sensor audit (`--audit`) and emergency fan recovery (`--fan-auto`) |
| `/usr/lib/ucc/ucc-sleep` | Root helper for suspend/resume state handoff (`prepare` / `resume`) |
| `/usr/lib/ucc/ucc-import-check` | Offline configuration importer and schema validator |
| `/usr/lib/systemd/system/uccd.service` | Main daemon systemd unit (`Type=dbus`, `ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto`) |
| `/usr/lib/systemd/system/uccd-sleep.service` | Sleep hook unit (`RequiredBy=sleep.target`, `Before=sleep.target nvidia-suspend.service nvidia-hibernate.service`) |
| `/usr/lib/systemd/system/uccd-pre-sleep.service` | Alias unit / symlink to `uccd-sleep.service` |
| `/usr/lib/systemd/user/ucc-desktop-tray.service` | User systemd unit for `ucc-desktop-tray` |
| `/usr/lib/systemd/user/ucc-session-agent.service` | User systemd unit for `ucc-session-agent` |
| `/usr/share/dbus-1/system-services/com.uniwill.uccd.service` | System D-Bus activation descriptor |
| `/usr/share/dbus-1/system.d/com.uniwill.uccd.conf` | System D-Bus access policy |
| `/usr/share/polkit-1/actions/com.uniwill.uccd.policy` | Polkit authorization policy for privileged actions |
| `/etc/xdg/autostart/ucc-desktop-tray.desktop` | XDG autostart entry for the tray |
| `/etc/xdg/autostart/ucc-session-agent.desktop` | XDG autostart entry for the session agent |
| `/etc/ucc/` | System configuration directory (`/etc/ucc/settings`, optional `/etc/ucc/aquaris.json`) |
| `/usr/share/applications/ucc-gui.desktop` | Desktop launcher for `ucc-gui` |
| `/usr/share/icons/hicolor/{scalable,16x16..128x128}/apps/ucc-{gui,tray}.{svg,png}` | GUI and tray icons |
| `/usr/share/man/man1/ucc-cli.1` | CLI man page |
| `/usr/share/man/man8/uccd.8` | Daemon `uccd` man page |
| `/usr/share/bash-completion/completions/ucc-cli` | Bash completion |
| `/usr/share/zsh/site-functions/_ucc-cli` | Zsh completion |
| `/usr/share/fish/vendor_completions.d/ucc-cli.fish` | Fish completion |
| `/usr/share/gnome-shell/extensions/ucc@uniwill.com/` | GNOME Shell extension (`metadata.json`, `extension.js`, `uccdClient.js`, `stylesheet.css`) |
| `/usr/share/doc/ucc/` | Documentation, licenses, `RELEASE_MANIFEST.json`, and `SBOM.json` (via `xtask dist`) |
