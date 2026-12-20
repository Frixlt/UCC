# Windows Port Engineering Notes (`M15.1`–`M15.5`, `v1.2.0-rc.2`)

Reference architecture: [`ADR-06: Cross-Platform Linux-First & Windows Architecture`](./execution/decisions/ADR-06-windows-port-architecture.md).

## 1. Architecture Overview

`ucc-rusted` keeps Linux (`#[cfg(unix)]`) as a first-class target while isolating OS-specific boundaries behind portable traits so Windows 10/11 builds reuse the single-source domain logic in `ucc-core`, `ucc-config`, fan/cooler controllers, and JSON-RPC dispatch semantics.

- **Linux-only subsystems gated under `#[cfg(unix)]`:** `tuxedo_io` / `uwcc` ioctls, Polkit authorization, `systemd` unit/sleep hooks, Linux `sysfs` ASPM/cpufreq/governor writes, BlueZ D-Bus GATT, `ksni` SNI tray, and XDG autostart/session notification snoopers.
- **Cross-platform path resolution (`ucc-config::platform_paths`):**
  - Unix: `/etc/ucc/settings.json`, `$XDG_CONFIG_HOME/ucc` (fallback `$HOME/.config/ucc`, then `/var/lib/ucc/user-config`), `/run/ucc/sleep-state.json`.
  - Windows: `%ProgramData%\ucc-rusted\settings.json`, `%APPDATA%\ucc-rusted` (fallback `%USERPROFILE%\AppData\Roaming\ucc-rusted`, then `%ProgramData%\ucc-rusted`), `%ProgramData%\ucc-rusted\run\sleep-state.json`.

