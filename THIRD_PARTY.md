# Open-source acknowledgements

`ucc-rusted` (formerly Frixit Control Center) combines custom power/device policies
and Rust system/control architecture with
[UCC Revorked by noteMASTER11](https://github.com/noteMASTER11/UCC-Revorked).
UCC Revorked derives from [Uniwill Control Center by nanomatters](https://github.com/nanomatters/ucc),
initially based on commit [d2987af](https://github.com/nanomatters/ucc/commit/d2987af6cbaa39a7357dc610d107da269d42b3a0).
The combined userspace suite is distributed under **GPL-3.0-or-later**. Existing
copyright and license headers are retained. The full GNU GPL v3 text is included
in `COPYING` and in the application's About page. [Project origins](PROJECT_ORIGINS.md)
records the original source snapshots and the scope of the port.

## Derived code and hardware integration

- **`uwcc-rs` (`kernel/uwcc-rs`, `uwcc-dkms`)** — freestanding `no_std` Rust + C ACPI shim kernel driver (`/dev/uwcc`, Uniwill `INOU0000` EC/WMI/hwmon and dead-man fan safety) licensed under **GPL-2.0-only**. The userspace UAPI header `kernel/uwcc-rs/include/uapi/uwcc.h` carries **GPL-2.0-only WITH Linux-syscall-note**. Userspace's GPL-3.0-or-later license does not relabel the GPL-2.0-only kernel module.
- **[TUXEDO Control Center](https://github.com/tuxedocomputers/tuxedo-control-center)** — the legacy TUXEDO IO UAPI header in `uccd/3rdparty/tuxedo_io_lib/tuxedo_io_ioctl.h` (consumed by the Rust legacy ioctl client in `crates/ucc-hardware`) originates from this project. Copyright (c) 2019–2022 TUXEDO Computers GmbH, <tux@tuxedocomputers.com>. **GPL-3.0-or-later**. The original notices remain intact.
- **[tuxedo-drivers](https://gitlab.com/tuxedocomputers/development/packages/tuxedo-drivers)** ([GitHub mirror](https://github.com/tuxedocomputers/tuxedo-drivers)) — optional separately installed legacy kernel drivers providing `/dev/tuxedo_io`. **GPL-2.0-or-later**, with upstream notices retained in driver sources and patches. UCC's GPL v3 license does not relabel this separate driver package.
- **[Mechrevo-Yaoshi-Linux](https://github.com/noteMASTER11/Mechrevo-Yaoshi-Linux)** — device research and Mechrevo integration work. Driver patches retain the licenses of their target sources.
- **[LACT](https://github.com/ilya-zlobintsev/LACT)** — Linux NVIDIA NvAPI QueryInterface IDs, `#[repr(C)]` struct layouts, V/F curve control protocol, and Blackwell/GDDR7 temperature register references used in `crates/ucc-hardware/src/nvml_tuning/{nvapi_vf_types,nvapi_vf}.rs`. Copyright (c) Ilya Zlobintsev. **MIT**.
- **`softbuffer` (`third_party/softbuffer`, `0.4.8`)** — vendored software-framebuffer surface crate used by `ucc-ui` via `[patch.crates-io]` for Slint rendering across Wayland/X11/Windows. Licensed under **MIT OR Apache-2.0**.

## Runtime components

These projects are dependencies or system services, rather than code authored by this fork. Their own license terms and copyright notices apply; detailed notices are provided by their upstream sources and distribution packages.

| Component | Use | Open-source licensing |
| --- | --- | --- |
| [Rust ecosystem (`tokio`, `zbus`, `serde`, `clap`, `nix`, `libloading`, `tracing`)](https://www.rust-lang.org/) | Async runtime, D-Bus/Named Pipe IPC, serialization, CLI parsing, POSIX wrappers, and diagnostics across `uccd` / `ucc-cli` / `ucc-session-agent` / `ucc-ui` | MIT / Apache-2.0 |
| [Slint (`1.19.1`) & `i-slint-backend-winit`](https://slint.dev/) | Native pure-Rust desktop GUI framework and Wayland/X11/Windows backend (`ucc-ui`, `gpu-femtovg` and `renderer-software` renderers) | GPL-3.0-only (commercial/Royalty-free options upstream) |
| [`softbuffer` (`0.4.8`, vendored in `third_party/softbuffer`)](https://github.com/rust-windowing/softbuffer) | Cross-platform CPU software surface presentation for `ucc-ui` | MIT OR Apache-2.0 |
| [ICU4X (`icu_locale_core`, `icu_plurals` `2.4`)](https://github.com/unicode-org/icu4x) | Locale negotiation and pluralization rules in `ucc-i18n` | Unicode-3.0 |
| [BlueZ](https://github.com/bluez/bluez) | System Bluetooth service (`D-Bus`) used via `zbus` for BLE water cooler control | GPL-2.0-or-later; library portions LGPL-2.1-or-later |
| [systemd / udev](https://github.com/systemd/systemd) | Service lifecycle, sleep inhibition, and device/permission rules (`99-uwcc.rules`; `libudev` is not linked) | LGPL-2.1-or-later; other components retain their own notices |
| [Polkit](https://gitlab.freedesktop.org/polkit/polkit) | Authorization for daemon operations | LGPL-2.0-or-later; individual files may have additional notices |
| [Wayland / XCB / `libxkbcommon`](https://xcb.freedesktop.org/) | Native desktop windowing, input handling, and fontconfig/OpenGL presentation for `ucc-ui` | MIT / MIT-X11 |
| [ksni](https://github.com/iovxw/ksni) | Rust StatusNotifierItem system tray (`ucc-desktop-tray`) | Apache-2.0 |
| NVIDIA NVML / NvAPI (`libnvidia-ml.so.1`, `libnvidia-api.so.1`) | Optional runtime dGPU telemetry, V/F curve tuning, voltage, and sensor reads loaded dynamically via `libloading` only when all NVIDIA GPUs are active (`D0`), never bundled | NVIDIA proprietary driver runtime component |

The Fluent-inspired visual design is implemented in pure Rust/Slint (`ucc-ui`). No Microsoft Fluent UI library or Qt 6 runtime is bundled. This community project is not affiliated with Microsoft, TUXEDO Computers, or the upstream UCC maintainer.

`ucc-rusted` is provided without warranty, as stated in the GNU GPL.
The [UCC Revorked upstream](https://github.com/noteMASTER11/UCC-Revorked) provides
the historical native foundation. Source code for the combined fork is hosted at
[Frixlt/UCC](https://github.com/Frixlt/UCC). The About page links to its build
commit and includes the bundled project-origins document.

## Separate Python source archive

[Frixlt/ControlCenter-Python](https://github.com/Frixlt/ControlCenter-Python)
publishes Frixit's original Python sources under Apache-2.0 with a Frixit NOTICE.
It is a separate archive, not a license change to this GPL-3.0-or-later suite.
The integration commits ported that behavior under this project's GPL terms before
the separate archive was published. Keep upstream copyright/license headers and
Frixit's attribution when redistributing this combined source.

As of `v1.3.0-rc.1`, both the system tray (`ucc-desktop-tray`) and the desktop
configuration window (`ucc-ui`) are implemented in pure Rust (using `ksni` and
Slint `1.19.1` / `i-slint-backend-winit` / `softbuffer` / ICU4X respectively),
with zero Qt 6 (`libQt6*`), KDE Frameworks (`KF6`), `Qt6Qml`/`Qt6Quick`,
`Qt6Bluetooth`, or shared `libucc-dbus.so` dependencies.
