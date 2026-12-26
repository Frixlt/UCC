# ucc-rusted

[English](README.md) | [Русский](README.ru.md)

[![Release](https://img.shields.io/github/v/release/Frixlt/UCC?include_prereleases&label=release)](https://github.com/Frixlt/UCC/releases)
[![Downloads](https://img.shields.io/github/downloads/Frixlt/UCC/total?label=downloads)](https://github.com/Frixlt/UCC/releases)
[![Stars](https://img.shields.io/github/stars/Frixlt/UCC?style=flat&label=stars)](https://github.com/Frixlt/UCC/stargazers)
[![Version: 1.3.0-rc.1](https://img.shields.io/badge/version-1.3.0--rc.1-brightgreen.svg)](CHANGELOG.md)
[![CI Build](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/build.yml?branch=main&label=CI%20Build)](https://github.com/Frixlt/UCC/actions/workflows/build.yml)
[![Release Staging](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/release.yml?label=Release%20Staging)](https://github.com/Frixlt/UCC/actions/workflows/release.yml)
[![Windows L1/L2](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/windows-check.yml?branch=main&label=Windows%20L1%2FL2)](https://github.com/Frixlt/UCC/actions/workflows/windows-check.yml)
[![Nix Check](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/nix.yml?branch=main&label=Nix%20Check)](https://github.com/Frixlt/UCC/actions/workflows/nix.yml)
[![Tests](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Ftests.json)](https://github.com/Frixlt/UCC/actions/workflows/build.yml)
[![D-Bus API](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Fdbus.json)](docs/DBUS_API.md)
[![SPDX](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Fspdx.json)](COPYING)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/17366/badge)](https://www.bestpractices.dev/projects/17366)
[![License: GPL-3.0-or-later | Kernel GPL-2.0-only](https://img.shields.io/badge/license-GPL--3.0--or--later%20%7C%20Kernel%20GPL--2.0--only-blue.svg)](COPYING)

**ucc-rusted `1.3.0-rc.1`** is the pure-Rust system control suite for Uniwill, Clevo, Mechrevo, and TUXEDO laptops (Linux-first `x86_64`, with Windows GNU/MSVC CI checks covering 11 crates), migrated from Uniwill Control Center (`UCC`). The **12-crate** root Rust workspace plus **`crates/ucc-ui`** (Slint `1.19.1`), **`crates/ucc-i18n`** (ICU4X `2.4`), and **9** isolated `tools/` crates (`ucc-stand-ui`, `ucc-e6-registry`, etc.; root/`ucc-i18n` `MSRV 1.89`, `ucc-ui` `MSRV 1.95`, pinned CI toolchain `1.99.1` in [`rust-toolchain.toml`](rust-toolchain.toml), edition `2021`) delivers the M16 event-driven daemon (`UccdFacade`, `ProfileTxEngine`, `HardwareArbiter` P0–P4, M15.9 event-driven workers), `/dev/uwcc` + `tuxedo-drivers` + sysfs/BlueZ/NVML backends, direct USB HID lighting engine, CLI, SNI tray, session agent, and systemd sleep/recovery helpers, alongside the in-tree freestanding Rust kernel driver (`kernel/uwcc-rs`, `GPL-2.0-only`). The configuration window (`ucc-ui`) is a pure-Rust on-demand **Slint** D-Bus client enforcing `#![forbid(unsafe_code)]`, with zero Qt6, `KF6`, or `QML` dependencies. Pre-GA security hardening and optimization audit logs live in [`docs/hardening/`](docs/hardening/), and the post-GA roadmap is tracked in [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="screenshots/current/dark/overview.png">
    <source media="(prefers-color-scheme: light)" srcset="screenshots/current/light/overview.png">
    <img alt="ucc-rusted — Overview" src="screenshots/current/dark/overview.png" width="100%">
  </picture>
</p>

---

## Project Scope & Process Architecture

All privileged hardware operations execute inside a single root daemon (`uccd`) serialized through an internal command path (`UccdFacade`, `ProfileTxEngine`, `HardwareArbiter` P0–P4, and M15.9 event-driven workers). Desktop clients run unprivileged in the user session and communicate exclusively over the system D-Bus (`com.uniwill.uccd` at `/com/uniwill/uccd`, with a transparent legacy alias `de.uniwill.uccd` at `/de/uniwill/uccd` exposing **161 `#[zbus(name)]` methods**—including read-only `HasTemporaryFanCurves`, M16 methods, `TriggerLightbarNotification`, Lightbar power limiter controls, and `GetDGpuTuningJSON` / `SetDGpuTuningJSON` / `ResetDGpuTuning`—and **7 signals**, with a **`256 KiB` IPC limit** and `PumpVoltage::V12` rejected).

### Runtime Binaries (8 Pure-Rust Binaries)

| Binary | Installed Path | Language / Stack | Privilege | Responsibility |
| --- | --- | --- | --- | --- |
| `uccd` | `/usr/bin/uccd` | Rust (`crates/uccd`) | `root` (systemd) | System daemon: hardware IO, fan curves, power/device policies, lighting, Bluetooth LCT cooler, telemetry, D-Bus server |
| `ucc-cli` | `/usr/bin/ucc-cli` | Rust (`crates/ucc-cli`) | User | Scriptable CLI (`clap` 4.5, 30 subcommands): status, monitor, profiles, state map, fans, keyboard, water cooler, charging, `dgpu-tuning`, diagnostics, EC, MUX, migrate, and more |
| `ucc-desktop-tray` | `/usr/bin/ucc-desktop-tray` | Rust (`crates/ucc-desktop`) | User | Standalone StatusNotifierItem (SNI) tray: power modes, signal-driven sync & live `HasTemporaryFanCurves` fan-auto state, battery watts, user NVIDIA process list (`pidfd` termination), Wayland activation-token forwarding |
| `ucc-session-agent` | `/usr/bin/ucc-session-agent` | Rust (`crates/ucc-session-agent`) | User | Session D-Bus observer: Lightbar notification triggers, KDE (`kscreen`) / Hyprland (`hyprctl`) refresh-rate offers, driver-health login alert |
| `ucc-hardware` | `/usr/lib/ucc/ucc-hardware` | Rust (`crates/uccd`) | `root` (helper) | Direct hardware helper invoked by `uccd.service` `ExecStopPost` (`--fan-auto`) to restore firmware fan control on exit or crash |
| `ucc-sleep` | `/usr/lib/ucc/ucc-sleep` | Rust (`crates/uccd`) | `root` (helper) | Suspend/resume hook invoked by `uccd-sleep.service` (with legacy alias symlink `uccd-pre-sleep.service`) |
| `ucc-import-check` | `/usr/lib/ucc/ucc-import-check` | Rust (`crates/uccd`) | User / `root` | Offline configuration importer and schema validator |
| `ucc-ui` | `/usr/bin/ucc-ui` | Rust / Slint `1.19.1` (`crates/ucc-ui`) | User (on-demand) | Pure-Rust settings window (`#![forbid(unsafe_code)]`, `i-slint-backend-winit`, vendored `softbuffer 0.4.8`): zero `libQt6*`, `KF6`, `Qt6Qml`, `Qt6Quick`, `Qt6Bluetooth`, or `libucc-dbus.so`; 0 MB background footprint when closed |

The legacy C++20/Qt6 `ucc-gui`, `ucc-desktop/`, `libucc-dbus/`, and `CMakeLists.txt` were removed in `v1.3.0-rc.1`; `ucc-ui` and `ucc-desktop-tray` replace them across KDE Plasma, Hyprland, Sway/Waybar, and GNOME (with an SNI/AppIndicator host). `ucc-gnome` remains an optional external GJS D-Bus adapter.

### Cargo Workspace Layout (12 Root Crates + `ucc-ui` / `ucc-i18n`)

| Crate | Type | Role |
| --- | --- | --- |
| `ucc-core` | Library | Domain types, profiles, fan curves, telemetry structs, error definitions (`#![forbid(unsafe_code)]`) |
| `ucc-contracts` | Library | Versioned M16 action, capability, privilege, lease, and execution contracts (`#![forbid(unsafe_code)]`) |
| `ucc-daemon-core` | Library | Hardware arbiter, `ProfileTxEngine`, durable journal (`C05`), `LeaseManager`, `StateStore`, and `ActionExecutor` (`#![forbid(unsafe_code)]`) |
| `ucc-config` | Library | `/etc/ucc/settings` (with `/etc/ucc/settings.json` fallback) and `~/.config/ucc/settings.json` persistence, dirfd-pinned `O_NOFOLLOW` atomic saves with `.bak` recovery, offline importer (`#![forbid(unsafe_code)]`) |
| `ucc-hardware` | Library | DMI/platform detection, `/dev/uwcc` (`uwcc-rs`, `is_deadman_lease_claimed`) & `tuxedo-drivers` ioctl, `OemMagicVariable` EFI MUX (`offset 0x62`), `O_NOFOLLOW` sysfs/procfs CPU/PCI/USB/ASPM/charging control, NVML (`libloading`, D3cold-safe), BlueZ GATT cooler (`PumpVoltage::V12` rejected), Windows WMI/WinRT seams |
| `ucc-lighting` | Library | Per-key RGB keyboard state, Mechrevo physical LED mapping, front Lightbar state machine and 6 notification animations, `048D:7001` power limiter (10–100%, default 39%), `TriggerLightbarNotification`, direct USB `hidraw` & Windows HID transports (`048D:600B`, `600C`, `CE00`, `7001`, `7000`) |
| `ucc-dbus` | Library | `zbus` 5.5 D-Bus interface (`com.uniwill.uccd` + `de.uniwill.uccd`, **161 methods / 7 signals**, `256 KiB` IPC limit), typed client proxies, unified Polkit authorizer |
| `uccd` | Binaries | `uccd`, `ucc-hardware`, `ucc-sleep`, `ucc-import-check` |
| `ucc-cli` | Lib + Bin | `ucc-cli` (30 subcommands), shell completion and man-page generation |
| `ucc-desktop` | Lib + Bin | Desktop utilities + `ucc-desktop-tray` |
| `ucc-session-agent` | Lib + Bin | Session integration + `ucc-session-agent` |
| `xtask` | Tooling | Workspace build/staging/release automation (`install-runtime`, `check-versions`, `parser-check`, `arch-check`, `baseline-check`, `phase2-check`, `phase3-check`, `wiring-check`, `semantic-check`, `release`, `dist`, `dist-cli`, `build-fixtures`, `prepare-deployment`, `deploy`, `desktop-transition`, `quiesce`, `activate`, `restore`, `import-offline`, `maintenance`, `arch-docs`, `formal-check`, `coverage-check`, `layer-freeze`, `test-hygiene`) |
| `ucc-ui` | Excluded Bin (`crates/ucc-ui`) | Pure-Rust Slint `=1.19.1` desktop configuration GUI (`rust-version = "1.95"`, `#![forbid(unsafe_code)]`, `i-slint-backend-winit`, vendored `softbuffer 0.4.8` in `third_party/softbuffer`) |
| `ucc-i18n` | Excluded Lib (`crates/ucc-i18n`) | Localization crate (`rust-version = "1.89"`, `#![forbid(unsafe_code)]`, ICU4X `2.4`: `icu_locale_core`, `icu_plurals`) |

An isolated `tools/` workspace provides **9 additional crates** for simulation, digital-twin verification, interactive inspection, and post-quantum attestation: `ucc-sim-runtime`, `ucc-spec-gen`, `ucc-safety-contract`, `ucc-cleanroom-sim`, `ucc-sim-verify`, `ucc-sim-cal`, `ucc-sim-periph`, `ucc-e6-registry` (E6 PQC `ML-DSA-87 + Ed25519`, **`40/47` verified**, **`7/47` open**), and `ucc-stand-ui`.

---

## GUI Sections

`ucc-ui` exposes 10 top-level sections plus an inline driver-health warning banner on `Overview`:

| GUI Section / State | Scope |
| --- | --- |
| Overview | CPU/GPU telemetry, active profile, water-cooler quick controls, driver status |
| Profiles | CPU cores/frequencies, power limits, TCC/Dynamic Boost, charging, display refresh, keyboard, state assignments |
| Cooler Settings | CPU/GPU fan curves, copy/save presets, `sameSpeed` shared fan duty |
| Watercool Settings | Bluetooth LCT connection, fan/pump manual overrides, LED, temperature curves |
| Lighting | Consolidated Keyboard (per-key RGB, brightness), Lightbar (per-power-mode color/brightness, 6 animations, Silent/Welcome/Test), and Logo subtabs |
| Power & Devices | Independent AC / Type-C / Battery CPU & device policies (governor, EPP, turbo, ASPM, PCI/USB PM, Wi-Fi) |
| Battery & Processes | Battery discharge watts, current user's NVIDIA processes, startup & KDE refresh preferences |
| Monitor | Time-series history (temperature, power, clocks, fans, voltage) with zoom and markers |
| Experimental | Hardware WMI hotkey remapper and experimental EC/platform controls |
| About | Build version/commit, Slint version, repository links, credits, licenses, diagnostic logs |
| Driver Warning | Red `Overview` banner displayed when `uwcc_rs` / `tuxedo-drivers` hardware checks fail |

### Screenshots (`screenshots/current/`)

Rendered from the isolated read-only preview fixture (`1440×1000`):

| Screen | Dark Theme | Light Theme |
| --- | --- | --- |
| Overview | ![Overview — Dark](screenshots/current/dark/overview.png) | ![Overview — Light](screenshots/current/light/overview.png) |
| Profiles | ![Profiles — Dark](screenshots/current/dark/profiles.png) | ![Profiles — Light](screenshots/current/light/profiles.png) |
| Cooler Settings | ![Cooler Settings — Dark](screenshots/current/dark/cooler-settings.png) | ![Cooler Settings — Light](screenshots/current/light/cooler-settings.png) |
| Watercool Settings | ![Watercool Settings — Dark](screenshots/current/dark/watercool-settings.png) | ![Watercool Settings — Light](screenshots/current/light/watercool-settings.png) |
| Monitor | ![Monitor — Dark](screenshots/current/dark/monitor.png) | ![Monitor — Light](screenshots/current/light/monitor.png) |
| Lighting (Keyboard / Lightbar / Logo) | ![Lighting — Dark](screenshots/current/dark/lighting.png) | ![Lighting — Light](screenshots/current/light/lighting.png) |
| Power & Devices | ![Power & Devices — Dark](screenshots/current/dark/power-devices.png) | ![Power & Devices — Light](screenshots/current/light/power-devices.png) |
| Battery & Processes | ![Battery & Processes — Dark](screenshots/current/dark/battery-processes.png) | ![Battery & Processes — Light](screenshots/current/light/battery-processes.png) |
| Experimental (Display MUX & Hotkeys) | ![Experimental — Dark](screenshots/current/dark/experimental.png) | ![Experimental — Light](screenshots/current/light/experimental.png) |
| About | ![About — Dark](screenshots/current/dark/about.png) | ![About — Light](screenshots/current/light/about.png) |
| Driver Warning | ![Driver Warning — Dark](screenshots/current/dark/driver-warning.png) | ![Driver Warning — Light](screenshots/current/light/driver-warning.png) |

---

## Supported Hardware Summary

- **Platform families**: Uniwill, Clevo, Mechrevo, and TUXEDO laptops exposed through compatible `tuxedo-drivers` kernel interfaces. Feature availability (TDP/cTGP limits, per-key RGB, Lightbar, charging profiles, webcam/Fn-Lock toggles, Bluetooth liquid cooler) is probed dynamically from driver and firmware capabilities.
- **Primary verified target**: **MECHREVO YAOSHI Series-X6AR55xY** (Intel Core Ultra 9 275HX, NVIDIA RTX 5080 Laptop, CachyOS, KDE Wayland). Upstream Uniwill/Clevo/TUXEDO device tables are preserved, though full hardware re-testing on other models has not been executed.
- **Mechrevo physical keyboard calibration**: Sparse physical LED indices are preserved: Enter = `56`, Left Shift = `21`, Left Ctrl = `0`.
- **Bluetooth water cooler (LCT)**: Supported for Uniwill liquid-cooled chassis (`STELLARIS1XI04`, `STEPOL1XA04`, `STELLARIS1XI05`, `STELLARIS16I06`, `STELLARIS17I06`, `STELLARIS16A07`, `STELLARIS16I07`, `PCS_X6FR559Y`, `XNE16A25`, `XNE16E25`) via BlueZ GATT.
- **Kernel driver prerequisite**: Install either the in-tree `uwcc-rs` DKMS driver (see [`docs/UWCC_DRIVER.md`](docs/UWCC_DRIVER.md)) or compatible `tuxedo-drivers` and matching kernel headers. See [`docs/HARDWARE_MATRIX.md`](docs/HARDWARE_MATRIX.md) for the full device matrix.
- **Explicitly excluded features**: `gpu-run` is omitted by design.

---

## Installation

Repository and source releases: `https://github.com/Frixlt/UCC` (branch `main`).

### Arch Linux / CachyOS

#### Binary Repository (pacman / yay)

Signed binary packages `ucc-rusted` and `uwcc-dkms` are published on every tagged release to GitHub Pages (`https://frixlt.github.io/UCC/arch/$arch`). Before adding the repository, download `ucc-rusted.gpg` and `KEY_FINGERPRINT.txt` out-of-band from the [GitHub Release assets](https://github.com/Frixlt/UCC/releases/latest) and verify the key fingerprint matches before trusting it in `pacman`:

```bash
curl -fsSLO https://github.com/Frixlt/UCC/releases/latest/download/ucc-rusted.gpg
curl -fsSLO https://github.com/Frixlt/UCC/releases/latest/download/KEY_FINGERPRINT.txt
gpg --show-keys --with-fingerprint ucc-rusted.gpg
cat KEY_FINGERPRINT.txt
sudo pacman-key --add ucc-rusted.gpg
sudo pacman-key --lsign-key "$(tr -d '[:space:]' < KEY_FINGERPRINT.txt)" # after comparing with gpg output above
```

Add the signed repository to `/etc/pacman.conf`:

```ini
# /etc/pacman.conf
[ucc-rusted]
SigLevel = Required
Server = https://frixlt.github.io/UCC/arch/$arch
```

```bash
sudo pacman -Syu ucc-rusted uwcc-dkms
# subsequent updates work via pacman or yay:
yay -Syu
```

#### Local Build (`PKGBUILD`)

The root [`PKGBUILD`](PKGBUILD) builds package `ucc-rusted` (provides `uniwill-control-center` and `frixit-control-center`, replaces `frixit-control-center`, conflicts with `uniwill-control-center`, `uniwill-control-center-mechrevo`, and `frixit-control-center`):

```bash
git clone https://github.com/Frixlt/UCC.git
cd UCC
UCC_SOURCE_DIR="$PWD" makepkg -si
```

### Debian / Ubuntu (DEB)

Packaging metadata resides in `debian/` (requires `debhelper-compat (= 13)`, `cargo`, `rustc (>= 1.95)`, `libxcb1-dev`, `libxkbcommon-dev`, `libwayland-dev`, `libfontconfig1-dev`, `libgl-dev`, `pkgconf`; runtime dependency uses `polkitd | policykit-1`):

```bash
make deb
```

### Fedora / RHEL (RPM)

Packaging metadata resides in [`ucc.spec`](ucc.spec):

```bash
make rpm
```

### Nix Flake

[`flake.nix`](flake.nix) exports `packages.ucc` (default), `overlays.default`, and `nixosModules.uccd` (default):

```bash
nix build .#ucc
nix flake check
```

> **Note**: DEB, RPM, and Nix recipes are maintained in-tree but are not published as prebuilt binary releases.

### Building from Source

Prerequisites: Rust toolchain (root workspace and `ucc-i18n` `>= 1.89`, `ucc-ui` `>= 1.95`, CI and `uwcc-dkms` pinned to `1.99.1` via [`rust-toolchain.toml`](rust-toolchain.toml), `profile = "minimal"`), `pkgconf`, `libxcb`, `libxkbcommon`, `libwayland`, `libfontconfig1`, `libgl`, and `systemd` / `dbus` / `polkit` runtime packages.

```bash
git clone https://github.com/Frixlt/UCC.git
cd UCC

# 1. Build all 7 workspace Rust runtime binaries + xtask
cargo build --workspace --bins --release --locked

# 2. Build pure-Rust Slint GUI (ucc-ui)
cargo build --manifest-path crates/ucc-ui/Cargo.toml --release --locked

# 3. Verify standalone ucc-ui ldd invariants (no libQt6*, KF6, Qt6Qml, Qt6Quick, Qt6Bluetooth, or libucc-dbus.so)
bash scripts/check_gui_ldd.sh crates/ucc-ui/target/release/ucc-ui

# 4. Install runtime binaries, completions, and man pages
sudo ./target/release/xtask install-runtime /usr ./target/release
```

---

## Quick Start

### Systemd Services

Enable and start the system daemon and suspend/resume hooks:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now uccd.service
sudo systemctl enable uccd-sleep.service
systemctl status uccd.service
```

### CLI (`ucc-cli`)

`ucc-cli` provides **30 top-level subcommands** (global `--json` / `-j`, `--version` / `-v` / `-V`):

- **Monitoring & info**: `status`, `monitor` (`mon`), `cpu`, `gpu`, `dgpu-tuning`, `power-limits` (`odm`), `diagnostics`
- **Profiles & power**: `profile` (`prof`), `statemap` (`state-map`), `power`, `devices`, `charging` (`charge`), `run`
- **Cooling & lighting**: `fan`, `cooler` (`watercooler`, `wc`), `keyboard` (`kb`), `lightbar`
- **Hardware & platform**: `brightness` (`br`), `webcam`, `fnlock` (`fn-lock`), `ec`, `mux`, `hotkeys` (`hotkey`)
- **Config & utilities**: `migrate`, `export`, `import`, `reset`, `completions`, `man`, `version`

```bash
ucc-cli status                  # System dashboard (CPU, GPU, fans, cooler, charging)
ucc-cli monitor                 # Live telemetry stream (alias: mon)
ucc-cli profile list            # List available profiles (alias: prof)
ucc-cli charging set-thresholds 40 80  # Battery thresholds (end-only returns partial: true)
ucc-cli diagnostics --json      # Combined daemon + EC diagnostics
ucc-cli ec status               # Extended EC features
ucc-cli mux get                 # Display MUX state
```

### GUI, Tray & Session Agent

```bash
ucc-ui                          # Launch on-demand pure-Rust Slint configuration window
ucc-ui --lab                    # Launch with CLI-only Lab mode enabled (or UCC_LAB=1)
ucc-desktop-tray                # Start standalone SNI tray (autostarted via XDG)
ucc-session-agent               # Start session agent (autostarted via XDG)
```

### Read-Only Preview Mode

`./run-preview.sh` exports `UCC_READ_ONLY_PREVIEW=1` and forwards arguments to `crates/ucc-ui`:

```bash
# Isolated mock modes require --features render-png:
cargo run --manifest-path crates/ucc-ui/Cargo.toml --locked --features render-png -- --mock-window
cargo run --manifest-path crates/ucc-ui/Cargo.toml --locked --features render-png -- --mock-battery

# Without mock flags, run-preview.sh prints a warning and connects to the live uccd daemon in read-only mode:
./run-preview.sh
```

---

## Quality & Security

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/Frixlt/UCC/badge)](https://scorecard.dev/viewer/?uri=github.com/Frixlt/UCC)
[![Codecov](https://codecov.io/gh/Frixlt/UCC/graph/badge.svg)](https://codecov.io/gh/Frixlt/UCC)
[![Kernel: uwcc-rs](https://img.shields.io/badge/kernel-uwcc--rs%20(no__std%20Rust)-E95420.svg)](docs/UWCC_DRIVER.md)
[![Rust MSRV 1.89/1.95 | CI 1.99.1](https://img.shields.io/badge/Rust-MSRV%201.89%2F1.95%20%7C%20CI%201.99.1-orange.svg)](rust-toolchain.toml)
[![GUI: Pure Rust / Slint 1.19.1](https://img.shields.io/badge/GUI-Rust%20%2F%20Slint%201.19.1-41CD52.svg)](crates/ucc-ui/Cargo.toml)
[![Platform: Linux x86_64 | Windows L1/L2](https://img.shields.io/badge/platform-Linux%20x86__64%20%7C%20Windows%20L1%2FL2-lightgrey.svg)](docs/rust/WINDOWS_PORT.md)

- **Automated CI Metrics**: The `Tests`, `D-Bus API`, and `SPDX` badges in the header are generated automatically by `.github/workflows/build.yml` (`scripts/badge_stats.py`) from the canonical `rust-primary` workspace test run, `crates/ucc-dbus/src/interface.rs`, and the repository SPDX audit, and published to the orphan `badges` branch only after all checks on `main` succeed.
- **Supply Chain & Coverage**: All GitHub Actions are 40-character SHA-pinned; OpenSSF Scorecard (`.github/workflows/scorecard.yml`) uploads SARIF results to GitHub Security, Codecov (`.github/workflows/coverage.yml`) tracks Rust workspace line coverage via `cargo-llvm-cov`, `cargo-audit` and `cargo-deny` ([`deny.toml`](deny.toml)) enforce advisory and license compliance across Linux and Windows targets, and `make dist` emits a CycloneDX SBOM.

---

## Verification & Testing

CI enforces `MSRV 1.89` (root/`ucc-i18n`) and `1.95` (`ucc-ui`) alongside the pinned `1.99.1` toolchain ([`rust-toolchain.toml`](rust-toolchain.toml)), `sim-mode-a` simulation tests, `uwcc-rs` `no_std` unit tests, 40-char SHA-pinned GitHub Actions, `cargo-audit`, `cargo deny --locked check` ([`deny.toml`](deny.toml)), strict 100% SPDX enforcement, and reproducible `make dist` + CycloneDX SBOM. Detailed `hardening/v1.0-ga` audit logs are recorded in [`docs/hardening/`](docs/hardening/).

```bash
cargo fmt --all -- --check
cargo run -p xtask --locked --offline -- check-versions
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
cargo deny --locked check
dbus-run-session -- cargo test --workspace --locked --offline --no-fail-fast
cargo test --manifest-path crates/ucc-ui/Cargo.toml --locked
cargo test --manifest-path crates/ucc-i18n/Cargo.toml --locked
bash scripts/check_gui_ldd.sh crates/ucc-ui/target/release/ucc-ui
```

Detailed test suites and hardware checklists are documented in [`docs/TESTING.md`](docs/TESTING.md).

---

## Configuration & Safety Invariants

### Configuration Paths & Persistence

- **System configuration**: `/etc/ucc/settings` (primary path, with `/etc/ucc/settings.json` fallback; owned by `root`, created/imported locally; private settings and Bluetooth addresses are never shipped in packages).
- **User preferences**: `~/.config/ucc/settings.json`.
- **Atomic `O_NOFOLLOW` writes**: Configuration, runtime lockfile, and deployment I/O use dirfd-pinned `O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC` descriptors with FIFO `O_NONBLOCK` guards, syncing temporary files before atomic rename while maintaining a `.bak` backup for automatic corruption recovery.

### Privilege Boundary & Systemd Hardening

- **Privilege separation**: Only `uccd` (and root helper hooks `ucc-hardware`, `ucc-sleep`) executes privileged hardware operations. `ucc-ui`, `ucc-cli`, `ucc-desktop-tray`, and `ucc-session-agent` run unprivileged.
- **Polkit authorization & IPC bounds**: D-Bus and IPC access is uniformly gated by `com.uniwill.uccd.read`, `com.uniwill.uccd.control`, and `com.uniwill.uccd.manage-hardware` (with legacy `de.uniwill.uccd.*` fallback), backed by fail-closed `PolkitCancelGuard`, isolated per-UID / per-sender read quotas, and a **`256 KiB` IPC limit**. Active local sessions are authorized for standard control.
- **Process termination boundary**: `ucc-desktop-tray` / `ucc-ui` terminate only the current unprivileged user's NVIDIA client processes via `pidfd` after confirmation. No privileged process-kill D-Bus API exists in `uccd`.
- **Supply-chain & udev hardening**: [`deny.toml`](deny.toml) enforces license, crate-source, and RustSec advisory checks across Linux and Windows CI targets (`cargo-deny`), and [`kernel/uwcc-rs/udev/99-uwcc.rules`](kernel/uwcc-rs/udev/99-uwcc.rules) restricts `/dev/uwcc` and the ITE HID lighting devices (`048d:600b`, `048d:600c`, `048d:ce00` interface `01` only, `048d:7001`, `048d:7000`) to `OWNER="root", GROUP="root", MODE="0600"`.
- **Systemd sandboxing**: `uccd.service` enforces `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=true`, `ProtectControlGroups=yes`, `RestrictNamespaces=yes`, `LockPersonality=yes`, `MemoryDenyWriteExecute=yes`, `ReadOnlyPaths=-/proc/sys -/proc/sysrq-trigger -/sys/firmware -/usr/lib/modules`, `SystemCallFilter=~@mount @reboot @swap @clock @module @debug @obsolete @cpu-emulation`, `RestrictAddressFamilies=AF_UNIX AF_NETLINK`, and `CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_ADMIN CAP_LINUX_IMMUTABLE` (`uccd-sleep.service` additionally enforces `ProtectKernelModules=yes` and `CapabilityBoundingSet=CAP_SYS_ADMIN`).

### Hardware & Behavioral Invariants

- **Single hardware controller**: `uccd.service` declares `Conflicts=tccd.service tuxedo-power.service`. Only one hardware controller may run at a time.
- **Crash-safe fan recovery**: `uccd.service` runs `ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto`, returning fan duty control to firmware even after an abnormal daemon exit.
- **`D3cold` wake protection**: NVIDIA (NVML/NvAPI) and AMD dGPU polling is gated by a fail-closed `power/runtime_status == "active"` check with `CLOCK_BOOTTIME`-based cache invalidation on resume.
- **Fan curve semantics & live tray sync**: With `sameSpeed` enabled, both internal fans follow `max(cpu_fan_duty, gpu_fan_duty)`. A third fan is not exposed as a separate editable curve by the current backend. `ucc-desktop-tray` synchronizes its live `fan_auto` toggle directly from `uccd` via read-only `HasTemporaryFanCurves` on connect, reconnect, and snapshot refresh (with graceful `UnknownMethod` fallback for older daemons). Manual water-cooler Fan/Pump values apply immediately and persist when saved into a system profile; `Auto` restores temperature curves; `PumpVoltage::V12` is rejected at every layer. Dead-man lease state is exposed via `is_deadman_lease_claimed`.
- **Independent fan speeds.** Clear `Same fan speed for all fans` and apply the profile to use separate CPU and GPU curves. On chassis `0x1A` with RamFan 1.5 (`0–100%`), a 100% CPU target can coexist with a 30% GPU target without triggering global Boost (Boost isolation). Manually enabling Fan Boost drives both fans to maximum. See [automatic Boost and thermal protection](docs/HARDWARE_MATRIX.md#ramfan-control).
- **Display MUX & curve editor.** `OemMagicVariable` EFI MUX control operates at `offset 0x62`. In `ucc-ui`, `Target` shows the selected curve at the current temperature; smoothing and thermal protection can change the actual duty. Both `Profiles` and `Cooler Settings` recognize legacy references by unique name. If `Profiles` shows `Fan profile unavailable`, saving unrelated edits preserves the original reference and embedded tables.
- **Power policy precedence**: Manual power mode (`AC` / `Type-C` / `Battery`) overrides automatic physical power-source detection. Connection-scoped D-Bus application requests can raise the effective mode and are automatically cleared when the requesting D-Bus client disconnects. When device/CPU policy management is enabled, its CPU settings take precedence over the active profile.
- **Lightbar privacy, notifications & power limiter**: `048D:7001` Lightbar enforces a configurable power limiter (`10–100%`, default `39%`) and triggers animations via `TriggerLightbarNotification`. `Flash (stays off)` keeps the Lightbar dark between notifications across Save, power transitions, and daemon startup. `Silent` suppresses regular animations while `Test` bypasses `Silent` using the saved settings of the effective power mode. Notification text/content is never forwarded to `uccd`.

---

## Documentation Index

| Document | Contents |
| --- | --- |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | System architecture, crate boundaries, actor/serialization model, `ADR-01` / `ADR-03` |
| [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md) | `v1.1` to `v2.0` architecture & release roadmap master plan |
| [`docs/hardening/`](docs/hardening/) | `v1.0.0 GA` (`hardening/v1.0-ga`) 4-agent security hardening & optimization audit logs ([Agent 1](docs/hardening/v1.0-agent1.md), [Agent 2](docs/hardening/v1.0-agent2.md), [Agent 3](docs/hardening/v1.0-agent3.md), [Agent 4](docs/hardening/v1.0-agent4.md)) |
| [`docs/HARDWARE_MATRIX.md`](docs/HARDWARE_MATRIX.md) | Supported Uniwill/Clevo/Mechrevo/TUXEDO chassis, capability probes, LED calibration |
| [`docs/UWCC_DRIVER.md`](docs/UWCC_DRIVER.md) | In-tree `uwcc-rs` freestanding Rust kernel driver (`/dev/uwcc`, `GPL-2.0-only`, `SMRW`, `PWUP`, `RamFan 1.5`, `hwmon`, DKMS) |
| [`docs/rust/WINDOWS_PORT.md`](docs/rust/WINDOWS_PORT.md) | Windows L1/L2 port architecture (`ADR-06`): Named Pipe IPC, `WindowsWmiEcBackend`, WinRT BLE, Windows HID, CI checks |
| [`docs/DBUS_API.md`](docs/DBUS_API.md) | Complete reference for `com.uniwill.uccd` / `de.uniwill.uccd` (161 methods including `HasTemporaryFanCurves` and `DGpuTuning`, 7 signals, Polkit actions) |
| [`docs/CLI_REFERENCE.md`](docs/CLI_REFERENCE.md) | `ucc-cli` subcommands, flags, JSON output schemas, exit codes |
| [`docs/BUILDING.md`](docs/BUILDING.md) | Build dependencies, CMake/Cargo flags, packaging (Arch/DEB/RPM/Nix), preview mode |
| [`docs/TESTING.md`](docs/TESTING.md) | Workspace tests, `sim-mode-a`, kernel `no_std` tests, `ucc-ui` / `ucc-i18n` tests, `ucc-ui` `ldd` invariants, D-Bus interop |
| [`docs/MIGRATION_AND_RECOVERY.md`](docs/MIGRATION_AND_RECOVERY.md) | Offline config migration, backup/rollback procedures, kernel driver recovery |
| [`docs/COMPARISON.md`](docs/COMPARISON.md) | Feature and architectural comparison against `0.3.0`, upstream UCC Revorked (`eb98bfa`), and 6 tools |
| [`docs/releases/1.3.0-rc.1.md`](docs/releases/1.3.0-rc.1.md) | `v1.3.0-rc.1` Pure-Rust/Slint Pre-Release Notes ([RU](docs/releases/1.3.0-rc.1.ru.md)) |
| [`docs/releases/1.2.0-rc.3.md`](docs/releases/1.2.0-rc.3.md) | `v1.2.0-rc.3` Canary Pre-Release Notes ([RU](docs/releases/1.2.0-rc.3.ru.md)) |
| [`docs/releases/1.2.0-rc.2.md`](docs/releases/1.2.0-rc.2.md) | `v1.2.0-rc.2` Canary Pre-Release Notes ([RU](docs/releases/1.2.0-rc.2.ru.md)) |
| [`docs/releases/1.2.0.md`](docs/releases/1.2.0.md) | `v1.2.0` Release Notes ([RU](docs/releases/1.2.0.ru.md)) |
| [`docs/releases/1.1.3.md`](docs/releases/1.1.3.md) | `v1.1.3` Release Notes ([RU](docs/releases/1.1.3.ru.md)) |
| [`docs/releases/1.0.1.md`](docs/releases/1.0.1.md) | `v1.0.1` Hotfix Release Notes ([RU](docs/releases/1.0.1.ru.md)) |
| [`docs/releases/1.0.0.md`](docs/releases/1.0.0.md) | `v1.0.0` GA Release Notes ([RU](docs/releases/1.0.0.ru.md)) |
| [`docs/releases/1.0.0-rc2.md`](docs/releases/1.0.0-rc2.md) | `v1.0.0-rc2` Pre-Release Notes & `rc1` vs `rc2` summary ([RU](docs/releases/1.0.0-rc2.ru.md)) |
| [`docs/releases/1.0.0-rc1.md`](docs/releases/1.0.0-rc1.md) | `v1.0.0-rc1` Pre-Release Notes & `main (0.3.0)` vs `1.0.0-rc1` comparison ([RU](docs/releases/1.0.0-rc1.ru.md)) |
| [`CHANGELOG.md`](CHANGELOG.md) | Release history (`1.3.0-rc.1`, `1.2.0-rc.3`, `1.2.0-rc.2`, `1.2.0-rc.1`, `1.2.0`, `1.1.3`, `1.0.1`, `1.0.0`, `1.0.0-rc2`, `1.0.0-rc1`, `0.3.0`, upstream `0.2.0`) |
| [`docs/AI_AGENT_GUIDE.md`](docs/AI_AGENT_GUIDE.md) | Codebase navigation, test harnesses, and modification constraints for automated agents |
| [`AGENTS.md`](AGENTS.md) | Repository commit discipline, pre-commit Cargo checks, fixture rules, privilege rules |

---

## Origins & License

`ucc-rusted` preserves upstream copyright headers, Git history, and open-source notices from:

- [`noteMASTER11/UCC-Revorked`](https://github.com/noteMASTER11/UCC-Revorked) (upstream baseline commit `eb98bfa`)
- [`nanomatters/ucc`](https://github.com/nanomatters/ucc) (original Uniwill Control Center foundation)
- [`tuxedocomputers/tuxedo-control-center`](https://github.com/tuxedocomputers/tuxedo-control-center) (TUXEDO IO layer; external kernel drivers retain their own licenses)

Detailed provenance and third-party attributions are documented in [`PROJECT_ORIGINS.md`](PROJECT_ORIGINS.md) and [`THIRD_PARTY.md`](THIRD_PARTY.md).

Maintainer / Author: **frixit** `<05mba0622@gmail.com>`. Userspace suite & `ucc-ui` are licensed under **GPL-3.0-or-later** ([`COPYING`](COPYING)); the in-tree kernel driver (`kernel/uwcc-rs/`) is licensed under **GPL-2.0-only** (`WITH Linux-syscall-note` on UAPI headers).