| Milestone | Scope | Primary Crates / Surfaces | Status (`v1.2.0-rc.2`) |
|---|---|---|---|
| `M15.1` | Named Pipe IPC, SDDL ACL/SID security boundary, Windows SCM service wrapper, platform paths | `ucc-dbus`, `ucc-config`, `uccd` | Implemented + CI tested (`ucc-config`, `ucc-dbus`); `uccd` contract-tested |
| `M15.2` | Driverless ACPI WMI EC backend (`root\WMI` `AcpiTest_MULong`) & EV/WHQL boundary | `ucc-hardware` | Implemented + Linux contract-tested |
| `M15.3` | `nvml.dll` resolution, Windows Power Management GUIDs, display refresh/brightness, lid events | `ucc-hardware`, `uccd` | Implemented + Linux contract-tested |
| `M15.4` | WinRT BLE GATT cooler transport seam & Windows USB HID lighting transport | `ucc-hardware`, `ucc-lighting` | Seam + contract tests done; live WinRT async GATT methods return `E_NOTIMPL` |
| `M15.5` | Windows tray (`Shell_NotifyIconW`), standalone `Qt6::Widgets` GUI build, CI & contract tests | `ucc-desktop`, `ucc-gui`, `.github/workflows/windows-check.yml` | CI active for 11 crates (`ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, `ucc-e6-registry`, `ucc-stand-ui`); tray/GUI pipe client post-v1.2.0-rc.2 |

## 2. `M15.1` — Named Pipe IPC & Windows Service Wrapper

### Transport, Framing & Worker Pool (`ucc-dbus::ipc`, `ucc-dbus::named_pipe`)

- **Endpoint:** `\\.\pipe\ucc-rusted` (`WINDOWS_NAMED_PIPE_PATH`), mirroring `com.uniwill.uccd` on Linux D-Bus (`IpcTransportKind::NamedPipe` vs `IpcTransportKind::Dbus`).
- **Wire format:** Newline-delimited UTF-8 JSON-RPC frames (`IpcRequest { id, method, params }` / `IpcResponse { id, ok, result, error }`) encoded/decoded via `encode_frame` / `decode_frame_bounded` and routed through `dispatch_json_rpc_with_identity(&dyn UccdBackend, &IpcRequest, &CallerIdentity)`.
- **Payload cap:** Enforces the 256 KiB frame limit (`MAX_IPC_FRAME_BYTES`, `262_144` bytes, mirroring `MAX_DBUS_JSON_PAYLOAD_BYTES`) before JSON parsing to match Linux D-Bus DoS bounds.
- **Bounded concurrency & cleanup:** `NamedPipeServer` serves connections in a bounded worker pool (`DEFAULT_MAX_PIPE_WORKERS = 16`, `DEFAULT_WORKER_ACQUIRE_TIMEOUT = 5 s`, `DEFAULT_CONNECTION_TIMEOUT = 300 s`), requires fail-closed `caller_identity()` resolution, and uses `ClientDisconnectGuard` to guarantee `backend.on_client_disconnected(&principal)` on EOF, timeout, or error (preventing `RegisterPowerRequest` leaks).

### Security Boundary (SDDL ACL & Remote Rejection)

- **Pipe creation & client flags (`Win32NamedPipeTransport` / `Win32NamedPipeClient`):**
  - Server creates the pipe with `PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED` (plus `FILE_FLAG_FIRST_PIPE_INSTANCE` on the first instance) and `PIPE_REJECT_REMOTE_CLIENTS` so SMB/network clients cannot connect and no rogue process can squat the pipe name.
  - Clients connect with `PIPE_CLIENT_ACCESS = 0x0012_019b` and `FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION_FLAG`.
- **Hardened SDDL DACL (`WINDOWS_PIPE_SDDL`):**
  ```text
  D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)
  ```
  - `D:P` — Protected DACL (blocks inherited ACEs).
  - `(A;;GA;;;SY)` — `LocalSystem`: Generic All (`uccd` service process).
  - `(A;;GA;;;BA)` — `Built-in Administrators`: Generic All.
  - `(A;;0x0012019b;;;IU)` — `Interactive Users`: Read/Write data & attributes **only**. Explicitly avoids `GRGW` / `GW` (`GENERIC_WRITE`), because `GENERIC_WRITE` on a named pipe includes `FILE_CREATE_PIPE_INSTANCE`, which would allow a non-privileged interactive user to create additional pipe instances and hijack client connections.
- **Policy enforcement (`PipeAclPolicy::parse_and_validate`):**
  - Requires `D:P` and allow ACEs for `SY`, `BA`, and `IU`.
  - Rejects allow ACEs for any other SID (`WD` / Everyone, `AN` / Anonymous, `NU` / Network, `AU` / Authenticated Users, `BG` / Built-in Guests) with `PipeAclError::ForbiddenAllowSid`.
  - Restricts `IU` rights strictly to `0X0012019B` or `GR` (rejecting `GRGW`, `GW`, `GA`, `WD`, `WO` with `PipeAclError::ExcessiveInteractiveRights`).
  - Privileged hardware operations mirror the Linux Polkit `ManageHardware` boundary via caller token/SID verification (`SY` or `BA`).

### `uccd` Windows Service Control Manager (SCM) Wrapper (`crates/uccd/src/windows_service.rs`)

- **Service identity & hints:** `WINDOWS_SERVICE_NAME = "uccd"`, `WINDOWS_SERVICE_DISPLAY_NAME = "UCC Daemon (ucc-rusted)"`, `DEFAULT_STARTUP_HINT_MS = 5_000`, `DEFAULT_SHUTDOWN_HINT_MS = 5_000`.
- **Direct `advapi32` FFI (`#[cfg(windows)]`):** `run_windows_service` connects via `StartServiceCtrlDispatcherW` (`SERVICE_WIN32_OWN_PROCESS`), registers `RegisterServiceCtrlHandlerExW`, and reports state transitions via `SetServiceStatus` with zero external crates.
- **Deterministic state machine (`ServiceLifecycle<R: ServiceStatusReporter>`):**
  - Enforces valid SCM transitions: `Stopped → StartPending → Running → StopPending → Stopped` (with `StartPending → StopPending → Stopped` or `StartPending → Stopped` allowed on startup abort/failure, plus a `#[cfg(windows)]` `force_mark_stopped` best-effort fallback on process exit so SCM always receives `SERVICE_STOPPED`).
  - `dwControlsAccepted` advertises `SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN` (plus `SERVICE_ACCEPT_POWEREVENT` when `accepts_power_events` is enabled) **only** in `ServiceState::Running`, and `0` in `Stopped`, `StartPending`, and `StopPending`.
  - `Win32ServiceStatusReporter` uses a late-bound `Arc<AtomicUsize>` status handle so `ActiveServiceSlot.lifecycle` is published *before* `RegisterServiceCtrlHandlerExW` returns, eliminating races if SCM delivers a control callback immediately.
  - `SERVICE_CONTROL_POWEREVENT` (`PowerEventKind`) decodes `PBT_APMSUSPEND` (`0x0004`), `PBT_APMRESUMESUSPEND` (`0x0007`), `PBT_APMPOWERSTATUSCHANGE` (`0x000A`), and `PBT_APMRESUMEAUTOMATIC` (`0x0012`) into a bounded 256-entry history.
  - `SERVICE_CONTROL_INTERROGATE` re-reports the current state, checkpoint, wait hint, and accepted controls; unknown controls return `ERROR_CALL_NOT_IMPLEMENTED`.
  - Clean shutdown returns EC fans to firmware automatic control (`set_fans_auto()`).

## 3. `M15.2` — Driverless ACPI WMI EC Backend & EV/WHQL Boundary

### `WindowsWmiEcBackend` (`crates/ucc-hardware/src/windows_wmi.rs`)

`WindowsWmiEcBackend` implements `PlatformBackend` (`PlatformBackendKind::WindowsWmi`) over the portable `WmiEcTransport` trait targeting Windows' built-in `wmiacpi.sys` WMI class `AcpiTest_MULong` (`GetSetULong`, method ID `0x04`) under namespace `root\WMI` (ACPI device `INOU0000`). The 64-bit `GetSetULong` argument packs `bits 0..15 = addr`, `bits 16..23 = val` (for writes), and `bit 24 = 1` for reads (`WMI_EC_READ_FLAG`) vs `0` for writes.

Canonical Uniwill EC registers (`ec_reg`, shared with `uniwill_ec::reg` and `WINDOWS_WMI_CAPABILITY_MATRIX`):

| Register | Feature / Purpose | Notes |
|---|---|---|
| `0x0751` | `FanControl` / `FanBoost` | Manual fan mode; `BIT(6)` controls Fan Boost |
| `0x1804` / `0x1809` | `CPU_FAN_DUTY` / `GPU_FAN_DUTY` | Scaled `0..=200` for `0..=100%` |
| `0x043E` / `0x044F` | `TempSensors` (CPU / GPU) | `0` treated as `SensorUnavailable` |
| `0x0752` | `PerfProfile` | Platform performance profile index |
| `0x0783` / `0x0784` / `0x0785` | `TdpPl1Pl2Pl4` (`PL1` / `PL2` / `PL4`) | Bounded against platform limits before write |
| `0x0744` / `0x0746` | `CtgpDynamicBoost` | `0x0744` (cTGP), `0x0746` (Dynamic Boost) |
| `0x07D0` / `0x07B9` | `ChargeThresholds` | `0x07D0` (start), `0x07B9` (end), `20..=100%` |
| `0x074E` | `FnLock` | Fn-Lock toggle |
| `0x0761` | `WebcamSwitch` | Hardware webcam switch |
| `0x0748` | `LightbarPower` | EC lightbar power control |

### Capability Matrix: Driverless (`wmiacpi.sys`) vs EV/WHQL KMDF (`UWACPIDriver.sys`)

| Capability | Driverless (`root\WMI:AcpiTest_MULong::GetSetULong`) | Signed KMDF (`UWACPIDriver.sys`, EV/WHQL) |
|---|---|---|
| Performance modes (`0x0752`) | Supported | Supported |
| Manual fan duty (`0x1804`, `0x1809`, `0x0F00..=0x0F5F`) | Fail-closed (`Unsupported` in preview, `M16.WIN-PREVIEW-SAFETY`) | Required (`G-WIN-FAN`, kernel dead-man) |
| Fan Boost (`0x0751 BIT(6)`) & `set_fans_auto()` | Supported | Supported |
| EC CPU/GPU temperatures (`0x043E`, `0x044F`) | Supported | Supported |
| TDP limits `PL1`/`PL2`/`PL4` (`0x0783`–`0x0785`) & cTGP/Dynamic Boost (`0x0744`, `0x0746`) | Supported (within EC register bounds) | Supported |
| Battery charge thresholds (`0x07D0`, `0x07B9`), Fn Lock (`0x074E`), Webcam (`0x0761`), Lightbar power (`0x0748`) | Supported where firmware exposes EC R/W via `AcpiTest_MULong` | Supported |
| Extended OEM ACPI `SMRW` (factory limits table) | Not exposed via `AcpiTest_MULong` | Required (`SMRW` ioctl/ACPI method) |
| Extended OEM ACPI `PWUP` (liquid-cooler power boost) | Not exposed via `AcpiTest_MULong` | Required (`PWUP` ioctl/ACPI method) |
| Direct raw EC I/O port access (`0x62`/`0x66`) outside WMI | Unavailable (blocked by Windows kernel) | Required (EV code-signing + WHQL attestation) |

Driverless WMI is the default Windows path; any feature requiring `SMRW`, `PWUP`, or raw port I/O explicitly degrades to unavailable unless an EV/WHQL-signed KMDF driver is present.

## 4. `M15.3` — Telemetry, Power Management, Display, and Lid Events

- **NVIDIA Telemetry (`ucc-hardware::nvml`):** Dynamic `libloading` resolution loads `nvml.dll` on Windows (mirroring `libnvidia-ml.so.1` on Unix) with no compile-time CUDA/NVML SDK dependency, restricting lookup strictly to trusted absolute paths (`<SystemRoot>\System32\nvml.dll` and `<ProgramFiles>\NVIDIA Corporation\NVSMI\nvml.dll`); loading bare `"nvml.dll"` is explicitly forbidden (no relative fallback) to prevent DLL search-order hijacking when `uccd` runs as `LocalSystem`. Telemetry polling respects GPU idle/sleep states to avoid unnecessary dGPU wakeups.
- **CPU Power Management (Windows Power Management API / `powrprof.dll`):** Maps profile CPU tuning onto `GUID_PROCESSOR_SETTINGS_SUBGROUP` (`54533251-82be-4824-96c1-47b60b740d00`) settings:
  - Energy Performance Preference (EPP): `GUID_PROCESSOR_PERF_ENERGY_PREFERENCE` (`36687f9e-e3a5-4dbf-b1dc-15eb381c6863`, `0..=100`);
  - Minimum / Maximum processor state (throttle): `GUID_PROCESSOR_THROTTLE_MINIMUM` (`893dee8e-2bef-41e0-89c6-b55d0929964c`) and `GUID_PROCESSOR_THROTTLE_MAXIMUM` (`bc5038f7-23e0-4960-96da-33abaf5935ec`);
  - Maximum frequency cap (MHz): `GUID_PROCESSOR_FREQUENCY_MAXIMUM` (`75b0ae3f-bce0-45a7-8c89-c9611c25e100`);
  - Turbo / Boost mode: `GUID_PROCESSOR_PERF_BOOST_MODE` (`be337238-0d82-4146-a960-4f3749d470c7`).
- **Display Refresh Rate & Brightness:**
  - Refresh rate enumeration and mode switches use `EnumDisplaySettingsExW` / `ChangeDisplaySettingsExW` (`DEVMODEW::dmDisplayFrequency`) with test-first (`CDS_TEST`) validation before applying.
  - Internal panel brightness control uses WMI `root\WMI` `WmiMonitorBrightness` (read) and `WmiMonitorBrightnessMethods::WmiSetBrightness` (write).
- **Lid Switch Notifications:** Service and session power callbacks register via `RegisterPowerSettingNotification` for `GUID_LIDSWITCH_STATE_CHANGE` (`ba3e0f4d-b817-4094-a2d1-d56379e6a0f3`), translating `0` (closed) / `1` (open) into the same lid-policy state machine used on Linux.

## 5. `M15.4` — Peripheral Transports (WinRT BLE & Windows HID)

### Water Cooler BLE GATT (`crates/ucc-hardware/src/winrt_cooler.rs`)

- Replaces Linux BlueZ (`ucc-hardware::bluez_cooler`) under `#[cfg(windows)]` behind the portable `WinRtGattBridge` trait (with `MockWinRtGattBridge` for deterministic cross-platform testing of discovery, MAC `u64` parsing/formatting, `WinRtGuid` parsing, GATT service resolution, and packet validation) over the shared LCT protocol state machine (`ucc-hardware::cooler`).
- **Nordic UART Service (NUS) WinRT GUIDs:**
  - Service: `6e400001-b5a3-f393-e0a9-e50e24dcca9e` (`NORDIC_UART_SERVICE_GUID`)
  - TX (write): `6e400002-b5a3-f393-e0a9-e50e24dcca9e` (`NORDIC_UART_TX_CHAR_GUID`)
  - RX (notify): `6e400003-b5a3-f393-e0a9-e50e24dcca9e` (`NORDIC_UART_RX_CHAR_GUID`)
  - CCCD: `00002902-0000-1000-8000-00805f9b34fb`
- **Protocol invariants:** 8-byte framed packets (`0xFE ... 0xEF`), `80 ms` minimum inter-write gap (`BLE_WRITE_GAP`), `10 s` keepalive (`KEEPALIVE_INTERVAL`).
- **Pump code `1` (`PumpVoltage::V12`) prohibition:** Pump voltage code `1` is rejected across all layers (API, protocol encoder, and WinRT transport). Valid manual pump codes are `0` (`11V`), `2` (`7V`), `3` (`8V`), and `4` (`Off`).
- **`LiveWinRtGattBridge` status (`v1.2.0-rc.2`):** Uses direct `combase.dll` FFI (`RoGetActivationFactory` for `BluetoothLEDevice`, RAII `ComApartmentGuard` / `HStringGuard` / `ComUnknownGuard`, zero external crates) to validate WinRT activation factory availability; live async GATT operations (`scan_devices`, `connect`, `write_characteristic`) currently return `E_NOTIMPL` pending async WinRT dispatcher integration.

### Direct USB HID Lighting (`ucc-lighting::hid_transport`, `ucc-lighting::windows_hid`)

- `UniwillHidTransport` sits atop the portable `HidDeviceTransport` trait, backed by `/dev/hidraw*` on Linux and `ucc-lighting::windows_hid` (`WindowsHidTransport` / `WinHidSysApi` / `LiveWinHidSysApi`) using `HidD_SetFeature` / `HidD_GetFeature` over direct `hid.dll` / `setupapi.dll` / `kernel32.dll` FFI on Windows.
- **Supported ITE controllers (`VID 0x048D`):**
  - `048D:600B` — Per-key RGB keyboard (126 zones, 6 rows × 21 columns, calibrated layout mapping): hardware brightness scaled `0..=50` via `0x08 0x02 0x33 0x00 <level> 0x00 0x00 0x00` (off/reset via `0x08 0x01 0x00 ...`); per-key updates select each row via 8-byte feature report `0x16 0x00 <row> ...` followed by a 64-byte planar output report (`[0x00, B[0..21], G[0..21], R[0..21]]`) and commit with `0x08 0x02 0x33 0x00 <level>`.
  - `048D:CE00` — RGB keyboard (4-zone `0xFF12` and per-key rev `0.03` via `UniwillHidTransport`).
  - `048D:7001` (4-zone front Lightbar + optional Zone 3 lid logo) and `048D:7000` (Lightbar + lid logo LED, topology probed via `0xA2`) — per-zone color via `0x14 <zone_flag> <slot> <r> <g> <b> 0x00 0x00`; brightness/apply via `0x08 <ctrl> 0x01 0x01 <level> 0x01 0x00 0x00` where `<ctrl>` is `0x21` (Hinge), `0x22` (Base/front Lightbar), or `0x23` (Lid logo) (`0..=100` on `7001`, `0..=50` on `7000`); `0x08 0x01 <zone_flag> 0x00 ...` is off/reset.
- **Interface disambiguation:** Composite ITE HID devices expose multiple top-level collections (keyboard input vs vendor lighting). `UniwillHidTransport` and `WindowsHidTransport` select the vendor lighting collection by requiring HID `usage_page >= 0xFF00` while explicitly excluding `usage_page == 0xFF89` (`ITE_USAGE_PAGE_EXCLUDED_FF89`, non-LED vendor collection on `048D:600B` `MI_00`; priority `0xFF03 > 0xFF12 > 0xFF02 > other >= 0xFF00`), falling back to USB `bInterfaceNumber == 1` when usage page metadata is unavailable.

## 6. `M15.5` — Windows Tray, Standalone Qt6 GUI, and CI Coverage

### Tray & Standalone `Qt6::Widgets` GUI

- **System tray (`ucc-desktop`):** Planned Windows native tray integration uses `Shell_NotifyIconW` with left-click window activation and right-click context menu for profile switching, power mode, and quit, replacing Linux `ksni` (StatusNotifierItem).
- **Standalone `Qt6::Widgets` GUI (`ucc-gui`):** Per `ADR-01` and `ADR-03`, `ucc-gui` has zero `KF6`, `Plasma`, `QML`, or `Qt6Bluetooth` dependencies. Windows builds target `Qt6::{Core,Gui,Widgets,Charts}` with Named Pipe JSON-RPC transport replacing Linux `Qt6::DBus` (planned post-v1.2.0-rc.2):
  - **MSVC (recommended for native Qt6 binaries):**
    ```powershell
    cmake -S . -B build-win-msvc -G Ninja `
      -DCMAKE_BUILD_TYPE=RelWithDebInfo `
      -DCMAKE_PREFIX_PATH="C:\Qt\6.8\msvc2022_64" `
      -DBUILD_GUI=ON -DBUILD_TRAY=OFF -DBUILD_GNOME=OFF -DBUILD_TESTS=OFF
    cmake --build build-win-msvc --parallel
    ```
  - **MinGW-w64 (MSYS2 / Qt6 MinGW kit):**
    ```bash
    cmake -S . -B build-win-mingw -G Ninja \
      -DCMAKE_BUILD_TYPE=RelWithDebInfo \
      -DCMAKE_PREFIX_PATH="/c/Qt/6.8/mingw_64" \
      -DBUILD_GUI=ON -DBUILD_TRAY=OFF -DBUILD_GNOME=OFF -DBUILD_TESTS=OFF
    cmake --build build-win-mingw --parallel
    ```

### Exact CI Coverage (`.github/workflows/windows-check.yml`) & Local Commands

Workflow definition: [`.github/workflows/windows-check.yml`](../../.github/workflows/windows-check.yml) (pinned Rust toolchain `1.99.1`; triggers on `push` to `main`, `rust/migration`, `feat/**`, `fix/**`, `phase2/**`, `phase3/**`, `polish/**`, on `pull_request`, and on `workflow_dispatch`).

| CI Job | Runner | Trigger | Scope & Commands |
|---|---|---|---|
| `changes` | `ubuntu-24.04` | `pull_request` only | Runs `scripts/check_pkgbuild_sha_only.py` (`pkgbuild_sha_only`) to skip Windows jobs on `PKGBUILD` `_release_sha256`-only PRs |
| `linux-contract-tests` | `ubuntu-24.04` | `workflow_dispatch` only | `--locked` contract tests for `ucc-dbus`, `ucc-hardware`, `ucc-lighting`, `ucc-config`, `uccd` |
| `windows-gnu-cross-check` | `ubuntu-24.04` | `push`, `pull_request`, `workflow_dispatch` | `cargo check` for 9 workspace crates (`ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`) plus `tools/Cargo.toml` crates `ucc-e6-registry` and `ucc-stand-ui` (`x86_64-pc-windows-gnu`, `--locked`) |
| `windows-msvc-check` | `windows-2022` | `push`, `pull_request`, `workflow_dispatch` | `cargo clippy ... --all-targets -- -D warnings`, `cargo test ... --no-fail-fast`, and binary smoke tests for all 11 Windows-supported crates (`ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, `ucc-e6-registry`, and `ucc-stand-ui`) |

1. **Linux contract tests for Windows protocol seams:**
   ```bash
   cargo test -p ucc-dbus --locked --test named_pipe_ipc --test ipc_framing
   cargo test -p ucc-hardware --locked --test windows_wmi_backend --test windows_power_display_lid --test winrt_ble_cooler
   cargo test -p ucc-lighting --locked --test windows_hid_transport --test hid_transport
   cargo test -p ucc-config --locked --test windows_platform_paths
   cargo test -p uccd --locked --test windows_service_lifecycle
   ```

2. **Linux-hosted Windows GNU cross-compilation check:**
   ```bash
   rustup target add x86_64-pc-windows-gnu
   cargo check -p ucc-core -p ucc-config -p ucc-dbus -p ucc-contracts -p ucc-daemon-core -p ucc-hardware -p ucc-lighting -p uccd -p ucc-cli --target x86_64-pc-windows-gnu --locked
   cargo check --manifest-path tools/Cargo.toml -p ucc-e6-registry -p ucc-stand-ui --target x86_64-pc-windows-gnu --locked
   ```

3. **Native Windows MSVC clippy & tests:**
   ```powershell
   cargo clippy -p ucc-core -p ucc-config -p ucc-dbus -p ucc-contracts -p ucc-daemon-core -p ucc-hardware -p ucc-lighting -p uccd -p ucc-cli --all-targets --target x86_64-pc-windows-msvc --locked -- -D warnings
   cargo test -p ucc-core -p ucc-config -p ucc-dbus -p ucc-contracts -p ucc-daemon-core -p ucc-hardware -p ucc-lighting -p uccd --target x86_64-pc-windows-msvc --locked --no-fail-fast
   cargo test -p ucc-cli --lib --bins --test cli_tests --test cli_fan_payload_validation --test cli_v1_2_commands --target x86_64-pc-windows-msvc --locked --no-fail-fast
   cargo clippy --manifest-path tools/Cargo.toml -p ucc-e6-registry -p ucc-stand-ui --all-targets --target x86_64-pc-windows-msvc --locked -- -D warnings
   cargo test --manifest-path tools/Cargo.toml -p ucc-e6-registry -p ucc-stand-ui --target x86_64-pc-windows-msvc --locked --no-fail-fast
   ```

Note: `windows-gnu-cross-check` and `windows-msvc-check` in `.github/workflows/windows-check.yml` — and `windows-msvc-check` in `.github/workflows/release.yml` — cover the exact 11 Windows-supported crates (9 root: `ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`; 2 tools: `ucc-e6-registry`, `ucc-stand-ui`). Only the Linux-only user-session binaries (`ucc-desktop`, `ucc-session-agent` — XDG/SNI/systemd) are intentionally excluded from Windows CI (tracked in `#46`).
